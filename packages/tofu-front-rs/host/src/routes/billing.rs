//! Native Rust handlers for billing wallet, ledger, redeem-code, payment,
//! and admin/customer billing write routes (mirrors `routes/api_v1/billing.py`
//! + `lib/billing/`):
//! - `GET` / `HEAD` `/api/v4/billing/wallet`
//! - `GET` / `HEAD` `/api/v4/billing/ledger`
//! - `GET` / `HEAD` `/api/v4/billing/redeem-codes`
//! - `POST` `/api/v4/billing/redeem-codes` (admin)
//! - `GET` / `HEAD` `/api/v4/billing/payments`
//! - `POST` `/api/v4/billing/redeem`
//! - `POST` `/api/v4/billing/deposit` (admin)
//! - `POST` `/api/v4/billing/debit` (admin)
//! - `PUT` `/api/v4/billing/pricing` (admin; updates `data/config/pricing.json`
//!   `default_margin` atomically, hot-reloaded by Python's mtime check)
//!
//! Intentionally kept proxied to Python:
//! - `GET /api/v4/billing/pricing` (dynamic multi-provider rate card computed
//!   from `lib/pricing/` single cost engine + `data/config/pricing.json` margin)
//! - `POST /api/v4/billing/{checkout,webhooks/stripe,webhooks/alipay}`
//!   (external Stripe/Alipay checkout/webhooks)
//! - `GET /api/v4/usage` and `GET /api/v4/usage/summary` (read Python's
//!   in-process `lib/usage_tracker.py` telemetry buffer mutated on every proxied
//!   request and flushed lazily every 30s)

use crate::auth::AuthContext;
use crate::routes::{
    is_strict_int, now_seconds, optional_int, optional_str, parse_json_body, query_param,
    random_hex, require_owner_id, require_str, sha256_hex, sort_json_value,
    update_json_file_atomic, v4_bad_request, v4_conditional_read_response, v4_forbidden,
    v4_json_response, v4_not_found, v4_storage_problem, v4_unauthorized, NativeRoutes,
    RouteStorageError,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::path::Path;

const MICRO_PER_CREDIT: f64 = 1_000_000.0;
const MAX_AMOUNT_MICRO: i64 = 10_000_000_000_000;
const REDEEM_STATUSES: [&str; 3] = ["all", "redeemed", "unredeemed"];
const DEPOSIT_KINDS: [&str; 4] = ["topup", "bonus", "refund", "adjust_credit"];
const REDEEM_ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";

enum BillingRoute {
    Wallet,
    Ledger,
    RedeemCodes,
    Payments,
    Redeem,
    Deposit,
    Debit,
    Pricing,
}

fn match_route(path: &str) -> Option<BillingRoute> {
    match path {
        "/api/v4/billing/wallet" => Some(BillingRoute::Wallet),
        "/api/v4/billing/ledger" => Some(BillingRoute::Ledger),
        "/api/v4/billing/redeem-codes" => Some(BillingRoute::RedeemCodes),
        "/api/v4/billing/payments" => Some(BillingRoute::Payments),
        "/api/v4/billing/redeem" => Some(BillingRoute::Redeem),
        "/api/v4/billing/deposit" => Some(BillingRoute::Deposit),
        "/api/v4/billing/debit" => Some(BillingRoute::Debit),
        "/api/v4/billing/pricing" => Some(BillingRoute::Pricing),
        _ => None,
    }
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    match match_route(path) {
        Some(
            BillingRoute::Redeem
            | BillingRoute::Deposit
            | BillingRoute::Debit
            | BillingRoute::RedeemCodes,
        ) => *method == Method::POST,
        Some(BillingRoute::Pricing) => *method == Method::PUT,
        _ => false,
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    match match_route(path)? {
        BillingRoute::Wallet => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            Some(handle_wallet(routes, method, path, query, headers, principal, request_id).await)
        }
        BillingRoute::Ledger => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            Some(handle_ledger(routes, method, path, query, headers, principal, request_id).await)
        }
        BillingRoute::RedeemCodes => match *method {
            Method::GET | Method::HEAD => Some(
                handle_redeem_codes(routes, method, path, query, headers, principal, request_id)
                    .await,
            ),
            Method::POST => Some(
                handle_mint_codes(routes, method, path, headers, body, principal, request_id).await,
            ),
            _ => None,
        },
        BillingRoute::Payments => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            Some(handle_payments(routes, method, path, query, headers, principal, request_id).await)
        }
        BillingRoute::Redeem => {
            if *method != Method::POST {
                return None;
            }
            Some(
                handle_redeem(
                    routes, method, path, query, headers, body, principal, request_id,
                )
                .await,
            )
        }
        BillingRoute::Deposit => {
            if *method != Method::POST {
                return None;
            }
            Some(handle_deposit(routes, method, path, headers, body, principal, request_id).await)
        }
        BillingRoute::Debit => {
            if *method != Method::POST {
                return None;
            }
            Some(handle_debit(routes, method, path, headers, body, principal, request_id).await)
        }
        BillingRoute::Pricing => {
            if *method != Method::PUT {
                return None;
            }
            Some(
                handle_put_pricing(routes, method, path, headers, body, principal, request_id)
                    .await,
            )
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

// ── Billing write helpers & handlers ───────────────────────────────────

fn billing_enabled(data_dir: &Path) -> bool {
    if let Ok(raw) = std::env::var("TOFU_RELAY_BILLING") {
        if !raw.is_empty() {
            return matches!(
                raw.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            );
        }
    }
    let relay_path = data_dir.join("config").join("relay.json");
    if let Ok(raw) = std::fs::read_to_string(relay_path) {
        if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&raw) {
            if let Some(val) = obj.get("billing_enabled") {
                return match val {
                    Value::Bool(b) => *b,
                    Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
                    Value::String(s) => !s.is_empty(),
                    Value::Null => false,
                    Value::Array(a) => !a.is_empty(),
                    Value::Object(o) => !o.is_empty(),
                };
            }
        }
    }
    true
}

fn billing_disabled_response(method: &Method, path: &str, request_id: &str) -> Response<BoxBody> {
    v4_not_found(
        method,
        "Billing is disabled on this relay (agent-only mode). Users supply their own model endpoint; no credits are charged.",
        path,
        request_id,
    )
}

fn require_admin(
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Result<(), Box<Response<BoxBody>>> {
    if require_owner_id(principal).is_none() {
        return Err(Box::new(v4_unauthorized(method, path, request_id)));
    }
    if principal.is_none_or(|ctx| !ctx.has_scope("admin")) {
        return Err(Box::new(v4_forbidden(
            method,
            "admin scope required",
            path,
            request_id,
        )));
    }
    Ok(())
}

fn require_int_range(
    body: &Map<String, Value>,
    field: &str,
    min_val: i64,
    max_val: i64,
) -> Result<i64, String> {
    let Some(val) = body.get(field) else {
        return Err(format!("{field} is required"));
    };
    if val.is_null() {
        return Err(format!("{field} is required"));
    }
    let Some(num) = is_strict_int(val) else {
        return Err(format!("{field} must be an integer"));
    };
    if num < min_val {
        return Err(format!("{field} must be >= {min_val}"));
    }
    if num > max_val {
        return Err(format!("{field} must be <= {max_val}"));
    }
    Ok(num)
}

fn wallet_snapshot_value(obj: &Map<String, Value>) -> Result<Value, RouteStorageError> {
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
}

fn stable_wallet_id(prefix: &str, parts: &[&str]) -> String {
    let joined = parts.join("\0");
    let digest = sha256_hex(joined.as_bytes());
    format!("{prefix}{}", &digest[..32])
}

fn stable_json_id(prefix: &str, value: &Value) -> String {
    let sorted = sort_json_value(value);
    let encoded = serde_json::to_string(&sorted).unwrap_or_else(|_| "{}".to_owned());
    format!("{prefix}{}", sha256_hex(encoded.as_bytes()))
}

fn gen_redeem_code() -> Result<String, String> {
    let hex = random_hex(16)?;
    let bytes = hex.as_bytes();
    let mut out = String::with_capacity(5 + 16);
    out.push_str("TOFU-");
    for i in 0..16 {
        let hi = (bytes[i * 2] as char).to_digit(16).unwrap_or(0) as u8;
        let lo = (bytes[i * 2 + 1] as char).to_digit(16).unwrap_or(0) as u8;
        let b = (hi << 4) | lo;
        out.push(REDEEM_ALPHABET[(b as usize) % REDEEM_ALPHABET.len()] as char);
    }
    Ok(out)
}

fn default_pricing_doc() -> Value {
    json!({
        "version": 1,
        "currency": "USD",
        "default_margin": 0.20,
        "default_model": {
            "input_per_mtok_micro": 3_000_000,
            "output_per_mtok_micro": 15_000_000,
            "cache_read_per_mtok_micro": 300_000,
            "cache_write_per_mtok_micro": 3_750_000,
        },
        "models": {
            "gpt-4o": {
                "input_per_mtok_micro": 2_500_000,
                "output_per_mtok_micro": 10_000_000,
            },
            "gpt-4o-mini": {
                "input_per_mtok_micro": 150_000,
                "output_per_mtok_micro": 600_000,
            },
            "gpt-4-turbo": {
                "input_per_mtok_micro": 10_000_000,
                "output_per_mtok_micro": 30_000_000,
            },
            "claude-3-5-sonnet": {
                "input_per_mtok_micro": 3_000_000,
                "output_per_mtok_micro": 15_000_000,
                "cache_read_per_mtok_micro": 300_000,
                "cache_write_per_mtok_micro": 3_750_000,
            },
            "claude-3-5-haiku": {
                "input_per_mtok_micro": 800_000,
                "output_per_mtok_micro": 4_000_000,
            },
            "claude-3-opus": {
                "input_per_mtok_micro": 15_000_000,
                "output_per_mtok_micro": 75_000_000,
            },
            "local": {
                "input_per_mtok_micro": 0,
                "output_per_mtok_micro": 0,
            },
        },
    })
}

async fn fetch_wallet_value(
    routes: &NativeRoutes,
    user_id: &str,
) -> Result<Value, RouteStorageError> {
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::String(user_id.to_owned()));
    let raw = routes.query("billing.wallet.get", payload).await?;
    let Some(obj) = raw.as_object() else {
        return Err(RouteStorageError::new(
            "database_integrity",
            "billing.wallet.get returned non-object",
            false,
            None,
            None,
        ));
    };
    wallet_snapshot_value(obj)
}

async fn tenant_user_exists(
    routes: &NativeRoutes,
    user_id: &str,
) -> Result<bool, RouteStorageError> {
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::String(user_id.to_owned()));
    let raw = routes.query("tenant.user.get", payload).await?;
    Ok(raw.as_object().is_some_and(|o| !o.is_empty()))
}

#[allow(clippy::too_many_arguments)]
async fn handle_redeem(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    if !billing_enabled(&routes.data_dir()) {
        return billing_disabled_response(method, path, request_id);
    }
    let user_id = match resolve_target_user(method, path, query, principal, request_id) {
        Ok(id) => id,
        Err(resp) => return *resp,
    };
    if user_id.is_empty() {
        return v4_bad_request(
            method,
            "No wallet for this principal — log in as a multi-user account first.",
            path,
            request_id,
        );
    }
    let parsed = match parse_json_body(body, headers, false, false, Some(&["code"])) {
        Ok(map) => map,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let code = match require_str(&parsed, "code", Some(64)) {
        Ok(c) => c,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let identity = json!({"code": code, "user_id": user_id});
    let full_ledger_id = stable_json_id("led_", &identity);
    let ledger_id = full_ledger_id[..full_ledger_id.len().min(36)].to_owned();
    let cmd_suffix = match random_hex(12) {
        Ok(s) => s,
        Err(msg) => {
            let err = RouteStorageError::new("database_unavailable", msg, true, Some(100), None);
            return v4_storage_problem(method, &err, path, request_id, false);
        }
    };
    let mut payload = Map::new();
    payload.insert("code".to_owned(), Value::String(code.clone()));
    payload.insert("user_id".to_owned(), Value::String(user_id));
    payload.insert("redeemed_at".to_owned(), Value::from(now_seconds() as i64));
    payload.insert("ledger_id".to_owned(), Value::String(ledger_id));

    let res = match routes
        .command(
            "billing.redeem_code.apply",
            payload,
            Some(format!("billing_redeem_cmd_{cmd_suffix}")),
        )
        .await
    {
        Ok(val) => val,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let status = res.get("status").and_then(Value::as_str).unwrap_or("");
    match status {
        "not_found" => return v4_not_found(method, "No such code", path, request_id),
        "already_redeemed" => {
            return v4_bad_request(method, "Code already redeemed", path, request_id)
        }
        "expired" => return v4_bad_request(method, "Code expired", path, request_id),
        "redeemed" => {}
        _ => {
            let err = RouteStorageError::new(
                "database_integrity",
                "Unexpected redemption result",
                false,
                None,
                None,
            );
            return v4_storage_problem(method, &err, path, request_id, false);
        }
    }
    let Some(wallet_obj) = res.get("wallet").and_then(Value::as_object) else {
        let err = RouteStorageError::new(
            "database_integrity",
            "billing.redeem_code.apply missing wallet",
            false,
            None,
            None,
        );
        return v4_storage_problem(method, &err, path, request_id, false);
    };
    let Some(code_obj) = res.get("code").and_then(Value::as_object) else {
        let err = RouteStorageError::new(
            "database_integrity",
            "billing.redeem_code.apply missing code",
            false,
            None,
            None,
        );
        return v4_storage_problem(method, &err, path, request_id, false);
    };
    let wallet = match wallet_snapshot_value(wallet_obj) {
        Ok(w) => w,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let amount = match req_i64(code_obj, "amount_micro") {
        Ok(a) => a,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "wallet": wallet,
            "redeemed": {
                "code": code,
                "amount_micro": amount,
                "amount_credits": micro_to_credits(amount),
            }
        }),
        request_id,
    )
}

async fn handle_deposit(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    if let Err(resp) = require_admin(method, path, principal, request_id) {
        return *resp;
    }
    if !billing_enabled(&routes.data_dir()) {
        return billing_disabled_response(method, path, request_id);
    }
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["amount_micro", "kind", "note", "user_id"]),
    ) {
        Ok(map) => map,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let user_id = match require_str(&parsed, "user_id", Some(64)) {
        Ok(u) => u,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let amount_micro = match require_int_range(&parsed, "amount_micro", 1, MAX_AMOUNT_MICRO) {
        Ok(a) => a,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let note = match optional_str(&parsed, "note", "", Some(200)) {
        Ok(n) => n,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let kind = match optional_str(&parsed, "kind", "bonus", Some(20)) {
        Ok(k) => k,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    if !DEPOSIT_KINDS.contains(&kind.as_str()) {
        return v4_bad_request(method, &format!("Bad kind: '{kind}'"), path, request_id);
    }
    match tenant_user_exists(routes, &user_id).await {
        Ok(true) => {}
        Ok(false) => return v4_not_found(method, "user not found", path, request_id),
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    }
    let ref_id = match random_hex(12) {
        Ok(r) => r,
        Err(msg) => {
            let err = RouteStorageError::new("database_unavailable", msg, true, Some(100), None);
            return v4_storage_problem(method, &err, path, request_id, false);
        }
    };
    let ledger_id = stable_wallet_id("led_", &[&user_id, &kind, "admin", &ref_id]);
    let command_id = stable_wallet_id(
        "cmd_",
        &["billing.apply", &user_id, &kind, "admin", &ref_id],
    );
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::String(user_id.clone()));
    payload.insert("amount_micro".to_owned(), Value::from(amount_micro));
    payload.insert("kind".to_owned(), Value::String(kind));
    payload.insert("ref_type".to_owned(), Value::String("admin".to_owned()));
    payload.insert("ref_id".to_owned(), Value::String(ref_id));
    payload.insert("note".to_owned(), Value::String(note));
    payload.insert("allow_negative".to_owned(), Value::Bool(false));
    payload.insert("ledger_id".to_owned(), Value::String(ledger_id));

    if let Err(err) = routes
        .command("billing.wallet.apply", payload, Some(command_id))
        .await
    {
        return v4_storage_problem(method, &err, path, request_id, false);
    }
    let wallet = match fetch_wallet_value(routes, &user_id).await {
        Ok(w) => w,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    v4_json_response(method, StatusCode::CREATED, &wallet, request_id)
}

async fn handle_debit(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    if let Err(resp) = require_admin(method, path, principal, request_id) {
        return *resp;
    }
    if !billing_enabled(&routes.data_dir()) {
        return billing_disabled_response(method, path, request_id);
    }
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["allow_negative", "amount_micro", "note", "user_id"]),
    ) {
        Ok(map) => map,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let user_id = match require_str(&parsed, "user_id", Some(64)) {
        Ok(u) => u,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let amount_micro = match require_int_range(&parsed, "amount_micro", 1, MAX_AMOUNT_MICRO) {
        Ok(a) => a,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let note = match optional_str(&parsed, "note", "", Some(200)) {
        Ok(n) => n,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let allow_negative = match parsed.get("allow_negative") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    };
    match tenant_user_exists(routes, &user_id).await {
        Ok(true) => {}
        Ok(false) => return v4_not_found(method, "user not found", path, request_id),
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    }
    let ref_id = match random_hex(12) {
        Ok(r) => r,
        Err(msg) => {
            let err = RouteStorageError::new("database_unavailable", msg, true, Some(100), None);
            return v4_storage_problem(method, &err, path, request_id, false);
        }
    };
    let ledger_id = stable_wallet_id("led_", &[&user_id, "adjust_debit", "admin", &ref_id]);
    let command_id = stable_wallet_id(
        "cmd_",
        &["billing.apply", &user_id, "adjust_debit", "admin", &ref_id],
    );
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::String(user_id.clone()));
    payload.insert("amount_micro".to_owned(), Value::from(-amount_micro));
    payload.insert("kind".to_owned(), Value::String("adjust_debit".to_owned()));
    payload.insert("ref_type".to_owned(), Value::String("admin".to_owned()));
    payload.insert("ref_id".to_owned(), Value::String(ref_id));
    payload.insert("note".to_owned(), Value::String(note));
    payload.insert("allow_negative".to_owned(), Value::Bool(allow_negative));
    payload.insert("ledger_id".to_owned(), Value::String(ledger_id));

    let res = match routes
        .command("billing.wallet.apply", payload, Some(command_id))
        .await
    {
        Ok(val) => val,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    if res.get("insufficient").and_then(Value::as_bool) == Some(true) {
        return v4_bad_request(
            method,
            "insufficient funds (set allow_negative=true to override)",
            path,
            request_id,
        );
    }
    let wallet = match fetch_wallet_value(routes, &user_id).await {
        Ok(w) => w,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    v4_json_response(method, StatusCode::CREATED, &wallet, request_id)
}

async fn handle_mint_codes(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    if let Err(resp) = require_admin(method, path, principal, request_id) {
        return *resp;
    }
    if !billing_enabled(&routes.data_dir()) {
        return billing_disabled_response(method, path, request_id);
    }
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["amount_micro", "batch", "count", "expires_in_days", "note"]),
    ) {
        Ok(map) => map,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let count = match require_int_range(&parsed, "count", 1, 10_000) {
        Ok(c) => c as usize,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let amount_micro = match require_int_range(&parsed, "amount_micro", 1, MAX_AMOUNT_MICRO) {
        Ok(a) => a,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let expires_in_days =
        match optional_int(&parsed, "expires_in_days", Some(0), Some(0), Some(3650)) {
            Ok(d) => d.unwrap_or(0),
            Err(msg) => return v4_bad_request(method, &msg, path, request_id),
        };
    let now = now_seconds() as i64;
    let raw_batch = match optional_str(&parsed, "batch", "", Some(80)) {
        Ok(b) => b,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let batch = if raw_batch.is_empty() {
        format!("batch_{now}")
    } else {
        raw_batch
    };
    let note = match optional_str(&parsed, "note", "", Some(200)) {
        Ok(n) => n,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let created_by = principal.map(|ctx| ctx.key_id.clone()).unwrap_or_default();
    let expires_at = if expires_in_days > 0 {
        now + expires_in_days * 86_400
    } else {
        0
    };

    let mut codes = Vec::with_capacity(count);
    let mut seen = HashSet::with_capacity(count);
    while codes.len() < count {
        let code = match gen_redeem_code() {
            Ok(c) => c,
            Err(msg) => {
                let err =
                    RouteStorageError::new("database_unavailable", msg, true, Some(100), None);
                return v4_storage_problem(method, &err, path, request_id, false);
            }
        };
        if seen.insert(code.clone()) {
            codes.push(code);
        }
    }
    let mut payload = Map::new();
    payload.insert(
        "codes".to_owned(),
        Value::Array(codes.iter().cloned().map(Value::String).collect()),
    );
    payload.insert("amount_micro".to_owned(), Value::from(amount_micro));
    payload.insert("batch".to_owned(), Value::String(batch.clone()));
    payload.insert("created_by".to_owned(), Value::String(created_by));
    payload.insert("created_at".to_owned(), Value::from(now));
    payload.insert("expires_at".to_owned(), Value::from(expires_at));
    payload.insert("note".to_owned(), Value::String(note));

    let cmd_id = stable_json_id("billing:redeem:mint:", &Value::Object(payload.clone()));
    let minted = match routes
        .command("billing.redeem_codes.mint", payload, Some(cmd_id))
        .await
    {
        Ok(val) => val,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let out_codes: Vec<Value> = minted
        .get("codes")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|c| {
                    Value::String(
                        c.as_str()
                            .map(str::to_owned)
                            .unwrap_or_else(|| c.to_string()),
                    )
                })
                .collect()
        })
        .unwrap_or_else(|| codes.into_iter().map(Value::String).collect());

    v4_json_response(
        method,
        StatusCode::CREATED,
        &json!({
            "codes": out_codes,
            "batch": batch,
            "amount_micro": amount_micro,
            "amount_credits": micro_to_credits(amount_micro),
            "expires_at": expires_at,
        }),
        request_id,
    )
}

async fn handle_put_pricing(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    // Contract marks `/api/v4/billing/pricing` public for GET, so enforce
    // authenticated admin scope explicitly on PUT!
    if let Err(resp) = require_admin(method, path, principal, request_id) {
        return *resp;
    }
    if !billing_enabled(&routes.data_dir()) {
        return billing_disabled_response(method, path, request_id);
    }
    let parsed = match parse_json_body(body, headers, false, false, Some(&["default_margin"])) {
        Ok(map) => map,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let Some(raw_margin) = parsed.get("default_margin") else {
        return v4_bad_request(method, "default_margin required", path, request_id);
    };
    let margin = match raw_margin {
        Value::Number(n) => match n.as_f64().filter(|f| f.is_finite()) {
            Some(f) => f,
            None => {
                return v4_bad_request(method, "default_margin: must be a number", path, request_id)
            }
        },
        Value::String(s) => match s.trim().parse::<f64>().ok().filter(|f| f.is_finite()) {
            Some(f) => f,
            None => {
                return v4_bad_request(method, "default_margin: must be a number", path, request_id)
            }
        },
        Value::Bool(b) => {
            if *b {
                1.0
            } else {
                0.0
            }
        }
        _ => return v4_bad_request(method, "default_margin: must be a number", path, request_id),
    };
    if !(0.0..=100.0).contains(&margin) {
        return v4_bad_request(
            method,
            "default_margin: must be between 0 and 100",
            path,
            request_id,
        );
    }

    let pricing_path = routes.data_dir().join("config").join("pricing.json");
    let saved = tokio::task::spawn_blocking(move || {
        update_json_file_atomic(
            &pricing_path,
            default_pricing_doc(),
            false,
            |current| -> Result<(Option<Value>, Value), String> {
                let mut doc = match current {
                    Value::Null => default_pricing_doc()
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                    Value::Object(obj) => obj,
                    _ => return Err("pricing store is not a JSON object".to_owned()),
                };
                doc.insert("default_margin".to_owned(), json!(margin));
                doc.entry("version".to_owned()).or_insert_with(|| json!(1));
                doc.entry("currency".to_owned())
                    .or_insert_with(|| Value::String("USD".to_owned()));
                let out = Value::Object(doc);
                Ok((Some(out.clone()), out))
            },
        )
    })
    .await;

    let saved_obj = match saved {
        Ok(Ok(Value::Object(obj))) => obj,
        _ => {
            let err = RouteStorageError::new(
                "database_unavailable",
                "Failed to persist pricing configuration",
                true,
                Some(100),
                None,
            );
            return v4_storage_problem(method, &err, path, request_id, false);
        }
    };

    v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "currency": saved_obj.get("currency").cloned().unwrap_or_else(|| json!("USD")),
            "default_margin": saved_obj.get("default_margin").cloned().unwrap_or_else(|| json!(0.0)),
            "default_model": saved_obj.get("default_model").cloned().unwrap_or_else(|| json!({})),
            "models": saved_obj.get("models").cloned().unwrap_or_else(|| json!({})),
            "version": saved_obj.get("version").cloned().unwrap_or_else(|| json!(1)),
            "unit": "micro_credits_per_mtok",
            "note": "Per-model rates are read-only here; they are authoritative in lib/pricing.py. Only default_margin is editable.",
        }),
        request_id,
    )
}
