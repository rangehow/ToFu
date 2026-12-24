//! Exact first-round ask_human evidence retained beside a closed working checkpoint.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const PENDING_GUIDANCE_KEY: &str = "pendingHumanGuidance";
pub const SQLITE_MANAGED_LATE_CAPABILITY: &str = "ownerScopedManagedLateGuidance";
pub const SQLITE_MANAGED_LATE_SCOPE: &str = "_nativeManagedLateGuidance";
pub const SOURCE_EVENT_TYPES: &[&str] = &[
    "round_start",
    "round_usage",
    "tool_start",
    "tool_effect",
    "tool_complete",
    "human_guidance_request",
    "retry_reset",
    "model_fallback",
];

pub fn requested_answer(value: &Value, attended: bool) -> Option<&str> {
    let answer = value.as_object()?;
    let response = answer
        .get("response")?
        .as_str()
        .filter(|text| !text.is_empty() && text.chars().count() <= 32_768)?;
    if attended {
        return (answer.len() == 1 && !response.trim().is_empty()).then_some(response);
    }
    answer
        .get("guidanceId")?
        .as_str()
        .filter(|id| !id.is_empty() && id.chars().count() <= 128)?;
    Some(response)
}

pub fn has_unanswered_guidance(projection: &Value) -> bool {
    projection["toolRounds"].as_array().is_some_and(|rounds| {
        rounds.iter().any(|round| {
            round["toolName"] == "ask_human"
                && round["status"] == "awaiting_human"
                && round["toolContent"].is_null()
        })
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PendingGuidanceWitness {
    pub guidance_id: String,
    pub tool_call_id: String,
    pub operation_id: String,
    pub arguments: String,
    pub assistant_content: String,
    pub question: String,
}

impl PendingGuidanceWitness {
    pub fn is_valid(&self) -> bool {
        !self.operation_id.is_empty()
            && self.guidance_id == format!("hg_{}", self.operation_id)
            && self.guidance_id.chars().count() <= 128
            && !self.tool_call_id.is_empty()
            && self.tool_call_id.chars().count() <= 512
            && !self.question.is_empty()
            && serde_json::from_str::<Value>(&self.arguments).is_ok_and(|arguments| {
                arguments["question"]
                    .as_str()
                    .is_some_and(|question| question.trim() == self.question)
                    && arguments["response_type"].as_str().unwrap_or("free_text") == "free_text"
            })
    }

    pub fn from_checkpoint(receipt: &Value) -> Option<Self> {
        let witness = &receipt["resumeWitness"];
        if witness["toolRoundCount"] != 0 {
            return None;
        }
        let pending: Self = serde_json::from_value(witness[PENDING_GUIDANCE_KEY].clone()).ok()?;
        pending.is_valid().then_some(pending)
    }

    pub fn paid_round<'a>(&self, rows: &'a [Value]) -> Option<&'a Value> {
        let mut started = false;
        let mut paid = None;
        let mut announced = false;
        let mut entered = false;
        let mut asked = false;
        for row in rows {
            let event = row.get("event").unwrap_or(row);
            match event["type"].as_str()? {
                "round_start" if !started && event["roundNum"] == 1 => started = true,
                "round_usage"
                    if started
                        && paid.is_none()
                        && event["roundNum"] == 1
                        && event["tag"] == "R1"
                        && event["model"].as_str().is_some_and(|name| !name.is_empty())
                        && ["tokensIn", "tokensOut"]
                            .iter()
                            .any(|key| event[key].as_u64().is_some_and(|count| count > 0))
                        && event["usage"]["estimated_cost_usd"]
                            .as_f64()
                            .is_some_and(|usd| usd.is_finite() && usd >= 0.0) =>
                {
                    paid = Some(event)
                }
                "tool_start"
                    if started
                        && !announced
                        && event["roundNum"] == 1
                        && event["toolName"] == "ask_human"
                        && (event["toolArgs"] == self.arguments
                            || (event.get("toolArgs").is_none()
                                && event["query"] == self.arguments)) =>
                {
                    announced = true
                }
                "tool_effect"
                    if paid.is_some()
                        && announced
                        && !entered
                        && event["toolCallId"] == self.tool_call_id
                        && event["toolName"] == "ask_human"
                        && event["executionEffect"]["state"] == "entered"
                        && event["executionEffect"]["operationId"] == self.operation_id =>
                {
                    entered = true
                }
                "human_guidance_request"
                    if entered
                        && !asked
                        && event["roundNum"] == 1
                        && event["toolCallId"] == self.tool_call_id
                        && event["guidanceId"] == self.guidance_id
                        && event["responseType"] == "free_text"
                        && event["question"] == self.question =>
                {
                    asked = true
                }
                kind if !SOURCE_EVENT_TYPES.contains(&kind) => {}
                _ => return None,
            }
        }
        if asked {
            paid
        } else {
            None
        }
    }

    pub fn anchor(&self, projection: &Value) -> Option<Value> {
        let [round] = projection["toolRounds"].as_array()?.as_slice() else {
            return None;
        };
        if round["status"] != "awaiting_human"
            || round["roundNum"] != 1
            || round["toolName"] != "ask_human"
            || round["guidanceId"] != self.guidance_id
            || round["toolCallId"] != self.tool_call_id
            || round["guidanceType"] != "free_text"
            || round["guidanceQuestion"] != self.question
            || !round["toolContent"].is_null()
            || !round["guidanceAnswerCommandId"].is_null()
        {
            return None;
        }
        Some(json!({
            "type": "human_guidance",
            "guidanceId": self.guidance_id,
            "toolCallId": self.tool_call_id,
            "question": self.question,
            "responseType": "free_text",
            "roundPosition": 0,
            "keptToolRounds": 0,
            "retainedToolRoundPositions": [],
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_witness() -> PendingGuidanceWitness {
        PendingGuidanceWitness {
            guidance_id: "hg_op-1".into(),
            tool_call_id: "call-1".into(),
            operation_id: "op-1".into(),
            arguments: json!({"question": "  Proceed with deploy?  "}).to_string(),
            assistant_content: "Asking the user".into(),
            question: "Proceed with deploy?".into(),
        }
    }

    #[test]
    fn requested_answer_and_unanswered_guidance_enforce_attended_and_unattended_shapes() {
        // Attended accepts exact single key {"response": non-blank}.
        assert_eq!(
            requested_answer(&json!({"response": "Yes"}), true),
            Some("Yes")
        );
        assert_eq!(requested_answer(&json!({"response": "   "}), true), None);
        assert_eq!(
            requested_answer(&json!({"response": "Yes", "guidanceId": "hg_1"}), true),
            None
        );

        // Unattended requires guidanceId and allows non-empty response.
        assert_eq!(
            requested_answer(&json!({"response": "Yes", "guidanceId": "hg_1"}), false),
            Some("Yes")
        );
        assert_eq!(requested_answer(&json!({"response": "Yes"}), false), None);
        assert_eq!(
            requested_answer(&json!({"response": "Yes", "guidanceId": ""}), false),
            None
        );

        assert!(has_unanswered_guidance(&json!({
            "toolRounds": [{"toolName": "ask_human", "status": "awaiting_human", "toolContent": null}]
        })));
        assert!(!has_unanswered_guidance(&json!({
            "toolRounds": [{"toolName": "ask_human", "status": "awaiting_human", "toolContent": "answered"}]
        })));
        assert!(!has_unanswered_guidance(&json!({
            "toolRounds": [{"toolName": "shell", "status": "awaiting_human", "toolContent": null}]
        })));
    }

    #[test]
    fn witness_validation_checkpoint_extraction_paid_round_and_anchor() {
        let w = sample_witness();
        assert!(w.is_valid());

        // Mismatched guidance_id prefix or non-free_text response_type rejected.
        assert!(!PendingGuidanceWitness {
            guidance_id: "hg_wrong".into(),
            ..w.clone()
        }
        .is_valid());
        assert!(!PendingGuidanceWitness {
            arguments: json!({"question": "Proceed with deploy?", "response_type": "choice"})
                .to_string(),
            ..w.clone()
        }
        .is_valid());

        let receipt = json!({
            "resumeWitness": {
                "toolRoundCount": 0,
                PENDING_GUIDANCE_KEY: w,
            }
        });
        assert_eq!(
            PendingGuidanceWitness::from_checkpoint(&receipt),
            Some(w.clone())
        );
        assert_eq!(
            PendingGuidanceWitness::from_checkpoint(&json!({
                "resumeWitness": {"toolRoundCount": 1, PENDING_GUIDANCE_KEY: w}
            })),
            None
        );

        // Full ordered round-1 event sequence proves paid_round; missing/reordered steps fail.
        let events = vec![
            json!({"type": "round_start", "roundNum": 1}),
            json!({"type": "text_delta", "text": "ignored non-source event"}),
            json!({
                "type": "round_usage",
                "roundNum": 1,
                "tag": "R1",
                "model": "gpt-5",
                "tokensIn": 100,
                "tokensOut": 20,
                "usage": {"estimated_cost_usd": 0.002}
            }),
            json!({"type": "tool_start", "roundNum": 1, "toolName": "ask_human", "query": w.arguments}),
            json!({
                "type": "tool_effect",
                "toolCallId": "call-1",
                "toolName": "ask_human",
                "executionEffect": {"state": "entered", "operationId": "op-1"}
            }),
            json!({
                "type": "human_guidance_request",
                "roundNum": 1,
                "toolCallId": "call-1",
                "guidanceId": "hg_op-1",
                "responseType": "free_text",
                "question": "Proceed with deploy?"
            }),
        ];
        let paid = w
            .paid_round(&events)
            .expect("complete sequence yields paid usage");
        assert_eq!(paid["model"], "gpt-5");

        // Formatted tool_start (human-readable query + raw JSON in toolArgs) is also accepted,
        // while mismatched toolArgs is rejected even if query matches.
        let mut formatted_events = events.clone();
        formatted_events[3] = json!({
            "type": "tool_start",
            "roundNum": 1,
            "toolName": "ask_human",
            "query": w.question,
            "toolArgs": w.arguments,
        });
        assert_eq!(
            w.paid_round(&formatted_events).map(|e| &e["model"]),
            Some(&json!("gpt-5"))
        );
        formatted_events[3]["toolArgs"] = json!("{\"question\":\"Tampered?\"}");
        assert_eq!(w.paid_round(&formatted_events), None);

        // Incomplete (without human_guidance_request) or unexpected retry_reset returns None.
        assert_eq!(w.paid_round(&events[..events.len() - 1]), None);
        let mut with_retry = events;
        with_retry.push(json!({"type": "retry_reset"}));
        assert_eq!(w.paid_round(&with_retry), None);

        // Anchor matches exact single awaiting_human tool round.
        let projection = json!({
            "toolRounds": [{
                "status": "awaiting_human",
                "roundNum": 1,
                "toolName": "ask_human",
                "guidanceId": "hg_op-1",
                "toolCallId": "call-1",
                "guidanceType": "free_text",
                "guidanceQuestion": "Proceed with deploy?",
                "toolContent": null,
                "guidanceAnswerCommandId": null,
            }]
        });
        let anchor = w.anchor(&projection).expect("anchor builds");
        assert_eq!(anchor["type"], "human_guidance");
        assert_eq!(anchor["guidanceId"], "hg_op-1");

        let mut answered = projection;
        answered["toolRounds"][0]["guidanceAnswerCommandId"] = json!("cmd-ans");
        assert_eq!(w.anchor(&answered), None);
    }
}
