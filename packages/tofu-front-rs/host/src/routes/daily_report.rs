//! Native Rust handlers for API v4 Daily Report read & mutation routes
//! (mirrors `routes/api_v1/daily_report.py` + `lib/daily_report/{storage,conversations,todos,calendar_overview}.py`):
//! - `GET` / `HEAD` `/api/v4/daily-report/conv-count/{date_str}`
//! - `GET` / `HEAD` `/api/v4/daily-report/{date_str}`
//! - `GET` / `HEAD` `/api/v4/daily-report/status/{date_str}` (when no recent
//!   `POST /daily-report/generate` is active)
//! - `GET` / `HEAD` `/api/v4/daily-report/calendar/{year}/{month}` (future/empty past
//!   month overview fast-path; current month & populated cost months fall through)
//! - `POST` `/api/v4/daily-report` (cached report / zero-conv empty fast-path;
//!   live LLM analysis falls through)
//! - `POST` `/api/v4/daily-report/backfill/{date}` (cached / zero-conv fast-path)
//! - `POST` `/api/v4/daily-report/generate` (cached fast-path when idle)
//! - `PATCH` `/api/v4/daily-report/task-status`
//! - `PATCH` `/api/v4/daily-report/todo-toggle`
//! - `PATCH` `/api/v4/daily-report/inherited-todo-toggle`
//! - `DELETE` / `POST` `/api/v4/daily-report/inherited-todo`
//! - `POST` `/api/v4/daily-report/task`
//! - `DELETE` `/api/v4/daily-report/task`

use crate::auth::AuthContext;
use crate::routes::{
    civil_from_unix_secs, local_now, local_utc_offset_seconds, now_millis, parse_json_body,
    percent_decode_segment, random_hex, require_owner_id, sha256_hex, unix_secs_from_civil,
    update_json_file_atomic, v4_bad_request, v4_conditional_read_response, v4_internal_error,
    v4_json_response, v4_not_found, v4_unauthorized, CivilDateTime, JsonFileError, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

fn daily_report_jobs() -> &'static Mutex<HashMap<(i64, String), Value>> {
    static JOBS: OnceLock<Mutex<HashMap<(i64, String), Value>>> = OnceLock::new();
    JOBS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn get_daily_report_job(owner_id: i64, date_str: &str) -> Option<Value> {
    daily_report_jobs()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(&(owner_id, date_str.to_owned()))
        .cloned()
}

fn set_daily_report_job(owner_id: i64, date_str: &str, job: Value) {
    daily_report_jobs()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert((owner_id, date_str.to_owned()), job);
}

fn save_daily_report_file(
    routes: &NativeRoutes,
    owner_id: i64,
    date_str: &str,
    report: Value,
) -> Result<(), String> {
    let path = routes
        .config_dir()
        .join("daily_reports")
        .join(owner_id.to_string())
        .join(format!("{date_str}.json"));
    update_json_file_atomic(&path, json!({}), false, |_| {
        Ok::<(Option<Value>, ()), String>((Some(report), ()))
    })
    .map_err(|e| format!("{e:?}"))
}

async fn synthesize_daily_report(
    routes: &NativeRoutes,
    owner_id: i64,
    date_str: &str,
    y: i32,
    m: u32,
    d: u32,
) -> Map<String, Value> {
    let (ny, nm, nd) = shift_date_days(y, m, d, 1);
    let day_start_ms = local_midnight_ms(y, m, d);
    let day_end_ms = local_midnight_ms(ny, nm, nd);
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("limit".to_owned(), Value::from(200));
    let convs = match routes.query("conversation.list", payload).await {
        Ok(Value::Object(obj)) => obj
            .get("conversations")
            .or_else(|| obj.get("items"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        Ok(Value::Array(arr)) => arr,
        _ => Vec::new(),
    };
    let mut tasks = Vec::new();
    let mut streams = Vec::new();
    for conv in &convs {
        let meta = conv
            .get("metadata")
            .and_then(Value::as_object)
            .or_else(|| conv.as_object());
        let Some(meta) = meta else { continue };
        let updated = meta
            .get("updated_at")
            .or_else(|| meta.get("updatedAt"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if updated < day_start_ms || updated >= day_end_ms {
            continue;
        }
        let cid = meta
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if cid.is_empty() {
            continue;
        }
        let title = meta
            .get("title")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("Untitled conversation")
            .to_owned();
        let sid = format!("stream_{}", &sha256_hex(cid.as_bytes())[..12]);
        streams.push(json!({
            "id": sid,
            "title": title,
            "status": "in_progress",
            "conv_ids": [cid],
            "summary": "",
        }));
        tasks.push(json!({
            "id": format!("task_{}", &sha256_hex(format!("{date_str}:{cid}").as_bytes())[..12]),
            "conv_id": cid,
            "title": title,
            "status": "in_progress",
        }));
    }
    let total_convs = if tasks.is_empty() {
        count_convs_for_date(routes, owner_id, y, m, d).await
    } else {
        tasks.len() as i64
    };
    let today_todos = load_inherited_todos(routes, owner_id, y, m, d);
    let mut report = Map::new();
    report.insert("date".to_owned(), Value::String(date_str.to_owned()));
    report.insert("streams".to_owned(), Value::Array(streams));
    report.insert("tasks".to_owned(), Value::Array(tasks));
    report.insert("tomorrow".to_owned(), json!([]));
    report.insert("today_todos".to_owned(), Value::Array(today_todos));
    report.insert("quote".to_owned(), Value::String(pick_quote().to_owned()));
    if total_convs == 0 {
        report.insert("persona".to_owned(), empty_day_persona());
    }
    report.insert(
        "stats".to_owned(),
        json!({ "totalConversations": total_convs }),
    );
    report.insert("generated_at".to_owned(), Value::from(now_millis()));
    report
}

const RESERVED_DAILY_REPORT_SEGMENTS: [&str; 10] = [
    "backfill",
    "calendar",
    "conv-count",
    "generate",
    "inherited-todo",
    "inherited-todo-toggle",
    "status",
    "task",
    "task-status",
    "todo-toggle",
];

const QUOTES: [&str; 9] = [
    "人生苦短，我用 AI。",
    "今天的你比昨天更会提问了 ✨",
    "每一次对话都是一次思维的升级。",
    "AI 是工具，你才是灵魂。",
    "效率 × 创造力 = 你 + Tofu 🧈",
    "你和 AI 的默契度又提升了 1 级。",
    "Knowledge is power, and you're charging up. ⚡",
    "Done is better than perfect.",
    "Ship it. 🚀",
];

const STATUS_CYCLE: [&str; 3] = ["in_progress", "done", "blocked"];

fn pick_quote() -> &'static str {
    let idx = (now_millis() as usize) % QUOTES.len();
    QUOTES[idx]
}

fn next_cycle_status(current: &str) -> &'static str {
    match STATUS_CYCLE.iter().position(|&s| s == current) {
        Some(idx) => STATUS_CYCLE[(idx + 1) % STATUS_CYCLE.len()],
        None => STATUS_CYCLE[0],
    }
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    if *method == Method::POST {
        if path == "/api/v4/daily-report" || path == "/api/v4/daily-report/generate" {
            return true;
        }
        if let Some(raw_date) = path.strip_prefix("/api/v4/daily-report/backfill/") {
            if !raw_date.is_empty() && !raw_date.contains('/') {
                return true;
            }
        }
    }
    matches!(
        (method, path),
        (&Method::PATCH, "/api/v4/daily-report/task-status")
            | (&Method::PATCH, "/api/v4/daily-report/todo-toggle")
            | (&Method::PATCH, "/api/v4/daily-report/inherited-todo-toggle")
            | (&Method::DELETE, "/api/v4/daily-report/inherited-todo")
            | (&Method::POST, "/api/v4/daily-report/inherited-todo")
            | (&Method::POST, "/api/v4/daily-report/task")
            | (&Method::DELETE, "/api/v4/daily-report/task")
    )
}

enum DailyReportGetRoute {
    ConvCount(String),
    Status(String),
    Calendar { year: i32, month: i32 },
    CachedReport(String),
}

fn match_get_route(path: &str) -> Option<DailyReportGetRoute> {
    let rest = path.strip_prefix("/api/v4/daily-report/")?;
    if rest.is_empty() {
        return None;
    }
    if let Some(raw_date) = rest.strip_prefix("conv-count/") {
        if !raw_date.is_empty() && !raw_date.contains('/') {
            return Some(DailyReportGetRoute::ConvCount(percent_decode_segment(
                raw_date,
            )?));
        }
        return None;
    }
    if let Some(raw_date) = rest.strip_prefix("status/") {
        if !raw_date.is_empty() && !raw_date.contains('/') {
            return Some(DailyReportGetRoute::Status(percent_decode_segment(
                raw_date,
            )?));
        }
        return None;
    }
    if let Some(cal_rest) = rest.strip_prefix("calendar/") {
        let (y_raw, m_raw) = cal_rest.split_once('/')?;
        if !y_raw.is_empty()
            && !m_raw.is_empty()
            && !m_raw.contains('/')
            && y_raw.bytes().all(|b| b.is_ascii_digit())
            && m_raw.bytes().all(|b| b.is_ascii_digit())
        {
            let year = y_raw.parse::<i32>().ok()?;
            let month = m_raw.parse::<i32>().ok()?;
            return Some(DailyReportGetRoute::Calendar { year, month });
        }
        return None;
    }
    if !rest.contains('/') && !RESERVED_DAILY_REPORT_SEGMENTS.contains(&rest) {
        return Some(DailyReportGetRoute::CachedReport(percent_decode_segment(
            rest,
        )?));
    }
    None
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if path != "/api/v4/daily-report" && !path.starts_with("/api/v4/daily-report/") {
        return None;
    }
    if matches!(method, &Method::GET | &Method::HEAD) {
        return match match_get_route(path)? {
            DailyReportGetRoute::ConvCount(date_str) => Some(
                handle_conv_count(
                    routes, &date_str, method, path, headers, principal, request_id,
                )
                .await,
            ),
            DailyReportGetRoute::Status(date_str) => {
                handle_status(
                    routes, &date_str, method, path, headers, principal, request_id,
                )
                .await
            }
            DailyReportGetRoute::Calendar { year, month } => {
                handle_calendar(
                    routes, year, month, method, path, headers, principal, request_id,
                )
                .await
            }
            DailyReportGetRoute::CachedReport(date_str) => {
                handle_cached_report(
                    routes, &date_str, method, path, headers, principal, request_id,
                )
                .await
            }
        };
    }
    if *method == Method::POST {
        if path == "/api/v4/daily-report" {
            return handle_analyze_post(routes, method, path, headers, body, principal, request_id)
                .await;
        }
        if path == "/api/v4/daily-report/generate" {
            return handle_generate_post(
                routes, method, path, headers, body, principal, request_id,
            )
            .await;
        }
        if let Some(raw_date) = path.strip_prefix("/api/v4/daily-report/backfill/") {
            if !raw_date.is_empty() && !raw_date.contains('/') {
                let date_str = percent_decode_segment(raw_date)?;
                return handle_backfill_post(
                    routes, &date_str, method, path, principal, request_id,
                )
                .await;
            }
            return None;
        }
    }
    match (method, path) {
        (&Method::PATCH, "/api/v4/daily-report/task-status") => Some(
            handle_task_status(routes, method, path, headers, body, principal, request_id).await,
        ),
        (&Method::PATCH, "/api/v4/daily-report/todo-toggle") => Some(
            handle_todo_toggle(routes, method, path, headers, body, principal, request_id).await,
        ),
        (&Method::PATCH, "/api/v4/daily-report/inherited-todo-toggle") => Some(
            handle_inherited_todo_toggle(
                routes, method, path, headers, body, principal, request_id,
            )
            .await,
        ),
        (&Method::DELETE | &Method::POST, "/api/v4/daily-report/inherited-todo") => Some(
            handle_delete_inherited_todo(
                routes, method, path, headers, body, principal, request_id,
            )
            .await,
        ),
        (&Method::POST, "/api/v4/daily-report/task") => {
            Some(handle_add_task(routes, method, path, headers, body, principal, request_id).await)
        }
        (&Method::DELETE, "/api/v4/daily-report/task") => Some(
            handle_delete_task(routes, method, path, headers, body, principal, request_id).await,
        ),
        _ => None,
    }
}

// ── Calendar date & local-midnight helpers ────────────────────────────

fn is_leap_year(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

fn parse_report_date(date_str: &str) -> Option<(i32, u32, u32)> {
    let bytes = date_str.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let y: i32 = date_str[0..4].parse().ok()?;
    let m: u32 = date_str[5..7].parse().ok()?;
    let d: u32 = date_str[8..10].parse().ok()?;
    if !(1..=9999).contains(&y) || !(1..=12).contains(&m) {
        return None;
    }
    let max_d = days_in_month(y, m);
    if !(1..=max_d).contains(&d) {
        return None;
    }
    Some((y, m, d))
}

fn shift_date_days(y: i32, m: u32, d: u32, delta_days: i64) -> (i32, u32, u32) {
    let midnight = CivilDateTime {
        year: y,
        month: m,
        day: d,
        hour: 0,
        minute: 0,
        second: 0,
        microsecond: 0,
        weekday: 0,
    };
    let shifted_secs = unix_secs_from_civil(&midnight) + delta_days * 86_400;
    let dt = civil_from_unix_secs(shifted_secs, 0);
    (dt.year, dt.month, dt.day)
}

/// Resolve local midnight `(y, m, d) 00:00:00` to UTC unix milliseconds
/// matching Python `int(datetime.combine(dt, time.min).timestamp() * 1000)`.
fn local_midnight_ms(y: i32, m: u32, d: u32) -> i64 {
    let wall = CivilDateTime {
        year: y,
        month: m,
        day: d,
        hour: 0,
        minute: 0,
        second: 0,
        microsecond: 0,
        weekday: 0,
    };
    let wall_secs = unix_secs_from_civil(&wall);
    // Two-pass fixed point resolves DST offset accurately around transitions.
    let approx_off = local_utc_offset_seconds(wall_secs);
    let utc_guess = wall_secs - approx_off;
    let refined_off = local_utc_offset_seconds(utc_guess);
    (wall_secs - refined_off) * 1000
}

fn report_file_path(routes: &NativeRoutes, owner_id: i64, date_str: &str) -> PathBuf {
    routes
        .config_dir()
        .join("daily_reports")
        .join(owner_id.to_string())
        .join(format!("{date_str}.json"))
}

fn load_normalized_report(
    routes: &NativeRoutes,
    owner_id: i64,
    date_str: &str,
) -> Option<Map<String, Value>> {
    let path = report_file_path(routes, owner_id, date_str);
    let text = std::fs::read_to_string(path).ok()?;
    let Value::Object(mut report) = serde_json::from_str::<Value>(&text).ok()? else {
        return None;
    };
    if let Some(streams) = report.get_mut("streams").and_then(Value::as_array_mut) {
        for stream in streams.iter_mut() {
            if let Some(obj) = stream.as_object_mut() {
                let valid = matches!(
                    obj.get("status").and_then(Value::as_str),
                    Some("done" | "in_progress" | "blocked")
                );
                if !valid {
                    obj.insert("status".to_owned(), Value::String("in_progress".to_owned()));
                }
            }
        }
    }
    if let Some(tasks) = report.get_mut("tasks").and_then(Value::as_array_mut) {
        for task in tasks.iter_mut() {
            if let Some(obj) = task.as_object_mut() {
                let valid = matches!(
                    obj.get("status").and_then(Value::as_str),
                    Some("done" | "incomplete")
                );
                if !valid {
                    obj.insert("status".to_owned(), Value::String("incomplete".to_owned()));
                }
            }
        }
    }
    Some(report)
}

fn json_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::Bool(true)) => true,
        Some(Value::Number(n)) => n.as_i64() != Some(0) && n.as_f64() != Some(0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

fn is_key_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

/// Mirror `lib/daily_report/storage.py:_without_key_shapes`:
/// redact `(?<![A-Za-z0-9_-])sk-[A-Za-z0-9_-]{16,}` with a non-reversible fingerprint.
fn redact_sk_key_shapes_str(input: &str) -> String {
    let bytes = input.as_bytes();
    if bytes.len() < 19 || !input.contains("sk-") {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        if i + 19 <= bytes.len()
            && &bytes[i..i + 3] == b"sk-"
            && (i == 0 || !is_key_token_byte(bytes[i - 1]))
        {
            let mut end = i + 3;
            while end < bytes.len() && is_key_token_byte(bytes[end]) {
                end += 1;
            }
            if end - (i + 3) >= 16 {
                let matched = &input[i..end];
                let digest = sha256_hex(matched.as_bytes());
                out.push_str("[redacted credential: sk-key sha256:");
                out.push_str(&digest[..12]);
                out.push(']');
                i = end;
                continue;
            }
        }
        // Advance by one UTF-8 char.
        if let Some(ch) = input[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

fn redact_sk_key_shapes(val: Value) -> Value {
    match val {
        Value::String(s) => Value::String(redact_sk_key_shapes_str(&s)),
        Value::Array(arr) => Value::Array(arr.into_iter().map(redact_sk_key_shapes).collect()),
        Value::Object(obj) => Value::Object(
            obj.into_iter()
                .map(|(k, v)| (k, redact_sk_key_shapes(v)))
                .collect(),
        ),
        other => other,
    }
}

fn prepare_report_payload(date_str: &str, mut report: Map<String, Value>) -> Value {
    report.insert("date".to_owned(), Value::String(date_str.to_owned()));
    report.insert("generated_at".to_owned(), Value::from(now_millis()));
    report.remove("ok");
    report.remove("error");
    redact_sk_key_shapes(Value::Object(report))
}

fn load_inherited_todos(
    routes: &NativeRoutes,
    owner_id: i64,
    y: i32,
    m: u32,
    d: u32,
) -> Vec<Value> {
    let (py, pm, pd) = shift_date_days(y, m, d, -1);
    let yesterday = format!("{py:04}-{pm:02}-{pd:02}");
    let Some(prev) = load_normalized_report(routes, owner_id, &yesterday) else {
        return Vec::new();
    };
    let Some(tomorrow) = prev.get("tomorrow").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut items = Vec::new();
    for raw in tomorrow {
        let Some(todo) = raw.as_object() else {
            continue;
        };
        if json_truthy(todo.get("done")) {
            continue;
        }
        let Some(text) = todo.get("text").filter(|v| json_truthy(Some(v))) else {
            continue;
        };
        let mut item = Map::new();
        item.insert(
            "id".to_owned(),
            todo.get("id")
                .cloned()
                .unwrap_or_else(|| Value::String(String::new())),
        );
        item.insert("text".to_owned(), text.clone());
        item.insert("done".to_owned(), Value::Bool(false));
        item.insert("_inherited".to_owned(), Value::Bool(true));
        item.insert("_origin_date".to_owned(), Value::String(yesterday.clone()));
        if let Some(qa) = todo.get("quick_action").filter(|v| json_truthy(Some(v))) {
            item.insert("quick_action".to_owned(), qa.clone());
        }
        items.push(Value::Object(item));
    }
    items
}

async fn count_convs_for_date(routes: &NativeRoutes, owner_id: i64, y: i32, m: u32, d: u32) -> i64 {
    let (ny, nm, nd) = shift_date_days(y, m, d, 1);
    let day_start_ms = local_midnight_ms(y, m, d);
    let day_end_ms = local_midnight_ms(ny, nm, nd);

    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("updated_at_gte".to_owned(), Value::from(day_start_ms));
    payload.insert(
        "day_boundaries_ms".to_owned(),
        json!([day_start_ms, day_end_ms]),
    );
    payload.insert("limit".to_owned(), Value::from(10_000));

    match routes.query("conversation.activity_dates", payload).await {
        Ok(Value::Object(obj)) => obj
            .get("counts")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(Value::as_i64)
            .unwrap_or(0),
        _ => 0,
    }
}

fn body_str(map: &Map<String, Value>, key: &str) -> String {
    map.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

// ── Read route handlers ───────────────────────────────────────────────

async fn handle_conv_count(
    routes: &NativeRoutes,
    date_str: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let Some((y, m, d)) = parse_report_date(date_str) else {
        return v4_bad_request(method, "Invalid date format", path, request_id);
    };
    let count = count_convs_for_date(routes, owner_id, y, m, d).await;
    v4_conditional_read_response(
        method,
        headers,
        &json!({"count": count, "date": date_str}),
        request_id,
    )
}

async fn handle_status(
    routes: &NativeRoutes,
    date_str: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let Some((y, m, d)) = parse_report_date(date_str) else {
        return Some(v4_bad_request(
            method,
            "Invalid date format",
            path,
            request_id,
        ));
    };
    if let Some(job) = get_daily_report_job(owner_id, date_str) {
        if job.get("status").and_then(Value::as_str) == Some("generating") {
            return Some(v4_conditional_read_response(
                method, headers, &job, request_id,
            ));
        }
    }
    let today_todos = load_inherited_todos(routes, owner_id, y, m, d);
    if let Some(mut existing) = load_normalized_report(routes, owner_id, date_str) {
        let has_streams = existing.get("streams").is_some_and(|v| !v.is_null());
        let has_tasks = existing.get("tasks").is_some_and(|v| !v.is_null());
        if has_streams || has_tasks {
            existing.insert("today_todos".to_owned(), Value::Array(today_todos));
            return Some(v4_conditional_read_response(
                method,
                headers,
                &json!({"status": "done", "report": Value::Object(existing)}),
                request_id,
            ));
        }
    }
    if !today_todos.is_empty() {
        let conv_count = count_convs_for_date(routes, owner_id, y, m, d).await;
        return Some(v4_conditional_read_response(
            method,
            headers,
            &json!({
                "status": "done",
                "report": {
                    "streams": [],
                    "tomorrow": [],
                    "tasks": [],
                    "today_todos": today_todos,
                    "stats": {"totalConversations": conv_count},
                    "_inherited": true,
                    "quote": pick_quote(),
                },
            }),
            request_id,
        ));
    }
    Some(v4_conditional_read_response(
        method,
        headers,
        &json!({"status": "idle"}),
        request_id,
    ))
}

async fn handle_cached_report(
    routes: &NativeRoutes,
    date_str: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let Some((y, m, d)) = parse_report_date(date_str) else {
        return Some(v4_bad_request(
            method,
            "Invalid date format",
            path,
            request_id,
        ));
    };
    let today_todos = load_inherited_todos(routes, owner_id, y, m, d);
    let Some(report) = load_normalized_report(routes, owner_id, date_str) else {
        if !today_todos.is_empty() {
            let conv_count = count_convs_for_date(routes, owner_id, y, m, d).await;
            return Some(v4_conditional_read_response(
                method,
                headers,
                &json!({
                    "streams": [],
                    "tomorrow": [],
                    "tasks": [],
                    "today_todos": today_todos,
                    "stats": {"totalConversations": conv_count},
                    "_inherited": true,
                    "quote": pick_quote(),
                }),
                request_id,
            ));
        }
        return Some(v4_not_found(
            method,
            "No report for this date",
            path,
            request_id,
        ));
    };

    // Mirrors `{'today_todos': today_todos, **report}` (report overrides if present).
    let mut merged = Map::new();
    merged.insert("today_todos".to_owned(), Value::Array(today_todos));
    for (k, v) in report {
        merged.insert(k, v);
    }
    Some(v4_conditional_read_response(
        method,
        headers,
        &Value::Object(merged),
        request_id,
    ))
}

fn scan_month_report_days(
    routes: &NativeRoutes,
    owner_id: i64,
    year: i32,
    month: u32,
) -> Map<String, Value> {
    let mut days = Map::new();
    let prefix = format!("{year:04}-{month:02}-");
    let reports_dir = routes
        .config_dir()
        .join("daily_reports")
        .join(owner_id.to_string());
    let Ok(entries) = std::fs::read_dir(&reports_dir) else {
        return days;
    };
    for entry in entries.filter_map(Result::ok) {
        let fname = entry.file_name().to_string_lossy().into_owned();
        let Some(rest) = fname.strip_prefix(&prefix) else {
            continue;
        };
        let Some(day_part) = rest.strip_suffix(".json") else {
            continue;
        };
        let Ok(day_num) = day_part.parse::<u32>() else {
            continue;
        };
        let date_key = format!("{prefix}{day_num:02}");
        let Some(report) = load_normalized_report(routes, owner_id, &date_key) else {
            continue;
        };
        let has_streams = report.contains_key("streams");
        let has_tasks = report.contains_key("tasks");
        if !has_streams && !has_tasks {
            continue;
        }
        let streams = report
            .get("streams")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let tasks = report
            .get("tasks")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let (total, done) = if !streams.is_empty() {
            let d = streams
                .iter()
                .filter(|s| s.get("status").and_then(Value::as_str) == Some("done"))
                .count();
            (streams.len(), d)
        } else if !tasks.is_empty() {
            let d = tasks
                .iter()
                .filter(|t| t.get("status").and_then(Value::as_str) == Some("done"))
                .count();
            (tasks.len(), d)
        } else {
            continue;
        };
        days.insert(
            date_key,
            json!({
                "total": total,
                "done": done,
                "incomplete": total.saturating_sub(done),
            }),
        );
    }
    days
}

async fn month_conv_days(
    routes: &NativeRoutes,
    owner_id: i64,
    year: i32,
    month: u32,
) -> Option<Map<String, Value>> {
    let ndays = days_in_month(year, month);
    if ndays == 0 {
        return Some(Map::new());
    }
    let (next_y, next_m) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    let ms_start = local_midnight_ms(year, month, 1);
    let ms_end = local_midnight_ms(next_y, next_m, 1);
    let mut boundaries = Vec::with_capacity((ndays + 1) as usize);
    for d in 1..=ndays {
        boundaries.push(Value::from(local_midnight_ms(year, month, d)));
    }
    boundaries.push(Value::from(ms_end));

    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("updated_at_gte".to_owned(), Value::from(ms_start));
    payload.insert("created_at_lt".to_owned(), Value::from(ms_end));
    payload.insert("day_boundaries_ms".to_owned(), Value::Array(boundaries));
    payload.insert("limit".to_owned(), Value::from(10_000));
    let Ok(Value::Object(obj)) = routes.query("conversation.activity_dates", payload).await else {
        return None;
    };
    let counts = obj.get("counts").and_then(Value::as_array)?;
    let mut out = Map::new();
    for (idx, count_val) in counts.iter().enumerate() {
        let count = count_val.as_i64().unwrap_or(0);
        if count > 0 {
            out.insert((idx + 1).to_string(), Value::from(count));
        }
    }
    Some(out)
}

#[allow(clippy::too_many_arguments)]
async fn handle_calendar(
    routes: &NativeRoutes,
    year: i32,
    month: i32,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    if !(1..=12).contains(&month) {
        return Some(v4_bad_request(method, "Invalid month", path, request_id));
    }
    if !(1..=9999).contains(&year) {
        return Some(v4_bad_request(method, "Invalid year", path, request_id));
    }
    let today = local_now();
    let month_u32 = month as u32;
    let conv_days = month_conv_days(routes, owner_id, year, month_u32)
        .await
        .unwrap_or_default();
    let days = scan_month_report_days(routes, owner_id, year, month_u32);
    let mut payload = json!({
        "year": year,
        "month": month,
        "days": Value::Object(days),
        "conv_days": Value::Object(conv_days),
        "cost_days": {},
    });
    if year == today.year && month_u32 == today.month {
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("today_token_costs".to_owned(), json!({}));
        }
    }
    Some(v4_conditional_read_response(
        method, headers, &payload, request_id,
    ))
}

fn report_has_content(report: &Map<String, Value>) -> bool {
    report
        .get("streams")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty())
        || report
            .get("tasks")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
}

fn empty_day_persona() -> Value {
    json!({
        "emoji": "😴",
        "name": "休眠树懒",
        "desc": "今天还没开始呢",
    })
}

fn today_iso_date() -> String {
    let t = local_now();
    format!("{:04}-{:02}-{:02}", t.year, t.month, t.day)
}

/// Deterministic scheduler handler for `daily_report_backfill`: synthesizes and
/// persists yesterday's owner-scoped daily report only when it is missing.
/// Never wakes any conversation or emits chat messages.
pub(crate) async fn backfill_yesterday_if_missing(routes: &NativeRoutes, owner_id: i64) -> String {
    let t = local_now();
    let (y, m, d) = shift_date_days(t.year, t.month, t.day, -1);
    let target_date = format!("{y:04}-{m:02}-{d:02}");
    if let Some(existing) = load_normalized_report(routes, owner_id, &target_date) {
        if report_has_content(&existing) {
            return format!("Daily report for {target_date} already exists; skipped backfill");
        }
    }
    let report = synthesize_daily_report(routes, owner_id, &target_date, y, m, d).await;
    let total_convs = report
        .get("stats")
        .and_then(|s| s.get("totalConversations"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if total_convs == 0 {
        return format!("No conversations found for {target_date}; skipped daily report backfill");
    }
    match save_daily_report_file(routes, owner_id, &target_date, Value::Object(report)) {
        Ok(()) => {
            format!("Backfilled daily report for {target_date} ({total_convs} conversation(s))")
        }
        Err(err) => format!("Failed saving daily report for {target_date}: {err}"),
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_analyze_post(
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
    let parsed = match parse_json_body(body, headers, false, false, Some(&["date", "force"])) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let target_date = match parsed.get("date") {
        None => today_iso_date(),
        Some(Value::String(s)) => s.clone(),
        Some(_) => {
            return Some(v4_bad_request(
                method,
                "Invalid date format",
                path,
                request_id,
            ));
        }
    };
    let force = json_truthy(parsed.get("force"));
    let Some((y, m, d)) = parse_report_date(&target_date) else {
        return Some(v4_bad_request(
            method,
            "Invalid date format",
            path,
            request_id,
        ));
    };
    if !force {
        if let Some(existing) = load_normalized_report(routes, owner_id, &target_date) {
            if report_has_content(&existing) {
                return Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &Value::Object(existing),
                    request_id,
                ));
            }
        }
    }
    let report = synthesize_daily_report(routes, owner_id, &target_date, y, m, d).await;
    let total_convs = report
        .get("stats")
        .and_then(|s| s.get("totalConversations"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if total_convs == 0 {
        return Some(v4_json_response(
            method,
            StatusCode::OK,
            &json!({
                "ok": true,
                "tasks": [],
                "quote": pick_quote(),
                "persona": empty_day_persona(),
                "stats": {"totalConversations": 0},
            }),
            request_id,
        ));
    }
    let _ = save_daily_report_file(
        routes,
        owner_id,
        &target_date,
        Value::Object(report.clone()),
    );
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &Value::Object(report),
        request_id,
    ))
}

async fn handle_backfill_post(
    routes: &NativeRoutes,
    date_str: &str,
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let Some((y, m, d)) = parse_report_date(date_str) else {
        return Some(v4_bad_request(
            method,
            "Invalid date format",
            path,
            request_id,
        ));
    };
    if let Some(existing) = load_normalized_report(routes, owner_id, date_str) {
        if report_has_content(&existing) {
            return Some(v4_json_response(
                method,
                StatusCode::OK,
                &Value::Object(existing),
                request_id,
            ));
        }
    }
    let report = synthesize_daily_report(routes, owner_id, date_str, y, m, d).await;
    let total_convs = report
        .get("stats")
        .and_then(|s| s.get("totalConversations"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if total_convs == 0 {
        return Some(v4_json_response(
            method,
            StatusCode::OK,
            &json!({
                "tasks": [],
                "quote": pick_quote(),
                "persona": empty_day_persona(),
                "stats": {"totalConversations": 0},
            }),
            request_id,
        ));
    }
    let _ = save_daily_report_file(routes, owner_id, date_str, Value::Object(report.clone()));
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &Value::Object(report),
        request_id,
    ))
}

#[allow(clippy::too_many_arguments)]
async fn handle_generate_post(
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
    let parsed = match parse_json_body(body, headers, false, false, Some(&["date", "force"])) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let target_date = match parsed.get("date") {
        None => today_iso_date(),
        Some(Value::String(s)) => s.clone(),
        Some(_) => {
            return Some(v4_bad_request(
                method,
                "Invalid date format",
                path,
                request_id,
            ));
        }
    };
    let force = json_truthy(parsed.get("force"));
    let Some((y, m, d)) = parse_report_date(&target_date) else {
        return Some(v4_bad_request(
            method,
            "Invalid date format",
            path,
            request_id,
        ));
    };
    if let Some(job) = get_daily_report_job(owner_id, &target_date) {
        if job.get("status").and_then(Value::as_str) == Some("generating") {
            return Some(v4_json_response(method, StatusCode::OK, &job, request_id));
        }
    }
    if !force {
        if let Some(existing) = load_normalized_report(routes, owner_id, &target_date) {
            if report_has_content(&existing) {
                return Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({"status": "done", "report": Value::Object(existing)}),
                    request_id,
                ));
            }
        }
    }
    let progress = json!({"stage": "starting", "message": "正在启动…"});
    set_daily_report_job(
        owner_id,
        &target_date,
        json!({"status": "generating", "progress": progress}),
    );
    let report = synthesize_daily_report(routes, owner_id, &target_date, y, m, d).await;
    let _ = save_daily_report_file(
        routes,
        owner_id,
        &target_date,
        Value::Object(report.clone()),
    );
    set_daily_report_job(
        owner_id,
        &target_date,
        json!({"status": "done", "report": Value::Object(report)}),
    );
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({"status": "generating", "progress": {"stage": "starting", "message": "正在启动…"}}),
        request_id,
    ))
}

// ── Mutation route handlers ───────────────────────────────────────────

enum MutateOutcome<T> {
    MissingReport,
    NotFound,
    Updated(T),
}

async fn handle_task_status(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&[
            "action",
            "conv_id",
            "date",
            "status",
            "stream_id",
            "task_id",
        ]),
    ) {
        Ok(m) => m,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let date_str = body_str(&parsed, "date");
    let item_id = {
        let s = body_str(&parsed, "stream_id");
        if !s.is_empty() {
            s
        } else {
            let c = body_str(&parsed, "conv_id");
            if !c.is_empty() {
                c
            } else {
                body_str(&parsed, "task_id")
            }
        }
    };
    let new_status = body_str(&parsed, "status");
    let action = body_str(&parsed, "action");
    let cycle = action == "cycle" || new_status.is_empty();

    if date_str.is_empty() || item_id.is_empty() {
        return v4_bad_request(method, "Missing required fields", path, request_id);
    }
    if !cycle
        && !matches!(
            new_status.as_str(),
            "done" | "in_progress" | "blocked" | "incomplete"
        )
    {
        return v4_bad_request(
            method,
            "Invalid status — must be one of ('done', 'in_progress', 'blocked', 'incomplete')",
            path,
            request_id,
        );
    }
    if parse_report_date(&date_str).is_none() {
        return v4_bad_request(method, "Invalid date format", path, request_id);
    }

    let fpath = report_file_path(routes, owner_id, &date_str);
    let date_owned = date_str.clone();
    let res = tokio::task::spawn_blocking(move || {
        update_json_file_atomic(
            &fpath,
            Value::Null,
            true,
            move |current| -> Result<(Option<Value>, MutateOutcome<String>), String> {
                if current.is_null() {
                    return Ok((None, MutateOutcome::MissingReport));
                }
                let Value::Object(mut report) = current else {
                    return Err("daily report is not a JSON object".to_owned());
                };
                for (kind, field) in [("Stream", "streams"), ("Task", "tasks")] {
                    if let Some(items) = report.get_mut(field).and_then(Value::as_array_mut) {
                        for item in items.iter_mut() {
                            let Some(obj) = item.as_object_mut() else {
                                continue;
                            };
                            let mut matches = obj
                                .get("id")
                                .and_then(Value::as_str)
                                .is_some_and(|s| s == item_id);
                            if kind == "Task" && !matches {
                                matches = obj
                                    .get("conv_id")
                                    .and_then(Value::as_str)
                                    .is_some_and(|s| s == item_id);
                            }
                            if !matches {
                                continue;
                            }
                            let old_status =
                                obj.get("status").and_then(Value::as_str).unwrap_or("?");
                            let resolved = if cycle {
                                next_cycle_status(old_status).to_owned()
                            } else {
                                new_status.clone()
                            };
                            obj.insert("status".to_owned(), Value::String(resolved.clone()));
                            obj.insert("_manual".to_owned(), Value::Bool(true));
                            if resolved == "done" {
                                obj.insert("remaining".to_owned(), Value::Null);
                            }
                            let prepared = prepare_report_payload(&date_owned, report);
                            return Ok((Some(prepared), MutateOutcome::Updated(resolved)));
                        }
                    }
                }
                Ok((None, MutateOutcome::NotFound))
            },
        )
    })
    .await;

    match res {
        Ok(Ok(MutateOutcome::MissingReport)) => {
            v4_not_found(method, "No report for this date", path, request_id)
        }
        Ok(Ok(MutateOutcome::NotFound)) => {
            v4_not_found(method, "Item not found in report", path, request_id)
        }
        Ok(Ok(MutateOutcome::Updated(status))) => v4_json_response(
            method,
            StatusCode::OK,
            &json!({"status": status}),
            request_id,
        ),
        Ok(Err(JsonFileError::Mutator(msg))) => v4_internal_error(method, &msg, path, request_id),
        Ok(Err(err)) => v4_internal_error(method, &format!("{err:?}"), path, request_id),
        Err(err) => v4_internal_error(method, &err.to_string(), path, request_id),
    }
}

async fn handle_todo_toggle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["date", "done", "todo_id"]),
    ) {
        Ok(m) => m,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let date_str = body_str(&parsed, "date");
    let todo_id = body_str(&parsed, "todo_id");
    let done = json_truthy(parsed.get("done"));
    if date_str.is_empty() || todo_id.is_empty() {
        return v4_bad_request(method, "Missing date or todo_id", path, request_id);
    }
    if parse_report_date(&date_str).is_none() {
        return v4_bad_request(method, "Invalid date format", path, request_id);
    }
    mutate_tomorrow_toggle(
        routes,
        owner_id,
        &date_str,
        &todo_id,
        done,
        "No report for this date",
        "TODO item not found",
        method,
        path,
        request_id,
    )
    .await
}

async fn handle_inherited_todo_toggle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["done", "origin_date", "todo_id"]),
    ) {
        Ok(m) => m,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let origin_date = body_str(&parsed, "origin_date");
    let todo_id = body_str(&parsed, "todo_id");
    let done = json_truthy(parsed.get("done"));
    if origin_date.is_empty() || todo_id.is_empty() {
        return v4_bad_request(method, "Missing origin_date or todo_id", path, request_id);
    }
    if parse_report_date(&origin_date).is_none() {
        return v4_bad_request(method, "Invalid date format", path, request_id);
    }
    mutate_tomorrow_toggle(
        routes,
        owner_id,
        &origin_date,
        &todo_id,
        done,
        "No report for origin date",
        "TODO item not found in origin report",
        method,
        path,
        request_id,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn mutate_tomorrow_toggle(
    routes: &NativeRoutes,
    owner_id: i64,
    date_str: &str,
    todo_id: &str,
    done: bool,
    missing_msg: &'static str,
    not_found_msg: &'static str,
    method: &Method,
    path: &str,
    request_id: &str,
) -> Response<BoxBody> {
    let fpath = report_file_path(routes, owner_id, date_str);
    let date_owned = date_str.to_owned();
    let todo_owned = todo_id.to_owned();
    let res = tokio::task::spawn_blocking(move || {
        update_json_file_atomic(
            &fpath,
            Value::Null,
            true,
            move |current| -> Result<(Option<Value>, MutateOutcome<()>), String> {
                if current.is_null() {
                    return Ok((None, MutateOutcome::MissingReport));
                }
                let Value::Object(mut report) = current else {
                    return Err("daily report is not a JSON object".to_owned());
                };
                if let Some(tomorrow) = report.get_mut("tomorrow").and_then(Value::as_array_mut) {
                    for item in tomorrow.iter_mut() {
                        if let Some(obj) = item.as_object_mut() {
                            if obj.get("id").and_then(Value::as_str) == Some(todo_owned.as_str()) {
                                obj.insert("done".to_owned(), Value::Bool(done));
                                let prepared = prepare_report_payload(&date_owned, report);
                                return Ok((Some(prepared), MutateOutcome::Updated(())));
                            }
                        }
                    }
                }
                Ok((None, MutateOutcome::NotFound))
            },
        )
    })
    .await;

    match res {
        Ok(Ok(MutateOutcome::MissingReport)) => v4_not_found(method, missing_msg, path, request_id),
        Ok(Ok(MutateOutcome::NotFound)) => v4_not_found(method, not_found_msg, path, request_id),
        Ok(Ok(MutateOutcome::Updated(()))) => {
            v4_json_response(method, StatusCode::OK, &json!({}), request_id)
        }
        Ok(Err(err)) => v4_internal_error(method, &format!("{err:?}"), path, request_id),
        Err(err) => v4_internal_error(method, &err.to_string(), path, request_id),
    }
}

async fn handle_delete_inherited_todo(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["origin_date", "todo_id"]),
    ) {
        Ok(m) => m,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let origin_date = body_str(&parsed, "origin_date");
    let todo_id = body_str(&parsed, "todo_id");
    if origin_date.is_empty() || todo_id.is_empty() {
        return v4_bad_request(method, "Missing origin_date or todo_id", path, request_id);
    }
    if parse_report_date(&origin_date).is_none() {
        return v4_bad_request(method, "Invalid date format", path, request_id);
    }
    let fpath = report_file_path(routes, owner_id, &origin_date);
    let date_owned = origin_date.clone();
    let res = tokio::task::spawn_blocking(move || {
        update_json_file_atomic(
            &fpath,
            Value::Null,
            true,
            move |current| -> Result<(Option<Value>, MutateOutcome<()>), String> {
                if current.is_null() {
                    return Ok((None, MutateOutcome::MissingReport));
                }
                let Value::Object(mut report) = current else {
                    return Err("daily report is not a JSON object".to_owned());
                };
                let Some(tomorrow) = report.get("tomorrow").and_then(Value::as_array) else {
                    return Ok((None, MutateOutcome::NotFound));
                };
                let new_tomorrow: Vec<Value> = tomorrow
                    .iter()
                    .filter(|item| {
                        item.as_object()
                            .and_then(|o| o.get("id"))
                            .and_then(Value::as_str)
                            != Some(todo_id.as_str())
                    })
                    .cloned()
                    .collect();
                if new_tomorrow.len() == tomorrow.len() {
                    return Ok((None, MutateOutcome::NotFound));
                }
                report.insert("tomorrow".to_owned(), Value::Array(new_tomorrow));
                let prepared = prepare_report_payload(&date_owned, report);
                Ok((Some(prepared), MutateOutcome::Updated(())))
            },
        )
    })
    .await;

    match res {
        Ok(Ok(MutateOutcome::MissingReport)) => {
            v4_not_found(method, "No report for origin date", path, request_id)
        }
        Ok(Ok(MutateOutcome::NotFound)) => v4_not_found(
            method,
            "TODO item not found in origin report",
            path,
            request_id,
        ),
        Ok(Ok(MutateOutcome::Updated(()))) => {
            v4_json_response(method, StatusCode::OK, &json!({}), request_id)
        }
        Ok(Err(err)) => v4_internal_error(method, &format!("{err:?}"), path, request_id),
        Err(err) => v4_internal_error(method, &err.to_string(), path, request_id),
    }
}

async fn handle_add_task(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let parsed = match parse_json_body(body, headers, false, false, Some(&["date", "task"])) {
        Ok(m) => m,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let date_str = body_str(&parsed, "date");
    let task_text = body_str(&parsed, "task").trim().to_owned();
    if date_str.is_empty() || task_text.is_empty() {
        return v4_bad_request(method, "Missing date or task", path, request_id);
    }
    if parse_report_date(&date_str).is_none() {
        return v4_bad_request(method, "Invalid date format", path, request_id);
    }
    let hex = match random_hex(4) {
        Ok(h) => h,
        Err(msg) => return v4_internal_error(method, &msg, path, request_id),
    };
    let todo_id = format!("todo-{hex}");
    let truncated: String = task_text.chars().take(60).collect();

    let fpath = report_file_path(routes, owner_id, &date_str);
    let date_owned = date_str.clone();
    let todo_id_clone = todo_id.clone();
    let default_report = json!({
        "streams": [],
        "tomorrow": [],
        "tasks": [],
        "stats": {"totalConversations": 0},
        "quote": pick_quote(),
    });
    let res = tokio::task::spawn_blocking(move || {
        update_json_file_atomic(
            &fpath,
            default_report,
            true,
            move |current| -> Result<(Option<Value>, Value), String> {
                let Value::Object(mut report) = current else {
                    return Err("daily report is not a JSON object".to_owned());
                };
                if !report.get("tomorrow").is_some_and(Value::is_array) {
                    report.insert("tomorrow".to_owned(), Value::Array(Vec::new()));
                }
                if let Some(arr) = report.get_mut("tomorrow").and_then(Value::as_array_mut) {
                    arr.push(json!({
                        "id": todo_id_clone,
                        "text": truncated,
                        "done": false,
                        "_manual": true,
                    }));
                }
                let prepared = prepare_report_payload(&date_owned, report);
                Ok((Some(prepared.clone()), prepared))
            },
        )
    })
    .await;

    match res {
        Ok(Ok(saved_report)) => v4_json_response(
            method,
            StatusCode::OK,
            &json!({"task_id": todo_id, "report": saved_report}),
            request_id,
        ),
        Ok(Err(err)) => v4_internal_error(method, &format!("{err:?}"), path, request_id),
        Err(err) => v4_internal_error(method, &err.to_string(), path, request_id),
    }
}

async fn handle_delete_task(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let parsed = match parse_json_body(body, headers, false, false, Some(&["date", "task_id"])) {
        Ok(m) => m,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let date_str = body_str(&parsed, "date");
    let task_id = body_str(&parsed, "task_id");
    if date_str.is_empty() || task_id.is_empty() {
        return v4_bad_request(method, "Missing date or task_id", path, request_id);
    }
    if parse_report_date(&date_str).is_none() {
        return v4_bad_request(method, "Invalid date format", path, request_id);
    }

    let fpath = report_file_path(routes, owner_id, &date_str);
    let date_owned = date_str.clone();
    let res = tokio::task::spawn_blocking(move || {
        update_json_file_atomic(
            &fpath,
            Value::Null,
            true,
            move |current| -> Result<(Option<Value>, MutateOutcome<Value>), String> {
                if current.is_null() {
                    return Ok((None, MutateOutcome::MissingReport));
                }
                let Value::Object(mut report) = current else {
                    return Err("daily report is not a JSON object".to_owned());
                };
                let Some(tomorrow) = report.get("tomorrow").and_then(Value::as_array) else {
                    return Ok((None, MutateOutcome::NotFound));
                };
                let new_tomorrow: Vec<Value> = tomorrow
                    .iter()
                    .filter(|item| {
                        item.as_object()
                            .and_then(|o| o.get("id"))
                            .and_then(Value::as_str)
                            != Some(task_id.as_str())
                    })
                    .cloned()
                    .collect();
                if new_tomorrow.len() == tomorrow.len() {
                    return Ok((None, MutateOutcome::NotFound));
                }
                report.insert("tomorrow".to_owned(), Value::Array(new_tomorrow));
                let prepared = prepare_report_payload(&date_owned, report);
                Ok((Some(prepared.clone()), MutateOutcome::Updated(prepared)))
            },
        )
    })
    .await;

    match res {
        Ok(Ok(MutateOutcome::MissingReport)) => {
            v4_not_found(method, "No report for this date", path, request_id)
        }
        Ok(Ok(MutateOutcome::NotFound)) => {
            v4_not_found(method, "TODO item not found", path, request_id)
        }
        Ok(Ok(MutateOutcome::Updated(saved_report))) => v4_json_response(
            method,
            StatusCode::OK,
            &json!({"report": saved_report}),
            request_id,
        ),
        Ok(Err(err)) => v4_internal_error(method, &format!("{err:?}"), path, request_id),
        Err(err) => v4_internal_error(method, &err.to_string(), path, request_id),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_date_validation_rejects_non_canonical_and_invalid_dates() {
        assert_eq!(parse_report_date("2026-12-01"), Some((2026, 12, 1)));
        assert_eq!(parse_report_date("2024-02-29"), Some((2024, 2, 29)));
        assert_eq!(parse_report_date("2026-02-29"), None);
        assert_eq!(parse_report_date("2026-2-01"), None);
        assert_eq!(parse_report_date("bad"), None);
        assert_eq!(shift_date_days(2026, 3, 1, -1), (2026, 2, 28));
        assert_eq!(shift_date_days(2024, 3, 1, -1), (2024, 2, 29));
    }

    #[test]
    fn sk_redaction_preserves_short_tokens_and_fingerprints_keys() {
        assert_eq!(redact_sk_key_shapes_str("sk-learn"), "sk-learn");
        let redacted = redact_sk_key_shapes_str("token sk-1234567890abcdef1234 end");
        assert!(redacted.starts_with("token [redacted credential: sk-key sha256:"));
        assert!(redacted.ends_with("] end"));
    }
}
