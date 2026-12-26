use crate::auth::AuthContext;
use crate::routes::{
    local_iso_now, local_now, now_millis, parse_json_body, random_hex, require_owner_id,
    unix_secs_from_civil, v4_bad_request, v4_conditional_read_response, v4_forbidden,
    v4_json_response, v4_problem_with_code, v4_storage_problem, v4_unauthorized, NativeRoutes,
    RouteStorageError,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use tofu_core_utils::json_store::write_private_bytes_atomic;

use super::bindings::*;
use super::delegation_history::*;
use super::instructions_portfolio::*;
use super::provision::*;

pub(in crate::routes) const WATCHDOG_SIGNALS_NAMESPACE: &str = "watchdog.signals.v1";
pub(in crate::routes) const WATCHDOG_OPEN_SIGNALS_NAMESPACE: &str = "router.watchdog.open.v1";

pub(super) const WATCHDOG_SYSTEM_KEY: &str = "router-watchdog-review";
pub(super) const WATCHDOG_TASK_TYPE: &str = "router_watchdog_review";
pub(super) const WATCHDOG_DEFAULT_SCHEDULE: &str = "7,37 * * * *";
pub(super) const PORTFOLIO_SYSTEM_KEY: &str = "router-portfolio-review";
pub(super) const PORTFOLIO_TASK_TYPE: &str = "router_portfolio_review";
pub(super) const PORTFOLIO_DEFAULT_SCHEDULE: &str = "30 9 * * *";
pub(super) const DUE_CLAIM_INTERVAL_SECONDS: i64 = 55;
pub(super) const REVIEW_MAX_RUNTIME_S: i64 = 300;

pub(super) async fn handle_watchdog(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let location = watchdog_location(routes, owner_id);
    let binding = match read_coordination_binding(routes, owner_id, &location).await {
        Ok(b) => b,
        Err(BindingError::BadRequest(msg)) => {
            return v4_bad_request(method, &msg, path, request_id)
        }
        Err(BindingError::Storage(err)) => {
            return v4_storage_problem(method, &err, path, request_id, false);
        }
    };
    let mut task_payload = Map::new();
    task_payload.insert(
        "task_id".to_owned(),
        Value::String(format!("system-{owner_id}-{WATCHDOG_SYSTEM_KEY}")),
    );
    task_payload.insert("user_id".to_owned(), Value::from(owner_id));
    let task = match routes.query("scheduler.task.get", task_payload).await {
        Ok(v) => v,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let review = match task.as_object() {
        Some(obj) if obj.get("system_key").and_then(Value::as_str) == Some(WATCHDOG_SYSTEM_KEY) => {
            json!({
                "enabled": json_truthy(obj.get("enabled")),
                "schedule": obj.get("schedule").cloned().unwrap_or_else(|| Value::String(WATCHDOG_DEFAULT_SCHEDULE.to_owned())),
                "taskId": obj.get("id").cloned().unwrap_or(Value::Null),
            })
        }
        _ => json!({
            "enabled": false,
            "schedule": WATCHDOG_DEFAULT_SCHEDULE,
            "taskId": Value::Null,
        }),
    };
    let mut data = binding.to_binding_only();
    data.insert("review".to_owned(), review);
    v4_conditional_read_response(method, headers, &Value::Object(data), request_id)
}

pub(super) async fn handle_watchdog_ensure(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    if let Err(msg) = require_idempotency_key_256(headers) {
        return Some(v4_bad_request(method, msg, path, request_id));
    }
    if let Err(msg) = parse_json_body(body, headers, false, true, Some(&[])) {
        return Some(v4_bad_request(method, &msg, path, request_id));
    }
    let (_, wd_location) = match provision_router_home_fs(routes, owner_id).await {
        Ok(paths) => paths,
        Err(detail) => {
            return Some(v4_problem_with_code(
                method,
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                &detail,
                path,
                request_id,
            ));
        }
    };
    let binding = match ensure_coordinator_binding(
        routes,
        owner_id,
        &wd_location,
        CoordinatorRoleKind::Watchdog,
    )
    .await
    {
        Ok(b) => b,
        Err(BindingError::BadRequest(msg)) => {
            return Some(v4_bad_request(method, &msg, path, request_id));
        }
        Err(BindingError::Storage(err)) => {
            return Some(v4_storage_problem(method, &err, path, request_id, false));
        }
    };
    if let Err(err) = ensure_default_watchdog_review_task(routes, owner_id).await {
        return Some(v4_storage_problem(method, &err, path, request_id, false));
    }
    match read_watchdog_state_value(routes, owner_id, &binding).await {
        Ok(next_state) => {
            let final_sched = next_state
                .get("review")
                .and_then(|r| r.get("schedule"))
                .and_then(Value::as_str)
                .unwrap_or(WATCHDOG_DEFAULT_SCHEDULE)
                .to_owned();
            let final_enabled = next_state
                .get("review")
                .and_then(|r| r.get("enabled"))
                .and_then(Value::as_bool)
                .unwrap_or(true);
            write_watchdog_heartbeat_async(routes, owner_id, &final_sched, final_enabled).await;
            Some(v4_json_response(
                method,
                StatusCode::OK,
                &next_state,
                request_id,
            ))
        }
        Err(err) => Some(v4_storage_problem(method, &err, path, request_id, false)),
    }
}

pub(super) async fn read_watchdog_state_value(
    routes: &NativeRoutes,
    owner_id: i64,
    binding: &CoordinationBinding,
) -> Result<Value, RouteStorageError> {
    let mut task_payload = Map::new();
    task_payload.insert(
        "task_id".to_owned(),
        Value::String(format!("system-{owner_id}-{WATCHDOG_SYSTEM_KEY}")),
    );
    task_payload.insert("user_id".to_owned(), Value::from(owner_id));
    let task = routes.query("scheduler.task.get", task_payload).await?;
    let review = match task.as_object() {
        Some(obj) if obj.get("system_key").and_then(Value::as_str) == Some(WATCHDOG_SYSTEM_KEY) => {
            json!({
                "enabled": json_truthy(obj.get("enabled")),
                "schedule": obj.get("schedule").cloned().unwrap_or_else(|| Value::String(WATCHDOG_DEFAULT_SCHEDULE.to_owned())),
                "taskId": obj.get("id").cloned().unwrap_or(Value::Null),
            })
        }
        _ => json!({
            "enabled": false,
            "schedule": WATCHDOG_DEFAULT_SCHEDULE,
            "taskId": Value::Null,
        }),
    };
    let mut data = binding.to_binding_only();
    data.insert("review".to_owned(), review);
    Ok(Value::Object(data))
}

pub(super) fn write_watchdog_heartbeat_in_dir(
    logs_dir: std::path::PathBuf,
    owner_id: i64,
    schedule: String,
    enabled: bool,
) {
    let now_local = local_now();
    let now_secs = (now_millis() as f64) / 1000.0;
    let stale_after = if enabled {
        crate::routes::scheduler::next_cron_run(&schedule, now_local).map(|due| {
            (unix_secs_from_civil(&due) + DUE_CLAIM_INTERVAL_SECONDS + REVIEW_MAX_RUNTIME_S) as f64
        })
    } else {
        None
    };
    let record = json!({
        "version": 1,
        "owner": owner_id,
        "at": now_secs,
        "schedule": schedule,
        "enabled": enabled,
        "staleAfter": stale_after,
    });
    let target = logs_dir.join(format!("watchdog-heartbeat-{owner_id}.json"));
    if let Ok(bytes) = serde_json::to_vec(&record) {
        let _ = write_private_bytes_atomic(&target, &bytes);
    }
}

pub(super) async fn write_watchdog_heartbeat_async(
    routes: &NativeRoutes,
    owner_id: i64,
    schedule: &str,
    enabled: bool,
) {
    let logs_dir = routes.logs_dir();
    let schedule = schedule.to_owned();
    let _ = crate::spawn_blocking(move || {
        write_watchdog_heartbeat_in_dir(logs_dir, owner_id, schedule, enabled);
    })
    .await;
}
pub(super) async fn handle_watchdog_review(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(ctx) = principal else {
        return v4_unauthorized(method, path, request_id);
    };
    let Some(owner_id) = require_owner_id(Some(ctx)) else {
        return v4_unauthorized(method, path, request_id);
    };
    if !ctx.has_scope("agents:scheduler") {
        return v4_forbidden(
            method,
            "Missing required scope agents:scheduler",
            path,
            request_id,
        );
    }
    if let Err(msg) = require_idempotency_key_256(headers) {
        return v4_bad_request(method, msg, path, request_id);
    }
    let parsed = match parse_json_body(body, headers, false, true, Some(&["enabled", "schedule"])) {
        Ok(map) => map,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let Some(enabled) = parsed.get("enabled").and_then(Value::as_bool) else {
        return v4_bad_request(
            method,
            "Invalid router watchdogReviewRequest (enabled): boolean required",
            path,
            request_id,
        );
    };
    let requested_schedule = match parsed.get("schedule") {
        None => None,
        Some(Value::String(s))
            if (9..=512).contains(&s.chars().count()) && !s.trim().is_empty() =>
        {
            Some(s.trim().to_owned())
        }
        Some(_) => {
            return v4_bad_request(
                method,
                "Invalid router watchdogReviewRequest (schedule): invalid schedule",
                path,
                request_id,
            );
        }
    };

    let location = watchdog_location(routes, owner_id);
    let binding = match read_coordination_binding(routes, owner_id, &location).await {
        Ok(b) => b,
        Err(BindingError::BadRequest(msg)) => {
            return v4_bad_request(method, &msg, path, request_id)
        }
        Err(BindingError::Storage(err)) => {
            return v4_storage_problem(method, &err, path, request_id, false)
        }
    };
    if binding.availability != "available" {
        return v4_forbidden(
            method,
            "Open the Watchdog before configuring its review",
            path,
            request_id,
        );
    }

    let current_schedule = match read_watchdog_state_value(routes, owner_id, &binding).await {
        Ok(val) => val
            .get("review")
            .and_then(|r| r.get("schedule"))
            .and_then(Value::as_str)
            .unwrap_or(WATCHDOG_DEFAULT_SCHEDULE)
            .to_owned(),
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let schedule = requested_schedule.unwrap_or(current_schedule);
    if schedule.starts_with("once:") {
        return v4_bad_request(
            method,
            "The periodic review takes a recurring cron; re-checks are one-shot",
            path,
            request_id,
        );
    }
    if crate::routes::scheduler::next_cron_run(&schedule, local_now()).is_none() {
        return v4_bad_request(
            method,
            &format!("Cron expression '{schedule}' matches no date in the next year"),
            path,
            request_id,
        );
    }

    let now_iso = local_iso_now();
    let suffix = random_hex(16).unwrap_or_else(|_| format!("{}", now_millis()));
    let mut ensure_payload = Map::new();
    ensure_payload.insert(
        "system_key".to_owned(),
        Value::String(WATCHDOG_SYSTEM_KEY.to_owned()),
    );
    ensure_payload.insert(
        "task_id".to_owned(),
        Value::String(format!("system-{owner_id}-{WATCHDOG_SYSTEM_KEY}")),
    );
    ensure_payload.insert("user_id".to_owned(), Value::from(owner_id));
    ensure_payload.insert(
        "name".to_owned(),
        Value::String("Watchdog review".to_owned()),
    );
    ensure_payload.insert("schedule".to_owned(), Value::String(schedule.clone()));
    ensure_payload.insert(
        "task_type".to_owned(),
        Value::String(WATCHDOG_TASK_TYPE.to_owned()),
    );
    ensure_payload.insert(
        "command".to_owned(),
        Value::String(
            "Periodic Router Watchdog review (docs/ROUTER.md R7). Informational: the handler builds the health snapshot and wakes the Watchdog when something needs judgment.".to_owned(),
        ),
    );
    ensure_payload.insert(
        "description".to_owned(),
        Value::String(
            "Wakes the Router Watchdog when a lead is stalled or a fault is open.".to_owned(),
        ),
    );
    ensure_payload.insert("enabled".to_owned(), Value::Bool(enabled));
    ensure_payload.insert("reconcile_enabled".to_owned(), Value::Bool(true));
    ensure_payload.insert("notify_on_failure".to_owned(), Value::Bool(true));
    ensure_payload.insert("notify_on_success".to_owned(), Value::Bool(false));
    ensure_payload.insert("max_runtime".to_owned(), Value::from(REVIEW_MAX_RUNTIME_S));
    ensure_payload.insert("created_at".to_owned(), Value::String(now_iso.clone()));
    ensure_payload.insert("updated_at".to_owned(), Value::String(now_iso));
    ensure_payload.insert("tools_config".to_owned(), json!({}));
    ensure_payload.insert("condition_kind".to_owned(), Value::String("llm".to_owned()));
    if let Err(err) = routes
        .command(
            "scheduler.task.ensure",
            ensure_payload,
            Some(format!("scheduler.ensure:{WATCHDOG_SYSTEM_KEY}:{suffix}")),
        )
        .await
    {
        return v4_storage_problem(method, &err, path, request_id, false);
    }

    match read_watchdog_state_value(routes, owner_id, &binding).await {
        Ok(state) => {
            let final_sched = state
                .get("review")
                .and_then(|r| r.get("schedule"))
                .and_then(Value::as_str)
                .unwrap_or(&schedule)
                .to_owned();
            let final_enabled = state
                .get("review")
                .and_then(|r| r.get("enabled"))
                .and_then(Value::as_bool)
                .unwrap_or(enabled);
            write_watchdog_heartbeat_async(routes, owner_id, &final_sched, final_enabled).await;
            v4_json_response(method, StatusCode::OK, &state, request_id)
        }
        Err(err) => v4_storage_problem(method, &err, path, request_id, false),
    }
}
pub(super) async fn handle_portfolio_review(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(ctx) = principal else {
        return v4_unauthorized(method, path, request_id);
    };
    let Some(owner_id) = require_owner_id(Some(ctx)) else {
        return v4_unauthorized(method, path, request_id);
    };
    if !ctx.has_scope("agents:scheduler") {
        return v4_forbidden(
            method,
            "Missing required scope agents:scheduler",
            path,
            request_id,
        );
    }
    if let Err(msg) = require_idempotency_key_256(headers) {
        return v4_bad_request(method, msg, path, request_id);
    }
    let parsed = match parse_json_body(body, headers, false, true, Some(&["enabled"])) {
        Ok(map) => map,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let Some(enabled) = parsed.get("enabled").and_then(Value::as_bool) else {
        return v4_bad_request(
            method,
            "Invalid router portfolioReviewRequest (enabled): boolean required",
            path,
            request_id,
        );
    };

    let task_id = format!("system-{owner_id}-{PORTFOLIO_SYSTEM_KEY}");
    let mut get_payload = Map::new();
    get_payload.insert("task_id".to_owned(), Value::String(task_id.clone()));
    get_payload.insert("user_id".to_owned(), Value::from(owner_id));
    let existing = match routes.query("scheduler.task.get", get_payload).await {
        Ok(v) => v,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let has_task = existing
        .as_object()
        .is_some_and(|o| o.get("system_key").and_then(Value::as_str) == Some(PORTFOLIO_SYSTEM_KEY));

    let now_iso = local_iso_now();
    let suffix = random_hex(16).unwrap_or_else(|_| format!("{}", now_millis()));
    if !has_task {
        let mut ensure_payload = Map::new();
        ensure_payload.insert(
            "system_key".to_owned(),
            Value::String(PORTFOLIO_SYSTEM_KEY.to_owned()),
        );
        ensure_payload.insert("task_id".to_owned(), Value::String(task_id));
        ensure_payload.insert("user_id".to_owned(), Value::from(owner_id));
        ensure_payload.insert(
            "name".to_owned(),
            Value::String("Portfolio review".to_owned()),
        );
        ensure_payload.insert(
            "schedule".to_owned(),
            Value::String(PORTFOLIO_DEFAULT_SCHEDULE.to_owned()),
        );
        ensure_payload.insert(
            "task_type".to_owned(),
            Value::String(PORTFOLIO_TASK_TYPE.to_owned()),
        );
        ensure_payload.insert(
            "command".to_owned(),
            Value::String(
                "Deterministic portfolio review (docs/ROUTER.md R10): closes killed or expired initiatives and starts every opportunity the owner already authorized whose resources are available.".to_owned(),
            ),
        );
        ensure_payload.insert(
            "description".to_owned(),
            Value::String(
                "Reviews the opportunity registry and starts owner-authorized initiatives whose resources are available; no model request. Pausing stops starts, not started work.".to_owned(),
            ),
        );
        ensure_payload.insert("enabled".to_owned(), Value::Bool(enabled));
        ensure_payload.insert("reconcile_enabled".to_owned(), Value::Bool(false));
        ensure_payload.insert("notify_on_failure".to_owned(), Value::Bool(true));
        ensure_payload.insert("notify_on_success".to_owned(), Value::Bool(false));
        ensure_payload.insert("max_runtime".to_owned(), Value::from(REVIEW_MAX_RUNTIME_S));
        ensure_payload.insert("created_at".to_owned(), Value::String(now_iso.clone()));
        ensure_payload.insert("updated_at".to_owned(), Value::String(now_iso));
        ensure_payload.insert("tools_config".to_owned(), json!({}));
        ensure_payload.insert("condition_kind".to_owned(), Value::String("llm".to_owned()));
        if let Err(err) = routes
            .command(
                "scheduler.task.ensure",
                ensure_payload,
                Some(format!("scheduler.ensure:{PORTFOLIO_SYSTEM_KEY}:{suffix}")),
            )
            .await
        {
            return v4_storage_problem(method, &err, path, request_id, false);
        }
    } else {
        let mut upd = Map::new();
        upd.insert("task_id".to_owned(), Value::String(task_id.clone()));
        upd.insert("user_id".to_owned(), Value::from(owner_id));
        upd.insert("enabled".to_owned(), Value::Bool(enabled));
        upd.insert("updated_at".to_owned(), Value::String(now_iso));
        if let Err(err) = routes
            .command(
                "scheduler.task.update",
                upd,
                Some(format!("scheduler.update:{task_id}:{suffix}")),
            )
            .await
        {
            return v4_storage_problem(method, &err, path, request_id, false);
        }
    }

    match build_portfolio_state(routes, owner_id).await {
        Ok(state) => v4_json_response(method, StatusCode::OK, &state, request_id),
        Err(err) => v4_storage_problem(method, &err, path, request_id, false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watchdog_review_heartbeat_refuses_symlink_and_leaves_no_stray_tmp() {
        let logs_dir = tempfile::tempdir().unwrap();
        let outside_dir = tempfile::tempdir().unwrap();
        let outside_file = outside_dir.path().join("outside.json");
        std::fs::write(&outside_file, "keep-outside").unwrap();

        #[cfg(unix)]
        {
            let link = logs_dir.path().join("watchdog-heartbeat-7.json");
            std::os::unix::fs::symlink(&outside_file, &link).unwrap();
            write_watchdog_heartbeat_in_dir(
                logs_dir.path().to_path_buf(),
                7,
                WATCHDOG_DEFAULT_SCHEDULE.to_owned(),
                true,
            );
            assert!(
                std::fs::symlink_metadata(&link)
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                "watchdog heartbeat must refuse to replace symlink target"
            );
            assert_eq!(
                std::fs::read_to_string(&outside_file).unwrap(),
                "keep-outside"
            );
        }

        // Replacing a directory fails on rename and must leave no stray temp files.
        std::fs::create_dir(logs_dir.path().join("watchdog-heartbeat-8.json")).unwrap();
        write_watchdog_heartbeat_in_dir(
            logs_dir.path().to_path_buf(),
            8,
            WATCHDOG_DEFAULT_SCHEDULE.to_owned(),
            false,
        );

        write_watchdog_heartbeat_in_dir(
            logs_dir.path().to_path_buf(),
            9,
            WATCHDOG_DEFAULT_SCHEDULE.to_owned(),
            true,
        );
        let written = logs_dir.path().join("watchdog-heartbeat-9.json");
        let parsed: Value =
            serde_json::from_str(&std::fs::read_to_string(&written).unwrap()).unwrap();
        assert_eq!(parsed["owner"], json!(9));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::symlink_metadata(&written)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }

        let stray: Vec<_> = std::fs::read_dir(logs_dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().starts_with('.'))
            .collect();
        assert!(stray.is_empty(), "stray temporary files left: {stray:?}");
    }
}
