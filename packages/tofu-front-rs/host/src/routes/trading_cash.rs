//! Owner-scoped portfolio cash. All updates use the retained configuration row.

use super::trading::{
    manifest_is_missing, require_trading_owner, retained_row, ReadError, PLUGIN_INCOMPATIBLE,
};
use super::{
    parse_json_body, v4_bad_request, v4_json_response, v4_problem_with_code, v4_storage_problem,
    NativeRoutes,
};
use crate::{auth::AuthContext, BoxBody};
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Number, Value};
use sha2::{Digest, Sha256};
use tofu_api_contracts::generated_api_v1::TradingCash;
use tofu_storage_client::contract::{
    trading_row_key, trading_storage_manifest, TRADING_GET, TRADING_PUT,
};

const PATH: &str = "/api/v4/trading/cash";
const CONFIG: &str = "trading_user_config";
const CASH: &str = "available_cash";

pub(super) struct CashSnapshot {
    pub amount: Number,
    pub version: u64,
}

impl CashSnapshot {
    pub(super) fn empty() -> Self {
        Self {
            amount: Number::from(0),
            version: 0,
        }
    }
}

pub(super) fn claims_mutation(method: &Method, path: &str) -> bool {
    *method == Method::POST && path == PATH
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
    if path != PATH || !matches!(*method, Method::GET | Method::HEAD | Method::POST) {
        return None;
    }
    let owner = match require_trading_owner(routes, principal, method, path, request_id) {
        Ok(owner) => owner,
        Err(response) => return Some(response),
    };
    let result = if *method == Method::POST {
        let Some((amount, version)) = cash_input(headers, body) else {
            return Some(v4_bad_request(
                method,
                "Invalid cash amount or row version",
                path,
                request_id,
            ));
        };
        update_cash(routes, owner, amount, version).await
    } else {
        read_cash_if_configured(routes, owner).await
    };
    Some(match result {
        Ok(cash) => v4_json_response(
            method,
            StatusCode::OK,
            &json!(TradingCash {
                cash: cash.amount,
                version: cash.version.to_string()
            }),
            request_id,
        ),
        Err(ReadError::Storage(error)) => {
            v4_storage_problem(method, &error, path, request_id, true)
        }
        Err(ReadError::InvalidReceipt) => v4_problem_with_code(
            method,
            StatusCode::BAD_GATEWAY,
            "trading_cash_integrity",
            "Retained trading cash or its write receipt is invalid",
            path,
            request_id,
        ),
    })
}

fn cash_number(raw: &Value) -> Option<Number> {
    raw.as_number()
        .cloned()
        .or_else(|| Number::from_f64(raw.as_str()?.trim().parse::<f64>().ok()?))
}

fn cash_input(headers: &HeaderMap, body: &[u8]) -> Option<(Number, Option<u64>)> {
    let payload = parse_json_body(
        body,
        headers,
        false,
        true,
        Some(&["amount", "expected_version"]),
    )
    .ok()?;
    let amount = cash_number(payload.get("amount")?)?;
    let version = payload.get("expected_version").map(|value| {
        let version = value.as_str()?.parse::<u64>().ok()?;
        (version.to_string() == value.as_str()? && version != u64::MAX).then_some(version)
    });
    Some((
        amount,
        match version {
            Some(version) => Some(version?),
            None => None,
        },
    ))
}

pub(super) async fn read_cash(
    routes: &NativeRoutes,
    owner: u64,
) -> Result<CashSnapshot, ReadError> {
    let key = cash_key(owner)?;
    let receipt = routes
        .query(
            TRADING_GET,
            Map::from_iter([("key".into(), json!(key)), ("user_id".into(), json!(owner))]),
        )
        .await?;
    if receipt.is_null() {
        return Ok(CashSnapshot::empty());
    }
    let row = retained_row(&receipt, owner, CONFIG, &key).ok_or(ReadError::InvalidReceipt)?;
    if row["user_id"].as_u64() != Some(owner) || row["key"] != CASH {
        return Err(ReadError::InvalidReceipt);
    }
    Ok(CashSnapshot {
        amount: cash_number(&row["value"]).ok_or(ReadError::InvalidReceipt)?,
        version: receipt["version"]
            .as_u64()
            .ok_or(ReadError::InvalidReceipt)?,
    })
}

async fn read_cash_if_configured(
    routes: &NativeRoutes,
    owner: u64,
) -> Result<CashSnapshot, ReadError> {
    match read_cash(routes, owner).await {
        Err(ReadError::Storage(error))
            if error.code == PLUGIN_INCOMPATIBLE && manifest_is_missing(routes, owner).await? =>
        {
            Ok(CashSnapshot::empty())
        }
        result => result,
    }
}

async fn update_cash(
    routes: &NativeRoutes,
    owner: u64,
    amount: Number,
    expected: Option<u64>,
) -> Result<CashSnapshot, ReadError> {
    let key = cash_key(owner)?;
    let version = match expected {
        Some(version) => version,
        None => read_cash_if_configured(routes, owner).await?.version,
    };
    let committed_version = version.checked_add(1).ok_or(ReadError::InvalidReceipt)?;
    let payload = json!({
        "user_id": owner,
        "expected_version":version,
        "document":{"key":key,"logical_table":CONFIG,"owner_user_id":owner,"row":{"user_id":owner,"key":CASH,"value":amount},"source":"runtime","schema_version":1},
    });
    let id = command_identity("trading-cash", &payload)?;
    let payload = payload
        .as_object()
        .cloned()
        .ok_or(ReadError::InvalidReceipt)?;
    let receipt = match routes
        .command(TRADING_PUT, payload.clone(), Some(id.clone()))
        .await
    {
        Err(error)
            if error.code == PLUGIN_INCOMPATIBLE && manifest_is_missing(routes, owner).await? =>
        {
            let manifest = trading_storage_manifest();
            let registration = json!({"user_id":owner,"manifest":manifest});
            let registration_id = command_identity("trading-manifest", &registration)?;
            let registered = routes
                .command(
                    "plugin.register",
                    registration
                        .as_object()
                        .cloned()
                        .ok_or(ReadError::InvalidReceipt)?,
                    Some(registration_id),
                )
                .await?;
            if registered["namespace"] != manifest["namespace"]
                || registered["version"] != manifest["version"]
            {
                return Err(ReadError::InvalidReceipt);
            }
            routes.command(TRADING_PUT, payload, Some(id)).await?
        }
        result => result?,
    };
    if receipt["key"] != key || receipt["version"].as_u64() != Some(committed_version) {
        return Err(ReadError::InvalidReceipt);
    }
    Ok(CashSnapshot {
        amount,
        version: committed_version,
    })
}

fn cash_key(owner: u64) -> Result<String, ReadError> {
    trading_row_key(owner, CONFIG, &[json!(owner), json!(CASH)]).ok_or(ReadError::InvalidReceipt)
}

fn command_identity(prefix: &str, body: &Value) -> Result<String, ReadError> {
    let bytes = serde_json::to_vec(body).map_err(|_| ReadError::InvalidReceipt)?;
    Ok(format!("{prefix}:{:x}", Sha256::digest(bytes)))
}
