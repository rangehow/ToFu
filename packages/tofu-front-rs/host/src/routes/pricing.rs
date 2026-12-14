//! Native Rust handlers for pricing data & single cost-engine calculations
//! delegating pricing tables, rate-card resolution, and cost arithmetic to the
//! single shared `tofu_core_utils::pricing` authority:
//! - `GET` / `HEAD` `/api/v4/pricing`
//! - `GET` / `HEAD` `/api/v4/pricing/data`
//! - `POST` `/api/v4/pricing/refresh`
//!
//! Also re-exports `load_pricing_data`, `pricing_tables`, `pricing_for_model`,
//! `build_rate_card`, and `compute_cost` consumed by `billing.rs`, `logs.rs`,
//! `daily_report.rs`, `model_routing.rs`, and `router/office_payroll.rs`.

use crate::auth::AuthContext;
use crate::routes::{
    now_seconds, require_owner_id, v4_conditional_read_response, v4_json_response, v4_unauthorized,
    NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{Map, Value};

pub(crate) use tofu_core_utils::pricing::{
    build_rate_card, pricing_for_model, pricing_tables, DEFAULT_USD_CNY_RATE,
};

/// Load persisted `pricing_cache/pricing` merged over defaults.
pub(crate) async fn load_pricing_data(routes: &NativeRoutes) -> Map<String, Value> {
    let mut out = tofu_core_utils::pricing::default_pricing_data();
    let mut payload = Map::new();
    payload.insert(
        "namespace".to_owned(),
        Value::String("pricing_cache".to_owned()),
    );
    payload.insert("key".to_owned(), Value::String("pricing".to_owned()));
    if let Ok(Value::Object(record)) = routes.query("record.get", payload).await {
        let saved = record
            .get("value")
            .and_then(Value::as_object)
            .unwrap_or(&record);
        for key in [
            "model",
            "inputPrice",
            "outputPrice",
            "cacheWriteMul",
            "cacheReadMul",
            "usdToCny",
            "usdRates",
            "exchangeRateUpdated",
            "pricingUpdated",
            "pricingSource",
            "exchangeRateSource",
            "onlineMatchedModel",
        ] {
            if let Some(val) = saved.get(key) {
                out.insert(key.to_owned(), val.clone());
            }
        }
    }
    out
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    *method == Method::POST && path == "/api/v4/pricing/refresh"
}

pub(crate) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    match (method, path) {
        (&Method::GET | &Method::HEAD, "/api/v4/pricing" | "/api/v4/pricing/data") => {
            if require_owner_id(principal).is_none() {
                return Some(v4_unauthorized(method, path, request_id));
            }
            let data = Value::Object(load_pricing_data(routes).await);
            Some(v4_conditional_read_response(
                method, headers, &data, request_id,
            ))
        }
        (&Method::POST, "/api/v4/pricing/refresh") => {
            if require_owner_id(principal).is_none() {
                return Some(v4_unauthorized(method, path, request_id));
            }
            let data = Value::Object(load_pricing_data(routes).await);
            Some(v4_json_response(method, StatusCode::OK, &data, request_id))
        }
        _ => None,
    }
}

/// Compute authoritative cost breakdown via `tofu_core_utils::pricing`.
/// Returns `None` when nothing to charge.
pub(crate) fn compute_cost(
    usage: &Map<String, Value>,
    model_id: &str,
    provider_id: Option<&str>,
    pricing_data: &Map<String, Value>,
) -> Option<Value> {
    tofu_core_utils::pricing::compute_model_cost(
        usage,
        model_id,
        provider_id,
        pricing_data,
        now_seconds(),
        true,
    )
}
