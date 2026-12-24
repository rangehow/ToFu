//! Owned portfolio book data from the retained trading holdings and cash tables.

use super::trading::{
    manifest_is_missing, numeric, require_trading_owner, text, visit_owned_rows, ReadError,
    PLUGIN_INCOMPATIBLE,
};
use super::trading_cash::{read_cash, CashSnapshot};
use super::{v4_json_response, v4_problem_with_code, v4_storage_problem, NativeRoutes};
use crate::{auth::AuthContext, BoxBody};
use http::{Method, Response, StatusCode};
use serde_json::json;
use tofu_api_contracts::generated_api_v1::{TradingHolding, TradingPortfolio};

const PATH: &str = "/api/v4/trading/holdings";
const HOLDINGS: &str = "trading_holdings";
#[inline(never)]
pub(crate) fn handle<'a>(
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
    let result = match tokio::try_join!(read_holdings(routes, owner), read_cash(routes, owner)) {
        Err(ReadError::Storage(error)) if error.code == PLUGIN_INCOMPATIBLE => {
            match manifest_is_missing(routes, owner).await {
                Ok(true) => Ok((Vec::new(), CashSnapshot::empty())),
                Ok(false) => Err(ReadError::Storage(error)),
                Err(probe_error) => Err(ReadError::Storage(probe_error)),
            }
        }
        result => result,
    };
    Some(match result {
        Ok((holdings, cash)) => v4_json_response(
            method,
            StatusCode::OK,
            &json!(TradingPortfolio {
                holdings,
                available_cash: cash.amount,
                cash_version: cash.version.to_string()
            }),
            request_id,
        ),
        Err(ReadError::Storage(error)) => {
            v4_storage_problem(method, &error, path, request_id, true)
        }
        Err(ReadError::InvalidReceipt) => v4_problem_with_code(
            method,
            StatusCode::BAD_GATEWAY,
            "trading_holdings_integrity",
            "Retained trading holdings or cash is invalid",
            path,
            request_id,
        ),
    })
}

pub(super) async fn read_holdings(
    routes: &NativeRoutes,
    owner: u64,
) -> Result<Vec<TradingHolding>, ReadError> {
    let mut holdings = Vec::new();
    visit_owned_rows(routes, owner, HOLDINGS, |data, version| {
        let id = data["id"]
            .as_i64()
            .filter(|id| *id > 0)
            .ok_or(ReadError::InvalidReceipt)?;
        holdings.push(TradingHolding {
            id: id.to_string(),
            version: version.to_string(),
            symbol: data["symbol"]
                .as_str()
                .filter(|symbol| !symbol.is_empty())
                .ok_or(ReadError::InvalidReceipt)?
                .to_owned(),
            asset_name: text(data, "asset_name"),
            shares: numeric(data, "shares")?,
            buy_price: numeric(data, "buy_price")?,
            buy_date: text(data, "buy_date"),
            note: text(data, "note"),
        });
        Ok(())
    })
    .await?;
    holdings.sort_by(|a, b| b.buy_date.cmp(&a.buy_date).then(a.id.cmp(&b.id)));
    Ok(holdings)
}
