//! Cold Continue candidate validation, canonical selection digests, and
//! plain-row/tool-occurrence invariants, ported from
//! `lib/conversation_sync/resume_request_plan.py`.

use std::collections::HashSet;

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

const NON_PLAIN_PROJECTION_KEYS: &[&str] = &[
    "attachments",
    "images",
    "videos",
    "thinking",
    "_responsesItems",
    "_anthropicContentBlocks",
    "planExecution",
    "usageRecovery",
    "_bgCommandInjects",
    "_isCompactionSummary",
    "_isFlowReview",
    "_isFlowPlanner",
    "_flowIteration",
    "_isAutopilotSummary",
];

const NON_AVAILABLE_CONTINUATION_STATUSES: &[&str] = &[
    "checkpoint_missing",
    "invalid_checkpoint",
    "legacy_checkpoint",
    "legacy_proof",
    "checkpoint_not_before_target",
    "history_changed",
    "terminal_changed",
];

fn is_hex_64(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn is_truthy(v: &Value) -> bool {
    match v {
        Value::Null | Value::Bool(false) => false,
        Value::Bool(true) => true,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// Canonical sorted-key compact JSON encoding matching Python
/// `json.dumps(v, sort_keys=True, ensure_ascii=False, separators=(',', ':'))`.
pub fn canonical_compact_json(value: &Value) -> String {
    // serde_json's Map uses BTreeMap by default (sorted keys!), and
    // serde_json::to_string produces compact unescaped UTF-8 JSON.
    serde_json::to_string(value).expect("serde_json::Value always serializes")
}

pub fn selection_digest(value: &Value) -> String {
    let encoded = canonical_compact_json(value);
    format!("{:x}", Sha256::digest(encoded.as_bytes()))
}

pub fn is_valid_history_digest(value: &str) -> bool {
    is_hex_64(value)
}

/// Validate `turn.context.read` output for a cold Continue candidate.
/// Returns `{"status": "ok", "rows": [...], "normalizedRows": [...], "historyDigest": ..., "anchor": ...}`
/// or `{"status": "refuse", "reason": "..."}`.
#[allow(clippy::too_many_arguments)]
pub fn validate_cold_context(
    context: &Value,
    turn_id: &str,
    attempt_id: &str,
    projection_revision: i64,
    source_status: &str,
    history_digest: &str,
) -> Value {
    let refuse = |r: &str| json!({"status": "refuse", "reason": r});
    let Some(obj) = context.as_object() else {
        return refuse("history_unavailable");
    };
    let covered_zero = match obj.get("covered") {
        Some(Value::Number(n)) if !n.is_f64() => n.as_i64() == Some(0),
        _ => false,
    };
    if obj.get("supported") != Some(&Value::Bool(true))
        || !obj.contains_key("nextTurnId")
        || !obj.get("nextTurnId").is_some_and(Value::is_null)
        || !covered_zero
        || !obj.contains_key("continuation")
        || !obj.get("continuation").is_some_and(Value::is_null)
    {
        return refuse("history_unavailable");
    }
    let Some(rows) = obj.get("turns").and_then(Value::as_array) else {
        return refuse("history_unavailable");
    };
    if rows.is_empty() || !rows.iter().all(Value::is_object) {
        return refuse("history_unavailable");
    }
    let target = rows.last().unwrap().as_object().unwrap();
    let target_rev_ok = match target.get("projectionRevision") {
        Some(Value::Number(n)) if !n.is_f64() => n.as_i64() == Some(projection_revision),
        _ => false,
    };
    if target.get("turnId").and_then(Value::as_str) != Some(turn_id)
        || target.get("currentAttemptId").and_then(Value::as_str) != Some(attempt_id)
        || !target_rev_ok
        || target.get("status").and_then(Value::as_str) != Some(source_status)
    {
        return if target.get("turnId").and_then(Value::as_str) == Some(turn_id) {
            refuse("stale_source")
        } else {
            refuse("history_unavailable")
        };
    }
    let Some(proof) = obj.get("historyProof").and_then(Value::as_object) else {
        return refuse("history_unavailable");
    };
    let digest = proof.get("digest").and_then(Value::as_str).unwrap_or("");
    let version_ok = match proof.get("version") {
        Some(Value::Number(n)) if !n.is_f64() => n.as_i64() == Some(2),
        _ => false,
    };
    if !is_hex_64(digest) || !version_ok {
        return refuse("history_unavailable");
    }
    if digest != history_digest {
        return refuse("stale_context");
    }
    let Some(plan) = obj.get("continuePlan").and_then(Value::as_object) else {
        return refuse("continue_eligibility_unavailable");
    };
    if plan.len() != 3
        || !plan.contains_key("historyDigest")
        || !plan.contains_key("anchor")
        || !plan.contains_key("projection")
        || plan.get("historyDigest").and_then(Value::as_str) != Some(digest)
        || !plan.get("anchor").is_some_and(Value::is_object)
        || !plan.get("projection").is_some_and(Value::is_object)
    {
        return refuse("continue_eligibility_unavailable");
    }
    let mut normalized_rows = rows[..rows.len() - 1].to_vec();
    let mut normalized_target = target.clone();
    normalized_target.insert(
        "projection".to_owned(),
        plan.get("projection").cloned().unwrap(),
    );
    normalized_rows.push(Value::Object(normalized_target));
    json!({
        "status": "ok",
        "rows": Value::Array(rows.clone()),
        "normalizedRows": Value::Array(normalized_rows),
        "historyDigest": digest,
        "anchor": plan.get("anchor").cloned().unwrap(),
    })
}

/// Validate `continueSelectionInputs` from `turn.context.read`.
pub fn validate_selection_inputs(context: &Map<String, Value>, row_count: usize) -> Option<Value> {
    let inputs = context.get("continueSelectionInputs")?.as_object()?;
    if inputs.len() != 5
        || !inputs.contains_key("version")
        || !inputs.contains_key("continuationStatus")
        || !inputs.contains_key("covered")
        || !inputs.contains_key("continuation")
        || !inputs.contains_key("archives")
    {
        return None;
    }
    let ver_ok = match inputs.get("version") {
        Some(Value::Number(n)) if !n.is_f64() => n.as_i64() == Some(1),
        _ => false,
    };
    let covered = match inputs.get("covered") {
        Some(Value::Number(n)) if !n.is_f64() => n.as_i64(),
        _ => None,
    }?;
    if !ver_ok
        || covered < 0
        || (covered as usize) >= row_count
        || !context.get("proofEligible").is_some_and(Value::is_boolean)
    {
        return None;
    }
    let status = inputs.get("continuationStatus")?.as_str()?;
    let cached = inputs.get("continuation")?;
    if status == "available" {
        if !cached.is_object() || covered == 0 {
            return None;
        }
    } else if !NON_AVAILABLE_CONTINUATION_STATUSES.contains(&status)
        || !cached.is_null()
        || covered != 0
    {
        return None;
    }
    let archives = inputs.get("archives")?;
    if !archives.is_null() && !archives.is_array() {
        return None;
    }
    Some(Value::Object(inputs.clone()))
}

pub fn is_plain_row(row: &Value) -> bool {
    let Some(obj) = row.as_object() else {
        return false;
    };
    let Some(proj) = obj.get("projection").and_then(Value::as_object) else {
        return false;
    };
    let content_ok = matches!(proj.get("content"), None | Some(Value::String(_)));
    obj.get("laneId").and_then(Value::as_str) == Some("main")
        && matches!(
            obj.get("actor").and_then(Value::as_str),
            Some("human" | "assistant")
        )
        && obj.get("turnId").is_some_and(Value::is_string)
        && content_ok
        && !NON_PLAIN_PROJECTION_KEYS
            .iter()
            .any(|k| proj.get(*k).is_some_and(is_truthy))
}

/// Match announced and returned tool call IDs within each contiguous tool batch.
pub fn closed_tool_occurrences(messages: &[Value]) -> bool {
    let mut pending: HashSet<String> = HashSet::new();
    for msg in messages {
        let Some(obj) = msg.as_object() else {
            if !pending.is_empty() {
                return false;
            }
            continue;
        };
        if obj.get("role").and_then(Value::as_str) == Some("tool") {
            let Some(cid) = obj.get("tool_call_id").and_then(Value::as_str) else {
                return false;
            };
            if !pending.remove(cid) {
                return false;
            }
            continue;
        }
        if !pending.is_empty() {
            return false;
        }
        if let Some(calls) = obj.get("tool_calls").and_then(Value::as_array) {
            for call in calls {
                let Some(cid) = call
                    .as_object()
                    .and_then(|c| c.get("id"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                else {
                    return false;
                };
                if !pending.insert(cid.to_owned()) {
                    return false;
                }
            }
        }
    }
    pending.is_empty()
}

/// Classify `StorageError` from `turn.context.read` during cold resume planning.
pub fn classify_context_read_error(code: &str, message: &str) -> &'static str {
    if code == "turn_projection_stale" {
        "stale_context"
    } else if code == "database_conflict" {
        "continue_ineligible"
    } else if matches!(code, "unknown_operation" | "operation_not_implemented")
        || (code == "database_protocol_error" && message == "Unknown storage operation")
    {
        "history_unavailable"
    } else {
        "reraise"
    }
}

/// Validate pure structural eligibility of candidate rows for `_build_text_candidate`.
pub fn validate_text_candidate_rows(rows: &[Value], pause_causes: &[String]) -> bool {
    let Some(last) = rows.last().and_then(Value::as_object) else {
        return false;
    };
    if last.get("actor").and_then(Value::as_str) != Some("assistant") {
        return false;
    }
    if !rows.iter().all(is_plain_row) {
        return false;
    }
    for row in rows {
        let proj = row
            .as_object()
            .and_then(|r| r.get("projection"))
            .and_then(Value::as_object);
        let Some(p) = proj else {
            return false;
        };
        if let Some(rounds) = p.get("toolRounds") {
            if !rounds.is_array() {
                return false;
            }
        }
    }
    if rows[..rows.len() - 1]
        .iter()
        .any(|r| r.get("status").and_then(Value::as_str) != Some("completed"))
    {
        return false;
    }
    let cause = last
        .get("settlement")
        .and_then(Value::as_object)
        .and_then(|s| s.get("cause"))
        .and_then(Value::as_str)
        .unwrap_or("");
    !pause_causes.iter().any(|c| c == cause)
}

/// Check tool closure & non-empty messages, returning compact UTF-8 JSON strings.
pub fn finalize_cold_candidate_json(messages: &[Value], anchor: &Value) -> Value {
    if !closed_tool_occurrences(messages) {
        return json!({"status": "refuse", "reason": "unsupported_history"});
    }
    if messages.is_empty() {
        return json!({"status": "refuse", "reason": "history_unavailable"});
    }
    json!({
        "status": "ok",
        "messagesJson": serde_json::to_string(messages).unwrap_or_default(),
        "anchorJson": serde_json::to_string(anchor).unwrap_or_default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closed_tool_occurrences_validates_batches() {
        let ok = vec![
            json!({"role": "assistant", "tool_calls": [{"id": "c1"}, {"id": "c2"}]}),
            json!({"role": "tool", "tool_call_id": "c2"}),
            json!({"role": "tool", "tool_call_id": "c1"}),
            json!({"role": "assistant", "content": "done"}),
        ];
        assert!(closed_tool_occurrences(&ok));

        let unclosed = vec![
            json!({"role": "assistant", "tool_calls": [{"id": "c1"}]}),
            json!({"role": "assistant", "content": "oops"}),
        ];
        assert!(!closed_tool_occurrences(&unclosed));
    }

    #[test]
    fn selection_digest_is_canonical_sorted_sha256() {
        let a = json!({"b": 1, "a": "中文"});
        let b = json!({"a": "中文", "b": 1});
        assert_eq!(selection_digest(&a), selection_digest(&b));
        assert_eq!(selection_digest(&a).len(), 64);
        assert_eq!(
            classify_context_read_error("turn_projection_stale", ""),
            "stale_context"
        );
        assert_eq!(
            classify_context_read_error("database_conflict", ""),
            "continue_ineligible"
        );
        assert_eq!(
            classify_context_read_error("database_protocol_error", "Unknown storage operation"),
            "history_unavailable"
        );
        assert_eq!(classify_context_read_error("other", ""), "reraise");
        let rows = vec![
            json!({"turnId": "t1", "laneId": "main", "actor": "human", "status": "completed", "projection": {"content": "hi"}}),
            json!({"turnId": "t2", "laneId": "main", "actor": "assistant", "status": "interrupted", "projection": {"content": "ok", "toolRounds": []}}),
        ];
        assert!(validate_text_candidate_rows(
            &rows,
            &["restart_recovery".into()]
        ));
        let fin = finalize_cold_candidate_json(
            &[json!({"role": "user", "content": "hi"})],
            &json!({"a": 1}),
        );
        assert_eq!(fin["status"], "ok");
    }
}
