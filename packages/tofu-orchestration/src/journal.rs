//! Pure-Rust canonical execution journal fingerprinting, tuple identity
//! framing, invocation locator checks, and prepared-agent validation
//! (`packages/tofu-orchestration/src`).

use std::collections::BTreeMap;

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

pub const JOURNAL_VERSION: i64 = 1;
pub const INVOCATION_COMPLETION_FORMAT: &str = "tofu.flow.invocation-completion/v1";

const JOURNAL_EVENTS: &[&str] = &[
    "execution_journal_start",
    "execution_journal_ready",
    "execution_effect_prepared",
    "execution_effect_started",
    "execution_effect_completed",
    "execution_account_frontier",
];

/// Recursively canonicalize JSON with lexicographically sorted object keys
/// (matching Python's `json.dumps(value, sort_keys=True, ensure_ascii=False,
/// allow_nan=False, separators=(',', ':'))`).
fn write_canonical_json(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(n) => {
            out.push_str(&n.to_string());
        }
        Value::String(s) => {
            if let Ok(encoded) = serde_json::to_string(s) {
                out.push_str(&encoded);
            }
        }
        Value::Array(items) => {
            out.push('[');
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                write_canonical_json(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            let sorted: BTreeMap<&String, &Value> = map.iter().collect();
            out.push('{');
            for (idx, (k, v)) in sorted.into_iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                if let Ok(encoded_k) = serde_json::to_string(k) {
                    out.push_str(&encoded_k);
                }
                out.push(':');
                write_canonical_json(v, out);
            }
            out.push('}');
        }
    }
}

pub fn fingerprint(value: &Value) -> String {
    let mut canonical = String::new();
    write_canonical_json(value, &mut canonical);
    let mut hasher = Sha256::new();
    hasher.update(canonical.as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

pub fn format_identity(
    scope: &str,
    kind: &str,
    node_id: &str,
    iteration: i64,
    count: i64,
) -> String {
    let arr = json!([scope, kind, node_id, iteration, count]);
    serde_json::to_string(&arr).unwrap_or_default()
}

pub fn validate_invocation_locator(event: &Value) -> Result<Option<String>, String> {
    let Some(obj) = event.as_object() else {
        return Ok(None);
    };
    let Some(val) = obj.get("invocation_id") else {
        return Ok(None);
    };
    let is_agent = obj.get("kind").and_then(Value::as_str) == Some("agent");
    match val.as_str() {
        Some(s) if is_agent && !s.is_empty() && s.chars().count() <= 512 => Ok(Some(s.to_string())),
        _ => Err("Execution invocation locator is invalid".to_string()),
    }
}

pub fn validate_prepared_agent_entry(key: &str, event: &Value) -> Result<(), String> {
    let Some(obj) = event.as_object() else {
        return Err("Prepared agent correlation is incomplete".to_string());
    };
    let expected_keys = [
        "type",
        "key",
        "kind",
        "input_hash",
        "invocation_id",
        "invocation_completion",
    ];
    if obj.len() != expected_keys.len() || !expected_keys.iter().all(|k| obj.contains_key(*k)) {
        return Err("Prepared agent correlation is incomplete".to_string());
    }
    if key.is_empty()
        || obj.get("key").and_then(Value::as_str) != Some(key)
        || obj.get("type").and_then(Value::as_str) != Some("execution_effect_prepared")
        || obj.get("kind").and_then(Value::as_str) != Some("agent")
    {
        return Err("Prepared agent correlation is incomplete".to_string());
    }
    let hash_ok = obj
        .get("input_hash")
        .and_then(Value::as_str)
        .is_some_and(|h| {
            h.len() == 64 && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        });
    if !hash_ok {
        return Err("Prepared agent correlation is incomplete".to_string());
    }
    if validate_invocation_locator(event)?.is_none() {
        return Err("Prepared agent correlation is incomplete".to_string());
    }
    Ok(())
}

/// Pure-Rust port of `invocation_recovery::completion_binding`.
pub fn completion_binding(event: &Value) -> Result<Option<Value>, String> {
    let Some(ev_obj) = event.as_object() else {
        return Ok(None);
    };
    let Some(binding_val) = ev_obj.get("invocation_completion") else {
        return Ok(None);
    };
    let Some(binding) = binding_val.as_object() else {
        return Err("Invalid registered invocation completion binding".to_string());
    };
    let has_root = binding.contains_key("account_root_task_id");
    let expected_len = if has_root { 4 } else { 3 };
    if binding.len() != expected_len
        || !binding.contains_key("format")
        || !binding.contains_key("nonce")
        || !binding.contains_key("identity")
    {
        return Err("Invalid registered invocation completion binding".to_string());
    }
    if binding.get("format").and_then(Value::as_str) != Some(INVOCATION_COMPLETION_FORMAT) {
        return Err("Invalid registered invocation completion binding".to_string());
    }
    let nonce_ok = binding
        .get("nonce")
        .and_then(Value::as_str)
        .is_some_and(|n| {
            n.len() == 32 && n.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        });
    if !nonce_ok {
        return Err("Invalid registered invocation completion binding".to_string());
    }
    let Some(identity) = binding.get("identity").and_then(Value::as_object) else {
        return Err("Invalid registered invocation completion binding".to_string());
    };
    let id_keys = [
        "user_id",
        "conversation_id",
        "parent_task_id",
        "child_task_id",
        "archive_scope",
    ];
    if identity.len() != id_keys.len() || !id_keys.iter().all(|k| identity.contains_key(*k)) {
        return Err("Invalid registered invocation completion binding".to_string());
    }
    let Some(user_id) = identity.get("user_id").and_then(Value::as_i64) else {
        return Err("Invalid registered invocation completion binding".to_string());
    };
    if user_id < 1 {
        return Err("Invalid registered invocation completion binding".to_string());
    }
    for key in ["conversation_id", "parent_task_id", "child_task_id"] {
        let ok = identity
            .get(key)
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty() && s.chars().count() <= 512);
        if !ok {
            return Err("Invalid registered invocation completion binding".to_string());
        }
    }
    let child_task_id = identity
        .get("child_task_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let expected_scope = format!("invocation:{user_id}:{child_task_id}");
    if ev_obj.get("kind").and_then(Value::as_str) != Some("agent")
        || ev_obj.get("invocation_id").and_then(Value::as_str) != Some(child_task_id)
        || identity.get("archive_scope").and_then(Value::as_str) != Some(expected_scope.as_str())
    {
        return Err("Invalid registered invocation completion binding".to_string());
    }
    if has_root {
        let root_ok = binding
            .get("account_root_task_id")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty() && s.chars().count() <= 512);
        if !root_ok {
            return Err("Invalid invocation account root binding".to_string());
        }
    }
    Ok(Some(binding_val.clone()))
}

/// Pure-Rust port of `execution_journal::inspect_journal` segment splitting.
pub fn split_journal_segments(events: &[Value]) -> Result<Vec<Vec<Value>>, String> {
    let starts: Vec<usize> = events
        .iter()
        .enumerate()
        .filter(|(_, e)| e.get("type").and_then(Value::as_str) == Some("execution_journal_start"))
        .map(|(i, _)| i)
        .collect();
    if let Some(&first) = starts.first() {
        if events[first].get("continuation") == Some(&Value::Bool(true)) {
            return Err("Continuation has no preceding journal authority".to_string());
        }
    }
    if starts.len() <= 1 {
        return Ok(vec![events.to_vec()]);
    }
    if events[..starts[0]].iter().any(|e| {
        e.get("type")
            .and_then(Value::as_str)
            .is_some_and(|t| JOURNAL_EVENTS.contains(&t))
    }) {
        return Err("Execution journal precedes its header".to_string());
    }
    let mut segments = Vec::with_capacity(starts.len());
    for (idx, &start) in starts.iter().enumerate() {
        let end = if idx + 1 < starts.len() {
            starts[idx + 1]
        } else {
            events.len()
        };
        let seg = &events[start..end];
        if idx > 0 && seg[0].get("continuation") != Some(&Value::Bool(true)) {
            return Err("Conflicting continuation header".to_string());
        }
        segments.push(seg.to_vec());
    }
    Ok(segments)
}

/// Pure-Rust port of `execution_journal::_read_segment` event-stream state machine.
pub fn read_journal_segment(
    events: &[Value],
    definition: &Value,
    initial_context: &str,
    prior_records: Option<&Map<String, Value>>,
) -> Result<Value, String> {
    let starts: Vec<&Value> = events
        .iter()
        .filter(|e| e.get("type").and_then(Value::as_str) == Some("execution_journal_start"))
        .collect();
    if starts.len() != 1 {
        return Err("Run has no unambiguous execution journal".to_string());
    }
    let header = starts[0];
    let Some(header_obj) = header.as_object() else {
        return Err("Run has no unambiguous execution journal".to_string());
    };
    if header_obj.contains_key("launch_metadata") || header_obj.contains_key("launch_metadata_hash")
    {
        let meta = header_obj.get("launch_metadata");
        let meta_valid = meta.is_some_and(Value::is_object)
            && header_obj
                .get("launch_metadata_hash")
                .and_then(Value::as_str)
                == Some(fingerprint(meta.unwrap_or(&Value::Null)).as_str());
        if !meta_valid {
            return Err("Execution launch metadata does not match its witness".to_string());
        }
    }
    if header_obj.get("version").and_then(Value::as_i64) != Some(JOURNAL_VERSION)
        || header_obj.get("definition_hash").and_then(Value::as_str)
            != Some(fingerprint(definition).as_str())
        || header_obj.get("input_hash").and_then(Value::as_str)
            != Some(fingerprint(&json!(initial_context)).as_str())
    {
        return Err("Execution journal version or definition/input does not match".to_string());
    }

    let mut records: Map<String, Value> = prior_records.cloned().unwrap_or_default();
    let mut pending: Map<String, Value> = Map::new();
    let mut prepared: Map<String, Value> = Map::new();
    let mut account_frontiers: Vec<Value> = Vec::new();
    let mut ready = false;
    let mut seen_header = false;

    for event in events {
        let Some(ev_obj) = event.as_object() else {
            continue;
        };
        let Some(kind) = ev_obj.get("type").and_then(Value::as_str) else {
            continue;
        };
        if !JOURNAL_EVENTS.contains(&kind) {
            continue;
        }
        if kind == "execution_journal_start" {
            seen_header = true;
            continue;
        }
        if !seen_header {
            return Err("Execution journal precedes its header".to_string());
        }
        if kind == "execution_journal_ready" {
            let count_ok =
                ev_obj.get("seed_count").and_then(Value::as_u64) == Some(records.len() as u64);
            let hash_ok = ev_obj.get("seed_hash").and_then(Value::as_str)
                == Some(fingerprint(&Value::Object(records.clone())).as_str());
            if ready || !count_ok || !hash_ok {
                return Err("Incomplete or conflicting recovery seed".to_string());
            }
            ready = true;
            continue;
        }
        if kind == "execution_account_frontier" {
            if !ready {
                return Err("Execution account precedes ready admission".to_string());
            }
            account_frontiers.push(ev_obj.get("frontier").cloned().unwrap_or(Value::Null));
            continue;
        }

        let Some(key) = ev_obj
            .get("key")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            return Err("Execution receipt is missing its identity".to_string());
        };
        let Some(receipt_kind) = ev_obj.get("kind").and_then(Value::as_str) else {
            return Err("Unknown execution receipt kind".to_string());
        };
        if !matches!(receipt_kind, "agent" | "human" | "definition") {
            return Err("Unknown execution receipt kind".to_string());
        }

        if kind == "execution_effect_prepared" {
            if !ready
                || receipt_kind != "agent"
                || prepared.contains_key(key)
                || pending.contains_key(key)
                || records.contains_key(key)
            {
                return Err("Conflicting execution preparation".to_string());
            }
            let locator = validate_invocation_locator(event)?;
            let binding = completion_binding(event)?;
            if locator.is_none() != binding.is_none() {
                return Err("Execution preparation has incomplete invocation identity".to_string());
            }
            let mut entry = Map::new();
            for field in [
                "type",
                "key",
                "kind",
                "input_hash",
                "invocation_id",
                "invocation_completion",
            ] {
                if let Some(val) = ev_obj.get(field) {
                    entry.insert(field.into(), val.clone());
                }
            }
            prepared.insert(key.to_string(), Value::Object(entry));
            continue;
        }

        if kind == "execution_effect_started" {
            if let Some(prep_val) = prepared.remove(key) {
                if let Some(prep_obj) = prep_val.as_object() {
                    const ADMISSION_FIELDS: &[&str] = &[
                        "key",
                        "kind",
                        "input_hash",
                        "invocation_id",
                        "invocation_completion",
                    ];
                    let mismatch = ADMISSION_FIELDS
                        .iter()
                        .any(|f| prep_obj.get(*f) != ev_obj.get(*f));
                    if mismatch {
                        return Err("Execution admission changed its preparation".to_string());
                    }
                }
            }
            if !ready || pending.contains_key(key) || records.contains_key(key) {
                return Err("Conflicting execution admission".to_string());
            }
            validate_invocation_locator(event)?;
            completion_binding(event)?;
            let mut entry = Map::new();
            for field in [
                "type",
                "key",
                "kind",
                "input_hash",
                "invocation_id",
                "invocation_completion",
            ] {
                if let Some(val) = ev_obj.get(field) {
                    entry.insert(field.into(), val.clone());
                }
            }
            pending.insert(key.to_string(), Value::Object(entry));
            continue;
        }

        // execution_effect_completed
        if !ready && prior_records.is_some() {
            return Err("Same-log continuation cannot replace its seed".to_string());
        }
        let mut record = Map::new();
        for field in ["kind", "input_hash", "result"] {
            record.insert(
                field.into(),
                ev_obj.get(field).cloned().unwrap_or(Value::Null),
            );
        }
        if let Some(inv_id) = validate_invocation_locator(event)? {
            record.insert("invocation_id".into(), json!(inv_id));
        }
        if let Some(binding) = completion_binding(event)? {
            record.insert("invocation_completion".into(), binding);
        }
        if let Some(account) = ev_obj.get("execution_account") {
            record.insert("execution_account".into(), account.clone());
        }
        if records.contains_key(key) {
            return Err("Duplicate execution result".to_string());
        }
        if ready {
            let Some(admission_val) = pending.remove(key) else {
                return Err("Execution result has no matching admission".to_string());
            };
            let Some(admission_obj) = admission_val.as_object() else {
                return Err("Execution result has no matching admission".to_string());
            };
            let expected: Map<String, Value> = record
                .iter()
                .filter(|(k, _)| !matches!(k.as_str(), "result" | "execution_account"))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            let actual: Map<String, Value> = admission_obj
                .iter()
                .filter(|(k, _)| !matches!(k.as_str(), "type" | "key"))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            if actual != expected {
                return Err("Execution result has no matching admission".to_string());
            }
        }
        if !ready && ev_obj.get("inherited") != Some(&Value::Bool(true)) {
            return Err("Uncommitted recovery seed".to_string());
        }
        records.insert(key.to_string(), Value::Object(record));
    }

    if !ready {
        if prior_records.is_some() {
            return Ok(json!({
                "ready": false,
                "records": Value::Object(records),
                "pending": {},
                "prepared": {},
                "parent_run_id": "",
                "account_frontiers": account_frontiers,
            }));
        }
        let parent_val = header_obj.get("parent_run_id");
        if parent_val.and_then(Value::as_str) == Some("")
            && records.is_empty()
            && pending.is_empty()
        {
            return Ok(json!({
                "ready": false,
                "records": {},
                "pending": {},
                "prepared": {},
                "parent_run_id": "",
                "account_frontiers": account_frontiers,
            }));
        }
        let Some(parent_str) = parent_val.and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            return Err("Execution journal initialization did not commit".to_string());
        };
        return Ok(json!({
            "ready": false,
            "records": {},
            "pending": {},
            "prepared": {},
            "parent_run_id": parent_str,
            "account_frontiers": account_frontiers,
        }));
    }

    let prepared_filtered: Map<String, Value> = prepared
        .into_iter()
        .filter(|(_, v)| {
            v.as_object()
                .is_some_and(|o| o.contains_key("invocation_completion"))
        })
        .collect();

    Ok(json!({
        "ready": true,
        "records": Value::Object(records),
        "pending": Value::Object(pending),
        "prepared": Value::Object(prepared_filtered),
        "parent_run_id": "",
        "account_frontiers": account_frontiers,
    }))
}

/// Pure-Rust port of `recovery_account` frontier dominance selection.
pub fn select_recovery_account_frontier(
    snapshots: &[Value],
    whole_index: Option<usize>,
    has_missing: bool,
    bounded: bool,
) -> Result<Option<usize>, String> {
    if has_missing && bounded {
        return Err("Bounded Flow recovery has no spent-account evidence".to_string());
    }
    if snapshots.is_empty() {
        return Ok(None);
    }
    const COUNTERS: &[&str] = &["tokens", "tool_calls", "model_ordinal", "tool_ordinal"];
    let mut parsed_counters: Vec<[u64; 4]> = Vec::with_capacity(snapshots.len());
    for row in snapshots {
        let Some(obj) = row.as_object() else {
            return Err("Corrupt consumption frontier snapshot".to_string());
        };
        let mut vals = [0u64; 4];
        for (ci, key) in COUNTERS.iter().enumerate() {
            vals[ci] = match obj.get(*key) {
                None => 0,
                Some(v) => v
                    .as_u64()
                    .ok_or_else(|| format!("Corrupt consumption frontier counter '{key}'"))?,
            };
        }
        parsed_counters.push(vals);
    }
    let mut eligible: Vec<usize> = Vec::new();
    for (idx, row) in snapshots.iter().enumerate() {
        let complete = row
            .get("complete")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let settled = row.get("settled").and_then(Value::as_bool).unwrap_or(false);
        if !complete || !settled {
            continue;
        }
        let cur = parsed_counters[idx];
        let dominates_all = parsed_counters
            .iter()
            .all(|prior| (0..4).all(|ci| cur[ci] >= prior[ci]));
        if dominates_all {
            eligible.push(idx);
        }
    }
    if eligible.is_empty() {
        return Err("Flow recovery has no complete settled consumption frontier".to_string());
    }
    if let Some(wi) = whole_index {
        let whole_row = snapshots.get(wi);
        let whole_eligible =
            whole_row.is_some_and(|w| eligible.iter().any(|&i| snapshots.get(i) == Some(w)));
        if !whole_eligible {
            return Err(
                "Goal whole-account frontier is older than its completed receipts".to_string(),
            );
        }
        return Ok(Some(wi));
    }
    Ok(eligible.last().copied())
}
