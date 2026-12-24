//! Read-only HTTP projection of the trading market archive used for replay.

use super::trading::{manifest_is_missing, require_trading_owner, ReadError, PLUGIN_INCOMPATIBLE};
use super::{
    now_millis, v4_bad_request, v4_json_response, v4_problem_with_code, v4_storage_problem,
    NativeRoutes,
};
use crate::{auth::AuthContext, BoxBody};
use http::{Method, Response, StatusCode};
use serde_json::json;
use std::collections::BTreeMap;
use tofu_contracts::utc::{format_utc_iso8601, local_utc_offset_seconds};
use tofu_storage_client::contract::TRADING_LIST;
use tofu_storage_client::trading_archive::{ArchiveBar, ArchiveScan};

const PATH: &str = "/api/v4/trading/nav_history";
// The retained NAV API defaulted to the last 365 calendar days.
const DEFAULT_HISTORY_DAYS: i64 = 365;
const SECONDS_PER_DAY: i64 = 86_400;

#[inline(never)]
pub(super) fn handle<'a>(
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
    if path != PATH || !matches!(*method, Method::GET | Method::HEAD) {
        return None;
    }
    let owner = match require_trading_owner(routes, principal, method, path, request_id) {
        Ok(owner) => owner,
        Err(response) => return Some(response),
    };
    let invalid = || {
        v4_bad_request(
            method,
            "Invalid market symbol or date range",
            path,
            request_id,
        )
    };
    let Some((code, start, end)) = read_query(query).await else {
        return Some(invalid());
    };
    let Some(scan) = ArchiveScan::new(&code, &start, &end) else {
        return Some(invalid());
    };
    Some(match read_market_archive(routes, owner, scan).await {
        Ok(mut symbols) => {
            let bars = symbols.remove(code.as_str()).unwrap_or_default();
            let observations: Vec<_> = bars
                .into_iter()
                .map(|day| {
                    json!({
                        "date":day.date, "nav":day.nav, "open":day.open,
                        "acc_nav":day.acc_nav, "change_pct":day.change_pct,
                    })
                })
                .collect();
            v4_json_response(
                method,
                StatusCode::OK,
                &json!({"code":code, "source":"retained_archive", "history":observations}),
                request_id,
            )
        }
        Err(ReadError::Storage(error)) => {
            v4_storage_problem(method, &error, path, request_id, true)
        }
        Err(ReadError::InvalidReceipt) => v4_problem_with_code(
            method,
            StatusCode::BAD_GATEWAY,
            "trading_market_history_integrity",
            "Retained trading market history is invalid",
            path,
            request_id,
        ),
    })
}

async fn read_query(query: Option<&str>) -> Option<(String, String, String)> {
    let mut code = None;
    let mut start = None;
    let mut end = None;
    let mut days = None;
    for (name, value) in url::form_urlencoded::parse(query?.as_bytes()) {
        let field = match name.as_ref() {
            "code" => &mut code,
            "start_date" => &mut start,
            "end_date" => &mut end,
            "days" => &mut days,
            _ => return None,
        };
        if field.replace(value.into_owned()).is_some() {
            return None;
        }
    }
    let code = code?.trim().to_owned();
    match (start, end, days) {
        (Some(start), Some(end), None) => Some((code, start, end)),
        (None, None, days) => {
            let days = match days {
                Some(raw) => raw.parse::<i64>().ok().filter(|days| *days >= 0)?,
                None => DEFAULT_HISTORY_DAYS,
            };
            let distance = days.checked_mul(SECONDS_PER_DAY)?;
            let (start, end) = crate::spawn_blocking(move || {
                let seconds = now_millis().div_euclid(1000);
                let local = seconds.checked_add(local_utc_offset_seconds(seconds))?;
                let start = local.checked_sub(distance)?;
                let date = |seconds| {
                    format_utc_iso8601(seconds)
                        .split_once('T')
                        .map(|(date, _)| date.to_owned())
                };
                Some((date(start)?, date(local)?))
            })
            .await
            .ok()??;
            Some((code, start, end))
        }
        _ => None,
    }
}

pub(super) async fn read_market_archive<'a>(
    routes: &NativeRoutes,
    owner: u64,
    mut scan: ArchiveScan<'a>,
) -> Result<BTreeMap<&'a str, Vec<ArchiveBar>>, ReadError> {
    while let Some(query) = scan.query(owner) {
        let response = match routes.query(TRADING_LIST, query).await {
            Err(error)
                if error.code == PLUGIN_INCOMPATIBLE
                    && manifest_is_missing(routes, owner).await? =>
            {
                return Ok(BTreeMap::new())
            }
            result => result?,
        };
        scan.accept(&response).ok_or(ReadError::InvalidReceipt)?;
    }
    scan.finish().ok_or(ReadError::InvalidReceipt)
}
