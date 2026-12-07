//! Admit an owner's exact retained plan through atomic Turn birth.
use super::turn_submit::{attended_tenant, meaningful, ordinary_config, protected, AdmissionError};
use super::*;
use crate::routes::{require_principal, sha256_hex};
use tofu_conversation_sync::command_policy::{
    plan_execute_plan_turn_args, prepare_execute_plan_config, validate_execute_plan_request,
    validate_execute_plan_source, ATTEMPT_DISPATCH_REQUEST_STARTED_AT_MS_CONFIG_KEY,
};
use tofu_core_utils::turn_contracts::plan_execution_document;

#[allow(clippy::too_many_arguments)]
pub(super) async fn execute(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
    request_started_at_ms: i64,
    conversation: &str,
    turn_id: &str,
) -> Response<BoxBody> {
    let owner = match require_scope_opt(method, path, principal, "chat", request_id) {
        Ok(owner) => owner,
        Err(response) => return response,
    };
    let principal = match require_principal(principal, method, path, request_id) {
        Ok(principal) => principal,
        Err(response) => return response,
    };
    let bad_request = |message| v4_bad_request(method, message, path, request_id);
    let stale = |message| {
        v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "stale_projection",
            message,
            path,
            request_id,
        )
    };
    let unsupported = || {
        v4_problem_with_code(
            method,
            StatusCode::NOT_IMPLEMENTED,
            "execution_operation_unsupported",
            "This Plan requires its declared execution owner",
            path,
            request_id,
        )
    };
    let request = match parse_json_body(body, headers, false, false, None) {
        Ok(request) => request,
        Err(error) => return bad_request(&error),
    };
    let request = match validate_execute_plan_request(&request) {
        Ok(request) => request,
        Err((_, detail)) => return bad_request(&detail),
    };
    let Some(revision) = request["expectedProjectionRevision"]
        .as_i64()
        .filter(|revision| *revision >= 0)
    else {
        return bad_request("expectedProjectionRevision must be a non-negative integer");
    };
    let Some(command) = request["commandId"].as_str() else {
        return bad_request("Invalid commandId");
    };
    if command.trim().is_empty() || command.chars().count() > 256 {
        return bad_request("Invalid commandId");
    }
    let tenant = match attended_tenant(routes, principal, owner) {
        Ok(tenant) => tenant,
        Err(error) => return error.response(method, path, request_id),
    };
    let document = match load_conversation_meta(routes, owner, conversation, false).await {
        Ok(Some(document)) => document,
        Ok(None) => return v4_not_found(method, "Conversation not found", path, request_id),
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    let source = match routes
        .query(
            "turn.get",
            Map::from_iter([
                ("conversation_id".into(), json!(conversation)),
                ("user_id".into(), json!(owner)),
                ("turn_id".into(), json!(turn_id)),
            ]),
        )
        .await
    {
        Ok(Value::Object(source)) => source,
        Ok(_) => return v4_not_found(method, "Turn not found", path, request_id),
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    let Some(plan_id) = request["planId"].as_str() else {
        return bad_request("Invalid planId");
    };
    let selected = match validate_execute_plan_source(&source, revision, plan_id) {
        Ok(selected) => selected,
        Err((kind, detail)) if kind == "conflict:stale_projection" => return stale(&detail),
        Err((_, detail)) => return bad_request(&detail),
    };
    let Some(handoff) = plan_execution_document(&json!({
        "planId":plan_id, "planText":selected["planText"], "sourceTurnId":turn_id,
        "sourceProjectionRevision":revision, "contextMode":request["contextMode"],
    })) else {
        return bad_request("The source Turn has an invalid proposed plan");
    };
    let metadata = document.get("metadata").and_then(Value::as_object);
    let settings = document
        .get("settings")
        .or_else(|| metadata.and_then(|metadata| metadata.get("settings")))
        .and_then(Value::as_object)
        .map(prepare_execute_plan_config);
    let Some(request_config) = request["config"].as_object() else {
        return bad_request("Invalid plan config");
    };
    let config = prepare_execute_plan_config(request_config);
    if [&config]
        .into_iter()
        .chain(settings.as_ref())
        .any(|settings| {
            protected(conversation, settings)
                || settings.get("externalRuntime").is_some_and(meaningful)
        })
        || metadata.is_some_and(|metadata| protected(conversation, metadata))
    {
        return unsupported();
    }
    let mut config = match ordinary_config(
        routes,
        principal,
        owner,
        conversation,
        tenant.as_deref(),
        &config,
        settings.as_ref(),
        None,
    ) {
        Ok(config) => prepare_execute_plan_config(&config),
        Err(error) => return error.response(method, path, request_id),
    };
    config.insert(
        ATTEMPT_DISPATCH_REQUEST_STARTED_AT_MS_CONFIG_KEY.into(),
        json!(request_started_at_ms),
    );
    let planned = plan_execute_plan_turn_args(
        &source,
        command,
        turn_id,
        &handoff,
        request_started_at_ms as f64 / 1000.0,
    );
    let Some(mut payload) = planned["kwargs"].as_object().cloned() else {
        return v4_internal_error(
            method,
            "Plan execution payload is unavailable",
            path,
            request_id,
        );
    };
    payload.extend(Map::from_iter([
        ("conversation_id".into(), json!(conversation)),
        ("user_id".into(), json!(owner)),
        (
            "expected_parent_projection_revision".into(),
            json!(revision),
        ),
        ("require_lane_idle".into(), json!(true)),
        ("reject_if_human_queued".into(), json!(true)),
        ("dispatch_worker".into(), json!(true)),
        (
            "dispatch_principal".into(),
            config["_conversationExecutionIdentity"]["principal"].clone(),
        ),
        ("config".into(), Value::Object(config)),
    ]));
    let receipt = format!(
        "conversation-plan-execute:{}",
        sha256_hex(format!("{conversation}\n{command}").as_bytes())
    );
    match routes
        .command("turn.create_pair", payload, Some(receipt))
        .await
    {
        Ok(Value::Object(mut result)) => {
            let aborted = result.get("aborted") == Some(&Value::Bool(true));
            if !aborted {
                if result["submittedTurn"]["projection"]["planExecution"] != handoff {
                    return stale("The command ID already identifies a different Turn");
                }
                if result["attempt"]["taskId"]
                    .as_str()
                    .is_none_or(str::is_empty)
                {
                    return AdmissionError::Unavailable.response(method, path, request_id);
                }
            }
            if aborted && !result.contains_key("conversationRevision") {
                let revision = metadata
                    .and_then(|metadata| metadata.get("rev"))
                    .cloned()
                    .unwrap_or(json!(0));
                result.insert("conversationRevision".into(), revision);
            }
            result.remove("_needsStart");
            result.insert("conversationId".into(), json!(conversation));
            v4_json_response(method, StatusCode::OK, &Value::Object(result), request_id)
        }
        Ok(_) => AdmissionError::Unavailable.response(method, path, request_id),
        Err(error)
            if matches!(
                error.code.as_str(),
                "turn_lane_advanced" | "turn_parent_invalid"
            ) =>
        {
            stale("The proposed plan changed or is no longer the lane tail")
        }
        Err(error)
            if matches!(
                error.code.as_str(),
                "turn_in_progress" | "turn_superseded_by_human"
            ) =>
        {
            v4_problem_with_code(
                method,
                StatusCode::CONFLICT,
                &error.code,
                "The lane changed before Plan admission",
                path,
                request_id,
            )
        }
        Err(error) => v4_storage_problem(method, &error, path, request_id, false),
    }
}
