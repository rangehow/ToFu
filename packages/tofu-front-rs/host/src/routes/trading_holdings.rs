//! Owned portfolio book data from the retained trading holdings and cash tables.

use super::trading::{
    manifest_is_missing, require_trading_owner, retained_row, PLUGIN_INCOMPATIBLE,
};
use super::{
    v4_json_response, v4_problem_with_code, v4_storage_problem, NativeRoutes, RouteStorageError,
};
use crate::{auth::AuthContext, BoxBody};
use http::{Method, Response, StatusCode};
use serde_json::{json, Map, Number, Value};
use tofu_contracts::generated_api_v1::{TradingHolding, TradingPortfolio};
use tofu_storage_client::contract::{
    trading_list_limit, trading_owner_prefix, trading_row_key, TRADING_GET, TRADING_LIST,
};

const PATH: &str = "/api/v4/trading/holdings";
const HOLDINGS: &str = "trading_holdings";
const CONFIG: &str = "trading_user_config";
const CASH: &str = "available_cash";

enum ReadError {
    Storage(RouteStorageError),
    InvalidReceipt,
}

impl From<RouteStorageError> for ReadError {
    fn from(error: RouteStorageError) -> Self {
        Self::Storage(error)
    }
}

pub(crate) async fn handle(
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
                Ok(true) => Ok((Vec::new(), Number::from(0))),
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
                available_cash: cash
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

async fn read_holdings(
    routes: &NativeRoutes,
    owner: u64,
) -> Result<Vec<TradingHolding>, ReadError> {
    let prefix = trading_owner_prefix(owner, HOLDINGS).ok_or(ReadError::InvalidReceipt)?;
    let limit = trading_list_limit();
    let mut payload = json!({
        "key_prefix":prefix, "filters":{"logical_table":HOLDINGS,"owner_user_id":owner},
        "limit":limit, "user_id":owner,
    });
    let mut last = String::new();
    let mut holdings = Vec::new();
    loop {
        let receipt = routes
            .query(
                TRADING_LIST,
                payload
                    .as_object()
                    .cloned()
                    .ok_or(ReadError::InvalidReceipt)?,
            )
            .await?;
        let page = receipt
            .as_array()
            .filter(|page| page.len() <= limit)
            .ok_or(ReadError::InvalidReceipt)?;
        for receipt in page {
            let id = receipt["document"]["row"]["id"]
                .as_i64()
                .filter(|id| *id > 0)
                .ok_or(ReadError::InvalidReceipt)?;
            let key =
                trading_row_key(owner, HOLDINGS, &[json!(id)]).ok_or(ReadError::InvalidReceipt)?;
            if key <= last {
                return Err(ReadError::InvalidReceipt);
            }
            let data =
                retained_row(receipt, owner, HOLDINGS, &key).ok_or(ReadError::InvalidReceipt)?;
            holdings.push(TradingHolding {
                id: id.to_string(),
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
            last = key;
        }
        if page.len() < limit {
            break;
        }
        payload["after_key"] = json!(last);
    }
    // Retained holding IDs stabilize ties without changing buy-date ordering.
    holdings.sort_by(|a, b| b.buy_date.cmp(&a.buy_date).then(a.id.cmp(&b.id)));
    Ok(holdings)
}

fn numeric(data: &Value, field: &str) -> Result<Number, ReadError> {
    data[field]
        .as_number()
        .cloned()
        .ok_or(ReadError::InvalidReceipt)
}

fn text(data: &Value, field: &str) -> String {
    data[field].as_str().unwrap_or_default().to_owned()
}

async fn read_cash(routes: &NativeRoutes, owner: u64) -> Result<Number, ReadError> {
    let key = trading_row_key(owner, CONFIG, &[json!(owner), json!(CASH)])
        .ok_or(ReadError::InvalidReceipt)?;
    let receipt = routes
        .query(
            TRADING_GET,
            Map::from_iter([("key".into(), json!(key)), ("user_id".into(), json!(owner))]),
        )
        .await?;
    if receipt.is_null() {
        return Ok(Number::from(0));
    }
    let row = retained_row(&receipt, owner, CONFIG, &key).ok_or(ReadError::InvalidReceipt)?;
    if row["user_id"].as_u64() != Some(owner) || row["key"] != CASH {
        return Err(ReadError::InvalidReceipt);
    }
    row["value"]
        .as_str()
        .and_then(|cash| cash.trim().parse::<f64>().ok())
        .and_then(Number::from_f64)
        .ok_or(ReadError::InvalidReceipt)
}
