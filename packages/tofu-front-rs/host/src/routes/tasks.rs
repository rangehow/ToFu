//! Native Rust handlers for durable task state, cursor event replay, turn trace,
//! conversation task listings, metadata-only request inspector reads, per-round
//! snapshot payload reads, and raw archive chunk reads
//! (mirrors `routes/api_v1/tasks.py` + `lib/tasks_pkg/{durable_chat_replay,
//! request_inspector,turn_trace,event_log}.py` + `lib/task_replay/task_replay.py`):
//! - `GET` / `HEAD` `/api/v4/tasks/by-conv/{conv_id}`
//! - `GET` / `HEAD` `/api/v4/tasks/conv-wire/{conv_id}`
//! - `GET` / `HEAD` `/api/v4/tasks/{task_id}`
//! - `GET` / `HEAD` `/api/v4/tasks/{task_id}/events`
//! - `GET` / `HEAD` `/api/v4/tasks/{task_id}/trace`
//! - `GET` / `HEAD` `/api/v4/tasks/{task_id}/requests`
//! - `GET` / `HEAD` `/api/v4/tasks/{task_id}/requests/{round_num}`
//! - `GET` / `HEAD` `/api/v4/tasks/{task_id}/raw-archives/{archive_id}/{part}`
//!
//! Current task detail reads the committed projection of an owned native
//! conversation Attempt. Live trace and complex request replay have separate
//! admission paths.
//!
//! Intentionally kept proxied to Python:
//! - `GET /api/v4/tasks` (aggregates 15+ in-process `TaskRuntime` registries)
//! - `GET /api/v4/tasks/{id}/stream` (live SSE replay over `TaskRuntime`)
//! - `GET /api/v4/tasks/{task_id}/proof`
//! - `POST /api/v4/tasks/start`, `POST /api/v4/tasks/{id}/{abort,tool_result}`,
//!   `DELETE /api/v4/tasks/{id}` (process-local task starters & abort signals).

mod conversation_wire;
mod current_attempt;
mod native_trace;
mod round_receipt;

use crate::auth::AuthContext;
use crate::routes::http_client::sse_channel_response;
use crate::routes::{
    parse_json_body, percent_decode_segment, query_param, require_owner_id,
    v4_bad_request, v4_conditional_read_response, v4_forbidden, v4_json_response,
    v4_native_runtime_unavailable, v4_not_found,
    v4_problem, v4_storage_problem, v4_unauthorized, NativeRoutes, RouteStorageError,
};
use crate::{full_body, BoxBody};
use bytes::Bytes;
use http::header::{CACHE_CONTROL, CONTENT_TYPE};
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::sync::{mpsc, Notify};

fn task_stream_notifiers() -> &'static Mutex<HashMap<String, Arc<Notify>>> {
    static MAP: OnceLock<Mutex<HashMap<String, Arc<Notify>>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

fn task_abort_flags() -> &'static Mutex<HashSet<(i64, String)>> {
    static SET: OnceLock<Mutex<HashSet<(i64, String)>>> = OnceLock::new();
    SET.get_or_init(|| Mutex::new(HashSet::new()))
}

pub(crate) fn task_notifier(task_id: &str) -> Arc<Notify> {
    let mut guard = task_stream_notifiers()
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    Arc::clone(
        guard
            .entry(task_id.to_owned())
            .or_insert_with(|| Arc::new(Notify::new())),
    )
}

pub(crate) fn wake_task_stream(task_id: &str) {
    let notifier = {
        let guard = task_stream_notifiers()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        guard.get(task_id).cloned()
    };
    if let Some(n) = notifier {
        n.notify_waiters();
    }
}

pub(crate) fn mark_task_abort_requested(owner: i64, task_id: &str) {
    task_abort_flags()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert((owner, task_id.to_owned()));
    wake_task_stream(task_id);
}

pub(crate) fn is_task_abort_requested(owner: i64, task_id: &str) -> bool {
    task_abort_flags()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .contains(&(owner, task_id.to_owned()))
}

pub(crate) fn clear_task_abort_requested(owner: i64, task_id: &str) {
    task_abort_flags()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .remove(&(owner, task_id.to_owned()));
}

pub(super) const TASK_REPLAY_FORMAT: &str = "tofu.task-replay/v1";
const DURABLE_CHAT_REPLAY_FETCH_LIMIT: i64 = 129;
const TASK_REPLAY_HTTP_PAGE_MAX_EVENTS: usize = 128;
const TASK_REPLAY_HTTP_PAGE_MAX_EVENT_BYTES: usize = 1024 * 1024;
const RECOVERY_RETIRED_STATUS: &str = "interrupted";
const TERMINAL_STATUSES: [&str; 4] = ["done", "error", "aborted", "interrupted"];
const TERMINAL_EVENT_TYPES: [&str; 3] = ["done", "error", "aborted"];
const RESERVED_TASK_SEGMENTS: [&str; 3] = ["start", "by-conv", "conv-wire"];

const PUBLIC_RESULT_METADATA_FIELDS: [&str; 31] = [
    "finishReason",
    "streamState",
    "usage",
    "preset",
    "toolSummary",
    "model",
    "provider_id",
    "routeSnapshot",
    "thinkingDepth",
    "costExperiment",
    "programRuns",
    "toolOrchestrationDecisions",
    "programmaticAdoptionNudges",
    "toolRoundTripNudges",
    "todoState",
    "todoBlocked",
    "waitingOn",
    "apiRounds",
    "compactionUsage",
    "promptAdmission",
    "modifiedFiles",
    "modifiedFileList",
    "flowMode",
    "flowPhase",
    "flowIteration",
    "flowProjection",
    "turnRole",
    "emits",
    "vuMsgId",
    "autopilotRunId",
    "flowStopReason",
];

const TURN_PROJECTION_PUBLIC_FIELDS: [&str; 11] = [
    "usage",
    "apiRounds",
    "todoState",
    "waitingOn",
    "modifiedFiles",
    "modifiedFileList",
    "model",
    "preset",
    "thinkingDepth",
    "provider_id",
    "routeSnapshot",
];

const TRACE_CONTRACT_VERSION: i64 = 1;
const TRACE_MAX_SPANS: usize = 256;
const TRACE_MAX_GAPS: usize = 128;
const TRACE_MAX_STATUS_ENTRIES: usize = 128;
const TRACE_MAX_CLIENT_OBSERVATIONS: usize = 64;
const TRACE_MAX_PERSISTED_BYTES: usize = 96 * 1024;
const TRACE_MAX_COUNTER: i64 = 2_147_483_647;
const TRACE_SOURCES: [&str; 4] = [
    "event-log",
    "live-projection",
    "turn-snapshot",
    "attempt-receipts",
];
const TRACE_PAYLOAD_TYPES: [&str; 22] = [
    "aborted",
    "compaction",
    "compaction_done",
    "done",
    "error",
    "interrupted",
    "memory_prefetch",
    "model_fallback",
    "model_request_complete",
    "model_request_start",
    "phase",
    "retry_reset",
    "round_end",
    "round_start",
    "round_usage",
    "step_complete",
    "step_start",
    "tool_complete",
    "tool_progress",
    "tool_result",
    "tool_start",
    "workspace_admission_wait",
];

const REQUEST_INSPECTOR_PROJECTION: &str = "request-inspector/v1";
const STRUCTURAL_EVENT_TYPES: [&str; 6] = [
    "flow_iteration",
    "messages_snapshot",
    "round_end",
    "round_start",
    "round_usage",
    "tool_wire_projection",
];
const FLOW_EVENT_PREFIXES: [&str; 2] = ["flow_", "endpoint_"];
const DELTA_MARKER: &str = "prefixLen";
const FOLD_CHILD_MERGE_MAX: usize = 32;
const LEGACY_STATE_LABEL_MARKERS: [&str; 3] = ["工具结果后", "最终回复后", "Fallback"];

enum TasksRoute {
    ListTasks,
    StartTask,
    ByConv(String),
    ConvWire(String),
    TaskGet(String),
    TaskEvents(String),
    TaskStream(String),
    TaskAbort(String),
    TaskToolResult(String),
    TaskTrace(String),
    TaskRequests(String),
    TaskRequestPayload {
        task_id: String,
        round_num: String,
    },
    TaskRawArchive {
        task_id: String,
        archive_id: String,
        part: String,
    },
}

fn match_route(path: &str) -> Option<TasksRoute> {
    if path == "/api/v4/tasks" {
        return Some(TasksRoute::ListTasks);
    }
    if path == "/api/v4/tasks/start" {
        return Some(TasksRoute::StartTask);
    }
    if let Some(rest) = path.strip_prefix("/api/v4/tasks/by-conv/") {
        if !rest.is_empty() && !rest.contains('/') {
            let conv_id = percent_decode_segment(rest)?;
            return Some(TasksRoute::ByConv(conv_id));
        }
        return None;
    }
    if let Some(rest) = path.strip_prefix("/api/v4/tasks/conv-wire/") {
        if !rest.is_empty() && !rest.contains('/') {
            let conv_id = percent_decode_segment(rest)?;
            return Some(TasksRoute::ConvWire(conv_id));
        }
        return None;
    }
    let rest = path.strip_prefix("/api/v4/tasks/")?;
    if rest.is_empty() {
        return None;
    }
    let parts: Vec<&str> = rest.split('/').collect();
    match parts.as_slice() {
        [raw_task] => {
            let task_id = percent_decode_segment(raw_task)?;
            if !RESERVED_TASK_SEGMENTS.contains(&task_id.as_str()) {
                return Some(TasksRoute::TaskGet(task_id));
            }
            None
        }
        [raw_task, "events"] => {
            let task_id = percent_decode_segment(raw_task)?;
            if !RESERVED_TASK_SEGMENTS.contains(&task_id.as_str()) {
                return Some(TasksRoute::TaskEvents(task_id));
            }
            None
        }
        [raw_task, "stream"] => {
            let task_id = percent_decode_segment(raw_task)?;
            if !RESERVED_TASK_SEGMENTS.contains(&task_id.as_str()) {
                return Some(TasksRoute::TaskStream(task_id));
            }
            None
        }
        [raw_task, "abort"] => {
            let task_id = percent_decode_segment(raw_task)?;
            if !RESERVED_TASK_SEGMENTS.contains(&task_id.as_str()) {
                return Some(TasksRoute::TaskAbort(task_id));
            }
            None
        }
        [raw_task, "tool_result"] => {
            let task_id = percent_decode_segment(raw_task)?;
            if !RESERVED_TASK_SEGMENTS.contains(&task_id.as_str()) {
                return Some(TasksRoute::TaskToolResult(task_id));
            }
            None
        }
        [raw_task, "trace"] => {
            let task_id = percent_decode_segment(raw_task)?;
            if !RESERVED_TASK_SEGMENTS.contains(&task_id.as_str()) {
                return Some(TasksRoute::TaskTrace(task_id));
            }
            None
        }
        [raw_task, "requests"] => {
            let task_id = percent_decode_segment(raw_task)?;
            if !RESERVED_TASK_SEGMENTS.contains(&task_id.as_str()) {
                return Some(TasksRoute::TaskRequests(task_id));
            }
            None
        }
        [raw_task, "requests", raw_round] if !raw_round.is_empty() => {
            let task_id = percent_decode_segment(raw_task)?;
            let round_num = percent_decode_segment(raw_round)?;
            if !RESERVED_TASK_SEGMENTS.contains(&task_id.as_str()) {
                return Some(TasksRoute::TaskRequestPayload { task_id, round_num });
            }
            None
        }
        [raw_task, "raw-archives", raw_archive, raw_part]
            if !raw_archive.is_empty() && !raw_part.is_empty() =>
        {
            let task_id = percent_decode_segment(raw_task)?;
            let archive_id = percent_decode_segment(raw_archive)?;
            let part = percent_decode_segment(raw_part)?;
            if !RESERVED_TASK_SEGMENTS.contains(&task_id.as_str()) {
                return Some(TasksRoute::TaskRawArchive {
                    task_id,
                    archive_id,
                    part,
                });
            }
            None
        }
        _ => None,
    }
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    match match_route(path) {
        Some(TasksRoute::StartTask | TasksRoute::TaskAbort(_) | TasksRoute::TaskToolResult(_)) => {
            *method == Method::POST
        }
        Some(TasksRoute::TaskGet(_)) => *method == Method::DELETE,
        _ => false,
    }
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
    match match_route(path)? {
        TasksRoute::StartTask => {
            if *method != Method::POST {
                return None;
            }
            let Some(owner_id) = require_owner_id(principal) else {
                return Some(v4_unauthorized(method, path, request_id));
            };
            let parsed = match parse_json_body(body, headers, false, false, None) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            if let Some(execution) = routes.task_execution() {
                let body_value = Value::Object(parsed.clone());
                return Some(match execution.start_task(owner_id, &body_value) {
                    Ok(data) => v4_json_response(method, StatusCode::OK, &data, request_id),
                    Err(error) => v4_problem(
                        method,
                        error.status,
                        &error.code,
                        &error.title,
                        &error.detail,
                        path,
                        request_id,
                    ),
                });
            }
            let kind = parsed
                .get("kind")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if kind.is_empty() {
                return Some(v4_bad_request(method, "kind is required", path, request_id));
            }
            let input_field = match kind {
                "longform-report" | "slides-deck" => "topic",
                "research" | "research-action" => "direction",
                _ => {
                    return Some(v4_bad_request(
                        method,
                        &format!(
                            "unknown task kind '{kind}' — startable kinds: ['longform-report', 'research', 'research-action', 'slides-deck']"
                        ),
                        path,
                        request_id,
                    ));
                }
            };
            let val_ok = parsed
                .get(input_field)
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
            if !val_ok {
                return Some(v4_bad_request(
                    method,
                    &format!(
                        "'{input_field}' is required and must be a non-empty string for kind='{kind}'"
                    ),
                    path,
                    request_id,
                ));
            }
            Some(v4_native_runtime_unavailable(
                method,
                "Resident task execution host is unavailable.",
                path,
                request_id,
            ))
        }
        TasksRoute::ListTasks => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            let Some(owner_id) = require_owner_id(principal) else {
                return Some(v4_unauthorized(method, path, request_id));
            };
            let mut rows = routes
                .task_execution()
                .map(|port| port.snapshot_tasks(owner_id))
                .and_then(|value| value.as_array().cloned())
                .unwrap_or_default();
            let kind = query_param(query, "kind").unwrap_or_default();
            let status = query_param(query, "status").unwrap_or_default();
            if !kind.is_empty() {
                rows.retain(|row| row.get("kind").and_then(Value::as_str) == Some(kind.as_str()));
            }
            if !status.is_empty() {
                rows.retain(|row| {
                    row.get("status").and_then(Value::as_str) == Some(status.as_str())
                });
            }
            let total = rows.len();
            let limit = query_param(query, "limit")
                .and_then(|value| value.trim().parse::<usize>().ok())
                .unwrap_or(50)
                .clamp(1, 500);
            rows.truncate(limit);
            Some(v4_conditional_read_response(
                method,
                headers,
                &json!({ "tasks": rows, "total": total }),
                request_id,
            ))
        }
        TasksRoute::ByConv(conv_id) => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            let decoded_path = format!("/api/v4/tasks/by-conv/{conv_id}");
            handle_by_conv(
                routes,
                method,
                &decoded_path,
                &conv_id,
                query,
                headers,
                principal,
                request_id,
            )
            .await
        }
        TasksRoute::ConvWire(conv_id) => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            let decoded_path = format!("/api/v4/tasks/conv-wire/{conv_id}");
            handle_conv_wire(
                routes,
                method,
                &decoded_path,
                &conv_id,
                headers,
                principal,
                request_id,
            )
            .await
        }
        TasksRoute::TaskGet(task_id) => match *method {
            Method::GET | Method::HEAD => {
                let decoded_path = format!("/api/v4/tasks/{task_id}");
                handle_get_task(
                    routes,
                    method,
                    &decoded_path,
                    &task_id,
                    query,
                    headers,
                    principal,
                    request_id,
                )
                .await
            }
            Method::DELETE => {
                let Some(ctx) = principal else {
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
                let Some(owner_id) = require_owner_id(principal) else {
                    return Some(v4_unauthorized(method, path, request_id));
                };
                let Some(execution) = routes.task_execution() else {
                    return Some(v4_not_found(method, "Task not found", path, request_id));
                };
                Some(match execution.remove_task(owner_id, &task_id) {
                    Ok(data) => v4_json_response(method, StatusCode::OK, &data, request_id),
                    Err(error) => v4_problem(
                        method,
                        error.status,
                        &error.code,
                        &error.title,
                        &error.detail,
                        path,
                        request_id,
                    ),
                })
            }
            _ => None,
        },
        TasksRoute::TaskEvents(task_id) => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            let decoded_path = format!("/api/v4/tasks/{task_id}/events");
            handle_task_events(
                routes,
                method,
                &decoded_path,
                &task_id,
                query,
                headers,
                principal,
                request_id,
            )
            .await
        }
        TasksRoute::TaskStream(task_id) => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            let decoded_path = format!("/api/v4/tasks/{task_id}/stream");
            handle_task_stream(
                routes,
                method,
                &decoded_path,
                &task_id,
                query,
                principal,
                request_id,
            )
            .await
        }
        TasksRoute::TaskAbort(task_id) => {
            if *method != Method::POST {
                return None;
            }
            if let Some(attempt_id) = tofu_contracts::conversation_task_read::attempt_id(&task_id) {
                let Some(owner) = require_owner_id(principal) else {
                    return Some(v4_unauthorized(method, path, request_id));
                };
                return Some(super::conversations_ext::abort_attempt(
                    routes,
                    owner,
                    attempt_id,
                    method,
                    path,
                    request_id,
                    super::conversations_ext::AttemptAbortView::Task(&task_id),
                ).await);
            }
            if let Some(execution) = routes.task_execution() {
                let Some(owner_id) = require_owner_id(principal) else {
                    return Some(v4_unauthorized(method, path, request_id));
                };
                match execution.abort_task(owner_id, &task_id) {
                    Ok(data) => {
                        return Some(v4_json_response(method, StatusCode::OK, &data, request_id))
                    }
                    Err(error) if error.status == StatusCode::NOT_FOUND => {}
                    Err(error) => {
                        return Some(v4_problem(
                            method,
                            error.status,
                            &error.code,
                            &error.title,
                            &error.detail,
                            path,
                            request_id,
                        ))
                    }
                }
            }
            handle_task_abort(routes, method, path, &task_id, principal, request_id).await
        }
        TasksRoute::TaskToolResult(task_id) => {
            if *method != Method::POST {
                return None;
            }
            let Some(owner_id) = require_owner_id(principal) else {
                return Some(v4_unauthorized(method, path, request_id));
            };
            let Some(execution) = routes.task_execution() else {
                return Some(v4_not_found(method, "Task not found", path, request_id));
            };
            let body = match parse_json_body(
                body, headers, true, false, Some(&["call_id", "content", "is_error"]),
            ) {
                Ok(body) => Value::Object(body),
                Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
            };
            let execution = Arc::clone(execution);
            let answered = tokio::task::spawn_blocking(move || {
                execution.answer_client_tool(owner_id, &task_id, &body)
            }).await;
            Some(match answered {
                Ok(Ok(data)) => v4_json_response(method, StatusCode::OK, &data, request_id),
                Ok(Err(error)) => v4_problem(
                    method, error.status, &error.code, &error.title, &error.detail, path, request_id,
                ),
                Err(_) => crate::routes::v4_internal_error(method, "Client tool result delivery failed", path, request_id),
            })
        }
        TasksRoute::TaskTrace(task_id) => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            let decoded_path = format!("/api/v4/tasks/{task_id}/trace");
            handle_task_trace(
                routes,
                method,
                &decoded_path,
                &task_id,
                headers,
                principal,
                request_id,
            )
            .await
        }
        TasksRoute::TaskRequests(task_id) => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            let decoded_path = format!("/api/v4/tasks/{task_id}/requests");
            Some(
                handle_task_requests(
                    routes,
                    method,
                    &decoded_path,
                    &task_id,
                    headers,
                    principal,
                    request_id,
                )
                .await,
            )
        }
        TasksRoute::TaskRequestPayload { task_id, round_num } => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            handle_task_request_payload(
                routes, method, path, &task_id, &round_num, query, headers, principal, request_id,
            )
            .await
        }
        TasksRoute::TaskRawArchive {
            task_id,
            archive_id,
            part,
        } => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            handle_task_raw_archive(
                routes,
                method,
                path,
                &task_id,
                &archive_id,
                &part,
                query,
                headers,
                principal,
                request_id,
            )
            .await
        }
    }
}

// ── Shared durable task helpers ──────────────────────────────────────

fn parse_task_read_view(query: Option<&str>) -> Result<bool, &'static str> {
    let mut values = Vec::new();
    if let Some(q) = query {
        for (k, v) in url::form_urlencoded::parse(q.as_bytes()) {
            if k == "view" {
                values.push(v.into_owned());
            }
        }
    }
    if values.len() > 1 {
        return Err("view must be current or durable");
    }
    if let Some(first) = values.first() {
        match first.as_str() {
            "current" => return Ok(false),
            "durable" => return Ok(true),
            _ => return Err("view must be current or durable"),
        }
    }
    Ok(false)
}

fn nonneg_i64(val: Option<&Value>) -> i64 {
    match val {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(0)
            .max(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0).max(0),
        _ => 0,
    }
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

fn json_object(val: Option<&Value>) -> Map<String, Value> {
    match val {
        Some(Value::Object(map)) => map.clone(),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Map::new();
            }
            serde_json::from_str::<Value>(trimmed)
                .ok()
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default()
        }
        _ => Map::new(),
    }
}

fn is_complete_error_envelope(obj: &Map<String, Value>) -> bool {
    let str_fields = [
        "kind", "severity", "message", "hint", "detail", "model", "context", "source", "raw",
    ];
    if !str_fields
        .iter()
        .all(|f| obj.get(*f).is_some_and(Value::is_string))
    {
        return false;
    }
    if !obj.get("retryable").is_some_and(Value::is_boolean) {
        return false;
    }
    if !matches!(
        obj.get("severity").and_then(Value::as_str),
        Some("warning" | "error")
    ) {
        return false;
    }
    obj.get("message")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty())
}

fn make_generic_error_envelope(raw_text: &str) -> Value {
    let detail: String = raw_text.chars().take(200).collect();
    let raw: String = raw_text.chars().take(300).collect();
    json!({
        "kind": "generic",
        "severity": "error",
        "retryable": false,
        "message": "⚠️ 模型调用失败\nLLM call failed",
        "hint": "解决办法 / How to fix:\n• 展开下方错误详情查看原始原因。\n• 若反复出现，请查看服务器日志（logs/error.log）定位根因；若确认是 Key/配额问题，再前往 「设置 → Keys / Providers」 处理。\n\n• Expand the error detail below for the underlying cause.\n• If it recurs, check the server logs (logs/error.log) for the root cause; only if it proves to be a key/quota problem, go to \"Settings → Keys / Providers\".",
        "detail": detail,
        "model": "",
        "context": "",
        "source": "",
        "raw": raw,
        "titleKey": "err.k.generic.title",
        "hintKey": "err.k.generic.hint",
    })
}

/// Deserialize `task_results.error` matching `lib/error_envelope/_serde.py:from_json`.
/// Returns `Err(())` only if an incomplete typed JSON dict requires Python's
/// full multi-kind title table to normalize.
fn parse_error_envelope(val: Option<&Value>) -> Result<Option<Value>, ()> {
    let Some(v) = val else {
        return Ok(None);
    };
    match v {
        Value::Null => Ok(None),
        Value::Object(obj) => {
            if is_complete_error_envelope(obj) {
                Ok(Some(Value::Object(obj.clone())))
            } else {
                Err(())
            }
        }
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            if trimmed.starts_with('{') {
                if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(trimmed) {
                    if obj.contains_key("kind") {
                        return if is_complete_error_envelope(&obj) {
                            Ok(Some(Value::Object(obj)))
                        } else {
                            Err(())
                        };
                    }
                    return Ok(Some(make_generic_error_envelope(trimmed)));
                }
            }
            Ok(Some(make_generic_error_envelope(trimmed)))
        }
        other => Ok(Some(make_generic_error_envelope(&other.to_string()))),
    }
}

const CONVERSATION_TASK_KIND: &str = "conversation-attempt";

async fn has_active_worker_for_task(routes: &NativeRoutes, owner: i64, task_id: &str) -> bool {
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner));
    payload.insert("task_kinds".to_owned(), json!([CONVERSATION_TASK_KIND]));
    let Ok(Value::Array(rows)) = routes.query("worker_job.active.list", payload).await else {
        return false;
    };
    rows.iter()
        .any(|row| row.get("taskId").and_then(Value::as_str) == Some(task_id))
}

pub(super) async fn owned_task_replay_record(
    routes: &NativeRoutes,
    task_id: &str,
    owner: i64,
    include_terminal_payload: bool,
    include_metadata: bool,
) -> Result<Option<(Map<String, Value>, i64)>, RouteStorageError> {
    if task_id.is_empty() {
        return Ok(None);
    }
    let mut payload = Map::new();
    payload.insert("key".to_owned(), Value::String(task_id.to_owned()));
    payload.insert("user_id".to_owned(), Value::from(owner));
    payload.insert(
        "include_terminal_payload".to_owned(),
        Value::Bool(include_terminal_payload),
    );
    payload.insert("include_metadata".to_owned(), Value::Bool(include_metadata));
    let raw = routes.query("task_results.replay_get", payload).await?;
    let Some(obj) = raw.as_object() else {
        return Ok(None);
    };
    let updated_at_ms = nonneg_i64(obj.get("updated_at_ms"));
    Ok(Some((obj.clone(), updated_at_ms)))
}

async fn read_event_bounds(
    routes: &NativeRoutes,
    task_id: &str,
) -> Result<(i64, i64, i64), RouteStorageError> {
    if task_id.is_empty() {
        return Ok((0, 0, 0));
    }
    let mut payload = Map::new();
    payload.insert("task_id".to_owned(), Value::String(task_id.to_owned()));
    let raw = routes.query("event.bounds", payload).await?;
    Ok(event_bounds(&raw))
}

fn event_bounds(raw: &Value) -> (i64, i64, i64) {
    let obj = raw.as_object();
    let retained_count = obj
        .map(|m| nonneg_i64(m.get("retained_count")))
        .unwrap_or(0);
    if retained_count == 0 {
        return (0, 0, 0);
    }
    let base_cursor = obj.map(|m| nonneg_i64(m.get("base_cursor"))).unwrap_or(0);
    let next_cursor = obj
        .map(|m| nonneg_i64(m.get("next_cursor")))
        .unwrap_or(0)
        .max(base_cursor + 1);
    (retained_count, base_cursor, next_cursor)
}

#[derive(Clone)]
struct DurableSnapshot {
    task_id: String,
    user_id: i64,
    status: String,
    conv_id: String,
    content: String,
    thinking: String,
    error: Option<Value>,
    metadata: Map<String, Value>,
    created_at_ms: i64,
    updated_at_ms: i64,
    completed_at_ms: i64,
    retained_count: i64,
    base_cursor: i64,
    next_cursor: i64,
}

impl DurableSnapshot {
    fn is_terminal(&self) -> bool {
        TERMINAL_STATUSES.contains(&self.status.as_str())
    }

    fn from_record(
        task_id: &str,
        owner: i64,
        record: &Map<String, Value>,
        record_updated_at_ms: i64,
        bounds: (i64, i64, i64),
    ) -> Result<Self, ()> {
        let metadata = json_object(record.get("metadata"));
        let status = record
            .get("status")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("running")
            .to_ascii_lowercase();
        let created_at_ms = nonneg_i64(record.get("created_at"));
        let completed_at_ms = nonneg_i64(record.get("completed_at"));
        let updated_at_ms = if record_updated_at_ms > 0 {
            record_updated_at_ms
        } else if completed_at_ms > 0 {
            completed_at_ms
        } else {
            created_at_ms
        };
        let error = parse_error_envelope(record.get("error"))?;
        Ok(Self {
            task_id: task_id.to_owned(),
            user_id: owner,
            status,
            conv_id: record
                .get("conv_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            content: record
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            thinking: record
                .get("thinking")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            error,
            metadata,
            created_at_ms,
            updated_at_ms,
            completed_at_ms,
            retained_count: bounds.0,
            base_cursor: bounds.1,
            next_cursor: bounds.2,
        })
    }

    fn public_task_json(&self) -> Value {
        let created_at = if self.created_at_ms != 0 {
            (self.created_at_ms as f64) / 1000.0
        } else {
            0.0
        };
        let updated_at = if self.updated_at_ms != 0 {
            (self.updated_at_ms as f64) / 1000.0
        } else {
            created_at
        };
        let finished_at = if self.is_terminal() && self.completed_at_ms != 0 {
            json!((self.completed_at_ms as f64) / 1000.0)
        } else {
            Value::Null
        };
        let meta = if !self.conv_id.is_empty() {
            json!({"convId": self.conv_id})
        } else {
            json!({})
        };

        let mut task = Map::new();
        task.insert("id".to_owned(), Value::String(self.task_id.clone()));
        task.insert("kind".to_owned(), Value::String("chat".to_owned()));
        task.insert("status".to_owned(), Value::String(self.status.clone()));
        task.insert("convId".to_owned(), Value::String(self.conv_id.clone()));
        task.insert("content".to_owned(), Value::String(self.content.clone()));
        task.insert("thinking".to_owned(), Value::String(self.thinking.clone()));
        task.insert(
            "error".to_owned(),
            self.error.clone().unwrap_or(Value::Null),
        );
        task.insert("created_at".to_owned(), json!(created_at));
        task.insert("updated_at".to_owned(), json!(updated_at));
        task.insert("finished_at".to_owned(), finished_at);
        task.insert(
            "event_replay".to_owned(),
            json!({
                "retained_count": self.retained_count,
                "base_cursor": self.base_cursor,
                "next_cursor": self.next_cursor,
            }),
        );
        task.insert("meta".to_owned(), meta);
        for field in PUBLIC_RESULT_METADATA_FIELDS {
            if let Some(val) = self.metadata.get(field) {
                task.insert(field.to_owned(), val.clone());
            }
        }
        task.insert("readSource".to_owned(), Value::String("durable".to_owned()));
        Value::Object(task)
    }
}

async fn bound_attempt(
    routes: &NativeRoutes,
    snapshot: &DurableSnapshot,
    metadata: &Map<String, Value>,
) -> Option<Map<String, Value>> {
    if snapshot.is_terminal() && snapshot.status != RECOVERY_RETIRED_STATUS {
        return None;
    }
    if snapshot.conv_id.is_empty() {
        return None;
    }
    let turn_id = metadata
        .get("turnId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    let attempt_id = metadata
        .get("attemptId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    let mut payload = Map::new();
    payload.insert(
        "attempt_id".to_owned(),
        Value::String(attempt_id.to_owned()),
    );
    payload.insert("user_id".to_owned(), Value::from(snapshot.user_id));
    let Ok(val) = routes.query("turn.attempt.get", payload).await else {
        return None;
    };
    let attempt = val.as_object()?;
    let st = attempt.get("status").and_then(Value::as_str)?;
    let status_ok = if snapshot.is_terminal() {
        st == snapshot.status
    } else {
        matches!(st, "pending" | "running")
    };
    if attempt.get("taskId").and_then(Value::as_str) != Some(snapshot.task_id.as_str())
        || attempt.get("turnId").and_then(Value::as_str) != Some(turn_id)
        || attempt.get("conversationId").and_then(Value::as_str) != Some(snapshot.conv_id.as_str())
        || !status_ok
    {
        return None;
    }
    Some(attempt.clone())
}

async fn apply_turn_projection(
    routes: &NativeRoutes,
    mut snapshot: DurableSnapshot,
) -> DurableSnapshot {
    let Some(attempt) = bound_attempt(routes, &snapshot, &snapshot.metadata).await else {
        return snapshot;
    };
    let Some(turn_id) = attempt.get("turnId").and_then(Value::as_str) else {
        return snapshot;
    };
    let Some(attempt_id) = attempt.get("attemptId").and_then(Value::as_str) else {
        return snapshot;
    };
    let mut turn_payload = Map::new();
    turn_payload.insert(
        "conversation_id".to_owned(),
        Value::String(snapshot.conv_id.clone()),
    );
    turn_payload.insert("turn_id".to_owned(), Value::String(turn_id.to_owned()));
    turn_payload.insert("user_id".to_owned(), Value::from(snapshot.user_id));
    let Ok(turn_val) = routes.query("turn.get", turn_payload).await else {
        return snapshot;
    };
    let Some(turn) = turn_val.as_object() else {
        return snapshot;
    };
    if turn.get("currentAttemptId").and_then(Value::as_str) != Some(attempt_id) {
        return snapshot;
    }
    let projection = turn.get("projection").and_then(Value::as_object);
    if let Some(proj) = projection {
        for field in TURN_PROJECTION_PUBLIC_FIELDS {
            if let Some(val) = proj.get(field) {
                snapshot.metadata.insert(field.to_owned(), val.clone());
            }
        }
        snapshot.content = proj
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        snapshot.thinking = proj
            .get("thinking")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
    } else {
        snapshot.content.clear();
        snapshot.thinking.clear();
    }
    if let Some(st) = attempt.get("status").and_then(Value::as_str) {
        snapshot.status = st.to_owned();
    }
    let turn_updated_at_ms = nonneg_i64(turn.get("updatedAt"));
    snapshot.updated_at_ms = snapshot.updated_at_ms.max(turn_updated_at_ms);
    snapshot
}

// ── 1. GET /api/v4/tasks/by-conv/{conv_id} ───────────────────────────

#[allow(clippy::too_many_arguments)]
async fn handle_conv_wire(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    conv_id: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let mut conv_payload = Map::new();
    conv_payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
    conv_payload.insert("user_id".to_owned(), Value::from(owner));
    conv_payload.insert("derive_messages".to_owned(), Value::Bool(false));
    match routes.query("conversation.get", conv_payload).await {
        Ok(Value::Null) => {
            return Some(v4_not_found(
                method,
                "Conversation not found",
                path,
                request_id,
            ));
        }
        Ok(Value::Object(_)) => {}
        Ok(_) => {
            return Some(v4_not_found(
                method,
                "Conversation not found",
                path,
                request_id,
            ));
        }
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    }
    let page = read_conversation_task_page(routes, owner, conv_id, 100, None).await;
    let wire = conversation_wire::project(routes, owner, conv_id, &page).await;
    Some(v4_conditional_read_response(method, headers, &wire, request_id))
}

#[allow(clippy::too_many_arguments)]
async fn handle_by_conv(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    conv_id: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };

    let mut conv_payload = Map::new();
    conv_payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
    conv_payload.insert("user_id".to_owned(), Value::from(owner));
    conv_payload.insert("derive_messages".to_owned(), Value::Bool(false));
    match routes.query("conversation.get", conv_payload).await {
        Ok(Value::Null) => {
            return Some(v4_not_found(
                method,
                "Conversation not found",
                path,
                request_id,
            ));
        }
        Ok(Value::Object(_)) => {}
        Ok(_) => {
            return Some(v4_not_found(
                method,
                "Conversation not found",
                path,
                request_id,
            ));
        }
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    }

    let limit = query_param(query, "limit")
        .filter(|s| !s.is_empty())
        .and_then(|s| s.trim().parse::<i64>().ok())
        .unwrap_or(30)
        .clamp(1, 100);

    let before: Option<i64> = match query_param(query, "before").filter(|s| !s.is_empty()) {
        None => None,
        Some(raw) => match raw.trim().parse::<i64>() {
            Ok(v) => Some(v.max(0)),
            Err(_) => {
                return Some(v4_bad_request(
                    method,
                    "before must be an integer ms cursor",
                    path,
                    request_id,
                ));
            }
        },
    };

    let page = read_conversation_task_page(routes, owner, conv_id, limit, before).await;
    Some(v4_conditional_read_response(method, headers, &page, request_id))
}

async fn read_conversation_task_page(
    routes: &NativeRoutes,
    owner: i64,
    conv_id: &str,
    limit: i64,
    before: Option<i64>,
) -> Value {
    let mut rows: HashMap<String, Map<String, Value>> = HashMap::new();
    let mut persisted_ids: HashSet<String> = HashSet::new();
    let mut read_error = false;
    let mut durable_has_more = false;

    let mut trace_payload = Map::new();
    trace_payload.insert(
        "conversation_id".to_owned(),
        Value::String(conv_id.to_owned()),
    );
    trace_payload.insert("user_id".to_owned(), Value::from(owner));
    trace_payload.insert("limit".to_owned(), Value::from(limit));
    trace_payload.insert("include_request_counts".to_owned(), Value::Bool(true));
    if let Some(cursor_ms) = before {
        trace_payload.insert("before_created_at".to_owned(), Value::from(cursor_ms));
    }
    match routes.query("turn.timing_trace.list", trace_payload).await {
        Ok(val) => {
            if let Some(obj) = val.as_object() {
                durable_has_more = obj
                    .get("has_more")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if let Some(records) = obj.get("records").and_then(Value::as_array) {
                    for rec in records {
                        let Some(rec_obj) = rec.as_object() else {
                            continue;
                        };
                        let tid = rec_obj.get("task_id").and_then(Value::as_str).unwrap_or("");
                        if tid.is_empty() || rows.contains_key(tid) {
                            continue;
                        }
                        let mut item = Map::new();
                        item.insert("taskId".to_owned(), Value::String(tid.to_owned()));
                        item.insert(
                            "status".to_owned(),
                            Value::String(
                                rec_obj
                                    .get("status")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_owned(),
                            ),
                        );
                        item.insert(
                            "createdAt".to_owned(),
                            Value::from(json_i64(rec_obj.get("created_at"))),
                        );
                        item.insert(
                            "completedAt".to_owned(),
                            rec_obj.get("settled_at").cloned().unwrap_or(Value::Null),
                        );
                        item.insert(
                            "turnId".to_owned(),
                            Value::String(
                                rec_obj
                                    .get("turn_id")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_owned(),
                            ),
                        );
                        item.insert(
                            "live".to_owned(),
                            Value::Bool(rec_obj.get("status").and_then(Value::as_str) == Some("running")),
                        );
                        if let Some(count) = rec_obj.get("request_count").and_then(Value::as_u64) {
                            item.insert("requestCount".to_owned(), Value::from(count));
                        }
                        rows.insert(tid.to_owned(), item);
                        persisted_ids.insert(tid.to_owned());
                    }
                }
            }
        }
        Err(_) => {
            read_error = true;
        }
    }

    let fetch_limit = (limit * 4).max(limit + 1).clamp(60, 1000);
    let mut legacy_has_more = false;
    let mut summary_payload = Map::new();
    summary_payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
    summary_payload.insert("limit".to_owned(), Value::from(fetch_limit));
    summary_payload.insert("user_id".to_owned(), Value::from(owner));
    summary_payload.insert("scan_limit".to_owned(), Value::from(10_000));
    summary_payload.insert(
        "order_by".to_owned(),
        Value::String("created_at_desc".to_owned()),
    );
    match routes
        .query("task_results.summary_list", summary_payload)
        .await
    {
        Ok(val) => {
            if let Some(records) = val
                .as_object()
                .and_then(|o| o.get("records"))
                .and_then(Value::as_array)
            {
                legacy_has_more = val["capped"] == true || (records.len() as i64) >= fetch_limit;
                for row in records {
                    let Some(row_obj) = row.as_object() else {
                        continue;
                    };
                    let Some(tid) = row_obj.get("key").and_then(Value::as_str) else {
                        continue;
                    };
                    if rows.contains_key(tid) {
                        continue;
                    }
                    let created_at = json_i64(row_obj.get("created_at"));
                    if let Some(b) = before {
                        if created_at >= b {
                            continue;
                        }
                    }
                    let mut item = Map::new();
                    item.insert("taskId".to_owned(), Value::String(tid.to_owned()));
                    item.insert(
                        "status".to_owned(),
                        Value::String(
                            row_obj
                                .get("status")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned(),
                        ),
                    );
                    item.insert("createdAt".to_owned(), Value::from(created_at));
                    item.insert(
                        "completedAt".to_owned(),
                        row_obj.get("completed_at").cloned().unwrap_or(Value::Null),
                    );
                    item.insert("live".to_owned(), Value::Bool(false));
                    rows.insert(tid.to_owned(), item);
                    persisted_ids.insert(tid.to_owned());
                }
            }
        }
        Err(_) => {
            read_error = true;
        }
    }

    let mut tasks: Vec<Map<String, Value>> = rows.into_values().collect();
    tasks.sort_by(|a, b| {
        let ca = json_i64(a.get("createdAt"));
        let cb = json_i64(b.get("createdAt"));
        cb.cmp(&ca)
    });
    tasks.truncate(limit as usize);

    let parent_ids: BTreeSet<String> = tasks
        .iter()
        .filter_map(|t| t.get("taskId").and_then(Value::as_str).map(str::to_owned))
        .collect();

    if !parent_ids.is_empty() {
        let mut ev_payload = Map::from_iter([
            ("conversation_id".to_owned(), json!(conv_id)),
            ("user_id".to_owned(), json!(owner)),
        ]);
        ev_payload.insert(
            "task_ids".to_owned(),
            Value::Array(parent_ids.iter().cloned().map(Value::String).collect()),
        );
        match routes.query("event.inspector_summary", ev_payload).await {
            Ok(summary_val) => {
                let records = summary_val
                    .as_object()
                    .and_then(|o| o.get("records"))
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let parent_created: HashMap<String, i64> = tasks
                    .iter()
                    .filter_map(|t| {
                        let id = t.get("taskId").and_then(Value::as_str)?.to_owned();
                        Some((id, json_i64(t.get("createdAt"))))
                    })
                    .collect();

                for record in &records {
                    let Some(rec_obj) = record.as_object() else {
                        continue;
                    };
                    let tid = rec_obj.get("task_id").and_then(Value::as_str).unwrap_or("");
                    if let Some((parent, agent_id)) = tid.split_once("#agent:") {
                        if !agent_id.is_empty() && parent_ids.contains(parent) {
                            let first_ms = json_i64(rec_obj.get("first_event_at_ms"));
                            let created = if first_ms != 0 {
                                first_ms
                            } else {
                                *parent_created.get(parent).unwrap_or(&0)
                            };
                            let mut child = Map::new();
                            child.insert("taskId".to_owned(), Value::String(tid.to_owned()));
                            child.insert(
                                "parentTaskId".to_owned(),
                                Value::String(parent.to_owned()),
                            );
                            child.insert("agentId".to_owned(), Value::String(agent_id.to_owned()));
                            child.insert("isSwarmAgent".to_owned(), Value::Bool(true));
                            child.insert(
                                "status".to_owned(),
                                Value::String("swarm-agent".to_owned()),
                            );
                            child.insert("createdAt".to_owned(), Value::from(created));
                            child.insert("completedAt".to_owned(), Value::Null);
                            child.insert("live".to_owned(), Value::Bool(false));
                            tasks.push(child);
                        }
                    }
                }

                tasks.sort_by(|a, b| {
                    let ca = json_i64(a.get("createdAt"));
                    let cb = json_i64(b.get("createdAt"));
                    let ta = a.get("taskId").and_then(Value::as_str).unwrap_or("");
                    let tb = b.get("taskId").and_then(Value::as_str).unwrap_or("");
                    (cb, tb).cmp(&(ca, ta))
                });

                let mut summary_by_id: HashMap<String, &Map<String, Value>> = HashMap::new();
                for record in &records {
                    if let Some(rec_obj) = record.as_object() {
                        if let Some(tid) = rec_obj.get("task_id").and_then(Value::as_str) {
                            summary_by_id.insert(tid.to_owned(), rec_obj);
                        }
                    }
                }
                for task in &mut tasks {
                    if let Some(tid) = task.get("taskId").and_then(Value::as_str) {
                        if let Some(rec) = summary_by_id.get(tid) {
                            task.entry("requestCount".to_owned())
                                .or_insert_with(|| Value::from(json_i64(rec.get("request_count"))));
                            task.insert(
                                "stateCount".to_owned(),
                                Value::from(json_i64(rec.get("state_count"))),
                            );
                            task.insert(
                                "legacyCount".to_owned(),
                                Value::from(json_i64(rec.get("legacy_count"))),
                            );
                            let has_ev = json_i64(rec.get("event_count")) != 0;
                            task.insert("hasEvents".to_owned(), Value::Bool(has_ev));
                        }
                    }
                }
            }
            Err(_) => {
                read_error = true;
                for task in &mut tasks {
                    task.insert("readError".to_owned(), Value::Bool(true));
                }
            }
        }
    }

    let mut selected_persisted_ids: HashSet<String> = HashSet::new();
    for task in &mut tasks {
        let req_c = json_i64(task.get("requestCount"));
        let st_c = json_i64(task.get("stateCount"));
        let leg_c = json_i64(task.get("legacyCount"));
        task.entry("requestCount".to_owned())
            .or_insert_with(|| Value::from(0));
        task.entry("stateCount".to_owned())
            .or_insert_with(|| Value::from(0));
        task.entry("legacyCount".to_owned())
            .or_insert_with(|| Value::from(0));
        let prev_has = task
            .get("hasEvents")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        task.insert(
            "hasEvents".to_owned(),
            Value::Bool(prev_has || req_c != 0 || st_c != 0 || leg_c != 0),
        );
        if let Some(tid) = task
            .get("taskId")
            .and_then(Value::as_str)
            .filter(|id| persisted_ids.contains(*id))
        {
            selected_persisted_ids.insert(tid.to_owned());
        }
    }

    let has_more =
        durable_has_more || legacy_has_more || persisted_ids.len() > selected_persisted_ids.len();
    let mut out = Map::new();
    out.insert("convId".to_owned(), Value::String(conv_id.to_owned()));
    out.insert(
        "tasks".to_owned(),
        Value::Array(tasks.into_iter().map(Value::Object).collect()),
    );
    out.insert("hasMore".to_owned(), Value::Bool(has_more));
    if read_error {
        out.insert("readError".to_owned(), Value::Bool(true));
    }

    Value::Object(out)
}

// ── 2. GET /api/v4/tasks/{task_id} ───────────────────────────────────

#[allow(clippy::too_many_arguments)]
async fn handle_get_task(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    task_id: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let durable_only = match parse_task_read_view(query) {
        Ok(flag) => flag,
        Err(detail) => return Some(v4_bad_request(method, detail, path, request_id)),
    };
    let Some(owner) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };

    if let Some(attempt) = tofu_contracts::conversation_task_read::attempt_id(task_id) {
        let view = if durable_only {
            current_attempt::View::Durable
        } else {
            current_attempt::View::CurrentOrDurable
        };
        match current_attempt::read(routes, owner, task_id, attempt, view).await {
            Ok(current_attempt::Read::Snapshot(snapshot)) => {
                return Some(v4_conditional_read_response(
                    method,
                    headers,
                    &snapshot.public_task_json(),
                    request_id,
                ));
            }
            Ok(current_attempt::Read::Missing) if !durable_only => {
                return Some(v4_not_found(method, "Task not found", path, request_id));
            }
            Ok(current_attempt::Read::Missing | current_attempt::Read::Fallback) => {}
            Err(error) => {
                return Some(v4_storage_problem(method, &error, path, request_id, false));
            }
        }
    }

    if !durable_only && has_active_worker_for_task(routes, owner, task_id).await {
        return Some(v4_native_runtime_unavailable(
            method,
            "Live task state is unavailable without an attached execution host.",
            path,
            request_id,
        ));
    }

    let owned = match owned_task_replay_record(routes, task_id, owner, true, true).await {
        Ok(res) => res,
        Err(_) => {
            return Some(v4_problem(
                method,
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "Internal server error",
                "Internal server error",
                path,
                request_id,
            ));
        }
    };
    let Some((record, updated_at_ms)) = owned else {
        if !durable_only {
            match super::research::load_public_action_task(routes, owner, task_id).await {
                Ok(Some(action)) => {
                    return Some(v4_conditional_read_response(method, headers, &action, request_id));
                }
                Ok(None) => {}
                Err(error) => return Some(super::v4_storage_problem(method, &error, path, request_id, false)),
            }
        }
        return Some(v4_not_found(method, "Task not found", path, request_id));
    };
    let bounds = match read_event_bounds(routes, task_id).await {
        Ok(b) => b,
        Err(_) => {
            return Some(v4_problem(
                method,
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "Internal server error",
                "Internal server error",
                path,
                request_id,
            ));
        }
    };
    let Ok(snapshot) = DurableSnapshot::from_record(task_id, owner, &record, updated_at_ms, bounds)
    else {
        return Some(v4_problem(
            method,
            StatusCode::INTERNAL_SERVER_ERROR,
            "task_snapshot_invalid",
            "Invalid task snapshot",
            "The stored task snapshot is malformed",
            path,
            request_id,
        ));
    };
    let snapshot = apply_turn_projection(routes, snapshot).await;
    Some(v4_conditional_read_response(
        method,
        headers,
        &snapshot.public_task_json(),
        request_id,
    ))
}

// ── 3. GET /api/v4/tasks/{task_id}/events ────────────────────────────

pub(super) fn safe_replay_cursor(query: Option<&str>) -> i64 {
    query_param(query, "cursor")
        .filter(|s| !s.is_empty())
        .and_then(|s| s.trim().parse::<i64>().ok())
        .unwrap_or(0)
        .max(0)
}

pub(super) const MAX_DURABLE_EVENT_READ: i64 = 100_000;

pub(super) async fn read_durable_events(
    routes: &NativeRoutes,
    task_id: &str,
    since_event_id: i64,
    limit: i64,
) -> Result<Vec<(i64, Value)>, RouteStorageError> {
    let mut out = Vec::new();
    let mut after = since_event_id;
    let requested = limit.clamp(1, MAX_DURABLE_EVENT_READ) as usize;
    while out.len() < requested {
        let page_limit = (requested - out.len()).min(1000) as i64;
        let mut payload = Map::new();
        payload.insert("task_id".to_owned(), Value::String(task_id.to_owned()));
        payload.insert("after_sequence".to_owned(), Value::from(after));
        payload.insert("limit".to_owned(), Value::from(page_limit));
        let raw = routes.query("event.list", payload).await?;
        let Some(rows) = raw.as_array() else {
            break;
        };
        if rows.is_empty() {
            break;
        }
        for row in rows {
            let seq = json_i64(row.get("sequence"));
            let ev = row.get("event").cloned().unwrap_or_else(|| json!({}));
            out.push((seq, ev));
        }
        after = json_i64(rows.last().and_then(|r| r.get("sequence")));
        if (rows.len() as i64) < page_limit {
            break;
        }
    }
    Ok(out)
}

pub(super) fn project_bounded_replay_payload(payload: &Map<String, Value>) -> Map<String, Value> {
    let source_events = payload
        .get("events")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut delivered: Vec<Value> = Vec::new();
    let mut encoded_bytes: usize = 2; // "[]"
    for event in source_events.iter().take(TASK_REPLAY_HTTP_PAGE_MAX_EVENTS) {
        let event_bytes = serde_json::to_string(event).map(|s| s.len()).unwrap_or(2);
        let sep_bytes = usize::from(!delivered.is_empty());
        if !delivered.is_empty()
            && encoded_bytes + sep_bytes + event_bytes > TASK_REPLAY_HTTP_PAGE_MAX_EVENT_BYTES
        {
            break;
        }
        delivered.push(event.clone());
        encoded_bytes += sep_bytes + event_bytes;
    }

    let full_next_cursor = nonneg_i64(payload.get("next_cursor"));
    let page_start_cursor = (full_next_cursor - source_events.len() as i64).max(0);
    let caught_up = delivered.len() == source_events.len();
    let page_next_cursor = if caught_up {
        full_next_cursor
    } else {
        let delivered_seq = delivered
            .last()
            .and_then(Value::as_object)
            .and_then(|e| e.get("seq"))
            .and_then(Value::as_i64)
            .filter(|s| *s >= 0);
        match delivered_seq {
            Some(seq) => seq + 1,
            None => page_start_cursor + delivered.len() as i64,
        }
    };

    let mut projected = payload.clone();
    projected.insert("events".to_owned(), Value::Array(delivered));
    projected.insert("next_cursor".to_owned(), Value::from(page_next_cursor));
    projected.insert("caught_up".to_owned(), Value::Bool(caught_up));
    if let Some(Value::Object(mut cursor_state)) = projected.get("cursor").cloned() {
        cursor_state.insert("next".to_owned(), Value::from(page_next_cursor));
        projected.insert("cursor".to_owned(), Value::Object(cursor_state));
    }

    if !caught_up {
        projected.insert("done".to_owned(), Value::Bool(false));
        for field in [
            "finishedAt",
            "artifact_quality",
            "error",
            "result",
            "content",
            "thinking",
        ] {
            projected.remove(field);
        }
    }
    projected
}

fn enrich_terminal_replay(
    snapshot: &DurableSnapshot,
    payload: &Map<String, Value>,
) -> Map<String, Value> {
    if !snapshot.is_terminal() {
        return payload.clone();
    }
    let mut enriched = payload.clone();
    if !snapshot.content.is_empty() {
        enriched.insert(
            "content".to_owned(),
            Value::String(snapshot.content.clone()),
        );
    }
    if !snapshot.thinking.is_empty() {
        enriched.insert(
            "thinking".to_owned(),
            Value::String(snapshot.thinking.clone()),
        );
    }
    if let Some(err) = &snapshot.error {
        enriched.insert("error".to_owned(), err.clone());
    }
    if let Some(events) = payload.get("events").and_then(Value::as_array) {
        let mut out_events = Vec::with_capacity(events.len());
        for ev in events {
            if let Some(obj) = ev.as_object() {
                let mut cloned = obj.clone();
                if obj
                    .get("type")
                    .and_then(Value::as_str)
                    .is_some_and(|t| TERMINAL_EVENT_TYPES.contains(&t))
                {
                    if !snapshot.content.is_empty() && !cloned.contains_key("content") {
                        cloned.insert(
                            "content".to_owned(),
                            Value::String(snapshot.content.clone()),
                        );
                    }
                    if !snapshot.thinking.is_empty() && !cloned.contains_key("thinking") {
                        cloned.insert(
                            "thinking".to_owned(),
                            Value::String(snapshot.thinking.clone()),
                        );
                    }
                    if let Some(err) = &snapshot.error {
                        if !cloned.contains_key("error") {
                            cloned.insert("error".to_owned(), err.clone());
                        }
                    }
                }
                out_events.push(Value::Object(cloned));
            } else {
                out_events.push(ev.clone());
            }
        }
        enriched.insert("events".to_owned(), Value::Array(out_events));
    }
    enriched
}

#[allow(clippy::too_many_arguments)]
async fn handle_task_events(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    task_id: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let durable_only = match parse_task_read_view(query) {
        Ok(flag) => flag,
        Err(detail) => return Some(v4_bad_request(method, detail, path, request_id)),
    };
    let Some(owner) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let requested_cursor = safe_replay_cursor(query);
    if let Some(attempt) = tofu_contracts::conversation_task_read::attempt_id(task_id) {
        let view = if durable_only {
            current_attempt::View::Durable
        } else {
            current_attempt::View::CurrentOrDurable
        };
        match current_attempt::read(routes, owner, task_id, attempt, view).await {
            Ok(current_attempt::Read::Snapshot(snapshot)) => {
                return read_task_event_page(
                    routes, method, path, headers, request_id, requested_cursor,
                    TaskEventSnapshot::Native(snapshot),
                )
                .await;
            }
            Ok(current_attempt::Read::Missing) if !durable_only => {
                return Some(v4_not_found(method, "Task not found", path, request_id));
            }
            Ok(current_attempt::Read::Missing | current_attempt::Read::Fallback) => {}
            Err(error) => {
                return Some(v4_storage_problem(method, &error, path, request_id, false));
            }
        }
    }

    if tofu_contracts::headless_client_sqlite::is_task_id(task_id)
        && (routes.route_store().bound_sqlite_owner().is_some()
            || routes.route_store().bound_tofudb_tenant().is_some())
    {
        return match read_headless_event_snapshot(routes, task_id, owner, requested_cursor).await {
            Ok(Some(snapshot)) => read_task_event_page(
                routes, method, path, headers, request_id, requested_cursor, snapshot,
            ).await,
            Ok(None) => Some(v4_not_found(method, "Task not found", path, request_id)),
            Err(error) => Some(v4_storage_problem(method, &error, path, request_id, false)),
        };
    }

    if !durable_only && has_active_worker_for_task(routes, owner, task_id).await {
        return Some(v4_native_runtime_unavailable(
            method,
            "Live task state is unavailable without an attached execution host.",
            path,
            request_id,
        ));
    }

    let owned = match owned_task_replay_record(routes, task_id, owner, false, false).await {
        Ok(res) => res,
        Err(_) => {
            return Some(v4_problem(
                method,
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "Internal server error",
                "Internal server error",
                path,
                request_id,
            ));
        }
    };
    let Some((record, updated_at_ms)) = owned else {
        return Some(v4_not_found(method, "Task not found", path, request_id));
    };
    let bounds = match read_event_bounds(routes, task_id).await {
        Ok(b) => b,
        Err(_) => {
            return Some(v4_problem(
                method,
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "Internal server error",
                "Internal server error",
                path,
                request_id,
            ));
        }
    };
    let Ok(mut snapshot) =
        DurableSnapshot::from_record(task_id, owner, &record, updated_at_ms, bounds)
    else {
        return Some(v4_problem(
            method,
            StatusCode::INTERNAL_SERVER_ERROR,
            "task_snapshot_invalid",
            "Invalid task snapshot",
            "The stored task snapshot is malformed",
            path,
            request_id,
        ));
    };

    if !snapshot.is_terminal() && !snapshot.conv_id.is_empty() {
        if let Ok(Some((meta_rec, _))) =
            owned_task_replay_record(routes, task_id, owner, false, true).await
        {
            let metadata = json_object(meta_rec.get("metadata"));
            if let Some(attempt) = bound_attempt(routes, &snapshot, &metadata).await {
                if let Some(st) = attempt.get("status").and_then(Value::as_str) {
                    snapshot.status = st.to_owned();
                }
            }
        }
    }

    read_task_event_page(
        routes, method, path, headers, request_id, requested_cursor,
        TaskEventSnapshot::Legacy(snapshot),
    )
    .await
}

enum TaskEventSnapshot {
    Native(DurableSnapshot),
    Legacy(DurableSnapshot),
    Headless {
        snapshot: DurableSnapshot,
        rows: Vec<(i64, Value)>,
        record_version: u64,
    },
}

async fn read_headless_event_snapshot(
    routes: &NativeRoutes,
    task_id: &str,
    owner: i64,
    cursor: i64,
) -> Result<Option<TaskEventSnapshot>, RouteStorageError> {
    let raw = routes.query(tofu_contracts::headless_client_sqlite::REPLAY_PAGE_OPERATION, json!({
        "key":task_id,"user_id":owner,"cursor":cursor,"limit":DURABLE_CHAT_REPLAY_FETCH_LIMIT,
    }).as_object().unwrap().clone()).await?;
    if raw.is_null() {
        return Ok(None);
    }
    let invalid = || RouteStorageError::new(
        "database_protocol_error", "Invalid headless task replay page.", false, None, None,
    );
    let record = raw["record"].as_object().ok_or_else(invalid)?;
    let record_version = raw["record"]["version"].as_u64().ok_or_else(invalid)?;
    let bounds = raw.get("bounds").filter(|bounds| bounds.is_object()).ok_or_else(invalid)?;
    let snapshot = DurableSnapshot::from_record(task_id, owner, record,
        nonneg_i64(record.get("updated_at_ms")), event_bounds(bounds)).map_err(|_| invalid())?;
    let rows = raw["events"].as_array().ok_or_else(invalid)?.iter().map(|row| {
        let sequence = row["sequence"].as_i64().ok_or_else(invalid)?;
        let event = row.get("event").filter(|event| event.is_object()).ok_or_else(invalid)?;
        Ok((sequence, event.clone()))
    }).collect::<Result<Vec<_>, RouteStorageError>>()?;
    Ok(Some(TaskEventSnapshot::Headless { snapshot, rows, record_version }))
}

async fn read_task_event_page(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    request_id: &str,
    requested_cursor: i64,
    snapshot: TaskEventSnapshot,
) -> Option<Response<BoxBody>> {
    let (snapshot, needs_terminal_payload, snapshot_rows, record_version) = match snapshot {
        TaskEventSnapshot::Native(snapshot) => (snapshot, false, None, None),
        TaskEventSnapshot::Legacy(snapshot) => (snapshot, true, None, None),
        TaskEventSnapshot::Headless { snapshot, rows, record_version } => {
            (snapshot, true, Some(rows), Some(record_version))
        }
    };
    let task_id = snapshot.task_id.as_str();
    let base_cursor = snapshot.base_cursor;
    let boundary = snapshot.next_cursor;
    let effective = requested_cursor.min(boundary).max(base_cursor);
    let rows = if let Some(rows) = snapshot_rows {
        rows
    } else if effective < boundary {
        match read_durable_events(
            routes,
            task_id,
            effective - 1,
            DURABLE_CHAT_REPLAY_FETCH_LIMIT,
        )
        .await
        {
            Ok(items) => items,
            Err(_) => {
                return Some(v4_problem(
                    method,
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal_error",
                    "Internal server error",
                    "Internal server error",
                    path,
                    request_id,
                ));
            }
        }
    } else {
        Vec::new()
    };

    let mut events = Vec::new();
    for (seq, ev_val) in rows {
        if seq < effective || seq >= boundary {
            continue;
        }
        let Some(mut ev_obj) = ev_val.as_object().cloned() else {
            return Some(v4_problem(
                method,
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "Internal server error",
                "Internal server error",
                path,
                request_id,
            ));
        };
        ev_obj.insert("seq".to_owned(), Value::from(seq));
        events.push(Value::Object(ev_obj));
    }

    let mut replay = Map::new();
    replay.insert(
        "format".to_owned(),
        Value::String(TASK_REPLAY_FORMAT.to_owned()),
    );
    replay.insert("events".to_owned(), Value::Array(events));
    replay.insert("next_cursor".to_owned(), Value::from(boundary.max(0)));
    replay.insert("status".to_owned(), Value::String(snapshot.status.clone()));
    replay.insert("done".to_owned(), Value::Bool(snapshot.is_terminal()));
    replay.insert(
        "cursor".to_owned(),
        json!({
            "requested": requested_cursor.max(0),
            "next": boundary.max(0),
            "reset": effective != requested_cursor,
        }),
    );
    replay.insert("taskId".to_owned(), Value::String(snapshot.task_id.clone()));
    replay.insert("createdAt".to_owned(), Value::from(snapshot.created_at_ms));
    let updated_val = if snapshot.updated_at_ms != 0 {
        snapshot.updated_at_ms
    } else {
        snapshot.created_at_ms
    };
    replay.insert("updatedAt".to_owned(), Value::from(updated_val));
    if let Some(req_id) = snapshot
        .metadata
        .get("requestId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        replay.insert("requestId".to_owned(), Value::String(req_id.to_owned()));
    }
    if let Some(model) = snapshot
        .metadata
        .get("model")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        replay.insert("model".to_owned(), Value::String(model.to_owned()));
    }
    if snapshot.is_terminal() {
        replay.insert(
            "finishedAt".to_owned(),
            Value::from(snapshot.completed_at_ms),
        );
        if let Some(err) = &snapshot.error {
            replay.insert("error".to_owned(), err.clone());
        }
    }

    let mut projected = project_bounded_replay_payload(&replay);
    let terminal_caught_up = snapshot.is_terminal()
        && projected.get("caught_up").and_then(Value::as_bool).unwrap_or(false);
    if terminal_caught_up && !needs_terminal_payload {
        let enriched = enrich_terminal_replay(&snapshot, &replay);
        projected = project_bounded_replay_payload(&enriched);
    }
    if terminal_caught_up && needs_terminal_payload {
        let retired_conv =
            snapshot.status == RECOVERY_RETIRED_STATUS && !snapshot.conv_id.is_empty();
        let owner = snapshot.user_id;
        let bounds = (snapshot.retained_count, base_cursor, boundary);
        let full_owned =
            match owned_task_replay_record(routes, task_id, owner, true, retired_conv).await {
                Ok(Some(res)) => res,
                _ => {
                    return Some(v4_problem(
                        method,
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "internal_error",
                        "Internal server error",
                        "Internal server error",
                        path,
                        request_id,
                    ));
                }
            };
        if record_version.is_some_and(|version| {
            full_owned.0.get("version").and_then(Value::as_u64) != Some(version)
        }) {
            return Some(super::v4_problem_with_code(
                method, StatusCode::CONFLICT, "task_replay_changed",
                "The terminal task changed during replay.", path, request_id,
            ));
        }
        let Ok(full_snap) =
            DurableSnapshot::from_record(task_id, owner, &full_owned.0, full_owned.1, bounds)
        else {
            return Some(v4_problem(
                method,
                StatusCode::INTERNAL_SERVER_ERROR,
                "task_snapshot_invalid",
                "Invalid task snapshot",
                "The stored task snapshot is malformed",
                path,
                request_id,
            ));
        };
        let full_snap = if retired_conv {
            apply_turn_projection(routes, full_snap).await
        } else {
            full_snap
        };
        let enriched = enrich_terminal_replay(&full_snap, &replay);
        projected = project_bounded_replay_payload(&enriched);
    }

    Some(v4_conditional_read_response(
        method,
        headers,
        &Value::Object(projected),
        request_id,
    ))
}

// ── 4. GET /api/v4/tasks/{task_id}/trace ─────────────────────────────

fn bounded_trace_text(val: &Value, max_chars: usize) -> String {
    match val {
        Value::Null => String::new(),
        Value::String(s) => s.chars().take(max_chars).collect(),
        other => other.to_string().chars().take(max_chars).collect(),
    }
}

fn sanitize_trace_value(value: &Value, depth: usize) -> Value {
    match value {
        Value::Null | Value::Bool(_) => value.clone(),
        Value::Number(num) => {
            if num.is_i64() || num.is_u64() {
                value.clone()
            } else if let Some(f) = num.as_f64() {
                if f.is_finite() {
                    value.clone()
                } else {
                    Value::Null
                }
            } else {
                Value::Null
            }
        }
        Value::String(s) => Value::String(s.chars().take(400).collect()),
        other if depth >= 5 => Value::String(bounded_trace_text(other, 200)),
        Value::Object(map) => {
            let mut out = Map::new();
            for (k, v) in map.iter().take(32) {
                let name: String = k.chars().take(100).collect();
                if name.is_empty() || name.starts_with('_') {
                    continue;
                }
                out.insert(name, sanitize_trace_value(v, depth + 1));
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(
            items
                .iter()
                .take(32)
                .map(|child| sanitize_trace_value(child, depth + 1))
                .collect(),
        ),
    }
}

fn bounded_trace_rows(
    rows: Option<&Value>,
    max_items: usize,
    keep_recent: bool,
) -> (Vec<Value>, i64) {
    let clean: Vec<Value> = rows
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter(|item| item.is_object())
                .map(|item| sanitize_trace_value(item, 0))
                .collect()
        })
        .unwrap_or_default();
    if clean.len() <= max_items {
        return (clean, 0);
    }
    let dropped = (clean.len() - max_items) as i64;
    if keep_recent {
        let start = clean.len() - max_items;
        (clean[start..].to_vec(), dropped)
    } else {
        let head = max_items / 2;
        let tail = max_items - head;
        let mut combined = Vec::with_capacity(max_items);
        combined.extend_from_slice(&clean[..head]);
        combined.extend_from_slice(&clean[clean.len() - tail..]);
        (combined, dropped)
    }
}

fn compact_trace_document(document: &Map<String, Value>, source_override: Option<&str>) -> Value {
    let scalar_fields = [
        "version",
        "taskId",
        "eventsAvailable",
        "eventLogAvailable",
        "status",
        "running",
        "coverage",
        "coverageReason",
        "clockSource",
        "tStart",
        "tEnd",
        "totalMs",
    ];
    let mut out = Map::new();
    for key in scalar_fields {
        if let Some(val) = document.get(key) {
            out.insert(key.to_owned(), sanitize_trace_value(val, 0));
        }
    }
    if let Some(src) = source_override.or_else(|| document.get("source").and_then(Value::as_str)) {
        if !src.is_empty() {
            out.insert(
                "source".to_owned(),
                Value::String(src.chars().take(40).collect()),
            );
        }
    }
    if document
        .get("detailCompacted")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        out.insert("detailCompacted".to_owned(), Value::Bool(true));
    }
    if document
        .get("compacted")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        out.insert("compacted".to_owned(), Value::Bool(true));
    }

    let mut dropped_over_budget = 0i64;
    if let Some(summary_val) = document.get("summary").filter(|v| v.is_object()) {
        let mut sanitized_summary = sanitize_trace_value(summary_val, 0);
        if let Some(raw_ob) = summary_val.get("overBudget").filter(|v| v.is_array()) {
            let (rows, dropped) = bounded_trace_rows(Some(raw_ob), TRACE_MAX_SPANS, false);
            dropped_over_budget = dropped;
            if let Some(sum_obj) = sanitized_summary.as_object_mut() {
                sum_obj.insert("overBudget".to_owned(), Value::Array(rows));
            }
        }
        out.insert("summary".to_owned(), sanitized_summary);
    }

    let (spans, dropped_spans) = bounded_trace_rows(document.get("spans"), TRACE_MAX_SPANS, false);
    let (gaps, dropped_gaps) = bounded_trace_rows(document.get("gaps"), TRACE_MAX_GAPS, false);
    let (statuses, dropped_statuses) = bounded_trace_rows(
        document.get("statusHistory"),
        TRACE_MAX_STATUS_ENTRIES,
        true,
    );
    let (observations, dropped_observations) = bounded_trace_rows(
        document.get("clientObservations"),
        TRACE_MAX_CLIENT_OBSERVATIONS,
        true,
    );

    if !spans.is_empty() || document.contains_key("spans") {
        out.insert("spans".to_owned(), Value::Array(spans));
    }
    if !gaps.is_empty() || document.contains_key("gaps") {
        out.insert("gaps".to_owned(), Value::Array(gaps));
    }
    if !statuses.is_empty() || document.contains_key("statusHistory") {
        out.insert("statusHistory".to_owned(), Value::Array(statuses));
    }
    if !observations.is_empty() || document.contains_key("clientObservations") {
        out.insert("clientObservations".to_owned(), Value::Array(observations));
    }

    for (key, newly_dropped) in [
        ("droppedSpans", dropped_spans),
        ("droppedGaps", dropped_gaps),
        ("statusDroppedCount", dropped_statuses),
        ("clientObservationDroppedCount", dropped_observations),
        ("overBudgetDroppedCount", dropped_over_budget),
    ] {
        let total = (nonneg_i64(document.get(key)) + newly_dropped).min(TRACE_MAX_COUNTER);
        if total > 0 {
            out.insert(key.to_owned(), Value::from(total));
            out.insert("compacted".to_owned(), Value::Bool(true));
        }
    }

    let encoded_size = |map: &Map<String, Value>| -> usize {
        serde_json::to_string(&Value::Object(map.clone()))
            .map(|s| s.len())
            .unwrap_or(0)
    };

    if encoded_size(&out) <= TRACE_MAX_PERSISTED_BYTES {
        let markers = [
            "droppedSpans",
            "droppedGaps",
            "statusDroppedCount",
            "clientObservationDroppedCount",
            "overBudgetDroppedCount",
            "detailCompacted",
        ];
        if markers.iter().any(|k| {
            out.get(*k).is_some_and(|v| match v {
                Value::Bool(b) => *b,
                Value::Number(n) => n.as_i64().unwrap_or(0) != 0,
                _ => false,
            })
        }) {
            out.insert("compacted".to_owned(), Value::Bool(true));
        }
        return Value::Object(out);
    }

    for (key, floor, dropped_key, from_front) in [
        ("spans", 24usize, "droppedSpans", false),
        ("statusHistory", 16, "statusDroppedCount", true),
        ("gaps", 16, "droppedGaps", false),
        (
            "clientObservations",
            16,
            "clientObservationDroppedCount",
            true,
        ),
    ] {
        while encoded_size(&out) > TRACE_MAX_PERSISTED_BYTES {
            let len = out
                .get(key)
                .and_then(Value::as_array)
                .map(Vec::len)
                .unwrap_or(0);
            if len <= floor {
                break;
            }
            let remove = (len / 4).max(1);
            if let Some(Value::Array(rows)) = out.get_mut(key) {
                if from_front {
                    rows.drain(0..remove);
                } else {
                    let middle = ((rows.len() - remove) / 2).max(1);
                    let end = (middle + remove).min(rows.len());
                    rows.drain(middle..end);
                }
            }
            let total = (nonneg_i64(out.get(dropped_key)) + remove as i64).min(TRACE_MAX_COUNTER);
            out.insert(dropped_key.to_owned(), Value::from(total));
            out.insert("compacted".to_owned(), Value::Bool(true));
        }
    }

    if encoded_size(&out) > TRACE_MAX_PERSISTED_BYTES {
        if let Some(Value::Array(spans_arr)) = out.get_mut("spans") {
            for span in spans_arr.iter_mut() {
                if let Some(obj) = span.as_object_mut() {
                    if obj
                        .get("attrs")
                        .and_then(Value::as_object)
                        .is_some_and(|a| !a.is_empty())
                    {
                        obj.insert("attrs".to_owned(), Value::Object(Map::new()));
                    }
                }
            }
        }
        out.insert("detailCompacted".to_owned(), Value::Bool(true));
        out.insert("compacted".to_owned(), Value::Bool(true));
    }

    Value::Object(out)
}

async fn read_persisted_task_trace(
    routes: &NativeRoutes,
    task_id: &str,
    owner: i64,
) -> Option<Value> {
    if task_id.is_empty() {
        return None;
    }
    let mut payload = Map::new();
    payload.insert("task_id".to_owned(), Value::String(task_id.to_owned()));
    payload.insert("user_id".to_owned(), Value::from(owner));
    let Ok(result) = routes.query("turn.timing_trace.get", payload).await else {
        return None;
    };
    let trace = result
        .as_object()
        .and_then(|o| o.get("timingTrace"))
        .and_then(Value::as_object)?;
    let mut document = trace.clone();
    let has_evidence = document
        .get("eventsAvailable")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || document.get("summary").is_some_and(Value::is_object)
        || document
            .get("spans")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
        || document
            .get("statusHistory")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
        || document
            .get("clientObservations")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
        || document.get("tStart").is_some_and(|v| !v.is_null());
    document.insert("version".to_owned(), Value::from(TRACE_CONTRACT_VERSION));
    document.insert("taskId".to_owned(), Value::String(task_id.to_owned()));
    document.insert("eventsAvailable".to_owned(), Value::Bool(has_evidence));
    document.insert("eventLogAvailable".to_owned(), Value::Bool(false));
    let source = document
        .get("source")
        .and_then(Value::as_str)
        .filter(|s| TRACE_SOURCES.contains(s))
        .unwrap_or("attempt-receipts")
        .to_owned();
    Some(compact_trace_document(&document, Some(&source)))
}

async fn persisted_task_accessible(routes: &NativeRoutes, task_id: &str, owner: i64) -> bool {
    let parent = task_id.split("#agent:").next().unwrap_or(task_id);
    let parent = if parent.is_empty() { task_id } else { parent };
    owned_task_replay_record(routes, parent, owner, false, false)
        .await
        .ok()
        .flatten()
        .is_some()
}

async fn handle_task_trace(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    task_id: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };

    if let Some(attempt_id) = tofu_contracts::conversation_task_read::attempt_id(task_id)
        .filter(|attempt| !attempt.contains("#agent:"))
    {
        let response = match native_trace::read(routes, owner, task_id, attempt_id).await {
            Ok(Some(document)) => v4_conditional_read_response(method, headers, &document, request_id),
            Ok(None) => v4_not_found(method, "Task not found", path, request_id),
            Err(_) => crate::routes::v4_service_unavailable(
                method,
                "Trace evidence temporarily unavailable",
                path,
                request_id,
            ),
        };
        return Some(response);
    }

    let durable = read_persisted_task_trace(routes, task_id, owner).await;
    let is_active_worker = has_active_worker_for_task(routes, owner, task_id).await;
    if durable.is_none()
        && !is_active_worker
        && !persisted_task_accessible(routes, task_id, owner).await
    {
        return Some(v4_not_found(method, "Task not found", path, request_id));
    }

    if let Some(ref doc) = durable {
        if doc.get("running").and_then(Value::as_bool) == Some(false)
            && doc.get("summary").is_some_and(Value::is_object)
        {
            return Some(v4_conditional_read_response(
                method, headers, doc, request_id,
            ));
        }
    }

    // Read trace events from storage and fold natively into a contract-valid trace document.
    let mut probe_payload = Map::new();
    probe_payload.insert("task_id".to_owned(), Value::String(task_id.to_owned()));
    probe_payload.insert("after_sequence".to_owned(), Value::from(-1));
    probe_payload.insert("limit".to_owned(), Value::from(TRACE_MAX_SPANS as i64));
    probe_payload.insert("payload_types".to_owned(), json!(TRACE_PAYLOAD_TYPES));
    match routes.query("event.list", probe_payload).await {
        Err(_) => {
            if let Some(ref doc) = durable {
                if doc.get("running").and_then(Value::as_bool) == Some(false) {
                    return Some(v4_conditional_read_response(
                        method, headers, doc, request_id,
                    ));
                }
            }
            Some(v4_problem(
                method,
                StatusCode::SERVICE_UNAVAILABLE,
                "service_unavailable",
                "Service unavailable",
                "Trace evidence temporarily unavailable",
                path,
                request_id,
            ))
        }
        Ok(raw_val) => {
            let rows: Vec<Value> = match raw_val {
                Value::Array(arr) => arr,
                Value::Object(obj) => obj
                    .get("events")
                    .or_else(|| obj.get("items"))
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
                _ => Vec::new(),
            };
            if rows.is_empty() {
                let answer = durable.unwrap_or_else(|| {
                    json!({
                        "version": TRACE_CONTRACT_VERSION,
                        "taskId": task_id,
                        "running": is_active_worker,
                        "eventsAvailable": false,
                        "eventLogAvailable": false,
                        "source": "event-log",
                    })
                });
                return Some(v4_conditional_read_response(
                    method, headers, &answer, request_id,
                ));
            }
            let mut spans = Vec::new();
            for (idx, row) in rows.iter().take(TRACE_MAX_SPANS).enumerate() {
                let Some(obj) = row.as_object() else { continue };
                let payload_obj = obj.get("payload").and_then(Value::as_object).unwrap_or(obj);
                let ev_type = payload_obj
                    .get("type")
                    .or_else(|| obj.get("event_type"))
                    .and_then(Value::as_str)
                    .unwrap_or("event");
                let seq = obj
                    .get("sequence")
                    .and_then(Value::as_i64)
                    .unwrap_or(idx as i64);
                spans.push(json!({
                    "id": format!("ev-{seq}"),
                    "kind": ev_type,
                    "sequence": seq,
                    "data": sanitize_trace_value(&Value::Object(payload_obj.clone()), 0),
                }));
            }
            let mut doc = durable
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default();
            doc.insert("version".to_owned(), Value::from(TRACE_CONTRACT_VERSION));
            doc.insert("taskId".to_owned(), Value::String(task_id.to_owned()));
            doc.entry("running".to_owned())
                .or_insert(Value::Bool(is_active_worker));
            doc.insert("eventsAvailable".to_owned(), Value::Bool(true));
            doc.insert("eventLogAvailable".to_owned(), Value::Bool(true));
            doc.insert("source".to_owned(), Value::String("event-log".to_owned()));
            doc.insert(
                "summary".to_owned(),
                json!({
                    "spanCount": spans.len(),
                    "gapCount": 0,
                }),
            );
            doc.insert("spans".to_owned(), Value::Array(spans));
            doc.insert("gaps".to_owned(), json!([]));
            Some(v4_conditional_read_response(
                method,
                headers,
                &Value::Object(doc),
                request_id,
            ))
        }
    }
}

// ── 5. GET /api/v4/tasks/{task_id}/requests ──────────────────────────

fn is_flow_event_type(event_type: &str) -> bool {
    FLOW_EVENT_PREFIXES
        .iter()
        .any(|prefix| event_type.starts_with(prefix))
}

fn snapshot_kind(payload: &Map<String, Value>) -> &'static str {
    if let Some(kind) = payload.get("kind").and_then(Value::as_str) {
        if kind == "request" {
            return "request";
        }
        if kind == "state" {
            return "state";
        }
    }
    if let Some(rn) = payload.get("roundNum").and_then(Value::as_str) {
        if rn == "final" || rn == "fallback" {
            return "state";
        }
    }
    let label = payload.get("label").and_then(Value::as_str).unwrap_or("");
    if LEGACY_STATE_LABEL_MARKERS.iter().any(|m| label.contains(m)) {
        return "state";
    }
    "request"
}

fn snapshot_message_count(payload: &Map<String, Value>) -> i64 {
    if let Some(n) = payload.get("messageCount").and_then(Value::as_i64) {
        return n;
    }
    payload
        .get("messages")
        .and_then(Value::as_array)
        .map(|a| a.len() as i64)
        .unwrap_or(0)
}

fn snapshot_tools_count(payload: &Map<String, Value>) -> i64 {
    if let Some(n) = payload.get("toolsCount").and_then(Value::as_i64) {
        return n;
    }
    payload
        .get("tools")
        .and_then(Value::as_array)
        .map(|a| a.len() as i64)
        .unwrap_or(0)
}

fn shared_prefix_len(a: &[Value], b: &[Value]) -> usize {
    a.iter().zip(b.iter()).take_while(|(x, y)| x == y).count()
}

fn snapshot_tail<'a>(
    payload: &'a Map<String, Value>,
    full_prev: &mut HashMap<String, Vec<Value>>,
) -> Vec<&'a Map<String, Value>> {
    if payload.contains_key(DELTA_MARKER) {
        return payload
            .get("newMessages")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_object).collect())
            .unwrap_or_default();
    }
    let Some(messages) = payload.get("messages").and_then(Value::as_array) else {
        return Vec::new();
    };
    let turn = payload
        .get("turn")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let k = full_prev
        .get(&turn)
        .map(|prev| shared_prefix_len(prev, messages))
        .unwrap_or(0);
    full_prev.insert(turn, messages.clone());
    messages[k..].iter().filter_map(Value::as_object).collect()
}

fn tool_call_names(messages: &[&Map<String, Value>]) -> Vec<String> {
    let mut names = Vec::new();
    let mut seen = HashSet::new();
    let mut add = |name: Option<&str>| {
        if let Some(n) = name.filter(|s| !s.is_empty()) {
            if seen.insert(n.to_owned()) {
                names.push(n.to_owned());
            }
        }
    };
    for msg in messages {
        if let Some(calls) = msg.get("tool_calls").and_then(Value::as_array) {
            for call in calls {
                if let Some(c_obj) = call.as_object() {
                    let name = c_obj
                        .get("function")
                        .and_then(Value::as_object)
                        .and_then(|f| f.get("name"))
                        .and_then(Value::as_str)
                        .or_else(|| c_obj.get("name").and_then(Value::as_str));
                    add(name);
                }
            }
        }
        if let Some(blocks) = msg.get("content").and_then(Value::as_array) {
            for block in blocks {
                if let Some(b_obj) = block.as_object() {
                    if b_obj.get("type").and_then(Value::as_str) == Some("tool_use") {
                        add(b_obj.get("name").and_then(Value::as_str));
                    }
                }
            }
        }
    }
    names
}

fn called_in_round(payload: &Map<String, Value>, kind: &str) -> Option<i64> {
    let rn = match payload.get("roundNum")? {
        Value::Bool(_) => return None,
        Value::Number(n) => n.as_i64()?,
        Value::String(s) if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) => {
            s.parse::<i64>().ok()?
        }
        _ => return None,
    };
    if kind == "state" && !payload.contains_key("kind") {
        Some(rn)
    } else {
        Some(rn - 1)
    }
}

fn normalize_cache_usage(u: &Map<String, Value>) -> (i64, i64) {
    let read_keys = [
        "cache_read_tokens",
        "cache_read_input_tokens",
        "cached_tokens",
        "effectiveCachedTokens",
        "prompt_cache_hit_tokens",
        "cached_content_token_count",
    ];
    let write_keys = ["cache_write_tokens", "cache_creation_input_tokens"];
    let mut cache_read = 0i64;
    for k in read_keys {
        let v = json_i64(u.get(k));
        if v != 0 {
            cache_read = v;
            break;
        }
    }
    if cache_read == 0 {
        if let Some(nested) = u.get("prompt_tokens_details").and_then(Value::as_object) {
            cache_read = json_i64(nested.get("cached_tokens"));
        }
    }
    let mut cache_write = 0i64;
    for k in write_keys {
        let v = json_i64(u.get(k));
        if v != 0 {
            cache_write = v;
            break;
        }
    }
    (cache_read, cache_write)
}

fn wire_projection_payload(payload: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert(
        "backend".to_owned(),
        Value::String(
            payload
                .get("backend")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
        ),
    );
    out.insert(
        "toolNames".to_owned(),
        payload
            .get("toolNames")
            .and_then(Value::as_array)
            .cloned()
            .map(Value::Array)
            .unwrap_or_else(|| Value::Array(Vec::new())),
    );
    out.insert(
        "toolCount".to_owned(),
        Value::from(json_i64(payload.get("toolCount"))),
    );
    out.insert(
        "schemaTokens".to_owned(),
        Value::from(json_i64(payload.get("schemaTokens"))),
    );
    out.insert(
        "schemaFingerprint".to_owned(),
        Value::String(
            payload
                .get("schemaFingerprint")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
        ),
    );
    if let Some(lineage) = payload.get("contextLineage").filter(|v| v.is_object()) {
        out.insert("contextLineage".to_owned(), lineage.clone());
    }
    out.insert(
        "schemaBudgetTokens".to_owned(),
        Value::from(json_i64(payload.get("schemaBudgetTokens"))),
    );
    out.insert(
        "budgetDroppedNames".to_owned(),
        payload
            .get("budgetDroppedNames")
            .and_then(Value::as_array)
            .cloned()
            .map(Value::Array)
            .unwrap_or_else(|| Value::Array(Vec::new())),
    );
    out.insert(
        "compactedNames".to_owned(),
        payload
            .get("compactedNames")
            .and_then(Value::as_array)
            .cloned()
            .map(Value::Array)
            .unwrap_or_else(|| Value::Array(Vec::new())),
    );
    out.insert(
        "executableToolCount".to_owned(),
        Value::from(json_i64(payload.get("executableToolCount"))),
    );
    for key in ["toolNameBytes", "toolNameBudgetBytes"] {
        if let Some(n) = payload.get(key).and_then(Value::as_i64) {
            out.insert(key.to_owned(), Value::from(n));
        }
    }
    if let Some(span) = payload
        .get("parentSpanId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        out.insert(
            "requestSpanId".to_owned(),
            Value::String(span.chars().take(160).collect()),
        );
    }
    if let Some(seq) = payload.get("dispatchSeq").and_then(Value::as_i64) {
        out.insert("dispatchSeq".to_owned(), Value::from(seq));
    }
    out
}

fn round_key_str(val: Option<&Value>) -> String {
    match val {
        None | Some(Value::Null) => "None".to_owned(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => if *b { "True" } else { "False" }.to_owned(),
        Some(other) => other.to_string(),
    }
}

struct StructuralEventRow {
    event_type: String,
    payload: Map<String, Value>,
    ts_ms: i64,
}

async fn read_structural_events(
    routes: &NativeRoutes,
    task_id: &str,
) -> (Vec<StructuralEventRow>, Option<Value>, bool) {
    let mut structural: Vec<StructuralEventRow> = Vec::new();
    let mut after = -1i64;
    let mut scanned = 0usize;
    let mut page_limit = 1000i64;
    let mut read_bound: Option<Value> = None;

    loop {
        let mut payload = Map::new();
        payload.insert("task_id".to_owned(), Value::String(task_id.to_owned()));
        payload.insert("after_sequence".to_owned(), Value::from(after));
        payload.insert("limit".to_owned(), Value::from(page_limit));
        payload.insert("types".to_owned(), json!(STRUCTURAL_EVENT_TYPES));
        payload.insert("type_prefixes".to_owned(), json!(FLOW_EVENT_PREFIXES));
        payload.insert(
            "payload_projection".to_owned(),
            Value::String(REQUEST_INSPECTOR_PROJECTION.to_owned()),
        );

        let rows = match routes.query("event.list", payload).await {
            Ok(Value::Array(items)) => items,
            Ok(_) => Vec::new(),
            Err(error) => {
                if error.is_resource_bound_refusal() && page_limit > 1 {
                    page_limit = (page_limit / 2).max(1);
                    continue;
                }
                return (Vec::new(), None, false);
            }
        };
        if rows.is_empty() {
            break;
        }
        scanned += rows.len();
        for row in &rows {
            let seq = json_i64(row.get("sequence"));
            if seq <= after {
                return (Vec::new(), None, false);
            }
            after = seq;
            let ev_obj = row
                .get("event")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let ev_type = ev_obj
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            if !STRUCTURAL_EVENT_TYPES.contains(&ev_type.as_str()) && !is_flow_event_type(&ev_type)
            {
                continue;
            }
            structural.push(StructuralEventRow {
                event_type: ev_type,
                payload: ev_obj,
                ts_ms: json_i64(row.get("created_at_ms")),
            });
        }
        if (rows.len() as i64) < page_limit {
            break;
        }
        if structural.len() >= 10_000 || scanned >= 200_000 {
            let mut more_payload = Map::new();
            more_payload.insert("task_id".to_owned(), Value::String(task_id.to_owned()));
            more_payload.insert("after_sequence".to_owned(), Value::from(after));
            more_payload.insert("limit".to_owned(), Value::from(1));
            more_payload.insert("types".to_owned(), json!(STRUCTURAL_EVENT_TYPES));
            more_payload.insert("type_prefixes".to_owned(), json!(FLOW_EVENT_PREFIXES));
            more_payload.insert(
                "payload_projection".to_owned(),
                Value::String(REQUEST_INSPECTOR_PROJECTION.to_owned()),
            );
            match routes.query("event.list", more_payload).await {
                Ok(Value::Array(more)) if !more.is_empty() => {
                    let next_seq = json_i64(more[0].get("sequence"));
                    if next_seq <= after {
                        return (Vec::new(), None, false);
                    }
                    read_bound = Some(json!({
                        "reason": if structural.len() >= 10_000 { "event-limit" } else { "scan-limit" },
                        "afterSequence": after,
                        "structuralCount": structural.len(),
                        "scannedCount": scanned,
                        "taskId": task_id,
                    }));
                }
                Ok(_) => {}
                Err(_) => return (Vec::new(), None, false),
            }
            break;
        }
    }

    (structural, read_bound, true)
}

fn fold_event_rows(events: &[StructuralEventRow]) -> (Vec<Map<String, Value>>, bool) {
    let mut requests: Vec<Map<String, Value>> = Vec::new();
    let mut attempts: HashMap<(String, String), Vec<Map<String, Value>>> = HashMap::new();
    let mut wire_projections: HashMap<(String, String), Vec<Map<String, Value>>> = HashMap::new();
    let mut tool_names: HashMap<(String, i64), Vec<String>> = HashMap::new();
    let mut full_prev: HashMap<String, Vec<Value>> = HashMap::new();
    let mut flow_seen = false;

    for e in events {
        let p = &e.payload;
        match e.event_type.as_str() {
            "messages_snapshot" => {
                let kind = snapshot_kind(p);
                let tail = snapshot_tail(p, &mut full_prev);
                let tail_names = tool_call_names(&tail);
                if let Some(called) = called_in_round(p, kind) {
                    if !tail_names.is_empty() && called >= 1 {
                        let turn = p
                            .get("turn")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        let bucket = tool_names.entry((turn, called)).or_default();
                        for name in tail_names {
                            if !bucket.contains(&name) {
                                bucket.push(name);
                            }
                        }
                    }
                }
                if kind == "state" {
                    continue;
                }
                let mut row = Map::new();
                row.insert(
                    "roundNum".to_owned(),
                    p.get("roundNum").cloned().unwrap_or(Value::Null),
                );
                row.insert("ts".to_owned(), Value::from(e.ts_ms));
                row.insert(
                    "model".to_owned(),
                    Value::String(
                        p.get("model")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                    ),
                );
                row.insert(
                    "turn".to_owned(),
                    Value::String(
                        p.get("turn")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                    ),
                );
                row.insert(
                    "params".to_owned(),
                    p.get("params")
                        .and_then(Value::as_object)
                        .cloned()
                        .map(Value::Object)
                        .unwrap_or_else(|| Value::Object(Map::new())),
                );
                row.insert(
                    "messageCount".to_owned(),
                    Value::from(snapshot_message_count(p)),
                );
                row.insert(
                    "toolsCount".to_owned(),
                    Value::from(snapshot_tools_count(p)),
                );
                row.insert(
                    "label".to_owned(),
                    Value::String(
                        p.get("label")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                    ),
                );
                row.insert("legacy".to_owned(), Value::Bool(!p.contains_key("kind")));
                if let Some(aid) = p
                    .get("agentId")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    row.insert("agentId".to_owned(), Value::String(aid.to_owned()));
                    row.insert(
                        "agentRole".to_owned(),
                        Value::String(
                            p.get("agentRole")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned(),
                        ),
                    );
                }
                if p.get("degraded").and_then(Value::as_bool).unwrap_or(false) {
                    row.insert("degraded".to_owned(), Value::Bool(true));
                    row.insert(
                        "degradedReason".to_owned(),
                        Value::String(
                            p.get("degradedReason")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned(),
                        ),
                    );
                }
                requests.push(row);
            }
            "round_usage" => {
                let u_empty = Map::new();
                let u = p
                    .get("usage")
                    .and_then(Value::as_object)
                    .unwrap_or(&u_empty);
                let (cache_read, cache_write) = normalize_cache_usage(u);
                let turn = p
                    .get("turn")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let rn = round_key_str(p.get("roundNum"));
                let mut att = Map::new();
                att.insert(
                    "tag".to_owned(),
                    Value::String(
                        p.get("tag")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                    ),
                );
                att.insert(
                    "model".to_owned(),
                    Value::String(
                        p.get("model")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                    ),
                );
                att.insert(
                    "tokensIn".to_owned(),
                    Value::from(json_i64(p.get("tokensIn"))),
                );
                att.insert(
                    "tokensOut".to_owned(),
                    Value::from(json_i64(p.get("tokensOut"))),
                );
                att.insert(
                    "traceId".to_owned(),
                    Value::String(
                        u.get("trace_id")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                    ),
                );
                att.insert(
                    "requestSpanId".to_owned(),
                    Value::String(
                        u.get("request_span_id")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .chars()
                            .take(160)
                            .collect(),
                    ),
                );
                att.insert(
                    "dispatchSeq".to_owned(),
                    u.get("request_dispatch_seq")
                        .cloned()
                        .unwrap_or(Value::Null),
                );
                att.insert(
                    "streamElapsedMs".to_owned(),
                    Value::from(json_i64(u.get("stream_elapsed_ms"))),
                );
                att.insert("cacheRead".to_owned(), Value::from(cache_read));
                att.insert("cacheWrite".to_owned(), Value::from(cache_write));
                att.insert("ts".to_owned(), Value::from(e.ts_ms));
                attempts.entry((turn, rn)).or_default().push(att);
            }
            "tool_wire_projection" => {
                let turn = p
                    .get("turn")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let rn = round_key_str(p.get("roundNum"));
                wire_projections
                    .entry((turn, rn))
                    .or_default()
                    .push(wire_projection_payload(p));
            }
            other if is_flow_event_type(other) => {
                flow_seen = true;
            }
            _ => {}
        }
    }

    for row in &mut requests {
        let turn = row
            .get("turn")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let rn_key = round_key_str(row.get("roundNum"));
        let mut row_attempts = attempts
            .get(&(turn.clone(), rn_key.clone()))
            .cloned()
            .unwrap_or_default();
        let projections = wire_projections
            .get(&(turn.clone(), rn_key))
            .cloned()
            .unwrap_or_default();

        // Join attempt wire projections.
        let attempts_len = row_attempts.len();
        for att in &mut row_attempts {
            let span = att
                .get("requestSpanId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let dispatch = att.get("dispatchSeq").and_then(Value::as_i64);
            let candidates: Vec<&Map<String, Value>> = if !span.is_empty() {
                projections
                    .iter()
                    .filter(|proj| {
                        proj.get("requestSpanId").and_then(Value::as_str) == Some(span.as_str())
                            && (dispatch.is_none()
                                || proj.get("dispatchSeq").and_then(Value::as_i64) == dispatch)
                    })
                    .collect()
            } else if attempts_len == 1 {
                projections.iter().collect()
            } else {
                Vec::new()
            };
            if candidates.len() == 1 {
                att.insert(
                    "wireProjection".to_owned(),
                    Value::Object(candidates[0].clone()),
                );
                att.insert(
                    "wireProjectionStatus".to_owned(),
                    Value::String(
                        if !span.is_empty() {
                            "request_identity"
                        } else {
                            "unique_round"
                        }
                        .to_owned(),
                    ),
                );
            } else {
                let status = if candidates.len() > 1 || (span.is_empty() && !projections.is_empty())
                {
                    "ambiguous"
                } else {
                    "missing"
                };
                att.insert(
                    "wireProjectionStatus".to_owned(),
                    Value::String(status.to_owned()),
                );
            }
        }
        row.insert(
            "attempts".to_owned(),
            Value::Array(row_attempts.into_iter().map(Value::Object).collect()),
        );

        let rn_int = match row.get("roundNum") {
            Some(Value::Number(n)) => n.as_i64(),
            Some(Value::String(s)) if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) => {
                s.parse::<i64>().ok()
            }
            _ => None,
        };
        let names = rn_int
            .and_then(|n| tool_names.get(&(turn, n)))
            .cloned()
            .unwrap_or_default();
        row.insert(
            "toolNames".to_owned(),
            Value::Array(names.into_iter().map(Value::String).collect()),
        );

        let wp_status = if projections.len() == 1 {
            "unique_round"
        } else if !projections.is_empty() {
            "ambiguous"
        } else {
            "missing"
        };
        row.insert(
            "wireProjectionStatus".to_owned(),
            Value::String(wp_status.to_owned()),
        );
        if projections.len() == 1 {
            let wire = &projections[0];
            row.insert(
                "wireToolsCount".to_owned(),
                Value::from(json_i64(wire.get("toolCount"))),
            );
            row.insert(
                "wireSchemaTokens".to_owned(),
                Value::from(json_i64(wire.get("schemaTokens"))),
            );
            row.insert(
                "wireSchemaFingerprint".to_owned(),
                Value::String(
                    wire.get("schemaFingerprint")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                ),
            );
            row.insert(
                "wireBackend".to_owned(),
                Value::String(
                    wire.get("backend")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                ),
            );
            row.insert(
                "schemaBudgetTokens".to_owned(),
                Value::from(json_i64(wire.get("schemaBudgetTokens"))),
            );
            let dropped_len = wire
                .get("budgetDroppedNames")
                .and_then(Value::as_array)
                .map(|a| a.len() as i64)
                .unwrap_or(0);
            row.insert("budgetDroppedCount".to_owned(), Value::from(dropped_len));
        }
    }

    (requests, flow_seen)
}

async fn inspector_child_belongs_to_parent(
    routes: &NativeRoutes,
    child_task_id: &str,
    parent_task_id: &str,
) -> bool {
    let Some((parent, agent_id)) = child_task_id.split_once("#agent:") else {
        return false;
    };
    if parent != parent_task_id || agent_id.is_empty() {
        return false;
    }
    let mut payload = Map::new();
    payload.insert(
        "task_ids".to_owned(),
        Value::Array(vec![Value::String(parent_task_id.to_owned())]),
    );
    let Ok(summary) = routes.query("event.inspector_summary", payload).await else {
        return false;
    };
    let Some(records) = summary
        .as_object()
        .and_then(|o| o.get("records"))
        .and_then(Value::as_array)
    else {
        return false;
    };
    for rec in records {
        if rec.get("task_id").and_then(Value::as_str) != Some(child_task_id) {
            continue;
        }
        let snaps = json_i64(rec.get("request_count"))
            + json_i64(rec.get("state_count"))
            + json_i64(rec.get("legacy_count"));
        return snaps > 0;
    }
    false
}

async fn child_snapshot_sources(routes: &NativeRoutes, task_id: &str) -> (Vec<String>, bool, bool) {
    if task_id.is_empty() || task_id.contains("#agent:") {
        return (Vec::new(), true, false);
    }
    let mut payload = Map::new();
    payload.insert(
        "task_ids".to_owned(),
        Value::Array(vec![Value::String(task_id.to_owned())]),
    );
    let Ok(summary) = routes.query("event.inspector_summary", payload).await else {
        return (Vec::new(), false, false);
    };
    let prefix = format!("{task_id}#agent:");
    let mut children = Vec::new();
    if let Some(records) = summary
        .as_object()
        .and_then(|o| o.get("records"))
        .and_then(Value::as_array)
    {
        for rec in records {
            let child_id = rec.get("task_id").and_then(Value::as_str).unwrap_or("");
            if !child_id.starts_with(&prefix) {
                continue;
            }
            let snaps = json_i64(rec.get("request_count"))
                + json_i64(rec.get("state_count"))
                + json_i64(rec.get("legacy_count"));
            if snaps > 0 {
                children.push(child_id.to_owned());
            }
        }
    }
    children.sort();
    let limit_reached = children.len() > FOLD_CHILD_MERGE_MAX;
    children.truncate(FOLD_CHILD_MERGE_MAX);
    (children, true, limit_reached)
}

async fn handle_task_requests(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    task_id: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };

    if let Some(attempt_id) = tofu_contracts::conversation_task_read::attempt_id(task_id)
        .filter(|attempt| !attempt.contains("#agent:"))
    {
        return match round_receipt::list(routes, owner, task_id, attempt_id).await {
            Ok(Some(evidence)) => {
                v4_conditional_read_response(method, headers, &evidence, request_id)
            }
            Ok(None) => v4_not_found(method, "Task not found", path, request_id),
            Err(_) => crate::routes::v4_service_unavailable(
                method,
                "Round evidence temporarily unavailable",
                path,
                request_id,
            ),
        };
    }
    let accessible = if let Some((parent, _)) = task_id.split_once("#agent:") {
        persisted_task_accessible(routes, parent, owner).await
            && inspector_child_belongs_to_parent(routes, task_id, parent).await
    } else {
        persisted_task_accessible(routes, task_id, owner).await
    };
    if !accessible {
        return v4_not_found(method, "Task not found", path, request_id);
    }

    let (events, parent_bound, mut read_ok) = read_structural_events(routes, task_id).await;
    let mut read_bounds: Vec<Value> = parent_bound.into_iter().collect();
    let (mut requests, mut flow_seen) = fold_event_rows(&events);
    let mut events_available = !events.is_empty();

    let (child_ids, discovery_ok, child_limit_reached) =
        child_snapshot_sources(routes, task_id).await;
    read_ok = read_ok && discovery_ok;

    for child_id in &child_ids {
        let (child_events, child_bound, child_ok) = read_structural_events(routes, child_id).await;
        if let Some(bound) = child_bound {
            read_bounds.push(bound);
        }
        read_ok = read_ok && child_ok;
        if !child_events.is_empty() {
            events_available = true;
        }
        let (mut child_requests, child_flow) = fold_event_rows(&child_events);
        flow_seen = flow_seen || child_flow;
        for row in &mut child_requests {
            row.insert("sourceTaskId".to_owned(), Value::String(child_id.clone()));
        }
        requests.extend(child_requests);
    }

    if !child_ids.is_empty() {
        requests.sort_by(|a, b| {
            let ta = json_i64(a.get("ts"));
            let tb = json_i64(b.get("ts"));
            let sa = a.get("sourceTaskId").and_then(Value::as_str).unwrap_or("");
            let sb = b.get("sourceTaskId").and_then(Value::as_str).unwrap_or("");
            (ta, sa).cmp(&(tb, sb))
        });
    }

    let has_turn_tags = requests.iter().any(|r| {
        r.get("turn")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
    });

    let mut out = Map::new();
    out.insert("taskId".to_owned(), Value::String(task_id.to_owned()));
    let request_count = requests.len();
    out.insert(
        "requests".to_owned(),
        Value::Array(requests.into_iter().map(Value::Object).collect()),
    );
    out.insert("eventsAvailable".to_owned(), Value::Bool(events_available));
    out.insert("requestCount".to_owned(), Value::from(request_count));
    if !read_ok {
        out.insert("readError".to_owned(), Value::Bool(true));
    }
    if !read_bounds.is_empty() {
        out.insert("coverage".to_owned(), Value::String("partial".to_owned()));
        if let Some(reason) = read_bounds[0].get("reason").cloned() {
            out.insert("coverageReason".to_owned(), reason);
        }
        out.insert("eventReadBounds".to_owned(), Value::Array(read_bounds));
    } else if child_limit_reached {
        out.insert("coverage".to_owned(), Value::String("partial".to_owned()));
        out.insert(
            "coverageReason".to_owned(),
            Value::String("child-limit".to_owned()),
        );
    } else if flow_seen && request_count > 0 && !has_turn_tags {
        out.insert("coverage".to_owned(), Value::String("partial".to_owned()));
        out.insert(
            "coverageReason".to_owned(),
            Value::String("flow-untagged".to_owned()),
        );
    } else {
        out.insert("coverage".to_owned(), Value::String("full".to_owned()));
    }

    v4_conditional_read_response(method, headers, &Value::Object(out), request_id)
}

// ── Wave 4 Request Inspector per-round payload & raw archive chunks ──

fn inspector_task_path(raw_task_id: &str) -> String {
    let bytes = raw_task_id.as_bytes();
    let lower = raw_task_id.to_ascii_lowercase();
    if let Some(pos) = lower.find("%23agent%3a") {
        let prefix = &raw_task_id[..pos];
        let suffix = &raw_task_id[pos + "%23agent%3a".len()..];
        let valid_seg = |s: &str| {
            !s.is_empty()
                && s.len() <= 128
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        };
        if valid_seg(prefix) && valid_seg(suffix) && bytes.len() == raw_task_id.len() {
            return format!("{prefix}#agent:{suffix}");
        }
    }
    raw_task_id.to_owned()
}

fn inspector_turn_query(raw_turn: &str) -> String {
    let lower = raw_turn.to_ascii_lowercase();
    if let Some(pos) = lower.find("%3a") {
        let prefix = &raw_turn[..pos];
        let suffix = &raw_turn[pos + 3..];
        let pbytes = prefix.as_bytes();
        let prefix_ok = !pbytes.is_empty()
            && pbytes.len() <= 64
            && pbytes[0].is_ascii_alphabetic()
            && pbytes[1..]
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'));
        let suffix_ok = suffix.len() == 32
            && suffix
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
        if prefix_ok && suffix_ok {
            return format!("{prefix}:{suffix}");
        }
    }
    raw_turn.to_owned()
}

async fn request_inspector_task_accessible(
    routes: &NativeRoutes,
    task_id: &str,
    owner: i64,
) -> bool {
    if let Some((parent, _)) = task_id.split_once("#agent:") {
        persisted_task_accessible(routes, parent, owner).await
            && inspector_child_belongs_to_parent(routes, task_id, parent).await
    } else {
        persisted_task_accessible(routes, task_id, owner).await
    }
}

/// Read full `messages_snapshot` & `tool_wire_projection` events without projection.
/// Returns `Ok(Some(rows))` if complete, `Ok(None)` if truncated/needs Python fallthrough,
/// `Err(())` on storage error.
async fn read_full_snapshot_events(
    routes: &NativeRoutes,
    task_id: &str,
    owner: i64,
    conversation: &str,
) -> Result<Option<Vec<StructuralEventRow>>, ()> {
    let mut rows_out: Vec<StructuralEventRow> = Vec::new();
    let mut after = -1i64;
    let mut scanned = 0usize;
    let mut page_limit = 1000;
    loop {
        let batch = conversation_wire::read_snapshot_page(
            routes, owner, conversation, task_id, after, &mut page_limit,
        ).await.map_err(|_| ())?;
        if batch.is_empty() {
            break;
        }
        let batch_len = batch.len();
        scanned += batch_len;
        let mut last_seq = after;
        for item in batch {
            let Some(obj) = item.as_object() else {
                continue;
            };
            let seq = json_i64(obj.get("sequence"));
            if seq <= last_seq {
                return Err(());
            }
            last_seq = seq;
            let (event_type, ev_payload, ts_ms) =
                if let Some(inner) = obj.get("event").and_then(Value::as_object) {
                    let et = inner
                        .get("type")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let ts = obj
                        .get("created_at_ms")
                        .map(|v| json_i64(Some(v)))
                        .unwrap_or_else(|| json_i64(inner.get("ts")));
                    (et, inner.clone(), ts)
                } else {
                    let et = obj
                        .get("event_type")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let pl = obj
                        .get("payload")
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default();
                    let ts = json_i64(obj.get("created_at_ms"));
                    (et, pl, ts)
                };
            rows_out.push(StructuralEventRow {
                event_type,
                payload: ev_payload,
                ts_ms,
            });
        }
        after = last_seq;
        if batch_len < page_limit {
            break;
        }

        if rows_out.len() >= 10_000 || scanned >= 100_000 {
            return Ok(None);
        }
    }
    Ok(Some(rows_out))
}

#[allow(clippy::too_many_arguments)]
async fn handle_task_request_payload(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    raw_task_id: &str,
    round_num: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let task_id = inspector_task_path(raw_task_id);
    let kind = query_param(query, "kind").unwrap_or_else(|| "request".to_owned());
    let turn = inspector_turn_query(&query_param(query, "turn").unwrap_or_default());
    if let Some(attempt) = tofu_contracts::conversation_task_read::attempt_id(&task_id)
        .filter(|attempt| !attempt.contains("#agent:"))
    {
        let round = round_num.parse::<u64>().ok()
            .filter(|round| *round > 0 && round.to_string() == round_num);
        if let Some(round) = round.filter(|_| kind == "request" && turn.is_empty()) {
            match round_receipt::read(routes, owner, &task_id, attempt, round).await {
                Ok(Some(evidence)) => {
                    return Some(v4_conditional_read_response(method, headers, &evidence, request_id));
                }
                Ok(None) => {}
                Err(_) => return Some(crate::routes::v4_service_unavailable(
                    method, "Round evidence temporarily unavailable", path, request_id,
                )),
            }
        }
        return Some(v4_not_found(method, "Round snapshot not found", path, request_id));
    }
    let parent = task_id.split_once("#agent:").map_or(task_id.as_str(), |(parent, _)| parent);
    let record = match owned_task_replay_record(routes, parent, owner, false, false).await {
        Ok(Some((record, _))) => record,
        Ok(None) => return Some(v4_not_found(method, "Task not found", path, request_id)),
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    };
    let conversation = record.get("conv_id").and_then(Value::as_str).unwrap_or_default();
    if parent != task_id {
        let lookup = Map::from_iter([
            ("task_ids".into(), json!([parent])),
            ("user_id".into(), json!(owner)),
            ("conversation_id".into(), json!(conversation)),
        ]);
        let sources = match routes.query("event.inspector_summary", lookup).await {
            Ok(sources) => sources,
            Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
        };
        if !sources["records"].as_array().is_some_and(|rows| {
            rows.iter().any(|row| row["task_id"].as_str() == Some(task_id.as_str()))
        }) {
            return Some(v4_not_found(method, "Task not found", path, request_id));
        }
    }
    let fold_raw = query_param(query, "fold").unwrap_or_default();
    let fold = matches!(fold_raw.to_ascii_lowercase().as_str(), "1" | "true" | "yes");

    if !matches!(kind.as_str(), "request" | "state") {
        return Some(v4_not_found(
            method,
            "Round snapshot not found",
            path,
            request_id,
        ));
    }

    let events = match read_full_snapshot_events(routes, &task_id, owner, conversation).await {
        Ok(Some(rows)) => rows,
        Ok(None) => return Some(crate::routes::v4_service_unavailable(
            method, "Round evidence exceeds the retained read budget", path, request_id,
        )),
        Err(()) => {
            return Some(crate::routes::v4_service_unavailable(
                method,
                "Round evidence temporarily unavailable",
                path,
                request_id,
            ));
        }
    };

    let mut replay = tofu_tasks::snapshot_replay::SnapshotRebuilder::default();
    let mut prev_tools_by_turn: HashMap<String, Vec<Value>> = HashMap::new();
    let mut rebuilt: Vec<(i64, Map<String, Value>)> = Vec::new();
    let mut wire_projections: Vec<Value> = Vec::new();

    for ev in events {
        if ev.event_type == "tool_wire_projection" {
            let projection = replay.rebuild(&ev.event_type, &ev.payload);
            let p = projection.as_ref().unwrap_or(&ev.payload);
            if round_key_str(p.get("roundNum")) == round_num
                && (turn.is_empty() || p.get("turn").and_then(Value::as_str) == Some(turn.as_str()))
            {
                wire_projections.push(Value::Object(wire_projection_payload(p)));
            }
            continue;
        }
        let Some(mut p) = replay.rebuild(&ev.event_type, &ev.payload) else {
            continue;
        };
        let t_key = p.get("turn").and_then(Value::as_str).unwrap_or_default().to_owned();
        if p.get("degraded") == Some(&Value::Bool(true)) {
            p.remove("messages");
            p.remove("tools");
            prev_tools_by_turn.remove(&t_key);
        } else if let Some(tools) = p.get("tools").and_then(Value::as_array) {
            prev_tools_by_turn.insert(t_key, tools.clone());
        } else if let Some(tools) = prev_tools_by_turn.get(&t_key) {
            p.insert("tools".into(), Value::Array(tools.clone()));
        }
        rebuilt.push((ev.ts_ms, p));
    }

    let find_latest = |target_round: &str| -> Option<(i64, &Map<String, Value>)> {
        let mut best = None;
        for (ts_ms, p) in &rebuilt {
            if snapshot_kind(p) != kind {
                continue;
            }
            if round_key_str(p.get("roundNum")) != target_round {
                continue;
            }
            if !turn.is_empty() && p.get("turn").and_then(Value::as_str).unwrap_or("") != turn {
                continue;
            }
            best = Some((*ts_ms, p));
        }
        best
    };

    let Some((ts_ms, best)) = find_latest(round_num) else {
        return Some(v4_not_found(
            method,
            "Round snapshot not found",
            path,
            request_id,
        ));
    };

    let msgs = best
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut out = Map::new();
    out.insert("taskId".to_owned(), Value::String(task_id.clone()));
    out.insert(
        "roundNum".to_owned(),
        best.get("roundNum").cloned().unwrap_or(Value::Null),
    );
    out.insert("kind".to_owned(), Value::String(kind.clone()));
    out.insert("ts".to_owned(), Value::from(ts_ms));
    out.insert(
        "model".to_owned(),
        Value::String(
            best.get("model")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
        ),
    );
    out.insert(
        "turn".to_owned(),
        Value::String(
            best.get("turn")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
        ),
    );
    out.insert(
        "params".to_owned(),
        best.get("params")
            .and_then(Value::as_object)
            .cloned()
            .map(Value::Object)
            .unwrap_or_else(|| Value::Object(Map::new())),
    );
    out.insert(
        "label".to_owned(),
        Value::String(
            best.get("label")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
        ),
    );
    out.insert("messages".to_owned(), Value::Array(msgs.clone()));
    out.insert(
        "tools".to_owned(),
        best.get("tools")
            .and_then(Value::as_array)
            .cloned()
            .map(Value::Array)
            .unwrap_or_else(|| Value::Array(Vec::new())),
    );
    out.insert(
        "contextManifest".to_owned(),
        best.get("contextManifest")
            .and_then(Value::as_array)
            .cloned()
            .map(Value::Array)
            .unwrap_or_else(|| Value::Array(Vec::new())),
    );
    if let Some(lineage) = best
        .get("contextLineage")
        .filter(|v| !v.is_null() && v.as_object().is_none_or(|m| !m.is_empty()))
    {
        out.insert("contextLineage".to_owned(), lineage.clone());
    }

    if fold && !msgs.is_empty() {
        if let Ok(rn_int) = round_num.parse::<i64>() {
            let prev_num = rn_int - 1;
            if prev_num >= 1 {
                if let Some((_, prev_p)) = find_latest(&prev_num.to_string()) {
                    if let Some(prev_msgs) = prev_p.get("messages").and_then(Value::as_array) {
                        if !prev_msgs.is_empty() {
                            let k = shared_prefix_len(prev_msgs, &msgs);
                            if k > 0 {
                                out.insert("foldPrefix".to_owned(), Value::from(k));
                                out.insert(
                                    "diffBase".to_owned(),
                                    Value::String(format!("R{prev_num}")),
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    if wire_projections.len() == 1 {
        out.insert("wireProjection".to_owned(), wire_projections.remove(0));
        out.insert(
            "wireProjectionStatus".to_owned(),
            Value::String("unique_round".to_owned()),
        );
    } else if !wire_projections.is_empty() {
        out.insert("wireProjections".to_owned(), Value::Array(wire_projections));
        out.insert(
            "wireProjectionStatus".to_owned(),
            Value::String("ambiguous".to_owned()),
        );
    } else {
        out.insert(
            "wireProjectionStatus".to_owned(),
            Value::String("missing".to_owned()),
        );
    }

    if best.get("degraded").and_then(Value::as_bool) == Some(true) {
        out.insert("degraded".to_owned(), Value::Bool(true));
        out.insert(
            "degradedReason".to_owned(),
            Value::String(
                best.get("degradedReason")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
            ),
        );
    }

    if kind == "request" {
        let mut archives_vec = Vec::new();
        if let Ok(rn_int) = round_num.parse::<i64>() {
            let mut ap = Map::new();
            ap.insert("user_id".to_owned(), Value::from(owner));
            ap.insert("task_id".to_owned(), Value::String(task_id));
            ap.insert("round_num".to_owned(), Value::from(rn_int));
            ap.insert("limit".to_owned(), Value::from(32));
            if let Ok(Value::Object(obj)) = routes.query("raw_archive.list", ap).await {
                if let Some(arr) = obj.get("archives").and_then(Value::as_array) {
                    archives_vec = arr.clone();
                }
            }
        }
        out.insert("rawArchives".to_owned(), Value::Array(archives_vec));
    }

    Some(v4_conditional_read_response(
        method,
        headers,
        &Value::Object(out),
        request_id,
    ))
}

#[allow(clippy::too_many_arguments)]
async fn handle_task_raw_archive(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    raw_task_id: &str,
    archive_id: &str,
    part: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let task_id = inspector_task_path(raw_task_id);
    if !request_inspector_task_accessible(routes, &task_id, owner).await {
        if has_active_worker_for_task(routes, owner, &task_id).await {
            return Some(v4_native_runtime_unavailable(
                method,
                "Live task archive is unavailable without an attached execution host.",
                path,
                request_id,
            ));
        }
        return Some(v4_not_found(method, "Task not found", path, request_id));
    }
    if !matches!(part, "request" | "response") {
        return Some(v4_bad_request(
            method,
            "part must be request or response",
            path,
            request_id,
        ));
    }
    let offset: i64 = match query_param(query, "offset") {
        None => 0,
        Some(s) if s.is_empty() => 0,
        Some(s) => match s.trim().parse::<i64>() {
            Ok(v) => v.max(0),
            Err(_) => {
                return Some(v4_bad_request(
                    method,
                    "offset and limit must be integers",
                    path,
                    request_id,
                ))
            }
        },
    };
    let limit: i64 = match query_param(query, "limit") {
        None => 256 * 1024,
        Some(s) if s.is_empty() => 256 * 1024,
        Some(s) => match s.trim().parse::<i64>() {
            Ok(v) => v.clamp(1, 1024 * 1024),
            Err(_) => {
                return Some(v4_bad_request(
                    method,
                    "offset and limit must be integers",
                    path,
                    request_id,
                ))
            }
        },
    };

    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner));
    payload.insert("task_id".to_owned(), Value::String(task_id));
    payload.insert(
        "archive_id".to_owned(),
        Value::String(archive_id.to_owned()),
    );
    payload.insert("part".to_owned(), Value::String(part.to_owned()));
    payload.insert("offset".to_owned(), Value::from(offset));
    payload.insert("limit".to_owned(), Value::from(limit));
    let raw = match routes.query("raw_archive.read", payload).await {
        Ok(val) => val,
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
    let data = if let Some(mut obj) = raw.as_object().cloned() {
        obj.insert("archiveId".to_owned(), Value::String(archive_id.to_owned()));
        obj.insert("state".to_owned(), Value::String("retained".to_owned()));
        Value::Object(obj)
    } else {
        json!({
            "archive": Value::Null,
            "archiveId": archive_id,
            "part": part,
            "state": "expired",
            "offset": offset,
            "nextOffset": offset,
            "hasMore": false,
            "availableBytes": 0,
            "dataBase64": "",
        })
    };
    Some(v4_conditional_read_response(
        method, headers, &data, request_id,
    ))
}

fn synthesize_terminal_sse_line(snapshot: &DurableSnapshot) -> String {
    let mut terminal_payload = Map::new();
    terminal_payload.insert("type".to_owned(), Value::String("done".to_owned()));
    terminal_payload.insert("status".to_owned(), Value::String(snapshot.status.clone()));
    if !snapshot.content.is_empty() {
        terminal_payload.insert(
            "content".to_owned(),
            Value::String(snapshot.content.clone()),
        );
    }
    if !snapshot.thinking.is_empty() {
        terminal_payload.insert(
            "thinking".to_owned(),
            Value::String(snapshot.thinking.clone()),
        );
    }
    if let Some(err) = &snapshot.error {
        terminal_payload.insert("error".to_owned(), err.clone());
    }
    if snapshot.completed_at_ms != 0 {
        terminal_payload.insert(
            "finishedAt".to_owned(),
            json!((snapshot.completed_at_ms as f64) / 1000.0),
        );
    }
    if let Some(reason) = snapshot
        .metadata
        .get("finishReason")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        terminal_payload.insert("finishReason".to_owned(), Value::String(reason.to_owned()));
    }
    let line = serde_json::to_string(&Value::Object(terminal_payload))
        .unwrap_or_else(|_| "{\"type\":\"done\"}".into());
    format!("data: {line}\n\n")
}

pub(super) async fn handle_task_stream(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    task_id: &str,
    query: Option<&str>,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let requested_cursor = safe_replay_cursor(query);
    let mut native_snapshot = None;
    if let Some(attempt) = tofu_contracts::conversation_task_read::attempt_id(task_id) {
        match current_attempt::read(
            routes,
            owner,
            task_id,
            attempt,
            current_attempt::View::CurrentOrDurable,
        )
        .await
        {
            Ok(current_attempt::Read::Snapshot(snapshot)) => native_snapshot = Some(snapshot),
            Ok(current_attempt::Read::Missing) => {
                return Some(v4_not_found(method, "Task not found", path, request_id));
            }
            Ok(current_attempt::Read::Fallback) => {}
            Err(error) => {
                return Some(v4_storage_problem(method, &error, path, request_id, false));
            }
        }
    }
    let (owned, is_active, native_terminal) = match native_snapshot {
        Some(snapshot) if snapshot.is_terminal() => (None, false, Some(snapshot)),
        Some(_) => (None, true, None),
        None => {
            let owned = match owned_task_replay_record(routes, task_id, owner, true, true).await {
                Ok(res) => res,
                Err(_) => {
                    return Some(v4_problem(
                        method,
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "internal_error",
                        "Internal server error",
                        "Internal server error",
                        path,
                        request_id,
                    ));
                }
            };
            let is_active = has_active_worker_for_task(routes, owner, task_id).await;
            (owned, is_active, None)
        }
    };
    if owned.is_none() && !is_active && native_terminal.is_none() {
        return Some(v4_not_found(method, "Task not found", path, request_id));
    }

    if *method == Method::HEAD {
        return Some(
            Response::builder()
                .status(StatusCode::OK)
                .header(CONTENT_TYPE, "text/event-stream; charset=utf-8")
                .header(CACHE_CONTROL, "no-cache")
                .header("X-Accel-Buffering", "no")
                .header("X-Request-Id", request_id)
                .body(full_body(Bytes::new()))
                .unwrap(),
        );
    }

    // Fast path for terminal tasks with small replay windows: emit directly without spawning.
    if !is_active {
        if let Some((ref record, updated_at_ms)) = owned {
            let bounds = read_event_bounds(routes, task_id)
                .await
                .unwrap_or((0, 0, 0));
            if let Ok(snapshot) =
                DurableSnapshot::from_record(task_id, owner, record, updated_at_ms, bounds)
            {
                if snapshot.is_terminal() && snapshot.retained_count <= 128 {
                    let base_cursor = snapshot.base_cursor;
                    let boundary = snapshot.next_cursor;
                    let effective = requested_cursor.min(boundary).max(base_cursor);
                    let mut sse_out = String::new();
                    let mut saw_terminal_event = false;
                    if effective < boundary {
                        if let Ok(rows) = read_durable_events(
                            routes,
                            task_id,
                            effective - 1,
                            DURABLE_CHAT_REPLAY_FETCH_LIMIT,
                        )
                        .await
                        {
                            for (seq, val) in rows {
                                let Some(obj) = val.as_object() else {
                                    continue;
                                };
                                let mut ev = obj.clone();
                                ev.insert("seq".to_owned(), Value::from(seq));
                                let is_term = ev
                                    .get("type")
                                    .and_then(Value::as_str)
                                    .is_some_and(|t| TERMINAL_EVENT_TYPES.contains(&t));
                                let line = serde_json::to_string(&Value::Object(ev))
                                    .unwrap_or_else(|_| "{}".into());
                                sse_out.push_str(&format!("id: {seq}\ndata: {line}\n\n"));
                                if is_term {
                                    saw_terminal_event = true;
                                    break;
                                }
                            }
                        }
                    }
                    if !saw_terminal_event {
                        sse_out.push_str(&synthesize_terminal_sse_line(&snapshot));
                    }
                    return Some(
                        Response::builder()
                            .status(StatusCode::OK)
                            .header(CONTENT_TYPE, "text/event-stream; charset=utf-8")
                            .header(CACHE_CONTROL, "no-cache")
                            .header("X-Accel-Buffering", "no")
                            .header("X-Request-Id", request_id)
                            .body(full_body(Bytes::from(sse_out.into_bytes())))
                            .unwrap(),
                    );
                }
            }
        }
    }

    // Live streaming SSE path: tail `event.list` + wake broker until terminal or disconnect.
    let (tx, rx) = mpsc::channel::<Bytes>(32);
    let store = routes.store_arc();
    let task_id_owned = task_id.to_owned();
    tokio::spawn(async move {
        let notifier = task_notifier(&task_id_owned);
        let mut cursor = native_terminal.as_ref().map_or(requested_cursor, |snapshot| {
            requested_cursor.min(snapshot.next_cursor).max(snapshot.base_cursor)
        });
        let mut settled = false;
        let mut last_heartbeat = tokio::time::Instant::now();
        let poll_interval = Duration::from_millis(200);
        let heartbeat_interval = Duration::from_secs(15);

        loop {
            if tx.is_closed() {
                break;
            }
            if let Some(snapshot) = &native_terminal {
                if cursor >= snapshot.next_cursor {
                    let _ = tx.send(Bytes::from(synthesize_terminal_sse_line(snapshot))).await;
                    break;
                }
            }
            let tid_q = task_id_owned.clone();
            let store_q = Arc::clone(&store);
            let after_seq = cursor - 1;
            let page = tokio::task::spawn_blocking(move || {
                let mut p = Map::new();
                p.insert("task_id".to_owned(), Value::String(tid_q));
                p.insert("after_sequence".to_owned(), Value::from(after_seq));
                p.insert("limit".to_owned(), Value::from(64));
                store_q.query("event.list", &p)
            })
            .await;

            let read_succeeded = matches!(&page, Ok(Ok(Value::Array(_) | Value::Object(_))));
            let mut saw_any = false;
            let mut saw_terminal = false;
            if let Ok(Ok(raw)) = page {
                let rows: Vec<Value> = match raw {
                    Value::Array(arr) => arr,
                    Value::Object(obj) => obj
                        .get("events")
                        .or_else(|| obj.get("items"))
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default(),
                    _ => Vec::new(),
                };
                for row in rows {
                    let Some(obj) = row.as_object() else { continue };
                    let seq = obj
                        .get("sequence")
                        .or_else(|| obj.get("seq"))
                        .and_then(Value::as_i64)
                        .unwrap_or(cursor);
                    if native_terminal.as_ref().is_some_and(|snapshot| seq >= snapshot.next_cursor) {
                        break;
                    }
                    let payload = obj
                        .get("event")
                        .or_else(|| obj.get("payload"))
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_else(|| obj.clone());
                    let mut ev = payload;
                    ev.insert("seq".to_owned(), Value::from(seq));
                    let is_term = ev
                        .get("type")
                        .and_then(Value::as_str)
                        .is_some_and(|t| TERMINAL_EVENT_TYPES.contains(&t));
                    let line =
                        serde_json::to_string(&Value::Object(ev)).unwrap_or_else(|_| "{}".into());
                    if tx
                        .send(Bytes::from(format!("id: {seq}\ndata: {line}\n\n")))
                        .await
                        .is_err()
                    {
                        return;
                    }
                    cursor = seq + 1;
                    saw_any = true;
                    last_heartbeat = tokio::time::Instant::now();
                    if is_term {
                        saw_terminal = true;
                        break;
                    }
                }
            }
            if saw_terminal {
                break;
            }
            if saw_any {
                continue;
            }

            if let Some(snapshot) = &native_terminal {
                if read_succeeded {
                    let _ = tx.send(Bytes::from(synthesize_terminal_sse_line(snapshot))).await;
                }
                break;
            }

            // Check whether durable task record has settled to a terminal status.
            let tid_s = task_id_owned.clone();
            let store_s = Arc::clone(&store);
            let rec_res = tokio::task::spawn_blocking(move || {
                let mut p = Map::new();
                p.insert("key".to_owned(), Value::String(tid_s));
                p.insert("user_id".to_owned(), Value::from(owner));
                p.insert("include_terminal_payload".to_owned(), Value::Bool(true));
                p.insert("include_metadata".to_owned(), Value::Bool(true));
                store_s.query("task_results.replay_get", &p)
            })
            .await;

            if let Ok(Ok(Value::Object(wrapper))) = rec_res {
                let rec = wrapper.get("record").and_then(Value::as_object).unwrap_or(&wrapper);
                let st = rec
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if TERMINAL_STATUSES.contains(&st.as_str()) {
                    if !settled {
                        settled = true;
                        continue;
                    }
                    let mut term = Map::new();
                    term.insert("type".to_owned(), Value::String("done".to_owned()));
                    term.insert("status".to_owned(), Value::String(st));
                    if let Some(c) = rec.get("content").and_then(Value::as_str) {
                        if !c.is_empty() {
                            term.insert("content".to_owned(), Value::String(c.to_owned()));
                        }
                    }
                    if let Some(err) = rec.get("error").filter(|v| !v.is_null()) {
                        term.insert("error".to_owned(), err.clone());
                    }
                    let line = serde_json::to_string(&Value::Object(term))
                        .unwrap_or_else(|_| "{\"type\":\"done\"}".into());
                    let _ = tx.send(Bytes::from(format!("data: {line}\n\n"))).await;
                    break;
                }
            }

            if last_heartbeat.elapsed() >= heartbeat_interval {
                if tx
                    .send(Bytes::from_static(b": heartbeat\n\n"))
                    .await
                    .is_err()
                {
                    return;
                }
                last_heartbeat = tokio::time::Instant::now();
            }

            tokio::select! {
                _ = notifier.notified() => {}
                _ = tokio::time::sleep(poll_interval) => {}
            }
        }
    });

    Some(sse_channel_response(rx, request_id, &[]))
}

async fn handle_task_abort(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    task_id: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    match owned_task_replay_record(routes, task_id, owner, false, false).await {
        Ok(Some((record, _)))
            if matches!(
                record.get("status").and_then(Value::as_str),
                Some("running" | "pending")
            ) => {}
        Ok(_) => return Some(v4_not_found(method, "Task not found", path, request_id)),
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    }
    let payload = json!({"task_id":task_id, "user_id":owner, "source":"user"});
    let command_id = format!("headless-task:{task_id}:stop");
    let receipt = match routes.command(
        "task_results.abort",
        payload.as_object().expect("task stop payload").clone(),
        Some(command_id),
    ).await {
        Ok(receipt) => receipt,
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    };
    if receipt["signaled"] == false {
        return Some(v4_not_found(method, "Task not found", path, request_id));
    }
    if receipt["signaled"] != true || !receipt["changed"].is_boolean() {
        return Some(v4_problem(
            method, StatusCode::SERVICE_UNAVAILABLE, "execution_unavailable",
            "Execution unavailable", "Storage did not confirm the Stop request.",
            path, request_id,
        ));
    }
    mark_task_abort_requested(owner, task_id);
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({"aborted":true, "task_id":task_id, "status":"aborted"}),
        request_id,
    ))
}

#[cfg(test)]
mod execution_port_tests {
    use super::*;
    use crate::auth::AuthContext;
    use crate::routes::execution::{TaskExecutionFailure, TaskExecutionPort};
    use crate::routes::{ApiStoragePort, NativeRoutes, RouteStorageError};

    struct NoopStore;

    impl ApiStoragePort for NoopStore {
        fn query(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            Err(RouteStorageError::new(
                "database_unavailable",
                "test store has no rows",
                false,
                None,
                None,
            ))
        }

        fn command(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            Err(RouteStorageError::new(
                "database_unavailable",
                "test store has no rows",
                false,
                None,
                None,
            ))
        }
    }

    #[derive(Default)]
    struct RecordingPort {
        started: Mutex<Vec<(i64, Value)>>,
        aborted: Mutex<Vec<(i64, String)>>,
    }

    impl TaskExecutionPort for RecordingPort {
        fn start_task(
            &self,
            owner_user_id: i64,
            body: &Value,
        ) -> Result<Value, TaskExecutionFailure> {
            self.started
                .lock()
                .unwrap()
                .push((owner_user_id, body.clone()));
            Ok(json!({"taskId": "native-task", "kind": "native-turn", "deduped": false}))
        }

        fn abort_task(
            &self,
            owner_user_id: i64,
            task_id: &str,
        ) -> Result<Value, TaskExecutionFailure> {
            self.aborted
                .lock()
                .unwrap()
                .push((owner_user_id, task_id.to_owned()));
            Ok(json!({"aborted": true, "taskId": task_id}))
        }

        fn snapshot_tasks(&self, owner_user_id: i64) -> Value {
            json!([{
                "id": "native-task",
                "kind": "native-turn",
                "status": "running",
                "owner": owner_user_id,
            }])
        }
    }

    fn principal() -> AuthContext {
        AuthContext {
            key_id: "k-7".into(),
            name: "user-7".into(),
            scopes: ["tasks"].into_iter().map(str::to_owned).collect(),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(7),
            account_user_id: String::new(),
            tenant_id: None,
        }
        .validate()
        .unwrap()
    }

    fn routes(port: Arc<RecordingPort>) -> Arc<NativeRoutes> {
        NativeRoutes::with_store(Arc::new(NoopStore)).with_task_execution(port)
    }

    fn json_headers() -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, "application/json".parse().unwrap());
        headers
    }

    #[tokio::test]
    async fn start_is_delegated_after_authentication() {
        let port = Arc::new(RecordingPort::default());
        let routes = routes(Arc::clone(&port));
        let body = json!({"kind": "native-turn", "taskId": "native-task"});
        let response = handle(
            &routes,
            &Method::POST,
            "/api/v4/tasks/start",
            None,
            &json_headers(),
            body.to_string().as_bytes(),
            Some(&principal()),
            "req-1",
        )
        .await
        .expect("start is a native route");
        assert_eq!(response.status(), StatusCode::OK);
        let recorded = port.started.lock().unwrap().clone();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].0, 7);
        assert_eq!(recorded[0].1["kind"], "native-turn");
    }

    #[tokio::test]
    async fn abort_is_delegated_before_the_durable_row_path() {
        let port = Arc::new(RecordingPort::default());
        let routes = routes(Arc::clone(&port));
        let response = handle(
            &routes,
            &Method::POST,
            "/api/v4/tasks/native-task/abort",
            None,
            &HeaderMap::new(),
            b"",
            Some(&principal()),
            "req-2",
        )
        .await
        .expect("abort is a native route");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            port.aborted.lock().unwrap().as_slice(),
            &[(7, "native-task".to_owned())]
        );
    }

    #[tokio::test]
    async fn task_list_serves_the_resident_snapshot() {
        let port = Arc::new(RecordingPort::default());
        let routes = routes(Arc::clone(&port));
        let response = handle(
            &routes,
            &Method::GET,
            "/api/v4/tasks",
            Some("status=running&limit=10"),
            &HeaderMap::new(),
            b"",
            Some(&principal()),
            "req-list",
        )
        .await
        .expect("list is a native route");
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn a_port_refusal_is_rendered_as_a_typed_problem() {
        struct RefusingPort;
        impl TaskExecutionPort for RefusingPort {
            fn start_task(
                &self,
                _owner_user_id: i64,
                _body: &Value,
            ) -> Result<Value, TaskExecutionFailure> {
                Err(TaskExecutionFailure::new(
                    StatusCode::NOT_IMPLEMENTED,
                    "execution_operation_unsupported",
                    "Execution operation unsupported",
                    "no retained Python fallback",
                ))
            }

            fn abort_task(
                &self,
                _owner_user_id: i64,
                task_id: &str,
            ) -> Result<Value, TaskExecutionFailure> {
                Err(TaskExecutionFailure::not_found(task_id))
            }
        }
        let routes = NativeRoutes::with_store(Arc::new(NoopStore))
            .with_task_execution(Arc::new(RefusingPort));
        let response = handle(
            &routes,
            &Method::POST,
            "/api/v4/tasks/start",
            None,
            &json_headers(),
            b"{}",
            Some(&principal()),
            "req-3",
        )
        .await
        .expect("start is a native route");
        assert_eq!(response.status(), StatusCode::NOT_IMPLEMENTED);
    }
}
