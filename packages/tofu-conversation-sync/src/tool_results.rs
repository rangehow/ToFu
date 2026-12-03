//! Snapshot-only lazy read-tool output and exact owner/revision detail decoding,
//! plus tool-effect row lookup planning. Ported from
//! `lib/conversation_sync/tool_results.py` and `lib/conversation_sync/tool_effects.py`.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};

const LAZY_READ_TOOLS: &[&str] = &[
    "read_files",
    "search_files",
    "grep_search",
    "find_files",
    "list_dir",
    "get_conversation",
    "read_tool_artifact",
    "search_tool_artifact",
    "repo_map",
];
const COMMAND_TOOLS: &[&str] = &["run_command", "code_exec"];
const MIN_LAZY_CHARS: usize = 4096;
const PREVIEW_CHARS: usize = 240;
const REFERENCE_FIELD: &str = "_snapshotToolResult";

const UNSAFE_FLAGS: &[&str] = &[
    "timedOut",
    "interrupted",
    "notRun",
    "background",
    "backgrounded",
    "backgroundCompleted",
    "rejected",
    "_rejected",
    "rejection",
    "error",
];
const UNSAFE_STATUSES: &[&str] = &["error", "failed", "rejected", "interrupted", "running"];

fn is_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i != 0
            } else if let Some(u) = n.as_u64() {
                u != 0
            } else if let Some(f) = n.as_f64() {
                f != 0.0
            } else {
                true
            }
        }
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

fn zero_exit_code(value: Option<&Value>) -> bool {
    match value {
        Some(Value::Number(n)) => n.as_i64() == Some(0) && !n.is_f64(),
        Some(Value::String(s)) => s == "0",
        _ => false,
    }
}

fn safe_command(round_record: &Map<String, Value>) -> bool {
    let Some(results) = round_record.get("results").and_then(Value::as_array) else {
        return false;
    };
    if results.is_empty() {
        return false;
    }
    if let Some(args) = round_record.get("toolArgs").and_then(Value::as_object) {
        if args.get("background").is_some_and(is_truthy) {
            return false;
        }
    }
    if let Some(content) = round_record.get("toolContent").and_then(Value::as_str) {
        // Last 2048 Python characters (Unicode scalar values).
        let tail: String = {
            let total = content.chars().count();
            if total > 2048 {
                content.chars().skip(total - 2048).collect()
            } else {
                content.to_owned()
            }
        };
        if tail.contains("[Command timed out]") || tail.contains("[Command interrupted by") {
            return false;
        }
    }
    for item in results {
        let Some(obj) = item.as_object() else {
            return false;
        };
        if let Some(output) = obj.get("output") {
            if !output.is_string() {
                return false;
            }
        }
    }
    let check_obj = |obj: &Map<String, Value>| -> bool {
        if UNSAFE_FLAGS
            .iter()
            .any(|k| obj.get(*k).is_some_and(is_truthy))
        {
            return false;
        }
        if let Some(status) = obj.get("status").and_then(Value::as_str) {
            if UNSAFE_STATUSES.contains(&status) {
                return false;
            }
        }
        true
    };
    if !check_obj(round_record) {
        return false;
    }
    for item in results {
        let Some(obj) = item.as_object() else {
            return false;
        };
        if !check_obj(obj) || !zero_exit_code(obj.get("exitCode")) {
            return false;
        }
    }
    true
}

fn supported_tool(round_record: &Map<String, Value>) -> bool {
    let name = round_record
        .get("toolName")
        .and_then(Value::as_str)
        .unwrap_or("");
    LAZY_READ_TOOLS.contains(&name) || (COMMAND_TOOLS.contains(&name) && safe_command(round_record))
}

/// Match Python `content[:240].encode("utf-16-le")[:480].decode("utf-16-le", errors="ignore")`.
fn utf16_preview(content: &str) -> String {
    let prefix: String = content.chars().take(PREVIEW_CHARS).collect();
    let units: Vec<u16> = prefix.encode_utf16().take(PREVIEW_CHARS).collect();
    // Drop a lone trailing high surrogate just like Python decode(..., errors="ignore").
    let mut valid_units = Vec::with_capacity(units.len());
    let mut i = 0;
    while i < units.len() {
        let u = units[i];
        if (0xD800..=0xDBFF).contains(&u) {
            if i + 1 < units.len() && (0xDC00..=0xDFFF).contains(&units[i + 1]) {
                valid_units.push(u);
                valid_units.push(units[i + 1]);
                i += 2;
            } else {
                i += 1;
            }
        } else if (0xDC00..=0xDFFF).contains(&u) {
            i += 1;
        } else {
            valid_units.push(u);
            i += 1;
        }
    }
    String::from_utf16(&valid_units).unwrap_or_default()
}

fn value_as_nonempty_str(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => if *b { "True" } else { "False" }.to_owned(),
        Some(other) => other.to_string(),
    }
}

/// Defer only immutable output with uniquely referenceable segment mirrors.
pub fn turns_with_lazy_tool_results(
    turns: &Value,
    conversation_id: &str,
    owner_scope: &str,
) -> Value {
    let Some(turn_list) = turns.as_array() else {
        return turns.clone();
    };
    if owner_scope.is_empty() {
        return turns.clone();
    }
    let mut replaced = Vec::with_capacity(turn_list.len());
    for turn in turn_list {
        let Some(turn_obj) = turn.as_object() else {
            replaced.push(turn.clone());
            continue;
        };
        if turn_obj.get("status").and_then(Value::as_str) != Some("completed") {
            replaced.push(turn.clone());
            continue;
        }
        let Some(projection) = turn_obj.get("projection").and_then(Value::as_object) else {
            replaced.push(turn.clone());
            continue;
        };
        let revision = match turn_obj.get("projectionRevision") {
            Some(Value::Number(n)) if !n.is_f64() => n.as_i64().unwrap_or(0),
            _ => 0,
        };
        if revision < 1 {
            replaced.push(turn.clone());
            continue;
        }
        let Some(rounds) = projection.get("toolRounds").and_then(Value::as_array) else {
            replaced.push(turn.clone());
            continue;
        };

        let mut counts: HashMap<String, usize> = HashMap::new();
        for r in rounds {
            if let Some(ro) = r.as_object() {
                let cid = value_as_nonempty_str(ro.get("toolCallId"));
                *counts.entry(cid).or_insert(0) += 1;
            }
        }

        let mut nonreferenced_ids: HashSet<String> = HashSet::new();
        if let Some(segments) = projection.get("segments").and_then(Value::as_array) {
            for seg in segments {
                if let Some(so) = seg.as_object() {
                    if so.get("type").and_then(Value::as_str) == Some("tool_use")
                        && so.get("roundRef") != so.get("id")
                    {
                        nonreferenced_ids.insert(value_as_nonempty_str(so.get("id")));
                    }
                }
            }
        }

        let mut next_rounds = Vec::with_capacity(rounds.len());
        let mut changed = false;
        for (index, round_value) in rounds.iter().enumerate() {
            let Some(round_obj) = round_value.as_object() else {
                next_rounds.push(round_value.clone());
                continue;
            };
            let mut round_record = round_obj.clone();
            if round_record.remove(REFERENCE_FIELD).is_some() {
                changed = true;
            }
            let content = round_record.get("toolContent").and_then(Value::as_str);
            let call_id = value_as_nonempty_str(round_record.get("toolCallId"));
            let tool_name = round_record
                .get("toolName")
                .and_then(Value::as_str)
                .unwrap_or("");
            let command = COMMAND_TOOLS.contains(&tool_name);
            let output_chars: usize = if command {
                round_record
                    .get("results")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|item| {
                                item.as_object()
                                    .and_then(|o| o.get("output"))
                                    .and_then(Value::as_str)
                                    .map(|s| s.chars().count())
                            })
                            .sum()
                    })
                    .unwrap_or(0)
            } else {
                0
            };
            let content_chars = content.map(|s| s.chars().count()).unwrap_or(0);
            let max_chars = content_chars.max(output_chars);
            if round_record.get("status").and_then(Value::as_str) != Some("done")
                || !supported_tool(&round_record)
                || content.is_none()
                || max_chars <= MIN_LAZY_CHARS
                || call_id.is_empty()
                || counts.get(&call_id).copied().unwrap_or(0) != 1
                || nonreferenced_ids.contains(&call_id)
            {
                next_rounds.push(Value::Object(round_record));
                continue;
            }
            let content_str = content.unwrap().to_owned();
            let mut lazy = round_record;
            lazy.remove("toolContent");
            if command {
                if let Some(Value::Array(res_arr)) = lazy.get("results").cloned() {
                    let stripped: Vec<Value> = res_arr
                        .into_iter()
                        .map(|item| {
                            if let Value::Object(mut m) = item {
                                m.remove("output");
                                Value::Object(m)
                            } else {
                                item
                            }
                        })
                        .collect();
                    lazy.insert("results".to_owned(), Value::Array(stripped));
                }
            }
            if let Some(Value::Object(res_map)) = lazy.get("result").cloned() {
                if res_map.get("content").and_then(Value::as_str) == Some(content_str.as_str()) {
                    let mut m = res_map;
                    m.remove("content");
                    lazy.insert("result".to_owned(), Value::Object(m));
                }
            }
            let mut reference = Map::new();
            reference.insert(
                "conversationId".to_owned(),
                Value::String(conversation_id.to_owned()),
            );
            reference.insert(
                "turnId".to_owned(),
                turn_obj.get("turnId").cloned().unwrap_or(Value::Null),
            );
            reference.insert("toolCallId".to_owned(), Value::String(call_id));
            reference.insert("roundIndex".to_owned(), Value::from(index as i64));
            reference.insert("projectionRevision".to_owned(), Value::from(revision));
            reference.insert(
                "ownerScope".to_owned(),
                Value::String(owner_scope.to_owned()),
            );
            reference.insert(
                "preview".to_owned(),
                Value::String(utf16_preview(&content_str)),
            );
            reference.insert("chars".to_owned(), Value::from(max_chars as i64));
            if command {
                reference.insert("fields".to_owned(), json!(["toolContent", "results"]));
            }
            lazy.insert(REFERENCE_FIELD.to_owned(), Value::Object(reference));
            next_rounds.push(Value::Object(lazy));
            changed = true;
        }

        if changed {
            let mut next_proj = projection.clone();
            next_proj.insert("toolRounds".to_owned(), Value::Array(next_rounds));
            let mut next_turn = turn_obj.clone();
            next_turn.insert("projection".to_owned(), Value::Object(next_proj));
            replaced.push(Value::Object(next_turn));
        } else {
            replaced.push(turn.clone());
        }
    }
    Value::Array(replaced)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ToolResultError {
    Stale(i64),
    NotFound,
}

/// Extract one exact historical tool result from an owner-scoped Turn.
pub fn tool_result_from_turn(
    turn: &Value,
    conversation_id: &str,
    turn_id: &str,
    round_index: i64,
    projection_revision: i64,
) -> Result<Value, ToolResultError> {
    let Some(turn_obj) = turn.as_object() else {
        return Err(ToolResultError::NotFound);
    };
    let current_revision = turn_obj
        .get("projectionRevision")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if current_revision != projection_revision {
        return Err(ToolResultError::Stale(current_revision));
    }
    let rounds = turn_obj
        .get("projection")
        .and_then(Value::as_object)
        .and_then(|p| p.get("toolRounds"))
        .and_then(Value::as_array);
    let Some(rounds) = rounds else {
        return Err(ToolResultError::NotFound);
    };
    if turn_obj.get("conversationId").and_then(Value::as_str) != Some(conversation_id)
        || turn_obj.get("turnId").and_then(Value::as_str) != Some(turn_id)
        || turn_obj.get("status").and_then(Value::as_str) != Some("completed")
        || round_index < 0
        || (round_index as usize) >= rounds.len()
    {
        return Err(ToolResultError::NotFound);
    }
    let Some(round_record) = rounds[round_index as usize].as_object() else {
        return Err(ToolResultError::NotFound);
    };
    let call_id = round_record
        .get("toolCallId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let content = round_record.get("toolContent").and_then(Value::as_str);
    if round_record.get("status").and_then(Value::as_str) != Some("done")
        || !supported_tool(round_record)
        || content.is_none()
        || call_id.is_empty()
    {
        return Err(ToolResultError::NotFound);
    }
    let mut out = Map::new();
    out.insert("ok".to_owned(), Value::Bool(true));
    out.insert(
        "contract".to_owned(),
        Value::String("tofu.conversation-sync.tool-result/v1".to_owned()),
    );
    out.insert(
        "conversationId".to_owned(),
        Value::String(conversation_id.to_owned()),
    );
    out.insert("turnId".to_owned(), Value::String(turn_id.to_owned()));
    out.insert("toolCallId".to_owned(), Value::String(call_id.to_owned()));
    out.insert("roundIndex".to_owned(), Value::from(round_index));
    out.insert(
        "projectionRevision".to_owned(),
        Value::from(current_revision),
    );
    out.insert(
        "toolContent".to_owned(),
        Value::String(content.unwrap().to_owned()),
    );
    let tool_name = round_record
        .get("toolName")
        .and_then(Value::as_str)
        .unwrap_or("");
    if COMMAND_TOOLS.contains(&tool_name) {
        if let Some(results) = round_record.get("results") {
            out.insert("results".to_owned(), results.clone());
        }
    }
    Ok(Value::Object(out))
}

/// Extract one exact historical tool result from an owner-scoped Turn,
/// handling non-integer/boolean `round_index` values with exact staleness precedence.
pub fn tool_result_from_turn_value(
    turn: &Value,
    conversation_id: &str,
    turn_id: &str,
    round_index: &Value,
    projection_revision: i64,
) -> Result<Value, ToolResultError> {
    let current_revision = turn
        .as_object()
        .and_then(|t| t.get("projectionRevision"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let idx = match round_index {
        Value::Number(n) if !n.is_f64() => n.as_i64(),
        _ => None,
    };
    let Some(idx) = idx else {
        if current_revision != projection_revision {
            return Err(ToolResultError::Stale(current_revision));
        }
        return Err(ToolResultError::NotFound);
    };
    tool_result_from_turn(turn, conversation_id, turn_id, idx, projection_revision)
}

/// Inspect effect rows matching `operation_id` and return the deterministic
/// pre-reconciliation verdict (`not_found`, `verdict`, or `inspect`).
pub fn plan_effect_row_inspection(
    rows: &Value,
    operation_id: &str,
    expected_scope: &str,
    expected_task_id: Option<&str>,
    schema_set: Option<&crate::schema_validation::CompiledSchemaSet>,
) -> Value {
    let empty = Vec::new();
    let arr = rows.as_array().unwrap_or(&empty);
    let matches: Vec<&Map<String, Value>> = arr
        .iter()
        .filter_map(Value::as_object)
        .filter(|row| {
            row.get("executionEffect")
                .and_then(Value::as_object)
                .and_then(|e| e.get("operationId"))
                .and_then(Value::as_str)
                == Some(operation_id)
        })
        .collect();
    if matches.is_empty() {
        return json!({"status": "not_found"});
    }
    if matches.len() != 1 {
        return json!({"status": "verdict", "outcome": "unknown", "reason": "evidence_conflict"});
    }
    let row = matches[0];
    let effect = row
        .get("executionEffect")
        .and_then(Value::as_object)
        .unwrap();
    let reference = effect.get("reconciliation").and_then(Value::as_object);
    if effect.get("scope").and_then(Value::as_str) != Some(expected_scope)
        || row.get("toolName").and_then(Value::as_str) != Some("write_file")
        || reference.is_none()
    {
        return json!({"status": "verdict", "outcome": "unknown", "reason": "unsupported"});
    }
    let ref_obj = reference.unwrap();
    let ref_val = Value::Object(ref_obj.clone());
    if let Some(set) = schema_set {
        if set
            .decode("ProjectFileWriteReconciliation", &ref_val)
            .is_err()
        {
            return json!({"status": "verdict", "outcome": "unknown", "reason": "evidence_conflict"});
        }
    }
    let row_task_id = row.get("taskId");
    let ref_task_id = ref_obj.get("taskId");
    let task_id_mismatch = row_task_id != ref_task_id
        || expected_task_id.is_some_and(|tid| row_task_id.and_then(Value::as_str) != Some(tid));
    if schema_set.is_some() && task_id_mismatch {
        return json!({"status": "verdict", "outcome": "unknown", "reason": "evidence_conflict"});
    }
    json!({
        "status": "inspect",
        "reference": ref_val,
        "taskIdMismatch": task_id_mismatch,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lazy_tool_results_defers_large_read_and_command_rounds() {
        let big = "a".repeat(5000);
        let turns = json!([{
            "turnId": "t1",
            "conversationId": "c1",
            "status": "completed",
            "projectionRevision": 2,
            "projection": {
                "segments": [{"type": "tool_use", "id": "call-1", "roundRef": "call-1"}],
                "toolRounds": [{
                    "toolName": "read_files",
                    "toolCallId": "call-1",
                    "status": "done",
                    "toolContent": big,
                    "result": {"content": big, "ok": true}
                }]
            }
        }]);
        let out = turns_with_lazy_tool_results(&turns, "c1", "scope-abc");
        let round = &out[0]["projection"]["toolRounds"][0];
        assert!(round.get("toolContent").is_none());
        assert!(round["result"].get("content").is_none());
        assert_eq!(round["_snapshotToolResult"]["chars"], 5000);
        assert_eq!(round["_snapshotToolResult"]["ownerScope"], "scope-abc");

        let detail = tool_result_from_turn(&turns[0], "c1", "t1", 0, 2).unwrap();
        assert_eq!(detail["ok"], true);
        assert_eq!(detail["toolContent"], big);
        assert_eq!(
            tool_result_from_turn(&turns[0], "c1", "t1", 0, 1),
            Err(ToolResultError::Stale(2))
        );
        assert_eq!(
            tool_result_from_turn_value(&turns[0], "c1", "t1", &Value::Bool(true), 1),
            Err(ToolResultError::Stale(2))
        );
        assert_eq!(
            tool_result_from_turn_value(&turns[0], "c1", "t1", &Value::Bool(true), 2),
            Err(ToolResultError::NotFound)
        );
    }

    #[test]
    fn utf16_preview_handles_surrogate_boundary() {
        let s = "😀".repeat(200);
        let p = utf16_preview(&s);
        // Each emoji is 2 UTF-16 code units, so 240 units = 120 emojis.
        assert_eq!(p.chars().count(), 120);
    }
}
