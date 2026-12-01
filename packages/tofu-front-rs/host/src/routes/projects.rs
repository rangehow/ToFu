//! Native Rust handlers for project recent history, Project Brain projections,
//! project coordinator bindings, coordinator reports, project mailbox message
//! receipts, and coordinator request-budget reads
//! (mirrors `routes/api_v1/project.py:project_recent[GET]` +
//! `routes/api_v1/project_brain.py` + `lib/conversations/{project_brain,
//! project_coordination,coordinator_reports,project_messages,
//! coordinator_budget}.py`):
//! - `GET` / `HEAD` `/api/v4/project/recent`
//! - `GET` / `HEAD` `/api/v4/project/board`
//! - `GET` / `HEAD` `/api/v4/project/feed`
//! - `GET` / `HEAD` `/api/v4/project/charter`
//! - `GET` / `HEAD` `/api/v4/project/brain/status`
//! - `GET` / `HEAD` `/api/v4/project/brain/summary`
//! - `GET` / `HEAD` `/api/v4/project/brain/watch`
//! - `GET` / `HEAD` `/api/v4/project/brain/checkers`
//! - `GET` / `HEAD` `/api/v4/project/coordination`
//! - `GET` / `HEAD` `/api/v4/project/coordination/reports`
//! - `GET` / `HEAD` `/api/v4/project/coordination/messages`
//! - `GET` / `HEAD` `/api/v4/project/coordination/budget`
//!
//! Intentionally kept proxied to Python:
//! - Filesystem/git-worktree/subprocess endpoints (`/api/v4/project/{status,set,
//!   paths,browse,mkdir,rmdir,write,upload*,undo*,redo,rescan,git-root-hint,
//!   gitignore/*,recent[POST/DELETE/relink]}`, `/api/v4/project/integration/*`).
//! - Brain & coordination mutations (`watch/{add,update,delete}`,
//!   `checkers/{register,run}`, `charter/decision/promote`,
//!   `coordination/{bind,create,report-links,reports/read}`, `assignments/*`,
//!   `batches/*`, `scope-changes/*`, `responsibilities/*`, `shared-files/*`).
//! - Complex multi-domain dispatch/continuity reads (`coordination/progress*`,
//!   `coordination/deliverables`, `coordination/conversations`,
//!   `coordination/assignments`, `coordination/batches`,
//!   `coordination/scope-changes`, `coordination/responsibilities*`,
//!   `coordination/shared-files`).

use crate::auth::AuthContext;
use crate::routes::{
    query_param, require_owner_id, sha256_hex, v4_bad_request, v4_conditional_read_response,
    v4_forbidden, v4_storage_problem, v4_unauthorized, NativeRoutes, RouteStorageError,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path;

const COORDINATION_NAMESPACE: &str = "project.coordination.binding.v1";
const REPORT_HEAD_NAMESPACE: &str = "project.coordinator.reports.v1";
const REPORT_TRANSLATED_TITLE_MAX: usize = 120;

const PROJECT_MESSAGES_NAMESPACE: &str = "project.conversation_messages.v1";
const PROJECT_MESSAGES_PER_SEGMENT: usize = 128;
const PROJECT_MESSAGES_PAGE_SIZE: usize = 20;
const PROJECT_MESSAGES_MAX_CHARS: usize = 4096;
const PROJECT_MESSAGE_VIEW_FIELDS: [&str; 13] = [
    "id",
    "sender",
    "kind",
    "state",
    "decision",
    "revision",
    "content",
    "decisionNote",
    "decisionAuto",
    "inputTurnId",
    "inputAttemptId",
    "senderProject",
    "attachments",
];

const DISPATCH_LEGACY_NAMESPACE: &str = "project.dispatch.v1";
const DISPATCH_STORAGE_FORMAT: &str = "tofu.project-dispatch-storage/v2";
const DISPATCH_CUTOVER_FORMAT: &str = "tofu.project-dispatch-cutover/v2";
const DISPATCH_PAGE_ROWS: i64 = 64;

const WORK_TERMINAL_STATUSES: [&str; 4] = ["completed", "failed", "cancelled", "interrupted"];
const TERMINAL_ATTEMPT_STATUSES: [&str; 5] = [
    "completed",
    "failed",
    "interrupted",
    "truncated",
    "superseded",
];

enum ProjectsRoute {
    Recent,
    Board,
    Feed,
    Charter,
    BrainStatus,
    BrainSummary,
    BrainWatch,
    BrainCheckers,
    Coordination,
    CoordinationReports,
    CoordinationMessages,
    CoordinationBudget,
}

fn match_route(path: &str) -> Option<ProjectsRoute> {
    match path {
        "/api/v4/project/recent" => Some(ProjectsRoute::Recent),
        "/api/v4/project/board" => Some(ProjectsRoute::Board),
        "/api/v4/project/feed" => Some(ProjectsRoute::Feed),
        "/api/v4/project/charter" => Some(ProjectsRoute::Charter),
        "/api/v4/project/brain/status" => Some(ProjectsRoute::BrainStatus),
        "/api/v4/project/brain/summary" => Some(ProjectsRoute::BrainSummary),
        "/api/v4/project/brain/watch" => Some(ProjectsRoute::BrainWatch),
        "/api/v4/project/brain/checkers" => Some(ProjectsRoute::BrainCheckers),
        "/api/v4/project/coordination" => Some(ProjectsRoute::Coordination),
        "/api/v4/project/coordination/reports" => Some(ProjectsRoute::CoordinationReports),
        "/api/v4/project/coordination/messages" => Some(ProjectsRoute::CoordinationMessages),
        "/api/v4/project/coordination/budget" => Some(ProjectsRoute::CoordinationBudget),
        _ => None,
    }
}

pub(crate) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if !matches!(method, &Method::GET | &Method::HEAD) {
        return None;
    }
    match match_route(path)? {
        ProjectsRoute::Recent => {
            Some(handle_recent(routes, method, path, headers, principal, request_id).await)
        }
        ProjectsRoute::Board => Some(
            handle_brain_board(routes, method, path, query, headers, principal, request_id).await,
        ),
        ProjectsRoute::Feed => Some(
            handle_brain_feed(routes, method, path, query, headers, principal, request_id).await,
        ),
        ProjectsRoute::Charter => Some(
            handle_brain_charter(routes, method, path, query, headers, principal, request_id).await,
        ),
        ProjectsRoute::BrainStatus => Some(
            handle_brain_status(routes, method, path, query, headers, principal, request_id).await,
        ),
        ProjectsRoute::BrainSummary => Some(
            handle_brain_summary(routes, method, path, query, headers, principal, request_id).await,
        ),
        ProjectsRoute::BrainWatch => Some(
            handle_brain_watch(routes, method, path, query, headers, principal, request_id).await,
        ),
        ProjectsRoute::BrainCheckers => Some(
            handle_brain_checkers(routes, method, path, query, headers, principal, request_id)
                .await,
        ),
        ProjectsRoute::Coordination => Some(
            handle_coordination(routes, method, path, query, headers, principal, request_id).await,
        ),
        ProjectsRoute::CoordinationReports => Some(
            handle_coordination_reports(
                routes, method, path, query, headers, principal, request_id,
            )
            .await,
        ),
        ProjectsRoute::CoordinationMessages => Some(
            handle_coordination_messages(
                routes, method, path, query, headers, principal, request_id,
            )
            .await,
        ),
        ProjectsRoute::CoordinationBudget => Some(
            handle_coordination_budget(routes, method, path, query, headers, principal, request_id)
                .await,
        ),
    }
}

// ── Shared path & JSON helpers ───────────────────────────────────────

fn normalize_project_path(project_path: &str) -> String {
    if project_path.is_empty() {
        return String::new();
    }
    project_path.trim_end_matches(['/', '\\']).to_owned()
}

fn percent_unquote(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Mirror `lib/request_parser.py:decode_proxy_path_arg`.
fn decode_proxy_path_arg(query: Option<&str>, name: &str) -> String {
    let mut raw = query_param(query, name)
        .unwrap_or_default()
        .trim()
        .to_owned();
    if raw.is_empty() {
        return raw;
    }
    for _ in 0..3 {
        let low = raw.to_ascii_lowercase();
        if !low.contains("%2f") && !low.contains("%5c") && !low.contains("%25") {
            break;
        }
        if Path::new(&raw).exists() {
            break;
        }
        let decoded = percent_unquote(&raw);
        if decoded == raw {
            break;
        }
        raw = decoded.trim().to_owned();
    }
    raw
}

fn require_path_arg(
    method: &Method,
    path: &str,
    query: Option<&str>,
    request_id: &str,
) -> Result<String, Box<Response<BoxBody>>> {
    let value = decode_proxy_path_arg(query, "path");
    if value.is_empty() {
        return Err(Box::new(v4_bad_request(
            method,
            "path is required",
            path,
            request_id,
        )));
    }
    Ok(value)
}

fn json_i64(val: Option<&Value>) -> i64 {
    match val {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    }
}

fn integrity_err(message: impl Into<String>) -> RouteStorageError {
    RouteStorageError::new("database_integrity", message, false, None, None)
}

fn expand_tilde(path: &str) -> String {
    if path == "~" {
        return std::env::var("HOME").unwrap_or_else(|_| "~".to_owned());
    }
    if let Some(rest) = path.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return format!("{}/{rest}", home.trim_end_matches('/'));
        }
    }
    path.to_owned()
}

/// Encode a JSON string identically to Python's `json.dumps(s, ensure_ascii=True)`.
fn python_ascii_json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c if (c as u32) < 0x80 => out.push(c),
            c => {
                let mut buf = [0u16; 2];
                for unit in c.encode_utf16(&mut buf) {
                    out.push_str(&format!("\\u{unit:04x}"));
                }
            }
        }
    }
    out.push('"');
    out
}

/// Mirror `routes/api_v1/project_brain.py:_safe_route_error_response`.
enum ProjectRouteError {
    BadRequest(String),
    Forbidden,
    Storage(RouteStorageError),
}

impl From<RouteStorageError> for ProjectRouteError {
    fn from(err: RouteStorageError) -> Self {
        Self::Storage(err)
    }
}

fn project_error_response(
    method: &Method,
    path: &str,
    request_id: &str,
    error: ProjectRouteError,
) -> Response<BoxBody> {
    match error {
        ProjectRouteError::BadRequest(msg) => v4_bad_request(method, &msg, path, request_id),
        ProjectRouteError::Forbidden => v4_forbidden(method, "forbidden", path, request_id),
        ProjectRouteError::Storage(err) => {
            v4_storage_problem(method, &err, path, request_id, false)
        }
    }
}

// ── 1. GET /api/v4/project/recent ────────────────────────────────────

async fn handle_recent(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner));
    let raw = match routes.query("project.recent.list", payload).await {
        Ok(val) => val,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    let mut projects: Vec<Map<String, Value>> = raw
        .as_array()
        .map(|items| items.iter().filter_map(Value::as_object).cloned().collect())
        .unwrap_or_default();

    // Stamp `exists` on each recent project entry via non-blocking stat.
    let paths_to_check: Vec<String> = projects
        .iter()
        .map(|item| {
            item.get("path")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned()
        })
        .collect();
    let exists_flags = tokio::task::spawn_blocking(move || {
        paths_to_check
            .into_iter()
            .map(|p| {
                if p.is_empty() {
                    false
                } else {
                    Path::new(&expand_tilde(&p)).is_dir()
                }
            })
            .collect::<Vec<bool>>()
    })
    .await
    .unwrap_or_else(|_| vec![true; projects.len()]);

    for (item, exists) in projects.iter_mut().zip(exists_flags) {
        item.insert("exists".to_owned(), Value::Bool(exists));
    }

    let data = json!({
        "projects": projects.into_iter().map(Value::Object).collect::<Vec<Value>>(),
    });
    v4_conditional_read_response(method, headers, &data, request_id)
}

// ── 2–8. Project Brain projections ───────────────────────────────────

async fn read_brain_projection(
    routes: &NativeRoutes,
    owner: i64,
    project_path: &str,
) -> Result<Map<String, Value>, RouteStorageError> {
    let project_key = normalize_project_path(project_path);
    if project_key.is_empty() {
        return Ok(json!({
            "version": 1,
            "projectKey": "",
            "headSequence": 0,
            "checkpointSequence": 0,
            "workItems": [],
            "narratives": [],
            "charter": {"decisions": []},
            "checkers": [],
            "watch": [],
        })
        .as_object()
        .cloned()
        .unwrap_or_default());
    }
    let mut payload = Map::new();
    payload.insert("owner_user_id".to_owned(), Value::from(owner));
    payload.insert("project_key".to_owned(), Value::String(project_key));
    let raw = routes.query("project_brain.get", payload).await?;
    Ok(raw.as_object().cloned().unwrap_or_default())
}

fn project_board_view(projection: &Map<String, Value>) -> Value {
    let items = projection
        .get("workItems")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut active: Vec<Value> = items
        .iter()
        .filter(|i| i.get("status").and_then(Value::as_str) == Some("active"))
        .cloned()
        .collect();
    let mut recent: Vec<Value> = items
        .iter()
        .filter(|i| {
            i.get("status")
                .and_then(Value::as_str)
                .is_some_and(|s| WORK_TERMINAL_STATUSES.contains(&s))
        })
        .cloned()
        .collect();
    active.sort_by_key(|a| std::cmp::Reverse(json_i64(a.get("startedAt"))));
    recent.sort_by_key(|a| std::cmp::Reverse(json_i64(a.get("finishedAt"))));
    json!({
        "project": projection.get("projectKey").and_then(Value::as_str).unwrap_or(""),
        "headSequence": json_i64(projection.get("headSequence")),
        "active": active,
        "recentOutcomes": recent,
    })
}

fn project_feed_view(projection: &Map<String, Value>, since_sequence: i64, limit: i64) -> Value {
    let mut events: Vec<Value> = projection
        .get("narratives")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter(|item| json_i64(item.get("sequence")) > since_sequence)
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    events.sort_by_key(|a| std::cmp::Reverse(json_i64(a.get("sequence"))));
    let take_n = (if limit == 0 { 100 } else { limit }).max(1) as usize;
    events.truncate(take_n);
    json!({
        "events": events,
        "headSequence": json_i64(projection.get("headSequence")),
    })
}

fn project_status_view(projection: &Map<String, Value>) -> Value {
    let work = projection
        .get("workItems")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let active_count = work
        .iter()
        .filter(|i| i.get("status").and_then(Value::as_str) == Some("active"))
        .count();
    let recent_count = work
        .iter()
        .filter(|i| {
            i.get("status")
                .and_then(Value::as_str)
                .is_some_and(|s| WORK_TERMINAL_STATUSES.contains(&s))
        })
        .count();
    let checker_count = projection
        .get("checkers")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter(|c| c.get("enabled").and_then(Value::as_bool).unwrap_or(false))
                .count()
        })
        .unwrap_or(0);
    let watch_count = projection
        .get("watch")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    json!({
        "project": projection.get("projectKey").and_then(Value::as_str).unwrap_or(""),
        "headSequence": json_i64(projection.get("headSequence")),
        "activeCount": active_count,
        "recentOutcomeCount": recent_count,
        "checkerCount": checker_count,
        "watchCount": watch_count,
    })
}

fn project_charter_view(projection: &Map<String, Value>) -> Value {
    let decisions = projection
        .get("charter")
        .and_then(Value::as_object)
        .and_then(|c| c.get("decisions"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    json!({
        "project": projection.get("projectKey").and_then(Value::as_str).unwrap_or(""),
        "decisions": decisions,
    })
}

fn project_watch_view(projection: &Map<String, Value>) -> Value {
    let items = projection
        .get("watch")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    json!({
        "project": projection.get("projectKey").and_then(Value::as_str).unwrap_or(""),
        "items": items,
    })
}

fn project_checkers_view(projection: &Map<String, Value>) -> Value {
    let mut items = projection
        .get("checkers")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    items.sort_by(|a, b| {
        let ca = a.get("checkerId").and_then(Value::as_str).unwrap_or("");
        let cb = b.get("checkerId").and_then(Value::as_str).unwrap_or("");
        let va = json_i64(a.get("version"));
        let vb = json_i64(b.get("version"));
        (ca, va).cmp(&(cb, vb))
    });
    json!({
        "project": projection.get("projectKey").and_then(Value::as_str).unwrap_or(""),
        "items": items,
    })
}

async fn handle_brain_board(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let project_path = match require_path_arg(method, path, query, request_id) {
        Ok(p) => p,
        Err(resp) => return *resp,
    };
    let projection = match read_brain_projection(routes, owner, &project_path).await {
        Ok(p) => p,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    v4_conditional_read_response(
        method,
        headers,
        &project_board_view(&projection),
        request_id,
    )
}

async fn handle_brain_feed(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let since: i64 = match query_param(query, "since").filter(|s| !s.is_empty()) {
        None => 0,
        Some(raw) => match raw.trim().parse::<i64>() {
            Ok(v) => v,
            Err(_) => {
                return v4_bad_request(
                    method,
                    &format!("invalid literal for int() with base 10: '{raw}'"),
                    path,
                    request_id,
                );
            }
        },
    };
    let limit: i64 = match query_param(query, "limit").filter(|s| !s.is_empty()) {
        None => 100,
        Some(raw) => match raw.trim().parse::<i64>() {
            Ok(v) => v,
            Err(_) => {
                return v4_bad_request(
                    method,
                    &format!("invalid literal for int() with base 10: '{raw}'"),
                    path,
                    request_id,
                );
            }
        },
    };
    let project_path = match require_path_arg(method, path, query, request_id) {
        Ok(p) => p,
        Err(resp) => return *resp,
    };
    let projection = match read_brain_projection(routes, owner, &project_path).await {
        Ok(p) => p,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    v4_conditional_read_response(
        method,
        headers,
        &project_feed_view(&projection, since, limit),
        request_id,
    )
}

async fn handle_brain_charter(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let project_path = match require_path_arg(method, path, query, request_id) {
        Ok(p) => p,
        Err(resp) => return *resp,
    };
    let projection = match read_brain_projection(routes, owner, &project_path).await {
        Ok(p) => p,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    v4_conditional_read_response(
        method,
        headers,
        &project_charter_view(&projection),
        request_id,
    )
}

async fn handle_brain_status(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let project_path = match require_path_arg(method, path, query, request_id) {
        Ok(p) => p,
        Err(resp) => return *resp,
    };
    let projection = match read_brain_projection(routes, owner, &project_path).await {
        Ok(p) => p,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    v4_conditional_read_response(
        method,
        headers,
        &project_status_view(&projection),
        request_id,
    )
}

async fn handle_brain_summary(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let project_path = match require_path_arg(method, path, query, request_id) {
        Ok(p) => p,
        Err(resp) => return *resp,
    };
    let projection = match read_brain_projection(routes, owner, &project_path).await {
        Ok(p) => p,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let data = json!({
        "board": project_board_view(&projection),
        "status": project_status_view(&projection),
        "charter": project_charter_view(&projection),
        "watch": project_watch_view(&projection),
    });
    v4_conditional_read_response(method, headers, &data, request_id)
}

async fn handle_brain_watch(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let project_path = match require_path_arg(method, path, query, request_id) {
        Ok(p) => p,
        Err(resp) => return *resp,
    };
    let projection = match read_brain_projection(routes, owner, &project_path).await {
        Ok(p) => p,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    v4_conditional_read_response(
        method,
        headers,
        &project_watch_view(&projection),
        request_id,
    )
}

async fn handle_brain_checkers(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let project_path = match require_path_arg(method, path, query, request_id) {
        Ok(p) => p,
        Err(resp) => return *resp,
    };
    let projection = match read_brain_projection(routes, owner, &project_path).await {
        Ok(p) => p,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    v4_conditional_read_response(
        method,
        headers,
        &project_checkers_view(&projection),
        request_id,
    )
}

// ── 9. GET /api/v4/project/coordination ──────────────────────────────

struct CoordinationBinding {
    project_path: String,
    conversation_id: String,
    revision: i64,
    availability: &'static str,
}

impl CoordinationBinding {
    fn to_json(&self) -> Value {
        json!({
            "projectPath": self.project_path,
            "conversationId": self.conversation_id,
            "revision": self.revision,
            "availability": self.availability,
            "capabilities": {
                "assign": false,
                "sendMessage": false,
                "steerSubagent": true,
            },
        })
    }
}

fn coordination_identity(
    owner: i64,
    raw_path: &str,
) -> Result<(String, String), ProjectRouteError> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() || raw_path.chars().count() > 4096 {
        return Err(ProjectRouteError::BadRequest(
            "path must contain 1–4096 characters".to_owned(),
        ));
    }
    let normalized = normalize_project_path(trimmed);
    if normalized.is_empty() {
        return Err(ProjectRouteError::BadRequest("path is required".to_owned()));
    }
    let key = format!("{owner}:{}", sha256_hex(normalized.as_bytes()));
    Ok((normalized, key))
}

async fn conversation_settings(
    routes: &NativeRoutes,
    owner: i64,
    conv_id: &str,
) -> Result<Option<Map<String, Value>>, RouteStorageError> {
    let mut payload = Map::new();
    payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
    payload.insert("user_id".to_owned(), Value::from(owner));
    payload.insert("derive_messages".to_owned(), Value::Bool(false));
    let raw = routes.query("conversation.get", payload).await?;
    let Some(doc) = raw.as_object() else {
        return Ok(None);
    };
    // Match `ConversationRepository.get`: settings live at top-level `settings`
    // or inside `metadata.settings`.
    let settings = doc
        .get("settings")
        .and_then(Value::as_object)
        .or_else(|| {
            doc.get("metadata")
                .and_then(Value::as_object)
                .and_then(|m| m.get("settings"))
                .and_then(Value::as_object)
        })
        .cloned()
        .unwrap_or_default();
    Ok(Some(settings))
}

async fn read_coordination_binding(
    routes: &NativeRoutes,
    owner: i64,
    raw_path: &str,
) -> Result<CoordinationBinding, ProjectRouteError> {
    let (project_path, key) = coordination_identity(owner, raw_path)?;
    let mut payload = Map::new();
    payload.insert(
        "namespace".to_owned(),
        Value::String(COORDINATION_NAMESPACE.to_owned()),
    );
    payload.insert("key".to_owned(), Value::String(key));
    payload.insert("user_id".to_owned(), Value::from(owner));
    let raw = routes.query("record.get", payload).await?;
    if raw.is_null() {
        return Ok(CoordinationBinding {
            project_path,
            conversation_id: String::new(),
            revision: 0,
            availability: "unbound",
        });
    }
    let Some(row) = raw.as_object() else {
        return Err(integrity_err("Invalid coordination binding").into());
    };
    let Some(val) = row.get("value").and_then(Value::as_object) else {
        return Err(integrity_err("Invalid coordination binding").into());
    };
    if val.get("user_id").and_then(Value::as_i64) != Some(owner)
        || val.get("projectPath").and_then(Value::as_str) != Some(project_path.as_str())
    {
        return Err(integrity_err("Invalid coordination binding").into());
    }
    let Some(conv_id) = val.get("conversationId").and_then(Value::as_str) else {
        return Err(integrity_err("Invalid coordination binding").into());
    };
    let revision = json_i64(row.get("version"));
    let availability = if conv_id.is_empty() {
        "unbound"
    } else {
        let available = match conversation_settings(routes, owner, conv_id).await? {
            Some(settings) => {
                let target_project = settings
                    .get("projectPath")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let archived = settings
                    .get("archived")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let read_only = settings
                    .get("readOnly")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                normalize_project_path(target_project) == project_path && !archived && !read_only
            }
            None => false,
        };
        if available {
            "available"
        } else {
            "unavailable"
        }
    };
    Ok(CoordinationBinding {
        project_path,
        conversation_id: conv_id.to_owned(),
        revision,
        availability,
    })
}

async fn handle_coordination(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let raw_path = match require_path_arg(method, path, query, request_id) {
        Ok(p) => p,
        Err(resp) => return *resp,
    };
    match read_coordination_binding(routes, owner, &raw_path).await {
        Ok(binding) => {
            v4_conditional_read_response(method, headers, &binding.to_json(), request_id)
        }
        Err(err) => project_error_response(method, path, request_id, err),
    }
}

// ── 10. GET /api/v4/project/coordination/reports ─────────────────────

fn report_head_key(owner: i64, project: &str) -> String {
    // Matches `coordinator_reports.py`: `_digest(project)` hashes
    // `json.dumps(project, sort_keys=True, separators=(',', ':'), ensure_ascii=False)`.
    let encoded = serde_json::to_string(project).unwrap_or_else(|_| "\"\"".to_owned());
    format!("{owner}:{}", sha256_hex(encoded.as_bytes()))
}

async fn handle_coordination_reports(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let raw_path = match require_path_arg(method, path, query, request_id) {
        Ok(p) => p,
        Err(resp) => return *resp,
    };
    match read_coordinator_reports(routes, owner, &raw_path).await {
        Ok(data) => v4_conditional_read_response(method, headers, &data, request_id),
        Err(err) => project_error_response(method, path, request_id, err),
    }
}

async fn read_coordinator_reports(
    routes: &NativeRoutes,
    owner: i64,
    raw_path: &str,
) -> Result<Value, ProjectRouteError> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() || raw_path.chars().count() > 4096 {
        return Err(ProjectRouteError::BadRequest(
            "Project path is required".to_owned(),
        ));
    }
    let project = normalize_project_path(trimmed);
    let binding = read_coordination_binding(routes, owner, &project).await?;
    let mut result = Map::new();
    result.insert("projectPath".to_owned(), Value::String(project.clone()));
    result.insert(
        "conversationId".to_owned(),
        Value::String(binding.conversation_id.clone()),
    );
    result.insert("bindingRevision".to_owned(), Value::from(binding.revision));
    result.insert("latest".to_owned(), Value::Null);
    result.insert("unread".to_owned(), Value::Bool(false));

    if binding.availability != "available" {
        return Ok(Value::Object(result));
    }

    let mut head_payload = Map::new();
    head_payload.insert(
        "namespace".to_owned(),
        Value::String(REPORT_HEAD_NAMESPACE.to_owned()),
    );
    head_payload.insert(
        "key".to_owned(),
        Value::String(report_head_key(owner, &project)),
    );
    head_payload.insert("user_id".to_owned(), Value::from(owner));
    let raw = routes.query("record.get", head_payload).await?;
    if raw.is_null() {
        return Ok(Value::Object(result));
    }
    let Some(row) = raw.as_object() else {
        return Err(integrity_err("Invalid Coordinator report record").into());
    };
    let Some(version) = row
        .get("version")
        .and_then(Value::as_i64)
        .filter(|v| *v >= 1)
    else {
        return Err(integrity_err("Invalid Coordinator report record").into());
    };
    let _ = version;
    let Some(head) = row.get("value").and_then(Value::as_object) else {
        return Err(integrity_err("Invalid Coordinator report record").into());
    };
    let Some(scope) = head.get("scope").and_then(Value::as_object) else {
        return Err(integrity_err("Invalid Coordinator report record").into());
    };
    if scope.get("owner").and_then(Value::as_i64) != Some(owner)
        || scope.get("projectPath").and_then(Value::as_str) != Some(project.as_str())
    {
        return Err(integrity_err("Invalid Coordinator report record").into());
    }
    let Some(pointer) = head.get("latest").and_then(Value::as_object) else {
        return Err(integrity_err("Invalid Coordinator report record").into());
    };
    let Some(pointer_ordinal) = pointer.get("ordinal").and_then(Value::as_i64) else {
        return Err(integrity_err("Invalid Coordinator report record").into());
    };
    let Some(read_ordinal) = head.get("readOrdinal").and_then(Value::as_i64) else {
        return Err(integrity_err("Invalid Coordinator report record").into());
    };
    if read_ordinal > pointer_ordinal {
        return Err(integrity_err("Invalid Coordinator report record").into());
    }

    // Check scope matches current binding.
    if scope.get("coordinatorId").and_then(Value::as_str) != Some(binding.conversation_id.as_str())
        || scope.get("bindingRevision").and_then(Value::as_i64) != Some(binding.revision)
    {
        return Ok(Value::Object(result));
    }

    let Some(turn_id) = pointer.get("turnId").and_then(Value::as_str) else {
        return Err(integrity_err("Invalid Coordinator report record").into());
    };
    let Some(pointer_kind) = pointer.get("kind").and_then(Value::as_str) else {
        return Err(integrity_err("Invalid Coordinator report record").into());
    };

    let mut turn_payload = Map::new();
    turn_payload.insert(
        "conversation_id".to_owned(),
        Value::String(binding.conversation_id.clone()),
    );
    turn_payload.insert("turn_id".to_owned(), Value::String(turn_id.to_owned()));
    turn_payload.insert("user_id".to_owned(), Value::from(owner));
    let turn_raw = match routes.query("turn.get", turn_payload).await {
        Ok(val) => Some(val),
        Err(err) if err.code == "database_not_found" => None,
        Err(err) => return Err(err.into()),
    };

    // Re-check binding scope (matches Python `self._scope(scope)`).
    let recheck = read_coordination_binding(routes, owner, &project).await?;
    if recheck.availability != "available"
        || recheck.conversation_id != binding.conversation_id
        || recheck.revision != binding.revision
    {
        return Err(ProjectRouteError::Forbidden);
    }

    let Some(turn) = turn_raw.as_ref().and_then(Value::as_object) else {
        return Ok(Value::Object(result));
    };
    let expected_kind = format!("coordinator_report.{pointer_kind}");
    if turn.get("conversationId").and_then(Value::as_str) != Some(binding.conversation_id.as_str())
        || turn.get("actor").and_then(Value::as_str) != Some("assistant")
        || turn.get("ordinal").and_then(Value::as_i64) != Some(pointer_ordinal)
        || turn.get("kind").and_then(Value::as_str) != Some(expected_kind.as_str())
    {
        return Err(integrity_err("Coordinator report message is unavailable").into());
    }

    let projection = turn.get("projection").and_then(Value::as_object);
    let content = projection
        .and_then(|p| p.get("content"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut latest = pointer.clone();
    latest.insert("content".to_owned(), Value::String(content.to_owned()));

    let translated_raw = projection
        .and_then(|p| p.get("translatedContent"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let first_para = translated_raw.split("\n\n").next().unwrap_or("");
    let translated_norm: String = first_para.split_whitespace().collect::<Vec<_>>().join(" ");
    if !translated_norm.is_empty() {
        let clipped = if translated_norm.chars().count() <= REPORT_TRANSLATED_TITLE_MAX {
            translated_norm
        } else {
            let prefix: String = translated_norm
                .chars()
                .take(REPORT_TRANSLATED_TITLE_MAX - 1)
                .collect();
            format!("{prefix}\u{2026}")
        };
        latest.insert("translatedTitle".to_owned(), Value::String(clipped));
    }

    result.insert("latest".to_owned(), Value::Object(latest));
    result.insert(
        "unread".to_owned(),
        Value::Bool(pointer_ordinal > read_ordinal),
    );
    Ok(Value::Object(result))
}

// ── 11. GET /api/v4/project/coordination/messages ────────────────────

fn mailbox_key(owner: i64, project: &str, recipient: &str) -> String {
    // Matches `json.dumps({"owner": owner, "project": project, "recipient": recipient}, sort_keys=True)`.
    let canonical = format!(
        "{{\"owner\": {owner}, \"project\": {}, \"recipient\": {}}}",
        python_ascii_json_string(project),
        python_ascii_json_string(recipient),
    );
    sha256_hex(canonical.as_bytes())
}

fn is_valid_uuid_canonical(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (idx, b) in bytes.iter().enumerate() {
        if matches!(idx, 8 | 13 | 18 | 23) {
            if *b != b'-' {
                return false;
            }
        } else if !matches!(b, b'0'..=b'9' | b'a'..=b'f') {
            return false;
        }
    }
    true
}

fn valid_project_message(msg: &Value) -> bool {
    let Some(m) = msg.as_object() else {
        return false;
    };
    let Some(id) = m.get("id").and_then(Value::as_str) else {
        return false;
    };
    let _ = id;
    if !matches!(
        m.get("state").and_then(Value::as_str),
        Some("submitted" | "acquired" | "delivered" | "rejected" | "deferred" | "superseded")
    ) {
        return false;
    }
    let Some(content) = m.get("content").and_then(Value::as_str) else {
        return false;
    };
    if content.chars().count() > PROJECT_MESSAGES_MAX_CHARS {
        return false;
    }
    if !m.get("sender").is_some_and(Value::is_string)
        || !m.get("revision").and_then(Value::as_i64).is_some()
    {
        return false;
    }
    if !matches!(
        m.get("kind").and_then(Value::as_str),
        Some("reference" | "consult" | "report" | "question" | "assign" | "steer")
    ) {
        return false;
    }
    if let Some(dec) = m.get("decision").filter(|v| !v.is_null()) {
        if !matches!(
            dec.as_str(),
            Some("accept" | "reject" | "defer" | "supersede")
        ) {
            return false;
        }
    }
    true
}

fn valid_message_list(msgs: &[Value]) -> bool {
    let mut seen = HashSet::new();
    for m in msgs {
        if !valid_project_message(m) {
            return false;
        }
        let id = m.get("id").and_then(Value::as_str).unwrap_or("");
        if !seen.insert(id) {
            return false;
        }
    }
    true
}

fn is_void_arrival(val: &Map<String, Value>) -> bool {
    val.len() == 1 && val.get("void").and_then(Value::as_bool) == Some(true)
}

async fn mailbox_get(
    routes: &NativeRoutes,
    key: &str,
) -> Result<(Option<Map<String, Value>>, i64), RouteStorageError> {
    let mut payload = Map::new();
    payload.insert(
        "namespace".to_owned(),
        Value::String(PROJECT_MESSAGES_NAMESPACE.to_owned()),
    );
    payload.insert("key".to_owned(), Value::String(key.to_owned()));
    let raw = routes.query("record.get", payload).await?;
    if raw.is_null() {
        return Ok((None, 0));
    }
    let Some(row) = raw.as_object() else {
        return Err(integrity_err("Invalid project mailbox record"));
    };
    let Some(val) = row.get("value").and_then(Value::as_object) else {
        return Err(integrity_err("Invalid project mailbox record"));
    };
    let version = json_i64(row.get("version"));
    Ok((Some(val.clone()), version))
}

struct MailboxHead {
    messages: Vec<Value>,
    sealed: usize,
    ticket_base: i64,
    tickets: i64,
    voided: Vec<i64>,
}

async fn read_mailbox_head(
    routes: &NativeRoutes,
    mkey: &str,
    expected_binding: &Value,
) -> Result<MailboxHead, RouteStorageError> {
    let (raw_opt, _) = mailbox_get(routes, mkey).await?;
    let val = match raw_opt {
        Some(v) => v,
        None => {
            return Ok(MailboxHead {
                messages: Vec::new(),
                sealed: 0,
                ticket_base: 0,
                tickets: 0,
                voided: Vec::new(),
            });
        }
    };
    if val.get("binding") != Some(expected_binding) {
        return Err(integrity_err("Invalid project mailbox"));
    }

    let (messages, sealed, unlocated, ticket_base, tickets, voided, stalled) =
        if let Some(open_arr) = val.get("open").and_then(Value::as_array) {
            let sealed = val
                .get("sealed")
                .and_then(Value::as_i64)
                .ok_or_else(|| integrity_err("Invalid project mailbox"))?;
            let unlocated = val
                .get("unlocated")
                .and_then(Value::as_i64)
                .ok_or_else(|| integrity_err("Invalid project mailbox"))?;
            let ticket_base = val
                .get("ticketBase")
                .and_then(Value::as_i64)
                .ok_or_else(|| integrity_err("Invalid project mailbox"))?;
            let tickets = val
                .get("tickets")
                .and_then(Value::as_i64)
                .ok_or_else(|| integrity_err("Invalid project mailbox"))?;
            let voided: Option<Vec<i64>> = val
                .get("voided")
                .and_then(Value::as_array)
                .and_then(|arr| arr.iter().map(Value::as_i64).collect());
            let Some(voided) = voided else {
                return Err(integrity_err("Invalid project mailbox"));
            };
            let stalled = match val.get("stalled") {
                None | Some(Value::Null) => None,
                Some(Value::Number(n)) => Some(
                    n.as_i64()
                        .ok_or_else(|| integrity_err("Invalid project mailbox"))?,
                ),
                _ => return Err(integrity_err("Invalid project mailbox")),
            };
            (
                open_arr.clone(),
                sealed,
                unlocated,
                ticket_base,
                tickets,
                voided,
                stalled,
            )
        } else {
            let Some(msgs) = val.get("messages").and_then(Value::as_array) else {
                return Err(integrity_err("Invalid project mailbox"));
            };
            let (sealed, unlocated) = if val.contains_key("sealed") {
                let s = val
                    .get("sealed")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| integrity_err("Invalid project mailbox"))?;
                let u = val
                    .get("unlocated")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| integrity_err("Invalid project mailbox"))?;
                (s, u)
            } else {
                (0i64, msgs.len() as i64)
            };
            let tickets = val.get("tickets").and_then(Value::as_i64).unwrap_or(0);
            let voided: Vec<i64> = match val.get("voided") {
                None => Vec::new(),
                Some(Value::Array(arr)) => arr
                    .iter()
                    .map(|x| {
                        x.as_i64()
                            .ok_or_else(|| integrity_err("Invalid project mailbox"))
                    })
                    .collect::<Result<Vec<_>, _>>()?,
                _ => return Err(integrity_err("Invalid project mailbox")),
            };
            let ticket_base = sealed * PROJECT_MESSAGES_PER_SEGMENT as i64 + msgs.len() as i64
                - tickets
                + voided.len() as i64;
            (
                msgs.clone(),
                sealed,
                unlocated,
                ticket_base,
                tickets,
                voided,
                None,
            )
        };

    if sealed < 0
        || ticket_base < 0
        || tickets < 0
        || messages.len() > PROJECT_MESSAGES_PER_SEGMENT
        || unlocated < 0
        || (unlocated as usize) > messages.len()
        || !valid_message_list(&messages)
    {
        return Err(integrity_err("Invalid project mailbox"));
    }
    if voided.windows(2).any(|w| w[0] >= w[1]) || voided.iter().any(|&t| t < 1 || t > tickets) {
        return Err(integrity_err("Invalid project mailbox"));
    }
    if stalled.is_some_and(|s| s != tickets + 1) {
        return Err(integrity_err("Invalid project mailbox"));
    }
    if sealed * PROJECT_MESSAGES_PER_SEGMENT as i64 + messages.len() as i64
        != ticket_base + tickets - voided.len() as i64
    {
        return Err(integrity_err("Invalid project mailbox"));
    }

    Ok(MailboxHead {
        messages,
        sealed: sealed as usize,
        ticket_base,
        tickets,
        voided,
    })
}

async fn read_mailbox_segment(
    routes: &NativeRoutes,
    mkey: &str,
    expected_binding: &Value,
    number: usize,
) -> Result<Vec<Value>, RouteStorageError> {
    let seg_key = format!("{mkey}:segment:{number}");
    let (raw_opt, _) = mailbox_get(routes, &seg_key).await?;
    let Some(val) = raw_opt else {
        return Err(integrity_err("Invalid project mailbox segment"));
    };
    if val.get("binding") != Some(expected_binding)
        || val.get("segment").and_then(Value::as_i64) != Some(number as i64)
        || !val.get("sourceRevision").and_then(Value::as_i64).is_some()
    {
        return Err(integrity_err("Invalid project mailbox segment"));
    }
    let Some(msgs) = val.get("messages").and_then(Value::as_array) else {
        return Err(integrity_err("Invalid project mailbox segment"));
    };
    if msgs.len() != PROJECT_MESSAGES_PER_SEGMENT || !valid_message_list(msgs) {
        return Err(integrity_err("Invalid project mailbox segment"));
    }
    Ok(msgs.clone())
}

async fn read_mailbox_tail(
    routes: &NativeRoutes,
    mkey: &str,
    head: &MailboxHead,
) -> Result<Vec<Value>, RouteStorageError> {
    let (_, drawn) = mailbox_get(routes, &format!("{mkey}:tickets")).await?;
    let mut rows = Vec::new();
    let mut seen: HashSet<String> = head
        .messages
        .iter()
        .filter_map(|m| m.get("id").and_then(Value::as_str).map(str::to_owned))
        .collect();
    for ticket in (head.tickets + 1)..=drawn {
        let (arrival_opt, _) = mailbox_get(routes, &format!("{mkey}:arrival:{ticket}")).await?;
        let Some(arrival_map) = arrival_opt else {
            continue;
        };
        if is_void_arrival(&arrival_map) {
            continue;
        }
        let val = Value::Object(arrival_map);
        if !valid_project_message(&val) {
            return Err(integrity_err("Invalid project mailbox arrival"));
        }
        let id = val.get("id").and_then(Value::as_str).unwrap_or("");
        if seen.insert(id.to_owned()) {
            rows.push(val);
        }
    }
    Ok(rows)
}

async fn locate_mailbox_message(
    routes: &NativeRoutes,
    mkey: &str,
    expected_binding: &Value,
    head: &MailboxHead,
    tail: &[Value],
    before_id: &str,
) -> Result<Option<usize>, RouteStorageError> {
    let base = head.sealed * PROJECT_MESSAGES_PER_SEGMENT;
    for (idx, m) in head.messages.iter().enumerate() {
        if m.get("id").and_then(Value::as_str) == Some(before_id) {
            return Ok(Some(base + idx));
        }
    }
    if !is_valid_uuid_canonical(before_id) {
        return Ok(None);
    }
    let (loc_opt, _) = mailbox_get(routes, &format!("{mkey}:message:{before_id}")).await?;
    let Some(loc) = loc_opt else {
        return Ok(None);
    };
    if loc.len() != 1 {
        return Err(integrity_err("Invalid project message locator"));
    }
    if let Some(seg_num) = loc.get("segment").and_then(Value::as_i64) {
        if seg_num < 0 {
            return Err(integrity_err("Invalid project message locator"));
        }
        let seg_idx = seg_num as usize;
        if seg_idx < head.sealed {
            let msgs = read_mailbox_segment(routes, mkey, expected_binding, seg_idx).await?;
            for (idx, m) in msgs.iter().enumerate() {
                if m.get("id").and_then(Value::as_str) == Some(before_id) {
                    return Ok(Some(seg_idx * PROJECT_MESSAGES_PER_SEGMENT + idx));
                }
            }
        }
        return Ok(None);
    }
    if let Some(ticket) = loc.get("ticket").and_then(Value::as_i64) {
        if ticket < 1 {
            return Err(integrity_err("Invalid project message locator"));
        }
        if ticket > head.tickets {
            let start = base + head.messages.len();
            for (idx, m) in tail.iter().enumerate() {
                if m.get("id").and_then(Value::as_str) == Some(before_id) {
                    return Ok(Some(start + idx));
                }
            }
            return Ok(None);
        }
        if head.voided.binary_search(&ticket).is_ok() {
            return Ok(None);
        }
        let voided_before = head.voided.partition_point(|&v| v < ticket) as i64;
        let position = head.ticket_base + ticket - 1 - voided_before;
        if position >= 0 && (position as usize) < base {
            let seg_idx = (position as usize) / PROJECT_MESSAGES_PER_SEGMENT;
            let msgs = read_mailbox_segment(routes, mkey, expected_binding, seg_idx).await?;
            for (idx, m) in msgs.iter().enumerate() {
                if m.get("id").and_then(Value::as_str) == Some(before_id) {
                    return Ok(Some(seg_idx * PROJECT_MESSAGES_PER_SEGMENT + idx));
                }
            }
        }
        return Ok(None);
    }
    Err(integrity_err("Invalid project message locator"))
}

async fn handle_coordination_messages(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let raw_path = match require_path_arg(method, path, query, request_id) {
        Ok(p) => p,
        Err(resp) => return *resp,
    };
    let recipient = query_param(query, "conversation_id");
    let before_id = query_param(query, "before_id").unwrap_or_default();

    match read_project_messages(routes, owner, &raw_path, recipient.as_deref(), &before_id).await {
        Ok(data) => v4_conditional_read_response(method, headers, &data, request_id),
        Err(err) => project_error_response(method, path, request_id, err),
    }
}

async fn read_project_messages(
    routes: &NativeRoutes,
    owner: i64,
    raw_path: &str,
    recipient: Option<&str>,
    before_id: &str,
) -> Result<Value, ProjectRouteError> {
    let project = normalize_project_path(raw_path);
    let Some(conv_id) = recipient.filter(|s| !s.is_empty() && s.chars().count() <= 256) else {
        return Err(ProjectRouteError::BadRequest(
            "A bounded conversation ID is required".to_owned(),
        ));
    };
    let settings = match conversation_settings(routes, owner, conv_id).await? {
        Some(s) => s,
        None => {
            return Err(ProjectRouteError::BadRequest(
                "Conversation is unavailable for project communication".to_owned(),
            ));
        }
    };
    if settings
        .get("archived")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || settings
            .get("readOnly")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    {
        return Err(ProjectRouteError::BadRequest(
            "Conversation is unavailable for project communication".to_owned(),
        ));
    }
    let conv_project = normalize_project_path(
        settings
            .get("projectPath")
            .and_then(Value::as_str)
            .unwrap_or(""),
    );
    if conv_project.is_empty() || (!project.is_empty() && conv_project != project) {
        return Err(ProjectRouteError::BadRequest(
            "Conversation is not in the authorized project".to_owned(),
        ));
    }

    let binding = json!({
        "owner": owner,
        "project": project,
        "recipient": conv_id,
    });
    let mkey = mailbox_key(owner, &project, conv_id);
    let head = read_mailbox_head(routes, &mkey, &binding).await?;
    let tail = read_mailbox_tail(routes, &mkey, &head).await?;

    let total = if !before_id.is_empty() {
        match locate_mailbox_message(routes, &mkey, &binding, &head, &tail, before_id).await? {
            Some(pos) => pos,
            None => {
                return Err(ProjectRouteError::BadRequest(
                    "Pagination ID is not in this scoped mailbox".to_owned(),
                ));
            }
        }
    } else {
        head.sealed * PROJECT_MESSAGES_PER_SEGMENT + head.messages.len() + tail.len()
    };

    let start = total.saturating_sub(PROJECT_MESSAGES_PAGE_SIZE);
    let sealed_end = head.sealed * PROJECT_MESSAGES_PER_SEGMENT;
    let mut rows: Vec<Value> = Vec::new();
    let mut pos = start;
    while pos < total.min(sealed_end) {
        let seg_num = pos / PROJECT_MESSAGES_PER_SEGMENT;
        let offset = pos % PROJECT_MESSAGES_PER_SEGMENT;
        let stop = total.min((seg_num + 1) * PROJECT_MESSAGES_PER_SEGMENT);
        let seg_msgs = read_mailbox_segment(routes, &mkey, &binding, seg_num).await?;
        let slice_end = stop - seg_num * PROJECT_MESSAGES_PER_SEGMENT;
        rows.extend_from_slice(&seg_msgs[offset..slice_end]);
        pos = stop;
    }
    if total > sealed_end {
        let combined: Vec<&Value> = head.messages.iter().chain(tail.iter()).collect();
        let slice_start = pos.max(sealed_end) - sealed_end;
        let slice_end = total - sealed_end;
        for item in &combined[slice_start..slice_end] {
            rows.push((*item).clone());
        }
    }

    let next_before_id = if total > rows.len() {
        rows.first()
            .and_then(|r| r.get("id"))
            .cloned()
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    };

    let projected: Vec<Value> = rows
        .iter()
        .filter_map(Value::as_object)
        .map(|row| {
            let mut out = Map::new();
            for field in PROJECT_MESSAGE_VIEW_FIELDS {
                if let Some(val) = row.get(field) {
                    out.insert(field.to_owned(), val.clone());
                }
            }
            let content = row.get("content").and_then(Value::as_str).unwrap_or("");
            let truncated: String = content.chars().take(256).collect();
            out.insert("content".to_owned(), Value::String(truncated));
            Value::Object(out)
        })
        .collect();

    Ok(json!({
        "messages": projected,
        "next_before_id": next_before_id,
    }))
}

// ── 12. GET /api/v4/project/coordination/budget ──────────────────────

fn holder_consumption(holder: &Map<String, Value>) -> (i64, i64, bool) {
    let attempts = holder
        .get("modelAttempts")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut observed = 0i64;
    let mut attempts_complete = true;
    for row in attempts {
        observed += json_i64(row.get("reported_tokens"));
        let phase_ok = matches!(
            row.get("phase").and_then(Value::as_str),
            Some("settled" | "voided")
        );
        let usage_ok = row
            .get("usage_complete")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !phase_ok || !usage_ok {
            attempts_complete = false;
        }
    }
    let summary = holder.get("settledModelUsage").and_then(Value::as_object);
    let summary_tokens = summary.map(|s| json_i64(s.get("tokens"))).unwrap_or(0);
    let summary_requests = summary.map(|s| json_i64(s.get("requests"))).unwrap_or(0);
    let summary_complete = summary
        .and_then(|s| s.get("complete"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    (
        observed + summary_tokens,
        attempts.len() as i64 + summary_requests,
        attempts_complete && summary_complete,
    )
}

async fn load_latest_budget_and_assignments(
    routes: &NativeRoutes,
    owner: i64,
    project: &str,
) -> Result<(Vec<Map<String, Value>>, Vec<Map<String, Value>>), RouteStorageError> {
    let mut head_payload = Map::new();
    head_payload.insert("user_id".to_owned(), Value::from(owner));
    head_payload.insert("project_path".to_owned(), Value::String(project.to_owned()));
    head_payload.insert("collection".to_owned(), Value::String("head".to_owned()));
    head_payload.insert("id".to_owned(), Value::String("root".to_owned()));

    let head_raw = routes.query("project.dispatch.get", head_payload).await?;
    let head_ready = head_raw.as_object().and_then(|row| {
        let val = row.get("value")?.as_object()?;
        if val.get("format").and_then(Value::as_str) != Some(DISPATCH_STORAGE_FORMAT)
            || val.get("owner").and_then(Value::as_i64) != Some(owner)
            || val.get("projectPath").and_then(Value::as_str) != Some(project)
        {
            return None;
        }
        let state = val.get("state")?.as_object()?;
        if state.get("format").and_then(Value::as_str) != Some(DISPATCH_CUTOVER_FORMAT) {
            return None;
        }
        Some(state.clone())
    });

    if let Some(state) = head_ready {
        if state.get("phase").and_then(Value::as_str) == Some("ready") {
            let Some(latest_id) = state
                .get("latestBudgetId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                return Ok((Vec::new(), Vec::new()));
            };
            let latest_id_hash = sha256_hex(latest_id.as_bytes());
            let mut req_payload = Map::new();
            req_payload.insert("user_id".to_owned(), Value::from(owner));
            req_payload.insert("project_path".to_owned(), Value::String(project.to_owned()));
            req_payload.insert(
                "collection".to_owned(),
                Value::String("requests".to_owned()),
            );
            req_payload.insert("id".to_owned(), Value::String(latest_id_hash.clone()));
            let req_raw = routes.query("project.dispatch.get", req_payload).await?;
            let Some(budget) = req_raw
                .as_object()
                .and_then(|r| r.get("value"))
                .and_then(Value::as_object)
                .and_then(|v| v.get("record"))
                .and_then(Value::as_object)
                .cloned()
            else {
                return Err(integrity_err("Invalid dispatch request document"));
            };
            if budget.get("id").and_then(Value::as_str) != Some(latest_id) {
                return Err(integrity_err("Invalid dispatch request document"));
            }

            let prefix = format!("assignments:budget:{latest_id_hash}:");
            let mut assignment_ids: Vec<String> = Vec::new();
            let mut after_key = String::new();
            loop {
                let mut list_payload = Map::new();
                list_payload.insert("user_id".to_owned(), Value::from(owner));
                list_payload.insert("project_path".to_owned(), Value::String(project.to_owned()));
                list_payload.insert("collection".to_owned(), Value::String("indexes".to_owned()));
                list_payload.insert("prefix".to_owned(), Value::String(prefix.clone()));
                list_payload.insert("after_key".to_owned(), Value::String(after_key.clone()));
                list_payload.insert("limit".to_owned(), Value::from(DISPATCH_PAGE_ROWS));
                let page_raw = routes.query("project.dispatch.list", list_payload).await?;
                let Some(entries) = page_raw.as_array() else {
                    return Err(integrity_err("Invalid dispatch page"));
                };
                if entries.is_empty() {
                    break;
                }
                for entry in entries {
                    let Some(k) = entry.get("key").and_then(Value::as_str) else {
                        return Err(integrity_err("Invalid dispatch page cursor"));
                    };
                    if !after_key.is_empty() && k <= after_key.as_str() {
                        return Err(integrity_err("Invalid dispatch page cursor"));
                    }
                    after_key = k.to_owned();
                    if let Some(aid) = entry
                        .get("value")
                        .and_then(Value::as_object)
                        .and_then(|v| v.get("id"))
                        .and_then(Value::as_str)
                    {
                        assignment_ids.push(aid.to_owned());
                    }
                }
                if (entries.len() as i64) < DISPATCH_PAGE_ROWS {
                    break;
                }
            }

            let mut assignments = Vec::new();
            for aid in assignment_ids {
                let mut get_payload = Map::new();
                get_payload.insert("user_id".to_owned(), Value::from(owner));
                get_payload.insert("project_path".to_owned(), Value::String(project.to_owned()));
                get_payload.insert(
                    "collection".to_owned(),
                    Value::String("assignments".to_owned()),
                );
                get_payload.insert("id".to_owned(), Value::String(sha256_hex(aid.as_bytes())));
                let doc_raw = routes.query("project.dispatch.get", get_payload).await?;
                if let Some(rec) = doc_raw
                    .as_object()
                    .and_then(|d| d.get("value"))
                    .and_then(Value::as_object)
                    .and_then(|v| v.get("record"))
                    .and_then(Value::as_object)
                {
                    assignments.push(rec.clone());
                }
            }
            return Ok((vec![budget], assignments));
        }
    }

    // Legacy v1 (or mid-cutover frozen original) fallback.
    let legacy_key = format!("{owner}:{}", sha256_hex(project.as_bytes()));
    let mut legacy_payload = Map::new();
    legacy_payload.insert(
        "namespace".to_owned(),
        Value::String(DISPATCH_LEGACY_NAMESPACE.to_owned()),
    );
    legacy_payload.insert("key".to_owned(), Value::String(legacy_key));
    legacy_payload.insert("user_id".to_owned(), Value::from(owner));
    let raw = routes.query("record.get", legacy_payload).await?;
    if raw.is_null() {
        return Ok((Vec::new(), Vec::new()));
    }
    let Some(val) = raw
        .as_object()
        .and_then(|r| r.get("value"))
        .and_then(Value::as_object)
    else {
        return Err(integrity_err("Invalid dispatch record"));
    };
    let doc = if val.get("format").and_then(Value::as_str) == Some(DISPATCH_CUTOVER_FORMAT) {
        val.get("original").and_then(Value::as_object)
    } else {
        Some(val)
    };
    let Some(doc) = doc else {
        return Ok((Vec::new(), Vec::new()));
    };
    let budgets = doc
        .get("requestBudgets")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_object).cloned().collect())
        .unwrap_or_default();
    let assignments = doc
        .get("assignments")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_object).cloned().collect())
        .unwrap_or_default();
    Ok((budgets, assignments))
}

async fn handle_coordination_budget(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let raw_path = match require_path_arg(method, path, query, request_id) {
        Ok(p) => p,
        Err(resp) => return *resp,
    };
    match read_coordinator_budget(routes, owner, &raw_path).await {
        Ok(data) => v4_conditional_read_response(method, headers, &data, request_id),
        Err(err) => project_error_response(method, path, request_id, err),
    }
}

async fn read_coordinator_budget(
    routes: &NativeRoutes,
    owner: i64,
    raw_path: &str,
) -> Result<Value, ProjectRouteError> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() || raw_path.chars().count() > 4096 {
        return Err(ProjectRouteError::BadRequest(
            "A bounded project path is required".to_owned(),
        ));
    }
    let project = normalize_project_path(trimmed);
    if project.is_empty() {
        return Err(ProjectRouteError::BadRequest(
            "A canonical project is required".to_owned(),
        ));
    }
    let (budgets, assignments) =
        load_latest_budget_and_assignments(routes, owner, &project).await?;
    let binding = read_coordination_binding(routes, owner, &project).await?;

    let latest = budgets
        .iter()
        .filter(|row| {
            row.get("coordinatorId").and_then(Value::as_str)
                == Some(binding.conversation_id.as_str())
                && row.get("bindingRevision").and_then(Value::as_i64) == Some(binding.revision)
        })
        .max_by_key(|row| json_i64(row.get("createdAt")));

    let Some(source) = latest else {
        return Ok(json!({
            "projectPath": project,
            "request": Value::Null,
        }));
    };

    let identity = source.get("id").and_then(Value::as_str).unwrap_or("");
    let (mut tokens, mut requests, mut complete) = holder_consumption(source);
    let mut tools: i64 = source
        .get("accounts")
        .and_then(Value::as_array)
        .map(|accs| accs.iter().map(|a| json_i64(a.get("toolCalls"))).sum())
        .unwrap_or(0);
    let mut active: i64 = 0;

    let mut attempt_cache: HashMap<String, Option<Map<String, Value>>> = HashMap::new();
    for row in &assignments {
        let budget_match = row
            .get("request")
            .and_then(Value::as_object)
            .and_then(|r| r.get("delegation"))
            .and_then(Value::as_object)
            .and_then(|d| d.get("policy"))
            .and_then(Value::as_object)
            .and_then(|p| p.get("requestBudgetId"))
            .and_then(Value::as_str)
            == Some(identity);
        if !budget_match {
            continue;
        }
        let (amount, count, known) = holder_consumption(row);
        tokens += amount;
        requests += count;
        if let Some(counter) = row.get("toolReservations").and_then(Value::as_object) {
            tools += json_i64(counter.get("count"));
        } else {
            let att_len = row
                .get("toolAttempts")
                .and_then(Value::as_array)
                .map(|a| a.len() as i64)
                .unwrap_or(0);
            let folded = row
                .get("settledToolUsage")
                .and_then(Value::as_object)
                .map(|s| json_i64(s.get("calls")))
                .unwrap_or(0);
            tools += att_len + folded;
        }
        complete = complete && known;

        let exec_attempt_id = row
            .get("execution")
            .and_then(Value::as_object)
            .and_then(|e| e.get("attemptId"))
            .and_then(Value::as_str);
        let terminal = if let Some(aid) = exec_attempt_id {
            let attempt = if let Some(cached) = attempt_cache.get(aid) {
                cached.clone()
            } else {
                let mut payload = Map::new();
                payload.insert("attempt_id".to_owned(), Value::String(aid.to_owned()));
                payload.insert("user_id".to_owned(), Value::from(owner));
                let fetched = routes
                    .query("turn.attempt.get", payload)
                    .await
                    .ok()
                    .and_then(|v| v.as_object().cloned());
                attempt_cache.insert(aid.to_owned(), fetched.clone());
                fetched
            };
            attempt.is_some_and(|a| {
                a.get("attemptId").and_then(Value::as_str) == Some(aid)
                    && a.get("status")
                        .and_then(Value::as_str)
                        .is_some_and(|s| TERMINAL_ATTEMPT_STATUSES.contains(&s))
            })
        } else {
            false
        };

        let revoked = row
            .get("grant")
            .and_then(Value::as_object)
            .and_then(|g| g.get("revoked"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let is_coord = row
            .get("request")
            .and_then(Value::as_object)
            .and_then(|r| r.get("profile"))
            .and_then(Value::as_object)
            .and_then(|p| p.get("mode"))
            .and_then(Value::as_str)
            == Some("coordinator");
        if !terminal && !revoked && !is_coord {
            active += 1;
        }
    }

    let source_turn_id = source
        .get("authorizationSource")
        .and_then(Value::as_object)
        .and_then(|a| a.get("turnId"))
        .cloned()
        .unwrap_or(Value::Null);
    let mut view = Map::new();
    view.insert("id".to_owned(), Value::String(identity.to_owned()));
    view.insert(
        "sourceConversationId".to_owned(),
        source.get("coordinatorId").cloned().unwrap_or(Value::Null),
    );
    view.insert("sourceTurnId".to_owned(), source_turn_id);
    view.insert(
        "createdAt".to_owned(),
        source.get("createdAt").cloned().unwrap_or(Value::Null),
    );
    view.insert(
        "usage".to_owned(),
        json!({
            "tokens": tokens,
            "modelRequests": requests,
            "toolCalls": tools,
            "usageComplete": complete,
            "activeWorkers": active,
        }),
    );
    if let Some(pending) = source
        .get("pendingDecision")
        .filter(|v| !v.is_null() && v.as_object().is_none_or(|m| !m.is_empty()))
    {
        view.insert("pendingDecision".to_owned(), pending.clone());
    }

    Ok(json!({
        "projectPath": project,
        "request": Value::Object(view),
    }))
}
