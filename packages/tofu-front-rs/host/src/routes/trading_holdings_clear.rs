//! Restartable bulk removal of a confirmed owned holding selection.
//! The individual removal command remains the atomic sale and journal writer.

use super::trading::{
    manifest_is_missing, register_trading_manifest, require_trading_owner, retained_row, ReadError,
    PLUGIN_INCOMPATIBLE,
};
use super::trading_holdings_write::{parse_version, remove_holding};
use super::{
    http_idempotency_command_id, parse_json_body, sha256_hex, v4_bad_request, v4_json_response,
    v4_problem_with_code, v4_storage_problem, NativeRoutes, RouteStorageError,
};
use crate::{auth::AuthContext, BoxBody};
use http::{HeaderMap, Method, Response, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use tofu_api_contracts::generated_api_v1::{
    TradingHoldingClearConflict, TradingHoldingClearConflictReason, TradingHoldingClearRequest,
    TradingHoldingClearResult,
};
use tofu_storage_client::contract::{trading_row_key, TRADING_GET, TRADING_PUT};

const PATH: &str = "/api/v4/trading/holdings/all";
const RECEIPTS: &str = "trading_holding_clear_receipts";

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    id: i64,
    version: u64,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Plan {
    request_id: String,
    holdings: Vec<Selection>,
    result: Option<TradingHoldingClearResult>,
}

enum ClearError {
    ChangedInput,
    NoPlan,
    Read(ReadError),
}

impl From<ReadError> for ClearError {
    fn from(error: ReadError) -> Self {
        Self::Read(error)
    }
}

pub(super) fn claims_mutation(method: &Method, path: &str) -> bool {
    *method == Method::DELETE && path == PATH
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
    if !claims_mutation(method, path) {
        return None;
    }
    let owner = match require_trading_owner(routes, principal, method, path, request_id) {
        Ok(owner) => owner,
        Err(response) => return Some(response),
    };
    let bad_request = || {
        v4_bad_request(
            method,
            "A confirmed holding selection and Idempotency-Key are required to start a clear",
            path,
            request_id,
        )
    };
    if headers
        .get("idempotency-key")
        .and_then(|key| key.to_str().ok())
        .is_none_or(|key| key.trim().is_empty())
    {
        return Some(bad_request());
    }
    let holdings = if body.is_empty() {
        None
    } else {
        let input = parse_json_body(body, headers, false, true, Some(&["holdings"]))
            .ok()
            .and_then(|payload| {
                serde_json::from_value::<TradingHoldingClearRequest>(Value::Object(payload)).ok()
            })
            .and_then(selection);
        let Some(selection) = input else {
            return Some(bad_request());
        };
        Some(selection)
    };
    let request = http_idempotency_command_id(
        "trading.holding.clear",
        i64::try_from(owner).expect("HTTP trading owner is an authenticated i64"),
        "portfolio",
        headers,
        request_id,
    );
    Some(match clear(routes, owner, request, holdings).await {
        Ok(result) => v4_json_response(method, StatusCode::OK, &json!(result), request_id),
        Err(ClearError::ChangedInput) => v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "trading_holding_selection_changed",
            "This clear request already has a different holding selection",
            path,
            request_id,
        ),
        Err(ClearError::NoPlan) => v4_problem_with_code(
            method,
            StatusCode::NOT_FOUND,
            "trading_holding_clear_not_found",
            "No retained clear exists for this Idempotency-Key",
            path,
            request_id,
        ),
        Err(ClearError::Read(ReadError::Storage(error))) => {
            v4_storage_problem(method, &error, path, request_id, true)
        }
        Err(ClearError::Read(ReadError::InvalidReceipt)) => v4_problem_with_code(
            method,
            StatusCode::BAD_GATEWAY,
            "trading_holding_clear_integrity",
            "The retained holding clear record is invalid",
            path,
            request_id,
        ),
    })
}

fn selection(input: TradingHoldingClearRequest) -> Option<Vec<Selection>> {
    let mut result = input
        .holdings
        .iter()
        .map(|row| {
            Some(Selection {
                id: i64::try_from(parse_version(&row.holding_id)?).ok()?,
                version: parse_version(&row.expected_version)?,
            })
        })
        .collect::<Option<Vec<_>>>()?;
    result.sort_unstable_by_key(|row| row.id);
    if result.windows(2).any(|pair| pair[0].id == pair[1].id) {
        return None;
    }
    Some(result)
}

async fn clear(
    routes: &NativeRoutes,
    owner: u64,
    request: String,
    holdings: Option<Vec<Selection>>,
) -> Result<TradingHoldingClearResult, ClearError> {
    let key =
        trading_row_key(owner, RECEIPTS, &[json!(request)]).ok_or(ReadError::InvalidReceipt)?;
    let proposed = holdings.map(|holdings| Plan {
        request_id: request,
        holdings,
        result: None,
    });
    let stored = match load_plan(routes, owner, &key).await {
        Err(ReadError::Storage(error))
            if error.code == PLUGIN_INCOMPATIBLE
                && manifest_is_missing(routes, owner)
                    .await
                    .map_err(ReadError::from)? =>
        {
            if proposed.is_some() {
                register_trading_manifest(routes, owner).await?;
            }
            None
        }
        result => result?,
    };
    let (mut plan, version) = match stored {
        Some(stored) => stored,
        None => {
            let next = proposed.as_ref().ok_or(ClearError::NoPlan)?;
            let saved = write_plan(routes, owner, &key, 0, next, "prepare").await;
            observed(load_plan(routes, owner, &key).await?, saved)?
        }
    };
    if proposed
        .as_ref()
        .is_some_and(|input| input.holdings != plan.holdings)
    {
        return Err(ClearError::ChangedInput);
    }
    if let Some(result) = plan.result {
        return Ok(result);
    }

    let mut result = TradingHoldingClearResult {
        deleted: 0,
        conflicts: Vec::new(),
    };
    for row in &plan.holdings {
        let scope = format!("{}\0{}", plan.request_id, row.id);
        let command = format!("http:{}", sha256_hex(scope.as_bytes()));
        let conflict =
            match remove_holding(routes, owner, &command, row.id, Some(row.version)).await {
                Ok(Some(_)) => {
                    result.deleted += 1;
                    continue;
                }
                Ok(None) => TradingHoldingClearConflictReason::Missing,
                Err(ReadError::Storage(error)) if error.code == "database_conflict" => {
                    TradingHoldingClearConflictReason::VersionChanged
                }
                Err(error) => return Err(error.into()),
            };
        result.conflicts.push(TradingHoldingClearConflict {
            holding_id: row.id.to_string(),
            reason: conflict,
        });
    }
    plan.result = Some(result.clone());
    let saved = write_plan(routes, owner, &key, version, &plan, "settle").await;
    let final_state = load_plan(routes, owner, &key).await?.filter(|(stored, _)| {
        stored.holdings == plan.holdings && stored.result.as_ref() == Some(&result)
    });
    observed(final_state, saved)?;
    Ok(result)
}

fn observed(
    stored: Option<(Plan, u64)>,
    write: Result<Value, RouteStorageError>,
) -> Result<(Plan, u64), ReadError> {
    if let Some(stored) = stored {
        return Ok(stored);
    }
    write?;
    Err(ReadError::InvalidReceipt)
}

async fn load_plan(
    routes: &NativeRoutes,
    owner: u64,
    key: &str,
) -> Result<Option<(Plan, u64)>, ReadError> {
    let payload = Map::from_iter([("key".into(), json!(key)), ("user_id".into(), json!(owner))]);
    let receipt = routes.query(TRADING_GET, payload).await?;
    if receipt.is_null() {
        return Ok(None);
    }
    let record = retained_row(&receipt, owner, RECEIPTS, key).ok_or(ReadError::InvalidReceipt)?;
    let plan: Plan =
        serde_json::from_value(record.clone()).map_err(|_| ReadError::InvalidReceipt)?;
    let expected_key = trading_row_key(owner, RECEIPTS, &[json!(plan.request_id)]);
    if expected_key.as_deref() != Some(key) || !valid_result(&plan) {
        return Err(ReadError::InvalidReceipt);
    }
    let version = receipt["version"]
        .as_u64()
        .ok_or(ReadError::InvalidReceipt)?;
    Ok(Some((plan, version)))
}

fn valid_result(plan: &Plan) -> bool {
    if !plan
        .holdings
        .windows(2)
        .all(|items| items[0].id < items[1].id)
        || plan
            .holdings
            .iter()
            .any(|row| row.id <= 0 || row.version == 0)
    {
        return false;
    }
    let Some(result) = &plan.result else {
        return true;
    };
    if usize::try_from(result.deleted)
        .ok()
        .and_then(|deleted| deleted.checked_add(result.conflicts.len()))
        != Some(plan.holdings.len())
    {
        return false;
    }
    let mut seen = BTreeSet::new();
    result.conflicts.iter().all(|row| {
        let Some(id) = parse_version(&row.holding_id).and_then(|id| i64::try_from(id).ok()) else {
            return false;
        };
        seen.insert(id)
            && plan
                .holdings
                .binary_search_by_key(&id, |holding| holding.id)
                .is_ok()
    })
}

async fn write_plan(
    routes: &NativeRoutes,
    owner: u64,
    key: &str,
    version: u64,
    plan: &Plan,
    stage: &str,
) -> Result<Value, RouteStorageError> {
    let payload = Map::from_iter([
        ("user_id".into(), json!(owner)),
        ("expected_version".into(), json!(version)),
        (
            "document".into(),
            json!({
                "key":key,"logical_table":RECEIPTS,"owner_user_id":owner,"row":plan,
                "source":"runtime","schema_version":1,
            }),
        ),
    ]);
    routes
        .command(
            TRADING_PUT,
            payload,
            Some(format!("{}:{stage}", plan.request_id)),
        )
        .await
}
