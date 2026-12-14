use crate::auth::AuthContext;
use crate::routes::{
    local_iso_now, normalize_project_path, now_millis, parse_json_body, random_hex,
    require_owner_id, sha256_hex, v4_bad_request, v4_json_response, v4_problem_with_code,
    v4_storage_problem, v4_unauthorized, NativeRoutes, RouteStorageError,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};

use super::bindings::*;
use super::delegation_history::*;
use super::watchdog_review::*;

pub(super) const PROVISION_SETTING: &str = "_coordinatorProvision";
pub(super) const PROVISION_CAS_ATTEMPTS: usize = 8;

pub(super) const ROUTER_HOME_AGENTS_MD: &str = "# Global Router home\n\n\
This workspace is the owner's Global Router home (`docs/ROUTER.md`).\n\
- `RESOURCES.md` lists owner-wide compute, queues, and storage resources without secrets.\n\
- `HOPE_QUEUE_POLICY.json` records off-limits Hope queues (`contracts/hope_queue_policy_v1.schema.json`).\n\
- Non-project delegated Workers execute in isolated worktrees and publish reviewed results here.\n\
- Do not commit credentials or runtime caches into this repository.\n";

pub(super) const HOPE_QUEUE_POLICY_SEED: &str = "{\n  \"version\": 1,\n  \"off_limits\": [\n    {\n      \"id\": \"m17\",\n      \"queue\": \"root.hldy_training_cluster.your-user.h910c_m17_public\",\n      \"since\": \"2026-11-13T11:01+08:00\",\n      \"reason\": \"queue admin 杨睿 asked for release; owner decision\"\n    }\n  ]\n}\n";

#[derive(Clone, Copy)]
pub(super) enum CoordinatorRoleKind {
    GlobalRouter,
    Watchdog,
}

impl CoordinatorRoleKind {
    fn title(self) -> &'static str {
        match self {
            Self::GlobalRouter => "Global Router",
            Self::Watchdog => "Router Watchdog",
        }
    }

    fn command_tag(self) -> &'static str {
        match self {
            Self::GlobalRouter => "global-router-ensure",
            Self::Watchdog => "router-watchdog-ensure",
        }
    }

    fn apply_role_settings(self, settings: &mut Map<String, Value>) {
        match self {
            Self::GlobalRouter => {
                settings.insert("_globalRouter".to_owned(), Value::Bool(true));
                settings.insert(
                    "sessionRole".to_owned(),
                    Value::String("global_router_l0".to_owned()),
                );
            }
            Self::Watchdog => {
                settings.insert("_watchdog".to_owned(), Value::Bool(true));
                settings.insert(
                    "sessionRole".to_owned(),
                    Value::String("watchdog".to_owned()),
                );
            }
        }
    }
}

pub(super) fn write_seed_once(path: &std::path::Path, content: &str) -> std::io::Result<()> {
    use std::io::Write;
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
    {
        Ok(mut file) => file.write_all(content.as_bytes()),
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(err) => Err(err),
    }
}

pub(super) async fn provision_router_home_fs(
    routes: &NativeRoutes,
    owner_id: i64,
) -> Result<(String, String), String> {
    let data_dir = routes.data_dir();
    let home_dir = data_dir.join("router").join(owner_id.to_string());
    let watchdog_dir = home_dir.join(".tofu-watchdog");
    let home_for_fs = home_dir.clone();
    let watchdog_for_fs = watchdog_dir.clone();
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        std::fs::create_dir_all(&home_for_fs)
            .map_err(|e| format!("Failed to create router home directory: {e}"))?;
        std::fs::create_dir_all(&watchdog_for_fs)
            .map_err(|e| format!("Failed to create watchdog directory: {e}"))?;
        if !home_for_fs.join(".git").exists() {
            let _ = std::process::Command::new("git")
                .args(["init", "-q"])
                .current_dir(&home_for_fs)
                .status();
        }
        if !watchdog_for_fs.join(".git").exists() {
            let _ = std::process::Command::new("git")
                .args(["init", "-q"])
                .current_dir(&watchdog_for_fs)
                .status();
        }
        let seeds = tofu_channels_router::router::owner_ops::dispatch_projects_misc(
            "home.seeds",
            &json!({}),
        )
        .map_err(|e| format!("Failed to load router home seeds: {e:?}"))?;
        if let Some(readme) = seeds.get("readme").and_then(Value::as_str) {
            write_seed_once(&home_for_fs.join("README.md"), readme)
                .map_err(|e| format!("Failed to seed README.md: {e}"))?;
        }
        if let Some(gitignore) = seeds.get("gitignore").and_then(Value::as_str) {
            write_seed_once(&home_for_fs.join(".gitignore"), gitignore)
                .map_err(|e| format!("Failed to seed .gitignore: {e}"))?;
        }
        if let Some(resources) = seeds.get("resources").and_then(Value::as_str) {
            write_seed_once(&home_for_fs.join("RESOURCES.md"), resources)
                .map_err(|e| format!("Failed to seed RESOURCES.md: {e}"))?;
        }
        write_seed_once(
            &home_for_fs.join("HOPE_QUEUE_POLICY.json"),
            HOPE_QUEUE_POLICY_SEED,
        )
        .map_err(|e| format!("Failed to seed HOPE_QUEUE_POLICY.json: {e}"))?;
        write_seed_once(&home_for_fs.join("AGENTS.md"), ROUTER_HOME_AGENTS_MD)
            .map_err(|e| format!("Failed to seed AGENTS.md: {e}"))?;
        Ok(())
    })
    .await
    .map_err(|e| format!("Router home provisioning task failed: {e}"))??;
    Ok((
        router_home_location(routes, owner_id),
        watchdog_location(routes, owner_id),
    ))
}

pub(super) async fn ensure_coordinator_binding(
    routes: &NativeRoutes,
    owner_id: i64,
    location: &str,
    role: CoordinatorRoleKind,
) -> Result<CoordinationBinding, BindingError> {
    for _ in 0..PROVISION_CAS_ATTEMPTS {
        let current = read_coordination_binding(routes, owner_id, location).await?;
        if current.availability == "available" {
            return Ok(current);
        }
        let key = format!("{owner_id}:{}", sha256_hex(current.project_path.as_bytes()));
        let identity_full =
            sha256_hex(format!("{key}\0{}\0{}", current.revision, role.command_tag()).as_bytes());
        let identity = &identity_full[..32];
        let conv_id = format!("coordinator-{identity}");

        let mut get_p = Map::new();
        get_p.insert("conv_id".to_owned(), Value::String(conv_id.clone()));
        get_p.insert("user_id".to_owned(), Value::from(owner_id));
        get_p.insert("derive_messages".to_owned(), Value::Bool(false));
        let mut existing = match routes.query("conversation.get", get_p.clone()).await {
            Ok(v) => v,
            Err(err) if err.code == "database_not_found" => Value::Null,
            Err(err) => return Err(BindingError::Storage(err)),
        };
        if existing.is_null() {
            let now = now_millis();
            let mut settings = Map::new();
            settings.insert(
                "projectPath".to_owned(),
                Value::String(current.project_path.clone()),
            );
            settings.insert(
                PROVISION_SETTING.to_owned(),
                Value::String(identity.to_owned()),
            );
            role.apply_role_settings(&mut settings);
            let mut create_p = Map::new();
            create_p.insert("conv_id".to_owned(), Value::String(conv_id.clone()));
            create_p.insert("user_id".to_owned(), Value::from(owner_id));
            create_p.insert("title".to_owned(), Value::String(role.title().to_owned()));
            create_p.insert("created_at".to_owned(), Value::from(now));
            create_p.insert("updated_at".to_owned(), Value::from(now));
            create_p.insert("settings".to_owned(), Value::Object(settings));
            routes
                .command(
                    "conversation.create",
                    create_p,
                    Some(format!("coordinator-provision:{identity}")),
                )
                .await
                .map_err(BindingError::Storage)?;
            existing = routes
                .query("conversation.get", get_p)
                .await
                .map_err(BindingError::Storage)?;
        }

        let actual_settings = existing
            .get("settings")
            .and_then(Value::as_object)
            .or_else(|| {
                existing
                    .get("metadata")
                    .and_then(|m| m.get("settings"))
                    .and_then(Value::as_object)
            });
        let valid_target = actual_settings.is_some_and(|s| {
            normalize_project_path(s.get("projectPath").and_then(Value::as_str).unwrap_or(""))
                == current.project_path
                && !json_truthy(s.get("archived"))
                && !json_truthy(s.get("readOnly"))
        });
        if !valid_target {
            return Err(BindingError::Storage(RouteStorageError::new(
                "database_conflict",
                "Provisioned coordinator conversation is unavailable",
                false,
                None,
                None,
            )));
        }

        let receipt_key = sha256_hex(format!("{key}\0provision:{identity}").as_bytes());
        let mut put_p = Map::new();
        put_p.insert(
            "namespace".to_owned(),
            Value::String(COORDINATION_BINDING_NAMESPACE.to_owned()),
        );
        put_p.insert("key".to_owned(), Value::String(key));
        put_p.insert("user_id".to_owned(), Value::from(owner_id));
        put_p.insert(
            "value".to_owned(),
            json!({
                "user_id": owner_id,
                "projectPath": current.project_path,
                "conversationId": conv_id,
            }),
        );
        put_p.insert("expected_version".to_owned(), Value::from(current.revision));
        match routes
            .command(
                "record.put",
                put_p,
                Some(format!("project-coordination:{receipt_key}")),
            )
            .await
        {
            Ok(_) => {
                routes.notify_conv_changed(owner_id, &conv_id, None, true);
                return read_coordination_binding(routes, owner_id, location).await;
            }
            Err(err) if matches!(err.code.as_str(), "database_conflict" | "version_conflict") => {
                continue;
            }
            Err(err) => return Err(BindingError::Storage(err)),
        }
    }
    read_coordination_binding(routes, owner_id, location).await
}

pub(super) async fn ensure_default_watchdog_review_task(
    routes: &NativeRoutes,
    owner_id: i64,
) -> Result<(), RouteStorageError> {
    let task_id = format!("system-{owner_id}-{WATCHDOG_SYSTEM_KEY}");
    let mut get_p = Map::new();
    get_p.insert("task_id".to_owned(), Value::String(task_id.clone()));
    get_p.insert("user_id".to_owned(), Value::from(owner_id));
    let existing = match routes.query("scheduler.task.get", get_p).await {
        Ok(v) => v,
        Err(err) if err.code == "database_not_found" => Value::Null,
        Err(err) => return Err(err),
    };
    if existing.as_object().is_some_and(|obj| {
        obj.get("system_key").and_then(Value::as_str) == Some(WATCHDOG_SYSTEM_KEY)
    }) {
        return Ok(());
    }
    let now_iso = local_iso_now();
    let suffix = random_hex(16).unwrap_or_else(|_| format!("{}", now_millis()));
    let mut ensure_payload = Map::new();
    ensure_payload.insert(
        "system_key".to_owned(),
        Value::String(WATCHDOG_SYSTEM_KEY.to_owned()),
    );
    ensure_payload.insert("task_id".to_owned(), Value::String(task_id));
    ensure_payload.insert("user_id".to_owned(), Value::from(owner_id));
    ensure_payload.insert(
        "name".to_owned(),
        Value::String("Watchdog review".to_owned()),
    );
    ensure_payload.insert(
        "schedule".to_owned(),
        Value::String(WATCHDOG_DEFAULT_SCHEDULE.to_owned()),
    );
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
    ensure_payload.insert("enabled".to_owned(), Value::Bool(true));
    ensure_payload.insert("reconcile_enabled".to_owned(), Value::Bool(false));
    ensure_payload.insert("notify_on_failure".to_owned(), Value::Bool(true));
    ensure_payload.insert("notify_on_success".to_owned(), Value::Bool(false));
    ensure_payload.insert("max_runtime".to_owned(), Value::from(REVIEW_MAX_RUNTIME_S));
    ensure_payload.insert("created_at".to_owned(), Value::String(now_iso.clone()));
    ensure_payload.insert("updated_at".to_owned(), Value::String(now_iso));
    ensure_payload.insert("tools_config".to_owned(), json!({}));
    ensure_payload.insert("condition_kind".to_owned(), Value::String("llm".to_owned()));
    routes
        .command(
            "scheduler.task.ensure",
            ensure_payload,
            Some(format!("scheduler.ensure:{WATCHDOG_SYSTEM_KEY}:{suffix}")),
        )
        .await?;
    write_watchdog_heartbeat_async(routes, owner_id, WATCHDOG_DEFAULT_SCHEDULE, true).await;
    Ok(())
}

pub(super) async fn ensure_default_portfolio_review_task(
    routes: &NativeRoutes,
    owner_id: i64,
) -> Result<(), RouteStorageError> {
    let task_id = format!("system-{owner_id}-{PORTFOLIO_SYSTEM_KEY}");
    let mut get_p = Map::new();
    get_p.insert("task_id".to_owned(), Value::String(task_id.clone()));
    get_p.insert("user_id".to_owned(), Value::from(owner_id));
    let existing = match routes.query("scheduler.task.get", get_p).await {
        Ok(v) => v,
        Err(err) if err.code == "database_not_found" => Value::Null,
        Err(err) => return Err(err),
    };
    if existing.as_object().is_some_and(|obj| {
        obj.get("system_key").and_then(Value::as_str) == Some(PORTFOLIO_SYSTEM_KEY)
    }) {
        return Ok(());
    }
    let now_iso = local_iso_now();
    let suffix = random_hex(16).unwrap_or_else(|_| format!("{}", now_millis()));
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
    ensure_payload.insert("enabled".to_owned(), Value::Bool(true));
    ensure_payload.insert("reconcile_enabled".to_owned(), Value::Bool(false));
    ensure_payload.insert("notify_on_failure".to_owned(), Value::Bool(true));
    ensure_payload.insert("notify_on_success".to_owned(), Value::Bool(false));
    ensure_payload.insert("max_runtime".to_owned(), Value::from(REVIEW_MAX_RUNTIME_S));
    ensure_payload.insert("created_at".to_owned(), Value::String(now_iso.clone()));
    ensure_payload.insert("updated_at".to_owned(), Value::String(now_iso));
    ensure_payload.insert("tools_config".to_owned(), json!({}));
    ensure_payload.insert("condition_kind".to_owned(), Value::String("llm".to_owned()));
    routes
        .command(
            "scheduler.task.ensure",
            ensure_payload,
            Some(format!("scheduler.ensure:{PORTFOLIO_SYSTEM_KEY}:{suffix}")),
        )
        .await?;
    Ok(())
}
pub(super) async fn handle_router_ensure(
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
    let (home_location, wd_location) = match provision_router_home_fs(routes, owner_id).await {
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
    let router_binding = match ensure_coordinator_binding(
        routes,
        owner_id,
        &home_location,
        CoordinatorRoleKind::GlobalRouter,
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
    if let Err(err) = ensure_coordinator_binding(
        routes,
        owner_id,
        &wd_location,
        CoordinatorRoleKind::Watchdog,
    )
    .await
    {
        return Some(match err {
            BindingError::BadRequest(msg) => v4_bad_request(method, &msg, path, request_id),
            BindingError::Storage(err) => v4_storage_problem(method, &err, path, request_id, false),
        });
    }
    if let Err(err) = ensure_default_watchdog_review_task(routes, owner_id).await {
        return Some(v4_storage_problem(method, &err, path, request_id, false));
    }
    if let Err(err) = ensure_default_portfolio_review_task(routes, owner_id).await {
        return Some(v4_storage_problem(method, &err, path, request_id, false));
    }
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &router_binding.to_router_state(),
        request_id,
    ))
}
