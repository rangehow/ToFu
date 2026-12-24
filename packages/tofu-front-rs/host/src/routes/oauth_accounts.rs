//! Native Rust handlers for admin subscription account directory, inventory,
//! usage, flow status, and plan quota reads (mirrors `packages/tofu-front-rs/host/src/routes` +
//! `packages/tofu-oauth/src/{accounts,subscriptions,account_usage}.rs`):
//! - `GET` / `HEAD` `/api/v4/oauth/subscriptions` (scope `admin`, owner-scoped)
//! - `GET` / `HEAD` `/api/v4/oauth/accounts?provider=...` (scope `admin`, owner-scoped)
//! - `GET` / `HEAD` `/api/v4/oauth/accounts/flows/{flow_id}` (scope `admin`, idle fast-path)
//! - `GET` / `HEAD` `/api/v4/oauth/usage` (scope `admin`, owner-scoped)
//! - `GET` / `HEAD` `/api/v4/oauth/usage/quotas` (scope `admin`, owner-scoped)
//!
//! Every owner-scoped document is projected natively through the
//! `tofu-oauth` domain owner. Local token files (`data/config/oauth/*.json`)
//! are read directly, so a configured login never falls through to the
//! retired Python service.

use crate::auth::AuthContext;
use crate::routes::{
    now_seconds, parse_query_pairs, percent_decode_segment, require_owner_id, tenant_id_str,
    v4_bad_request, v4_conditional_read_response, v4_forbidden, v4_not_found, v4_storage_problem,
    v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response};
use serde_json::{json, Map, Value};
use std::sync::OnceLock;

mod quota;
mod usage;
pub(crate) use usage::{UsageCache, TURN_USAGE_BATCH_SIZE};

const OAUTH_SPECS_JSON: &str = include_str!("oauth_subscription_specs.json");
const DEFAULT_USD_TO_CNY: f64 = 7.24;

fn specs_doc() -> &'static Value {
    static DOC: OnceLock<Value> = OnceLock::new();
    DOC.get_or_init(|| serde_json::from_str(OAUTH_SPECS_JSON).unwrap_or_else(|_| json!({})))
}

pub(super) fn all_specs() -> &'static [Value] {
    specs_doc()
        .get("specs")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

pub(super) fn find_spec(provider: &str) -> Option<&'static Map<String, Value>> {
    all_specs()
        .iter()
        .filter_map(Value::as_object)
        .find(|s| s.get("provider_id").and_then(Value::as_str) == Some(provider))
}

/// Namespace a subscription's `subscription_accounts` rows are stored under.
/// The four vendor logins are their own namespace; plan subscriptions may fold
/// into another account provider.
fn account_namespace(provider: &str) -> String {
    if matches!(provider, "codex" | "claude" | "kimi" | "antigravity") {
        return provider.to_owned();
    }
    find_spec(provider)
        .and_then(|spec| {
            spec.get("account_provider")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .or_else(|| spec.get("provider_id").and_then(Value::as_str))
        })
        .unwrap_or_default()
        .to_owned()
}

/// Read the owner's model-routing aggregate for the subscription projections.
/// A missing aggregate is an empty authority, never a route fallthrough.
async fn load_routing_document(
    routes: &NativeRoutes,
    principal: Option<&AuthContext>,
    owner: i64,
    method: &Method,
    path: &str,
    request_id: &str,
) -> Result<(i64, Map<String, Value>), Response<BoxBody>> {
    let mut payload = Map::new();
    payload.insert("owner_user_id".to_owned(), Value::from(owner));
    payload.insert(
        "tenant_id".to_owned(),
        Value::String(tenant_id_str(principal)),
    );
    match routes.query("model_routing.get", payload).await {
        Ok(Value::Object(row)) => {
            let revision = row.get("revision").and_then(Value::as_i64).unwrap_or(0);
            let document = row
                .get("document")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            Ok((revision, document))
        }
        Ok(Value::Null) => Ok((0, Map::new())),
        Ok(_) => Ok((0, Map::new())),
        Err(err) => Err(v4_storage_problem(method, &err, path, request_id, false)),
    }
}

#[inline(never)]
pub fn handle<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    path: &'a str,
    query: Option<&'a str>,
    headers: &'a HeaderMap,
    principal: Option<&'a AuthContext>,
    request_id: &'a str,
) -> crate::routes::DispatchFuture<'a> {
    Box::pin(handle_inner(
        routes, method, path, query, headers, principal, request_id,
    ))
}

async fn handle_inner(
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
            let (revision, doc) =
                match load_routing_document(routes, principal, owner, method, path, request_id)
                    .await
                {
                    Ok(value) => value,
                    Err(response) => return Some(response),
                };
            let ctx = principal?;
            let mut oauth_tokens = Map::new();
            if let Some(status) =
                super::oauth_ext::owned_host_codex_status(routes, owner, ctx).await
            {
                oauth_tokens.insert("codex".to_owned(), json!({"expire": status["expire"]}));
            }
            if super::oauth::can_use_host_oauth_files(routes, ctx) {
                for p in ["claude", "kimi"] {
                    if let Some(tok) = super::oauth_local_tokens::read_local_token(routes, p) {
                        oauth_tokens.insert(
                            p.to_owned(),
                            json!({"expire": super::oauth_local_tokens::token_expiry(&tok)}),
                        );
                    }
                }
            }
            let routing = json!({"document": doc});
            let personal_cli = principal
                .is_some_and(|ctx| super::oauth::supports_antigravity(routes, ctx))
                && tofu_oauth::antigravity::verified_account(&routing).is_some();
            let antigravity_model_count = if personal_cli {
                super::oauth::read_cached_antigravity_models(&routes.data_dir())
                    .await
                    .len()
            } else {
                0
            };
            let directory = tofu_oauth::accounts::project_directory(
                &routing["document"],
                revision,
                all_specs(),
                &oauth_tokens,
                antigravity_model_count,
                personal_cli,
                now_seconds(),
            );
            Some(v4_conditional_read_response(
                method, headers, &directory, request_id,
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
            let (revision, doc) =
                match load_routing_document(routes, principal, owner, method, path, request_id)
                    .await
                {
                    Ok(value) => value,
                    Err(response) => return Some(response),
                };
            let namespace = account_namespace(provider);
            let rows: Vec<Value> = doc
                .get("subscription_accounts")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter(|row| {
                            row.get("provider").and_then(Value::as_str) == Some(namespace.as_str())
                        })
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            let is_plan = spec.get("method").and_then(Value::as_str) == Some("plan_key");
            let mut inventory = tofu_oauth::accounts::project_inventory(
                &Value::Object(doc),
                revision,
                provider,
                &rows,
                is_plan,
                now_seconds(),
            );
            let method_str = spec
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or("oauth");
            if matches!(method_str, "oauth" | "local_cli" | "plan_key") {
                let loaded = if tenant_id_str(principal).is_empty() {
                    usage::load_conversation_usage(routes, owner).await
                } else {
                    None
                };
                let usage = if let Some(loaded) = loaded {
                    let account_ids: Vec<String> = inventory["accounts"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|row| row["account_id"].as_str().map(str::to_owned))
                        .collect();
                    tofu_oauth::account_usage::aggregate_account_usage(
                        &loaded.compiled,
                        provider,
                        &account_ids,
                        loaded.conversations_scanned,
                    )
                } else {
                    json!({"source": "local_record", "provider": provider, "status": "unavailable"})
                };
                inventory["usage"] = usage;
            }
            Some(v4_conditional_read_response(
                method, headers, &inventory, request_id,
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
            let tenant = tenant_id_str(principal);
            if !tenant.is_empty() {
                return Some(v4_conditional_read_response(
                    method,
                    headers,
                    &json!({"source": "local_record", "status": "unavailable"}),
                    request_id,
                ));
            }
            let (revision, doc) =
                match load_routing_document(routes, principal, owner, method, path, request_id)
                    .await
                {
                    Ok(value) => value,
                    Err(response) => return Some(response),
                };
            let plan_ids: Vec<String> = doc
                .get("providers")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|provider| provider["provider_id"].as_str())
                .filter(|id| {
                    find_spec(id)
                        .and_then(|spec| spec.get("method"))
                        .and_then(Value::as_str)
                        == Some("plan_key")
                })
                .map(str::to_owned)
                .collect();
            let mut usage = usage::load_conversation_usage(routes, owner)
                .await
                .map(|loaded| {
                    tofu_oauth::account_usage::aggregate_subscription_usage(
                        &loaded.compiled,
                        &plan_ids,
                        loaded.conversations_scanned,
                    )
                })
                .unwrap_or_else(|| json!({"source": "local_record", "status": "unavailable"}));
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

            let exchange = json!({
                "usdToCny": usd_to_cny,
                "source": fx_source,
                "updatedAt": fx_updated_at,
            });
            let document = Value::Object(doc);
            let selections = tofu_oauth::subscriptions::tier_selections(&document);
            let ctx = principal?;
            let mut local_tokens = Map::new();
            if let Some(status) =
                super::oauth_ext::owned_host_codex_status(routes, owner, ctx).await
            {
                local_tokens.insert("codex".to_owned(), json!({"expire": status["expire"]}));
            }
            if super::oauth::can_use_host_oauth_files(routes, ctx) {
                for p in ["claude", "kimi"] {
                    if let Some(tok) = super::oauth_local_tokens::read_local_token(routes, p) {
                        local_tokens.insert(
                            p.to_owned(),
                            json!({"expire": super::oauth_local_tokens::token_expiry(&tok)}),
                        );
                    }
                }
            }
            let directory = tofu_oauth::accounts::project_directory(
                &document,
                revision,
                all_specs(),
                &local_tokens,
                0,
                false,
                now_seconds(),
            );
            let subscriptions = directory["subscriptions"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default();
            let detected_codex = routes
                .oauth_live_quota
                .get(owner, "codex", "")
                .and_then(|entry| entry.plan_type)
                .map(|plan_type| {
                    tofu_oauth::subscriptions::detect_codex_tier(
                        subscriptions,
                        Some(&json!({"plan_type": plan_type})),
                    )
                });
            let detected_map = detected_codex
                .as_ref()
                .and_then(Value::as_object)
                .filter(|m| !m.is_empty());
            let mut pricing = tofu_oauth::subscriptions::build_subscription_pricing(
                subscriptions,
                &exchange,
                Some(&selections),
                detected_map,
            );
            pricing["revision"] = json!(revision);
            usage["subscriptionPricing"] = pricing;
            Some(v4_conditional_read_response(
                method, headers, &usage, request_id,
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
            let tenant = tenant_id_str(principal);
            let mut payload = Map::new();
            payload.insert("owner_user_id".to_owned(), Value::from(owner));
            payload.insert("tenant_id".to_owned(), Value::String(tenant.clone()));
            let (revision, doc) = match routes.query("model_routing.get", payload).await {
                Ok(Value::Object(row)) if row["document"].is_object() => (
                    row["revision"].as_i64().unwrap_or(0),
                    row["document"].clone(),
                ),
                Ok(Value::Null) => (0, json!({})),
                _ => {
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
            let plan_ids: Vec<String> = all_specs()
                .iter()
                .filter(|spec| spec["method"] == "plan_key")
                .filter_map(|spec| spec["provider_id"].as_str().map(str::to_owned))
                .collect();
            let data = quota::project(routes, ctx, owner, &tenant, revision, &doc, &plan_ids).await;
            Some(v4_conditional_read_response(
                method, headers, &data, request_id,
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
                    let Some(owner) = require_owner_id(principal) else {
                        return Some(v4_unauthorized(method, path, request_id));
                    };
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
                    if let Some(flow) = routes.oauth_flows.get_flow_for_owner(owner, &flow_id) {
                        return Some(v4_conditional_read_response(
                            method, headers, &flow, request_id,
                        ));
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
