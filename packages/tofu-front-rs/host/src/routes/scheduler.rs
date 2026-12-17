//! Native Rust handlers for scheduled jobs, poll logs, proactive status, and
//! timer reads/controls (mirrors `packages/tofu-front-rs/host/src/routes` +
//! `packages/tofu-scheduler/src/{manager,cron,proactive,authority}.py` +
//! `packages/tofu-scheduler/src`):
//! - `GET` / `HEAD` `/api/v4/scheduler/tasks`
//! - `GET` / `HEAD` `/api/v4/scheduler/tasks/{task_id}`
//! - `GET` / `HEAD` `/api/v4/scheduler/tasks/{task_id}/history`
//! - `GET` / `HEAD` `/api/v4/scheduler/tasks/{task_id}/poll-log`
//! - `GET` / `HEAD` `/api/v4/scheduler/proactive/status`
//! - `POST` `/api/v4/scheduler/tasks/{task_id}/pause`
//! - `POST` `/api/v4/scheduler/tasks/{task_id}/resume`
//! - `POST` `/api/v4/scheduler/tasks/{task_id}/trigger`
//! - `DELETE` `/api/v4/scheduler/tasks/{task_id}`
//! - `GET` / `HEAD` `/api/v4/timer/list`
//! - `GET` / `HEAD` `/api/v4/timer/{timer_id}/status`
//! - `POST` `/api/v4/timer/{timer_id}/cancel`
//! - `POST` `/api/v4/timer/{timer_id}/check`
//! - `POST` `/api/v4/timer/{timer_id}/trigger`
//!
//! History projects the latest recorded run or agent attempt from the task
//! row. Triggering a live agent turn is owned by the
//! resident execution host; without that composition the route reports a
//! typed conflict instead of a missing route.

use crate::auth::AuthContext;
use crate::routes::{
    civil_from_unix_secs, local_iso_now, local_now, percent_decode_segment, query_param,
    random_hex, require_owner_id, sorted_json_sha256_hex, unix_secs_from_civil, v4_bad_request,
    v4_conditional_read_response, v4_forbidden, v4_internal_error, v4_json_response, v4_not_found,
    v4_problem, v4_problem_with_code, v4_storage_problem, v4_unauthorized, CivilDateTime,
    NativeRoutes, RouteStorageError,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::sync::Arc;
use tofu_contracts::scheduler_owner_control::{OwnerControl, OWNER_CONTROL, OWNER_DELETE};

mod creator_view;
mod manual_trigger;
mod timer_check;
#[cfg(unix)]
mod timer_workspace;

const TIMER_LIST_PAGE_SIZE: usize = 50;
/// `failureBackoffMilliseconds` from `contracts/durable_worker_runtime_v1.json`
/// (matches `tofu_core_rs::engine::serve::FAILURE_BACKOFF_MS`; `tofu-front-host`
/// does not depend on `tofu-core-rs`).
const FAILURE_BACKOFF_MS: u64 = 1_000;
const DOW_NAMES: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
/// Matches `tofu_db::receipt::MAX_RECEIPT_COMMAND_ID_BYTES` and SQL authority's
/// 200-char receipt `command_id` limit (stricter than storage.v2's 256-byte wire limit).
const MAX_RECEIPT_COMMAND_ID_BYTES: usize = 200;

fn scheduler_command_id(
    operation: &str,
    kind: &str,
    owner_user_id: i64,
    task_id: &str,
    suffix: &str,
) -> String {
    let mut envelope = Map::with_capacity(4);
    envelope.insert("operation".to_owned(), Value::String(operation.to_owned()));
    envelope.insert("owner_user_id".to_owned(), Value::from(owner_user_id));
    envelope.insert("suffix".to_owned(), Value::String(suffix.to_owned()));
    envelope.insert("task_id".to_owned(), Value::String(task_id.to_owned()));
    let digest = sorted_json_sha256_hex(&Value::Object(envelope));
    let candidate = format!("{kind}:{task_id}:{suffix}:{}", &digest[..16]);
    if candidate.len() <= MAX_RECEIPT_COMMAND_ID_BYTES
        && !candidate.bytes().any(|b| b.is_ascii_control())
    {
        return candidate;
    }
    let fallback = format!("{kind}:{owner_user_id}:{digest}");
    if fallback.len() <= MAX_RECEIPT_COMMAND_ID_BYTES
        && !fallback.bytes().any(|b| b.is_ascii_control())
    {
        fallback
    } else {
        let scope_digest =
            sorted_json_sha256_hex(&json!([kind, operation, owner_user_id, task_id, suffix]));
        format!("scheduler:{owner_user_id}:{scope_digest}:{digest}")
    }
}

enum SchedulerRoute {
    ListTasks,
    GetTask(String),
    TaskHistory(String),
    PollLog(String),
    ProactiveStatus,
    PauseTask(String),
    ResumeTask(String),
    TriggerTask(String),
    DeleteTask(String),
    TimerList,
    TimerStatus(String),
    TimerCancel(String),
    TimerCheck(String),
    TimerTrigger(String),
}

fn match_route(method: &Method, path: &str) -> Option<SchedulerRoute> {
    if path == "/api/v4/scheduler/tasks" && matches!(method, &Method::GET | &Method::HEAD) {
        return Some(SchedulerRoute::ListTasks);
    }
    if path == "/api/v4/scheduler/proactive/status"
        && matches!(method, &Method::GET | &Method::HEAD)
    {
        return Some(SchedulerRoute::ProactiveStatus);
    }
    if path == "/api/v4/timer/list" && matches!(method, &Method::GET | &Method::HEAD) {
        return Some(SchedulerRoute::TimerList);
    }
    if let Some(rest) = path.strip_prefix("/api/v4/scheduler/tasks/") {
        if let Some(raw_id) = rest.strip_suffix("/history") {
            if matches!(method, &Method::GET | &Method::HEAD) && !raw_id.contains('/') {
                return percent_decode_segment(raw_id).map(SchedulerRoute::TaskHistory);
            }
            return None;
        }
        if let Some(raw_id) = rest.strip_suffix("/poll-log") {
            if matches!(method, &Method::GET | &Method::HEAD) && !raw_id.contains('/') {
                return percent_decode_segment(raw_id).map(SchedulerRoute::PollLog);
            }
            return None;
        }
        if let Some(raw_id) = rest.strip_suffix("/pause") {
            if method == Method::POST && !raw_id.contains('/') {
                return percent_decode_segment(raw_id).map(SchedulerRoute::PauseTask);
            }
            return None;
        }
        if let Some(raw_id) = rest.strip_suffix("/resume") {
            if method == Method::POST && !raw_id.contains('/') {
                return percent_decode_segment(raw_id).map(SchedulerRoute::ResumeTask);
            }
            return None;
        }
        if let Some(raw_id) = rest.strip_suffix("/trigger") {
            if method == Method::POST && !raw_id.contains('/') {
                return percent_decode_segment(raw_id).map(SchedulerRoute::TriggerTask);
            }
            return None;
        }
        if !rest.is_empty() && !rest.contains('/') {
            let task_id = percent_decode_segment(rest)?;
            return match *method {
                Method::GET | Method::HEAD => Some(SchedulerRoute::GetTask(task_id)),
                Method::DELETE => Some(SchedulerRoute::DeleteTask(task_id)),
                _ => None,
            };
        }
        return None;
    }
    if let Some(rest) = path.strip_prefix("/api/v4/timer/") {
        if let Some(raw_id) = rest.strip_suffix("/status") {
            if matches!(method, &Method::GET | &Method::HEAD) && !raw_id.contains('/') {
                return percent_decode_segment(raw_id).map(SchedulerRoute::TimerStatus);
            }
            return None;
        }
        if let Some(raw_id) = rest.strip_suffix("/cancel") {
            if method == Method::POST && !raw_id.contains('/') {
                return percent_decode_segment(raw_id).map(SchedulerRoute::TimerCancel);
            }
            return None;
        }
        if let Some(raw_id) = rest.strip_suffix("/check") {
            if method == Method::POST && !raw_id.contains('/') {
                return percent_decode_segment(raw_id).map(SchedulerRoute::TimerCheck);
            }
            return None;
        }
        if let Some(raw_id) = rest.strip_suffix("/trigger") {
            if method == Method::POST && !raw_id.contains('/') {
                return percent_decode_segment(raw_id).map(SchedulerRoute::TimerTrigger);
            }
            return None;
        }
    }
    None
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    matches!(
        match_route(method, path),
        Some(
            SchedulerRoute::PauseTask(_)
                | SchedulerRoute::ResumeTask(_)
                | SchedulerRoute::TriggerTask(_)
                | SchedulerRoute::DeleteTask(_)
                | SchedulerRoute::TimerCancel(_)
                | SchedulerRoute::TimerCheck(_)
                | SchedulerRoute::TimerTrigger(_)
        )
    )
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
    match match_route(method, path)? {
        SchedulerRoute::ListTasks => {
            handle_list_tasks(routes, method, query, headers, principal, request_id).await
        }
        SchedulerRoute::GetTask(task_id) => {
            handle_get_task(
                routes, method, path, &task_id, headers, principal, request_id,
            )
            .await
        }
        SchedulerRoute::TaskHistory(task_id) => Some(
            handle_task_history(
                routes, method, path, &task_id, query, headers, principal, request_id,
            )
            .await,
        ),
        SchedulerRoute::PollLog(task_id) => Some(
            handle_poll_log(
                routes, method, path, &task_id, query, headers, principal, request_id,
            )
            .await,
        ),
        SchedulerRoute::ProactiveStatus => {
            Some(handle_proactive_status(routes, method, headers, principal, request_id).await)
        }
        SchedulerRoute::PauseTask(task_id) => Some(
            handle_control_task(routes, method, path, &task_id, false, principal, request_id).await,
        ),
        SchedulerRoute::ResumeTask(task_id) => Some(
            handle_control_task(routes, method, path, &task_id, true, principal, request_id).await,
        ),
        SchedulerRoute::TriggerTask(task_id) => {
            handle_trigger_task(routes, method, path, &task_id, principal, request_id).await
        }
        SchedulerRoute::DeleteTask(task_id) => {
            Some(handle_delete_task(routes, method, path, &task_id, principal, request_id).await)
        }
        SchedulerRoute::TimerList => {
            Some(handle_timer_list(routes, method, query, headers, principal, request_id).await)
        }
        SchedulerRoute::TimerStatus(timer_id) => Some(
            handle_timer_status(
                routes, method, path, &timer_id, query, headers, principal, request_id,
            )
            .await,
        ),
        SchedulerRoute::TimerCancel(timer_id) => {
            Some(handle_timer_cancel(routes, method, path, &timer_id, principal, request_id).await)
        }
        SchedulerRoute::TimerTrigger(timer_id) => Some(
            handle_timer_delivery(
                routes, method, path, &timer_id, false, principal, request_id,
            )
            .await,
        ),
        SchedulerRoute::TimerCheck(timer_id) => Some(
            handle_timer_delivery(routes, method, path, &timer_id, true, principal, request_id)
                .await,
        ),
    }
}

// ── Cron parsing, next-run computation, and description ───────────────
// Mirrors `packages/tofu-scheduler/src/cron.rs` and `packages/tofu-scheduler/src`.

fn parse_cron_field(field: &str, minimum: i32, maximum: i32) -> Result<BTreeSet<i32>, String> {
    let mut values = BTreeSet::new();
    for raw in field.split(',') {
        let part = raw.trim();
        if part == "*" {
            values.extend(minimum..=maximum);
        } else if let Some(step) = part.strip_prefix("*/") {
            let step = step
                .parse::<i32>()
                .map_err(|_| "Cron step must be a positive integer".to_owned())?;
            if step == 0 {
                return Err("range() arg 3 must not be zero".to_owned());
            }
            let mut value = minimum;
            if step > 0 {
                while value <= maximum {
                    values.insert(value);
                    value += step;
                }
            }
        } else if part.contains('-') {
            let mut pieces = part.split('/');
            let range_part = pieces.next().unwrap_or("");
            let step = match pieces.next() {
                Some(step) => step
                    .parse::<i32>()
                    .map_err(|_| "Cron step must be a positive integer".to_owned())?,
                None => 1,
            };
            let mut numbers = range_part.split('-');
            let start = numbers
                .next()
                .unwrap_or("")
                .parse::<i32>()
                .map_err(|_| format!("Cron field must stay within {minimum}..{maximum}"))?;
            let end = numbers
                .next()
                .unwrap_or("")
                .parse::<i32>()
                .map_err(|_| format!("Cron field must stay within {minimum}..{maximum}"))?;
            if step == 0 {
                return Err("range() arg 3 must not be zero".to_owned());
            }
            let mut value = start;
            if step > 0 {
                while value <= end {
                    values.insert(value);
                    value += step;
                }
            } else {
                while value > end {
                    values.insert(value);
                    value += step;
                }
            }
        } else {
            values.insert(
                part.parse::<i32>()
                    .map_err(|_| format!("Cron field must stay within {minimum}..{maximum}"))?,
            );
        }
    }
    Ok(values)
}

pub(crate) fn next_cron_run(expression: &str, from_dt: CivilDateTime) -> Option<CivilDateTime> {
    let fields: Vec<&str> = expression.split_whitespace().collect();
    if fields.len() != 5 {
        return None;
    }
    let minute_set = parse_cron_field(fields[0], 0, 59).ok()?;
    let hour_set = parse_cron_field(fields[1], 0, 23).ok()?;
    let dom_set = parse_cron_field(fields[2], 1, 31).ok()?;
    let month_set = parse_cron_field(fields[3], 1, 12).ok()?;
    let dow_set = parse_cron_field(fields[4], 0, 6).ok()?;
    let python_dow: BTreeSet<i32> = dow_set.iter().map(|d| (d - 1).rem_euclid(7)).collect();

    let start_base = CivilDateTime {
        second: 0,
        microsecond: 0,
        ..from_dt
    };
    let mut cursor = unix_secs_from_civil(&start_base) + 60;
    let end = cursor + 366 * 86_400;

    while cursor < end {
        let dt = civil_from_unix_secs(cursor, 0);
        let day_ok = month_set.contains(&(dt.month as i32))
            && dom_set.contains(&(dt.day as i32))
            && python_dow.contains(&dt.weekday);
        if !day_ok {
            let secs_into_day = i64::from(dt.hour) * 3_600 + i64::from(dt.minute) * 60;
            cursor += 86_400 - secs_into_day;
            continue;
        }
        if hour_set.contains(&(dt.hour as i32)) && minute_set.contains(&(dt.minute as i32)) {
            return Some(dt);
        }
        cursor += 60;
    }
    None
}

fn describe_cron(expression: &str) -> String {
    let fields: Vec<&str> = expression.split_whitespace().collect();
    if fields.len() != 5 {
        return expression.to_owned();
    }
    let (minute, hour, dom, mon, dow) = (fields[0], fields[1], fields[2], fields[3], fields[4]);
    let mut parts = Vec::new();

    if let Some(step) = minute.strip_prefix("*/") {
        parts.push(if hour == "*" {
            format!("every {step} minutes")
        } else {
            format!("every {step} minutes during hour(s) {hour}")
        });
    } else if minute == "*" {
        parts.push(if hour == "*" {
            "every minute".to_owned()
        } else {
            format!("every minute of hour(s) {hour}")
        });
    } else if hour == "*" {
        parts.push(format!("at minute {minute} of every hour"));
    } else {
        match (
            parse_cron_field(minute, 0, 59),
            parse_cron_field(hour, 0, 23),
        ) {
            (Ok(minutes), Ok(hours)) => {
                let times: Vec<String> = hours
                    .iter()
                    .flat_map(|hh| minutes.iter().map(move |mm| format!("{hh:02}:{mm:02}")))
                    .collect();
                if !times.is_empty() && times.len() <= 8 {
                    parts.push(format!("at {}", times.join(", ")));
                } else if !times.is_empty() {
                    parts.push(format!(
                        "at {} times daily ({}…{})",
                        times.len(),
                        times[0],
                        times[times.len() - 1]
                    ));
                }
            }
            _ => parts.push(format!("at {hour}:{minute:0>2}")),
        }
    }

    if dom != "*" && mon != "*" {
        parts.push(format!("on day {dom} of month {mon}"));
    } else if dom != "*" {
        parts.push(format!("on day {dom} of each month"));
    } else if dow != "*" {
        if dow == "1-5" {
            parts.push("on weekdays".to_owned());
        } else if dow == "0,6" {
            parts.push("on weekends".to_owned());
        } else {
            let days: Vec<String> = dow
                .split(',')
                .map(|day| {
                    day.trim()
                        .parse::<usize>()
                        .ok()
                        .and_then(|idx| DOW_NAMES.get(idx).copied())
                        .unwrap_or(day)
                        .to_owned()
                })
                .collect();
            parts.push(format!("on {}", days.join(", ")));
        }
    } else if hour != "*" && minute != "*" && !minute.starts_with("*/") {
        parts.push("daily".to_owned());
    }

    if parts.is_empty() {
        expression.to_owned()
    } else {
        parts.join(", ")
    }
}

// ── Row wire normalization & project-grant detection ──────────────────

fn py_json_dumps(value: &Value) -> String {
    // Match Python `json.dumps(val, ensure_ascii=False)` default separators
    // (`", "` and `": "`).
    match value {
        Value::Null => "null".to_owned(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_owned()),
        Value::Array(items) => {
            let inner: Vec<String> = items.iter().map(py_json_dumps).collect();
            format!("[{}]", inner.join(", "))
        }
        Value::Object(map) => {
            let inner: Vec<String> = map
                .iter()
                .map(|(k, v)| {
                    let ks = serde_json::to_string(k).unwrap_or_else(|_| "\"\"".to_owned());
                    format!("{ks}: {}", py_json_dumps(v))
                })
                .collect();
            format!("{{{}}}", inner.join(", "))
        }
    }
}

fn wire_task(mut row: Map<String, Value>) -> Map<String, Value> {
    if let Some(tc) = row.get("tools_config") {
        if tc.is_object() || tc.is_array() {
            let encoded = py_json_dumps(tc);
            row.insert("tools_config".to_owned(), Value::String(encoded));
        }
    }
    row
}

fn is_truthy_enabled(row: &Map<String, Value>) -> bool {
    match row.get("enabled") {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_i64().is_some_and(|v| v != 0),
        _ => false,
    }
}

fn query_int_or_default(query: Option<&str>, name: &str, default: i64) -> i64 {
    query_param(query, name)
        .and_then(|raw| raw.trim().parse::<i64>().ok())
        .unwrap_or(default)
}

// ── Route Handlers ────────────────────────────────────────────────────

async fn handle_list_tasks(
    routes: &NativeRoutes,
    method: &Method,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let instance = "/api/v4/scheduler/tasks";
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, instance, request_id));
    };
    let include_disabled =
        query_param(query, "include_disabled").is_some_and(|v| v.eq_ignore_ascii_case("true"));
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("limit".to_owned(), Value::from(0));
    payload.insert("enabled_only".to_owned(), Value::Bool(!include_disabled));

    let rows = match routes.query("scheduler.task.list", payload).await {
        Ok(Value::Array(items)) => items,
        Ok(_) => Vec::new(),
        Err(error) => {
            return Some(v4_storage_problem(
                method, &error, instance, request_id, false,
            ))
        }
    };

    let now = local_now();
    let mut tasks = Vec::with_capacity(rows.len());
    for entry in rows {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let mut row = wire_task(obj.clone());
        creator_view::add_attribution(routes, owner_id, &mut row).await;
        let schedule = row
            .get("schedule")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let next_run = if !schedule.starts_with("once:") && is_truthy_enabled(&row) {
            next_cron_run(&schedule, now)
                .map(|dt| Value::String(dt.format_iso_no_micros()))
                .unwrap_or(Value::Null)
        } else {
            Value::Null
        };
        let schedule_human = if let Some(rest) = schedule.strip_prefix("once:") {
            format!("once at {rest}")
        } else {
            describe_cron(&schedule)
        };
        row.insert("next_run".to_owned(), next_run);
        row.insert("schedule_human".to_owned(), Value::String(schedule_human));
        tasks.push(Value::Object(row));
    }
    Some(v4_conditional_read_response(
        method,
        headers,
        &json!({"tasks": tasks}),
        request_id,
    ))
}

async fn handle_get_task(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    task_id: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let mut payload = Map::new();
    payload.insert("task_id".to_owned(), Value::String(task_id.to_owned()));
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    let mut row = match routes.query("scheduler.task.get", payload).await {
        Ok(Value::Null) => return Some(v4_not_found(method, "Task not found", path, request_id)),
        Ok(Value::Object(map)) => wire_task(map),
        Ok(_) => return Some(v4_not_found(method, "Task not found", path, request_id)),
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    };
    creator_view::add_attribution(routes, owner_id, &mut row).await;
    Some(v4_conditional_read_response(
        method,
        headers,
        &json!({"task": Value::Object(row)}),
        request_id,
    ))
}

async fn handle_poll_log(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    task_id: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let limit = query_int_or_default(query, "limit", 30);
    let mut payload = Map::new();
    payload.insert("task_id".to_owned(), Value::String(task_id.to_owned()));
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("limit".to_owned(), Value::from(limit));
    let entries = match routes.query("scheduler.poll.log", payload).await {
        Ok(Value::Array(items)) => items,
        // Mirror `packages/tofu-scheduler/src` returning [] on failure.
        _ => Vec::new(),
    };
    v4_conditional_read_response(method, headers, &json!({"poll_log": entries}), request_id)
}

async fn handle_proactive_status(
    routes: &NativeRoutes,
    method: &Method,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let instance = "/api/v4/scheduler/proactive/status";
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, instance, request_id);
    };
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("limit".to_owned(), Value::from(0));
    payload.insert("enabled_only".to_owned(), Value::Bool(false));
    let rows = match routes.query("scheduler.task.list", payload).await {
        Ok(Value::Array(items)) => items,
        Ok(_) => Vec::new(),
        Err(error) => return v4_storage_problem(method, &error, instance, request_id, false),
    };

    let mut agent_tasks: Vec<&Map<String, Value>> = Vec::new();
    for row in &rows {
        if let Some(obj) = row.as_object() {
            if obj.get("task_type").and_then(Value::as_str) == Some("agent") {
                agent_tasks.push(obj);
            }
        }
    }
    let active_count = agent_tasks.iter().filter(|t| is_truthy_enabled(t)).count();
    let executing_count = agent_tasks
        .iter()
        .filter(|t| {
            is_truthy_enabled(t)
                && t.get("last_execution_status").and_then(Value::as_str) == Some("running")
                && t.get("last_execution_task_id")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty())
        })
        .count();

    let summary_tasks: Vec<Value> = agent_tasks
        .iter()
        .map(|t| {
            json!({
                "enabled": t.get("enabled").cloned().unwrap_or(Value::Bool(false)),
                "execution_count": t.get("execution_count").cloned().unwrap_or(Value::from(0)),
                "id": t.get("id").cloned().unwrap_or(Value::String(String::new())),
                "last_execution_at": t.get("last_execution_at").cloned().unwrap_or(Value::String(String::new())),
                "last_execution_status": t.get("last_execution_status").cloned().unwrap_or(Value::String(String::new())),
                "last_poll_at": t.get("last_poll_at").cloned().unwrap_or(Value::String(String::new())),
                "last_poll_decision": t.get("last_poll_decision").cloned().unwrap_or(Value::String(String::new())),
                "last_poll_reason": t.get("last_poll_reason").cloned().unwrap_or(Value::String(String::new())),
                "max_executions": t.get("max_executions").cloned().unwrap_or(Value::from(0)),
                "name": t.get("name").cloned().unwrap_or(Value::String(String::new())),
                "poll_count": t.get("poll_count").cloned().unwrap_or(Value::from(0)),
                "schedule": t.get("schedule").cloned().unwrap_or(Value::String(String::new())),
                "target_conv_id": t.get("target_conv_id").cloned().unwrap_or(Value::String(String::new())),
            })
        })
        .collect();

    let data = json!({
        "proactive": {
            "active": active_count,
            "executing": executing_count,
            "tasks": summary_tasks,
            "total": agent_tasks.len(),
        }
    });
    v4_conditional_read_response(method, headers, &data, request_id)
}

async fn handle_control_task(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    task_id: &str,
    enable: bool,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let suffix = match random_hex(16) {
        Ok(hex) => hex,
        Err(msg) => {
            let err = RouteStorageError::new("database_unavailable", msg, true, Some(100), None);
            return v4_storage_problem(method, &err, path, request_id, false);
        }
    };

    let updates = Map::from_iter([
        ("task_id".into(), json!(task_id)),
        ("user_id".into(), json!(owner_id)),
        (
            OWNER_CONTROL.into(),
            json!(OwnerControl {
                enabled: enable,
                updated_at: local_iso_now()
            }),
        ),
    ]);

    match routes
        .command(
            "scheduler.task.update",
            updates,
            Some(scheduler_command_id(
                "scheduler.task.update",
                "scheduler.update",
                owner_id,
                task_id,
                &suffix,
            )),
        )
        .await
    {
        Ok(res) if res.get("changed").and_then(Value::as_bool).unwrap_or(false) => {
            v4_json_response(method, StatusCode::OK, &json!({}), request_id)
        }
        Ok(_) => v4_not_found(method, "Task not found", path, request_id),
        Err(error) => v4_storage_problem(method, &error, path, request_id, false),
    }
}

async fn handle_delete_task(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    task_id: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let suffix = match random_hex(16) {
        Ok(hex) => hex,
        Err(msg) => {
            let err = RouteStorageError::new("database_unavailable", msg, true, Some(100), None);
            return v4_storage_problem(method, &err, path, request_id, false);
        }
    };
    let mut del_payload = Map::new();
    del_payload.insert("task_id".to_owned(), Value::String(task_id.to_owned()));
    del_payload.insert("user_id".to_owned(), Value::from(owner_id));
    del_payload.insert(OWNER_DELETE.to_owned(), Value::Bool(true));
    match routes
        .command(
            "scheduler.task.delete",
            del_payload,
            Some(scheduler_command_id(
                "scheduler.task.delete",
                "scheduler.delete",
                owner_id,
                task_id,
                &suffix,
            )),
        )
        .await
    {
        Ok(res) if res.get("deleted").and_then(Value::as_bool).unwrap_or(false) => {
            v4_json_response(method, StatusCode::OK, &json!({}), request_id)
        }
        Ok(_) => v4_not_found(method, "Task not found", path, request_id),
        Err(error) => v4_storage_problem(method, &error, path, request_id, false),
    }
}

async fn handle_timer_list(
    routes: &NativeRoutes,
    method: &Method,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let instance = "/api/v4/timer/list";
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, instance, request_id);
    };
    let summary = query_param(query, "summary").as_deref() == Some("1");
    let mut count_payload = Map::new();
    count_payload.insert("user_id".to_owned(), Value::from(owner_id));
    let active_count = match routes
        .query("timer.active.count", count_payload.clone())
        .await
    {
        Ok(val) => val.as_i64().unwrap_or(0),
        Err(error) => return v4_storage_problem(method, &error, instance, request_id, false),
    };
    if summary {
        let has_timers = match routes.query("timer.history", count_payload).await {
            Ok(Value::Bool(b)) => b,
            Ok(Value::Number(n)) => n.as_i64().is_some_and(|v| v != 0),
            Ok(_) => false,
            Err(error) => return v4_storage_problem(method, &error, instance, request_id, false),
        };
        let data = json!({
            "active_count": active_count,
            "has_timers": has_timers,
        });
        return v4_conditional_read_response(method, headers, &data, request_id);
    }
    let mut list_payload = Map::new();
    list_payload.insert("user_id".to_owned(), Value::from(owner_id));
    list_payload.insert("limit".to_owned(), Value::from(TIMER_LIST_PAGE_SIZE));
    let timers = match routes.query("timer.list", list_payload).await {
        Ok(Value::Array(items)) => items,
        Ok(_) => Vec::new(),
        Err(error) => return v4_storage_problem(method, &error, instance, request_id, false),
    };
    let data = json!({
        "active_count": active_count,
        "timers": timers,
    });
    v4_conditional_read_response(method, headers, &data, request_id)
}

async fn handle_timer_status(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    timer_id: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let mut get_payload = Map::new();
    get_payload.insert("timer_id".to_owned(), Value::String(timer_id.to_owned()));
    get_payload.insert("user_id".to_owned(), Value::from(owner_id));
    let timer = match routes.query("timer.get", get_payload).await {
        Ok(Value::Null) => return v4_not_found(method, "Timer not found", path, request_id),
        Ok(row) => row,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    let limit = query_int_or_default(query, "limit", 20);
    let mut log_payload = Map::new();
    log_payload.insert("timer_id".to_owned(), Value::String(timer_id.to_owned()));
    log_payload.insert("user_id".to_owned(), Value::from(owner_id));
    log_payload.insert("limit".to_owned(), Value::from(limit));
    let poll_log = match routes.query("timer.poll.log", log_payload).await {
        Ok(Value::Array(items)) => items,
        Ok(_) => Vec::new(),
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    let data = json!({
        "poll_log": poll_log,
        "timer": timer,
    });
    v4_conditional_read_response(method, headers, &data, request_id)
}

async fn handle_task_history(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    task_id: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    use tofu_contracts::scheduler_run_history::{
        last_agent_attempt, last_recorded_run, DEFAULT_HISTORY_LIMIT, HISTORY_LIMIT,
        MAX_HISTORY_LIMIT,
    };
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let limit =
        query_int_or_default(query, "limit", DEFAULT_HISTORY_LIMIT).clamp(1, MAX_HISTORY_LIMIT);
    let payload = Map::from_iter([
        ("task_id".to_owned(), Value::from(task_id)),
        ("user_id".to_owned(), Value::from(owner_id)),
        (HISTORY_LIMIT.to_owned(), Value::from(limit)),
    ]);
    match routes.query("scheduler.task.get", payload).await {
        Ok(projection) => {
            let mut history = projection
                .get("history")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if let Some(task) = projection.get("task").and_then(Value::as_object) {
                let present_attempt = last_agent_attempt(task)
                    .filter(|entry| history.is_empty() || entry["status"] == "running");
                let current = present_attempt.or_else(|| {
                    if history.is_empty() {
                        last_recorded_run(task)
                    } else {
                        None
                    }
                });
                if let Some(current) = current {
                    if history.len() == limit as usize {
                        history.remove(0);
                    }
                    history.push(current);
                }
            }
            v4_conditional_read_response(method, headers, &json!({"history": history}), request_id)
        }
        Err(error) => v4_storage_problem(method, &error, path, request_id, false),
    }
}

async fn handle_trigger_task(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    task_id: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(ctx) = principal else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    if !ctx.has_scope("admin") {
        return Some(v4_forbidden(
            method,
            "Admin scope required",
            path,
            request_id,
        ));
    }
    let mut get_payload = Map::new();
    get_payload.insert("task_id".to_owned(), Value::String(task_id.to_owned()));
    get_payload.insert("user_id".to_owned(), Value::from(owner_id));
    match routes.query("scheduler.task.get", get_payload).await {
        Ok(Value::Null) => Some(v4_not_found(method, "Task not found", path, request_id)),
        Ok(Value::Object(obj))
            if obj.get("task_type").and_then(Value::as_str) == Some("agent")
                && routes.task_execution().is_some() =>
        {
            Some(
                manual_trigger::deliver(routes, &obj, owner_id, task_id, method, path, request_id)
                    .await,
            )
        }
        Ok(Value::Object(obj))
            if matches!(
                obj.get("task_type").and_then(Value::as_str),
                Some("command" | "shell")
            ) =>
        {
            Some(
                trigger_command_task(routes, &obj, owner_id, task_id, method, path, request_id)
                    .await,
            )
        }
        Ok(Value::Object(obj)) => {
            if obj.get("task_type").and_then(Value::as_str) != Some("agent") {
                return Some(v4_bad_request(
                    method,
                    "Not an agent task",
                    path,
                    request_id,
                ));
            }
            Some(v4_problem_with_code(
                method,
                StatusCode::CONFLICT,
                "scheduler_trigger_unavailable",
                "Triggering a scheduled agent turn needs the resident execution host",
                path,
                request_id,
            ))
        }
        Ok(_) => Some(v4_not_found(method, "Task not found", path, request_id)),
        Err(error) => Some(v4_storage_problem(method, &error, path, request_id, false)),
    }
}

async fn trigger_command_task(
    routes: &NativeRoutes,
    task: &Map<String, Value>,
    owner_id: i64,
    task_id: &str,
    method: &Method,
    path: &str,
    request_id: &str,
) -> Response<BoxBody> {
    let task_type = task
        .get("task_type")
        .and_then(Value::as_str)
        .unwrap_or("command");
    let command_text = task
        .get("command")
        .or_else(|| task.get("prompt"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if command_text.is_empty() {
        return v4_bad_request(
            method,
            "Scheduled command task has empty command",
            path,
            request_id,
        );
    }
    if let Some(rule) = tofu_project::dangerous_cmd::dangerous_command_rule(command_text) {
        return v4_bad_request(
            method,
            &format!("Refused dangerous scheduled command ({rule})"),
            path,
            request_id,
        );
    }
    let task_val = Value::Object(task.clone());
    let cwd = crate::project_dispatch_service::task_command_cwd(routes, &task_val);
    let max_runtime = task
        .get("max_runtime")
        .and_then(Value::as_u64)
        .unwrap_or(60)
        .clamp(5, 300);
    let now_iso = local_iso_now();
    let suffix = match random_hex(16) {
        Ok(hex) => hex,
        Err(msg) => {
            let err = RouteStorageError::new("database_unavailable", msg, true, Some(100), None);
            return v4_storage_problem(method, &err, path, request_id, false);
        }
    };
    let exec_task_id = format!("sched-cmd-manual:{task_id}:{suffix}");

    let (ok, output) = crate::project_dispatch_service::run_bounded_scheduler_shell(
        command_text,
        &cwd,
        max_runtime,
    )
    .await;

    let mut record_payload = Map::new();
    record_payload.insert("task_id".to_owned(), Value::String(task_id.to_owned()));
    record_payload.insert("user_id".to_owned(), Value::from(owner_id));
    record_payload.insert("now".to_owned(), Value::String(now_iso.clone()));
    record_payload.insert("success".to_owned(), Value::Bool(ok));
    record_payload.insert("result".to_owned(), Value::String(output.clone()));
    let _ = routes
        .command(
            "scheduler.task.record_result",
            record_payload,
            Some(scheduler_command_id(
                "scheduler.task.record_result",
                "scheduler.manual.result",
                owner_id,
                task_id,
                &suffix,
            )),
        )
        .await;

    let prev_count = task
        .get("execution_count")
        .or_else(|| task.get("run_count"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let status_label = if ok { "ok" } else { "error" };
    let mut update_payload = Map::new();
    update_payload.insert("task_id".to_owned(), Value::String(task_id.to_owned()));
    update_payload.insert("user_id".to_owned(), Value::from(owner_id));
    update_payload.insert("updated_at".to_owned(), Value::String(now_iso.clone()));
    update_payload.insert(
        "last_execution_status".to_owned(),
        Value::String(status_label.to_owned()),
    );
    update_payload.insert(
        "last_execution_task_id".to_owned(),
        Value::String(exec_task_id.clone()),
    );
    update_payload.insert("last_execution_at".to_owned(), Value::String(now_iso));
    update_payload.insert("execution_count".to_owned(), Value::from(prev_count + 1));
    let _ = routes
        .command(
            "scheduler.task.update",
            update_payload,
            Some(scheduler_command_id(
                "scheduler.task.update",
                "scheduler.manual.meta",
                owner_id,
                task_id,
                &suffix,
            )),
        )
        .await;

    v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "execution_task_id": exec_task_id,
            "ok": ok,
            "status": status_label,
            "output": output,
            "task_type": task_type,
        }),
        request_id,
    )
}

async fn handle_timer_cancel(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    timer_id: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(ctx) = principal else {
        return v4_unauthorized(method, path, request_id);
    };
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    if !ctx.has_scope("admin") {
        return v4_forbidden(method, "Admin scope required", path, request_id);
    }
    let suffix = match random_hex(16) {
        Ok(hex) => hex,
        Err(msg) => {
            let error = RouteStorageError::new("database_unavailable", msg, true, Some(100), None);
            return v4_storage_problem(method, &error, path, request_id, false);
        }
    };
    let payload = Map::from_iter([
        ("timer_id".to_owned(), Value::from(timer_id)),
        ("user_id".to_owned(), Value::from(owner_id)),
        ("now".to_owned(), Value::from(local_iso_now())),
    ]);
    let receipt = match routes
        .command(
            "timer.cancel",
            payload,
            Some(format!("timer.cancel:{suffix}")),
        )
        .await
    {
        Ok(receipt) => receipt,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    match receipt.get("changed").and_then(Value::as_bool) {
        Some(true) => {
            if let Some(hub) = routes.push_hub() {
                hub.deliver(
                    "timer",
                    "*",
                    &owner_id.to_string(),
                    None,
                    Arc::from(r#"{"type":"timer_changed","change":"cancelled","channel":"timer","taskId":"*"}"#),
                );
            }
            v4_json_response(method, StatusCode::OK, &json!({}), request_id)
        }
        Some(false) => v4_not_found(method, "Active timer not found", path, request_id),
        None => v4_internal_error(
            method,
            "Storage returned an invalid timer cancellation receipt",
            path,
            request_id,
        ),
    }
}

async fn handle_timer_delivery(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    timer_id: &str,
    only_if_ready: bool,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(principal) = principal else {
        return v4_unauthorized(method, path, request_id);
    };
    let Some(owner) = require_owner_id(Some(principal)).and_then(|id| u64::try_from(id).ok())
    else {
        return v4_unauthorized(method, path, request_id);
    };
    if !principal.has_scope("admin") {
        return v4_forbidden(method, "Admin scope required", path, request_id);
    }
    let timer = match routes
        .query("timer.get", timer_identity(owner, timer_id))
        .await
    {
        Ok(Value::Null) => return v4_not_found(method, "Timer not found", path, request_id),
        Ok(timer) => timer,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    let status = timer["status"].as_str().unwrap_or("");
    if status != "active" {
        if status == "cancelled" && only_if_ready {
            // A cancelled check can have an incurred bill. It cannot continue.
            let _ =
                timer_check::recover_paid_model(routes, principal, owner, timer_id, &timer).await;
        }
        return v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "timer_inactive",
            &format!("Timer is not active (status={status})"),
            path,
            request_id,
        );
    }
    let mut observed_count = timer["poll_count"].as_u64();
    if only_if_ready && timer["last_poll_decision"] != "ready" {
        let mut checked =
            match timer_check::check_literal(routes, owner, timer_id, &timer, false).await {
                Ok(value) => value,
                Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
            };
        #[cfg(unix)]
        if checked["outcome"] == "unsupported" {
            match timer_workspace::check_workspace(routes, principal, owner, timer_id, &timer).await
            {
                Ok(Some(value)) => checked = value,
                Ok(None) => {}
                Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
            }
        }
        if checked["outcome"] == "unsupported" {
            match timer_check::check_paid_model(routes, principal, owner, timer_id, &timer).await {
                Ok(Some(value)) => checked = value,
                Ok(None) => {}
                Err(error) => {
                    return v4_problem(
                        method,
                        error.status,
                        &error.code,
                        &error.title,
                        &error.detail,
                        path,
                        request_id,
                    )
                }
            }
        }
        match checked["outcome"].as_str() {
            Some("ready") => observed_count = checked["poll_count"].as_u64(),
            Some("wait") => {
                return v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({"ready":false,"decision":"wait","reason":checked["reason"]}),
                    request_id,
                )
            }
            Some("missing") => return v4_not_found(method, "Timer not found", path, request_id),
            Some("inactive") => {
                return v4_problem_with_code(
                    method,
                    StatusCode::CONFLICT,
                    "timer_inactive",
                    "Timer is not active",
                    path,
                    request_id,
                )
            }
            Some("exhausted") => {
                return v4_problem_with_code(
                    method,
                    StatusCode::CONFLICT,
                    "timer_exhausted",
                    "Timer has no remaining readiness checks",
                    path,
                    request_id,
                )
            }
            Some("stale_poll") => {
                return v4_problem_with_code(
                    method,
                    StatusCode::CONFLICT,
                    "timer_check_retry",
                    "Another check advanced this timer",
                    path,
                    request_id,
                )
            }
            _ => return timer_readiness_unavailable(method, path, request_id),
        }
    }
    let delivery = deliver_timer(routes, owner, timer_id, &timer, only_if_ready).await;
    if only_if_ready
        && delivery
            .as_ref()
            .is_ok_and(|value| value["outcome"] == "inactive" && value["status"] == "triggered")
    {
        if let (Some(count), Some(conversation)) = (observed_count, timer["conv_id"].as_str()) {
            match timer_check::recover_observed_delivery(
                routes,
                owner,
                timer_id,
                conversation,
                count,
            )
            .await
            {
                Ok(Some(receipt)) => {
                    return v4_json_response(method, StatusCode::OK, &receipt, request_id)
                }
                Ok(None) => {}
                Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
            }
        }
    }
    match delivery {
        Ok(value) => match value["outcome"].as_str() {
            Some("started") => {
                let mut response = json!({"execution_task_id":value["execution_task_id"]});
                if only_if_ready {
                    response["ready"] = json!(true);
                    response["decision"] = json!("ready");
                    response["reason"] = value["reason"].clone();
                    response["delivery"] = json!("started");
                }
                v4_json_response(method, StatusCode::OK, &response, request_id)
            }
            Some("project_follow_up_suspended") => v4_problem_with_code(
                method,
                StatusCode::CONFLICT,
                "project_follow_up_suspended",
                "Restore project follow-up before starting scheduled work",
                path,
                request_id,
            ),
            Some("not_ready") => timer_readiness_unavailable(method, path, request_id),
            Some("missing") => v4_not_found(method, "Timer not found", path, request_id),
            Some("inactive") => v4_problem_with_code(
                method,
                StatusCode::CONFLICT,
                "timer_inactive",
                &format!(
                    "Timer is not active (status={})",
                    value["status"].as_str().unwrap_or("")
                ),
                path,
                request_id,
            ),
            Some("busy") => timer_delivery_retry(method, path, request_id),
            Some("target_missing") => v4_problem_with_code(
                method,
                StatusCode::CONFLICT,
                "timer_inactive",
                "Target conversation no longer exists",
                path,
                request_id,
            ),
            Some("model_missing") => v4_problem_with_code(
                method,
                StatusCode::SERVICE_UNAVAILABLE,
                "execution_host_unavailable",
                "The continuation has no model configuration",
                path,
                request_id,
            ),
            _ => v4_internal_error(
                method,
                "Storage did not confirm timer delivery",
                path,
                request_id,
            ),
        },
        Err(TimerDeliveryError::Commit(error))
            if matches!(
                error.code.as_str(),
                "turn_in_progress" | "turn_lane_advanced" | "database_conflict"
            ) =>
        {
            timer_delivery_retry(method, path, request_id)
        }
        Err(TimerDeliveryError::Identity) => v4_internal_error(
            method,
            "Cannot assign timer delivery request",
            path,
            request_id,
        ),
        Err(TimerDeliveryError::Read(error) | TimerDeliveryError::Commit(error)) => {
            v4_storage_problem(method, &error, path, request_id, false)
        }
    }
}

enum TimerDeliveryError {
    Read(RouteStorageError),
    Commit(RouteStorageError),
    Identity,
}

fn is_transient_timer_storage_error(error: &RouteStorageError) -> bool {
    if error.retryable {
        return true;
    }
    if error.is_resource_bound_refusal() {
        return false;
    }
    !matches!(
        error.code.as_str(),
        "database_not_found"
            | "database_forbidden"
            | "database_protocol_error"
            | "database_invalid_payload"
            | "database_unsupported"
    )
}

fn is_transient_timer_exec_error(status: StatusCode) -> bool {
    status.is_server_error()
        || matches!(
            status,
            StatusCode::TOO_MANY_REQUESTS | StatusCode::CONFLICT | StatusCode::REQUEST_TIMEOUT
        )
}

fn timer_identity(owner: u64, timer_id: &str) -> Map<String, Value> {
    Map::from_iter([
        ("timer_id".into(), json!(timer_id)),
        ("user_id".into(), json!(owner)),
    ])
}

async fn deliver_timer(
    routes: &NativeRoutes,
    owner: u64,
    timer_id: &str,
    timer: &Value,
    only_if_ready: bool,
) -> Result<Value, TimerDeliveryError> {
    let conversation = timer["conv_id"].as_str().unwrap_or("");
    let metadata = match routes
        .query(
            "conversation.get",
            Map::from_iter([
                ("conv_id".into(), json!(conversation)),
                ("user_id".into(), json!(owner)),
                ("derive_messages".into(), json!(false)),
            ]),
        )
        .await
    {
        Ok(value) => value.get("metadata").cloned(),
        Err(error) if error.code == "database_not_found" => None,
        Err(error) => return Err(TimerDeliveryError::Read(error)),
    };
    if let Some(project) = metadata
        .as_ref()
        .and_then(|metadata| metadata.pointer("/settings/projectPath"))
        .and_then(Value::as_str)
        .map(crate::routes::normalize_project_path)
        .filter(|project| !project.is_empty())
    {
        let owner = i64::try_from(owner).map_err(|_| TimerDeliveryError::Identity)?;
        match crate::project_dispatch_service::admits_new_project_work(routes, owner, &project)
            .await
        {
            Ok(true) => {}
            Ok(false) => return Ok(json!({"outcome":"project_follow_up_suspended"})),
            Err(crate::project_dispatch_service::DispatchError::Storage(error)) => {
                return Err(TimerDeliveryError::Read(error));
            }
            Err(error) => {
                return Err(TimerDeliveryError::Read(RouteStorageError::new(
                    "project_follow_up_unavailable",
                    error.message(),
                    false,
                    None,
                    None,
                )))
            }
        }
    }
    let config = scheduled_config(
        routes,
        &timer["tools_config"],
        metadata.as_ref().and_then(|value| value.get("settings")),
    );
    let mut delivery = json!({"config":config,"now":local_iso_now()});
    if let Some(revision) = metadata.as_ref().and_then(|value| value["rev"].as_u64()) {
        delivery["expected_revision"] = json!(revision);
    }
    if only_if_ready {
        delivery["only_if_ready"] = json!(true);
    }
    let mut payload = timer_identity(owner, timer_id);
    payload.insert("delivery".into(), delivery);
    let nonce = random_hex(16).map_err(|_| TimerDeliveryError::Identity)?;
    routes
        .command(
            "timer.update",
            payload,
            Some(format!("timer.deliver:{nonce}")),
        )
        .await
        .map_err(TimerDeliveryError::Commit)
}

/// Recover ready timers and advance due literal checks for the selected owner.
/// The returned horizon is derived from durable state for the next wait.
pub async fn advance_due_timers(
    routes: &NativeRoutes,
    owner: u64,
    is_stopping: impl Fn() -> bool,
    mut report_error: impl FnMut(&str),
) -> Result<Option<u64>, RouteStorageError> {
    let mut next_due = None;
    let mut note_due = |due: u64| {
        next_due = Some(next_due.map_or(due, |current: u64| current.min(due)));
    };
    let mut payload = Map::from_iter([
        ("user_id".into(), json!(owner)),
        ("recovery_page".into(), json!(true)),
        ("limit".into(), json!(TIMER_LIST_PAGE_SIZE)),
    ]);
    while !is_stopping() {
        let page = routes.query("timer.list", payload.clone()).await?;
        let Some(timers) = page.as_array() else {
            return Err(RouteStorageError::new(
                "invalid_timer_page",
                "Storage did not return a timer page",
                false,
                None,
                None,
            ));
        };
        for timer in timers {
            if is_stopping() {
                return Ok(next_due);
            }
            let now = super::now_millis() as u64;
            let due = timer["due_at_ms"].as_u64();
            let saved_ready = timer["last_poll_decision"] == "ready";
            if !saved_ready {
                let Some(due) = due else {
                    continue;
                };
                if due > now {
                    note_due(due);
                    continue;
                }
            }
            let interval_ms = timer["interval_ms"].as_u64().filter(|&ms| ms > 0);
            let failure_delay_ms = interval_ms.map_or(FAILURE_BACKOFF_MS, |interval| {
                interval.min(FAILURE_BACKOFF_MS)
            });
            let poll_delay_ms = interval_ms.unwrap_or(FAILURE_BACKOFF_MS);
            {
                let Some(id) = timer["id"].as_str() else {
                    report_error("invalid_timer_page");
                    continue;
                };
                let current = match routes.query("timer.get", timer_identity(owner, id)).await {
                    Ok(current) => current,
                    Err(error) => {
                        report_error(&error.code);
                        if is_transient_timer_storage_error(&error) {
                            note_due(now.saturating_add(failure_delay_ms));
                        }
                        continue;
                    }
                };
                if current["status"] != "active" {
                    continue;
                }
                if current["last_poll_decision"] != "ready" {
                    let mut checked =
                        match timer_check::check_literal(routes, owner, id, &current, true).await {
                            Ok(check) => check,
                            Err(error) => {
                                report_error(&error.code);
                                if is_transient_timer_storage_error(&error) {
                                    note_due(now.saturating_add(failure_delay_ms));
                                }
                                continue;
                            }
                        };
                    #[cfg(unix)]
                    if checked["outcome"] == "unsupported" {
                        match timer_workspace::check_workspace_background(
                            routes, owner, id, &current,
                        )
                        .await
                        {
                            Ok(Some(check)) => checked = check,
                            Ok(None) => {}
                            Err(error) => {
                                report_error(&error.code);
                                if is_transient_timer_storage_error(&error) {
                                    note_due(now.saturating_add(failure_delay_ms));
                                }
                                continue;
                            }
                        }
                    }
                    if checked["outcome"] == "unsupported" {
                        match timer_check::check_model_background(routes, owner, id, &current).await
                        {
                            Ok(Some(check)) => checked = check,
                            Ok(None) => {}
                            Err(error) => {
                                report_error(&error.code);
                                if is_transient_timer_exec_error(error.status) {
                                    note_due(now.saturating_add(failure_delay_ms));
                                }
                                continue;
                            }
                        }
                    }
                    if checked["outcome"] != "ready" {
                        if matches!(
                            checked["outcome"].as_str(),
                            Some("wait" | "not_due" | "stale_poll")
                        ) {
                            note_due(now.saturating_add(poll_delay_ms));
                        }
                        continue;
                    }
                }
                if is_stopping() {
                    return Ok(next_due);
                }
                match deliver_timer(routes, owner, id, &current, true).await {
                    Ok(value)
                        if matches!(
                            value["outcome"].as_str(),
                            Some("busy" | "project_follow_up_suspended")
                        ) =>
                    {
                        note_due(now.saturating_add(poll_delay_ms));
                    }
                    Ok(value)
                        if matches!(
                            value["outcome"].as_str(),
                            Some("started" | "inactive" | "not_ready" | "missing")
                        ) => {}
                    Ok(_) => {
                        report_error("timer_delivery_unavailable");
                        note_due(now.saturating_add(failure_delay_ms));
                    }
                    Err(TimerDeliveryError::Read(error) | TimerDeliveryError::Commit(error)) => {
                        report_error(&error.code);
                        if is_transient_timer_storage_error(&error) {
                            note_due(now.saturating_add(failure_delay_ms));
                        }
                    }
                    Err(TimerDeliveryError::Identity) => {
                        report_error("timer_delivery_identity_unavailable");
                        note_due(now.saturating_add(failure_delay_ms));
                    }
                }
            }
        }
        if timers.len() < TIMER_LIST_PAGE_SIZE {
            return Ok(next_due);
        }
        let last = &timers[TIMER_LIST_PAGE_SIZE - 1];
        let before = json!({"timer_id":last["id"], "created_at":last["created_at"]});
        if payload.get("before") == Some(&before) {
            return Err(RouteStorageError::new(
                "invalid_timer_page",
                "Storage timer cursor did not advance",
                false,
                None,
                None,
            ));
        }
        payload.insert("before".into(), before);
    }
    Ok(next_due)
}

async fn project_follow_up_refusal(
    routes: &NativeRoutes,
    owner: i64,
    metadata: Option<&Value>,
    method: &Method,
    path: &str,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let project = metadata?
        .pointer("/settings/projectPath")?
        .as_str()?
        .trim_end_matches('/');
    if project.is_empty() {
        return None;
    }
    match crate::project_dispatch_service::admits_new_project_work(routes, owner, project).await {
        Ok(true) => None,
        Ok(false) => Some(v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "project_follow_up_suspended",
            "Restore project follow-up before starting scheduled work",
            path,
            request_id,
        )),
        Err(crate::project_dispatch_service::DispatchError::Storage(error)) => {
            Some(v4_storage_problem(method, &error, path, request_id, false))
        }
        Err(error) => Some(v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "project_follow_up_unavailable",
            &error.message(),
            path,
            request_id,
        )),
    }
}

fn scheduled_config(
    routes: &NativeRoutes,
    tools: &Value,
    settings: Option<&Value>,
) -> Map<String, Value> {
    let mut stored = super::conversations::public_settings(settings, false);
    let uses_default_model = ["model", "modelRef", "externalRuntime"]
        .into_iter()
        .all(|field| match &stored[field] {
            Value::Null => true,
            Value::String(value) => value.trim().is_empty(),
            Value::Object(value) => value.is_empty(),
            _ => false,
        });
    if uses_default_model {
        stored["serverModel"] = json!(super::server_config::default_conversation_model(routes));
    }
    let mut captured = super::conversations::public_settings(Some(tools), false)
        .as_object()
        .cloned()
        .unwrap_or_default();
    for key in [
        "model",
        "modelRef",
        "preferredProviderId",
        "externalRuntime",
        "serverModel",
        "planMode",
        "autoApply",
        "extraDirs",
        "readOnlyDirs",
        "thinkingDepth",
    ] {
        captured.remove(key);
    }
    let mut config = super::conversations::resolve_conv_settings_map(
        &captured,
        stored.as_object().unwrap_or(&Map::new()),
    );
    if stored["planMode"] == true {
        config.insert("planMode".into(), json!(true));
    }
    for capability in [
        "autopilot",
        "autopilotEnabled",
        "desktopEnabled",
        "humanGuidanceEnabled",
    ] {
        config.insert(capability.into(), json!(false));
    }
    config
}

fn timer_delivery_retry(method: &Method, path: &str, request_id: &str) -> Response<BoxBody> {
    v4_problem_with_code(
        method,
        StatusCode::CONFLICT,
        "timer_delivery_retry",
        "Timer delivery is waiting for the conversation lane",
        path,
        request_id,
    )
}

fn timer_readiness_unavailable(method: &Method, path: &str, request_id: &str) -> Response<BoxBody> {
    v4_problem_with_code(
        method,
        StatusCode::SERVICE_UNAVAILABLE,
        "timer_readiness_unavailable",
        "The timer requires a readiness poll before its continuation can start",
        path,
        request_id,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cron_description_and_next_run_match_python() {
        assert_eq!(describe_cron("0 9 * * *"), "at 09:00, daily");
        assert_eq!(describe_cron("*/15 * * * *"), "every 15 minutes");
        assert_eq!(describe_cron("0 9 * * 1-5"), "at 09:00, on weekdays");

        // 2026-11-30 (Monday) 08:30:00 -> next `0 9 * * *` is 2026-11-30T09:00:00.
        let from = CivilDateTime {
            year: 2026,
            month: 11,
            day: 30,
            hour: 8,
            minute: 30,
            second: 42,
            microsecond: 0,
            weekday: 0,
        };
        let next = next_cron_run("0 9 * * *", from).unwrap();
        assert_eq!(next.format_iso_no_micros(), "2026-11-30T09:00:00");

        // Feb 30 never exists.
        assert_eq!(next_cron_run("0 0 30 2 *", from), None);
    }

    struct PersonalTimerStore {
        timer: Value,
    }

    impl crate::routes::ApiStoragePort for PersonalTimerStore {
        fn query(
            &self,
            operation: &str,
            _payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            match operation {
                "timer.list" => Ok(json!([{
                    "id": self.timer["id"],
                    "due_at_ms": 1,
                    "interval_ms": 30_000,
                    "last_poll_decision": "",
                }])),
                "timer.get" => Ok(self.timer.clone()),
                "conversation.get" => Ok(json!({
                    "metadata": {"rev": 2, "settings": {"model": "local/timer-model"}}
                })),
                _ => Ok(Value::Null),
            }
        }

        fn command(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            Ok(json!({"outcome": "started"}))
        }
    }

    struct RecordingTimerExec {
        requests: std::sync::Mutex<Vec<crate::routes::execution::PaidTimerCheckRequest>>,
        outcome: &'static str,
    }

    impl crate::routes::execution::TaskExecutionPort for RecordingTimerExec {
        fn start_task(
            &self,
            _owner: i64,
            _body: &Value,
        ) -> Result<Value, crate::routes::execution::TaskExecutionFailure> {
            unreachable!()
        }

        fn abort_task(
            &self,
            _owner: i64,
            _task_id: &str,
        ) -> Result<Value, crate::routes::execution::TaskExecutionFailure> {
            unreachable!()
        }

        fn snapshot_tasks(&self, _owner: i64) -> Value {
            json!([])
        }

        fn remove_task(
            &self,
            _owner: i64,
            _task_id: &str,
        ) -> Result<Value, crate::routes::execution::TaskExecutionFailure> {
            unreachable!()
        }

        fn check_paid_timer(
            &self,
            request: crate::routes::execution::PaidTimerCheckRequest,
        ) -> Result<Value, crate::routes::execution::TaskExecutionFailure> {
            self.requests.lock().unwrap().push(request);
            Ok(json!({
                "outcome": self.outcome,
                "poll_count": 1,
                "reason": "Evaluated in personal mode",
            }))
        }
    }

    #[tokio::test]
    async fn advance_due_timers_evaluates_personal_model_check_and_schedules_retry_on_wait() {
        let store = std::sync::Arc::new(PersonalTimerStore {
            timer: json!({
                "id": "timer-bg-model",
                "user_id": 7,
                "conv_id": "conv-bg",
                "status": "active",
                "poll_count": 0,
                "max_polls": 5,
                "poll_interval": 30,
                "last_poll_decision": "",
                "condition_kind": "llm",
                "check_instruction": "Is the build green?",
                "continuation_message": "Continue after build",
            }),
        });
        let exec = std::sync::Arc::new(RecordingTimerExec {
            requests: std::sync::Mutex::default(),
            outcome: "wait",
        });
        let data_dir =
            std::env::temp_dir().join(format!("tofu-timer-bg-model-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&data_dir);
        let routes = NativeRoutes::with_store(store)
            .with_data_dir(&data_dir)
            .with_task_execution(exec.clone());

        let next_due = advance_due_timers(&routes, 7, || false, |_| {})
            .await
            .unwrap();
        // Background loop evaluated the model-check timer with an empty (unbilled) wallet
        // and scheduled a retry horizon on "wait".
        assert!(next_due.is_some());
        let seen = exec.requests.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].timer, "timer-bg-model");
        assert_eq!(seen[0].billing.wallet, "");
        assert_eq!(seen[0].instruction, "Is the build green?");
        drop(seen);
        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[tokio::test]
    async fn open_mode_model_check_timer_runs_unbilled_instead_of_returning_503() {
        let store = std::sync::Arc::new(PersonalTimerStore {
            timer: json!({
                "id": "timer-open-model",
                "user_id": 7,
                "conv_id": "conv-open",
                "status": "active",
                "poll_count": 0,
                "max_polls": 5,
                "poll_interval": 30,
                "last_poll_decision": "",
                "condition_kind": "llm",
                "check_instruction": "Check release status",
                "continuation_message": "Publish notes",
            }),
        });
        let exec = std::sync::Arc::new(RecordingTimerExec {
            requests: std::sync::Mutex::default(),
            outcome: "wait",
        });
        let data_dir =
            std::env::temp_dir().join(format!("tofu-timer-open-model-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&data_dir);
        let routes = NativeRoutes::with_store(store)
            .with_data_dir(&data_dir)
            .with_task_execution(exec.clone());
        let open_principal = AuthContext {
            key_id: "open".into(),
            name: "open".into(),
            scopes: ["scheduler".into()].into_iter().collect(),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: true,
            owner_user_id: Some(7),
            account_user_id: String::new(),
            tenant_id: None,
        };
        let timer = json!({
            "id": "timer-open-model",
            "user_id": 7,
            "conv_id": "conv-open",
            "status": "active",
            "poll_count": 0,
            "condition_kind": "llm",
            "check_instruction": "Check release status",
        });
        let checked =
            timer_check::check_paid_model(&routes, &open_principal, 7, "timer-open-model", &timer)
                .await
                .expect("open-mode model check must not error")
                .expect("open-mode model check must return verdict instead of None/503");
        assert_eq!(checked["outcome"], "wait");
        let seen = exec.requests.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].billing.wallet, "");
        drop(seen);
        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[test]
    fn failure_backoff_matches_durable_worker_runtime_contract() {
        let contract: Value = serde_json::from_str(include_str!(
            "../../../../../contracts/durable_worker_runtime_v1.json"
        ))
        .expect("durable_worker_runtime_v1.json");
        assert_eq!(
            contract["failureBackoffMilliseconds"].as_u64(),
            Some(FAILURE_BACKOFF_MS)
        );
    }

    struct OneShotTimerStore {
        list_entry: Value,
        get_result: Result<Value, RouteStorageError>,
        command_result: Result<Value, RouteStorageError>,
    }

    impl crate::routes::ApiStoragePort for OneShotTimerStore {
        fn query(
            &self,
            operation: &str,
            _payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            match operation {
                "timer.list" => Ok(json!([self.list_entry.clone()])),
                "timer.get" => self.get_result.clone(),
                "conversation.get" => Ok(json!({
                    "metadata": {"rev": 2, "settings": {"model": "local/timer-model"}}
                })),
                _ => Ok(Value::Null),
            }
        }

        fn command(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            self.command_result.clone()
        }
    }

    #[tokio::test]
    async fn one_shot_timer_schedules_failure_backoff_on_transient_errors_only() {
        let now_u64 = || crate::routes::now_millis() as u64;
        let one_shot_entry = || {
            json!({
                "id": "timer-oneshot",
                "due_at_ms": 1,
                "interval_ms": null,
                "last_poll_decision": "",
            })
        };

        // Transient `timer.get` error -> scheduled at `now + FAILURE_BACKOFF_MS`.
        let store = Arc::new(OneShotTimerStore {
            list_entry: one_shot_entry(),
            get_result: Err(RouteStorageError::new(
                "database_unavailable",
                "transient outage",
                true,
                None,
                None,
            )),
            command_result: Ok(json!({"outcome": "started"})),
        });
        let routes = NativeRoutes::with_store(store);
        let mut errors = Vec::new();
        let before = now_u64();
        let next_due = advance_due_timers(
            &routes,
            7,
            || false,
            |code| {
                errors.push(code.to_owned());
            },
        )
        .await
        .unwrap();
        let after = now_u64();
        let due = next_due.expect("one-shot transient error must schedule backoff");
        assert!(
            due >= before.saturating_add(FAILURE_BACKOFF_MS)
                && due <= after.saturating_add(FAILURE_BACKOFF_MS),
            "expected due near now + {FAILURE_BACKOFF_MS}, got {due} (before={before}, after={after})"
        );
        assert_eq!(errors, vec!["database_unavailable"]);

        // Transient literal `timer.update` error -> also scheduled at `now + FAILURE_BACKOFF_MS`.
        let check_err_store = Arc::new(OneShotTimerStore {
            list_entry: one_shot_entry(),
            get_result: Ok(json!({
                "id": "timer-oneshot",
                "status": "active",
                "poll_count": 0,
                "last_poll_decision": "",
                "condition_kind": "code",
                "condition_command": "true",
            })),
            command_result: Err(RouteStorageError::new(
                "database_timeout",
                "timed out",
                true,
                None,
                None,
            )),
        });
        let routes = NativeRoutes::with_store(check_err_store);
        let before = now_u64();
        let next_due = advance_due_timers(&routes, 7, || false, |_| {})
            .await
            .unwrap();
        let after = now_u64();
        let due = next_due.expect("one-shot literal check error must schedule backoff");
        assert!(
            due >= before.saturating_add(FAILURE_BACKOFF_MS)
                && due <= after.saturating_add(FAILURE_BACKOFF_MS)
        );

        // Terminal/cancelled/missing or already-started one-shot timers must NOT be rescheduled.
        for (get_result, command_result) in [
            (
                Ok(json!({"id": "timer-oneshot", "status": "completed"})),
                Ok(json!({"outcome": "started"})),
            ),
            (
                Ok(json!({"id": "timer-oneshot", "status": "cancelled"})),
                Ok(json!({"outcome": "started"})),
            ),
            (Ok(Value::Null), Ok(json!({"outcome": "started"}))),
            (
                Ok(json!({
                    "id": "timer-oneshot",
                    "conv_id": "conv-1",
                    "status": "active",
                    "last_poll_decision": "ready",
                })),
                Ok(json!({"outcome": "started"})),
            ),
            (
                Err(RouteStorageError::new(
                    "database_not_found",
                    "missing",
                    false,
                    None,
                    None,
                )),
                Ok(json!({"outcome": "started"})),
            ),
        ] {
            let routes = NativeRoutes::with_store(Arc::new(OneShotTimerStore {
                list_entry: one_shot_entry(),
                get_result,
                command_result,
            }));
            let next_due = advance_due_timers(&routes, 7, || false, |_| {})
                .await
                .unwrap();
            assert_eq!(next_due, None);
        }

        // Recurring timer shorter than `FAILURE_BACKOFF_MS` caps against `interval_ms`.
        let short_recurring = Arc::new(OneShotTimerStore {
            list_entry: json!({
                "id": "timer-short",
                "due_at_ms": 1,
                "interval_ms": 250,
                "last_poll_decision": "",
            }),
            get_result: Err(RouteStorageError::new(
                "database_unavailable",
                "transient",
                true,
                None,
                None,
            )),
            command_result: Ok(json!({"outcome": "started"})),
        });
        let routes = NativeRoutes::with_store(short_recurring);
        let before = now_u64();
        let due = advance_due_timers(&routes, 7, || false, |_| {})
            .await
            .unwrap()
            .expect("short recurring retry");
        let after = now_u64();
        assert!(due >= before.saturating_add(250) && due <= after.saturating_add(250));
    }

    #[tokio::test]
    async fn scheduler_command_ids_are_bounded_canonical_and_control_free() {
        #[derive(Default)]
        struct RecordingCmdStore {
            commands: std::sync::Mutex<Vec<(String, Option<String>)>>,
        }

        impl crate::routes::ApiStoragePort for RecordingCmdStore {
            fn query(
                &self,
                _operation: &str,
                _payload: &Map<String, Value>,
            ) -> Result<Value, RouteStorageError> {
                Ok(Value::Null)
            }

            fn command(
                &self,
                operation: &str,
                _payload: &Map<String, Value>,
                command_id: Option<&str>,
            ) -> Result<Value, RouteStorageError> {
                self.commands
                    .lock()
                    .unwrap()
                    .push((operation.to_owned(), command_id.map(str::to_owned)));
                Ok(json!({"changed": true, "deleted": true}))
            }
        }

        let store = Arc::new(RecordingCmdStore::default());
        let routes = NativeRoutes::with_store(store.clone());
        let principal = AuthContext {
            key_id: "k-sched".into(),
            name: "sched-admin".into(),
            scopes: ["admin"].into_iter().map(str::to_owned).collect(),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(7),
            account_user_id: String::new(),
            tenant_id: None,
        }
        .validate()
        .unwrap();

        let long_id = "t".repeat(250);
        let ctrl_id = "bad\r\nid";
        for task_id in ["daily-job", long_id.as_str(), ctrl_id] {
            let _ = handle_control_task(
                &routes,
                &Method::POST,
                "/api/v4/scheduler/tasks/x/pause",
                task_id,
                false,
                Some(&principal),
                "req-ctrl",
            )
            .await;
            let _ = handle_delete_task(
                &routes,
                &Method::DELETE,
                "/api/v4/scheduler/tasks/x",
                task_id,
                Some(&principal),
                "req-del",
            )
            .await;
        }
        let mut task = Map::new();
        task.insert("task_type".into(), json!("command"));
        task.insert("command".into(), json!("true"));
        let _ = trigger_command_task(
            &routes,
            &task,
            7,
            &long_id,
            &Method::POST,
            "/api/v4/scheduler/tasks/x/trigger",
            "req-trig",
        )
        .await;
        let _ = trigger_command_task(
            &routes,
            &task,
            7,
            "daily-job",
            &Method::POST,
            "/api/v4/scheduler/tasks/x/trigger",
            "req-trig-ok",
        )
        .await;

        let recorded = store.commands.lock().unwrap();
        assert_eq!(recorded.len(), 10);
        for (op, maybe_id) in recorded.iter() {
            let cmd_id = maybe_id.as_deref().expect("command_id present");
            assert!(
                cmd_id.len() <= 200,
                "{op} command_id exceeded 200 bytes: len={} ({cmd_id:?})",
                cmd_id.len()
            );
            assert!(
                !cmd_id.bytes().any(|b| b.is_ascii_control()),
                "{op} command_id contains ASCII control byte: {cmd_id:?}"
            );
        }
        // Normal `daily-job` update and manual trigger command_ids append `:{16-hex}`
        // and use 16-byte (32-hex) random suffixes.
        let update_id = recorded[0].1.as_deref().unwrap();
        let update_parts: Vec<&str> = update_id.split(':').collect();
        assert_eq!(update_parts.len(), 4, "unexpected update id: {update_id}");
        assert_eq!(update_parts[0], "scheduler.update");
        assert_eq!(update_parts[1], "daily-job");
        assert_eq!(update_parts[2].len(), 32);
        assert_eq!(update_parts[3].len(), 16);

        let manual_result_id = recorded[8].1.as_deref().unwrap();
        let manual_parts: Vec<&str> = manual_result_id.split(':').collect();
        assert_eq!(
            manual_parts.len(),
            4,
            "unexpected manual id: {manual_result_id}"
        );
        assert_eq!(manual_parts[0], "scheduler.manual.result");
        assert_eq!(manual_parts[1], "daily-job");
        assert_eq!(
            manual_parts[2].len(),
            32,
            "manual trigger suffix must be random_hex(16)"
        );
        assert_eq!(manual_parts[3].len(), 16);
    }

    #[test]
    fn scheduler_command_id_matches_canonical_sha256_and_enforces_boundaries() {
        let op = "scheduler.task.update";
        let kind = "scheduler.update";
        let owner = 42_i64;
        let task_id = "task-alpha";
        let suffix = "0123456789abcdef0123456789abcdef";

        let mut canonical = json!({
            "task_id": task_id,
            "suffix": suffix,
            "owner_user_id": owner,
            "operation": op,
        });
        canonical.sort_all_objects();
        let expected_digest =
            crate::routes::sha256_hex(serde_json::to_string(&canonical).unwrap().as_bytes());
        let expected = format!("{kind}:{task_id}:{suffix}:{}", &expected_digest[..16]);

        let actual = scheduler_command_id(op, kind, owner, task_id, suffix);
        assert_eq!(actual, expected);
        assert_eq!(
            actual,
            scheduler_command_id(op, kind, owner, task_id, suffix)
        );

        // Exact 200 UTF-8 byte boundary retains candidate; 201 bytes switches to `<kind>:<owner>:<64-hex>`.
        let overhead = kind.len() + 1 + 1 + suffix.len() + 1 + 16;
        let exact_id = "a".repeat(MAX_RECEIPT_COMMAND_ID_BYTES - overhead);
        let at_200 = scheduler_command_id(op, kind, owner, &exact_id, suffix);
        assert_eq!(at_200.len(), MAX_RECEIPT_COMMAND_ID_BYTES);
        assert!(at_200.starts_with(&format!("{kind}:{exact_id}:{suffix}:")));

        let over_id = "a".repeat(MAX_RECEIPT_COMMAND_ID_BYTES - overhead + 1);
        let at_201 = scheduler_command_id(op, kind, owner, &over_id, suffix);
        assert!(at_201.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
        let fb_parts: Vec<&str> = at_201.split(':').collect();
        assert_eq!(fb_parts.len(), 3);
        assert_eq!(fb_parts[0], kind);
        assert_eq!(fb_parts[1], "42");
        assert_eq!(fb_parts[2].len(), 64);

        // Multi-byte UTF-8 uses UTF-8 byte length, not char count.
        let utf8_id = "中".repeat(60); // 180 bytes -> exceeds 200 with overhead.
        let utf8_cmd = scheduler_command_id(op, kind, owner, &utf8_id, suffix);
        assert!(utf8_cmd.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
        assert!(utf8_cmd.starts_with(&format!("{kind}:{owner}:")));

        // ASCII control bytes (including CR, LF, NUL, DEL) trigger fallback.
        for bad in ["bad\rid", "bad\nid", "bad\0id", "bad\x7fid", "bad\tid"] {
            let cmd = scheduler_command_id(op, kind, owner, bad, suffix);
            assert!(cmd.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
            assert!(!cmd.bytes().any(|b| b.is_ascii_control()));
            assert!(cmd.starts_with(&format!("{kind}:{owner}:")));
            assert_eq!(cmd.rsplit(':').next().unwrap().len(), 64);
        }

        // Different owners/ops/suffixes/task_ids produce distinct digests.
        assert_ne!(
            scheduler_command_id(op, kind, 1, &over_id, suffix),
            scheduler_command_id(op, kind, 2, &over_id, suffix)
        );
        assert_ne!(
            scheduler_command_id("scheduler.task.update", kind, owner, &over_id, suffix),
            scheduler_command_id("scheduler.task.delete", kind, owner, &over_id, suffix)
        );
        assert_ne!(
            scheduler_command_id(op, kind, owner, &over_id, suffix),
            scheduler_command_id(
                op,
                kind,
                owner,
                &over_id,
                "fedcba9876543210fedcba9876543210"
            )
        );

        // Even an oversized or control-bearing `kind` stays strictly bounded and control-free.
        let huge_kind = "k".repeat(220);
        let extreme = scheduler_command_id(op, &huge_kind, i64::MIN, task_id, suffix);
        assert!(extreme.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
        assert!(!extreme.bytes().any(|b| b.is_ascii_control()));
    }
}
