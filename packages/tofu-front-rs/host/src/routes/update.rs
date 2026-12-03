//! Native Rust handlers for self-update check and apply
//! (`GET /api/v4/update/check`, `POST /api/v4/update/apply`,
//! mirroring `routes/api_v1/update.py` + `lib/self_update/_status.py`).

use crate::auth::AuthContext;
use crate::routes::{
    now_millis, now_seconds, parse_json_body, random_hex, require_owner_id,
    update_json_file_atomic, v4_bad_request, v4_conditional_read_response, v4_conflict,
    v4_forbidden, v4_json_response, v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};

const UPDATE_CACHE_TTL_SECS: f64 = 300.0;

struct CachedUpdateCheck {
    checked_at: f64,
    payload: Value,
}

fn update_check_cache() -> &'static Mutex<Option<CachedUpdateCheck>> {
    static CACHE: OnceLock<Mutex<Option<CachedUpdateCheck>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

fn update_running_lock() -> &'static Mutex<Option<String>> {
    static RUNNING: OnceLock<Mutex<Option<String>>> = OnceLock::new();
    RUNNING.get_or_init(|| Mutex::new(None))
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    *method == Method::POST && path == "/api/v4/update/apply"
}

fn run_git(repo: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn inspect_git_status(repo: &Path, current_version: &str) -> Value {
    let head = run_git(repo, &["rev-parse", "--short=12", "HEAD"]).unwrap_or_default();
    let branch = run_git(repo, &["rev-parse", "--abbrev-ref", "HEAD"]).unwrap_or_default();
    let is_git = !head.is_empty();
    let dirty_out =
        run_git(repo, &["status", "--porcelain", "--untracked-files=no"]).unwrap_or_default();
    let dirty = !dirty_out.trim().is_empty();
    let upstream = run_git(
        repo,
        &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"],
    )
    .unwrap_or_default();
    let behind_count: i64 = if !upstream.is_empty() {
        run_git(repo, &["rev-list", "--count", &format!("HEAD..{upstream}")])
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0)
    } else {
        0
    };
    let latest_commit = if !upstream.is_empty() {
        run_git(repo, &["rev-parse", "--short=12", &upstream]).unwrap_or_else(|| head.clone())
    } else {
        head.clone()
    };
    let available = behind_count > 0;
    let can_apply = is_git && !dirty && !upstream.is_empty();
    json!({
        "currentVersion": current_version,
        "latestVersion": current_version,
        "currentCommit": head,
        "latestCommit": latest_commit,
        "branch": branch,
        "upstream": upstream,
        "behindCount": behind_count,
        "available": available,
        "updateAvailable": available,
        "isGitCheckout": is_git,
        "dirty": dirty,
        "canApply": can_apply,
        "checkedAt": now_seconds(),
    })
}

fn update_state_path(routes: &NativeRoutes) -> PathBuf {
    routes.data_dir().join("update_apply_state.json")
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    match (method, path) {
        (&Method::GET | &Method::HEAD, "/api/v4/update/check") => {
            if require_owner_id(principal).is_none() {
                return Some(v4_unauthorized(method, path, request_id));
            }
            let force = crate::routes::query_param(query, "force")
                .is_some_and(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes"));
            let now = now_seconds();
            if !force {
                if let Ok(guard) = update_check_cache().lock() {
                    if let Some(cached) = guard.as_ref() {
                        if now - cached.checked_at < UPDATE_CACHE_TTL_SECS {
                            return Some(v4_conditional_read_response(
                                method,
                                headers,
                                &cached.payload,
                                request_id,
                            ));
                        }
                    }
                }
            }
            let repo = routes.project_root();
            let version = routes.server_build().to_owned();
            let payload = tokio::task::spawn_blocking(move || inspect_git_status(&repo, &version))
                .await
                .unwrap_or_else(|_| {
                    json!({
                        "currentVersion": routes.server_build(),
                        "latestVersion": routes.server_build(),
                        "available": false,
                        "updateAvailable": false,
                        "isGitCheckout": false,
                        "dirty": false,
                        "canApply": false,
                        "checkedAt": now,
                    })
                });
            if let Ok(mut guard) = update_check_cache().lock() {
                *guard = Some(CachedUpdateCheck {
                    checked_at: now,
                    payload: payload.clone(),
                });
            }
            Some(v4_conditional_read_response(
                method, headers, &payload, request_id,
            ))
        }
        (&Method::POST, "/api/v4/update/apply") => {
            let Some(ctx) = principal else {
                return Some(v4_unauthorized(method, path, request_id));
            };
            let Some(owner_id) = require_owner_id(Some(ctx)) else {
                return Some(v4_unauthorized(method, path, request_id));
            };
            if !ctx.has_scope("admin") {
                return Some(v4_forbidden(
                    method,
                    "Insufficient scope: 'admin' required",
                    path,
                    request_id,
                ));
            }
            let obj = if body.is_empty() {
                Map::new()
            } else {
                match parse_json_body(body, headers, true, false, None) {
                    Ok(m) => m,
                    Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
                }
            };
            let dry_run = obj.get("dry_run").and_then(Value::as_bool).unwrap_or(false);

            {
                let guard = update_running_lock()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if let Some(active_id) = guard.as_ref() {
                    return Some(v4_conflict(
                        method,
                        &format!("An update is already running (task {active_id})"),
                        path,
                        request_id,
                    ));
                }
            }

            let repo = routes.project_root();
            let version = routes.server_build().to_owned();
            let check = tokio::task::spawn_blocking(move || inspect_git_status(&repo, &version))
                .await
                .unwrap_or_else(|_| json!({"isGitCheckout": false, "dirty": false}));
            if check.get("isGitCheckout").and_then(Value::as_bool) != Some(true) {
                return Some(v4_bad_request(
                    method,
                    "Self-update requires a git checkout",
                    path,
                    request_id,
                ));
            }
            if check.get("dirty").and_then(Value::as_bool) == Some(true) {
                return Some(v4_conflict(
                    method,
                    "Working tree has uncommitted tracked changes; commit or stash before updating",
                    path,
                    request_id,
                ));
            }

            let task_id = format!(
                "upd_{}",
                random_hex(8).unwrap_or_else(|_| format!("{}", now_millis()))
            );
            {
                let mut guard = update_running_lock()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                *guard = Some(task_id.clone());
            }

            let state_path = update_state_path(routes);
            let task_id_init = task_id.clone();
            let _ = tokio::task::spawn_blocking(move || {
                let _ = update_json_file_atomic::<_, (), String>(
                    &state_path,
                    json!({}),
                    false,
                    move |_| {
                        Ok((
                            Some(json!({
                                "taskId": task_id_init,
                                "status": "running",
                                "startedAt": now_seconds(),
                                "dryRun": dry_run,
                            })),
                            (),
                        ))
                    },
                );
            })
            .await;

            let repo_bg = routes.project_root();
            let state_path_bg = update_state_path(routes);
            let task_id_bg = task_id.clone();
            let push_hub_bg = routes.push_hub().cloned();
            tokio::spawn(async move {
                let result = tokio::task::spawn_blocking(move || {
                    if dry_run {
                        return Ok::<String, String>("Dry-run update check complete".to_owned());
                    }
                    let out = Command::new("git")
                        .arg("-C")
                        .arg(&repo_bg)
                        .args(["pull", "--ff-only"])
                        .output()
                        .map_err(|e| format!("Failed to invoke git: {e}"))?;
                    if out.status.success() {
                        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
                    } else {
                        Err(String::from_utf8_lossy(&out.stderr).trim().to_owned())
                    }
                })
                .await
                .unwrap_or_else(|e| Err(e.to_string()));

                let (status_str, detail) = match result {
                    Ok(msg) => ("done", msg),
                    Err(err) => ("error", err),
                };
                let tid = task_id_bg.clone();
                let det = detail.clone();
                let st = status_str.to_owned();
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = update_json_file_atomic::<_, (), String>(
                        &state_path_bg,
                        json!({}),
                        false,
                        move |_| {
                            Ok((
                                Some(json!({
                                    "taskId": tid,
                                    "status": st,
                                    "detail": det,
                                    "finishedAt": now_seconds(),
                                })),
                                (),
                            ))
                        },
                    );
                })
                .await;

                if let Some(hub) = push_hub_bg {
                    let frame = json!({
                        "channel": "update",
                        "taskId": task_id_bg,
                        "type": if status_str == "done" { "update.done" } else { "update.error" },
                        "status": status_str,
                        "detail": detail,
                    });
                    if let Ok(text) = serde_json::to_string(&frame) {
                        hub.deliver(
                            "update",
                            &task_id_bg,
                            &owner_id.to_string(),
                            None,
                            Arc::from(text),
                        );
                    }
                }

                let mut guard = update_running_lock()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                *guard = None;
                if let Ok(mut c) = update_check_cache().lock() {
                    *c = None;
                }
            });

            Some(v4_json_response(
                method,
                StatusCode::OK,
                &json!({
                    "taskId": task_id,
                    "started": true,
                    "dryRun": dry_run,
                }),
                request_id,
            ))
        }
        _ => None,
    }
}
