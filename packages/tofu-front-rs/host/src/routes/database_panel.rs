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

use crate::auth::{AuthContext, ADMIN_SCOPE};
use crate::routes::{
    is_personal_deployment, local_iso_now, now_seconds, parse_json_body, random_hex,
    require_owner_id, update_json_file_atomic, v4_bad_request, v4_conditional_read_response,
    v4_conflict, v4_forbidden, v4_internal_error, v4_json_response, v4_problem_with_code,
    v4_storage_problem, v4_unauthorized, JsonFileError, NativeRoutes,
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
    let status_res = routes.query("system.status", Map::new()).await;
    let ready = status_res.is_ok();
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
        return None;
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
        return None;
    }
    None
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
    if routes.has_database_migration_mutation() {
        return None;
    }
    // Actual .env backend switch & migration thread fall through to Python.
    None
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
    if require_owner_id(principal).is_none() {
        return Some(v4_unauthorized(method, path, request_id));
    }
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
        let new_id = random_hex(12).unwrap_or_else(|_| "000000000000000000000000".to_owned());
        let now_s = now_seconds();
        let created_iso = local_iso_now();
        let rec = json!({
            "id": new_id,
            "action": action,
            "status": "pending",
            "createdAt": now_s,
            "createdAtIso": created_iso,
            "expiresAt": now_s + APPROVAL_TTL_SEC,
            "origin": origin,
            "decidedAt": null,
            "decidedBy": null,
            "reason": "",
        });
        let rec_clone = rec.clone();
        let res = tokio::task::spawn_blocking(move || {
            update_json_file_atomic(
                &approvals_path,
                json!({ "requests": [], "last_restart_at": 0.0 }),
                false,
                |current| {
                    let mut root = current.as_object().cloned().unwrap_or_default();
                    let mut reqs = root
                        .get("requests")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    reqs.insert(0, rec_clone.clone());
                    if reqs.len() > APPROVAL_HISTORY_CAP {
                        reqs.truncate(APPROVAL_HISTORY_CAP);
                    }
                    root.insert("requests".to_owned(), Value::Array(reqs));
                    Ok::<_, ()>((Some(Value::Object(root)), ()))
                },
            )
        })
        .await;
        if let Err(_)
        | Ok(Err(
            JsonFileError::Io(_) | JsonFileError::Corrupt(_) | JsonFileError::Mutator(()),
        )) = res
        {
            return Some(v4_internal_error(
                method,
                "internal_error",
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

    // Verify existing approvalId before falling through to live restart/shutdown.
    let existing = std::fs::read_to_string(&approvals_path)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.get("requests").and_then(Value::as_array).cloned())
        .unwrap_or_default();
    let Some(found) = existing
        .iter()
        .find(|r| r.get("id").and_then(Value::as_str) == Some(approval_id.as_str()))
    else {
        return Some(v4_forbidden(
            method,
            &format!("Unknown approvalId '{approval_id}'"),
            path,
            request_id,
        ));
    };
    let status = found.get("status").and_then(Value::as_str).unwrap_or("");
    let rec_action = found.get("action").and_then(Value::as_str).unwrap_or("");
    if rec_action != action {
        return Some(v4_forbidden(
            method,
            &format!("Approval '{approval_id}' is for '{rec_action}', not '{action}'"),
            path,
            request_id,
        ));
    }
    if status != "approved" {
        return Some(v4_conflict(
            method,
            &format!("Approval '{approval_id}' is '{status}', not approved"),
            path,
            request_id,
        ));
    }
    // Pre-approved live restart/shutdown falls through to Python's process controller.
    None
}
