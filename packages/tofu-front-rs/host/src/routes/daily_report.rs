//! Native Rust handlers for API v4 Daily Report read & mutation routes
//! (mirrors `packages/tofu-front-rs/host/src/routes` + `lib/daily_report/{storage,conversations,todos,calendar_overview}.py`):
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
use crate::routes::database_panel::read_regular_nofollow_to_string_bounded;
use crate::routes::oauth_accounts::TURN_USAGE_BATCH_SIZE;
use crate::routes::router::office_payroll;
use crate::routes::usage::{
    load_owner_namespace_usage_records, PersistedUsageRecord, COMPACTION_USAGE_NAMESPACE,
    TRANSLATION_USAGE_NAMESPACE,
};
use crate::routes::{
    civil_from_unix_secs, local_now, local_utc_offset_seconds, now_millis, parse_json_body,
    percent_decode_segment, pricing, random_hex, require_owner_id, sha256_hex,
    sorted_json_sha256_hex, unix_secs_from_civil, update_json_file_atomic, v4_bad_request,
    v4_conditional_read_response, v4_internal_error, v4_json_response, v4_not_found,
    v4_unauthorized, CivilDateTime, JsonFileError, NativeRoutes,
};
use crate::BoxBody;
use futures_util::future::join_all;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use tofu_storage_client::contract::DAILY_REPORT_JOB_NAMESPACE;

fn daily_report_job_key(owner_id: i64, date_str: &str) -> String {
    format!("{owner_id}:{date_str}")
}

async fn get_daily_report_job(
    routes: &NativeRoutes,
    owner_id: i64,
    date_str: &str,
) -> Option<Value> {
    let mut payload = Map::new();
    payload.insert(
        "namespace".to_owned(),
        Value::String(DAILY_REPORT_JOB_NAMESPACE.to_owned()),
    );
    payload.insert(
        "key".to_owned(),
        Value::String(daily_report_job_key(owner_id, date_str)),
    );
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    let row = routes.query("record.get", payload).await.ok()?;
    let val = row.get("value").cloned()?;
    (!val.is_null()).then_some(val)
}

/// Matches `tofu_db::receipt::MAX_RECEIPT_COMMAND_ID_BYTES` and SQL authority's
/// 200-char receipt `command_id` limit (stricter than storage.v2's 256-byte wire limit).
const MAX_RECEIPT_COMMAND_ID_BYTES: usize = 200;

fn daily_report_job_put_command_id(
    owner_id: i64,
    date_str: &str,
    now_ms: i64,
    payload: Map<String, Value>,
) -> (Map<String, Value>, String) {
    let mut envelope = Map::with_capacity(3);
    envelope.insert(
        "operation".to_owned(),
        Value::String("record.put".to_owned()),
    );
    envelope.insert("owner_user_id".to_owned(), Value::from(owner_id));
    envelope.insert("payload".to_owned(), Value::Object(payload));
    let envelope = Value::Object(envelope);
    let digest = sorted_json_sha256_hex(&envelope);
    let mut payload_out = Map::new();
    if let Value::Object(mut map) = envelope {
        if let Some(Value::Object(inner)) = map.remove("payload") {
            payload_out = inner;
        }
    }
    let candidate = format!(
        "daily-report-job:{owner_id}:{date_str}:{now_ms}:{}",
        &digest[..16]
    );
    let cmd_id =
        if candidate.len() <= MAX_RECEIPT_COMMAND_ID_BYTES && !candidate.as_bytes().contains(&0) {
            candidate
        } else {
            format!("daily-report-job:{owner_id}:{now_ms}:{digest}")
        };
    (payload_out, cmd_id)
}

async fn set_daily_report_job(routes: &NativeRoutes, owner_id: i64, date_str: &str, job: Value) {
    let mut payload = Map::new();
    payload.insert(
        "namespace".to_owned(),
        Value::String(DAILY_REPORT_JOB_NAMESPACE.to_owned()),
    );
    payload.insert(
        "key".to_owned(),
        Value::String(daily_report_job_key(owner_id, date_str)),
    );
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("value".to_owned(), job);
    let (payload, cmd_id) =
        daily_report_job_put_command_id(owner_id, date_str, now_millis(), payload);
    let _ = routes.command("record.put", payload, Some(cmd_id)).await;
}

async fn clear_daily_report_job(routes: &NativeRoutes, owner_id: i64, date_str: &str) {
    let mut payload = Map::new();
    payload.insert(
        "namespace".to_owned(),
        Value::String(DAILY_REPORT_JOB_NAMESPACE.to_owned()),
    );
    payload.insert(
        "key".to_owned(),
        Value::String(daily_report_job_key(owner_id, date_str)),
    );
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    let cmd_id = format!(
        "daily-report-job-clear:{owner_id}:{date_str}:{}",
        now_millis()
    );
    let _ = routes.command("record.delete", payload, Some(cmd_id)).await;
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
    payload.insert("updated_at_gte".to_owned(), Value::from(day_start_ms));
    payload.insert("created_at_lt".to_owned(), Value::from(day_end_ms));
    payload.insert("include_messages".to_owned(), Value::Bool(false));
    payload.insert("settings_keys".to_owned(), json!([]));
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

#[inline(never)]
pub(crate) fn handle<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    path: &'a str,
    headers: &'a HeaderMap,
    body: &'a [u8],
    principal: Option<&'a AuthContext>,
    request_id: &'a str,
) -> crate::routes::DispatchFuture<'a> {
    Box::pin(handle_inner(
        routes, method, path, headers, body, principal, request_id,
    ))
}

async fn handle_inner(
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

fn days_in_month(year: i32, month: u32) -> u32 {
    tofu_bytes_util::civil::days_in_month(i64::from(year), month)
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

fn report_file_path_in(config_dir: &Path, owner_id: i64, date_str: &str) -> PathBuf {
    config_dir
        .join("daily_reports")
        .join(owner_id.to_string())
        .join(format!("{date_str}.json"))
}

fn report_file_path(routes: &NativeRoutes, owner_id: i64, date_str: &str) -> PathBuf {
    report_file_path_in(&routes.config_dir(), owner_id, date_str)
}

fn load_normalized_report_in(
    config_dir: &Path,
    owner_id: i64,
    date_str: &str,
) -> Option<Map<String, Value>> {
    let path = report_file_path_in(config_dir, owner_id, date_str);
    let text =
        read_regular_nofollow_to_string_bounded(&path, crate::MAX_NATIVE_JSON_BODY_BYTES).ok()?;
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

fn load_normalized_report(
    routes: &NativeRoutes,
    owner_id: i64,
    date_str: &str,
) -> Option<Map<String, Value>> {
    load_normalized_report_in(&routes.config_dir(), owner_id, date_str)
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

/// Mirror `packages/tofu-core-utils/src`:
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
    if let Some(job) = get_daily_report_job(routes, owner_id, date_str).await {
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

fn scan_month_report_days_in(
    config_dir: &Path,
    owner_id: i64,
    year: i32,
    month: u32,
) -> Map<String, Value> {
    let mut days = Map::new();
    let prefix = format!("{year:04}-{month:02}-");
    let reports_dir = config_dir.join("daily_reports").join(owner_id.to_string());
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
        let Some(report) = load_normalized_report_in(config_dir, owner_id, &date_key) else {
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

/// Existing `conversation.list` query candidate page bound.
const CALENDAR_COST_CONVERSATION_LIMIT: usize = 10_000;

fn round_cny(value: f64, places: i32) -> f64 {
    if !value.is_finite() || value <= 0.0 {
        return 0.0;
    }
    let factor = 10f64.powi(places);
    (value * factor).round_ties_even() / factor
}

fn cost_json_f64(val: Option<&Value>) -> f64 {
    match val {
        Some(Value::Number(n)) => n.as_f64().filter(|f| f.is_finite()).unwrap_or(0.0),
        Some(Value::String(s)) => s
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|f| f.is_finite())
            .unwrap_or(0.0),
        _ => 0.0,
    }
}

fn cost_json_u64(val: Option<&Value>) -> u64 {
    match val {
        Some(Value::Number(n)) => n
            .as_u64()
            .or_else(|| n.as_i64().filter(|&v| v >= 0).map(|v| v as u64))
            .or_else(|| {
                n.as_f64()
                    .filter(|f| f.is_finite() && *f >= 0.0)
                    .map(|f| f as u64)
            })
            .unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<u64>().unwrap_or(0),
        _ => 0,
    }
}

fn cost_json_i64(val: Option<&Value>) -> i64 {
    match val {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_u64().and_then(|u| i64::try_from(u).ok()))
            .or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f as i64))
            .unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    }
}

fn non_empty_field<'a>(obj: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a str> {
    for key in keys {
        if let Some(s) = obj.get(*key).and_then(Value::as_str).map(str::trim) {
            if !s.is_empty() {
                return Some(s);
            }
        }
    }
    None
}

fn resolve_legacy_preset_model(raw: &str) -> &str {
    match raw {
        "qwen" | "low" => "qwen3.5-plus",
        "gemini" | "gemini_flash" => "gemini-3-flash-preview",
        "minimax" => "MiniMax-M2.7",
        "doubao" => "Doubao-Seed-2.0-pro",
        "opus" | "medium" | "high" | "xhigh" | "max" => "aws.claude-opus-4.7",
        other => other,
    }
}

fn day_index_for_timestamp(ts_ms: i64, boundaries: &[i64], ndays: u32) -> Option<u32> {
    if ts_ms <= 0 || boundaries.len() != (ndays as usize + 1) {
        return None;
    }
    if ts_ms < boundaries[0] || ts_ms >= boundaries[ndays as usize] {
        return None;
    }
    let idx = boundaries.partition_point(|&b| b <= ts_ms);
    if idx >= 1 && idx <= ndays as usize {
        Some(idx as u32)
    } else {
        None
    }
}

#[derive(Default)]
struct DayCostAcc {
    cost_cny: f64,
    has_evidence: bool,
    partial: bool,
}

#[derive(Default)]
struct TodayTokenCostAcc {
    input_tokens: u64,
    input_cost_cny: f64,
    output_tokens: u64,
    output_cost_cny: f64,
    cache_read_tokens: u64,
    cache_read_cost_cny: f64,
    cache_write_tokens: u64,
    cache_write_cost_cny: f64,
    cache_write_1h_tokens: u64,
    partial: bool,
    used_fallback_rates: bool,
}

impl TodayTokenCostAcc {
    fn total_tokens(&self) -> u64 {
        self.input_tokens
            .saturating_add(self.output_tokens)
            .saturating_add(self.cache_read_tokens)
            .saturating_add(self.cache_write_tokens)
    }

    fn total_cny(&self) -> f64 {
        self.input_cost_cny
            + self.output_cost_cny
            + self.cache_read_cost_cny
            + self.cache_write_cost_cny
    }

    fn build_model_estimates(&self, pricing_data: &Map<String, Value>) -> Vec<Value> {
        if self.total_tokens() == 0 {
            return Vec::new();
        }
        let prompt_total = self
            .input_tokens
            .saturating_add(self.cache_read_tokens)
            .saturating_add(self.cache_write_tokens);
        let mut usage = Map::new();
        usage.insert("prompt_tokens".to_owned(), Value::from(prompt_total));
        usage.insert(
            "completion_tokens".to_owned(),
            Value::from(self.output_tokens),
        );
        if self.cache_read_tokens > 0 {
            usage.insert(
                "cache_read_tokens".to_owned(),
                Value::from(self.cache_read_tokens),
            );
        }
        if self.cache_write_tokens > 0 {
            usage.insert(
                "cache_write_tokens".to_owned(),
                Value::from(self.cache_write_tokens),
            );
        }
        if self.cache_write_1h_tokens > 0 {
            usage.insert(
                "cache_creation".to_owned(),
                json!({ "ephemeral_1h_input_tokens": self.cache_write_1h_tokens }),
            );
        }

        let effective_tables = pricing::effective_pricing_tables();
        let Some(model_table) = effective_tables
            .get("model_pricing")
            .and_then(Value::as_object)
        else {
            return Vec::new();
        };
        let mut quotes: Vec<(f64, String, String)> = Vec::new();
        for (model_id, row) in model_table {
            let Some(priced) = pricing::compute_cost_struct(&usage, model_id, None, pricing_data)
            else {
                continue;
            };
            let est = priced.input_cost_cny.max(0.0)
                + priced.output_cost_cny.max(0.0)
                + priced.cache_read_cost_cny.max(0.0)
                + priced.cache_write_cost_cny.max(0.0);
            let name = row
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(model_id.as_str())
                .to_owned();
            quotes.push((round_cny(est, 6), model_id.clone(), name));
        }
        quotes.sort_by(|a, b| {
            a.0.partial_cmp(&b.0)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.1.cmp(&b.1))
        });
        quotes
            .into_iter()
            .map(|(cost_cny, id, name)| {
                json!({
                    "id": id,
                    "name": name,
                    "cost_cny": cost_cny,
                })
            })
            .collect()
    }

    fn finish(&self, date_str: &str, pricing_data: &Map<String, Value>) -> Value {
        let total_cny = round_cny(self.total_cny(), 6);
        let models = self.build_model_estimates(pricing_data);
        json!({
            "date": date_str,
            "buckets": {
                "input": {
                    "tokens": self.input_tokens,
                    "cost_cny": round_cny(self.input_cost_cny, 6),
                },
                "output": {
                    "tokens": self.output_tokens,
                    "cost_cny": round_cny(self.output_cost_cny, 6),
                },
                "cache_read": {
                    "tokens": self.cache_read_tokens,
                    "cost_cny": round_cny(self.cache_read_cost_cny, 6),
                },
                "cache_write": {
                    "tokens": self.cache_write_tokens,
                    "cost_cny": round_cny(self.cache_write_cost_cny, 6),
                },
            },
            "total_cny": total_cny,
            "models": models,
            "partial": self.partial,
            "used_fallback_rates": self.used_fallback_rates,
        })
    }
}

fn fold_priced_cost_struct(
    day: u32,
    c: &pricing::ComputedCost,
    day_costs: &mut BTreeMap<u32, DayCostAcc>,
    today_day: Option<u32>,
    today_acc: &mut TodayTokenCostAcc,
) {
    let in_tok = c.input_tokens.max(0) as u64;
    let out_tok = c.output_tokens.max(0) as u64;
    let cr_tok = c.cache_read_tokens.max(0) as u64;
    let cw_tok = c.cache_write_tokens.max(0) as u64;
    let cw_1h = c.cache_write_1h_tokens.max(0) as u64;
    let in_cny = c.input_cost_cny.max(0.0);
    let out_cny = c.output_cost_cny.max(0.0);
    let cr_cny = c.cache_read_cost_cny.max(0.0);
    let cw_cny = c.cache_write_cost_cny.max(0.0);
    let component_sum = in_cny + out_cny + cr_cny + cw_cny;
    let total_cny = if component_sum > 0.0 {
        component_sum
    } else {
        c.cost_cny.max(0.0)
    };
    let has_tokens = in_tok > 0 || out_tok > 0 || cr_tok > 0 || cw_tok > 0;
    if !has_tokens && total_cny <= 0.0 {
        return;
    }

    let entry = day_costs.entry(day).or_default();
    entry.cost_cny += total_cny;
    entry.has_evidence = true;

    if today_day == Some(day) {
        today_acc.input_tokens = today_acc.input_tokens.saturating_add(in_tok);
        today_acc.output_tokens = today_acc.output_tokens.saturating_add(out_tok);
        today_acc.cache_read_tokens = today_acc.cache_read_tokens.saturating_add(cr_tok);
        today_acc.cache_write_tokens = today_acc.cache_write_tokens.saturating_add(cw_tok);
        today_acc.cache_write_1h_tokens = today_acc.cache_write_1h_tokens.saturating_add(cw_1h);
        if component_sum > 0.0 {
            today_acc.input_cost_cny += in_cny;
            today_acc.output_cost_cny += out_cny;
            today_acc.cache_read_cost_cny += cr_cny;
            today_acc.cache_write_cost_cny += cw_cny;
        } else if total_cny > 0.0 {
            today_acc.input_cost_cny += total_cny;
        }
        if c.pricing_source == "default_estimate" {
            today_acc.used_fallback_rates = true;
        }
    }
}

fn fold_conv_day_totals(
    day: u32,
    totals: &office_payroll::ConvDayTotals,
    day_costs: &mut BTreeMap<u32, DayCostAcc>,
    today_day: Option<u32>,
    today_acc: &mut TodayTokenCostAcc,
) {
    let comp = totals.component_cost_cny();
    let total_cny = if comp > 0.0 {
        comp
    } else {
        totals.cost_cny.max(0.0)
    };
    let has_tokens = totals.total_tokens() > 0;
    if !has_tokens && total_cny <= 0.0 {
        return;
    }
    let entry = day_costs.entry(day).or_default();
    entry.cost_cny += total_cny;
    entry.has_evidence = true;
    if today_day == Some(day) {
        today_acc.input_tokens = today_acc
            .input_tokens
            .saturating_add(totals.input_tokens.max(0) as u64);
        today_acc.output_tokens = today_acc
            .output_tokens
            .saturating_add(totals.output_tokens.max(0) as u64);
        today_acc.cache_read_tokens = today_acc
            .cache_read_tokens
            .saturating_add(totals.cache_read_tokens.max(0) as u64);
        today_acc.cache_write_tokens = today_acc
            .cache_write_tokens
            .saturating_add(totals.cache_write_tokens.max(0) as u64);
        today_acc.cache_write_1h_tokens = today_acc
            .cache_write_1h_tokens
            .saturating_add(totals.cache_write_1h_tokens.max(0) as u64);
        if comp > 0.0 {
            today_acc.input_cost_cny += totals.input_cost_cny.max(0.0);
            today_acc.output_cost_cny += totals.output_cost_cny.max(0.0);
            today_acc.cache_read_cost_cny += totals.cache_read_cost_cny.max(0.0);
            today_acc.cache_write_cost_cny += totals.cache_write_cost_cny.max(0.0);
        } else if total_cny > 0.0 {
            today_acc.input_cost_cny += total_cny;
        }
        if totals.used_fallback_rates {
            today_acc.used_fallback_rates = true;
        }
    }
}

fn fold_recorded_cost_fallback(
    day: u32,
    recorded: &Map<String, Value>,
    usd_to_cny: f64,
    day_costs: &mut BTreeMap<u32, DayCostAcc>,
    today_day: Option<u32>,
    today_acc: &mut TodayTokenCostAcc,
) -> bool {
    let mut cost_cny = cost_json_f64(recorded.get("costCny")).max(0.0);
    let cost_usd = cost_json_f64(recorded.get("costUsd")).max(0.0);
    if cost_cny == 0.0 && cost_usd > 0.0 {
        cost_cny = cost_usd * usd_to_cny;
    }
    let in_tok = cost_json_u64(recorded.get("inputTokens"));
    let out_tok = cost_json_u64(recorded.get("outputTokens"));
    let cr_tok = cost_json_u64(recorded.get("cacheReadTokens"));
    let cw_tok = cost_json_u64(recorded.get("cacheWriteTokens"));
    if cost_cny <= 0.0 && in_tok == 0 && out_tok == 0 && cr_tok == 0 && cw_tok == 0 {
        return false;
    }
    let entry = day_costs.entry(day).or_default();
    entry.cost_cny += cost_cny;
    entry.has_evidence = true;
    if today_day == Some(day) {
        let in_cny = cost_json_f64(recorded.get("inputCostCny")).max(0.0);
        let out_cny = cost_json_f64(recorded.get("outputCostCny")).max(0.0);
        let cr_cny = cost_json_f64(recorded.get("cacheReadCostCny")).max(0.0);
        let cw_cny = cost_json_f64(recorded.get("cacheWriteCostCny")).max(0.0);
        let comp = in_cny + out_cny + cr_cny + cw_cny;
        today_acc.input_tokens = today_acc.input_tokens.saturating_add(in_tok);
        today_acc.output_tokens = today_acc.output_tokens.saturating_add(out_tok);
        today_acc.cache_read_tokens = today_acc.cache_read_tokens.saturating_add(cr_tok);
        today_acc.cache_write_tokens = today_acc.cache_write_tokens.saturating_add(cw_tok);
        if comp > 0.0 {
            today_acc.input_cost_cny += in_cny;
            today_acc.output_cost_cny += out_cny;
            today_acc.cache_read_cost_cny += cr_cny;
            today_acc.cache_write_cost_cny += cw_cny;
        } else {
            today_acc.input_cost_cny += cost_cny;
        }
    }
    true
}

fn fold_persisted_usage_records(
    records: &[PersistedUsageRecord],
    boundaries: &[i64],
    ndays: u32,
    pricing_data: &Map<String, Value>,
    usd_to_cny: f64,
    day_costs: &mut BTreeMap<u32, DayCostAcc>,
    today_day: Option<u32>,
    today_acc: &mut TodayTokenCostAcc,
) {
    for rec in records {
        let Some(day) = day_index_for_timestamp(rec.recorded_at_ms, boundaries, ndays) else {
            continue;
        };
        let usage_map = rec.to_pricing_usage_map();
        let model = resolve_legacy_preset_model(&rec.model);
        if let Some(cost) = pricing::compute_cost_struct(
            &usage_map,
            model,
            rec.provider_id.as_deref(),
            pricing_data,
        ) {
            fold_priced_cost_struct(day, &cost, day_costs, today_day, today_acc);
        } else if rec.cost_cny.is_some() || rec.cost_usd.is_some() {
            let mut recorded = Map::new();
            if let Some(cny) = rec.cost_cny {
                recorded.insert("costCny".to_owned(), json!(cny));
            }
            if let Some(usd) = rec.cost_usd {
                recorded.insert("costUsd".to_owned(), json!(usd));
            }
            fold_recorded_cost_fallback(
                day, &recorded, usd_to_cny, day_costs, today_day, today_acc,
            );
        }
    }
}

struct MonthCostOverview {
    cost_days: Map<String, Value>,
    today_token_costs: Option<Value>,
}

async fn compute_month_cost_overview(
    routes: &NativeRoutes,
    owner_id: i64,
    year: i32,
    month: u32,
    today: &CivilDateTime,
) -> MonthCostOverview {
    let ndays = days_in_month(year, month);
    let is_future_month = year > today.year || (year == today.year && month > today.month);
    if ndays == 0 || is_future_month {
        return MonthCostOverview {
            cost_days: Map::new(),
            today_token_costs: None,
        };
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
        boundaries.push(local_midnight_ms(year, month, d));
    }
    boundaries.push(ms_end);

    let is_current_month = year == today.year && month == today.month;
    let today_day = is_current_month.then_some(today.day);
    let max_persist_day = if is_current_month { today.day } else { ndays };

    let list_payload = Map::from_iter([
        ("user_id".to_owned(), Value::from(owner_id)),
        ("updated_at_gte".to_owned(), Value::from(ms_start)),
        ("created_at_lt".to_owned(), Value::from(ms_end)),
        (
            "order_by".to_owned(),
            Value::String("updated_at_desc".to_owned()),
        ),
        ("include_messages".to_owned(), Value::Bool(false)),
        (
            "settings_keys".to_owned(),
            json!(["model", "preset", "effort"]),
        ),
        (
            "limit".to_owned(),
            Value::from(CALENDAR_COST_CONVERSATION_LIMIT),
        ),
    ]);

    let (pricing_data, list_res, persisted_month_opt, comp_res, trans_res) = tokio::join!(
        pricing::load_pricing_data(routes),
        routes.query("conversation.list", list_payload),
        office_payroll::list_month_day_projections(routes, owner_id, year, month),
        load_owner_namespace_usage_records(routes, owner_id, COMPACTION_USAGE_NAMESPACE, None),
        load_owner_namespace_usage_records(routes, owner_id, TRANSLATION_USAGE_NAMESPACE, None),
    );
    let usd_to_cny = pricing_data
        .get("usdToCny")
        .and_then(Value::as_f64)
        .filter(|&v| v > 0.0 && v.is_finite())
        .unwrap_or(pricing::DEFAULT_USD_CNY_RATE);
    let pricing_hash = pricing::pricing_config_hash(&pricing_data);

    let mut persisted_versions: BTreeMap<u32, i64> = BTreeMap::new();
    let mut valid_day_projections: BTreeMap<u32, office_payroll::PersistedDayProjection> =
        BTreeMap::new();
    let can_persist = persisted_month_opt.is_some();
    if let Some(month_map) = persisted_month_opt {
        for (day, (ver, maybe_doc)) in month_map {
            if day < 1 || day > ndays {
                continue;
            }
            persisted_versions.insert(day, ver);
            let date_str = format!("{year:04}-{month:02}-{day:02}");
            let d_start = boundaries[(day - 1) as usize];
            let d_end = boundaries[day as usize];
            if let Some(doc) = maybe_doc {
                if doc.matches_scope(owner_id, &date_str, d_start, d_end, &pricing_hash) {
                    valid_day_projections.insert(day, doc);
                }
            }
        }
    }

    let mut day_costs: BTreeMap<u32, DayCostAcc> = BTreeMap::new();
    let mut today_acc = TodayTokenCostAcc::default();
    let mut any_source_ok = false;
    let mut any_scan_partial = false;

    match list_res {
        Ok(list_val) => {
            let rows = match &list_val {
                Value::Array(items) => items.as_slice(),
                Value::Object(obj) => obj
                    .get("conversations")
                    .or_else(|| obj.get("items"))
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]),
                _ => &[],
            };
            if rows.len() >= CALENDAR_COST_CONVERSATION_LIMIT {
                any_scan_partial = true;
            }
            struct ConvCandidate {
                conv_id: String,
                stamp: Option<office_payroll::RevisionStamp>,
                candidate_days: Vec<u32>,
                fallback_model: String,
                fallback_ts_ms: i64,
                req: Map<String, Value>,
            }
            let mut candidates = Vec::new();
            let mut live_ids_by_day: BTreeMap<u32, HashSet<String>> = BTreeMap::new();
            let mut dirty_entries_by_day: BTreeMap<
                u32,
                BTreeMap<String, office_payroll::PersistedConvEntry>,
            > = BTreeMap::new();

            for row in rows {
                let meta = row
                    .get("metadata")
                    .and_then(Value::as_object)
                    .or_else(|| row.as_object());
                let Some(meta) = meta else {
                    continue;
                };
                let Some(conv_id) = row
                    .get("id")
                    .or_else(|| meta.get("id"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                let stamp = office_payroll::extract_revision_stamp(row);
                let updated_at = cost_json_i64(
                    row.get("updatedAt")
                        .or_else(|| row.get("updated_at"))
                        .or_else(|| meta.get("updatedAt"))
                        .or_else(|| meta.get("updated_at")),
                );
                let created_at = cost_json_i64(
                    row.get("createdAt")
                        .or_else(|| row.get("created_at"))
                        .or_else(|| meta.get("createdAt"))
                        .or_else(|| meta.get("created_at")),
                );
                let candidate_days: Vec<u32> = if updated_at > 0 {
                    (1..=ndays)
                        .filter(|&d| {
                            let d_start = boundaries[(d - 1) as usize];
                            let d_end = boundaries[d as usize];
                            updated_at >= d_start && (created_at <= 0 || created_at < d_end)
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                for &d in &candidate_days {
                    live_ids_by_day
                        .entry(d)
                        .or_default()
                        .insert(conv_id.to_owned());
                }

                if office_payroll::row_is_provably_empty(row) {
                    if let Some(st) = stamp {
                        for &d in &candidate_days {
                            if d <= max_persist_day {
                                let already = valid_day_projections
                                    .get(&d)
                                    .and_then(|doc| doc.entries.get(conv_id))
                                    .is_some_and(|e| {
                                        e.r == st.rev && e.u == st.updated_at && e.t.is_none()
                                    });
                                if !already {
                                    dirty_entries_by_day.entry(d).or_default().insert(
                                        conv_id.to_owned(),
                                        office_payroll::PersistedConvEntry {
                                            r: st.rev,
                                            u: st.updated_at,
                                            t: None,
                                        },
                                    );
                                }
                            }
                        }
                    }
                    continue;
                }

                // Exact-invalidation projection hit: every candidate day for this
                // conversation already has a validated persisted witness with matching
                // `(rev, updated_at)` and `pricingHash`.
                if let Some(st) = stamp {
                    if !candidate_days.is_empty()
                        && candidate_days.iter().all(|d| {
                            valid_day_projections
                                .get(d)
                                .and_then(|doc| doc.entries.get(conv_id))
                                .is_some_and(|e| e.r == st.rev && e.u == st.updated_at)
                        })
                    {
                        for &d in &candidate_days {
                            if let Some(totals) = valid_day_projections
                                .get(&d)
                                .and_then(|doc| doc.entries.get(conv_id))
                                .and_then(|e| e.t.as_ref())
                            {
                                fold_conv_day_totals(
                                    d,
                                    totals,
                                    &mut day_costs,
                                    today_day,
                                    &mut today_acc,
                                );
                            }
                        }
                        continue;
                    }
                }

                let settings = row
                    .get("settings")
                    .or_else(|| meta.get("settings"))
                    .and_then(Value::as_object);
                let fallback_model = settings
                    .and_then(|s| non_empty_field(s, &["model", "preset"]))
                    .unwrap_or("")
                    .to_owned();
                let req = Map::from_iter([
                    ("user_id".to_owned(), Value::from(owner_id)),
                    ("conv_id".to_owned(), Value::String(conv_id.to_owned())),
                    ("timestamp_gte".to_owned(), Value::from(ms_start)),
                    ("timestamp_lt".to_owned(), Value::from(ms_end)),
                    ("title_fallback_characters".to_owned(), Value::from(0)),
                ]);
                candidates.push(ConvCandidate {
                    conv_id: conv_id.to_owned(),
                    stamp,
                    candidate_days,
                    fallback_model,
                    fallback_ts_ms: updated_at,
                    req,
                });
            }

            if candidates.is_empty() {
                any_source_ok = true;
            } else {
                let plan_ids = tofu_model_routing::subscriptions::known_plan_subscription_ids();
                let mut turn_batches_ok = 0usize;
                for chunk in candidates.chunks(TURN_USAGE_BATCH_SIZE) {
                    let payloads: Vec<Map<String, Value>> =
                        chunk.iter().map(|c| c.req.clone()).collect();
                    match routes.query_many("conversation.turn_usage", payloads).await {
                        Ok(projections) => {
                            turn_batches_ok += 1;
                            for (cand, projection) in chunk.iter().zip(projections) {
                                let proj_settings = projection
                                    .pointer("/metadata/settings")
                                    .and_then(Value::as_object);
                                let conv_model = proj_settings
                                    .and_then(|s| non_empty_field(s, &["model", "preset"]))
                                    .unwrap_or(cand.fallback_model.as_str());
                                let turns = projection
                                    .get("turns")
                                    .and_then(Value::as_array)
                                    .map(Vec::as_slice)
                                    .unwrap_or(&[]);
                                let mut per_day_totals: BTreeMap<
                                    u32,
                                    office_payroll::ConvDayTotals,
                                > = BTreeMap::new();
                                for turn in turns {
                                    let Some(turn_obj) = turn.as_object() else {
                                        continue;
                                    };
                                    let turn_model = resolve_legacy_preset_model(
                                        non_empty_field(turn_obj, &["model", "preset"])
                                            .unwrap_or(conv_model),
                                    );
                                    let turn_provider =
                                        non_empty_field(turn_obj, &["providerId", "provider_id"]);
                                    let turn_ts = {
                                        let ts = cost_json_i64(turn_obj.get("timestamp"));
                                        if ts > 0 {
                                            ts
                                        } else {
                                            cand.fallback_ts_ms
                                        }
                                    };
                                    let mut turn_counted = false;
                                    let mut turn_counted_days: HashSet<u32> = HashSet::new();
                                    if let Some(rounds) =
                                        turn_obj.get("apiRounds").and_then(Value::as_array)
                                    {
                                        for round in rounds {
                                            let Some(round_obj) = round.as_object() else {
                                                continue;
                                            };
                                            let round_ts = {
                                                let ts = cost_json_i64(
                                                    round_obj.get("requestTimestampMs"),
                                                );
                                                if ts > 0 {
                                                    ts
                                                } else {
                                                    turn_ts
                                                }
                                            };
                                            let Some(day) = day_index_for_timestamp(
                                                round_ts,
                                                &boundaries,
                                                ndays,
                                            ) else {
                                                continue;
                                            };
                                            let model = resolve_legacy_preset_model(
                                                non_empty_field(round_obj, &["model"])
                                                    .unwrap_or(turn_model),
                                            );
                                            let provider = non_empty_field(
                                                round_obj,
                                                &["providerId", "provider_id"],
                                            )
                                            .or(turn_provider);
                                            let dt = per_day_totals.entry(day).or_default();
                                            if office_payroll::attribute_round_cost(
                                                dt,
                                                round_obj,
                                                model,
                                                provider,
                                                &pricing_data,
                                                Some(usd_to_cny),
                                                &plan_ids,
                                            ) {
                                                turn_counted_days.insert(day);
                                                turn_counted = true;
                                            }
                                        }
                                    }
                                    if !turn_counted {
                                        if let Some(day) =
                                            day_index_for_timestamp(turn_ts, &boundaries, ndays)
                                        {
                                            let dt = per_day_totals.entry(day).or_default();
                                            if office_payroll::attribute_round_cost(
                                                dt,
                                                turn_obj,
                                                turn_model,
                                                turn_provider,
                                                &pricing_data,
                                                None,
                                                &plan_ids,
                                            ) {
                                                turn_counted_days.insert(day);
                                            }
                                        }
                                    }
                                    for day in turn_counted_days {
                                        if let Some(dt) = per_day_totals.get_mut(&day) {
                                            dt.turns = dt.turns.saturating_add(1);
                                        }
                                    }
                                }
                                for (&d, totals) in &per_day_totals {
                                    fold_conv_day_totals(
                                        d,
                                        totals,
                                        &mut day_costs,
                                        today_day,
                                        &mut today_acc,
                                    );
                                }
                                if let Some(st) = cand.stamp {
                                    for &d in &cand.candidate_days {
                                        if d <= max_persist_day {
                                            let totals = per_day_totals.remove(&d);
                                            let t = totals.filter(|tot| !tot.is_empty());
                                            dirty_entries_by_day.entry(d).or_default().insert(
                                                cand.conv_id.clone(),
                                                office_payroll::PersistedConvEntry {
                                                    r: st.rev,
                                                    u: st.updated_at,
                                                    t,
                                                },
                                            );
                                        }
                                    }
                                }
                            }
                        }
                        Err(_) => {
                            any_scan_partial = true;
                        }
                    }
                }
                if turn_batches_ok > 0 {
                    any_source_ok = true;
                }
            }

            if can_persist && !any_scan_partial && !dirty_entries_by_day.is_empty() {
                let mut persist_futs = Vec::new();
                for (day, updates) in dirty_entries_by_day {
                    let date_str = format!("{year:04}-{month:02}-{day:02}");
                    let d_start = boundaries[(day - 1) as usize];
                    let d_end = boundaries[day as usize];
                    let expected_ver = persisted_versions.get(&day).copied().unwrap_or(0);
                    let mut entries = valid_day_projections
                        .remove(&day)
                        .map(|doc| doc.entries)
                        .unwrap_or_default();
                    if let Some(live_ids) = live_ids_by_day.get(&day) {
                        entries.retain(|cid, _| live_ids.contains(cid));
                    }
                    for (cid, entry) in updates {
                        entries.insert(cid, entry);
                    }
                    let doc = office_payroll::PersistedDayProjection::new(
                        owner_id,
                        date_str,
                        d_start,
                        d_end,
                        pricing_hash.clone(),
                        entries,
                    );
                    persist_futs.push(async move {
                        let _ = office_payroll::save_persisted_day_projection(
                            routes,
                            &doc,
                            expected_ver,
                        )
                        .await;
                    });
                }
                let _ = join_all(persist_futs).await;
            }
        }
        Err(_) => {
            any_scan_partial = true;
        }
    }

    for res in [comp_res, trans_res] {
        match res {
            Ok(records) => {
                any_source_ok = true;
                fold_persisted_usage_records(
                    &records,
                    &boundaries,
                    ndays,
                    &pricing_data,
                    usd_to_cny,
                    &mut day_costs,
                    today_day,
                    &mut today_acc,
                );
            }
            Err(_) => {
                any_scan_partial = true;
            }
        }
    }

    if any_scan_partial {
        today_acc.partial = true;
        for entry in day_costs.values_mut() {
            entry.partial = true;
        }
    }

    let mut cost_days = Map::new();
    for (day, acc) in day_costs {
        if !acc.has_evidence && !acc.partial {
            continue;
        }
        let mut entry = Map::new();
        entry.insert("cost".to_owned(), json!(round_cny(acc.cost_cny, 4)));
        if acc.partial {
            entry.insert("partial".to_owned(), Value::Bool(true));
        }
        cost_days.insert(day.to_string(), Value::Object(entry));
    }

    let today_token_costs = if is_current_month && any_source_ok {
        let today_str = format!("{:04}-{:02}-{:02}", today.year, today.month, today.day);
        Some(today_acc.finish(&today_str, &pricing_data))
    } else {
        None
    };

    MonthCostOverview {
        cost_days,
        today_token_costs,
    }
}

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
    let config_dir = routes.config_dir();
    let (conv_days, cost_overview, days_res) = tokio::join!(
        month_conv_days(routes, owner_id, year, month_u32),
        compute_month_cost_overview(routes, owner_id, year, month_u32, &today),
        crate::spawn_blocking(move || {
            scan_month_report_days_in(&config_dir, owner_id, year, month_u32)
        }),
    );
    let conv_days = conv_days.unwrap_or_default();
    let days = days_res.unwrap_or_default();
    let mut payload = json!({
        "year": year,
        "month": month,
        "days": Value::Object(days),
        "conv_days": Value::Object(conv_days),
        "cost_days": Value::Object(cost_overview.cost_days),
    });
    if let Some(today_token_costs) = cost_overview.today_token_costs {
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("today_token_costs".to_owned(), today_token_costs);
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
    if let Some(job) = get_daily_report_job(routes, owner_id, &target_date).await {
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
        routes,
        owner_id,
        &target_date,
        json!({"status": "generating", "progress": progress, "updated_at_ms": now_millis()}),
    )
    .await;
    let report = synthesize_daily_report(routes, owner_id, &target_date, y, m, d).await;
    let _ = save_daily_report_file(routes, owner_id, &target_date, Value::Object(report));
    clear_daily_report_job(routes, owner_id, &target_date).await;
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
    let res = crate::spawn_blocking(move || {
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
        Ok(Err(err)) => {
            eprintln!(
                "[daily_report] task_status persist failed owner_id={owner_id} date={date_str} request_id={request_id} detail={err:?}"
            );
            v4_internal_error(
                method,
                "Failed to update daily report task status",
                path,
                request_id,
            )
        }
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
    let res = crate::spawn_blocking(move || {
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
        Ok(Err(err)) => {
            eprintln!(
                "[daily_report] tomorrow_toggle persist failed owner_id={owner_id} date={date_str} request_id={request_id} detail={err:?}"
            );
            v4_internal_error(
                method,
                "Failed to update daily report todo",
                path,
                request_id,
            )
        }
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
    let res = crate::spawn_blocking(move || {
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
        Ok(Err(err)) => {
            eprintln!(
                "[daily_report] delete_inherited_todo persist failed owner_id={owner_id} date={origin_date} request_id={request_id} detail={err:?}"
            );
            v4_internal_error(method, "Failed to delete inherited todo", path, request_id)
        }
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
    let res = crate::spawn_blocking(move || {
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
        Ok(Err(err)) => {
            eprintln!(
                "[daily_report] add_task persist failed owner_id={owner_id} date={date_str} request_id={request_id} detail={err:?}"
            );
            v4_internal_error(method, "Failed to add daily report task", path, request_id)
        }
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
    let res = crate::spawn_blocking(move || {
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
        Ok(Err(err)) => {
            eprintln!(
                "[daily_report] delete_task persist failed owner_id={owner_id} date={date_str} request_id={request_id} detail={err:?}"
            );
            v4_internal_error(
                method,
                "Failed to delete daily report task",
                path,
                request_id,
            )
        }
        Err(err) => v4_internal_error(method, &err.to_string(), path, request_id),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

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

    struct CalendarMockStore {
        conversations: Vec<Value>,
        turn_usage: HashMap<String, Value>,
        records: BTreeMap<String, Vec<Value>>,
        fail_all: bool,
    }

    impl crate::routes::ApiStoragePort for CalendarMockStore {
        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, crate::routes::RouteStorageError> {
            if self.fail_all {
                return Err(crate::routes::RouteStorageError::new(
                    "database_unavailable",
                    "storage offline",
                    true,
                    None,
                    None,
                ));
            }
            match operation {
                "record.get" => Ok(Value::Null),
                "conversation.activity_dates" => Ok(json!({ "counts": [] })),
                "conversation.list" => Ok(Value::Array(self.conversations.clone())),
                "conversation.turn_usage" => {
                    let cid = payload
                        .get("conv_id")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    Ok(self
                        .turn_usage
                        .get(cid)
                        .cloned()
                        .unwrap_or_else(|| json!({ "turns": [] })))
                }
                "record.list" => {
                    let ns = payload
                        .get("namespace")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let prefix = payload
                        .get("prefix")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let rows = self
                        .records
                        .get(ns)
                        .cloned()
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|row| {
                            row.get("key")
                                .and_then(Value::as_str)
                                .is_some_and(|k| k.starts_with(prefix))
                        })
                        .collect();
                    Ok(Value::Array(rows))
                }
                _ => Ok(Value::Null),
            }
        }

        fn command(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, crate::routes::RouteStorageError> {
            Ok(Value::Null)
        }
    }

    fn owner_principal(owner_id: i64) -> AuthContext {
        AuthContext {
            key_id: "key-cal".to_owned(),
            name: "Owner".to_owned(),
            scopes: std::collections::BTreeSet::from(["admin".to_owned()]),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(owner_id),
            account_user_id: "acct-cal".to_owned(),
            tenant_id: None,
        }
    }

    #[tokio::test]
    async fn calendar_aggregates_turn_compaction_and_translation_costs_with_honest_unavailability()
    {
        use http_body_util::BodyExt;
        use std::sync::Arc;

        let tmp = tempfile::tempdir().unwrap();
        let today = local_now();
        let today_start_ms = local_midnight_ms(today.year, today.month, today.day);
        let today_mid_ms = today_start_ms + 3_600_000;
        let today_str = format!("{:04}-{:02}-{:02}", today.year, today.month, today.day);

        let pricing_data = pricing::load_pricing_data(
            &NativeRoutes::with_store(Arc::new(CalendarMockStore {
                conversations: Vec::new(),
                turn_usage: HashMap::new(),
                records: BTreeMap::new(),
                fail_all: false,
            }))
            .with_data_dir(tmp.path()),
        )
        .await;

        let turn_usage_map = Map::from_iter([
            ("prompt_tokens".to_owned(), json!(10_000)),
            ("completion_tokens".to_owned(), json!(2_000)),
            ("cache_read_tokens".to_owned(), json!(4_000)),
        ]);
        let comp_usage_map = Map::from_iter([
            ("prompt_tokens".to_owned(), json!(5_000)),
            ("completion_tokens".to_owned(), json!(1_000)),
        ]);
        let trans_usage_map = Map::from_iter([
            ("prompt_tokens".to_owned(), json!(3_000)),
            ("completion_tokens".to_owned(), json!(500)),
        ]);

        let expected_turn =
            pricing::compute_cost(&turn_usage_map, "qwen3.5-plus", None, &pricing_data).unwrap();
        let expected_comp =
            pricing::compute_cost(&comp_usage_map, "qwen3.5-plus", None, &pricing_data).unwrap();
        let expected_trans =
            pricing::compute_cost(&trans_usage_map, "qwen3.5-plus", None, &pricing_data).unwrap();
        let sum_components = |v: &Value| {
            v["inputCostCny"].as_f64().unwrap()
                + v["outputCostCny"].as_f64().unwrap()
                + v["cacheReadCostCny"].as_f64().unwrap()
                + v["cacheWriteCostCny"].as_f64().unwrap()
        };
        let expected_total_cny = sum_components(&expected_turn)
            + sum_components(&expected_comp)
            + sum_components(&expected_trans);
        assert!(expected_total_cny > 0.0);

        let mut turn_usage = HashMap::new();
        turn_usage.insert(
            "conv-today".to_owned(),
            json!({
                "metadata": { "id": "conv-today", "settings": { "model": "qwen3.5-plus" } },
                "turns": [{
                    "timestamp": today_mid_ms,
                    "model": "qwen3.5-plus",
                    "usage": Value::Object(turn_usage_map.clone()),
                }]
            }),
        );
        let mut records = BTreeMap::new();
        records.insert(
            COMPACTION_USAGE_NAMESPACE.to_owned(),
            vec![
                json!({
                    "key": format!("u7:conv-today:{today_mid_ms}"),
                    "value": {
                        "ownerUserId": 7,
                        "conversationId": "conv-today",
                        "model": "qwen3.5-plus",
                        "promptTokens": 5_000,
                        "completionTokens": 1_000,
                        "recordedAtMs": today_mid_ms,
                    }
                }),
                // Cross-owner record must be excluded.
                json!({
                    "key": format!("u99:conv-other:{today_mid_ms}"),
                    "value": {
                        "ownerUserId": 99,
                        "model": "qwen3.5-plus",
                        "promptTokens": 500_000,
                        "completionTokens": 500_000,
                        "recordedAtMs": today_mid_ms,
                    }
                }),
            ],
        );
        records.insert(
            TRANSLATION_USAGE_NAMESPACE.to_owned(),
            vec![json!({
                "key": format!("u7:tr-1:{today_mid_ms}"),
                "value": {
                    "ownerUserId": 7,
                    "model": "qwen3.5-plus",
                    "promptTokens": 3_000,
                    "completionTokens": 500,
                    "recordedAtMs": today_mid_ms,
                }
            })],
        );

        let routes = NativeRoutes::with_store(Arc::new(CalendarMockStore {
            conversations: vec![json!({
                "id": "conv-today",
                "updatedAt": today_mid_ms,
                "msgCount": 2,
                "settings": { "model": "qwen3.5-plus" },
            })],
            turn_usage,
            records,
            fail_all: false,
        }))
        .with_data_dir(tmp.path());

        let principal = owner_principal(7);
        let path = format!(
            "/api/v4/daily-report/calendar/{}/{}",
            today.year, today.month
        );
        let resp = handle_calendar(
            &routes,
            today.year,
            today.month as i32,
            &Method::GET,
            &path,
            &HeaderMap::new(),
            Some(&principal),
            "req-cal-1",
        )
        .await
        .unwrap();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        let data = &body["data"];

        let today_key = today.day.to_string();
        let cost_days = data["cost_days"].as_object().unwrap();
        assert_eq!(
            cost_days.len(),
            1,
            "days with no usage evidence must not be fabricated as zero entries"
        );
        let day_cost = cost_days[&today_key]["cost"].as_f64().unwrap();
        assert!(
            (day_cost - round_cny(expected_total_cny, 4)).abs() < 1e-6,
            "expected {expected_total_cny} rounded, got {day_cost}"
        );

        let tc = &data["today_token_costs"];
        assert_eq!(tc["date"], today_str);
        assert_eq!(tc["partial"], false);
        // Uncached input = (10_000 - 4_000) + 5_000 + 3_000 = 14_000
        assert_eq!(tc["buckets"]["input"]["tokens"], 14_000);
        // Output = 2_000 + 1_000 + 500 = 3_500
        assert_eq!(tc["buckets"]["output"]["tokens"], 3_500);
        // Cache read = 4_000
        assert_eq!(tc["buckets"]["cache_read"]["tokens"], 4_000);
        assert_eq!(tc["buckets"]["cache_write"]["tokens"], 0);
        assert!(
            (tc["total_cny"].as_f64().unwrap() - round_cny(expected_total_cny, 6)).abs() < 1e-6
        );
        assert!(
            !tc["models"].as_array().unwrap().is_empty(),
            "model estimates must be populated when observed tokens > 0"
        );

        // When all usage scans fail, `today_token_costs` must be omitted (not fabricated zeros).
        let failing_routes = NativeRoutes::with_store(Arc::new(CalendarMockStore {
            conversations: Vec::new(),
            turn_usage: HashMap::new(),
            records: BTreeMap::new(),
            fail_all: true,
        }))
        .with_data_dir(tmp.path());
        let fail_resp = handle_calendar(
            &failing_routes,
            today.year,
            today.month as i32,
            &Method::GET,
            &path,
            &HeaderMap::new(),
            Some(&principal),
            "req-cal-2",
        )
        .await
        .unwrap();
        let fail_bytes = fail_resp.into_body().collect().await.unwrap().to_bytes();
        let fail_body: Value = serde_json::from_slice(&fail_bytes).unwrap();
        assert!(fail_body["data"].get("today_token_costs").is_none());
        assert_eq!(fail_body["data"]["cost_days"], json!({}));
    }

    #[tokio::test]
    async fn calendar_persists_v3_day_projection_with_billing_channel_split() {
        use std::sync::{Arc, Mutex};

        struct RecordingCalendarStore {
            conversations: Vec<Value>,
            turn_usage: HashMap<String, Value>,
            puts: Mutex<Vec<Map<String, Value>>>,
        }

        impl crate::routes::ApiStoragePort for RecordingCalendarStore {
            fn query(
                &self,
                operation: &str,
                payload: &Map<String, Value>,
            ) -> Result<Value, crate::routes::RouteStorageError> {
                match operation {
                    "record.get" => Ok(Value::Null),
                    "record.list" => Ok(Value::Array(Vec::new())),
                    "conversation.activity_dates" => Ok(json!({ "counts": [] })),
                    "conversation.list" => Ok(Value::Array(self.conversations.clone())),
                    "conversation.turn_usage" => {
                        let cid = payload
                            .get("conv_id")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        Ok(self
                            .turn_usage
                            .get(cid)
                            .cloned()
                            .unwrap_or_else(|| json!({ "turns": [] })))
                    }
                    _ => Ok(Value::Null),
                }
            }

            fn command(
                &self,
                operation: &str,
                payload: &Map<String, Value>,
                _command_id: Option<&str>,
            ) -> Result<Value, crate::routes::RouteStorageError> {
                if operation == "record.put" {
                    self.puts.lock().unwrap().push(payload.clone());
                    return Ok(json!({ "version": 1 }));
                }
                Ok(Value::Null)
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let today = local_now();
        let day_start_ms = local_midnight_ms(today.year, today.month, today.day);
        let (ny, nm, nd) = shift_date_days(today.year, today.month, today.day, 1);
        let day_end_ms = local_midnight_ms(ny, nm, nd);
        let mid_ms = day_start_ms + 3_600_000;
        let today_str = format!("{:04}-{:02}-{:02}", today.year, today.month, today.day);

        let pricing_routes = NativeRoutes::with_store(Arc::new(RecordingCalendarStore {
            conversations: Vec::new(),
            turn_usage: HashMap::new(),
            puts: Mutex::new(Vec::new()),
        }))
        .with_data_dir(tmp.path());
        let pricing_data = pricing::load_pricing_data(&pricing_routes).await;
        let pricing_hash = pricing::pricing_config_hash(&pricing_data);

        let usage_map = Map::from_iter([
            ("prompt_tokens".to_owned(), json!(10_000)),
            ("completion_tokens".to_owned(), json!(2_000)),
        ]);
        let sub_round_cost = pricing::compute_cost_struct(
            &usage_map,
            "qwen3.5-plus",
            Some("kimi_code"),
            &pricing_data,
        )
        .unwrap();
        let cash_round_cost =
            pricing::compute_cost_struct(&usage_map, "qwen3.5-plus", Some("openai"), &pricing_data)
                .unwrap();
        let sub_turn_cost = pricing::compute_cost_struct(
            &usage_map,
            "qwen3.5-plus",
            Some("ark_coding_plan"),
            &pricing_data,
        )
        .unwrap();
        let cash_turn_cost = pricing::compute_cost_struct(
            &usage_map,
            "qwen3.5-plus",
            Some("deepseek"),
            &pricing_data,
        )
        .unwrap();

        let turns = vec![
            json!({
                "timestamp": mid_ms,
                "model": "qwen3.5-plus",
                "apiRounds": [
                    {
                        "requestTimestampMs": mid_ms,
                        "model": "qwen3.5-plus",
                        "providerId": "kimi_code",
                        "usage": Value::Object(usage_map.clone()),
                    },
                    {
                        "requestTimestampMs": mid_ms + 1_000,
                        "model": "qwen3.5-plus",
                        "providerId": "openai",
                        "usage": Value::Object(usage_map.clone()),
                    },
                    {
                        "requestTimestampMs": mid_ms + 2_000,
                        "model": "qwen3.5-plus",
                        "providerId": "oauth_openai",
                        "cost": { "costCny": 1.25, "costUsd": 0.17, "inputTokens": 100 },
                    },
                    {
                        "requestTimestampMs": mid_ms + 3_000,
                        "model": "qwen3.5-plus",
                        "providerId": "openai",
                        "cost": { "costCny": 0.50, "costUsd": 0.07, "outputTokens": 50 },
                    },
                ],
            }),
            json!({
                "timestamp": mid_ms + 4_000,
                "model": "qwen3.5-plus",
                "providerId": "ark_coding_plan",
                "usage": Value::Object(usage_map.clone()),
            }),
            json!({
                "timestamp": mid_ms + 5_000,
                "model": "qwen3.5-plus",
                "providerId": "deepseek",
                "usage": Value::Object(usage_map),
            }),
        ];

        let store = Arc::new(RecordingCalendarStore {
            conversations: vec![json!({
                "id": "conv-split",
                "rev": 4,
                "createdAt": day_start_ms,
                "updatedAt": mid_ms + 5_000,
                "msgCount": 6,
                "settings": { "model": "qwen3.5-plus" },
            })],
            turn_usage: HashMap::from([(
                "conv-split".to_owned(),
                json!({
                    "metadata": { "id": "conv-split", "settings": { "model": "qwen3.5-plus" } },
                    "turns": turns.clone(),
                }),
            )]),
            puts: Mutex::new(Vec::new()),
        });
        let routes = NativeRoutes::with_store(store.clone()).with_data_dir(tmp.path());
        let principal = owner_principal(7);
        let path = format!(
            "/api/v4/daily-report/calendar/{}/{}",
            today.year, today.month
        );
        let resp = handle_calendar(
            &routes,
            today.year,
            today.month as i32,
            &Method::GET,
            &path,
            &HeaderMap::new(),
            Some(&principal),
            "req-cal-v3",
        )
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let expected_key = office_payroll::day_projection_key(7, &today_str);
        let puts = store.puts.lock().unwrap();
        let put = puts
            .iter()
            .find(|p| {
                p.get("namespace").and_then(Value::as_str)
                    == Some(office_payroll::PAYROLL_DAY_PROJECTION_NAMESPACE)
                    && p.get("key").and_then(Value::as_str) == Some(expected_key.as_str())
            })
            .expect("expected persisted day projection record.put for today");
        let val = &put["value"];
        assert_eq!(
            val["v"],
            json!(office_payroll::PROJECTION_SCHEMA_VERSION),
            "projection schema version must match PROJECTION_SCHEMA_VERSION"
        );
        let doc: office_payroll::PersistedDayProjection =
            serde_json::from_value(val.clone()).unwrap();
        assert!(
            doc.matches_scope(7, &today_str, day_start_ms, day_end_ms, &pricing_hash),
            "persisted doc must match office_payroll scope"
        );
        let totals = doc
            .entries
            .get("conv-split")
            .and_then(|e| e.t.as_ref())
            .expect("conv-split totals");
        let expected_sub_cny = sub_round_cost.cost_cny + 1.25 + sub_turn_cost.cost_cny;
        let expected_cash_cny = cash_round_cost.cost_cny + 0.50 + cash_turn_cost.cost_cny;
        assert_eq!(totals.subscription_rounds, 3);
        assert_eq!(totals.api_cash_rounds, 3);
        assert!((totals.subscription_cost_cny - expected_sub_cny).abs() < 1e-9);
        assert!((totals.api_cash_cost_cny - expected_cash_cny).abs() < 1e-9);

        let usd_to_cny = pricing_data
            .get("usdToCny")
            .and_then(Value::as_f64)
            .filter(|&v| v > 0.0 && v.is_finite())
            .unwrap_or(pricing::DEFAULT_USD_CNY_RATE);
        let plan_ids = tofu_model_routing::subscriptions::known_plan_subscription_ids();
        let expected_totals = office_payroll::compile_turns_day_cost(
            &turns,
            "qwen3.5-plus",
            &pricing_data,
            usd_to_cny,
            &plan_ids,
        );
        let expected_doc = office_payroll::PersistedDayProjection::new(
            7,
            today_str,
            day_start_ms,
            day_end_ms,
            pricing_hash,
            BTreeMap::from([(
                "conv-split".to_owned(),
                office_payroll::PersistedConvEntry {
                    r: 4,
                    u: mid_ms + 5_000,
                    t: Some(expected_totals),
                },
            )]),
        );
        assert_eq!(
            serde_json::to_vec(val).unwrap(),
            serde_json::to_vec(&serde_json::to_value(&expected_doc).unwrap()).unwrap(),
            "daily_report persisted projection must match office_payroll v3 byte-for-byte"
        );
    }

    #[tokio::test]
    async fn mutation_error_responses_omit_debug_formatting() {
        use http_body_util::BodyExt;
        use std::sync::Arc;

        let tmp = tempfile::tempdir().unwrap();
        let routes = NativeRoutes::with_store(Arc::new(CalendarMockStore {
            conversations: Vec::new(),
            turn_usage: HashMap::new(),
            records: BTreeMap::new(),
            fail_all: false,
        }))
        .with_data_dir(tmp.path());
        let date_str = "2026-12-10";
        let fpath = report_file_path(&routes, 7, date_str);
        std::fs::create_dir_all(&fpath).unwrap();

        let principal = owner_principal(7);
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("application/json"),
        );
        let tmp_str = tmp.path().to_string_lossy().into_owned();

        let responses = [
            handle_task_status(
                &routes,
                &Method::PATCH,
                "/api/v4/daily-report/task-status",
                &headers,
                br#"{"date":"2026-12-10","task_id":"t1","status":"done"}"#,
                Some(&principal),
                "r-status",
            )
            .await,
            handle_todo_toggle(
                &routes,
                &Method::PATCH,
                "/api/v4/daily-report/todo-toggle",
                &headers,
                br#"{"date":"2026-12-10","todo_id":"t1","done":true}"#,
                Some(&principal),
                "r-toggle",
            )
            .await,
            handle_delete_inherited_todo(
                &routes,
                &Method::DELETE,
                "/api/v4/daily-report/inherited-todo",
                &headers,
                br#"{"origin_date":"2026-12-10","todo_id":"t1"}"#,
                Some(&principal),
                "r-del-inh",
            )
            .await,
            handle_add_task(
                &routes,
                &Method::POST,
                "/api/v4/daily-report/task",
                &headers,
                br#"{"date":"2026-12-10","task":"follow up"}"#,
                Some(&principal),
                "r-add",
            )
            .await,
            handle_delete_task(
                &routes,
                &Method::DELETE,
                "/api/v4/daily-report/task",
                &headers,
                br#"{"date":"2026-12-10","task_id":"t1"}"#,
                Some(&principal),
                "r-del",
            )
            .await,
        ];
        for resp in responses {
            assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
            let bytes = resp.into_body().collect().await.unwrap().to_bytes();
            let text = String::from_utf8_lossy(&bytes);
            assert!(!text.contains("Io("), "leaked Debug Io: {text}");
            assert!(!text.contains("Corrupt("), "leaked Debug Corrupt: {text}");
            assert!(!text.contains("Mutator("), "leaked Debug Mutator: {text}");
            assert!(!text.contains("os error"), "leaked os error: {text}");
            assert!(!text.contains(&tmp_str), "leaked path: {text}");
        }
    }

    #[test]
    fn daily_report_job_put_command_id_is_content_addressed_and_bounded() {
        let mut p1 = Map::new();
        p1.insert("namespace".into(), json!(DAILY_REPORT_JOB_NAMESPACE));
        p1.insert("key".into(), json!("7:2026-12-17"));
        p1.insert("user_id".into(), json!(7));
        p1.insert(
            "value".into(),
            json!({"status": "generating", "progress": {"stage": "starting", "pct": 0}}),
        );

        let mut p2 = Map::new();
        p2.insert(
            "value".into(),
            json!({"progress": {"pct": 0, "stage": "starting"}, "status": "generating"}),
        );
        p2.insert("user_id".into(), json!(7));
        p2.insert("key".into(), json!("7:2026-12-17"));
        p2.insert("namespace".into(), json!(DAILY_REPORT_JOB_NAMESPACE));

        let ts = 1_765_967_755_118i64;
        let (ret1, id1) = daily_report_job_put_command_id(7, "2026-12-17", ts, p1.clone());
        let (_, id2) = daily_report_job_put_command_id(7, "2026-12-17", ts, p2);
        assert_eq!(ret1, p1);
        assert_eq!(id1, id2, "key insertion order must not change cmd_id");
        let suffix = id1
            .strip_prefix("daily-report-job:7:2026-12-17:1765967755118:")
            .expect("short cmd_id preserves prefix and appends digest");
        assert!(
            suffix.len() == 16
                && suffix
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        );

        let mut p_changed = p1.clone();
        p_changed.insert("value".into(), json!({"status": "done"}));
        let (_, id_changed) = daily_report_job_put_command_id(7, "2026-12-17", ts, p_changed);
        assert_ne!(id1, id_changed, "same-ms changed payload must differ");

        let mut p_meta = p1.clone();
        p_meta.insert("tenant_id".into(), json!(2));
        let (_, id_meta) = daily_report_job_put_command_id(7, "2026-12-17", ts, p_meta);
        assert_ne!(id1, id_meta, "differing metadata must differ");

        let (_, id_other_ts) = daily_report_job_put_command_id(7, "2026-12-17", ts + 1, p1.clone());
        assert_ne!(id1, id_other_ts, "differing timestamp must differ");

        let long_date = "d".repeat(250);
        let (_, long_id1) = daily_report_job_put_command_id(7, &long_date, ts, p1.clone());
        let (_, long_id2) = daily_report_job_put_command_id(7, &long_date, ts, p1.clone());
        let mut p_long_diff = p1.clone();
        p_long_diff.insert("expected_version".into(), json!(1));
        let (_, long_id_diff) = daily_report_job_put_command_id(7, &long_date, ts, p_long_diff);
        assert_eq!(long_id1, long_id2);
        assert_ne!(long_id1, long_id_diff);
        assert!(long_id1.len() <= 200);
        assert!(!long_id1.as_bytes().contains(&0));

        let (_, nul_id) = daily_report_job_put_command_id(7, "2026\0bad", ts, p1);
        assert!(nul_id.len() <= 200);
        assert!(!nul_id.as_bytes().contains(&0));
    }

    #[test]
    fn bounded_nofollow_load_normalized_report_rejects_oversize_symlink_fifo_and_scopes_owner() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = tmp.path().join("config");
        let date = "2026-12-17";

        // Missing file returns None.
        assert!(load_normalized_report_in(&cfg, 7, date).is_none());

        // Normal file loads only for its owning owner_id.
        let ok_path = report_file_path_in(&cfg, 7, date);
        std::fs::create_dir_all(ok_path.parent().unwrap()).unwrap();
        std::fs::write(&ok_path, r#"{"summary":"owner 7"}"#).unwrap();
        assert_eq!(
            load_normalized_report_in(&cfg, 7, date)
                .unwrap()
                .get("summary")
                .and_then(Value::as_str),
            Some("owner 7")
        );
        assert!(load_normalized_report_in(&cfg, 8, date).is_none());

        // Oversized (> MAX_NATIVE_JSON_BODY_BYTES) returns None.
        let big_cfg = tmp.path().join("big");
        let big_path = report_file_path_in(&big_cfg, 7, date);
        std::fs::create_dir_all(big_path.parent().unwrap()).unwrap();
        let prefix = r#"{"summary":"big","pad":""#;
        let suffix = r#""}"#;
        let pad = "a".repeat(crate::MAX_NATIVE_JSON_BODY_BYTES + 1 - prefix.len() - suffix.len());
        std::fs::write(&big_path, format!("{prefix}{pad}{suffix}")).unwrap();
        assert!(load_normalized_report_in(&big_cfg, 7, date).is_none());

        #[cfg(unix)]
        {
            let link_cfg = tmp.path().join("link");
            let link_path = report_file_path_in(&link_cfg, 7, date);
            std::fs::create_dir_all(link_path.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(&ok_path, &link_path).unwrap();
            assert!(load_normalized_report_in(&link_cfg, 7, date).is_none());

            let fifo_cfg = tmp.path().join("fifo");
            let fifo_path = report_file_path_in(&fifo_cfg, 7, date);
            std::fs::create_dir_all(fifo_path.parent().unwrap()).unwrap();
            let status = std::process::Command::new("mkfifo")
                .arg(&fifo_path)
                .status()
                .expect("run mkfifo");
            assert!(status.success(), "mkfifo failed");
            let fifo_cfg_bg = fifo_cfg.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            let handle = std::thread::spawn(move || {
                let _ = tx.send(load_normalized_report_in(&fifo_cfg_bg, 7, date).is_none());
            });
            match rx.recv_timeout(std::time::Duration::from_secs(2)) {
                Ok(is_none) => {
                    let _ = handle.join();
                    assert!(is_none, "FIFO daily report must be rejected");
                }
                Err(_) => {
                    let _ = rustix::fs::open(
                        &fifo_path,
                        rustix::fs::OFlags::WRONLY
                            | rustix::fs::OFlags::NONBLOCK
                            | rustix::fs::OFlags::CLOEXEC,
                        rustix::fs::Mode::empty(),
                    );
                    let _ = handle.join();
                    panic!("load_normalized_report_in blocked on FIFO");
                }
            }
        }
    }
}
