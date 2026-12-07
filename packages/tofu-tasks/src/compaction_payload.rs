//! Native Turn compaction commit payload validation and assembly.

use std::collections::{HashMap, HashSet};
use std::fmt;

use serde_json::{json, Map, Value};

use crate::background::uuidv5_namespace_url;
use crate::util::{as_strict_int, is_truthy, truthy_str_or_empty, value_to_py_str};

/// Validation error returned when a compacted transcript cannot be mapped onto native Turns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionPayloadError(pub String);

impl fmt::Display for CompactionPayloadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CompactionPayloadError {}

fn turn_snapshot_is_native(messages: &[Value]) -> Result<bool, CompactionPayloadError> {
    if messages.is_empty() {
        return Ok(false);
    }
    let mut any_native = false;
    let mut all_native = true;
    for msg in messages {
        let has_id = msg.as_object().is_some_and(|m| is_truthy(m.get("_turnId")));
        if has_id {
            any_native = true;
        } else {
            all_native = false;
        }
    }
    if any_native && !all_native {
        return Err(CompactionPayloadError(
            "Hybrid turn/blob transcript cannot be compacted".to_string(),
        ));
    }
    Ok(all_native)
}

/// Validate and build the `turn.compact` commit payload from before/after transcripts.
#[allow(clippy::too_many_arguments)]
pub fn build_turn_compaction_payload(
    conv_id: &str,
    current_messages: &[Value],
    compacted_messages: &[Value],
    before_projections: &Map<String, Value>,
    after_projections: &Map<String, Value>,
    summary_projection_in: &Value,
    expected_revision: i64,
    command_id: &str,
    user_id: i64,
) -> Result<Value, CompactionPayloadError> {
    if !turn_snapshot_is_native(current_messages)? {
        return Ok(Value::Null);
    }
    let mut current_by_id: HashMap<String, &Map<String, Value>> = HashMap::new();
    let mut current_order: Vec<String> = Vec::with_capacity(current_messages.len());
    for msg in current_messages {
        let Some(m) = msg.as_object() else {
            return Err(CompactionPayloadError(
                "Duplicate turn identity in current transcript".to_string(),
            ));
        };
        let tid = value_to_py_str(m.get("_turnId").unwrap_or(&Value::Null));
        current_order.push(tid.clone());
        current_by_id.insert(tid, m);
    }
    if current_by_id.len() != current_messages.len() {
        return Err(CompactionPayloadError(
            "Duplicate turn identity in current transcript".to_string(),
        ));
    }

    let mut desired_ids: Vec<String> = Vec::new();
    let mut desired_set: HashSet<String> = HashSet::new();
    let mut summary_index: Option<usize> = None;

    for (index, message) in compacted_messages.iter().enumerate() {
        let Some(m) = message.as_object() else {
            return Err(CompactionPayloadError(
                "Compacted transcript messages must be objects".to_string(),
            ));
        };
        let tid = truthy_str_or_empty(m.get("_turnId"));
        if !tid.is_empty() {
            if !current_by_id.contains_key(&tid) || desired_set.contains(&tid) {
                return Err(CompactionPayloadError(
                    "Compaction changed or duplicated a turn identity".to_string(),
                ));
            }
            desired_set.insert(tid.clone());
            desired_ids.push(tid);
            continue;
        }
        if summary_index.is_some()
            || m.get("_isCompactionSummary") != Some(&Value::Bool(true))
            || m.get("role").and_then(Value::as_str) != Some("assistant")
        {
            return Err(CompactionPayloadError(
                "Compaction may insert exactly one synthetic assistant summary".to_string(),
            ));
        }
        summary_index = Some(index);
    }
    let Some(s_idx) = summary_index else {
        return Err(CompactionPayloadError(
            "Compacted transcript has no summary message".to_string(),
        ));
    };

    let filtered_order: Vec<String> = current_order
        .iter()
        .filter(|tid| desired_set.contains(*tid))
        .cloned()
        .collect();
    if desired_ids != filtered_order {
        return Err(CompactionPayloadError(
            "Compaction reordered retained turn identities".to_string(),
        ));
    }

    let previous_turn_id = if s_idx > 0 {
        truthy_str_or_empty(
            compacted_messages[s_idx - 1]
                .as_object()
                .and_then(|m| m.get("_turnId")),
        )
    } else {
        String::new()
    };
    let next_turn_id = if s_idx + 1 < compacted_messages.len() {
        truthy_str_or_empty(
            compacted_messages[s_idx + 1]
                .as_object()
                .and_then(|m| m.get("_turnId")),
        )
    } else {
        String::new()
    };
    if previous_turn_id.is_empty() && next_turn_id.is_empty() {
        return Err(CompactionPayloadError(
            "Compaction summary has no retained insertion anchor".to_string(),
        ));
    }

    let mut projection_updates = Vec::new();
    for message in compacted_messages {
        let Some(m) = message.as_object() else {
            continue;
        };
        let tid = truthy_str_or_empty(m.get("_turnId"));
        if tid.is_empty() {
            continue;
        }
        let before = current_by_id[&tid];
        let before_proj = before_projections.get(&tid).unwrap_or(&Value::Null);
        let after_proj = after_projections.get(&tid).unwrap_or(&Value::Null);
        if before_proj == after_proj {
            continue;
        }
        let Some(rev) = as_strict_int(before.get("_projectionRevision")).filter(|&v| v >= 0) else {
            return Err(CompactionPayloadError(
                "Turn projection revision is missing or invalid".to_string(),
            ));
        };
        projection_updates.push(json!({
            "turn_id": tid,
            "expected_projection_revision": rev,
            "projection": after_proj,
        }));
    }

    let summary_turn_id = uuidv5_namespace_url(&format!("tofu:manual-compaction:{command_id}"));
    let mut summary_proj = summary_projection_in
        .as_object()
        .cloned()
        .unwrap_or_default();
    summary_proj.insert("_isCompactionSummary".to_string(), Value::Bool(true));

    let delete_turn_ids: Vec<String> = current_order
        .into_iter()
        .filter(|tid| !desired_set.contains(tid))
        .collect();

    Ok(json!({
        "conversation_id": conv_id,
        "user_id": user_id,
        "expected_conversation_revision": expected_revision,
        "summary_turn_id": summary_turn_id,
        "summary_projection": Value::Object(summary_proj),
        "delete_turn_ids": delete_turn_ids,
        "projection_updates": projection_updates,
        "insert_after_turn_id": previous_turn_id,
        "insert_before_turn_id": next_turn_id,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_native_turn_compaction_commit_and_rejects_reordering() {
        let current = vec![
            json!({"_turnId": "t1", "role": "user", "content": "a"}),
            json!({"_turnId": "t2", "role": "assistant", "content": "b"}),
            json!({"_turnId": "t3", "role": "user", "content": "c"}),
        ];
        let compacted = vec![
            json!({"_turnId": "t1", "role": "user", "content": "a"}),
            json!({"role": "assistant", "_isCompactionSummary": true, "content": "summary"}),
            json!({"_turnId": "t3", "role": "user", "content": "c"}),
        ];
        let payload = build_turn_compaction_payload(
            "conv-1",
            &current,
            &compacted,
            &Map::new(),
            &Map::new(),
            &json!({"content": "summary"}),
            7,
            "cmd-1",
            42,
        )
        .unwrap();
        assert_eq!(payload["delete_turn_ids"], json!(["t2"]));
        assert_eq!(payload["insert_after_turn_id"], "t1");
        assert_eq!(payload["insert_before_turn_id"], "t3");
        assert_eq!(payload["summary_projection"]["_isCompactionSummary"], true);

        let reordered = vec![
            json!({"_turnId": "t3", "role": "user", "content": "c"}),
            json!({"role": "assistant", "_isCompactionSummary": true, "content": "summary"}),
            json!({"_turnId": "t1", "role": "user", "content": "a"}),
        ];
        assert!(build_turn_compaction_payload(
            "conv-1",
            &current,
            &reordered,
            &Map::new(),
            &Map::new(),
            &json!({"content": "summary"}),
            7,
            "cmd-1",
            42,
        )
        .is_err());
    }
}
