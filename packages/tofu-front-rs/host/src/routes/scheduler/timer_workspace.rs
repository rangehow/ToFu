//! Read-only file readiness for an owner-authorized managed workspace.

use super::{local_iso_now, random_hex, timer_identity, NativeRoutes, RouteStorageError};
use crate::auth::AuthContext;
use serde_json::{json, Map, Value};
use tofu_contracts::timer_management::{
    evaluation_refusal, matches_timer_creator_evidence, workspace_file_condition,
};

pub(super) async fn check_workspace(
    routes: &NativeRoutes,
    principal: &AuthContext,
    owner: u64,
    timer_id: &str,
    timer: &Value,
) -> Result<Option<Value>, RouteStorageError> {
    if principal.via_open_mode {
        return Ok(None);
    }
    check_workspace_inner(routes, Some(principal), owner, timer_id, timer).await
}

/// Evaluate a workspace-file condition timer from the background sweep loop
/// using the owner's durable execution identity and workspace binding.
pub(super) async fn check_workspace_background(
    routes: &NativeRoutes,
    owner: u64,
    timer_id: &str,
    timer: &Value,
) -> Result<Option<Value>, RouteStorageError> {
    check_workspace_inner(routes, None, owner, timer_id, timer).await
}

async fn check_workspace_inner(
    routes: &NativeRoutes,
    principal: Option<&AuthContext>,
    owner: u64,
    timer_id: &str,
    timer: &Value,
) -> Result<Option<Value>, RouteStorageError> {
    let Some(relative) = workspace_file_condition(timer) else {
        return Ok(None);
    };
    let Some(poll_count) = timer["poll_count"].as_i64() else {
        return Ok(None);
    };
    let Some(conversation) = timer["conv_id"].as_str() else {
        return Ok(None);
    };
    let mut payload = timer_identity(owner, timer_id);
    payload.insert("creator_evidence".into(), json!(true));
    let authorized = routes.query("timer.get", payload).await?;
    if authorized.is_null() {
        return Ok(Some(json!({"outcome":"missing"})));
    }
    if let Some(outcome) = evaluation_refusal(&authorized, poll_count) {
        return Ok(Some(
            json!({"outcome":outcome,"poll_count":authorized["poll_count"]}),
        ));
    }
    let evidence = &authorized["creator_evidence"];
    if !authorized.as_object().is_some_and(|current| {
        matches_timer_creator_evidence(current, evidence)
            && authorized["condition_command"] == timer["condition_command"]
            && authorized["conv_id"] == conversation
    }) {
        return Ok(None);
    }
    let lookup = Map::from_iter([
        ("user_id".into(), json!(owner)),
        ("attempt_id".into(), evidence["attempt_id"].clone()),
        ("include_execution_config".into(), json!(true)),
    ]);
    let attempt = routes.query("turn.attempt.get", lookup).await?;
    if attempt["attemptId"] != evidence["attempt_id"]
        || attempt["turnId"] != evidence["turn_id"]
        || attempt["conversationId"] != conversation
        || attempt["taskId"] != authorized["source_task_id"]
    {
        return Ok(None);
    }
    let Some(config) = attempt["config"].as_object() else {
        return Ok(None);
    };
    let root = match principal {
        Some(principal) => crate::routes::conversations_ext::verify_managed_owner_workspace(
            routes,
            principal,
            config,
            owner,
            conversation,
        ),
        None => crate::routes::conversations_ext::verify_managed_owner_workspace_for_owner(
            routes,
            config,
            owner,
            conversation,
        ),
    };
    let Some(root) = root else {
        return Ok(None);
    };
    let relative = relative.to_owned();
    let Ok(Ok(ready)) = tokio::task::spawn_blocking(move || {
        tofu_resource_fabric::migration::workspace_regular_file(&root, &relative)
    })
    .await
    else {
        return Ok(None);
    };
    let nonce = random_hex(16).map_err(|_| {
        RouteStorageError::new(
            "database_internal",
            "Cannot assign a workspace timer check",
            false,
            None,
            None,
        )
    })?;
    let mut payload = timer_identity(owner, timer_id);
    payload.insert("workspace_check".into(), json!({
        "check":{"poll_count":poll_count,"now":local_iso_now(),"worker_id":format!("timer-check:{nonce}")},
        "condition_command":timer["condition_command"],"creator_evidence":evidence,"ready":ready,
    }));
    routes
        .command(
            "timer.update",
            payload,
            Some(format!("timer.workspace-check:{nonce}")),
        )
        .await
        .map(Some)
}
