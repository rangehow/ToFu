//! Live provider history for explicitly selected security identities.

use super::trading::require_trading_owner;
use super::{
    parse_query_pairs, v4_bad_request, v4_json_response, v4_problem_with_code, NativeRoutes,
};
use crate::{auth::AuthContext, BoxBody};
use http::{Method, Response, StatusCode};
use serde_json::{Map, Value};
use std::{future::Future, pin::Pin};
use tofu_api_contracts::generated_api_v1::{
    GetTradingProviderMarketHistoryParams as HistoryQuery, TradingProviderMarketHistory,
};
use tofu_storage_client::trading_archive::valid_trading_date;

#[derive(Clone, Copy, Debug)]
pub enum ProviderHistoryError {
    Unavailable,
    InvalidResponse,
}

pub type ProviderHistoryFuture<'a> = Pin<
    Box<
        dyn Future<Output = Result<TradingProviderMarketHistory, ProviderHistoryError>> + Send + 'a,
    >,
>;

pub trait TradingProviderHistoryPort: Send + Sync {
    fn history(&self, owner: u64, request: HistoryQuery) -> ProviderHistoryFuture<'_>;
}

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
    if path != "/api/v4/trading/market/history" || !matches!(*method, Method::GET | Method::HEAD) {
        return None;
    }
    let owner = match require_trading_owner(routes, principal, method, path, request_id) {
        Ok(owner) => owner,
        Err(response) => return Some(response),
    };
    let Some(query) = read_query(query) else {
        return Some(v4_bad_request(
            method,
            "Supply the security code, market and inclusive dates",
            path,
            request_id,
        ));
    };
    let result = match &routes.trading_provider_history {
        Some(port) => port.history(owner, query).await,
        None => Err(ProviderHistoryError::Unavailable),
    };
    Some(match result {
        Ok(report) => v4_json_response(
            method,
            StatusCode::OK,
            &serde_json::json!(report),
            request_id,
        ),
        Err(ProviderHistoryError::Unavailable) => v4_problem_with_code(
            method,
            StatusCode::SERVICE_UNAVAILABLE,
            "trading_provider_unavailable",
            "The market history provider is unavailable",
            path,
            request_id,
        ),
        Err(ProviderHistoryError::InvalidResponse) => v4_problem_with_code(
            method,
            StatusCode::BAD_GATEWAY,
            "trading_provider_history_invalid",
            "The provider returned incomplete or invalid market history",
            path,
            request_id,
        ),
    })
}

fn read_query(raw: Option<&str>) -> Option<HistoryQuery> {
    let mut fields = Map::new();
    for (key, value) in parse_query_pairs(raw) {
        if fields.insert(key, Value::String(value)).is_some() {
            return None;
        }
    }
    let query: HistoryQuery = serde_json::from_value(Value::Object(fields)).ok()?;
    (query.code.len() == 6
        && query.code.bytes().all(|byte| byte.is_ascii_digit())
        && valid_trading_date(&query.start_date)
        && valid_trading_date(&query.end_date)
        && query.start_date <= query.end_date)
        .then_some(query)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_query_binds_a_market_and_rejects_duplicate_or_invalid_dates() {
        let valid = "code=000001&market=SZ&start_date=2024-02-29&end_date=2024-03-01";
        let parsed = read_query(Some(valid)).unwrap();
        assert_eq!(parsed.code, "000001");
        assert_eq!(
            parsed.market,
            tofu_api_contracts::generated_api_v1::TradingAssetMarket::SZ
        );
        for invalid in [
            format!("{valid}&market=fund"),
            format!("{valid}&url=https://example.invalid"),
            valid.replace("2024-02-29", "2023-02-29"),
            valid.replace("2024-02-29", "2024-03-02"),
            valid.replace("market=SZ", "market=NYSE"),
        ] {
            assert!(read_query(Some(&invalid)).is_none(), "{invalid}");
        }
    }
}
