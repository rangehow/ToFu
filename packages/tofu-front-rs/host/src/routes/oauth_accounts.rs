//! Native Rust handlers for admin subscription account directory, inventory,
//! usage, flow status, and plan quota reads (mirrors `routes/api_v1/oauth_accounts.py` +
//! `packages/tofu-oauth/src/{accounts,subscriptions,account_usage}.rs`):
//! - `GET` / `HEAD` `/api/v4/oauth/subscriptions` (scope `admin`, owner-scoped)
//! - `GET` / `HEAD` `/api/v4/oauth/accounts?provider=...` (scope `admin`, owner-scoped)
//! - `GET` / `HEAD` `/api/v4/oauth/accounts/flows/{flow_id}` (scope `admin`, idle fast-path)
//! - `GET` / `HEAD` `/api/v4/oauth/usage` (scope `admin`, owner-scoped)
//! - `GET` / `HEAD` `/api/v4/oauth/usage/quotas` (scope `admin`, zero-plan fast-path)
//!
//! Dynamic fallthrough invariant:
//! - Serves clean/empty and standard owner-scoped `model_routing.get` documents
//!   natively directly over `tofu-storage-client`.
//! - The empty-state read applies only to the request owner's state. The host's
//!   local OAuth files and Antigravity cache are personal-mode inputs.
//! - Populated accounts or conversations require full token-store or usage
//!   aggregation, so the empty-state read declines those documents.

use crate::auth::AuthContext;
use crate::routes::{
    now_millis, now_seconds, parse_query_pairs, percent_decode_segment, require_owner_id,
    tenant_id_str, v4_bad_request, v4_conditional_read_response, v4_forbidden, v4_not_found,
    v4_storage_problem, v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::sync::OnceLock;

const OAUTH_SPECS_JSON: &str = include_str!("oauth_subscription_specs.json");
const DEFAULT_USD_TO_CNY: f64 = 7.24;

fn specs_doc() -> &'static Value {
    static DOC: OnceLock<Value> = OnceLock::new();
    DOC.get_or_init(|| serde_json::from_str(OAUTH_SPECS_JSON).unwrap_or_else(|_| json!({})))
}

fn all_specs() -> &'static [Value] {
    specs_doc()
        .get("specs")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn find_spec(provider: &str) -> Option<&'static Map<String, Value>> {
    all_specs()
        .iter()
        .filter_map(Value::as_object)
        .find(|s| s.get("provider_id").and_then(Value::as_str) == Some(provider))
}

fn has_local_oauth_token_files(routes: &NativeRoutes, principal: Option<&AuthContext>) -> bool {
    let Some(ctx) = principal.filter(|ctx| super::oauth::can_use_host_oauth_files(routes, ctx)) else {
        return false;
    };
    let oauth_dir = routes.config_dir().join("oauth");
    for name in ["claude.json", "codex.json", "kimi.json"] {
        if oauth_dir.join(name).is_file() {
            return true;
        }
    }
    super::oauth::supports_antigravity(routes, ctx)
        && super::oauth::antigravity_cache_path(&routes.data_dir()).is_file()
}

fn document_has_subscription_state(doc: &Map<String, Value>) -> bool {
    for key in [
        "subscription_accounts",
        "credentials",
        "offerings",
        "providers",
    ] {
        if doc
            .get(key)
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
        {
            return true;
        }
    }
    doc.get("subscription_tiers")
        .and_then(Value::as_object)
        .is_some_and(|m| !m.is_empty())
}

fn build_empty_directory(revision: i64) -> Value {
    let mut subscriptions = Vec::with_capacity(all_specs().len());
    for spec in all_specs().iter().filter_map(Value::as_object) {
        let provider_id = spec
            .get("provider_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let preset = spec.get("api_credit_preset").and_then(Value::as_object);
        let credit_pid = spec
            .get("credit_provider_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let default_base_url = preset
            .and_then(|p| p.get("default_base_url"))
            .and_then(Value::as_str)
            .unwrap_or("");

        let api_credit = json!({
            "supported": true,
            "provider_id": credit_pid,
            "label": preset.and_then(|p| p.get("label")).cloned().unwrap_or_else(|| json!("API")),
            "default_base_url": default_base_url,
            "protocol": preset.and_then(|p| p.get("protocol")).cloned().unwrap_or_else(|| json!("openai_chat")),
            "key_console_url": preset.and_then(|p| p.get("key_console_url")).cloned().unwrap_or_else(|| json!("")),
            "requires_custom_base_url": preset.and_then(|p| p.get("requires_custom_base_url")).cloned().unwrap_or(Value::Bool(default_base_url.is_empty())),
            "configured_base_url": default_base_url,
            "connected": false,
            "account_count": 0,
            "ready_account_count": 0,
            "model_count": 0,
        });

        subscriptions.push(json!({
            "provider": provider_id,
            "name": spec.get("name").cloned().unwrap_or_else(|| json!("")),
            "brand": spec.get("brand").cloned().unwrap_or_else(|| json!("")),
            "method": spec.get("method").cloned().unwrap_or_else(|| json!("oauth")),
            "multi_account": spec.get("multi_account").cloned().unwrap_or(Value::Bool(false)),
            "access_methods": spec.get("access_methods").cloned().unwrap_or_else(|| json!([])),
            "api_credit": api_credit,
            "connected": false,
            "account_count": 0,
            "ready_account_count": 0,
            "default_account_id": Value::Null,
            "model_count": 0,
            "key_console_url": spec.get("key_console_url").cloned().unwrap_or_else(|| json!("")),
            "terms_url": spec.get("terms_url").cloned().unwrap_or_else(|| json!("")),
            "selectedTier": Value::Null,
        }));
    }
    json!({
        "revision": revision,
        "subscriptions": subscriptions,
        "tierSelections": {},
    })
}

fn round_dp(value: f64, places: u32) -> f64 {
    let factor = 10f64.powi(places as i32);
    (value * factor).round() / factor
}

fn build_empty_subscription_pricing(
    usd_to_cny: f64,
    fx_source: &str,
    fx_updated_at: i64,
    revision: i64,
) -> Value {
    let price_tiers_map = specs_doc().get("price_tiers").and_then(Value::as_object);
    let mut providers = Map::new();

    for spec in all_specs().iter().filter_map(Value::as_object) {
        let provider = spec
            .get("provider_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let raw_tiers = price_tiers_map
            .and_then(|m| m.get(provider))
            .and_then(Value::as_array);
        let mut tiers_out = Vec::new();
        if let Some(arr) = raw_tiers {
            for t in arr.iter().filter_map(Value::as_object) {
                let amount = t.get("amount").and_then(Value::as_f64).unwrap_or(0.0);
                let currency = t.get("currency").and_then(Value::as_str).unwrap_or("USD");
                let amount_usd = if currency == "USD" {
                    round_dp(amount, 6)
                } else if currency == "CNY" && usd_to_cny > 0.0 {
                    round_dp(amount / usd_to_cny, 6)
                } else {
                    0.0
                };
                let mut tier_obj = Map::new();
                tier_obj.insert(
                    "name".to_owned(),
                    t.get("name").cloned().unwrap_or_else(|| json!("")),
                );
                tier_obj.insert("amount".to_owned(), Value::from(amount));
                tier_obj.insert("currency".to_owned(), Value::String(currency.to_owned()));
                tier_obj.insert("period".to_owned(), Value::String("month".to_owned()));
                tier_obj.insert(
                    "unit".to_owned(),
                    t.get("unit").cloned().unwrap_or_else(|| json!("plan")),
                );
                tier_obj.insert(
                    "sourceUrl".to_owned(),
                    t.get("sourceUrl").cloned().unwrap_or_else(|| json!("")),
                );
                tier_obj.insert(
                    "checkedAt".to_owned(),
                    t.get("checkedAt").cloned().unwrap_or_else(|| json!("")),
                );
                if let Some(note) = t
                    .get("note")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    tier_obj.insert("note".to_owned(), Value::String(note.to_owned()));
                }
                if currency == "USD" || (currency == "CNY" && usd_to_cny > 0.0) {
                    tier_obj.insert("amountUsd".to_owned(), Value::from(amount_usd));
                }
                tiers_out.push(Value::Object(tier_obj));
            }
        }

        let mut p = Map::new();
        if tiers_out.is_empty() {
            p.insert("status".to_owned(), Value::String("unknown".to_owned()));
            p.insert("tiers".to_owned(), Value::Array(Vec::new()));
            p.insert(
                "missing".to_owned(),
                Value::String("not_published".to_owned()),
            );
            p.insert("accountCount".to_owned(), Value::from(0));
        } else if tiers_out.len() == 1 {
            let selected = tiers_out[0].clone();
            p.insert("status".to_owned(), Value::String("known".to_owned()));
            p.insert("tiers".to_owned(), Value::Array(tiers_out));
            p.insert("selected".to_owned(), selected);
            p.insert(
                "selectionSource".to_owned(),
                Value::String("published".to_owned()),
            );
            p.insert("accountCount".to_owned(), Value::from(0));
            p.insert(
                "missing".to_owned(),
                Value::String("account_not_connected".to_owned()),
            );
        } else {
            p.insert("status".to_owned(), Value::String("ambiguous".to_owned()));
            p.insert("tiers".to_owned(), Value::Array(tiers_out));
            p.insert(
                "missing".to_owned(),
                Value::String("tier_unknown".to_owned()),
            );
            p.insert("accountCount".to_owned(), Value::from(0));
        }
        providers.insert(provider.to_owned(), Value::Object(p));
    }

    json!({
        "exchangeRate": {
            "usdToCny": usd_to_cny,
            "source": fx_source,
            "updatedAt": fx_updated_at,
        },
        "providers": Value::Object(providers),
        "revision": revision,
    })
}

fn empty_usage_bucket(include_days: bool) -> Value {
    let mut m = BTreeMap::new();
    m.insert("requests", Value::from(0));
    m.insert("tokens", Value::from(0));
    m.insert("costUsd", Value::from(0.0));
    m.insert("pricedRequests", Value::from(0));
    m.insert("firstUsedAtMs", Value::Null);
    m.insert("lastUsedAtMs", Value::Null);
    if include_days {
        m.insert("days", Value::Array(Vec::new()));
    }
    let map: Map<String, Value> = m.into_iter().map(|(k, v)| (k.to_owned(), v)).collect();
    Value::Object(map)
}

/// Scan up to 64 owner conversations and verify none carry `apiRounds`
/// requiring full `tofu-oauth` attribution. Returns `Some(scanned_count)` on
/// the zero-usage fast path, or `None` to fall through cleanly to Python.
async fn scan_zero_usage_conversations(routes: &NativeRoutes, owner: i64) -> Option<usize> {
    const FAST_PATH_MAX_CONVS: usize = 64;
    let now_ms = now_millis();
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner));
    payload.insert("updated_at_gte".to_owned(), Value::from(0));
    payload.insert("created_at_lt".to_owned(), Value::from(now_ms + 1));
    payload.insert(
        "order_by".to_owned(),
        Value::String("updated_at_desc".to_owned()),
    );
    payload.insert("include_messages".to_owned(), Value::Bool(false));
    payload.insert("settings_keys".to_owned(), json!([]));
    payload.insert(
        "limit".to_owned(),
        Value::from((FAST_PATH_MAX_CONVS + 1) as i64),
    );
    let rows = match routes.query("conversation.list", payload).await {
        Ok(Value::Array(arr)) => arr,
        Ok(Value::Object(obj)) => obj
            .get("conversations")
            .or_else(|| obj.get("items"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        Ok(Value::Null) => Vec::new(),
        _ => return None,
    };
    if rows.len() > FAST_PATH_MAX_CONVS {
        return None;
    }
    for row in &rows {
        let cid = row
            .get("id")
            .or_else(|| row.get("metadata").and_then(|m| m.get("id")))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())?;
        let mut usage_payload = Map::new();
        usage_payload.insert("user_id".to_owned(), Value::from(owner));
        usage_payload.insert("conv_id".to_owned(), Value::String(cid.to_owned()));
        usage_payload.insert("timestamp_gte".to_owned(), Value::from(0));
        usage_payload.insert("timestamp_lt".to_owned(), Value::from(now_ms + 1));
        usage_payload.insert("title_fallback_characters".to_owned(), Value::from(0));
        match routes.query("conversation.turn_usage", usage_payload).await {
            Ok(Value::Null) => {}
            Ok(Value::Object(obj)) => {
                let has_rounds = obj
                    .get("turns")
                    .and_then(Value::as_array)
                    .is_some_and(|turns| {
                        turns.iter().any(|t| {
                            t.get("apiRounds")
                                .and_then(Value::as_array)
                                .is_some_and(|r| !r.is_empty())
                        })
                    });
                if has_rounds {
                    return None;
                }
            }
            _ => return None,
        }
    }
    Some(rows.len())
}

pub async fn handle(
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

    match path {
        "/api/v4/oauth/subscriptions" => {
            let Some(owner) = require_owner_id(principal) else {
                return Some(v4_unauthorized(method, path, request_id));
            };
            if !parse_query_pairs(query).is_empty() {
                return Some(v4_bad_request(
                    method,
                    "Unexpected subscription parameters",
                    path,
                    request_id,
                ));
            }
            if has_local_oauth_token_files(routes, principal) {
                return None;
            }
            let mut payload = Map::new();
            payload.insert("owner_user_id".to_owned(), Value::from(owner));
            payload.insert(
                "tenant_id".to_owned(),
                Value::String(tenant_id_str(principal)),
            );
            let (revision, doc) = match routes.query("model_routing.get", payload).await {
                Ok(Value::Object(row)) => {
                    let rev = row.get("revision").and_then(Value::as_i64).unwrap_or(0);
                    let d = row
                        .get("document")
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default();
                    (rev, d)
                }
                Ok(Value::Null) => (0, Map::new()),
                Ok(_) => return None,
                Err(err) => {
                    return Some(v4_storage_problem(method, &err, path, request_id, false));
                }
            };
            if document_has_subscription_state(&doc) {
                return None;
            }
            Some(v4_conditional_read_response(
                method,
                headers,
                &build_empty_directory(revision),
                request_id,
            ))
        }
        "/api/v4/oauth/accounts" => {
            let Some(owner) = require_owner_id(principal) else {
                return Some(v4_unauthorized(method, path, request_id));
            };
            let pairs = parse_query_pairs(query);
            if pairs.len() != 1 || pairs[0].0 != "provider" {
                return Some(v4_bad_request(
                    method,
                    "Expected one provider",
                    path,
                    request_id,
                ));
            }
            let provider = pairs[0].1.as_str();
            if provider.is_empty() || provider.chars().count() > 64 {
                return Some(v4_bad_request(
                    method,
                    "provider is required",
                    path,
                    request_id,
                ));
            }
            let Some(spec) = find_spec(provider) else {
                return Some(v4_bad_request(
                    method,
                    "Unknown subscription",
                    path,
                    request_id,
                ));
            };
            if has_local_oauth_token_files(routes, principal) {
                return None;
            }
            let mut payload = Map::new();
            payload.insert("owner_user_id".to_owned(), Value::from(owner));
            payload.insert(
                "tenant_id".to_owned(),
                Value::String(tenant_id_str(principal)),
            );
            let (revision, doc) = match routes.query("model_routing.get", payload).await {
                Ok(Value::Object(row)) => {
                    let rev = row.get("revision").and_then(Value::as_i64).unwrap_or(0);
                    let d = row
                        .get("document")
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default();
                    (rev, d)
                }
                Ok(Value::Null) => (0, Map::new()),
                Ok(_) => return None,
                Err(err) => {
                    return Some(v4_storage_problem(method, &err, path, request_id, false));
                }
            };
            if document_has_subscription_state(&doc) {
                return None;
            }
            let method_str = spec
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or("oauth");
            let is_oauth = method_str == "oauth" || method_str == "local_cli";
            // If conversations carry API rounds for an OAuth subscription, fall
            // through so historical turn usage attribution runs cleanly.
            let conversations_scanned = if is_oauth {
                scan_zero_usage_conversations(routes, owner).await?
            } else {
                0
            };

            let mut out = Map::new();
            out.insert("provider".to_owned(), Value::String(provider.to_owned()));
            out.insert("revision".to_owned(), Value::from(revision));
            out.insert("accounts".to_owned(), Value::Array(Vec::new()));
            out.insert("default_account_id".to_owned(), Value::Null);
            if is_oauth {
                out.insert(
                    "usage".to_owned(),
                    json!({
                        "source": "local_record",
                        "provider": provider,
                        "accounts": {},
                        "unknown": empty_usage_bucket(false),
                        "window": Value::Null,
                        "conversationsScanned": conversations_scanned,
                        "truncated": false,
                    }),
                );
            }
            Some(v4_conditional_read_response(
                method,
                headers,
                &Value::Object(out),
                request_id,
            ))
        }
        "/api/v4/oauth/usage" => {
            let Some(owner) = require_owner_id(principal) else {
                return Some(v4_unauthorized(method, path, request_id));
            };
            if !parse_query_pairs(query).is_empty() {
                return Some(v4_bad_request(
                    method,
                    "Unexpected usage parameters",
                    path,
                    request_id,
                ));
            }
            if has_local_oauth_token_files(routes, principal) {
                return None;
            }
            let mut payload = Map::new();
            payload.insert("owner_user_id".to_owned(), Value::from(owner));
            payload.insert(
                "tenant_id".to_owned(),
                Value::String(tenant_id_str(principal)),
            );
            let (revision, doc) = match routes.query("model_routing.get", payload).await {
                Ok(Value::Object(row)) => {
                    let rev = row.get("revision").and_then(Value::as_i64).unwrap_or(0);
                    let d = row
                        .get("document")
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default();
                    (rev, d)
                }
                Ok(Value::Null) => (0, Map::new()),
                Ok(_) => return None,
                Err(_) => return None,
            };
            if document_has_subscription_state(&doc) {
                return None;
            }
            let conversations_scanned = scan_zero_usage_conversations(routes, owner).await?;
            // Check optional `pricing_cache` / `pricing` record for FX rate parity.
            let mut fx_payload = Map::new();
            fx_payload.insert(
                "namespace".to_owned(),
                Value::String("pricing_cache".to_owned()),
            );
            fx_payload.insert("key".to_owned(), Value::String("pricing".to_owned()));
            fx_payload.insert("user_id".to_owned(), Value::from(owner));
            let (usd_to_cny, fx_source, fx_updated_at) =
                match routes.query("record.get", fx_payload).await {
                    Ok(Value::Object(row)) => {
                        let val = row.get("value").and_then(Value::as_object);
                        let rate = val
                            .and_then(|v| v.get("usdToCny"))
                            .and_then(Value::as_f64)
                            .filter(|&r| r.is_finite() && r > 0.0);
                        let updated = val
                            .and_then(|v| v.get("updatedAt"))
                            .and_then(Value::as_i64)
                            .unwrap_or(0);
                        match rate {
                            Some(r) => (r, "pricing_cache", updated),
                            None => (DEFAULT_USD_TO_CNY, "default", 0),
                        }
                    }
                    _ => (DEFAULT_USD_TO_CNY, "default", 0),
                };

            let sub_pricing =
                build_empty_subscription_pricing(usd_to_cny, fx_source, fx_updated_at, revision);
            Some(v4_conditional_read_response(
                method,
                headers,
                &json!({
                    "providers": {},
                    "plans": {},
                    "window": Value::Null,
                    "source": "local_record",
                    "conversationsScanned": conversations_scanned,
                    "truncated": false,
                    "subscriptionPricing": sub_pricing,
                }),
                request_id,
            ))
        }
        "/api/v4/oauth/usage/quotas" => {
            let Some(ctx) = principal else {
                return Some(v4_unauthorized(method, path, request_id));
            };
            if !ctx.has_scope("admin") {
                return Some(v4_forbidden(
                    method,
                    "Missing required scope: admin",
                    path,
                    request_id,
                ));
            }
            let Some(owner) = require_owner_id(principal) else {
                return Some(v4_unauthorized(method, path, request_id));
            };
            if !parse_query_pairs(query).is_empty() {
                return Some(v4_bad_request(
                    method,
                    "Unexpected quota parameters",
                    path,
                    request_id,
                ));
            }
            let mut payload = Map::new();
            payload.insert("owner_user_id".to_owned(), Value::from(owner));
            payload.insert(
                "tenant_id".to_owned(),
                Value::String(tenant_id_str(principal)),
            );
            let doc = match routes.query("model_routing.get", payload).await {
                Ok(Value::Object(row)) => row
                    .get("document")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default(),
                Ok(Value::Null) => Map::new(),
                Ok(_) => return None,
                Err(_) => {
                    return Some(v4_conditional_read_response(
                        method,
                        headers,
                        &json!({
                            "status": "unavailable",
                            "reason": "read_failed",
                            "readAt": now_seconds() as i64,
                            "planQuotas": {},
                        }),
                        request_id,
                    ));
                }
            };
            // Subscription coding-plan provider templates (category == "subscription").
            let plan_keys: std::collections::HashSet<&str> = all_specs()
                .iter()
                .filter_map(|s| {
                    let obj = s.as_object()?;
                    if obj.get("method").and_then(Value::as_str) == Some("api_key") {
                        obj.get("provider_id").and_then(Value::as_str)
                    } else {
                        None
                    }
                })
                .collect();
            let has_plan_provider =
                doc.get("providers")
                    .and_then(Value::as_array)
                    .is_some_and(|arr| {
                        arr.iter().any(|p| {
                            p.get("provider_id")
                                .and_then(Value::as_str)
                                .is_some_and(|pid| plan_keys.contains(pid))
                        })
                    });
            if has_plan_provider {
                // Live vendor quota metering happens in Python.
                return None;
            }
            Some(v4_conditional_read_response(
                method,
                headers,
                &json!({
                    "status": "ok",
                    "readAt": now_seconds() as i64,
                    "planQuotas": {},
                }),
                request_id,
            ))
        }
        _ => {
            if let Some(raw_flow_id) = path.strip_prefix("/api/v4/oauth/accounts/flows/") {
                if !raw_flow_id.is_empty() && !raw_flow_id.contains('/') {
                    let Some(ctx) = principal else {
                        return Some(v4_unauthorized(method, path, request_id));
                    };
                    if !ctx.has_scope("admin") {
                        return Some(v4_forbidden(
                            method,
                            "Missing required scope: admin",
                            path,
                            request_id,
                        ));
                    }
                    if require_owner_id(principal).is_none() {
                        return Some(v4_unauthorized(method, path, request_id));
                    }
                    if !parse_query_pairs(query).is_empty() {
                        return Some(v4_bad_request(
                            method,
                            "Unexpected OAuth flow parameters",
                            path,
                            request_id,
                        ));
                    }
                    let flow_id = percent_decode_segment(raw_flow_id)?;
                    let valid_flow = flow_id.len() == 32
                        && flow_id
                            .bytes()
                            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
                    if !valid_flow {
                        return Some(v4_bad_request(
                            method,
                            "Invalid subscription identifier",
                            path,
                            request_id,
                        ));
                    }
                    if routes.has_recent_oauth_accounts_command() {
                        return None;
                    }
                    return Some(v4_not_found(
                        method,
                        "Subscription account or flow unavailable",
                        path,
                        request_id,
                    ));
                }
            }
            None
        }
    }
}
