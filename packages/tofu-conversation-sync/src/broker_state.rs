//! Broker invalidation/owner-generation state, commit-watch validation,
//! pending-abort fence helpers, and repository query payload helpers.
//! Ported from `broker.py`, `delivery_runtime.py`, `pending_abort.py`,
//! and `repository.py`.

use std::collections::{BTreeMap, HashMap, VecDeque};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::{decode_sequence_hint, encode_sequence_hint};

pub const INVALIDATION_CONTRACT: &str = "tofu.conversation-sync.invalidation/v1";
pub const COMMIT_CONTRACT: &str = "storage.conversation-commit/v1";
pub const PENDING_ABORT_TTL_SECONDS: f64 = 300.0;

/// Coalesce committed storage event carriers by `(userId, conversationId)`,
/// keeping only the highest `syncSeq` per scope and encoding invalidation frames.
pub fn coalesce_committed_events(carriers: &[Value]) -> Vec<Value> {
    let mut newest: BTreeMap<(String, String), (Value, i64, String)> = BTreeMap::new();
    for carrier in carriers {
        let Some(obj) = carrier.as_object() else {
            continue;
        };
        if obj.get("contract").and_then(Value::as_str) != Some(COMMIT_CONTRACT) {
            continue;
        }
        let Some(event) = obj.get("event").and_then(Value::as_object) else {
            continue;
        };
        let Some(user_id) = obj.get("userId").filter(|v| !v.is_null()) else {
            continue;
        };
        let conv_id = event
            .get("conversationId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let seq = event.get("syncSeq").and_then(Value::as_i64).unwrap_or(0);
        let user_str = match user_id {
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            other => other.to_string(),
        };
        let key = (user_str, conv_id.clone());
        let replace = newest
            .get(&key)
            .is_none_or(|(_, prev_seq, _)| seq > *prev_seq);
        if replace {
            newest.insert(key, (user_id.clone(), seq, conv_id));
        }
    }

    let mut out = Vec::new();
    for ((user_str, _), (user_val, seq, conv_id)) in newest {
        if conv_id.is_empty() || seq <= 0 {
            continue;
        }
        if let Ok(hint) = encode_sequence_hint(&conv_id, &user_str, seq) {
            out.push(json!({
                "userId": user_val,
                "conversationId": conv_id,
                "sequence": seq,
                "frame": {
                    "contract": INVALIDATION_CONTRACT,
                    "type": "conversation.invalidated",
                    "conversationId": conv_id,
                    "cursorHint": hint,
                    "userId": user_val,
                }
            }));
        }
    }
    out
}

/// Validate a cross-replica delivery frame and decode its sequence hint.
pub fn parse_delivery_frame(
    frame: &Map<String, Value>,
) -> Result<Option<(Value, String, i64)>, String> {
    if frame.get("channel").and_then(Value::as_str) != Some("notify")
        || frame.get("contract").and_then(Value::as_str) != Some(INVALIDATION_CONTRACT)
        || frame.get("type").and_then(Value::as_str) != Some("conversation.invalidated")
    {
        return Ok(None);
    }
    let conv_id = frame
        .get("conversationId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let Some(user_id) = frame.get("userId").filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let Some(cursor) = frame.get("cursorHint").and_then(Value::as_str) else {
        return Ok(None);
    };
    if conv_id.is_empty() {
        return Ok(None);
    }
    let user_str = match user_id {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    };
    let seq = decode_sequence_hint(conv_id, &user_str, Some(cursor))?;
    Ok(Some((user_id.clone(), conv_id.to_owned(), seq)))
}

/// Bounded owner-generation LRU tracker for `ConversationWakeBroker`.
#[derive(Clone, Debug)]
pub struct OwnerGenerationTracker {
    capacity: usize,
    active_owners: HashMap<(String, String, String), u64>,
    generations: HashMap<(String, String, String), i64>,
    order: VecDeque<(String, String, String)>,
}

impl OwnerGenerationTracker {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            active_owners: HashMap::new(),
            generations: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn history_len(&self) -> usize {
        self.generations.len()
    }

    fn move_to_back(&mut self, key: &(String, String, String)) {
        if let Some(pos) = self.order.iter().position(|k| k == key) {
            self.order.remove(pos);
        }
        self.order.push_back(key.clone());
    }

    fn trim(&mut self) {
        while self.generations.len() > self.capacity {
            let removable_idx = self
                .order
                .iter()
                .position(|k| !self.active_owners.contains_key(k));
            let Some(idx) = removable_idx else {
                return;
            };
            if let Some(key) = self.order.remove(idx) {
                self.generations.remove(&key);
            }
        }
    }

    /// Admit a stream subscription with an owner key. Returns
    /// `(stale, superseded_subscription_id)`.
    pub fn register(
        &mut self,
        principal_key: &str,
        conversation_id: &str,
        stream_client_id: &str,
        stream_generation: i64,
        subscription_id: u64,
    ) -> (bool, Option<u64>) {
        if stream_client_id.is_empty() {
            return (false, None);
        }
        let key = (
            principal_key.to_owned(),
            conversation_id.to_owned(),
            stream_client_id.to_owned(),
        );
        if let Some(&latest) = self.generations.get(&key) {
            if stream_generation < latest {
                return (true, None);
            }
        }
        self.generations.insert(key.clone(), stream_generation);
        self.move_to_back(&key);
        let prev = self.active_owners.insert(key, subscription_id);
        self.trim();
        (false, prev)
    }

    pub fn unregister(
        &mut self,
        principal_key: &str,
        conversation_id: &str,
        stream_client_id: &str,
        subscription_id: u64,
    ) {
        if stream_client_id.is_empty() {
            return;
        }
        let key = (
            principal_key.to_owned(),
            conversation_id.to_owned(),
            stream_client_id.to_owned(),
        );
        if self.active_owners.get(&key).copied() == Some(subscription_id) {
            self.active_owners.remove(&key);
        }
        self.trim();
    }
}

/// Validate a `conversation_watch` storage response.
pub fn validate_watch_response(response: &Value, expected_format: &str) -> Result<(), String> {
    let err = || "Invalid conversation watch response".to_owned();
    let Some(obj) = response.as_object() else {
        return Err(err());
    };
    if obj.len() != 3
        || !obj.contains_key("format")
        || !obj.contains_key("cursor")
        || !obj.contains_key("conversations")
    {
        return Err(err());
    }
    if obj.get("format").and_then(Value::as_str) != Some(expected_format) {
        return Err(err());
    }
    let Some(cursor) = obj.get("cursor").and_then(Value::as_object) else {
        return Err(err());
    };
    if cursor.len() != 2 || !cursor.contains_key("epoch") || !cursor.contains_key("change") {
        return Err(err());
    }
    if !cursor.get("epoch").is_some_and(Value::is_string) {
        return Err(err());
    }
    let change_ok = match cursor.get("change") {
        Some(Value::Number(n)) if !n.is_f64() => n.as_u64().is_some(),
        _ => false,
    };
    if !change_ok {
        return Err(err());
    }
    match obj.get("conversations") {
        Some(Value::Null) => {}
        Some(Value::Array(scopes)) => {
            for scope in scopes {
                let Some(so) = scope.as_object() else {
                    return Err(err());
                };
                if so.len() != 2 || !so.contains_key("userId") || !so.contains_key("conversationId")
                {
                    return Err(err());
                }
                let uid_ok = match so.get("userId") {
                    Some(Value::Number(n)) if !n.is_f64() => n.as_i64().is_some_and(|i| i > 0),
                    _ => false,
                };
                let cid_ok = so
                    .get("conversationId")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty());
                if !uid_ok || !cid_ok {
                    return Err(err());
                }
            }
        }
        _ => return Err(err()),
    }
    Ok(())
}

/// Decide the watch hint action: `"none"` (no hint), `"invalidate_all"`, or `"scopes"`.
pub fn observe_watch_cursor(cursor: Option<&Value>, response: &Value) -> Value {
    let resp_cursor = response.get("cursor");
    let epoch_changed = match (cursor, resp_cursor) {
        (None, _) => true,
        (Some(c), Some(rc)) => c.get("epoch") != rc.get("epoch"),
        _ => true,
    };
    if epoch_changed {
        return json!({"action": "invalidate_all"});
    }
    if cursor != resp_cursor {
        return json!({
            "action": "scopes",
            "conversations": response.get("conversations").cloned().unwrap_or(Value::Null),
        });
    }
    json!({"action": "none"})
}

/// Deterministic owner-scoped pending-abort record key.
pub fn pending_abort_key(conversation_id: &str, owner: i64) -> String {
    let digest = format!("{:x}", Sha256::digest(conversation_id.as_bytes()));
    format!("{owner}:{digest}")
}

/// Validate a stored pending-abort fence record and extract its `occurredAt` timestamp.
pub fn validate_pending_abort_record(
    row: &Value,
    owner: i64,
    conversation_id: &str,
) -> Result<f64, String> {
    let err = || "Conversation Stop fence is malformed".to_owned();
    let Some(value) = row
        .as_object()
        .and_then(|r| r.get("value"))
        .and_then(Value::as_object)
    else {
        return Err(err());
    };
    let owner_ok = match value.get("owner") {
        Some(Value::Number(n)) if !n.is_f64() => n.as_i64() == Some(owner),
        _ => false,
    };
    let conv_ok = value.get("conversationId").and_then(Value::as_str) == Some(conversation_id);
    let ts = match value.get("occurredAt") {
        Some(Value::Number(n)) => n.as_f64(),
        _ => None,
    };
    if !owner_ok || !conv_ok || ts.is_none() {
        return Err(err());
    }
    Ok(ts.unwrap())
}

pub fn pending_abort_is_active(occurred_at: f64, request_started_at: f64, now: f64) -> bool {
    occurred_at >= request_started_at && (now - occurred_at) <= PENDING_ABORT_TTL_SECONDS
}

/// Compute the next reduced window size on deterministic resource-bound refusal.
pub fn next_reduced_window_limit(current_limit: i64) -> Option<i64> {
    if current_limit <= 1 {
        None
    } else {
        Some((current_limit / 2).max(1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coalesces_committed_events_keeping_highest_seq() {
        let carriers = vec![
            json!({"contract": COMMIT_CONTRACT, "userId": 7, "event": {"conversationId": "c1", "syncSeq": 2}}),
            json!({"contract": COMMIT_CONTRACT, "userId": 7, "event": {"conversationId": "c1", "syncSeq": 5}}),
            json!({"contract": "other", "userId": 7, "event": {"conversationId": "c1", "syncSeq": 9}}),
        ];
        let out = coalesce_committed_events(&carriers);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["sequence"], 5);
        let frame = out[0]["frame"].as_object().unwrap();
        let mut delivery = frame.clone();
        delivery.insert("channel".to_owned(), json!("notify"));
        let parsed = parse_delivery_frame(&delivery).unwrap().unwrap();
        assert_eq!(parsed.2, 5);
    }

    #[test]
    fn owner_generation_tracker_rejects_stale_and_trims_inactive() {
        let mut t = OwnerGenerationTracker::new(2);
        assert_eq!(t.register("p", "c1", "cli1", 2, 10), (false, None));
        assert_eq!(t.register("p", "c1", "cli1", 1, 11), (true, None));
        assert_eq!(t.register("p", "c1", "cli1", 3, 12), (false, Some(10)));
        t.unregister("p", "c1", "cli1", 12);
        assert_eq!(t.register("p", "c2", "cli2", 1, 13), (false, None));
        assert_eq!(t.register("p", "c3", "cli3", 1, 14), (false, None));
        assert_eq!(t.history_len(), 2);
    }
}
