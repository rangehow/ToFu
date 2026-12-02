//! Pure-Rust Turn event batch state machine (no CPython dependency).
//!
//! Mirrors error classification, result validation, unknown-batch prefix/outcome
//! reconciliation, durable-row comparison, and interval bisection from
//! `lib/turn_lifecycle.py`.

use std::collections::HashMap;

use serde_json::{json, Value};

use crate::text::{is_truthy, strict_i64};

pub const BATCH_DEFINITIVE_REFUSALS: [&str; 10] = [
    "turn_projection_stale",
    "database_protocol_error",
    "storage_payload_too_large",
    "unknown_operation",
    "operation_not_implemented",
    "database_integrity",
    "database_conflict",
    "database_forbidden",
    "database_invalid_payload",
    "database_resource_exhausted",
];

pub fn authority_lacks_turn_event_batch(code: &str, message: &str) -> bool {
    matches!(code, "unknown_operation" | "operation_not_implemented")
        || (code == "database_internal" && message == "unknown_operation")
        || (code == "database_protocol_error" && message == "Unknown storage operation")
}

pub fn classify_batch_error(
    code: &str,
    message: &str,
    request_not_dispatched: bool,
    chunk_len: usize,
    allow_rebase: bool,
) -> &'static str {
    let definitive = BATCH_DEFINITIVE_REFUSALS.contains(&code);
    if !definitive && !request_not_dispatched {
        return "unknown";
    }
    if code == "database_resource_exhausted" {
        return if chunk_len > 1 { "bisect" } else { "per_event" };
    }
    if authority_lacks_turn_event_batch(code, message) {
        return "per_event_unsupported";
    }
    if code == "turn_projection_stale" {
        return if allow_rebase {
            "stale"
        } else {
            "stale_rebase"
        };
    }
    if code == "database_integrity" {
        return "integrity";
    }
    if matches!(
        code,
        "database_protocol_error" | "storage_payload_too_large"
    ) {
        return "per_event_refused";
    }
    "raise"
}

pub fn unknown_batch_prefix_length(
    marker: &Value,
    attempt_id: &str,
    pending_sequences: &[Value],
) -> Option<usize> {
    let obj = marker.as_object()?;
    if obj.get("attemptId").and_then(Value::as_str) != Some(attempt_id) {
        return None;
    }
    let sequences = obj.get("sequences").and_then(Value::as_array)?;
    if sequences.len() > pending_sequences.len() {
        return None;
    }
    for (a, b) in sequences.iter().zip(pending_sequences.iter()) {
        if a != b {
            return None;
        }
    }
    Some(sequences.len())
}

pub fn validate_batch_result(
    result: &Value,
    chunk_rows: &[i64],
    revision: i64,
) -> (&'static str, &'static str) {
    let Some(items) = result.as_array() else {
        return ("error", "Storage did not confirm every batched turn event");
    };
    if items.len() != chunk_rows.len() || !items.iter().all(Value::is_object) {
        return ("error", "Storage did not confirm every batched turn event");
    }
    let any_applied = items
        .iter()
        .any(|item| item.get("applied").is_some_and(is_truthy));
    if !any_applied {
        return ("rejected", "");
    }
    for (offset, (item, &expected_rows)) in items.iter().zip(chunk_rows.iter()).enumerate() {
        let applied = item.get("applied") == Some(&Value::Bool(true));
        let has_event = item.get("task_event").is_some_and(|v| !v.is_null());
        let rev_ok = item.get("projection_revision").and_then(strict_i64)
            == Some(revision + offset as i64 + 1);
        let count_ok = item.get("task_event_count").and_then(strict_i64) == Some(expected_rows);
        if !applied || !has_event || !rev_ok || !count_ok {
            return (
                "error",
                "Storage did not confirm the complete turn event batch",
            );
        }
    }
    ("valid", "")
}

/// Build the `unknown_batch_outcome` marker metadata (without moving the full projection payload across IPC unless supplied).
pub fn unknown_batch_outcome_meta(
    attempt_id: &str,
    state: &Value,
    sequences: Vec<Value>,
    revision: i64,
    last_slim: bool,
    progress: bool,
    structural: bool,
) -> Result<Value, String> {
    let obj = state
        .as_object()
        .ok_or_else(|| "state must be an object".to_owned())?;
    let conv_id = obj
        .get("conversationId")
        .ok_or_else(|| "conversationId".to_owned())?;
    let turn_id = obj.get("turnId").ok_or_else(|| "turnId".to_owned())?;
    let actor = obj.get("actor").ok_or_else(|| "actor".to_owned())?;
    let count = sequences.len() as i64;
    Ok(json!({
        "attemptId": attempt_id,
        "sequences": sequences,
        "turn": {
            "conversationId": conv_id,
            "turnId": turn_id,
            "actor": actor,
        },
        "revision": revision + count,
        "segmentsStable": !last_slim,
        "progress": progress,
        "structural": structural,
    }))
}

/// Compare expected `(sequence -> canonical_json_str)` map against stored rows.
/// Returns `("missing" | "durable" | "conflict", message)`.
pub fn compare_durable_rows(
    expected: &HashMap<i64, String>,
    stored: &HashMap<i64, String>,
) -> (&'static str, &'static str) {
    if stored.is_empty() {
        return ("missing", "");
    }
    if stored == expected {
        return ("durable", "");
    }
    (
        "conflict",
        "Turn event batch is partially durable; refusing to rebase it",
    )
}

/// Compute the `[tail, middle, head]` non-empty slice index pairs when a chunk of `refused_size`
/// out of `pending_len` entries is refused for resource exhaustion.
pub fn bisect_batch_slices(pending_len: usize, refused_size: usize) -> Vec<(usize, usize)> {
    let refused = refused_size.min(pending_len);
    let half = refused / 2;
    let mut out = Vec::new();
    for (start, end) in [(refused, pending_len), (half, refused), (0, half)] {
        if start < end {
            out.push((start, end));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_classification_matches_contract() {
        assert_eq!(
            classify_batch_error("database_timeout", "x", false, 2, true),
            "unknown"
        );
        assert_eq!(
            classify_batch_error("database_timeout", "x", true, 2, true),
            "raise"
        );
        assert_eq!(
            classify_batch_error("database_resource_exhausted", "x", false, 3, true),
            "bisect"
        );
        assert_eq!(
            classify_batch_error("database_resource_exhausted", "x", false, 1, true),
            "per_event"
        );
        assert_eq!(
            classify_batch_error("unknown_operation", "", false, 2, true),
            "per_event_unsupported"
        );
        assert_eq!(
            classify_batch_error("turn_projection_stale", "", false, 2, true),
            "stale"
        );
        assert_eq!(
            classify_batch_error("turn_projection_stale", "", false, 2, false),
            "stale_rebase"
        );
        assert_eq!(
            classify_batch_error("database_integrity", "", false, 2, true),
            "integrity"
        );
        assert_eq!(
            classify_batch_error("storage_payload_too_large", "", false, 2, true),
            "per_event_refused"
        );
    }

    #[test]
    fn bisection_orders_tail_middle_head() {
        assert_eq!(bisect_batch_slices(5, 4), vec![(4, 5), (2, 4), (0, 2)]);
        assert_eq!(bisect_batch_slices(3, 3), vec![(1, 3), (0, 1)]);
    }
}
