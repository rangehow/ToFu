//! Owner-scoped projection of the retained trading transaction journal.

use super::trading::{
    manifest_is_missing, numeric, require_trading_owner, text, visit_owned_rows, ReadError,
    PLUGIN_INCOMPATIBLE,
};
use super::{v4_json_response, v4_problem_with_code, v4_storage_problem, NativeRoutes};
use crate::{auth::AuthContext, BoxBody};
use http::{Method, Response, StatusCode};
use serde_json::json;
use std::collections::BTreeMap;
use tofu_api_contracts::generated_api_v1::TradingTransaction;

const PATH: &str = "/api/v4/trading/transactions";
// Retain the journal window from the trading API's original response contract.
const TRANSACTION_WINDOW: usize = 200;

#[inline(never)]
pub(super) fn handle<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    path: &'a str,
    principal: Option<&'a AuthContext>,
    request_id: &'a str,
) -> crate::routes::DispatchFuture<'a> {
    Box::pin(handle_inner(routes, method, path, principal, request_id))
}

async fn handle_inner(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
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
    let result = match read_transactions(routes, owner).await {
        Err(ReadError::Storage(error)) if error.code == PLUGIN_INCOMPATIBLE => {
            match manifest_is_missing(routes, owner).await {
                Ok(true) => Ok(Vec::new()),
                Ok(false) => Err(ReadError::Storage(error)),
                Err(problem) => Err(ReadError::Storage(problem)),
            }
        }
        result => result,
    };
    Some(match result {
        Ok(transactions) => v4_json_response(
            method,
            StatusCode::OK,
            &json!({"transactions":transactions}),
            request_id,
        ),
        Err(ReadError::Storage(error)) => {
            v4_storage_problem(method, &error, path, request_id, true)
        }
        Err(ReadError::InvalidReceipt) => v4_problem_with_code(
            method,
            StatusCode::BAD_GATEWAY,
            "trading_transaction_integrity",
            "Retained trading transaction is invalid",
            path,
            request_id,
        ),
    })
}

async fn read_transactions(
    routes: &NativeRoutes,
    owner: u64,
) -> Result<Vec<TradingTransaction>, ReadError> {
    let mut latest = BTreeMap::new();
    visit_owned_rows(routes, owner, "trading_transactions", |row, _version| {
        let id = row["id"]
            .as_i64()
            .filter(|id| *id > 0)
            .ok_or(ReadError::InvalidReceipt)?;
        let created_at = row["created_at"]
            .as_i64()
            .ok_or(ReadError::InvalidReceipt)?;
        let order = (created_at, id);
        if latest.len() == TRANSACTION_WINDOW {
            if latest
                .first_key_value()
                .is_some_and(|(oldest, _)| *oldest > order)
            {
                return Ok(());
            }
            latest.pop_first();
        }
        latest.insert(
            order,
            TradingTransaction {
                id: id.to_string(),
                symbol: text(row, "symbol"),
                asset_name: text(row, "asset_name"),
                r#type: text(row, "type"),
                shares: numeric(row, "shares")?,
                price: numeric(row, "price")?,
                amount: numeric(row, "amount")?,
                note: text(row, "note"),
                tx_date: text(row, "tx_date"),
                created_at,
            },
        );
        Ok(())
    })
    .await?;
    Ok(latest.into_values().rev().collect())
}
