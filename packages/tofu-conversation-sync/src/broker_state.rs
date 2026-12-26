//! Broker invalidation/owner-generation state, commit-watch validation,
//! pending-abort fence helpers, and repository query payload helpers.
//! Ported from `broker`, `delivery_runtime`, `pending_abort`,
//! and `repository`.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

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
    if !owner_ok || !conv_ok {
        return Err(err());
    }
    ts.ok_or_else(err)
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

#[derive(Clone, Debug)]
struct SubMeta {
    scope: (String, String),
    principal_key: String,
    stream_client_id: String,
}

/// Sequence hints have no epoch. Their ordering is only valid for this
/// subscription scope until the next explicit invalidation.
#[derive(Clone, Debug, Default)]
struct ScopeSubscriptions {
    ids: BTreeSet<u64>,
    latest_sequence: Option<i64>,
}

impl ScopeSubscriptions {
    fn invalidate(&mut self, targets: &mut Vec<u64>) {
        self.latest_sequence = None;
        targets.extend(self.ids.iter().copied());
    }
}

/// Complete broker subscription routing, principal tracking, sequence dedup,
/// invalidation target selection, and owner-generation LRU admission state.
#[derive(Clone, Debug)]
pub struct BrokerState {
    tracker: OwnerGenerationTracker,
    subs_by_scope: HashMap<(String, String), ScopeSubscriptions>,
    subs_by_principal: HashMap<String, BTreeSet<u64>>,
    sub_meta: HashMap<u64, SubMeta>,
}

impl BrokerState {
    pub fn new(capacity: usize) -> Self {
        Self {
            tracker: OwnerGenerationTracker::new(capacity),
            subs_by_scope: HashMap::new(),
            subs_by_principal: HashMap::new(),
            sub_meta: HashMap::new(),
        }
    }

    pub fn capacity(&self) -> usize {
        self.tracker.capacity()
    }

    pub fn subscribe(
        &mut self,
        user_id: &str,
        conversation_id: &str,
        principal_key: &str,
        stream_client_id: &str,
        stream_generation: i64,
        subscription_id: u64,
    ) -> (bool, Option<u64>) {
        let (stale, superseded) = if stream_client_id.is_empty() {
            (false, None)
        } else {
            self.tracker.register(
                principal_key,
                conversation_id,
                stream_client_id,
                stream_generation,
                subscription_id,
            )
        };
        if !stale {
            let scope = (user_id.to_owned(), conversation_id.to_owned());
            self.subs_by_scope
                .entry(scope.clone())
                .or_default()
                .ids
                .insert(subscription_id);
            self.subs_by_principal
                .entry(principal_key.to_owned())
                .or_default()
                .insert(subscription_id);
            self.sub_meta.insert(
                subscription_id,
                SubMeta {
                    scope,
                    principal_key: principal_key.to_owned(),
                    stream_client_id: stream_client_id.to_owned(),
                },
            );
        }
        (stale, superseded)
    }

    pub fn unsubscribe(&mut self, subscription_id: u64) {
        let Some(meta) = self.sub_meta.remove(&subscription_id) else {
            return;
        };
        if let Some(scope) = self.subs_by_scope.get_mut(&meta.scope) {
            scope.ids.remove(&subscription_id);
            if scope.ids.is_empty() {
                self.subs_by_scope.remove(&meta.scope);
            }
        }
        if let Some(set) = self.subs_by_principal.get_mut(&meta.principal_key) {
            set.remove(&subscription_id);
            if set.is_empty() {
                self.subs_by_principal.remove(&meta.principal_key);
            }
        }
        if !meta.stream_client_id.is_empty() {
            self.tracker.unregister(
                &meta.principal_key,
                &meta.scope.1,
                &meta.stream_client_id,
                subscription_id,
            );
        }
    }

    pub fn resync(&mut self, entries: &[Value]) {
        for entry in entries {
            let Some(obj) = entry.as_object() else {
                continue;
            };
            let Some(sub_id) = obj.get("subId").and_then(Value::as_u64) else {
                continue;
            };
            let Some(uid) = (match obj.get("userId") {
                Some(Value::String(s)) => {
                    let trimmed = s.trim();
                    let valid_non_zero = match trimmed.parse::<i64>() {
                        Ok(n) => n >= 1,
                        Err(_) => !trimmed.is_empty(),
                    };
                    valid_non_zero.then(|| trimmed.to_owned())
                }
                Some(Value::Number(n)) => n
                    .as_i64()
                    .filter(|&id| id >= 1)
                    .map(|id| id.to_string())
                    .or_else(|| n.as_u64().filter(|&id| id >= 1).map(|id| id.to_string())),
                _ => None,
            }) else {
                continue;
            };
            let Some(cid) = obj
                .get("conversationId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let pkey = obj
                .get("principalKey")
                .and_then(Value::as_str)
                .unwrap_or("");
            let scid = obj
                .get("streamClientId")
                .and_then(Value::as_str)
                .unwrap_or("");
            let sgen = obj
                .get("streamGeneration")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let _ = self.subscribe(&uid, cid, pkey, scid, sgen, sub_id);
        }
    }

    /// Retire the selected scopes' hint watermarks before dispatching the
    /// invalidation. A watch gap or epoch change invalidates every scope.
    pub fn invalidate_targets(&mut self, scopes: Option<&[Value]>) -> Vec<u64> {
        let mut out = Vec::new();
        match scopes {
            None => {
                for scope in self.subs_by_scope.values_mut() {
                    scope.invalidate(&mut out);
                }
            }
            Some(list) => {
                let mut seen_scopes = BTreeSet::new();
                for item in list {
                    let Some(obj) = item.as_object() else {
                        continue;
                    };
                    let uid = match obj.get("userId") {
                        Some(Value::String(s)) => s.clone(),
                        Some(Value::Number(n)) => n.to_string(),
                        Some(v) => v.to_string(),
                        None => continue,
                    };
                    let cid = match obj.get("conversationId") {
                        Some(Value::String(s)) => s.clone(),
                        Some(Value::Number(n)) => n.to_string(),
                        Some(v) => v.to_string(),
                        None => continue,
                    };
                    let key = (uid, cid);
                    if seen_scopes.insert(key.clone()) {
                        if let Some(scope) = self.subs_by_scope.get_mut(&key) {
                            scope.invalidate(&mut out);
                        }
                    }
                }
            }
        }
        out
    }

    /// A wake without a sequence always reaches subscribers. It neither
    /// acknowledges a sequence nor invalidates the current ordering.
    pub fn wake_targets(
        &mut self,
        user_id: &str,
        conversation_id: &str,
        sequence: Option<i64>,
    ) -> Vec<u64> {
        let key = (user_id.to_owned(), conversation_id.to_owned());
        let Some(scope) = self.subs_by_scope.get_mut(&key) else {
            return Vec::new();
        };
        if let Some(seq) = sequence {
            if seq <= scope.latest_sequence.unwrap_or(-1) {
                return Vec::new();
            }
            scope.latest_sequence = Some(seq);
        }
        scope.ids.iter().copied().collect()
    }

    pub fn snapshot(&self) -> Value {
        let active = self.sub_meta.len();
        let owned = self
            .sub_meta
            .values()
            .filter(|m| !m.stream_client_id.is_empty())
            .count();
        json!({
            "active": active,
            "scopes": self.subs_by_scope.len(),
            "principals": self.subs_by_principal.len(),
            "owned": owned,
            "legacy": active - owned,
            "ownerHistory": self.tracker.history_len(),
            "ownerHistoryCapacity": self.tracker.capacity(),
        })
    }
}

/// Build the pending-abort record key and value payload.
pub fn build_pending_abort_put_record(conversation_id: &str, owner: i64, timestamp: f64) -> Value {
    json!({
        "key": pending_abort_key(conversation_id, owner),
        "value": {
            "owner": owner,
            "conversationId": conversation_id,
            "occurredAt": timestamp,
        }
    })
}

/// Build normalized sidecar repository query payloads for `SidecarConversationSyncRepository`.
pub fn build_repo_query_payload(op: &str, params: &Map<String, Value>) -> Result<Value, String> {
    let mut out = Map::new();
    let copy = |dst: &mut Map<String, Value>, src: &Map<String, Value>, key: &str| {
        if let Some(v) = src.get(key) {
            dst.insert(key.to_owned(), v.clone());
        }
    };
    match op {
        "turn.sync.snapshot" => {
            copy(&mut out, params, "conversation_id");
            copy(&mut out, params, "user_id");
            if let Some(v) = params.get("turn_limit").and_then(Value::as_i64) {
                out.insert("turn_limit".to_owned(), Value::from(v));
            }
            if params.get("include_artifact_hint").and_then(Value::as_bool) == Some(true) {
                out.insert("include_artifact_hint".to_owned(), Value::Bool(true));
            }
            if let Some(v) = params
                .get("max_projection_bytes")
                .and_then(Value::as_i64)
                .filter(|&n| n != 0)
            {
                out.insert("max_projection_bytes".to_owned(), Value::from(v));
            }
        }
        "turn.sync.changes" => {
            copy(&mut out, params, "conversation_id");
            copy(&mut out, params, "user_id");
            out.insert(
                "after".to_owned(),
                Value::from(
                    params
                        .get("after_sequence")
                        .and_then(Value::as_i64)
                        .unwrap_or(0),
                ),
            );
            out.insert(
                "limit".to_owned(),
                Value::from(params.get("limit").and_then(Value::as_i64).unwrap_or(500)),
            );
            if let Some(v) = params.get("max_bytes").and_then(Value::as_i64) {
                out.insert("max_bytes".to_owned(), Value::from(v));
            }
        }
        "turn.sync.page" => {
            copy(&mut out, params, "conversation_id");
            copy(&mut out, params, "user_id");
            copy(&mut out, params, "lane_id");
            out.insert(
                "sync_sequence".to_owned(),
                Value::from(
                    params
                        .get("expected_sync_sequence")
                        .and_then(Value::as_i64)
                        .unwrap_or(0),
                ),
            );
            out.insert(
                "limit".to_owned(),
                Value::from(params.get("limit").and_then(Value::as_i64).unwrap_or(64)),
            );
            if let Some(v) = params.get("before_ordinal").and_then(Value::as_i64) {
                out.insert("before_ordinal".to_owned(), Value::from(v));
            }
            if let Some(v) = params
                .get("max_projection_bytes")
                .and_then(Value::as_i64)
                .filter(|&n| n != 0)
            {
                out.insert("max_projection_bytes".to_owned(), Value::from(v));
            }
            if let Some(v) = params
                .get("anchor_sequence")
                .and_then(Value::as_i64)
                .filter(|&n| n != 0)
            {
                out.insert("anchor_sequence".to_owned(), Value::from(v));
            }
        }
        _ => return Err(format!("unsupported repo query op: {op}")),
    }
    Ok(Value::Object(out))
}

pub fn should_warn_unbounded_changes(
    max_bytes_present: bool,
    result: Option<&Map<String, Value>>,
) -> bool {
    let Some(res) = result else {
        return false;
    };
    let reset = match res.get("resetRequired") {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_i64().is_some_and(|i| i != 0),
        Some(Value::String(s)) => !s.is_empty(),
        _ => false,
    };
    max_bytes_present && res.get("maxBytesApplied") != Some(&Value::Bool(true)) && !reset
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

    #[test]
    fn epoch_invalidation_rearms_live_scopes_across_overlapping_subscriptions() {
        let mut broker = BrokerState::new(4);
        broker.subscribe("7", "c1", "owner:7", "browser", 1, 10);
        broker.subscribe("8", "c1", "owner:8", "browser", 1, 20);
        assert_eq!(broker.wake_targets("7", "c1", Some(10)), vec![10]);
        assert_eq!(broker.wake_targets("8", "c1", Some(10)), vec![20]);
        assert_eq!(
            broker.subscribe("7", "c1", "owner:7", "browser", 2, 11),
            (false, Some(10))
        );

        let old = json!({"epoch":"old", "change":10});
        let response = json!({"cursor":{"epoch":"new", "change":1}, "conversations":[]});
        assert_eq!(
            observe_watch_cursor(Some(&old), &response)["action"],
            "invalidate_all"
        );
        let mut targets = broker.invalidate_targets(None);
        targets.sort_unstable();
        assert_eq!(targets, vec![10, 11, 20]);
        broker.unsubscribe(10);
        assert_eq!(
            broker.subscribe("7", "c1", "owner:7", "browser", 1, 12),
            (true, None)
        );
        assert_eq!(broker.wake_targets("7", "c1", Some(1)), vec![11]);
        assert!(broker.wake_targets("7", "c1", Some(1)).is_empty());
        assert_eq!(broker.wake_targets("8", "c1", Some(10)), vec![20]);
    }

    #[test]
    fn scoped_invalidation_rearms_only_the_named_owner_and_conversation() {
        let mut broker = BrokerState::new(4);
        for (owner, conversation, id) in [("7", "c1", 10), ("7", "c2", 11), ("8", "c1", 12)] {
            broker.subscribe(owner, conversation, owner, "", 0, id);
            assert_eq!(broker.wake_targets(owner, conversation, Some(12)), vec![id]);
        }
        // A sequence-free wake is a hint to read, without a reset boundary.
        assert_eq!(broker.wake_targets("7", "c1", None), vec![10]);
        assert!(broker.wake_targets("7", "c1", Some(12)).is_empty());
        let scopes = [
            json!({"userId":7, "conversationId":"c1"}),
            json!({"userId":"7", "conversationId":"c1"}),
        ];
        assert_eq!(broker.invalidate_targets(Some(&scopes)), vec![10]);
        assert_eq!(broker.wake_targets("7", "c1", Some(2)), vec![10]);
        assert!(broker.wake_targets("7", "c1", Some(1)).is_empty());
        assert!(broker.wake_targets("7", "c2", Some(12)).is_empty());
        assert!(broker.wake_targets("8", "c1", Some(12)).is_empty());
        assert_eq!(broker.wake_targets("7", "c1", Some(3)), vec![10]);
    }

    #[test]
    fn broker_state_routes_wakes_invalidations_and_snapshot() {
        let mut b = BrokerState::new(4);
        assert_eq!(
            b.subscribe("1", "c1", "owner:1", "cli-a", 1, 10),
            (false, None)
        );
        assert_eq!(
            b.subscribe("1", "c1", "owner:1", "cli-a", 0, 11),
            (true, None)
        );
        assert_eq!(b.subscribe("1", "c1", "owner:1", "", 0, 12), (false, None));
        assert_eq!(b.wake_targets("1", "c1", Some(5)), vec![10, 12]);
        assert!(b.wake_targets("1", "c1", Some(5)).is_empty());
        assert_eq!(b.wake_targets("1", "c1", Some(6)), vec![10, 12]);
        assert_eq!(
            b.invalidate_targets(Some(&[json!({"userId": 1, "conversationId": "c1"})])),
            vec![10, 12]
        );
        let snap = b.snapshot();
        assert_eq!(snap["active"], 2);
        assert_eq!(snap["owned"], 1);
        assert_eq!(snap["legacy"], 1);
        b.unsubscribe(10);
        b.unsubscribe(12);
        assert_eq!(b.snapshot()["active"], 0);
        assert_eq!(b.snapshot()["scopes"], 0);
        let q = build_repo_query_payload("turn.sync.snapshot", json!({"conversation_id": "c1", "user_id": 1, "turn_limit": 20, "include_artifact_hint": true, "max_projection_bytes": 0}).as_object().unwrap()).unwrap();
        assert_eq!(q["turn_limit"], 20);
        assert!(q.get("max_projection_bytes").is_none());
    }

    #[test]
    fn resync_accepts_integer_and_string_user_id_and_fails_closed_on_invalid_owner() {
        let mut b = BrokerState::new(4);
        b.resync(&[
            json!({"subId": 1, "userId": 42, "conversationId": "c1", "principalKey": "owner:42", "streamClientId": "cli-1", "streamGeneration": 1}),
            json!({"subId": 2, "userId": "7", "conversationId": "c2", "principalKey": "owner:7", "streamClientId": "", "streamGeneration": 0}),
            json!({"subId": 3, "userId": 0, "conversationId": "c3"}),
            json!({"subId": 4, "userId": -1, "conversationId": "c4"}),
            json!({"subId": 5, "userId": "", "conversationId": "c5"}),
            json!({"subId": 6, "conversationId": "c6"}),
        ]);
        assert_eq!(b.snapshot()["active"], 2);
        assert_eq!(b.wake_targets("42", "c1", Some(1)), vec![1]);
        assert_eq!(b.wake_targets("7", "c2", Some(1)), vec![2]);
        assert!(b.wake_targets("0", "c3", Some(1)).is_empty());
        assert!(b.wake_targets("", "c5", Some(1)).is_empty());
    }
}
