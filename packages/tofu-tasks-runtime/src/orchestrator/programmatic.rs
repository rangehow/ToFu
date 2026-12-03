//! Pure-Rust Responses PTC timeline & budget engine (`_programmatic.py`).

use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};

use crate::crypto::py_json_dumps;
use crate::rpc::RpcError;

pub const PROGRAM_ROUND_BASE: i64 = 8_800_000;

fn program_call_id(item: &Map<String, Value>) -> String {
    if item.contains_key("call_id") {
        item.get("call_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    } else {
        item.get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    }
}

fn is_native_program_run(run: &Value) -> bool {
    run.as_object().is_some_and(|o| {
        o.get("source")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("openai_ptc")
            == "openai_ptc"
    })
}

fn fresh_program_call_id(runs: &[Value], preferred: &str) -> String {
    let used: HashSet<String> = runs
        .iter()
        .filter_map(Value::as_object)
        .filter_map(|r| r.get("callId").and_then(Value::as_str))
        .map(str::to_string)
        .collect();
    let trimmed = preferred.trim();
    let base: String = if trimmed.is_empty() {
        "program".into()
    } else {
        trimmed.chars().take(80).collect()
    };
    let mut ordinal = used.len() + 1;
    loop {
        let candidate = format!("{base}__tofu_ptc_{ordinal}");
        if !used.contains(&candidate) {
            return candidate;
        }
        ordinal += 1;
    }
}

fn ensure_program_run<'a>(
    runs: &'a mut Vec<Value>,
    call_id: &str,
    llm_round: Option<i64>,
    provider_call_id: &str,
    limits: &Value,
    t_start: &Value,
) -> &'a mut Map<String, Value> {
    let found_idx = runs.iter().position(|r| {
        is_native_program_run(r)
            && r.as_object()
                .and_then(|o| o.get("callId"))
                .and_then(Value::as_str)
                == Some(call_id)
    });
    if let Some(idx) = found_idx {
        let obj = runs[idx].as_object_mut().unwrap();
        if let Some(lr) = llm_round {
            if obj.get("llmRound").is_none_or(Value::is_null) {
                obj.insert("llmRound".into(), json!(lr));
            }
        }
        obj.entry("source")
            .or_insert_with(|| Value::String("openai_ptc".into()));
        obj.entry("providerCallId").or_insert_with(|| {
            Value::String(if provider_call_id.is_empty() {
                call_id.to_string()
            } else {
                provider_call_id.to_string()
            })
        });
        let (raw_sum, out_sum, trunc_any) = obj
            .get("childCalls")
            .and_then(Value::as_array)
            .map(|children| {
                let mut r = 0i64;
                let mut o = 0i64;
                let mut t = false;
                for c in children {
                    if let Some(co) = c.as_object() {
                        r += co
                            .get("rawOutputBytes")
                            .and_then(Value::as_i64)
                            .unwrap_or(0);
                        o += co.get("outputBytes").and_then(Value::as_i64).unwrap_or(0);
                        t |= co
                            .get("outputTruncated")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                    }
                }
                (r, o, t)
            })
            .unwrap_or((0, 0, false));
        obj.entry("rawOutputBytes")
            .or_insert_with(|| json!(raw_sum));
        obj.entry("outputBytes").or_insert_with(|| json!(out_sum));
        obj.entry("outputTruncated")
            .or_insert_with(|| Value::Bool(trunc_any));
        obj.entry("duplicateRejectedCallCount")
            .or_insert_with(|| json!(0));
        return obj;
    }

    let mut run = Map::new();
    run.insert("callId".into(), Value::String(call_id.to_string()));
    run.insert(
        "providerCallId".into(),
        Value::String(if provider_call_id.is_empty() {
            call_id.to_string()
        } else {
            provider_call_id.to_string()
        }),
    );
    run.insert("source".into(), Value::String("openai_ptc".into()));
    run.insert(
        "llmRound".into(),
        llm_round.map(|v| json!(v)).unwrap_or(Value::Null),
    );
    run.insert("code".into(), Value::String(String::new()));
    run.insert("fingerprint".into(), Value::String(String::new()));
    run.insert("status".into(), Value::String("running".into()));
    run.insert("result".into(), Value::Null);
    run.insert("childCalls".into(), Value::Array(Vec::new()));
    run.insert("admittedCallIds".into(), Value::Array(Vec::new()));
    run.insert("rejectedCallIds".into(), Value::Array(Vec::new()));
    run.insert("duplicateRejectedCallCount".into(), json!(0));
    run.insert("continuationCount".into(), json!(0));
    run.insert("rawOutputBytes".into(), json!(0));
    run.insert("outputBytes".into(), json!(0));
    run.insert("outputTruncated".into(), Value::Bool(false));
    run.insert("limits".into(), limits.clone());
    run.insert("tStart".into(), t_start.clone());
    runs.push(Value::Object(run));
    runs.last_mut().unwrap().as_object_mut().unwrap()
}

fn upsert_child<'a>(
    run: &'a mut Map<String, Value>,
    call_id: &str,
    name: &str,
    t_start: &Value,
) -> &'a mut Map<String, Value> {
    let children = run
        .entry("childCalls")
        .or_insert_with(|| Value::Array(Vec::new()))
        .as_array_mut()
        .unwrap();
    if let Some(pos) = children.iter().position(|c| {
        c.as_object()
            .and_then(|o| o.get("id"))
            .and_then(Value::as_str)
            == Some(call_id)
    }) {
        let obj = children[pos].as_object_mut().unwrap();
        if !name.is_empty()
            && obj
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .is_empty()
        {
            obj.insert("name".into(), Value::String(name.to_string()));
        }
        return obj;
    }
    children.push(json!({
        "id": call_id,
        "name": name,
        "status": "pending",
        "tStart": t_start,
    }));
    children.last_mut().unwrap().as_object_mut().unwrap()
}

pub fn canonicalize_ids(payload: &Value) -> Value {
    let mut runs = payload
        .get("program_runs")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut items = payload
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut tool_calls = payload
        .get("tool_calls")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let llm_round = payload
        .get("llm_round")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let limits = payload
        .get("limits")
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));
    let t_start = payload.get("t_start").cloned().unwrap_or(Value::Null);

    let mut claimed_starts: HashSet<String> = HashSet::new();
    let mut starts_by_provider: HashMap<String, Vec<String>> = HashMap::new();
    let mut warnings: Vec<Value> = Vec::new();

    for item in &mut items {
        let Some(obj) = item.as_object_mut() else {
            continue;
        };
        if obj.get("type").and_then(Value::as_str) != Some("program") {
            continue;
        }
        let pid = program_call_id(obj);
        if pid.is_empty() {
            continue;
        }
        let is_replay = runs.iter().any(|r| {
            is_native_program_run(r)
                && r.get("callId").and_then(Value::as_str) == Some(pid.as_str())
                && r.get("llmRound").and_then(Value::as_i64) == Some(llm_round)
                && !claimed_starts.contains(&pid)
        });
        let canonical_id = if is_replay {
            pid.clone()
        } else {
            let cid = fresh_program_call_id(&runs, &pid);
            ensure_program_run(&mut runs, &cid, Some(llm_round), &pid, &limits, &t_start);
            cid
        };
        obj.insert("call_id".into(), Value::String(canonical_id.clone()));
        claimed_starts.insert(canonical_id.clone());
        starts_by_provider
            .entry(pid)
            .or_default()
            .push(canonical_id);
    }

    let mut claimed_outputs: HashSet<String> = HashSet::new();
    for item in &mut items {
        let Some(obj) = item.as_object_mut() else {
            continue;
        };
        if obj.get("type").and_then(Value::as_str) != Some("program_output") {
            continue;
        }
        let pid = program_call_id(obj);
        if pid.is_empty() {
            continue;
        }
        let all_matches: Vec<&Map<String, Value>> = runs
            .iter()
            .filter(|r| is_native_program_run(r))
            .filter_map(Value::as_object)
            .filter(|r| {
                let cid = r.get("callId").and_then(Value::as_str).unwrap_or("");
                let pcid = r
                    .get("providerCallId")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(cid);
                pid == cid || pid == pcid
            })
            .collect();
        let matches: Vec<&Map<String, Value>> = all_matches
            .iter()
            .copied()
            .filter(|r| {
                !claimed_outputs.contains(r.get("callId").and_then(Value::as_str).unwrap_or(""))
            })
            .collect();
        let active: Vec<&Map<String, Value>> = matches
            .iter()
            .copied()
            .filter(|r| {
                r.get("status")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("running")
                    == "running"
            })
            .collect();
        let canonical_exact: Vec<&Map<String, Value>> = matches
            .iter()
            .copied()
            .filter(|r| {
                r.get("callId").and_then(Value::as_str) == Some(pid.as_str())
                    && r.get("providerCallId")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        != pid.as_str()
            })
            .collect();
        let selected = if canonical_exact.len() == 1 {
            Some(canonical_exact[0])
        } else if active.len() == 1 {
            Some(active[0])
        } else if matches.len() == 1 {
            Some(matches[0])
        } else {
            None
        };
        if let Some(sel) = selected {
            let cid = sel
                .get("callId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            obj.insert("call_id".into(), Value::String(cid.clone()));
            claimed_outputs.insert(cid);
        } else {
            obj.insert("call_id".into(), Value::String(String::new()));
            warnings.push(json!({
                "kind": "unbound_output",
                "provider_call_id": pid,
                "candidates": all_matches.len(),
                "available": matches.len(),
                "active": active.len(),
            }));
        }
    }

    for tc in &mut tool_calls {
        let Some(tc_obj) = tc.as_object_mut() else {
            continue;
        };
        let Some(caller_obj) = tc_obj.get("caller").and_then(Value::as_object).cloned() else {
            continue;
        };
        if caller_obj.get("type").and_then(Value::as_str) != Some("program") {
            continue;
        }
        let pid = caller_obj
            .get("caller_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let mut candidates = starts_by_provider.get(&pid).cloned().unwrap_or_default();
        if candidates.is_empty() {
            candidates = runs
                .iter()
                .filter(|r| is_native_program_run(r))
                .filter_map(Value::as_object)
                .filter(|r| {
                    let cid = r.get("callId").and_then(Value::as_str).unwrap_or("");
                    let pcid = r
                        .get("providerCallId")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(cid);
                    let active = r
                        .get("status")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("running")
                        == "running";
                    active && (pid == cid || pid == pcid)
                })
                .filter_map(|r| r.get("callId").and_then(Value::as_str).map(str::to_string))
                .collect();
        }
        let mut canonical_caller = caller_obj;
        canonical_caller.insert(
            "caller_id".into(),
            Value::String(if candidates.len() == 1 {
                candidates[0].clone()
            } else {
                String::new()
            }),
        );
        tc_obj.insert("caller".into(), Value::Object(canonical_caller));
        if candidates.len() != 1 {
            warnings.push(json!({
                "kind": "ambiguous_caller",
                "provider_call_id": pid,
                "candidates": candidates.len(),
            }));
        }
    }

    json!({
        "program_runs": runs,
        "items": items,
        "tool_calls": tool_calls,
        "warnings": warnings,
    })
}

pub fn reject_programmatic_call(payload: &Value) -> Value {
    let mut runs = payload
        .get("program_runs")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let Some(caller) = payload.get("caller").and_then(Value::as_object) else {
        return json!({ "program_runs": runs, "rejection": null });
    };
    if caller.get("type").and_then(Value::as_str) != Some("program") {
        return json!({ "program_runs": runs, "rejection": null });
    }
    let tool_name = payload
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let call_id = payload.get("call_id").and_then(Value::as_str).unwrap_or("");
    let parent_id = caller
        .get("caller_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let max_calls = payload
        .get("max_calls")
        .and_then(Value::as_u64)
        .unwrap_or(16) as usize;
    let limits = payload
        .get("limits")
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));
    let t_now = payload.get("t_now").cloned().unwrap_or(Value::Null);
    let eligible: HashSet<&str> = payload
        .get("eligible_tools")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();

    if parent_id.is_empty() {
        return json!({
            "program_runs": runs,
            "rejection": [
                "[SYSTEM: PROGRAM TOOL CALL DID NOT RUN]\nThe program-issued tool call is missing a non-empty string caller_id. Return a structured failure; do not retry this malformed call.",
                { "kind": "programmatic_invalid_caller", "attempted": tool_name, "programCallId": "" }
            ]
        });
    }
    if call_id.is_empty() {
        return json!({
            "program_runs": runs,
            "rejection": [
                "[SYSTEM: PROGRAM TOOL CALL DID NOT RUN]\nThe program-issued tool call is missing its required call id. Return a structured failure; do not retry this malformed call.",
                { "kind": "programmatic_invalid_call_id", "attempted": tool_name, "programCallId": parent_id }
            ]
        });
    }

    let run = ensure_program_run(&mut runs, parent_id, None, "", &limits, &t_now);
    let in_admitted = run
        .get("admittedCallIds")
        .and_then(Value::as_array)
        .is_some_and(|a| a.iter().any(|v| v.as_str() == Some(call_id)));
    if in_admitted {
        let next_dup = run
            .get("duplicateRejectedCallCount")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            + 1;
        run.insert("duplicateRejectedCallCount".into(), json!(next_dup));
        return json!({
            "program_runs": runs,
            "rejection": [
                format!("[SYSTEM: PROGRAM TOOL CALL DID NOT RUN]\nProgram {parent_id} reused child call id {call_id}. The repeated call was rejected and did not execute; return a structured failure instead of retrying it."),
                { "kind": "programmatic_duplicate_call_id", "attempted": tool_name, "programCallId": parent_id, "toolCallId": call_id }
            ]
        });
    }
    let in_rejected = run
        .get("rejectedCallIds")
        .and_then(Value::as_array)
        .is_some_and(|a| a.iter().any(|v| v.as_str() == Some(call_id)));
    if in_rejected {
        return json!({
            "program_runs": runs,
            "rejection": [
                format!("[SYSTEM: PROGRAM TOOL CALL DID NOT RUN]\nTool call {call_id} was already rejected by the program budget."),
                { "kind": "programmatic_budget", "attempted": tool_name, "programCallId": parent_id, "limit": max_calls }
            ]
        });
    }

    let admitted_len = run
        .get("admittedCallIds")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    if !eligible.contains(tool_name) {
        let child = upsert_child(run, call_id, tool_name, &t_now);
        child.insert("status".into(), Value::String("rejected".into()));
        child.insert("rejection".into(), Value::String("direct_only".into()));
        child.insert("tEnd".into(), t_now);
        let rej = run
            .entry("rejectedCallIds")
            .or_insert_with(|| Value::Array(Vec::new()))
            .as_array_mut()
            .unwrap();
        if !rej.iter().any(|v| v.as_str() == Some(call_id)) {
            rej.push(Value::String(call_id.to_string()));
        }
        return json!({
            "program_runs": runs,
            "rejection": [
                format!("[SYSTEM: PROGRAM TOOL CALL DID NOT RUN]\n`{tool_name}` is direct-only and is not authorized for calls from program {parent_id}. Re-plan using an eligible read-only tool or return a structured failure; do not retry this call from the same program."),
                { "kind": "programmatic_direct_only", "attempted": tool_name, "programCallId": parent_id, "limit": max_calls }
            ]
        });
    }

    if admitted_len >= max_calls {
        let child = upsert_child(run, call_id, tool_name, &t_now);
        child.insert("status".into(), Value::String("rejected".into()));
        child.insert("rejection".into(), Value::String("max_calls".into()));
        child.insert("tEnd".into(), t_now);
        let rej = run
            .entry("rejectedCallIds")
            .or_insert_with(|| Value::Array(Vec::new()))
            .as_array_mut()
            .unwrap();
        rej.push(Value::String(call_id.to_string()));
        return json!({
            "program_runs": runs,
            "rejection": [
                format!("[SYSTEM: PROGRAM TOOL CALL DID NOT RUN]\nProgram {parent_id} reached the hard limit of {max_calls} child tool calls. Return the best structured result available; do not issue more calls from this program."),
                { "kind": "programmatic_budget", "attempted": tool_name, "programCallId": parent_id, "limit": max_calls }
            ]
        });
    }

    let child = upsert_child(run, call_id, tool_name, &t_now);
    child.insert("status".into(), Value::String("admitted".into()));
    run.entry("admittedCallIds")
        .or_insert_with(|| Value::Array(Vec::new()))
        .as_array_mut()
        .unwrap()
        .push(Value::String(call_id.to_string()));

    json!({
        "program_runs": runs,
        "rejection": null,
    })
}

pub fn admit_program_continuation(payload: &Value) -> Value {
    let mut runs = payload
        .get("program_runs")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let max_cont = payload
        .get("max_continuations")
        .and_then(Value::as_i64)
        .unwrap_or(6);
    let limits = payload
        .get("limits")
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));
    let t_now = payload.get("t_now").cloned().unwrap_or(Value::Null);
    let items = payload
        .get("items")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let mut unique_ids: Vec<String> = Vec::new();
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        if obj.get("type").and_then(Value::as_str) == Some("program_output") {
            let cid = program_call_id(obj);
            if !cid.is_empty() && !unique_ids.contains(&cid) {
                unique_ids.push(cid);
            }
        }
    }
    if unique_ids.is_empty() {
        return json!({
            "program_runs": runs,
            "allowed": false,
            "current": 0,
            "max": max_cont,
            "touched": false,
        });
    }
    let mut current = 0i64;
    let mut allowed = true;
    for cid in unique_ids {
        let run = ensure_program_run(&mut runs, &cid, None, "", &limits, &t_now);
        let next = run
            .get("continuationCount")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            + 1;
        run.insert("continuationCount".into(), json!(next));
        current = current.max(next);
        allowed = allowed && current <= max_cont;
    }
    json!({
        "program_runs": runs,
        "allowed": allowed,
        "current": current,
        "max": max_cont,
        "touched": true,
    })
}

pub fn next_program_round_num(rounds: &[Value]) -> i64 {
    let mut used: HashSet<i64> = HashSet::new();
    let mut synth_count = 0i64;
    for r in rounds {
        if let Some(obj) = r.as_object() {
            if let Some(rn) = obj.get("roundNum").and_then(Value::as_i64) {
                used.insert(rn);
            }
            if obj
                .get("_programSynthetic")
                .is_some_and(|v| !v.is_null() && v != &Value::Bool(false))
            {
                synth_count += 1;
            }
        }
    }
    let mut cand = PROGRAM_ROUND_BASE + synth_count;
    while used.contains(&cand) {
        cand += 1;
    }
    cand
}

fn is_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::Bool(true)) => true,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|x| x != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

fn program_backend(run: &Map<String, Value>) -> String {
    if let Some(declared) = run.get("backend").and_then(Value::as_str) {
        if matches!(
            declared,
            "native_openai" | "local_javascript" | "local_toolscript"
        ) {
            return declared.to_string();
        }
    }
    match run.get("source").and_then(Value::as_str) {
        Some("execute_program" | "local_toolscript") => "local_toolscript".to_string(),
        _ => "native_openai".to_string(),
    }
}

fn insert_before_children(rounds: &mut Vec<Value>, parent: Value, child_ids: &[String]) -> usize {
    let wanted: HashSet<&str> = child_ids.iter().map(String::as_str).collect();
    for (idx, row) in rounds.iter().enumerate() {
        if let Some(cid) = row
            .as_object()
            .and_then(|o| o.get("toolCallId"))
            .and_then(Value::as_str)
        {
            if wanted.contains(cid) {
                rounds.insert(idx, parent);
                return idx;
            }
        }
    }
    rounds.push(parent);
    rounds.len() - 1
}

fn dedup_append_strings(existing: &[String], extra: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(existing.len() + extra.len());
    let mut seen: HashSet<String> = HashSet::new();
    for s in existing.iter().chain(extra.iter()) {
        if seen.insert(s.clone()) {
            out.push(s.clone());
        }
    }
    out
}

fn string_vec(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

struct ProjectResult {
    parent_index: usize,
    created: bool,
    events: Vec<Value>,
    execution: Value,
    audit_outcome: Option<Value>,
}

fn project_program_run_inner(
    rounds: &mut Vec<Value>,
    run: &mut Map<String, Value>,
    llm_round_param: Option<i64>,
    terminal_param: Option<bool>,
    progress: bool,
    t_now: &Value,
) -> Result<ProjectResult, RpcError> {
    let call_id = run
        .get("callId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if call_id.is_empty() {
        return Err(RpcError::value("program run requires callId"));
    }
    if let Some(lr) = llm_round_param {
        if run.get("llmRound").is_none_or(Value::is_null) {
            run.insert("llmRound".into(), json!(lr));
        }
    }
    let llm_round_val: Value = match llm_round_param {
        Some(lr) => json!(lr),
        None => run.get("llmRound").cloned().unwrap_or(Value::Null),
    };
    let source = run
        .get("source")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("openai_ptc")
        .to_string();
    let backend = program_backend(run);

    let children: Vec<&Map<String, Value>> = run
        .get("childCalls")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_object).collect())
        .unwrap_or_default();
    let child_ids: Vec<String> = children
        .iter()
        .filter_map(|c| {
            c.get("id")
                .filter(|v| is_truthy(Some(*v)))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .collect();
    let child_tools: Vec<String> = children
        .iter()
        .filter_map(|c| {
            c.get("name")
                .filter(|v| is_truthy(Some(*v)))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .collect();

    let run_status = run
        .get("status")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("running")
        .to_string();
    let execution = json!({
        "lane": "programmatic",
        "kind": "program_run",
        "backend": backend,
        "call_id": call_id,
        "status": run_status,
        "child_call_count": children.len(),
        "round_index": llm_round_val,
    });

    let existing_idx = rounds.iter().position(|row| {
        row.as_object().is_some_and(|o| {
            is_truthy(o.get("_programSynthetic"))
                && o.get("_programCallId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    == call_id
        })
    });

    let mut events: Vec<Value> = Vec::new();
    let created = existing_idx.is_none();
    let parent_idx = if let Some(idx) = existing_idx {
        idx
    } else {
        let rn = next_program_round_num(rounds);
        let t_start = run
            .get("tStart")
            .filter(|v| is_truthy(Some(*v)))
            .cloned()
            .unwrap_or_else(|| t_now.clone());
        let code = run
            .get("code")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let limits = run
            .get("limits")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let parent = json!({
            "roundNum": rn,
            "llmRound": llm_round_val,
            "status": "searching",
            "attentionKind": "important",
            "_programSynthetic": true,
            "_programCallId": call_id,
            "programCode": code,
            "programStatus": "running",
            "programSource": source,
            "programBackend": backend,
            "childCallIds": child_ids,
            "childToolNames": child_tools,
            "programLimits": Value::Object(limits),
            "tStart": t_start,
        });
        insert_before_children(rounds, parent, &child_ids)
    };

    let parent = rounds[parent_idx].as_object_mut().unwrap();
    if created {
        events.push(json!({
            "event_type": "PROGRAM_START",
            "kwargs": {
                "roundNum": parent.get("roundNum").cloned().unwrap_or(Value::Null),
                "llmRound": llm_round_val,
                "programCallId": call_id,
                "code": parent.get("programCode").cloned().unwrap_or_else(|| Value::String(String::new())),
                "childCallIds": child_ids,
                "childToolNames": child_tools,
                "limits": parent.get("programLimits").cloned().unwrap_or_else(|| Value::Object(Map::new())),
                "status": "running",
                "source": source,
                "backend": backend,
                "tStart": parent.get("tStart").cloned().unwrap_or(Value::Null),
            }
        }));
    } else {
        let prior_child_ids = string_vec(parent.get("childCallIds"));
        let prior_child_tools = string_vec(parent.get("childToolNames"));
        if !llm_round_val.is_null() && parent.get("llmRound").is_none_or(Value::is_null) {
            parent.insert("llmRound".into(), llm_round_val.clone());
        }
        if let Some(code) = run.get("code").filter(|v| is_truthy(Some(*v))) {
            if let Some(cs) = code.as_str() {
                parent.insert("programCode".into(), Value::String(cs.to_string()));
            }
        }
        parent.insert("programSource".into(), Value::String(source.clone()));
        parent.insert("programBackend".into(), Value::String(backend.clone()));
        if let Some(lim) = run
            .get("limits")
            .filter(|v| is_truthy(Some(*v)))
            .and_then(Value::as_object)
        {
            parent.insert("programLimits".into(), Value::Object(lim.clone()));
        }
        if !child_ids.is_empty() {
            let merged = dedup_append_strings(&prior_child_ids, &child_ids);
            parent.insert("childCallIds".into(), json!(merged));
        }
        if !child_tools.is_empty() {
            let merged = dedup_append_strings(&prior_child_tools, &child_tools);
            parent.insert("childToolNames".into(), json!(merged));
        }
        let new_child_ids = string_vec(parent.get("childCallIds"));
        let new_child_tools = string_vec(parent.get("childToolNames"));
        let structure_changed =
            prior_child_ids != new_child_ids || prior_child_tools != new_child_tools;
        let terminal_truthy = terminal_param.unwrap_or(false);
        if progress
            && structure_changed
            && !terminal_truthy
            && run_status == "running"
            && parent.get("programStatus").and_then(Value::as_str) == Some("running")
        {
            events.push(json!({
                "event_type": "PROGRAM_PROGRESS",
                "kwargs": {
                    "roundNum": parent.get("roundNum").cloned().unwrap_or(Value::Null),
                    "llmRound": parent.get("llmRound").cloned().unwrap_or(Value::Null),
                    "programCallId": call_id,
                    "childCallIds": new_child_ids,
                    "childToolNames": new_child_tools,
                    "status": "running",
                    "source": source,
                    "backend": backend,
                }
            }));
        }
        if terminal_truthy && structure_changed {
            events.push(json!({
                "event_type": "PROGRAM_START",
                "kwargs": {
                    "roundNum": parent.get("roundNum").cloned().unwrap_or(Value::Null),
                    "llmRound": parent.get("llmRound").cloned().unwrap_or(Value::Null),
                    "programCallId": call_id,
                    "code": parent.get("programCode").and_then(Value::as_str).unwrap_or(""),
                    "childCallIds": string_vec(parent.get("childCallIds")),
                    "childToolNames": string_vec(parent.get("childToolNames")),
                    "limits": parent.get("programLimits").cloned().unwrap_or_else(|| Value::Object(Map::new())),
                    "status": "running",
                    "source": source,
                    "backend": backend,
                    "tStart": parent.get("tStart").cloned().unwrap_or(Value::Null),
                }
            }));
        }
    }

    if let Some(fp) = run.get("fingerprint").filter(|v| is_truthy(Some(*v))) {
        parent.insert("programFingerprint".into(), fp.clone());
    }
    if let Some(stats) = run.get("stats").and_then(Value::as_object) {
        parent.insert("programStats".into(), Value::Object(stats.clone()));
    }

    let resolved_terminal = terminal_param.unwrap_or(run_status != "running");
    let mut audit_outcome = None;
    if resolved_terminal {
        let result = if run_status == "completed" {
            run.get("result").cloned().unwrap_or(Value::Null)
        } else if let Some(err) = run.get("error") {
            err.clone()
        } else {
            run.get("result").cloned().unwrap_or(Value::Null)
        };
        let changed = parent.get("programStatus").and_then(Value::as_str)
            != Some(run_status.as_str())
            || parent.get("programResult").unwrap_or(&Value::Null) != &result;
        parent.insert("programStatus".into(), Value::String(run_status.clone()));
        parent.insert("programResult".into(), result.clone());
        parent.insert(
            "status".into(),
            Value::String(if run_status == "completed" {
                "done".into()
            } else {
                "error".into()
            }),
        );
        if changed {
            if !run.contains_key("tEnd") {
                run.insert("tEnd".into(), t_now.clone());
            }
            let t_end = run.get("tEnd").cloned().unwrap_or(Value::Null);
            parent.insert("tEnd".into(), t_end.clone());
            events.push(json!({
                "event_type": "PROGRAM_OUTPUT",
                "kwargs": {
                    "roundNum": parent.get("roundNum").cloned().unwrap_or(Value::Null),
                    "llmRound": parent.get("llmRound").cloned().unwrap_or(Value::Null),
                    "programCallId": call_id,
                    "result": result,
                    "status": run_status,
                    "stats": run.get("stats").and_then(Value::as_object).cloned().map(Value::Object).unwrap_or_else(|| Value::Object(Map::new())),
                    "childCallIds": string_vec(parent.get("childCallIds")),
                    "childToolNames": string_vec(parent.get("childToolNames")),
                    "source": source,
                    "backend": backend,
                    "tStart": parent.get("tStart").cloned().unwrap_or(Value::Null),
                    "tEnd": t_end,
                }
            }));
            audit_outcome = Some(json!({
                "callId": call_id,
                "backend": backend,
                "status": run_status,
            }));
        }
    }

    Ok(ProjectResult {
        parent_index: parent_idx,
        created,
        events,
        execution,
        audit_outcome,
    })
}

pub fn program_project_run(payload: &Value) -> Result<Value, RpcError> {
    let mut rounds = payload
        .get("tool_rounds")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut run = payload
        .get("run")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let llm_round = payload.get("llm_round").and_then(Value::as_i64);
    let terminal = payload.get("terminal").and_then(Value::as_bool);
    let progress = payload
        .get("progress")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let t_now = payload.get("t_now").cloned().unwrap_or(Value::Null);

    let res =
        project_program_run_inner(&mut rounds, &mut run, llm_round, terminal, progress, &t_now)?;
    let parent = rounds[res.parent_index].clone();
    Ok(json!({
        "run": Value::Object(run),
        "tool_rounds": rounds,
        "parent": parent,
        "parent_index": res.parent_index,
        "created": res.created,
        "events": res.events,
        "execution": res.execution,
        "audit_outcome": res.audit_outcome,
    }))
}

pub fn program_reconcile_items(payload: &Value) -> Result<Value, RpcError> {
    let canon = canonicalize_ids(payload);
    let mut runs = canon
        .get("program_runs")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let items = canon
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let tool_calls = canon
        .get("tool_calls")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let warnings = canon
        .get("warnings")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut rounds = payload
        .get("tool_rounds")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let llm_round = payload
        .get("llm_round")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let limits = payload
        .get("limits")
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));
    let t_now = payload
        .get("t_start")
        .or_else(|| payload.get("t_now"))
        .cloned()
        .unwrap_or(Value::Null);

    let programs: Vec<&Map<String, Value>> = items
        .iter()
        .filter_map(Value::as_object)
        .filter(|o| o.get("type").and_then(Value::as_str) == Some("program"))
        .collect();
    let outputs: Vec<&Map<String, Value>> = items
        .iter()
        .filter_map(Value::as_object)
        .filter(|o| o.get("type").and_then(Value::as_str) == Some("program_output"))
        .collect();

    if programs.is_empty() && outputs.is_empty() {
        return Ok(json!({
            "program_runs": runs,
            "items": items,
            "tool_calls": tool_calls,
            "tool_rounds": rounds,
            "events": [],
            "executions": [],
            "audits": [],
            "warnings": warnings,
            "touched": 0,
        }));
    }

    let mut children_by_program: HashMap<String, Vec<(String, String)>> = HashMap::new();
    for tc in &tool_calls {
        let Some(tc_obj) = tc.as_object() else {
            continue;
        };
        let Some(caller) = tc_obj.get("caller").and_then(Value::as_object) else {
            continue;
        };
        if caller.get("type").and_then(Value::as_str) != Some("program") {
            continue;
        }
        let parent_id = caller
            .get("caller_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if parent_id.is_empty() {
            continue;
        }
        let cid = tc_obj
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let name = tc_obj
            .get("function")
            .and_then(Value::as_object)
            .and_then(|f| f.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        children_by_program
            .entry(parent_id)
            .or_default()
            .push((cid, name));
    }

    type ProgramPair<'a> = (
        Option<&'a Map<String, Value>>,
        Option<&'a Map<String, Value>>,
    );
    let mut order: Vec<String> = Vec::new();
    let mut by_id: HashMap<String, ProgramPair<'_>> = HashMap::new();
    for item in programs.into_iter().chain(outputs) {
        let cid = program_call_id(item);
        if cid.is_empty() {
            continue;
        }
        if !by_id.contains_key(&cid) {
            order.push(cid.clone());
        }
        let entry = by_id.entry(cid).or_insert((None, None));
        match item.get("type").and_then(Value::as_str) {
            Some("program") => entry.0 = Some(item),
            Some("program_output") => entry.1 = Some(item),
            _ => {}
        }
    }

    let mut all_events: Vec<Value> = Vec::new();
    let mut all_executions: Vec<Value> = Vec::new();
    let mut all_audits: Vec<Value> = Vec::new();
    let mut touched = 0usize;

    for call_id in order {
        let (prog_opt, out_opt) = by_id.remove(&call_id).unwrap_or((None, None));
        let children = children_by_program.remove(&call_id).unwrap_or_default();
        let run = ensure_program_run(&mut runs, &call_id, Some(llm_round), "", &limits, &t_now);
        if let Some(prog) = prog_opt {
            if let Some(code) = prog.get("code").filter(|v| is_truthy(Some(*v))) {
                if let Some(cs) = code.as_str() {
                    run.insert("code".into(), Value::String(cs.to_string()));
                }
            }
            if let Some(fp) = prog.get("fingerprint").filter(|v| is_truthy(Some(*v))) {
                run.insert("fingerprint".into(), fp.clone());
            }
        }
        for (cid, name) in &children {
            upsert_child(run, cid, name, &t_now);
        }
        if let Some(out) = out_opt {
            let st = out
                .get("status")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("completed");
            run.insert("status".into(), Value::String(st.to_string()));
            run.insert(
                "result".into(),
                out.get("result").cloned().unwrap_or(Value::Null),
            );
        }
        let pr = project_program_run_inner(
            &mut rounds,
            run,
            Some(llm_round),
            Some(out_opt.is_some()),
            false,
            &t_now,
        )?;
        all_events.extend(pr.events);
        all_executions.push(pr.execution);
        if let Some(audit) = pr.audit_outcome {
            all_audits.push(audit);
        }
        touched += 1;
    }

    Ok(json!({
        "program_runs": runs,
        "items": items,
        "tool_calls": tool_calls,
        "tool_rounds": rounds,
        "events": all_events,
        "executions": all_executions,
        "audits": all_audits,
        "warnings": warnings,
        "touched": touched,
    }))
}

fn truncate_utf8_bytes(value: &str, max_bytes: i64) -> (String, bool) {
    let limit = max_bytes.max(0) as usize;
    if value.len() <= limit {
        return (value.to_string(), false);
    }
    if limit == 0 {
        return (String::new(), true);
    }
    let mut end = limit;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    (value[..end].to_string(), true)
}

fn text_lane_content(content: &Value) -> Value {
    if let Some(obj) = content.as_object() {
        if is_truthy(obj.get("__screenshot__")) {
            let fb = obj
                .get("_text_fallback")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("[Image captured]");
            return Value::String(fb.to_string());
        }
        if is_truthy(obj.get("__batch_images__")) {
            let fb = obj
                .get("_text_content")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("[Images loaded]");
            return Value::String(fb.to_string());
        }
    }
    content.clone()
}

fn encode_programmatic_output_bytes(content: &Value, max_bytes: Option<i64>) -> (usize, bool) {
    let degraded = text_lane_content(content);
    let raw_text = match &degraded {
        Value::String(s) => s.clone(),
        Value::Null => py_json_dumps(&Value::String(String::new()), false, false, false),
        other => py_json_dumps(other, false, false, false),
    };
    let (text, truncated) = match max_bytes {
        Some(limit) => truncate_utf8_bytes(&raw_text, limit),
        None => (raw_text, false),
    };
    (text.len(), truncated)
}

pub fn program_settle_call(payload: &Value) -> Value {
    let mut runs = payload
        .get("program_runs")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let Some(caller) = payload.get("caller").and_then(Value::as_object) else {
        return json!({ "program_runs": runs, "updated": false });
    };
    if caller.get("type").and_then(Value::as_str) != Some("program") {
        return json!({ "program_runs": runs, "updated": false });
    }
    let parent_id = caller
        .get("caller_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    if parent_id.is_empty() {
        return json!({ "program_runs": runs, "updated": false });
    }
    let call_id = payload.get("call_id").and_then(Value::as_str).unwrap_or("");
    let name = payload
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let status = payload.get("status").and_then(Value::as_str).unwrap_or("");
    let limits = payload
        .get("limits")
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));
    let t_now = payload.get("t_now").cloned().unwrap_or(Value::Null);
    let max_output_bytes = payload
        .get("max_output_bytes")
        .and_then(Value::as_i64)
        .unwrap_or(1_048_576);
    let has_content = payload
        .get("has_content")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let run = ensure_program_run(&mut runs, parent_id, None, "", &limits, &t_now);
    let prev_out_bytes = run.get("outputBytes").and_then(Value::as_i64).unwrap_or(0);
    let prev_raw_bytes = run
        .get("rawOutputBytes")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let prev_trunc = run
        .get("outputTruncated")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let child = upsert_child(run, call_id, name, &t_now);
    child.insert("status".into(), Value::String(status.to_string()));
    child.insert("tEnd".into(), t_now);

    if has_content && !child.contains_key("rawOutputBytes") {
        let content = payload.get("content").unwrap_or(&Value::Null);
        let (raw_bytes, _raw_trunc) = encode_programmatic_output_bytes(content, None);
        let remaining = (max_output_bytes - prev_out_bytes).max(0);
        let (output_bytes, truncated) = encode_programmatic_output_bytes(content, Some(remaining));
        child.insert("rawOutputBytes".into(), json!(raw_bytes as i64));
        child.insert("outputBytes".into(), json!(output_bytes as i64));
        child.insert("outputTruncated".into(), Value::Bool(truncated));
        run.insert(
            "rawOutputBytes".into(),
            json!(prev_raw_bytes + raw_bytes as i64),
        );
        run.insert(
            "outputBytes".into(),
            json!(prev_out_bytes + output_bytes as i64),
        );
        run.insert(
            "outputTruncated".into(),
            Value::Bool(prev_trunc || truncated),
        );
    }

    json!({
        "program_runs": runs,
        "updated": true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_program_run_inserts_before_child_and_emits_lifecycle_events() {
        let err = program_project_run(&json!({ "run": {}, "tool_rounds": [] }));
        assert!(err.is_err());

        let created = program_project_run(&json!({
            "run": {
                "callId": "prog-1",
                "code": "x = 1",
                "status": "running",
                "childCalls": [{ "id": "c1", "name": "read_files" }]
            },
            "tool_rounds": [
                { "roundNum": 1, "toolCallId": "other" },
                { "roundNum": 2, "toolCallId": "c1" }
            ],
            "llm_round": 0,
            "t_now": 100
        }))
        .unwrap();
        assert_eq!(created["created"], true);
        assert_eq!(created["parent_index"], 1);
        assert_eq!(created["events"][0]["event_type"], "PROGRAM_START");

        let finished = program_project_run(&json!({
            "run": {
                "callId": "prog-1",
                "code": "x = 1",
                "status": "completed",
                "result": { "ok": true },
                "childCalls": [{ "id": "c1", "name": "read_files" }]
            },
            "tool_rounds": created["tool_rounds"],
            "llm_round": 0,
            "t_now": 250
        }))
        .unwrap();
        assert_eq!(finished["created"], false);
        assert_eq!(finished["parent"]["status"], "done");
        assert_eq!(finished["events"][0]["event_type"], "PROGRAM_OUTPUT");
        assert_eq!(finished["audit_outcome"]["status"], "completed");
    }

    #[test]
    fn settle_programmatic_call_enforces_cumulative_byte_budget() {
        let r1 = program_settle_call(&json!({
            "program_runs": [],
            "caller": { "type": "program", "caller_id": "p1" },
            "call_id": "c1",
            "tool_name": "read_files",
            "status": "done",
            "has_content": true,
            "content": "abcdef",
            "max_output_bytes": 10,
            "t_now": 10
        }));
        assert_eq!(r1["program_runs"][0]["outputBytes"], 6);
        assert_eq!(r1["program_runs"][0]["outputTruncated"], false);

        let r2 = program_settle_call(&json!({
            "program_runs": r1["program_runs"],
            "caller": { "type": "program", "caller_id": "p1" },
            "call_id": "c2",
            "tool_name": "read_files",
            "status": "done",
            "has_content": true,
            "content": "12345678",
            "max_output_bytes": 10,
            "t_now": 20
        }));
        assert_eq!(r2["program_runs"][0]["rawOutputBytes"], 14);
        assert_eq!(r2["program_runs"][0]["outputBytes"], 10);
        assert_eq!(r2["program_runs"][0]["outputTruncated"], true);
    }
}
