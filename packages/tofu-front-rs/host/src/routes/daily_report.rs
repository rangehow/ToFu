//! Native Rust handlers for API v4 Daily Report read routes
//! (mirrors `routes/api_v1/daily_report.py` + `lib/daily_report/{storage,conversations,todos}.py`):
//! - `GET` / `HEAD` `/api/v4/daily-report/conv-count/{date_str}`
//! - `GET` / `HEAD` `/api/v4/daily-report/{date_str}` (falls through to Python
//!   only when today's report is absent AND yesterday has unfinished todos that
//!   need an inherited placeholder report with a random quote)
//!
//! Intentionally kept proxied to Python:
//! - Generation, backfill, calendar aggregation, status polling, and manual
//!   task/todo toggle mutations.

use crate::auth::AuthContext;
use crate::routes::{
    civil_from_unix_secs, local_utc_offset_seconds, percent_decode_segment, require_owner_id,
    unix_secs_from_civil, v4_bad_request, v4_conditional_read_response, v4_not_found,
    v4_unauthorized, CivilDateTime, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response};
use serde_json::{json, Map, Value};
use std::path::PathBuf;

const RESERVED_DAILY_REPORT_SEGMENTS: [&str; 6] = [
    "backfill",
    "calendar",
    "conv-count",
    "generate",
    "status",
    "task",
];

enum DailyReportRoute {
    ConvCount(String),
    CachedReport(String),
}

fn match_route(path: &str) -> Option<DailyReportRoute> {
    let rest = path.strip_prefix("/api/v4/daily-report/")?;
    if rest.is_empty() {
        return None;
    }
    if let Some(raw_date) = rest.strip_prefix("conv-count/") {
        if !raw_date.is_empty() && !raw_date.contains('/') {
            return Some(DailyReportRoute::ConvCount(percent_decode_segment(
                raw_date,
            )?));
        }
        return None;
    }
    if !rest.contains('/') && !RESERVED_DAILY_REPORT_SEGMENTS.contains(&rest) {
        return Some(DailyReportRoute::CachedReport(percent_decode_segment(
            rest,
        )?));
    }
    None
}

pub(crate) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if !matches!(method, &Method::GET | &Method::HEAD) {
        return None;
    }
    match match_route(path)? {
        DailyReportRoute::ConvCount(date_str) => Some(
            handle_conv_count(
                routes, &date_str, method, path, headers, principal, request_id,
            )
            .await,
        ),
        DailyReportRoute::CachedReport(date_str) => {
            handle_cached_report(
                routes, &date_str, method, path, headers, principal, request_id,
            )
            .await
        }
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

// ── Route handlers ────────────────────────────────────────────────────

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

    // Matches `_count_convs_for_date`: returns 0 on authority error.
    let count = match routes.query("conversation.activity_dates", payload).await {
        Ok(Value::Object(obj)) => obj
            .get("counts")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(Value::as_i64)
            .unwrap_or(0),
        _ => 0,
    };
    v4_conditional_read_response(
        method,
        headers,
        &json!({"count": count, "date": date_str}),
        request_id,
    )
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
            // Fall through to Python so the inherited-only placeholder picks
            // a quote from `_QUOTES`.
            return None;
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
}
