//! Pure-Rust Request Inspector folding, canonical JSON prefix comparison,
//! conversation wire feed builder, and task-list merger.
//!
//! Direct port of the pure domain engine in `lib/tasks_pkg/request_inspector.py`
//! and canonical JSON / shared-prefix utilities shared with `snapshot_delta.py`.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::error::{RpcError, RpcResult};

const SNAPSHOT: &str = "messages_snapshot";
const ROUND_USAGE: &str = "round_usage";
const WIRE_PROJECTION: &str = "tool_wire_projection";
const DELTA_MARKER: &str = "prefixLen";
const WIRE_FEED_MESSAGE_CAP: usize = 2000;

const LEGACY_STATE_LABEL_MARKERS: &[&str] = &["工具结果后", "最终回复后", "Fallback"];

fn is_flow_event_type(event_type: &str) -> bool {
    event_type.starts_with("flow_") || event_type.starts_with("endpoint_")
}

fn is_truthy(val: Option<&Value>) -> bool {
    match val {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::Bool(true)) => true,
        Some(Value::Number(n)) => n
            .as_i64()
            .map(|i| i != 0)
            .or_else(|| n.as_u64().map(|u| u != 0))
            .or_else(|| n.as_f64().map(|f| f != 0.0))
            .unwrap_or(false),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

fn value_to_py_str(v: &Value) -> String {
    match v {
        Value::Null => "None".to_string(),
        Value::Bool(b) => if *b { "True" } else { "False" }.to_string(),
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

fn val_str_or_empty(val: Option<&Value>) -> String {
    match val {
        None | Some(Value::Null) | Some(Value::Bool(false)) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => value_to_py_str(other),
    }
}

fn as_strict_int(val: Option<&Value>) -> Option<i64> {
    match val {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_u64().and_then(|u| i64::try_from(u).ok())),
        _ => None,
    }
}

fn as_int_like(val: Option<&Value>) -> Option<i64> {
    match val {
        None | Some(Value::Null) => None,
        Some(Value::Bool(b)) => Some(i64::from(*b)),
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_u64().and_then(|u| i64::try_from(u).ok()))
            .or_else(|| {
                n.as_f64()
                    .filter(|f| f.is_finite())
                    .map(|f| f.trunc() as i64)
            }),
        Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

/// Canonical JSON matching Python `json.dumps(obj, sort_keys=True, ensure_ascii=False, separators=(',', ':'))`.
pub fn write_canonical_json(val: &Value, out: &mut String) {
    match val {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => {
            out.push_str(&serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string()));
        }
        Value::Array(arr) => {
            out.push('[');
            for (idx, item) in arr.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                write_canonical_json(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            for (idx, key) in keys.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(key).unwrap_or_else(|_| "\"\"".to_string()));
                out.push(':');
                write_canonical_json(&map[*key], out);
            }
            out.push('}');
        }
    }
}

pub fn canonical_json(val: &Value) -> String {
    let mut out = String::new();
    write_canonical_json(val, &mut out);
    out
}

pub fn content_hash(val: &Value) -> String {
    let canon = canonical_json(val);
    let digest = Sha256::digest(canon.as_bytes());
    let full = hex::encode(digest);
    full[..16].to_string()
}

pub fn shared_prefix_len(prev: &[Value], cur: &[Value]) -> usize {
    let n = prev.len().min(cur.len());
    let mut k = 0usize;
    while k < n && canonical_json(&prev[k]) == canonical_json(&cur[k]) {
        k += 1;
    }
    k
}

pub fn prefix_hash(messages: &[Value], k: usize) -> String {
    let slice = &messages[..k.min(messages.len())];
    content_hash(&Value::Array(slice.to_vec()))
}

pub fn snapshot_kind(payload: &Value) -> &'static str {
    if let Some(kind) = payload.get("kind").and_then(Value::as_str) {
        if kind == "request" {
            return "request";
        }
        if kind == "state" {
            return "state";
        }
    }
    if let Some(rn) = payload.get("roundNum").and_then(Value::as_str) {
        if matches!(rn, "final" | "fallback") {
            return "state";
        }
    }
    let label = payload.get("label").and_then(Value::as_str).unwrap_or("");
    if LEGACY_STATE_LABEL_MARKERS.iter().any(|m| label.contains(m)) {
        return "state";
    }
    "request"
}

fn resolved_snapshot_kind<'a>(row: &'a Value, payload: &'a Value) -> &'a str {
    if let Some(k) = row.get("_resolvedKind").and_then(Value::as_str) {
        if k == "request" {
            return "request";
        }
        if k == "state" {
            return "state";
        }
    }
    snapshot_kind(payload)
}

pub fn snapshot_message_count(payload: &Value) -> i64 {
    if let Some(count) = as_strict_int(payload.get("messageCount")) {
        return count;
    }
    payload
        .get("messages")
        .and_then(Value::as_array)
        .map(|a| a.len() as i64)
        .unwrap_or(0)
}

pub fn snapshot_tools_count(payload: &Value) -> i64 {
    if let Some(count) = as_strict_int(payload.get("toolsCount")) {
        return count;
    }
    payload
        .get("tools")
        .and_then(Value::as_array)
        .map(|a| a.len() as i64)
        .unwrap_or(0)
}

pub fn tool_call_names(messages: &[Value]) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut add = |val: Option<&Value>| {
        if let Some(v) = val.filter(|v| is_truthy(Some(v))) {
            let s = value_to_py_str(v);
            if !s.is_empty() && seen.insert(s.clone()) {
                names.push(s);
            }
        }
    };
    for msg in messages {
        let Some(obj) = msg.as_object() else {
            continue;
        };
        if let Some(calls) = obj.get("tool_calls").and_then(Value::as_array) {
            for call in calls {
                let Some(cobj) = call.as_object() else {
                    continue;
                };
                if let Some(fn_obj) = cobj.get("function").and_then(Value::as_object) {
                    add(fn_obj.get("name"));
                } else {
                    add(cobj.get("name"));
                }
            }
        }
        if let Some(blocks) = obj.get("content").and_then(Value::as_array) {
            for block in blocks {
                if let Some(bobj) = block.as_object() {
                    if bobj.get("type").and_then(Value::as_str) == Some("tool_use") {
                        add(bobj.get("name"));
                    }
                }
            }
        }
    }
    names
}

pub fn called_in_round(payload: &Value, kind: &str) -> Option<i64> {
    let rn = match payload.get("roundNum") {
        None | Some(Value::Null) | Some(Value::Bool(_)) => return None,
        Some(Value::Number(n)) => n.as_i64()?,
        Some(Value::String(s)) if !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()) => {
            s.parse::<i64>().ok()?
        }
        _ => return None,
    };
    let has_kind_key = payload.as_object().is_some_and(|m| m.contains_key("kind"));
    if kind == "state" && !has_kind_key {
        Some(rn)
    } else {
        Some(rn - 1)
    }
}

pub fn wire_projection_payload(payload: &Value) -> Value {
    let mut out = Map::new();
    out.insert(
        "backend".to_string(),
        Value::String(val_str_or_empty(payload.get("backend"))),
    );
    out.insert(
        "toolNames".to_string(),
        Value::Array(
            payload
                .get("toolNames")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
        ),
    );
    out.insert(
        "toolCount".to_string(),
        Value::from(as_int_like(payload.get("toolCount")).unwrap_or(0)),
    );
    out.insert(
        "schemaTokens".to_string(),
        Value::from(as_int_like(payload.get("schemaTokens")).unwrap_or(0)),
    );
    out.insert(
        "schemaFingerprint".to_string(),
        Value::String(val_str_or_empty(payload.get("schemaFingerprint"))),
    );
    if let Some(cl) = payload.get("contextLineage").filter(|v| v.is_object()) {
        out.insert("contextLineage".to_string(), cl.clone());
    }
    out.insert(
        "schemaBudgetTokens".to_string(),
        Value::from(as_int_like(payload.get("schemaBudgetTokens")).unwrap_or(0)),
    );
    out.insert(
        "budgetDroppedNames".to_string(),
        Value::Array(
            payload
                .get("budgetDroppedNames")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
        ),
    );
    out.insert(
        "compactedNames".to_string(),
        Value::Array(
            payload
                .get("compactedNames")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
        ),
    );
    out.insert(
        "executableToolCount".to_string(),
        Value::from(as_int_like(payload.get("executableToolCount")).unwrap_or(0)),
    );
    for &key in &["toolNameBytes", "toolNameBudgetBytes"] {
        if let Some(v) = as_strict_int(payload.get(key)) {
            out.insert(key.to_string(), Value::from(v));
        }
    }
    if is_truthy(payload.get("parentSpanId")) {
        out.insert(
            "requestSpanId".to_string(),
            Value::String(truncate_chars(
                &val_str_or_empty(payload.get("parentSpanId")),
                160,
            )),
        );
    }
    if let Some(seq) = as_strict_int(payload.get("dispatchSeq")) {
        out.insert("dispatchSeq".to_string(), Value::from(seq));
    }
    Value::Object(out)
}

fn normalize_usage_cache_tokens(usage: &Value) -> (i64, i64) {
    let Some(map) = usage.as_object() else {
        return (0, 0);
    };
    let read_keys = [
        "cache_read_tokens",
        "cache_read_input_tokens",
        "cached_tokens",
        "effectiveCachedTokens",
        "prompt_cache_hit_tokens",
        "cached_content_token_count",
    ];
    let write_keys = ["cache_write_tokens", "cache_creation_input_tokens"];
    let mut cache_read = 0i64;
    for k in read_keys {
        if let Some(v) = map.get(k) {
            if is_truthy(Some(v)) {
                cache_read = as_int_like(Some(v)).unwrap_or(0);
                break;
            }
        }
    }
    if cache_read == 0 {
        if let Some(details) = map.get("prompt_tokens_details").and_then(Value::as_object) {
            if let Some(v) = details.get("cached_tokens") {
                if is_truthy(Some(v)) {
                    cache_read = as_int_like(Some(v)).unwrap_or(0);
                }
            }
        }
    }
    let mut cache_write = 0i64;
    for k in write_keys {
        if let Some(v) = map.get(k) {
            if is_truthy(Some(v)) {
                cache_write = as_int_like(Some(v)).unwrap_or(0);
                break;
            }
        }
    }
    (cache_read, cache_write)
}

pub fn join_attempt_wire(attempts: &mut [Value], projections: &[Value]) {
    let total_attempts = attempts.len();
    for attempt in attempts.iter_mut() {
        let span = val_str_or_empty(attempt.get("requestSpanId"));
        let dispatch = attempt.get("dispatchSeq").filter(|v| !v.is_null()).cloned();
        let candidates: Vec<&Value> = if !span.is_empty() {
            projections
                .iter()
                .filter(|p| {
                    val_str_or_empty(p.get("requestSpanId")) == span
                        && (dispatch.is_none() || p.get("dispatchSeq") == dispatch.as_ref())
                })
                .collect()
        } else if total_attempts == 1 {
            projections.iter().collect()
        } else {
            Vec::new()
        };
        if let Some(obj) = attempt.as_object_mut() {
            if candidates.len() == 1 {
                obj.insert("wireProjection".to_string(), candidates[0].clone());
                obj.insert(
                    "wireProjectionStatus".to_string(),
                    Value::String(
                        if !span.is_empty() {
                            "request_identity"
                        } else {
                            "unique_round"
                        }
                        .to_string(),
                    ),
                );
            } else {
                let status = if candidates.len() > 1 || (span.is_empty() && !projections.is_empty())
                {
                    "ambiguous"
                } else {
                    "missing"
                };
                obj.insert(
                    "wireProjectionStatus".to_string(),
                    Value::String(status.to_string()),
                );
            }
        }
    }
}

pub fn fold_event_rows(events: &[Value]) -> (Vec<Value>, bool) {
    let mut requests: Vec<Value> = Vec::new();
    let mut attempts: HashMap<(String, String), Vec<Value>> = HashMap::new();
    let mut wire_projections: HashMap<(String, String), Vec<Value>> = HashMap::new();
    let mut tool_names_map: HashMap<(String, i64), Vec<String>> = HashMap::new();
    let mut full_prev: HashMap<String, Vec<Value>> = HashMap::new();
    let mut flow_seen = false;

    for e in events {
        let empty = Value::Object(Map::new());
        let p = e.get("payload").unwrap_or(&empty);
        let et = val_str_or_empty(e.get("type"));
        let ts_ms = e.get("ts_ms").cloned().unwrap_or(Value::from(0));
        if et == SNAPSHOT {
            let kind = resolved_snapshot_kind(e, p);
            let tail: Vec<Value> = if p.as_object().is_some_and(|m| m.contains_key(DELTA_MARKER)) {
                p.get("newMessages")
                    .and_then(Value::as_array)
                    .map(|arr| arr.iter().filter(|m| m.is_object()).cloned().collect())
                    .unwrap_or_default()
            } else if let Some(messages) = p.get("messages").and_then(Value::as_array) {
                let turn = val_str_or_empty(p.get("turn"));
                let k = full_prev
                    .get(&turn)
                    .map(|prev| shared_prefix_len(prev, messages))
                    .unwrap_or(0);
                full_prev.insert(turn, messages.clone());
                messages[k..]
                    .iter()
                    .filter(|m| m.is_object())
                    .cloned()
                    .collect()
            } else {
                Vec::new()
            };
            let tail_names = tool_call_names(&tail);
            let called = called_in_round(p, kind);
            if !tail_names.is_empty() {
                if let Some(c) = called {
                    if c >= 1 {
                        let key = (val_str_or_empty(p.get("turn")), c);
                        let bucket = tool_names_map.entry(key).or_default();
                        let mut seen: HashSet<String> = bucket.iter().cloned().collect();
                        for name in tail_names {
                            if seen.insert(name.clone()) {
                                bucket.push(name);
                            }
                        }
                    }
                }
            }
            if kind == "state" {
                continue;
            }
            let mut row = Map::new();
            row.insert(
                "roundNum".to_string(),
                p.get("roundNum").cloned().unwrap_or(Value::Null),
            );
            row.insert("ts".to_string(), ts_ms);
            row.insert(
                "model".to_string(),
                Value::String(val_str_or_empty(p.get("model"))),
            );
            row.insert(
                "turn".to_string(),
                Value::String(val_str_or_empty(p.get("turn"))),
            );
            row.insert(
                "params".to_string(),
                p.get("params")
                    .filter(|v| is_truthy(Some(v)))
                    .cloned()
                    .unwrap_or_else(|| Value::Object(Map::new())),
            );
            row.insert(
                "messageCount".to_string(),
                Value::from(snapshot_message_count(p)),
            );
            row.insert(
                "toolsCount".to_string(),
                Value::from(snapshot_tools_count(p)),
            );
            row.insert(
                "label".to_string(),
                Value::String(val_str_or_empty(p.get("label"))),
            );
            row.insert(
                "legacy".to_string(),
                Value::Bool(!p.as_object().is_some_and(|m| m.contains_key("kind"))),
            );
            if is_truthy(p.get("agentId")) {
                row.insert(
                    "agentId".to_string(),
                    p.get("agentId").cloned().unwrap_or(Value::Null),
                );
                row.insert(
                    "agentRole".to_string(),
                    Value::String(val_str_or_empty(p.get("agentRole"))),
                );
            }
            if is_truthy(p.get("degraded")) {
                row.insert("degraded".to_string(), Value::Bool(true));
                row.insert(
                    "degradedReason".to_string(),
                    Value::String(val_str_or_empty(p.get("degradedReason"))),
                );
            }
            requests.push(Value::Object(row));
        } else if et == ROUND_USAGE {
            let u = p.get("usage").unwrap_or(&empty);
            let (cache_read, cache_write) = normalize_usage_cache_tokens(u);
            let rn_str = value_to_py_str(p.get("roundNum").unwrap_or(&Value::Null));
            let turn = val_str_or_empty(p.get("turn"));
            let mut att = Map::new();
            att.insert(
                "tag".to_string(),
                Value::String(val_str_or_empty(p.get("tag"))),
            );
            att.insert(
                "model".to_string(),
                Value::String(val_str_or_empty(p.get("model"))),
            );
            att.insert(
                "tokensIn".to_string(),
                Value::from(as_int_like(p.get("tokensIn")).unwrap_or(0)),
            );
            att.insert(
                "tokensOut".to_string(),
                Value::from(as_int_like(p.get("tokensOut")).unwrap_or(0)),
            );
            att.insert(
                "traceId".to_string(),
                Value::String(val_str_or_empty(u.get("trace_id"))),
            );
            att.insert(
                "requestSpanId".to_string(),
                Value::String(truncate_chars(
                    &val_str_or_empty(u.get("request_span_id")),
                    160,
                )),
            );
            att.insert(
                "dispatchSeq".to_string(),
                u.get("request_dispatch_seq")
                    .cloned()
                    .unwrap_or(Value::Null),
            );
            att.insert(
                "streamElapsedMs".to_string(),
                Value::from(as_int_like(u.get("stream_elapsed_ms")).unwrap_or(0)),
            );
            att.insert("cacheRead".to_string(), Value::from(cache_read));
            att.insert("cacheWrite".to_string(), Value::from(cache_write));
            att.insert("ts".to_string(), ts_ms);
            attempts
                .entry((turn, rn_str))
                .or_default()
                .push(Value::Object(att));
        } else if et == WIRE_PROJECTION {
            let rn_str = value_to_py_str(p.get("roundNum").unwrap_or(&Value::Null));
            let turn = val_str_or_empty(p.get("turn"));
            wire_projections
                .entry((turn, rn_str))
                .or_default()
                .push(wire_projection_payload(p));
        } else if is_flow_event_type(&et) {
            flow_seen = true;
        }
    }

    for row in &mut requests {
        let turn = val_str_or_empty(row.get("turn"));
        let rn_val = row.get("roundNum").cloned().unwrap_or(Value::Null);
        let rn_str = value_to_py_str(&rn_val);
        let mut row_attempts = attempts
            .get(&(turn.clone(), rn_str.clone()))
            .cloned()
            .unwrap_or_default();
        let rn_int = match &rn_val {
            Value::Number(n) => n.as_i64(),
            Value::String(s) if !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()) => {
                s.parse::<i64>().ok()
            }
            _ => None,
        };
        let tnames: Vec<Value> = rn_int
            .and_then(|r| tool_names_map.get(&(turn.clone(), r)))
            .map(|list| list.iter().cloned().map(Value::String).collect())
            .unwrap_or_default();
        let projections = wire_projections
            .get(&(turn, rn_str))
            .cloned()
            .unwrap_or_default();
        join_attempt_wire(&mut row_attempts, &projections);
        let wp_status = if projections.len() == 1 {
            "unique_round"
        } else if !projections.is_empty() {
            "ambiguous"
        } else {
            "missing"
        };
        if let Some(obj) = row.as_object_mut() {
            obj.insert("attempts".to_string(), Value::Array(row_attempts));
            obj.insert("toolNames".to_string(), Value::Array(tnames));
            obj.insert(
                "wireProjectionStatus".to_string(),
                Value::String(wp_status.to_string()),
            );
            if projections.len() == 1 {
                let wire = &projections[0];
                obj.insert(
                    "wireToolsCount".to_string(),
                    Value::from(as_int_like(wire.get("toolCount")).unwrap_or(0)),
                );
                obj.insert(
                    "wireSchemaTokens".to_string(),
                    Value::from(as_int_like(wire.get("schemaTokens")).unwrap_or(0)),
                );
                obj.insert(
                    "wireSchemaFingerprint".to_string(),
                    Value::String(val_str_or_empty(wire.get("schemaFingerprint"))),
                );
                obj.insert(
                    "wireBackend".to_string(),
                    Value::String(val_str_or_empty(wire.get("backend"))),
                );
                obj.insert(
                    "schemaBudgetTokens".to_string(),
                    Value::from(as_int_like(wire.get("schemaBudgetTokens")).unwrap_or(0)),
                );
                let dropped_cnt = wire
                    .get("budgetDroppedNames")
                    .and_then(Value::as_array)
                    .map(|a| a.len() as i64)
                    .unwrap_or(0);
                obj.insert("budgetDroppedCount".to_string(), Value::from(dropped_cnt));
            }
        }
    }

    (requests, flow_seen)
}

pub fn latest_snapshot<'a>(
    events: &'a [Value],
    round_num: &str,
    turn: &str,
    kind: &str,
) -> Option<&'a Value> {
    let mut best: Option<&Value> = None;
    for e in events {
        let empty = Value::Object(Map::new());
        let p = e.get("payload").unwrap_or(&empty);
        if e.get("type").and_then(Value::as_str) != Some(SNAPSHOT) {
            continue;
        }
        if resolved_snapshot_kind(e, p) != kind {
            continue;
        }
        if value_to_py_str(p.get("roundNum").unwrap_or(&Value::Null)) != round_num {
            continue;
        }
        if !turn.is_empty() && val_str_or_empty(p.get("turn")) != turn {
            continue;
        }
        best = Some(e);
    }
    best
}

pub fn build_request_payload(
    task_id: &str,
    round_num: &Value,
    turn: &str,
    kind: &str,
    events: &[Value],
    fold: bool,
) -> Value {
    let rn_str = value_to_py_str(round_num);
    let mut wire_projections: Vec<Value> = Vec::new();
    for e in events {
        let empty = Value::Object(Map::new());
        let p = e.get("payload").unwrap_or(&empty);
        if e.get("type").and_then(Value::as_str) != Some(WIRE_PROJECTION) {
            continue;
        }
        if value_to_py_str(p.get("roundNum").unwrap_or(&Value::Null)) != rn_str {
            continue;
        }
        if !turn.is_empty() && val_str_or_empty(p.get("turn")) != turn {
            continue;
        }
        wire_projections.push(wire_projection_payload(p));
    }
    let Some(best_e) = latest_snapshot(events, &rn_str, turn, kind) else {
        return Value::Null;
    };
    let empty = Value::Object(Map::new());
    let p = best_e.get("payload").unwrap_or(&empty);
    let messages = p
        .get("messages")
        .filter(|v| is_truthy(Some(v)))
        .cloned()
        .unwrap_or_else(|| Value::Array(Vec::new()));
    let mut out = Map::new();
    out.insert("taskId".to_string(), Value::String(task_id.to_string()));
    out.insert(
        "roundNum".to_string(),
        p.get("roundNum").cloned().unwrap_or(Value::Null),
    );
    out.insert("kind".to_string(), Value::String(kind.to_string()));
    out.insert(
        "ts".to_string(),
        best_e.get("ts_ms").cloned().unwrap_or(Value::from(0)),
    );
    out.insert(
        "model".to_string(),
        Value::String(val_str_or_empty(p.get("model"))),
    );
    out.insert(
        "turn".to_string(),
        Value::String(val_str_or_empty(p.get("turn"))),
    );
    out.insert(
        "params".to_string(),
        p.get("params")
            .filter(|v| is_truthy(Some(v)))
            .cloned()
            .unwrap_or_else(|| Value::Object(Map::new())),
    );
    out.insert(
        "label".to_string(),
        Value::String(val_str_or_empty(p.get("label"))),
    );
    out.insert("messages".to_string(), messages.clone());
    out.insert(
        "tools".to_string(),
        p.get("tools")
            .filter(|v| is_truthy(Some(v)))
            .cloned()
            .unwrap_or_else(|| Value::Array(Vec::new())),
    );
    out.insert(
        "contextManifest".to_string(),
        p.get("contextManifest")
            .filter(|v| is_truthy(Some(v)))
            .cloned()
            .unwrap_or_else(|| Value::Array(Vec::new())),
    );
    if let Some(cl) = p.get("contextLineage").filter(|v| is_truthy(Some(v))) {
        out.insert("contextLineage".to_string(), cl.clone());
    }
    if fold {
        let prev_num = as_int_like(Some(round_num)).map(|n| n - 1).unwrap_or(0);
        if prev_num >= 1 {
            if let Some(cur_msgs) = messages.as_array() {
                if !cur_msgs.is_empty() {
                    let prev_str = prev_num.to_string();
                    if let Some(prev_e) = latest_snapshot(events, &prev_str, turn, kind) {
                        if let Some(prev_msgs) = prev_e
                            .get("payload")
                            .and_then(|pp| pp.get("messages"))
                            .and_then(Value::as_array)
                        {
                            if !prev_msgs.is_empty() {
                                let k = shared_prefix_len(prev_msgs, cur_msgs);
                                if k > 0 {
                                    out.insert("foldPrefix".to_string(), Value::from(k as i64));
                                    out.insert(
                                        "diffBase".to_string(),
                                        Value::String(format!("R{prev_num}")),
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    if wire_projections.len() == 1 {
        out.insert("wireProjection".to_string(), wire_projections[0].clone());
        out.insert(
            "wireProjectionStatus".to_string(),
            Value::String("unique_round".to_string()),
        );
    } else if !wire_projections.is_empty() {
        out.insert(
            "wireProjections".to_string(),
            Value::Array(wire_projections),
        );
        out.insert(
            "wireProjectionStatus".to_string(),
            Value::String("ambiguous".to_string()),
        );
    } else {
        out.insert(
            "wireProjectionStatus".to_string(),
            Value::String("missing".to_string()),
        );
    }
    if is_truthy(p.get("degraded")) {
        out.insert("degraded".to_string(), Value::Bool(true));
        out.insert(
            "degradedReason".to_string(),
            Value::String(val_str_or_empty(p.get("degradedReason"))),
        );
    }
    Value::Object(out)
}

pub fn wire_message_text(msg: &Value) -> String {
    let content = msg.get("content");
    if let Some(arr) = content.and_then(Value::as_array) {
        let joined: Vec<String> = arr
            .iter()
            .filter_map(|b| {
                let obj = b.as_object()?;
                if obj.get("type").and_then(Value::as_str) == Some("text") {
                    Some(val_str_or_empty(obj.get("text")))
                } else {
                    None
                }
            })
            .collect();
        return joined.join(" ").trim().to_string();
    }
    val_str_or_empty(content).trim().to_string()
}

pub fn wire_turn_preview(messages: &[Value]) -> String {
    for m in messages {
        if m.is_object() && m.get("role").and_then(Value::as_str) == Some("user") {
            let text = wire_message_text(m);
            if !text.is_empty() {
                return truncate_chars(&text, 80);
            }
        }
    }
    String::new()
}

pub fn last_snapshot_payload(events: &[Value]) -> Value {
    let mut best: Option<&Value> = None;
    for e in events {
        if e.get("type").and_then(Value::as_str) == Some(SNAPSHOT) {
            best = e.get("payload");
        }
    }
    match best {
        Some(p) if p.get("messages").is_some_and(Value::is_array) => p.clone(),
        _ => Value::Null,
    }
}

pub fn select_snapshot_positions(
    events: &[Value],
    rounds: Option<&HashSet<String>>,
    turn: &str,
    kind: Option<&str>,
    last: bool,
) -> Vec<usize> {
    let mut positions: Vec<usize> = Vec::new();
    let mut found: HashSet<String> = HashSet::new();
    for position in (0..events.len()).rev() {
        let row = &events[position];
        if row.get("type").and_then(Value::as_str) != Some(SNAPSHOT) {
            continue;
        }
        let empty = Value::Object(Map::new());
        let payload = row.get("payload").unwrap_or(&empty);
        if let Some(k) = kind {
            if resolved_snapshot_kind(row, payload) != k {
                continue;
            }
        }
        if !turn.is_empty() && val_str_or_empty(payload.get("turn")) != turn {
            continue;
        }
        let address = value_to_py_str(payload.get("roundNum").unwrap_or(&Value::Null));
        if let Some(rset) = rounds {
            if !rset.contains(&address) || found.contains(&address) {
                continue;
            }
        }
        positions.push(position);
        found.insert(address);
        if last || rounds.is_some_and(|rset| &found == rset) {
            break;
        }
    }
    positions
}

pub fn fold_conv_wire_assemble(
    conv_id: &str,
    page_read_error: bool,
    page_has_more: bool,
    turn_entries: &[Value],
) -> Value {
    let mut out = Map::new();
    out.insert("convId".to_string(), Value::String(conv_id.to_string()));
    out.insert("coverage".to_string(), Value::String("full".to_string()));
    if page_read_error {
        out.insert("readError".to_string(), Value::Bool(true));
    }
    if page_has_more {
        out.insert("coverage".to_string(), Value::String("partial".to_string()));
        out.insert(
            "coverageReason".to_string(),
            Value::String("task-limit".to_string()),
        );
    }
    let mut read_bounds: Vec<Value> = Vec::new();
    let mut feed: Vec<Value> = Vec::new();
    let mut sections: Vec<Value> = Vec::new();
    let mut nav_turns: Vec<Value> = Vec::new();
    let mut prev: Vec<Value> = Vec::new();

    for entry in turn_entries {
        let turn_id = val_str_or_empty(entry.get("turnId"));
        let task_id = val_str_or_empty(entry.get("taskId"));
        let created_at = as_int_like(entry.get("createdAt")).unwrap_or(0);
        let live = is_truthy(entry.get("live"));
        let status = val_str_or_empty(entry.get("status"));
        let mut read_ok = !is_truthy(entry.get("readError"));
        if !read_ok {
            out.insert("readError".to_string(), Value::Bool(true));
        }
        if let Some(bound) = entry.get("readBound").filter(|v| v.is_object()) {
            out.insert("coverage".to_string(), Value::String("partial".to_string()));
            out.insert(
                "coverageReason".to_string(),
                Value::String(val_str_or_empty(bound.get("reason"))),
            );
            read_bounds.push(bound.clone());
        }
        if is_truthy(entry.get("snapshotReadFailed")) {
            read_ok = false;
            out.insert("readError".to_string(), Value::Bool(true));
        }

        let mut divider = Map::new();
        divider.insert("type".to_string(), Value::String("turn".to_string()));
        divider.insert("msgIndex".to_string(), Value::from(feed.len() as i64));
        divider.insert("turnId".to_string(), Value::String(turn_id.clone()));
        divider.insert("taskId".to_string(), Value::String(task_id.clone()));
        divider.insert("createdAt".to_string(), Value::from(created_at));
        divider.insert("live".to_string(), Value::Bool(live));
        divider.insert("status".to_string(), Value::String(status.clone()));

        let mut nav = Map::new();
        nav.insert("turnId".to_string(), Value::String(turn_id));
        nav.insert("taskId".to_string(), Value::String(task_id));
        nav.insert("msgIndex".to_string(), Value::from(feed.len() as i64));
        nav.insert("createdAt".to_string(), Value::from(created_at));
        nav.insert("live".to_string(), Value::Bool(live));
        nav.insert("status".to_string(), Value::String(status));
        nav.insert("preview".to_string(), Value::String(String::new()));

        if !read_ok {
            divider.insert("readError".to_string(), Value::Bool(true));
            nav.insert("readError".to_string(), Value::Bool(true));
        }

        let msgs_opt = entry
            .get("messages")
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty());
        let Some(msgs) = msgs_opt else {
            if read_ok {
                divider.insert("expired".to_string(), Value::Bool(true));
                nav.insert("expired".to_string(), Value::Bool(true));
            }
            sections.push(Value::Object(divider));
            nav_turns.push(Value::Object(nav));
            prev.clear();
            continue;
        };

        let k = if !prev.is_empty() {
            shared_prefix_len(&prev, msgs)
        } else {
            0
        };
        if !prev.is_empty() && k < prev.len() {
            sections.push(json!({
                "type": "rebuild",
                "msgIndex": feed.len() as i64,
                "kept": k as i64,
                "dropped": (prev.len() - k) as i64,
            }));
        }
        let preview = {
            let p = wire_turn_preview(&msgs[k..]);
            if !p.is_empty() {
                p
            } else {
                wire_turn_preview(msgs)
            }
        };
        nav.insert("preview".to_string(), Value::String(preview.clone()));
        divider.insert("preview".to_string(), Value::String(preview));
        sections.push(Value::Object(divider));
        feed.extend(msgs[k..].iter().cloned());
        prev = msgs.clone();

        if is_truthy(entry.get("childDiscoveryFailed")) {
            out.insert("readError".to_string(), Value::Bool(true));
        }
        if is_truthy(entry.get("childLimit")) {
            out.insert("coverage".to_string(), Value::String("partial".to_string()));
            out.insert(
                "coverageReason".to_string(),
                Value::String("child-limit".to_string()),
            );
        }
        if let Some(children) = entry.get("children").and_then(Value::as_array) {
            for child in children {
                if let Some(bound) = child.get("readBound").filter(|v| v.is_object()) {
                    out.insert("coverage".to_string(), Value::String("partial".to_string()));
                    out.insert(
                        "coverageReason".to_string(),
                        Value::String(val_str_or_empty(bound.get("reason"))),
                    );
                    read_bounds.push(bound.clone());
                }
                if is_truthy(child.get("readFailed")) {
                    out.insert("readError".to_string(), Value::Bool(true));
                    continue;
                }
                let Some(cmsgs) = child.get("messages").and_then(Value::as_array) else {
                    continue;
                };
                let cid = val_str_or_empty(child.get("taskId"));
                let agent_id = cid.rsplit("#agent:").next().unwrap_or(&cid).to_string();
                let ck = shared_prefix_len(msgs, cmsgs);
                sections.push(json!({
                    "type": "agent",
                    "msgIndex": feed.len() as i64,
                    "agentId": agent_id,
                    "taskId": cid,
                    "keptPrefix": ck as i64,
                }));
                feed.extend(cmsgs[ck..].iter().cloned());
            }
        }
        nav_turns.push(Value::Object(nav));
    }

    if feed.len() > WIRE_FEED_MESSAGE_CAP {
        let keep_from = feed.len() - WIRE_FEED_MESSAGE_CAP;
        let mut cut = 0usize;
        let mut dropped = 0usize;
        let turn_dividers: Vec<usize> = sections
            .iter()
            .filter(|s| s.get("type").and_then(Value::as_str) == Some("turn"))
            .map(|s| as_int_like(s.get("msgIndex")).unwrap_or(0).max(0) as usize)
            .collect();
        for (i, &msg_idx) in turn_dividers.iter().enumerate() {
            if msg_idx <= keep_from && i + 1 < turn_dividers.len() {
                cut = msg_idx;
                dropped = i;
            } else {
                break;
            }
        }
        if cut > 0 {
            feed.drain(..cut);
            let cut_i64 = cut as i64;
            sections = sections
                .into_iter()
                .filter_map(|mut s| {
                    let idx = as_int_like(s.get("msgIndex")).unwrap_or(0);
                    if idx >= cut_i64 {
                        if let Some(obj) = s.as_object_mut() {
                            obj.insert("msgIndex".to_string(), Value::from(idx - cut_i64));
                        }
                        Some(s)
                    } else {
                        None
                    }
                })
                .collect();
            nav_turns = nav_turns
                .into_iter()
                .skip(dropped)
                .map(|mut t| {
                    let idx = as_int_like(t.get("msgIndex")).unwrap_or(0);
                    if let Some(obj) = t.as_object_mut() {
                        obj.insert("msgIndex".to_string(), Value::from(idx - cut_i64));
                    }
                    t
                })
                .collect();
            out.insert("olderTurnsDropped".to_string(), Value::from(dropped as i64));
            out.insert("coverage".to_string(), Value::String("partial".to_string()));
            out.entry("coverageReason".to_string())
                .or_insert_with(|| Value::String("feed-cap".to_string()));
        }
    }

    if !read_bounds.is_empty() {
        out.insert("eventReadBounds".to_string(), Value::Array(read_bounds));
    }
    out.insert("messages".to_string(), Value::Array(feed));
    out.insert("sections".to_string(), Value::Array(sections));
    out.insert("turns".to_string(), Value::Array(nav_turns));
    Value::Object(out)
}

pub fn group_wire_turns(rows: &[Value]) -> Vec<Value> {
    let mut by_turn: HashMap<String, Vec<Value>> = HashMap::new();
    for row in rows {
        if is_truthy(row.get("isSwarmAgent")) {
            continue;
        }
        let tid = val_str_or_empty(row.get("turnId"));
        let key = if !tid.is_empty() {
            tid
        } else {
            format!("__task__{}", val_str_or_empty(row.get("taskId")))
        };
        by_turn.entry(key).or_default().push(row.clone());
    }
    let mut ordered: Vec<(String, Vec<Value>)> = by_turn.into_iter().collect();
    ordered.sort_by_key(|(_, runs)| {
        runs.iter()
            .map(|r| as_int_like(r.get("createdAt")).unwrap_or(0))
            .min()
            .unwrap_or(0)
    });
    let mut out = Vec::with_capacity(ordered.len());
    for (raw_turn_id, mut runs) in ordered {
        let turn_id = if raw_turn_id.starts_with("__task__") {
            String::new()
        } else {
            raw_turn_id
        };
        runs.sort_by(|a, b| {
            let ca = as_int_like(a.get("createdAt")).unwrap_or(0);
            let cb = as_int_like(b.get("createdAt")).unwrap_or(0);
            ca.cmp(&cb).then_with(|| {
                val_str_or_empty(a.get("taskId")).cmp(&val_str_or_empty(b.get("taskId")))
            })
        });
        let auth = runs
            .iter()
            .rev()
            .find(|r| is_truthy(r.get("hasEvents")) || is_truthy(r.get("live")))
            .or_else(|| runs.last())
            .cloned()
            .unwrap_or_else(|| Value::Object(Map::new()));
        out.push(json!({
            "turnId": turn_id,
            "auth": auth,
        }));
    }
    out
}

pub fn merge_task_summary_records(mut tasks: Vec<Value>, summary_records: &[Value]) -> Vec<Value> {
    let mut parent_created: HashMap<String, i64> = HashMap::new();
    for t in &tasks {
        let tid = val_str_or_empty(t.get("taskId"));
        let ca = as_int_like(t.get("createdAt")).unwrap_or(0);
        parent_created.insert(tid, ca);
    }
    for record in summary_records {
        let task_id = val_str_or_empty(record.get("task_id"));
        if let Some((parent, agent_id)) = task_id.split_once("#agent:") {
            if !agent_id.is_empty() {
                if let Some(&parent_ca) = parent_created.get(parent) {
                    let first_ms = as_int_like(record.get("first_event_at_ms")).unwrap_or(0);
                    let child_ca = if first_ms != 0 { first_ms } else { parent_ca };
                    tasks.push(json!({
                        "taskId": task_id,
                        "parentTaskId": parent,
                        "agentId": agent_id,
                        "isSwarmAgent": true,
                        "status": "swarm-agent",
                        "createdAt": child_ca,
                        "completedAt": Value::Null,
                        "live": false,
                    }));
                }
            }
        }
    }
    tasks.sort_by(|a, b| {
        let ca = as_int_like(a.get("createdAt")).unwrap_or(0);
        let cb = as_int_like(b.get("createdAt")).unwrap_or(0);
        let ta = val_str_or_empty(a.get("taskId"));
        let tb = val_str_or_empty(b.get("taskId"));
        cb.cmp(&ca).then_with(|| tb.cmp(&ta))
    });
    let mut by_id: HashMap<String, usize> = HashMap::with_capacity(tasks.len());
    for (idx, t) in tasks.iter().enumerate() {
        by_id.insert(val_str_or_empty(t.get("taskId")), idx);
    }
    for record in summary_records {
        let tid = val_str_or_empty(record.get("task_id"));
        if let Some(&idx) = by_id.get(&tid) {
            if let Some(obj) = tasks[idx].as_object_mut() {
                obj.insert(
                    "requestCount".to_string(),
                    Value::from(as_int_like(record.get("request_count")).unwrap_or(0)),
                );
                obj.insert(
                    "stateCount".to_string(),
                    Value::from(as_int_like(record.get("state_count")).unwrap_or(0)),
                );
                obj.insert(
                    "legacyCount".to_string(),
                    Value::from(as_int_like(record.get("legacy_count")).unwrap_or(0)),
                );
                obj.insert(
                    "hasEvents".to_string(),
                    Value::Bool(is_truthy(record.get("event_count"))),
                );
            }
        }
    }
    for t in &mut tasks {
        if let Some(obj) = t.as_object_mut() {
            obj.entry("requestCount".to_string())
                .or_insert_with(|| Value::from(0i64));
            obj.entry("stateCount".to_string())
                .or_insert_with(|| Value::from(0i64));
            obj.entry("legacyCount".to_string())
                .or_insert_with(|| Value::from(0i64));
            let has = is_truthy(obj.get("hasEvents"))
                || is_truthy(obj.get("requestCount"))
                || is_truthy(obj.get("stateCount"))
                || is_truthy(obj.get("legacyCount"));
            obj.insert("hasEvents".to_string(), Value::Bool(has));
        }
    }
    tasks
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "snapshot_delta.canonical_json" => {
            let obj = payload.get("obj").unwrap_or(&Value::Null);
            Ok(Value::String(canonical_json(obj)))
        }
        "snapshot_delta.content_hash" => {
            let obj = payload.get("obj").unwrap_or(&Value::Null);
            Ok(Value::String(content_hash(obj)))
        }
        "snapshot_delta.shared_prefix_len" => {
            let prev = payload
                .get("prev")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let cur = payload
                .get("cur")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(Value::from(shared_prefix_len(prev, cur) as i64))
        }
        "snapshot_delta.prefix_hash" => {
            let messages = payload
                .get("messages")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let k = as_int_like(payload.get("k")).unwrap_or(0).max(0) as usize;
            Ok(Value::String(prefix_hash(messages, k)))
        }
        "request_inspector.snapshot_kind" => {
            let empty = Value::Object(Map::new());
            let p = payload.get("payload").unwrap_or(&empty);
            Ok(Value::String(snapshot_kind(p).to_string()))
        }
        "request_inspector.snapshot_message_count" => {
            let empty = Value::Object(Map::new());
            let p = payload.get("payload").unwrap_or(&empty);
            Ok(Value::from(snapshot_message_count(p)))
        }
        "request_inspector.snapshot_tools_count" => {
            let empty = Value::Object(Map::new());
            let p = payload.get("payload").unwrap_or(&empty);
            Ok(Value::from(snapshot_tools_count(p)))
        }
        "request_inspector.tool_call_names" => {
            let msgs = payload
                .get("messages")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(Value::Array(
                tool_call_names(msgs)
                    .into_iter()
                    .map(Value::String)
                    .collect(),
            ))
        }
        "request_inspector.called_in_round" => {
            let empty = Value::Object(Map::new());
            let p = payload.get("payload").unwrap_or(&empty);
            let kind = payload
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("request");
            match called_in_round(p, kind) {
                Some(r) => Ok(Value::from(r)),
                None => Ok(Value::Null),
            }
        }
        "request_inspector.wire_projection_payload" => {
            let empty = Value::Object(Map::new());
            let p = payload.get("payload").unwrap_or(&empty);
            Ok(wire_projection_payload(p))
        }
        "request_inspector.join_attempt_wire" => {
            let mut attempts = payload
                .get("attempts")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let projections = payload
                .get("projections")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            join_attempt_wire(&mut attempts, projections);
            Ok(Value::Array(attempts))
        }
        "request_inspector.fold_event_rows" => {
            let events = payload
                .get("events")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let (requests, flow_seen) = fold_event_rows(events);
            Ok(json!({
                "requests": requests,
                "flow_seen": flow_seen,
            }))
        }
        "request_inspector.build_request_payload" => {
            let task_id = payload.get("task_id").and_then(Value::as_str).unwrap_or("");
            let round_num = payload.get("round_num").unwrap_or(&Value::Null);
            let turn = payload.get("turn").and_then(Value::as_str).unwrap_or("");
            let kind = payload
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("request");
            let events = payload
                .get("events")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let fold = payload
                .get("fold")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Ok(build_request_payload(
                task_id, round_num, turn, kind, events, fold,
            ))
        }
        "request_inspector.select_snapshot_positions" => {
            let events = payload
                .get("events")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let rounds: Option<HashSet<String>> = payload
                .get("rounds")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().map(value_to_py_str).collect());
            let turn = payload.get("turn").and_then(Value::as_str).unwrap_or("");
            let kind = payload.get("kind").and_then(Value::as_str);
            let last = payload
                .get("last")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let positions = select_snapshot_positions(events, rounds.as_ref(), turn, kind, last);
            Ok(Value::Array(
                positions
                    .into_iter()
                    .map(|i| Value::from(i as i64))
                    .collect(),
            ))
        }
        "request_inspector.wire_message_text" => {
            let empty = Value::Object(Map::new());
            let msg = payload.get("msg").unwrap_or(&empty);
            Ok(Value::String(wire_message_text(msg)))
        }
        "request_inspector.wire_turn_preview" => {
            let msgs = payload
                .get("messages")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(Value::String(wire_turn_preview(msgs)))
        }
        "request_inspector.last_snapshot_payload" => {
            let events = payload
                .get("events")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(last_snapshot_payload(events))
        }
        "request_inspector.group_wire_turns" => {
            let rows = payload
                .get("rows")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(Value::Array(group_wire_turns(rows)))
        }
        "request_inspector.fold_conv_wire_assemble" => {
            let conv_id = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
            let page_read_error = payload
                .get("page_read_error")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let page_has_more = payload
                .get("page_has_more")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let turn_entries = payload
                .get("turn_entries")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(fold_conv_wire_assemble(
                conv_id,
                page_read_error,
                page_has_more,
                turn_entries,
            ))
        }
        "request_inspector.merge_task_summary_records" => {
            let tasks = payload
                .get("tasks")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let summary_records = payload
                .get("summary_records")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(Value::Array(merge_task_summary_records(
                tasks,
                summary_records,
            )))
        }
        _ => {
            if let Some(res) =
                crate::deep_trace_replay_inspector::dispatch_request_inspector(op, payload)?
            {
                return Ok(res);
            }
            Err(RpcError::value_error(format!(
                "unknown request_inspector/snapshot_delta op: {op}"
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_json_and_shared_prefix_match_python() {
        let a = json!({"b": 1, "a": "测试"});
        assert_eq!(canonical_json(&a), "{\"a\":\"测试\",\"b\":1}");
        let prev = vec![
            json!({"role": "user", "content": "hi"}),
            json!({"role": "assistant", "content": "ok"}),
        ];
        let cur = vec![
            json!({"content": "hi", "role": "user"}),
            json!({"role": "assistant", "content": "changed"}),
        ];
        assert_eq!(shared_prefix_len(&prev, &cur), 1);
    }

    #[test]
    fn fold_event_rows_joins_attempts_and_tool_names() {
        let events = vec![
            json!({
                "type": "messages_snapshot",
                "ts_ms": 100,
                "payload": {
                    "type": "messages_snapshot",
                    "kind": "request",
                    "roundNum": 1,
                    "model": "claude",
                    "messages": [{"role": "user", "content": "q"}],
                    "tools": [{"name": "read_files"}]
                }
            }),
            json!({
                "type": "round_usage",
                "ts_ms": 120,
                "payload": {
                    "type": "round_usage",
                    "roundNum": 1,
                    "model": "claude",
                    "tokensIn": 10,
                    "tokensOut": 5,
                    "usage": {"cache_read_input_tokens": 7}
                }
            }),
            json!({
                "type": "messages_snapshot",
                "ts_ms": 130,
                "payload": {
                    "type": "messages_snapshot",
                    "kind": "state",
                    "roundNum": 2,
                    "prefixLen": 1,
                    "messageCount": 2,
                    "newMessages": [{"role": "assistant", "tool_calls": [{"function": {"name": "read_files"}}]}]
                }
            }),
        ];
        let (rows, flow) = fold_event_rows(&events);
        assert!(!flow);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["toolNames"], json!(["read_files"]));
        assert_eq!(rows[0]["attempts"][0]["cacheRead"], 7);
    }
}
