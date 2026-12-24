//! Count retained simulation inputs without exposing intelligence content or
//! contacting market providers. The same price selection powers replay.

use super::trading::{
    manifest_is_missing, require_trading_owner, retained_row, ReadError, PLUGIN_INCOMPATIBLE,
};
use super::trading_nav_history::read_market_archive;
use super::{
    unix_secs_from_civil, v4_bad_request, v4_json_response, v4_problem_with_code,
    v4_storage_problem, CivilDateTime, NativeRoutes,
};
use crate::{auth::AuthContext, BoxBody};
use http::{Method, Response, StatusCode};
use serde_json::{json, Map, Number};
use std::collections::{BTreeMap, BTreeSet};
use tofu_api_contracts::generated_api_v1::{
    TradingCoverageCount, TradingCoverageDates, TradingCoverageIntel, TradingCoveragePrice,
    TradingCoverageReport, TradingCoverageReportSource,
};
use tofu_contracts::trading_market_coverage::{self as coverage, Dataset};
use tofu_storage_client::contract::{trading_coverage_key, trading_list_limit, TRADING_LIST};
use tofu_storage_client::trading_archive::{valid_trading_date, ArchiveScan};

const PATH: &str = "/api/v4/trading/sim/coverage";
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
            "Symbols and an inclusive date range are required",
            path,
            request_id,
        )
    };
    let Some((symbols, start, end)) = read_query(query) else {
        return Some(invalid());
    };
    let Some(scan) = ArchiveScan::for_symbols(symbols.iter().map(String::as_str), &start, &end)
    else {
        return Some(invalid());
    };
    Some(
        match report(routes, owner, &symbols, &start, &end, scan).await {
            Ok(data) => v4_json_response(method, StatusCode::OK, &json!(data), request_id),
            Err(ReadError::Storage(error)) => {
                v4_storage_problem(method, &error, path, request_id, true)
            }
            Err(ReadError::InvalidReceipt) => v4_problem_with_code(
                method,
                StatusCode::BAD_GATEWAY,
                "trading_market_coverage_integrity",
                "Retained simulation coverage data is invalid",
                path,
                request_id,
            ),
        },
    )
}

fn read_query(query: Option<&str>) -> Option<(BTreeSet<String>, String, String)> {
    let mut symbols = None;
    let mut start = None;
    let mut end = None;
    for (key, value) in url::form_urlencoded::parse(query?.as_bytes()) {
        let destination = match key.as_ref() {
            "symbols" => &mut symbols,
            "start_date" => &mut start,
            "end_date" => &mut end,
            _ => return None,
        };
        if destination.replace(value.into_owned()).is_some() {
            return None;
        }
    }
    let codes = symbols?;
    let symbols = codes
        .split(',')
        .map(str::trim)
        .filter(|symbol| !symbol.is_empty())
        .map(str::to_owned)
        .collect();
    Some((symbols, start?, end?))
}

async fn report(
    routes: &NativeRoutes,
    owner: u64,
    symbols: &BTreeSet<String>,
    start: &str,
    end: &str,
    scan: ArchiveScan<'_>,
) -> Result<TradingCoverageReport, ReadError> {
    let mut archive = read_market_archive(routes, owner, scan).await?;
    let prices = symbols
        .iter()
        .map(|symbol| {
            let observations = archive.remove(symbol.as_str()).unwrap_or_default();
            let coverage = TradingCoveragePrice {
                count: observations.len() as i64,
                first: observations.first().map(|bar| bar.date.clone()),
                last: observations.last().map(|bar| bar.date.clone()),
            };
            (symbol.clone(), coverage)
        })
        .collect();
    let indices = grouped_counts(routes, owner, "indices", start, end).await?;
    let macros = grouped_counts(routes, owner, "macro", start, end).await?;
    let intel = coverage::dataset("intel").expect("intel coverage dataset");
    let mut dated_items = 0;
    let mut distinct = BTreeSet::new();
    visit_shared_archive(
        routes,
        owner,
        intel,
        start,
        end,
        json!(true),
        |date, _, _| {
            if !valid_trading_date(date) {
                return Err(ReadError::InvalidReceipt);
            }
            dated_items += 1;
            distinct.insert(date.to_owned());
            Ok(())
        },
    )
    .await?;
    let total_days = (date_seconds(end)? - date_seconds(start)?) / SECONDS_PER_DAY + 1;
    let dates_covered = distinct.len() as i64;
    Ok(TradingCoverageReport {
        source: TradingCoverageReportSource::RetainedArchive,
        date_range: TradingCoverageDates {
            start: start.into(),
            end: end.into(),
        },
        prices,
        indices,
        r#macro: macros,
        intel: TradingCoverageIntel {
            total_items: dated_items,
            dates_covered,
            total_days,
            coverage_pct: rounded(dates_covered as f64 / total_days as f64 * 100.0),
            avg_items_per_day: rounded(dated_items as f64 / dates_covered.max(1) as f64),
        },
    })
}

async fn grouped_counts(
    routes: &NativeRoutes,
    owner: u64,
    name: &str,
    start: &str,
    end: &str,
) -> Result<BTreeMap<String, TradingCoverageCount>, ReadError> {
    let dataset = coverage::dataset(name).expect("grouped coverage dataset");
    let mut counts: BTreeMap<_, _> = dataset
        .groups
        .values()
        .map(|label| (label.clone(), TradingCoverageCount { count: 0 }))
        .collect();
    visit_shared_archive(
        routes,
        owner,
        dataset,
        start,
        end,
        json!(true),
        |_, group, _| {
            if let Some(count) = group
                .and_then(|id| dataset.groups.get(id))
                .and_then(|label| counts.get_mut(label))
            {
                count.count += 1;
            }
            Ok(())
        },
    )
    .await?;
    Ok(counts)
}

pub(super) async fn visit_shared_archive(
    routes: &NativeRoutes,
    actor: u64,
    dataset: &Dataset,
    start: &str,
    end: &str,
    projection: serde_json::Value,
    mut observe: impl FnMut(&str, Option<&str>, &serde_json::Value) -> Result<(), ReadError>,
) -> Result<(), ReadError> {
    let limit = trading_list_limit();
    let prefix = dataset.prefix();
    let mut payload = Map::from_iter([
        (coverage::projection().into(), projection),
        ("user_id".into(), json!(actor)),
        ("limit".into(), json!(limit)),
        ("key_prefix".into(), json!(prefix)),
        (
            "filters".into(),
            json!({"logical_table":dataset.table,"owner_user_id":coverage::owner()}),
        ),
    ]);
    let mut after = String::new();
    loop {
        let result = match routes.query(TRADING_LIST, payload.clone()).await {
            Err(error)
                if error.code == PLUGIN_INCOMPATIBLE
                    && manifest_is_missing(routes, actor).await? =>
            {
                return Ok(());
            }
            result => result?,
        };
        let page = result
            .as_array()
            .filter(|page| page.len() <= limit)
            .ok_or(ReadError::InvalidReceipt)?;
        for receipt in page {
            let id = receipt["document"]["row"]["id"]
                .as_i64()
                .ok_or(ReadError::InvalidReceipt)?;
            let key = trading_coverage_key(dataset, id).ok_or(ReadError::InvalidReceipt)?;
            if !key.starts_with(&prefix) || key <= after {
                return Err(ReadError::InvalidReceipt);
            }
            let row = retained_row(receipt, coverage::owner(), &dataset.table, &key)
                .ok_or(ReadError::InvalidReceipt)?;
            after = key;
            let date = row[&dataset.date_field]
                .as_str()
                .ok_or(ReadError::InvalidReceipt)?;
            if date.is_empty() || !(start..=end).contains(&date) {
                continue;
            }
            let group = dataset
                .group_field
                .as_ref()
                .and_then(|field| row[field].as_str());
            if dataset.group_field.is_some() && group.is_none() {
                return Err(ReadError::InvalidReceipt);
            }
            observe(date, group, row)?;
        }
        if page.len() < limit {
            return Ok(());
        }
        payload.insert("after_key".into(), json!(after));
    }
}

fn date_seconds(date: &str) -> Result<i64, ReadError> {
    if !valid_trading_date(date) {
        return Err(ReadError::InvalidReceipt);
    }
    Ok(unix_secs_from_civil(&CivilDateTime {
        year: date[..4].parse().map_err(|_| ReadError::InvalidReceipt)?,
        month: date[5..7].parse().map_err(|_| ReadError::InvalidReceipt)?,
        day: date[8..].parse().map_err(|_| ReadError::InvalidReceipt)?,
        hour: 0,
        minute: 0,
        second: 0,
        microsecond: 0,
        weekday: 0,
    }))
}

fn rounded(value: f64) -> Number {
    Number::from_f64((value * 10.0).round_ties_even() / 10.0)
        .expect("finite retained coverage ratio")
}
