//! Owner-scoped HTTP reads of completed trading replay receipts.

use crate::auth::AuthContext;
use crate::routes::{
    percent_decode_segment, require_owner_id, v4_bad_request, v4_forbidden, v4_json_response,
    v4_not_found, v4_problem_with_code, v4_storage_problem, v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use http::{Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use tofu_storage_client::contract::{canonical_trading_run_id, trading_row_key, TRADING_GET};

const PREFIX: &str = "/api/v4/trading/replays/";

pub(crate) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if !matches!(*method, Method::GET | Method::HEAD) {
        return None;
    }
    let mut segments = path.strip_prefix(PREFIX)?.split('/');
    let run = segments.next().filter(|run| !run.is_empty())?;
    let day = match (segments.next(), segments.next(), segments.next()) {
        (None, None, None) => None,
        (Some("days"), Some(date), None) if !date.is_empty() => Some(date),
        _ => return None,
    };
    let Some(owner) = require_owner_id(principal).and_then(|owner| u64::try_from(owner).ok())
    else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    if !principal.is_some_and(|principal| {
        principal.has_scope("tasks") && principal.has_scope("agents:trading")
    }) {
        return Some(v4_forbidden(
            method,
            "Missing trading replay capability",
            path,
            request_id,
        ));
    }
    let Some(run_id) = percent_decode_segment(run).and_then(|run| canonical_trading_run_id(&run))
    else {
        return Some(v4_bad_request(
            method,
            "Invalid historical replay ID",
            path,
            request_id,
        ));
    };
    let day = match day {
        Some(day) => match percent_decode_segment(day).filter(|date| valid_date(date)) {
            Some(day) => Some(day),
            None => {
                return Some(v4_bad_request(
                    method,
                    "Invalid trading date",
                    path,
                    request_id,
                ))
            }
        },
        None => None,
    };
    let (table, primary) = match &day {
        Some(day) => ("trading_replay_steps", vec![json!(run_id), json!(day)]),
        None => ("trading_replay_runs", vec![json!(run_id)]),
    };
    let integrity = || {
        v4_problem_with_code(
            method,
            StatusCode::BAD_GATEWAY,
            "trading_replay_integrity",
            "Retained trading replay receipt is invalid",
            path,
            request_id,
        )
    };
    let Some(key) = trading_row_key(owner, table, &primary) else {
        return Some(integrity());
    };
    let query = Map::from_iter([("key".into(), json!(key))]);
    let receipt = match routes.query(TRADING_GET, query).await {
        Ok(value) => value,
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, true)),
    };
    if receipt.is_null() {
        return Some(v4_not_found(
            method,
            "Historical replay record not found",
            path,
            request_id,
        ));
    }
    let row = &receipt["document"];
    if row["owner_user_id"].as_u64() != Some(owner)
        || row["key"] != key
        || row["logical_table"] != table
        || row["schema_version"] != 1
        || !receipt["version"]
            .as_u64()
            .is_some_and(|version| version != 0)
        || row["row"]["run_id"] != run_id
    {
        return Some(integrity());
    }
    let response = match day.as_deref() {
        Some(day) if row["row"]["date"] == day => project_day(&run_id, day, &row["row"]),
        None => project_status(&run_id, &row["row"]),
        _ => None,
    };
    Some(match response {
        Some(response) => v4_json_response(method, StatusCode::OK, &response, request_id),
        None => integrity(),
    })
}

fn project_day(run_id: &str, date: &str, row: &Value) -> Option<Value> {
    let receipt: Value = serde_json::from_str(row["receipt"].as_str()?).ok()?;
    let request_id = receipt["request_id"].as_str()?;
    let status = receipt["status"].as_str()?;
    if canonical_trading_run_id(request_id)?.as_str() != request_id
        || !matches!(status, "running" | "complete")
        || receipt["date"] != date
        || receipt["report"]["date"] != date
    {
        return None;
    }
    Some(json!({
        "run_id": run_id, "date": date, "request_id": request_id,
        "status": status, "report": receipt["report"],
    }))
}

fn project_status(run_id: &str, row: &Value) -> Option<Value> {
    let status = row["state"]["status"].as_str()?;
    if !matches!(status, "running" | "complete" | "cancelled") {
        return None;
    }
    Some(json!({"run_id": run_id, "status": status}))
}

fn valid_date(date: &str) -> bool {
    date.bytes().enumerate().all(|(index, byte)| {
        if matches!(index, 4 | 7) {
            byte == b'-'
        } else {
            byte.is_ascii_digit()
        }
    }) && super::usage::parse_iso_date_to_day_num(date).is_some()
}
