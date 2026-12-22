use crate::auth::AuthContext;
use crate::routes::{
    is_strict_int, now_millis, parse_json_body, random_hex, require_owner_id, v4_bad_request,
    v4_conditional_read_response, v4_json_response, v4_storage_problem, v4_unauthorized,
    NativeRoutes, RouteStorageError,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};

use super::bindings::*;
use super::watchdog_review::*;
use super::PAGE_ROWS;

pub(super) const INSTRUCTION_NAMESPACE: &str = "router.instruction.v1";
pub(super) const APPLICATION_NAMESPACE: &str = "router.instruction.application.v1";
pub(super) const PORTFOLIO_OPPORTUNITY_NAMESPACE: &str = "router.portfolio.opportunity.v1";

pub(super) const PORTFOLIO_VALUE_UNITS: [&str; 4] = [
    "cny_per_day",
    "hours_per_week",
    "failures_per_week",
    "claims_settled",
];
pub(super) const PORTFOLIO_TERMINAL_STATES: [&str; 3] = ["delivered", "negative", "dropped"];

pub(super) fn check_owned_record(
    row: &Value,
    owner_id: i64,
) -> Result<(Map<String, Value>, i64), RouteStorageError> {
    let Some(obj) = row.as_object() else {
        return Err(RouteStorageError::new(
            "database_integrity",
            "Invalid router record row",
            false,
            None,
            None,
        ));
    };
    let Some(version) = obj
        .get("version")
        .and_then(is_strict_int)
        .filter(|v| *v >= 1)
    else {
        return Err(RouteStorageError::new(
            "database_integrity",
            "Invalid router record version",
            false,
            None,
            None,
        ));
    };
    let Some(val) = obj.get("value").and_then(Value::as_object) else {
        return Err(RouteStorageError::new(
            "database_integrity",
            "Invalid router record value",
            false,
            None,
            None,
        ));
    };
    if val.get("owner").and_then(is_strict_int) != Some(owner_id) {
        return Err(RouteStorageError::new(
            "database_integrity",
            "Router record escaped its owner",
            false,
            None,
            None,
        ));
    }
    Ok((val.clone(), version))
}
pub(super) async fn handle_instructions_read(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let params = match parse_unique_query(
        query,
        &["instructionId", "includeCancelled", "cursor"],
        "instructionListQuery",
    ) {
        Ok(m) => m,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    if let Some(id) = params.get("instructionId") {
        if id.trim().is_empty() || id.chars().count() > 256 {
            return v4_bad_request(
                method,
                "Invalid router instructionListQuery (instructionId): invalid instructionId",
                path,
                request_id,
            );
        }
    }
    if let Some(inc) = params.get("includeCancelled") {
        if !matches!(inc.as_str(), "true" | "false") {
            return v4_bad_request(
                method,
                "Invalid router instructionListQuery (includeCancelled): must be 'true' or 'false'",
                path,
                request_id,
            );
        }
    }
    if let Some(cur) = params.get("cursor") {
        if cur.is_empty() || cur.chars().count() > 4096 {
            return v4_bad_request(
                method,
                "Invalid router instructionListQuery (cursor): invalid cursor",
                path,
                request_id,
            );
        }
    }
    let cursor = params.get("cursor").map(String::as_str).unwrap_or("");

    // Mode A: single instruction + applications page.
    if let Some(instruction_id) = params.get("instructionId") {
        let mut get_payload = Map::new();
        get_payload.insert(
            "namespace".to_owned(),
            Value::String(INSTRUCTION_NAMESPACE.to_owned()),
        );
        get_payload.insert(
            "key".to_owned(),
            Value::String(format!("{owner_id}:{instruction_id}")),
        );
        let row = match routes.query("record.get", get_payload).await {
            Ok(Value::Null) => {
                return v4_bad_request(method, "Unknown standing instruction", path, request_id);
            }
            Ok(v) => v,
            Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
        };
        let (instruction, _) = match check_owned_record(&row, owner_id) {
            Ok(pair) => pair,
            Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
        };
        let app_prefix = format!("{owner_id}:{instruction_id}:");
        let mut list_payload = Map::new();
        list_payload.insert(
            "namespace".to_owned(),
            Value::String(APPLICATION_NAMESPACE.to_owned()),
        );
        list_payload.insert("prefix".to_owned(), Value::String(app_prefix.clone()));
        list_payload.insert(
            "after_key".to_owned(),
            Value::String(if cursor.is_empty() {
                String::new()
            } else {
                format!("{app_prefix}{cursor}")
            }),
        );
        list_payload.insert("limit".to_owned(), Value::from((PAGE_ROWS + 1) as i64));
        let raw_rows = match routes.query("record.list", list_payload).await {
            Ok(Value::Array(items)) => items,
            Ok(_) => {
                let err = RouteStorageError::new(
                    "database_integrity",
                    "Invalid instruction application page",
                    false,
                    None,
                    None,
                );
                return v4_storage_problem(method, &err, path, request_id, false);
            }
            Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
        };
        if raw_rows.len() > PAGE_ROWS + 1 {
            let err = RouteStorageError::new(
                "database_integrity",
                "Invalid instruction application page",
                false,
                None,
                None,
            );
            return v4_storage_problem(method, &err, path, request_id, false);
        }
        let has_more = raw_rows.len() > PAGE_ROWS;
        let visible = &raw_rows[..raw_rows.len().min(PAGE_ROWS)];
        let mut applications = Vec::with_capacity(visible.len());
        for r in visible {
            if !r
                .get("key")
                .and_then(Value::as_str)
                .is_some_and(|k| k.starts_with(&app_prefix))
            {
                let err = RouteStorageError::new(
                    "database_integrity",
                    "Application page escaped its owner",
                    false,
                    None,
                    None,
                );
                return v4_storage_problem(method, &err, path, request_id, false);
            }
            let (val, _) = match check_owned_record(r, owner_id) {
                Ok(pair) => pair,
                Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
            };
            applications.push(Value::Object(val));
        }
        let next_cursor = if has_more {
            visible
                .last()
                .and_then(|r| r.get("key"))
                .and_then(Value::as_str)
                .and_then(|k| k.strip_prefix(&app_prefix))
                .map(|s| Value::String(s.to_owned()))
                .unwrap_or(Value::Null)
        } else {
            Value::Null
        };
        return v4_conditional_read_response(
            method,
            headers,
            &json!({
                "instruction": Value::Object(instruction),
                "applications": applications,
                "nextCursor": next_cursor,
            }),
            request_id,
        );
    }

    // Mode B: page of standing instructions.
    let include_cancelled = params.get("includeCancelled").map(String::as_str) == Some("true");
    let prefix = format!("{owner_id}:");
    let mut list_payload = Map::new();
    list_payload.insert(
        "namespace".to_owned(),
        Value::String(INSTRUCTION_NAMESPACE.to_owned()),
    );
    list_payload.insert("prefix".to_owned(), Value::String(prefix.clone()));
    list_payload.insert(
        "after_key".to_owned(),
        Value::String(if cursor.is_empty() {
            String::new()
        } else {
            format!("{prefix}{cursor}")
        }),
    );
    list_payload.insert("limit".to_owned(), Value::from((PAGE_ROWS + 1) as i64));
    let raw_rows = match routes.query("record.list", list_payload).await {
        Ok(Value::Array(items)) => items,
        Ok(_) => {
            let err = RouteStorageError::new(
                "database_integrity",
                "Invalid instruction page",
                false,
                None,
                None,
            );
            return v4_storage_problem(method, &err, path, request_id, false);
        }
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    if raw_rows.len() > PAGE_ROWS + 1 {
        let err = RouteStorageError::new(
            "database_integrity",
            "Invalid instruction page",
            false,
            None,
            None,
        );
        return v4_storage_problem(method, &err, path, request_id, false);
    }
    let has_more = raw_rows.len() > PAGE_ROWS;
    let visible = &raw_rows[..raw_rows.len().min(PAGE_ROWS)];
    // Compute nextCursor BEFORE filtering cancelled rows (mirrors Python).
    let next_cursor = if has_more {
        visible
            .last()
            .and_then(|r| r.get("key"))
            .and_then(Value::as_str)
            .and_then(|k| k.strip_prefix(&prefix))
            .map(|s| Value::String(s.to_owned()))
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    let mut instructions = Vec::with_capacity(visible.len());
    for r in visible {
        if !r
            .get("key")
            .and_then(Value::as_str)
            .is_some_and(|k| k.starts_with(&prefix))
        {
            let err = RouteStorageError::new(
                "database_integrity",
                "Instruction page escaped its owner",
                false,
                None,
                None,
            );
            return v4_storage_problem(method, &err, path, request_id, false);
        }
        let (val, _) = match check_owned_record(r, owner_id) {
            Ok(pair) => pair,
            Err(_) => {
                return crate::routes::v4_internal_error(
                    method,
                    "Internal server error",
                    path,
                    request_id,
                )
            }
        };
        if include_cancelled || val.get("state").and_then(Value::as_str) != Some("cancelled") {
            instructions.push(Value::Object(val));
        }
    }
    v4_conditional_read_response(
        method,
        headers,
        &json!({
            "instructions": instructions,
            "nextCursor": next_cursor,
        }),
        request_id,
    )
}
pub(super) async fn handle_instruction_transition(
    routes: &NativeRoutes,
    action: &'static str,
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
    let idem_ok = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| !s.trim().is_empty() && s.chars().count() <= 256);
    if !idem_ok {
        return v4_bad_request(method, "Idempotency-Key is required", path, request_id);
    }
    let parsed = match parse_json_body(body, headers, false, true, Some(&["instructionId"])) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let Some(instruction_id) = parsed
        .get("instructionId")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty() && s.chars().count() <= 256)
    else {
        return v4_bad_request(
            method,
            "Invalid instructionId: must be a non-empty string of at most 256 characters",
            path,
            request_id,
        );
    };

    let key = format!("{owner_id}:{instruction_id}");
    loop {
        let mut get_payload = Map::new();
        get_payload.insert(
            "namespace".to_owned(),
            Value::String(INSTRUCTION_NAMESPACE.to_owned()),
        );
        get_payload.insert("key".to_owned(), Value::String(key.clone()));
        let row = match routes.query("record.get", get_payload).await {
            Ok(Value::Null) => {
                return v4_bad_request(method, "Unknown standing instruction", path, request_id);
            }
            Ok(v) => v,
            Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
        };
        let (mut current, version) = match check_owned_record(&row, owner_id) {
            Ok(pair) => pair,
            Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
        };
        let state = current
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        match action {
            "cancel" => {
                if state == "cancelled" {
                    return v4_json_response(
                        method,
                        StatusCode::OK,
                        &Value::Object(current),
                        request_id,
                    );
                }
                current.insert("state".to_owned(), Value::String("cancelled".to_owned()));
                current.insert("cancelledAt".to_owned(), Value::from(now_millis()));
            }
            "pause" => {
                if state == "cancelled" {
                    return v4_bad_request(
                        method,
                        "A cancelled standing instruction cannot be paused",
                        path,
                        request_id,
                    );
                }
                if state == "paused" {
                    return v4_json_response(
                        method,
                        StatusCode::OK,
                        &Value::Object(current),
                        request_id,
                    );
                }
                current.insert("state".to_owned(), Value::String("paused".to_owned()));
                current.insert("pausedAt".to_owned(), Value::from(now_millis()));
            }
            "resume" => {
                if state == "cancelled" {
                    return v4_bad_request(
                        method,
                        "A cancelled standing instruction cannot be resumed; ask the Global Router to record a new one",
                        path,
                        request_id,
                    );
                }
                if state == "active" {
                    return v4_json_response(
                        method,
                        StatusCode::OK,
                        &Value::Object(current),
                        request_id,
                    );
                }
                current.insert("state".to_owned(), Value::String("active".to_owned()));
                current.insert("pausedAt".to_owned(), Value::Null);
            }
            _ => {
                return v4_bad_request(
                    method,
                    "Unsupported standing instruction action",
                    path,
                    request_id,
                );
            }
        }

        let suffix = match random_hex(16) {
            Ok(h) => h,
            Err(msg) => {
                let err =
                    RouteStorageError::new("database_unavailable", msg, true, Some(100), None);
                return v4_storage_problem(method, &err, path, request_id, false);
            }
        };
        let mut put_payload = Map::new();
        put_payload.insert(
            "namespace".to_owned(),
            Value::String(INSTRUCTION_NAMESPACE.to_owned()),
        );
        put_payload.insert("key".to_owned(), Value::String(key.clone()));
        put_payload.insert("value".to_owned(), Value::Object(current.clone()));
        put_payload.insert("expected_version".to_owned(), Value::from(version));
        match routes
            .command(
                "record.put",
                put_payload,
                Some(format!("router-instruction-{action}:{suffix}")),
            )
            .await
        {
            Ok(_) => {
                return v4_json_response(
                    method,
                    StatusCode::OK,
                    &Value::Object(current),
                    request_id,
                );
            }
            Err(err) if err.code == "database_conflict" => continue,
            Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
        }
    }
}

// ── Watchdog & Portfolio reads ────────────────────────────────────────

pub(super) fn non_empty_str_or_null(value: Option<&Value>) -> Value {
    match value {
        Some(Value::String(s)) if !s.is_empty() => Value::String(s.clone()),
        _ => Value::Null,
    }
}

pub(super) async fn handle_portfolio(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    match build_portfolio_state(routes, owner_id).await {
        Ok(state) => v4_conditional_read_response(method, headers, &state, request_id),
        Err(err) => v4_storage_problem(method, &err, path, request_id, false),
    }
}

pub(super) async fn build_portfolio_state(
    routes: &NativeRoutes,
    owner_id: i64,
) -> Result<Value, RouteStorageError> {
    let mut task_payload = Map::new();
    task_payload.insert(
        "task_id".to_owned(),
        Value::String(format!("system-{owner_id}-{PORTFOLIO_SYSTEM_KEY}")),
    );
    task_payload.insert("user_id".to_owned(), Value::from(owner_id));
    let task = routes.query("scheduler.task.get", task_payload).await?;
    let review = match task.as_object() {
        Some(obj)
            if obj.get("system_key").and_then(Value::as_str) == Some(PORTFOLIO_SYSTEM_KEY) =>
        {
            json!({
                "enabled": json_truthy(obj.get("enabled")),
                "schedule": obj.get("schedule").cloned().unwrap_or_else(|| Value::String(PORTFOLIO_DEFAULT_SCHEDULE.to_owned())),
                "taskId": obj.get("id").cloned().unwrap_or(Value::Null),
                "lastRun": non_empty_str_or_null(obj.get("last_run")),
                "lastResult": non_empty_str_or_null(obj.get("last_result")),
            })
        }
        _ => json!({
            "enabled": true,
            "schedule": PORTFOLIO_DEFAULT_SCHEDULE,
            "taskId": Value::Null,
            "lastRun": Value::Null,
            "lastResult": Value::Null,
        }),
    };

    let prefix = format!("{owner_id}:");
    let mut open_items: Vec<Map<String, Value>> = Vec::new();
    let mut first_page_closed: Vec<Map<String, Value>> = Vec::new();
    let mut all_closed: Vec<Map<String, Value>> = Vec::new();
    let mut cursor = String::new();
    let mut is_first_page = true;

    loop {
        let mut list_payload = Map::new();
        list_payload.insert(
            "namespace".to_owned(),
            Value::String(PORTFOLIO_OPPORTUNITY_NAMESPACE.to_owned()),
        );
        list_payload.insert("prefix".to_owned(), Value::String(prefix.clone()));
        list_payload.insert(
            "after_key".to_owned(),
            Value::String(if cursor.is_empty() {
                String::new()
            } else {
                format!("{prefix}{cursor}")
            }),
        );
        list_payload.insert("limit".to_owned(), Value::from((PAGE_ROWS + 1) as i64));
        let raw_rows = match routes.query("record.list", list_payload).await? {
            Value::Array(items) => items,
            _ => {
                return Err(RouteStorageError::new(
                    "database_integrity",
                    "Invalid portfolio page",
                    false,
                    None,
                    None,
                ));
            }
        };
        if raw_rows.len() > PAGE_ROWS + 1 {
            return Err(RouteStorageError::new(
                "database_integrity",
                "Invalid portfolio page",
                false,
                None,
                None,
            ));
        }
        let has_more = raw_rows.len() > PAGE_ROWS;
        let visible = &raw_rows[..raw_rows.len().min(PAGE_ROWS)];
        for r in visible {
            if !r
                .get("key")
                .and_then(Value::as_str)
                .is_some_and(|k| k.starts_with(&prefix))
            {
                return Err(RouteStorageError::new(
                    "database_integrity",
                    "Portfolio record escaped its owner",
                    false,
                    None,
                    None,
                ));
            }
            let (val, _) = check_owned_record(r, owner_id)?;
            let state = val.get("state").and_then(Value::as_str).unwrap_or("");
            if PORTFOLIO_TERMINAL_STATES.contains(&state) {
                if is_first_page {
                    first_page_closed.push(val.clone());
                }
                all_closed.push(val);
            } else {
                open_items.push(val);
            }
        }
        if !has_more {
            break;
        }
        let next_cur = visible
            .last()
            .and_then(|r| r.get("key"))
            .and_then(Value::as_str)
            .and_then(|k| k.strip_prefix(&prefix))
            .unwrap_or("")
            .to_owned();
        if next_cur.is_empty() || next_cur == cursor {
            break;
        }
        cursor = next_cur;
        is_first_page = false;
    }

    // Counts use open_items + first_page_closed (mirrors packages/tofu-front-rs/host/src/routes).
    let mut proposed = 0usize;
    let mut started = 0usize;
    let mut delivered = 0usize;
    let mut negative = 0usize;
    let mut dropped = 0usize;
    let mut awaiting_owner = 0usize;
    for rec in open_items.iter().chain(first_page_closed.iter()) {
        let state = rec.get("state").and_then(Value::as_str).unwrap_or("");
        match state {
            "proposed" => {
                proposed += 1;
                let approval = rec.get("approval").and_then(Value::as_object);
                if approval.is_some_and(|a| {
                    a.get("required").and_then(Value::as_bool) == Some(true)
                        && !json_truthy(a.get("grantedTurnId"))
                }) {
                    awaiting_owner += 1;
                }
            }
            "started" => started += 1,
            "delivered" => delivered += 1,
            "negative" => negative += 1,
            "dropped" => dropped += 1,
            _ => {}
        }
    }

    // Ledger uses open_items + all_closed across VALUE_UNITS in exact order.
    let mut ledger = Vec::new();
    for unit in PORTFOLIO_VALUE_UNITS {
        let matching: Vec<&Map<String, Value>> = open_items
            .iter()
            .chain(all_closed.iter())
            .filter(|rec| {
                rec.get("initiative")
                    .and_then(Value::as_object)
                    .and_then(|i| i.get("promise"))
                    .and_then(Value::as_object)
                    .and_then(|p| p.get("unit"))
                    .and_then(Value::as_str)
                    == Some(unit)
            })
            .collect();
        if matching.is_empty() {
            continue;
        }
        let mut running_n = 0usize;
        let mut delivered_n = 0usize;
        let mut negative_n = 0usize;
        let mut promised_sum = 0.0f64;
        let mut measured_sum = 0.0f64;
        for rec in &matching {
            let state = rec.get("state").and_then(Value::as_str).unwrap_or("");
            if state == "started" {
                running_n += 1;
            } else if state == "delivered" {
                delivered_n += 1;
                let amt = rec
                    .get("outcome")
                    .and_then(Value::as_object)
                    .and_then(|o| o.get("amount"))
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0);
                measured_sum += amt;
            } else if state == "negative" {
                negative_n += 1;
            }
            if let Some(promise) = rec
                .get("initiative")
                .and_then(Value::as_object)
                .and_then(|i| i.get("promise"))
                .and_then(Value::as_object)
            {
                let amount = promise.get("amount").and_then(Value::as_f64).unwrap_or(0.0);
                let prob = promise
                    .get("probability")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0);
                promised_sum += amount * prob;
            }
        }
        ledger.push(json!({
            "unit": unit,
            "initiatives": matching.len(),
            "running": running_n,
            "delivered": delivered_n,
            "negative": negative_n,
            "promised": promised_sum,
            "measured": measured_sum,
        }));
    }

    Ok(json!({
        "review": review,
        "counts": {
            "proposed": proposed,
            "started": started,
            "delivered": delivered,
            "negative": negative,
            "dropped": dropped,
            "awaitingOwner": awaiting_owner,
        },
        "ledger": ledger,
    }))
}

// ── Owner delegation & history (local JSON/JSONL) ─────────────────────
