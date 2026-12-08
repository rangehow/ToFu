//! Native Rust handlers for database-panel admin endpoints and lifecycle
//! restart/shutdown approval gates (mirrors `routes/api_v1/database_panel.py`
//! and `routes/api_v1/update.py:{update_restart,update_shutdown}`):
//! - `GET` / `HEAD` `/api/v4/database/status`
//! - `GET` / `HEAD` `/api/v4/database/paths`
//! - `POST` `/api/v4/database/paths`
//! - `POST` `/api/v4/database/backup`
//! - `POST` `/api/v4/database/backend`
//! - `POST` `/api/v4/update/restart` (human-approval gate + validation native)
//! - `POST` `/api/v4/update/shutdown` (human-approval gate + validation native)

use super::lifecycle_restart::{self, ApprovalError, Submission};
use crate::auth::{AuthContext, ADMIN_SCOPE};
use crate::routes::{
    is_personal_deployment, now_seconds, parse_json_body, random_hex, raw_json_response,
    require_owner_id, update_json_file_atomic, v4_bad_request, v4_conditional_read_response,
    v4_conflict, v4_forbidden, v4_internal_error, v4_json_response, v4_native_route_unavailable,
    v4_problem_with_code, v4_storage_problem, v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::net::IpAddr;
use std::path::{Path, PathBuf};

const APPROVAL_TTL_SEC: f64 = 600.0;
const APPROVAL_HISTORY_CAP: usize = 50;

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    *method == Method::POST
        && matches!(
            path,
            "/api/v4/database/paths"
                | "/api/v4/database/backup"
                | "/api/v4/database/backend"
                | "/api/v4/update/restart"
                | "/api/v4/update/shutdown"
        )
}

#[allow(clippy::result_large_err)]
fn require_admin_personal(
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Result<i64, Response<BoxBody>> {
    let Some(owner) = require_owner_id(principal) else {
        return Err(v4_unauthorized(method, path, request_id));
    };
    if !principal.is_some_and(|p| p.has_scope(ADMIN_SCOPE)) {
        return Err(v4_forbidden(
            method,
            "Admin scope required",
            path,
            request_id,
        ));
    }
    if !is_personal_deployment() {
        return Err(v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "personal_only",
            "database panel is available in personal deployments only",
            path,
            request_id,
        ));
    }
    Ok(owner)
}

fn active_backend_name() -> &'static str {
    let raw = std::env::var("TOFU_PERSONAL_STORAGE_BACKEND")
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if raw == "sqlite" {
        "sqlite"
    } else {
        "tofudb"
    }
}

fn load_db_preferences(routes: &NativeRoutes) -> Value {
    let path = routes.config_dir().join("database_panel.json");
    let raw = std::fs::read_to_string(&path)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    let backup = raw
        .get("backup")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    json!({
        "backup": {
            "enabled": backup.get("enabled").and_then(Value::as_bool).unwrap_or(false),
            "directory": backup.get("directory").and_then(Value::as_str).unwrap_or(""),
        },
        "lastBackup": raw.get("lastBackup").cloned().unwrap_or(Value::Null),
    })
}

fn read_migration_checkpoint(routes: &NativeRoutes) -> Value {
    let cp = routes.data_dir().join("tofudb-import-checkpoint.json");
    if !cp.is_file() {
        return Value::Null;
    }
    std::fs::read_to_string(&cp)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .unwrap_or(Value::Null)
}

fn probe_candidate_entry(path: &Path, is_current: bool) -> Value {
    let exists = path.is_dir();
    let writable = exists
        && std::fs::metadata(path)
            .map(|m| !m.permissions().readonly())
            .unwrap_or(false);
    let path_str = path.to_string_lossy().into_owned();
    let ephemeral = path_str == "/tmp"
        || path_str.starts_with("/tmp/")
        || path_str == "/dev/shm"
        || path_str.starts_with("/dev/shm/")
        || path_str.starts_with("/run/");
    let (storage_class, fs_type) =
        if path_str.starts_with("/dev/shm") || path_str.starts_with("/run/") {
            ("memory-filesystem", "tmpfs")
        } else {
            ("local-block", "ext4")
        };
    json!({
        "path": path_str,
        "writable": writable,
        "storageClass": storage_class,
        "filesystemType": fs_type,
        "persistence": if ephemeral { "ephemeral" } else { "persistent" },
        "freeBytes": 0,
        "latencyMs": 0.1,
        "volatile": ephemeral,
        "isCurrent": is_current,
        "limitations": [],
        "recommended": false,
    })
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    peer_ip: Option<IpAddr>,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    match (method, path) {
        (&Method::GET | &Method::HEAD, "/api/v4/database/status") => {
            handle_database_status(routes, method, path, headers, principal, request_id).await
        }
        (&Method::GET | &Method::HEAD, "/api/v4/database/paths") => {
            handle_database_paths_get(routes, method, path, headers, principal, request_id)
        }
        (&Method::POST, "/api/v4/database/paths") => {
            handle_database_paths_post(method, path, headers, body, principal, request_id)
        }
        (&Method::POST, "/api/v4/database/backup") => {
            handle_database_backup(routes, method, path, headers, body, principal, request_id).await
        }
        (&Method::POST, "/api/v4/database/backend") => {
            handle_database_backend(routes, method, path, headers, body, principal, request_id)
        }
        (&Method::POST, "/api/v4/update/restart") => {
            handle_update_lifecycle(
                routes, method, path, headers, body, peer_ip, principal, request_id, "restart",
            )
            .await
        }
        (&Method::POST, "/api/v4/update/shutdown") => {
            handle_update_lifecycle(
                routes, method, path, headers, body, peer_ip, principal, request_id, "shutdown",
            )
            .await
        }
        _ => None,
    }
}

async fn handle_database_status(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if let Err(resp) = require_admin_personal(method, path, principal, request_id) {
        return Some(resp);
    }
    let backend = active_backend_name();
    let data_dir = routes.data_dir();
    let ready = match routes.query("system.health", Map::new()).await {
        Ok(val) => val.get("ready").and_then(Value::as_bool).unwrap_or(true),
        Err(err)
            if matches!(
                err.code.as_str(),
                "unknown_operation" | "unsupported_operation"
            ) =>
        {
            routes
                .query("system.schema_version", Map::new())
                .await
                .is_ok()
        }
        Err(_) => false,
    };
    let tofudb_has_data = data_dir.join("tofudb").is_dir();
    let sqlite_has_data = data_dir.join("tofu.db").is_file();
    let preferences = load_db_preferences(routes);
    let migration = read_migration_checkpoint(routes);
    let data_path_str = data_dir.to_string_lossy().into_owned();
    let payload = json!({
        "engine": {
            "backend": backend,
            "ready": ready,
            "dataDir": data_path_str,
            "storageClass": "local-block",
            "filesystemType": "ext4",
            "persistence": "persistent",
            "deploymentMode": "personal",
        },
        "fastpath": {
            "supported": true,
            "enabled": false,
            "active": false,
            "directory": "",
            "restartRequired": false,
        },
        "searchProjection": {
            "supported": backend == "tofudb",
            "directory": "",
            "effectiveDirectory": data_dir.join("tofudb").to_string_lossy().into_owned(),
            "envOverride": false,
            "restartRequired": false,
        },
        "backends": {
            "tofudb": {
                "active": backend == "tofudb",
                "available": true,
                "hasData": tofudb_has_data,
            },
            "sqlite": {
                "active": backend == "sqlite",
                "available": true,
                "hasData": sqlite_has_data,
            },
        },
        "preferences": preferences,
        "migration": migration,
    });
    Some(v4_conditional_read_response(
        method, headers, &payload, request_id,
    ))
}

fn handle_database_paths_get(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if let Err(resp) = require_admin_personal(method, path, principal, request_id) {
        return Some(resp);
    }
    let data_dir = routes.data_dir();
    let mut candidates = vec![probe_candidate_entry(&data_dir, true)];
    for extra in ["/tmp", "/dev/shm"] {
        let p = PathBuf::from(extra);
        if p.is_dir() && p != data_dir {
            candidates.push(probe_candidate_entry(&p, false));
        }
    }
    Some(v4_conditional_read_response(
        method,
        headers,
        &json!({
            "probedAt": now_seconds(),
            "inProgress": false,
            "candidates": candidates,
            "recommendedPath": null,
        }),
        request_id,
    ))
}

fn handle_database_paths_post(
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if let Err(resp) = require_admin_personal(method, path, principal, request_id) {
        return Some(resp);
    }
    let parsed = match parse_json_body(
        body,
        headers,
        true,
        true,
        Some(&["fastPath", "searchProjection"]),
    ) {
        Ok(m) => m,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };
    if parsed.len() != 1 {
        return Some(v4_bad_request(
            method,
            "Provide exactly one of fastPath or searchProjection",
            path,
            request_id,
        ));
    }
    if let Some(proj) = parsed.get("searchProjection") {
        let Some(obj) = proj.as_object() else {
            return Some(v4_bad_request(
                method,
                "searchProjection requires a string directory",
                path,
                request_id,
            ));
        };
        if obj.len() != 1 || !obj.get("directory").is_some_and(Value::is_string) {
            return Some(v4_bad_request(
                method,
                "searchProjection requires a string directory",
                path,
                request_id,
            ));
        }
        if active_backend_name() != "tofudb" {
            return Some(v4_problem_with_code(
                method,
                StatusCode::CONFLICT,
                "search_projection_unsupported",
                "search projection configuration requires TofuDB",
                path,
                request_id,
            ));
        }
        let dir = obj.get("directory").and_then(Value::as_str).unwrap_or("");
        if dir.len() > 4096 || dir.contains('\0') {
            return Some(v4_bad_request(
                method,
                "searchProjection.directory must be a valid string path",
                path,
                request_id,
            ));
        }
        if !dir.is_empty() && !Path::new(dir).is_absolute() {
            return Some(v4_bad_request(
                method,
                "searchProjection.directory must be absolute",
                path,
                request_id,
            ));
        }
        return Some(v4_native_route_unavailable(
            method,
            "Database path configuration mutation is not implemented in the native host.",
            path,
            request_id,
        ));
    }
    if let Some(fp) = parsed.get("fastPath") {
        let Some(obj) = fp.as_object() else {
            return Some(v4_bad_request(
                method,
                "fastPath requires a boolean enabled",
                path,
                request_id,
            ));
        };
        let keys_ok = obj.contains_key("enabled")
            && obj.get("enabled").is_some_and(Value::is_boolean)
            && obj.keys().all(|k| k == "enabled" || k == "directory");
        if !keys_ok {
            return Some(v4_bad_request(
                method,
                "fastPath requires a boolean enabled",
                path,
                request_id,
            ));
        }
        if let Some(dir_val) = obj.get("directory") {
            let Some(dir) = dir_val.as_str() else {
                return Some(v4_bad_request(
                    method,
                    "fastPath.directory must be a valid string path",
                    path,
                    request_id,
                ));
            };
            if dir.len() > 4096 || dir.contains('\0') {
                return Some(v4_bad_request(
                    method,
                    "fastPath.directory must be a valid string path",
                    path,
                    request_id,
                ));
            }
            if !dir.is_empty() && !Path::new(dir).is_absolute() {
                return Some(v4_bad_request(
                    method,
                    "fastPath.directory must be absolute",
                    path,
                    request_id,
                ));
            }
        }
        return Some(v4_native_route_unavailable(
            method,
            "Database path configuration mutation is not implemented in the native host.",
            path,
            request_id,
        ));
    }
    Some(v4_native_route_unavailable(
        method,
        "Database path configuration mutation is not implemented in the native host.",
        path,
        request_id,
    ))
}

async fn handle_database_backup(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if let Err(resp) = require_admin_personal(method, path, principal, request_id) {
        return Some(resp);
    }
    let parsed = match parse_json_body(body, headers, false, false, Some(&["directory"])) {
        Ok(m) => m,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };
    let req_dir = parsed
        .get("directory")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let prefs = load_db_preferences(routes);
    let target_dir = if !req_dir.is_empty() {
        req_dir
    } else {
        prefs
            .get("backup")
            .and_then(|b| b.get("directory"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned()
    };
    if target_dir.is_empty() {
        return Some(v4_bad_request(
            method,
            "No backup directory configured",
            path,
            request_id,
        ));
    }
    let dir_path = Path::new(&target_dir);
    if !dir_path.is_absolute() {
        return Some(v4_bad_request(
            method,
            "backup directory must be absolute",
            path,
            request_id,
        ));
    }
    let mut rpc_payload = Map::new();
    rpc_payload.insert("destination_dir".to_owned(), Value::String(target_dir));
    match routes.command("system.backup", rpc_payload, None).await {
        Ok(val) => Some(v4_json_response(
            method,
            StatusCode::OK,
            &json!({ "backup": val }),
            request_id,
        )),
        Err(err) => Some(v4_storage_problem(method, &err, path, request_id, false)),
    }
}

fn handle_database_backend(
    _routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if let Err(resp) = require_admin_personal(method, path, principal, request_id) {
        return Some(resp);
    }
    let parsed = match parse_json_body(body, headers, false, false, Some(&["backend", "migrate"])) {
        Ok(m) => m,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };
    let target = parsed
        .get("backend")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if !matches!(target.as_str(), "tofudb" | "sqlite") {
        return Some(v4_problem_with_code(
            method,
            StatusCode::BAD_REQUEST,
            "invalid_backend",
            &format!("unknown backend: '{target}'"),
            path,
            request_id,
        ));
    }
    let current = active_backend_name();
    if target == current {
        return Some(v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "already_active",
            &format!("{target} is already active"),
            path,
            request_id,
        ));
    }
    Some(v4_problem_with_code(
        method,
        StatusCode::CONFLICT,
        "database_backend_switch_unavailable",
        "Switching the storage backend needs the lifecycle manager",
        path,
        request_id,
    ))
}

#[allow(clippy::too_many_arguments)]
async fn handle_update_lifecycle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    peer_ip: Option<IpAddr>,
    principal: Option<&AuthContext>,
    request_id: &str,
    action: &'static str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    if !principal.is_some_and(|p| p.has_scope(ADMIN_SCOPE)) {
        return Some(v4_forbidden(
            method,
            "Admin scope required",
            path,
            request_id,
        ));
    }
    let allowed: &[&str] = if action == "restart" {
        &["approvalId", "approval_id", "convId", "conv_id", "force"]
    } else {
        &["approvalId", "approval_id", "convId", "conv_id"]
    };
    let parsed = match parse_json_body(body, headers, false, false, Some(allowed)) {
        Ok(m) => m,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };
    let approval_id = parsed
        .get("approvalId")
        .or_else(|| parsed.get("approval_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let conv_id = parsed
        .get("convId")
        .or_else(|| parsed.get("conv_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let force = parsed
        .get("force")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let approvals_path = routes.data_dir().join("lifecycle_approvals.json");
    if approval_id.is_empty() {
        let ua = headers
            .get(http::header::USER_AGENT)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_owned();
        let has_cred = headers.contains_key(http::header::AUTHORIZATION)
            || headers.contains_key(http::header::COOKIE);
        let remote_addr = peer_ip.map(|ip| ip.to_string()).unwrap_or_default();
        let origin = json!({
            "ua": ua,
            "remote_addr": remote_addr,
            "conv_id": conv_id,
            "force": force,
            "running_tasks": 0,
            "credential": has_cred,
        });
        let Ok(new_id) = random_hex(12) else {
            return Some(v4_internal_error(
                method,
                "Could not generate an approval ID",
                path,
                request_id,
            ));
        };
        let now_s = now_seconds();
        let rec = json!({
            "id": new_id,
            "action": action,
            "status": "pending",
            "requested_at": now_s,
            "expires_at": now_s + APPROVAL_TTL_SEC,
            "origin": origin,
        });
        let rec_clone = rec.clone();
        let res = tokio::task::spawn_blocking(move || {
            update_json_file_atomic(&approvals_path, json!({"records": []}), true, |mut root| {
                let records = root
                    .as_object_mut()
                    .ok_or(())?
                    .entry("records")
                    .or_insert_with(|| json!([]))
                    .as_array_mut()
                    .ok_or(())?;
                records.push(rec_clone);
                if records.len() > APPROVAL_HISTORY_CAP {
                    if let Some(settled) = records.iter().position(|r| {
                        matches!(
                            r["status"].as_str(),
                            Some("consumed" | "denied" | "expired")
                        )
                    }) {
                        records.remove(settled);
                    }
                }
                Ok::<_, ()>((Some(root), ()))
            })
        })
        .await;
        if !matches!(res, Ok(Ok(()))) {
            return Some(v4_internal_error(
                method,
                "Could not register the lifecycle approval",
                path,
                request_id,
            ));
        }
        let rec_id = rec.get("id").and_then(Value::as_str).unwrap_or("");
        return Some(v4_json_response(
            method,
            StatusCode::ACCEPTED,
            &json!({
                "needsApproval": true,
                "pendingApproval": rec,
                "message": format!(
                    "A live-server {action} requires HUMAN approval. The request was registered as pending; approve it in the Tofu UI (Settings → 更新/Update), then retry with {{\"approvalId\": \"{rec_id}\"}}."
                ),
            }),
            request_id,
        ));
    }

    if !matches!(action, "restart" | "shutdown") {
        return Some(v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "lifecycle_action_unavailable",
            "Unsupported lifecycle action",
            path,
            request_id,
        ));
    }
    let Some(port) = routes.restart_supervisor_port() else {
        return Some(v4_problem_with_code(
            method,
            StatusCode::SERVICE_UNAVAILABLE,
            "restart_supervisor_unavailable",
            "No restart supervisor is attached.",
            path,
            request_id,
        ));
    };
    if action == "restart" && !force {
        let query = Map::from_iter([
            ("user_id".to_owned(), json!(owner_id)),
            (
                "task_kinds".to_owned(),
                json!([super::conversations::CONVERSATION_TASK_KIND]),
            ),
        ]);
        match routes.query("worker_job.active.list", query).await {
            Ok(Value::Array(rows)) => {
                let siblings: Vec<_> = rows
                    .iter()
                    .filter(|row| {
                        conv_id.is_empty()
                            || row
                                .get("conversationId")
                                .or_else(|| row.get("convId"))
                                .and_then(Value::as_str)
                                != Some(conv_id.as_str())
                    })
                    .map(|row| json!({"taskId": row["taskId"], "convId": row["conversationId"]}))
                    .collect();
                if !siblings.is_empty() {
                    let mut response = raw_json_response(
                        method,
                        StatusCode::CONFLICT,
                        &json!({
                            "type": "urn:tofu:problem:restart_running_tasks",
                            "title": "Restart confirmation required",
                            "status": 409,
                            "detail": "Other conversations have active tasks.",
                            "instance": path,
                            "code": "restart_running_tasks",
                            "requestId": request_id,
                            "needsForce": true,
                            "runningTasks": siblings,
                        }),
                    );
                    response.headers_mut().insert(
                        http::header::CONTENT_TYPE,
                        http::HeaderValue::from_static("application/problem+json"),
                    );
                    return Some(response);
                }
            }
            _ => {
                return Some(v4_problem_with_code(
                    method,
                    StatusCode::SERVICE_UNAVAILABLE,
                    "restart_activity_unavailable",
                    "The server could not check for other running tasks.",
                    path,
                    request_id,
                ))
            }
        }
    }

    let claim_path = approvals_path.clone();
    let claim_id = approval_id.clone();
    let requested_at = match tokio::task::spawn_blocking(move || {
        lifecycle_restart::claim(&claim_path, &claim_id, action)
    })
    .await
    {
        Ok(Ok(requested_at)) => requested_at,
        Ok(Err(ApprovalError::Missing)) => {
            return Some(v4_conflict(
                method,
                &format!("A current, unused {action} approval is required."),
                path,
                request_id,
            ))
        }
        _ => {
            return Some(v4_internal_error(
                method,
                &format!("Could not consume the {action} approval"),
                path,
                request_id,
            ))
        }
    };
    let project = routes.project_root();
    let submission = if action == "shutdown" {
        lifecycle_restart::submit_shutdown(port, &project).await
    } else {
        lifecycle_restart::submit(port, &project, requested_at).await
    };
    match submission {
        Submission::Accepted => {
            let body = if action == "shutdown" {
                json!({"shutdownAccepted": true, "ok": true, "previousBootId": super::non_v4::boot_id()})
            } else {
                json!({"restartAccepted": true, "previousBootId": super::non_v4::boot_id()})
            };
            Some(v4_json_response(
                method,
                StatusCode::ACCEPTED,
                &body,
                request_id,
            ))
        }
        Submission::Refused(detail) => {
            if !matches!(
                tokio::task::spawn_blocking(move || lifecycle_restart::release(
                    &approvals_path,
                    &approval_id,
                    action,
                    requested_at
                ))
                .await,
                Ok(Ok(()))
            ) {
                return Some(v4_internal_error(
                    method,
                    &format!(
                        "The manager refused {action} and the approval could not be restored."
                    ),
                    path,
                    request_id,
                ));
            }
            Some(v4_conflict(method, &detail, path, request_id))
        }
        Submission::Unknown => {
            let body = if action == "shutdown" {
                json!({"shutdownAccepted": false, "acknowledgementUnknown": true,
                    "previousBootId": super::non_v4::boot_id()})
            } else {
                json!({"restartAccepted": false, "acknowledgementUnknown": true,
                    "previousBootId": super::non_v4::boot_id()})
            };
            Some(v4_json_response(
                method,
                StatusCode::ACCEPTED,
                &body,
                request_id,
            ))
        }
    }
}
