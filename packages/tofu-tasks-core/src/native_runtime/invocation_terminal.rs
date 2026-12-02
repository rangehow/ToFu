//! Pure-Rust ops for `lib/tasks_pkg/native_invocation.py` and
//! `lib/tasks_pkg/native_terminal.py`.

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::error::{RpcError, RpcResult};
use crate::native_runtime::{
    nonempty_str, opt_str, py_json_dumps, py_truthy, sha256_hex, strict_bool, strict_i64,
    strict_u64, OUTPUT_LIMIT_FINISH_REASONS,
};

const TERMINAL_PROJECTION_FIELDS: &[&str] = &[
    "status",
    "content",
    "thinking",
    "finishReason",
    "error",
    "_contentEpoch",
    "_attemptId",
    "usage",
    "cost",
    "apiRounds",
    "_nativePricingRequired",
    "_billingUserId",
    "_billing_reservation_micro",
    "_nativeBillingSettlement",
    "_silentTurn",
    "_silentTurnIdentity",
    "_silentTextCandidate",
];

fn invocation_init_validate(payload: &Value) -> RpcResult<Value> {
    let owners_valid = payload
        .get("owners_valid")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let pending_calls = strict_i64(payload.get("pending_calls"));
    let pending_bytes = strict_i64(payload.get("pending_bytes"));
    if !owners_valid || pending_calls.is_none_or(|n| n <= 0) || pending_bytes.is_none_or(|n| n <= 0)
    {
        return Err(RpcError::native_configuration_error(
            "native invocation requires explicit application owners",
        ));
    }

    let Some(transient) = strict_bool(payload.get("transient")) else {
        return Err(RpcError::native_configuration_error(
            "native transient invocation cannot acquire durable ports",
        ));
    };
    let config = payload.get("configuration").and_then(Value::as_object);
    let actor_cp =
        config.is_some_and(|c| c.get("checkpoint_actor_account") == Some(&Value::Bool(true)));
    let has_cp_policy = payload
        .get("has_checkpoint_policy")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let has_cp_factory = payload
        .get("has_checkpoint_factory")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if transient && !actor_cp && (has_cp_policy || has_cp_factory) {
        return Err(RpcError::native_configuration_error(
            "native transient invocation cannot acquire durable ports",
        ));
    }

    if payload.get("has_flow_scheduler") == Some(&Value::Bool(true))
        && payload.get("flow_scheduler_valid") != Some(&Value::Bool(true))
    {
        return Err(RpcError::native_configuration_error(
            "native Flow scheduler is not issued",
        ));
    }

    let has_fee_target = payload
        .get("has_fee_transfer_target")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let has_pricing = payload
        .get("has_pricing_resolver")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if has_fee_target && (!transient || !has_pricing) {
        return Err(RpcError::native_configuration_error(
            "native child fee transfer requires priced transient composition",
        ));
    }

    let cp_factory_callable = payload
        .get("checkpoint_factory_callable")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if has_cp_factory && (!cp_factory_callable || has_cp_policy) {
        return Err(RpcError::native_configuration_error(
            "native invocation has one checkpoint composition owner",
        ));
    }

    let has_cp_prep = payload
        .get("has_checkpoint_preparation")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let cp_prep_callable = payload
        .get("checkpoint_preparation_callable")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if has_cp_prep && (!cp_prep_callable || !has_cp_factory) {
        return Err(RpcError::native_configuration_error(
            "native checkpoint preparation requires its ordinary factory",
        ));
    }

    if let Some(profile) = payload.get("compiled_profile") {
        let raw = py_json_dumps(profile, true, false, false)?;
        let config_bytes = strict_u64(payload.get("configuration_bytes")).unwrap_or(0) as usize;
        if raw.len() > config_bytes {
            return Err(RpcError::native_configuration_error(
                "native invocation profile exceeds host bound",
            ));
        }
        if payload.get("has_goal_recovery") == Some(&Value::Bool(true)) {
            let gr_valid = payload
                .get("goal_recovery_valid")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let prof_obj = profile.as_object();
            let prof_actor = prof_obj
                .is_some_and(|p| p.get("checkpoint_actor_account") == Some(&Value::Bool(true)));
            let prof_shared = prof_obj
                .is_some_and(|p| p.get("checkpoint_shared_account") == Some(&Value::Bool(true)));
            if !gr_valid || transient || !has_cp_factory || !prof_actor || !prof_shared {
                return Err(RpcError::native_configuration_error(
                    "native Goal recovery requires explicit root actor checkpoint composition",
                ));
            }
        }
        return Ok(json!({"raw_profile": raw}));
    }

    Ok(json!({"ok": true}))
}

fn invocation_resolve_child_model_guard(payload: &Value) -> RpcResult<Value> {
    let phase = payload
        .get("phase")
        .and_then(Value::as_str)
        .unwrap_or("parent");
    if phase == "parent" {
        let account_valid = payload
            .get("account_valid")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let transient = payload
            .get("transient")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let has_pricing = payload
            .get("has_pricing_resolver")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let is_self = payload
            .get("is_self")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let parent_id = payload.get("parent_id").and_then(Value::as_str);
        let profile_epoch = payload.get("profile_epoch").and_then(Value::as_str);
        let parent_status = payload.get("parent_status").and_then(Value::as_str);
        let parent_user_id = strict_i64(payload.get("parent_user_id"));
        let owner = strict_i64(payload.get("owner"));
        let principal_eq = payload
            .get("principal_eq")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let authorizes_owner = payload
            .get("authorizes_model_owner")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let model = nonempty_str(payload.get("model"));

        if !account_valid
            || (!transient && !has_pricing)
            || !is_self
            || parent_id.is_none()
            || parent_id != profile_epoch
            || !matches!(parent_status, Some("pending" | "running"))
            || owner.is_none()
            || parent_user_id != owner
            || !principal_eq
            || !authorizes_owner
            || model.is_none()
        {
            return Err(RpcError::native_configuration_error(
                "native child model selection requires its owned parent",
            ));
        }
        return Ok(json!({"ok": true}));
    }

    // phase == "checkpoint_routes"
    let has_cp = payload
        .get("has_checkpoint")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let allows_child_routes = payload
        .get("checkpoint_child_routes")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if has_cp && !allows_child_routes {
        return Err(RpcError::native_configuration_error(
            "native child model routes require explicit checkpoint support",
        ));
    }
    Ok(json!({"ok": true}))
}

fn invocation_bind_child_plan(payload: &Value) -> RpcResult<Value> {
    let transient = payload
        .get("transient")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let has_pricing = payload
        .get("has_pricing_resolver")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let parent_task_id = payload.get("parent_task_id").and_then(Value::as_str);
    let child_parent_id = payload.get("child_parent_task_id").and_then(Value::as_str);
    let Some(profile) = payload.get("profile").and_then(Value::as_object) else {
        return Err(RpcError::native_configuration_error(
            "native child requires its own issued transient authority",
        ));
    };
    let profile_epoch = profile.get("epoch").and_then(Value::as_str);
    let child_lifetime_ok = payload
        .get("child_lifetime_ok")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let group_valid = payload
        .get("group_valid")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let selection_valid = payload
        .get("selection_valid")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let pin_matches = payload
        .get("pin_matches")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let child_status = payload.get("child_status").and_then(Value::as_str);
    let child_user_id = strict_i64(payload.get("child_user_id"));
    let owner = strict_i64(payload.get("owner"));
    let route_owner = strict_i64(payload.get("route_owner_user_id"));
    let route_tenant = opt_str(payload.get("route_tenant_id"));
    let principal_tenant = opt_str(payload.get("principal_tenant_id"));

    if (!transient && !has_pricing)
        || parent_task_id.is_none()
        || child_parent_id != parent_task_id
        || profile_epoch != parent_task_id
        || !child_lifetime_ok
        || !group_valid
        || !selection_valid
        || !pin_matches
        || child_status != Some("pending")
        || owner.is_none()
        || child_user_id != owner
        || route_owner != child_user_id
        || route_tenant != principal_tenant
    {
        return Err(RpcError::native_configuration_error(
            "native child requires its own issued transient authority",
        ));
    }

    if has_pricing {
        let has_cp = payload
            .get("has_checkpoint")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let tree_usage = profile.get("checkpoint_tree_usage") == Some(&Value::Bool(true));
        let actor_account = profile.get("checkpoint_actor_account") == Some(&Value::Bool(true));
        if has_cp && !tree_usage && !actor_account {
            return Err(RpcError::native_configuration_error(
                "native priced child journal transfer is not admitted",
            ));
        }
        if payload.get("parent_matches_id") != Some(&Value::Bool(true)) {
            return Err(RpcError::native_configuration_error(
                "native priced child requires the parent fee receiver",
            ));
        }
    }

    let child_id = payload
        .get("child_id")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::key_error("id"))?;
    let mut cfg = profile.clone();
    cfg.insert("epoch".to_string(), Value::String(child_id.to_string()));
    let actor_checkpoint = cfg.get("checkpoint_actor_account") == Some(&Value::Bool(true));
    if actor_checkpoint && payload.get("invocation_storage_free") != Some(&Value::Bool(false)) {
        return Err(RpcError::native_configuration_error(
            "native actor checkpoint requires registered conversation lineage",
        ));
    }
    let removed: &[&str] = if actor_checkpoint {
        &["checkpoint_tree_usage", "checkpoint_child_routes"]
    } else {
        &[
            "checkpoint_tree_usage",
            "checkpoint_shared_account",
            "checkpoint_frame_bytes",
            "checkpoint_child_routes",
        ]
    };
    for field in removed {
        cfg.remove(*field);
    }
    let mut tp = cfg
        .get("terminal_persistence")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    tp.insert(
        "operation_id".to_string(),
        Value::String(format!("native-child:{child_id}")),
    );
    cfg.insert("terminal_persistence".to_string(), Value::Object(tp));

    let frame_bytes = strict_u64(payload.get("budget_frame_bytes")).unwrap_or(0);
    let config_bytes = strict_u64(payload.get("budget_configuration_bytes")).unwrap_or(0);

    Ok(json!({
        "configuration": Value::Object(cfg),
        "actor_checkpoint": actor_checkpoint,
        "resource_policy_frame_max": frame_bytes.min(config_bytes),
    }))
}

fn invocation_run_prepared_plan(payload: &Value) -> RpcResult<Value> {
    if payload.get("lifetime_ok") != Some(&Value::Bool(true)) {
        return Err(RpcError::native_configuration_error(
            "native invocation task lifetime differs",
        ));
    }
    let profile = payload.get("profile").and_then(Value::as_object);
    let needs_execution_budget = profile.is_some_and(|p| p.contains_key("model_control"));
    let has_pricing = payload
        .get("has_pricing_resolver")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let has_billing_user = payload
        .get("has_billing_user_id")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let prefix = payload
        .get("checkpoint_api_rounds")
        .and_then(Value::as_array);
    let has_prefix = prefix.is_some_and(|p| !p.is_empty());

    let mut needs_legacy_stamp = false;
    let mut stamped_rows: Option<Vec<Value>> = None;
    let mut needs_restore_invoice_prefix = false;
    let mut use_detached_invoice_task = false;
    let mut check_prefix_billing = false;

    if has_pricing && has_billing_user && has_prefix {
        check_prefix_billing = true;
        let prefix_slice = prefix.unwrap();
        needs_legacy_stamp = prefix_slice
            .iter()
            .any(|row| row.as_object().is_some_and(|o| !py_truthy(o.get("taskId"))));
        if needs_legacy_stamp {
            if let Some(source_task_id) = payload.get("source_task_id").and_then(Value::as_str) {
                let api_rounds = payload.get("api_rounds").and_then(Value::as_array);
                let exact_match = api_rounds.is_some_and(|rows| {
                    rows.len() == prefix_slice.len() && rows.as_slice() == prefix_slice.as_slice()
                });
                if !exact_match {
                    return Err(RpcError::value_error(
                        "legacy invoice admission requires the exact pristine prefix",
                    ));
                }
                let mut detached = prefix_slice.clone();
                for row in &mut detached {
                    if let Some(obj) = row.as_object_mut() {
                        if !py_truthy(obj.get("taskId")) {
                            obj.insert(
                                "taskId".to_string(),
                                Value::String(source_task_id.to_string()),
                            );
                        }
                    }
                }
                stamped_rows = Some(detached);
            }
        }
        let has_billable = prefix_slice.iter().any(|row| {
            row.as_object()
                .is_some_and(|o| py_truthy(o.get("billableTaskId")))
        });
        let has_cp_policy = payload
            .get("has_checkpoint_policy")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let has_cp_factory = payload
            .get("has_checkpoint_factory")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let cp_tree_usage =
            profile.is_some_and(|p| p.get("checkpoint_tree_usage") == Some(&Value::Bool(true)));
        needs_restore_invoice_prefix = has_billable && !has_cp_policy && !has_cp_factory;
        use_detached_invoice_task =
            has_billable && cp_tree_usage && (has_cp_policy || has_cp_factory);
    }

    Ok(json!({
        "needs_execution_budget": needs_execution_budget,
        "check_prefix_billing": check_prefix_billing,
        "needs_legacy_stamp": needs_legacy_stamp,
        "stamped_rows": stamped_rows,
        "needs_restore_invoice_prefix": needs_restore_invoice_prefix,
        "use_detached_invoice_task": use_detached_invoice_task,
    }))
}

fn terminal_project_validate(payload: &Value) -> RpcResult<Value> {
    let req_task_id = payload.get("req_task_id").and_then(Value::as_str);
    let task_id = payload.get("task_id").and_then(Value::as_str);
    let task_user_id = strict_i64(payload.get("task_user_id"));
    let req_owner = strict_i64(payload.get("req_owner"));
    let task_status = payload.get("task_status").and_then(Value::as_str);

    if task_id.is_none()
        || req_task_id != task_id
        || task_user_id.is_none()
        || req_owner != task_user_id
        || !matches!(task_status, Some("pending" | "running"))
    {
        return Err(RpcError::value_error(
            "native terminal projection requires an owned live task",
        ));
    }

    let Some(event) = payload.get("event").and_then(Value::as_object) else {
        return Err(RpcError::value_error(
            "native terminal projection outcome invalid",
        ));
    };
    let status = event.get("status").and_then(Value::as_str);
    let ev_type = event.get("type").and_then(Value::as_str);
    if !matches!(status, Some("done" | "error" | "aborted")) || ev_type != status {
        return Err(RpcError::value_error(
            "native terminal projection outcome invalid",
        ));
    }
    let status = status.unwrap();

    let has_usage_summary = payload
        .get("has_usage_summary_json")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if has_usage_summary && status != "done" {
        return Err(RpcError::value_error(
            "native terminal usage summary requires success",
        ));
    }

    let has_execution = event.contains_key("execution");
    let execution_valid = payload
        .get("execution_valid")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    if has_execution && (status == "done" || !execution_valid) {
        return Err(RpcError::value_error(
            "native terminal observed execution invalid",
        ));
    }

    let mut reason = if status == "done" { "stop" } else { status };
    let mut final_content: Option<Value> = None;
    let mut final_thinking: Option<Value> = None;

    if status == "done" {
        let Some(result) = event.get("result").and_then(Value::as_object) else {
            return Err(RpcError::value_error("native terminal result invalid"));
        };
        if let Some(pr_val) = result.get("finish_reason") {
            if !pr_val.is_null() {
                let Some(pr) = pr_val.as_str() else {
                    return Err(RpcError::value_error(
                        "native terminal finish reason invalid",
                    ));
                };
                if !OUTPUT_LIMIT_FINISH_REASONS.contains(&pr) {
                    return Err(RpcError::value_error(
                        "native terminal finish reason invalid",
                    ));
                }
                reason = pr;
            }
        }
        let messages = result.get("messages").and_then(Value::as_array);
        let usages = result.get("usage").and_then(Value::as_array);
        let valid_hist = messages.is_some_and(|msgs| {
            !msgs.is_empty()
                && msgs.iter().all(Value::is_object)
                && msgs.last().is_some_and(|last| {
                    last.get("role").and_then(Value::as_str) == Some("assistant")
                        && !py_truthy(last.get("tool_calls"))
                })
        }) && usages.is_some_and(|u| u.iter().all(Value::is_object));
        if !valid_hist {
            return Err(RpcError::value_error(
                "native terminal history or usage invalid",
            ));
        }
        let last = messages.unwrap().last().unwrap().as_object().unwrap();
        let content = last.get("content");
        let thinking = last.get("reasoning_content");
        let content_ok = content.is_none_or(|v| v.is_null() || v.is_string());
        let thinking_ok = thinking.is_none_or(|v| v.is_null() || v.is_string());
        if !content_ok || !thinking_ok {
            return Err(RpcError::value_error("native terminal text invalid"));
        }
        final_content = content.cloned();
        final_thinking = thinking.cloned();
    } else if status == "error" {
        let err_ok = event
            .get("error")
            .and_then(Value::as_object)
            .is_some_and(|m| !m.is_empty());
        if !err_ok {
            return Err(RpcError::value_error(
                "native terminal error evidence missing",
            ));
        }
    }

    Ok(json!({
        "status": status,
        "reason": reason,
        "final_content": final_content.unwrap_or(Value::Null),
        "final_thinking": final_thinking.unwrap_or(Value::Null),
        "has_execution": has_execution,
    }))
}

fn terminal_projection_identity(payload: &Value) -> RpcResult<Value> {
    let fields = payload
        .get("fields")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut projection = Map::new();
    for key in TERMINAL_PROJECTION_FIELDS {
        projection.insert(
            (*key).to_string(),
            fields.get(*key).cloned().unwrap_or(Value::Null),
        );
    }
    let encoded = py_json_dumps(&Value::Object(projection), false, true, true)?;
    let digest_hex = sha256_hex(encoded.as_bytes());
    Ok(json!({"digest_hex": digest_hex}))
}

fn terminal_policy_init_validate(payload: &Value) -> RpcResult<Value> {
    if strict_bool(payload.get("transient")).is_none() {
        return Err(RpcError::value_error(
            "native terminal lifetime must be explicit",
        ));
    }
    let owner = strict_i64(payload.get("owner"));
    let task_user_id = strict_i64(payload.get("task_user_id"));
    let task_id = nonempty_str(payload.get("task_id"));
    let lifetime_ok = payload
        .get("lifetime_matches")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let task_status = payload.get("task_status").and_then(Value::as_str);
    if owner.is_none()
        || task_user_id != owner
        || task_id.is_none()
        || !lifetime_ok
        || !matches!(task_status, Some("pending" | "running"))
    {
        return Err(RpcError::value_error(
            "native terminal requires an owned live task with its declared lifetime",
        ));
    }
    let operation_id = nonempty_str(payload.get("operation_id"));
    let executor_valid = payload
        .get("executor_valid")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let project_callable = payload
        .get("project_callable")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let candidate_bytes = strict_i64(payload.get("candidate_bytes"));
    if operation_id.is_none()
        || !executor_valid
        || !project_callable
        || candidate_bytes.is_none_or(|n| n <= 0)
    {
        return Err(RpcError::value_error(
            "native terminal requires explicit bounded composition",
        ));
    }
    Ok(json!({"ok": true}))
}

fn terminal_persist_validate(payload: &Value) -> RpcResult<Value> {
    let owner = strict_i64(payload.get("owner"));
    let req_owner = strict_i64(payload.get("req_owner"));
    let task_id = payload.get("task_id").and_then(Value::as_str);
    let req_task_id = payload.get("req_task_id").and_then(Value::as_str);
    let operation_id = payload.get("operation_id").and_then(Value::as_str);
    let req_operation_id = payload.get("req_operation_id").and_then(Value::as_str);
    let attempt = strict_i64(payload.get("attempt"));

    if owner.is_none()
        || req_owner != owner
        || task_id.is_none()
        || req_task_id != task_id
        || operation_id.is_none()
        || req_operation_id != operation_id
        || attempt.is_none_or(|a| a < 1)
    {
        return Err(RpcError::value_error(
            "native terminal request identity mismatch",
        ));
    }

    let event_json = payload
        .get("event_json")
        .and_then(Value::as_str)
        .unwrap_or("");
    let receipt_json = payload
        .get("receipt_json")
        .and_then(Value::as_str)
        .unwrap_or("");
    let usage_summary_json = payload
        .get("usage_summary_json")
        .and_then(Value::as_str)
        .unwrap_or("");
    let candidate_bytes = strict_u64(payload.get("candidate_bytes")).unwrap_or(0) as usize;
    if event_json.len() + receipt_json.len() + usage_summary_json.len() > candidate_bytes {
        return Err(RpcError::value_error(
            "native terminal candidate exceeds bound",
        ));
    }

    let event = payload.get("event").and_then(Value::as_object);
    let receipt = payload.get("receipt").and_then(Value::as_object);
    let status = event.and_then(|e| e.get("status")).and_then(Value::as_str);
    let ev_type = event.and_then(|e| e.get("type")).and_then(Value::as_str);
    let inv = receipt.and_then(|r| strict_bool(r.get("invariants_satisfied")));
    if event.is_none()
        || receipt.is_none()
        || !matches!(status, Some("done" | "error" | "aborted"))
        || ev_type != status
        || inv.is_none()
        || (inv == Some(false) && status != Some("error"))
    {
        return Err(RpcError::value_error(
            "native terminal candidate has no settled outcome",
        ));
    }

    let mut hasher = Sha256::new();
    hasher.update(event_json.as_bytes());
    hasher.update(b"\x00");
    hasher.update(receipt_json.as_bytes());
    hasher.update(b"\x00");
    hasher.update(usage_summary_json.as_bytes());
    let candidate_hex = hex::encode(hasher.finalize());

    if let Some(prev_hex) = payload
        .get("previous_candidate_hex")
        .and_then(Value::as_str)
    {
        if prev_hex != candidate_hex {
            return Err(RpcError::value_error("native terminal candidate changed"));
        }
    }

    Ok(json!({
        "candidate_hex": candidate_hex,
        "status": status.unwrap(),
    }))
}

fn terminal_commit_decision(payload: &Value) -> RpcResult<Value> {
    let Some(acknowledged) = strict_bool(payload.get("acknowledged")) else {
        return Err(RpcError::type_error(
            "native terminal writer must return an acknowledgement",
        ));
    };
    let reject_candidate = payload
        .get("reject_candidate")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let resource_refusal = payload
        .get("resource_refusal")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let workspace_rejected = payload
        .get("workspace_rejected")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if acknowledged {
        if reject_candidate || resource_refusal {
            return Ok(json!({
                "decision": "rejected",
                "set_accepted": false,
                "set_rejected": true,
                "set_pending": false,
                "set_retry_ready": false,
            }));
        }
        return Ok(json!({
            "decision": "accepted",
            "set_accepted": true,
            "set_rejected": false,
            "set_pending": false,
            "set_retry_ready": false,
        }));
    }

    if workspace_rejected {
        return Ok(json!({
            "decision": "rejected",
            "set_accepted": false,
            "set_rejected": true,
            "set_pending": false,
            "set_retry_ready": false,
        }));
    }
    Ok(json!({
        "decision": "retry",
        "set_accepted": false,
        "set_rejected": false,
        "set_pending": true,
        "set_retry_ready": true,
    }))
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "native_runtime.invocation_init_validate" => invocation_init_validate(payload),
        "native_runtime.invocation_resolve_child_model_guard" => {
            invocation_resolve_child_model_guard(payload)
        }
        "native_runtime.invocation_bind_child_plan" => invocation_bind_child_plan(payload),
        "native_runtime.invocation_run_prepared_plan" => invocation_run_prepared_plan(payload),
        "native_runtime.terminal_project_validate" => terminal_project_validate(payload),
        "native_runtime.terminal_projection_identity" => terminal_projection_identity(payload),
        "native_runtime.terminal_policy_init_validate" => terminal_policy_init_validate(payload),
        "native_runtime.terminal_persist_validate" => terminal_persist_validate(payload),
        "native_runtime.terminal_commit_decision" => terminal_commit_decision(payload),
        _ => Err(RpcError::value_error(format!(
            "unknown native_runtime invocation/terminal op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invocation_bind_child_strips_root_checkpoint_fields() {
        let res = dispatch(
            "native_runtime.invocation_bind_child_plan",
            &json!({
                "transient": false,
                "has_pricing_resolver": true,
                "parent_task_id": "root-1",
                "child_parent_task_id": "root-1",
                "child_id": "child-9",
                "child_lifetime_ok": true,
                "group_valid": true,
                "selection_valid": true,
                "pin_matches": true,
                "child_status": "pending",
                "child_user_id": 7,
                "owner": 7,
                "route_owner_user_id": 7,
                "route_tenant_id": "",
                "principal_tenant_id": "",
                "has_checkpoint": false,
                "parent_matches_id": true,
                "budget_frame_bytes": 1024,
                "budget_configuration_bytes": 2048,
                "profile": {
                    "epoch": "root-1",
                    "checkpoint_tree_usage": true,
                    "checkpoint_shared_account": true,
                    "checkpoint_frame_bytes": 4096,
                    "checkpoint_child_routes": true,
                    "terminal_persistence": {"attempts": 3, "ack_ms": 1000, "frame_bytes": 1024}
                }
            }),
        )
        .unwrap();
        assert_eq!(res["actor_checkpoint"], false);
        assert_eq!(res["configuration"]["epoch"], "child-9");
        assert_eq!(
            res["configuration"]["terminal_persistence"]["operation_id"],
            "native-child:child-9"
        );
        assert!(res["configuration"].get("checkpoint_tree_usage").is_none());
        assert!(res["configuration"]
            .get("checkpoint_shared_account")
            .is_none());
    }

    #[test]
    fn terminal_persist_validate_hashes_and_enforces_immutability() {
        let payload = json!({
            "owner": 1,
            "req_owner": 1,
            "task_id": "t1",
            "req_task_id": "t1",
            "operation_id": "op1",
            "req_operation_id": "op1",
            "attempt": 1,
            "event_json": "{\"type\":\"done\",\"status\":\"done\"}",
            "receipt_json": "{\"invariants_satisfied\":true}",
            "usage_summary_json": "",
            "candidate_bytes": 1024,
            "event": {"type": "done", "status": "done"},
            "receipt": {"invariants_satisfied": true},
            "previous_candidate_hex": null,
        });
        let r1 = dispatch("native_runtime.terminal_persist_validate", &payload).unwrap();
        assert_eq!(r1["status"], "done");
        let hex = r1["candidate_hex"].as_str().unwrap().to_string();
        assert_eq!(hex.len(), 64);

        let mut changed = payload.clone();
        changed["previous_candidate_hex"] = Value::String("0".repeat(64));
        let err = dispatch("native_runtime.terminal_persist_validate", &changed).unwrap_err();
        assert_eq!(err.message, "native terminal candidate changed");
    }

    #[test]
    fn terminal_commit_decision_rejects_non_bool() {
        let err = dispatch(
            "native_runtime.terminal_commit_decision",
            &json!({"acknowledged": 1}),
        )
        .unwrap_err();
        assert_eq!(err.error_type, "TypeError");
        assert_eq!(
            err.message,
            "native terminal writer must return an acknowledgement"
        );
    }
}
