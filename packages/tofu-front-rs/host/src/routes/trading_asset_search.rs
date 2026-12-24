//! Public market catalogue search through the authenticated owner's network.

use super::trading::require_trading_owner;
use super::{
    parse_query_pairs, v4_bad_request, v4_json_response, v4_problem_with_code, NativeRoutes,
};
use crate::{auth::AuthContext, BoxBody};
use http::{Method, Response, StatusCode};
use std::{future::Future, pin::Pin};
use tofu_api_contracts::generated_api_v1::TradingAssetSearch;

#[derive(Debug)]
pub struct AssetSearchUnavailable;

pub type AssetSearchFuture<'a> =
    Pin<Box<dyn Future<Output = Result<TradingAssetSearch, AssetSearchUnavailable>> + Send + 'a>>;

pub trait TradingAssetSearchPort: Send + Sync {
    fn search<'a>(&'a self, owner: u64, term: &'a str) -> AssetSearchFuture<'a>;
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
    if !matches!(
        path,
        "/api/v4/trading/search" | "/api/v4/trading/sim/search"
    ) || !matches!(*method, Method::GET | Method::HEAD)
    {
        return None;
    }
    let owner = match require_trading_owner(routes, principal, method, path, request_id) {
        Ok(owner) => owner,
        Err(response) => return Some(response),
    };
    let pairs = parse_query_pairs(query);
    let term = match pairs.as_slice() {
        [] => "",
        [(key, value)] if key == "q" && !value.chars().any(char::is_control) => value.trim(),
        _ => {
            return Some(v4_bad_request(
                method,
                "Supply one search keyword",
                path,
                request_id,
            ))
        }
    };
    let result = match &routes.trading_asset_search {
        _ if term.is_empty() => Ok(TradingAssetSearch {
            results: Vec::new(),
            unavailable_sources: Vec::new(),
        }),
        Some(port) => port.search(owner, term).await,
        None => Err(AssetSearchUnavailable),
    };
    Some(match result {
        Ok(result) => v4_json_response(
            method,
            StatusCode::OK,
            &serde_json::json!(result),
            request_id,
        ),
        Err(AssetSearchUnavailable) => v4_problem_with_code(
            method,
            StatusCode::SERVICE_UNAVAILABLE,
            "trading_search_unavailable",
            "Market catalogues are unavailable",
            path,
            request_id,
        ),
    })
}
