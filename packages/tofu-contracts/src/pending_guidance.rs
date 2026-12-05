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
                        && event["query"] == self.arguments =>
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
