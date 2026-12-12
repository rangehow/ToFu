//! Pure-Rust Turn projection & state helpers (no CPython dependency).
//!
//! Mirrors every projection, batch-progress, file-changes, steer, provenance,
//! frame-failure, recovery-blocker, and context-selection function from
//! `packages/tofu-turn-lifecycle/src`.

use std::collections::{BTreeSet, HashMap, HashSet};

use serde_json::{json, Map, Value};

use crate::text::{is_truthy, later_turn_preview, strict_i64};

pub const FRAME_LIMIT_FRAGMENT: &str = "frame exceeds the size limit";
pub const SETTLEABLE_BUDGET_REFUSAL: &str =
    "Turn reconstructed state exceeds its settleable snapshot budget";

pub const PROVENANCE_FIELDS: [(&str, &str); 8] = [
    ("_memoryPrefetch", "memoryPrefetch"),
    ("_mcpLoginHint", "mcpLoginHint"),
    ("_mcpToolsDelta", "mcpToolsDelta"),
    ("_projectPathChange", "projectPathChange"),
    ("_toolCatalogDelta", "toolCatalogDelta"),
    ("_preferencesApplied", "preferencesApplied"),
    ("_preferencesLearned", "preferencesLearned"),
    ("_relatedConversations", "relatedConversations"),
];

pub const PROJECTION_INJECTION_LANES: [(&str, &str, &str); 5] = [
    ("_inboxInjects", "_inboxInjects", "inbox"),
    ("_peerInjects", "_peerInjects", "peer"),
    ("_userSteerInjects", "_userSteerInjects", "user-steer"),
    (
        "_bgCommandInjects",
        "_bgCommandInjects",
        "background-command",
    ),
    ("_stallNudges", "_stallNudges", "stall-nudge"),
];

pub const PROJECTION_TASK_FIELDS: [(&str, &str); 18] = [
    ("segments", "segments"),
    ("usage", "usage"),
    ("model", "model"),
    ("_executionActualsComplete", "usageComplete"),
    ("provider_id", "providerId"),
    ("preset", "preset"),
    ("thinkingDepth", "thinkingDepth"),
    ("modifiedFiles", "modifiedFiles"),
    ("modifiedFilesTruncated", "modifiedFilesTruncated"),
    ("modifiedFileList", "modifiedFileList"),
    ("todoState", "todoState"),
    ("waitingOn", "waitingOn"),
    ("_fallback_model", "fallbackModel"),
    ("_fallback_from", "fallbackFrom"),
    ("_fallback_reason", "fallbackReason"),
    ("_fallback_kind", "fallbackKind"),
    ("_lastRoundUsage", "lastRoundUsage"),
    ("_route_snapshot", "routeSnapshot"),
];

pub const BATCH_KEYS: [&str; 4] = ["batchItem", "batchDone", "batchTotal", "batchOk"];

pub const BATCH_PROGRESS_FIELDS: [&str; 4] = [
    "_batchTotal",
    "_batchDone",
    "_batchFailed",
    "_batchFailedOrdinals",
];

pub const BATCH_TERMINAL_STATUSES: [&str; 10] = [
    "done",
    "completed",
    "error",
    "failed",
    "rejected",
    "cancelled",
    "canceled",
    "aborted",
    "interrupted",
    "unanswerable",
];

pub const TRANSIENT_OUTPUT_FIELDS: [&str; 3] = [
    "_partialOutput",
    "_partialOutputTotalChars",
    "_partialOutputTruncated",
];

pub type BatchRoundKey = (String, String, String, Option<i64>);

/// Cumulative `(content, thinking)` for a DELTA-class write.
pub fn delta_text_fields(task: &Value, previous: &Value) -> (Value, Value) {
    let owns_visible = task.get("_turnVisibleRunTurnIds").is_some_and(is_truthy);
    if owns_visible {
        let content = previous
            .get("content")
            .cloned()
            .unwrap_or_else(|| Value::String(String::new()));
        let thinking = previous
            .get("thinking")
            .cloned()
            .unwrap_or_else(|| Value::String(String::new()));
        return (content, thinking);
    }
    let content = match task.get("content") {
        Some(v) if is_truthy(v) => v.clone(),
        _ => Value::String(String::new()),
    };
    let thinking = match task.get("thinking") {
        Some(v) if !v.is_null() => v.clone(),
        _ => previous
            .get("thinking")
            .cloned()
            .unwrap_or_else(|| Value::String(String::new())),
    };
    (content, thinking)
}

/// Preview line from a projection object's `content` string.
pub fn later_turn_preview_from_projection(projection: &Value) -> String {
    match projection.get("content").and_then(Value::as_str) {
        Some(content) => later_turn_preview(content),
        None => String::new(),
    }
}

/// Copy a display-only injection lane and assign durable, disambiguated `blockId`.
pub fn projection_injection_records(records: &Value, channel: &str) -> Value {
    let Some(items) = records.as_array() else {
        return records.clone();
    };
    let mut claimed: HashMap<String, i64> = HashMap::new();
    let mut out = Vec::with_capacity(items.len());
    for record in items {
        let Some(obj) = record.as_object() else {
            out.push(record.clone());
            continue;
        };
        let mut copy = obj.clone();
        let round_token = match obj.get("round").and_then(strict_i64) {
            Some(n) if n >= 0 => n.to_string(),
            _ => "unknown".to_owned(),
        };
        let declared = obj
            .get("blockId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let preferred = match declared {
            Some(s) => s.to_owned(),
            None => format!("injection:{channel}:round-{round_token}"),
        };
        let occ = claimed.get(&preferred).copied().unwrap_or(0) + 1;
        claimed.insert(preferred.clone(), occ);
        let block_id = if occ == 1 {
            preferred
        } else {
            format!("{preferred}~{occ}")
        };
        copy.insert("blockId".to_owned(), Value::String(block_id));
        out.push(Value::Object(copy));
    }
    Value::Array(out)
}

/// Fold confirmed steer delivery into its accepted pending card.
pub fn merge_user_steer_records(previous: &Value, local: &Value) -> Value {
    let Some(local_arr) = local.as_array() else {
        return local.clone();
    };
    let mut result: Vec<Value> = previous
        .as_array()
        .map(|arr| arr.to_vec())
        .unwrap_or_default();
    let mut index_by_id: HashMap<String, usize> = HashMap::new();
    for (idx, item) in result.iter().enumerate() {
        if let Some(block_id) = item
            .as_object()
            .and_then(|m| m.get("blockId"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            index_by_id.insert(block_id.to_owned(), idx);
        }
    }
    for item in local_arr {
        let Some(obj) = item.as_object() else {
            result.push(item.clone());
            continue;
        };
        let mut stripped = obj.clone();
        stripped.remove("author");
        let block_id = stripped
            .get("blockId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let Some(block_id) = block_id else {
            result.push(Value::Object(stripped));
            continue;
        };
        let Some(&idx) = index_by_id.get(&block_id) else {
            index_by_id.insert(block_id, result.len());
            result.push(Value::Object(stripped));
            continue;
        };
        let current_state = result[idx]
            .as_object()
            .and_then(|m| m.get("deliveryState"))
            .and_then(Value::as_str);
        let next_state = stripped.get("deliveryState").and_then(Value::as_str);
        let is_settled = |s: Option<&str>| matches!(s, Some("delivered" | "queued"));
        if is_settled(current_state) && next_state == Some("pending") {
            continue;
        }
        if is_settled(current_state) && is_settled(next_state) && current_state != next_state {
            continue;
        }
        if let Some(current_obj) = result[idx].as_object() {
            let mut merged = current_obj.clone();
            for (k, v) in stripped {
                merged.insert(k, v);
            }
            result[idx] = Value::Object(merged);
        }
    }
    Value::Array(result)
}

/// Keep every stored steer `author` through a whole-projection client edit.
/// Returns `(changed, updated_projection)`.
pub fn projection_with_committed_steer_authors(
    projection: &Value,
    authority: &Value,
) -> (bool, Value) {
    let Some(proj_obj) = projection.as_object() else {
        return (false, projection.clone());
    };
    let Some(records) = proj_obj.get("_userSteerInjects").and_then(Value::as_array) else {
        return (false, projection.clone());
    };
    let mut authors: HashMap<String, Value> = HashMap::new();
    if let Some(stored) = authority
        .as_object()
        .and_then(|m| m.get("_userSteerInjects"))
        .and_then(Value::as_array)
    {
        for rec in stored {
            if let Some(m) = rec.as_object() {
                if let (Some(bid), Some(author)) =
                    (m.get("blockId").and_then(Value::as_str), m.get("author"))
                {
                    authors.insert(bid.to_owned(), author.clone());
                }
            }
        }
    }
    let mut kept = Vec::with_capacity(records.len());
    let mut changed = false;
    for rec in records {
        let Some(rec_obj) = rec.as_object() else {
            kept.push(rec.clone());
            continue;
        };
        let block_id = rec_obj.get("blockId").and_then(Value::as_str);
        let author = block_id.and_then(|k| authors.get(k));
        if author.is_none() && rec_obj.contains_key("author") {
            let mut copy = rec_obj.clone();
            copy.remove("author");
            kept.push(Value::Object(copy));
            changed = true;
        } else if let Some(author) = author {
            if rec_obj.get("author") != Some(author) {
                let mut copy = rec_obj.clone();
                copy.insert("author".to_owned(), author.clone());
                kept.push(Value::Object(copy));
                changed = true;
            } else {
                kept.push(rec.clone());
            }
        } else {
            kept.push(rec.clone());
        }
    }
    if !changed {
        return (false, projection.clone());
    }
    let mut copy = proj_obj.clone();
    copy.insert("_userSteerInjects".to_owned(), Value::Array(kept));
    (true, Value::Object(copy))
}

/// Merge task provenance fields into previous provenance dict.
/// Returns `(changed_to_new, value)`. When unchanged, returns `(false, previous.clone())`.
pub fn projection_provenance(task: &Value, previous: &Value) -> (bool, Value) {
    let mut provenance = previous.as_object().cloned().unwrap_or_default();
    for (source, target) in PROVENANCE_FIELDS {
        if let Some(val) = task.get(source) {
            if !val.is_null() {
                provenance.insert(target.to_owned(), val.clone());
            }
        }
    }
    let block_present = provenance.get("blockId").is_some_and(is_truthy);
    if provenance.len() <= usize::from(block_present) {
        return (false, previous.clone());
    }
    provenance.insert("blockId".to_owned(), Value::String("provenance".to_owned()));
    (true, Value::Object(provenance))
}

pub fn is_host_file_change(entry: &Value) -> bool {
    let Some(obj) = entry.as_object() else {
        return false;
    };
    if let Some(source) = obj.get("source") {
        if !source.is_null() && source.as_str() != Some("local") {
            return false;
        }
    }
    let root = match obj.get("rootPath") {
        Some(v) if is_truthy(v) => value_to_py_str(v),
        _ => String::new(),
    };
    !root.starts_with("remote:")
}

pub fn local_undo_available(files: &Value, truncated: bool) -> bool {
    if truncated {
        return false;
    }
    let Some(arr) = files.as_array() else {
        return false;
    };
    if arr.is_empty() {
        return false;
    }
    for row in arr {
        if !is_host_file_change(row) {
            return false;
        }
        let Some(obj) = row.as_object() else {
            return false;
        };
        if let Some(Value::Bool(false)) = obj.get("undoAvailable") {
            return false;
        }
    }
    true
}

pub fn file_changes_block(task_id: &str, projection: &Value) -> Option<Value> {
    let proj_obj = projection.as_object()?;
    let modified = proj_obj.get("modifiedFileList")?.as_array()?;
    let count = proj_obj
        .get("modifiedFiles")
        .and_then(strict_i64)
        .filter(|&c| c >= 0)
        .unwrap_or(0);
    let previous = proj_obj
        .get("fileChanges")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let next_files = Value::Array(modified.clone());
    let truncated = proj_obj
        .get("modifiedFilesTruncated")
        .is_some_and(is_truthy);
    let same_operation = !task_id.is_empty()
        && previous.get("taskId").and_then(Value::as_str) == Some(task_id)
        && previous.get("files") == Some(&next_files);
    let mut fc = Map::new();
    fc.insert(
        "blockId".to_owned(),
        Value::String("file-changes".to_owned()),
    );
    if !task_id.is_empty() {
        fc.insert("taskId".to_owned(), Value::String(task_id.to_owned()));
    }
    fc.insert(
        "count".to_owned(),
        Value::from(count.max(modified.len() as i64)),
    );
    fc.insert("state".to_owned(), Value::String("applied".to_owned()));
    fc.insert("files".to_owned(), next_files.clone());
    if !local_undo_available(&next_files, truncated) {
        fc.insert("undoAvailable".to_owned(), Value::Bool(false));
    }
    if truncated {
        fc.insert("truncated".to_owned(), Value::Bool(true));
    }
    if same_operation {
        for key in ["state", "commandId", "error", "effect"] {
            if let Some(val) = previous.get(key) {
                fc.insert(key.to_owned(), val.clone());
            }
        }
    }
    Some(Value::Object(fc))
}

pub fn is_batch_item_progress(event: &Value) -> bool {
    let Some(obj) = event.as_object() else {
        return false;
    };
    if obj.get("type").and_then(Value::as_str) != Some("tool_progress") {
        return false;
    }
    BATCH_KEYS.iter().any(|k| obj.contains_key(*k))
}

pub fn task_event_projection_is_progress(event: &Value) -> bool {
    let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
    if kind == "tool_progress" {
        let status = event.get("status").is_some_and(is_truthy);
        if status || is_batch_item_progress(event) {
            return false;
        }
    }
    matches!(kind, "delta" | "program_output" | "tool_progress")
}

fn optional_text_field(val: Option<&Value>) -> Option<String> {
    match val {
        Some(v) if is_truthy(v) => v.as_str().map(str::to_owned),
        _ => Some(String::new()),
    }
}

fn optional_text2(first: Option<&Value>, second: Option<&Value>) -> Option<String> {
    if let Some(v) = first {
        if is_truthy(v) {
            return v.as_str().map(str::to_owned);
        }
    }
    optional_text_field(second)
}

fn or_text(val: Option<&Value>) -> String {
    match val {
        Some(v) if is_truthy(v) => v.as_str().map(str::to_owned).unwrap_or_default(),
        _ => String::new(),
    }
}

fn or_text2(first: Option<&Value>, second: Option<&Value>) -> String {
    if let Some(v) = first {
        if is_truthy(v) {
            if let Some(s) = v.as_str() {
                return s.to_owned();
            }
        }
    }
    or_text(second)
}

pub fn batch_round_key(row: &Value) -> Option<BatchRoundKey> {
    let obj = row.as_object()?;
    let attempt = optional_text2(obj.get("attemptId"), obj.get("_attemptId"))?;
    let task_id = optional_text2(obj.get("taskId"), obj.get("_taskId"))?;
    let call = optional_text_field(obj.get("toolCallId"))?;
    let number = obj.get("roundNum").and_then(strict_i64);
    if call.is_empty() && number.is_none() {
        return None;
    }
    Some((attempt, task_id, call, number))
}

fn is_terminal_round_status(row: &Value) -> bool {
    row.get("status")
        .and_then(Value::as_str)
        .is_some_and(|s| BATCH_TERMINAL_STATUSES.contains(&s))
}

pub fn batch_progress_target(rows: &[Value], task: &Value, event: &Value) -> Option<usize> {
    let attempt = or_text2(task.get("_attemptId"), task.get("attemptId"));
    let task_id = or_text2(task.get("id"), task.get("taskId"));
    if let Some(val) = event.get("attemptId") {
        if is_truthy(val) && val.as_str() != Some(attempt.as_str()) {
            return None;
        }
    }
    if let Some(val) = event.get("taskId") {
        if is_truthy(val) && val.as_str() != Some(task_id.as_str()) {
            return None;
        }
    }
    let call_opt = optional_text_field(event.get("toolCallId"))?;
    let number = event.get("roundNum").and_then(strict_i64);
    if call_opt.is_empty() && number.is_none() {
        return None;
    }
    let mut matches = Vec::new();
    for (idx, row) in rows.iter().enumerate() {
        let Some(obj) = row.as_object() else {
            continue;
        };
        let row_attempt = or_text2(obj.get("attemptId"), obj.get("_attemptId"));
        let row_task = or_text2(obj.get("taskId"), obj.get("_taskId"));
        if row_attempt != attempt || row_task != task_id {
            continue;
        }
        if !call_opt.is_empty()
            && obj.get("toolCallId").and_then(Value::as_str) != Some(call_opt.as_str())
        {
            continue;
        }
        if let Some(n) = number {
            if obj.get("roundNum").and_then(strict_i64) != Some(n) {
                continue;
            }
        }
        matches.push(idx);
    }
    if matches.len() == 1 {
        Some(matches[0])
    } else {
        None
    }
}

pub fn merge_batch_progress(
    rows: &[Value],
    previous_rows: &Value,
    task: &Value,
    event: &Value,
) -> Vec<Value> {
    let mut old: HashMap<BatchRoundKey, Vec<&Value>> = HashMap::new();
    if let Some(prev_arr) = previous_rows.as_array() {
        for row in prev_arr {
            if let Some(key) = batch_round_key(row) {
                old.entry(key).or_default().push(row);
            }
        }
    }
    let mut current: HashMap<BatchRoundKey, Vec<usize>> = HashMap::new();
    for (idx, row) in rows.iter().enumerate() {
        if let Some(key) = batch_round_key(row) {
            current.entry(key).or_default().push(idx);
        }
    }
    let mut result = rows.to_vec();
    let terminal_event = matches!(
        event.get("type").and_then(Value::as_str),
        Some("done" | "error" | "aborted")
    );
    let is_batch_ev = is_batch_item_progress(event);
    for (key, positions) in current {
        let Some(prev_list) = old.get(&key) else {
            continue;
        };
        if positions.len() != 1 || prev_list.len() != 1 {
            continue;
        }
        let idx = positions[0];
        let prev = prev_list[0];
        let Some(prev_obj) = prev.as_object() else {
            continue;
        };
        let has_batch = BATCH_PROGRESS_FIELDS
            .iter()
            .any(|f| prev_obj.contains_key(*f));
        if !has_batch {
            if is_batch_ev
                && is_terminal_round_status(prev)
                && !is_terminal_round_status(&result[idx])
            {
                result[idx] = prev.clone();
            }
            continue;
        }
        let mut row_obj =
            if is_terminal_round_status(prev) && !is_terminal_round_status(&result[idx]) {
                prev_obj.clone()
            } else {
                result[idx].as_object().cloned().unwrap_or_default()
            };
        for field in BATCH_PROGRESS_FIELDS {
            if let Some(val) = prev_obj.get(field) {
                row_obj.insert(field.to_owned(), val.clone());
            }
        }
        let row_val_status_term = row_obj
            .get("status")
            .and_then(Value::as_str)
            .is_some_and(|s| BATCH_TERMINAL_STATUSES.contains(&s));
        if terminal_event || row_val_status_term {
            row_obj.remove("_batchFailedOrdinals");
        }
        result[idx] = Value::Object(row_obj);
    }

    if !is_batch_ev || task.get("aborted").is_some_and(is_truthy) {
        return result;
    }
    let Some(total) = event.get("batchTotal").and_then(strict_i64) else {
        return result;
    };
    let Some(ordinal) = event.get("batchDone").and_then(strict_i64) else {
        return result;
    };
    if total < 1 || ordinal < 1 || ordinal > total {
        return result;
    }
    let Some(idx) = batch_progress_target(&result, task, event) else {
        return result;
    };
    let Some(mut row_obj) = result[idx].as_object().cloned() else {
        return result;
    };
    if row_obj
        .get("status")
        .and_then(Value::as_str)
        .is_some_and(|s| BATCH_TERMINAL_STATUSES.contains(&s))
    {
        return result;
    }
    if let Some(existing) = row_obj.get("_batchTotal") {
        if existing.as_i64() != Some(total) {
            return result;
        }
    }
    row_obj.insert("_batchTotal".to_owned(), Value::from(total));
    let done = row_obj.get("_batchDone").and_then(strict_i64).unwrap_or(0);
    row_obj.insert("_batchDone".to_owned(), Value::from(done.max(ordinal)));
    if event.get("batchOk") == Some(&Value::Bool(false)) {
        let mut ordinals: BTreeSet<i64> = BTreeSet::new();
        if let Some(failed) = row_obj.get("_batchFailedOrdinals") {
            let parsed_arr = match failed {
                Value::String(s) => serde_json::from_str::<Value>(s).ok(),
                Value::Array(_) => Some(failed.clone()),
                _ => None,
            };
            if let Some(Value::Array(vals)) = parsed_arr {
                for v in vals {
                    if let Some(n) = strict_i64(&v) {
                        if 1 <= n && n <= total {
                            ordinals.insert(n);
                        }
                    }
                }
            }
        }
        ordinals.insert(ordinal);
        let encoded = serde_json::to_string(&ordinals.iter().copied().collect::<Vec<_>>())
            .unwrap_or_else(|_| "[]".to_owned());
        row_obj.insert("_batchFailedOrdinals".to_owned(), Value::String(encoded));
        let prior = row_obj
            .get("_batchFailed")
            .and_then(strict_i64)
            .unwrap_or(0);
        row_obj.insert(
            "_batchFailed".to_owned(),
            Value::from(prior.max(ordinals.len() as i64)),
        );
    }
    result[idx] = Value::Object(row_obj);
    result
}

pub fn trim_tool_round_copy(row: &Value) -> Value {
    let Some(obj) = row.as_object() else {
        return row.clone();
    };
    let closed = obj.contains_key("_toolResultPublicationClosed");
    let done = obj.get("status").and_then(Value::as_str) == Some("done");
    let transient = done && TRANSIENT_OUTPUT_FIELDS.iter().any(|f| obj.contains_key(*f));
    if !closed && !transient {
        return row.clone();
    }
    let mut copy = obj.clone();
    copy.remove("_toolResultPublicationClosed");
    if done {
        for f in TRANSIENT_OUTPUT_FIELDS {
            copy.remove(f);
        }
    }
    Value::Object(copy)
}

pub fn trimmed_tool_rounds(rows: &[Value]) -> Vec<Value> {
    rows.iter().map(trim_tool_round_copy).collect()
}

pub fn segments_without_round_mirror(segments: &[Value]) -> Vec<Value> {
    segments
        .iter()
        .map(|seg| match seg.as_object() {
            Some(obj) if obj.contains_key("_round") => {
                let mut copy = obj.clone();
                copy.remove("_round");
                Value::Object(copy)
            }
            _ => seg.clone(),
        })
        .collect()
}

pub fn is_frame_overflow_error(code: &str, message: &str) -> bool {
    code == "storage_payload_too_large"
        || (code == "database_protocol_error"
            && message.to_lowercase().contains(FRAME_LIMIT_FRAGMENT))
}

pub fn is_settleable_budget_refusal(code: &str, message: &str) -> bool {
    code == "database_resource_exhausted" && message == SETTLEABLE_BUDGET_REFUSAL
}

pub fn refused_frame_is_loggable(
    code: &str,
    message: &str,
    has_task_event: bool,
    barrier: bool,
) -> bool {
    is_settleable_budget_refusal(code, message) && has_task_event && !barrier
}

pub fn carried_evidence_reference(
    event_kind: &str,
    task_event: Option<&Value>,
    structural_types: &[String],
) -> Option<Value> {
    let te = task_event?.as_object()?;
    if !structural_types.iter().any(|s| s == event_kind) {
        return None;
    }
    if !te.get("event").is_some_and(Value::is_object) {
        return None;
    }
    let task_id = te
        .get("task_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    let sequence = te
        .get("sequence")
        .and_then(strict_i64)
        .filter(|&s| s >= 0)?;
    Some(json!({
        "taskId": task_id,
        "sequence": sequence,
    }))
}

pub fn projection_update_event_payload(
    phase: &Value,
    event_kind: &str,
    raw_event: &Value,
    task_event: Option<&Value>,
    debug_events: &[String],
    structural_types: &[String],
    reference_key: &str,
) -> Value {
    let mut payload = Map::new();
    payload.insert("phase".to_owned(), phase.clone());
    payload.insert(
        "updateKind".to_owned(),
        Value::String(event_kind.to_owned()),
    );
    if debug_events.iter().any(|s| s == event_kind) {
        match carried_evidence_reference(event_kind, task_event, structural_types) {
            Some(reference) => {
                payload.insert(reference_key.to_owned(), reference);
            }
            None => {
                payload.insert("event".to_owned(), raw_event.clone());
            }
        }
    }
    Value::Object(payload)
}

/// Validate a cached `_turnProjectionState` dict for `(attempt_id, user_id, task_turn_id)`.
pub fn validate_task_projection_state(
    state: &Value,
    attempt_id: &str,
    user_id: i64,
    task_turn_id: &str,
) -> bool {
    let Some(obj) = state.as_object() else {
        return false;
    };
    let Some(rev) = obj.get("projectionRevision").and_then(strict_i64) else {
        return false;
    };
    if rev < 0 {
        return false;
    }
    if !obj.get("projection").is_some_and(Value::is_object) {
        return false;
    }
    if obj.get("attemptId").and_then(Value::as_str) != Some(attempt_id) {
        return false;
    }
    if obj.get("userId").and_then(strict_i64) != Some(user_id) {
        return false;
    }
    if let Some(seg) = obj.get("segmentsStable") {
        if !seg.is_boolean() {
            return false;
        }
    }
    task_turn_id.is_empty() || obj.get("turnId").and_then(Value::as_str) == Some(task_turn_id)
}

/// Extract `(projectionRevision, steer_records)` from `_turnProjectionState` if attempt matches.
pub fn executor_written_steers(task: &Value) -> Option<(i64, Vec<Value>)> {
    let state = task.get("_turnProjectionState")?.as_object()?;
    let task_attempt = task.get("_attemptId");
    let state_attempt = state.get("attemptId");
    let same = match (task_attempt, state_attempt) {
        (Some(a), Some(b)) => a == b,
        (None, None) => true,
        (None, Some(Value::Null)) | (Some(Value::Null), None) => true,
        _ => false,
    };
    if !same {
        return None;
    }
    let revision = state.get("projectionRevision").and_then(strict_i64)?;
    let projection = state.get("projection")?.as_object()?;
    let records = projection
        .get("_userSteerInjects")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Some((revision, records))
}

/// Build the remembered `_turnProjectionState` envelope metadata.
pub fn build_projection_state_meta(
    task: &Value,
    turn: &Value,
    attempt_id: &str,
    user_id: i64,
    projection_revision: i64,
    segments_stable: bool,
) -> Value {
    let conv_id = first_truthy_str(turn.get("conversationId"), task.get("convId"), "");
    let turn_id = first_truthy_str(turn.get("turnId"), task.get("_turnId"), "");
    let actor = first_truthy_str(turn.get("actor"), task.get("_turnActor"), "assistant");
    json!({
        "attemptId": attempt_id,
        "userId": user_id,
        "conversationId": conv_id,
        "turnId": turn_id,
        "actor": actor,
        "projectionRevision": projection_revision,
        "segmentsStable": segments_stable,
    })
}

fn first_truthy_str(a: Option<&Value>, b: Option<&Value>, default: &str) -> String {
    for candidate in [a, b].into_iter().flatten() {
        if is_truthy(candidate) {
            return value_to_py_str(candidate);
        }
    }
    default.to_owned()
}

pub fn value_to_py_str(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Pure base fold for `_task_projection` (everything except Python-only callbacks
/// `compact_tool_rounds_for_frame_budget` / `public_todo_state` / `cost` / `timeline` / `trace` / `stable_segments`).
#[allow(clippy::too_many_arguments)]
pub fn task_projection_base_pure(
    task: &Value,
    previous: &Value,
    raw_event: Option<&Value>,
    owns_visible_run_turns: bool,
    trimmed_merged_rounds: &[Value],
) -> Value {
    let mut projection = previous.as_object().cloned().unwrap_or_default();
    let (content, thinking) = delta_text_fields(task, previous);
    let empty_ev = Value::Object(Map::new());
    let ev = raw_event.unwrap_or(&empty_ev);
    let mut previous_batch_rounds = previous.get("toolRounds").cloned().unwrap_or(Value::Null);
    if is_batch_item_progress(ev)
        && ev.get("status").is_some_and(is_truthy)
        && previous_batch_rounds.is_array()
    {
        if let Some(prev_arr) = previous_batch_rounds.as_array() {
            let folded = merge_batch_progress(prev_arr, &previous_batch_rounds, task, ev);
            previous_batch_rounds = Value::Array(folded);
        }
    }
    let merged = merge_batch_progress(trimmed_merged_rounds, &previous_batch_rounds, task, ev);
    projection.insert("content".to_owned(), content);
    projection.insert("thinking".to_owned(), thinking);
    projection.insert("toolRounds".to_owned(), Value::Array(merged));

    if let Some(mcp_images) = task.get("_mcpImages") {
        if !mcp_images.is_null() {
            let images = mcp_images.as_array().cloned().unwrap_or_default();
            projection.insert("images".to_owned(), Value::Array(images));
        }
    }
    let skip_visible = [
        "segments",
        "modifiedFiles",
        "modifiedFileList",
        "modifiedFilesTruncated",
        "todoState",
    ];
    for (source, target) in PROJECTION_TASK_FIELDS {
        if owns_visible_run_turns && skip_visible.contains(&source) {
            continue;
        }
        if let Some(val) = task.get(source) {
            if !val.is_null() {
                projection.insert(target.to_owned(), val.clone());
            }
        }
    }
    Value::Object(projection)
}

/// Pure tail fold for `_task_projection`: injection lanes, provenance, and `fileChanges`.
pub fn task_projection_tail_pure(
    projection: &Value,
    task: &Value,
    previous: &Value,
    raw_event: Option<&Value>,
    bg_receipt: Option<&Value>,
) -> Value {
    let mut proj = projection.as_object().cloned().unwrap_or_default();
    let background_event = raw_event
        .and_then(|e| e.get("type"))
        .and_then(Value::as_str)
        == Some("background_command_inject");

    for (source, target, channel) in PROJECTION_INJECTION_LANES {
        let mut records = match task.get(source) {
            Some(v) if !v.is_null() => Some(v.clone()),
            _ => proj.get(target).cloned(),
        };
        let prev_records = previous.get(target);
        if source == "_bgCommandInjects"
            && (records.is_some() || prev_records.is_some() || background_event)
        {
            let prev_val = prev_records.cloned().unwrap_or(Value::Null);
            let committed = projection_injection_records(&prev_val, channel);
            let local = match &records {
                Some(r) => projection_injection_records(r, channel),
                None => Value::Array(Vec::new()),
            };
            let mut merged = Vec::new();
            let mut known: HashSet<String> = HashSet::new();
            if let Some(arr) = committed.as_array() {
                for item in arr {
                    if let Some(bid) = item
                        .as_object()
                        .and_then(|m| m.get("blockId"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        known.insert(bid.to_owned());
                    }
                    merged.push(item.clone());
                }
            }
            if let Some(arr) = local.as_array() {
                for item in arr {
                    let bid = item
                        .as_object()
                        .and_then(|m| m.get("blockId"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty());
                    if bid.is_none_or(|b| !known.contains(b)) {
                        merged.push(item.clone());
                    }
                }
            }
            if background_event {
                if let Some(receipt) = bg_receipt {
                    let receipt_id = receipt
                        .as_object()
                        .and_then(|m| m.get("blockId"))
                        .and_then(Value::as_str);
                    merged.retain(|item| {
                        item.as_object()
                            .and_then(|m| m.get("blockId"))
                            .and_then(Value::as_str)
                            != receipt_id
                    });
                    merged.push(receipt.clone());
                }
            }
            records = Some(Value::Array(merged));
        }
        if source == "_userSteerInjects" {
            if let Some(r) = records {
                let prev_val = prev_records.cloned().unwrap_or(Value::Null);
                records = Some(merge_user_steer_records(&prev_val, &r));
            }
        }
        if let Some(r) = records {
            proj.insert(target.to_owned(), projection_injection_records(&r, channel));
        }
    }

    let prev_prov = proj.get("provenance").cloned().unwrap_or(Value::Null);
    let (_, provenance) = projection_provenance(task, &prev_prov);
    if !provenance.is_null() {
        proj.insert("provenance".to_owned(), provenance);
    }

    let task_id = task
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            task.get("taskId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("");
    let proj_val = Value::Object(proj);
    if let Some(fc) = file_changes_block(task_id, &proj_val) {
        let mut proj = match proj_val {
            Value::Object(m) => m,
            _ => unreachable!(),
        };
        proj.insert("fileChanges".to_owned(), fc);
        Value::Object(proj)
    } else {
        proj_val
    }
}

/// Pure decision helper for `_frame_projection`: determines which branch to take
/// (`aborted_noop`, `terminal_noop`, `batch_patch`, `slim`, or `full`).
pub fn frame_projection_plan(
    source: &Value,
    previous: &Value,
    raw_event: &Value,
    mut slim: bool,
    oversize_circuit_open: bool,
) -> Value {
    if is_batch_item_progress(raw_event) {
        if source.get("aborted").is_some_and(is_truthy) {
            return json!({"mode": "noop"});
        }
        let rows = previous
            .get("toolRounds")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let target = batch_progress_target(&rows, source, raw_event);
        if let Some(idx) = target {
            if is_terminal_round_status(&rows[idx]) {
                return json!({"mode": "noop"});
            }
        }
        let has_status = raw_event.get("status").is_some_and(is_truthy);
        if !has_status && target.is_some() {
            return json!({"mode": "batch_patch"});
        }
        slim = false;
    }
    let (content, thinking) = delta_text_fields(source, previous);
    if slim && !oversize_circuit_open {
        let prev_content = previous.get("content").is_some_and(is_truthy);
        let prev_thinking = previous.get("thinking").is_some_and(is_truthy);
        if (is_truthy(&content) && !prev_content) || (is_truthy(&thinking) && !prev_thinking) {
            slim = false;
        }
    }
    if slim {
        json!({
            "mode": "slim",
            "projection": {
                "content": content,
                "thinking": thinking,
            }
        })
    } else {
        json!({"mode": "full"})
    }
}

/// Pure logic for `automatic_recovery_blocker(error, rejection)`.
pub fn automatic_recovery_blocker(error: &Value, rejection: Option<&Value>) -> Option<Value> {
    let err_obj = error.as_object()?;
    if let Some(rej_obj) = rejection.and_then(Value::as_object) {
        if rej_obj.get("kind").and_then(Value::as_str) == Some("git_guard") {
            let cond = rej_obj
                .get("condition")
                .filter(|v| is_truthy(v))
                .cloned()
                .unwrap_or_else(|| Value::String("git_guard_condition_changed".to_owned()));
            return Some(json!({
                "kind": "git_guard",
                "condition": cond,
                "retryPolicy": {"mode": "after_condition_change", "automatic": false},
            }));
        }
    }
    if let Some(policy) = err_obj.get("retryPolicy").and_then(Value::as_object) {
        if policy.get("automatic") == Some(&Value::Bool(false)) {
            return Some(Value::Object(err_obj.clone()));
        }
    }
    let protocol_failure = err_obj.get("context").and_then(Value::as_str)
        == Some("request-prepare")
        && ["detail", "raw", "code"].iter().any(|field| {
            err_obj
                .get(*field)
                .filter(|v| is_truthy(v))
                .map(value_to_py_str)
                .is_some_and(|s| s.starts_with("protocol_conversion:"))
        });
    let exhausted = err_obj.get("autoRetryExhausted").is_some_and(is_truthy);
    let non_retryable = err_obj.get("retryable") == Some(&Value::Bool(false))
        && err_obj.get("code").and_then(Value::as_str) != Some("task_start_failed");
    if protocol_failure || exhausted || non_retryable {
        let mut out = err_obj.clone();
        out.insert(
            "retryPolicy".to_owned(),
            json!({"mode": "manual", "automatic": false}),
        );
        return Some(Value::Object(out));
    }
    None
}

/// Pure lane-prefix selection for `build_api_messages`.
pub fn select_turn_context_indices(turns: &[Value], turn_id: &str) -> Option<Value> {
    let target_idx = turns
        .iter()
        .position(|t| t.get("turnId").and_then(Value::as_str) == Some(turn_id))?;
    let target = &turns[target_idx];
    let lane_id = target
        .get("laneId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("main");
    let parent_turn_id = target.get("parentTurnId").and_then(Value::as_str);
    let direct_parent_idx = parent_turn_id.and_then(|pid| {
        turns
            .iter()
            .position(|t| t.get("turnId").and_then(Value::as_str) == Some(pid))
    });
    let parent_proj = direct_parent_idx
        .and_then(|idx| turns[idx].get("projection"))
        .and_then(Value::as_object);
    let plan_fresh = parent_proj
        .and_then(|p| p.get("planExecution"))
        .and_then(Value::as_object)
        .and_then(|pe| pe.get("contextMode"))
        .and_then(Value::as_str)
        == Some("fresh");
    let has_usage_recovery = parent_proj
        .and_then(|p| p.get("usageRecovery"))
        .is_some_and(Value::is_object);

    let mut indices = Vec::new();
    if plan_fresh {
        if let Some(pidx) = direct_parent_idx {
            indices.push(pidx);
        }
        indices.push(target_idx);
    } else {
        if lane_id != "main" {
            let first_lane = turns
                .iter()
                .find(|t| t.get("laneId").and_then(Value::as_str) == Some(lane_id));
            let branch_parent_id = first_lane
                .and_then(|t| t.get("parentTurnId"))
                .and_then(Value::as_str);
            if let Some(bpid) = branch_parent_id {
                if let Some(bp) = turns
                    .iter()
                    .find(|t| t.get("turnId").and_then(Value::as_str) == Some(bpid))
                {
                    let bp_lane = bp.get("laneId").and_then(Value::as_str).unwrap_or("main");
                    let bp_ord = bp.get("ordinal").and_then(strict_i64).unwrap_or(-1);
                    for (i, item) in turns.iter().enumerate() {
                        if item.get("laneId").and_then(Value::as_str) == Some(bp_lane)
                            && item.get("ordinal").and_then(strict_i64).unwrap_or(i64::MAX)
                                <= bp_ord
                        {
                            indices.push(i);
                        }
                    }
                }
            }
        }
        let target_ord = target.get("ordinal").and_then(strict_i64).unwrap_or(-1);
        for (i, item) in turns.iter().enumerate() {
            if item.get("laneId").and_then(Value::as_str) == Some(lane_id)
                && item.get("ordinal").and_then(strict_i64).unwrap_or(i64::MAX) <= target_ord
            {
                indices.push(i);
            }
        }
    }
    Some(json!({
        "indices": indices,
        "freshContext": plan_fresh,
        "hasUsageRecovery": has_usage_recovery,
    }))
}

pub fn format_later_turn_closure(rows: &[Value]) -> Value {
    let mut indexed: Vec<(i64, String, i64, usize)> = rows
        .iter()
        .enumerate()
        .map(|(i, row)| {
            let created = row.get("createdAt").and_then(strict_i64).unwrap_or(0);
            let lane = row
                .get("laneId")
                .map(value_to_py_str)
                .unwrap_or_else(|| "None".to_owned());
            let ord = row.get("ordinal").and_then(strict_i64).unwrap_or(0);
            (created, lane, ord, i)
        })
        .collect();
    indexed.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
    });
    let mut turn_ids = Vec::with_capacity(indexed.len());
    let mut turns = Vec::with_capacity(indexed.len());
    for (_, _, _, idx) in indexed {
        let row = &rows[idx];
        let turn_id = row.get("turnId").map(value_to_py_str).unwrap_or_default();
        let lane_id = row.get("laneId").map(value_to_py_str).unwrap_or_default();
        let actor = row.get("actor").map(value_to_py_str).unwrap_or_default();
        let kind = row
            .get("kind")
            .filter(|v| is_truthy(v))
            .map(value_to_py_str)
            .unwrap_or_default();
        let status = row
            .get("status")
            .filter(|v| is_truthy(v))
            .map(value_to_py_str)
            .unwrap_or_default();
        let created_at = row.get("createdAt").and_then(strict_i64).unwrap_or(0);
        let preview =
            later_turn_preview_from_projection(row.get("projection").unwrap_or(&Value::Null));
        turn_ids.push(Value::String(turn_id.clone()));
        turns.push(json!({
            "turnId": turn_id,
            "laneId": lane_id,
            "actor": actor,
            "kind": kind,
            "status": status,
            "createdAt": created_at,
            "preview": preview,
        }));
    }
    json!({
        "count": turns.len(),
        "turnIds": turn_ids,
        "turns": turns,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn settlement_fallback_error(
    cause: &str,
    finish: &str,
    is_dispatch_authority_abort: bool,
    dispatch_stop_detail: &str,
    raw_event_detail: &Value,
    raw_event_content: &Value,
    model: &str,
) -> Value {
    let raw_detail = if is_dispatch_authority_abort {
        dispatch_stop_detail.to_owned()
    } else if is_truthy(raw_event_detail) {
        value_to_py_str(raw_event_detail)
    } else if is_truthy(raw_event_content) {
        value_to_py_str(raw_event_content)
    } else if !finish.is_empty() {
        finish.to_owned()
    } else {
        "Terminal generation event contained no error detail.".to_owned()
    };
    let detail: String = raw_detail.chars().take(300).collect();
    let kind = if is_dispatch_authority_abort {
        cause.to_owned()
    } else if matches!(finish, "premature_close" | "abnormal_stop") {
        finish.to_owned()
    } else if cause == "provider_stream_error" {
        "premature_close".to_owned()
    } else if cause == "internal_fence_abort" {
        "storage_fence".to_owned()
    } else if cause == "completion_evidence_missing" {
        "internal".to_owned()
    } else {
        "generic".to_owned()
    };
    json!({
        "kind": kind,
        "detail": detail,
        "model": model,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn build_settlement_payload(
    status: &str,
    outcome: &str,
    cause: &str,
    evidence: &str,
    stream_state: Option<&str>,
    finish_reason: Option<&str>,
    error: &Value,
    content_tail: bool,
    has_thinking: bool,
    is_pause_cause: bool,
    replayable_rounds_len: usize,
    blocked_position: Option<i64>,
    blocked_reason: Option<&str>,
    gap_round: &Value,
    kept_boundary: Option<i64>,
    retained_positions: Option<&Value>,
    retry_chain: &Value,
    next_turn_id: &str,
    next_attempt_id: &str,
) -> Value {
    let usage_unconfirmed = error.is_object()
        && error.get("kind").and_then(Value::as_str) == Some("execution_token_usage_unknown")
        && error.get("source").and_then(Value::as_str) != Some("execution-budget");
    let resumable = matches!(status, "interrupted" | "truncated" | "failed") && !usage_unconfirmed;
    let restart_interrupted =
        status == "interrupted" && is_pause_cause && blocked_position.is_none();

    let mut options: Vec<Value> = Vec::new();
    if resumable
        && !content_tail
        && (replayable_rounds_len > 0 || has_thinking || restart_interrupted)
    {
        options.push(json!({
            "operation": "continue",
            "anchor": { "type": "replay_only", "contentChars": 0 },
        }));
    }
    if resumable && (replayable_rounds_len > 0 || content_tail) {
        options.push(json!({
            "operation": "checkpoint_resume",
            "anchor": {
                "type": "tool_checkpoint",
                "keptToolRounds": kept_boundary.unwrap_or(0),
                "replayableToolRounds": replayable_rounds_len,
                "retainedToolRoundPositions": retained_positions.cloned().unwrap_or_else(|| json!([])),
                "content": "",
                "thinking": "",
                "segments": [],
            },
        }));
    }
    if let Some(pos) =
        blocked_position.filter(|_| resumable && blocked_reason == Some("missing_tool_result"))
    {
        if let Some(gap) = gap_round.as_object() {
            if gap.get("toolName").and_then(Value::as_str) == Some("ask_human")
                && gap.get("status").and_then(Value::as_str) == Some("awaiting_human")
            {
                if let Some(gid) = gap
                    .get("guidanceId")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    let tool_call_id = gap
                        .get("toolCallId")
                        .filter(|v| is_truthy(v))
                        .map(value_to_py_str)
                        .unwrap_or_default();
                    let question = gap
                        .get("guidanceQuestion")
                        .filter(|v| is_truthy(v))
                        .map(value_to_py_str)
                        .unwrap_or_default();
                    let response_type = gap
                        .get("guidanceType")
                        .filter(|v| is_truthy(v))
                        .map(value_to_py_str)
                        .unwrap_or_else(|| "free_text".to_owned());
                    options.push(json!({
                        "operation": "answer_guidance",
                        "anchor": {
                            "type": "human_guidance",
                            "guidanceId": gid,
                            "toolCallId": tool_call_id,
                            "question": question,
                            "responseType": response_type,
                            "roundPosition": pos,
                            "keptToolRounds": kept_boundary.unwrap_or(0),
                            "retainedToolRoundPositions": retained_positions.cloned().unwrap_or_else(|| json!([])),
                        },
                    }));
                }
            }
        }
    }
    options.push(json!({
        "operation": "regenerate",
        "anchor": { "type": "turn_start" },
    }));

    let mut settlement = Map::new();
    settlement.insert("outcome".to_owned(), Value::String(outcome.to_owned()));
    settlement.insert("cause".to_owned(), Value::String(cause.to_owned()));
    settlement.insert("evidence".to_owned(), Value::String(evidence.to_owned()));
    settlement.insert(
        "streamState".to_owned(),
        stream_state
            .map(|s| Value::String(s.to_owned()))
            .unwrap_or(Value::Null),
    );
    settlement.insert(
        "providerFinishReason".to_owned(),
        finish_reason
            .filter(|s| !s.is_empty())
            .map(|s| Value::String(s.to_owned()))
            .unwrap_or(Value::Null),
    );
    settlement.insert("error".to_owned(), error.clone());
    settlement.insert("resumeOptions".to_owned(), Value::Array(options));
    if is_truthy(retry_chain) {
        settlement.insert("retryChain".to_owned(), retry_chain.clone());
    }
    if !next_attempt_id.is_empty() {
        settlement.insert(
            "continuation".to_owned(),
            json!({
                "turnId": next_turn_id,
                "attemptId": next_attempt_id,
            }),
        );
    }
    Value::Object(settlement)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delta_text_and_injections_work() {
        let (c, t) = delta_text_fields(
            &json!({"content": "hi", "thinking": null}),
            &json!({"content": "old", "thinking": "prev"}),
        );
        assert_eq!(c, json!("hi"));
        assert_eq!(t, json!("prev"));

        let recs = projection_injection_records(
            &json!([{"round": 1}, {"round": 1}, {"blockId": "custom"}]),
            "notes",
        );
        assert_eq!(recs[0]["blockId"], "injection:notes:round-1");
        assert_eq!(recs[1]["blockId"], "injection:notes:round-1~2");
        assert_eq!(recs[2]["blockId"], "custom");
    }

    #[test]
    fn steer_merge_protects_settled_state_and_strips_author() {
        let prev = json!([
            {"blockId": "s1", "deliveryState": "delivered", "author": {"turnId": "t1"}},
            {"blockId": "s2", "deliveryState": "pending"}
        ]);
        let local = json!([
            {"blockId": "s1", "deliveryState": "pending", "author": {"forged": true}},
            {"blockId": "s2", "deliveryState": "delivered", "author": {"forged": true}}
        ]);
        let merged = merge_user_steer_records(&prev, &local);
        assert_eq!(merged[0]["deliveryState"], "delivered");
        assert_eq!(merged[0]["author"], json!({"turnId": "t1"}));
        assert_eq!(merged[1]["deliveryState"], "delivered");
        assert!(merged[1].get("author").is_none());
    }

    #[test]
    fn batch_progress_merge_handles_out_of_order_failures() {
        let rows = json!([{"attemptId": "a1", "taskId": "t1", "toolCallId": "c1", "roundNum": 1, "status": "running"}]);
        let task = json!({"_attemptId": "a1", "id": "t1"});
        let ev1 = json!({"type": "tool_progress", "toolCallId": "c1", "roundNum": 1, "batchTotal": 4, "batchDone": 3, "batchOk": false});
        let r1 = merge_batch_progress(rows.as_array().unwrap(), &json!([]), &task, &ev1);
        assert_eq!(r1[0]["_batchDone"], 3);
        assert_eq!(r1[0]["_batchFailed"], 1);
        assert_eq!(r1[0]["_batchFailedOrdinals"], "[3]");
        let ev2 = json!({"type": "tool_progress", "toolCallId": "c1", "roundNum": 1, "batchTotal": 4, "batchDone": 1, "batchOk": false});
        let r2 = merge_batch_progress(rows.as_array().unwrap(), &Value::Array(r1), &task, &ev2);
        assert_eq!(r2[0]["_batchDone"], 3);
        assert_eq!(r2[0]["_batchFailed"], 2);
        assert_eq!(r2[0]["_batchFailedOrdinals"], "[1,3]");
    }
}
