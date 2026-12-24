//! Native Rust handlers for ALL API v4 billing routes (13/13 = 100% of
//! `packages/tofu-front-rs/host/src/routes` + `packages/tofu-business-domains/src/billing/`):
//! - `GET` / `HEAD` `/api/v4/billing/wallet`
//! - `GET` / `HEAD` `/api/v4/billing/ledger`
//! - `GET` / `HEAD` `/api/v4/billing/redeem-codes`
//! - `POST` `/api/v4/billing/redeem-codes` (admin)
//! - `GET` / `HEAD` `/api/v4/billing/payments`
//! - `POST` `/api/v4/billing/redeem`
//! - `POST` `/api/v4/billing/deposit` (admin)
//! - `POST` `/api/v4/billing/debit` (admin)
//! - `GET` / `HEAD` `/api/v4/billing/pricing` (public rate card)
//! - `PUT` `/api/v4/billing/pricing` (admin margin update)
//! - `POST` `/api/v4/billing/webhooks/stripe` (public HMAC-SHA256 webhook)
//! - `POST` `/api/v4/billing/webhooks/alipay` (public RSA2 PKCS#1 v1.5 SHA-256 webhook)
//! - `POST` `/api/v4/billing/checkout` (Alipay RSA2 + validation native; live Stripe HTTPS falls through)

use crate::auth::AuthContext;
use crate::routes::database_panel::read_regular_nofollow_to_string_bounded;
use crate::routes::{
    is_strict_int, local_now, now_seconds, optional_int, optional_str, parse_json_body, pricing,
    query_param, random_hex, require_owner_id, require_str, rsa2, sha256_hex, sort_json_value,
    update_json_file_atomic, v4_bad_request, v4_conditional_read_response, v4_forbidden,
    v4_internal_error, v4_json_response, v4_not_found, v4_problem_with_code, v4_storage_problem,
    v4_unauthorized, NativeRoutes, RouteStorageError,
};
use crate::{full_body, BoxBody};
use bytes::Bytes;
use hmac::{Hmac, Mac};
use http::header::{HeaderValue, CACHE_CONTROL, CONTENT_LENGTH, CONTENT_TYPE};
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use sha2::Sha256;
use std::collections::{BTreeMap, HashSet};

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
    StripeWebhook,
    AlipayWebhook,
    Checkout,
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
        "/api/v4/billing/webhooks/stripe" => Some(BillingRoute::StripeWebhook),
        "/api/v4/billing/webhooks/alipay" => Some(BillingRoute::AlipayWebhook),
        "/api/v4/billing/checkout" => Some(BillingRoute::Checkout),
        _ => None,
    }
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    match match_route(path) {
        Some(
            BillingRoute::Redeem
            | BillingRoute::Deposit
            | BillingRoute::Debit
            | BillingRoute::RedeemCodes
            | BillingRoute::StripeWebhook
            | BillingRoute::AlipayWebhook
            | BillingRoute::Checkout,
        ) => *method == Method::POST,
        Some(BillingRoute::Pricing) => *method == Method::PUT,
        _ => false,
    }
}
#[inline(never)]
pub(crate) fn handle<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    path: &'a str,
    query: Option<&'a str>,
    headers: &'a HeaderMap,
    body: &'a [u8],
    principal: Option<&'a AuthContext>,
    request_id: &'a str,
) -> crate::routes::DispatchFuture<'a> {
    Box::pin(handle_inner(
        routes, method, path, query, headers, body, principal, request_id,
    ))
}

async fn handle_inner(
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
        BillingRoute::Pricing => match *method {
            Method::GET | Method::HEAD => {
                Some(handle_get_pricing(routes, method, headers, request_id).await)
            }
            Method::PUT => Some(
                handle_put_pricing(routes, method, path, headers, body, principal, request_id)
                    .await,
            ),
            _ => None,
        },
        BillingRoute::StripeWebhook => {
            if *method != Method::POST {
                return None;
            }
            Some(handle_stripe_webhook(routes, method, path, headers, body, request_id).await)
        }
        BillingRoute::AlipayWebhook => {
            if *method != Method::POST {
                return None;
            }
            Some(handle_alipay_webhook(routes, method, body).await)
        }
        BillingRoute::Checkout => {
            if *method != Method::POST {
                return None;
            }
            handle_checkout(
                routes, method, path, query, headers, body, principal, request_id,
            )
            .await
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

    use tofu_contracts::account_read::{AccountReadAccess, WALLET_GET};
    if let (Some(owner), AccountReadAccess::Admin) =
        (require_owner_id(principal), billing_read_access(query))
    {
        bind_sqlite_billing_read(routes, owner, AccountReadAccess::Admin, &mut payload);
    }

    let raw = match routes.query(WALLET_GET, payload).await {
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

    if let Some(owner) = require_owner_id(principal) {
        bind_sqlite_billing_read(routes, owner, billing_read_access(query), &mut payload);
    }

    let raw = match routes
        .query(tofu_contracts::account_read::LEDGER_LIST, payload)
        .await
    {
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

fn billing_read_access(query: Option<&str>) -> tofu_contracts::account_read::AccountReadAccess {
    use tofu_contracts::account_read::AccountReadAccess;
    if query_param(query, "user_id").is_some_and(|id| !id.trim().is_empty()) {
        AccountReadAccess::Admin
    } else {
        AccountReadAccess::OwnAccount
    }
}

fn bind_sqlite_billing_read(
    routes: &NativeRoutes,
    owner: i64,
    access: tofu_contracts::account_read::AccountReadAccess,
    payload: &mut Map<String, Value>,
) {
    if routes.store.bound_sqlite_owner().is_some() {
        use tofu_contracts::account_read::{AccountReadScope, BILLING_SCOPE_FIELD};
        let scope = AccountReadScope {
            owner_user_id: owner as u64,
            access,
        };
        payload.insert(BILLING_SCOPE_FIELD.into(), json!(scope));
    }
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
    use tofu_contracts::account_read::{AccountReadAccess, REDEEM_CODE_LIST};
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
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

    bind_sqlite_billing_read(routes, owner, AccountReadAccess::Admin, &mut payload);
    let raw = match routes.query(REDEEM_CODE_LIST, payload).await {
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
    use tofu_contracts::account_read::PAYMENT_LIST;
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let user_id = match resolve_target_user(method, path, query, principal, request_id) {
        Ok(id) if !id.is_empty() => id,
        Ok(_) => {
            return v4_forbidden(
                method,
                "An authenticated billing account is required",
                path,
                request_id,
            )
        }
        Err(resp) => return *resp,
    };
    let access = billing_read_access(query);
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

    bind_sqlite_billing_read(routes, owner, access, &mut payload);
    let raw = match routes.query(PAYMENT_LIST, payload).await {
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

pub(super) async fn billing_enabled_async(data_dir: std::path::PathBuf) -> bool {
    if let Ok(raw) = std::env::var("TOFU_RELAY_BILLING") {
        if !raw.is_empty() {
            return matches!(
                raw.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            );
        }
    }
    let relay_path = data_dir.join("config").join("relay.json");
    if let Ok(Ok(raw)) = crate::spawn_blocking(move || {
        read_regular_nofollow_to_string_bounded(&relay_path, crate::MAX_NATIVE_JSON_BODY_BYTES)
    })
    .await
    {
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
    if !billing_enabled_async(routes.data_dir()).await {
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
    if !billing_enabled_async(routes.data_dir()).await {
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
    if !billing_enabled_async(routes.data_dir()).await {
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
    if !billing_enabled_async(routes.data_dir()).await {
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
    if !billing_enabled_async(routes.data_dir()).await {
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
    let saved = crate::spawn_blocking(move || {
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
            "note": "Per-model rates are read-only here; they are authoritative in packages/tofu-core-utils/src/pricing/. Only default_margin is editable.",
        }),
        request_id,
    )
}

pub(super) async fn read_default_margin_async(data_dir: std::path::PathBuf) -> f64 {
    let pricing_path = data_dir.join("config").join("pricing.json");
    if let Ok(Ok(text)) = crate::spawn_blocking(move || {
        read_regular_nofollow_to_string_bounded(&pricing_path, crate::MAX_NATIVE_JSON_BODY_BYTES)
    })
    .await
    {
        if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&text) {
            if let Some(m) = obj.get("default_margin").and_then(Value::as_f64) {
                if m.is_finite() && (0.0..=100.0).contains(&m) {
                    return m;
                }
            }
        }
    }
    0.0
}

async fn handle_get_pricing(
    routes: &NativeRoutes,
    method: &Method,
    headers: &HeaderMap,
    request_id: &str,
) -> Response<BoxBody> {
    let data_dir = routes.data_dir();
    let (enabled, default_margin, pdata) = tokio::join!(
        billing_enabled_async(data_dir.clone()),
        read_default_margin_async(data_dir),
        pricing::load_pricing_data(routes),
    );
    let usd_to_cny = pdata
        .get("usdToCny")
        .cloned()
        .unwrap_or_else(|| json!(pricing::DEFAULT_USD_CNY_RATE));
    let card = pricing::build_rate_card();
    let data = json!({
        "billing_enabled": enabled,
        "currency": "mixed",
        "usd_to_cny": usd_to_cny,
        "default_margin": default_margin,
        "models": card.get("models").cloned().unwrap_or_else(|| json!({})),
        "providers": card.get("providers").cloned().unwrap_or_else(|| json!({})),
        "version": 2,
        "unit": "currency_per_million_tokens",
        "notes": "A tier is selected once from complete prompt tokens; input, output, cache write and cache read share that tier. Final debit applies the configured relay margin.",
    });
    v4_conditional_read_response(method, headers, &data, request_id)
}

// ── Payment webhooks & checkout (Stripe + Alipay RSA2) ───────────────

pub(super) async fn read_payments_settings_async(
    config_dir: std::path::PathBuf,
) -> Map<String, Value> {
    let p = config_dir.join("payments.json");
    crate::spawn_blocking(move || {
        read_regular_nofollow_to_string_bounded(&p, crate::MAX_NATIVE_JSON_BODY_BYTES)
    })
    .await
    .ok()
    .and_then(Result::ok)
    .and_then(|t| serde_json::from_str::<Value>(&t).ok())
    .and_then(|v| v.as_object().cloned())
    .unwrap_or_default()
}

fn stable_payment_id(prefix: &str, parts: &[&str]) -> String {
    let joined = parts.join("\0");
    let digest = sha256_hex(joined.as_bytes());
    format!("{prefix}{}", &digest[..32])
}

fn payment_command_id(operation: &str, payload: &Map<String, Value>) -> String {
    let sorted = sort_json_value(&Value::Object(payload.clone()));
    let encoded = serde_json::to_string(&sorted).unwrap_or_else(|_| "{}".to_owned());
    let body_hash = sha256_hex(encoded.as_bytes());
    stable_payment_id("cmd_", &[operation, &body_hash])
}

fn credit_micro_for_minor(settings: &Map<String, Value>, amount_minor: i64) -> i64 {
    let ratio = settings
        .get("credit_per_minor_unit")
        .and_then(Value::as_f64)
        .filter(|&v| v.is_finite() && v > 0.0)
        .unwrap_or(1.0);
    ((amount_minor as f64) * ratio * 10_000.0).round() as i64
}

fn verify_stripe_signature(payload: &[u8], sig_header: &str, secret: &str) -> bool {
    if sig_header.is_empty() || secret.is_empty() {
        return false;
    }
    let mut timestamps = Vec::new();
    let mut signatures = Vec::new();
    for item in sig_header.split(',') {
        let Some((name, value)) = item.trim().split_once('=') else {
            return false;
        };
        if name == "t" {
            timestamps.push(value);
        } else if name == "v1" {
            signatures.push(value);
        }
    }
    if timestamps.len() != 1 || signatures.is_empty() {
        return false;
    }
    let ts_str = timestamps[0];
    if !ts_str.is_ascii() || ts_str.is_empty() || !ts_str.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let Ok(ts) = ts_str.parse::<i64>() else {
        return false;
    };
    let now = now_seconds() as i64;
    if (ts - now).abs() > 300 {
        return false;
    }
    let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(secret.as_bytes()) else {
        return false;
    };
    mac.update(ts_str.as_bytes());
    mac.update(b".");
    mac.update(payload);
    let expected = hex::encode(mac.finalize().into_bytes());
    let exp_bytes = expected.as_bytes();
    signatures.into_iter().any(|sig| {
        if !sig.is_ascii() || sig.len() != exp_bytes.len() {
            return false;
        }
        let mut diff = 0u8;
        for (&a, &b) in exp_bytes.iter().zip(sig.as_bytes().iter()) {
            diff |= a ^ b;
        }
        diff == 0
    })
}

fn validate_currency_code(raw: Option<&Value>) -> Result<String, &'static str> {
    let Some(Value::String(s)) = raw else {
        return Err("expected currency code");
    };
    if s.len() != 3 || !s.is_ascii() || !s.bytes().all(|b| b.is_ascii_alphabetic()) {
        return Err("expected currency code");
    }
    Ok(s.to_ascii_uppercase())
}

enum StripeEventOutcome {
    Note(&'static str),
    Paid {
        user_id: String,
        provider_id: String,
        amount_minor: i64,
        currency: String,
        payment_id: String,
        checkout_session_id: String,
    },
}

fn parse_stripe_payment_facts(event: &Value) -> Result<StripeEventOutcome, &'static str> {
    let Some(ev_obj) = event.as_object() else {
        return Err("expected an event object with a string type");
    };
    let Some(event_type) = ev_obj.get("type").and_then(Value::as_str) else {
        return Err("expected an event object with a string type");
    };
    let checkout = matches!(
        event_type,
        "checkout.session.completed" | "checkout.session.async_payment_succeeded"
    );
    if event_type != "payment_intent.succeeded" && !checkout {
        return Ok(StripeEventOutcome::Note("unhandled_event"));
    }
    let Some(obj) = ev_obj
        .get("data")
        .and_then(Value::as_object)
        .and_then(|d| d.get("object"))
        .and_then(Value::as_object)
    else {
        return Err("expected a payment object");
    };
    if checkout {
        if obj.get("mode").and_then(Value::as_str) != Some("payment") {
            return Ok(StripeEventOutcome::Note("unsupported_checkout_mode"));
        }
        if obj.get("payment_status").and_then(Value::as_str) != Some("paid") {
            return Ok(StripeEventOutcome::Note("payment_not_paid"));
        }
    }
    let session_id = if checkout {
        let Some(sid) = obj.get("id").and_then(Value::as_str) else {
            return Err("expected Checkout Session identity");
        };
        if !sid.starts_with("cs_") || sid.len() <= 3 {
            return Err("expected Checkout Session identity");
        }
        sid.to_owned()
    } else {
        String::new()
    };
    let empty_meta = Map::new();
    let metadata = match obj.get("metadata") {
        None | Some(Value::Null) => &empty_meta,
        Some(Value::Object(m)) => m,
        Some(_) => return Err("expected metadata object"),
    };
    let user_id_val = metadata
        .get("user_id")
        .filter(|v| !v.is_null() && v.as_str() != Some(""))
        .or_else(|| {
            metadata
                .get("tofu_user_id")
                .filter(|v| !v.is_null() && v.as_str() != Some(""))
        });
    let user_id = match user_id_val {
        None => return Ok(StripeEventOutcome::Note("no_user_id")),
        Some(Value::String(s)) => s.clone(),
        Some(_) => return Err("expected string user identity"),
    };
    let payment_id = match metadata.get("tofu_payment_id") {
        None => String::new(),
        Some(Value::String(s)) if s.len() <= 200 => s.clone(),
        _ => return Err("expected local payment identity"),
    };
    let raw_pi = if checkout {
        match obj.get("payment_intent") {
            Some(Value::Object(pi_obj)) => pi_obj.get("id").and_then(Value::as_str),
            Some(Value::String(s)) => Some(s.as_str()),
            _ => None,
        }
    } else {
        obj.get("id").and_then(Value::as_str)
    };
    let Some(provider_id) = raw_pi.filter(|s| s.starts_with("pi_") && s.len() > 3) else {
        return Err("expected PaymentIntent identity");
    };
    let amount_key = if checkout {
        "amount_total"
    } else {
        "amount_received"
    };
    let Some(amount) = obj
        .get(amount_key)
        .and_then(is_strict_int)
        .filter(|&a| a >= 0)
    else {
        return Err("expected nonnegative integer received amount");
    };
    if amount == 0 {
        return Ok(StripeEventOutcome::Note("no_payment_received"));
    }
    let currency = validate_currency_code(obj.get("currency"))?;
    Ok(StripeEventOutcome::Paid {
        user_id,
        provider_id: provider_id.to_owned(),
        amount_minor: amount,
        currency,
        payment_id,
        checkout_session_id: session_id,
    })
}

fn payment_row_matches(
    row: &Map<String, Value>,
    user_id: &str,
    amount_minor: i64,
    currency: &str,
) -> bool {
    let r_user = opt_str(row, "user_id");
    let r_amount = row
        .get("amount_minor")
        .and_then(Value::as_i64)
        .unwrap_or(-1);
    let r_curr = opt_str(row, "currency");
    let r_status = opt_str(row, "status");
    r_user == user_id
        && r_amount == amount_minor
        && r_curr == currency
        && matches!(r_status.as_str(), "pending" | "settled")
}

async fn settle_payment_rpc(
    routes: &NativeRoutes,
    payment_id: &str,
    raw_doc: Value,
) -> Result<(), RouteStorageError> {
    let sorted = sort_json_value(&raw_doc);
    let encoded = serde_json::to_string(&sorted).unwrap_or_else(|_| "{}".to_owned());
    let raw_digest = &sha256_hex(encoded.as_bytes())[..16];
    let ledger_id = stable_payment_id("led_", &["payment", payment_id]);
    let cmd_id = stable_payment_id("cmd_", &["billing.payment.settle", payment_id, raw_digest]);
    let mut payload = Map::new();
    payload.insert(
        "payment_id".to_owned(),
        Value::String(payment_id.to_owned()),
    );
    payload.insert("raw".to_owned(), raw_doc);
    payload.insert("ledger_id".to_owned(), Value::String(ledger_id));
    routes
        .command("billing.payment.settle", payload, Some(cmd_id))
        .await
        .map(|_| ())
}

async fn handle_stripe_webhook(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    request_id: &str,
) -> Response<BoxBody> {
    let settings = read_payments_settings_async(routes.config_dir()).await;
    let secret = settings
        .get("stripe")
        .and_then(Value::as_object)
        .and_then(|s| s.get("webhook_secret"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if secret.is_empty() {
        return v4_problem_with_code(
            method,
            StatusCode::BAD_REQUEST,
            "stripe_not_configured",
            "stripe_not_configured",
            path,
            request_id,
        );
    }
    let sig_header = headers
        .get("stripe-signature")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !verify_stripe_signature(body, sig_header, &secret) {
        return v4_problem_with_code(
            method,
            StatusCode::BAD_REQUEST,
            "bad_signature",
            "bad_signature",
            path,
            request_id,
        );
    }
    let event: Value = match std::str::from_utf8(body)
        .ok()
        .and_then(|s| serde_json::from_str(s).ok())
    {
        Some(v) => v,
        None => {
            return v4_problem_with_code(
                method,
                StatusCode::BAD_REQUEST,
                "malformed_payload",
                "malformed_payload: invalid json",
                path,
                request_id,
            );
        }
    };
    let paid = match parse_stripe_payment_facts(&event) {
        Ok(StripeEventOutcome::Note(note)) => {
            return v4_json_response(method, StatusCode::OK, &json!({"note": note}), request_id);
        }
        Ok(StripeEventOutcome::Paid {
            user_id,
            provider_id,
            amount_minor,
            currency,
            payment_id,
            checkout_session_id,
        }) => (
            user_id,
            provider_id,
            amount_minor,
            currency,
            payment_id,
            checkout_session_id,
        ),
        Err(reason) => {
            let msg = format!("malformed_payload: {reason}");
            return v4_problem_with_code(
                method,
                StatusCode::BAD_REQUEST,
                &msg,
                &msg,
                path,
                request_id,
            );
        }
    };
    let (user_id, provider_id, amount_minor, currency, payment_id, checkout_session_id) = paid;

    let rec_obj: Option<Map<String, Value>> = if !payment_id.is_empty() {
        let mut p = Map::new();
        p.insert("payment_id".to_owned(), Value::String(payment_id));
        p.insert("user_id".to_owned(), Value::String(user_id.clone()));
        p.insert("provider".to_owned(), Value::String("stripe".to_owned()));
        p.insert("provider_id".to_owned(), Value::String(provider_id.clone()));
        p.insert("amount_minor".to_owned(), Value::from(amount_minor));
        p.insert("currency".to_owned(), Value::String(currency.clone()));
        let cid = payment_command_id("billing.payment.bind", &p);
        match routes.command("billing.payment.bind", p, Some(cid)).await {
            Ok(val) if val.get("accepted").and_then(Value::as_bool) == Some(true) => {
                val.get("payment").and_then(Value::as_object).cloned()
            }
            Ok(_) => None,
            Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
        }
    } else {
        let mut fq = Map::new();
        fq.insert("provider".to_owned(), Value::String("stripe".to_owned()));
        fq.insert("provider_id".to_owned(), Value::String(provider_id.clone()));
        let found = match routes.query("billing.payment.find", fq).await {
            Ok(Value::Object(o)) => Some(o),
            Ok(_) => None,
            Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
        };
        let resolved = if found.is_none() && !checkout_session_id.is_empty() {
            let mut lq = Map::new();
            lq.insert("provider".to_owned(), Value::String("stripe".to_owned()));
            lq.insert(
                "provider_id".to_owned(),
                Value::String(checkout_session_id.clone()),
            );
            let legacy = match routes.query("billing.payment.find", lq).await {
                Ok(Value::Object(o)) => Some(o),
                Ok(_) => None,
                Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
            };
            if let Some(leg) = legacy {
                let leg_id = opt_str(&leg, "id");
                let mut bp = Map::new();
                bp.insert("payment_id".to_owned(), Value::String(leg_id));
                bp.insert("user_id".to_owned(), Value::String(user_id.clone()));
                bp.insert("provider".to_owned(), Value::String("stripe".to_owned()));
                bp.insert("provider_id".to_owned(), Value::String(provider_id.clone()));
                bp.insert("amount_minor".to_owned(), Value::from(amount_minor));
                bp.insert("currency".to_owned(), Value::String(currency.clone()));
                bp.insert(
                    "legacy_session_id".to_owned(),
                    Value::String(checkout_session_id),
                );
                let cid = payment_command_id("billing.payment.bind", &bp);
                match routes.command("billing.payment.bind", bp, Some(cid)).await {
                    Ok(val) if val.get("accepted").and_then(Value::as_bool) == Some(true) => {
                        val.get("payment").and_then(Value::as_object).cloned()
                    }
                    Ok(_) => None,
                    Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
                }
            } else {
                None
            }
        } else {
            found
        };
        resolved.filter(|r| payment_row_matches(r, &user_id, amount_minor, &currency))
    };

    let Some(rec) = rec_obj else {
        return v4_problem_with_code(
            method,
            StatusCode::BAD_REQUEST,
            "payment_order_mismatch",
            "payment_order_mismatch",
            path,
            request_id,
        );
    };
    let rec_id = opt_str(&rec, "id");
    let credit_micro = rec.get("credit_micro").and_then(Value::as_i64).unwrap_or(0);
    let mut raw_event = event.as_object().cloned().unwrap_or_default();
    if let Some(cs) = rec
        .get("raw")
        .and_then(Value::as_object)
        .and_then(|r| r.get("checkout_session"))
        .filter(|v| !v.is_null())
    {
        raw_event.insert("checkout_session".to_owned(), cs.clone());
    }
    if let Err(err) = settle_payment_rpc(routes, &rec_id, Value::Object(raw_event)).await {
        return v4_storage_problem(method, &err, path, request_id, false);
    }
    v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "payment_id": rec_id,
            "credit_micro": credit_micro,
        }),
        request_id,
    )
}

fn plain_text_response(
    method: &Method,
    status: StatusCode,
    text: &'static str,
) -> Response<BoxBody> {
    let bytes = text.as_bytes();
    let body = if *method == Method::HEAD {
        full_body(Bytes::new())
    } else {
        full_body(Bytes::from_static(bytes))
    };
    let mut resp = Response::new(body);
    *resp.status_mut() = status;
    resp.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    resp.headers_mut()
        .insert(CONTENT_LENGTH, HeaderValue::from(bytes.len()));
    resp.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

fn alipay_signing_content(params: &BTreeMap<String, String>, notification: bool) -> String {
    params
        .iter()
        .filter(|(k, v)| {
            !v.is_empty() && k.as_str() != "sign" && (!notification || k.as_str() != "sign_type")
        })
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&")
}

fn parse_yuan_to_minor(total_amount: &str) -> Option<i64> {
    if total_amount.is_empty() {
        return None;
    }
    let (whole_s, frac_s) = match total_amount.split_once('.') {
        Some((w, f)) => {
            if f.is_empty() || f.len() > 2 || !f.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            (w, f)
        }
        None => (total_amount, ""),
    };
    if whole_s.is_empty() || !whole_s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let whole: i64 = whole_s.parse().ok()?;
    let frac: i64 = match frac_s.len() {
        0 => 0,
        1 => frac_s.parse::<i64>().ok()? * 10,
        2 => frac_s.parse::<i64>().ok()?,
        _ => return None,
    };
    let minor = whole.checked_mul(100)?.checked_add(frac)?;
    (minor > 0).then_some(minor)
}

async fn handle_alipay_webhook(
    routes: &NativeRoutes,
    method: &Method,
    body: &[u8],
) -> Response<BoxBody> {
    let mut form: BTreeMap<String, String> = BTreeMap::new();
    for (k, v) in url::form_urlencoded::parse(body) {
        let key = k.into_owned();
        if form.contains_key(&key) {
            return plain_text_response(method, StatusCode::BAD_REQUEST, "fail");
        }
        form.insert(key, v.into_owned());
    }
    let settings = read_payments_settings_async(routes.config_dir()).await;
    let Some(ali) = settings.get("alipay").and_then(Value::as_object) else {
        return plain_text_response(method, StatusCode::BAD_REQUEST, "fail");
    };
    let app_id = ali
        .get("app_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let seller_id = ali
        .get("seller_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let pub_pem = ali
        .get("alipay_public_key_pem")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if app_id.is_empty() || seller_id.is_empty() || pub_pem.is_empty() {
        return plain_text_response(method, StatusCode::BAD_REQUEST, "fail");
    }
    let sign = form.get("sign").map(String::as_str).unwrap_or("");
    if sign.is_empty() || form.get("sign_type").map(String::as_str) != Some("RSA2") {
        return plain_text_response(method, StatusCode::BAD_REQUEST, "fail");
    }
    let signed = alipay_signing_content(&form, true);
    if !rsa2::verify_rsa2_pkcs1v15_sha256(sign, signed.as_bytes(), pub_pem) {
        return plain_text_response(method, StatusCode::BAD_REQUEST, "fail");
    }
    if form.get("app_id").map(String::as_str) != Some(app_id)
        || form.get("seller_id").map(String::as_str) != Some(seller_id)
    {
        return plain_text_response(method, StatusCode::BAD_REQUEST, "fail");
    }
    let status_str = form.get("trade_status").map(String::as_str).unwrap_or("");
    if !matches!(status_str, "TRADE_SUCCESS" | "TRADE_FINISHED") {
        return plain_text_response(method, StatusCode::OK, "success");
    }
    let out_trade_no = form.get("out_trade_no").map(String::as_str).unwrap_or("");
    let trade_no = form.get("trade_no").map(String::as_str).unwrap_or("");
    let total_amount = form.get("total_amount").map(String::as_str).unwrap_or("");
    if out_trade_no.is_empty()
        || out_trade_no.len() > 64
        || trade_no.is_empty()
        || trade_no.len() > 64
    {
        return plain_text_response(method, StatusCode::BAD_REQUEST, "fail");
    }
    let Some(amount_minor) = parse_yuan_to_minor(total_amount) else {
        return plain_text_response(method, StatusCode::BAD_REQUEST, "fail");
    };
    let mut fq = Map::new();
    fq.insert("provider".to_owned(), Value::String("alipay".to_owned()));
    fq.insert(
        "provider_id".to_owned(),
        Value::String(out_trade_no.to_owned()),
    );
    let rec = match routes.query("billing.payment.find", fq).await {
        Ok(Value::Object(o)) => o,
        _ => return plain_text_response(method, StatusCode::BAD_REQUEST, "fail"),
    };
    let rec_raw = rec.get("raw").and_then(Value::as_object);
    let matches_local = opt_str(&rec, "currency") == "CNY"
        && rec.get("amount_minor").and_then(Value::as_i64) == Some(amount_minor)
        && matches!(opt_str(&rec, "status").as_str(), "pending" | "settled")
        && rec_raw
            .and_then(|r| r.get("app_id"))
            .and_then(Value::as_str)
            == Some(app_id)
        && rec_raw
            .and_then(|r| r.get("seller_id"))
            .and_then(Value::as_str)
            == Some(seller_id);
    if !matches_local {
        return plain_text_response(method, StatusCode::BAD_REQUEST, "fail");
    }
    let rec_id = opt_str(&rec, "id");
    let raw_form: Map<String, Value> = form
        .into_iter()
        .map(|(k, v)| (k, Value::String(v)))
        .collect();
    if settle_payment_rpc(routes, &rec_id, Value::Object(raw_form))
        .await
        .is_err()
    {
        return plain_text_response(method, StatusCode::INTERNAL_SERVER_ERROR, "fail");
    }
    plain_text_response(method, StatusCode::OK, "success")
}
async fn handle_checkout(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if !billing_enabled_async(routes.data_dir()).await {
        return Some(billing_disabled_response(method, path, request_id));
    }
    let user_id = match resolve_target_user(method, path, query, principal, request_id) {
        Ok(u) => u,
        Err(resp) => return Some(*resp),
    };
    if user_id.is_empty() {
        return Some(v4_problem_with_code(
            method,
            StatusCode::BAD_REQUEST,
            "no_wallet",
            "No wallet for this principal",
            path,
            request_id,
        ));
    }
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&[
            "amount_minor",
            "cancel_url",
            "currency",
            "notify_url",
            "provider",
            "return_url",
        ]),
    ) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let provider = match require_str(&parsed, "provider", Some(20)) {
        Ok(v) => v,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let amount_minor = match parsed.get("amount_minor").and_then(is_strict_int) {
        Some(n) if (1..=10_000_000_000).contains(&n) => n,
        None => {
            return Some(v4_bad_request(
                method,
                "amount_minor is required and must be an integer",
                path,
                request_id,
            ));
        }
        Some(_) => {
            return Some(v4_bad_request(
                method,
                "amount_minor must be between 1 and 10000000000",
                path,
                request_id,
            ));
        }
    };
    let notify_url = match optional_str(&parsed, "notify_url", "", Some(500)) {
        Ok(v) => v,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let return_url = match optional_str(&parsed, "return_url", "", Some(500)) {
        Ok(v) => v,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let settings = read_payments_settings_async(routes.config_dir()).await;

    if provider == "alipay" {
        let ali = settings.get("alipay").and_then(Value::as_object);
        let req_field = |k: &str| {
            ali.and_then(|m| m.get(k))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        };
        let (Some(app_id), Some(seller_id), Some(priv_pem), Some(_pub_pem)) = (
            req_field("app_id"),
            req_field("seller_id"),
            req_field("private_key_pem"),
            req_field("alipay_public_key_pem"),
        ) else {
            return Some(v4_problem_with_code(
                method,
                StatusCode::BAD_REQUEST,
                "not_configured",
                "Alipay not configured — populate data/config/payments.json:alipay.{app_id,seller_id,private_key_pem,alipay_public_key_pem}",
                path,
                request_id,
            ));
        };
        let gateway = req_field("gateway").unwrap_or("https://openapi.alipay.com/gateway.do");
        let host = headers
            .get(http::header::HOST)
            .and_then(|v| v.to_str().ok())
            .filter(|s| !s.is_empty())
            .unwrap_or("127.0.0.1");
        let effective_notify = if notify_url.is_empty() {
            format!("http://{host}/api/v4/billing/webhooks/alipay")
        } else {
            notify_url
        };
        let out_trade_no = match random_hex(16) {
            Ok(h) => format!("tofu_{h}"),
            Err(msg) => return Some(v4_internal_error(method, &msg, path, request_id)),
        };
        let total_amount = format!("{}.{:02}", amount_minor / 100, amount_minor % 100);
        let biz_content = serde_json::to_string(&sort_json_value(&json!({
            "out_trade_no": out_trade_no,
            "product_code": "FAST_INSTANT_TRADE_PAY",
            "total_amount": total_amount,
            "seller_id": seller_id,
            "subject": "Tofu Relay credit top-up",
        })))
        .unwrap_or_else(|_| "{}".to_owned());
        let dt = local_now();
        let timestamp = format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            dt.year, dt.month, dt.day, dt.hour, dt.minute, dt.second
        );
        let mut params = BTreeMap::new();
        params.insert("app_id".to_owned(), app_id.to_owned());
        params.insert("method".to_owned(), "alipay.trade.page.pay".to_owned());
        params.insert("format".to_owned(), "JSON".to_owned());
        params.insert("charset".to_owned(), "utf-8".to_owned());
        params.insert("sign_type".to_owned(), "RSA2".to_owned());
        params.insert("timestamp".to_owned(), timestamp);
        params.insert("version".to_owned(), "1.0".to_owned());
        params.insert("notify_url".to_owned(), effective_notify);
        params.insert("biz_content".to_owned(), biz_content);
        if !return_url.is_empty() {
            params.insert("return_url".to_owned(), return_url);
        }
        let to_sign = alipay_signing_content(&params, false);
        let sig = match rsa2::sign_rsa2_pkcs1v15_sha256(to_sign.as_bytes(), priv_pem) {
            Ok(s) => s,
            Err(err) => {
                return Some(v4_internal_error(
                    method,
                    &format!("Alipay signing failed: {err}"),
                    path,
                    request_id,
                ));
            }
        };
        params.insert("sign".to_owned(), sig);
        let redirect_url = {
            let mut qs_ser = url::form_urlencoded::Serializer::new(String::new());
            for (k, v) in &params {
                qs_ser.append_pair(k, v);
            }
            format!("{gateway}?{}", qs_ser.finish())
        };

        let payment_id = stable_payment_id("pay_", &["alipay", &out_trade_no]);
        let credit_micro = credit_micro_for_minor(&settings, amount_minor);
        let mut rec_payload = Map::new();
        rec_payload.insert("id".to_owned(), Value::String(payment_id));
        rec_payload.insert("user_id".to_owned(), Value::String(user_id));
        rec_payload.insert("provider".to_owned(), Value::String("alipay".to_owned()));
        rec_payload.insert(
            "provider_id".to_owned(),
            Value::String(out_trade_no.clone()),
        );
        rec_payload.insert("amount_minor".to_owned(), Value::from(amount_minor));
        rec_payload.insert("currency".to_owned(), Value::String("CNY".to_owned()));
        rec_payload.insert("credit_micro".to_owned(), Value::from(credit_micro));
        rec_payload.insert("status".to_owned(), Value::String("pending".to_owned()));
        rec_payload.insert(
            "raw".to_owned(),
            json!({"app_id": app_id, "seller_id": seller_id}),
        );
        let cmd_id = payment_command_id("billing.payment.record", &rec_payload);
        if let Err(err) = routes
            .command("billing.payment.record", rec_payload, Some(cmd_id))
            .await
        {
            return Some(v4_storage_problem(method, &err, path, request_id, false));
        }
        return Some(v4_json_response(
            method,
            StatusCode::OK,
            &json!({
                "provider": "alipay",
                "redirect_url": redirect_url,
                "out_trade_no": out_trade_no,
            }),
            request_id,
        ));
    }

    if provider == "stripe" {
        let currency = match optional_str(&parsed, "currency", "usd", Some(8)) {
            Ok(v) => v,
            Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
        };
        if let Err(detail) = optional_str(&parsed, "cancel_url", "", Some(500)) {
            return Some(v4_bad_request(method, &detail, path, request_id));
        }
        let stripe = settings.get("stripe").and_then(Value::as_object);
        let sk = stripe
            .and_then(|s| s.get("secret_key"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let wh = stripe
            .and_then(|s| s.get("webhook_secret"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if sk.is_empty() || wh.is_empty() {
            return Some(v4_problem_with_code(
                method,
                StatusCode::BAD_REQUEST,
                "stripe_checkout_failed",
                "Stripe not configured — populate data/config/payments.json:stripe.secret_key and stripe.webhook_secret",
                path,
                request_id,
            ));
        }
        if let Err(reason) = validate_currency_code(Some(&Value::String(currency))) {
            return Some(v4_problem_with_code(
                method,
                StatusCode::BAD_REQUEST,
                "stripe_checkout_failed",
                reason,
                path,
                request_id,
            ));
        }
        return Some(v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "stripe_checkout_unavailable",
            "Stripe checkout needs the native billing provider client",
            path,
            request_id,
        ));
    }

    Some(v4_bad_request(
        method,
        &format!("Unknown provider: '{provider}'"),
        path,
        request_id,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_text_response_sets_no_store_cache_control() {
        let ok_resp = plain_text_response(&Method::POST, StatusCode::OK, "success");
        assert_eq!(ok_resp.status(), StatusCode::OK);
        assert_eq!(
            ok_resp
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("text/plain; charset=utf-8")
        );
        assert_eq!(
            ok_resp
                .headers()
                .get(CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok()),
            Some("7")
        );
        assert_eq!(
            ok_resp
                .headers()
                .get(http::header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );

        let fail_resp = plain_text_response(&Method::POST, StatusCode::BAD_REQUEST, "fail");
        assert_eq!(fail_resp.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            fail_resp
                .headers()
                .get(http::header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
    }

    fn padded_json(prefix: &str, suffix: &str, total_len: usize) -> String {
        let pad = "a".repeat(total_len - prefix.len() - suffix.len());
        format!("{prefix}{pad}{suffix}")
    }

    #[cfg(unix)]
    fn make_fifo(path: &std::path::Path) {
        let status = std::process::Command::new("mkfifo")
            .arg(path)
            .status()
            .expect("run mkfifo");
        assert!(status.success(), "mkfifo failed");
    }

    #[cfg(unix)]
    async fn run_without_blocking_fifo<T, F>(fifo: &std::path::Path, label: &str, fut: F) -> T
    where
        F: std::future::Future<Output = T>,
    {
        match tokio::time::timeout(std::time::Duration::from_secs(2), fut).await {
            Ok(val) => val,
            Err(_) => {
                let _ = rustix::fs::open(
                    fifo,
                    rustix::fs::OFlags::WRONLY
                        | rustix::fs::OFlags::NONBLOCK
                        | rustix::fs::OFlags::CLOEXEC,
                    rustix::fs::Mode::empty(),
                );
                panic!("{label} blocked on FIFO");
            }
        }
    }

    #[tokio::test]
    async fn bounded_nofollow_billing_config_reads_reject_oversize_symlink_and_fifo() {
        let tmp = tempfile::tempdir().unwrap();

        // Missing files preserve defaults.
        let empty = tmp.path().join("empty");
        assert!(billing_enabled_async(empty.clone()).await);
        assert_eq!(read_default_margin_async(empty.clone()).await, 0.0);
        assert!(read_payments_settings_async(empty).await.is_empty());

        // Normal regular files load cleanly.
        let ok_data = tmp.path().join("ok");
        let ok_cfg = ok_data.join("config");
        std::fs::create_dir_all(&ok_cfg).unwrap();
        let relay_ok = ok_cfg.join("relay.json");
        let pricing_ok = ok_cfg.join("pricing.json");
        let payments_ok = ok_cfg.join("payments.json");
        std::fs::write(&relay_ok, r#"{"billing_enabled":false}"#).unwrap();
        std::fs::write(&pricing_ok, r#"{"default_margin":12.5}"#).unwrap();
        std::fs::write(&payments_ok, r#"{"provider":"stripe"}"#).unwrap();
        assert!(!billing_enabled_async(ok_data.clone()).await);
        assert_eq!(read_default_margin_async(ok_data).await, 12.5);
        assert_eq!(
            read_payments_settings_async(ok_cfg)
                .await
                .get("provider")
                .and_then(Value::as_str),
            Some("stripe")
        );

        // Oversized (> MAX_NATIVE_JSON_BODY_BYTES) files fall back to defaults.
        let big_len = crate::MAX_NATIVE_JSON_BODY_BYTES + 1;
        let big_data = tmp.path().join("big");
        let big_cfg = big_data.join("config");
        std::fs::create_dir_all(&big_cfg).unwrap();
        std::fs::write(
            big_cfg.join("relay.json"),
            padded_json(r#"{"billing_enabled":false,"pad":""#, r#""}"#, big_len),
        )
        .unwrap();
        std::fs::write(
            big_cfg.join("pricing.json"),
            padded_json(r#"{"default_margin":12.5,"pad":""#, r#""}"#, big_len),
        )
        .unwrap();
        std::fs::write(
            big_cfg.join("payments.json"),
            padded_json(r#"{"provider":"stripe","pad":""#, r#""}"#, big_len),
        )
        .unwrap();
        assert!(billing_enabled_async(big_data.clone()).await);
        assert_eq!(read_default_margin_async(big_data).await, 0.0);
        assert!(read_payments_settings_async(big_cfg).await.is_empty());

        #[cfg(unix)]
        {
            let link_data = tmp.path().join("link");
            let link_cfg = link_data.join("config");
            std::fs::create_dir_all(&link_cfg).unwrap();
            std::os::unix::fs::symlink(&relay_ok, link_cfg.join("relay.json")).unwrap();
            std::os::unix::fs::symlink(&pricing_ok, link_cfg.join("pricing.json")).unwrap();
            std::os::unix::fs::symlink(&payments_ok, link_cfg.join("payments.json")).unwrap();
            assert!(billing_enabled_async(link_data.clone()).await);
            assert_eq!(read_default_margin_async(link_data).await, 0.0);
            assert!(read_payments_settings_async(link_cfg).await.is_empty());

            let fifo_data = tmp.path().join("fifo");
            let fifo_cfg = fifo_data.join("config");
            std::fs::create_dir_all(&fifo_cfg).unwrap();
            let relay_fifo = fifo_cfg.join("relay.json");
            let pricing_fifo = fifo_cfg.join("pricing.json");
            let payments_fifo = fifo_cfg.join("payments.json");
            make_fifo(&relay_fifo);
            make_fifo(&pricing_fifo);
            make_fifo(&payments_fifo);
            assert!(
                run_without_blocking_fifo(
                    &relay_fifo,
                    "billing_enabled_async",
                    billing_enabled_async(fifo_data.clone()),
                )
                .await
            );
            assert_eq!(
                run_without_blocking_fifo(
                    &pricing_fifo,
                    "read_default_margin_async",
                    read_default_margin_async(fifo_data),
                )
                .await,
                0.0
            );
            assert!(run_without_blocking_fifo(
                &payments_fifo,
                "read_payments_settings_async",
                read_payments_settings_async(fifo_cfg),
            )
            .await
            .is_empty());
        }
    }
}
