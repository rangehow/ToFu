//! Pure-Rust Responses PTC timeline & budget engine (`_programmatic.py`).

use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};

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
