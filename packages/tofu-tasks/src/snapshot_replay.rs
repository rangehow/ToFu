//! Incremental request snapshot delta and context-lineage reconstruction.

use std::collections::HashMap;

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::util::as_strict_int;
use crate::wire_inspector::canonical_json;

const SNAPSHOT_TYPE: &str = "messages_snapshot";
const WIRE_PROJECTION_TYPE: &str = "tool_wire_projection";
const DELTA_MARKER: &str = "prefixLen";
const SNAPSHOT_DELTA_VERSION_MARKER: &str = "snapshotDeltaVersion";
const SNAPSHOT_DELTA_VERSION: i64 = 2;

fn as_i64_loose(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        Some(Value::Bool(b)) => i64::from(*b),
        _ => 0,
    }
}

fn short_content_hash(val: &Value) -> String {
    let canon = canonical_json(val);
    let digest = Sha256::digest(canon.as_bytes());
    hex::encode(&digest[..8])
}

#[cfg(test)]
fn short_list_prefix_hash(items: &[Value], k: usize) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"[");
    for (idx, item) in items.iter().take(k).enumerate() {
        if idx > 0 {
            hasher.update(b",");
        }
        hasher.update(canonical_json(item).as_bytes());
    }
    hasher.update(b"]");
    let digest = hasher.finalize();
    hex::encode(&digest[..8])
}

/// Baseline message/source vector paired with lazily materialized rolling SHA-256
/// prefix states so repeated delta rounds verify prefixes in amortized O(delta)
/// time instead of re-canonicalizing and hashing `0..k` every round.
#[derive(Clone, Default)]
struct HashedBaseline {
    items: Vec<Value>,
    prefix_states: Vec<Sha256>,
}

impl HashedBaseline {
    fn from_items(items: Vec<Value>) -> Self {
        Self {
            items,
            prefix_states: Vec::new(),
        }
    }

    fn len(&self) -> usize {
        self.items.len()
    }

    fn prefix_hash(&mut self, k: usize) -> String {
        let target = k.min(self.items.len());
        if self.prefix_states.is_empty() {
            let mut root = Sha256::new();
            root.update(b"[");
            self.prefix_states.push(root);
        }
        while self.prefix_states.len() <= target {
            let idx = self.prefix_states.len() - 1;
            let mut next = self.prefix_states[idx].clone();
            if idx > 0 {
                next.update(b",");
            }
            next.update(canonical_json(&self.items[idx]).as_bytes());
            self.prefix_states.push(next);
        }
        let mut finalized = self.prefix_states[target].clone();
        finalized.update(b"]");
        let digest = finalized.finalize();
        hex::encode(&digest[..8])
    }

    fn apply_delta_in_place(&mut self, prefix_len: usize, tail: Vec<Value>) {
        self.items.truncate(prefix_len);
        if self.prefix_states.len() > prefix_len + 1 {
            self.prefix_states.truncate(prefix_len + 1);
        }
        self.items.extend(tail);
    }
}

fn restore_lineage_core(
    trace: &Map<String, Value>,
    base_sources: &mut HashedBaseline,
) -> Map<String, Value> {
    let count = base_sources.len();
    let prefix_strict = as_strict_int(trace.get("prefixLen"));
    let version_ok = as_strict_int(trace.get("sourceDeltaVersion")) == Some(1);

    let mut reason = String::new();
    if !version_ok {
        reason = "unsupported context source delta version".to_string();
    } else if prefix_strict.is_none_or(|p| p < 0 || (p as usize) > count) {
        reason = "context source baseline missing or invalid".to_string();
    }
    let kept = match prefix_strict {
        Some(p) => p.clamp(0, count as i64) as usize,
        None => 0,
    };
    if reason.is_empty() {
        let actual_hash = base_sources.prefix_hash(kept);
        let expected_hash = trace.get("prefixHash").and_then(Value::as_str);
        if expected_hash != Some(actual_hash.as_str()) {
            reason = "context source prefix hash mismatch".to_string();
        }
    }
    let tail_val = trace.get("newSources");
    let tail: Vec<Value> = match tail_val {
        None => Vec::new(),
        Some(Value::Array(arr)) if arr.iter().all(Value::is_object) => arr.clone(),
        _ => {
            if reason.is_empty() {
                reason = "invalid context source tail".to_string();
            }
            Vec::new()
        }
    };
    base_sources.apply_delta_in_place(kept, tail);

    if reason.is_empty() {
        let expected_count = as_strict_int(trace.get("sourceCount"));
        if expected_count != Some(base_sources.len() as i64) {
            reason = "context source count mismatch".to_string();
        }
    }

    let mut header = Map::new();
    for (k, v) in trace {
        if !matches!(
            k.as_str(),
            "sourceDeltaVersion" | "prefixLen" | "prefixHash" | "sourceCount" | "newSources"
        ) {
            header.insert(k.clone(), v.clone());
        }
    }
    if !reason.is_empty() {
        header.insert("degraded".into(), json!(true));
        header.insert("degradedReason".into(), json!(reason));
    }
    header
}

#[derive(Hash, PartialEq, Eq, Clone)]
enum SnapshotKey {
    V2(String),
    V1(String, String),
}

fn snapshot_key(payload: &Map<String, Value>) -> SnapshotKey {
    let turn = payload
        .get("turn")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if as_strict_int(payload.get(SNAPSHOT_DELTA_VERSION_MARKER)) == Some(SNAPSHOT_DELTA_VERSION) {
        SnapshotKey::V2(turn)
    } else {
        let kind = payload
            .get("kind")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("request")
            .to_string();
        SnapshotKey::V1(turn, kind)
    }
}

fn lineage_key(payload: &Map<String, Value>, event_type: &str) -> (String, String, String) {
    let turn = payload
        .get("turn")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let stage = payload
        .get("contextLineage")
        .and_then(Value::as_object)
        .and_then(|t| t.get("stage"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    (turn, event_type.to_string(), stage)
}

fn format_py_repr(v: &Value) -> String {
    match v {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::String(s) => format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'")),
        other => other.to_string(),
    }
}

/// Reconstructs stored request snapshots and their context lineage in event order.
#[derive(Default)]
pub struct SnapshotRebuilder {
    tools_by_hash: HashMap<String, Value>,
    baselines: HashMap<SnapshotKey, HashedBaseline>,
    source_baselines: HashMap<(String, String, String), HashedBaseline>,
}

impl SnapshotRebuilder {
    fn resolve_lineage(
        &mut self,
        payload: &Map<String, Value>,
        event_type: &str,
    ) -> Option<Map<String, Value>> {
        let trace = payload.get("contextLineage").and_then(Value::as_object)?;
        let key = lineage_key(payload, event_type);
        let (mut header, sources) = if trace.contains_key("sourceDeltaVersion") {
            let mut base = self.source_baselines.remove(&key).unwrap_or_default();
            let hdr = restore_lineage_core(trace, &mut base);
            let sources = base.items.clone();
            if hdr.get("degraded") != Some(&Value::Bool(true)) {
                self.source_baselines.insert(key, base);
            }
            (hdr, sources)
        } else {
            let srcs = trace.get("sources").and_then(Value::as_array)?;
            let mut hdr = Map::new();
            for (k, v) in trace {
                if k != "sources" {
                    hdr.insert(k.clone(), v.clone());
                }
            }
            let sources = srcs.clone();
            if hdr.get("degraded") == Some(&Value::Bool(true)) {
                self.source_baselines.remove(&key);
            } else {
                self.source_baselines
                    .insert(key, HashedBaseline::from_items(sources.clone()));
            }
            (hdr, sources)
        };
        header.insert("sources".into(), Value::Array(sources));
        Some(header)
    }

    pub fn rebuild(
        &mut self,
        event_type: &str,
        payload_obj: &Map<String, Value>,
    ) -> Option<Map<String, Value>> {
        if event_type == WIRE_PROJECTION_TYPE
            && payload_obj
                .get("contextLineage")
                .is_some_and(Value::is_object)
        {
            let lineage = self.resolve_lineage(payload_obj, event_type);
            let mut full = payload_obj.clone();
            if let Some(cl) = lineage {
                full.insert("contextLineage".into(), Value::Object(cl));
            }
            return Some(full);
        }

        if event_type != SNAPSHOT_TYPE {
            return None;
        }

        if payload_obj.contains_key("toolsRef") || payload_obj.contains_key("deltaFormat") {
            let key = snapshot_key(payload_obj);
            let turn = payload_obj
                .get("turn")
                .and_then(Value::as_str)
                .unwrap_or_default();
            self.baselines.remove(&key);
            self.baselines.remove(&SnapshotKey::V2(turn.to_owned()));
            let mut unavailable = payload_obj.clone();
            unavailable.insert("degraded".into(), json!(true));
            unavailable.insert(
                "degradedReason".into(),
                json!("Unsupported snapshot reference or delta format"),
            );
            return Some(unavailable);
        }

        let lineage = self.resolve_lineage(payload_obj, event_type);
        if let Some(tools_val) = payload_obj.get("tools") {
            if tools_val.is_array() {
                let th = payload_obj
                    .get("toolsHash")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .unwrap_or_else(|| short_content_hash(tools_val));
                self.tools_by_hash.insert(th, tools_val.clone());
            }
        }

        let key = snapshot_key(payload_obj);
        let turn = payload_obj
            .get("turn")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();

        if !payload_obj.contains_key(DELTA_MARKER) {
            let mut full = payload_obj.clone();
            let messages = full
                .get("messages")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let modern_key = SnapshotKey::V2(turn);
            if full.get("degraded") == Some(&Value::Bool(true)) {
                self.baselines.remove(&key);
                self.baselines.remove(&modern_key);
            } else if key == modern_key {
                self.baselines
                    .insert(key, HashedBaseline::from_items(messages));
            } else {
                let baseline = HashedBaseline::from_items(messages);
                self.baselines.insert(key, baseline.clone());
                self.baselines.insert(modern_key, baseline);
            }
            if let Some(cl) = lineage {
                full.insert("contextLineage".into(), Value::Object(cl));
            }
            return Some(full);
        }

        let mut base = self.baselines.remove(&key).unwrap_or_default();
        let base_count = base.len();
        let mut k = as_i64_loose(payload_obj.get("prefixLen"));
        let mut full = Map::new();
        for (name, value) in payload_obj {
            if !matches!(
                name.as_str(),
                "prefixLen"
                    | "prefixHash"
                    | "newMessages"
                    | "toolsHash"
                    | "messageCount"
                    | "tools"
                    | SNAPSHOT_DELTA_VERSION_MARKER
            ) {
                if name == "contextLineage" && lineage.is_some() {
                    continue;
                }
                full.insert(name.clone(), value.clone());
            }
        }
        let mut reason = String::new();
        let version = payload_obj.get(SNAPSHOT_DELTA_VERSION_MARKER);
        if let Some(v) = version {
            if !v.is_null() && as_strict_int(Some(v)) != Some(SNAPSHOT_DELTA_VERSION) {
                reason = format!("unsupported snapshot delta version {}", format_py_repr(v));
            }
        }
        if reason.is_empty() && k < 0 {
            reason =
                format!("invalid negative prefixLen {k} (baseline has {base_count} message(s))");
        } else if reason.is_empty() && k > (base_count as i64) {
            reason = format!(
                "baseline has {base_count} message(s) but this round claims a {k}-message shared prefix (baseline row missing or pruned)"
            );
            k = base_count as i64;
        }
        let prefix_length = if k < 0 {
            0
        } else {
            (k as usize).min(base_count)
        };
        if reason.is_empty() {
            if let Some(expected_hash) = payload_obj
                .get("prefixHash")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                let actual_hash = base.prefix_hash(prefix_length);
                if actual_hash != expected_hash {
                    reason = "prefix hash mismatch — the baseline this round was recorded against is not the one reconstructed here".to_string();
                }
            }
        }
        let mut tail = payload_obj.get("newMessages");
        if tail.is_none() && version.is_none_or(Value::is_null) {
            tail = payload_obj
                .get("deltaMessages")
                .or_else(|| payload_obj.get("messages"));
        }
        let tail = tail.and_then(Value::as_array).cloned().unwrap_or_default();
        base.apply_delta_in_place(prefix_length, tail);

        if reason.is_empty() {
            if let Some(expected) = as_strict_int(payload_obj.get("messageCount")) {
                if (base.len() as i64) != expected {
                    reason = format!(
                        "rebuilt {} message(s) but the row recorded {expected}",
                        base.len()
                    );
                }
            }
        }
        let messages_verified =
            reason.is_empty() && payload_obj.get("degraded") != Some(&Value::Bool(true));
        if let Some(inline_tools) = payload_obj.get("tools").filter(|value| value.is_array()) {
            full.insert("tools".into(), inline_tools.clone());
        } else if let Some(hash) = payload_obj
            .get("toolsHash")
            .and_then(Value::as_str)
            .filter(|hash| !hash.is_empty())
        {
            if let Some(saved_tools) = self.tools_by_hash.get(hash) {
                full.insert("tools".into(), saved_tools.clone());
            } else {
                full.insert("tools".into(), json!([]));
                if reason.is_empty() {
                    reason = format!("the row carrying tools hash {hash} is missing");
                }
            }
        }
        if !reason.is_empty() {
            full.insert("degraded".into(), json!(true));
            full.insert("degradedReason".into(), json!(reason));
        }
        let legacy = version.is_none_or(Value::is_null);
        let returned_messages = if messages_verified {
            let out_msgs = base.items.clone();
            if legacy {
                let modern_key = SnapshotKey::V2(turn);
                if key != modern_key {
                    self.baselines.insert(modern_key, base.clone());
                }
            }
            self.baselines.insert(key, base);
            out_msgs
        } else {
            if legacy {
                self.baselines.remove(&SnapshotKey::V2(turn));
            }
            base.items
        };
        full.insert("messages".into(), Value::Array(returned_messages));
        if let Some(cl) = lineage {
            full.insert("contextLineage".into(), Value::Object(cl));
        }
        Some(full)
    }
}

/// Fold the existing request snapshot format for the conversation wire feed.
#[derive(Default)]
pub struct WireSnapshots {
    rebuilder: Option<SnapshotRebuilder>,
    messages: Option<Vec<Value>>,
    incomplete: bool,
}

impl WireSnapshots {
    pub fn observe(&mut self, event: Value) {
        let Some(payload_obj) = event.as_object() else {
            return;
        };
        let event_type = payload_obj
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("");
        let is_snapshot = event_type == SNAPSHOT_TYPE;
        let replay = self
            .rebuilder
            .get_or_insert_with(SnapshotRebuilder::default);
        if let Some(mut frame) = replay.rebuild(event_type, payload_obj) {
            if is_snapshot {
                self.incomplete = frame.get("degraded") == Some(&Value::Bool(true));
                self.messages = match frame.remove("messages") {
                    Some(Value::Array(messages)) => Some(messages),
                    _ => None,
                };
            }
        }
    }

    pub fn finish(self) -> (Option<Vec<Value>>, bool) {
        (self.messages, self.incomplete)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_snapshot_rejects_dependent_deltas_and_recovers_from_full_snapshot() {
        let mut replay = SnapshotRebuilder::default();
        let message = json!({"role": "user", "content": "initial"});
        let initial = json!({"turn": "t1", "kind": "request", "messages": [message]});
        assert_eq!(
            replay
                .rebuild(SNAPSHOT_TYPE, initial.as_object().unwrap())
                .unwrap()["messages"],
            initial["messages"],
        );

        let corrupt = json!({
            "turn": "t1", "kind": "request", "snapshotDeltaVersion": 2,
            "prefixLen": 1, "prefixHash": "incorrect", "messageCount": 1, "newMessages": [],
        });
        assert_eq!(
            replay
                .rebuild(SNAPSHOT_TYPE, corrupt.as_object().unwrap())
                .unwrap()["degraded"],
            true,
        );
        let dependent = json!({
            "turn": "t1", "kind": "request", "snapshotDeltaVersion": 2,
            "prefixLen": 1, "messageCount": 1, "newMessages": [],
        });
        assert_eq!(
            replay
                .rebuild(SNAPSHOT_TYPE, dependent.as_object().unwrap())
                .unwrap()["degraded"],
            true,
        );

        let complete = json!({
            "turn": "t1", "kind": "request", "messages": [{"role": "user", "content": "replacement"}],
        });
        replay
            .rebuild(SNAPSHOT_TYPE, complete.as_object().unwrap())
            .unwrap();
        let recovered = replay
            .rebuild(SNAPSHOT_TYPE, dependent.as_object().unwrap())
            .unwrap();
        assert_eq!(recovered["messages"], complete["messages"]);
        assert!(!recovered.contains_key("degraded"));
    }

    #[test]
    fn wire_snapshots_reconstruct_delta_and_tools() {
        let m0 = json!({"role": "user", "content": "hi"});
        let m1 = json!({"role": "assistant", "content": "hello"});
        let ph = short_list_prefix_hash(std::slice::from_ref(&m0), 1);
        let tools = json!([{"name": "read_files"}]);
        let th = short_content_hash(&tools);

        let mut wire = WireSnapshots::default();
        wire.observe(json!({
            "type": "messages_snapshot",
            "turn": "t1",
            "roundNum": 1,
            "messages": [m0.clone()],
            "tools": tools,
            "toolsHash": th,
        }));
        wire.observe(json!({
            "type": "messages_snapshot",
            "turn": "t1",
            "roundNum": 2,
            "snapshotDeltaVersion": 2,
            "prefixLen": 1,
            "prefixHash": ph,
            "messageCount": 2,
            "newMessages": [m1.clone()],
            "toolsHash": th,
        }));
        let (messages, incomplete) = wire.finish();
        assert!(!incomplete);
        assert_eq!(messages, Some(vec![m0, m1]));
    }

    #[test]
    fn rejects_unsupported_formats_corrupt_deltas_missing_tools_and_restores_lineage() {
        let mut replay = SnapshotRebuilder::default();
        // Non-snapshot event returns None.
        assert_eq!(replay.rebuild("other_event", &Map::new()), None);

        // Establish baseline with two messages and context lineage sources.
        let m0 = json!({"role": "user", "content": "u0"});
        let m1 = json!({"role": "assistant", "content": "a0"});
        let s0 = json!({"id": "src-0", "kind": "file"});
        let s1 = json!({"id": "src-1", "kind": "memory"});
        let full = json!({
            "turn": "t1",
            "messages": [m0.clone(), m1.clone()],
            "contextLineage": {"stage": "pre", "sources": [s0.clone()]}
        });
        let r0 = replay
            .rebuild(SNAPSHOT_TYPE, full.as_object().unwrap())
            .unwrap();
        assert_eq!(r0["contextLineage"]["sources"], json!([s0.clone()]));

        // Valid context lineage delta v1 appends s1.
        let lph = short_list_prefix_hash(std::slice::from_ref(&s0), 1);
        let wire_proj = json!({
            "turn": "t1",
            "contextLineage": {
                "stage": "pre",
                "sourceDeltaVersion": 1,
                "prefixLen": 0,
                "prefixHash": short_list_prefix_hash(&[], 0),
                "sourceCount": 1,
                "newSources": [s0.clone()]
            }
        });
        let wp = replay
            .rebuild(WIRE_PROJECTION_TYPE, wire_proj.as_object().unwrap())
            .unwrap();
        assert_eq!(wp["contextLineage"]["sources"], json!([s0.clone()]));
        assert!(!wp["contextLineage"]
            .as_object()
            .unwrap()
            .contains_key("degraded"));

        // Corrupt lineage deltas fail with specific degradedReason.
        for (mut cl, expected_reason) in [
            (
                json!({"stage": "pre", "sourceDeltaVersion": 99, "prefixLen": 0, "sourceCount": 0}),
                "unsupported context source delta version",
            ),
            (
                json!({"stage": "pre", "sourceDeltaVersion": 1, "prefixLen": 5, "sourceCount": 5}),
                "context source baseline missing or invalid",
            ),
            (
                json!({"stage": "pre", "sourceDeltaVersion": 1, "prefixLen": 1, "prefixHash": "bad", "sourceCount": 1}),
                "context source prefix hash mismatch",
            ),
            (
                json!({"stage": "pre", "sourceDeltaVersion": 1, "prefixLen": 1, "prefixHash": lph, "newSources": ["not-obj"], "sourceCount": 2}),
                "invalid context source tail",
            ),
            (
                json!({"stage": "pre", "sourceDeltaVersion": 1, "prefixLen": 1, "prefixHash": lph, "newSources": [s1.clone()], "sourceCount": 99}),
                "context source count mismatch",
            ),
        ] {
            // Re-seed clean source baseline before each negative check.
            replay
                .rebuild(
                    WIRE_PROJECTION_TYPE,
                    json!({"turn": "t1", "contextLineage": {"stage": "pre", "sources": [s0.clone()]}})
                        .as_object()
                        .unwrap(),
                )
                .unwrap();
            let out = replay
                .rebuild(
                    WIRE_PROJECTION_TYPE,
                    json!({"turn": "t1", "contextLineage": cl.take()})
                        .as_object()
                        .unwrap(),
                )
                .unwrap();
            assert_eq!(out["contextLineage"]["degraded"], true);
            assert_eq!(out["contextLineage"]["degradedReason"], expected_reason);
        }

        // Unsupported snapshotDeltaVersion, prefixLen > base, messageCount mismatch, missing toolsHash, toolsRef.
        let reseed = |r: &mut SnapshotRebuilder| {
            r.rebuild(SNAPSHOT_TYPE, full.as_object().unwrap()).unwrap();
        };

        reseed(&mut replay);
        let bad_ver = replay
            .rebuild(
                SNAPSHOT_TYPE,
                json!({"turn": "t1", "snapshotDeltaVersion": 99, "prefixLen": 1, "newMessages": []})
                    .as_object()
                    .unwrap(),
            )
            .unwrap();
        assert_eq!(bad_ver["degraded"], true);
        assert!(bad_ver["degradedReason"]
            .as_str()
            .unwrap()
            .contains("unsupported snapshot delta version 99"));

        reseed(&mut replay);
        let over_prefix = replay
            .rebuild(
                SNAPSHOT_TYPE,
                json!({"turn": "t1", "snapshotDeltaVersion": 2, "prefixLen": 10, "newMessages": []})
                    .as_object()
                    .unwrap(),
            )
            .unwrap();
        assert_eq!(over_prefix["degraded"], true);
        assert!(over_prefix["degradedReason"]
            .as_str()
            .unwrap()
            .contains("claims a 10-message shared prefix"));

        reseed(&mut replay);
        let bad_count = replay
            .rebuild(
                SNAPSHOT_TYPE,
                json!({
                    "turn": "t1",
                    "snapshotDeltaVersion": 2,
                    "prefixLen": 2,
                    "prefixHash": short_list_prefix_hash(&[m0.clone(), m1.clone()], 2),
                    "messageCount": 5,
                    "newMessages": []
                })
                .as_object()
                .unwrap(),
            )
            .unwrap();
        assert_eq!(bad_count["degraded"], true);
        assert_eq!(
            bad_count["degradedReason"],
            "rebuilt 2 message(s) but the row recorded 5"
        );

        reseed(&mut replay);
        let missing_tools = replay
            .rebuild(
                SNAPSHOT_TYPE,
                json!({
                    "turn": "t1",
                    "snapshotDeltaVersion": 2,
                    "prefixLen": 1,
                    "prefixHash": short_list_prefix_hash(std::slice::from_ref(&m0), 1),
                    "messageCount": 1,
                    "newMessages": [],
                    "toolsHash": "deadbeef00000000"
                })
                .as_object()
                .unwrap(),
            )
            .unwrap();
        assert_eq!(missing_tools["degraded"], true);
        assert_eq!(missing_tools["tools"], json!([]));
        assert_eq!(
            missing_tools["degradedReason"],
            "the row carrying tools hash deadbeef00000000 is missing"
        );

        reseed(&mut replay);
        let ref_degraded = replay
            .rebuild(
                SNAPSHOT_TYPE,
                json!({"turn": "t1", "toolsRef": "ext://1"})
                    .as_object()
                    .unwrap(),
            )
            .unwrap();
        assert_eq!(ref_degraded["degraded"], true);
        assert_eq!(
            ref_degraded["degradedReason"],
            "Unsupported snapshot reference or delta format"
        );

        // Legacy v1 delta with deltaMessages recovers and advances baseline.
        reseed(&mut replay);
        let legacy = replay
            .rebuild(
                SNAPSHOT_TYPE,
                json!({
                    "turn": "t1",
                    "prefixLen": 1,
                    "deltaMessages": [{"role": "assistant", "content": "v1-reply"}]
                })
                .as_object()
                .unwrap(),
            )
            .unwrap();
        assert!(!legacy.contains_key("degraded"));
        assert_eq!(
            legacy["messages"],
            json!([m0, {"role": "assistant", "content": "v1-reply"}])
        );
    }

    #[test]
    fn rolling_prefix_hash_matches_reference_across_truncation_and_append() {
        let mut baseline = HashedBaseline::default();
        assert_eq!(baseline.prefix_hash(0), short_list_prefix_hash(&[], 0));

        let m0 = json!({"role": "user", "content": "first", "meta": {"b": 2, "a": 1}});
        let m1 = json!({"role": "assistant", "content": "second"});
        let m2 = json!({"role": "tool", "content": "third"});
        let m3 = json!({"role": "assistant", "content": "rewound"});

        baseline.apply_delta_in_place(0, vec![m0.clone(), m1.clone()]);
        for k in 0..=2 {
            assert_eq!(
                baseline.prefix_hash(k),
                short_list_prefix_hash(&baseline.items, k)
            );
        }
        baseline.apply_delta_in_place(2, vec![m2.clone()]);
        assert_eq!(
            baseline.prefix_hash(3),
            short_list_prefix_hash(&[m0.clone(), m1.clone(), m2.clone()], 3)
        );
        // Truncate prefix back to 1 (simulating compaction/rewind) and append a new tail.
        baseline.apply_delta_in_place(1, vec![m3.clone()]);
        for k in 0..=2 {
            assert_eq!(
                baseline.prefix_hash(k),
                short_list_prefix_hash(&[m0.clone(), m3.clone()], k)
            );
        }
    }

    #[test]
    fn bench_snapshot_replay() {
        use std::time::Instant;

        let n_rounds = 100usize;
        let payload_2kb = "tool output trace line alpha=1 beta=2 gamma=3\n".repeat(45);
        let mut frames: Vec<Map<String, Value>> = Vec::with_capacity(n_rounds + 1);
        let mut all_msgs: Vec<Value> = Vec::with_capacity(n_rounds * 2 + 2);
        let init_user = json!({"role": "user", "content": "Run the multi-round analysis"});
        all_msgs.push(init_user.clone());
        frames.push(
            json!({
                "turn": "t-bench",
                "roundNum": 0,
                "messages": [init_user],
            })
            .as_object()
            .unwrap()
            .clone(),
        );
        for r in 0..n_rounds {
            let prefix_len = all_msgs.len();
            let prefix_hash = short_list_prefix_hash(&all_msgs, prefix_len);
            let a_msg = json!({
                "role": "assistant",
                "content": format!("Round {r} calling tool"),
                "tool_calls": [{"id": format!("c_{r}"), "type": "function", "function": {"name": "read_files", "arguments": "{\"path\":\"a.rs\"}"}}]
            });
            let t_msg = json!({
                "role": "tool",
                "tool_call_id": format!("c_{r}"),
                "content": format!("r={r}\n{payload_2kb}"),
            });
            all_msgs.push(a_msg.clone());
            all_msgs.push(t_msg.clone());
            frames.push(
                json!({
                    "turn": "t-bench",
                    "roundNum": r + 1,
                    "snapshotDeltaVersion": 2,
                    "prefixLen": prefix_len,
                    "prefixHash": prefix_hash,
                    "messageCount": all_msgs.len(),
                    "newMessages": [a_msg, t_msg],
                })
                .as_object()
                .unwrap()
                .clone(),
            );
        }

        let t0 = Instant::now();
        let mut rebuilder = SnapshotRebuilder::default();
        let mut last_count = 0usize;
        for frame in &frames {
            let out = rebuilder.rebuild(SNAPSHOT_TYPE, frame).unwrap();
            assert!(
                !out.contains_key("degraded"),
                "unexpected degraded: {out:?}"
            );
            last_count = out["messages"].as_array().unwrap().len();
        }
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1_000.0;
        assert_eq!(last_count, all_msgs.len());

        let report = json!({
            "suite": "tofu-tasks",
            "bench": "snapshot_replay",
            "delta_rounds": n_rounds,
            "final_messages": last_count,
            "total_ms": (elapsed_ms * 100.0).round() / 100.0,
        });
        println!("TOFU_BENCH_JSON:{report}");
    }

    #[test]
    fn negative_prefix_len_marks_snapshot_degraded_without_underflow() {
        let mut rebuilder = SnapshotRebuilder::default();
        let base = json!({
            "turn": "t-neg",
            "roundNum": 0,
            "messages": [
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": "hello"}
            ]
        });
        assert!(rebuilder
            .rebuild(SNAPSHOT_TYPE, base.as_object().unwrap())
            .is_some());

        for bad_k in [-1i64, i64::MIN] {
            let delta = json!({
                "turn": "t-neg",
                "roundNum": 1,
                "snapshotDeltaVersion": 2,
                "prefixLen": bad_k,
                "newMessages": [{"role": "user", "content": "next"}]
            });
            let rebuilt = rebuilder
                .rebuild(SNAPSHOT_TYPE, delta.as_object().unwrap())
                .expect("rebuilt snapshot");
            assert_eq!(rebuilt.get("degraded"), Some(&json!(true)));
            assert!(
                rebuilt
                    .get("degradedReason")
                    .and_then(Value::as_str)
                    .is_some_and(|r| r.contains("negative prefixLen")),
                "expected negative prefixLen degradedReason for {bad_k}: {rebuilt:?}"
            );
            assert_eq!(rebuilt["messages"].as_array().unwrap().len(), 1);
        }
    }

    #[test]
    fn degraded_context_lineage_delta_keeps_source_baseline_cleared() {
        let mut rebuilder = SnapshotRebuilder::default();
        let initial = json!({
            "turn": "t-lin",
            "contextLineage": {
                "stage": "compile",
                "sources": [{"id": "s1", "kind": "system"}]
            }
        });
        let first = rebuilder
            .rebuild(WIRE_PROJECTION_TYPE, initial.as_object().unwrap())
            .expect("initial lineage");
        assert!(first["contextLineage"].get("degraded").is_none());

        // Malformed delta (wrong prefixHash) must degrade AND keep source_baselines cleared.
        let bad_delta = json!({
            "turn": "t-lin",
            "contextLineage": {
                "stage": "compile",
                "sourceDeltaVersion": 1,
                "prefixLen": 1,
                "prefixHash": "0000000000000000",
                "sourceCount": 2,
                "newSources": [{"id": "poison", "kind": "injected"}]
            }
        });
        let degraded = rebuilder
            .rebuild(WIRE_PROJECTION_TYPE, bad_delta.as_object().unwrap())
            .expect("degraded lineage");
        assert_eq!(degraded["contextLineage"]["degraded"], json!(true));

        // A subsequent delta referencing prefixLen=2 against the poisoned baseline
        // must fail cleanly as missing baseline rather than accepting the poison.
        let poisoned_items = vec![
            json!({"id": "s1", "kind": "system"}),
            json!({"id": "poison", "kind": "injected"}),
        ];
        let poisoned_hash = short_list_prefix_hash(&poisoned_items, 2);
        let follow_up = json!({
            "turn": "t-lin",
            "contextLineage": {
                "stage": "compile",
                "sourceDeltaVersion": 1,
                "prefixLen": 2,
                "prefixHash": poisoned_hash,
                "sourceCount": 3,
                "newSources": [{"id": "s3", "kind": "user"}]
            }
        });
        let second = rebuilder
            .rebuild(WIRE_PROJECTION_TYPE, follow_up.as_object().unwrap())
            .expect("follow-up lineage");
        assert_eq!(second["contextLineage"]["degraded"], json!(true));
        assert_eq!(
            second["contextLineage"]["degradedReason"],
            json!("context source baseline missing or invalid")
        );
    }
}
