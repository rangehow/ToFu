//! Causal replay rules and tool-history projection for persisted tool rounds.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde_json::{json, Map, Value};

use crate::error::RpcResult;
use crate::tool_results::tool_identity::{normalize_tool_caller, MAX_TOOL_CALLER_ID_CHARS};

const SUPERSEDED_PROVIDER_ATTEMPT_FIELD: &str = "_providerAttemptDiscarded";
const MAX_REPLAY_TOOL_NAME_CHARS: usize = 512;
const MAX_EXECUTION_ID_CHARS: usize = 256;
const MAX_LLM_ROUND_TEXT_CHARS: usize = 64;
const UNRECORDED_TOOL_RESULT_TEXT: &str =
    "Result not recorded: this call's execution was interrupted before its result was durably saved, so its effect is unknown. Check its effect before relying on it or repeating it.";
const UNRECORDED_TOOL_RESULT_FIELD: &str = "_resultNotRecorded";

fn identity_text(v: Option<&Value>) -> String {
    let Some(val) = v else {
        return String::new();
    };
    let raw = match val {
        Value::String(s) => s.clone(),
        Value::Number(n) if n.is_i64() || n.is_u64() => n.to_string(),
        _ => return String::new(),
    };
    let text: String = raw.trim().chars().take(MAX_EXECUTION_ID_CHARS).collect();
    if text.starts_with("@dispatching:") {
        String::new()
    } else {
        text
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum LlmRound {
    Int(i64),
    Text(String),
}

fn execution_llm_round(obj: &Map<String, Value>) -> Option<LlmRound> {
    match obj.get("llmRound") {
        Some(Value::Number(n)) => n.as_i64().map(LlmRound::Int),
        Some(Value::String(s)) => {
            let t = s.trim();
            if !t.is_empty() && t.chars().count() <= MAX_LLM_ROUND_TEXT_CHARS {
                Some(LlmRound::Text(t.to_owned()))
            } else {
                None
            }
        }
        _ => None,
    }
}

fn is_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().unwrap_or(0.0) != 0.0,
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

fn execution_identity(obj: &Map<String, Value>) -> (String, String) {
    let att = obj
        .get("attemptId")
        .filter(|v| is_truthy(v))
        .or_else(|| obj.get("_attemptId"));
    let task = obj
        .get("taskId")
        .filter(|v| is_truthy(v))
        .or_else(|| obj.get("_taskId"));
    (identity_text(att), identity_text(task))
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum BatchBase {
    Llm(String, LlmRound),
    Position(String, usize),
}

fn round_number(obj: &Map<String, Value>) -> Option<i64> {
    if let Some(v) = obj.get("roundNum") {
        return v.as_i64();
    }
    obj.get("_round")
        .and_then(Value::as_object)
        .and_then(|r| r.get("roundNum"))
        .and_then(Value::as_i64)
}

fn is_tool_carrier(obj: &Map<String, Value>) -> bool {
    obj.get("type").and_then(Value::as_str) == Some("tool_use")
        || obj.get("toolCallId").map(is_truthy).unwrap_or(false)
}

fn execution_batch_keys(rows: &[Value]) -> Vec<(BatchBase, usize)> {
    let mut occ_counts: HashMap<BatchBase, usize> = HashMap::new();
    let mut keys: Vec<(BatchBase, usize)> = Vec::with_capacity(rows.len());
    let mut prev_base: Option<BatchBase> = None;
    let mut prev_obj: Option<&Map<String, Value>> = None;
    let mut current_key: Option<(BatchBase, usize)> = None;
    let mut current_has_tool = false;
    let empty_map = Map::new();

    for (pos, raw) in rows.iter().enumerate() {
        let obj = raw.as_object().unwrap_or(&empty_map);
        let (att, task) = execution_identity(obj);
        let scope = if !att.is_empty() {
            att.clone()
        } else {
            task.clone()
        };
        let base = match execution_llm_round(obj) {
            Some(lr) => BatchBase::Llm(scope, lr),
            None => BatchBase::Position(scope, pos),
        };
        let unscoped = att.is_empty() && task.is_empty();
        let mut starts_new = current_key.is_none() || prev_base.as_ref() != Some(&base);

        if !starts_new && unscoped {
            if let Some(pobj) = prev_obj {
                let prev_rn = round_number(pobj);
                let cur_rn = round_number(obj);
                let counter_restarted = match (prev_rn, cur_rn) {
                    (Some(p), Some(c)) => c <= p,
                    _ => false,
                };
                let prose_after_tools = current_has_tool
                    && matches!(
                        obj.get("type").and_then(Value::as_str),
                        Some("text" | "thinking")
                    )
                    && !obj.get("terminal").map(is_truthy).unwrap_or(false);
                let round_prose_after_tools = current_has_tool
                    && (obj.get("assistantContent").map(is_truthy).unwrap_or(false)
                        || obj.get("thinking").map(is_truthy).unwrap_or(false));
                starts_new = counter_restarted || prose_after_tools || round_prose_after_tools;
            }
        }

        if starts_new {
            let occ = *occ_counts.get(&base).unwrap_or(&0);
            occ_counts.insert(base.clone(), occ + 1);
            current_key = Some((base.clone(), occ));
            current_has_tool = false;
        }

        keys.push(current_key.clone().expect("initialized"));
        current_has_tool = current_has_tool || is_tool_carrier(obj);
        prev_base = Some(base);
        prev_obj = Some(obj);
    }

    keys
}

fn canonical_sorted_value(v: &Value) -> Value {
    match v {
        Value::Object(m) => {
            let mut sorted: BTreeMap<String, Value> = BTreeMap::new();
            for (k, val) in m {
                sorted.insert(k.clone(), canonical_sorted_value(val));
            }
            let mut out = Map::new();
            for (k, val) in sorted {
                out.insert(k, val);
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(canonical_sorted_value).collect()),
        other => other.clone(),
    }
}

pub fn normalize_replay_tool_arguments(value: &Value) -> (Option<String>, bool) {
    match value {
        Value::String(s) => match serde_json::from_str::<Value>(s) {
            Ok(Value::Object(_)) => (Some(s.clone()), false),
            _ => (Some("{}".to_owned()), true),
        },
        Value::Object(_) => {
            let sorted = canonical_sorted_value(value);
            match serde_json::to_string(&sorted) {
                Ok(encoded) => (Some(encoded), false),
                Err(_) => (None, false),
            }
        }
        Value::Null => (Some("{}".to_owned()), true),
        _ => (None, false),
    }
}

pub fn is_superseded_provider_attempt_round(value: &Value) -> bool {
    let Some(obj) = value.as_object() else {
        return false;
    };
    if obj.get(SUPERSEDED_PROVIDER_ATTEMPT_FIELD) == Some(&Value::Bool(true)) {
        return true;
    }
    let Some(results) = obj.get("results").and_then(Value::as_array) else {
        return false;
    };
    let Some(first) = results.first().and_then(Value::as_object) else {
        return false;
    };
    if first.get("badge").and_then(Value::as_str) != Some("superseded") {
        return false;
    }
    let has_fetched_chars = first
        .get("fetchedChars")
        .and_then(Value::as_f64)
        .map(|n| n > 0.0)
        .unwrap_or(false);
    let has_real_result = obj
        .get("toolContent")
        .map(|v| !v.is_null())
        .unwrap_or(false)
        || first.get("fetched") == Some(&Value::Bool(true))
        || has_fetched_chars;
    !has_real_result
}

type ReceiptScope = (String, String, LlmRound);
type ReceiptKey = (String, String, LlmRound, String, Option<String>);

fn receipt_scope(obj: &Map<String, Value>) -> Option<ReceiptScope> {
    let (att, task) = execution_identity(obj);
    let lr = execution_llm_round(obj)?;
    if att.is_empty() && task.is_empty() {
        return None;
    }
    Some((att, task, lr))
}

fn receipt_id(v: Option<&Value>) -> Option<String> {
    let s = v.and_then(Value::as_str)?;
    let n = s.chars().count();
    if n > 0 && n <= MAX_TOOL_CALLER_ID_CHARS {
        Some(s.to_owned())
    } else {
        None
    }
}

fn add_container_receipt_keys(
    obj: &Map<String, Value>,
    children_opt: Option<&Value>,
    covered: &mut HashSet<ReceiptKey>,
) {
    let Some(scope) = receipt_scope(obj) else {
        return;
    };
    if obj.get("_hiddenToolAdapter") != Some(&Value::Bool(true)) {
        return;
    }
    let Some(children) = children_opt.and_then(Value::as_array) else {
        return;
    };
    for child in children {
        let Some(cobj) = child.as_object() else {
            continue;
        };
        let Some(cid) = receipt_id(cobj.get("call_id")) else {
            continue;
        };
        let rid = if cobj.contains_key("resultId") {
            let Some(r) = receipt_id(cobj.get("resultId")) else {
                continue;
            };
            Some(r)
        } else {
            None
        };
        covered.insert((scope.0.clone(), scope.1.clone(), scope.2.clone(), cid, rid));
    }
}

fn is_covered_delegated_receipt(obj: &Map<String, Value>, covered: &HashSet<ReceiptKey>) -> bool {
    let is_delegated = matches!(
        obj.get("source").and_then(Value::as_str),
        Some("execute_calls" | "execute_program")
    );
    if !is_delegated {
        return false;
    }
    let Some(scope) = receipt_scope(obj) else {
        return false;
    };
    let Some(rid) = receipt_id(
        obj.get("toolResultEvidence")
            .and_then(Value::as_object)
            .and_then(|e| e.get("resultId")),
    ) else {
        return false;
    };
    let Some(cid) = receipt_id(obj.get("toolCallId")) else {
        return false;
    };
    covered.contains(&(
        scope.0.clone(),
        scope.1.clone(),
        scope.2.clone(),
        cid.clone(),
        Some(rid),
    )) || covered.contains(&(scope.0, scope.1, scope.2, cid, None))
}

struct ReplayPrefix {
    rounds: Vec<Value>,
    positions: Vec<usize>,
    raw_prefix_length: usize,
    ignored_count: usize,
    blocked_position: Option<usize>,
    blocked_reason: String,
    delegated_receipt_count: usize,
}

fn scan_prefix(values: &[Value], container_children: Option<&Map<String, Value>>) -> ReplayPrefix {
    let mut replayable: Vec<Value> = Vec::new();
    let mut positions: Vec<usize> = Vec::new();
    let mut ignored_count = 0usize;
    let mut blocked_position: Option<usize> = None;
    let mut blocked_reason = String::new();
    let mut covered: HashSet<ReceiptKey> = HashSet::new();
    let mut delegated_receipt_count = 0usize;

    for (pos, raw) in values.iter().enumerate() {
        let Some(obj) = raw.as_object() else {
            ignored_count += 1;
            continue;
        };
        if is_superseded_provider_attempt_round(raw) {
            ignored_count += 1;
            continue;
        }
        let pos_key = pos.to_string();
        let child_val = container_children.and_then(|m| m.get(&pos_key));
        if is_covered_delegated_receipt(obj, &covered) {
            add_container_receipt_keys(obj, child_val, &mut covered);
            ignored_count += 1;
            delegated_receipt_count += 1;
            continue;
        }

        let tool_call_id = obj.get("toolCallId");
        if matches!(tool_call_id, None | Some(Value::Null)) {
            ignored_count += 1;
            continue;
        }
        let valid_id = tool_call_id
            .and_then(Value::as_str)
            .map(|s| !s.is_empty() && s.chars().count() <= MAX_TOOL_CALLER_ID_CHARS)
            .unwrap_or(false);
        if !valid_id {
            blocked_position = Some(pos);
            blocked_reason = "invalid_tool_call_id".to_owned();
            break;
        }

        let valid_name = obj
            .get("toolName")
            .and_then(Value::as_str)
            .map(|s| !s.is_empty() && s.chars().count() <= MAX_REPLAY_TOOL_NAME_CHARS)
            .unwrap_or(false);
        if !valid_name {
            blocked_position = Some(pos);
            blocked_reason = "invalid_tool_name".to_owned();
            break;
        }

        match obj.get("toolContent") {
            Some(Value::String(_)) => {}
            None | Some(Value::Null) => {
                blocked_position = Some(pos);
                blocked_reason = "missing_tool_result".to_owned();
                break;
            }
            _ => {
                blocked_position = Some(pos);
                blocked_reason = "invalid_tool_result".to_owned();
                break;
            }
        }

        let caller_val = obj.get("caller").unwrap_or(&Value::Null);
        let (caller, caller_err) = normalize_tool_caller(caller_val, true);
        if caller_err.is_some() {
            blocked_position = Some(pos);
            blocked_reason = "invalid_tool_caller".to_owned();
            break;
        }

        let raw_args = obj.get("toolArgs").unwrap_or(&Value::Null);
        let (tool_args, repaired) = normalize_replay_tool_arguments(raw_args);
        let Some(tool_args) = tool_args else {
            blocked_position = Some(pos);
            blocked_reason = "invalid_tool_arguments".to_owned();
            break;
        };

        let mut normalized = obj.clone();
        normalized.insert("toolArgs".to_owned(), Value::String(tool_args));
        if repaired {
            normalized.insert("_toolArgsSanitizedForReplay".to_owned(), Value::Bool(true));
        }
        match caller {
            None => {
                normalized.remove("caller");
            }
            Some(c) => {
                normalized.insert("caller".to_owned(), c);
            }
        }
        add_container_receipt_keys(&normalized, child_val, &mut covered);
        replayable.push(Value::Object(normalized));
        positions.push(pos);
    }

    let raw_prefix_length = positions.last().map(|p| p + 1).unwrap_or(0);
    ReplayPrefix {
        rounds: replayable,
        positions,
        raw_prefix_length,
        ignored_count,
        blocked_position,
        blocked_reason,
        delegated_receipt_count,
    }
}

pub fn op_normalize_replay_args(payload: &Value) -> RpcResult<Value> {
    let val = payload.get("value").unwrap_or(&Value::Null);
    let (args, repaired) = normalize_replay_tool_arguments(val);
    Ok(json!({"arguments": args, "repaired": repaired}))
}

pub fn op_is_superseded_round(payload: &Value) -> RpcResult<Value> {
    let val = payload.get("value").unwrap_or(&Value::Null);
    Ok(Value::Bool(is_superseded_provider_attempt_round(val)))
}

pub fn op_scan_replayable_prefix(payload: &Value) -> RpcResult<Value> {
    let values = payload
        .get("values")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let children = payload.get("container_children").and_then(Value::as_object);
    let p = scan_prefix(values, children);
    Ok(json!({
        "rounds": p.rounds,
        "positions": p.positions,
        "raw_prefix_length": p.raw_prefix_length,
        "ignored_count": p.ignored_count,
        "blocked_position": p.blocked_position,
        "blocked_reason": p.blocked_reason,
        "delegated_receipt_count": p.delegated_receipt_count,
    }))
}

pub fn op_pair_announced_calls(payload: &Value) -> RpcResult<Value> {
    let rows = payload
        .get("values")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let has_blocks = rows.iter().any(|r| {
        r.as_object()
            .and_then(|o| o.get("_anthropicContentBlocks"))
            .map(is_truthy)
            .unwrap_or(false)
    });
    if !has_blocks {
        return Ok(Value::Array(rows.to_vec()));
    }
    let keys = execution_batch_keys(rows);
    let mut recorded_ids: HashSet<String> = rows
        .iter()
        .filter_map(|r| {
            r.as_object()
                .and_then(|o| o.get("toolCallId"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .collect();
    let mut paired: Vec<Value> = Vec::with_capacity(rows.len());
    let mut start = 0usize;
    while start < rows.len() {
        let mut end = start + 1;
        while end < rows.len() && keys[end] == keys[start] {
            end += 1;
        }
        paired.extend_from_slice(&rows[start..end]);
        for carrier in &rows[start..end] {
            let Some(cobj) = carrier.as_object() else {
                continue;
            };
            let Some(blocks) = cobj
                .get("_anthropicContentBlocks")
                .and_then(Value::as_array)
            else {
                continue;
            };
            for block in blocks {
                let Some(bobj) = block.as_object() else {
                    continue;
                };
                if bobj.get("type").and_then(Value::as_str) != Some("tool_use") {
                    continue;
                }
                let Some(bid) = bobj
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty() && s.chars().count() <= MAX_TOOL_CALLER_ID_CHARS)
                else {
                    continue;
                };
                let Some(bname) = bobj
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty() && s.chars().count() <= MAX_REPLAY_TOOL_NAME_CHARS)
                else {
                    continue;
                };
                let Some(binput) = bobj.get("input").filter(|v| v.is_object()) else {
                    continue;
                };
                if recorded_ids.contains(bid) {
                    continue;
                }
                let (args, _) = normalize_replay_tool_arguments(binput);
                let Some(arguments) = args else {
                    continue;
                };
                let mut occ = Map::new();
                occ.insert("toolCallId".to_owned(), Value::String(bid.to_owned()));
                occ.insert("toolName".to_owned(), Value::String(bname.to_owned()));
                occ.insert("toolArgs".to_owned(), Value::String(arguments));
                occ.insert(
                    "toolContent".to_owned(),
                    Value::String(UNRECORDED_TOOL_RESULT_TEXT.to_owned()),
                );
                occ.insert("status".to_owned(), Value::String("aborted".to_owned()));
                occ.insert(UNRECORDED_TOOL_RESULT_FIELD.to_owned(), Value::Bool(true));
                for field in ["llmRound", "attemptId", "taskId"] {
                    if let Some(v) = cobj.get(field).filter(|v| !v.is_null()) {
                        occ.insert(field.to_owned(), v.clone());
                    }
                }
                occ.insert(
                    "source".to_owned(),
                    Value::String("native_direct".to_owned()),
                );
                recorded_ids.insert(bid.to_owned());
                paired.push(Value::Object(occ));
            }
        }
        start = end;
    }
    Ok(Value::Array(paired))
}

pub fn op_checkpoint_retention_positions(payload: &Value) -> RpcResult<Value> {
    let values = payload
        .get("values")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let boundary = payload
        .get("blocked_position")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .unwrap_or(values.len());
    let positions: Vec<usize> = (0..boundary.min(values.len()))
        .filter(|&pos| !is_superseded_provider_attempt_round(&values[pos]))
        .collect();
    Ok(json!({
        "boundary": boundary,
        "positions": positions,
    }))
}

pub fn op_canonical_resume_anchor(payload: &Value) -> RpcResult<Value> {
    let op = payload
        .get("operation")
        .and_then(Value::as_str)
        .unwrap_or("");
    let Some(stored) = payload.get("stored").and_then(Value::as_object) else {
        return Ok(Value::Null);
    };
    let requested = payload.get("requested").unwrap_or(&Value::Null);
    if requested.is_null() {
        return Ok(Value::Object(stored.clone()));
    }
    let Some(req_obj) = requested.as_object() else {
        return Ok(Value::Null);
    };
    if req_obj == stored {
        return Ok(Value::Object(stored.clone()));
    }
    if op != "checkpoint_resume" {
        return Ok(Value::Null);
    }
    if req_obj.contains_key("retainedToolRoundPositions") {
        return Ok(Value::Null);
    }
    let Some(stored_positions) = stored.get("retainedToolRoundPositions") else {
        return Ok(Value::Null);
    };
    let mut expanded = req_obj.clone();
    expanded.insert(
        "retainedToolRoundPositions".to_owned(),
        stored_positions.clone(),
    );
    if &expanded != stored {
        return Ok(Value::Null);
    }
    Ok(Value::Object(stored.clone()))
}

pub fn op_build_tool_history_round(payload: &Value) -> RpcResult<Value> {
    let batch = payload
        .get("batch")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let children = payload.get("container_children").and_then(Value::as_object);
    let prefix = scan_prefix(batch, children);

    let mut assistant_content = String::new();
    let mut thinking: Option<String> = None;
    let mut thinking_sig: Option<String> = None;
    let mut tool_calls: Vec<Value> = Vec::new();
    let mut tool_results: Vec<Value> = Vec::new();

    for round in prefix.rounds {
        let Some(obj) = round.as_object() else {
            continue;
        };
        if assistant_content.is_empty() {
            if let Some(s) = obj.get("assistantContent").and_then(Value::as_str) {
                if !s.is_empty() {
                    assistant_content = s.to_owned();
                }
            }
        }
        if thinking.is_none() {
            if let Some(s) = obj.get("thinking").and_then(Value::as_str) {
                if !s.is_empty() {
                    thinking = Some(s.to_owned());
                }
            }
        }
        if thinking_sig.is_none() {
            if let Some(s) = obj.get("thinkingSignature").and_then(Value::as_str) {
                if !s.is_empty() {
                    thinking_sig = Some(s.to_owned());
                }
            }
        }

        let mut tc = Map::new();
        tc.insert(
            "id".to_owned(),
            obj.get("toolCallId").cloned().unwrap_or(Value::Null),
        );
        tc.insert(
            "name".to_owned(),
            obj.get("toolName").cloned().unwrap_or(Value::Null),
        );
        tc.insert(
            "arguments".to_owned(),
            obj.get("toolArgs").cloned().unwrap_or(Value::Null),
        );
        if let Some(extra) = obj.get("extraContent").and_then(Value::as_object) {
            tc.insert("extraContent".to_owned(), Value::Object(extra.clone()));
        }
        if let Some(caller) = obj.get("caller").filter(|v| !v.is_null()) {
            tc.insert("caller".to_owned(), caller.clone());
        }
        tool_calls.push(Value::Object(tc));

        let content = if obj
            .get("toolModelContent")
            .map(Value::is_array)
            .unwrap_or(false)
            && !obj.get("_persistCompacted").map(is_truthy).unwrap_or(false)
            && obj.get("compactionLayer").and_then(Value::as_str) != Some("L1")
        {
            obj.get("toolModelContent").cloned().unwrap_or(Value::Null)
        } else {
            obj.get("toolContent")
                .filter(|v| is_truthy(v))
                .cloned()
                .unwrap_or_else(|| Value::String(String::new()))
        };

        let mut tr = Map::new();
        tr.insert(
            "tool_call_id".to_owned(),
            obj.get("toolCallId").cloned().unwrap_or(Value::Null),
        );
        tr.insert("content".to_owned(), content);
        if let Some(caller) = obj.get("caller").filter(|v| !v.is_null()) {
            tr.insert("caller".to_owned(), caller.clone());
        }
        tool_results.push(Value::Object(tr));
    }

    let mut out = Map::new();
    out.insert(
        "assistantContent".to_owned(),
        Value::String(assistant_content),
    );
    out.insert("toolCalls".to_owned(), Value::Array(tool_calls));
    out.insert("toolResults".to_owned(), Value::Array(tool_results));
    if let Some(t) = thinking {
        out.insert("thinking".to_owned(), Value::String(t));
    }
    if let Some(ts) = thinking_sig {
        out.insert("thinkingSignature".to_owned(), Value::String(ts));
    }
    Ok(Value::Object(out))
}
