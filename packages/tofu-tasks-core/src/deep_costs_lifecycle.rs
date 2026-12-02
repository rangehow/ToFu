//! Pure-Rust Wave 14D Group 4B engine ops:
//! - `lifecycle_and_delivery.*` (`child_invocation.py`, `spawn.py`, `invocation.py`):
//!   child config/policy resolution, child state preparation, conversation tool policy filtering,
//!   spawn worker entry planning, invocation guards & deadlines.
//! - `execution_and_rounds.*` (`round_costs.py`, `round_evidence.py`, `committed_steers.py`,
//!   `input_translation.py`):
//!   round cost grouping/planning, round evidence ref/turn/watermark planning,
//!   committed steers state/requeue planning, input translation planning.
//! - `runtime_and_workspace.*` (`executor_image/_register.py`, `command_control_transport.py`,
//!   `entry.py`):
//!   executor image metadata/progress/error builders, command control transport request/response/serve
//!   planning, chat entry result/event assembly.
//! - `delivery_and_events.*` (`message_input_receipts.py`):
//!   mailbox receipt scope rejection classification and carrier mailbox matching.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};

use crate::error::{RpcError, RpcResult};
use crate::execution_and_rounds::has_valid_usage_tokens;
use crate::runtime_and_workspace::{inherit_child_config, valid_control_result};

fn py_truthy(v: &Value) -> bool {
    crate::native_runtime::py_truthy(Some(v))
}

fn strict_i64(v: &Value) -> Option<i64> {
    crate::native_runtime::strict_i64(Some(v))
}

const CONVERSATION_TOOL_POLICY_FIELDS: &[&str] = &[
    "_executableToolCatalog",
    "_toolExecutionScope",
    "_toolDiscoveryPolicyByName",
    "_toolSearchCatalogSize",
    "_toolSearchableCount",
    "_toolSearchMode",
    "_toolScriptSafeByName",
    "_executableToolNamespaceByName",
    "_executableToolSearchTextByName",
    "_toolContractDocumentsByName",
    "_toolExposureTelemetry",
    "_frontendSelectedToolNames",
    "_toolNamespaceByName",
    "_toolInitialVisibleNames",
    "_requiredDirectToolNames",
];

const CHILD_RECEIPT_STRIP_KEYS: &[&str] = &[
    "_projectMessageIds",
    "_projectMailbox",
    "_swarmMessageIds",
    "_swarmMessageMailbox",
];

const TERMINAL_TASK_STATUSES: &[&str] = &["done", "error", "aborted", "interrupted"];

fn extract_tool_name(tool: &Value) -> String {
    if let Some(obj) = tool.as_object() {
        if let Some(name) = obj
            .get("function")
            .and_then(Value::as_object)
            .and_then(|f| f.get("name"))
            .and_then(Value::as_str)
        {
            if !name.is_empty() {
                return name.to_string();
            }
        }
        if let Some(name) = obj.get("name").and_then(Value::as_str) {
            if !name.is_empty() {
                return name.to_string();
            }
        }
    }
    String::new()
}

fn opt_nonempty_str(v: Option<&Value>) -> Option<&str> {
    v.and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn is_nonneg_finite_num(v: &Value) -> bool {
    match v {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i >= 0
            } else if let Some(u) = n.as_u64() {
                let _ = u;
                true
            } else if let Some(f) = n.as_f64() {
                f.is_finite() && f >= 0.0
            } else {
                false
            }
        }
        _ => false,
    }
}

fn py_num_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(na), Value::Number(nb)) => {
            if let (Some(ia), Some(ib)) = (na.as_i64(), nb.as_i64()) {
                return ia == ib;
            }
            if let (Some(fa), Some(fb)) = (na.as_f64(), nb.as_f64()) {
                return fa == fb;
            }
            false
        }
        _ => a == b,
    }
}

fn merge_usage_observations_local(
    target: &mut Map<String, Value>,
    usage: &Map<String, Value>,
    conflicts: &mut HashSet<Vec<String>>,
    path: &[String],
) {
    for (key, value) in usage {
        if key.starts_with('_') {
            continue;
        }
        let mut child_path = Vec::with_capacity(path.len() + 1);
        child_path.extend_from_slice(path);
        child_path.push(key.clone());
        if conflicts.contains(&child_path) {
            continue;
        }
        if let Value::Object(child_usage) = value {
            let entry = target
                .entry(key.clone())
                .or_insert_with(|| Value::Object(Map::new()));
            if let Value::Object(child_target) = entry {
                merge_usage_observations_local(child_target, child_usage, conflicts, &child_path);
            }
        } else if is_nonneg_finite_num(value) {
            match target.get(key) {
                None => {
                    target.insert(key.clone(), value.clone());
                }
                Some(existing) if py_num_eq(existing, value) => {
                    target.insert(key.clone(), value.clone());
                }
                Some(_) => {
                    target.shift_remove(key);
                    conflicts.insert(child_path);
                }
            }
        }
    }
}

// ═══════════════════════════════════════════════════════════════════════════
//  1. lifecycle_and_delivery.* (child_invocation, spawn, invocation)
// ═══════════════════════════════════════════════════════════════════════════

fn child_resolve_config_plan(payload: &Value) -> RpcResult<Value> {
    let empty_map = Map::new();
    let parent_config = payload
        .get("parent_config")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
    let project_path = payload
        .get("project_path")
        .and_then(Value::as_str)
        .unwrap_or("");
    let thinking_enabled = payload.get("thinking_enabled").and_then(Value::as_bool);

    // Check frozen Goal policy path first if provided
    if let Some(frozen_policy) = payload.get("frozen_policy").and_then(Value::as_object) {
        let mut cfg = frozen_policy
            .get("config")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        if cfg.get("model").and_then(Value::as_str) != Some(model) {
            return Ok(json!({
                "ok": false,
                "error_kind": "model_routing_error",
                "routing_kind": "model_route_unavailable",
                "message": "Child model conflicts with the archived Goal input policy",
            }));
        }
        let path_mismatch = cfg.get("projectPath").and_then(Value::as_str) != Some(project_path);
        let thinking_mismatch = thinking_enabled.is_some()
            && cfg.get("thinkingEnabled").and_then(Value::as_bool) != thinking_enabled;
        if path_mismatch || thinking_mismatch {
            return Err(RpcError::value_error(
                "Child launch conflicts with the archived Goal input policy",
            ));
        }
        if let Some(limits) = payload.get("execution_limits").and_then(Value::as_object) {
            cfg.insert("executionLimits".into(), Value::Object(limits.clone()));
        }
        return Ok(json!({
            "ok": true,
            "cfg": cfg,
            "need_native_child_model_resolution": false,
        }));
    }

    let inherited = inherit_child_config(parent_config, None);
    let mut cfg = inherited.as_object().cloned().unwrap_or_default();
    if let Some(te) = thinking_enabled {
        cfg.insert("thinkingEnabled".into(), json!(te));
    }
    cfg.insert("model".into(), json!(model));
    cfg.insert("projectPath".into(), json!(project_path));
    cfg.insert("humanGuidanceEnabled".into(), json!(false));

    let parent_ref = payload
        .get("parent_requested_model_ref")
        .filter(|v| py_truthy(v))
        .or_else(|| parent_config.get("modelRef").filter(|v| py_truthy(v)));

    let parent_pinned = opt_nonempty_str(payload.get("parent_pinned_provider_id"));
    if parent_ref.is_none() {
        if let Some(pinned) = parent_pinned {
            cfg.entry("_pinned_provider_id".to_string())
                .or_insert_with(|| json!(pinned));
        }
    }

    let mut need_native_resolution = false;
    if let Some(pref) = parent_ref {
        let mut parent_models: HashSet<&str> = HashSet::new();
        if let Some(pm) = opt_nonempty_str(payload.get("parent_model")) {
            parent_models.insert(pm);
        }
        if let Some(cm) = opt_nonempty_str(parent_config.get("model")) {
            parent_models.insert(cm);
        }
        if !parent_models.contains(model) {
            if let Some(override_ref) = payload.get("resolved_child_model_ref") {
                if !override_ref.is_null() {
                    cfg.insert("modelRef".into(), override_ref.clone());
                } else {
                    need_native_resolution = true;
                }
            } else {
                need_native_resolution = true;
            }
        } else {
            cfg.insert("modelRef".into(), pref.clone());
        }
        for key in ["routing", "preferredProviderId"] {
            if let Some(v) = parent_config.get(key) {
                cfg.insert(key.to_string(), v.clone());
            }
        }
        cfg.shift_remove("_pinned_provider_id");
        if let Some(sel_pref) = opt_nonempty_str(payload.get("selected_preferred_provider_id")) {
            let routing_entry = cfg
                .entry("routing".to_string())
                .or_insert_with(|| json!({}));
            if let Some(routing_obj) = routing_entry.as_object_mut() {
                routing_obj.insert("preferred_provider_id".into(), json!(sel_pref));
            }
        }
    }

    cfg.insert("preset".into(), json!(""));
    cfg.insert("effort".into(), json!(""));

    if let Some(limits) = payload.get("execution_limits").and_then(Value::as_object) {
        cfg.insert("executionLimits".into(), Value::Object(limits.clone()));
    }

    Ok(json!({
        "ok": true,
        "cfg": cfg,
        "need_native_child_model_resolution": need_native_resolution,
    }))
}

fn child_filter_conversation_tool_policy(payload: &Value) -> RpcResult<Value> {
    let empty_map = Map::new();
    let source = payload
        .get("parent_config")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    let tools = payload
        .get("tools")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut policy = Map::new();
    for &key in CONVERSATION_TOOL_POLICY_FIELDS {
        if let Some(v) = source.get(key) {
            policy.insert(key.to_string(), v.clone());
        }
    }
    let catalog = policy
        .get("_executableToolCatalog")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or(tools);
    let filtered_catalog: Vec<Value> = catalog
        .into_iter()
        .filter(|tool| extract_tool_name(tool) != "ask_human")
        .collect();
    let catalog_size = filtered_catalog.len();
    policy.insert(
        "_executableToolCatalog".into(),
        Value::Array(filtered_catalog),
    );
    policy.insert("_toolSearchCatalogSize".into(), json!(catalog_size));

    if let Some(init_vis) = payload
        .get("parent_initial_visible_names")
        .and_then(Value::as_array)
    {
        policy.insert(
            "_toolInitialVisibleNames".into(),
            Value::Array(init_vis.clone()),
        );
    } else if let Some(schema) = payload.get("parent_tool_schema").and_then(Value::as_array) {
        let names: Vec<Value> = schema
            .iter()
            .map(|t| Value::String(extract_tool_name(t)))
            .collect();
        policy.insert("_toolInitialVisibleNames".into(), Value::Array(names));
    }

    Ok(Value::Object(policy))
}

fn child_prepare_invocation_state(payload: &Value) -> RpcResult<Value> {
    let mode = payload
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("validate_inputs");

    match mode {
        "validate_inputs" => {
            let parent_id = payload
                .get("parent_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
            if parent_id.is_empty() || model.is_empty() {
                return Err(RpcError::value_error(
                    "Child invocation requires parent identity and resolved model",
                ));
            }
            let sink_callable = payload
                .get("event_sink_callable")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let abort_callable = payload
                .get("abort_check_callable")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let tools_is_list = payload
                .get("tools_is_list")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !sink_callable || !abort_callable || !tools_is_list {
                return Err(RpcError::value_error(
                    "Child invocation requires tools and callable control/evidence ports",
                ));
            }
            let has_conv_msgs = payload
                .get("has_conversation_messages")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let has_ckpt_msgs = payload
                .get("has_checkpoint_messages")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if has_conv_msgs {
                if has_ckpt_msgs {
                    return Err(RpcError::value_error(
                        "Child input must have one message source",
                    ));
                }
                let conv_msgs = payload
                    .get("conversation_messages")
                    .and_then(Value::as_array);
                let Some(msgs) = conv_msgs.filter(|a| !a.is_empty()) else {
                    return Err(RpcError::value_error(
                        "Conversation worker requires nonempty model messages",
                    ));
                };
                let stripped: Vec<Value> = msgs
                    .iter()
                    .map(|m| {
                        if let Some(mut obj) = m.as_object().cloned() {
                            for &k in CHILD_RECEIPT_STRIP_KEYS {
                                obj.shift_remove(k);
                            }
                            Value::Object(obj)
                        } else {
                            m.clone()
                        }
                    })
                    .collect();
                return Ok(json!({
                    "ok": true,
                    "stripped_conversation_messages": stripped,
                }));
            }
            Ok(json!({
                "ok": true,
                "stripped_conversation_messages": Value::Null,
            }))
        }
        "build_child_fields" => {
            let parent_id = payload
                .get("parent_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let child_id = payload
                .get("child_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let child_conv_id = payload
                .get("child_conv_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let agent_lineage_id = payload
                .get("agent_lineage_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let has_frozen = payload
                .get("has_frozen_policy")
                .and_then(Value::as_bool)
                .unwrap_or(false);

            let mut updates = Map::new();
            updates.insert("_parentTaskId".into(), json!(parent_id));
            updates.insert("_unattended".into(), json!(true));
            updates.insert(
                "_tenant_id".into(),
                payload
                    .get("parent_tenant_id")
                    .cloned()
                    .unwrap_or(Value::Null),
            );
            updates.insert(
                "_inspectorTaskId".into(),
                json!(format!("{parent_id}#agent:{child_id}")),
            );
            if !agent_lineage_id.is_empty() {
                updates.insert(
                    "_affinityLineageId".into(),
                    json!(format!("worker:{child_conv_id}:{agent_lineage_id}")),
                );
            }
            let child_pinned = opt_nonempty_str(payload.get("child_pinned_provider_id"));
            let cfg_pinned = opt_nonempty_str(payload.get("cfg_pinned_provider_id"));
            let parent_pinned = opt_nonempty_str(payload.get("parent_pinned_provider_id"));
            let parent_cfg_pinned = opt_nonempty_str(payload.get("parent_cfg_pinned_provider_id"));
            let pinned = child_pinned
                .or_else(|| {
                    if has_frozen {
                        cfg_pinned
                    } else {
                        parent_pinned.or(parent_cfg_pinned)
                    }
                })
                .unwrap_or("");
            updates.insert("_pinned_provider_id".into(), json!(pinned));

            if let Some(ckpt) = payload.get("checkpoint_result").and_then(Value::as_object) {
                if !ckpt.is_empty() {
                    let mut ckpt_usage = Map::new();
                    for k in [
                        "prompt_tokens",
                        "completion_tokens",
                        "total_tokens",
                        "cost_usd",
                    ] {
                        ckpt_usage.insert(
                            k.to_string(),
                            ckpt.get(k).cloned().unwrap_or_else(|| json!(0)),
                        );
                    }
                    let tool_calls_made = ckpt
                        .get("tool_calls_made")
                        .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
                        .unwrap_or(0);
                    updates.insert("_checkpointUsage".into(), Value::Object(ckpt_usage.clone()));
                    updates.insert("toolCallCount".into(), json!(tool_calls_made));
                    updates.insert("_executionToolsAdmitted".into(), json!(tool_calls_made));
                    updates.insert("usage".into(), Value::Object(ckpt_usage));
                    updates.insert("_invocationCheckpointUsageMerged".into(), json!(true));
                    if ckpt.get("actuals_complete") == Some(&Value::Bool(false)) {
                        updates.insert("_usageActualsIncomplete".into(), json!(true));
                        updates.insert("_executionActualsComplete".into(), json!(false));
                    }
                }
            }

            if let Some(timeout_s) = payload.get("timeout_seconds").and_then(Value::as_f64) {
                if timeout_s != 0.0 {
                    if let Some(now_mono) = payload.get("now_monotonic").and_then(Value::as_f64) {
                        updates.insert("_invocationDeadline".into(), json!(now_mono + timeout_s));
                    }
                }
            }
            if payload
                .get("has_progress_beacon")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                let pkey = opt_nonempty_str(payload.get("progress_key")).unwrap_or(child_id);
                updates.insert("_invocationProgressKey".into(), json!(pkey));
            }
            Ok(json!({"updates": updates}))
        }
        other => Err(RpcError::value_error(format!(
            "unknown child_prepare_invocation_state mode: {other}"
        ))),
    }
}

fn spawn_worker_entry_plan(payload: &Value) -> RpcResult<Value> {
    let mode = payload
        .get("mode")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error("mode is required"))?;

    match mode {
        "check_entry" => {
            let status = payload.get("status").and_then(Value::as_str).unwrap_or("");
            if TERMINAL_TASK_STATUSES.contains(&status) {
                return Ok(json!({"action": "return_false"}));
            }
            let aborted = payload
                .get("aborted")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let abort_event_set = payload
                .get("abort_event_set")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if aborted || abort_event_set {
                return Ok(json!({
                    "action": "raise_aborted",
                    "message": "Task cancelled before worker admission",
                }));
            }
            let attempt_id = opt_nonempty_str(payload.get("_attemptId"))
                .or_else(|| opt_nonempty_str(payload.get("attemptId")))
                .unwrap_or("");
            Ok(json!({
                "action": "admit",
                "attempt_id": attempt_id,
            }))
        }
        "compute_running_stamps" => {
            let attempt_id = payload
                .get("attempt_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let now_ts = payload.get("now_ts").and_then(Value::as_f64).unwrap_or(0.0);
            let started_at_ms = payload
                .get("started_at_ms")
                .and_then(|v| v.as_f64().or_else(|| v.as_i64().map(|i| i as f64)));
            let worker_started_at = if !attempt_id.is_empty() {
                started_at_ms.map(|ms| ms / 1000.0).unwrap_or(now_ts)
            } else {
                now_ts
            };
            let project_path = payload
                .get("project_path")
                .and_then(Value::as_str)
                .unwrap_or("");
            let has_project_paths = payload.get("project_paths").is_some_and(py_truthy);
            let has_workspace = !project_path.is_empty() || has_project_paths;
            Ok(json!({
                "worker_started_at": worker_started_at,
                "t_last_event": now_ts,
                "dispatch_heartbeat": now_ts,
                "has_workspace": has_workspace,
            }))
        }
        "rejected_submission" => {
            let abort_reason = payload
                .get("abort_reason")
                .and_then(Value::as_str)
                .unwrap_or("");
            let aborted = payload
                .get("aborted")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if abort_reason == "server_shutdown" && aborted {
                return Ok(json!({"action": "finalize_aborted"}));
            }
            let cause_detail = payload
                .get("cause_detail")
                .and_then(Value::as_str)
                .unwrap_or("");
            let cause_hint = payload.get("cause_hint").cloned().unwrap_or(Value::Null);
            let model = opt_nonempty_str(payload.get("config_model"))
                .or_else(|| opt_nonempty_str(payload.get("task_model")))
                .unwrap_or("");
            let raw = payload
                .get("raw_error")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(json!({
                "action": "finalize_error",
                "envelope_args": {
                    "kind": "task_start_failed",
                    "detail": format!("The agent worker could not begin task execution: {cause_detail}"),
                    "model": model,
                    "context": "task-start",
                    "source": "tasks.spawn",
                    "raw": raw,
                    "hint": cause_hint,
                },
                "flow_reason": "executor_start_failed",
            }))
        }
        "task_identity_scheduled" => {
            let task_id = payload.get("task_id").and_then(Value::as_str).unwrap_or("");
            if task_id.is_empty() {
                return Ok(json!({"scheduled": false}));
            }
            if payload
                .get("has_live_carrier")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                return Ok(json!({"scheduled": true}));
            }
            let state = payload
                .get("task_state")
                .and_then(Value::as_str)
                .unwrap_or("");
            let scheduled = matches!(state, "queued" | "running" | "abandoned");
            Ok(json!({"scheduled": scheduled}))
        }
        "committed_native_stop" => {
            let is_cancelled = payload
                .get("is_cancelled_error")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let native_owned = payload
                .get("native_invocation_owned")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let status = payload.get("status").and_then(Value::as_str).unwrap_or("");
            let pending = payload
                .get("terminal_persistence_pending")
                .is_some_and(py_truthy);
            let committed = is_cancelled && native_owned && status == "aborted" && !pending;
            Ok(json!({"committed_native_stop": committed}))
        }
        other => Err(RpcError::value_error(format!(
            "unknown spawn_worker_entry_plan mode: {other}"
        ))),
    }
}

fn format_py_g(val: f64) -> String {
    // Matches Python's `{val:g}` for standard finite floats (precision 6 significant digits).
    if !val.is_finite() {
        return val.to_string();
    }
    if val == 0.0 {
        return "0".to_string();
    }
    let abs = val.abs();
    let exp = abs.log10().floor() as i32;
    if (-4..6).contains(&exp) {
        let dec = (5 - exp).max(0) as usize;
        let s = format!("{val:.dec$}");
        if s.contains('.') {
            let trimmed = s.trim_end_matches('0').trim_end_matches('.');
            trimmed.to_string()
        } else {
            s
        }
    } else {
        let formatted = format!("{val:.5e}");
        if let Some((mant, exp_part)) = formatted.split_once('e') {
            let m = mant.trim_end_matches('0').trim_end_matches('.');
            let e_num: i32 = exp_part.parse().unwrap_or(0);
            if e_num >= 0 {
                format!("{m}e+{e_num:02}")
            } else {
                format!("{m}e-{:02}", -e_num)
            }
        } else {
            formatted
        }
    }
}

fn invocation_guard_plan(payload: &Value) -> RpcResult<Value> {
    let mode = payload
        .get("mode")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error("mode is required"))?;

    match mode {
        "validate_execute" => {
            let task_id = payload.get("task_id").and_then(Value::as_str).unwrap_or("");
            if task_id.is_empty() {
                return Err(RpcError::value_error(
                    "run_task called with a task dict missing 'id' — use create_task()",
                ));
            }
            let policy_is_child = payload
                .get("policy_is_child")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let task_is_child = payload
                .get("task_is_child")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let task_parent_id = payload.get("task_parent_task_id");
            if !policy_is_child && (task_is_child || task_parent_id.is_some_and(py_truthy)) {
                return Err(RpcError::value_error(
                    "A child cannot acquire root invocation authority",
                ));
            }
            if policy_is_child {
                let policy_parent = payload
                    .get("policy_parent_task_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let bad = task_id == policy_parent
                    || task_parent_id.and_then(Value::as_str) != Some(policy_parent)
                    || !payload
                        .get("event_sink_callable")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                    || !payload
                        .get("abort_check_callable")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                    || !payload
                        .get("invocation_tools_is_list")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                    || payload.get("has_turn_id").is_some_and(py_truthy)
                    || payload.get("has_attempt_id").is_some_and(py_truthy)
                    || payload.get("has_flow_live_turn").is_some_and(py_truthy)
                    || payload
                        .get("has_flow_root_attempt_id")
                        .is_some_and(py_truthy);
                if bad {
                    return Err(RpcError::value_error(
                        "Child requires its own carrier and task-local evidence port",
                    ));
                }
            }
            Ok(json!({"ok": true}))
        }
        "check_deadlines" => {
            let now_wall = payload
                .get("now_wall")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let now_mono = payload
                .get("now_mono")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let limits_dl = payload.get("limits_deadline").and_then(Value::as_f64);
            let account_dl = payload.get("account_deadline").and_then(Value::as_f64);
            if limits_dl.is_some_and(|d| now_wall >= d) || account_dl.is_some_and(|d| now_wall >= d)
            {
                return Ok(json!({
                    "exceeded": true,
                    "set_execution_limit_reason": "execution_deadline_exceeded",
                    "stop_reason": "deadline",
                }));
            }
            let inv_dl = payload.get("invocation_deadline").and_then(Value::as_f64);
            if inv_dl.is_some_and(|d| now_mono >= d) {
                return Ok(json!({
                    "exceeded": true,
                    "set_execution_limit_reason": Value::Null,
                    "stop_reason": "deadline",
                }));
            }
            Ok(json!({
                "exceeded": false,
                "aborted": payload.get("aborted").is_some_and(py_truthy),
            }))
        }
        "stop_envelope" => {
            let reason = payload
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("deadline");
            let mut detail = if reason == "stalled" {
                "Invocation stalled: no model or tool progress was observed".to_string()
            } else {
                "Invocation execution deadline exceeded".to_string()
            };
            let silent = payload.get("silent_seconds").and_then(Value::as_f64);
            let stall = payload.get("stall_timeout").and_then(Value::as_f64);
            let evidence = if let (Some(s), Some(t)) = (silent, stall) {
                detail.push_str(&format!(
                    " for {s:.1}s (stall threshold {}s)",
                    format_py_g(t)
                ));
                json!({
                    "silentSeconds": s,
                    "stallTimeoutSeconds": t,
                })
            } else {
                Value::Null
            };
            Ok(json!({
                "detail": detail,
                "evidence": evidence,
                "reason": reason,
            }))
        }
        "affinity_id" => {
            let is_child = payload
                .get("is_child")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if is_child {
                if let Some(durable) = opt_nonempty_str(payload.get("durable_lineage")) {
                    return Ok(json!({"affinity_id": durable}));
                }
                let uid = payload
                    .get("user_id")
                    .map(|v| match v {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    })
                    .unwrap_or_default();
                let tid = payload.get("task_id").and_then(Value::as_str).unwrap_or("");
                return Ok(json!({"affinity_id": format!("invocation:{uid}:{tid}")}));
            }
            let conv_id = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
            Ok(json!({"affinity_id": conv_id}))
        }
        other => Err(RpcError::value_error(format!(
            "unknown invocation_guard_plan mode: {other}"
        ))),
    }
}

pub fn dispatch_lifecycle(op: &str, payload: &Value) -> RpcResult<Option<Value>> {
    match op {
        "lifecycle_and_delivery.child_resolve_config_plan" => {
            Ok(Some(child_resolve_config_plan(payload)?))
        }
        "lifecycle_and_delivery.child_prepare_invocation_state" => {
            Ok(Some(child_prepare_invocation_state(payload)?))
        }
        "lifecycle_and_delivery.child_filter_conversation_tool_policy" => {
            Ok(Some(child_filter_conversation_tool_policy(payload)?))
        }
        "lifecycle_and_delivery.spawn_worker_entry_plan" => {
            Ok(Some(spawn_worker_entry_plan(payload)?))
        }
        "lifecycle_and_delivery.invocation_guard_plan" => Ok(Some(invocation_guard_plan(payload)?)),
        _ => Ok(None),
    }
}

// ═══════════════════════════════════════════════════════════════════════════
//  2. execution_and_rounds.* (round_costs, round_evidence, committed_steers,
//     input_translation)
// ═══════════════════════════════════════════════════════════════════════════

fn stamp_round_costs_plan(payload: &Value) -> RpcResult<Value> {
    let mode = payload
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("plan");

    match mode {
        "plan" => {
            if payload.get("native_frozen_cost_projection") == Some(&Value::Bool(true)) {
                return Ok(json!({"skip_all": true, "candidates": []}));
            }
            let api_rounds = payload
                .get("api_rounds")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let identities = payload.get("identities").and_then(Value::as_array);
            let default_model = payload.get("model").and_then(Value::as_str).unwrap_or("");
            let task_provider_id = opt_nonempty_str(payload.get("task_provider_id"));

            let mut groups: HashMap<String, Vec<usize>> = HashMap::new();
            let mut group_order: Vec<String> = Vec::new();
            for (idx, row) in api_rounds.iter().enumerate() {
                if !row.is_object() {
                    continue;
                }
                let id_val = identities.and_then(|arr| arr.get(idx));
                if let Some(iv) = id_val {
                    if !iv.is_null() {
                        let key = serde_json::to_string(iv).unwrap_or_default();
                        if !groups.contains_key(&key) {
                            group_order.push(key.clone());
                        }
                        groups.entry(key).or_default().push(idx);
                    }
                }
            }

            type JoinedRound = (Map<String, Value>, Map<String, Value>);
            let mut joined: HashMap<usize, JoinedRound> = HashMap::new();
            let mut skip: HashSet<usize> = HashSet::new();
            for key in &group_order {
                let indices = &groups[key];
                if indices.len() <= 1 {
                    continue;
                }
                if indices.iter().any(|&i| {
                    api_rounds[i]
                        .as_object()
                        .is_some_and(|o| o.contains_key("cost"))
                }) {
                    skip.extend(indices.iter().copied());
                    continue;
                }
                let first = indices[0];
                let mut usage = Map::new();
                let mut conflicts: HashSet<Vec<String>> = HashSet::new();
                let mut routes_seen: HashMap<String, HashSet<String>> = HashMap::new();
                let mut dispatch_opt: Option<Value> = None;

                for &i in indices {
                    let Some(copy_obj) = api_rounds[i].as_object() else {
                        continue;
                    };
                    if let Some(src_usage) = copy_obj.get("usage").and_then(Value::as_object) {
                        merge_usage_observations_local(&mut usage, src_usage, &mut conflicts, &[]);
                        if let Some(disp) = src_usage.get("_dispatch").filter(|v| py_truthy(v)) {
                            if let Some(ref existing) = dispatch_opt {
                                if existing != disp {
                                    conflicts.insert(vec!["_dispatch".to_string()]);
                                }
                            }
                            dispatch_opt = Some(disp.clone());
                        }
                    }
                    for rk in ["model", "provider_id", "providerId"] {
                        if let Some(rv) = opt_nonempty_str(copy_obj.get(rk)) {
                            routes_seen
                                .entry(rk.to_string())
                                .or_default()
                                .insert(rv.to_string());
                        }
                    }
                }
                for &c in &indices[1..] {
                    skip.insert(c);
                }
                let route_conflict = routes_seen.values().any(|vals| vals.len() > 1);
                if !conflicts.is_empty() || route_conflict {
                    skip.insert(first);
                } else {
                    if let Some(d) = dispatch_opt {
                        usage.insert("_dispatch".into(), d);
                    }
                    let mut route_map = Map::new();
                    for (rk, vals) in routes_seen {
                        if let Some(only) = vals.into_iter().next() {
                            route_map.insert(rk, Value::String(only));
                        }
                    }
                    joined.insert(first, (usage, route_map));
                }
            }

            let mut candidates: Vec<Value> = Vec::new();
            for (index, row) in api_rounds.iter().enumerate() {
                if skip.contains(&index) {
                    continue;
                }
                let Some(row_obj) = row.as_object() else {
                    continue;
                };
                if row_obj.contains_key("cost") {
                    continue;
                }
                let (usage_val, route_extra) = match joined.get(&index) {
                    Some((u, r)) => (Value::Object(u.clone()), r.clone()),
                    None => (
                        row_obj.get("usage").cloned().unwrap_or(Value::Null),
                        Map::new(),
                    ),
                };
                let Some(usage_obj) = usage_val.as_object() else {
                    continue;
                };
                if !has_valid_usage_tokens(&usage_val) {
                    continue;
                }
                let mut route = row_obj.clone();
                for (k, v) in route_extra {
                    route.insert(k, v);
                }
                let empty_disp = Map::new();
                let dispatch = usage_obj
                    .get("_dispatch")
                    .and_then(Value::as_object)
                    .unwrap_or(&empty_disp);
                let attempt_ns = dispatch.get("attempt_started_at_unix_ns");
                let stream_ns = dispatch.get("stream_started_at_unix_ns");
                let estimated = attempt_ns.is_none_or(Value::is_null)
                    && stream_ns.is_some_and(|v| !v.is_null());
                let started_ns = if estimated { stream_ns } else { attempt_ns };
                let request_ms = started_ns
                    .and_then(strict_i64)
                    .filter(|&ns| ns > 0)
                    .map(|ns| ns / 1_000_000);
                let at = request_ms.map(|ms| (ms as f64) / 1000.0);
                let offering = dispatch
                    .get("offering_actual_pricing")
                    .filter(|v| !v.is_null())
                    .cloned()
                    .unwrap_or(Value::Null);
                let model_id = opt_nonempty_str(dispatch.get("logical_model"))
                    .or_else(|| opt_nonempty_str(route.get("model")))
                    .or_else(|| opt_nonempty_str(dispatch.get("model")))
                    .or(if default_model.is_empty() {
                        None
                    } else {
                        Some(default_model)
                    })
                    .unwrap_or("");
                let provider_id = opt_nonempty_str(dispatch.get("provider_id"))
                    .or_else(|| opt_nonempty_str(route.get("provider_id")))
                    .or_else(|| opt_nonempty_str(route.get("providerId")))
                    .or(task_provider_id);

                candidates.push(json!({
                    "index": index,
                    "usage": usage_val,
                    "model_id": model_id,
                    "provider_id": provider_id,
                    "request_ms": request_ms,
                    "at": at,
                    "estimated": estimated,
                    "offering": offering,
                }));
            }
            Ok(json!({
                "skip_all": false,
                "candidates": candidates,
            }))
        }
        "build_facts" => {
            let cost = payload.get("cost").cloned().unwrap_or(Value::Null);
            let request_ms = payload.get("request_ms").and_then(strict_i64);
            let has_pricing = payload
                .get("has_pricing")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let estimated = payload
                .get("estimated")
                .and_then(Value::as_bool)
                .unwrap_or(false);

            let mut facts = Map::new();
            facts.insert("cost".into(), cost);
            let mut missing: Vec<Value> = Vec::new();
            if request_ms.is_none() {
                missing.push(json!("request_clock"));
            }
            if !has_pricing {
                missing.push(json!("executed_offering_price"));
            }
            if estimated {
                missing.push(json!("request_clock_estimated"));
            }
            if !missing.is_empty() {
                facts.insert("pricingEvidence".into(), Value::Array(missing));
            }
            if let Some(ms) = request_ms {
                facts.insert("requestTimestampMs".into(), json!(ms));
            }
            Ok(json!({"facts": facts}))
        }
        other => Err(RpcError::value_error(format!(
            "unknown stamp_round_costs_plan mode: {other}"
        ))),
    }
}

fn round_evidence_plan(payload: &Value) -> RpcResult<Value> {
    let mode = payload
        .get("mode")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error("mode is required"))?;

    match mode {
        "begin_ref" => {
            let task_id = payload.get("task_id").and_then(Value::as_str).unwrap_or("");
            let round_num = payload
                .get("round_num")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let phase = payload.get("phase").and_then(Value::as_str).unwrap_or("");
            let nonce = payload.get("nonce").and_then(Value::as_str).unwrap_or("");
            let prev = payload.get("previous").and_then(Value::as_object);
            let reuse_turn = prev.and_then(|p| {
                let same_task = p.get("taskId").and_then(Value::as_str) == Some(task_id);
                let prev_rn = p.get("roundNum").and_then(Value::as_i64).unwrap_or(0);
                if same_task && round_num > prev_rn {
                    opt_nonempty_str(p.get("turn")).map(String::from)
                } else {
                    None
                }
            });
            let prefix = if phase.is_empty() { "request" } else { phase };
            let turn = reuse_turn.unwrap_or_else(|| format!("{prefix}:{nonce}"));
            Ok(json!({
                "ref": {
                    "taskId": task_id,
                    "roundNum": round_num,
                    "turn": turn,
                }
            }))
        }
        "turn" => {
            let ref_obj = payload.get("ref").and_then(Value::as_object);
            let task_id = opt_nonempty_str(payload.get("inspector_task_id"))
                .or_else(|| opt_nonempty_str(payload.get("task_id")));
            let round_num = payload.get("round_num");
            let matched = if let Some(r) = ref_obj {
                round_num.is_some_and(|v| !v.is_null())
                    && r.get("roundNum") == round_num
                    && r.get("taskId").and_then(Value::as_str) == task_id
                    && r.get("turn").is_some_and(py_truthy)
            } else {
                false
            };
            if matched {
                let turn_val = ref_obj.unwrap().get("turn").unwrap();
                let turn_str = match turn_val {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                return Ok(json!({"turn": turn_str}));
            }
            let flow_phase = payload
                .get("flow_phase")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(json!({"turn": flow_phase}))
        }
        "build_meta" => {
            let kind = payload
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("request");
            let round_num = payload
                .get("round_num")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let snapshot_len = payload
                .get("snapshot_len")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let canonical = payload
                .get("canonical")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let previous_key = if kind == "request" {
                "_snapshotMessages"
            } else {
                "_stateSnapshotMessages"
            };
            let tools_key = if kind == "request" {
                "_snapshotTools"
            } else {
                "_stateSnapshotTools"
            };
            let label_kind = if kind == "request" {
                "请求前"
            } else {
                "工具结果后"
            };
            let label = format!("Round {round_num} {label_kind} · {snapshot_len}条");
            let degraded = kind == "request" && !canonical;
            Ok(json!({
                "previous_key": previous_key,
                "tools_key": tools_key,
                "label": label,
                "degraded": degraded,
                "degraded_reason": if degraded { json!("request-build-fallback") } else { Value::Null },
            }))
        }
        "watermark_unchanged" => {
            let Some(wm) = payload.get("watermark").and_then(Value::as_object) else {
                return Ok(json!({"unchanged": false}));
            };
            let empty = Map::new();
            let ref_obj = payload
                .get("ref")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            let msg_len = payload.get("messages_len");
            let tail_id = payload.get("tail_id");
            let unchanged = wm.get("roundNum") == ref_obj.get("roundNum")
                && wm.get("len") == msg_len
                && wm.get("tail_id") == tail_id;
            Ok(json!({"unchanged": unchanged}))
        }
        other => Err(RpcError::value_error(format!(
            "unknown round_evidence_plan mode: {other}"
        ))),
    }
}

fn committed_steers_plan(payload: &Value) -> RpcResult<Value> {
    let mode = payload
        .get("mode")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error("mode is required"))?;

    match mode {
        "taken_blocks" => {
            let mut taken: HashSet<String> = HashSet::new();
            for key in ["pending", "injected"] {
                if let Some(arr) = payload.get(key).and_then(Value::as_array) {
                    for item in arr {
                        if let Some(bid) = item
                            .as_object()
                            .and_then(|o| o.get("blockId"))
                            .and_then(Value::as_str)
                        {
                            taken.insert(bid.to_string());
                        }
                    }
                }
            }
            if let Some(arr) = payload.get("records").and_then(Value::as_array) {
                for rec in arr {
                    if let Some(obj) = rec.as_object() {
                        let ds = obj
                            .get("deliveryState")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        if matches!(ds, "delivered" | "queued") {
                            if let Some(bid) = obj.get("blockId").and_then(Value::as_str) {
                                taken.insert(bid.to_string());
                            }
                        }
                    }
                }
            }
            if let Some(arr) = payload.get("taken_elsewhere").and_then(Value::as_array) {
                for v in arr {
                    if let Some(s) = v.as_str() {
                        taken.insert(s.to_string());
                    }
                }
            }
            let mut sorted: Vec<String> = taken.into_iter().collect();
            sorted.sort();
            Ok(json!({"taken": sorted}))
        }
        "live_view_check" => {
            let head = payload.get("head").and_then(Value::as_object);
            let attempt_id = payload
                .get("attempt_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let Some(head_obj) = head else {
                return Ok(json!({"action": "return_none"}));
            };
            if head_obj.get("currentAttemptId").and_then(Value::as_str) != Some(attempt_id) {
                return Ok(json!({"action": "return_none"}));
            }
            let revision = head_obj.get("projectionRevision").unwrap_or(&Value::Null);
            if payload
                .get("has_view")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                && payload.get("view_revision").unwrap_or(&Value::Null) == revision
            {
                return Ok(json!({"action": "use_view"}));
            }
            if let (Some(w_rev), Some(h_rev)) = (
                payload.get("written_revision").and_then(strict_i64),
                strict_i64(revision),
            ) {
                if w_rev >= h_rev {
                    return Ok(json!({"action": "use_written", "revision": revision}));
                }
            }
            Ok(json!({"action": "fetch_turn"}))
        }
        "build_requeue_message" => {
            let item = payload
                .get("item")
                .and_then(Value::as_object)
                .ok_or_else(|| RpcError::value_error("item must be an object"))?;
            let block_id = item.get("blockId").and_then(Value::as_str).unwrap_or("");
            let (mut message, actor, needs_stamp_peer) =
                if let Some(author) = item.get("steerAuthor").and_then(Value::as_object) {
                    let mut m = Map::new();
                    m.insert("role".into(), json!("user"));
                    m.insert(
                        "content".into(),
                        author.get("text").cloned().unwrap_or_else(|| json!("")),
                    );
                    if let Some(origin) = author.get("origin").and_then(Value::as_object) {
                        m.insert("origin".into(), Value::Object(origin.clone()));
                    }
                    let actor_s = opt_nonempty_str(author.get("actor")).unwrap_or("human");
                    (m, actor_s.to_string(), false)
                } else {
                    let mut m = Map::new();
                    m.insert("role".into(), json!("user"));
                    m.insert(
                        "content".into(),
                        item.get("value").cloned().unwrap_or_else(|| json!("")),
                    );
                    (m, "human".to_string(), true)
                };
            if let Some(imgs) = payload.get("images").and_then(Value::as_array) {
                if !imgs.is_empty() {
                    message.insert("images".into(), Value::Array(imgs.clone()));
                }
            }
            Ok(json!({
                "message": message,
                "actor": actor,
                "needs_stamp_peer": needs_stamp_peer,
                "command_id": format!("steer-requeue:{block_id}"),
            }))
        }
        "merge_orphaned_records" => {
            let records = payload
                .get("records")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let empty_map = Map::new();
            let queued = payload
                .get("queued")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map);
            let mut merged: Vec<Value> = Vec::with_capacity(records.len());
            for rec in records {
                if let Some(mut obj) = rec.as_object().cloned() {
                    if let Some(bid) = obj.get("blockId").and_then(Value::as_str).map(String::from)
                    {
                        if let Some(upd) = queued.get(&bid).and_then(Value::as_object) {
                            for (k, v) in upd {
                                obj.insert(k.clone(), v.clone());
                            }
                        }
                    }
                    merged.push(Value::Object(obj));
                }
            }
            Ok(Value::Array(merged))
        }
        other => Err(RpcError::value_error(format!(
            "unknown committed_steers_plan mode: {other}"
        ))),
    }
}

fn input_translation_plan(payload: &Value) -> RpcResult<Value> {
    let mode = payload
        .get("mode")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error("mode is required"))?;

    match mode {
        "check_source_turn" => {
            let input_turn_id = payload
                .get("input_turn_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            if input_turn_id.is_empty() {
                return Ok(
                    json!({"translate": false, "settled_turn_id": Value::Null, "settled_revision": Value::Null}),
                );
            }
            let empty = Map::new();
            let source = payload
                .get("source")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            let revision = source
                .get("projectionRevision")
                .cloned()
                .unwrap_or(Value::Null);
            if source.get("actor").and_then(Value::as_str) != Some("human") {
                return Ok(
                    json!({"translate": false, "settled_turn_id": input_turn_id, "settled_revision": revision}),
                );
            }
            let proj = source
                .get("projection")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            let text = proj.get("content").and_then(Value::as_str);
            let Some(clean_text) = text.filter(|s| !s.trim().is_empty()) else {
                return Ok(
                    json!({"translate": false, "settled_turn_id": input_turn_id, "settled_revision": revision}),
                );
            };
            let verdict_recorded = payload
                .get("verdict_recorded")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if verdict_recorded {
                return Ok(
                    json!({"translate": false, "settled_turn_id": input_turn_id, "settled_revision": revision}),
                );
            }
            Ok(json!({
                "translate": true,
                "text": clean_text,
                "settled_turn_id": input_turn_id,
                "settled_revision": revision,
            }))
        }
        "prepare_steer_item" => {
            let empty = Map::new();
            let base_cfg = payload
                .get("config")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            let Some(item) = payload.get("item").and_then(Value::as_object) else {
                return Ok(json!({"translate": false}));
            };
            let mut item_cfg = base_cfg.clone();
            if let Some(own) = item.get("config").and_then(Value::as_object) {
                for (k, v) in own {
                    item_cfg.insert(k.clone(), v.clone());
                }
            }
            let deferred_key = payload
                .get("deferred_key")
                .and_then(Value::as_str)
                .unwrap_or("_deferredInputTranslation");
            let deferred = item_cfg.get(deferred_key).is_some_and(py_truthy);
            let projection = if let Some(um) = item.get("_user_msg").and_then(Value::as_object) {
                Value::Object(um.clone())
            } else {
                let text = item.get("value").and_then(Value::as_str);
                match text.filter(|s| !s.trim().is_empty()) {
                    Some(t) => json!({"role": "user", "content": t}),
                    None => {
                        return Ok(
                            json!({"translate": false, "item_config": item_cfg, "deferred": deferred}),
                        )
                    }
                }
            };
            Ok(json!({
                "translate": true,
                "deferred": deferred,
                "item_config": item_cfg,
                "projection": projection,
            }))
        }
        other => Err(RpcError::value_error(format!(
            "unknown input_translation_plan mode: {other}"
        ))),
    }
}

pub fn dispatch_execution(op: &str, payload: &Value) -> RpcResult<Option<Value>> {
    match op {
        "execution_and_rounds.stamp_round_costs_plan" => Ok(Some(stamp_round_costs_plan(payload)?)),
        "execution_and_rounds.round_evidence_plan" => Ok(Some(round_evidence_plan(payload)?)),
        "execution_and_rounds.committed_steers_plan" => Ok(Some(committed_steers_plan(payload)?)),
        "execution_and_rounds.input_translation_plan" => Ok(Some(input_translation_plan(payload)?)),
        _ => Ok(None),
    }
}

// ═══════════════════════════════════════════════════════════════════════════
//  3. runtime_and_workspace.* (executor_image/_register,
//     command_control_transport, entry)
// ═══════════════════════════════════════════════════════════════════════════

fn executor_image_register_meta(payload: &Value) -> RpcResult<Value> {
    let stage = payload
        .get("stage")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error("stage is required"))?;

    match stage {
        "prepare" => {
            let empty = Map::new();
            let args = payload
                .get("fn_args")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            let prompt = args.get("prompt").and_then(Value::as_str).unwrap_or("");
            let aspect_ratio = args
                .get("aspect_ratio")
                .and_then(Value::as_str)
                .unwrap_or("1:1");
            let resolution = args
                .get("resolution")
                .and_then(Value::as_str)
                .unwrap_or("1K");
            let output_path = args
                .get("output_path")
                .and_then(Value::as_str)
                .unwrap_or("");
            let source_image = args
                .get("source_image")
                .and_then(Value::as_str)
                .unwrap_or("");
            let svg_convert = args.get("svg").is_some_and(py_truthy);

            if prompt.is_empty() {
                return Ok(json!({
                    "empty_prompt": true,
                    "meta": {
                        "toolName": "generate_image",
                        "imagePrompt": "",
                        "imageError": "No prompt provided",
                        "imageAspectRatio": aspect_ratio,
                        "imageResolution": resolution,
                        "badge": "failed",
                    },
                    "tool_content": "Error: No image prompt provided.",
                }));
            }
            let prompt_100: String = prompt.chars().take(100).collect();
            let prompt_80: String = prompt.chars().take(80).collect();
            let is_edit = payload
                .get("has_resolved_source")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let source_display_url = if is_edit
                && (source_image.starts_with("/api/images/")
                    || source_image.starts_with("http://")
                    || source_image.starts_with("https://"))
            {
                source_image
            } else {
                ""
            };
            let image_mode = if is_edit { "edit" } else { "generate" };
            let badge_text = if is_edit {
                "editing…"
            } else {
                "generating…"
            };
            Ok(json!({
                "empty_prompt": false,
                "prompt": prompt,
                "prompt_80": prompt_80,
                "aspect_ratio": aspect_ratio,
                "resolution": resolution,
                "output_path": output_path,
                "source_image": source_image,
                "svg_convert": svg_convert,
                "is_edit": is_edit,
                "image_mode": image_mode,
                "source_display_url": source_display_url,
                "running_meta": {
                    "toolName": "generate_image",
                    "imagePrompt": prompt_100,
                    "imageAspectRatio": aspect_ratio,
                    "imageResolution": resolution,
                    "imageMode": image_mode,
                    "imageSourceUrl": source_display_url,
                    "badge": badge_text,
                },
            }))
        }
        "rate_limited" => {
            let retry_count = payload
                .get("retry_count")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let prompt = payload.get("prompt").and_then(Value::as_str).unwrap_or("");
            let prompt_100: String = prompt.chars().take(100).collect();
            Ok(json!({
                "meta": {
                    "toolName": "generate_image",
                    "imagePrompt": prompt_100,
                    "imageAspectRatio": payload.get("aspect_ratio").and_then(Value::as_str).unwrap_or("1:1"),
                    "imageResolution": payload.get("resolution").and_then(Value::as_str).unwrap_or("1K"),
                    "imageMode": payload.get("image_mode").and_then(Value::as_str).unwrap_or("generate"),
                    "imageSourceUrl": payload.get("source_display_url").and_then(Value::as_str).unwrap_or(""),
                    "badge": format!("rate limited, retrying (#{retry_count})…"),
                }
            }))
        }
        "failed" => {
            let prompt = payload.get("prompt").and_then(Value::as_str).unwrap_or("");
            let error_msg = payload
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("Unknown error");
            Ok(json!({
                "meta": {
                    "toolName": "generate_image",
                    "imagePrompt": prompt,
                    "imageError": error_msg,
                    "imageAspectRatio": payload.get("aspect_ratio").and_then(Value::as_str).unwrap_or("1:1"),
                    "imageResolution": payload.get("resolution").and_then(Value::as_str).unwrap_or("1K"),
                    "imageMode": payload.get("image_mode").and_then(Value::as_str).unwrap_or("generate"),
                    "imageSourceUrl": payload.get("source_display_url").and_then(Value::as_str).unwrap_or(""),
                    "badge": "failed",
                },
                "tool_content": format!("Image generation failed: {error_msg}"),
            }))
        }
        other => Err(RpcError::value_error(format!(
            "unknown executor_image_register_meta stage: {other}"
        ))),
    }
}

fn control_transport_plan(payload: &Value) -> RpcResult<Value> {
    let mode = payload
        .get("mode")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error("mode is required"))?;

    match mode {
        "build_call_request" => {
            let endpoint = payload
                .get("endpoint")
                .and_then(Value::as_object)
                .ok_or_else(|| RpcError::value_error("endpoint must be an object"))?;
            let format = payload.get("format").cloned().unwrap_or(Value::Null);
            let identity = payload
                .get("request_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let method = payload.get("method").and_then(Value::as_str).unwrap_or("");
            let task_id = payload.get("task_id").cloned().unwrap_or(Value::Null);
            let user_id = payload.get("user_id").cloned().unwrap_or(Value::Null);
            let params = payload
                .get("params")
                .filter(|v| !v.is_null())
                .cloned()
                .unwrap_or_else(|| json!({}));
            let base_seconds = payload
                .get("response_seconds")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let now_wall = payload
                .get("now_wall")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let now_mono = payload
                .get("now_mono")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let mut seconds = base_seconds;
            if let Some(dl_ms) = payload.get("deadline_unix_ms").and_then(Value::as_f64) {
                seconds = seconds.min((dl_ms / 1000.0 - now_wall).max(0.0));
            }
            let deadline_mono = now_mono + seconds;
            let deadline_unix_ms = ((now_wall + seconds) * 1000.0) as i64;
            let request = json!({
                "format": format,
                "serviceId": endpoint.get("serviceId").cloned().unwrap_or(Value::Null),
                "token": endpoint.get("token").cloned().unwrap_or(Value::Null),
                "requestId": identity,
                "ownerId": user_id,
                "method": method,
                "taskId": task_id,
                "params": params,
                "deadlineUnixMs": deadline_unix_ms,
            });
            Ok(json!({
                "request": request,
                "deadline_mono": deadline_mono,
                "seconds": seconds,
            }))
        }
        "validate_response" => {
            let response = payload.get("response").and_then(Value::as_object);
            let expected_fields: HashSet<String> = payload
                .get("response_fields")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            let Some(resp) = response else {
                return Ok(json!({"ok": false}));
            };
            let actual_fields: HashSet<String> = resp.keys().cloned().collect();
            if actual_fields != expected_fields {
                return Ok(json!({"ok": false}));
            }
            if resp.get("format") != payload.get("format")
                || resp.get("requestId") != payload.get("request_id")
                || resp.get("error").is_some_and(|v| !v.is_null())
            {
                return Ok(json!({"ok": false}));
            }
            let method = payload.get("method").and_then(Value::as_str).unwrap_or("");
            let owner_methods: HashSet<String> = payload
                .get("owner_methods")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            let md_fields: HashSet<String> = payload
                .get("manual_detect_result_fields")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            let md_max = payload
                .get("manual_detect_result_max")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize;
            let result = resp.get("result").unwrap_or(&Value::Null);
            let result_ok =
                valid_control_result(method, result, &owner_methods, &md_fields, md_max);
            Ok(json!({
                "ok": result_ok,
                "result": if result_ok { result.clone() } else { Value::Null },
            }))
        }
        "classify_serve_request" => {
            let authenticated = payload
                .get("authenticated")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let request_valid = payload
                .get("request_valid")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let closing = payload
                .get("closing")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !authenticated || !request_valid {
                return Ok(json!({
                    "action": "refuse",
                    "error": "control_refused",
                }));
            }
            let deadline_unix_ms = payload
                .get("deadline_unix_ms")
                .and_then(strict_i64)
                .unwrap_or(0);
            let now_unix_ms = payload.get("now_unix_ms").and_then(strict_i64).unwrap_or(0);
            if closing || deadline_unix_ms <= now_unix_ms {
                return Ok(json!({
                    "action": "unavailable",
                    "error": "control_unavailable",
                }));
            }
            let method = payload.get("method").and_then(Value::as_str).unwrap_or("");
            if method == "manual_detect" {
                let now_wall = payload
                    .get("now_wall")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0);
                let now_mono = payload
                    .get("now_mono")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0);
                let detect_seconds = payload
                    .get("detect_response_seconds")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0);
                let new_deadline =
                    now_mono + detect_seconds.min((deadline_unix_ms as f64) / 1000.0 - now_wall);
                return Ok(json!({
                    "action": "invoke_detect",
                    "deadline_mono": new_deadline,
                }));
            }
            Ok(json!({"action": "invoke_joined"}))
        }
        other => Err(RpcError::value_error(format!(
            "unknown control_transport_plan mode: {other}"
        ))),
    }
}

fn entry_assemble_result(payload: &Value) -> RpcResult<Value> {
    let mode = payload
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("assemble");

    match mode {
        "assemble" => {
            let empty = Map::new();
            let task = payload
                .get("task")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            let usage = task
                .get("usage")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let tool_calls = task
                .get("toolRounds")
                .and_then(Value::as_array)
                .and_then(|rounds| rounds.last())
                .and_then(Value::as_object)
                .and_then(|last| last.get("tool_calls"))
                .filter(|v| py_truthy(v))
                .cloned()
                .unwrap_or_else(|| json!([]));
            let stream_state = task
                .get("streamState")
                .filter(|v| py_truthy(v))
                .map(|v| match v {
                    Value::String(s) => Value::String(s.clone()),
                    other => Value::String(other.to_string()),
                })
                .unwrap_or(Value::Null);
            Ok(json!({
                "content": task.get("content").and_then(Value::as_str).unwrap_or(""),
                "thinking": task.get("thinking").and_then(Value::as_str).unwrap_or(""),
                "tool_calls": tool_calls,
                "usage": usage,
                "stream_state": stream_state,
                "error": task.get("error").cloned().unwrap_or(Value::Null),
                "task_id": task.get("id").and_then(Value::as_str).unwrap_or(""),
                "status": task.get("status").and_then(Value::as_str).unwrap_or(""),
            }))
        }
        "synthetic_done" => {
            let finish_reason = payload
                .get("finish_reason")
                .and_then(Value::as_str)
                .unwrap_or("stop");
            Ok(json!({
                "type": "done",
                "finishReason": finish_reason,
                "streamState": payload.get("stream_state").cloned().unwrap_or(Value::Null),
                "usage": payload.get("usage").filter(|v| py_truthy(v)).cloned().unwrap_or_else(|| json!({})),
                "error": payload.get("error").cloned().unwrap_or(Value::Null),
            }))
        }
        "timeout_event" => {
            let timeout_s = payload
                .get("timeout_s")
                .cloned()
                .unwrap_or_else(|| json!(0));
            let ts_str = match &timeout_s {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            Ok(json!({
                "type": "done",
                "finishReason": "error",
                "error": {
                    "kind": "timeout",
                    "message": format!("chat turn timed out after {ts_str}s"),
                },
            }))
        }
        other => Err(RpcError::value_error(format!(
            "unknown entry_assemble_result mode: {other}"
        ))),
    }
}

pub fn dispatch_runtime(op: &str, payload: &Value) -> RpcResult<Option<Value>> {
    match op {
        "runtime_and_workspace.executor_image_register_meta" => {
            Ok(Some(executor_image_register_meta(payload)?))
        }
        "runtime_and_workspace.control_transport_plan" => {
            Ok(Some(control_transport_plan(payload)?))
        }
        "runtime_and_workspace.entry_assemble_result" => Ok(Some(entry_assemble_result(payload)?)),
        _ => Ok(None),
    }
}

// ═══════════════════════════════════════════════════════════════════════════
//  4. delivery_and_events.* (message_input_receipts)
// ═══════════════════════════════════════════════════════════════════════════

fn receipt_validate_and_classify(payload: &Value) -> RpcResult<Value> {
    let mode = payload
        .get("mode")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error("mode is required"))?;

    match mode {
        "classify_rejection" => {
            let error_kind = payload
                .get("error_kind")
                .and_then(Value::as_str)
                .unwrap_or("other");
            let error_category = payload
                .get("error_category")
                .and_then(Value::as_str)
                .unwrap_or("");
            let swarm_run_id = payload.get("swarm_run_id").cloned().unwrap_or(Value::Null);

            let (category, run) = match error_kind {
                "run_message_error" => (error_category.to_string(), swarm_run_id),
                "carrier_scope_error" => {
                    let run_val = if error_category.starts_with("swarm_") {
                        swarm_run_id
                    } else {
                        Value::Null
                    };
                    (error_category.to_string(), run_val)
                }
                "project_message_error" => ("project_scope_or_sender".to_string(), Value::Null),
                "storage_error" => ("storage_error".to_string(), Value::Null),
                _ => ("unexpected_validation_error".to_string(), Value::Null),
            };
            Ok(json!({
                "category": category,
                "run": run,
            }))
        }
        "group_and_check_carriers" => {
            let witnesses = payload
                .get("witnesses")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let carried = payload
                .get("carried")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let empty_map = Map::new();
            let matches = payload
                .get("matches")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map);

            let mut index: HashMap<(String, String), Vec<Value>> = HashMap::new();
            for w in witnesses {
                let Some(wobj) = w.as_object() else {
                    continue;
                };
                let fam = wobj
                    .get("family")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if let Some(ids) = wobj.get("ids").and_then(Value::as_array) {
                    for id_val in ids {
                        let id_s = match id_val {
                            Value::String(s) => s.clone(),
                            other => other.to_string(),
                        };
                        index
                            .entry((fam.clone(), id_s))
                            .or_default()
                            .push(w.clone());
                    }
                }
            }

            let gather = |family: &str| -> Vec<Value> {
                let mut out: Vec<Value> = Vec::new();
                if let Some(m_ids) = matches.get(family).and_then(Value::as_array) {
                    for id_val in m_ids {
                        let id_s = match id_val {
                            Value::String(s) => s.clone(),
                            other => other.to_string(),
                        };
                        if let Some(ws) = index.get(&(family.to_string(), id_s)) {
                            out.extend(ws.iter().cloned());
                        }
                    }
                }
                for cw in carried {
                    if cw.get("family").and_then(Value::as_str) == Some(family) {
                        out.push(cw.clone());
                    }
                }
                out
            };

            let swarm = gather("swarm");
            let project = gather("project");

            let swarm_mailboxes: Vec<Value> = swarm
                .iter()
                .map(|w| w.get("mailbox").cloned().unwrap_or(Value::Null))
                .collect();
            let project_mailboxes: Vec<Value> = project
                .iter()
                .map(|w| w.get("mailbox").cloned().unwrap_or(Value::Null))
                .collect();

            Ok(json!({
                "has_swarm": !swarm.is_empty(),
                "has_project": !project.is_empty(),
                "swarm_mailboxes": swarm_mailboxes,
                "project_mailboxes": project_mailboxes,
            }))
        }
        other => Err(RpcError::value_error(format!(
            "unknown receipt_validate_and_classify mode: {other}"
        ))),
    }
}

pub fn dispatch_delivery(op: &str, payload: &Value) -> RpcResult<Option<Value>> {
    match op {
        "delivery_and_events.receipt_validate_and_classify" => {
            Ok(Some(receipt_validate_and_classify(payload)?))
        }
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn child_config_and_tool_policy_work() {
        let res = child_resolve_config_plan(&json!({
            "parent_config": {"model": "gpt-5", "memoryEnabled": true, "routing": {"tier": "fast"}},
            "parent_model": "gpt-5",
            "parent_requested_model_ref": {"id": "gpt-5"},
            "model": "gpt-5",
            "project_path": "/proj",
            "thinking_enabled": true,
        }))
        .unwrap();
        assert_eq!(res["ok"], true);
        assert_eq!(res["need_native_child_model_resolution"], false);
        assert_eq!(res["cfg"]["humanGuidanceEnabled"], false);
        assert_eq!(res["cfg"]["preset"], "");
        assert_eq!(res["cfg"]["effort"], "");
        assert_eq!(res["cfg"]["modelRef"], json!({"id": "gpt-5"}));

        let pol = child_filter_conversation_tool_policy(&json!({
            "parent_config": {
                "_executableToolCatalog": [
                    {"function": {"name": "read_files"}},
                    {"function": {"name": "ask_human"}}
                ]
            },
            "tools": [],
            "parent_tool_schema": [{"function": {"name": "read_files"}}],
        }))
        .unwrap();
        assert_eq!(pol["_toolSearchCatalogSize"], 1);
        assert_eq!(pol["_toolInitialVisibleNames"], json!(["read_files"]));
    }

    #[test]
    fn spawn_and_invocation_guards_work() {
        let sp = spawn_worker_entry_plan(&json!({
            "mode": "check_entry",
            "status": "pending",
            "aborted": true,
        }))
        .unwrap();
        assert_eq!(sp["action"], "raise_aborted");

        let dl = invocation_guard_plan(&json!({
            "mode": "stop_envelope",
            "reason": "stalled",
            "silent_seconds": 12.34,
            "stall_timeout": 30.0,
        }))
        .unwrap();
        assert_eq!(
            dl["detail"],
            "Invocation stalled: no model or tool progress was observed for 12.3s (stall threshold 30s)"
        );
        assert_eq!(dl["evidence"]["stallTimeoutSeconds"], 30.0);

        let err = invocation_guard_plan(&json!({
            "mode": "validate_execute",
            "task_id": "t1",
            "policy_is_child": false,
            "task_is_child": true,
        }))
        .unwrap_err();
        assert_eq!(err.error_type, "ValueError");
    }

    #[test]
    fn round_costs_and_evidence_and_steers() {
        let plan = stamp_round_costs_plan(&json!({
            "mode": "plan",
            "model": "claude",
            "task_provider_id": "p1",
            "api_rounds": [
                {"usage": {"prompt_tokens": 100, "completion_tokens": 50, "_dispatch": {"attempt_started_at_unix_ns": 1_700_000_000_000_000_000i64}}},
                {"usage": {"prompt_tokens": 100, "completion_tokens": 50, "cache_read_input_tokens": 20}},
            ],
            "identities": [["r1"], ["r1"]],
        }))
        .unwrap();
        let cands = plan["candidates"].as_array().unwrap();
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0]["index"], 0);
        assert_eq!(cands[0]["usage"]["cache_read_input_tokens"], 20);
        assert_eq!(cands[0]["request_ms"], 1_700_000_000_000i64);

        let ev_ref = round_evidence_plan(&json!({
            "mode": "begin_ref",
            "task_id": "t1",
            "round_num": 2,
            "previous": {"taskId": "t1", "roundNum": 1, "turn": "request:abc"},
            "nonce": "xyz",
        }))
        .unwrap();
        assert_eq!(ev_ref["ref"]["turn"], "request:abc");

        let steer = committed_steers_plan(&json!({
            "mode": "taken_blocks",
            "pending": [{"blockId": "b1"}],
            "records": [{"blockId": "b2", "deliveryState": "queued"}, {"blockId": "b3", "deliveryState": "pending"}],
        }))
        .unwrap();
        assert_eq!(steer["taken"], json!(["b1", "b2"]));
    }

    #[test]
    fn executor_image_control_transport_entry_and_receipts() {
        let img = executor_image_register_meta(&json!({
            "stage": "prepare",
            "fn_args": {"prompt": "a cat", "source_image": "https://example.com/a.png"},
            "has_resolved_source": true,
        }))
        .unwrap();
        assert_eq!(img["empty_prompt"], false);
        assert_eq!(img["image_mode"], "edit");
        assert_eq!(img["running_meta"]["badge"], "editing…");

        let ctrl = control_transport_plan(&json!({
            "mode": "classify_serve_request",
            "authenticated": true,
            "request_valid": true,
            "closing": false,
            "deadline_unix_ms": 2000,
            "now_unix_ms": 1000,
            "method": "stop",
        }))
        .unwrap();
        assert_eq!(ctrl["action"], "invoke_joined");

        let ent = entry_assemble_result(&json!({
            "mode": "assemble",
            "task": {"id": "t1", "status": "done", "content": "ok", "toolRounds": [{"tool_calls": [{"id": "c1"}]}]},
        }))
        .unwrap();
        assert_eq!(ent["tool_calls"][0]["id"], "c1");

        let rc = receipt_validate_and_classify(&json!({
            "mode": "classify_rejection",
            "error_kind": "carrier_scope_error",
            "error_category": "swarm_mailbox_mismatch",
            "swarm_run_id": "run-9",
        }))
        .unwrap();
        assert_eq!(rc["category"], "swarm_mailbox_mismatch");
        assert_eq!(rc["run"], "run-9");
    }
}
