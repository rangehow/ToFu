//! The marker witness a resident presents before applying scheduled compaction.
//! Authorities verify the current owner, marker and worker lease in one transaction.

use serde_json::{json, Map, Value};

pub const NAMESPACE: &str = "conversation.working_view_compaction.v1";
pub const CLAIM: &str = "scheduled_compaction_claim";

pub struct MarkerClaim<'a> {
    pub conversation: &'a str,
    pub turn: &'a str,
    pub attempt: &'a str,
    pub worker_claim: &'a Value,
    pub owner: u64,
    pub version: u64,
    pub expected: &'a Value,
}

impl<'a> MarkerClaim<'a> {
    pub fn parse(payload: &'a Map<String, Value>) -> Option<Self> {
        let request = payload.get(CLAIM)?;
        let text = |value: &'a Value, maximum| {
            value
                .as_str()
                .filter(|text| !text.is_empty() && text.chars().count() <= maximum)
        };
        let owner = payload
            .get("user_id")?
            .as_u64()
            .filter(|owner| *owner > 0)?;
        let version = payload
            .get("expected_version")?
            .as_u64()
            .filter(|version| *version > 0 && *version < i64::MAX as u64)?;
        let conversation = text(payload.get("conversation_id")?, 256)?;
        let turn = text(&request["turn_id"], 128)?;
        let attempt = text(&request["attempt_id"], 128)?;
        let expected = payload.get("expected_value")?;
        let id = text(&expected["requestId"], 128)?;
        let worker_claim = &request["worker_claim"];
        text(&worker_claim["worker_id"], 256)?;
        worker_claim["fencing_token"]
            .as_i64()
            .filter(|token| *token > 0)?;
        if payload.get("namespace").and_then(Value::as_str) != Some(NAMESPACE)
            || payload.contains_key("value")
            || payload.get("tenant_id").is_some_and(|tenant| tenant != "")
            || expected["owner"] != owner
            || expected["conversationId"] != conversation
            || !id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
            || expected.get("claim").is_some()
            || request.as_object()?.len() != 3
            || worker_claim.as_object()?.len() != 2
        {
            return None;
        }
        Some(Self {
            conversation,
            turn,
            attempt,
            worker_claim,
            owner,
            version,
            expected,
        })
    }

    pub fn claimed_value(&self) -> Value {
        let mut claimed = self.expected.clone();
        claimed["claim"] = json!({
            "turnId": self.turn, "attemptId": self.attempt,
            "workerId": self.worker_claim["worker_id"], "fencingToken": self.worker_claim["fencing_token"],
        });
        claimed
    }
}
