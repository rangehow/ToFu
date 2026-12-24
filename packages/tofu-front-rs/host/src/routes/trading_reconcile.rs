//! Target Portfolio vs Actual Holdings real-time reconciliation & adoption routes
//! (`plugins/tofu-trading/docs/REDESIGN.md` §2).
//!
//! Endpoints (owner-scoped under `require_trading_owner`):
//! - `GET` / `HEAD` `/api/v4/trading/reconcile/plan`
//! - `GET` / `HEAD` `/api/v4/trading/reconcile/target`
//! - `POST` `/api/v4/trading/reconcile/target`
//! - `POST` `/api/v4/trading/reconcile/target/{symbol}/approve`
//! - `DELETE` `/api/v4/trading/reconcile/target/{symbol}`
//! - `POST` `/api/v4/trading/reconcile/action/{plan_date}/{symbol}/status`
//! - `GET` / `HEAD` `/api/v4/trading/reconcile/adoption`

use super::trading::{
    manifest_is_missing, register_trading_manifest, require_trading_owner, retained_row, ReadError,
    PLUGIN_INCOMPATIBLE,
};
use super::trading_cash::{read_cash, CashSnapshot};
use super::trading_holdings::read_holdings;
use super::{
    local_now, now_millis, parse_json_body, percent_decode_segment, v4_bad_request,
    v4_json_response, v4_not_found, v4_problem_with_code, v4_storage_problem, NativeRoutes,
};
use crate::{auth::AuthContext, BoxBody};
use http::{HeaderMap, Method, Response, StatusCode};
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use tofu_bytes_util::sha256_hex;
use tofu_contracts::trading_reconcile::{
    compute_adoption_summary, compute_reconcile_plan, compute_slippage_bps, validate_target_weight,
    ActionRecord, ActualPosition, ReconcilePolicy, TargetAllocation,
};
use tofu_storage_client::contract::{trading_row_key, TRADING_GET, TRADING_PUT};

const CONFIG_TABLE: &str = "trading_user_config";
const TARGETS_CONFIG_KEY: &str = "reconcile_targets";
const ACTIONS_CONFIG_KEY: &str = "reconcile_actions";

const PREFIX: &str = "/api/v4/trading/reconcile/";
const PLAN_PATH: &str = "/api/v4/trading/reconcile/plan";
const TARGET_PATH: &str = "/api/v4/trading/reconcile/target";
const TARGET_PREFIX: &str = "/api/v4/trading/reconcile/target/";
const ACTION_PREFIX: &str = "/api/v4/trading/reconcile/action/";
const ADOPTION_PATH: &str = "/api/v4/trading/reconcile/adoption";

const TARGET_FIELDS: &[&str] = &[
    "symbol",
    "asset_name",
    "target_weight",
    "rationale",
    "approved",
    "proposed_by",
];

const ACTION_STATUS_FIELDS: &[&str] = &[
    "status",
    "side",
    "advised_price",
    "advised_shares",
    "advised_amount",
    "actual_price",
    "actual_shares",
    "note",
];

enum ReconcileRoute {
    Plan,
    ListTargets,
    UpsertTarget,
    ApproveTarget(String),
    DeleteTarget(String),
    RecordActionStatus(String, String),
    Adoption,
}

fn match_route(method: &Method, path: &str) -> Option<ReconcileRoute> {
    if !path.starts_with(PREFIX) {
        return None;
    }
    if path == PLAN_PATH {
        return matches!(*method, Method::GET | Method::HEAD).then_some(ReconcileRoute::Plan);
    }
    if path == TARGET_PATH {
        return match *method {
            Method::GET | Method::HEAD => Some(ReconcileRoute::ListTargets),
            Method::POST => Some(ReconcileRoute::UpsertTarget),
            _ => None,
        };
    }
    if path == ADOPTION_PATH {
        return matches!(*method, Method::GET | Method::HEAD).then_some(ReconcileRoute::Adoption);
    }
    if let Some(rest) = path.strip_prefix(TARGET_PREFIX) {
        if let Some(raw_sym) = rest.strip_suffix("/approve") {
            if !raw_sym.is_empty() && !raw_sym.contains('/') && *method == Method::POST {
                let sym = percent_decode_segment(raw_sym)?;
                return Some(ReconcileRoute::ApproveTarget(sym));
            }
            return None;
        }
        if !rest.is_empty() && !rest.contains('/') && *method == Method::DELETE {
            let sym = percent_decode_segment(rest)?;
            return Some(ReconcileRoute::DeleteTarget(sym));
        }
        return None;
    }
    if let Some(rest) = path.strip_prefix(ACTION_PREFIX) {
        if let Some(inner) = rest.strip_suffix("/status") {
            let (raw_date, raw_sym) = inner.split_once('/')?;
            if !raw_date.is_empty()
                && !raw_sym.is_empty()
                && !raw_sym.contains('/')
                && *method == Method::POST
            {
                let date = percent_decode_segment(raw_date)?;
                let sym = percent_decode_segment(raw_sym)?;
                return Some(ReconcileRoute::RecordActionStatus(date, sym));
            }
        }
    }
    None
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    matches!(
        match_route(method, path),
        Some(
            ReconcileRoute::UpsertTarget
                | ReconcileRoute::ApproveTarget(_)
                | ReconcileRoute::DeleteTarget(_)
                | ReconcileRoute::RecordActionStatus(_, _)
        )
    )
}

fn config_row_key(owner: u64, config_key: &str) -> Result<String, ReadError> {
    trading_row_key(owner, CONFIG_TABLE, &[json!(owner), json!(config_key)])
        .ok_or(ReadError::InvalidReceipt)
}

fn reconcile_read_error_response(
    method: &Method,
    error: ReadError,
    path: &str,
    request_id: &str,
) -> Response<BoxBody> {
    match error {
        ReadError::Storage(err) => v4_storage_problem(method, &err, path, request_id, true),
        ReadError::InvalidReceipt => v4_problem_with_code(
            method,
            StatusCode::BAD_GATEWAY,
            "trading_reconcile_integrity",
            "Retained trading reconciliation state or its write receipt is invalid",
            path,
            request_id,
        ),
    }
}

async fn read_config_map<T: DeserializeOwned>(
    routes: &NativeRoutes,
    owner: u64,
    config_key: &str,
) -> Result<(BTreeMap<String, T>, u64), ReadError> {
    let key = config_row_key(owner, config_key)?;
    let receipt = match routes
        .query(
            TRADING_GET,
            Map::from_iter([("key".into(), json!(key)), ("user_id".into(), json!(owner))]),
        )
        .await
    {
        Err(error)
            if error.code == PLUGIN_INCOMPATIBLE && manifest_is_missing(routes, owner).await? =>
        {
            return Ok((BTreeMap::new(), 0));
        }
        result => result?,
    };
    if receipt.is_null() {
        return Ok((BTreeMap::new(), 0));
    }
    let row = retained_row(&receipt, owner, CONFIG_TABLE, &key).ok_or(ReadError::InvalidReceipt)?;
    if row["user_id"].as_u64() != Some(owner) || row["key"] != config_key {
        return Err(ReadError::InvalidReceipt);
    }
    let version = receipt["version"]
        .as_u64()
        .ok_or(ReadError::InvalidReceipt)?;
    let map = match &row["value"] {
        Value::Null => BTreeMap::new(),
        other => serde_json::from_value::<BTreeMap<String, T>>(other.clone())
            .map_err(|_| ReadError::InvalidReceipt)?,
    };
    Ok((map, version))
}

async fn write_config_map<T: Serialize>(
    routes: &NativeRoutes,
    owner: u64,
    config_key: &str,
    map: &BTreeMap<String, T>,
    expected_version: u64,
) -> Result<u64, ReadError> {
    let key = config_row_key(owner, config_key)?;
    let committed_version = expected_version
        .checked_add(1)
        .ok_or(ReadError::InvalidReceipt)?;
    let value = serde_json::to_value(map).map_err(|_| ReadError::InvalidReceipt)?;
    let payload = json!({
        "user_id": owner,
        "expected_version": expected_version,
        "document": {
            "key": key,
            "logical_table": CONFIG_TABLE,
            "owner_user_id": owner,
            "row": {
                "user_id": owner,
                "key": config_key,
                "value": value,
            },
            "source": "runtime",
            "schema_version": 1,
        },
    });
    let id_bytes = serde_json::to_vec(&payload).map_err(|_| ReadError::InvalidReceipt)?;
    let cmd_id = format!("trading-{config_key}:{}", sha256_hex(&id_bytes));
    let payload_map = payload
        .as_object()
        .cloned()
        .ok_or(ReadError::InvalidReceipt)?;
    let receipt = match routes
        .command(TRADING_PUT, payload_map.clone(), Some(cmd_id.clone()))
        .await
    {
        Err(error)
            if error.code == PLUGIN_INCOMPATIBLE && manifest_is_missing(routes, owner).await? =>
        {
            register_trading_manifest(routes, owner).await?;
            routes
                .command(TRADING_PUT, payload_map, Some(cmd_id))
                .await?
        }
        result => result?,
    };
    if receipt["key"] != key || receipt["version"].as_u64() != Some(committed_version) {
        return Err(ReadError::InvalidReceipt);
    }
    Ok(committed_version)
}

fn sorted_targets(map: &BTreeMap<String, TargetAllocation>) -> Vec<TargetAllocation> {
    let mut out: Vec<TargetAllocation> = map.values().cloned().collect();
    out.sort_by(|a, b| {
        b.approved
            .cmp(&a.approved)
            .then_with(|| {
                b.target_weight
                    .partial_cmp(&a.target_weight)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| a.symbol.cmp(&b.symbol))
    });
    out
}

async fn load_targets(
    routes: &NativeRoutes,
    owner: u64,
) -> Result<(BTreeMap<String, TargetAllocation>, u64), ReadError> {
    read_config_map(routes, owner, TARGETS_CONFIG_KEY).await
}

async fn load_actions(
    routes: &NativeRoutes,
    owner: u64,
) -> Result<(BTreeMap<String, ActionRecord>, u64), ReadError> {
    read_config_map(routes, owner, ACTIONS_CONFIG_KEY).await
}

fn normalize_symbol(raw: &str) -> Option<String> {
    let sym = raw.trim().to_ascii_uppercase();
    if sym.is_empty()
        || sym.len() > 32
        || !sym
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    {
        return None;
    }
    Some(sym)
}

fn today_iso() -> String {
    let dt = local_now();
    format!("{:04}-{:02}-{:02}", dt.year, dt.month, dt.day)
}

fn action_entry_key(plan_date: &str, symbol: &str) -> String {
    format!("{plan_date}:{symbol}")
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
    let route = match_route(method, path)?;
    let owner = match require_trading_owner(routes, principal, method, path, request_id) {
        Ok(o) => o,
        Err(resp) => return Some(resp),
    };
    Some(match route {
        ReconcileRoute::Plan => handle_plan(routes, owner, method, path, request_id).await,
        ReconcileRoute::ListTargets => {
            handle_list_targets(routes, owner, method, path, request_id).await
        }
        ReconcileRoute::UpsertTarget => {
            handle_upsert_target(routes, owner, method, path, headers, body, request_id).await
        }
        ReconcileRoute::ApproveTarget(sym) => {
            handle_approve_target(routes, owner, &sym, method, path, request_id).await
        }
        ReconcileRoute::DeleteTarget(sym) => {
            handle_delete_target(routes, owner, &sym, method, path, request_id).await
        }
        ReconcileRoute::RecordActionStatus(plan_date, sym) => {
            handle_record_action_status(
                routes, owner, &plan_date, &sym, method, path, headers, body, request_id,
            )
            .await
        }
        ReconcileRoute::Adoption => handle_adoption(routes, owner, method, path, request_id).await,
    })
}

async fn handle_plan(
    routes: &NativeRoutes,
    owner: u64,
    method: &Method,
    path: &str,
    request_id: &str,
) -> Response<BoxBody> {
    let portfolio = match tokio::try_join!(read_holdings(routes, owner), read_cash(routes, owner)) {
        Err(ReadError::Storage(error)) if error.code == PLUGIN_INCOMPATIBLE => {
            match manifest_is_missing(routes, owner).await {
                Ok(true) => Ok((Vec::new(), CashSnapshot::empty())),
                Ok(false) => Err(ReadError::Storage(error)),
                Err(probe_err) => Err(ReadError::Storage(probe_err)),
            }
        }
        result => result,
    };
    let (holdings, cash) = match portfolio {
        Ok(pair) => pair,
        Err(ReadError::Storage(err)) => {
            return v4_storage_problem(method, &err, path, request_id, true);
        }
        Err(ReadError::InvalidReceipt) => {
            return v4_problem_with_code(
                method,
                StatusCode::BAD_GATEWAY,
                "trading_holdings_integrity",
                "Retained trading holdings or cash is invalid",
                path,
                request_id,
            );
        }
    };
    let (targets_res, actions_res) =
        tokio::join!(load_targets(routes, owner), load_actions(routes, owner));
    let targets = match targets_res {
        Ok((map, _)) => sorted_targets(&map),
        Err(err) => return reconcile_read_error_response(method, err, path, request_id),
    };
    let actions: Vec<ActionRecord> = match actions_res {
        Ok((map, _)) => map.into_values().collect(),
        Err(err) => return reconcile_read_error_response(method, err, path, request_id),
    };

    let plan_date = today_iso();
    let completed_today: BTreeSet<String> = actions
        .iter()
        .filter(|a| a.plan_date == plan_date && matches!(a.status.as_str(), "done" | "skipped"))
        .map(|a| a.symbol.clone())
        .collect();
    let recorded_today: Vec<&ActionRecord> = actions
        .iter()
        .filter(|a| a.plan_date == plan_date)
        .collect();

    let positions: Vec<ActualPosition> = holdings
        .iter()
        .map(|h| ActualPosition {
            symbol: h.symbol.trim().to_ascii_uppercase(),
            asset_name: h.asset_name.clone(),
            shares: h.shares.as_f64().unwrap_or(0.0),
            price: h.buy_price.as_f64().unwrap_or(0.0),
            in_flight_shares: 0.0,
            lot_size: None,
        })
        .collect();

    let plan = compute_reconcile_plan(
        &plan_date,
        cash.amount.as_f64().unwrap_or(0.0),
        &positions,
        &targets,
        &completed_today,
        ReconcilePolicy::default(),
        true,
        "recorded_cost_or_prior_close",
        "估算（基于已登记持仓净值/成本价），非盘中实时报价；实际成交后请填写成交价与份数以追踪滑点。",
    );

    let mut payload = serde_json::to_value(&plan).unwrap_or_else(|_| json!({}));
    if let Value::Object(ref mut map) = payload {
        map.insert("recorded_today".into(), json!(recorded_today));
    }
    v4_json_response(method, StatusCode::OK, &payload, request_id)
}

async fn handle_list_targets(
    routes: &NativeRoutes,
    owner: u64,
    method: &Method,
    path: &str,
    request_id: &str,
) -> Response<BoxBody> {
    let (map, _) = match load_targets(routes, owner).await {
        Ok(pair) => pair,
        Err(err) => return reconcile_read_error_response(method, err, path, request_id),
    };
    let targets = sorted_targets(&map);
    let approved_weight_sum: f64 = (targets
        .iter()
        .filter(|t| t.approved)
        .map(|t| t.target_weight)
        .sum::<f64>()
        * 100.0)
        .round()
        / 100.0;
    let implied_cash_weight = ((100.0 - approved_weight_sum).max(0.0) * 100.0).round() / 100.0;
    let pending_count = targets.iter().filter(|t| !t.approved).count();
    v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "targets": targets,
            "approved_weight_sum": approved_weight_sum,
            "implied_cash_weight": implied_cash_weight,
            "pending_count": pending_count,
        }),
        request_id,
    )
}

async fn handle_upsert_target(
    routes: &NativeRoutes,
    owner: u64,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    request_id: &str,
) -> Response<BoxBody> {
    let parsed = match parse_json_body(body, headers, true, true, Some(TARGET_FIELDS)) {
        Ok(m) => m,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let Some(symbol) = parsed
        .get("symbol")
        .and_then(Value::as_str)
        .and_then(normalize_symbol)
    else {
        return v4_bad_request(
            method,
            "symbol is required (1-32 alphanumeric/dot/dash chars).",
            path,
            request_id,
        );
    };
    let raw_weight = parsed
        .get("target_weight")
        .and_then(Value::as_f64)
        .unwrap_or(f64::NAN);
    let target_weight = match validate_target_weight(raw_weight) {
        Ok(w) => w,
        Err(msg) => return v4_bad_request(method, msg, path, request_id),
    };
    let asset_name = parsed
        .get("asset_name")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let rationale = parsed
        .get("rationale")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let approved = parsed
        .get("approved")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let proposed_by = parsed
        .get("proposed_by")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(if approved { "owner" } else { "ai" })
        .to_owned();

    let (mut all, version) = match load_targets(routes, owner).await {
        Ok(pair) => pair,
        Err(err) => return reconcile_read_error_response(method, err, path, request_id),
    };
    if approved {
        let other_approved: f64 = all
            .values()
            .filter(|t| t.approved && t.symbol != symbol)
            .map(|t| t.target_weight)
            .sum();
        if other_approved + target_weight > 100.001 {
            return v4_bad_request(
                method,
                &format!(
                    "Approved target weights would total {:.1}%, exceeding 100%.",
                    other_approved + target_weight
                ),
                path,
                request_id,
            );
        }
    }
    let now = now_millis();
    let record = TargetAllocation {
        symbol: symbol.clone(),
        asset_name,
        target_weight,
        rationale,
        approved,
        proposed_by,
        updated_at: now,
        approved_at: approved.then_some(now),
    };
    all.insert(symbol, record.clone());
    if let Err(err) = write_config_map(routes, owner, TARGETS_CONFIG_KEY, &all, version).await {
        return reconcile_read_error_response(method, err, path, request_id);
    }
    v4_json_response(
        method,
        StatusCode::OK,
        &json!({ "target": record }),
        request_id,
    )
}

async fn handle_approve_target(
    routes: &NativeRoutes,
    owner: u64,
    raw_symbol: &str,
    method: &Method,
    path: &str,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(symbol) = normalize_symbol(raw_symbol) else {
        return v4_bad_request(method, "Invalid target symbol.", path, request_id);
    };
    let (mut all, version) = match load_targets(routes, owner).await {
        Ok(pair) => pair,
        Err(err) => return reconcile_read_error_response(method, err, path, request_id),
    };
    let Some(mut target) = all.get(&symbol).cloned() else {
        return v4_not_found(method, "Target allocation not found.", path, request_id);
    };
    let other_approved: f64 = all
        .values()
        .filter(|t| t.approved && t.symbol != symbol)
        .map(|t| t.target_weight)
        .sum();
    if other_approved + target.target_weight > 100.001 {
        return v4_bad_request(
            method,
            &format!(
                "Approving {} ({:.1}%) would raise total approved weight to {:.1}% (> 100%).",
                symbol,
                target.target_weight,
                other_approved + target.target_weight
            ),
            path,
            request_id,
        );
    }
    let now = now_millis();
    target.approved = true;
    target.approved_at = Some(now);
    target.updated_at = now;
    all.insert(symbol, target.clone());
    if let Err(err) = write_config_map(routes, owner, TARGETS_CONFIG_KEY, &all, version).await {
        return reconcile_read_error_response(method, err, path, request_id);
    }
    v4_json_response(
        method,
        StatusCode::OK,
        &json!({ "target": target }),
        request_id,
    )
}

async fn handle_delete_target(
    routes: &NativeRoutes,
    owner: u64,
    raw_symbol: &str,
    method: &Method,
    path: &str,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(symbol) = normalize_symbol(raw_symbol) else {
        return v4_bad_request(method, "Invalid target symbol.", path, request_id);
    };
    let (mut all, version) = match load_targets(routes, owner).await {
        Ok(pair) => pair,
        Err(err) => return reconcile_read_error_response(method, err, path, request_id),
    };
    if all.remove(&symbol).is_none() {
        return v4_not_found(method, "Target allocation not found.", path, request_id);
    }
    if let Err(err) = write_config_map(routes, owner, TARGETS_CONFIG_KEY, &all, version).await {
        return reconcile_read_error_response(method, err, path, request_id);
    }
    v4_json_response(
        method,
        StatusCode::OK,
        &json!({ "deleted": true, "symbol": symbol }),
        request_id,
    )
}

#[allow(clippy::too_many_arguments)]
async fn handle_record_action_status(
    routes: &NativeRoutes,
    owner: u64,
    plan_date: &str,
    raw_symbol: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    request_id: &str,
) -> Response<BoxBody> {
    let plan_date = plan_date.trim();
    if plan_date.len() != 10 || !plan_date.bytes().all(|b| b.is_ascii_digit() || b == b'-') {
        return v4_bad_request(method, "plan_date must be YYYY-MM-DD.", path, request_id);
    }
    let Some(symbol) = normalize_symbol(raw_symbol) else {
        return v4_bad_request(method, "Invalid symbol.", path, request_id);
    };
    let parsed = match parse_json_body(body, headers, true, true, Some(ACTION_STATUS_FIELDS)) {
        Ok(m) => m,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let status = parsed
        .get("status")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if !matches!(status, "done" | "skipped" | "expired" | "pending") {
        return v4_bad_request(
            method,
            "status must be 'done', 'skipped', 'expired', or 'pending'.",
            path,
            request_id,
        );
    }
    let side = parsed
        .get("side")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let advised_price = parsed
        .get("advised_price")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v >= 0.0)
        .unwrap_or(0.0);
    let advised_shares = parsed
        .get("advised_shares")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v >= 0.0)
        .unwrap_or(0.0);
    let advised_amount = parsed
        .get("advised_amount")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v >= 0.0)
        .unwrap_or_else(|| (advised_price * advised_shares * 100.0).round() / 100.0);
    let actual_price = parsed
        .get("actual_price")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v > 0.0);
    let actual_shares = parsed
        .get("actual_shares")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v > 0.0);
    let note = parsed
        .get("note")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();

    let slippage_bps = if status == "done" {
        actual_price.and_then(|px| compute_slippage_bps(&side, advised_price, px))
    } else {
        None
    };

    let (mut actions_map, version) = match load_actions(routes, owner).await {
        Ok(pair) => pair,
        Err(err) => return reconcile_read_error_response(method, err, path, request_id),
    };
    let now = now_millis();
    let record = ActionRecord {
        plan_date: plan_date.to_owned(),
        symbol: symbol.clone(),
        side,
        status: status.to_owned(),
        advised_price,
        advised_shares,
        advised_amount,
        actual_price,
        actual_shares,
        slippage_bps,
        acted_at: now,
        note,
    };
    actions_map.insert(action_entry_key(plan_date, &symbol), record.clone());
    if let Err(err) =
        write_config_map(routes, owner, ACTIONS_CONFIG_KEY, &actions_map, version).await
    {
        return reconcile_read_error_response(method, err, path, request_id);
    }
    let all_actions: Vec<ActionRecord> = actions_map.into_values().collect();
    let adoption = compute_adoption_summary(&all_actions);
    v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "action": record,
            "adoption": adoption,
        }),
        request_id,
    )
}

async fn handle_adoption(
    routes: &NativeRoutes,
    owner: u64,
    method: &Method,
    path: &str,
    request_id: &str,
) -> Response<BoxBody> {
    let (actions_map, _) = match load_actions(routes, owner).await {
        Ok(pair) => pair,
        Err(err) => return reconcile_read_error_response(method, err, path, request_id),
    };
    let actions: Vec<ActionRecord> = actions_map.into_values().collect();
    let summary = compute_adoption_summary(&actions);
    v4_json_response(
        method,
        StatusCode::OK,
        &serde_json::to_value(&summary).unwrap_or_else(|_| json!({})),
        request_id,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_matcher_claims_all_trading_reconcile_endpoints() {
        assert!(matches!(
            match_route(&Method::GET, "/api/v4/trading/reconcile/plan"),
            Some(ReconcileRoute::Plan)
        ));
        assert!(matches!(
            match_route(&Method::GET, "/api/v4/trading/reconcile/target"),
            Some(ReconcileRoute::ListTargets)
        ));
        assert!(matches!(
            match_route(&Method::POST, "/api/v4/trading/reconcile/target"),
            Some(ReconcileRoute::UpsertTarget)
        ));
        assert!(matches!(
            match_route(&Method::POST, "/api/v4/trading/reconcile/target/510300/approve"),
            Some(ReconcileRoute::ApproveTarget(s)) if s == "510300"
        ));
        assert!(matches!(
            match_route(&Method::DELETE, "/api/v4/trading/reconcile/target/510300"),
            Some(ReconcileRoute::DeleteTarget(s)) if s == "510300"
        ));
        assert!(matches!(
            match_route(
                &Method::POST,
                "/api/v4/trading/reconcile/action/2026-12-15/510300/status"
            ),
            Some(ReconcileRoute::RecordActionStatus(d, s)) if d == "2026-12-15" && s == "510300"
        ));
        assert!(matches!(
            match_route(&Method::GET, "/api/v4/trading/reconcile/adoption"),
            Some(ReconcileRoute::Adoption)
        ));
        assert!(claims_mutation(
            &Method::POST,
            "/api/v4/trading/reconcile/target"
        ));
        assert!(claims_mutation(
            &Method::POST,
            "/api/v4/trading/reconcile/action/2026-12-15/510300/status"
        ));
        assert!(!claims_mutation(
            &Method::GET,
            "/api/v4/trading/reconcile/plan"
        ));
    }
}
