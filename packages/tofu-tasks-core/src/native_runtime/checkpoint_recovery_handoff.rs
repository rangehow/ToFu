//! Pure-Rust ops for `lib/tasks_pkg/native_checkpoint.py`,
//! `lib/tasks_pkg/native_file_recovery.py`, and
//! `lib/tasks_pkg/native_goal_handoff.py`.

use std::collections::HashSet;

use serde_json::{json, Map, Value};

use crate::error::{RpcError, RpcResult};
use crate::native_runtime::{
    nonempty_str, py_json_dumps, py_truthy, strict_bool, strict_i64, strict_u64,
    CHECKPOINT_DOCUMENT_MAX_BYTES, GOAL_HANDOFF_ROW_HEADROOM_BYTES, RESPONSE_HEADROOM_BYTES,
};

fn checkpoint_lifetime_matches(payload: &Value) -> RpcResult<Value> {
    let registered = payload
        .get("registered_child")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let policy_is_none = payload
        .get("policy_is_none")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let policy_task_matches = payload
        .get("policy_task_matches")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let transient = payload
        .get("transient")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let empty = Map::new();
    let cfg = payload
        .get("configuration")
        .and_then(Value::as_object)
        .unwrap_or(&empty);

    let matches = if transient {
        if registered {
            policy_task_matches
                && cfg.get("checkpoint_actor_account") == Some(&Value::Bool(true))
                && cfg.get("checkpoint_shared_account") == Some(&Value::Bool(true))
        } else {
            policy_is_none && !cfg.keys().any(|k| k.starts_with("checkpoint_"))
        }
    } else {
        !registered && cfg.get("checkpoint_actor_account") != Some(&Value::Bool(true))
    };
    Ok(Value::Bool(matches))
}

fn checkpoint_init_validate(payload: &Value) -> RpcResult<Value> {
    let header_bytes = strict_u64(payload.get("header_bytes"));
    let snapshot_bytes = strict_u64(payload.get("snapshot_bytes"));
    if header_bytes.is_none_or(|v| v == 0 || v > CHECKPOINT_DOCUMENT_MAX_BYTES)
        || snapshot_bytes.is_none_or(|v| v == 0 || v > CHECKPOINT_DOCUMENT_MAX_BYTES)
    {
        return Err(RpcError::value_error(
            "native checkpoint exceeds document capacity",
        ));
    }

    let owner = strict_i64(payload.get("owner"));
    let task_user_id = strict_i64(payload.get("task_user_id"));
    let task_id = nonempty_str(payload.get("task_id"));
    let transient_runtime = py_truthy(payload.get("task_transient_runtime"));
    let registered_child = strict_bool(payload.get("registered_child"));
    let executor_valid = payload
        .get("executor_valid")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let epoch = nonempty_str(payload.get("epoch"));
    let binding = nonempty_str(payload.get("binding"));
    let token = nonempty_str(payload.get("token"));
    let identity_bytes = strict_i64(payload.get("identity_bytes"));
    let io_timeout_ms = strict_i64(payload.get("io_timeout_ms"));
    let restore_callable = payload
        .get("restore_callable")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let suspend = strict_bool(payload.get("suspend"));
    let recover_abandoned = strict_bool(payload.get("recover_abandoned"));
    let handoff_from_accepted = strict_bool(payload.get("handoff_from_accepted"));
    let tool_recovery_valid = payload
        .get("tool_recovery_valid")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let storage_valid = payload
        .get("storage_valid")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let reg = registered_child.unwrap_or(false);
    let rec = recover_abandoned.unwrap_or(false);
    let hoff = handoff_from_accepted.unwrap_or(false);

    if owner.is_none()
        || task_user_id != owner
        || task_id.is_none()
        || (transient_runtime && !reg)
        || !executor_valid
        || registered_child.is_none()
        || (reg && (!transient_runtime || rec || hoff))
        || epoch.is_none()
        || binding.is_none()
        || token.is_none()
        || identity_bytes.is_none_or(|v| v <= 0)
        || io_timeout_ms.is_none_or(|v| v <= 0)
        || !restore_callable
        || suspend.is_none()
        || recover_abandoned.is_none()
        || handoff_from_accepted.is_none()
        || (hoff && rec)
        || !tool_recovery_valid
        || !storage_valid
    {
        return Err(RpcError::value_error(
            "native checkpoints require owned selected storage, executor and recovery",
        ));
    }

    let owner_val = owner.unwrap();
    let tid = task_id.unwrap();
    let child_identity = if reg {
        let storage_free = payload.get("invocation_storage_free");
        let budget_valid = payload
            .get("budget_valid")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let budget_root_id = payload.get("budget_root_id").and_then(Value::as_str);
        let authorizes = payload
            .get("authorizes_model_owner")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if storage_free != Some(&Value::Bool(false))
            || !budget_valid
            || budget_root_id == Some(tid)
            || !authorizes
        {
            return Err(RpcError::value_error(
                "native child checkpoint requires registered shared-account authority",
            ));
        }
        json!({
            "user_id": owner_val,
            "conversation_id": payload.get("conv_id").cloned().unwrap_or(Value::Null),
            "parent_task_id": payload.get("parent_task_id").cloned().unwrap_or(Value::Null),
            "child_task_id": tid,
            "archive_scope": payload.get("archive_scope").cloned().unwrap_or(Value::Null),
        })
    } else {
        Value::Null
    };

    let hb = header_bytes.unwrap();
    let sb = snapshot_bytes.unwrap();
    let parameters = json!({
        "owner_user_id": owner_val,
        "task_id": tid,
        "epoch": epoch.unwrap(),
        "binding": binding.unwrap(),
        "token": token.unwrap(),
        "header_bytes": hb,
        "snapshot_bytes": sb,
        "identity_bytes": identity_bytes.unwrap(),
    });
    Ok(json!({
        "parameters": parameters,
        "response_bytes": sb + RESPONSE_HEADROOM_BYTES,
        "child_identity": child_identity,
    }))
}

fn checkpoint_check_ownership(payload: &Value) -> RpcResult<()> {
    let closed = payload
        .get("closed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let owner = strict_i64(payload.get("owner"));
    let req_owner = strict_i64(payload.get("req_owner"));
    let task_id = payload.get("task_id").and_then(Value::as_str);
    let req_task_id = payload.get("req_task_id").and_then(Value::as_str);
    let task_actual_id = payload.get("task_actual_id").and_then(Value::as_str);
    let task_user_id = strict_i64(payload.get("task_user_id"));
    let epoch = payload.get("epoch").and_then(Value::as_str);
    let req_epoch = payload.get("req_epoch").and_then(Value::as_str);
    let binding = payload.get("binding").and_then(Value::as_str);
    let req_binding = payload.get("req_binding").and_then(Value::as_str);

    if closed
        || owner.is_none()
        || req_owner != owner
        || task_id.is_none()
        || req_task_id != task_id
        || epoch.is_none()
        || req_epoch != epoch
        || binding.is_none()
        || req_binding != binding
        || task_actual_id != task_id
        || task_user_id != owner
    {
        return Err(RpcError::value_error(
            "native checkpoint callback ownership changed",
        ));
    }

    if let Some(child_id) = payload.get("child_identity").and_then(Value::as_object) {
        let lineage = payload
            .get("task_lineage")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        for (task_key, child_key) in [
            ("convId", "conversation_id"),
            ("_parentTaskId", "parent_task_id"),
            ("_archiveScope", "archive_scope"),
        ] {
            if lineage.get(task_key).unwrap_or(&Value::Null)
                != child_id.get(child_key).unwrap_or(&Value::Null)
            {
                return Err(RpcError::value_error(
                    "native child checkpoint lineage changed",
                ));
            }
        }
    }
    Ok(())
}

fn checkpoint_transition(payload: &Value) -> RpcResult<Value> {
    let action = payload.get("action").and_then(Value::as_str).unwrap_or("");
    match action {
        "prepare_recovered_epoch" => {
            let registered_child = payload
                .get("registered_child")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let closed = payload
                .get("closed")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let creation_started = payload
                .get("creation_started")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let has_capability = payload
                .get("has_capability")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let new_epoch = nonempty_str(payload.get("new_epoch"));
            let new_binding = payload.get("new_binding").and_then(Value::as_str);
            let cur_binding = payload.get("binding").and_then(Value::as_str);
            let param_binding = payload.get("param_binding").and_then(Value::as_str);
            if !registered_child
                || closed
                || creation_started
                || has_capability
                || new_epoch.is_none()
                || cur_binding.is_none()
                || new_binding != cur_binding
                || param_binding != new_binding
            {
                return Err(RpcError::value_error(
                    "recovered epoch requires a pristine matching checkpoint policy",
                ));
            }
            Ok(json!({"epoch": new_epoch.unwrap()}))
        }
        "adopt_recovered_capability" => {
            let capability = strict_i64(payload.get("capability"));
            let registered_child = payload
                .get("registered_child")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let closed = payload
                .get("closed")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let creation_started = payload
                .get("creation_started")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let has_capability = payload
                .get("has_capability")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if capability.is_none_or(|c| c <= 0)
                || !registered_child
                || closed
                || creation_started
                || has_capability
            {
                return Err(RpcError::value_error(
                    "recovered actor requires an unused registered checkpoint policy",
                ));
            }
            Ok(json!({"capability": capability.unwrap()}))
        }
        "check" => {
            checkpoint_check_ownership(payload)?;
            Ok(json!({"ok": true}))
        }
        "load_acquire" => {
            let creation_started = payload
                .get("creation_started")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if creation_started {
                return Err(RpcError::value_error(
                    "native checkpoint acquisition is one-shot",
                ));
            }
            let recover_abandoned = payload
                .get("recover_abandoned")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let handoff = payload
                .get("handoff_from_accepted")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let mut operation = if recover_abandoned {
                "recover"
            } else {
                "create"
            };
            let mut req_payload = json!({
                "parameters": payload.get("parameters").cloned().unwrap_or(json!({})),
            });
            if handoff {
                let reserved = strict_i64(payload.get("reserved_micro"));
                if reserved.is_none_or(|v| v < 0) {
                    return Err(RpcError::value_error(
                        "native checkpoint handoff reservation invalid",
                    ));
                }
                operation = "handoff";
                if let Some(lineage) = payload.get("lineage").and_then(Value::as_object) {
                    req_payload["resume"] = json!({
                        "conversation_id": lineage.get("conversation_id").cloned().unwrap_or(Value::Null),
                        "turn_id": lineage.get("turn_id").cloned().unwrap_or(Value::Null),
                        "source_attempt_id": lineage.get("source_attempt_id").cloned().unwrap_or(Value::Null),
                        "target_attempt_id": lineage.get("attempt_id").cloned().unwrap_or(Value::Null),
                        "source_task_id": lineage.get("source_task_id").cloned().unwrap_or(Value::Null),
                        "reserved_micro": reserved.unwrap(),
                    });
                }
            }
            Ok(json!({
                "operation": operation,
                "payload": req_payload,
            }))
        }
        "load_check_capability" => {
            let cap = strict_i64(payload.get("capability_id"));
            if cap.is_none_or(|c| c <= 0) {
                return Err(RpcError::value_error(
                    "native checkpoint acquisition capability invalid",
                ));
            }
            Ok(json!({"capability_id": cap.unwrap()}))
        }
        "load_inspect_state" => {
            let state = payload.get("state").and_then(Value::as_object);
            let tools_pending =
                state.is_some_and(|s| s.get("tools_pending") == Some(&Value::Bool(true)));
            let supports_pending = payload
                .get("supports_pending_tools")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if tools_pending && !supports_pending {
                return Err(RpcError::value_error(
                    "pending native tools require a domain reconciler",
                ));
            }
            let pending_metadata = if tools_pending {
                let raw = state
                    .and_then(|s| s.get("tool_recovery"))
                    .cloned()
                    .unwrap_or(Value::Null);
                let _ = py_json_dumps(&raw, true, false, false)?;
                raw
            } else {
                Value::Null
            };
            Ok(json!({
                "tools_pending": tools_pending,
                "pending_metadata": pending_metadata,
            }))
        }
        "begin" => {
            if payload.get("has_capability") != Some(&Value::Bool(true)) {
                return Err(RpcError::value_error("native checkpoint lease missing"));
            }
            Ok(json!({"ok": true}))
        }
        "complete" => {
            let has_cap = payload
                .get("has_capability")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let Some(state) = payload.get("state").and_then(Value::as_object) else {
                return Err(RpcError::value_error(
                    "native checkpoint completion missing",
                ));
            };
            if !has_cap {
                return Err(RpcError::value_error(
                    "native checkpoint completion missing",
                ));
            }
            let has_recovery_digest = payload
                .get("has_recovery_digest")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if has_recovery_digest || state.contains_key("tool_recovery") {
                return Err(RpcError::value_error(
                    "native completion has unresolved or invented tool evidence",
                ));
            }
            let mut next_state = state.clone();
            if let Some(meta) = payload.get("pending_metadata") {
                if !meta.is_null() {
                    next_state.insert("tool_recovery".to_string(), meta.clone());
                }
            }
            let suspend = payload
                .get("suspend")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Ok(json!({
                "state": Value::Object(next_state),
                "outcome": if suspend { "suspend" } else { "continue" },
            }))
        }
        "pending_pre" => {
            let supports = payload
                .get("supports_pending_tools")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let has_cap = payload
                .get("has_capability")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let state = payload.get("state").and_then(Value::as_object);
            let ok = supports
                && has_cap
                && state.is_some_and(|s| {
                    s.get("tools_pending") == Some(&Value::Bool(true))
                        && !s.contains_key("tool_recovery")
                });
            if !ok {
                return Err(RpcError::value_error(
                    "native pending checkpoint requires a fresh paid tool batch",
                ));
            }
            Ok(json!({"ok": true}))
        }
        "pending_post" => {
            let Some(captured) = payload.get("captured").and_then(Value::as_object) else {
                return Err(RpcError::value_error(
                    "native tool capture changed paid checkpoint authority",
                ));
            };
            if payload.get("digest_matches") != Some(&Value::Bool(true)) {
                return Err(RpcError::value_error(
                    "native tool capture changed paid checkpoint authority",
                ));
            }
            let _ = py_json_dumps(&Value::Object(captured.clone()), true, false, false)?;
            let meta = captured.get("tool_recovery").unwrap_or(&Value::Null);
            if !meta.is_null() && !meta.is_object() {
                return Err(RpcError::value_error(
                    "native tool recovery metadata must be an object",
                ));
            }
            Ok(json!({
                "state": Value::Object(captured.clone()),
                "metadata": meta.clone(),
            }))
        }
        "reconcile_pre" => {
            let supports = payload
                .get("supports_pending_tools")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let has_cap = payload
                .get("has_capability")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let has_digest = payload
                .get("has_recovery_digest")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let state_is_map = payload.get("state_is_mapping") == Some(&Value::Bool(true));
            let digest_matches = payload.get("digest_matches") == Some(&Value::Bool(true));
            if !supports || !has_cap || !has_digest || !state_is_map || !digest_matches {
                return Err(RpcError::value_error(
                    "native tool reconciliation has no exact restored checkpoint",
                ));
            }
            Ok(json!({"ok": true}))
        }
        "reconcile_post" => {
            if payload.get("digest_matches") != Some(&Value::Bool(true)) {
                return Err(RpcError::value_error(
                    "native reconciler changed its restored checkpoint",
                ));
            }
            Ok(json!({"ok": true}))
        }
        "seal" => {
            let has_cap = payload
                .get("has_capability")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let creation_started = payload
                .get("creation_started")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !has_cap {
                if creation_started {
                    return Err(RpcError::value_error(
                        "native checkpoint acquisition delivery unknown",
                    ));
                }
                return Ok(json!({"noop": true, "outcome": "accepted"}));
            }
            let status = payload.get("status").and_then(Value::as_str).unwrap_or("");
            let suspended = payload
                .get("suspended")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Ok(json!({
                "noop": false,
                "status": status,
                "suspended": suspended,
                "paused": suspended && status == "aborted",
                "outcome": "accepted",
            }))
        }
        _ => Err(RpcError::value_error(format!(
            "unknown checkpoint transition action: {action}"
        ))),
    }
}

fn file_recovery_init_validate(payload: &Value) -> RpcResult<Value> {
    let owner = strict_i64(payload.get("owner"));
    let task_user_id = strict_i64(payload.get("task_user_id"));
    let task_id_truthy = py_truthy(payload.get("task_id"));
    let conv_id_truthy = py_truthy(payload.get("conv_id"));
    let reg = strict_bool(payload.get("registered_child"));
    let allow_unrec = strict_bool(payload.get("allow_unreconciled_batches"));
    let is_attempt = payload
        .get("is_conversation_attempt")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let transient_runtime = py_truthy(payload.get("task_transient_runtime"));
    let storage_free = payload.get("invocation_storage_free");
    let archive_scope_truthy = py_truthy(payload.get("archive_scope"));
    let executor_valid = payload
        .get("executor_valid")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let reg_b = reg.unwrap_or(false);
    let invalid = owner.is_none()
        || task_user_id != owner
        || !task_id_truthy
        || !conv_id_truthy
        || reg.is_none()
        || allow_unrec.is_none()
        || (!reg_b && !is_attempt)
        || (reg_b
            && (!transient_runtime
                || storage_free != Some(&Value::Bool(false))
                || !archive_scope_truthy))
        || !executor_valid;
    if invalid {
        return Err(RpcError::value_error(
            "native file recovery requires an owned durable ROOT attempt",
        ));
    }
    Ok(json!({"ok": true}))
}

fn file_recovery_bind_origin_validate(payload: &Value) -> RpcResult<Value> {
    let reg = payload
        .get("registered_child")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let has_origin = payload
        .get("has_effect_origin")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let started = payload
        .get("reconciliation_started")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let origin = payload.get("origin").and_then(Value::as_object);
    let valid_origin = origin.is_some_and(|o| {
        o.len() == 2
            && nonempty_str(o.get("task_id")).is_some()
            && nonempty_str(o.get("parent_task_id")).is_some()
    });
    if !reg || has_origin || started || !valid_origin {
        return Err(RpcError::value_error(
            "Recovered effect origin requires an unused registered adapter",
        ));
    }
    Ok(Value::Object(origin.unwrap().clone()))
}

fn file_recovery_bind_gateway_validate(payload: &Value) -> RpcResult<Value> {
    let has_gw = payload
        .get("has_gateway")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let task_matches = payload
        .get("task_matches")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let executor_matches = payload
        .get("executor_matches")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let owner = strict_i64(payload.get("owner"));
    let gw_owner = strict_i64(payload.get("gw_owner"));
    let gw_closed = payload
        .get("gw_closed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let has_write_file = payload
        .get("has_write_file")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if has_gw
        || !task_matches
        || !executor_matches
        || owner.is_none()
        || gw_owner != owner
        || gw_closed
        || !has_write_file
    {
        return Err(RpcError::value_error(
            "native file recovery requires its exact write_file gateway",
        ));
    }
    Ok(json!({"ok": true}))
}

fn file_recovery_check(payload: &Value) -> RpcResult<Value> {
    let has_gw = payload
        .get("has_gateway")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let gw_closed = payload
        .get("gw_closed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let owner = strict_i64(payload.get("owner"));
    let req_owner = strict_i64(payload.get("req_owner"));
    let task_id = payload.get("task_id").and_then(Value::as_str);
    let req_task_id = payload.get("req_task_id").and_then(Value::as_str);
    let task_actual_id = payload.get("task_actual_id").and_then(Value::as_str);
    let task_user_id = strict_i64(payload.get("task_user_id"));
    let task_status = payload.get("task_status").and_then(Value::as_str);
    let conv_id = payload.get("conversation_id").unwrap_or(&Value::Null);
    let task_conv_id = payload.get("task_conv_id").unwrap_or(&Value::Null);
    let turn_id = payload.get("turn_id").unwrap_or(&Value::Null);
    let task_turn_id = payload.get("task_turn_id").unwrap_or(&Value::Null);

    if !has_gw
        || gw_closed
        || owner.is_none()
        || req_owner != owner
        || task_id.is_none()
        || req_task_id != task_id
        || task_actual_id != task_id
        || task_user_id != owner
        || !matches!(task_status, Some("pending" | "running"))
        || task_conv_id != conv_id
        || task_turn_id != turn_id
    {
        return Err(RpcError::value_error(
            "native file recovery ownership changed",
        ));
    }
    Ok(json!({"ok": true}))
}

fn file_recovery_check_account(payload: &Value) -> RpcResult<Value> {
    let task_id = payload.get("task_id").and_then(Value::as_str);
    let reg = payload
        .get("registered_child")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let budget_root_id = payload.get("budget_root_id").and_then(Value::as_str);
    let saved = payload.get("saved").and_then(Value::as_object);

    let ok = saved.is_some_and(|s| {
        let target = s
            .get("actor_task_id")
            .or_else(|| s.get("root_task_id"))
            .and_then(Value::as_str);
        let has_actor = s.contains_key("actor_task_id");
        let root_ok = !reg || s.get("root_task_id").and_then(Value::as_str) == budget_root_id;
        task_id.is_some() && target == task_id && has_actor == reg && root_ok
    });
    if !ok {
        return Err(RpcError::value_error(
            "native file recovery requires explicit quiescent shared tool accounting",
        ));
    }
    Ok(json!({"ok": true}))
}

fn file_recovery_build_capture(payload: &Value) -> RpcResult<Value> {
    let task_id = payload.get("task_id").and_then(Value::as_str).unwrap_or("");
    let records = payload
        .get("records")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let response_retained_bytes =
        strict_u64(payload.get("response_retained_bytes")).unwrap_or(0) as usize;
    let pending_bytes = strict_u64(payload.get("pending_bytes")).unwrap_or(0) as usize;
    let metadata = json!({
        "format": "tofu.native-file-tool-recovery/v1",
        "producer_task_id": task_id,
        "calls": records,
    });
    let encoded = py_json_dumps(&metadata, true, false, true)?;
    if encoded.len() + response_retained_bytes > pending_bytes {
        return Err(RpcError::value_error(
            "native file recovery exceeds the owned pending-byte budget",
        ));
    }
    let mut state = payload
        .get("state")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    state.insert("tool_recovery".to_string(), metadata.clone());
    Ok(json!({
        "metadata": metadata,
        "state": Value::Object(state),
    }))
}

fn file_recovery_format_observations(payload: &Value) -> RpcResult<Value> {
    let mode = payload
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("root");
    let rows = payload
        .get("rows")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let mut observations = Vec::with_capacity(rows.len());
    for row in rows {
        let Some(obj) = row.as_object() else {
            return Err(RpcError::value_error(
                "recovered child file operation remains unresolved",
            ));
        };
        let result = obj.get("result").unwrap_or(&Value::Null);
        let outcome = result
            .as_object()
            .and_then(|r| r.get("outcome"))
            .and_then(Value::as_str);
        if !matches!(outcome, Some("file_published" | "file_not_published")) {
            if mode == "child" {
                return Err(RpcError::value_error(
                    "recovered child file operation remains unresolved",
                ));
            }
            let op_id = obj
                .get("operation_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            return Err(RpcError::value_error(format!(
                "File operation remains unresolved: {op_id}"
            )));
        }
        let content = py_json_dumps(result, false, false, true)?;
        observations.push(json!({
            "call_id": obj.get("call_id").cloned().unwrap_or(Value::Null),
            "content": content,
        }));
    }
    Ok(Value::Array(observations))
}

fn goal_handoff_init_validate(payload: &Value) -> RpcResult<Value> {
    let budget_valid = payload
        .get("budget_valid")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let task_id = payload.get("task_id").and_then(Value::as_str);
    let budget_root_id = payload.get("budget_root_id").and_then(Value::as_str);
    let authorizes = payload
        .get("authorizes_model_owner")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let journal_valid = payload
        .get("journal_valid")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let evidence_bytes = strict_i64(payload.get("evidence_bytes"));
    let io_timeout_ms = strict_i64(payload.get("io_timeout_ms"));
    let storage_valid = payload
        .get("storage_valid")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if !budget_valid
        || task_id.is_none()
        || task_id != budget_root_id
        || !authorizes
        || !journal_valid
        || evidence_bytes.is_none_or(|v| v <= 0)
        || io_timeout_ms.is_none_or(|v| v <= 0)
        || !storage_valid
    {
        return Err(RpcError::value_error(
            "whole actor handoff requires its owned selected account and storage",
        ));
    }
    Ok(json!({"ok": true}))
}

fn goal_handoff_validate_bindings(payload: &Value) -> RpcResult<Value> {
    let prep_started = payload
        .get("preparation_started")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let started = payload
        .get("started")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let executor_valid = payload
        .get("executor_valid")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let bindings = payload.get("bindings").and_then(Value::as_array);
    if prep_started || started || !executor_valid || bindings.is_none_or(Vec::is_empty) {
        return Err(RpcError::value_error(
            "Goal recipient preparation requires one complete owned set",
        ));
    }

    let root_task_id = payload.get("root_task_id").and_then(Value::as_str);
    let mut seen_ids: HashSet<String> = HashSet::new();
    let mut seen_sources: HashSet<String> = HashSet::new();

    for entry in bindings.unwrap() {
        let Some(obj) = entry.as_object() else {
            return Err(RpcError::value_error(
                "Goal recipient preparation identity differs",
            ));
        };
        let tid = obj.get("task_id").and_then(Value::as_str);
        let source = nonempty_str(obj.get("source"));
        let is_dict = obj
            .get("task_is_dict")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let budget_matches = obj
            .get("budget_matches")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let parent_id = obj.get("parent_task_id").and_then(Value::as_str);
        let authorizes = obj
            .get("authorizes_model_owner")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let has_abort = obj
            .get("has_abort_signal")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !is_dict
            || tid.is_none()
            || seen_ids.contains(tid.unwrap())
            || source.is_none()
            || seen_sources.contains(source.unwrap())
            || !budget_matches
            || root_task_id.is_none()
            || parent_id != root_task_id
            || !authorizes
            || !has_abort
        {
            return Err(RpcError::value_error(
                "Goal recipient preparation identity differs",
            ));
        }
        seen_ids.insert(tid.unwrap().to_string());
        seen_sources.insert(source.unwrap().to_string());
    }

    if payload.get("root_has_abort_signal") != Some(&Value::Bool(true)) {
        return Err(RpcError::value_error(
            "Goal recipient preparation requires the root abort owner",
        ));
    }

    let mut recovery_epochs = Map::new();
    if let Some(actors) = payload.get("pending_actors").and_then(Value::as_object) {
        for row in actors.values() {
            if let Some(inv_id) = row
                .get("admission")
                .and_then(|a| a.get("invocation_id"))
                .and_then(Value::as_str)
            {
                let epoch = row
                    .get("frontier")
                    .and_then(|f| f.get("epoch"))
                    .cloned()
                    .unwrap_or(Value::Null);
                let binding = row
                    .get("frontier")
                    .and_then(|f| f.get("binding"))
                    .cloned()
                    .unwrap_or(Value::Null);
                recovery_epochs.insert(inv_id.to_string(), json!([epoch, binding]));
            }
        }
    }

    Ok(json!({
        "ok": true,
        "recovery_epochs": Value::Object(recovery_epochs),
    }))
}

fn goal_handoff_prepare_consume(payload: &Value) -> RpcResult<Value> {
    let started = payload
        .get("started")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let bindings = payload.get("bindings").and_then(Value::as_array);
    if started || bindings.is_none_or(Vec::is_empty) {
        return Err(RpcError::value_error(
            "whole actor handoff consumption is one-shot",
        ));
    }

    let authorization = payload
        .get("authorization")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::key_error("authorization"))?;
    if let Some(claim_req) = payload.get("claim_request") {
        if !claim_req.is_null() && authorization.get("claim_request") != Some(claim_req) {
            return Err(RpcError::value_error(
                "Goal handoff changed its acknowledged recovery claim",
            ));
        }
    }

    let owner = strict_i64(payload.get("owner")).unwrap_or(0);
    let root_task_id = payload.get("root_task_id").and_then(Value::as_str);
    let evidence_bytes = strict_u64(payload.get("evidence_bytes")).unwrap_or(0);

    let mut seen_policy_ids: HashSet<i64> = HashSet::new();
    let mut seen_sources: HashSet<String> = HashSet::new();
    let mut first_bounds: Option<(Value, Value, Value)> = None;
    let mut actors = Vec::new();

    for entry in bindings.unwrap() {
        let Some(obj) = entry.as_object() else {
            return Err(RpcError::value_error(
                "whole actor handoff requires pristine registered recipient policies",
            ));
        };
        let is_policy = obj
            .get("is_checkpoint_policy")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let reg_child = obj
            .get("registered_child")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let p_owner = strict_i64(obj.get("owner"));
        let storage_matches = obj
            .get("storage_matches")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let budget_matches = obj
            .get("budget_matches")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let child_parent = obj.get("child_parent_task_id").and_then(Value::as_str);
        let closed = obj.get("closed").and_then(Value::as_bool).unwrap_or(false);
        let creation_started = obj
            .get("creation_started")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let has_cap = obj
            .get("has_capability")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let source = nonempty_str(obj.get("source"));

        if !is_policy
            || !reg_child
            || p_owner != Some(owner)
            || !storage_matches
            || !budget_matches
            || root_task_id.is_none()
            || child_parent != root_task_id
            || closed
            || creation_started
            || has_cap
            || source.is_none()
        {
            return Err(RpcError::value_error(
                "whole actor handoff requires pristine registered recipient policies",
            ));
        }

        let policy_id = strict_i64(obj.get("policy_id")).unwrap_or(0);
        if !seen_policy_ids.insert(policy_id) || !seen_sources.insert(source.unwrap().to_string()) {
            return Err(RpcError::value_error(
                "whole actor handoff recipients must be unique",
            ));
        }

        let params = obj
            .get("parameters")
            .and_then(Value::as_object)
            .ok_or_else(|| RpcError::key_error("parameters"))?;
        let bounds = (
            params.get("header_bytes").cloned().unwrap_or(Value::Null),
            params.get("snapshot_bytes").cloned().unwrap_or(Value::Null),
            params.get("identity_bytes").cloned().unwrap_or(Value::Null),
        );
        if let Some(ref fb) = first_bounds {
            if fb != &bounds {
                return Err(RpcError::value_error(
                    "whole actor handoff checkpoint bounds differ",
                ));
            }
        } else {
            first_bounds = Some(bounds);
        }

        actors.push(json!({
            "source_task_id": source.unwrap(),
            "task_id": params.get("task_id").cloned().unwrap_or(Value::Null),
            "epoch": params.get("epoch").cloned().unwrap_or(Value::Null),
            "binding": params.get("binding").cloned().unwrap_or(Value::Null),
            "token": params.get("token").cloned().unwrap_or(Value::Null),
        }));
    }

    let (hb, sb, ib) = first_bounds.unwrap();
    let source_root = authorization
        .get("claim_request")
        .and_then(|c| c.get("invoice"))
        .and_then(|i| i.get("task_id"))
        .cloned()
        .ok_or_else(|| RpcError::key_error("task_id"))?;

    let prepared = json!({
        "owner_user_id": owner,
        "header_bytes": hb,
        "snapshot_bytes": sb,
        "identity_bytes": ib,
        "evidence_bytes": evidence_bytes,
        "source_root_task_id": source_root,
        "target_root_task_id": root_task_id.unwrap(),
        "authorization": Value::Object(authorization.clone()),
        "actors": actors,
    });
    Ok(json!({"prepared": prepared}))
}

fn goal_handoff_commit_frontiers(payload: &Value) -> RpcResult<Value> {
    let phase = payload
        .get("phase")
        .and_then(Value::as_str)
        .unwrap_or("build");
    if phase == "build" {
        let Some(prepared) = payload.get("prepared").and_then(Value::as_object) else {
            return Err(RpcError::value_error(
                "whole actor handoff has no prepared durable batch",
            ));
        };
        if payload.get("has_capabilities") == Some(&Value::Bool(true)) {
            return Err(RpcError::value_error(
                "whole actor handoff has no prepared durable batch",
            ));
        }
        let mut out = prepared.clone();
        let mut auth = out
            .get("authorization")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        if let Some(positions) = payload.get("positions").and_then(Value::as_object) {
            for (k, v) in positions {
                if let Some(existing) = auth.get(k) {
                    if strict_i64(Some(existing)).is_none() || existing != v {
                        return Err(RpcError::value_error(
                            "whole actor handoff journal position changed",
                        ));
                    }
                }
                auth.insert(k.clone(), v.clone());
            }
        }
        let cuts = payload
            .get("cuts")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        auth.insert("account_frontiers".to_string(), Value::Array(cuts));
        out.insert("authorization".to_string(), Value::Object(auth));

        let actors = out
            .get("actors")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let mut response_bytes = RESPONSE_HEADROOM_BYTES;
        for actor in actors {
            let tid = actor.get("task_id").unwrap_or(&Value::Null);
            let encoded_tid = py_json_dumps(tid, false, false, false)?;
            response_bytes = response_bytes
                .saturating_add(GOAL_HANDOFF_ROW_HEADROOM_BYTES)
                .saturating_add(encoded_tid.len() as u64);
        }
        return Ok(json!({
            "payload": Value::Object(out),
            "response_bytes": response_bytes,
        }));
    }

    // phase == "verify_response"
    let response = payload.get("response").and_then(Value::as_object);
    let actors = payload
        .get("actors")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let rows = response
        .filter(|r| r.get("accepted") == Some(&Value::Bool(true)))
        .and_then(|r| r.get("state"))
        .and_then(Value::as_object)
        .and_then(|s| s.get("leases"))
        .and_then(Value::as_array);
    let Some(rows) = rows else {
        return Err(RpcError::value_error(
            "native whole actor handoff refused or returned incomplete capabilities",
        ));
    };
    if rows.len() != actors.len() {
        return Err(RpcError::value_error(
            "native whole actor handoff refused or returned incomplete capabilities",
        ));
    }
    let mut caps = Vec::with_capacity(rows.len());
    let mut seen_caps: HashSet<i64> = HashSet::new();
    for (row, actor) in rows.iter().zip(actors.iter()) {
        let Some(row_obj) = row.as_object() else {
            return Err(RpcError::value_error(
                "native whole actor handoff refused or returned incomplete capabilities",
            ));
        };
        let cap = strict_i64(row_obj.get("capability_id"));
        if row_obj.len() != 2
            || !row_obj.contains_key("task_id")
            || !row_obj.contains_key("capability_id")
            || row_obj.get("task_id") != actor.get("task_id")
            || cap.is_none_or(|c| c <= 0)
            || !seen_caps.insert(cap.unwrap())
        {
            return Err(RpcError::value_error(
                "native whole actor handoff refused or returned incomplete capabilities",
            ));
        }
        caps.push(json!(cap.unwrap()));
    }
    Ok(json!({"capabilities": caps}))
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "native_runtime.checkpoint_lifetime_matches" => checkpoint_lifetime_matches(payload),
        "native_runtime.checkpoint_init_validate" => checkpoint_init_validate(payload),
        "native_runtime.checkpoint_transition" => checkpoint_transition(payload),
        "native_runtime.file_recovery_init_validate" => file_recovery_init_validate(payload),
        "native_runtime.file_recovery_bind_origin_validate" => {
            file_recovery_bind_origin_validate(payload)
        }
        "native_runtime.file_recovery_bind_gateway_validate" => {
            file_recovery_bind_gateway_validate(payload)
        }
        "native_runtime.file_recovery_check" => file_recovery_check(payload),
        "native_runtime.file_recovery_check_account" => file_recovery_check_account(payload),
        "native_runtime.file_recovery_build_capture" => file_recovery_build_capture(payload),
        "native_runtime.file_recovery_format_observations" => {
            file_recovery_format_observations(payload)
        }
        "native_runtime.goal_handoff_init_validate" => goal_handoff_init_validate(payload),
        "native_runtime.goal_handoff_validate_bindings" => goal_handoff_validate_bindings(payload),
        "native_runtime.goal_handoff_prepare_consume" => goal_handoff_prepare_consume(payload),
        "native_runtime.goal_handoff_commit_frontiers" => goal_handoff_commit_frontiers(payload),
        _ => Err(RpcError::value_error(format!(
            "unknown native_runtime checkpoint/recovery/handoff op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkpoint_lifetime_matches_all_modes() {
        assert_eq!(
            dispatch(
                "native_runtime.checkpoint_lifetime_matches",
                &json!({
                    "registered_child": true,
                    "policy_is_none": false,
                    "policy_task_matches": true,
                    "transient": true,
                    "configuration": {"checkpoint_actor_account": true, "checkpoint_shared_account": true},
                })
            )
            .unwrap(),
            Value::Bool(true)
        );
        assert_eq!(
            dispatch(
                "native_runtime.checkpoint_lifetime_matches",
                &json!({
                    "registered_child": false,
                    "policy_is_none": true,
                    "policy_task_matches": false,
                    "transient": true,
                    "configuration": {"checkpoint_frame_bytes": 100},
                })
            )
            .unwrap(),
            Value::Bool(false)
        );
    }

    #[test]
    fn file_recovery_capture_enforces_byte_budget() {
        let err = dispatch(
            "native_runtime.file_recovery_build_capture",
            &json!({
                "task_id": "t1",
                "records": [{"call_id": "c1", "tool_round": 1}],
                "response_retained_bytes": 100,
                "pending_bytes": 120,
                "state": {"tools_pending": true},
            }),
        )
        .unwrap_err();
        assert_eq!(
            err.message,
            "native file recovery exceeds the owned pending-byte budget"
        );
    }

    #[test]
    fn goal_handoff_verify_leases() {
        let res = dispatch(
            "native_runtime.goal_handoff_commit_frontiers",
            &json!({
                "phase": "verify_response",
                "actors": [{"task_id": "a1"}, {"task_id": "a2"}],
                "response": {
                    "accepted": true,
                    "state": {
                        "leases": [
                            {"task_id": "a1", "capability_id": 10},
                            {"task_id": "a2", "capability_id": 11},
                        ]
                    }
                }
            }),
        )
        .unwrap();
        assert_eq!(res["capabilities"], json!([10, 11]));
    }
}
