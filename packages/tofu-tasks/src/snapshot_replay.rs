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
    let digest = hex::encode(Sha256::digest(canon.as_bytes()));
    digest[..16].to_string()
}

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
    let digest = hex::encode(hasher.finalize());
    digest[..16].to_string()
}

fn restore_lineage_core(
    trace: &Map<String, Value>,
    base_sources: Option<&[Value]>,
) -> (Map<String, Value>, Vec<Value>) {
    let count = base_sources.map_or(0, <[Value]>::len);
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
        let base_slice = base_sources.unwrap_or(&[]);
        let actual_hash = short_list_prefix_hash(base_slice, kept);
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
    let mut restored: Vec<Value> = Vec::with_capacity(kept + tail.len());
    if let Some(base_slice) = base_sources {
        restored.extend_from_slice(&base_slice[..kept]);
    }
    restored.extend(tail);

    if reason.is_empty() {
        let expected_count = as_strict_int(trace.get("sourceCount"));
        if expected_count != Some(restored.len() as i64) {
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
    (header, restored)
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
    baselines: HashMap<SnapshotKey, Vec<Value>>,
    source_baselines: HashMap<(String, String, String), Vec<Value>>,
}

impl SnapshotRebuilder {
    fn apply_lineage(
        &mut self,
        payload: &Map<String, Value>,
        event_type: &str,
    ) -> (Map<String, Value>, Option<Vec<Value>>) {
        let Some(trace) = payload.get("contextLineage").and_then(Value::as_object) else {
            return (payload.clone(), None);
        };
        let key = lineage_key(payload, event_type);
        let (header, sources) = if trace.contains_key("sourceDeltaVersion") {
            let base = self.source_baselines.get(&key).map(Vec::as_slice);
            restore_lineage_core(trace, base)
        } else if let Some(srcs) = trace.get("sources").and_then(Value::as_array) {
            let mut hdr = Map::new();
            for (k, v) in trace {
                if k != "sources" {
                    hdr.insert(k.clone(), v.clone());
                }
            }
            (hdr, srcs.clone())
        } else {
            return (payload.clone(), None);
        };
        self.source_baselines.insert(key, sources.clone());
        let mut out = payload.clone();
        out.insert("contextLineage".into(), Value::Object(header));
        (out, Some(sources))
    }

    fn process_row(&mut self, row: &Value) -> Option<Value> {
        let row_obj = row.as_object()?;
        let payload_obj = row_obj.get("payload").and_then(Value::as_object)?;
        let event_type = payload_obj
            .get("type")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| row_obj.get("type").and_then(Value::as_str))
            .unwrap_or("");

        self.rebuild(event_type, payload_obj).map(Value::Object)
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
            let (mut full, sources) = self.apply_lineage(payload_obj, event_type);
            if let Some(srcs) = sources {
                if let Some(cl) = full
                    .get_mut("contextLineage")
                    .and_then(Value::as_object_mut)
                {
                    cl.insert("sources".into(), Value::Array(srcs));
                }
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

        let (payload, lineage_sources) = self.apply_lineage(payload_obj, event_type);
        if let Some(tools_val) = payload.get("tools") {
            if tools_val.is_array() {
                let th = payload
                    .get("toolsHash")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .unwrap_or_else(|| short_content_hash(tools_val));
                self.tools_by_hash.insert(th, tools_val.clone());
            }
        }

        let key = snapshot_key(&payload);
        let turn = payload
            .get("turn")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();

        if !payload.contains_key(DELTA_MARKER) {
            let mut full = payload.clone();
            let messages = full
                .get("messages")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let modern_key = SnapshotKey::V2(turn);
            if full.get("degraded") == Some(&Value::Bool(true)) {
                self.baselines.remove(&key);
                self.baselines.remove(&modern_key);
            } else {
                self.baselines.insert(key, messages.clone());
                self.baselines.insert(modern_key, messages);
            }
            if let Some(srcs) = lineage_sources {
                if let Some(cl) = full
                    .get_mut("contextLineage")
                    .and_then(Value::as_object_mut)
                {
                    cl.insert("sources".into(), Value::Array(srcs));
                }
            }
            return Some(full);
        }

        let base = self.baselines.get(&key).cloned().unwrap_or_default();
        let base_count = base.len();
        let mut k = as_i64_loose(payload.get("prefixLen"));
        let mut full = Map::new();
        for (name, value) in &payload {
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
                full.insert(name.clone(), value.clone());
            }
        }
        let mut reason = String::new();
        let version = payload.get(SNAPSHOT_DELTA_VERSION_MARKER);
        if let Some(v) = version {
            if !v.is_null() && as_strict_int(Some(v)) != Some(SNAPSHOT_DELTA_VERSION) {
                reason = format!("unsupported snapshot delta version {}", format_py_repr(v));
            }
        }
        if reason.is_empty() && k > (base_count as i64) {
            reason = format!(
                "baseline has {base_count} message(s) but this round claims a {k}-message shared prefix (baseline row missing or pruned)"
            );
            k = base_count as i64;
        }
        let prefix_length = if k < 0 {
            ((base_count as i64) + k).max(0) as usize
        } else {
            (k as usize).min(base_count)
        };
        if reason.is_empty() {
            if let Some(expected_hash) = payload
                .get("prefixHash")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                let actual_hash = short_list_prefix_hash(&base, prefix_length);
                if actual_hash != expected_hash {
                    reason = "prefix hash mismatch — the baseline this round was recorded against is not the one reconstructed here".to_string();
                }
            }
        }
        let mut tail = payload.get("newMessages");
        if tail.is_none() && version.is_none_or(Value::is_null) {
            tail = payload
                .get("deltaMessages")
                .or_else(|| payload.get("messages"));
        }
        let tail = tail.and_then(Value::as_array).cloned().unwrap_or_default();
        let mut history = Vec::with_capacity(prefix_length + tail.len());
        history.extend_from_slice(&base[..prefix_length]);
        history.extend(tail);

        if reason.is_empty() {
            if let Some(expected) = as_strict_int(payload.get("messageCount")) {
                if (history.len() as i64) != expected {
                    reason = format!(
                        "rebuilt {} message(s) but the row recorded {expected}",
                        history.len()
                    );
                }
            }
        }
        let messages_verified =
            reason.is_empty() && payload.get("degraded") != Some(&Value::Bool(true));
        if let Some(inline_tools) = payload.get("tools").filter(|value| value.is_array()) {
            full.insert("tools".into(), inline_tools.clone());
        } else if let Some(hash) = payload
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
        if messages_verified {
            self.baselines.insert(key, history.clone());
            if legacy {
                self.baselines
                    .insert(SnapshotKey::V2(turn), history.clone());
            }
        } else {
            self.baselines.remove(&key);
            if legacy {
                self.baselines.remove(&SnapshotKey::V2(turn));
            }
        }
        full.insert("messages".into(), Value::Array(history));
        if let Some(srcs) = lineage_sources {
            if let Some(cl) = full
                .get_mut("contextLineage")
                .and_then(Value::as_object_mut)
            {
                cl.insert("sources".into(), Value::Array(srcs));
            }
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
        let is_snapshot = event["type"] == SNAPSHOT_TYPE;
        let replay = self
            .rebuilder
            .get_or_insert_with(SnapshotRebuilder::default);
        if let Some(mut frame) = replay.process_row(&json!({"payload": event})) {
            if is_snapshot {
                self.incomplete = frame["degraded"] == true;
                self.messages = match frame["messages"].take() {
                    Value::Array(messages) => Some(messages),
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
}
