//! Native Rust handlers for task registry reads and controls, durable task
//! state, cursor event replay, turn traces, and request inspector reads:
//! - `GET` / `HEAD` `/api/v4/tasks`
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

mod conversation_wire;
mod current_attempt;
mod native_trace;
mod round_receipt;
use crate::auth::AuthContext;
use crate::routes::http_client::sse_channel_response;
use crate::routes::{
    parse_json_body, percent_decode_segment, query_param, require_owner_id, v4_bad_request,
    v4_conditional_read_response, v4_forbidden, v4_internal_error, v4_json_response,
    v4_native_runtime_unavailable, v4_not_found, v4_problem, v4_storage_problem, v4_unauthorized,
    NativeRoutes, RouteStorageError,
};
use crate::{full_body, BoxBody};
use bytes::Bytes;
use http::header::{CACHE_CONTROL, CONTENT_TYPE};
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;
use tokio::sync::{mpsc, Notify};

mod archive_and_trace;
mod event_folding;
mod lifecycle_handlers;
mod stream_and_replay;

use archive_and_trace::{
    compact_trace_document, handle_task_raw_archive, handle_task_request_payload,
    handle_task_trace, persisted_task_accessible, read_persisted_task_trace,
};
use event_folding::{
    handle_task_requests, inspector_child_belongs_to_parent, round_key_str, shared_prefix_len,
    snapshot_kind, wire_projection_payload, StructuralEventRow,
};
pub(super) use lifecycle_handlers::owned_task_replay_record;
use lifecycle_handlers::{
    apply_turn_projection, bound_attempt, event_bounds, handle_by_conv, handle_conv_wire,
    handle_get_task, handle_task_abort, has_active_worker_for_task, json_i64, json_object,
    nonneg_i64, parse_task_read_view, read_event_bounds, DurableSnapshot,
};
use stream_and_replay::handle_task_events;
pub(super) use stream_and_replay::{
    handle_task_stream, project_bounded_replay_payload, read_durable_events, safe_replay_cursor,
    MAX_DURABLE_EVENT_READ,
};

fn task_stream_notifiers() -> &'static Mutex<HashMap<(i64, String), Weak<Notify>>> {
    static MAP: OnceLock<Mutex<HashMap<(i64, String), Weak<Notify>>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

fn task_abort_flags() -> &'static Mutex<HashSet<(i64, String)>> {
    static SET: OnceLock<Mutex<HashSet<(i64, String)>>> = OnceLock::new();
    SET.get_or_init(|| Mutex::new(HashSet::new()))
}

pub(crate) fn task_notifier(owner: i64, task_id: &str) -> Arc<Notify> {
    let key = (owner, task_id.to_owned());
    let mut guard = task_stream_notifiers()
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    if let Some(existing) = guard.get(&key).and_then(Weak::upgrade) {
        return existing;
    }
    if guard.len() > 64 {
        guard.retain(|_, weak| weak.strong_count() > 0);
    }
    let notify = Arc::new(Notify::new());
    guard.insert(key, Arc::downgrade(&notify));
    notify
}

pub(super) fn prune_dead_task_notifier(owner: i64, task_id: &str) {
    let key = (owner, task_id.to_owned());
    let mut guard = task_stream_notifiers()
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    if guard.get(&key).is_some_and(|weak| weak.strong_count() == 0) {
        guard.remove(&key);
    }
}

pub(crate) fn wake_task_stream(owner: i64, task_id: &str) {
    let key = (owner, task_id.to_owned());
    let notifier = {
        let mut guard = task_stream_notifiers()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        match guard.get(&key) {
            Some(weak) => match weak.upgrade() {
                Some(notify) => Some(notify),
                None => {
                    guard.remove(&key);
                    None
                }
            },
            None => None,
        }
    };
    if let Some(n) = notifier {
        n.notify_waiters();
    }
}

/// Wake every currently attached live task SSE stream after a durable storage
/// commit notification from [`crate::conversation_sse::ConversationWakeBroker`].
pub(crate) fn wake_all_task_streams() {
    let live: Vec<Arc<Notify>> = {
        let mut guard = task_stream_notifiers()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if guard.is_empty() {
            return;
        }
        let mut out = Vec::with_capacity(guard.len());
        guard.retain(|_, weak| match weak.upgrade() {
            Some(notify) => {
                out.push(notify);
                true
            }
            None => false,
        });
        out
    };
    for notify in live {
        notify.notify_waiters();
    }
}

pub(crate) fn mark_task_abort_requested(owner: i64, task_id: &str) {
    task_abort_flags()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert((owner, task_id.to_owned()));
    wake_task_stream(owner, task_id);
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

const FORBIDDEN_PUBLIC_TASK_START_KEYS: &[&str] = &[
    "headlessCheckpoint",
    "headlessRoute",
    "sessionRole",
    "session_role",
    "dagNodeId",
    "dag_node_id",
    "dagRevision",
    "dag_revision",
    "dagSpawnAttempt",
    "dag_spawn_attempt",
    "dagCoordinatorWake",
    "dagLaneBranch",
    "dagWorktreeBase",
    "dagIsolation",
    "workerReadOnly",
    "writeScopes",
    "readScopes",
    "acceptanceChecks",
    "worktreePath",
    "worktree_path",
    "isolatedWorktree",
    "workerClaim",
    "projectPath",
    "project_path",
    "desktopEnabled",
    "desktop_enabled",
];

const FORBIDDEN_PUBLIC_TASK_PROVIDER_KEYS: &[&str] = &[
    "baseUrl",
    "base_url",
    "apiKey",
    "api_key",
    "extraHeaders",
    "extra_headers",
    "wireModel",
    "wire_model",
    "tools",
];

fn reject_privileged_task_start_fields(obj: &Map<String, Value>) -> Result<(), String> {
    for key in obj.keys() {
        if key.starts_with('_') || FORBIDDEN_PUBLIC_TASK_START_KEYS.contains(&key.as_str()) {
            return Err(format!(
                "`{key}`: Privileged internal execution fields cannot be supplied on public task start."
            ));
        }
    }
    if let Some(provider_val) = obj.get("provider").filter(|v| !v.is_null()) {
        let Some(provider_obj) = provider_val.as_object() else {
            return Err("`provider` must be an object".to_owned());
        };
        for key in provider_obj.keys() {
            if key.starts_with('_') || FORBIDDEN_PUBLIC_TASK_PROVIDER_KEYS.contains(&key.as_str()) {
                return Err(format!(
                    "`provider.{key}`: Provider endpoint/credential overrides cannot be supplied on public task start."
                ));
            }
        }
    }
    Ok(())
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

#[inline(never)]
pub(crate) fn handle<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    path: &'a str,
    query: Option<&'a str>,
    headers: &'a HeaderMap,
    body: &'a [u8],
    principal: Option<&'a AuthContext>,
    request_id: &'a str,
) -> crate::routes::DispatchFuture<'a> {
    Box::pin(handle_inner(
        routes, method, path, query, headers, body, principal, request_id,
    ))
}

async fn handle_inner(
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
            if let Err(msg) = reject_privileged_task_start_fields(&parsed) {
                return Some(v4_bad_request(method, &msg, path, request_id));
            }
            if let Some(execution) = routes.task_execution() {
                let execution = Arc::clone(execution);
                let body_value = Value::Object(parsed);
                let started =
                    crate::spawn_blocking(move || execution.start_task(owner_id, &body_value))
                        .await;
                return Some(match started {
                    Ok(Ok(data)) => v4_json_response(method, StatusCode::OK, &data, request_id),
                    Ok(Err(error)) => v4_problem(
                        method,
                        error.status,
                        &error.code,
                        &error.title,
                        &error.detail,
                        path,
                        request_id,
                    ),
                    Err(_) => {
                        v4_internal_error(method, "Task start execution failed", path, request_id)
                    }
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
            let mut rows = if let Some(execution) = routes.task_execution() {
                let execution = Arc::clone(execution);
                match crate::spawn_blocking(move || execution.snapshot_tasks(owner_id)).await {
                    Ok(Ok(rows)) => rows,
                    Ok(Err(error)) => {
                        return Some(v4_problem(
                            method,
                            error.status,
                            &error.code,
                            &error.title,
                            &error.detail,
                            path,
                            request_id,
                        ));
                    }
                    Err(_) => {
                        return Some(v4_internal_error(
                            method,
                            "Task snapshot lookup failed",
                            path,
                            request_id,
                        ));
                    }
                }
            } else {
                Vec::new()
            };
            let filter = |name| query_param(query, name).filter(|value| !value.is_empty());
            let kind = filter("kind");
            let status = filter("status");
            let direction = filter("direction");
            let lang = filter("lang");
            if kind.is_some() || status.is_some() || direction.is_some() || lang.is_some() {
                rows.retain(|row| {
                    kind.as_deref()
                        .is_none_or(|kind| row["kind"].as_str() == Some(kind))
                        && status
                            .as_deref()
                            .is_none_or(|status| row["status"].as_str() == Some(status))
                        && direction.as_deref().is_none_or(|direction| {
                            row["meta"]["direction"].as_str() == Some(direction)
                        })
                        && lang
                            .as_deref()
                            .is_none_or(|lang| row["meta"]["lang"].as_str() == Some(lang))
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
                let execution = Arc::clone(execution);
                let removed =
                    crate::spawn_blocking(move || execution.remove_task(owner_id, &task_id)).await;
                Some(match removed {
                    Ok(Ok(data)) => v4_json_response(method, StatusCode::OK, &data, request_id),
                    Ok(Err(error)) => v4_problem(
                        method,
                        error.status,
                        &error.code,
                        &error.title,
                        &error.detail,
                        path,
                        request_id,
                    ),
                    Err(_) => v4_internal_error(method, "Task removal failed", path, request_id),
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
                return Some(
                    super::conversations_ext::abort_attempt(
                        routes,
                        owner,
                        attempt_id,
                        method,
                        path,
                        request_id,
                        super::conversations_ext::AttemptAbortView::Task(&task_id),
                    )
                    .await,
                );
            }
            if let Some(execution) = routes.task_execution() {
                let Some(owner_id) = require_owner_id(principal) else {
                    return Some(v4_unauthorized(method, path, request_id));
                };
                let execution = Arc::clone(execution);
                let abort_task_id = task_id.clone();
                let aborted =
                    crate::spawn_blocking(move || execution.abort_task(owner_id, &abort_task_id))
                        .await;
                match aborted {
                    Ok(Ok(data)) => {
                        return Some(v4_json_response(method, StatusCode::OK, &data, request_id))
                    }
                    Ok(Err(error)) if error.status == StatusCode::NOT_FOUND => {}
                    Ok(Err(error)) => {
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
                    Err(_) => {
                        return Some(v4_internal_error(
                            method,
                            "Task abort execution failed",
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
                body,
                headers,
                true,
                false,
                Some(&["call_id", "content", "is_error"]),
            ) {
                Ok(body) => Value::Object(body),
                Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
            };
            let execution = Arc::clone(execution);
            let answered = crate::spawn_blocking(move || {
                execution.answer_client_tool(owner_id, &task_id, &body)
            })
            .await;
            Some(match answered {
                Ok(Ok(data)) => v4_json_response(method, StatusCode::OK, &data, request_id),
                Ok(Err(error)) => v4_problem(
                    method,
                    error.status,
                    &error.code,
                    &error.title,
                    &error.detail,
                    path,
                    request_id,
                ),
                Err(_) => v4_internal_error(
                    method,
                    "Client tool result delivery failed",
                    path,
                    request_id,
                ),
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

        fn snapshot_tasks(&self, owner_user_id: i64) -> Result<Vec<Value>, TaskExecutionFailure> {
            Ok(vec![json!({
                "id": "native-task",
                "kind": "native-turn",
                "status": "running",
                "owner": owner_user_id,
            })])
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

    #[test]
    fn task_stream_notifiers_reclaim_dropped_entries() {
        let owner = 42_i64;
        let shared_id = "weak-notifier-test-reuse";
        let shared_key = (owner, shared_id.to_owned());
        let first = task_notifier(owner, shared_id);
        let second = task_notifier(owner, shared_id);
        assert!(Arc::ptr_eq(&first, &second));

        // Active entry must survive pruning.
        prune_dead_task_notifier(owner, shared_id);
        assert!(task_stream_notifiers()
            .lock()
            .unwrap()
            .contains_key(&shared_key));

        drop(first);
        prune_dead_task_notifier(owner, shared_id);
        assert!(task_stream_notifiers()
            .lock()
            .unwrap()
            .contains_key(&shared_key));

        drop(second);
        // `wake_task_stream` removes dead entries when upgrade returns None.
        wake_task_stream(owner, shared_id);
        assert!(!task_stream_notifiers()
            .lock()
            .unwrap()
            .contains_key(&shared_key));

        // `prune_dead_task_notifier` removes dead entries directly on stream drop.
        let prune_id = "weak-notifier-test-prune";
        let prune_key = (owner, prune_id.to_owned());
        let live = task_notifier(owner, prune_id);
        drop(live);
        prune_dead_task_notifier(owner, prune_id);
        assert!(!task_stream_notifiers()
            .lock()
            .unwrap()
            .contains_key(&prune_key));

        // Exceeding 64 entries opportunistically sweeps dead Weak entries so the
        // map cannot grow unbounded even without explicit per-stream pruning.
        let mut stale_ids = Vec::with_capacity(100);
        for idx in 0..100 {
            let id = format!("weak-notifier-test-bulk-{idx}");
            let _ = task_notifier(owner, &id);
            stale_ids.push(id);
        }
        {
            let map = task_stream_notifiers().lock().unwrap();
            assert!(
                !map.contains_key(&(owner, stale_ids[0].clone())),
                "oldest dead notifier should have been swept once map exceeded 64 entries"
            );
            let remaining = stale_ids
                .iter()
                .filter(|id| map.contains_key(&(owner, (*id).clone())))
                .count();
            assert!(
                remaining <= 64,
                "expected dead notifiers to stay bounded (<= 64), found {remaining}"
            );
        }
        for id in &stale_ids {
            prune_dead_task_notifier(owner, id);
        }
    }

    #[tokio::test]
    async fn task_stream_notifiers_isolate_distinct_owners() {
        use futures_util::FutureExt;

        let task_id = "cross-owner-notifier-isolation-t1";
        let owner_a = 1_i64;
        let owner_b = 2_i64;
        let notify_a = task_notifier(owner_a, task_id);
        let notify_b = task_notifier(owner_b, task_id);
        assert!(
            !Arc::ptr_eq(&notify_a, &notify_b),
            "distinct owners sharing a task_id must not share a Notify handle"
        );

        let mut wait_a = Box::pin(notify_a.notified());
        wait_a.as_mut().enable();
        let mut wait_b = Box::pin(notify_b.notified());
        wait_b.as_mut().enable();

        wake_task_stream(owner_a, task_id);
        assert!(
            wait_a.now_or_never().is_some(),
            "waking owner {owner_a} must wake its own task stream"
        );
        assert!(
            wait_b.as_mut().now_or_never().is_none(),
            "waking owner {owner_a} must not wake owner {owner_b}"
        );

        // `mark_task_abort_requested` for owner_a must also stay isolated from owner_b.
        mark_task_abort_requested(owner_a, task_id);
        assert!(
            wait_b.as_mut().now_or_never().is_none(),
            "aborting owner {owner_a} must not wake owner {owner_b}"
        );
        clear_task_abort_requested(owner_a, task_id);

        wake_task_stream(owner_b, task_id);
        assert!(
            wait_b.now_or_never().is_some(),
            "waking owner {owner_b} must wake owner {owner_b}'s task stream"
        );

        drop((notify_a, notify_b));
        prune_dead_task_notifier(owner_a, task_id);
        prune_dead_task_notifier(owner_b, task_id);
    }
}
