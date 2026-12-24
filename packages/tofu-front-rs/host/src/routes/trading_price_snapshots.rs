//! Acquire reusable, owner-bound price snapshots for scripted historical replay.
//!
//! Plans and series are immutable. Each series and its progress receipt publish
//! atomically through the trading manifest on the selected authority.

use super::trading::{
    manifest_is_missing, register_trading_manifest, require_trading_owner, retained_row, ReadError,
    PLUGIN_INCOMPATIBLE,
};
use super::trading_replay_jobs::{
    provider_snapshot::{qualified_symbol, valid_selection, ListedPrices, PriceSeries},
    JobError,
};
use super::{
    parse_json_body, percent_decode_segment, v4_bad_request, v4_json_response, v4_not_found,
    v4_problem_with_code, v4_storage_problem, NativeRoutes,
};
use crate::{auth::AuthContext, BoxBody};
use http::{HeaderMap, Method, Response, StatusCode};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tofu_api_contracts::generated_api_v1::{
    TradingPriceSnapshotAssetProgress as AssetProgress, TradingPriceSnapshotProgress as Progress,
    TradingPriceSnapshotProgressStatus as Status, TradingPriceSnapshotRequest as Plan,
};
use tofu_storage_client::contract::{
    canonical_trading_run_id, trading_row_key, TRADING_BATCH, TRADING_GET,
};
use tokio::task::JoinSet;

pub(super) const PRICE_SNAPSHOT_ID: &str = "price_snapshot_id";
const ACQUIRE: &str = "/api/v4/trading/sim/fetch-data";
const PROGRESS: &str = "/api/v4/trading/sim/fetch-progress/";
const PLANS: &str = "trading_price_snapshots";
const SERIES: &str = "trading_price_snapshot_series";
const RECEIPTS: &str = "trading_price_snapshot_receipts";

pub(super) fn claims_mutation(method: &Method, path: &str) -> bool {
    *method == Method::POST && path == ACQUIRE
}

#[inline(never)]
pub(super) fn handle<'a>(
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
    let acquire = claims_mutation(method, path);
    let inspect = matches!(*method, Method::GET | Method::HEAD)
        .then(|| path.strip_prefix(PROGRESS))
        .flatten()
        .filter(|id| !id.is_empty() && !id.contains('/'));
    if !acquire && inspect.is_none() {
        return None;
    }
    let owner = match require_trading_owner(routes, principal, method, path, request_id) {
        Ok(owner) => owner,
        Err(response) => return Some(response),
    };
    let result = if let Some(raw) = inspect {
        let Some(id) = percent_decode_segment(raw).and_then(|id| canonical_trading_run_id(&id))
        else {
            return Some(v4_bad_request(
                method,
                "Invalid price snapshot ID",
                path,
                request_id,
            ));
        };
        inspect_progress(routes, owner, &id).await
    } else {
        let plan = parse_json_body(body, headers, false, true, None)
            .ok()
            .and_then(|row| serde_json::from_value::<Plan>(Value::Object(row)).ok())
            .and_then(|mut plan| {
                plan.snapshot_id = canonical_trading_run_id(&plan.snapshot_id)?;
                Some(plan)
            })
            .filter(valid_plan);
        let Some(plan) = plan else {
            return Some(v4_bad_request(
                method,
                "Invalid price snapshot selection",
                path,
                request_id,
            ));
        };
        acquire_snapshot(routes, owner, &plan).await
    };
    Some(match result {
        Ok(progress) => v4_json_response(method, StatusCode::OK, &json!(progress), request_id),
        Err(JobError::NotFound) => {
            v4_not_found(method, "Price snapshot not found", path, request_id)
        }
        Err(JobError::Storage(error)) => v4_storage_problem(method, &error, path, request_id, true),
        Err(JobError::Conflict) => v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "trading_price_snapshot_inputs_changed",
            "This price snapshot ID already has a different selection",
            path,
            request_id,
        ),
        Err(error) => error
            .provider_problem(method, path, request_id)
            .unwrap_or_else(|| {
                v4_problem_with_code(
                    method,
                    StatusCode::BAD_GATEWAY,
                    "trading_price_snapshot_integrity",
                    "The storage authority returned an invalid price snapshot",
                    path,
                    request_id,
                )
            }),
    })
}

fn valid_plan(plan: &Plan) -> bool {
    canonical_trading_run_id(&plan.snapshot_id).as_deref() == Some(&plan.snapshot_id)
        && valid_selection(&plan.assets, &plan.start_date, &plan.end_date)
}

pub(super) async fn for_replay(
    routes: &NativeRoutes,
    owner: u64,
    scenario: &Value,
) -> Result<Vec<PriceSeries>, JobError> {
    let id = scenario[PRICE_SNAPSHOT_ID]
        .as_str()
        .ok_or(JobError::Integrity)?;
    let plan = stored_plan(routes, owner, id)
        .await?
        .ok_or(JobError::SnapshotNotFound)?;
    if scenario["config"]["start_date"] != plan.start_date
        || scenario["config"]["end_date"] != plan.end_date
    {
        return Err(JobError::SnapshotDates);
    }
    let progress = progress(routes, owner, &plan).await?;
    if progress.status != Status::Ready {
        return Err(JobError::SnapshotNotReady);
    }
    let mut prices = Vec::with_capacity(progress.assets.len());
    for asset in progress.assets {
        let primary = [json!(id), json!(asset.symbol)];
        let row = get_row(routes, owner, SERIES, &primary)
            .await?
            .ok_or(JobError::Integrity)?;
        let series = PriceSeries::deserialize(&row["series"]).map_err(|_| JobError::Integrity)?;
        if row["snapshot_id"] != id
            || row["symbol"] != asset.symbol
            || asset.bar_count != i64::try_from(series.bars.len()).ok()
            || !series.validates(&asset.symbol, &plan.start_date, &plan.end_date)
        {
            return Err(JobError::Integrity);
        }
        prices.push(series);
    }
    Ok(prices)
}

async fn inspect_progress(
    routes: &NativeRoutes,
    owner: u64,
    id: &str,
) -> Result<Progress, JobError> {
    let plan = stored_plan(routes, owner, id)
        .await?
        .ok_or(JobError::NotFound)?;
    progress(routes, owner, &plan).await
}

async fn acquire_snapshot(
    routes: &NativeRoutes,
    owner: u64,
    plan: &Plan,
) -> Result<Progress, JobError> {
    let existing = if let Some(existing) = stored_plan(routes, owner, &plan.snapshot_id).await? {
        existing
    } else {
        let mutation = insert(owner, PLANS, &[json!(plan.snapshot_id)], json!(plan))?;
        if let Err(error) = publish(routes, owner, vec![mutation]).await {
            stored_plan(routes, owner, &plan.snapshot_id)
                .await?
                .ok_or(error)?
        } else {
            plan.clone()
        }
    };
    if existing != *plan {
        return Err(JobError::Conflict);
    }
    let mut view = progress(routes, owner, plan).await?;
    if view.status == Status::Ready {
        return Ok(view);
    }
    let source = ListedPrices::bound(routes)?;
    let mut pending = JoinSet::new();
    for (index, (asset, receipt)) in plan.assets.iter().zip(&view.assets).enumerate() {
        if receipt.bar_count.is_none() {
            let (source, asset) = (source.clone(), asset.clone());
            let (start, end) = (plan.start_date.clone(), plan.end_date.clone());
            pending
                .spawn(async move { (index, source.acquire(owner, &asset, &start, &end).await) });
        }
    }
    let mut first_error = None;
    while let Some(result) = pending.join_next().await {
        let (index, result) = result.map_err(|_| JobError::ProviderUnavailable)?;
        let receipt = &mut view.assets[index];
        let settled = match result {
            Ok(series) => save_series(routes, owner, &plan.snapshot_id, series).await,
            Err(error) => match count(routes, owner, &plan.snapshot_id, &receipt.symbol).await? {
                Some(settled) => Ok(settled),
                None => Err(error),
            },
        };
        match settled {
            Ok(bar_count) => receipt.bar_count = Some(bar_count),
            Err(error)
                if first_error
                    .as_ref()
                    .is_none_or(|(earlier, _)| index < *earlier) =>
            {
                first_error = Some((index, error));
            }
            Err(_) => {}
        }
    }
    if let Some((_, error)) = first_error {
        return Err(error);
    }
    view.status = Status::Ready;
    Ok(view)
}

async fn stored_plan(
    routes: &NativeRoutes,
    owner: u64,
    id: &str,
) -> Result<Option<Plan>, JobError> {
    let row = match get_row(routes, owner, PLANS, &[json!(id)]).await {
        Err(JobError::Storage(error))
            if error.code == PLUGIN_INCOMPATIBLE && manifest_is_missing(routes, owner).await? =>
        {
            return Ok(None);
        }
        result => result?,
    };
    row.map(|row| {
        serde_json::from_value::<Plan>(row)
            .ok()
            .filter(|plan| plan.snapshot_id == id && valid_plan(plan))
            .ok_or(JobError::Integrity)
    })
    .transpose()
}

async fn progress(routes: &NativeRoutes, owner: u64, plan: &Plan) -> Result<Progress, JobError> {
    let lookups = plan
        .assets
        .iter()
        .map(|asset| {
            let symbol = qualified_symbol(asset).ok_or(JobError::Integrity)?;
            let key = trading_row_key(owner, RECEIPTS, &[json!(plan.snapshot_id), json!(symbol)])
                .ok_or(JobError::Integrity)?;
            Ok((symbol, key))
        })
        .collect::<Result<Vec<_>, JobError>>()?;
    let receipts = routes
        .query_many(
            TRADING_GET,
            lookups
                .iter()
                .map(|(_, key)| selector(owner, key))
                .collect(),
        )
        .await?;
    if receipts.len() != lookups.len() {
        return Err(JobError::Integrity);
    }
    let assets = receipts
        .iter()
        .zip(lookups)
        .map(|(receipt, (symbol, key))| {
            let row = verify_row(receipt, owner, RECEIPTS, &key)?;
            let bar_count = bar_count(row, &plan.snapshot_id, &symbol)?;
            Ok(AssetProgress { symbol, bar_count })
        })
        .collect::<Result<Vec<_>, JobError>>()?;
    let status = if assets.iter().all(|asset| asset.bar_count.is_some()) {
        Status::Ready
    } else {
        Status::Pending
    };
    Ok(Progress {
        snapshot_id: plan.snapshot_id.clone(),
        start_date: plan.start_date.clone(),
        end_date: plan.end_date.clone(),
        status,
        assets,
    })
}

async fn count(
    routes: &NativeRoutes,
    owner: u64,
    id: &str,
    symbol: &str,
) -> Result<Option<i64>, JobError> {
    let row = get_row(routes, owner, RECEIPTS, &[json!(id), json!(symbol)]).await?;
    bar_count(row.as_ref(), id, symbol)
}

fn bar_count(row: Option<&Value>, id: &str, symbol: &str) -> Result<Option<i64>, JobError> {
    row.map(|row| {
        row["bar_count"]
            .as_i64()
            .filter(|count| *count > 0 && row["snapshot_id"] == id && row["symbol"] == symbol)
            .ok_or(JobError::Integrity)
    })
    .transpose()
}

async fn save_series(
    routes: &NativeRoutes,
    owner: u64,
    id: &str,
    series: PriceSeries,
) -> Result<i64, JobError> {
    let symbol = &series.symbol;
    let bar_count = i64::try_from(series.bars.len()).map_err(|_| JobError::Integrity)?;
    let primary = [json!(id), json!(symbol)];
    let data = insert(
        owner,
        SERIES,
        &primary,
        json!({"snapshot_id":id,"symbol":symbol,"series":series}),
    )?;
    let receipt = insert(
        owner,
        RECEIPTS,
        &primary,
        json!({"snapshot_id":id,"symbol":symbol,"bar_count":bar_count}),
    )?;
    match publish(routes, owner, vec![data, receipt]).await {
        Ok(()) => Ok(bar_count),
        Err(error) => count(routes, owner, id, symbol).await?.ok_or(error),
    }
}

async fn get_row(
    routes: &NativeRoutes,
    owner: u64,
    table: &str,
    primary: &[Value],
) -> Result<Option<Value>, JobError> {
    let key = trading_row_key(owner, table, primary).ok_or(JobError::Integrity)?;
    let receipt = routes.query(TRADING_GET, selector(owner, &key)).await?;
    Ok(verify_row(&receipt, owner, table, &key)?.cloned())
}

fn selector(owner: u64, key: &str) -> Map<String, Value> {
    Map::from_iter([("user_id".into(), json!(owner)), ("key".into(), json!(key))])
}

fn verify_row<'a>(
    receipt: &'a Value,
    owner: u64,
    table: &str,
    key: &str,
) -> Result<Option<&'a Value>, JobError> {
    if receipt.is_null() {
        return Ok(None);
    }
    if receipt["version"] != 1 || receipt["document"]["source"] != "runtime" {
        return Err(JobError::Integrity);
    }
    retained_row(receipt, owner, table, key)
        .map(Some)
        .ok_or(JobError::Integrity)
}

fn insert(owner: u64, table: &str, primary: &[Value], row: Value) -> Result<Value, JobError> {
    let key = trading_row_key(owner, table, primary).ok_or(JobError::Integrity)?;
    Ok(json!({"action":"put","expected_version":0,"document":{
        "key":key,"logical_table":table,"owner_user_id":owner,"row":row,
        "source":"runtime","schema_version":1,
    }}))
}

async fn publish(routes: &NativeRoutes, owner: u64, mutations: Vec<Value>) -> Result<(), JobError> {
    let keys: Vec<_> = mutations
        .iter()
        .map(|entry| entry["document"]["key"].clone())
        .collect();
    let payload = Map::from_iter([
        ("user_id".into(), json!(owner)),
        ("mutations".into(), json!(mutations)),
    ]);
    let bytes = serde_json::to_vec(&payload).map_err(|_| JobError::Integrity)?;
    let command_id = format!("trading-prices:{:x}", Sha256::digest(bytes));
    let result = routes
        .command(TRADING_BATCH, payload.clone(), Some(command_id.clone()))
        .await;
    let receipt = match result {
        Err(error)
            if error.code == PLUGIN_INCOMPATIBLE && manifest_is_missing(routes, owner).await? =>
        {
            register_trading_manifest(routes, owner)
                .await
                .map_err(|error| match error {
                    ReadError::Storage(error) => JobError::Storage(error),
                    ReadError::InvalidReceipt => JobError::Integrity,
                })?;
            routes
                .command(TRADING_BATCH, payload, Some(command_id))
                .await?
        }
        other => other?,
    };
    if !receipt["results"].as_array().is_some_and(|results| {
        results.len() == keys.len()
            && results
                .iter()
                .zip(keys)
                .all(|(result, key)| result["key"] == key && result["version"] == 1)
    }) {
        return Err(JobError::Integrity);
    }
    Ok(())
}
