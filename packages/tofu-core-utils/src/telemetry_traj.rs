//! Pure-Rust ports of `packages/tofu-core-utils/src`, `packages/tofu-core-utils/src`,
//! `packages/tofu-core-utils/src`, `packages/tofu-front-rs/host/src/routes/providers.rs`, `packages/tofu-core-utils/src/cost_engine.rs`,
//! and `packages/tofu-core-utils/src`.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use chrono::{Duration, NaiveDate};
use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::cost_engine::py_round;
use crate::error::{CoreError, CoreResult};
use crate::pycompat::{py_json_dumps, py_str, py_strip, py_truthy, strict_int};

// ============================================================================
// 1. packages/tofu-core-utils/src
// ============================================================================

pub const AVAILABLE_FORMATS: &[&str] = &[
    "sharegpt",
    "openai-finetune",
    "anthropic",
    "tofu-native",
    "atif",
];

const GATEWAY_TOOLS: &[&str] = &["execute", "execute_tools", "execute_program"];
const GATEWAY_CHILD_SOURCES: &[&str] = &["execute_calls", "execute_program"];

pub fn coerce_text(content: Option<&Value>) -> String {
    let Some(val) = content else {
        return String::new();
    };
    match val {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Array(items) => {
            let mut out = String::new();
            for item in items {
                let Some(b) = item.as_object() else {
                    continue;
                };
                match b.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(t) = b.get("text").and_then(Value::as_str) {
                            out.push_str(t);
                        }
                    }
                    Some("image" | "image_url") => out.push_str("[image]"),
                    _ => {
                        if let Some(v) = b.get("text") {
                            if py_truthy(v) {
                                out.push_str(&py_str(v));
                            }
                        }
                    }
                }
            }
            out
        }
        other => py_str(other),
    }
}

fn input_messages(task: &Map<String, Value>) -> Vec<Map<String, Value>> {
    task.get("messages")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_object).cloned().collect())
        .unwrap_or_default()
}

fn assistant_turn(task: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert("role".into(), Value::String("assistant".into()));
    let content = task
        .get("content")
        .filter(|v| py_truthy(v))
        .cloned()
        .unwrap_or_else(|| Value::String(String::new()));
    out.insert("content".into(), content);
    if let Some(rounds) = task.get("toolRounds").and_then(Value::as_array) {
        if let Some(last) = rounds.last().and_then(Value::as_object) {
            if let Some(tcs) = last.get("tool_calls").filter(|v| py_truthy(v)) {
                out.insert("tool_calls".into(), tcs.clone());
            }
        }
    }
    if let Some(th) = task.get("thinking").filter(|v| py_truthy(v)) {
        out.insert("reasoning_content".into(), th.clone());
    }
    out
}

fn tool_messages_from_rounds(rounds: &[Value]) -> Vec<Map<String, Value>> {
    let mut out = Vec::new();
    for rnd in rounds {
        let Some(rm) = rnd.as_object() else {
            continue;
        };
        let Some(results) = rm.get("results").and_then(Value::as_array) else {
            continue;
        };
        for r in results {
            let Some(res_m) = r.as_object() else {
                continue;
            };
            let tcid = res_m
                .get("tool_call_id")
                .filter(|v| py_truthy(v))
                .or_else(|| res_m.get("id").filter(|v| py_truthy(v)))
                .cloned()
                .unwrap_or_else(|| Value::String(String::new()));
            let name = res_m
                .get("name")
                .filter(|v| py_truthy(v))
                .cloned()
                .unwrap_or_else(|| Value::String(String::new()));
            let raw_content = res_m
                .get("result")
                .filter(|v| py_truthy(v))
                .or_else(|| res_m.get("content").filter(|v| py_truthy(v)));
            let mut m = Map::new();
            m.insert("role".into(), Value::String("tool".into()));
            m.insert("tool_call_id".into(), tcid);
            m.insert("name".into(), name);
            m.insert("content".into(), Value::String(coerce_text(raw_content)));
            out.push(m);
        }
    }
    out
}

fn to_sharegpt(task: &Map<String, Value>) -> Value {
    let mut out: Vec<Value> = Vec::new();
    for m in input_messages(task) {
        let role = match m.get("role").and_then(Value::as_str).unwrap_or("user") {
            "system" => "system",
            "user" => "human",
            "assistant" => "gpt",
            "tool" => "tool",
            _ => "human",
        };
        out.push(json!({"from": role, "value": coerce_text(m.get("content"))}));
    }
    let empty_rounds = Vec::new();
    let rounds = task
        .get("toolRounds")
        .and_then(Value::as_array)
        .unwrap_or(&empty_rounds);
    for tm in tool_messages_from_rounds(rounds) {
        let content = tm.get("content").and_then(Value::as_str).unwrap_or("");
        out.push(json!({"from": "tool", "value": content}));
    }
    let a = assistant_turn(task);
    let a_content = a
        .get("content")
        .cloned()
        .unwrap_or_else(|| Value::String(String::new()));
    if let Some(tcs) = a.get("tool_calls").filter(|v| py_truthy(v)) {
        out.push(json!({
            "from": "gpt",
            "value": a_content,
            "tool_calls": py_json_dumps(tcs, false, false, false),
        }));
    } else {
        out.push(json!({"from": "gpt", "value": a_content}));
    }
    Value::Array(out)
}

fn to_openai_finetune(task: &Map<String, Value>) -> Value {
    let mut msgs: Vec<Value> = Vec::new();
    for m in input_messages(task) {
        let role = m
            .get("role")
            .cloned()
            .unwrap_or_else(|| Value::String("user".into()));
        msgs.push(json!({"role": role, "content": coerce_text(m.get("content"))}));
    }
    let empty_rounds = Vec::new();
    let rounds = task
        .get("toolRounds")
        .and_then(Value::as_array)
        .unwrap_or(&empty_rounds);
    for tm in tool_messages_from_rounds(rounds) {
        msgs.push(Value::Object(tm));
    }
    let a = assistant_turn(task);
    let mut msg = Map::new();
    msg.insert("role".into(), Value::String("assistant".into()));
    msg.insert(
        "content".into(),
        a.get("content")
            .cloned()
            .unwrap_or_else(|| Value::String(String::new())),
    );
    if let Some(tcs) = a.get("tool_calls").filter(|v| py_truthy(v)) {
        msg.insert("tool_calls".into(), tcs.clone());
    }
    msgs.push(Value::Object(msg));
    json!({"messages": msgs})
}

fn to_anthropic(task: &Map<String, Value>) -> Value {
    let mut sys_text = String::new();
    let mut msgs: Vec<Value> = Vec::new();
    for m in input_messages(task) {
        let role = m.get("role").and_then(Value::as_str).unwrap_or("user");
        let text = coerce_text(m.get("content"));
        if role == "system" {
            if sys_text.is_empty() {
                sys_text = text;
            } else {
                let joined = format!("{sys_text}\n{text}");
                sys_text = py_strip(&joined).to_owned();
            }
            continue;
        }
        msgs.push(json!({
            "role": role,
            "content": [{"type": "text", "text": text}],
        }));
    }
    let a = assistant_turn(task);
    let mut blocks: Vec<Value> = Vec::new();
    if let Some(rc) = a.get("reasoning_content").filter(|v| py_truthy(v)) {
        blocks.push(json!({"type": "thinking", "thinking": rc}));
    }
    if let Some(c) = a.get("content").filter(|v| py_truthy(v)) {
        blocks.push(json!({"type": "text", "text": c}));
    }
    if let Some(tcs) = a.get("tool_calls").and_then(Value::as_array) {
        for tc in tcs {
            let Some(tcm) = tc.as_object() else {
                continue;
            };
            let fn_obj = tcm
                .get("function")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let raw_args = fn_obj
                .get("arguments")
                .filter(|v| py_truthy(v))
                .and_then(Value::as_str)
                .unwrap_or("{}");
            if let Ok(parsed) = serde_json::from_str::<Value>(raw_args) {
                blocks.push(json!({
                    "type": "tool_use",
                    "id": tcm.get("id").filter(|v| py_truthy(v)).cloned().unwrap_or_else(|| Value::String(String::new())),
                    "name": fn_obj.get("name").filter(|v| py_truthy(v)).cloned().unwrap_or_else(|| Value::String(String::new())),
                    "input": parsed,
                }));
            }
        }
    }
    if blocks.is_empty() {
        blocks.push(json!({"type": "text", "text": ""}));
    }
    msgs.push(json!({"role": "assistant", "content": blocks}));
    let mut out = Map::new();
    out.insert("messages".into(), Value::Array(msgs));
    if !sys_text.is_empty() {
        out.insert("system".into(), Value::String(sys_text));
    }
    Value::Object(out)
}

fn to_tofu_native(task: &Map<String, Value>) -> Value {
    json!({
        "task_id": task.get("id").cloned().unwrap_or(Value::Null),
        "kind": task.get("kind").filter(|v| py_truthy(v)).cloned().unwrap_or_else(|| Value::String("chat".into())),
        "status": task.get("status").cloned().unwrap_or(Value::Null),
        "finish_reason": task.get("finishReason").cloned().unwrap_or(Value::Null),
        "usage": task.get("usage").filter(|v| py_truthy(v)).cloned().unwrap_or_else(|| json!({})),
        "messages": task.get("messages").filter(|v| py_truthy(v)).cloned().unwrap_or_else(|| json!([])),
        "events": task.get("events").filter(|v| py_truthy(v)).cloned().unwrap_or_else(|| json!([])),
        "tool_rounds": task.get("toolRounds").filter(|v| py_truthy(v)).cloned().unwrap_or_else(|| json!([])),
        "final_assistant": Value::Object(assistant_turn(task)),
    })
}

pub fn atif_needs_reconstruct(task: &Value) -> bool {
    let Some(tm) = task.as_object() else {
        return false;
    };
    let messages = input_messages(tm);
    let includes_run = match tm.get("_messages_include_current_run") {
        Some(v) if !v.is_null() => py_truthy(v),
        _ => {
            let last_user = messages
                .iter()
                .enumerate()
                .filter(|(_, m)| {
                    m.get("role").and_then(Value::as_str) == Some("user")
                        && !m.get("_isMeta").is_some_and(py_truthy)
                })
                .map(|(i, _)| i as isize)
                .max()
                .unwrap_or(-1);
            let start = (last_user + 1) as usize;
            messages[start..].iter().any(|m| {
                m.get("role").and_then(Value::as_str) == Some("tool")
                    || m.get("tool_calls").is_some_and(py_truthy)
            })
        }
    };
    if includes_run {
        return false;
    }
    tm.get("toolRounds")
        .and_then(Value::as_array)
        .is_some_and(|rounds| {
            rounds
                .iter()
                .any(|r| r.as_object().is_some_and(|m| m.contains_key("toolCallId")))
        })
}

fn atif_messages(
    task: &Map<String, Value>,
    reconstructed_tool_msgs: Option<&[Value]>,
) -> Vec<Map<String, Value>> {
    let mut messages = input_messages(task);
    let includes_run = match task.get("_messages_include_current_run") {
        Some(v) if !v.is_null() => py_truthy(v),
        _ => {
            let last_user = messages
                .iter()
                .enumerate()
                .filter(|(_, m)| {
                    m.get("role").and_then(Value::as_str) == Some("user")
                        && !m.get("_isMeta").is_some_and(py_truthy)
                })
                .map(|(i, _)| i as isize)
                .max()
                .unwrap_or(-1);
            let start = (last_user + 1) as usize;
            messages[start..].iter().any(|m| {
                m.get("role").and_then(Value::as_str) == Some("tool")
                    || m.get("tool_calls").is_some_and(py_truthy)
            })
        }
    };
    if !includes_run {
        let empty = Vec::new();
        let rounds = task
            .get("toolRounds")
            .and_then(Value::as_array)
            .unwrap_or(&empty);
        if rounds
            .iter()
            .any(|r| r.as_object().is_some_and(|m| m.contains_key("toolCallId")))
        {
            if let Some(rec) = reconstructed_tool_msgs {
                for m in rec {
                    if let Some(mm) = m.as_object() {
                        messages.push(mm.clone());
                    }
                }
            }
        } else {
            for rnd in rounds {
                let Some(rm) = rnd.as_object() else {
                    continue;
                };
                if !rm.get("tool_calls").is_some_and(py_truthy) {
                    continue;
                }
                let mut m = Map::new();
                m.insert("role".into(), Value::String("assistant".into()));
                m.insert(
                    "content".into(),
                    rm.get("assistantContent")
                        .filter(|v| py_truthy(v))
                        .cloned()
                        .unwrap_or_else(|| Value::String(String::new())),
                );
                m.insert("tool_calls".into(), rm["tool_calls"].clone());
                messages.push(m);
                messages.extend(tool_messages_from_rounds(std::slice::from_ref(rnd)));
            }
        }
    }
    let needs_final = match messages.last() {
        None => true,
        Some(last) => {
            last.get("role").and_then(Value::as_str) != Some("assistant")
                || last.get("tool_calls").is_some_and(py_truthy)
        }
    };
    if needs_final {
        let mut final_msg = assistant_turn(task);
        final_msg.shift_remove("tool_calls");
        messages.push(final_msg);
    }
    messages
}

#[derive(Hash, PartialEq, Eq, Clone)]
enum MsgIdentity {
    Tool(String),
    Calls(Vec<(String, String)>),
    Other(Option<String>, String),
}

fn message_identity(msg: &Map<String, Value>) -> MsgIdentity {
    let role = msg.get("role").and_then(Value::as_str);
    if role == Some("tool") {
        let cid = msg
            .get("tool_call_id")
            .filter(|v| py_truthy(v))
            .map(py_str)
            .unwrap_or_default();
        return MsgIdentity::Tool(cid);
    }
    let calls: Vec<(String, String)> = msg
        .get("tool_calls")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_object)
                .map(|tc| {
                    let id = tc
                        .get("id")
                        .filter(|v| py_truthy(v))
                        .map(py_str)
                        .unwrap_or_default();
                    let name = tc
                        .get("function")
                        .and_then(Value::as_object)
                        .and_then(|f| f.get("name"))
                        .filter(|v| py_truthy(v))
                        .map(py_str)
                        .unwrap_or_default();
                    (id, name)
                })
                .collect()
        })
        .unwrap_or_default();
    if role == Some("assistant") && !calls.is_empty() {
        return MsgIdentity::Calls(calls);
    }
    MsgIdentity::Other(role.map(ToOwned::to_owned), coerce_text(msg.get("content")))
}

fn full_history_messages(
    task: &Map<String, Value>,
    messages: Vec<Map<String, Value>>,
) -> Vec<Map<String, Value>> {
    let Some(archives) = task.get("_compaction_archives").and_then(Value::as_array) else {
        return messages;
    };
    if archives.is_empty() {
        return messages;
    }
    type TrajView<'a> = (Vec<Map<String, Value>>, Option<&'a Map<String, Value>>);
    let mut views: Vec<TrajView<'_>> = Vec::new();
    for rec in archives {
        let rec_obj = rec.as_object();
        let view_msgs = rec_obj
            .and_then(|r| r.get("messages"))
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_object).cloned().collect())
            .unwrap_or_default();
        views.push((view_msgs, rec_obj));
    }
    views.push((messages, None));

    let mut out: Vec<Map<String, Value>> = Vec::new();
    let mut previous: Vec<Map<String, Value>> = Vec::new();
    for (view, record) in views {
        let mut repeated: HashMap<MsgIdentity, usize> = HashMap::new();
        for m in &previous {
            *repeated.entry(message_identity(m)).or_default() += 1;
        }
        for m in &view {
            let ident = message_identity(m);
            if let Some(cnt) = repeated.get_mut(&ident) {
                if *cnt > 0 {
                    *cnt -= 1;
                    continue;
                }
            }
            out.push(m.clone());
        }
        if let Some(rec) = record {
            let trigger = rec
                .get("trigger")
                .filter(|v| py_truthy(v))
                .map(py_str)
                .unwrap_or_else(|| "unknown".to_owned());
            let round_num = rec
                .get("round_num")
                .map(py_str)
                .unwrap_or_else(|| "0".to_owned());
            let mut marker = Map::new();
            marker.insert("role".into(), Value::String("system".into()));
            marker.insert("_isMeta".into(), Value::Bool(true));
            marker.insert(
                "content".into(),
                Value::String(format!(
                    "[compaction: {trigger} at round {round_num}; {} messages before the fold]",
                    view.len()
                )),
            );
            out.push(marker);
        }
        previous = view;
    }
    out
}

fn parse_tool_args(raw_args: Option<&Value>) -> Value {
    match raw_args {
        None => json!({}),
        Some(Value::String(s)) => {
            let src = if s.is_empty() { "{}" } else { s.as_str() };
            match serde_json::from_str::<Value>(src) {
                Ok(v @ Value::Object(_)) => v,
                Ok(other) => json!({"_raw": other}),
                Err(_) => json!({"_raw": s}),
            }
        }
        Some(v @ Value::Object(_)) => v.clone(),
        Some(other) => json!({"_raw": other}),
    }
}

fn atif_steps(messages: &[Map<String, Value>]) -> Vec<Map<String, Value>> {
    let mut steps: Vec<Map<String, Value>> = Vec::new();
    let mut pending: HashMap<String, Vec<usize>> = HashMap::new();

    for message in messages {
        let role = message
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("user");
        if role == "tool" {
            let call_id = message
                .get("tool_call_id")
                .filter(|v| py_truthy(v))
                .map(py_str)
                .unwrap_or_default();
            let content = coerce_text(message.get("content"));
            let target_idx = pending.get_mut(&call_id).and_then(|q| {
                if q.is_empty() {
                    None
                } else {
                    Some(q.remove(0))
                }
            });
            if let Some(idx) = target_idx {
                let mut res = Map::new();
                res.insert("content".into(), Value::String(content));
                res.insert("source_call_id".into(), Value::String(call_id));
                let step = &mut steps[idx];
                let obs = step
                    .entry("observation".to_owned())
                    .or_insert_with(|| json!({"results": []}));
                if let Some(arr) = obs
                    .as_object_mut()
                    .and_then(|o| o.get_mut("results"))
                    .and_then(Value::as_array_mut)
                {
                    arr.push(Value::Object(res));
                }
            } else {
                let mut orphan = Map::new();
                orphan.insert("step_id".into(), Value::from(steps.len() + 1));
                orphan.insert("source".into(), Value::String("agent".into()));
                orphan.insert("message".into(), Value::String(String::new()));
                orphan.insert(
                    "observation".into(),
                    json!({"results": [{"content": content}]}),
                );
                orphan.insert(
                    "extra".into(),
                    json!({"original_role": "tool", "orphan_call_id": call_id}),
                );
                steps.push(orphan);
            }
            continue;
        }
        let source = if role == "assistant" {
            "agent"
        } else if matches!(role, "system" | "developer") {
            "system"
        } else {
            "user"
        };
        let step_idx = steps.len();
        let mut step = Map::new();
        step.insert("step_id".into(), Value::from(step_idx + 1));
        step.insert("source".into(), Value::String(source.into()));
        step.insert(
            "message".into(),
            Value::String(coerce_text(message.get("content"))),
        );
        if role == "assistant" {
            if let Some(rc) = message.get("reasoning_content").filter(|v| py_truthy(v)) {
                step.insert(
                    "reasoning_content".into(),
                    Value::String(coerce_text(Some(rc))),
                );
            }
            let mut calls: Vec<Value> = Vec::new();
            if let Some(tcs) = message.get("tool_calls").and_then(Value::as_array) {
                for tc in tcs {
                    let Some(tcm) = tc.as_object() else {
                        continue;
                    };
                    let Some(fn_obj) = tcm
                        .get("function")
                        .filter(|v| py_truthy(v))
                        .and_then(Value::as_object)
                        .or_else(|| {
                            tcm.get("function")
                                .filter(|v| v.is_null())
                                .map(|_| None)
                                .unwrap_or(None)
                        })
                    else {
                        if tcm.get("function").is_none_or(|v| v.is_null()) {
                            let call_id = tcm
                                .get("id")
                                .filter(|v| py_truthy(v))
                                .map(py_str)
                                .unwrap_or_default();
                            calls.push(json!({
                                "tool_call_id": call_id,
                                "function_name": "",
                                "arguments": {"_raw": Value::Null},
                            }));
                            if !call_id.is_empty() {
                                pending.entry(call_id).or_default().push(step_idx);
                            }
                        }
                        continue;
                    };
                    let args = parse_tool_args(fn_obj.get("arguments"));
                    let call_id = tcm
                        .get("id")
                        .filter(|v| py_truthy(v))
                        .map(py_str)
                        .unwrap_or_default();
                    let fn_name = fn_obj
                        .get("name")
                        .filter(|v| py_truthy(v))
                        .map(py_str)
                        .unwrap_or_default();
                    calls.push(json!({
                        "tool_call_id": call_id,
                        "function_name": fn_name,
                        "arguments": args,
                    }));
                    if !call_id.is_empty() {
                        pending.entry(call_id).or_default().push(step_idx);
                    }
                }
            }
            if !calls.is_empty() {
                step.insert("tool_calls".into(), Value::Array(calls));
            }
        }
        steps.push(step);
    }
    steps
}

fn is_gateway_child(row: &Map<String, Value>) -> bool {
    row.get("parentToolCallId").is_some_and(py_truthy)
        || row
            .get("source")
            .and_then(Value::as_str)
            .is_some_and(|s| GATEWAY_CHILD_SOURCES.contains(&s))
}

fn receipt_names_call(parent: &Map<String, Value>, call_id: &str) -> bool {
    let receipt = coerce_text(parent.get("toolContent"));
    let pat = format!(r#""call_id"\s*:\s*"{}""#, regex::escape(call_id));
    Regex::new(&pat).is_ok_and(|re| re.is_match(&receipt))
}

fn with_gateway_children(
    steps: Vec<Map<String, Value>>,
    rounds: Option<&Value>,
) -> Vec<Map<String, Value>> {
    let rows: Vec<&Map<String, Value>> = rounds
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_object)
                .filter(|r| r.get("toolCallId").is_some_and(py_truthy))
                .collect()
        })
        .unwrap_or_default();
    if !rows.iter().any(|r| is_gateway_child(r)) {
        return steps;
    }
    let mut present: HashSet<(String, String)> = HashSet::new();
    let mut occurrences: HashMap<String, Vec<usize>> = HashMap::new();
    for (idx, step) in steps.iter().enumerate() {
        if let Some(tcs) = step.get("tool_calls").and_then(Value::as_array) {
            for tc in tcs {
                if let Some(tcm) = tc.as_object() {
                    let cid = tcm
                        .get("tool_call_id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let fname = tcm
                        .get("function_name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    present.insert((cid.clone(), fname));
                    occurrences.entry(cid).or_default().push(idx);
                }
            }
        }
    }

    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut anchors: HashMap<usize, Option<usize>> = HashMap::new();
    let mut parents: Vec<(usize, &Map<String, Value>)> = Vec::new();
    let mut children: Vec<&Map<String, Value>> = Vec::new();

    for (row_idx, row) in rows.iter().enumerate() {
        if is_gateway_child(row) {
            children.push(*row);
            continue;
        }
        let cid = py_str(&row["toolCallId"]);
        let ordinal = *seen.get(&cid).unwrap_or(&0);
        seen.insert(cid.clone(), ordinal + 1);
        let anchor = occurrences
            .get(&cid)
            .filter(|v| !v.is_empty())
            .map(|v| v[ordinal.min(v.len() - 1)]);
        anchors.insert(row_idx, anchor);
        if row
            .get("toolName")
            .and_then(Value::as_str)
            .is_some_and(|n| GATEWAY_TOOLS.contains(&n))
        {
            parents.push((row_idx, *row));
        }
    }

    let mut after: HashMap<usize, Vec<Map<String, Value>>> = HashMap::new();
    let mut tail: Vec<Map<String, Value>> = Vec::new();

    for child in children {
        let call_id = py_str(&child["toolCallId"]);
        let name = child
            .get("toolName")
            .filter(|v| py_truthy(v))
            .map(py_str)
            .unwrap_or_default();
        if present.contains(&(call_id.clone(), name.clone())) {
            continue;
        }
        let child_round = child.get("llmRound");
        let same_round: Vec<(usize, &Map<String, Value>)> = parents
            .iter()
            .copied()
            .filter(|(_, p)| p.get("llmRound") == child_round)
            .collect();
        let named = child
            .get("parentToolCallId")
            .filter(|v| py_truthy(v))
            .map(py_str)
            .unwrap_or_default();

        enum ParentMatch<'a> {
            Row(usize, &'a Map<String, Value>),
            Synthetic(String),
            None(Vec<(usize, &'a Map<String, Value>)>),
        }

        let matched = if !named.is_empty() {
            let exact = same_round
                .iter()
                .copied()
                .rfind(|(_, p)| py_str(&p["toolCallId"]) == named)
                .or_else(|| {
                    parents
                        .iter()
                        .copied()
                        .rfind(|(_, p)| py_str(&p["toolCallId"]) == named)
                });
            match exact {
                Some((ri, p)) => ParentMatch::Row(ri, p),
                None => ParentMatch::Synthetic(named),
            }
        } else if same_round.len() == 1 {
            ParentMatch::Row(same_round[0].0, same_round[0].1)
        } else {
            let listed: Vec<(usize, &Map<String, Value>)> = same_round
                .iter()
                .copied()
                .filter(|(_, p)| receipt_names_call(p, &call_id))
                .collect();
            if listed.len() == 1 {
                ParentMatch::Row(listed[0].0, listed[0].1)
            } else {
                ParentMatch::None(same_round)
            }
        };

        let args = parse_tool_args(child.get("toolArgs"));
        let mut extra = Map::new();
        extra.insert("origin".into(), Value::String("gateway_child".into()));
        let (parent_cid_val, anchor_idx) = match &matched {
            ParentMatch::Row(ri, p) => {
                let pcid = py_str(&p["toolCallId"]);
                let mut anc = anchors.get(ri).copied().flatten();
                if anc.is_none() {
                    anc = occurrences.get(&pcid).and_then(|v| v.last().copied());
                }
                (Value::String(pcid), anc)
            }
            ParentMatch::Synthetic(pcid) => {
                let anc = occurrences.get(pcid).and_then(|v| v.last().copied());
                (Value::String(pcid.clone()), anc)
            }
            ParentMatch::None(cands) => {
                extra.insert(
                    "candidate_parent_call_ids".into(),
                    Value::Array(
                        cands
                            .iter()
                            .map(|(_, p)| Value::String(py_str(&p["toolCallId"])))
                            .collect(),
                    ),
                );
                let anc = cands.first().and_then(|(ri, p)| {
                    anchors.get(ri).copied().flatten().or_else(|| {
                        let pcid = py_str(&p["toolCallId"]);
                        occurrences.get(&pcid).and_then(|v| v.last().copied())
                    })
                });
                (Value::Null, anc)
            }
        };
        extra.insert("parent_call_id".into(), parent_cid_val);
        extra.insert(
            "call_source".into(),
            child.get("source").cloned().unwrap_or(Value::Null),
        );
        extra.insert(
            "status".into(),
            child.get("status").cloned().unwrap_or(Value::Null),
        );

        let mut step = Map::new();
        step.insert("step_id".into(), Value::from(0));
        step.insert("source".into(), Value::String("agent".into()));
        step.insert("message".into(), Value::String(String::new()));
        step.insert(
            "tool_calls".into(),
            json!([{"tool_call_id": call_id, "function_name": name, "arguments": args}]),
        );
        step.insert(
            "observation".into(),
            json!({"results": [{"source_call_id": call_id, "content": coerce_text(child.get("toolContent"))}]}),
        );
        step.insert("extra".into(), Value::Object(extra));

        if let Some(anc) = anchor_idx {
            after.entry(anc).or_default().push(step);
        } else {
            tail.push(step);
        }
    }

    let mut out: Vec<Map<String, Value>> = Vec::new();
    for (idx, step) in steps.into_iter().enumerate() {
        out.push(step);
        if let Some(inserted) = after.remove(&idx) {
            out.extend(inserted);
        }
    }
    out.extend(tail);
    for (num, step) in out.iter_mut().enumerate() {
        step.insert("step_id".into(), Value::from(num + 1));
    }
    out
}

fn to_atif(
    task: &Map<String, Value>,
    version: &str,
    reconstructed_tool_msgs: Option<&[Value]>,
) -> Value {
    let msgs = full_history_messages(task, atif_messages(task, reconstructed_tool_msgs));
    let steps = with_gateway_children(atif_steps(&msgs), task.get("toolRounds"));

    let mut agent = Map::new();
    agent.insert("name".into(), Value::String("tofu-agent".into()));
    agent.insert("version".into(), Value::String(version.to_owned()));
    if let Some(model) = task.get("model").filter(|v| py_truthy(v)) {
        agent.insert("model_name".into(), model.clone());
    }

    let empty_u = Map::new();
    let usage = task
        .get("usage")
        .and_then(Value::as_object)
        .unwrap_or(&empty_u);
    let mut final_metrics = Map::new();
    final_metrics.insert("total_steps".into(), Value::from(steps.len()));
    let prompt_tokens = usage
        .get("prompt_tokens")
        .or_else(|| usage.get("input_tokens"))
        .filter(|v| !v.is_null());
    let completion_tokens = usage
        .get("completion_tokens")
        .or_else(|| usage.get("output_tokens"))
        .filter(|v| !v.is_null());
    if let Some(pt) = prompt_tokens {
        final_metrics.insert("total_prompt_tokens".into(), pt.clone());
    }
    if let Some(ct) = completion_tokens {
        final_metrics.insert("total_completion_tokens".into(), ct.clone());
    }

    json!({
        "schema_version": "ATIF-v1.3",
        "session_id": task.get("id").filter(|v| py_truthy(v)).map(py_str).unwrap_or_default(),
        "agent": Value::Object(agent),
        "steps": Value::Array(steps.into_iter().map(Value::Object).collect()),
        "final_metrics": Value::Object(final_metrics),
    })
}

pub fn flatten_trajectory(
    task: &Value,
    fmt: &str,
    version: &str,
    reconstructed_tool_msgs: Option<&[Value]>,
) -> CoreResult<Value> {
    let empty = Map::new();
    let tm = task.as_object().unwrap_or(&empty);
    let body = match fmt {
        "sharegpt" => to_sharegpt(tm),
        "openai-finetune" => to_openai_finetune(tm),
        "anthropic" => to_anthropic(tm),
        "tofu-native" => to_tofu_native(tm),
        "atif" => to_atif(tm, version, reconstructed_tool_msgs),
        _ => {
            return Err(CoreError::value(format!(
                "unknown trajectory format: {fmt:?}; must be one of ('sharegpt', 'openai-finetune', 'anthropic', 'tofu-native', 'atif')"
            )));
        }
    };
    Ok(json!({"format": fmt, "trajectory": body}))
}

// ============================================================================
// 2. packages/tofu-core-utils/src
// ============================================================================

pub fn normalize_context_experiment_flags(
    request_config: &Value,
    strict: bool,
) -> CoreResult<Value> {
    let empty = Map::new();
    let cfg = request_config.as_object().unwrap_or(&empty);
    let sub = |key: &str| -> &Map<String, Value> {
        cfg.get(key).and_then(Value::as_object).unwrap_or(&empty)
    };
    let cache = sub("cache");
    let tools = sub("tools");
    let responses = sub("responses");
    let orchestration = sub("orchestration");
    let context = sub("context");
    let compaction = sub("compaction");

    let read = |sec: &Map<String, Value>, k: &str, flat: &str, default: Value| -> Value {
        sec.get(k)
            .or_else(|| cfg.get(flat))
            .cloned()
            .unwrap_or(default)
    };

    let checks: &[(&str, Value, &[&str], &str)] = &[
        (
            "cache.gpt56BreakpointMode",
            read(
                cache,
                "gpt56BreakpointMode",
                "cache.gpt56BreakpointMode",
                json!("explicit"),
            ),
            &["explicit", "implicit"],
            "explicit",
        ),
        (
            "tools.nativeExposure",
            read(
                tools,
                "nativeExposure",
                "tools.nativeExposure",
                json!("routed"),
            ),
            &["full", "routed"],
            "routed",
        ),
        (
            "tools.programmaticCalling",
            read(
                tools,
                "programmaticCalling",
                "tools.programmaticCalling",
                json!("on"),
            ),
            &["off", "on"],
            "on",
        ),
        (
            "tools.programmaticExposure",
            read(
                tools,
                "programmaticExposure",
                "tools.programmaticExposure",
                json!("additive"),
            ),
            &["additive", "code_api", "serial_gateway"],
            "additive",
        ),
        (
            "tools.toolSearch",
            read(tools, "toolSearch", "tools.toolSearch", json!("local")),
            &["local", "off"],
            "local",
        ),
        (
            "tools.executionScope",
            read(
                tools,
                "executionScope",
                "tools.executionScope",
                json!("available"),
            ),
            &["available", "selected_only"],
            "available",
        ),
        (
            "responses.transport",
            read(responses, "transport", "responses.transport", json!("sse")),
            &["sse", "websocket"],
            "sse",
        ),
        (
            "responses.reasoningMode",
            read(
                responses,
                "reasoningMode",
                "responses.reasoningMode",
                json!("standard"),
            ),
            &["pro", "standard"],
            "standard",
        ),
        (
            "responses.verbosity",
            read(
                responses,
                "verbosity",
                "responses.verbosity",
                json!("medium"),
            ),
            &["high", "low", "medium"],
            "medium",
        ),
        (
            "responses.imageDetail",
            read(
                responses,
                "imageDetail",
                "responses.imageDetail",
                json!("auto"),
            ),
            &["auto", "original"],
            "auto",
        ),
        (
            "responses.promptProfile",
            read(
                responses,
                "promptProfile",
                "responses.promptProfile",
                json!("auto"),
            ),
            &[
                "auto",
                "full",
                "lean",
                "lean_no_autonomy",
                "lean_no_output",
                "lean_no_safety",
                "lean_no_tools",
                "lean_no_url",
            ],
            "auto",
        ),
        (
            "orchestration.multiAgent",
            read(
                orchestration,
                "multiAgent",
                "orchestration.multiAgent",
                json!("full"),
            ),
            &["full", "read_only"],
            "full",
        ),
        (
            "tools.resultEnvelope",
            read(tools, "resultEnvelope", "tools.resultEnvelope", json!("v2")),
            &["legacy", "v2"],
            "v2",
        ),
        (
            "orchestration.policy",
            read(orchestration, "policy", "orchestration.policy", json!("v1")),
            &["v1", "v2"],
            "v1",
        ),
        (
            "compaction.strategy",
            read(
                compaction,
                "strategy",
                "compaction.strategy",
                json!("unified"),
            ),
            &["adaptive", "fixed", "unified"],
            "unified",
        ),
    ];

    let mut norm: HashMap<&str, String> = HashMap::new();
    for (field, raw, allowed, default) in checks {
        let s = if py_truthy(raw) {
            py_strip(&py_str(raw)).to_lowercase()
        } else {
            String::new()
        };
        let val = if allowed.contains(&s.as_str()) {
            s
        } else if strict {
            return Err(CoreError::value(format!(
                "{field} must be one of: {}",
                allowed.join(", ")
            )));
        } else {
            (*default).to_owned()
        };
        norm.insert(*field, val);
    }

    let raw_evidence = read(
        compaction,
        "evidenceLedger",
        "compaction.evidenceLedger",
        json!(false),
    );
    let evidence = match raw_evidence {
        Value::Bool(b) => b,
        _ if strict => {
            return Err(CoreError::value(
                "compaction.evidenceLedger must be a boolean",
            ))
        }
        _ => false,
    };

    let raw_prog_inputs = read(
        context,
        "programmaticInputs",
        "context.programmaticInputs",
        json!(false),
    );
    let programmatic_inputs = match raw_prog_inputs {
        Value::Bool(b) => b,
        _ if strict => {
            return Err(CoreError::value(
                "context.programmaticInputs must be a boolean",
            ))
        }
        _ => false,
    };

    let bounded_tokens = |raw: &Value, field: &str, maximum: i64| -> CoreResult<i64> {
        let parsed = if !py_truthy(raw) {
            Some(0)
        } else {
            match raw {
                Value::Bool(b) => Some(if *b { 1 } else { 0 }),
                Value::Number(n) => n.as_i64().or_else(|| {
                    n.as_f64()
                        .filter(|f| f.is_finite())
                        .map(|f| f.trunc() as i64)
                }),
                Value::String(s) => py_strip(s).parse::<i64>().ok(),
                _ => None,
            }
        };
        let Some(v) = parsed else {
            if strict {
                return Err(CoreError::value(format!("{field} must be an integer")));
            }
            return Ok(0);
        };
        if !(0..=maximum).contains(&v) {
            if strict {
                return Err(CoreError::value(format!(
                    "{field} must be between 0 and {maximum}"
                )));
            }
            return Ok(0);
        }
        Ok(v)
    };

    let raw_schema = read(
        tools,
        "schemaBudgetTokens",
        "tools.schemaBudgetTokens",
        json!(0),
    );
    let schema_budget = bounded_tokens(&raw_schema, "tools.schemaBudgetTokens", 128_000)?;
    let raw_global = read(
        context,
        "globalBudgetTokens",
        "context.globalBudgetTokens",
        json!(0),
    );
    let global_budget = bounded_tokens(&raw_global, "context.globalBudgetTokens", 1_000_000)?;

    Ok(json!({
        "cache": {
            "gpt56BreakpointMode": norm["cache.gpt56BreakpointMode"],
        },
        "tools": {
            "nativeExposure": norm["tools.nativeExposure"],
            "programmaticCalling": norm["tools.programmaticCalling"],
            "programmaticExposure": norm["tools.programmaticExposure"],
            "toolSearch": norm["tools.toolSearch"],
            "executionScope": norm["tools.executionScope"],
            "schemaBudgetTokens": schema_budget,
            "resultEnvelope": norm["tools.resultEnvelope"],
        },
        "responses": {
            "transport": norm["responses.transport"],
            "reasoningMode": norm["responses.reasoningMode"],
            "verbosity": norm["responses.verbosity"],
            "imageDetail": norm["responses.imageDetail"],
            "promptProfile": norm["responses.promptProfile"],
        },
        "orchestration": {
            "multiAgent": norm["orchestration.multiAgent"],
            "policy": norm["orchestration.policy"],
        },
        "context": {
            "globalBudgetTokens": global_budget,
            "programmaticInputs": programmatic_inputs,
        },
        "compaction": {
            "evidenceLedger": evidence,
            "strategy": "unified",
        },
    }))
}

pub fn context_experiment_arm(request_config: &Value) -> CoreResult<Value> {
    let flags = normalize_context_experiment_flags(request_config, false)?;
    Ok(json!({
        "gpt56BreakpointMode": flags["cache"]["gpt56BreakpointMode"],
        "nativeExposure": flags["tools"]["nativeExposure"],
        "evidenceLedger": flags["compaction"]["evidenceLedger"],
        "programmaticCalling": flags["tools"]["programmaticCalling"],
        "programmaticExposure": flags["tools"]["programmaticExposure"],
        "toolSearch": flags["tools"]["toolSearch"],
        "executionScope": flags["tools"]["executionScope"],
        "schemaBudgetTokens": flags["tools"]["schemaBudgetTokens"],
        "resultEnvelope": flags["tools"]["resultEnvelope"],
        "responsesTransport": flags["responses"]["transport"],
        "reasoningMode": flags["responses"]["reasoningMode"],
        "verbosity": flags["responses"]["verbosity"],
        "imageDetail": flags["responses"]["imageDetail"],
        "promptProfile": flags["responses"]["promptProfile"],
        "multiAgent": flags["orchestration"]["multiAgent"],
        "orchestrationPolicy": flags["orchestration"]["policy"],
        "contextGlobalBudgetTokens": flags["context"]["globalBudgetTokens"],
        "programmaticInputs": flags["context"]["programmaticInputs"],
        "compactionStrategy": flags["compaction"]["strategy"],
    }))
}

// ============================================================================
// 3. packages/tofu-core-utils/src
// ============================================================================

fn num_f64_or_zero(v: Option<&Value>) -> f64 {
    v.filter(|x| py_truthy(x))
        .and_then(Value::as_f64)
        .unwrap_or(0.0)
}

fn num_i64_or_zero(v: Option<&Value>) -> i64 {
    v.filter(|x| py_truthy(x))
        .and_then(|x| x.as_i64().or_else(|| x.as_f64().map(|f| f as i64)))
        .unwrap_or(0)
}

pub fn aggregate_quota_by_model(slots: &Value) -> Value {
    let empty = Vec::new();
    let list = slots.as_array().unwrap_or(&empty);
    let mut models: Map<String, Value> = Map::new();
    let mut total_5h: i64 = 0;
    let mut total_all: i64 = 0;

    for s in list {
        let Some(sm) = s.as_object() else {
            continue;
        };
        let Some(m) = sm.get("model").and_then(Value::as_str) else {
            continue;
        };
        let r5h = num_i64_or_zero(sm.get("requests_5h"));
        let r_all = num_i64_or_zero(sm.get("total_requests"));
        total_5h += r5h;
        total_all += r_all;

        let entry = models
            .entry(m.to_owned())
            .or_insert_with(|| {
                json!({
                    "requests_5h": 0,
                    "total_requests": 0,
                    "slots": 0,
                    "rpm_current": 0,
                    "rpm_limit": 0,
                    "avg_latency_ms": 0.0,
                    "inflight": 0,
                    "provider_id": sm.get("provider_id").and_then(Value::as_str).unwrap_or(""),
                })
            })
            .as_object_mut()
            .unwrap();
        let prev_slots = entry["slots"].as_i64().unwrap_or(0);
        let new_slots = prev_slots + 1;
        let prev_avg = entry["avg_latency_ms"].as_f64().unwrap_or(0.0);
        let ema = sm
            .get("latency_ema_ms")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        entry.insert(
            "requests_5h".into(),
            Value::from(entry["requests_5h"].as_i64().unwrap_or(0) + r5h),
        );
        entry.insert(
            "total_requests".into(),
            Value::from(entry["total_requests"].as_i64().unwrap_or(0) + r_all),
        );
        entry.insert("slots".into(), Value::from(new_slots));
        entry.insert(
            "rpm_current".into(),
            Value::from(
                entry["rpm_current"].as_i64().unwrap_or(0) + num_i64_or_zero(sm.get("rpm_current")),
            ),
        );
        entry.insert(
            "rpm_limit".into(),
            Value::from(
                entry["rpm_limit"].as_i64().unwrap_or(0) + num_i64_or_zero(sm.get("rpm_limit")),
            ),
        );
        entry.insert(
            "inflight".into(),
            Value::from(
                entry["inflight"].as_i64().unwrap_or(0) + num_i64_or_zero(sm.get("inflight")),
            ),
        );
        entry.insert(
            "avg_latency_ms".into(),
            json!(py_round(
                (prev_avg * (prev_slots as f64) + ema) / (new_slots as f64),
                1
            )),
        );
    }

    json!({
        "models": Value::Object(models),
        "total_requests_5h": total_5h,
        "total_requests_all": total_all,
    })
}

pub fn aggregate_endpoint_metrics(slots: &Value, now: f64) -> Value {
    struct Bucket {
        slots: i64,
        models: BTreeSet<String>,
        providers: BTreeSet<String>,
        rpm_current: i64,
        rpm_limit: i64,
        inflight: i64,
        total_requests: i64,
        total_errors: i64,
        ttft_num: f64,
        ttft_den: i64,
        lat_num: f64,
        lat_den: i64,
        tp_num: f64,
        tp_den: i64,
        last_success_ts: f64,
        last_error_ts: f64,
        last_error_msg: String,
        available: bool,
        consecutive_errors: i64,
    }
    let empty = Vec::new();
    let list = slots.as_array().unwrap_or(&empty);
    let mut order: Vec<String> = Vec::new();
    let mut buckets: HashMap<String, Bucket> = HashMap::new();

    for s in list {
        let Some(sm) = s.as_object() else {
            continue;
        };
        let raw_url = sm.get("base_url").and_then(Value::as_str).unwrap_or("");
        let url = raw_url.trim_end_matches('/').to_owned();
        if url.is_empty() {
            continue;
        }
        if !buckets.contains_key(&url) {
            order.push(url.clone());
            buckets.insert(
                url.clone(),
                Bucket {
                    slots: 0,
                    models: BTreeSet::new(),
                    providers: BTreeSet::new(),
                    rpm_current: 0,
                    rpm_limit: 0,
                    inflight: 0,
                    total_requests: 0,
                    total_errors: 0,
                    ttft_num: 0.0,
                    ttft_den: 0,
                    lat_num: 0.0,
                    lat_den: 0,
                    tp_num: 0.0,
                    tp_den: 0,
                    last_success_ts: 0.0,
                    last_error_ts: 0.0,
                    last_error_msg: String::new(),
                    available: false,
                    consecutive_errors: 0,
                },
            );
        }
        let b = buckets.get_mut(&url).unwrap();
        b.slots += 1;
        if let Some(m) = sm
            .get("model")
            .filter(|v| py_truthy(v))
            .and_then(Value::as_str)
        {
            b.models.insert(m.to_owned());
        }
        if let Some(p) = sm
            .get("provider_id")
            .filter(|v| py_truthy(v))
            .and_then(Value::as_str)
        {
            b.providers.insert(p.to_owned());
        }
        b.rpm_current += num_i64_or_zero(sm.get("rpm_current"));
        b.rpm_limit += num_i64_or_zero(sm.get("rpm_limit"));
        b.inflight += num_i64_or_zero(sm.get("inflight"));
        let n = num_i64_or_zero(sm.get("total_requests"));
        b.total_requests += n;
        b.total_errors += num_i64_or_zero(sm.get("total_errors"));
        let w = n.max(1);
        let ttft = num_f64_or_zero(sm.get("ttft_ema_ms"));
        let lat = num_f64_or_zero(sm.get("latency_ema_ms"));
        let tps = num_f64_or_zero(sm.get("throughput_ema_tps"));
        if ttft > 0.0 && n > 0 {
            b.ttft_num += ttft * (w as f64);
            b.ttft_den += w;
        }
        if lat > 0.0 && n > 0 {
            b.lat_num += lat * (w as f64);
            b.lat_den += w;
        }
        if tps > 0.0 && n > 0 {
            b.tp_num += tps * (w as f64);
            b.tp_den += w;
        }
        let ts_s = num_f64_or_zero(sm.get("last_success_time"));
        if ts_s > b.last_success_ts {
            b.last_success_ts = ts_s;
        }
        let ts_e = num_f64_or_zero(sm.get("last_error_time"));
        if ts_e > b.last_error_ts {
            b.last_error_ts = ts_e;
            b.last_error_msg = sm
                .get("last_error_msg")
                .filter(|v| py_truthy(v))
                .map(py_str)
                .unwrap_or_default();
        }
        if sm.get("available").is_some_and(py_truthy) {
            b.available = true;
        }
        let ce = num_i64_or_zero(sm.get("consecutive_errors"));
        if ce > b.consecutive_errors {
            b.consecutive_errors = ce;
        }
    }

    let mut out = Map::new();
    for url in order {
        let b = buckets.remove(&url).unwrap();
        let sr = if b.total_requests >= 3 {
            Some(py_round(
                (1.0 - (b.total_errors as f64) / (b.total_requests as f64)).max(0.0),
                3,
            ))
        } else {
            None
        };
        out.insert(
            url,
            json!({
                "slots": b.slots,
                "models": b.models.into_iter().collect::<Vec<_>>(),
                "providers": b.providers.into_iter().collect::<Vec<_>>(),
                "rpm_current": b.rpm_current,
                "rpm_limit": b.rpm_limit,
                "inflight": b.inflight,
                "total_requests": b.total_requests,
                "total_errors": b.total_errors,
                "success_rate": sr,
                "ttft_ms": if b.ttft_den != 0 { Some(py_round(b.ttft_num / (b.ttft_den as f64), 1)) } else { None },
                "latency_ms": if b.lat_den != 0 { Some(py_round(b.lat_num / (b.lat_den as f64), 1)) } else { None },
                "throughput_tps": if b.tp_den != 0 { Some(py_round(b.tp_num / (b.tp_den as f64), 1)) } else { None },
                "last_success_ts": b.last_success_ts,
                "last_error_ts": b.last_error_ts,
                "last_error_msg": b.last_error_msg,
                "available": b.available,
                "consecutive_errors": b.consecutive_errors,
            }),
        );
    }
    json!({"endpoints": Value::Object(out), "ts": now})
}

pub fn aggregate_model_health(slots: &Value, now: f64) -> Value {
    let empty = Vec::new();
    let list = slots.as_array().unwrap_or(&empty);
    let mut providers: Map<String, Value> = Map::new();

    for s in list {
        let Some(sm) = s.as_object() else {
            continue;
        };
        let pid = sm
            .get("provider_id")
            .filter(|v| py_truthy(v))
            .and_then(Value::as_str)
            .unwrap_or("default");
        let mid = sm
            .get("model")
            .filter(|v| py_truthy(v))
            .and_then(Value::as_str)
            .unwrap_or("");
        if mid.is_empty() {
            continue;
        }
        let pm = providers
            .entry(pid.to_owned())
            .or_insert_with(|| Value::Object(Map::new()))
            .as_object_mut()
            .unwrap();
        let e = pm
            .entry(mid.to_owned())
            .or_insert_with(|| {
                json!({
                    "slots": 0,
                    "available_slots": 0,
                    "total_requests": 0,
                    "total_errors": 0,
                    "contention_errors": 0,
                    "gateway_errors": 0,
                    "consecutive_errors": 0,
                    "inflight": 0,
                    "cooldown_remaining_s": 0.0,
                    "cooldown_reason": "",
                    "last_error_ts": 0.0,
                    "last_error_msg": "",
                })
            })
            .as_object_mut()
            .unwrap();
        e.insert(
            "slots".into(),
            Value::from(e["slots"].as_i64().unwrap_or(0) + 1),
        );
        let cd_until = num_f64_or_zero(sm.get("cooldown_until"));
        let remaining = (cd_until - now).max(0.0);
        let avail = sm.get("available").map(py_truthy).unwrap_or(true);
        if remaining <= 0.0 && avail {
            e.insert(
                "available_slots".into(),
                Value::from(e["available_slots"].as_i64().unwrap_or(0) + 1),
            );
        }
        if remaining > e["cooldown_remaining_s"].as_f64().unwrap_or(0.0) {
            e.insert("cooldown_remaining_s".into(), json!(py_round(remaining, 1)));
            e.insert(
                "cooldown_reason".into(),
                Value::String(
                    sm.get("cooldown_reason")
                        .filter(|v| py_truthy(v))
                        .map(py_str)
                        .unwrap_or_default(),
                ),
            );
        }
        for key in [
            "total_requests",
            "total_errors",
            "contention_errors",
            "gateway_errors",
            "inflight",
        ] {
            e.insert(
                key.into(),
                Value::from(e[key].as_i64().unwrap_or(0) + num_i64_or_zero(sm.get(key))),
            );
        }
        let ce = num_i64_or_zero(sm.get("consecutive_errors"));
        if ce > e["consecutive_errors"].as_i64().unwrap_or(0) {
            e.insert("consecutive_errors".into(), Value::from(ce));
        }
        let ts_e = num_f64_or_zero(sm.get("last_error_time"));
        if ts_e > e["last_error_ts"].as_f64().unwrap_or(0.0) {
            e.insert("last_error_ts".into(), json!(ts_e));
            e.insert(
                "last_error_msg".into(),
                Value::String(
                    sm.get("last_error_msg")
                        .filter(|v| py_truthy(v))
                        .map(py_str)
                        .unwrap_or_default(),
                ),
            );
        }
    }

    for pm_val in providers.values_mut() {
        if let Some(pm) = pm_val.as_object_mut() {
            for e_val in pm.values_mut() {
                if let Some(e) = e_val.as_object_mut() {
                    let tr = e["total_requests"].as_i64().unwrap_or(0);
                    let te = e["total_errors"].as_i64().unwrap_or(0);
                    let sr = if tr >= 3 {
                        json!(py_round((1.0 - (te as f64) / (tr as f64)).max(0.0), 3))
                    } else {
                        Value::Null
                    };
                    e.insert("success_rate".into(), sr);
                }
            }
        }
    }
    json!({"providers": Value::Object(providers), "ts": now})
}

pub fn group_key_stats_by_provider(snapshot: &Value) -> Value {
    let empty = Map::new();
    let sm = snapshot.as_object().unwrap_or(&empty);
    let mut providers: Map<String, Value> = Map::new();
    if let Some(keys) = sm.get("keys").and_then(Value::as_object) {
        for (pk, row) in keys {
            let (prov_id, key_name) = match pk.split_once("::") {
                Some((p, k)) => (p, k),
                None => ("default", pk.as_str()),
            };
            let pm = providers
                .entry(prov_id.to_owned())
                .or_insert_with(|| Value::Object(Map::new()))
                .as_object_mut()
                .unwrap();
            pm.insert(key_name.to_owned(), row.clone());
        }
    }
    json!({
        "day": sm.get("day").cloned().unwrap_or_else(|| Value::String(String::new())),
        "min_attempts": sm.get("min_attempts").cloned().unwrap_or_else(|| Value::from(5)),
        "min_success_rate": sm.get("min_success_rate").cloned().unwrap_or_else(|| json!(0.5)),
        "providers": Value::Object(providers),
    })
}

// ============================================================================
// 4. packages/tofu-front-rs/host/src/routes/providers.rs
// ============================================================================

const MAX_QUOTA_CACHE_KEY_CHARS: usize = 256;

pub fn normalize_quota_cache_key(value: &Value) -> String {
    let raw = if py_truthy(value) {
        py_str(value)
    } else {
        "codex".to_owned()
    };
    let trimmed = py_strip(&raw);
    let key = if trimmed.is_empty() { "codex" } else { trimmed };
    if key.chars().count() <= MAX_QUOTA_CACHE_KEY_CHARS {
        return key.to_owned();
    }
    format!("sha256:{}", hex::encode(Sha256::digest(key.as_bytes())))
}

fn parse_float_str(s: &str) -> Option<f64> {
    if s.is_empty() {
        return None;
    }
    let parsed: f64 = s.trim().parse().ok()?;
    if parsed.is_finite() {
        Some(parsed)
    } else {
        None
    }
}

fn parse_num_val(v: Option<&Value>) -> Option<f64> {
    let val = v?;
    match val {
        Value::Null | Value::Bool(_) => None,
        Value::Number(n) => n.as_f64().filter(|f| f.is_finite()),
        Value::String(s) => parse_float_str(s),
        _ => None,
    }
}

fn parse_json_number(v: Option<&Value>) -> Option<f64> {
    match v? {
        Value::Number(n) => n.as_f64().filter(|f| f.is_finite()),
        _ => None,
    }
}

fn usage_window(window: Option<&Value>, now: i64) -> Option<Map<String, Value>> {
    let wm = window?.as_object()?;
    let used_raw = parse_json_number(wm.get("used_percent"))?;
    let used = py_round(used_raw.clamp(0.0, 100.0), 3);
    let mut out = Map::new();
    out.insert("used_percent".into(), json!(used));
    out.insert("remaining_percent".into(), json!(py_round(100.0 - used, 3)));
    if let Some(secs) = parse_json_number(wm.get("limit_window_seconds")) {
        if (60.0..=(10.0 * 366.0 * 24.0 * 3600.0)).contains(&secs) {
            out.insert("window_minutes".into(), Value::from((secs as i64) / 60));
        }
    }
    if let Some(ra) = parse_json_number(wm.get("reset_at")) {
        if ra > 0.0 && ra <= 253_402_300_799.0 {
            out.insert("resets_at".into(), Value::from(ra as i64));
            return Some(out);
        }
    }
    if let Some(after) = parse_json_number(wm.get("reset_after_seconds")) {
        if after > 0.0 && after <= 10.0 * 366.0 * 24.0 * 3600.0 {
            out.insert("resets_at".into(), Value::from(now + (after as i64)));
        }
    }
    Some(out)
}

pub fn parse_codex_usage_payload(payload: &Value, now: i64) -> Option<Map<String, Value>> {
    let pm = payload.as_object()?;
    let rl = pm.get("rate_limit")?.as_object()?;
    let primary = usage_window(rl.get("primary_window"), now);
    let secondary = usage_window(rl.get("secondary_window"), now);
    if primary.is_none() && secondary.is_none() {
        return None;
    }
    let mut snap = Map::new();
    snap.insert("provider".into(), Value::String("codex".into()));
    snap.insert("source".into(), Value::String("usage_api".into()));
    snap.insert("captured_at".into(), Value::from(now));
    snap.insert(
        "primary".into(),
        primary.map(Value::Object).unwrap_or(Value::Null),
    );
    snap.insert(
        "secondary".into(),
        secondary.map(Value::Object).unwrap_or(Value::Null),
    );
    let plan_type = pm
        .get("plan_type")
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_default();
    let plan_trimmed = py_strip(&plan_type);
    if !plan_trimmed.is_empty() {
        snap.insert(
            "plan_type".into(),
            Value::String(plan_trimmed.chars().take(64).collect()),
        );
    }
    Some(snap)
}

pub fn codex_rate_limit_event_headers(event: &Value) -> Map<String, Value> {
    let mut headers = Map::new();
    let Some(em) = event.as_object() else {
        return headers;
    };
    if let Some(limits) = em.get("rate_limits").and_then(Value::as_object) {
        for name in ["primary", "secondary"] {
            let Some(win) = limits.get(name).and_then(Value::as_object) else {
                continue;
            };
            for (field, suffix) in [
                ("used_percent", "used-percent"),
                ("window_minutes", "window-minutes"),
                ("reset_at", "reset-at"),
            ] {
                if let Some(val) = win.get(field) {
                    if matches!(val, Value::Number(_) | Value::String(_)) {
                        headers.insert(
                            format!("x-codex-{name}-{suffix}"),
                            Value::String(py_str(val)),
                        );
                    }
                }
            }
        }
    }
    if let Some(pt) = em.get("plan_type").and_then(Value::as_str) {
        if !pt.is_empty() {
            headers.insert("x-codex-plan-type".into(), Value::String(pt.to_owned()));
        }
    }
    headers
}

fn header_window(lower: &HashMap<String, String>, name: &str) -> Option<Map<String, Value>> {
    let prefix = format!("x-codex-{name}-");
    let used_raw = lower
        .get(&format!("{prefix}used-percent"))
        .and_then(|s| parse_float_str(s))?;
    let used = py_round(used_raw.clamp(0.0, 100.0), 3);
    let mut out = Map::new();
    out.insert("used_percent".into(), json!(used));
    out.insert("remaining_percent".into(), json!(py_round(100.0 - used, 3)));
    if let Some(mins) = lower
        .get(&format!("{prefix}window-minutes"))
        .and_then(|s| parse_float_str(s))
        .map(|f| f as i64)
    {
        if mins > 0 && mins <= 10 * 366 * 24 * 60 {
            out.insert("window_minutes".into(), Value::from(mins));
        }
    }
    let resets = lower
        .get(&format!("{prefix}resets-at"))
        .and_then(|s| parse_float_str(s))
        .map(|f| f as i64)
        .filter(|&v| v != 0)
        .or_else(|| {
            lower
                .get(&format!("{prefix}reset-at"))
                .and_then(|s| parse_float_str(s))
                .map(|f| f as i64)
        });
    if let Some(ra) = resets {
        if ra > 0 && ra <= 253_402_300_799 {
            out.insert("resets_at".into(), Value::from(ra));
        }
    }
    Some(out)
}

pub fn parse_codex_quota_headers(
    headers: &Value,
    now: i64,
    source: &str,
) -> Option<Map<String, Value>> {
    let hm = headers.as_object()?;
    let lower: HashMap<String, String> = hm
        .iter()
        .map(|(k, v)| (k.to_lowercase(), py_str(v)))
        .collect();
    let primary = header_window(&lower, "primary");
    let secondary = header_window(&lower, "secondary");
    if primary.is_none() && secondary.is_none() {
        return None;
    }
    let mut snap = Map::new();
    snap.insert("provider".into(), Value::String("codex".into()));
    snap.insert("source".into(), Value::String(source.to_owned()));
    snap.insert("captured_at".into(), Value::from(now));
    snap.insert(
        "primary".into(),
        primary.map(Value::Object).unwrap_or(Value::Null),
    );
    snap.insert(
        "secondary".into(),
        secondary.map(Value::Object).unwrap_or(Value::Null),
    );
    if let Some(raw_pt) = lower.get("x-codex-plan-type") {
        let pt = py_strip(raw_pt);
        if !pt.is_empty() {
            snap.insert(
                "plan_type".into(),
                Value::String(pt.chars().take(64).collect()),
            );
        }
    }
    Some(snap)
}

pub fn add_observed_deltas(snapshot: &Value, previous: &Value) -> Value {
    let Some(mut snap) = snapshot.as_object().cloned() else {
        return snapshot.clone();
    };
    let Some(prev) = previous.as_object() else {
        return Value::Object(snap);
    };
    for name in ["primary", "secondary"] {
        let Some(before) = prev.get(name).and_then(Value::as_object) else {
            continue;
        };
        let Some(Value::Object(cur)) = snap.get_mut(name) else {
            continue;
        };
        let prev_min = before.get("window_minutes").filter(|v| !v.is_null());
        let cur_min = cur.get("window_minutes").filter(|v| !v.is_null());
        let same_win = match (prev_min, cur_min) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        };
        if !same_win {
            continue;
        }
        let old_used = parse_num_val(before.get("used_percent"));
        let new_used = parse_num_val(cur.get("used_percent"));
        if let (Some(o), Some(n)) = (old_used, new_used) {
            if n >= o {
                cur.insert("observed_delta_percent".into(), json!(py_round(n - o, 3)));
                cur.insert("has_previous_snapshot".into(), Value::Bool(true));
            }
        }
    }
    Value::Object(snap)
}

pub fn account_quota_cache_key(provider: &str, account_id: &str) -> String {
    let acc = py_strip(account_id);
    let prov = py_strip(provider);
    if acc.is_empty() || prov.is_empty() {
        return if prov.is_empty() {
            "subscription".to_owned()
        } else {
            prov.to_owned()
        };
    }
    if prov == "codex" {
        format!("oauth_codex:{acc}")
    } else {
        format!("subscription:{prov}:{acc}")
    }
}

// ============================================================================
// 5. packages/tofu-core-utils/src/cost_engine.rs
// ============================================================================

const USAGE_RETENTION_DAYS: i64 = 90;
const USAGE_OVERFLOW_KEY: &str = "_overflow";
const USAGE_OVERFLOW_MODEL: &str = "_other";
const USAGE_MAX_COUNTER: i64 = i64::MAX;

pub fn usage_bounded_label(value: &Value, max_chars: usize, empty: &str) -> String {
    let raw = if py_truthy(value) {
        py_str(value)
    } else {
        String::new()
    };
    let trimmed = py_strip(&raw);
    let text = if trimmed.is_empty() { empty } else { trimmed };
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let digest: String = hex::encode(Sha256::digest(text.as_bytes()))
        .chars()
        .take(16)
        .collect();
    let prefix_chars = max_chars.saturating_sub(digest.len() + 1).max(1);
    let prefix: String = text.chars().take(prefix_chars).collect();
    format!("{prefix}#{digest}")
}

fn usage_counter(value: Option<&Value>) -> i64 {
    let Some(v) = value else {
        return 0;
    };
    if !py_truthy(v) {
        return 0;
    }
    let parsed = match v {
        Value::Bool(b) => Some(if *b { 1 } else { 0 }),
        Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_u64().map(|u| u.min(USAGE_MAX_COUNTER as u64) as i64))
            .or_else(|| {
                n.as_f64()
                    .filter(|f| f.is_finite())
                    .map(|f| f.clamp(0.0, USAGE_MAX_COUNTER as f64).trunc() as i64)
            }),
        Value::String(s) => py_strip(s)
            .parse::<i128>()
            .ok()
            .map(|i| i.clamp(0, USAGE_MAX_COUNTER as i128) as i64),
        _ => None,
    };
    parsed.unwrap_or(0).clamp(0, USAGE_MAX_COUNTER)
}

pub fn usage_retained_day(day: &str, today_iso: &str) -> String {
    let Ok(parsed) = NaiveDate::parse_from_str(day, "%Y-%m-%d") else {
        return String::new();
    };
    let Ok(today) = NaiveDate::parse_from_str(today_iso, "%Y-%m-%d") else {
        return String::new();
    };
    let first = today - Duration::days(USAGE_RETENTION_DAYS - 1);
    if parsed >= first && parsed <= today && parsed.format("%Y-%m-%d").to_string() == day {
        day.to_owned()
    } else {
        String::new()
    }
}

fn admit_key(bucket: &Map<String, Value>, key: &str, max_cap: usize, overflow: &str) -> String {
    if bucket.contains_key(key) || key == overflow {
        return key.to_owned();
    }
    let reg_cap = max_cap.saturating_sub(1);
    let reg_cnt = bucket.keys().filter(|k| k.as_str() != overflow).count();
    if reg_cnt < reg_cap {
        key.to_owned()
    } else {
        overflow.to_owned()
    }
}

fn merge_usage_row(
    target: &mut Map<String, Value>,
    source: &Value,
    max_models: usize,
    max_model_chars: usize,
) {
    let Some(sm) = source.as_object() else {
        return;
    };
    let req =
        usage_counter(target.get("requests")).saturating_add(usage_counter(sm.get("requests")));
    let tok = usage_counter(target.get("tokens")).saturating_add(usage_counter(sm.get("tokens")));
    target.insert("requests".into(), Value::from(req));
    target.insert("tokens".into(), Value::from(tok));
    let by_model = target
        .entry("by_model".to_owned())
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .unwrap();
    let Some(raw_models) = sm.get("by_model").and_then(Value::as_object) else {
        return;
    };
    for (raw_model, raw_tokens) in raw_models {
        let tokens = usage_counter(Some(raw_tokens));
        if tokens <= 0 {
            continue;
        }
        let bounded = usage_bounded_label(
            &Value::String(raw_model.clone()),
            max_model_chars,
            USAGE_OVERFLOW_MODEL,
        );
        let admitted = admit_key(by_model, &bounded, max_models, USAGE_OVERFLOW_MODEL);
        let next = usage_counter(by_model.get(&admitted)).saturating_add(tokens);
        by_model.insert(admitted, Value::from(next));
    }
}

pub fn usage_sanitize_days(
    raw_days: &Value,
    today_iso: &str,
    max_keys: usize,
    max_models: usize,
    max_key_chars: usize,
    max_model_chars: usize,
) -> Map<String, Value> {
    let mut sanitized = Map::new();
    let Some(dm) = raw_days.as_object() else {
        return sanitized;
    };
    for (raw_day, raw_bucket) in dm {
        let day = usage_retained_day(raw_day, today_iso);
        if day.is_empty() {
            continue;
        }
        let Some(bm) = raw_bucket.as_object() else {
            continue;
        };
        let mut bucket = Map::new();
        for (raw_key, raw_row) in bm {
            let key_id =
                usage_bounded_label(&Value::String(raw_key.clone()), max_key_chars, "_anon");
            let admitted = admit_key(&bucket, &key_id, max_keys, USAGE_OVERFLOW_KEY);
            let row = bucket
                .entry(admitted)
                .or_insert_with(|| json!({"requests": 0, "tokens": 0, "by_model": {}}))
                .as_object_mut()
                .unwrap();
            merge_usage_row(row, raw_row, max_models, max_model_chars);
        }
        if !bucket.is_empty() {
            sanitized.insert(day, Value::Object(bucket));
        }
    }
    sanitized
}

#[allow(clippy::too_many_arguments)]
pub fn usage_record_day_bucket(
    bucket: &Value,
    key_id: &Value,
    n_tokens: i64,
    model: &str,
    request_count: i64,
    max_keys: usize,
    max_models: usize,
    max_key_chars: usize,
    max_model_chars: usize,
) -> Map<String, Value> {
    let mut bm = bucket.as_object().cloned().unwrap_or_default();
    let bounded_kid = usage_bounded_label(key_id, max_key_chars, "_anon");
    let admitted_kid = admit_key(&bm, &bounded_kid, max_keys, USAGE_OVERFLOW_KEY);
    let row = bm
        .entry(admitted_kid)
        .or_insert_with(|| json!({"requests": 0, "tokens": 0, "by_model": {}}))
        .as_object_mut()
        .unwrap();
    let req_add = request_count.max(0);
    let next_req = usage_counter(row.get("requests")).saturating_add(req_add);
    row.insert("requests".into(), Value::from(next_req));
    if n_tokens > 0 {
        let tok_add = n_tokens.max(0);
        let next_tok = usage_counter(row.get("tokens")).saturating_add(tok_add);
        row.insert("tokens".into(), Value::from(next_tok));
        if !model.is_empty() {
            let bounded_m = usage_bounded_label(
                &Value::String(model.to_owned()),
                max_model_chars,
                USAGE_OVERFLOW_MODEL,
            );
            let by_model = row
                .entry("by_model".to_owned())
                .or_insert_with(|| Value::Object(Map::new()))
                .as_object_mut()
                .unwrap();
            let admitted_m = admit_key(by_model, &bounded_m, max_models, USAGE_OVERFLOW_MODEL);
            let next_m = usage_counter(by_model.get(&admitted_m)).saturating_add(tok_add);
            by_model.insert(admitted_m, Value::from(next_m));
        }
    }
    bm
}

pub fn usage_query_for_key(
    state: &Value,
    key_id: &Value,
    days: i64,
    today_iso: &str,
    max_key_chars: usize,
) -> Value {
    let bounded_kid = usage_bounded_label(key_id, max_key_chars, "_anon");
    let end = NaiveDate::parse_from_str(today_iso, "%Y-%m-%d")
        .unwrap_or_else(|_| NaiveDate::from_ymd_opt(2026, 1, 1).unwrap());
    let span = days.max(1) - 1;
    let start = end - Duration::days(span);
    let empty_state = Map::new();
    let st = state.as_object().unwrap_or(&empty_state);

    let mut out_days = Vec::new();
    let mut total_req: i64 = 0;
    let mut total_tok: i64 = 0;
    let mut d = start;
    while d <= end {
        let ds = d.format("%Y-%m-%d").to_string();
        let row = st
            .get(&ds)
            .and_then(Value::as_object)
            .and_then(|b| b.get(&bounded_kid))
            .and_then(Value::as_object);
        let req = row
            .and_then(|r| r.get("requests"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let tok = row
            .and_then(|r| r.get("tokens"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let bm = row
            .and_then(|r| r.get("by_model"))
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        out_days.push(json!({
            "date": ds,
            "requests": req,
            "tokens": tok,
            "by_model": Value::Object(bm),
        }));
        total_req += req;
        total_tok += tok;
        d += Duration::days(1);
    }
    json!({
        "key_id": bounded_kid,
        "days": out_days,
        "total": {"requests": total_req, "tokens": total_tok},
    })
}

pub fn usage_query_summary(state: &Value, days: i64, today_iso: &str) -> Value {
    let end = NaiveDate::parse_from_str(today_iso, "%Y-%m-%d")
        .unwrap_or_else(|_| NaiveDate::from_ymd_opt(2026, 1, 1).unwrap());
    let span = days.max(1) - 1;
    let start = end - Duration::days(span);
    let empty_state = Map::new();
    let st = state.as_object().unwrap_or(&empty_state);

    let mut per_key: BTreeMap<String, (i64, i64)> = BTreeMap::new();
    let mut daily = Vec::new();
    let mut d = start;
    while d <= end {
        let ds = d.format("%Y-%m-%d").to_string();
        let mut day_req: i64 = 0;
        let mut day_tok: i64 = 0;
        if let Some(bucket) = st.get(&ds).and_then(Value::as_object) {
            for (kid, row_val) in bucket {
                let Some(row) = row_val.as_object() else {
                    continue;
                };
                let rr = row.get("requests").and_then(Value::as_i64).unwrap_or(0);
                let rt = row.get("tokens").and_then(Value::as_i64).unwrap_or(0);
                day_req += rr;
                day_tok += rt;
                let e = per_key.entry(kid.clone()).or_insert((0, 0));
                e.0 += rr;
                e.1 += rt;
            }
        }
        daily.push(json!({"date": ds, "requests": day_req, "tokens": day_tok}));
        d += Duration::days(1);
    }
    let mut pk_map = Map::new();
    for (k, (r, t)) in per_key {
        pk_map.insert(k, json!({"requests": r, "tokens": t}));
    }
    json!({
        "window_days": days,
        "daily": daily,
        "per_key": Value::Object(pk_map),
    })
}

// ============================================================================
// 6. packages/tofu-core-utils/src
// ============================================================================

pub const PROMPT_PROFILE_EVIDENCE_VERSION: &str = "tofu.prompt-profile/v1";

pub fn validated_schema_fingerprint(value: &Value) -> String {
    let Some(s) = value.as_str() else {
        return String::new();
    };
    if s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        s.to_owned()
    } else {
        String::new()
    }
}

pub fn validated_tool_schema_token_count(tools_nonempty: bool, value: &Value) -> Option<i64> {
    let n = strict_int(value).filter(|&x| x >= 0)?;
    if tools_nonempty && n == 0 {
        return None;
    }
    Some(n)
}

pub fn estimate_tokens_cjk(text: &str) -> i64 {
    if text.is_empty() {
        return 0;
    }
    let mut cjk: usize = 0;
    let mut total: usize = 0;
    for ch in text.chars() {
        total += 1;
        if ('\u{2e80}'..='\u{9fff}').contains(&ch) {
            cjk += 1;
        }
    }
    let est = cjk + (total - cjk).div_ceil(4);
    est.max(1) as i64
}

pub fn build_prompt_profile_evidence(
    requested_profile: &str,
    resolved_profile: &str,
    content: &str,
    model: &str,
    status: &str,
    reason: &str,
    token_count: i64,
) -> Value {
    let prompt = if status == "applied" { content } else { "" };
    let sha = if prompt.is_empty() {
        String::new()
    } else {
        hex::encode(Sha256::digest(prompt.as_bytes()))
    };
    json!({
        "contractVersion": PROMPT_PROFILE_EVIDENCE_VERSION,
        "requestedProfile": requested_profile,
        "resolvedProfile": resolved_profile,
        "effectiveProfile": if status == "applied" { resolved_profile } else { "" },
        "status": status,
        "reason": reason,
        "model": model,
        "charCount": prompt.chars().count(),
        "tokenCount": if prompt.is_empty() { 0 } else { token_count },
        "sha256": sha,
    })
}

pub fn prompt_profile_evidence_matches(
    evidence: &Value,
    expected_profile: &str,
    model: &str,
) -> bool {
    let Some(em) = evidence.as_object() else {
        return false;
    };
    if expected_profile.is_empty() {
        return false;
    }
    let pos_int = |v: Option<&Value>| -> bool {
        let Some(val) = v else {
            return false;
        };
        if val.is_boolean() {
            return false;
        }
        match val {
            Value::Null => false,
            Value::Number(n) => n
                .as_i64()
                .map(|i| i > 0)
                .or_else(|| {
                    n.as_f64()
                        .filter(|f| f.is_finite())
                        .map(|f| (f.trunc() as i64) > 0)
                })
                .unwrap_or(false),
            Value::String(s) => py_strip(s).parse::<i64>().is_ok_and(|i| i > 0),
            _ => false,
        }
    };
    let digest = em
        .get("sha256")
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_default();
    em.get("contractVersion").and_then(Value::as_str) == Some(PROMPT_PROFILE_EVIDENCE_VERSION)
        && em.get("status").and_then(Value::as_str) == Some("applied")
        && em.get("requestedProfile").and_then(Value::as_str) == Some(expected_profile)
        && em.get("resolvedProfile").and_then(Value::as_str) == Some(expected_profile)
        && em.get("effectiveProfile").and_then(Value::as_str) == Some(expected_profile)
        && (model.is_empty() || em.get("model").and_then(Value::as_str) == Some(model))
        && pos_int(em.get("charCount"))
        && pos_int(em.get("tokenCount"))
        && digest.len() == 64
        && digest
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}
