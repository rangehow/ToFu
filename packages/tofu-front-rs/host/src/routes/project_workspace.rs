//! Native Rust handlers for project workspace lifecycle, file writing/uploading/
//! archive extraction, undo/redo/rescan, gitignore suggestions, git integration
//! control plane, and project coordination dispatch/batch/checker mutations
//! (mirrors `routes/api_v1/project.py`, `routes/api_v1/integration.py`,
//! `routes/api_v1/project_brain.py`, and `routes/api_v1/project_dispatch_batches.py`):
//! - `GET` / `HEAD` `/api/v4/project/status`
//! - `POST` `/api/v4/project/set`
//! - `PUT` `/api/v4/project/paths`
//! - `DELETE` `/api/v4/project`
//! - `POST` `/api/v4/project/rescan`
//! - `POST` `/api/v4/project/rmdir`
//! - `POST` `/api/v4/project/write`
//! - `POST` `/api/v4/project/write-approval`
//! - `POST` `/api/v4/project/undo`
//! - `POST` `/api/v4/project/undo-all`
//! - `POST` `/api/v4/project/redo`
//! - `GET` / `HEAD` `/api/v4/project/gitignore/suggestions`
//! - `POST` `/api/v4/project/gitignore/accept`
//! - `POST` `/api/v4/project/gitignore/dismiss`
//! - `POST` `/api/v4/project/upload`
//! - `POST` `/api/v4/project/upload-archive`
//! - `GET` / `HEAD` `/api/v4/project/integration/status`
//! - `POST` `/api/v4/project/integration/{create,register,checkpoint,submit,retry,discard,promote,reconcile-head,prune}`
//! - `POST` `/api/v4/project/brain/checkers/run`
//! - `POST` `/api/v4/project/coordination/assignments`
//! - `POST` `/api/v4/project/coordination/assignments/{dispatch,revoke,review,publish}`
//! - `POST` `/api/v4/project/coordination/responsibilities`
//! - `POST` `/api/v4/project/coordination/scope-changes`
//! - `POST` `/api/v4/project/coordination/scope-changes/retry`
//! - `POST` `/api/v4/project/coordination/batches`
//! - `POST` `/api/v4/project/coordination/batches/dispatch`

mod consultation;
mod integration;
pub(super) use consultation::{read_assignment_history, read_batch_receipt};

pub(super) async fn resume_responsibility_publication(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    auth: &AuthContext,
    row: &Value,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(command) = row["commandId"].as_str().and_then(|id| id.parse().ok()) else {
        return v4_bad_request(method, "Invalid responsibility publication identity", path, request_id);
    };
    let Some(request) = row["view"]["request"].as_object() else {
        return v4_bad_request(method, "Invalid responsibility publication request", path, request_id);
    };
    let mut headers = HeaderMap::new();
    headers.insert("idempotency-key", command);
    consultation::responsibility::create(routes, method, path, &headers, auth, request.clone(), request_id).await
}

use crate::auth::AuthContext;
use crate::routes::multipart::{
    extract_zip_entry, multipart_boundary, parse_multipart, parse_zip_directory,
};
use crate::routes::{
    now_seconds, parse_json_body, query_param, random_hex, require_owner_id,
    resolve_realpath_lexical, v4_bad_request, v4_conditional_read_response, v4_forbidden,
    v4_internal_error, v4_json_response, v4_not_found, v4_problem_with_code, v4_storage_problem,
    v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, OnceLock};

const MAX_ARCHIVE_FILES: usize = 2000;
const MAX_ARCHIVE_BYTES: usize = 64 * 1024 * 1024;
const MAX_RECENT_PATHS_BATCH: usize = 20;
const MAX_RECENT_PATH_CHARS: usize = 4096;
const MAX_HUMAN_GATE_REQUEST_ID_LENGTH: usize = 128;

const FORBIDDEN_RMDIR_ROOTS: [&str; 14] = [
    "/", "/etc", "/usr", "/bin", "/sbin", "/boot", "/sys", "/proc", "/dev", "/var", "/lib",
    "/lib32", "/lib64", "/root",
];

#[derive(Default, Clone)]
struct WorkspaceSnapshot {
    primary: Option<PathBuf>,
    extra_roots: Vec<PathBuf>,
    readonly_roots: HashSet<PathBuf>,
    file_count: usize,
    dir_count: usize,
    total_size: u64,
    languages: BTreeMap<String, usize>,
    scanned_at: f64,
    session_id: Option<String>,
    gitignore_suggestions: HashMap<PathBuf, Vec<String>>,
}

fn workspace_state() -> &'static Mutex<WorkspaceSnapshot> {
    static STATE: OnceLock<Mutex<WorkspaceSnapshot>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(WorkspaceSnapshot::default()))
}

fn expand_user_abs(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    let expanded = if let Some(rest) = trimmed.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            PathBuf::from(home).join(rest)
        } else {
            PathBuf::from(trimmed)
        }
    } else if trimmed == "~" {
        std::env::var("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from(trimmed))
    } else {
        PathBuf::from(trimmed)
    };
    let abs = if expanded.is_absolute() {
        expanded
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(expanded)
    };
    resolve_realpath_lexical(&abs)
}

fn lang_for_ext(ext: &str) -> Option<&'static str> {
    match ext {
        "py" => Some("Python"),
        "rs" => Some("Rust"),
        "js" | "mjs" | "cjs" => Some("JavaScript"),
        "ts" | "tsx" => Some("TypeScript"),
        "go" => Some("Go"),
        "java" => Some("Java"),
        "c" | "h" => Some("C"),
        "cc" | "cpp" | "hpp" => Some("C++"),
        "md" => Some("Markdown"),
        "json" => Some("JSON"),
        "yaml" | "yml" => Some("YAML"),
        "toml" => Some("TOML"),
        "html" | "htm" => Some("HTML"),
        "css" => Some("CSS"),
        "sh" | "bash" => Some("Shell"),
        "tex" => Some("LaTeX"),
        _ => None,
    }
}

fn scan_project_bounded(root: &Path) -> (usize, usize, u64, BTreeMap<String, usize>) {
    let mut file_count = 0usize;
    let mut dir_count = 0usize;
    let mut total_size = 0u64;
    let mut langs: BTreeMap<String, usize> = BTreeMap::new();
    let mut stack: Vec<(PathBuf, usize)> = vec![(root.to_path_buf(), 0)];
    let mut visited = 0usize;
    while let Some((dir, depth)) = stack.pop() {
        if depth > 6 || visited > 4000 {
            continue;
        }
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            visited += 1;
            if visited > 4000 {
                break;
            }
            let name = entry.file_name();
            let name_s = name.to_string_lossy();
            if name_s.starts_with('.')
                || matches!(
                    name_s.as_ref(),
                    "node_modules" | "target" | "__pycache__" | ".venv" | "venv" | "dist"
                )
            {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_dir() {
                dir_count += 1;
                stack.push((entry.path(), depth + 1));
            } else if meta.is_file() {
                file_count += 1;
                total_size = total_size.saturating_add(meta.len());
                if let Some(ext) = entry
                    .path()
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(str::to_ascii_lowercase)
                {
                    if let Some(lang) = lang_for_ext(&ext) {
                        *langs.entry(lang.to_owned()).or_insert(0) += 1;
                    }
                }
            }
        }
    }
    (file_count, dir_count, total_size, langs)
}

fn snapshot_to_json(snap: &WorkspaceSnapshot) -> Value {
    let extra: Vec<Value> = snap
        .extra_roots
        .iter()
        .map(|p| {
            json!({
                "path": p.to_string_lossy(),
                "readOnly": snap.readonly_roots.contains(p),
            })
        })
        .collect();
    json!({
        "path": snap.primary.as_ref().map(|p| p.to_string_lossy().into_owned()),
        "tree": Value::Null,
        "fileCount": snap.file_count,
        "dirCount": snap.dir_count,
        "totalSize": snap.total_size,
        "languages": snap.languages,
        "scannedAt": snap.scanned_at,
        "scanning": false,
        "scanProgress": "",
        "scanDetail": "",
        "sessionId": snap.session_id,
        "modificationsCount": 0,
        "extraRoots": extra,
    })
}

fn active_project_path_opt(explicit: &str) -> Option<PathBuf> {
    let t = explicit.trim();
    if !t.is_empty() {
        return Some(expand_user_abs(t));
    }
    workspace_state().lock().ok()?.primary.clone()
}

fn attached_root_for(snap: &WorkspaceSnapshot, candidate: &Path) -> Option<PathBuf> {
    let norm = resolve_realpath_lexical(candidate);
    let mut roots: Vec<&PathBuf> = Vec::new();
    if let Some(ref p) = snap.primary {
        roots.push(p);
    }
    for r in &snap.extra_roots {
        roots.push(r);
    }
    for r in roots {
        let base = resolve_realpath_lexical(r);
        if norm == base || norm.starts_with(&base) {
            return Some(base);
        }
    }
    None
}

fn safe_relative_join(root: &Path, rel: &str) -> Option<PathBuf> {
    let cleaned = rel.trim().replace('\\', "/");
    if cleaned.is_empty() || cleaned.contains('\0') {
        return None;
    }
    let p = Path::new(&cleaned);
    if p.is_absolute() {
        let resolved = resolve_realpath_lexical(p);
        let base = resolve_realpath_lexical(root);
        return (resolved == base || resolved.starts_with(&base)).then_some(resolved);
    }
    let mut out = resolve_realpath_lexical(root);
    for comp in p.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(seg) => out.push(seg),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(out)
}

#[allow(clippy::result_large_err)]
fn require_chat_scope(
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Result<i64, Response<BoxBody>> {
    let Some(owner) = require_owner_id(principal) else {
        return Err(v4_unauthorized(method, path, request_id));
    };
    if !principal.is_some_and(|p| p.has_scope("chat")) {
        return Err(v4_forbidden(
            method,
            "Missing required scope: chat",
            path,
            request_id,
        ));
    }
    Ok(owner)
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    matches!(
        (method, path),
        (&Method::DELETE, "/api/v4/project")
            | (&Method::PUT, "/api/v4/project/paths")
            | (
                &Method::POST,
                "/api/v4/project/set"
                    | "/api/v4/project/rescan"
                    | "/api/v4/project/rmdir"
                    | "/api/v4/project/write"
                    | "/api/v4/project/write-approval"
                    | "/api/v4/project/undo"
                    | "/api/v4/project/undo-all"
                    | "/api/v4/project/redo"
                    | "/api/v4/project/gitignore/accept"
                    | "/api/v4/project/gitignore/dismiss"
                    | "/api/v4/project/upload"
                    | "/api/v4/project/upload-archive"
                    | "/api/v4/project/integration/create"
                    | "/api/v4/project/integration/register"
                    | "/api/v4/project/integration/checkpoint"
                    | "/api/v4/project/integration/submit"
                    | "/api/v4/project/integration/retry"
                    | "/api/v4/project/integration/discard"
                    | "/api/v4/project/integration/promote"
                    | "/api/v4/project/integration/reconcile-head"
                    | "/api/v4/project/integration/prune"
                    | "/api/v4/project/brain/checkers/run"
                    | "/api/v4/project/coordination/assignments"
                    | "/api/v4/project/coordination/assignments/dispatch"
                    | "/api/v4/project/coordination/assignments/revoke"
                    | "/api/v4/project/coordination/assignments/review"
                    | "/api/v4/project/coordination/assignments/publish"
                    | "/api/v4/project/coordination/responsibilities"
                    | "/api/v4/project/coordination/scope-changes"
                    | "/api/v4/project/coordination/scope-changes/retry"
                    | "/api/v4/project/coordination/batches"
                    | "/api/v4/project/coordination/batches/dispatch"
            )
    )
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
        (&Method::GET | &Method::HEAD, "/api/v4/project/status") => {
            handle_project_status(routes, method, path, query, headers, principal, request_id).await
        }
        (&Method::POST, "/api/v4/project/set") => {
            handle_project_set(method, path, headers, body, principal, request_id).await
        }
        (&Method::PUT, "/api/v4/project/paths") => {
            handle_project_paths(method, path, headers, body, principal, request_id).await
        }
        (&Method::DELETE, "/api/v4/project") => {
            if require_owner_id(principal).is_none() {
                return Some(v4_unauthorized(method, path, request_id));
            }
            if let Ok(mut guard) = workspace_state().lock() {
                guard.primary = None;
                guard.extra_roots.clear();
                guard.readonly_roots.clear();
                guard.file_count = 0;
                guard.dir_count = 0;
                guard.total_size = 0;
                guard.languages.clear();
                guard.scanned_at = 0.0;
                guard.session_id = None;
            }
            Some(v4_json_response(
                method,
                StatusCode::OK,
                &json!({}),
                request_id,
            ))
        }
        (&Method::POST, "/api/v4/project/rescan") => {
            handle_project_rescan(method, path, principal, request_id).await
        }
        (&Method::POST, "/api/v4/project/rmdir") => {
            handle_project_rmdir(method, path, headers, body, principal, request_id).await
        }
        (&Method::POST, "/api/v4/project/write") => {
            handle_project_write(method, path, headers, body, principal, request_id).await
        }
        (&Method::POST, "/api/v4/project/write-approval") => {
            handle_write_approval(routes, method, path, headers, body, principal, request_id)
        }
        (&Method::POST, "/api/v4/project/undo") => {
            handle_project_undo(routes, method, path, headers, body, principal, request_id)
        }
        (&Method::POST, "/api/v4/project/undo-all") => {
            handle_project_undo_all(routes, method, path, headers, body, principal, request_id)
        }
        (&Method::POST, "/api/v4/project/redo") => {
            handle_project_redo(routes, method, path, headers, body, principal, request_id)
        }
        (&Method::GET | &Method::HEAD, "/api/v4/project/gitignore/suggestions") => {
            handle_gitignore_suggestions(method, path, query, headers, principal, request_id)
        }
        (&Method::POST, "/api/v4/project/gitignore/accept") => {
            handle_gitignore_accept(method, path, headers, body, principal, request_id)
        }
        (&Method::POST, "/api/v4/project/gitignore/dismiss") => {
            handle_gitignore_dismiss(method, path, headers, body, principal, request_id)
        }
        (&Method::POST, "/api/v4/project/upload") => {
            handle_project_upload(method, path, headers, body, principal, request_id).await
        }
        (&Method::POST, "/api/v4/project/upload-archive") => {
            handle_project_upload_archive(method, path, headers, body, principal, request_id).await
        }
        (&Method::GET | &Method::HEAD, "/api/v4/project/integration/status") => {
            Some(integration::status(routes, method, path, query, principal, request_id).await)
        }
        (&Method::POST, "/api/v4/project/integration/create" | "/api/v4/project/integration/register" | "/api/v4/project/integration/discard" | "/api/v4/project/integration/checkpoint") => {
            Some(integration::writer::mutate(routes, method, path, headers, body, principal, request_id).await)
        }
        (&Method::POST, "/api/v4/project/integration/prune") => {
            Some(integration::repository::prune(method, path, headers, body, principal, request_id).await)
        }
        (
            &Method::POST,
            "/api/v4/project/integration/submit"
            | "/api/v4/project/integration/retry"
            | "/api/v4/project/integration/promote"
            | "/api/v4/project/integration/reconcile-head",
        ) => handle_integration_post(method, path, headers, body, principal, request_id),
        (&Method::POST, "/api/v4/project/brain/checkers/run") => {
            handle_checker_run(routes, method, path, headers, body, principal, request_id).await
        }
        (
            &Method::POST,
            "/api/v4/project/coordination/assignments"
            | "/api/v4/project/coordination/assignments/dispatch"
            | "/api/v4/project/coordination/assignments/revoke"
            | "/api/v4/project/coordination/assignments/review"
            | "/api/v4/project/coordination/assignments/publish"
            | "/api/v4/project/coordination/responsibilities"
            | "/api/v4/project/coordination/scope-changes"
            | "/api/v4/project/coordination/scope-changes/retry"
            | "/api/v4/project/coordination/batches"
            | "/api/v4/project/coordination/batches/dispatch",
        ) => {
            handle_coordination_dispatch_post(
                routes, method, path, headers, body, principal, request_id,
            )
            .await
        }
        _ => None,
    }
}

async fn handle_project_status(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let conv_id = query_param(query, "conv_id")
        .map(|s| s.trim().to_owned())
        .unwrap_or_default();
    if !conv_id.is_empty() {
        let mut payload = Map::new();
        payload.insert("conv_id".to_owned(), Value::String(conv_id));
        payload.insert("user_id".to_owned(), Value::from(owner_id));
        payload.insert("include_messages".to_owned(), Value::Bool(false));
        let conv = match routes.query("conversation.get", payload).await {
            Ok(v) => v,
            Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
        };
        let settings = conv
            .as_object()
            .and_then(|o| o.get("metadata"))
            .and_then(Value::as_object)
            .and_then(|m| m.get("settings"))
            .and_then(Value::as_object);
        let mut roots: Vec<String> = Vec::new();
        if let Some(s) = settings {
            if let Some(pp) = s
                .get("projectPath")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|x| !x.is_empty())
            {
                roots.push(pp.to_owned());
            }
            if let Some(arr) = s.get("projectPaths").and_then(Value::as_array) {
                for item in arr {
                    if let Some(p) = item.as_str().map(str::trim).filter(|x| !x.is_empty()) {
                        if !roots.iter().any(|r| r == p) {
                            roots.push(p.to_owned());
                        }
                    }
                }
            }
        }
        let primary = roots.first().cloned();
        let extras: Vec<Value> = roots
            .iter()
            .skip(1)
            .map(|r| json!({"path": r, "readOnly": false}))
            .collect();
        return Some(v4_conditional_read_response(
            method,
            headers,
            &json!({
                "path": primary,
                "tree": null,
                "fileCount": 0,
                "dirCount": 0,
                "totalSize": 0,
                "languages": {},
                "scannedAt": 0,
                "scanning": false,
                "scanProgress": "",
                "scanDetail": "",
                "sessionId": null,
                "modificationsCount": 0,
                "extraRoots": extras,
            }),
            request_id,
        ));
    }
    let snap = workspace_state()
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();
    Some(v4_conditional_read_response(
        method,
        headers,
        &snapshot_to_json(&snap),
        request_id,
    ))
}

async fn handle_project_set(
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if require_owner_id(principal).is_none() {
        return Some(v4_unauthorized(method, path, request_id));
    }
    let parsed = match parse_json_body(body, headers, false, false, Some(&["path"])) {
        Ok(m) => m,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };
    let raw_path = parsed
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if raw_path.is_empty() {
        return Some(v4_bad_request(method, "No path provided", path, request_id));
    }
    let abs = expand_user_abs(raw_path);
    if !abs.is_dir() {
        return Some(v4_bad_request(
            method,
            &format!("Directory not found: {}", abs.display()),
            path,
            request_id,
        ));
    }
    let abs_clone = abs.clone();
    let (file_count, dir_count, total_size, languages) =
        tokio::task::spawn_blocking(move || scan_project_bounded(&abs_clone))
            .await
            .unwrap_or_default();
    let sid = random_hex(8).ok();
    let snap = {
        let Ok(mut guard) = workspace_state().lock() else {
            return Some(v4_internal_error(
                method,
                "workspace lock poisoned",
                path,
                request_id,
            ));
        };
        guard.primary = Some(abs);
        guard.extra_roots.clear();
        guard.readonly_roots.clear();
        guard.file_count = file_count;
        guard.dir_count = dir_count;
        guard.total_size = total_size;
        guard.languages = languages;
        guard.scanned_at = now_seconds();
        guard.session_id = sid;
        guard.clone()
    };
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &snapshot_to_json(&snap),
        request_id,
    ))
}

async fn handle_project_paths(
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if require_owner_id(principal).is_none() {
        return Some(v4_unauthorized(method, path, request_id));
    }
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["paths", "readOnlyPaths", "recentPaths"]),
    ) {
        Ok(m) => m,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };
    let Some(paths_arr) = parsed.get("paths").and_then(Value::as_array) else {
        return Some(v4_bad_request(
            method,
            "Provide a \"paths\" array with at least one directory",
            path,
            request_id,
        ));
    };
    if paths_arr.is_empty() || !paths_arr.iter().all(Value::is_string) {
        return Some(v4_bad_request(
            method,
            "Provide a \"paths\" array with at least one directory",
            path,
            request_id,
        ));
    }
    let raw_paths: Vec<&str> = paths_arr.iter().filter_map(Value::as_str).collect();
    if let Some(ro_val) = parsed.get("readOnlyPaths").and_then(Value::as_array) {
        if ro_val.iter().any(|v| !v.is_null() && !v.is_string()) {
            return Some(v4_bad_request(
                method,
                "readOnlyPaths must contain only paths",
                path,
                request_id,
            ));
        }
    }
    if let Some(rp_val) = parsed.get("recentPaths") {
        let Some(rp_arr) = rp_val.as_array() else {
            return Some(v4_bad_request(
                method,
                &format!("recentPaths must contain at most {MAX_RECENT_PATHS_BATCH} paths"),
                path,
                request_id,
            ));
        };
        if rp_arr.len() > MAX_RECENT_PATHS_BATCH {
            return Some(v4_bad_request(
                method,
                &format!("recentPaths must contain at most {MAX_RECENT_PATHS_BATCH} paths"),
                path,
                request_id,
            ));
        }
        for item in rp_arr {
            let Some(s) = item.as_str() else {
                return Some(v4_bad_request(
                    method,
                    "recentPaths must be a bounded subset of paths",
                    path,
                    request_id,
                ));
            };
            if s.is_empty() || s.len() > MAX_RECENT_PATH_CHARS || !raw_paths.contains(&s) {
                return Some(v4_bad_request(
                    method,
                    "recentPaths must be a bounded subset of paths",
                    path,
                    request_id,
                ));
            }
        }
    }
    let mut resolved: Vec<PathBuf> = Vec::new();
    for raw in &raw_paths {
        let abs = expand_user_abs(raw);
        if !abs.is_dir() {
            return Some(v4_bad_request(
                method,
                &format!("Directory not found: {}", abs.display()),
                path,
                request_id,
            ));
        }
        if !resolved.contains(&abs) {
            resolved.push(abs);
        }
    }
    let readonly_set: HashSet<PathBuf> = parsed
        .get("readOnlyPaths")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(expand_user_abs)
                .collect()
        })
        .unwrap_or_default();

    let primary = resolved[0].clone();
    let extras = resolved[1..].to_vec();
    let primary_clone = primary.clone();
    let (file_count, dir_count, total_size, languages) =
        tokio::task::spawn_blocking(move || scan_project_bounded(&primary_clone))
            .await
            .unwrap_or_default();
    let sid = random_hex(8).ok();
    let snap = {
        let Ok(mut guard) = workspace_state().lock() else {
            return Some(v4_internal_error(
                method,
                "workspace lock poisoned",
                path,
                request_id,
            ));
        };
        guard.primary = Some(primary);
        guard.extra_roots = extras;
        guard.readonly_roots = readonly_set;
        guard.file_count = file_count;
        guard.dir_count = dir_count;
        guard.total_size = total_size;
        guard.languages = languages;
        guard.scanned_at = now_seconds();
        guard.session_id = sid;
        guard.clone()
    };
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &snapshot_to_json(&snap),
        request_id,
    ))
}

async fn handle_project_rescan(
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if require_owner_id(principal).is_none() {
        return Some(v4_unauthorized(method, path, request_id));
    }
    let primary = workspace_state()
        .lock()
        .ok()
        .and_then(|g| g.primary.clone());
    let Some(root) = primary else {
        return Some(v4_json_response(
            method,
            StatusCode::OK,
            &json!({}),
            request_id,
        ));
    };
    let root_clone = root.clone();
    let (file_count, dir_count, total_size, languages) =
        tokio::task::spawn_blocking(move || scan_project_bounded(&root_clone))
            .await
            .unwrap_or_default();
    let snap = {
        let Ok(mut guard) = workspace_state().lock() else {
            return Some(v4_internal_error(
                method,
                "workspace lock poisoned",
                path,
                request_id,
            ));
        };
        guard.file_count = file_count;
        guard.dir_count = dir_count;
        guard.total_size = total_size;
        guard.languages = languages;
        guard.scanned_at = now_seconds();
        guard.clone()
    };
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &snapshot_to_json(&snap),
        request_id,
    ))
}

async fn handle_project_rmdir(
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if require_owner_id(principal).is_none() {
        return Some(v4_unauthorized(method, path, request_id));
    }
    let parsed = match parse_json_body(body, headers, false, false, Some(&["path"])) {
        Ok(m) => m,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };
    let raw = parsed
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if raw.is_empty() {
        return Some(v4_bad_request(method, "path is required", path, request_id));
    }
    let target = expand_user_abs(raw);
    let target_str = target.to_string_lossy().into_owned();
    if FORBIDDEN_RMDIR_ROOTS.contains(&target_str.as_str()) {
        return Some(v4_bad_request(
            method,
            "Refusing to remove protected system directory",
            path,
            request_id,
        ));
    }
    if let Ok(guard) = workspace_state().lock() {
        if guard.primary.as_ref() == Some(&target) || guard.extra_roots.contains(&target) {
            return Some(v4_bad_request(
                method,
                "Cannot delete an active workspace root",
                path,
                request_id,
            ));
        }
    }
    if !target.is_dir() {
        return Some(v4_bad_request(
            method,
            &format!("Directory not found: {target_str}"),
            path,
            request_id,
        ));
    }
    let Some(parent) = target.parent().map(Path::to_path_buf) else {
        return Some(v4_bad_request(
            method,
            "Refusing to remove root directory",
            path,
            request_id,
        ));
    };
    let leaf = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "folder".to_owned());
    let trash_dir = parent.join(".tofu_trash");
    let ts = now_seconds() as i64;
    let dst = trash_dir.join(format!("{leaf}_{ts}"));
    let target_clone = target.clone();
    let dst_clone = dst.clone();
    let moved = tokio::task::spawn_blocking(move || -> Result<(), String> {
        fs::create_dir_all(&trash_dir).map_err(|e| e.to_string())?;
        fs::rename(&target_clone, &dst_clone).map_err(|e| e.to_string())
    })
    .await;
    match moved {
        Ok(Ok(())) => Some(v4_json_response(
            method,
            StatusCode::OK,
            &json!({
                "ok": true,
                "deleted": target_str,
                "trashPath": dst.to_string_lossy(),
            }),
            request_id,
        )),
        Ok(Err(err)) => Some(v4_bad_request(method, &err, path, request_id)),
        Err(_) => Some(v4_internal_error(
            method,
            "internal_error",
            path,
            request_id,
        )),
    }
}

async fn handle_project_write(
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if require_owner_id(principal).is_none() {
        return Some(v4_unauthorized(method, path, request_id));
    }
    let parsed = match parse_json_body(body, headers, false, false, Some(&["content", "path"])) {
        Ok(m) => m,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };
    let rel = parsed
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    if rel.is_empty() {
        return Some(v4_bad_request(method, "path is required", path, request_id));
    }
    let content = parsed
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let snap = workspace_state()
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();
    let Some(root) = snap.primary.clone() else {
        return Some(v4_bad_request(
            method,
            "No active project",
            path,
            request_id,
        ));
    };
    if snap.readonly_roots.contains(&root) {
        return Some(v4_bad_request(
            method,
            "Project root is read-only",
            path,
            request_id,
        ));
    }
    let Some(dest) = safe_relative_join(&root, &rel) else {
        return Some(v4_bad_request(
            method,
            "Path escapes active project root",
            path,
            request_id,
        ));
    };
    let created = !dest.exists();
    let lines = if content.is_empty() {
        0
    } else {
        content.lines().count()
    };
    let dest_str = dest.to_string_lossy().into_owned();
    let write_res = tokio::task::spawn_blocking(move || -> Result<(), String> {
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        fs::write(&dest, content.as_bytes()).map_err(|e| e.to_string())
    })
    .await;
    match write_res {
        Ok(Ok(())) => Some(v4_json_response(
            method,
            StatusCode::OK,
            &json!({
                "ok": true,
                "path": dest_str,
                "created": created,
                "lines": lines,
            }),
            request_id,
        )),
        Ok(Err(err)) => Some(v4_bad_request(method, &err, path, request_id)),
        Err(_) => Some(v4_internal_error(
            method,
            "internal_error",
            path,
            request_id,
        )),
    }
}

fn handle_write_approval(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if require_owner_id(principal).is_none() {
        return Some(v4_unauthorized(method, path, request_id));
    }
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["approvalId", "approved"]),
    ) {
        Ok(m) => m,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };
    let approval_id = parsed
        .get("approvalId")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if approval_id.is_empty() {
        return Some(v4_bad_request(method, "No approvalId", path, request_id));
    }
    if approval_id.chars().count() > MAX_HUMAN_GATE_REQUEST_ID_LENGTH {
        return Some(v4_bad_request(
            method,
            "approvalId exceeds maximum length",
            path,
            request_id,
        ));
    }
    if routes.has_execution_activity() {
        return None;
    }
    Some(v4_not_found(
        method,
        "Approval not found or expired",
        path,
        request_id,
    ))
}

fn handle_project_undo(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if require_owner_id(principal).is_none() {
        return Some(v4_unauthorized(method, path, request_id));
    }
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["convId", "projectPath", "taskId"]),
    ) {
        Ok(m) => m,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };
    let task_id = parsed
        .get("taskId")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let conv_id = parsed
        .get("convId")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let explicit = parsed
        .get("projectPath")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if active_project_path_opt(explicit).is_none() {
        if routes.has_execution_activity() {
            return None;
        }
        return Some(v4_bad_request(
            method,
            "No active project",
            path,
            request_id,
        ));
    }
    if task_id.is_empty() && conv_id.is_empty() {
        return Some(v4_bad_request(
            method,
            "Provide taskId or convId",
            path,
            request_id,
        ));
    }
    if routes.has_execution_activity() {
        return None;
    }
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({ "ok": true, "undone": 0, "failed": 0, "files": [] }),
        request_id,
    ))
}

fn handle_project_undo_all(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if require_owner_id(principal).is_none() {
        return Some(v4_unauthorized(method, path, request_id));
    }
    let parsed = match parse_json_body(body, headers, false, false, Some(&["projectPath"])) {
        Ok(m) => m,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };
    let explicit = parsed
        .get("projectPath")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if active_project_path_opt(explicit).is_none() {
        return Some(v4_bad_request(
            method,
            "No active project",
            path,
            request_id,
        ));
    }
    if routes.has_execution_activity() {
        return None;
    }
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({ "ok": true, "undone": 0, "failed": 0, "files": [] }),
        request_id,
    ))
}

fn handle_project_redo(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if require_owner_id(principal).is_none() {
        return Some(v4_unauthorized(method, path, request_id));
    }
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["projectPath", "taskId"]),
    ) {
        Ok(m) => m,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };
    let task_id = parsed
        .get("taskId")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if task_id.is_empty() {
        return Some(v4_bad_request(
            method,
            "taskId is required",
            path,
            request_id,
        ));
    }
    let explicit = parsed
        .get("projectPath")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if active_project_path_opt(explicit).is_none() {
        return Some(v4_bad_request(
            method,
            "No active project",
            path,
            request_id,
        ));
    }
    if routes.has_execution_activity() {
        return None;
    }
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({ "ok": false, "redone": 0, "error": "Nothing to redo for this task" }),
        request_id,
    ))
}

fn handle_gitignore_suggestions(
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if require_owner_id(principal).is_none() {
        return Some(v4_unauthorized(method, path, request_id));
    }
    let explicit = query_param(query, "projectPath").unwrap_or_default();
    let Some(proj) = active_project_path_opt(&explicit) else {
        return Some(v4_bad_request(
            method,
            "No active project",
            path,
            request_id,
        ));
    };
    let suggestions = workspace_state()
        .lock()
        .ok()
        .and_then(|g| g.gitignore_suggestions.get(&proj).cloned())
        .unwrap_or_default();
    Some(v4_conditional_read_response(
        method,
        headers,
        &json!({
            "projectPath": proj.to_string_lossy(),
            "suggestions": suggestions,
        }),
        request_id,
    ))
}

fn handle_gitignore_accept(
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if require_owner_id(principal).is_none() {
        return Some(v4_unauthorized(method, path, request_id));
    }
    let parsed = match parse_json_body(body, headers, false, false, Some(&["dirs", "projectPath"]))
    {
        Ok(m) => m,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };
    let explicit = parsed
        .get("projectPath")
        .and_then(Value::as_str)
        .unwrap_or("");
    let Some(proj) = active_project_path_opt(explicit) else {
        return Some(v4_bad_request(
            method,
            "No active project",
            path,
            request_id,
        ));
    };
    let Some(dirs) = parsed
        .get("dirs")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    else {
        return Some(v4_bad_request(
            method,
            "dirs must be a non-empty list",
            path,
            request_id,
        ));
    };
    let req_dirs: Vec<String> = dirs
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    let known = workspace_state()
        .lock()
        .ok()
        .and_then(|g| g.gitignore_suggestions.get(&proj).cloned())
        .unwrap_or_default();
    let unknown: Vec<String> = req_dirs
        .iter()
        .filter(|d| !known.contains(d))
        .cloned()
        .collect();
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "added": [],
            "skipped_existing": [],
            "unknown": unknown,
        }),
        request_id,
    ))
}

fn handle_gitignore_dismiss(
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if require_owner_id(principal).is_none() {
        return Some(v4_unauthorized(method, path, request_id));
    }
    let parsed = match parse_json_body(body, headers, false, false, Some(&["dirs", "projectPath"]))
    {
        Ok(m) => m,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };
    let explicit = parsed
        .get("projectPath")
        .and_then(Value::as_str)
        .unwrap_or("");
    let Some(proj) = active_project_path_opt(explicit) else {
        return Some(v4_bad_request(
            method,
            "No active project",
            path,
            request_id,
        ));
    };
    let Some(dirs) = parsed
        .get("dirs")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    else {
        return Some(v4_bad_request(
            method,
            "dirs must be a non-empty list",
            path,
            request_id,
        ));
    };
    let req_set: HashSet<String> = dirs
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    let mut removed = Vec::new();
    if let Ok(mut guard) = workspace_state().lock() {
        if let Some(list) = guard.gitignore_suggestions.get_mut(&proj) {
            list.retain(|d| {
                if req_set.contains(d) {
                    removed.push(d.clone());
                    false
                } else {
                    true
                }
            });
        }
    }
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({ "removed": removed }),
        request_id,
    ))
}

fn pick_unique_file_path(dir: &Path, leaf: &str) -> (PathBuf, bool) {
    let first = dir.join(leaf);
    if !first.exists() {
        return (first, false);
    }
    let p = Path::new(leaf);
    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or(leaf);
    let ext = p.extension().and_then(|e| e.to_str());
    for n in 1..=9999 {
        let cand_name = match ext {
            Some(e) => format!("{stem}_{n}.{e}"),
            None => format!("{stem}_{n}"),
        };
        let cand = dir.join(cand_name);
        if !cand.exists() {
            return (cand, true);
        }
    }
    (dir.join(format!("{leaf}_{}", now_seconds() as i64)), true)
}

async fn handle_project_upload(
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if require_owner_id(principal).is_none() {
        return Some(v4_unauthorized(method, path, request_id));
    }
    if multipart_boundary(headers).is_none() {
        return Some(v4_bad_request(method, "No file", path, request_id));
    }
    let parts = match parse_multipart(headers, body) {
        Ok(p) => p,
        Err(_) => return Some(v4_bad_request(method, "No file", path, request_id)),
    };
    let Some(file_part) = parts.iter().find(|p| p.name == "file") else {
        return Some(v4_bad_request(method, "No file", path, request_id));
    };
    let dest_dir = parts
        .iter()
        .find(|p| p.name == "dir")
        .and_then(|p| std::str::from_utf8(&p.data).ok())
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let name_override = parts
        .iter()
        .find(|p| p.name == "name")
        .and_then(|p| std::str::from_utf8(&p.data).ok())
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let raw_name = if !name_override.is_empty() {
        name_override
    } else {
        file_part.filename.clone().unwrap_or_default()
    };
    let leaf = raw_name
        .replace('\\', "/")
        .rsplit('/')
        .next()
        .unwrap_or("")
        .trim()
        .to_owned();
    if leaf.is_empty() || leaf == "." || leaf == ".." {
        return Some(v4_bad_request(method, "No filename", path, request_id));
    }
    let snap = workspace_state()
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();
    let parent = if !dest_dir.is_empty() {
        expand_user_abs(&dest_dir)
    } else if let Some(ref p) = snap.primary {
        p.clone()
    } else {
        return Some(v4_bad_request(
            method,
            "No active project",
            path,
            request_id,
        ));
    };
    let Some(root) = attached_root_for(&snap, &parent) else {
        return Some(v4_bad_request(
            method,
            "Destination is not inside any attached workspace folder",
            path,
            request_id,
        ));
    };
    if snap.readonly_roots.contains(&root) {
        return Some(v4_bad_request(
            method,
            "Destination workspace root is read-only",
            path,
            request_id,
        ));
    }
    let data = file_part.data.clone();
    let bytes_written = data.len();
    let write_res = tokio::task::spawn_blocking(move || -> Result<(PathBuf, bool), String> {
        fs::create_dir_all(&parent).map_err(|e| e.to_string())?;
        let (target, renamed) = pick_unique_file_path(&parent, &leaf);
        fs::write(&target, &data).map_err(|e| e.to_string())?;
        Ok((target, renamed))
    })
    .await;
    match write_res {
        Ok(Ok((target, renamed))) => Some(v4_json_response(
            method,
            StatusCode::OK,
            &json!({
                "ok": true,
                "path": target.to_string_lossy(),
                "bytesWritten": bytes_written,
                "renamed": renamed,
            }),
            request_id,
        )),
        Ok(Err(err)) => Some(v4_bad_request(method, &err, path, request_id)),
        Err(_) => Some(v4_internal_error(
            method,
            "internal_error",
            path,
            request_id,
        )),
    }
}

async fn handle_project_upload_archive(
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if require_owner_id(principal).is_none() {
        return Some(v4_unauthorized(method, path, request_id));
    }
    if multipart_boundary(headers).is_none() {
        return Some(v4_bad_request(method, "No file", path, request_id));
    }
    let parts = match parse_multipart(headers, body) {
        Ok(p) => p,
        Err(_) => return Some(v4_bad_request(method, "No file", path, request_id)),
    };
    let Some(file_part) = parts.iter().find(|p| p.name == "file") else {
        return Some(v4_bad_request(method, "No file", path, request_id));
    };
    let dest_dir = parts
        .iter()
        .find(|p| p.name == "dir")
        .and_then(|p| std::str::from_utf8(&p.data).ok())
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let archive_name = file_part
        .filename
        .as_deref()
        .unwrap_or("archive.zip")
        .replace('\\', "/")
        .rsplit('/')
        .next()
        .unwrap_or("archive.zip")
        .to_owned();
    let snap = workspace_state()
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();
    let parent = if !dest_dir.is_empty() {
        expand_user_abs(&dest_dir)
    } else if let Some(ref p) = snap.primary {
        p.clone()
    } else {
        return Some(v4_bad_request(
            method,
            "No active project",
            path,
            request_id,
        ));
    };
    let Some(root) = attached_root_for(&snap, &parent) else {
        return Some(v4_problem_with_code(
            method,
            StatusCode::BAD_REQUEST,
            "path-invalid",
            "Destination is not inside any attached workspace folder. Add it as a project folder first, then drop.",
            path,
            request_id,
        ));
    };
    if snap.readonly_roots.contains(&root) {
        return Some(v4_problem_with_code(
            method,
            StatusCode::BAD_REQUEST,
            "path-invalid",
            "Destination workspace root is read-only",
            path,
            request_id,
        ));
    }
    let raw_zip = file_part.data.clone();
    let entries = match parse_zip_directory(&raw_zip, MAX_ARCHIVE_FILES, MAX_ARCHIVE_BYTES) {
        Ok(e) => e,
        Err(err) => {
            return Some(v4_problem_with_code(
                method,
                StatusCode::BAD_REQUEST,
                "archive-invalid",
                &err,
                path,
                request_id,
            ));
        }
    };
    if entries.is_empty() {
        return Some(v4_problem_with_code(
            method,
            StatusCode::BAD_REQUEST,
            "archive-empty",
            "Archive contains no files",
            path,
            request_id,
        ));
    }
    // Reject encrypted entries or symlinks (POSIX mode 0o120000) before writing anything.
    for entry in &entries {
        if entry.flag_bits & 1 != 0 {
            return Some(v4_problem_with_code(
                method,
                StatusCode::BAD_REQUEST,
                "archive-invalid",
                "Encrypted ZIP entries are not supported",
                path,
                request_id,
            ));
        }
        if (entry.posix_mode & 0o170000) == 0o120000 {
            return Some(v4_problem_with_code(
                method,
                StatusCode::BAD_REQUEST,
                "archive-invalid",
                "Symbolic links in archive are rejected",
                path,
                request_id,
            ));
        }
    }

    let stem = Path::new(&archive_name)
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty() && *s != "." && *s != "..")
        .unwrap_or("archive")
        .to_owned();
    let root_str = root.to_string_lossy().into_owned();
    let extracted = tokio::task::spawn_blocking(move || -> Result<Value, String> {
        let (target_dir, _) = pick_unique_file_path(&parent, &stem);
        fs::create_dir_all(&target_dir).map_err(|e| e.to_string())?;
        let mut files_written = 0usize;
        let mut bytes_written = 0usize;
        let mut tex_candidates: Vec<String> = Vec::new();
        for entry in &entries {
            if entry.is_dir {
                continue;
            }
            let Some(out_path) = safe_relative_join(&target_dir, &entry.filename) else {
                return Err(format!("Unsafe archive entry path: {}", entry.filename));
            };
            let content = extract_zip_entry(&raw_zip, entry, MAX_ARCHIVE_BYTES)?;
            if bytes_written.saturating_add(content.len()) > MAX_ARCHIVE_BYTES {
                return Err("Archive exceeds maximum unpacked size".to_owned());
            }
            if let Some(p) = out_path.parent() {
                fs::create_dir_all(p).map_err(|e| e.to_string())?;
            }
            fs::write(&out_path, &content).map_err(|e| e.to_string())?;
            files_written += 1;
            bytes_written += content.len();
            if entry.filename.to_ascii_lowercase().ends_with(".tex") && tex_candidates.len() < 16 {
                let head_len = content.len().min(8192);
                let head = String::from_utf8_lossy(&content[..head_len]);
                if head.contains("\\documentclass") {
                    tex_candidates.push(entry.filename.clone());
                }
            }
        }
        Ok(json!({
            "ok": true,
            "action": "upload_archive",
            "root": root_str,
            "directory": target_dir.to_string_lossy(),
            "files": files_written,
            "bytesWritten": bytes_written,
            "texMainCandidates": tex_candidates,
        }))
    })
    .await;
    match extracted {
        Ok(Ok(val)) => Some(v4_json_response(method, StatusCode::OK, &val, request_id)),
        Ok(Err(err)) => Some(v4_problem_with_code(
            method,
            StatusCode::BAD_REQUEST,
            "archive-invalid",
            &err,
            path,
            request_id,
        )),
        Err(_) => Some(v4_internal_error(
            method,
            "internal_error",
            path,
            request_id,
        )),
    }
}

fn handle_integration_post(
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if require_owner_id(principal).is_none() {
        return Some(v4_unauthorized(method, path, request_id));
    }
    let exact: &[&str] = match path {
        "/api/v4/project/integration/create" => &["path", "title", "workId"],
        "/api/v4/project/integration/register" => &["path", "title", "workId", "workspacePath"],
        "/api/v4/project/integration/checkpoint"
        | "/api/v4/project/integration/submit"
        | "/api/v4/project/integration/retry"
        | "/api/v4/project/integration/discard" => &["path", "workId"],
        "/api/v4/project/integration/promote" => &["acknowledgeHeadDivergence", "path"],
        "/api/v4/project/integration/reconcile-head" => &["path"],
        _ => return None,
    };
    let parsed = match parse_json_body(body, headers, false, false, Some(exact)) {
        Ok(m) => m,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };
    let explicit = parsed.get("path").and_then(Value::as_str).unwrap_or("");
    if active_project_path_opt(explicit).is_none() {
        return Some(v4_bad_request(
            method,
            "No project path is active",
            path,
            request_id,
        ));
    }
    if matches!(
        path,
        "/api/v4/project/integration/create"
            | "/api/v4/project/integration/register"
            | "/api/v4/project/integration/checkpoint"
            | "/api/v4/project/integration/submit"
            | "/api/v4/project/integration/retry"
            | "/api/v4/project/integration/discard"
    ) {
        let wid = parsed
            .get("workId")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if wid.is_empty() {
            return Some(v4_bad_request(
                method,
                "workId is required",
                path,
                request_id,
            ));
        }
    }
    if path == "/api/v4/project/integration/register" {
        let wp = parsed
            .get("workspacePath")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if wp.is_empty() {
            return Some(v4_bad_request(
                method,
                "workspacePath is required",
                path,
                request_id,
            ));
        }
    }
    // Live git worktree integration control falls through to Python.
    None
}

async fn handle_checker_run(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["checkerId", "path", "version", "workId"]),
    ) {
        Ok(m) => m,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };
    let explicit = parsed.get("path").and_then(Value::as_str).unwrap_or("");
    let Some(project) = active_project_path_opt(explicit) else {
        return Some(v4_bad_request(
            method,
            "No active project path",
            path,
            request_id,
        ));
    };
    let checker_id = parsed
        .get("checkerId")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if checker_id.is_empty() || checker_id.chars().count() > 128 {
        return Some(v4_bad_request(
            method,
            "A valid checkerId is required",
            path,
            request_id,
        ));
    }
    let Some(version) = parsed.get("version").and_then(Value::as_i64).filter(|version| *version > 0) else {
        return Some(v4_bad_request(method, "A positive checker version is required", path, request_id));
    };
    let work = match parsed.get("workId") {
        None => "",
        Some(Value::String(work)) if work.chars().count() <= 128 => work,
        _ => return Some(v4_bad_request(method, "Invalid workId", path, request_id)),
    };
    let project_key = project.to_string_lossy().into_owned();
    let projection = match super::projects::read_brain_projection(routes, owner, &project_key).await {
        Ok(projection) => projection,
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    };
    let definition = projection.get("checkers").and_then(Value::as_array)
        .and_then(|checkers| checkers.iter().find(|checker| {
            checker["checkerId"] == checker_id && checker["version"] == version
        }));
    let Some(definition) = definition else {
        return Some(v4_bad_request(method, "Unknown checker version", path, request_id));
    };
    let definition = match tofu_turn_lifecycle::project_domain::validate_checker_definition(definition) {
        Ok(definition) => definition,
        Err(_) => return Some(v4_internal_error(method, "project_checker_definition_invalid", path, request_id)),
    };
    let Some(port) = routes.task_execution().cloned() else {
        return Some(v4_problem_with_code(method, StatusCode::SERVICE_UNAVAILABLE, "project_checker_unavailable",
            "The native project checker service is unavailable", path, request_id));
    };
    let label = definition["label"].clone();
    let outcome = tokio::task::spawn_blocking(move || port.run_project_checker(owner, &project, &definition)).await;
    let mut result = match outcome {
        Ok(Ok(Value::Object(result))) => result,
        Ok(Err(error)) => return Some(v4_problem_with_code(method, error.status, &error.code, &error.detail, path, request_id)),
        _ => return Some(v4_internal_error(method, "project_checker_result_invalid", path, request_id)),
    };
    result.extend(Map::from_iter([
        ("checker_id".into(), json!(checker_id)), ("version".into(), json!(version)),
        ("label".into(), label), ("work_id".into(), json!(work)),
        ("reason".into(), json!("manual")), ("timestamp".into(), json!((now_seconds() * 1000.0) as u64)),
    ]));
    let result = tofu_turn_lifecycle::domain_batch2_ops::build_checker_result(&Value::Object(result));
    let Ok(id) = random_hex(16) else {
        return Some(v4_internal_error(method, "internal_error", path, request_id));
    };
    let saved = super::projects::brain_command(
        routes, "project_brain.checker.result", &project_key, owner,
        format!("project-checker-run:{id}"), Map::from_iter([("result".into(), result.clone())]),
    ).await;
    Some(match saved {
        Ok(_) => v4_json_response(method, StatusCode::OK, &json!({"result":result}), request_id),
        Err(error) => v4_storage_problem(method, &error, path, request_id, false),
    })
}

async fn handle_coordination_dispatch_post(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if let Err(resp) = require_chat_scope(method, path, principal, request_id) {
        return Some(resp);
    }
    let (allowed, required): (&[&str], &[&str]) = match path {
        "/api/v4/project/coordination/assignments" => (
            &[
                "acceptance",
                "attachments",
                "authorizationSource",
                "brief",
                "budget",
                "coordinatorId",
                "coordinatorWake",
                "delegation",
                "delegationInputHash",
                "dependencies",
                "model",
                "profile",
                "projectPath",
                "recipientId",
                "reworkOf",
            ],
            &[
                "projectPath",
                "coordinatorId",
                "recipientId",
                "authorizationSource",
                "brief",
                "model",
                "budget",
            ],
        ),
        "/api/v4/project/coordination/assignments/dispatch" => (
            &["assignmentId", "projectPath"],
            &["projectPath", "assignmentId"],
        ),
        "/api/v4/project/coordination/assignments/revoke" => (
            &["assignmentId", "expectedRevision", "projectPath"],
            &["projectPath", "assignmentId", "expectedRevision"],
        ),
        "/api/v4/project/coordination/assignments/review" => (
            &[
                "assignmentId",
                "decision",
                "expectedRevision",
                "note",
                "projectPath",
                "resultRevision",
            ],
            &[
                "projectPath",
                "assignmentId",
                "expectedRevision",
                "decision",
                "note",
                "resultRevision",
            ],
        ),
        "/api/v4/project/coordination/assignments/publish" => (
            &[
                "assignmentId",
                "expectedCheckpointSha",
                "expectedRevision",
                "projectPath",
                "resultRevision",
            ],
            &[
                "projectPath",
                "assignmentId",
                "expectedRevision",
                "resultRevision",
                "expectedCheckpointSha",
            ],
        ),
        "/api/v4/project/coordination/responsibilities" => (
            &[
                "allowance",
                "assignment",
                "name",
                "perRunSeconds",
                "projectPath",
                "trigger",
            ],
            &[
                "projectPath",
                "name",
                "assignment",
                "trigger",
                "allowance",
                "perRunSeconds",
            ],
        ),
        "/api/v4/project/coordination/scope-changes" => (
            &[
                "authorizationSource",
                "coordinatorId",
                "kind",
                "note",
                "projectPath",
                "targets",
            ],
            &[
                "projectPath",
                "coordinatorId",
                "authorizationSource",
                "kind",
                "note",
                "targets",
            ],
        ),
        "/api/v4/project/coordination/scope-changes/retry" => {
            (&["changeId", "projectPath"], &["projectPath", "changeId"])
        }
        "/api/v4/project/coordination/batches" => (
            &[
                "authorizationSource",
                "budget",
                "coordinatorId",
                "objective",
                "projectPath",
                "workers",
            ],
            &[
                "projectPath",
                "coordinatorId",
                "authorizationSource",
                "objective",
                "budget",
                "workers",
            ],
        ),
        "/api/v4/project/coordination/batches/dispatch" => {
            (&["batchId", "projectPath"], &["projectPath", "batchId"])
        }
        _ => return None,
    };
    let parsed = match parse_json_body(body, headers, true, true, Some(allowed)) {
        Ok(m) => m,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };
    for req_key in required {
        match parsed.get(*req_key) {
            None | Some(Value::Null) => {
                return Some(v4_bad_request(
                    method,
                    &format!("'{req_key}' is a required property"),
                    path,
                    request_id,
                ));
            }
            Some(Value::String(s)) if s.trim().is_empty()
                && !(path == "/api/v4/project/coordination/assignments/review" && *req_key == "note") => {
                return Some(v4_bad_request(
                    method,
                    &format!("'{req_key}' must be non-empty"),
                    path,
                    request_id,
                ));
            }
            _ => {}
        }
    }
    if let Some((id_field, batch)) = match path {
        "/api/v4/project/coordination/assignments/dispatch" => Some(("assignmentId", false)),
        "/api/v4/project/coordination/batches/dispatch" => Some(("batchId", true)),
        _ => None,
    } {
        return Some(consultation::dispatch(routes, method, path, principal.expect("authenticated chat principal"), &parsed, id_field, batch, request_id).await);
    }
    if path == "/api/v4/project/coordination/assignments/review" {
        return Some(consultation::review(routes, method, path, principal.expect("authenticated chat principal"), &parsed, request_id).await);
    }
    if path == "/api/v4/project/coordination/assignments/revoke" {
        return Some(consultation::revoke(routes, method, path, principal.expect("authenticated chat principal"), &parsed, request_id).await);
    }
    if matches!(path, "/api/v4/project/coordination/scope-changes" | "/api/v4/project/coordination/scope-changes/retry") {
        return Some(consultation::scope_change::write(
            routes, method, path, headers, principal.expect("authenticated chat principal"), parsed, request_id,
        ).await);
    }
    if path == "/api/v4/project/coordination/responsibilities" {
        return Some(consultation::responsibility::create(
            routes, method, path, headers, principal.expect("authenticated chat principal"),
            parsed, request_id,
        ).await);
    }
    if matches!(path, "/api/v4/project/coordination/assignments" | "/api/v4/project/coordination/batches") {
        return Some(consultation::authorize(
            routes,
            method,
            path,
            headers,
            principal.expect("authenticated chat principal"),
            parsed,
            request_id,
        ).await);
    }
    None
}
