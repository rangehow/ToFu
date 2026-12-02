//! Pure-Rust ops for `lib/tasks_pkg/native_model_account.py`,
//! `lib/tasks_pkg/native_application.py`, `lib/tasks_pkg/native_context.py`,
//! `lib/tasks_pkg/native_prepared.py`, and `lib/tasks_pkg/native_pricing.py`.

use std::collections::HashSet;

use serde_json::{json, Map, Value};

use crate::error::{RpcError, RpcResult};
use crate::native_runtime::{
    nonempty_str, opt_str, py_json_dumps, py_truthy, strict_bool, strict_finite_f64, strict_i64,
    strict_u64, ROUTE_OVERRIDE_FIELDS,
};

const APP_RESERVED_FIELDS: &[&str] = &[
    "version",
    "type",
    "owner_user_id",
    "task_id",
    "messages",
    "tools",
    "wire_tools",
    "wire_tool_preparation",
    "epoch",
];

const PREPARED_RESERVED_FIELDS: &[&str] = &[
    "version",
    "type",
    "owner_user_id",
    "task_id",
    "messages",
    "tools",
    "wire_tools",
    "wire_tool_preparation",
];

fn model_account_validate_binding(payload: &Value) -> RpcResult<Value> {
    let kind = payload.get("kind").and_then(Value::as_str).unwrap_or("");
    match kind {
        "init" => {
            let executor_valid = payload
                .get("executor_valid")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let budget_valid = payload
                .get("budget_valid")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let authorizes = payload
                .get("authorizes_model_owner")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !executor_valid || !budget_valid || !authorizes {
                return Err(RpcError::value_error(
                    "native model account requires the owned existing tree account",
                ));
            }
            if payload.get("prepare_headers_present") == Some(&Value::Bool(true))
                && payload.get("prepare_headers_callable") != Some(&Value::Bool(true))
            {
                return Err(RpcError::type_error(
                    "native credential preparation must be callable",
                ));
            }
            if payload.get("prepare_pricing_present") == Some(&Value::Bool(true))
                && payload.get("prepare_pricing_callable") != Some(&Value::Bool(true))
            {
                return Err(RpcError::type_error(
                    "native price preparation must be callable",
                ));
            }
            let has_resolver = payload
                .get("pricing_resolver_present")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let resolver_callable = payload
                .get("pricing_resolver_callable")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let has_prepare_pricing = payload
                .get("prepare_pricing_present")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if has_resolver && (!resolver_callable || has_prepare_pricing) {
                return Err(RpcError::type_error(
                    "native pricing has one explicit resolver owner",
                ));
            }
            Ok(json!({"ok": true}))
        }
        "bind_pricing" => {
            let has_resolver = payload
                .get("has_pricing_resolver")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let has_prepare = payload
                .get("has_prepare_pricing")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let has_request = payload
                .get("has_request")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let has_lease = payload
                .get("has_lease")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let owner = strict_i64(payload.get("owner"));
            let req_owner = strict_i64(payload.get("req_owner"));
            let task_id = payload.get("task_id").and_then(Value::as_str);
            let req_task_id = payload.get("req_task_id").and_then(Value::as_str);
            let meta = payload.get("metadata").and_then(Value::as_object);
            let meta_owner = meta.and_then(|m| strict_i64(m.get("owner_user_id")));
            let meta_tenant = meta.map(|m| opt_str(m.get("tenant_id"))).unwrap_or("");
            let principal_tenant = opt_str(payload.get("principal_tenant_id"));
            let authorizes = payload
                .get("authorizes_model_owner")
                .and_then(Value::as_bool)
                .unwrap_or(false);

            if !has_resolver
                || has_prepare
                || has_request
                || has_lease
                || owner.is_none()
                || req_owner != owner
                || task_id.is_none()
                || req_task_id != task_id
                || meta_owner != owner
                || meta_tenant != principal_tenant
                || !authorizes
            {
                return Err(RpcError::value_error("native price binding differs"));
            }
            let encoded = py_json_dumps(payload.get("metadata").unwrap(), false, false, false)?;
            Ok(json!({"encoded": encoded}))
        }
        "bind_credentials" => {
            let has_prepare = payload
                .get("has_prepare_headers")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let has_request = payload
                .get("has_request")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let has_lease = payload
                .get("has_lease")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let owner = strict_i64(payload.get("owner"));
            let req_owner = strict_i64(payload.get("req_owner"));
            let task_id = payload.get("task_id").and_then(Value::as_str);
            let req_task_id = payload.get("req_task_id").and_then(Value::as_str);
            let meta = payload.get("metadata").and_then(Value::as_object);
            let meta_owner = meta.and_then(|m| strict_i64(m.get("owner_user_id")));
            let meta_tenant = meta
                .and_then(|m| m.get("tenant_id"))
                .map(|v| v.as_str())
                .unwrap_or(Some(""));
            let principal_tenant = opt_str(payload.get("principal_tenant_id"));
            let subscription = payload.get("subscription").and_then(Value::as_str);
            let secret_ref = nonempty_str(payload.get("secret_reference"));
            let resolver_callable = payload
                .get("resolver_callable")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let authorizes = payload
                .get("authorizes_model_owner")
                .and_then(Value::as_bool)
                .unwrap_or(false);

            let meta_ok = meta.is_some_and(|m| {
                m.get("credential_kind").and_then(Value::as_str) == Some("oauth")
                    && m.get("protocol").and_then(Value::as_str) == Some("openai_responses")
                    && m.get("responses_profile").and_then(Value::as_str) == Some("codex")
            });
            if has_prepare
                || has_request
                || has_lease
                || owner.is_none()
                || req_owner != owner
                || task_id.is_none()
                || req_task_id != task_id
                || meta_owner != owner
                || meta_tenant != Some(principal_tenant)
                || !meta_ok
                || subscription != Some("codex")
                || secret_ref.is_none()
                || !resolver_callable
                || !authorizes
            {
                return Err(RpcError::value_error("native credential binding differs"));
            }
            let extra_headers = payload.get("extra_headers").unwrap_or(&Value::Null);
            let headers_json = py_json_dumps(extra_headers, false, false, false)?;
            let meta = meta.unwrap();
            let identifiers = json!({
                "provider_id": meta.get("provider_id").cloned().ok_or_else(|| RpcError::key_error("provider_id"))?,
                "offering_id": meta.get("offering_id").cloned().ok_or_else(|| RpcError::key_error("offering_id"))?,
                "connection_id": meta.get("connection_id").cloned().ok_or_else(|| RpcError::key_error("connection_id"))?,
                "deployment_id": meta.get("deployment_id").cloned().ok_or_else(|| RpcError::key_error("deployment_id"))?,
            });
            Ok(json!({
                "headers_json": headers_json,
                "credential_id": meta.get("credential_id").cloned().ok_or_else(|| RpcError::key_error("credential_id"))?,
                "wire_model": meta.get("wire_model").cloned().ok_or_else(|| RpcError::key_error("wire_model"))?,
                "identifiers": identifiers,
            }))
        }
        "check" => {
            let owner = strict_i64(payload.get("owner"));
            let req_owner = strict_i64(payload.get("req_owner"));
            let task_id = payload.get("task_id").and_then(Value::as_str);
            let req_task_id = payload.get("req_task_id").and_then(Value::as_str);
            let task_actual_id = payload.get("task_actual_id").and_then(Value::as_str);
            let budget_matches = payload
                .get("budget_matches")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let authorizes = payload
                .get("authorizes_model_owner")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if owner.is_none()
                || req_owner != owner
                || task_id.is_none()
                || req_task_id != task_id
                || task_actual_id != task_id
                || !budget_matches
                || !authorizes
            {
                return Err(RpcError::value_error(
                    "native model account ownership changed",
                ));
            }
            Ok(json!({"ok": true}))
        }
        "validate_oauth_headers" => {
            let Some(headers) = payload.get("headers").and_then(Value::as_object) else {
                return Err(RpcError::type_error(
                    "native OAuth headers must be an object",
                ));
            };
            let bearer = headers.iter().find_map(|(name, val)| {
                if name.eq_ignore_ascii_case("authorization") {
                    Some(val)
                } else {
                    None
                }
            });
            let valid = bearer
                .and_then(Value::as_str)
                .and_then(|s| s.strip_prefix("Bearer "))
                .is_some_and(|tok| !tok.trim().is_empty());
            if !valid {
                return Err(RpcError::value_error(
                    "native OAuth resolver returned incomplete authorization",
                ));
            }
            Ok(json!({"ok": true}))
        }
        _ => Err(RpcError::value_error(format!(
            "unknown model_account binding kind: {kind}"
        ))),
    }
}

fn model_account_transition_guard(payload: &Value) -> RpcResult<Value> {
    let action = payload.get("action").and_then(Value::as_str).unwrap_or("");
    match action {
        "reserve" => {
            if payload.get("has_lease") == Some(&Value::Bool(true)) {
                return Err(RpcError::value_error(
                    "native model account already reserved",
                ));
            }
            Ok(json!({"ok": true}))
        }
        "dispatch" => {
            let req_matches = payload
                .get("request_matches")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let has_lease = payload
                .get("has_lease")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !req_matches || !has_lease {
                return Err(RpcError::value_error(
                    "native model account reservation missing",
                ));
            }
            Ok(json!({"ok": true}))
        }
        "settle" => {
            if payload.get("request_matches") != Some(&Value::Bool(true)) {
                return Err(RpcError::value_error(
                    "native model account settlement identity changed",
                ));
            }
            let cand_usage = payload.get("usage_json").unwrap_or(&Value::Null);
            let cand_unsent = payload
                .get("unsent")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if let Some(prev) = payload
                .get("previous_settlement")
                .and_then(Value::as_object)
            {
                let prev_usage = prev.get("usage_json").unwrap_or(&Value::Null);
                let prev_unsent = prev.get("unsent").and_then(Value::as_bool).unwrap_or(false);
                if prev_usage != cand_usage || prev_unsent != cand_unsent {
                    return Err(RpcError::value_error(
                        "native model account settlement candidate changed",
                    ));
                }
            }
            let settled = payload
                .get("settled")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Ok(json!({"already_settled": settled}))
        }
        "capture_checkpoint" => {
            if payload.get("has_lease") == Some(&Value::Bool(true)) {
                return Err(RpcError::value_error(
                    "native checkpoint preceded model settlement",
                ));
            }
            let task_id = payload.get("task_id").and_then(Value::as_str);
            let budget_root_id = payload.get("budget_root_id").and_then(Value::as_str);
            Ok(json!({"is_actor": task_id != budget_root_id}))
        }
        "restore_checkpoint" => {
            let has_lease = payload
                .get("has_lease")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let has_request = payload
                .get("has_request")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if has_lease || has_request {
                return Err(RpcError::value_error(
                    "native shared recovery must precede model admission",
                ));
            }
            let state = payload.get("state").and_then(Value::as_object);
            let is_actor = state.is_some_and(|s| s.contains_key("actor_task_id"));
            let mut verify_checkpoint = false;
            if is_actor {
                if let Some(cp) = payload.get("checkpoint_state").and_then(Value::as_object) {
                    if cp.get("shared_model_account") != payload.get("state") {
                        return Err(RpcError::value_error(
                            "Pending actor checkpoint account changed during restore",
                        ));
                    }
                    verify_checkpoint = true;
                }
            }
            Ok(json!({
                "is_actor": is_actor,
                "verify_checkpoint": verify_checkpoint,
            }))
        }
        _ => Err(RpcError::value_error(format!(
            "unknown model_account transition action: {action}"
        ))),
    }
}

fn model_account_extract_cache_exchange(payload: &Value) -> RpcResult<Value> {
    let task = payload.get("task").and_then(Value::as_object);
    let config = task
        .and_then(|t| t.get("config"))
        .and_then(Value::as_object);
    let usage = payload.get("usage").and_then(Value::as_object);
    let dispatch_obj = usage
        .and_then(|u| u.get("_dispatch"))
        .and_then(Value::as_object);
    let receipt = payload.get("receipt").and_then(Value::as_object);

    let mut task_meta = Map::new();
    task_meta.insert(
        "id".to_string(),
        task.and_then(|t| t.get("id"))
            .cloned()
            .unwrap_or(Value::Null),
    );
    task_meta.insert(
        "convId".to_string(),
        task.and_then(|t| t.get("convId"))
            .cloned()
            .unwrap_or(Value::Null),
    );
    task_meta.insert(
        "conversationId".to_string(),
        task.and_then(|t| t.get("conversationId"))
            .cloned()
            .unwrap_or(Value::Null),
    );
    task_meta.insert(
        "model".to_string(),
        task.and_then(|t| t.get("model"))
            .cloned()
            .unwrap_or(Value::Null),
    );
    task_meta.insert(
        "config_model".to_string(),
        config
            .and_then(|c| c.get("model"))
            .cloned()
            .unwrap_or(Value::Null),
    );
    task_meta.insert(
        "provider_id".to_string(),
        task.and_then(|t| t.get("provider_id"))
            .cloned()
            .unwrap_or(Value::Null),
    );

    let mut usage_meta = Map::new();
    usage_meta.insert(
        "model".to_string(),
        usage
            .and_then(|u| u.get("model"))
            .cloned()
            .unwrap_or(Value::Null),
    );
    usage_meta.insert(
        "dispatch_model".to_string(),
        dispatch_obj
            .and_then(|d| d.get("model"))
            .cloned()
            .unwrap_or(Value::Null),
    );
    usage_meta.insert(
        "provider_id".to_string(),
        usage
            .and_then(|u| u.get("provider_id"))
            .cloned()
            .unwrap_or(Value::Null),
    );
    usage_meta.insert(
        "dispatch_provider_id".to_string(),
        dispatch_obj
            .and_then(|d| d.get("provider_id"))
            .cloned()
            .unwrap_or(Value::Null),
    );

    let mut receipt_subset = Map::new();
    if let Some(r) = receipt {
        for key in [
            "frame_sha256",
            "frame_bytes",
            "frame_kind",
            "frame_reason",
            "frame_content_encoding",
        ] {
            receipt_subset.insert(key.to_string(), r.get(key).cloned().unwrap_or(Value::Null));
        }
    }

    let to_str_set = |key: &str| -> std::collections::HashSet<String> {
        payload
            .get(key)
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default()
    };
    let frame_kinds_set = to_str_set("frame_kinds");
    let full_reasons_set = to_str_set("full_reasons");
    let frame_encodings_set = to_str_set("frame_encodings");

    let empty_map = Map::new();
    let record = crate::runtime_and_workspace::build_cache_exchange_record(
        &task_meta,
        payload.get("task_id").unwrap_or(&Value::Null),
        payload.get("round_ordinal").unwrap_or(&Value::Null),
        &usage_meta,
        &receipt_subset,
        payload
            .get("exchange")
            .and_then(Value::as_object)
            .unwrap_or(&empty_map),
        &frame_kinds_set,
        &full_reasons_set,
        &frame_encodings_set,
    );
    let formatted_log = py_json_dumps(&record, true, true, false)?;
    Ok(json!({
        "record": record,
        "formatted_json": formatted_log,
    }))
}

fn freeze_profile_internal(config: &Value) -> RpcResult<String> {
    let Some(cfg) = config.as_object() else {
        return Err(RpcError::native_configuration_error(
            "native application requires owned policy, directory and factories",
        ));
    };
    let has_reserved = cfg.keys().any(|k| {
        APP_RESERVED_FIELDS.contains(&k.as_str()) || ROUTE_OVERRIDE_FIELDS.contains(&k.as_str())
    });
    let terminal = cfg.get("terminal_persistence").and_then(Value::as_object);
    let model_control = cfg.get("model_control").and_then(Value::as_object);
    let model_counter = cfg.get("model_counter").and_then(Value::as_object);
    let policy = cfg.get("policy").and_then(Value::as_object);

    if has_reserved
        || terminal.is_none_or(|t| t.contains_key("operation_id"))
        || model_control.is_none_or(|mc| mc.get("pricing") != Some(&Value::Bool(true)))
        || model_counter.is_none()
        || policy.is_none()
    {
        return Err(RpcError::native_configuration_error(
            "native application requires owned policy, directory and factories",
        ));
    }
    py_json_dumps(config, true, false, false)
}

fn application_root_config_validate(payload: &Value) -> RpcResult<Value> {
    if payload.get("has_native_repository") == Some(&Value::Bool(true))
        && payload.get("native_repository_valid") != Some(&Value::Bool(true))
    {
        return Err(RpcError::native_configuration_error(
            "native repository requires trusted NativeRepositoryConfiguration",
        ));
    }
    let Some(flow_archive) = strict_bool(payload.get("flow_archive")) else {
        return Err(RpcError::native_configuration_error(
            "native Flow archive selection must be explicit and have one owner",
        ));
    };
    let has_flow_scheduler = payload
        .get("has_flow_scheduler")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if flow_archive && has_flow_scheduler {
        return Err(RpcError::native_configuration_error(
            "native Flow archive selection must be explicit and have one owner",
        ));
    }
    if strict_bool(payload.get("image_preparation")).is_none() {
        return Err(RpcError::native_configuration_error(
            "native image preparation policy must be explicit boolean",
        ));
    }
    if strict_bool(payload.get("worker_reuse")).is_none() {
        return Err(RpcError::native_configuration_error(
            "native worker reuse policy must be explicit boolean",
        ));
    }
    if has_flow_scheduler && payload.get("flow_scheduler_valid") != Some(&Value::Bool(true)) {
        return Err(RpcError::native_configuration_error(
            "native Flow scheduler requires a pinned library",
        ));
    }

    let profile = freeze_profile_internal(payload.get("configuration").unwrap_or(&Value::Null))?;
    let flow_profile = if let Some(fc) = payload.get("flow_configuration") {
        if fc.is_null() {
            profile.clone()
        } else {
            freeze_profile_internal(fc)?
        }
    } else {
        profile.clone()
    };

    if payload.get("directory_and_factories_valid") != Some(&Value::Bool(true)) {
        return Err(RpcError::native_configuration_error(
            "native application requires owned policy, directory and factories",
        ));
    }

    if payload.get("has_goal_recovery") == Some(&Value::Bool(true)) {
        let gr_valid = payload
            .get("goal_recovery_valid")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let has_flow_cp = payload
            .get("has_effective_flow_checkpoint_factory")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let fp_val: Value = serde_json::from_str(&flow_profile).unwrap_or(Value::Null);
        let fp_actor = fp_val.get("checkpoint_actor_account") == Some(&Value::Bool(true));
        let fp_shared = fp_val.get("checkpoint_shared_account") == Some(&Value::Bool(true));
        if !gr_valid || !has_flow_cp || !fp_actor || !fp_shared {
            return Err(RpcError::native_configuration_error(
                "native Goal recovery requires trusted actor checkpoint policy",
            ));
        }
    }

    Ok(json!({
        "profile": profile,
        "flow_profile": flow_profile,
    }))
}

fn application_bind_task_plan(payload: &Value) -> RpcResult<Value> {
    let Some(flow) = strict_bool(payload.get("flow")) else {
        return Err(RpcError::native_configuration_error(
            "native task execution owner must be explicit",
        ));
    };
    if payload.get("owners_live") != Some(&Value::Bool(true)) {
        return Err(RpcError::native_configuration_error(
            "native application task lacks live issued owners",
        ));
    }
    let task_user_id = strict_i64(payload.get("task_user_id"));
    let principal_owner = strict_i64(payload.get("principal_owner"));
    if task_user_id.is_none() || task_user_id != principal_owner {
        return Err(RpcError::native_configuration_error(
            "native application task principal differs",
        ));
    }
    let route_identity = payload.get("route_identity").and_then(Value::as_object);
    let route_owner = route_identity.and_then(|r| strict_i64(r.get("owner_user_id")));
    let route_tenant = route_identity
        .map(|r| opt_str(r.get("tenant_id")))
        .unwrap_or("");
    let principal_tenant = opt_str(payload.get("principal_tenant_id"));
    if route_identity.is_none() || route_owner != task_user_id || route_tenant != principal_tenant {
        return Err(RpcError::native_configuration_error(
            "native application issued route principal differs",
        ));
    }
    if payload.get("repo_runtime_matches") != Some(&Value::Bool(true)) {
        return Err(RpcError::native_configuration_error(
            "native application repository owner differs",
        ));
    }

    let task_id = payload
        .get("task_id")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::key_error("id"))?;
    let frame_bytes = strict_u64(payload.get("budget_frame_bytes")).unwrap_or(0);
    let Some(base_profile) = payload.get("base_profile").and_then(Value::as_object) else {
        return Err(RpcError::native_configuration_error(
            "native application profile invalid",
        ));
    };
    let mut profile = base_profile.clone();
    profile.insert("epoch".to_string(), Value::String(task_id.to_string()));
    let mut tp = profile
        .get("terminal_persistence")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    tp.insert(
        "operation_id".to_string(),
        Value::String(format!("native-root:{task_id}")),
    );
    tp.entry("frame_bytes".to_string())
        .or_insert_with(|| json!(frame_bytes));
    profile.insert("terminal_persistence".to_string(), Value::Object(tp));
    profile
        .entry("approval_control".to_string())
        .or_insert_with(|| {
            json!({
                "receipts": frame_bytes,
                "identity_bytes": frame_bytes,
            })
        });

    let actor_checkpoint = profile.get("checkpoint_actor_account") == Some(&Value::Bool(true));
    let has_cp_factory = payload
        .get("has_checkpoint_factory")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if actor_checkpoint && (!flow || !has_cp_factory) {
        return Err(RpcError::native_configuration_error(
            "native actor checkpoints require explicit Flow checkpoint composition",
        ));
    }
    if flow {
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
            profile.remove(*field);
        }
    }

    Ok(json!({
        "profile": Value::Object(profile),
        "actor_checkpoint": actor_checkpoint,
        "use_checkpoint_factory": !(flow && !actor_checkpoint),
    }))
}

fn context_init_validate(payload: &Value) -> RpcResult<Value> {
    if payload.get("has_token_count_host") == Some(&Value::Bool(true))
        && payload.get("token_count_host_valid") != Some(&Value::Bool(true))
    {
        return Err(RpcError::type_error("native context token host invalid"));
    }
    let owner = strict_i64(payload.get("owner"));
    let task_user_id = strict_i64(payload.get("task_user_id"));
    let task_id = nonempty_str(payload.get("task_id"));
    let executor_valid = payload
        .get("executor_valid")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let abort_event_valid = payload
        .get("abort_event_valid")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let round_policy_valid = payload
        .get("round_policy_valid")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let round_policy_has_prepare = payload
        .get("round_policy_has_prepare")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if owner.is_none()
        || task_user_id != owner
        || task_id.is_none()
        || !executor_valid
        || !abort_event_valid
        || !round_policy_valid
        || round_policy_has_prepare
    {
        return Err(RpcError::value_error(
            "native context requires one owned preparation/accounting policy",
        ));
    }
    let project_enabled = strict_bool(payload.get("project_enabled"));
    let project_path_ok = matches!(
        payload.get("project_path"),
        None | Some(Value::Null) | Some(Value::String(_))
    );
    if project_enabled.is_none() || !project_path_ok {
        return Err(RpcError::value_error(
            "native context project configuration invalid",
        ));
    }
    Ok(json!({"ok": true}))
}

fn context_bind_route_validate(payload: &Value) -> RpcResult<Value> {
    let closed = payload
        .get("closed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let already_bound = payload
        .get("already_bound")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let owner = strict_i64(payload.get("owner"));
    let meta = payload.get("metadata").and_then(Value::as_object);
    let meta_owner = meta.and_then(|m| strict_i64(m.get("owner_user_id")));
    if closed || already_bound || owner.is_none() || meta_owner != owner {
        return Err(RpcError::value_error(
            "native context route binding differs",
        ));
    }

    let template = payload
        .get("template")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let fields: Vec<&str> = ["max_tokens", "max_completion_tokens"]
        .into_iter()
        .filter(|k| template.contains_key(*k))
        .collect();
    if fields.len() != 1 {
        return Err(RpcError::value_error(
            "native context output binding differs",
        ));
    }
    let output = template.get(fields[0]).cloned().unwrap_or(Value::Null);

    let catalog = payload.get("catalog").and_then(Value::as_object);
    let catalog_ok = catalog.is_some_and(|c| c.values().all(Value::is_object));
    if !catalog_ok {
        return Err(RpcError::value_error(
            "native context catalog binding differs",
        ));
    }
    let catalog = catalog.unwrap();

    let tools = payload.get("tools").and_then(Value::as_array);
    let tools_ok = tools.is_some_and(|arr| {
        arr.iter().all(|tool| {
            tool.as_object()
                .and_then(|t| t.get("function"))
                .and_then(Value::as_object)
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str)
                .is_some_and(|n| catalog.contains_key(n))
        })
    });
    if !tools_ok {
        return Err(RpcError::value_error(
            "native context visible tools differ from execution authority",
        ));
    }

    let bound_meta = py_json_dumps(
        &json!([payload.get("metadata").unwrap_or(&Value::Null), output]),
        false,
        false,
        false,
    )?;
    let bound_tools = py_json_dumps(&Value::Array(tools.unwrap().clone()), false, false, false)?;

    Ok(json!({
        "output": output,
        "bound_meta": bound_meta,
        "bound_tools": bound_tools,
    }))
}

fn context_check_and_prepare(payload: &Value) -> RpcResult<Value> {
    let phase = payload
        .get("phase")
        .and_then(Value::as_str)
        .unwrap_or("check");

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
    let task_status = payload.get("task_status").and_then(Value::as_str);
    let is_bound = payload
        .get("is_bound")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if closed
        || owner.is_none()
        || req_owner != owner
        || task_id.is_none()
        || req_task_id != task_id
        || task_actual_id != task_id
        || task_user_id != owner
        || !matches!(task_status, Some("pending" | "running"))
        || !is_bound
    {
        return Err(RpcError::value_error(
            "native context round ownership changed",
        ));
    }

    if phase == "prepare_deadline" {
        if let Some(dl_val) = payload.get("deadline_monotonic_ns") {
            if !dl_val.is_null() {
                let Some(dl) = strict_u64(Some(dl_val)) else {
                    return Err(RpcError::value_error("native context deadline invalid"));
                };
                let now_ns = strict_u64(payload.get("now_monotonic_ns")).unwrap_or(0);
                if dl <= now_ns {
                    return Err(RpcError::timeout_error("native context deadline expired"));
                }
            }
        }
        return Ok(json!({"ok": true}));
    }

    if phase == "prepare_owned" {
        if let Some(dl) = strict_u64(payload.get("deadline_monotonic_ns")) {
            let now_ns = strict_u64(payload.get("now_monotonic_ns")).unwrap_or(0);
            if now_ns >= dl {
                return Err(RpcError::timeout_error(
                    "native context deadline expired before worker entry",
                ));
            }
        }
        let messages_is_list = payload
            .get("messages_is_list")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let history_messages = strict_i64(payload.get("history_messages"));
        let messages_len = strict_i64(payload.get("messages_len"));
        if !messages_is_list || history_messages != messages_len {
            return Err(RpcError::value_error(
                "native context history binding differs",
            ));
        }
        let model = opt_str(payload.get("task_model"));
        let logical_model = opt_str(payload.get("logical_model"));
        let wire_model = opt_str(payload.get("wire_model"));
        if !model.is_empty() && model != logical_model && model != wire_model {
            return Err(RpcError::value_error(
                "native context model binding changed",
            ));
        }
    }

    Ok(json!({"ok": true}))
}

fn context_settle_eligibility(payload: &Value) -> RpcResult<Value> {
    let owner = strict_i64(payload.get("owner"));
    let req_owner = strict_i64(payload.get("req_owner"));
    let task_id = payload.get("task_id").and_then(Value::as_str);
    let req_task_id = payload.get("req_task_id").and_then(Value::as_str);
    if owner.is_none() || req_owner != owner || task_id.is_none() || req_task_id != task_id {
        return Err(RpcError::value_error(
            "native context settlement identity differs",
        ));
    }
    let evidence = payload.get("evidence").and_then(Value::as_object);
    let task_aborted = payload
        .get("task_aborted")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let result_cancelled = payload
        .get("result_cancelled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let should_confirm = evidence.is_some_and(|e| {
        e.get("kind").and_then(Value::as_str) == Some("returned")
            && e.get("provider_state").and_then(Value::as_str) == Some("provider_finished")
    }) && !task_aborted
        && !result_cancelled;
    Ok(json!({"should_confirm": should_confirm}))
}

fn prepared_task_validate_and_build(payload: &Value) -> RpcResult<Value> {
    let req_and_exec_valid = payload
        .get("request_and_executor_valid")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let Some(cfg) = payload.get("configuration").and_then(Value::as_object) else {
        return Err(RpcError::value_error(
            "native prepared invocation requires owned preparation and resources",
        ));
    };
    if !req_and_exec_valid {
        return Err(RpcError::value_error(
            "native prepared invocation requires owned preparation and resources",
        ));
    }

    let task_is_dict = payload
        .get("task_is_dict")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let lifetime_ok = payload
        .get("lifetime_ok")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let cp_lifetime_ok = payload
        .get("checkpoint_lifetime_ok")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let owner = strict_i64(payload.get("owner"));
    let task_user_id = strict_i64(payload.get("task_user_id"));
    let task_id = nonempty_str(payload.get("task_id"));
    let task_status = payload.get("task_status").and_then(Value::as_str);
    let model = nonempty_str(payload.get("model"));
    let cfg_matches = payload
        .get("cfg_matches_task")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let messages_valid = payload
        .get("messages_valid")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let tool_list_valid = payload
        .get("tool_list_valid")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if !task_is_dict
        || !lifetime_ok
        || !cp_lifetime_ok
        || owner.is_none()
        || task_user_id != owner
        || task_id.is_none()
        || !matches!(task_status, Some("pending" | "running"))
        || model.is_none()
        || !cfg_matches
        || !messages_valid
        || !tool_list_valid
    {
        return Err(RpcError::value_error(
            "native prepared invocation task or context differs",
        ));
    }

    if payload.get("has_route_group") == Some(&Value::Bool(true))
        && payload.get("route_group_valid") != Some(&Value::Bool(true))
    {
        return Err(RpcError::value_error(
            "native prepared invocation issued route differs",
        ));
    }

    let reserved_set: HashSet<&str> = PREPARED_RESERVED_FIELDS
        .iter()
        .chain(ROUTE_OVERRIDE_FIELDS.iter())
        .copied()
        .collect();
    if cfg.keys().any(|k| reserved_set.contains(k.as_str())) {
        return Err(RpcError::value_error(
            "native prepared resource profile overrides preparation or routing",
        ));
    }

    let mut next_cfg = cfg.clone();
    if let Some(ver) = payload.get("protocol_version") {
        next_cfg.insert("version".to_string(), ver.clone());
    }
    next_cfg.insert("type".to_string(), Value::String("configure".to_string()));
    next_cfg.insert("owner_user_id".to_string(), json!(owner.unwrap()));
    next_cfg.insert(
        "task_id".to_string(),
        Value::String(task_id.unwrap().to_string()),
    );
    next_cfg
        .entry("text_progress".to_string())
        .or_insert(Value::Bool(true));
    next_cfg
        .entry("total_tool_calls".to_string())
        .or_insert(Value::Null);
    next_cfg
        .entry("retain_execution_history".to_string())
        .or_insert(Value::Bool(true));

    let multimodal = next_cfg.get("tool_feedback").and_then(Value::as_str) == Some("multimodal");
    Ok(json!({
        "configuration": Value::Object(next_cfg),
        "multimodal": multimodal,
    }))
}

fn pricing_numeric(val: &Value) -> RpcResult<f64> {
    if val.is_boolean() {
        return Err(RpcError::native_pricing_error(
            "native price numeric value invalid",
        ));
    }
    if let Some(f) = val.as_f64() {
        return Ok(f);
    }
    if let Some(s) = val.as_str() {
        if let Ok(f) = s.trim().parse::<f64>() {
            return Ok(f);
        }
    }
    Err(RpcError::native_pricing_error(
        "native price numeric value invalid",
    ))
}

fn pricing_init_validate(payload: &Value) -> RpcResult<Value> {
    let margin = strict_finite_f64(payload.get("margin"));
    if margin.is_none_or(|m| m < 0.0) {
        return Err(RpcError::value_error(
            "native pricing requires an explicit resolved margin",
        ));
    }
    if payload.get("ports_callable") != Some(&Value::Bool(true)) {
        return Err(RpcError::type_error(
            "native price resolver ports must be callable",
        ));
    }
    Ok(json!({"ok": true}))
}

fn pricing_validate_binding(payload: &Value) -> RpcResult<Value> {
    let owner = strict_i64(payload.get("owner"));
    let req_owner = strict_i64(payload.get("req_owner"));
    let tenant = opt_str(payload.get("tenant_id"));
    let req_tenant = opt_str(payload.get("req_tenant_id"));
    let meta = payload.get("metadata").and_then(Value::as_object);
    let meta_owner = meta.and_then(|m| strict_i64(m.get("owner_user_id")));
    let meta_tenant = meta.map(|m| opt_str(m.get("tenant_id"))).unwrap_or("");
    let logical_model = meta.and_then(|m| nonempty_str(m.get("logical_model")));
    let provider_id = meta.and_then(|m| nonempty_str(m.get("provider_id")));

    if owner.is_none()
        || req_owner != owner
        || req_tenant != tenant
        || meta_owner != owner
        || meta_tenant != tenant
        || logical_model.is_none()
        || provider_id.is_none()
    {
        return Err(RpcError::native_pricing_error(
            "native price route binding differs",
        ));
    }
    Ok(json!({"ok": true}))
}

fn pricing_build_resolved_payload(payload: &Value) -> RpcResult<Value> {
    if payload.get("unsent") == Some(&Value::Bool(true)) {
        return Err(RpcError::native_pricing_error(
            "native price requires sent usage",
        ));
    }
    if strict_finite_f64(payload.get("at")).is_none() {
        return Err(RpcError::native_pricing_error(
            "native pricing clock invalid",
        ));
    }
    let Some(row) = payload.get("row").and_then(Value::as_object) else {
        return Err(RpcError::native_pricing_error(
            "native model price unavailable",
        ));
    };
    let input_val = row.get("input").filter(|v| !v.is_null());
    let output_val = row.get("output").filter(|v| !v.is_null());
    let src = row.get("_pricingSource").and_then(Value::as_str);
    if input_val.is_none()
        || output_val.is_none()
        || matches!(src, Some("default_estimate" | "qwen_default_estimate"))
    {
        return Err(RpcError::native_pricing_error(
            "native model price unavailable",
        ));
    }

    let prompt_tokens = strict_u64(payload.get("prompt_tokens")).unwrap_or(0);
    let input = pricing_numeric(input_val.unwrap())?;
    let output = pricing_numeric(output_val.unwrap())?;
    let cw = match row.get("cacheWriteMul") {
        Some(v) => pricing_numeric(v)?,
        None => 1.25,
    };
    let cr = match row.get("cacheReadMul") {
        Some(v) => pricing_numeric(v)?,
        None => 0.10,
    };
    let usd_to_cny = pricing_numeric(payload.get("usd_to_cny").unwrap_or(&Value::Null))?;
    let currency_raw = row.get("currency");
    let currency = if py_truthy(currency_raw) {
        match currency_raw {
            Some(Value::String(s)) => s.to_uppercase(),
            Some(v) => v.to_string().to_uppercase(),
            None => "USD".to_string(),
        }
    } else {
        "USD".to_string()
    };
    let margin = payload.get("margin").cloned().unwrap_or(json!(0.0));

    Ok(json!({
        "prompt_tokens": prompt_tokens,
        "input": input,
        "output": output,
        "cache_write_multiplier": cw,
        "cache_read_multiplier": cr,
        "usd_to_cny": usd_to_cny,
        "currency": currency,
        "margin": margin,
    }))
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "native_runtime.model_account_validate_binding" => model_account_validate_binding(payload),
        "native_runtime.model_account_transition_guard" => model_account_transition_guard(payload),
        "native_runtime.model_account_extract_cache_exchange" => {
            model_account_extract_cache_exchange(payload)
        }
        "native_runtime.application_freeze_profile" => {
            let frozen =
                freeze_profile_internal(payload.get("configuration").unwrap_or(&Value::Null))?;
            Ok(Value::String(frozen))
        }
        "native_runtime.application_root_config_validate" => {
            application_root_config_validate(payload)
        }
        "native_runtime.application_bind_task_plan" => application_bind_task_plan(payload),
        "native_runtime.context_init_validate" => context_init_validate(payload),
        "native_runtime.context_bind_route_validate" => context_bind_route_validate(payload),
        "native_runtime.context_check_and_prepare" => context_check_and_prepare(payload),
        "native_runtime.context_settle_eligibility" => context_settle_eligibility(payload),
        "native_runtime.prepared_task_validate_and_build" => {
            prepared_task_validate_and_build(payload)
        }
        "native_runtime.pricing_init_validate" => pricing_init_validate(payload),
        "native_runtime.pricing_validate_binding" => pricing_validate_binding(payload),
        "native_runtime.pricing_build_resolved_payload" => pricing_build_resolved_payload(payload),
        _ => Err(RpcError::value_error(format!(
            "unknown native_runtime account/app/context/prepared/pricing op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn freeze_profile_rejects_route_override_and_operation_id() {
        let err = dispatch(
            "native_runtime.application_freeze_profile",
            &json!({
                "configuration": {
                    "endpoint": "https://evil.example",
                    "terminal_persistence": {},
                    "model_control": {"pricing": true},
                    "model_counter": {},
                    "policy": {},
                }
            }),
        )
        .unwrap_err();
        assert_eq!(err.error_type, "NativeConfigurationError");

        let ok = dispatch(
            "native_runtime.application_freeze_profile",
            &json!({
                "configuration": {
                    "terminal_persistence": {"attempts": 2, "ack_ms": 1000},
                    "model_control": {"pricing": true},
                    "model_counter": {},
                    "policy": {},
                }
            }),
        )
        .unwrap();
        assert!(ok.as_str().unwrap().contains("terminal_persistence"));
    }

    #[test]
    fn pricing_rejects_default_estimate_and_bool_numeric() {
        let est = dispatch(
            "native_runtime.pricing_build_resolved_payload",
            &json!({
                "unsent": false,
                "at": 1700000000.0,
                "prompt_tokens": 100,
                "usd_to_cny": 7.2,
                "margin": 0.1,
                "row": {"input": 1.0, "output": 2.0, "_pricingSource": "default_estimate"},
            }),
        )
        .unwrap_err();
        assert_eq!(est.error_type, "NativePricingError");
        assert_eq!(est.message, "native model price unavailable");

        let bval = dispatch(
            "native_runtime.pricing_build_resolved_payload",
            &json!({
                "unsent": false,
                "at": 1700000000.0,
                "prompt_tokens": 100,
                "usd_to_cny": 7.2,
                "margin": 0.1,
                "row": {"input": true, "output": 2.0},
            }),
        )
        .unwrap_err();
        assert_eq!(bval.error_type, "NativePricingError");
        assert_eq!(bval.message, "native price numeric value invalid");
    }

    #[test]
    fn oauth_header_validation_case_insensitive_bearer() {
        let ok = dispatch(
            "native_runtime.model_account_validate_binding",
            &json!({
                "kind": "validate_oauth_headers",
                "headers": {"Authorization": "Bearer secret-token"},
            }),
        )
        .unwrap();
        assert_eq!(ok["ok"], true);

        let bad = dispatch(
            "native_runtime.model_account_validate_binding",
            &json!({
                "kind": "validate_oauth_headers",
                "headers": {"authorization": "Bearer   "},
            }),
        )
        .unwrap_err();
        assert_eq!(
            bad.message,
            "native OAuth resolver returned incomplete authorization"
        );
    }
}
