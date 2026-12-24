//! Owner-scoped HTTP reads of historical replay receipts.

mod benchmark;
mod performance;

use super::trading::{
    manifest_is_missing, require_trading_owner, retained_row, visit_replay_steps, ReadError,
    PLUGIN_INCOMPATIBLE,
};
use crate::auth::AuthContext;
use crate::routes::{
    parse_query_pairs, percent_decode_segment, v4_bad_request, v4_json_response, v4_not_found,
    v4_problem_with_code, v4_storage_problem, NativeRoutes,
};
use crate::BoxBody;
use http::{Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use tofu_contracts::trading_replay_read::{PERFORMANCE_HEADER, RUN_TABLE, STATUS_ONLY, STEP_TABLE};
use tofu_storage_client::contract::{canonical_trading_run_id, trading_row_key, TRADING_GET};

use tofu_storage_client::trading_archive::valid_trading_date;

const PREFIX: &str = "/api/v4/trading/replays/";

#[inline(never)]
pub(crate) fn handle<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    path: &'a str,
    query: Option<&'a str>,
    principal: Option<&'a AuthContext>,
    request_id: &'a str,
) -> crate::routes::DispatchFuture<'a> {
    Box::pin(handle_inner(
        routes, method, path, query, principal, request_id,
    ))
}

async fn handle_inner(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if !matches!(*method, Method::GET | Method::HEAD) {
        return None;
    }
    let mut segments = path.strip_prefix(PREFIX)?.split('/');
    let run = segments.next().filter(|run| !run.is_empty())?;
    enum View<'a> {
        Status,
        Day(&'a str),
        Performance,
        Benchmark,
    }
    let view = match (segments.next(), segments.next(), segments.next()) {
        (None, None, None) => View::Status,
        (Some("performance"), None, None) => View::Performance,
        (Some("benchmark"), None, None) => View::Benchmark,
        (Some("days"), Some(date), None) if !date.is_empty() => View::Day(date),
        _ => return None,
    };
    let owner = match require_trading_owner(routes, principal, method, path, request_id) {
        Ok(owner) => owner,
        Err(response) => return Some(response),
    };
    let Some(run_id) = percent_decode_segment(run).and_then(|run| canonical_trading_run_id(&run))
    else {
        return Some(v4_bad_request(
            method,
            "Invalid historical replay ID",
            path,
            request_id,
        ));
    };
    let day = match view {
        View::Day(day) => match percent_decode_segment(day).filter(|date| valid_trading_date(date))
        {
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
        _ => None,
    };
    let (table, primary) = match &day {
        Some(day) => (STEP_TABLE, vec![json!(run_id), json!(day)]),
        None => (RUN_TABLE, vec![json!(run_id)]),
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
    let index_terms = matches!(view, View::Benchmark).then(|| parse_query_pairs(query));
    let index = match index_terms.as_deref() {
        None => None,
        Some([]) => Some(benchmark::DEFAULT_INDEX),
        Some([(field, index)]) if field == "index" && benchmark::index_name(index).is_some() => {
            Some(index.as_str())
        }
        _ => {
            return Some(v4_bad_request(
                method,
                "Select a supported benchmark index",
                path,
                request_id,
            ))
        }
    };
    let performance = matches!(view, View::Performance | View::Benchmark);
    let projection = day.is_none().then_some(if performance {
        PERFORMANCE_HEADER
    } else {
        STATUS_ONLY
    });
    let record = match read_receipt(routes, owner, table, &primary, projection).await {
        Ok(Some(record)) if record.row["run_id"] == run_id => record,
        Ok(None) => {
            return Some(v4_not_found(
                method,
                "Historical replay record not found",
                path,
                request_id,
            ))
        }
        Ok(Some(_)) | Err(ReadError::InvalidReceipt) => return Some(integrity()),
        Err(ReadError::Storage(error)) => {
            return Some(v4_storage_problem(method, &error, path, request_id, true))
        }
    };
    let row = &record.row;
    if performance {
        if row["state"]["status"] == "running" {
            return Some(v4_problem_with_code(
                method,
                StatusCode::CONFLICT,
                "trading_replay_report_pending",
                "Replay performance is available after completion or cancellation",
                path,
                request_id,
            ));
        }
        let report = match index {
            Some(code) => benchmark::read(routes, owner, &run_id, row, record.version, code)
                .await
                .map(|report| json!(report)),
            None => performance::read(routes, owner, &run_id, row, record.version).await,
        };
        return Some(match report {
            Ok(report) => v4_json_response(method, StatusCode::OK, &report, request_id),
            Err(ReadError::InvalidReceipt) => integrity(),
            Err(ReadError::Storage(error)) => {
                v4_storage_problem(method, &error, path, request_id, true)
            }
        });
    }
    let response = match day.as_deref() {
        Some(day) if row["date"] == day => project_day(&run_id, day, row),
        None => project_status(&run_id, row),
        _ => None,
    };
    Some(match response {
        Some(response) => v4_json_response(method, StatusCode::OK, &response, request_id),
        None => integrity(),
    })
}

struct RetainedReplay {
    row: Value,
    version: u64,
}

async fn read_receipt(
    routes: &NativeRoutes,
    owner: u64,
    table: &str,
    primary: &[Value],
    projection: Option<&str>,
) -> Result<Option<RetainedReplay>, ReadError> {
    let key = trading_row_key(owner, table, primary).ok_or(ReadError::InvalidReceipt)?;
    let mut query = Map::from_iter([("key".into(), json!(key)), ("user_id".into(), json!(owner))]);
    if let Some(projection) = projection {
        query.insert(projection.into(), json!(true));
    }
    let mut receipt = match routes.query(TRADING_GET, query).await {
        Ok(value) => value,
        Err(error)
            if error.code == PLUGIN_INCOMPATIBLE && manifest_is_missing(routes, owner).await? =>
        {
            return Ok(None)
        }
        Err(error) => return Err(error.into()),
    };
    if receipt.is_null() {
        return Ok(None);
    }
    retained_row(&receipt, owner, table, &key).ok_or(ReadError::InvalidReceipt)?;
    let version = receipt["version"]
        .as_u64()
        .ok_or(ReadError::InvalidReceipt)?;
    Ok(Some(RetainedReplay {
        row: receipt["document"]["row"].take(),
        version,
    }))
}

pub(super) async fn has_report(
    routes: &NativeRoutes,
    owner: u64,
    run_id: &str,
) -> Result<bool, ReadError> {
    let Some(record) = read_receipt(
        routes,
        owner,
        RUN_TABLE,
        &[json!(run_id)],
        Some(STATUS_ONLY),
    )
    .await?
    else {
        return Ok(false);
    };
    if record.row["run_id"] != run_id {
        return Err(ReadError::InvalidReceipt);
    }
    let status = retained_status(&record.row).ok_or(ReadError::InvalidReceipt)?;
    Ok(matches!(status, "complete" | "cancelled"))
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

fn retained_status(row: &Value) -> Option<&str> {
    row["state"]["status"]
        .as_str()
        .filter(|status| matches!(*status, "running" | "complete" | "cancelled"))
}

fn project_status(run_id: &str, row: &Value) -> Option<Value> {
    let status = retained_status(row)?;
    Some(json!({"run_id": run_id, "status": status}))
}
