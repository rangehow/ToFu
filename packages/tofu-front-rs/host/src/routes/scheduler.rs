//! Native Rust handlers for scheduled jobs, poll logs, proactive status, and
//! timer reads/controls (mirrors `routes/api_v1/scheduler.py` +
//! `lib/scheduler/{manager,cron,proactive,authority}.py` +
//! `lib/scheduler/timer/_crud.py`):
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
//! Dynamic fallthroughs to Python:
//! - `GET /scheduler/tasks/{id}/history` when `execution_count > 0` (reads in-process ring buffer)
//! - `POST /scheduler/tasks/{id}/trigger` when task is an eligible agent task (starts live turn)
//! - `POST /timer/{id}/check` when timer is `active` (runs the readiness check)
//! - Scheduled task reads whose row carries a project creator grant.

use crate::auth::AuthContext;
use crate::routes::{
    civil_from_unix_secs, local_iso_now, local_now, percent_decode_segment, query_param,
    random_hex, require_owner_id, unix_secs_from_civil, v4_bad_request,
    v4_conditional_read_response, v4_forbidden, v4_internal_error, v4_json_response, v4_not_found,
    v4_problem_with_code, v4_storage_problem, v4_unauthorized, CivilDateTime, NativeRoutes,
    RouteStorageError,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::sync::Arc;

mod manual_trigger;

const PROJECT_WAKE_TYPE: &str = "project_wake";
const CREATOR_GRANT_KEY: &str = "creatorGrant";
const OWNER_PAUSE_KEY: &str = "ownerPaused";
const GRANT_VERSION: i64 = 1;
const SERVICE_TASK_TYPES: [&str; 2] = ["router_watchdog_review", "coordinator_commitment_due"];
const TIMER_LIST_PAGE_SIZE: usize = 50;
const SCHEDULABLE_TASK_TYPES: [&str; 4] = ["command", "python", "prompt", "agent"];
const ROLE_CREATE_TASK_TYPES: [&str; 4] = [PROJECT_WAKE_TYPE, "prompt", "command", "python"];
const CREATOR_ROLES: [&str; 3] = ["worker", "coordinator", "router"];
const DOW_NAMES: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];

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

#[allow(clippy::too_many_arguments)]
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
        SchedulerRoute::TaskHistory(task_id) => {
            handle_task_history(
                routes, method, path, &task_id, headers, principal, request_id,
            )
            .await
        }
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
        SchedulerRoute::TimerCancel(timer_id) => Some(
            handle_timer_cancel(routes, method, path, &timer_id, principal, request_id).await,
        ),
        SchedulerRoute::TimerTrigger(timer_id) => Some(
            handle_timer_delivery(routes, method, path, &timer_id, false, principal, request_id).await,
        ),
        SchedulerRoute::TimerCheck(timer_id) => Some(
            handle_timer_delivery(routes, method, path, &timer_id, true, principal, request_id).await,
        ),
    }
}

// ── Cron parsing, next-run computation, and description ───────────────
// Mirrors `packages/tofu-scheduler/src/cron.rs` and `lib/scheduler/cron.py`.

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

fn parse_tools_config_map(row: &Map<String, Value>) -> Map<String, Value> {
    match row.get("tools_config") {
        Some(Value::Object(map)) => map.clone(),
        Some(Value::String(text)) => {
            serde_json::from_str::<Value>(if text.is_empty() { "{}" } else { text })
                .ok()
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default()
        }
        _ => Map::new(),
    }
}

fn has_project_grant(row: &Map<String, Value>) -> bool {
    let task_type = row.get("task_type").and_then(Value::as_str).unwrap_or("");
    let grant_val = if task_type == PROJECT_WAKE_TYPE {
        row.get("command")
            .and_then(Value::as_str)
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
    } else if ROLE_CREATE_TASK_TYPES.contains(&task_type) {
        parse_tools_config_map(row).get(CREATOR_GRANT_KEY).cloned()
    } else {
        return false;
    };
    let Some(grant) = grant_val.as_ref().and_then(Value::as_object) else {
        return false;
    };
    let Some(creator) = grant.get("creator").and_then(Value::as_object) else {
        return false;
    };
    let role = creator.get("role").and_then(Value::as_str).unwrap_or("");
    if grant.get("version").and_then(Value::as_i64) != Some(GRANT_VERSION)
        || grant.get("scope").and_then(Value::as_str) != Some("project")
        || !CREATOR_ROLES.contains(&role)
    {
        return false;
    }
    let non_empty_str = |key: &str| {
        grant
            .get(key)
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
    };
    if !non_empty_str("projectPath")
        || !non_empty_str("coordinatorId")
        || !grant.get("reason").is_some_and(Value::is_string)
    {
        return false;
    }
    if role == "worker"
        && !creator
            .get("assignmentId")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
    {
        return false;
    }
    true
}

fn row_scope(row: &Map<String, Value>) -> &'static str {
    let task_type = row.get("task_type").and_then(Value::as_str).unwrap_or("");
    if task_type == PROJECT_WAKE_TYPE {
        return "project";
    }
    if SERVICE_TASK_TYPES.contains(&task_type) {
        return "service";
    }
    if SCHEDULABLE_TASK_TYPES.contains(&task_type) {
        return if has_project_grant(row) {
            "project"
        } else {
            "owner"
        };
    }
    "system"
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
        if has_project_grant(&row) {
            // Project-attributed rows resolve live `creator_state` via
            // ProjectDispatchRepository / ProjectCoordinationRepository.
            return None;
        }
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
    let row = match routes.query("scheduler.task.get", payload).await {
        Ok(Value::Null) => return Some(v4_not_found(method, "Task not found", path, request_id)),
        Ok(Value::Object(map)) => wire_task(map),
        Ok(_) => return Some(v4_not_found(method, "Task not found", path, request_id)),
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    };
    if has_project_grant(&row) {
        return None;
    }
    Some(v4_conditional_read_response(
        method,
        headers,
        &json!({"task": Value::Object(row)}),
        request_id,
    ))
}

#[allow(clippy::too_many_arguments)]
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
        // Mirror `lib/scheduler/proactive.py:get_poll_log` returning [] on failure.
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
    let mut get_payload = Map::new();
    get_payload.insert("task_id".to_owned(), Value::String(task_id.to_owned()));
    get_payload.insert("user_id".to_owned(), Value::from(owner_id));
    let row = match routes.query("scheduler.task.get", get_payload).await {
        Ok(Value::Null) => return v4_not_found(method, "Task not found", path, request_id),
        Ok(Value::Object(map)) => wire_task(map),
        Ok(_) => return v4_not_found(method, "Task not found", path, request_id),
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };

    let scope = row_scope(&row);
    let task_type = row.get("task_type").and_then(Value::as_str).unwrap_or("");
    let suffix = match random_hex(16) {
        Ok(hex) => hex,
        Err(msg) => {
            let err = RouteStorageError::new("database_unavailable", msg, true, Some(100), None);
            return v4_storage_problem(method, &err, path, request_id, false);
        }
    };

    let mut updates = Map::new();
    updates.insert("task_id".to_owned(), Value::String(task_id.to_owned()));
    updates.insert("user_id".to_owned(), Value::from(owner_id));
    updates.insert("enabled".to_owned(), Value::Bool(enable));
    updates.insert("updated_at".to_owned(), Value::String(local_iso_now()));
    if scope == "project" && task_type != PROJECT_WAKE_TYPE {
        let mut config = parse_tools_config_map(&row);
        if enable {
            config.remove(OWNER_PAUSE_KEY);
        } else {
            config.insert(OWNER_PAUSE_KEY.to_owned(), Value::Bool(true));
        }
        updates.insert("tools_config".to_owned(), Value::Object(config));
    }

    match routes
        .command(
            "scheduler.task.update",
            updates,
            Some(format!("scheduler.update:{task_id}:{suffix}")),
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
    let mut get_payload = Map::new();
    get_payload.insert("task_id".to_owned(), Value::String(task_id.to_owned()));
    get_payload.insert("user_id".to_owned(), Value::from(owner_id));
    match routes.query("scheduler.task.get", get_payload).await {
        Ok(Value::Null) => return v4_not_found(method, "Task not found", path, request_id),
        Ok(Value::Object(_)) => {}
        Ok(_) => return v4_not_found(method, "Task not found", path, request_id),
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    }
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
    match routes
        .command(
            "scheduler.task.delete",
            del_payload,
            Some(format!("scheduler.delete:{task_id}:{suffix}")),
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

#[allow(clippy::too_many_arguments)]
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
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let mut get_payload = Map::new();
    get_payload.insert("task_id".to_owned(), Value::String(task_id.to_owned()));
    get_payload.insert("user_id".to_owned(), Value::from(owner_id));
    match routes.query("scheduler.task.get", get_payload).await {
        Ok(Value::Null) => Some(v4_conditional_read_response(
            method,
            headers,
            &json!({"history": []}),
            request_id,
        )),
        Ok(Value::Object(obj)) => {
            let exec_count = obj
                .get("execution_count")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            if exec_count == 0 {
                Some(v4_conditional_read_response(
                    method,
                    headers,
                    &json!({"history": []}),
                    request_id,
                ))
            } else {
                // Task has executions that may live in Python's in-process ring buffer.
                None
            }
        }
        Ok(_) => Some(v4_conditional_read_response(
            method,
            headers,
            &json!({"history": []}),
            request_id,
        )),
        Err(error) => Some(v4_storage_problem(method, &error, path, request_id, false)),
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
            Some(manual_trigger::deliver(routes, &obj, owner_id, task_id, method, path, request_id).await)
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
            // Eligible agent task — fall through to Python to execute live turn.
            None
        }
        Ok(_) => Some(v4_not_found(method, "Task not found", path, request_id)),
        Err(error) => Some(v4_storage_problem(method, &error, path, request_id, false)),
    }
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
        .command("timer.cancel", payload, Some(format!("timer.cancel:{suffix}")))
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
    let Some(owner) = require_owner_id(Some(principal)).and_then(|id| u64::try_from(id).ok()) else {
        return v4_unauthorized(method, path, request_id);
    };
    if !principal.has_scope("admin") {
        return v4_forbidden(method, "Admin scope required", path, request_id);
    }
    let timer = match routes.query("timer.get", timer_identity(owner, timer_id)).await {
        Ok(Value::Null) => return v4_not_found(method, "Timer not found", path, request_id),
        Ok(timer) => timer,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    let status = timer["status"].as_str().unwrap_or("");
    if status != "active" {
        return v4_problem_with_code(
            method, StatusCode::CONFLICT, "timer_inactive",
            &format!("Timer is not active (status={status})"), path, request_id,
        );
    }
    if only_if_ready && timer["last_poll_decision"] != "ready" {
        return timer_readiness_unavailable(method, path, request_id);
    }
    match deliver_timer(routes, owner, timer_id, &timer, only_if_ready).await {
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
            Some("not_ready") => timer_readiness_unavailable(method, path, request_id),
            Some("missing") => v4_not_found(method, "Timer not found", path, request_id),
            Some("inactive") => v4_problem_with_code(
                method, StatusCode::CONFLICT, "timer_inactive",
                &format!("Timer is not active (status={})", value["status"].as_str().unwrap_or("")),
                path, request_id,
            ),
            Some("busy") => timer_delivery_retry(method, path, request_id),
            Some("target_missing") => v4_problem_with_code(
                method, StatusCode::CONFLICT, "timer_inactive",
                "Target conversation no longer exists", path, request_id,
            ),
            Some("model_missing") => v4_problem_with_code(
                method, StatusCode::SERVICE_UNAVAILABLE, "execution_host_unavailable",
                "The continuation has no model configuration", path, request_id,
            ),
            _ => v4_internal_error(method, "Storage did not confirm timer delivery", path, request_id),
        },
        Err(TimerDeliveryError::Commit(error)) if matches!(
            error.code.as_str(), "turn_in_progress" | "turn_lane_advanced" | "database_conflict"
        ) => {
            timer_delivery_retry(method, path, request_id)
        }
        Err(TimerDeliveryError::Identity) => {
            v4_internal_error(method, "Cannot assign timer delivery request", path, request_id)
        }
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
        .command("timer.update", payload, Some(format!("timer.deliver:{nonce}")))
        .await
        .map_err(TimerDeliveryError::Commit)
}

/// Recover already recorded readiness for the selected storage owner at service startup.
pub async fn recover_saved_ready_timers(
    routes: &NativeRoutes,
    owner: u64,
    is_stopping: impl Fn() -> bool,
    mut report_error: impl FnMut(&str),
) -> Result<(), RouteStorageError> {
    let mut payload = Map::from_iter([
        ("user_id".into(), json!(owner)),
        ("recovery_page".into(), json!(true)),
        ("limit".into(), json!(TIMER_LIST_PAGE_SIZE)),
    ]);
    while !is_stopping() {
        let page = routes.query("timer.list", payload.clone()).await?;
        let Some(timers) = page.as_array() else {
            return Err(RouteStorageError::new(
                "invalid_timer_page", "Storage did not return a timer page", false, None, None,
            ));
        };
        for timer in timers {
            if is_stopping() {
                return Ok(());
            }
            if timer["last_poll_decision"] == "ready" {
                let Some(id) = timer["id"].as_str() else {
                    report_error("invalid_timer_page");
                    continue;
                };
                let current = match routes.query("timer.get", timer_identity(owner, id)).await {
                    Ok(current) => current,
                    Err(error) => {
                        report_error(&error.code);
                        continue;
                    }
                };
                if current["status"] != "active" || current["last_poll_decision"] != "ready" {
                    continue;
                }
                match deliver_timer(routes, owner, id, &current, true).await {
                    Ok(value) if matches!(
                        value["outcome"].as_str(),
                        Some("started" | "inactive" | "not_ready" | "missing" | "busy")
                    ) => {},
                    Ok(_) => report_error("timer_delivery_unavailable"),
                    Err(TimerDeliveryError::Read(error) | TimerDeliveryError::Commit(error)) => {
                        report_error(&error.code);
                    }
                    Err(TimerDeliveryError::Identity) => {
                        report_error("timer_delivery_identity_unavailable");
                    }
                }
            }
        }
        if timers.len() < TIMER_LIST_PAGE_SIZE {
            return Ok(());
        }
        let last = &timers[TIMER_LIST_PAGE_SIZE - 1];
        let before = json!({"timer_id":last["id"], "created_at":last["created_at"]});
        if payload.get("before") == Some(&before) {
            return Err(RouteStorageError::new(
                "invalid_timer_page", "Storage timer cursor did not advance", false, None, None,
            ));
        }
        payload.insert("before".into(), before);
    }
    Ok(())
}

fn scheduled_config(
    routes: &NativeRoutes,
    tools: &Value,
    settings: Option<&Value>,
) -> Map<String, Value> {
    let mut stored = super::conversations::public_settings(
        settings, false,
    );
    let uses_default_model = ["model", "modelRef", "externalRuntime"].into_iter().all(|field| {
        match &stored[field] {
            Value::Null => true,
            Value::String(value) => value.trim().is_empty(),
            Value::Object(value) => value.is_empty(),
            _ => false,
        }
    });
    if uses_default_model {
        stored["serverModel"] = json!(super::server_config::default_conversation_model(routes));
    }
    let mut captured = super::conversations::public_settings(Some(tools), false)
        .as_object()
        .cloned()
        .unwrap_or_default();
    for key in ["model", "modelRef", "preferredProviderId", "externalRuntime", "serverModel",
                "planMode", "autoApply", "extraDirs", "readOnlyDirs", "thinkingDepth"] {
        captured.remove(key);
    }
    let mut config = super::conversations::resolve_conv_settings_map(
        &captured,
        stored.as_object().unwrap_or(&Map::new()),
    );
    if stored["planMode"] == true {
        config.insert("planMode".into(), json!(true));
    }
    for capability in ["autopilot", "autopilotEnabled", "desktopEnabled", "humanGuidanceEnabled"] {
        config.insert(capability.into(), json!(false));
    }
    config
}

fn timer_delivery_retry(method: &Method, path: &str, request_id: &str) -> Response<BoxBody> {
    v4_problem_with_code(
        method, StatusCode::CONFLICT, "timer_delivery_retry",
        "Timer delivery is waiting for the conversation lane", path, request_id,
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
}
