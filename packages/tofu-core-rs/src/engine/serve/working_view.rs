//! Resident publication and restoration of an owner-scoped compressed text view.
//! Storage verifies the canonical prefix and installs the next terminal witness.

use serde_json::{json, Map, Value};
use tofu_storage_client::StorageV2Client;

use crate::engine::checkpoint::message_json;
use crate::engine::recovery::parse_checkpoint_messages;
use crate::engine::storage_v2::StorageIdentity;
use crate::engine::types::{Message, Role};
use crate::pyjson::truthy;

const PUBLISHER: &str = "rust-resident-text-v1";

pub(super) struct WorkingView {
    proof: Value,
    model: String,
    inherited: bool,
    scheduled_request_id: Option<String>,
}

impl WorkingView {
    pub(super) fn read(
        client: &StorageV2Client,
        identity: &StorageIdentity,
        attempt: &Value,
        turn: &Value,
        config: &Map<String, Value>,
        model: &str,
    ) -> Option<(Self, Vec<Message>)> {
        #[cfg(target_os = "linux")]
        if crate::engine::tools::command_background_wake::wake_command_id(attempt).is_some() {
            return None;
        }
        if attempt["operation"] != "generate"
            || turn["laneId"] != "main"
            || turn["kind"] != "reply"
            || turn["currentAttemptId"] != identity.attempt_id
            || config.contains_key("messages")
            || [
                "systemPrompt",
                "system_prompt",
                "flowId",
                "flowBuiltin",
                "flowDefinition",
                "goalRunId",
                "transient",
                "autopilot",
                "toolHistory",
                "contentPrefix",
                "resumePrefill",
                "checkpointToolRounds",
            ]
            .iter()
            .any(|key| truthy(config.get(*key)))
        {
            return None;
        }
        let context = client
            .query(
                "turn.context.read",
                json!({
                    "user_id":identity.owner_user_id,"conversation_id":identity.conversation_id,
                    "turn_id":identity.turn_id,"replay":true,
                })
                .as_object(),
                None,
                None,
            )
            .ok()?;
        Self::from_context(&context, identity, model)
    }

    fn from_context(
        context: &Value,
        identity: &StorageIdentity,
        model: &str,
    ) -> Option<(Self, Vec<Message>)> {
        if context["supported"] != true
            || context["proofEligible"] != true
            || !context["nextTurnId"].is_null()
        {
            return None;
        }
        let proof = &context["historyProof"];
        if proof["version"] != 2
            || proof["count"].as_u64().is_none()
            || !proof["digest"]
                .as_str()
                .is_some_and(|digest| digest.len() == 64)
        {
            return None;
        }
        let (target, suffix) = context["turns"].as_array()?.split_last()?;
        if target["turnId"] != identity.turn_id
            || target["currentAttemptId"] != identity.attempt_id
            || !matches!(target["status"].as_str(), Some("pending" | "running"))
            || suffix.is_empty()
        {
            return None;
        }

        let previous = &context["continuation"];
        let covered = context["covered"].as_u64()?;
        let inherited = covered > 0;
        let mut before = None;
        let mut messages = Vec::new();
        if inherited {
            if context["continuationStatus"] != "available"
                || previous["publisher"] != PUBLISHER
                || previous["model"] != model
            {
                return None;
            }
            before = Some(previous["turns"][0][0].as_str()?);
            messages = parse_checkpoint_messages(&previous["messages"]).ok()?;
            if !messages.iter().all(plain_message)
                || messages
                    .last()
                    .is_none_or(|message| message.role != Role::Assistant)
            {
                return None;
            }
        }
        if proof["count"].as_u64()?.checked_sub(covered) != Some(suffix.len() as u64) {
            return None;
        }
        for row in suffix {
            if row["parentTurnId"].as_str().filter(|id| !id.is_empty()) != before
                || row["status"] != "completed"
            {
                return None;
            }
            before = Some(row["turnId"].as_str()?);
            if super::session_boundary::is_session_boundary_turn(row) {
                return None;
            }
            if tofu_contracts::coordinator_report::is_report_turn(row) {
                continue;
            }
            let projection = row["projection"].as_object()?;
            if [
                "attachments",
                "images",
                "videos",
                "convRefs",
                "replyQuotes",
                "replyQuote",
            ]
            .iter()
            .any(|key| truthy(projection.get(*key)))
            {
                return None;
            }
            let role = match row["actor"].as_str()? {
                "human" => Role::User,
                "assistant" => Role::Assistant,
                _ => return None,
            };
            let content = projection.get("content")?.as_str()?;
            if content.is_empty() {
                return None;
            }
            messages.push(Message::text(role, content));
        }
        if target["parentTurnId"].as_str() != before
            || messages
                .last()
                .is_none_or(|message| message.role != Role::User)
        {
            return None;
        }
        Some((
            Self {
                proof: proof.clone(),
                inherited,
                model: model.to_owned(),
                scheduled_request_id: inherited
                    .then(|| previous["scheduledRequestId"].as_str())
                    .flatten()
                    .map(str::to_owned),
            },
            messages,
        ))
    }

    pub(super) fn scheduled_request_id(&self) -> Option<&str> {
        self.scheduled_request_id.as_deref()
    }

    pub(super) fn stored_scheduled_request(
        client: &StorageV2Client,
        identity: &StorageIdentity,
        request_id: &str,
    ) -> bool {
        let stored = client.query(
            "model_continuation.get",
            json!({
                "user_id":identity.owner_user_id,"conversation_id":identity.conversation_id,"lane_id":"main",
            }).as_object(),
            None,
            None,
        );
        stored.is_ok_and(|stored| {
            stored["publisher"] == PUBLISHER
                && stored["turns"][0][0] == identity.turn_id
                && stored["scheduledRequestId"] == request_id
        })
    }

    pub(super) fn candidate(
        &self,
        messages: &[std::sync::Arc<crate::engine::types::Message>],
        model: &str,
        compacted: bool,
        applied_scheduled_request: Option<&str>,
        turn_id: &str,
        content: &str,
    ) -> Option<Value> {
        // Synthesized system prompts (e.g., interactive web presentation guide)
        // and transient `is_meta` annotations (e.g., `<tool_catalog_delta>`)
        // are regenerated fresh on each turn and are not part of the persisted
        // plain-text continuation history.
        let plain_messages: Vec<&Message> = messages
            .iter()
            .map(std::sync::Arc::as_ref)
            .filter(|message| message.role != Role::System && !message.is_meta)
            .collect();
        if !(compacted || self.inherited)
            || model != self.model
            || content.is_empty()
            || plain_messages.is_empty()
            || !plain_messages.iter().all(|message| plain_message(message))
            || plain_messages
                .last()
                .is_none_or(|message| message.role != Role::Assistant || message.content != content)
        {
            return None;
        }
        let mut candidate = json!({
            "content": content,
            "projection": {
                "publisher": PUBLISHER, "model": model, "historyProof": self.proof,
                "messages": plain_messages.iter().map(|m| message_json(m)).collect::<Vec<_>>(),
                "turns": [[turn_id, "0".repeat(64)]],
            },
        });
        let scheduled = applied_scheduled_request.or(self.scheduled_request_id.as_deref());
        if let Some(request_id) = scheduled {
            candidate["projection"]["scheduledRequestId"] = json!(request_id);
        }
        Some(candidate)
    }
}

fn plain_message(message: &Message) -> bool {
    matches!(message.role, Role::User | Role::Assistant)
        && !message.content.is_empty()
        && message.images.is_empty()
        && message.videos.is_empty()
        && message.tool_calls.is_empty()
        && message.tool_call_id.is_none()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn working_view_declines_when_session_boundary_appears_in_suffix() {
        let identity = StorageIdentity {
            owner_user_id: 7,
            task_id: "task-1".to_owned(),
            conversation_id: "conv-wv-sb".to_owned(),
            turn_id: "t-reply".to_owned(),
            attempt_id: "att-1".to_owned(),
        };
        let context = json!({
            "supported": true,
            "proofEligible": true,
            "nextTurnId": null,
            "covered": 0,
            "historyProof": { "version": 2, "count": 3, "digest": "a".repeat(64) },
            "continuation": null,
            "continuationStatus": "none",
            "turns": [
                {
                    "turnId": "t-0",
                    "parentTurnId": null,
                    "status": "completed",
                    "actor": "human",
                    "kind": "input",
                    "projection": { "content": "pre-clear" }
                },
                {
                    "turnId": "sb-1",
                    "parentTurnId": "t-0",
                    "status": "completed",
                    "actor": "assistant",
                    "kind": "session_boundary",
                    "projection": {
                        "content": "",
                        "sessionBoundary": {
                            "blockId": "session-boundary",
                            "epoch": 1,
                            "mode": "handoff",
                            "clearedAt": 1000,
                            "floorOrdinal": 1,
                            "archivedTurnCount": 1
                        }
                    }
                },
                {
                    "turnId": "t-2",
                    "parentTurnId": "sb-1",
                    "status": "completed",
                    "actor": "human",
                    "kind": "input",
                    "projection": { "content": "post-clear" }
                },
                {
                    "turnId": "t-reply",
                    "parentTurnId": "t-2",
                    "currentAttemptId": "att-1",
                    "status": "pending",
                    "actor": "assistant",
                    "kind": "reply",
                    "projection": { "content": "" }
                }
            ]
        });
        assert!(WorkingView::from_context(&context, &identity, "test-model").is_none());
    }
}
