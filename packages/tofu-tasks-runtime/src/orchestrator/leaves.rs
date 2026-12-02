//! Pure-Rust orchestrator leaf engines:
//! - `_model_continuation.py`
//! - `_sanitize_tool_call_args.py`
//! - `_completion_receipt.py`
//! - `_tool_timeout_breaker.py`
//! - `_tool_request_metadata.py`
//! - `_cache_round_accounting.py`

use std::collections::{HashMap, HashSet, VecDeque};

use serde_json::{json, Map, Value};

use crate::rpc::RpcError;

// ── _model_continuation.py ─────────────────────────────────────────────────

fn is_authoring_row(row: &Map<String, Value>) -> bool {
    if row.get("responseAuthoring") == Some(&Value::Bool(false)) {
        return false;
    }
    let tag = row
        .get("tag")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_uppercase();
    if tag.contains("REFUSED") || tag.contains("DISCARDED") {
        return false;
    }
    row.get("model")
        .and_then(Value::as_str)
        .is_some_and(|m| !m.trim().is_empty())
}

pub fn last_authoring_model(api_rounds: &[Value]) -> String {
    let mut best_round = 0i64;
    let mut model = String::new();
    for r in api_rounds {
        let Some(row) = r.as_object() else {
            continue;
        };
        let Some(round_id) = row.get("round").and_then(Value::as_i64) else {
            continue;
        };
        if round_id <= best_round || !is_authoring_row(row) {
            continue;
        }
        best_round = round_id;
        model = row
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
    }
    model
}

pub fn fallback_rounds(api_rounds: &[Value]) -> Map<String, Value> {
    let mut by_model: HashMap<String, Vec<i64>> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    for r in api_rounds {
        let Some(row) = r.as_object() else {
            continue;
        };
        let Some(round_id) = row.get("round").and_then(Value::as_i64) else {
            continue;
        };
        if !is_authoring_row(row) {
            continue;
        }
        let m = row
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if !by_model.contains_key(&m) {
            order.push(m.clone());
        }
        by_model.entry(m).or_default().push(round_id);
    }
    let mut out = Map::new();
    for m in order {
        let vals = by_model.remove(&m).unwrap_or_default();
        out.insert(m, json!(vals));
    }
    out
}

pub fn model_fallback_receipt(api_rounds: &[Value], accepted_model: &str) -> Value {
    let by_model_map = fallback_rounds(api_rounds);
    let primary = accepted_model.trim();
    if primary.is_empty() || by_model_map.is_empty() {
        return json!({});
    }
    let mut others: Vec<(String, Vec<i64>)> = Vec::new();
    let mut total = 0usize;
    let mut sorted_by_model = Map::new();
    for (m, vals_v) in &by_model_map {
        let mut vals: Vec<i64> = vals_v
            .as_array()
            .map(|a| a.iter().filter_map(Value::as_i64).collect())
            .unwrap_or_default();
        total += vals.len();
        if m != primary {
            others.push((m.clone(), vals.clone()));
        }
        vals.sort();
        sorted_by_model.insert(m.clone(), json!(vals));
    }
    if others.is_empty() {
        return json!({});
    }
    others.sort_by(|a, b| a.0.cmp(&b.0));
    let mut rounds: Vec<i64> = others
        .iter()
        .flat_map(|(_, vs)| vs.iter().copied())
        .collect();
    rounds.sort();
    let min_round = rounds[0];
    let names: Vec<String> = others
        .iter()
        .map(|(m, vs)| {
            format!(
                "{m} ({} round{})",
                vs.len(),
                if vs.len() == 1 { "" } else { "s" }
            )
        })
        .collect();
    let attempted_later = api_rounds.iter().any(|r| {
        r.as_object().is_some_and(|row| {
            row.get("model").and_then(Value::as_str).map(str::trim) == Some(primary)
                && row
                    .get("round")
                    .and_then(Value::as_i64)
                    .is_some_and(|rn| rn > min_round)
        })
    });
    let tail = if attempted_later {
        "A content_filter refusal is per-request, so later rounds retried the primary."
    } else {
        "The primary was never attempted again after the switch: no later round in the paid ledger carries it."
    };
    json!({
        "primaryModel": primary,
        "byModel": Value::Object(sorted_by_model),
        "fallbackRounds": rounds,
        "totalRounds": total,
        "notice": format!(
            "{} of {total} model rounds ran on a fallback model instead of {primary}: {}. {tail}",
            rounds.len(),
            names.join(", ")
        ),
    })
}

// ── _sanitize_tool_call_args.py ────────────────────────────────────────────

pub fn plan_sanitize_tool_call_args(payload: &Value) -> Value {
    let live_calls = payload
        .get("live_calls")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let parsed_entries = payload
        .get("parsed_entries")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let mut live_by_id: HashMap<String, VecDeque<usize>> = HashMap::new();
    for (idx, lc) in live_calls.iter().enumerate() {
        if let Some(cid) = lc.get("id").and_then(Value::as_str) {
            if !cid.is_empty() {
                live_by_id
                    .entry(cid.to_string())
                    .or_default()
                    .push_back(idx);
            }
        }
    }
    let mut claimed: HashSet<usize> = HashSet::new();
    let mut actions: Vec<Value> = Vec::new();

    for entry in parsed_entries {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let exact_idx = obj
            .get("exact_live_index")
            .and_then(Value::as_u64)
            .map(|u| u as usize);
        let tc_id = obj.get("tc_id").and_then(Value::as_str).unwrap_or("");
        let fn_name = obj.get("fn_name").and_then(Value::as_str).unwrap_or("");
        let has_err = obj
            .get("has_parse_error")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let live_idx = exact_idx
            .filter(|&ei| ei < live_calls.len() && !claimed.contains(&ei))
            .or_else(|| {
                let q = live_by_id.get_mut(tc_id)?;
                while let Some(&front) = q.front() {
                    if claimed.contains(&front) {
                        q.pop_front();
                    } else {
                        break;
                    }
                }
                q.pop_front()
            });

        if let Some(li) = live_idx {
            claimed.insert(li);
        }
        if !has_err {
            continue;
        }
        let Some(li) = live_idx else {
            actions.push(json!({
                "kind": "unmatched",
                "fn_name": fn_name,
                "tc_id": tc_id,
            }));
            continue;
        };
        let lc = &live_calls[li];
        if !lc
            .get("has_fn_dict")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            continue;
        }
        if lc
            .get("args_is_dict")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            continue;
        }
        let bad_args = lc.get("raw_args").and_then(Value::as_str);
        if let Some(raw) = bad_args {
            if let Ok(Value::Object(_)) = serde_json::from_str::<Value>(raw) {
                actions.push(json!({
                    "kind": "keep_valid_json",
                    "live_index": li,
                    "fn_name": fn_name,
                    "tc_id": tc_id,
                    "chars": raw.chars().count(),
                }));
                continue;
            }
        }
        let raw_chars = bad_args.map(|s| s.chars().count()).unwrap_or(0);
        let raw_preview = bad_args.map(|s| {
            let head: String = s.chars().take(600).collect();
            (head, s.chars().count() > 600)
        });
        actions.push(json!({
            "kind": "sanitize",
            "live_index": li,
            "fn_name": fn_name,
            "tc_id": tc_id,
            "was_chars": raw_chars,
            "raw_preview": raw_preview.as_ref().map(|(h, _)| h.as_str()),
            "raw_truncated": raw_preview.as_ref().is_some_and(|(_, t)| *t),
        }));
    }
    Value::Array(actions)
}

// ── _tool_timeout_breaker.py ───────────────────────────────────────────────

pub fn eval_tool_timeout_breaker(payload: &Value) -> Value {
    let tool_timed_out = payload
        .get("tool_timed_out")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let max_consecutive = payload
        .get("max_consecutive_tool_timeouts")
        .and_then(Value::as_i64)
        .unwrap_or(3);
    let current = payload
        .get("current_consecutive")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let chassis = payload
        .get("chassis_consecutive_count")
        .and_then(Value::as_i64);

    let mut next_count = if let Some(ch) = chassis {
        ch.max(0)
    } else if !tool_timed_out {
        0
    } else {
        current
    };
    if !tool_timed_out {
        return json!({
            "next_count": next_count,
            "warn": false,
            "force_stop": false,
        });
    }
    if chassis.is_none() {
        next_count += 1;
    }
    if next_count < max_consecutive {
        return json!({
            "next_count": next_count,
            "warn": true,
            "force_stop": false,
        });
    }
    json!({
        "next_count": next_count,
        "warn": true,
        "force_stop": true,
        "detail": format!("{next_count} consecutive tool execution timeouts."),
        "raw": format!("consecutive_tool_timeouts={next_count}"),
        "exit_reason": format!("consecutive_tool_timeouts_{next_count}"),
    })
}

// ── _completion_receipt.py ─────────────────────────────────────────────────

pub fn project_execution_facts(payload: &Value) -> Value {
    let mut done_event = Map::new();
    let mut task_updates = Map::new();
    let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
    let fallback_model = payload
        .get("fallback_model")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    done_event.insert(
        "actualModel".into(),
        Value::String(fallback_model.unwrap_or(model).to_string()),
    );
    if let Some(td) = payload
        .get("thinking_depth")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        done_event.insert("actualDepth".into(), Value::String(td.to_string()));
    }
    if let Some(uid) = payload
        .get("user_msg_id")
        .filter(|v| !v.is_null() && v.as_str() != Some(""))
    {
        done_event.insert("userMsgId".into(), uid.clone());
    }
    let mut actual_modes: Vec<Value> = Vec::new();
    if let Some(flow) = payload
        .get("active_flow")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        actual_modes.push(json!({ "label": flow, "tone": "mode" }));
    } else if payload
        .get("autopilot")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        actual_modes.push(json!({ "label": "Goal Mode", "tone": "mode" }));
    }
    done_event.insert("actualModes".into(), Value::Array(actual_modes));
    if let Some(ar) = payload.get("api_rounds").and_then(Value::as_array) {
        if !ar.is_empty() {
            done_event.insert("apiRounds".into(), Value::Array(ar.clone()));
            task_updates.insert("apiRounds".into(), Value::Array(ar.clone()));
        }
    }
    if let Some(fm) = fallback_model {
        done_event.insert("fallbackModel".into(), Value::String(fm.to_string()));
        done_event.insert(
            "fallbackFrom".into(),
            Value::String(
                payload
                    .get("fallback_from")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            ),
        );
        if let Some(fr) = payload
            .get("fallback_reason")
            .filter(|v| !v.is_null() && v.as_str() != Some(""))
        {
            done_event.insert("fallbackReason".into(), fr.clone());
        }
        if let Some(fk) = payload
            .get("fallback_kind")
            .filter(|v| !v.is_null() && v.as_str() != Some(""))
        {
            done_event.insert("fallbackKind".into(), fk.clone());
        }
    }
    json!({
        "done_event": Value::Object(done_event),
        "task_updates": Value::Object(task_updates),
    })
}

pub fn build_done_event_projection(payload: &Value) -> Value {
    let mut done_event = Map::new();
    let mut task_updates = Map::new();

    if let Some(tid) = payload.get("task_id").cloned() {
        done_event.insert("taskId".into(), tid);
    }
    if let Some(fr) = payload
        .get("last_finish_reason")
        .filter(|v| !v.is_null() && v.as_str() != Some(""))
    {
        done_event.insert("finishReason".into(), fr.clone());
    }
    if let Some(ss) = payload.get("stream_state").and_then(Value::as_str) {
        done_event.insert("streamState".into(), Value::String(ss.to_string()));
    }
    let final_usage = payload
        .get("accumulated_usage")
        .filter(|v| v.as_object().is_some_and(|m| !m.is_empty()))
        .or_else(|| {
            payload
                .get("last_usage")
                .filter(|v| !v.is_null() && !matches!(v, Value::Object(m) if m.is_empty()))
        });
    if let Some(u) = final_usage {
        done_event.insert("usage".into(), u.clone());
    }
    if let Some(preset) = payload
        .get("preset")
        .filter(|v| !v.is_null() && v.as_str() != Some(""))
    {
        done_event.insert("preset".into(), preset.clone());
    }
    let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
    done_event.insert("model".into(), Value::String(model.to_string()));
    task_updates.insert("model".into(), Value::String(model.to_string()));
    if let Some(td) = payload
        .get("thinking_depth")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        done_event.insert("thinkingDepth".into(), Value::String(td.to_string()));
        task_updates.insert("thinkingDepth".into(), Value::String(td.to_string()));
    }
    for (src_k, dst_k) in [
        ("error", "error"),
        ("tool_summary", "toolSummary"),
        ("todo_state", "todoState"),
        ("waiting_on", "waitingOn"),
    ] {
        if let Some(v) = payload.get(src_k).filter(|v| {
            !v.is_null() && v.as_str() != Some("") && !matches!(v, Value::Object(m) if m.is_empty())
        }) {
            done_event.insert(dst_k.into(), v.clone());
        }
    }
    let facts = project_execution_facts(payload);
    if let Some(m) = facts.get("done_event").and_then(Value::as_object) {
        for (k, v) in m {
            done_event.insert(k.clone(), v.clone());
        }
    }
    if let Some(m) = facts.get("task_updates").and_then(Value::as_object) {
        for (k, v) in m {
            task_updates.insert(k.clone(), v.clone());
        }
    }

    json!({
        "done_event": Value::Object(done_event),
        "task_updates": Value::Object(task_updates),
    })
}

// ── _tool_request_metadata.py ──────────────────────────────────────────────

pub fn apply_tool_orchestration_decision(payload: &Value) -> Value {
    let mut opt = payload
        .get("optimization")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let active_modes: HashSet<&str> = payload
        .get("active_programmatic_modes")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let delegate = payload
        .get("delegate")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let round_num = payload
        .get("round_num")
        .and_then(Value::as_i64)
        .unwrap_or(0);

    let prog_calling = opt
        .get("programmaticCalling")
        .and_then(Value::as_str)
        .unwrap_or("off")
        .to_string();
    let prog_active = active_modes.contains(prog_calling.as_str());
    let (exposure, exposure_reason) = if prog_active
        && opt
            .get("programmaticExposurePolicy")
            .and_then(Value::as_str)
            == Some("code_api")
    {
        ("code_api", "cache_stable_code_api_experiment")
    } else {
        ("additive", "cache_stable_additive")
    };
    opt.insert(
        "programmaticExposure".into(),
        Value::String(exposure.into()),
    );
    opt.insert(
        "programmaticExposureReason".into(),
        Value::String(exposure_reason.into()),
    );

    let tier = opt
        .get("programmaticTier")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let eligible = opt
        .get("programmaticEligibleTools")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut body_updates = Map::new();
    body_updates.insert(
        "_programmatic_tool_calling".into(),
        Value::String(prog_calling),
    );
    body_updates.insert(
        "_programmatic_stage".into(),
        opt.get("programmaticStage").cloned().unwrap_or(Value::Null),
    );
    body_updates.insert("_programmatic_tier".into(), Value::String(tier.clone()));
    body_updates.insert(
        "_programmatic_eligible_tools".into(),
        Value::Array(eligible.clone()),
    );
    body_updates.insert(
        "_programmatic_exposure".into(),
        Value::String(exposure.into()),
    );
    body_updates.insert(
        "_multi_agent_mode".into(),
        opt.get("multiAgent").cloned().unwrap_or(Value::Null),
    );
    if delegate {
        body_updates.insert("_force_local_multi_agent".into(), Value::Bool(true));
    }
    body_updates.insert(
        "_multi_agent_stage".into(),
        opt.get("multiAgentStage").cloned().unwrap_or(Value::Null),
    );
    body_updates.insert(
        "_tool_orchestration_policy_version".into(),
        opt.get("policyVersion").cloned().unwrap_or(Value::Null),
    );
    body_updates.insert(
        "_tool_orchestration_composition".into(),
        opt.get("compositionMode").cloned().unwrap_or(Value::Null),
    );

    let ptc_local = if prog_active {
        json!({ "tier": tier, "eligible": eligible })
    } else {
        Value::Null
    };

    let mut history = payload
        .get("decision_history")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let existing_idx = history
        .iter()
        .rposition(|row| row.get("round").and_then(Value::as_i64) == Some(round_num));
    let sink_index = if let Some(idx) = existing_idx {
        idx
    } else {
        history.push(Value::Object(opt.clone()));
        history.len() - 1
    };
    let trim = history.len().saturating_sub(64);
    if trim > 0 {
        history.drain(0..trim);
    }
    let adjusted_sink_index = sink_index.saturating_sub(trim);

    json!({
        "optimization": Value::Object(opt),
        "body_updates": Value::Object(body_updates),
        "ptc_local": ptc_local,
        "decision_history": history,
        "sink_index": adjusted_sink_index,
    })
}

// ── _cache_round_accounting.py ─────────────────────────────────────────────

pub fn extract_codex_cache_break(payload: &Value) -> Value {
    let Some(cc) = payload.get("codex_cache").and_then(Value::as_object) else {
        return Value::Null;
    };
    let status = cc.get("status").and_then(Value::as_str).unwrap_or("");
    if !matches!(
        status,
        "implicit_breakpoint_fallback" | "upstream_cache_miss"
    ) {
        return Value::Null;
    }
    let mut inner = Map::new();
    for key in [
        "status",
        "cached_tokens",
        "previous_cached_tokens",
        "max_cached_tokens",
        "drop_tokens",
        "wire_append_only",
    ] {
        inner.insert(key.into(), cc.get(key).cloned().unwrap_or(Value::Null));
    }
    json!({ "codex_cache": Value::Object(inner) })
}

pub fn validate_cache_fact_candidate(payload: &Value) -> Result<i64, RpcError> {
    let kind = payload.get("kind").and_then(Value::as_str).unwrap_or("");
    let maximum = payload
        .get("maximum")
        .and_then(Value::as_i64)
        .unwrap_or(i64::MAX);
    let value = payload.get("value").and_then(Value::as_i64);
    match kind {
        "hwm" => {
            let Some(b) = value.filter(|&v| v > 0 && v <= maximum) else {
                return Err(RpcError::value("cache-prefix HWM candidate is invalid"));
            };
            let current = payload.get("current").and_then(Value::as_i64).unwrap_or(0);
            Ok(current.max(b))
        }
        "last_turn_read" => {
            let Some(cr) = value.filter(|&v| v >= 0 && v <= maximum) else {
                return Err(RpcError::value("last-turn cache-read candidate is invalid"));
            };
            Ok(cr)
        }
        _ => Err(RpcError::value("invalid cache fact kind")),
    }
}
