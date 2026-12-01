//! Native Rust handlers for billing wallet, ledger, redeem-code, and payment
//! read routes (mirrors `routes/api_v1/billing.py` + `lib/billing/`):
//! - `GET` / `HEAD` `/api/v4/billing/wallet`
//! - `GET` / `HEAD` `/api/v4/billing/ledger`
//! - `GET` / `HEAD` `/api/v4/billing/redeem-codes`
//! - `GET` / `HEAD` `/api/v4/billing/payments`
//!
//! Intentionally kept proxied to Python:
//! - `GET /api/v4/billing/pricing` (dynamic multi-provider rate card computed
//!   from `lib/pricing/` single cost engine + `data/config/pricing.json` margin)
//! - `PUT /api/v4/billing/pricing`, `POST /api/v4/billing/{redeem,deposit,debit,
//!   redeem-codes,checkout,webhooks/stripe,webhooks/alipay}` (relay-config gating,
//!   external Stripe/Alipay checkout/webhooks, and audit logging)
//! - `GET /api/v4/usage` and `GET /api/v4/usage/summary` (read Python's
//!   in-process `lib/usage_tracker.py` telemetry buffer mutated on every proxied
//!   request and flushed lazily every 30s)

use crate::auth::AuthContext;
use crate::routes::{
    query_param, require_owner_id, v4_bad_request, v4_conditional_read_response, v4_forbidden,
    v4_storage_problem, v4_unauthorized, NativeRoutes, RouteStorageError,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response};
use serde_json::{json, Map, Value};

const MICRO_PER_CREDIT: f64 = 1_000_000.0;
const REDEEM_STATUSES: [&str; 3] = ["all", "redeemed", "unredeemed"];

enum BillingRoute {
    Wallet,
    Ledger,
    RedeemCodes,
    Payments,
}

fn match_route(path: &str) -> Option<BillingRoute> {
    match path {
        "/api/v4/billing/wallet" => Some(BillingRoute::Wallet),
        "/api/v4/billing/ledger" => Some(BillingRoute::Ledger),
        "/api/v4/billing/redeem-codes" => Some(BillingRoute::RedeemCodes),
        "/api/v4/billing/payments" => Some(BillingRoute::Payments),
        _ => None,
    }
}

pub(crate) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if !matches!(method, &Method::GET | &Method::HEAD) {
        return None;
    }
    match match_route(path)? {
        BillingRoute::Wallet => {
            Some(handle_wallet(routes, method, path, query, headers, principal, request_id).await)
        }
        BillingRoute::Ledger => {
            Some(handle_ledger(routes, method, path, query, headers, principal, request_id).await)
        }
        BillingRoute::RedeemCodes => Some(
            handle_redeem_codes(routes, method, path, query, headers, principal, request_id).await,
        ),
        BillingRoute::Payments => {
            Some(handle_payments(routes, method, path, query, headers, principal, request_id).await)
        }
    }
}

fn micro_to_credits(micro: i64) -> f64 {
    (micro as f64) / MICRO_PER_CREDIT
}

fn resolve_target_user(
    method: &Method,
    path: &str,
    query: Option<&str>,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Result<String, Box<Response<BoxBody>>> {
    if require_owner_id(principal).is_none() {
        return Err(Box::new(v4_unauthorized(method, path, request_id)));
    }
    let requested = query_param(query, "user_id")
        .unwrap_or_default()
        .trim()
        .to_owned();
    if !requested.is_empty() {
        if principal.is_none_or(|ctx| !ctx.has_scope("admin")) {
            return Err(Box::new(v4_forbidden(
                method,
                "admin scope required to inspect another user",
                path,
                request_id,
            )));
        }
        return Ok(requested);
    }
    Ok(principal
        .map(|ctx| ctx.account_user_id.as_str())
        .unwrap_or("")
        .to_owned())
}

fn parse_limit_offset(
    query: Option<&str>,
    default_limit: i64,
    max_limit: i64,
) -> Result<(i64, i64), ()> {
    let limit = match query_param(query, "limit").filter(|s| !s.is_empty()) {
        None => default_limit,
        Some(raw) => raw
            .trim()
            .parse::<i64>()
            .map_err(|_| ())?
            .clamp(1, max_limit),
    };
    let offset = match query_param(query, "offset").filter(|s| !s.is_empty()) {
        None => 0,
        Some(raw) => raw.trim().parse::<i64>().map_err(|_| ())?.max(0),
    };
    Ok((limit, offset))
}

fn req_str(obj: &Map<String, Value>, key: &str) -> Result<String, RouteStorageError> {
    match obj.get(key) {
        Some(Value::String(s)) => Ok(s.clone()),
        Some(other) if !other.is_null() => Ok(other.to_string()),
        _ => Err(RouteStorageError::new(
            "database_integrity",
            format!("billing record missing {key}"),
            false,
            None,
            None,
        )),
    }
}

fn opt_str(obj: &Map<String, Value>, key: &str) -> String {
    match obj.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

fn req_i64(obj: &Map<String, Value>, key: &str) -> Result<i64, RouteStorageError> {
    match obj.get(key) {
        Some(Value::Number(num)) => num
            .as_i64()
            .or_else(|| num.as_f64().map(|f| f as i64))
            .ok_or_else(|| {
                RouteStorageError::new(
                    "database_integrity",
                    format!("billing record non-integer {key}"),
                    false,
                    None,
                    None,
                )
            }),
        Some(Value::String(s)) => s.trim().parse::<i64>().map_err(|_| {
            RouteStorageError::new(
                "database_integrity",
                format!("billing record non-integer {key}"),
                false,
                None,
                None,
            )
        }),
        _ => Err(RouteStorageError::new(
            "database_integrity",
            format!("billing record missing {key}"),
            false,
            None,
            None,
        )),
    }
}

fn opt_i64(obj: &Map<String, Value>, key: &str) -> i64 {
    match obj.get(key) {
        Some(Value::Number(num)) => num
            .as_i64()
            .or_else(|| num.as_f64().map(|f| f as i64))
            .unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    }
}

async fn handle_wallet(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let user_id = match resolve_target_user(method, path, query, principal, request_id) {
        Ok(id) => id,
        Err(resp) => return *resp,
    };
    if user_id.is_empty() {
        let data = json!({
            "user_id": "",
            "balance_micro": 0,
            "balance_credits": 0.0,
            "currency": "CREDIT",
            "low_balance_alert_micro": 0,
            "updated_at": 0,
            "note": "No wallet associated with this principal — this deployment is not in multi-user mode.",
        });
        return v4_conditional_read_response(method, headers, &data, request_id);
    }

    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::String(user_id));

    let raw = match routes.query("billing.wallet.get", payload).await {
        Ok(value) => value,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    let Some(obj) = raw.as_object() else {
        let err = RouteStorageError::new(
            "database_integrity",
            "billing.wallet.get returned non-object",
            false,
            None,
            None,
        );
        return v4_storage_problem(method, &err, path, request_id, false);
    };

    let data = match (|| -> Result<Value, RouteStorageError> {
        let uid = req_str(obj, "user_id")?;
        let balance_micro = req_i64(obj, "balance_micro")?;
        let currency = req_str(obj, "currency")?;
        let low_balance_alert_micro = req_i64(obj, "low_balance_alert_micro")?;
        let updated_at = req_i64(obj, "updated_at")?;
        Ok(json!({
            "user_id": uid,
            "balance_micro": balance_micro,
            "balance_credits": micro_to_credits(balance_micro),
            "currency": currency,
            "low_balance_alert_micro": low_balance_alert_micro,
            "updated_at": updated_at,
        }))
    })() {
        Ok(value) => value,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    v4_conditional_read_response(method, headers, &data, request_id)
}

async fn handle_ledger(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let user_id = match resolve_target_user(method, path, query, principal, request_id) {
        Ok(id) => id,
        Err(resp) => return *resp,
    };
    if user_id.is_empty() {
        return v4_conditional_read_response(
            method,
            headers,
            &json!({"entries": [], "total": 0}),
            request_id,
        );
    }

    let Ok((limit, offset)) = parse_limit_offset(query, 100, 500) else {
        return v4_bad_request(method, "limit/offset must be integers", path, request_id);
    };
    let kinds: Vec<Value> = query_param(query, "kinds")
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| Value::String(s.to_owned()))
        .collect();

    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::String(user_id));
    payload.insert("limit".to_owned(), Value::from(limit));
    payload.insert("offset".to_owned(), Value::from(offset));
    payload.insert("kinds".to_owned(), Value::Array(kinds));

    let raw = match routes.query("billing.ledger.list", payload).await {
        Ok(value) => value,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    let Some(rows) = raw.as_array() else {
        let err = RouteStorageError::new(
            "database_integrity",
            "billing.ledger.list returned non-array",
            false,
            None,
            None,
        );
        return v4_storage_problem(method, &err, path, request_id, false);
    };

    let entries: Result<Vec<Value>, RouteStorageError> = rows
        .iter()
        .map(|row| {
            let obj = row.as_object().ok_or_else(|| {
                RouteStorageError::new(
                    "database_integrity",
                    "ledger row must be object",
                    false,
                    None,
                    None,
                )
            })?;
            let id = req_str(obj, "id")?;
            let ts = req_i64(obj, "ts")?;
            let amount_micro = req_i64(obj, "amount_micro")?;
            let kind = req_str(obj, "kind")?;
            let ref_type = opt_str(obj, "ref_type");
            let ref_id = opt_str(obj, "ref_id");
            let balance_after_micro = req_i64(obj, "balance_after_micro")?;
            let note = opt_str(obj, "note");
            Ok(json!({
                "id": id,
                "ts": ts,
                "amount_micro": amount_micro,
                "amount_credits": micro_to_credits(amount_micro),
                "kind": kind,
                "ref_type": ref_type,
                "ref_id": ref_id,
                "balance_after_micro": balance_after_micro,
                "balance_after_credits": micro_to_credits(balance_after_micro),
                "note": note,
            }))
        })
        .collect();

    let entries = match entries {
        Ok(items) => items,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };

    v4_conditional_read_response(
        method,
        headers,
        &json!({
            "entries": entries,
            "limit": limit,
            "offset": offset,
        }),
        request_id,
    )
}

async fn handle_redeem_codes(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    if require_owner_id(principal).is_none() {
        return v4_unauthorized(method, path, request_id);
    }
    if principal.is_none_or(|ctx| !ctx.has_scope("admin")) {
        return v4_forbidden(method, "Missing required scope: admin", path, request_id);
    }
    let batch = query_param(query, "batch")
        .unwrap_or_default()
        .trim()
        .to_owned();
    let status = query_param(query, "status")
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "all".to_owned())
        .trim()
        .to_ascii_lowercase();
    if !REDEEM_STATUSES.contains(&status.as_str()) {
        return v4_bad_request(
            method,
            "status must be all, redeemed, or unredeemed",
            path,
            request_id,
        );
    }

    let Ok((limit, offset)) = parse_limit_offset(query, 100, 1000) else {
        return v4_bad_request(method, "limit/offset must be integers", path, request_id);
    };

    let mut payload = Map::new();
    payload.insert("batch".to_owned(), Value::String(batch));
    payload.insert("status".to_owned(), Value::String(status));
    payload.insert("limit".to_owned(), Value::from(limit));
    payload.insert("offset".to_owned(), Value::from(offset));

    let raw = match routes.query("billing.redeem_codes.list", payload).await {
        Ok(value) => value,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    let Some(rows) = raw.as_array() else {
        let err = RouteStorageError::new(
            "database_integrity",
            "billing.redeem_codes.list returned non-array",
            false,
            None,
            None,
        );
        return v4_storage_problem(method, &err, path, request_id, false);
    };

    let codes: Result<Vec<Value>, RouteStorageError> = rows
        .iter()
        .map(|row| {
            let obj = row.as_object().ok_or_else(|| {
                RouteStorageError::new(
                    "database_integrity",
                    "redeem code row must be object",
                    false,
                    None,
                    None,
                )
            })?;
            Ok(json!({
                "code": req_str(obj, "code")?,
                "amount_micro": req_i64(obj, "amount_micro")?,
                "batch": opt_str(obj, "batch"),
                "created_by": opt_str(obj, "created_by"),
                "created_at": opt_i64(obj, "created_at"),
                "expires_at": opt_i64(obj, "expires_at"),
                "redeemed_by": opt_str(obj, "redeemed_by"),
                "redeemed_at": opt_i64(obj, "redeemed_at"),
                "note": opt_str(obj, "note"),
            }))
        })
        .collect();

    let codes = match codes {
        Ok(items) => items,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };

    v4_conditional_read_response(
        method,
        headers,
        &json!({
            "codes": codes,
            "limit": limit,
            "offset": offset,
        }),
        request_id,
    )
}

async fn handle_payments(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let user_id = match resolve_target_user(method, path, query, principal, request_id) {
        Ok(id) => id,
        Err(resp) => return *resp,
    };
    let Ok((limit, offset)) = parse_limit_offset(query, 50, 500) else {
        return v4_bad_request(method, "limit/offset must be integers", path, request_id);
    };
    let status = query_param(query, "status")
        .unwrap_or_default()
        .trim()
        .to_owned();

    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::String(user_id));
    payload.insert("provider".to_owned(), Value::String(String::new()));
    payload.insert("status".to_owned(), Value::String(status));
    payload.insert("limit".to_owned(), Value::from(limit));
    payload.insert("offset".to_owned(), Value::from(offset));

    let raw = match routes.query("billing.payment.list", payload).await {
        Ok(value) => value,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    let Some(rows) = raw.as_array() else {
        let err = RouteStorageError::new(
            "database_integrity",
            "billing.payment.list returned non-array",
            false,
            None,
            None,
        );
        return v4_storage_problem(method, &err, path, request_id, false);
    };

    let payments: Result<Vec<Value>, RouteStorageError> = rows
        .iter()
        .map(|row| {
            let obj = row.as_object().ok_or_else(|| {
                RouteStorageError::new(
                    "database_integrity",
                    "payment row must be object",
                    false,
                    None,
                    None,
                )
            })?;
            let credit_micro = req_i64(obj, "credit_micro")?;
            Ok(json!({
                "id": req_str(obj, "id")?,
                "user_id": req_str(obj, "user_id")?,
                "provider": req_str(obj, "provider")?,
                "provider_id": opt_str(obj, "provider_id"),
                "amount_minor": req_i64(obj, "amount_minor")?,
                "currency": req_str(obj, "currency")?,
                "credit_micro": credit_micro,
                "credit_credits": micro_to_credits(credit_micro),
                "status": req_str(obj, "status")?,
                "created_at": req_i64(obj, "created_at")?,
                "settled_at": req_i64(obj, "settled_at")?,
            }))
        })
        .collect();

    let payments = match payments {
        Ok(items) => items,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };

    v4_conditional_read_response(
        method,
        headers,
        &json!({
            "payments": payments,
            "limit": limit,
            "offset": offset,
        }),
        request_id,
    )
}
