//! Wave 2 pure-Rust manager domain operations for `_persist.py`, `_registry.py`,
//! `_events.py`, `_maintenance.py`, `_stream.py`, `_floor_retry_stream.py`, and
//! `_delta_coalescer.py`.

use serde_json::{json, Map, Value};
use std::collections::HashMap;

use crate::error::RpcError;
use crate::manager::public_tool_nudge_evidence;

fn s(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(st)) => st.clone(),
        Some(Value::Null) | None => String::new(),
        Some(Value::Bool(b)) => {
            if *b {
                "True".to_string()
            } else {
                "False".to_string()
            }
        }
        Some(other) => other.to_string(),
    }
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0) != 0.0,
        Some(Value::String(st)) => !st.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

fn is_strict_int(v: Option<&Value>) -> Option<i64> {
    match v {
        Some(Value::Number(n)) => n.as_i64(),
        _ => None,
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

// ── _persist.py: build_result_meta & checkpoint payload/response ────────────

pub fn build_result_meta_base(fields: &Value) -> Value {
    let mut meta = Map::new();
    let content_epoch = fields
        .get("contentEpoch")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    meta.insert("contentEpoch".to_string(), json!(content_epoch));

    if let Some(worker_key) = fields.get("workerExitKey").and_then(Value::as_str) {
        if let Some(exit_val) = fields.get("workerExit").filter(|v| truthy(Some(v))) {
            meta.insert(worker_key.to_string(), exit_val.clone());
        }
    }
    if truthy(fields.get("isConversationAttempt")) {
        meta.insert("turnId".to_string(), Value::String(s(fields.get("turnId"))));
        meta.insert(
            "attemptId".to_string(),
            Value::String(s(fields.get("attemptId"))),
        );
    }

    const DIRECT_FIELDS: &[(&str, &str)] = &[
        ("finishReason", "finishReason"),
        ("streamState", "streamState"),
        ("usage", "usage"),
        ("preset", "preset"),
        ("toolSummary", "toolSummary"),
        ("eventDelivery", "eventDelivery"),
        ("taskId", "taskId"),
        ("model", "model"),
        ("provider_id", "provider_id"),
        ("thinkingDepth", "thinkingDepth"),
        ("affinityKey", "affinityKey"),
        ("_responsesItems", "_responsesItems"),
        ("_anthropicContentBlocks", "_anthropicContentBlocks"),
        ("programRuns", "programRuns"),
        ("toolOrchestrationDecisions", "toolOrchestrationDecisions"),
        ("todoState", "todoState"),
        ("waitingOn", "waitingOn"),
        ("apiRounds", "apiRounds"),
        ("compactionUsage", "compactionUsage"),
        ("modifiedFiles", "modifiedFiles"),
        ("modifiedFileList", "modifiedFileList"),
        ("flowTrace", "flowTrace"),
        ("flowLabel", "flowLabel"),
    ];
    for &(src, dst) in DIRECT_FIELDS {
        if let Some(v) = fields.get(src).filter(|v| truthy(Some(v))) {
            meta.insert(dst.to_string(), v.clone());
        }
    }
    if let Some(v) = fields.get("_abort_reason").filter(|v| truthy(Some(v))) {
        meta.insert("_abort_reason".to_string(), Value::String(s(Some(v))));
    }
    if let Some(fb) = fields.get("fallbackModel").filter(|v| truthy(Some(v))) {
        meta.insert("fallbackModel".to_string(), fb.clone());
        meta.insert(
            "fallbackFrom".to_string(),
            fields
                .get("fallbackFrom")
                .cloned()
                .unwrap_or_else(|| Value::String(String::new())),
        );
        if let Some(v) = fields.get("fallbackReason").filter(|v| truthy(Some(v))) {
            meta.insert("fallbackReason".to_string(), v.clone());
        }
        if let Some(v) = fields.get("fallbackKind").filter(|v| truthy(Some(v))) {
            meta.insert("fallbackKind".to_string(), v.clone());
        }
    }
    if let Some(rs) = fields.get("routeSnapshot").filter(|v| v.is_object()) {
        meta.insert("routeSnapshot".to_string(), rs.clone());
    }
    if truthy(fields.get("reconnectable")) {
        meta.insert("reconnectable".to_string(), Value::Bool(true));
    }
    if let Some(uid) = fields.get("userId") {
        let non_empty = match uid {
            Value::Null => false,
            Value::String(st) => !st.is_empty(),
            _ => true,
        };
        if non_empty {
            meta.insert("userId".to_string(), Value::String(s(Some(uid))));
        }
    }
    if let Some(ce) = fields.get("costExperiment").filter(|v| truthy(Some(v))) {
        meta.insert("costExperiment".to_string(), ce.clone());
    }
    for (src, dst) in [
        ("programmaticAdoptionNudges", "programmaticAdoptionNudges"),
        ("toolRoundTripNudges", "toolRoundTripNudges"),
    ] {
        if let Some(raw) = fields.get(src) {
            let pub_nudges = public_tool_nudge_evidence(raw);
            if !pub_nudges.is_empty() {
                meta.insert(dst.to_string(), Value::Array(pub_nudges));
            }
        }
    }
    if let Some(Value::Bool(b)) = fields.get("usageComplete") {
        meta.insert("usageComplete".to_string(), Value::Bool(*b));
    }
    if fields.get("nativePricingRequired") == Some(&Value::Bool(true)) {
        meta.insert("nativePricingRequired".to_string(), Value::Bool(true));
        if let Some(extra) = fields.get("nativeTerminalMeta").and_then(Value::as_object) {
            for (k, v) in extra {
                meta.insert(k.clone(), v.clone());
            }
        }
    }
    if let Some(hist) = fields
        .get("promptAdmissionHistory")
        .and_then(Value::as_array)
    {
        if !hist.is_empty() {
            let start = hist.len().saturating_sub(8);
            meta.insert(
                "promptAdmission".to_string(),
                Value::Array(hist[start..].to_vec()),
            );
        }
    }
    if truthy(fields.get("modifiedFilesTruncated")) {
        meta.insert("modifiedFilesTruncated".to_string(), Value::Bool(true));
    }
    if truthy(fields.get("flowMode")) {
        meta.insert("flowMode".to_string(), Value::Bool(true));
        meta.insert(
            "flowPhase".to_string(),
            fields
                .get("flowPhase")
                .cloned()
                .unwrap_or_else(|| Value::String("working".to_string())),
        );
        meta.insert(
            "flowIteration".to_string(),
            fields.get("flowIteration").cloned().unwrap_or(json!(0)),
        );
        meta.insert(
            "flowProjection".to_string(),
            fields
                .get("flowProjection")
                .cloned()
                .unwrap_or_else(|| Value::String("flow".to_string())),
        );
        if let Some(cur) = fields.get("flowCurrentTurn").and_then(Value::as_object) {
            for key in ["turnRole", "emits", "vuMsgId", "autopilotRunId"] {
                if let Some(v) = cur.get(key) {
                    meta.insert(key.to_string(), v.clone());
                }
            }
        }
        if let Some(v) = fields.get("flowStopReason").filter(|v| truthy(Some(v))) {
            meta.insert("flowStopReason".to_string(), v.clone());
        }
    }
    Value::Object(meta)
}

pub fn prepare_checkpoint_state(payload: &Value) -> Result<Value, RpcError> {
    let status = s(payload.get("status"));
    if let Some(budget) = payload
        .get("admission_budget_seconds")
        .filter(|v| !v.is_null())
    {
        let valid_num = match budget {
            Value::Number(n) => n.as_f64().is_some_and(|f| f.is_finite() && f > 0.0),
            _ => false,
        };
        if status != "pending" || !valid_num {
            return Err(RpcError::value_error(
                "admission checkpoint budget must be finite, positive and pending-only",
            ));
        }
    }
    let parent_required = truthy(payload.get("parent_required"));
    let is_child = truthy(payload.get("is_child"));
    let is_terminal = truthy(payload.get("is_terminal"));
    let max_fact = payload
        .get("cache_fact_maximum")
        .and_then(Value::as_i64)
        .unwrap_or(i64::MAX);

    let check_candidate = |val: Option<&Value>, min: i64| -> Option<i64> {
        if !parent_required || is_child {
            return None;
        }
        let n = is_strict_int(val)?;
        if n >= min && n <= max_fact {
            Some(n)
        } else {
            None
        }
    };
    let hwm = check_candidate(payload.get("raw_hwm"), 1);
    let last_read = if is_terminal {
        check_candidate(payload.get("raw_last_read"), 0)
    } else {
        None
    };
    let has_baseline =
        last_read.is_some() && payload.get("raw_baseline").is_some_and(Value::is_object);

    let guard_contract = s(payload.get("guard_contract"));
    let expected_guard = s(payload.get("expected_guard_contract"));
    let known_version = is_strict_int(payload.get("known_version"));
    let guarded = guard_contract == expected_guard && known_version.is_some_and(|v| v >= 0);

    let admission_checkpoint = payload
        .get("admission_budget_seconds")
        .is_some_and(|v| !v.is_null());
    let nonterminal_checkpoint = matches!(status.as_str(), "pending" | "running");
    let best_effort_checkpoint = nonterminal_checkpoint && !admission_checkpoint;
    let running_checkpoint = status == "running";
    let maximum_attempts = if best_effort_checkpoint { 2 } else { 5 };
    let command_options = if running_checkpoint {
        json!({"priority": "maintenance"})
    } else {
        json!({})
    };

    Ok(json!({
        "cache_prefix_hwm_candidate": hwm,
        "last_turn_cache_read_candidate": last_read,
        "has_cache_baseline": has_baseline,
        "cache_settings_requested": hwm.is_some() || last_read.is_some(),
        "guarded": guarded,
        "expected_version": known_version.unwrap_or(0),
        "admission_checkpoint": admission_checkpoint,
        "nonterminal_checkpoint": nonterminal_checkpoint,
        "best_effort_checkpoint": best_effort_checkpoint,
        "running_checkpoint": running_checkpoint,
        "maximum_attempts": maximum_attempts,
        "command_options": command_options,
    }))
}

pub fn parse_checkpoint_response(payload: &Value) -> Value {
    let result = payload.get("result").unwrap_or(&Value::Null);
    let Some(res) = result.as_object() else {
        return json!({
            "valid_version": false,
            "guard_confirmed": false,
            "owned_false": false,
            "cache_settings_committed": false,
            "authoritative_hwm": Value::Null,
            "authoritative_last_read": Value::Null,
            "has_authoritative_baseline": false,
        });
    };
    let expected_guard = s(payload.get("expected_guard_contract"));
    let expected_cache_contract = s(payload.get("expected_cache_contract"));
    let cache_settings_requested = truthy(payload.get("cache_settings_requested"));
    let hwm_field = s(payload.get("hwm_field"));
    let last_read_field = s(payload.get("last_read_field"));
    let baseline_field = s(payload.get("baseline_field"));
    let max_fact = payload
        .get("cache_fact_maximum")
        .and_then(Value::as_i64)
        .unwrap_or(i64::MAX);

    let result_version = is_strict_int(res.get("version")).filter(|&v| v >= 0);
    let valid_version = result_version.is_some();
    let guard_confirmed = res.get("guard_contract").and_then(Value::as_str)
        == Some(expected_guard.as_str())
        && res.get("owned").is_some_and(Value::is_boolean)
        && valid_version;
    let owned_false = guard_confirmed && res.get("owned") == Some(&Value::Bool(false));
    let cache_settings_committed = guard_confirmed
        && !owned_false
        && cache_settings_requested
        && res.get("cache_settings_contract").and_then(Value::as_str)
            == Some(expected_cache_contract.as_str())
        && res.get("cache_settings_committed") == Some(&Value::Bool(true));

    let authoritative_hwm = is_strict_int(res.get(&hwm_field)).filter(|&v| v > 0 && v <= max_fact);
    let authoritative_last_read =
        is_strict_int(res.get(&last_read_field)).filter(|&v| v >= 0 && v <= max_fact);
    let has_authoritative_baseline = res.get(&baseline_field).is_some_and(Value::is_object);

    json!({
        "valid_version": valid_version,
        "result_version": result_version,
        "guard_confirmed": guard_confirmed,
        "owned_false": owned_false,
        "cache_settings_committed": cache_settings_committed,
        "authoritative_hwm": authoritative_hwm,
        "authoritative_last_read": authoritative_last_read,
        "has_authoritative_baseline": has_authoritative_baseline,
    })
}

// ── _registry.py: route policy validation & active task projection ──────────

pub fn validate_route_policy_spec(config: &Value, messages: &[Value]) -> Result<Value, RpcError> {
    let mut routing = config
        .get("routing")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if let Some(pref) = config
        .get("preferredProviderId")
        .filter(|v| truthy(Some(v)))
    {
        if !truthy(routing.get("preferred_provider_id")) {
            routing.insert(
                "preferred_provider_id".to_string(),
                Value::String(s(Some(pref))),
            );
        }
    }
    let mut required_caps = vec!["text".to_string()];
    let thinking_depth = config.get("thinkingDepth");
    let has_thinking = match thinking_depth {
        None | Some(Value::Null) => false,
        Some(Value::String(st)) => !st.is_empty() && st != "off",
        _ => true,
    };
    if has_thinking {
        required_caps.push("thinking".to_string());
    }
    let has_vision = messages.iter().any(|msg| {
        msg.get("content")
            .and_then(Value::as_array)
            .is_some_and(|blocks| {
                blocks.iter().any(|b| {
                    matches!(
                        b.get("type").and_then(Value::as_str),
                        Some("image" | "image_url")
                    )
                })
            })
    });
    if has_vision {
        required_caps.push("vision".to_string());
    }

    let req_ctx_val = routing.get("required_context");
    let required_context = match req_ctx_val {
        None | Some(Value::Null) => 1i64,
        Some(Value::Number(n)) => {
            let Some(i) = n.as_i64() else {
                return Err(RpcError::value_error(
                    "routing.required_context must be a positive integer",
                ));
            };
            if i == 0 {
                1
            } else if i < 1 {
                return Err(RpcError::value_error(
                    "routing.required_context must be a positive integer",
                ));
            } else {
                i
            }
        }
        Some(Value::Bool(false)) => 1,
        Some(Value::String(st)) if st.is_empty() => 1,
        _ => {
            return Err(RpcError::value_error(
                "routing.required_context must be a positive integer",
            ));
        }
    };

    let price_budget_val = routing.get("price_budget");
    let price_budget = match price_budget_val {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(m)) => m.clone(),
        Some(v) if !truthy(Some(v)) => Map::new(),
        _ => {
            return Err(RpcError::value_error(
                "routing.price_budget must be an object",
            ));
        }
    };
    let parse_price = |name: &str| -> Result<Option<f64>, RpcError> {
        match price_budget.get(name) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::Number(n)) => {
                let f = n.as_f64().unwrap_or(-1.0);
                if f < 0.0 {
                    Err(RpcError::value_error(format!(
                        "routing.price_budget.{name} must be non-negative"
                    )))
                } else {
                    Ok(Some(f))
                }
            }
            _ => Err(RpcError::value_error(format!(
                "routing.price_budget.{name} must be non-negative"
            ))),
        }
    };
    let max_input = parse_price("max_input")?;
    let max_output = parse_price("max_output")?;
    let currency = {
        let c = s(price_budget.get("currency"));
        if c.is_empty() {
            "USD".to_string()
        } else {
            c
        }
    };
    let cache_affinity = s(routing.get("cache_affinity_connection_id"));
    Ok(json!({
        "routing": Value::Object(routing),
        "required_capabilities": required_caps,
        "required_context": required_context,
        "max_input_price": max_input,
        "max_output_price": max_output,
        "price_currency": currency,
        "cache_affinity_connection_id": cache_affinity,
    }))
}

pub fn project_running_tasks(
    durable_rows: &[Value],
    local_rows: &[Value],
    protected_steps: &[Value],
    exclude_conv_id: &str,
    now: f64,
) -> Value {
    let mut order: Vec<String> = Vec::new();
    let mut by_key: HashMap<String, (f64, Value)> = HashMap::new();
    let round1 = |x: f64| (x * 10.0).round() / 10.0;

    for row in durable_rows {
        let conv = s(row.get("conversationId"));
        if !exclude_conv_id.is_empty() && conv == exclude_conv_id {
            continue;
        }
        let task_id = s(row.get("taskId"));
        let created = row
            .get("createdAtMs")
            .and_then(Value::as_f64)
            .unwrap_or(0.0)
            / 1000.0;
        let uid = s(row.get("userId"));
        let key = if conv.is_empty() {
            format!("{uid}\x00\x00task:{task_id}")
        } else {
            format!("{uid}\x00{conv}")
        };
        let entry = json!({
            "taskId": task_id,
            "convId": conv,
            "elapsed": round1(now - created),
        });
        match by_key.get_mut(&key) {
            None => {
                order.push(key.clone());
                by_key.insert(key, (created, entry));
            }
            Some(prior) if created < prior.0 => {
                *prior = (created, entry);
            }
            _ => {}
        }
    }

    for row in local_rows {
        let conv = s(row.get("convId"));
        if !exclude_conv_id.is_empty() && conv == exclude_conv_id {
            continue;
        }
        let tid = s(row.get("taskId"));
        let created = row.get("created_at").and_then(Value::as_f64).unwrap_or(now);
        let uid = s(row.get("userId"));
        let key = if conv.is_empty() {
            format!("{uid}\x00\x00task:{tid}")
        } else {
            format!("{uid}\x00{conv}")
        };
        let mut entry = Map::new();
        entry.insert("taskId".to_string(), Value::String(tid));
        entry.insert("convId".to_string(), Value::String(conv));
        entry.insert("elapsed".to_string(), json!(round1(now - created)));
        let waiting = row.get("waitingFor").filter(|v| truthy(Some(v))).cloned();
        if let Some(w) = waiting.clone() {
            entry.insert("waitingFor".to_string(), w);
        }
        let entry_val = Value::Object(entry);
        match by_key.get_mut(&key) {
            None => {
                order.push(key.clone());
                by_key.insert(key, (created, entry_val));
            }
            Some(prior) if created < prior.0 => {
                *prior = (created, entry_val);
            }
            Some(prior) => {
                if let Some(w) = waiting {
                    if let Some(obj) = prior.1.as_object_mut() {
                        obj.insert("waitingFor".to_string(), w);
                    }
                }
            }
        }
    }

    for step in protected_steps {
        let id = s(step.get("id"));
        let started = step.get("startedAt").and_then(Value::as_f64).unwrap_or(now);
        let key = format!("protected-step\x00{id}");
        let entry = json!({
            "taskId": format!("protected-step:{id}"),
            "convId": "",
            "elapsed": round1(now - started),
            "protectedStep": step.get("kind").cloned().unwrap_or(Value::Null),
            "marker": step.get("path").cloned().unwrap_or(Value::Null),
        });
        if !by_key.contains_key(&key) {
            order.push(key.clone());
        }
        by_key.insert(key, (started, entry));
    }

    Value::Array(
        order
            .into_iter()
            .filter_map(|k| by_key.remove(&k).map(|(_, v)| v))
            .collect(),
    )
}

pub fn project_running_conversation_tasks(
    durable_rows: &[Value],
    local_rows: &[Value],
    now: f64,
) -> Value {
    let mut chosen: HashMap<String, (f64, String)> = HashMap::new();
    for row in durable_rows {
        let conv = s(row.get("conversationId"));
        if row.get("status").and_then(Value::as_str) == Some("running") && !conv.is_empty() {
            let created = row
                .get("createdAtMs")
                .and_then(Value::as_f64)
                .unwrap_or(0.0)
                / 1000.0;
            let tid = s(row.get("taskId"));
            if chosen.get(&conv).is_none_or(|p| created < p.0) {
                chosen.insert(conv, (created, tid));
            }
        }
    }
    for row in local_rows {
        let conv = s(row.get("convId"));
        if conv.is_empty() {
            continue;
        }
        let created = row.get("created_at").and_then(Value::as_f64).unwrap_or(now);
        let tid = s(row.get("taskId"));
        if chosen.get(&conv).is_none_or(|p| created < p.0) {
            chosen.insert(conv, (created, tid));
        }
    }
    let mut out = Map::new();
    for (conv, (_, tid)) in chosen {
        out.insert(conv, Value::String(tid));
    }
    Value::Object(out)
}

// ── _events.py / _maintenance.py / _stream.py / _floor_retry / _coalescer ──

pub fn begin_live_text_paragraph(content: &str, thinking: &str) -> Value {
    let sep_for = |text: &str| -> Option<&'static str> {
        if text.is_empty() || text.ends_with("\n\n") {
            None
        } else if text.ends_with('\n') {
            Some("\n")
        } else {
            Some("\n\n")
        }
    };
    let mut appended = Map::new();
    if let Some(sep) = sep_for(content) {
        appended.insert("content".to_string(), Value::String(sep.to_string()));
    }
    if let Some(sep) = sep_for(thinking) {
        appended.insert("thinking".to_string(), Value::String(sep.to_string()));
    }
    Value::Object(appended)
}

pub fn reconcile_readopt_seq(
    has_retained: bool,
    retained_last_seq: Option<i64>,
    seeded: i64,
) -> Value {
    let mut clear_retained = false;
    let mut retained_next = -1i64;
    if has_retained {
        retained_next = retained_last_seq.map(|v| v + 1).unwrap_or(-1);
        if retained_next < seeded {
            clear_retained = true;
        }
    }
    let next_seq = if !has_retained || clear_retained {
        seeded
    } else {
        seeded.max(retained_last_seq.map(|v| v + 1).unwrap_or(seeded))
    };
    json!({
        "clear_retained": clear_retained,
        "retained_next": retained_next,
        "set_base_seq": !has_retained || clear_retained,
        "next_seq": next_seq,
    })
}

pub fn select_evictable_task_ids(tasks: &[Value], now: f64, ttl: f64, ignore_ttl: bool) -> Value {
    const TERMINAL: &[&str] = &["done", "error", "aborted", "interrupted"];
    let mut ids = Vec::new();
    for t in tasks {
        let status = s(t.get("status"));
        if !TERMINAL.contains(&status.as_str())
            || truthy(t.get("_finalize_started_at"))
            || truthy(t.get("_terminalPersistencePending"))
        {
            continue;
        }
        if !ignore_ttl {
            let ref_t = t
                .get("finished_at")
                .and_then(Value::as_f64)
                .filter(|&v| v != 0.0)
                .unwrap_or_else(|| t.get("created_at").and_then(Value::as_f64).unwrap_or(0.0));
            if now - ref_t <= ttl {
                continue;
            }
        }
        ids.push(Value::String(s(t.get("id"))));
    }
    Value::Array(ids)
}

pub fn build_schema_rejected_fields(
    diagnostic: &Value,
    model: &str,
    parent_span_id: &str,
    round_num: Option<i64>,
) -> Value {
    let tool_name = {
        let raw = s(diagnostic.get("toolName"));
        if raw.is_empty() {
            "unknown tool".to_string()
        } else {
            truncate_chars(&raw, 160)
        }
    };
    let stage = {
        let raw = s(diagnostic.get("stage"));
        if raw.is_empty() {
            "wire_preflight".to_string()
        } else {
            truncate_chars(&raw, 80)
        }
    };
    let reason_code = {
        let raw = s(diagnostic.get("reasonCode"));
        if raw.is_empty() {
            "invalid_schema".to_string()
        } else {
            truncate_chars(&raw, 160)
        }
    };
    let detail_raw = s(diagnostic.get("detail"));
    let detail = truncate_chars(
        &detail_raw.split_whitespace().collect::<Vec<_>>().join(" "),
        400,
    );
    let model_label = if model.is_empty() {
        "?".to_string()
    } else {
        truncate_chars(model, 160)
    };
    let mut fields = Map::new();
    fields.insert("toolName".to_string(), Value::String(tool_name));
    fields.insert("stage".to_string(), Value::String(stage));
    fields.insert("reasonCode".to_string(), Value::String(reason_code));
    fields.insert("detail".to_string(), Value::String(detail));
    fields.insert("action".to_string(), Value::String("omitted".to_string()));
    fields.insert("model".to_string(), Value::String(model_label));
    fields.insert(
        "parentSpanId".to_string(),
        Value::String(parent_span_id.to_string()),
    );
    if let Some(rn) = round_num {
        fields.insert("roundNum".to_string(), json!(rn));
    }
    Value::Object(fields)
}

pub fn build_floor_discarded_billing(model: &str, usage: &Value, tag: &str, suffix: &str) -> Value {
    let Some(obj) = usage.as_object() else {
        return Value::Null;
    };
    let mut clean = Map::new();
    for (k, v) in obj {
        if k != "_extra_billing_rounds" {
            clean.insert(k.clone(), v.clone());
        }
    }
    let full_tag = if tag.is_empty() {
        format!("FLOOR-DISCARDED-{suffix}")
    } else {
        format!("{tag}-FLOOR-DISCARDED-{suffix}")
    };
    json!({
        "model": model,
        "usage": Value::Object(clean),
        "tag": full_tag,
    })
}

pub fn compute_coalescer_max_chars(
    event_max_bytes: i64,
    batch_max_wire_bytes: i64,
    headroom_bytes: i64,
) -> i64 {
    let frame_bytes = event_max_bytes.min((batch_max_wire_bytes - headroom_bytes).max(1));
    (frame_bytes / 6).max(1)
}

// ── RPC entry points ────────────────────────────────────────────────────────

fn is_usage_transient_key(key: &str) -> bool {
    matches!(key, "_wire_fp" | "_wire_static" | "_wire_routing") || key.starts_with("_wire_")
}

pub fn sanitize_usage_for_persist(usage: &Value) -> Value {
    let Some(obj) = usage.as_object() else {
        return usage.clone();
    };
    let mut clean = Map::new();
    for (k, v) in obj {
        if !is_usage_transient_key(k) {
            clean.insert(k.clone(), v.clone());
        }
    }
    Value::Object(clean)
}

pub fn sanitize_api_rounds_for_persist(api_rounds: &Value) -> Value {
    let Some(arr) = api_rounds.as_array() else {
        return api_rounds.clone();
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        if let Some(obj) = item.as_object() {
            if let Some(u) = obj.get("usage").filter(|v| v.is_object()) {
                let mut cloned = obj.clone();
                cloned.insert("usage".to_string(), sanitize_usage_for_persist(u));
                out.push(Value::Object(cloned));
                continue;
            }
        }
        out.push(item.clone());
    }
    Value::Array(out)
}

pub fn extract_result_meta_fields_from_task(payload: &Value) -> Value {
    let task = payload.get("task").unwrap_or(&Value::Null);
    let t = |k: &str| task.get(k);
    let mut f = Map::new();
    let content_epoch = t("_contentEpoch").and_then(Value::as_i64).unwrap_or(0);
    f.insert("contentEpoch".to_string(), json!(content_epoch));
    if let Some(v) = payload.get("worker_exit_key") {
        f.insert("workerExitKey".to_string(), v.clone());
    }
    if let Some(v) = payload.get("worker_exit") {
        f.insert("workerExit".to_string(), v.clone());
    } else if let Some(v) = t("_conversationWorkerExit").filter(|v| truthy(Some(v))) {
        f.insert("workerExit".to_string(), v.clone());
    }
    f.insert(
        "isConversationAttempt".to_string(),
        Value::Bool(truthy(payload.get("is_conversation_attempt"))),
    );
    f.insert("turnId".to_string(), Value::String(s(t("_turnId"))));
    f.insert("attemptId".to_string(), Value::String(s(t("_attemptId"))));
    for (dst, src) in [
        ("finishReason", "finishReason"),
        ("streamState", "streamState"),
        ("_abort_reason", "_abort_reason"),
        ("preset", "preset"),
        ("toolSummary", "toolSummary"),
        ("fallbackModel", "_fallback_model"),
        ("fallbackReason", "_fallback_reason"),
        ("fallbackKind", "_fallback_kind"),
        ("taskId", "id"),
        ("model", "model"),
        ("provider_id", "provider_id"),
        ("thinkingDepth", "thinkingDepth"),
        ("affinityKey", "_affinityKey"),
        ("userId", "_userId"),
        ("_responsesItems", "_responsesItems"),
        ("_anthropicContentBlocks", "_anthropicContentBlocks"),
        ("programRuns", "programRuns"),
        ("programmaticAdoptionNudges", "_programmaticAdoptionNudges"),
        ("toolRoundTripNudges", "_toolRoundTripNudges"),
        ("waitingOn", "_waiting_on"),
        ("compactionUsage", "compactionUsage"),
        ("modifiedFiles", "modifiedFiles"),
        ("modifiedFileList", "modifiedFileList"),
        ("flowTrace", "_flow_trace"),
        ("flowLabel", "_flow_label"),
        ("flowStopReason", "_flow_stop_reason"),
    ] {
        if let Some(v) = t(src) {
            f.insert(dst.to_string(), v.clone());
        }
    }
    if let Some(u) = payload.get("sanitized_usage").filter(|v| !v.is_null()) {
        f.insert("usage".to_string(), u.clone());
    } else if let Some(u) = t("usage").filter(|v| truthy(Some(v))) {
        f.insert("usage".to_string(), sanitize_usage_for_persist(u));
    }
    f.insert(
        "fallbackFrom".to_string(),
        t("_fallback_from")
            .cloned()
            .unwrap_or_else(|| Value::String(String::new())),
    );
    if let Some(ed) = t("_eventDeliveryReceipt").filter(|v| truthy(Some(v))) {
        f.insert("eventDelivery".to_string(), ed.clone());
    }
    if let Some(rs) = t("_route_snapshot").filter(|v| v.is_object()) {
        f.insert("routeSnapshot".to_string(), rs.clone());
    }
    f.insert(
        "reconnectable".to_string(),
        Value::Bool(truthy(t("_reconnectable"))),
    );
    let cost_exp = t("costExperiment")
        .filter(|v| truthy(Some(v)))
        .or_else(|| t("_costExperiment").filter(|v| truthy(Some(v))));
    if let Some(ce) = cost_exp {
        f.insert("costExperiment".to_string(), ce.clone());
    }
    if let Some(v) = payload.get("orch_decisions").filter(|v| !v.is_null()) {
        f.insert("toolOrchestrationDecisions".to_string(), v.clone());
    }
    if let Some(v) = payload.get("todo_state").filter(|v| !v.is_null()) {
        f.insert("todoState".to_string(), v.clone());
    }
    if let Some(ar) = payload.get("sanitized_api_rounds").filter(|v| !v.is_null()) {
        f.insert("apiRounds".to_string(), ar.clone());
    } else if let Some(ar) = t("apiRounds").filter(|v| truthy(Some(v))) {
        f.insert("apiRounds".to_string(), sanitize_api_rounds_for_persist(ar));
    }
    if let Some(Value::Bool(b)) = t("_executionActualsComplete") {
        f.insert("usageComplete".to_string(), Value::Bool(*b));
    }
    f.insert(
        "nativePricingRequired".to_string(),
        Value::Bool(t("_nativePricingRequired") == Some(&Value::Bool(true))),
    );
    if let Some(v) = payload.get("native_terminal_meta").filter(|v| !v.is_null()) {
        f.insert("nativeTerminalMeta".to_string(), v.clone());
    }
    if let Some(hist) = t("_promptAdmissionHistory").filter(|v| truthy(Some(v))) {
        f.insert("promptAdmissionHistory".to_string(), hist.clone());
    }
    f.insert(
        "modifiedFilesTruncated".to_string(),
        Value::Bool(truthy(t("modifiedFilesTruncated"))),
    );
    f.insert("flowMode".to_string(), Value::Bool(truthy(t("flow_mode"))));
    f.insert(
        "flowPhase".to_string(),
        t("_flow_phase")
            .cloned()
            .unwrap_or_else(|| Value::String("working".to_string())),
    );
    f.insert(
        "flowIteration".to_string(),
        t("_flow_iteration").cloned().unwrap_or(json!(0)),
    );
    f.insert(
        "flowProjection".to_string(),
        t("_flow_projection")
            .cloned()
            .unwrap_or_else(|| Value::String("flow".to_string())),
    );
    if let Some(cur) = t("_flow_current_turn").filter(|v| v.is_object()) {
        f.insert("flowCurrentTurn".to_string(), cur.clone());
    }
    Value::Object(f)
}

pub fn rpc_build_result_meta_base(payload: &Value) -> Result<Value, RpcError> {
    if payload.get("fields").is_some_and(Value::is_object) {
        return Ok(build_result_meta_base(
            payload.get("fields").unwrap_or(&Value::Null),
        ));
    }
    if payload.get("task").is_some_and(Value::is_object) {
        let extracted = extract_result_meta_fields_from_task(payload);
        return Ok(build_result_meta_base(&extracted));
    }
    Ok(build_result_meta_base(
        payload.get("fields").unwrap_or(&Value::Null),
    ))
}

pub fn rpc_prepare_checkpoint_state(payload: &Value) -> Result<Value, RpcError> {
    prepare_checkpoint_state(payload)
}

pub fn rpc_parse_checkpoint_response(payload: &Value) -> Result<Value, RpcError> {
    Ok(parse_checkpoint_response(payload))
}

pub fn rpc_validate_route_policy_spec(payload: &Value) -> Result<Value, RpcError> {
    let messages = payload
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    validate_route_policy_spec(payload.get("config").unwrap_or(&Value::Null), &messages)
}

pub fn rpc_project_running_tasks(payload: &Value) -> Result<Value, RpcError> {
    let durable = payload
        .get("durable_rows")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let local = payload
        .get("local_rows")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let steps = payload
        .get("protected_steps")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Ok(project_running_tasks(
        &durable,
        &local,
        &steps,
        &s(payload.get("exclude_conv_id")),
        payload.get("now").and_then(Value::as_f64).unwrap_or(0.0),
    ))
}

pub fn rpc_project_running_conversation_tasks(payload: &Value) -> Result<Value, RpcError> {
    let durable = payload
        .get("durable_rows")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let local = payload
        .get("local_rows")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Ok(project_running_conversation_tasks(
        &durable,
        &local,
        payload.get("now").and_then(Value::as_f64).unwrap_or(0.0),
    ))
}

pub fn rpc_begin_live_text_paragraph(payload: &Value) -> Result<Value, RpcError> {
    Ok(begin_live_text_paragraph(
        &s(payload.get("content")),
        &s(payload.get("thinking")),
    ))
}

pub fn rpc_reconcile_readopt_seq(payload: &Value) -> Result<Value, RpcError> {
    Ok(reconcile_readopt_seq(
        truthy(payload.get("has_retained")),
        is_strict_int(payload.get("retained_last_seq")),
        payload.get("seeded").and_then(Value::as_i64).unwrap_or(0),
    ))
}

pub fn rpc_select_evictable_task_ids(payload: &Value) -> Result<Value, RpcError> {
    let tasks = payload
        .get("tasks")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Ok(select_evictable_task_ids(
        &tasks,
        payload.get("now").and_then(Value::as_f64).unwrap_or(0.0),
        payload.get("ttl").and_then(Value::as_f64).unwrap_or(0.0),
        truthy(payload.get("ignore_ttl")),
    ))
}

pub fn rpc_build_schema_rejected_fields(payload: &Value) -> Result<Value, RpcError> {
    Ok(build_schema_rejected_fields(
        payload.get("diagnostic").unwrap_or(&Value::Null),
        &s(payload.get("model")),
        &s(payload.get("parent_span_id")),
        is_strict_int(payload.get("round_num")),
    ))
}

pub fn rpc_build_floor_discarded_billing(payload: &Value) -> Result<Value, RpcError> {
    Ok(build_floor_discarded_billing(
        &s(payload.get("model")),
        payload.get("usage").unwrap_or(&Value::Null),
        &s(payload.get("tag")),
        &s(payload.get("suffix")),
    ))
}

pub fn rpc_compute_coalescer_max_chars(payload: &Value) -> Result<Value, RpcError> {
    Ok(json!(compute_coalescer_max_chars(
        payload
            .get("event_max_bytes")
            .and_then(Value::as_i64)
            .unwrap_or(0),
        payload
            .get("batch_max_wire_bytes")
            .and_then(Value::as_i64)
            .unwrap_or(0),
        payload
            .get("headroom_bytes")
            .and_then(Value::as_i64)
            .unwrap_or(0),
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_policy_derives_vision_and_thinking() {
        let res = validate_route_policy_spec(
            &json!({"thinkingDepth": "high", "routing": {"required_context": 8192}}),
            &[json!({"role": "user", "content": [{"type": "image_url"}]})],
        )
        .unwrap();
        let caps = res["required_capabilities"].as_array().unwrap();
        assert!(caps.contains(&json!("text")));
        assert!(caps.contains(&json!("thinking")));
        assert!(caps.contains(&json!("vision")));
        assert_eq!(res["required_context"], 8192);
    }

    #[test]
    fn live_text_paragraph_separators() {
        assert_eq!(
            begin_live_text_paragraph("hello", "think\n"),
            json!({"content": "\n\n", "thinking": "\n"})
        );
        assert_eq!(begin_live_text_paragraph("done\n\n", ""), json!({}));
    }
}
