//! Native Rust handlers for server configuration, experiment capabilities,
//! cost-experiment reporting, and network proxy-test validation
//! (mirrors `packages/tofu-front-rs/host/src/routes`):
//! - `GET` / `HEAD` `/api/v4/experiments/capabilities`
//! - `GET` / `HEAD` `/api/v4/cost-experiments/report`
//! - `GET` / `HEAD` `/api/v4/server-config`
//! - `POST` `/api/v4/server-config`
//! - `POST` `/api/v4/network/proxy-test`

use crate::auth::AuthContext;
use crate::auth_mode::{is_loopback_ip, AuthMode};
use crate::routes::capabilities::read_features_flags;
use crate::routes::http_client::ip_is_public;
use crate::routes::pricing::load_pricing_data;
use crate::routes::{
    now_millis, parse_json_body, query_param, require_owner_id, tenant_id_str,
    update_json_file_atomic, v4_bad_request, v4_conditional_read_response, v4_forbidden,
    v4_internal_error, v4_json_response, v4_json_response_with_headers, v4_problem_with_code,
    v4_storage_problem, v4_unauthorized, JsonFileError, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::net::IpAddr;
use std::sync::OnceLock;
use tofu_core_utils::cost_experiments::{self, CostExperimentReport};
use tofu_core_utils::error::CoreUtilsError;
use tofu_core_utils::server_config::{self, static_document as server_config_static_doc};

const EXPERIMENTS_STATIC_JSON: &str = include_str!("experiments_static.json");

const SERVER_CONFIG_SAVE_FIELDS: [&str; 14] = [
    "cost_experiment",
    "feishu",
    "hidden_ig_models",
    "hidden_models",
    "model_catalog",
    "model_defaults",
    "models",
    "mt_provider",
    "presets",
    "providers",
    "proxy_bypass_domains",
    "proxy_config",
    "proxy_pool",
    "search",
];

const PROXY_TEST_FIELDS: [&str; 10] = [
    "clear_credential",
    "credential",
    "credential_vault",
    "enabled",
    "id",
    "name",
    "password",
    "scope",
    "url",
    "username",
];

fn experiments_static_doc() -> &'static Value {
    static DOC: OnceLock<Value> = OnceLock::new();
    DOC.get_or_init(|| serde_json::from_str(EXPERIMENTS_STATIC_JSON).unwrap_or_else(|_| json!({})))
}

fn require_admin<'a>(
    method: &Method,
    path: &str,
    principal: Option<&'a AuthContext>,
    request_id: &str,
) -> Result<&'a AuthContext, Response<BoxBody>> {
    if require_owner_id(principal).is_none() {
        return Err(v4_unauthorized(method, path, request_id));
    }
    let Some(ctx) = principal else {
        return Err(v4_unauthorized(method, path, request_id));
    };
    if !ctx.has_scope("admin") {
        return Err(v4_forbidden(
            method,
            "Admin scope required",
            path,
            request_id,
        ));
    }
    Ok(ctx)
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    *method == Method::POST
        && matches!(path, "/api/v4/server-config" | "/api/v4/network/proxy-test")
}

/// Whether this module owns the read route. Readiness uses this instead of the
/// generated operation table: a contract entry alone does not prove that the
/// serving binary wired a handler.
pub(crate) fn claims_read(method: &Method, path: &str) -> bool {
    matches!(method, &Method::GET | &Method::HEAD) && path == "/api/v4/server-config"
}

fn read_saved_server_config(routes: &NativeRoutes) -> Map<String, Value> {
    server_config::read_saved(&routes.config_dir())
}

/// The server default for conversations without a model selection.
pub(super) fn default_conversation_model(routes: &NativeRoutes) -> String {
    server_config::default_conversation_model(&read_saved_server_config(routes))
}

pub(super) fn default_conversation_provider(routes: &NativeRoutes) -> String {
    server_config::default_conversation_provider(&read_saved_server_config(routes))
}

/// Read the saved server config once from `config_dir` and return both the
/// default conversation model and default provider (suitable for `spawn_blocking`
/// callers that must not block Tokio async worker threads on FUSE reads).
pub(super) fn default_conversation_model_and_provider_from_dir(
    config_dir: &std::path::Path,
) -> (String, String) {
    let saved = server_config::read_saved(config_dir);
    (
        server_config::default_conversation_model(&saved),
        server_config::default_conversation_provider(&saved),
    )
}

fn value_as_trimmed_str(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.trim().to_owned(),
        _ => String::new(),
    }
}

/// The save-owned Feishu block as Settings renders it. Secrets are never
/// echoed; only their presence is reported.
fn feishu_config_view(saved: &Map<String, Value>) -> Value {
    let saved_feishu = saved.get("feishu").and_then(Value::as_object);
    let env_app_id = std::env::var("FEISHU_APP_ID").unwrap_or_default();
    let env_app_secret = std::env::var("FEISHU_APP_SECRET").unwrap_or_default();
    let app_id = saved_feishu
        .and_then(|f| f.get("app_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| env_app_id.trim().to_owned());
    let has_secret = saved_feishu
        .and_then(|f| f.get("app_secret"))
        .and_then(Value::as_str)
        .is_some_and(|value| !value.trim().is_empty())
        || !env_app_secret.trim().is_empty();
    let configured = !app_id.is_empty() && has_secret;
    let app_id_masked = if app_id.chars().count() > 4 {
        let tail: String = app_id
            .chars()
            .rev()
            .take(4)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        format!("***{tail}")
    } else if app_id.is_empty() {
        String::new()
    } else {
        "*".repeat(app_id.chars().count())
    };
    let allowed_users = saved_feishu
        .and_then(|f| f.get("allowed_users"))
        .cloned()
        .or_else(|| {
            std::env::var("FEISHU_ALLOWED_USERS").ok().map(|raw| {
                Value::Array(
                    raw.split(',')
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(|value| Value::String(value.to_owned()))
                        .collect(),
                )
            })
        })
        .unwrap_or_else(|| json!([]));
    let status = if configured {
        json!({
            "state": "runtime_unavailable",
            "detail": "Feishu native bot runtime is not enabled on this server",
        })
    } else {
        json!({"state": "disabled", "detail": ""})
    };
    json!({
        "enabled": configured,
        "app_id": app_id,
        "app_id_masked": app_id_masked,
        "has_secret": has_secret,
        "allowed_users": allowed_users,
        "connected": false,
        "status": status,
    })
}

/// Saved proxy-pool entries with vault references and no plaintext or live
/// health; the Python view also exposed only references and best-effort health.
fn proxy_pool_view(saved: &Map<String, Value>) -> Value {
    let entries = saved
        .get("proxy_pool")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let view: Vec<Value> = entries
        .iter()
        .filter_map(Value::as_object)
        .filter_map(|entry| {
            let url = entry
                .get("url")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())?;
            let credential_vault = entry
                .get("credential_vault")
                .and_then(Value::as_str)
                .unwrap_or("");
            Some(json!({
                "id": entry.get("id").cloned().unwrap_or_else(|| json!("")),
                "name": entry.get("name").cloned().unwrap_or_else(|| json!("")),
                "url": url,
                "scope": entry.get("scope").cloned().unwrap_or_else(|| json!("subscription")),
                "enabled": entry.get("enabled").and_then(Value::as_bool).unwrap_or(true),
                "credential_vault": credential_vault,
                "has_credential": !credential_vault.is_empty(),
                "health": {
                    "fails": 0,
                    "ewma_ms": Value::Null,
                    "cooling": false,
                },
            }))
        })
        .collect();
    Value::Array(view)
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
    match (method, path) {
        (&Method::GET | &Method::HEAD, "/api/v4/experiments/capabilities") => {
            if require_owner_id(principal).is_none() {
                return Some(v4_unauthorized(method, path, request_id));
            }
            Some(v4_conditional_read_response(
                method,
                headers,
                experiments_static_doc(),
                request_id,
            ))
        }
        (&Method::GET | &Method::HEAD, "/api/v4/cost-experiments/report") => {
            handle_cost_experiment_report(
                routes, method, path, query, headers, principal, request_id,
            )
            .await
        }
        (&Method::GET | &Method::HEAD, "/api/v4/server-config") => {
            handle_get_server_config(routes, method, path, principal, request_id, None).await
        }
        (&Method::POST, "/api/v4/server-config") => {
            handle_post_server_config(routes, method, path, headers, body, principal, request_id)
                .await
        }
        (&Method::POST, "/api/v4/network/proxy-test") => {
            handle_network_proxy_test(routes, method, path, headers, body, principal, request_id)
                .await
        }
        _ => None,
    }
}

async fn handle_cost_experiment_report(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let days: i64 = match query_param(query, "days") {
        None => 14,
        Some(raw) => match raw.trim().parse::<i64>() {
            Ok(v) => v,
            Err(_) => {
                return Some(v4_bad_request(
                    method,
                    "days must be an integer between 1 and 90",
                    path,
                    request_id,
                ));
            }
        },
    };
    if !(1..=90).contains(&days) {
        return Some(v4_bad_request(
            method,
            "days must be between 1 and 90",
            path,
            request_id,
        ));
    }
    let saved = read_saved_server_config(routes);
    let report_error = || {
        v4_internal_error(
            method,
            "Could not assemble the cost experiment report",
            path,
            request_id,
        )
    };
    let Ok(mut report) = CostExperimentReport::new(
        saved.get("cost_experiment").unwrap_or(&Value::Null),
        days,
        now_millis(),
        owner_id,
    ) else {
        return Some(report_error());
    };
    while let Some(query) = report.next_query() {
        let page = match routes
            .query("task_results.cost_experiment_scan", query.clone())
            .await
        {
            Ok(page) => page,
            Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
        };
        if report.accept_page(page).is_err() {
            return Some(report_error());
        }
    }
    Some(match report.finish() {
        Ok(document) => v4_conditional_read_response(method, headers, &document, request_id),
        Err(_) => report_error(),
    })
}

fn search_gateway_view(routes: &NativeRoutes, saved: &Map<String, Value>) -> Value {
    let Some(gateway) = saved
        .get("search")
        .and_then(Value::as_object)
        .and_then(|search| search.get("gateway"))
        .and_then(Value::as_object)
        .cloned()
    else {
        return json!({
            "provider": "",
            "enabled": false,
            "has_key": false,
            "key_hint": "",
            "endpoint": "",
            "mode": "fallback",
        });
    };
    let mut view = gateway;
    let inline_key = view
        .remove("api_key")
        .and_then(|value| value.as_str().map(str::trim).map(str::to_owned))
        .filter(|value| !value.is_empty());
    let name = view
        .get("id")
        .and_then(Value::as_str)
        .map(|id| format!("search_gateway_{id}_key"))
        .unwrap_or_else(|| "search_gateway_key".to_owned());
    let stored = crate::routes::fernet::vault_get_entry(&routes.config_dir(), &name)
        .ok()
        .flatten();
    let secret = stored.or(inline_key);
    let has_key = secret.is_some()
        || view
            .get("has_key")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    let hint = secret
        .as_deref()
        .map(crate::routes::fernet::vault_hint)
        .unwrap_or_default();
    view.insert("has_key".to_owned(), Value::Bool(has_key));
    view.insert("key_hint".to_owned(), Value::String(hint));
    Value::Object(view)
}

#[inline(never)]
pub(super) fn handle_get_with_model_routing<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    path: &'a str,
    principal: Option<&'a AuthContext>,
    request_id: &'a str,
    preloaded_model_routing: Option<&'a Value>,
) -> crate::routes::DispatchFuture<'a> {
    Box::pin(handle_get_server_config(
        routes,
        method,
        path,
        principal,
        request_id,
        preloaded_model_routing,
    ))
}

async fn handle_get_server_config(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
    preloaded_model_routing: Option<&Value>,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let is_admin = principal.is_some_and(|ctx| ctx.has_scope("admin"));
    let saved = read_saved_server_config(routes);

    let cost_experiment_raw = if is_admin {
        saved.get("cost_experiment").unwrap_or(&Value::Null)
    } else {
        &Value::Null
    };
    let cost_experiment = match cost_experiments::normalize_config(cost_experiment_raw, false) {
        Ok(config) => config,
        Err(_) => {
            return Some(v4_internal_error(
                method,
                "Could not read the cost experiment configuration",
                path,
                request_id,
            ))
        }
    };
    let sdoc = server_config_static_doc();
    let mut models = sdoc
        .get("default_models")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if let Some(saved_models) = saved.get("models").and_then(Value::as_object) {
        for (k, v) in saved_models {
            models.insert(k.clone(), v.clone());
        }
    }
    let mut model_defaults = sdoc
        .get("default_model_defaults")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if let Some(saved_md) = saved.get("model_defaults").and_then(Value::as_object) {
        for (k, v) in saved_md {
            model_defaults.insert(k.clone(), v.clone());
        }
    }
    model_defaults
        .entry("default_provider_id".to_owned())
        .or_insert_with(|| Value::String(String::new()));
    model_defaults
        .entry("fallback_provider_id".to_owned())
        .or_insert_with(|| Value::String(String::new()));

    let search_info = if is_admin {
        let skip_domains: Vec<Value> = saved
            .get("search")
            .and_then(Value::as_object)
            .and_then(|s| s.get("skip_domains"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        json!({
            "skip_domains": skip_domains,
            "gateway": search_gateway_view(routes, &saved),
            "gateway_catalog": sdoc.get("gateway_catalog").cloned().unwrap_or_else(|| json!({})),
        })
    } else {
        json!({
            "skip_domains": [],
            "gateway": {
                "provider": "",
                "enabled": false,
                "has_key": false,
                "key_hint": "",
                "endpoint": "",
                "mode": "fallback",
            },
            "gateway_catalog": {},
        })
    };

    let server_info = if is_admin {
        let cfg_path_str = routes
            .config_dir()
            .join("server_config.json")
            .to_string_lossy()
            .into_owned();
        json!({
            "Runtime": "Rust",
            "Config Path": cfg_path_str,
            "Model Routing": "/api/v1/model-routing",
        })
    } else {
        json!({
            "Runtime": "Rust",
            "Model Routing": "/api/v1/model-routing",
        })
    };

    let sandbox_info = sandbox_posture_view();

    let feishu_info = if is_admin {
        feishu_config_view(&saved)
    } else {
        json!({
            "enabled": false,
            "app_id": "",
            "app_id_masked": "",
            "has_secret": false,
            "allowed_users": [],
            "connected": false,
            "status": {"state": "disabled", "detail": ""},
        })
    };

    let pricing_data = load_pricing_data(routes).await;
    let usd_to_cny = pricing_data
        .get("usdToCny")
        .and_then(Value::as_f64)
        .unwrap_or(crate::routes::pricing::DEFAULT_USD_CNY_RATE);
    let mut usd_rates = pricing_data
        .get("usdRates")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    usd_rates
        .entry("USD".to_owned())
        .or_insert_with(|| json!(1.0));
    usd_rates
        .entry("CNY".to_owned())
        .or_insert_with(|| json!(usd_to_cny));
    let model_price_display = json!({
        "base_currency": "USD",
        "usd_rates": Value::Object(usd_rates),
        "updated_at": pricing_data
            .get("exchangeRateUpdated")
            .or_else(|| pricing_data.get("updatedAt"))
            .and_then(Value::as_i64)
            .unwrap_or(0),
        "source": pricing_data
            .get("exchangeRateSource")
            .or_else(|| pricing_data.get("source"))
            .and_then(Value::as_str)
            .unwrap_or("default"),
    });

    let network_info = if is_admin {
        let proxy_pool = proxy_pool_view(&saved);
        let saved_pc = saved
            .get("proxy_config")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let http_proxy = value_as_trimmed_str(saved_pc.get("http_proxy"));
        let https_proxy = value_as_trimmed_str(saved_pc.get("https_proxy"));
        let env_http = std::env::var("HTTP_PROXY")
            .or_else(|_| std::env::var("http_proxy"))
            .unwrap_or_default();
        let env_https = std::env::var("HTTPS_PROXY")
            .or_else(|_| std::env::var("https_proxy"))
            .unwrap_or_default();
        let proxy_configured = !http_proxy.is_empty()
            || !https_proxy.is_empty()
            || !env_http.is_empty()
            || !env_https.is_empty();
        json!({
            "http_proxy": http_proxy,
            "https_proxy": https_proxy,
            "env_http_proxy": env_http,
            "env_https_proxy": env_https,
            "proxy_configured": proxy_configured,
            "proxy_bypass_domains": saved.get("proxy_bypass_domains").cloned().unwrap_or_else(|| json!([])),
            "env_proxy_bypass": std::env::var("PROXY_BYPASS_DOMAINS").unwrap_or_default(),
            "proxy_pool": proxy_pool,
        })
    } else {
        json!({
            "http_proxy": "",
            "https_proxy": "",
            "env_http_proxy": "",
            "env_https_proxy": "",
            "proxy_configured": false,
            "proxy_bypass_domains": [],
            "env_proxy_bypass": "",
            "proxy_pool": [],
        })
    };

    let mt_provider_info = if is_admin {
        let mt_saved = saved
            .get("mt_provider")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        json!({
            "provider": mt_saved.get("provider").and_then(Value::as_str).unwrap_or("niutrans"),
            "api_url": mt_saved.get("api_url").and_then(Value::as_str).unwrap_or(""),
            "api_key": mt_saved.get("api_key").and_then(Value::as_str).unwrap_or(""),
            "app_id": mt_saved.get("app_id").and_then(Value::as_str).unwrap_or(""),
            "enabled": mt_saved.get("enabled").and_then(Value::as_bool).unwrap_or(false),
        })
    } else {
        json!({
            "provider": "",
            "api_url": "",
            "api_key": "",
            "app_id": "",
            "enabled": false,
        })
    };

    let mut context_policy = sdoc
        .get("context")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let fetched_model_routing: Value;
    let model_routing_row: &Value = match preloaded_model_routing {
        Some(row) => row,
        None => {
            let tenant_id = tenant_id_str(principal);
            let mr_payload = super::model_routing::model_routing_boundary(owner_id, &tenant_id);
            fetched_model_routing = routes
                .query("model_routing.get", mr_payload)
                .await
                .unwrap_or(Value::Null);
            &fetched_model_routing
        }
    };
    let mut per_model_ctx = Map::new();
    if let Some(offerings) = model_routing_row
        .pointer("/document/offerings")
        .and_then(Value::as_array)
    {
        for off in offerings {
            if off.get("enabled").and_then(Value::as_bool) == Some(false) {
                continue;
            }
            let ctx_win = off
                .get("context_window")
                .or_else(|| off.get("contextWindow"))
                .or_else(|| off.pointer("/limits/context_window"))
                .or_else(|| off.pointer("/limits/max_context_tokens"))
                .and_then(Value::as_u64)
                .filter(|&v| v > 0);
            let Some(limit) = ctx_win else {
                continue;
            };
            let pid = off.get("provider_id").and_then(Value::as_str).unwrap_or("");
            let mid = off
                .pointer("/model/model_id")
                .and_then(Value::as_str)
                .or_else(|| off.get("wire_model_id").and_then(Value::as_str))
                .unwrap_or("");
            if mid.is_empty() {
                continue;
            }
            if !pid.is_empty() {
                per_model_ctx.insert(format!("{pid}::{mid}"), Value::from(limit));
            }
            per_model_ctx
                .entry(mid.to_owned())
                .or_insert_with(|| Value::from(limit));
        }
    }
    context_policy.insert("per_model".to_owned(), Value::Object(per_model_ctx));

    let feature_flags = read_features_flags(routes);
    let mut external_runtimes: Vec<_> = super::oauth::antigravity_runtime_catalog_with_doc(
        routes,
        principal,
        Some(model_routing_row),
    )
    .await
    .into_iter()
    .collect();
    if let Some(opencode) = super::oauth::opencode_runtime_catalog(routes, principal).await {
        external_runtimes.push(opencode);
    }
    external_runtimes
        .extend(super::oauth::extra_external_cli_runtime_catalogs(routes, principal).await);
    // Runtime generation identity + resident capability handshake, so the
    // browser can tell "CLI missing" apart from "engine predates this build"
    // instead of rendering both as an unexplained unavailable state.
    let runtime_info = if is_admin {
        let opencode_ready = super::oauth::opencode_turn_ready(routes).await;
        json!({
            "generation": std::env::var("TOFU_RUNTIME_GENERATION").ok().filter(|v| !v.is_empty()),
            "sourceRevision": std::env::var("TOFU_RUNTIME_SOURCE_REVISION").ok().filter(|v| !v.is_empty()),
            "antigravityReady": super::oauth::antigravity_turn_ready(routes).await,
            "opencodeReady": opencode_ready,
            "externalCliModeCReady": opencode_ready,
        })
    } else {
        json!({
            "generation": Value::Null,
            "sourceRevision": Value::Null,
            "antigravityReady": false,
            "opencodeReady": false,
            "externalCliModeCReady": false,
        })
    };

    let payload = json!({
        "providers": [],
        "presets": saved.get("presets").cloned().unwrap_or_else(|| json!({})),
        "models": Value::Object(models),
        "search": search_info,
        "server_info": server_info,
        "sandbox": sandbox_info,
        "feishu": feishu_info,
        "mcp_tool_summary": {"servers": [], "total": 0},
        "feature_flags": feature_flags,
        "runtime": runtime_info,
        "external_runtimes": external_runtimes,
        "dropdown_models": [],
        "model_folds": {},
        "hidden_models": saved.get("hidden_models").cloned().unwrap_or_else(|| json!([])),
        "hidden_ig_models": saved.get("hidden_ig_models").cloned().unwrap_or_else(|| json!([])),
        "provider_pricing": {},
        "model_pricing": sdoc.get("model_pricing").cloned().unwrap_or_else(|| json!({})),
        "model_price_display": model_price_display,
        "model_limits": saved.get("model_limits").cloned().unwrap_or_else(|| json!({})),
        "model_context_limits": saved.get("model_context_limits").cloned().unwrap_or_else(|| json!({})),
        "model_defaults": Value::Object(model_defaults),
        "network": network_info,
        "mt_provider": mt_provider_info,
        "upload": sdoc.get("upload").cloned().unwrap_or_else(|| json!({})),
        "context": Value::Object(context_policy),
        "translation": sdoc.get("translation").cloned().unwrap_or_else(|| json!({})),
        "langDetect": sdoc.get("langDetect").cloned().unwrap_or_else(|| json!({})),
        "capability_taxonomy": sdoc.get("capability_taxonomy").cloned().unwrap_or_else(|| json!({})),
        "cost_experiment": cost_experiment,
    });
    // Admin responses may carry plaintext `mt_provider.api_key` and raw proxy URLs,
    // so never allow browser HTTP cache storage, ETag revalidation, or gzip framing.
    Some(v4_json_response_with_headers(
        method,
        StatusCode::OK,
        &payload,
        request_id,
        Some("private, no-store"),
        &[],
    ))
}

fn sandbox_posture_view() -> Value {
    #[cfg(target_os = "linux")]
    let (mechanism, available) = {
        use std::io::Read as _;
        let mut raw = String::new();
        let active = std::fs::File::open("/sys/kernel/security/lsm")
            .and_then(|file| file.take(4096).read_to_string(&mut raw))
            .is_ok()
            && raw
                .trim()
                .split(',')
                .any(|entry| entry.trim() == "landlock");
        ("landlock", active)
    };
    #[cfg(target_os = "macos")]
    let (mechanism, available) = (
        "seatbelt",
        std::path::Path::new("/usr/bin/sandbox-exec").is_file(),
    );
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let (mechanism, available) = ("static_guards", true);

    json!({
        "mode": "workspace",
        "mechanism": mechanism,
        "available": available,
        "platform": std::env::consts::OS,
        "static_guards": true,
        "read_only": true,
    })
}

async fn handle_post_server_config(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if let Err(resp) = require_admin(method, path, principal, request_id) {
        return Some(resp);
    }
    let data = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&SERVER_CONFIG_SAVE_FIELDS),
    ) {
        Ok(m) => m,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };
    if data.contains_key("providers")
        || data.contains_key("model_catalog")
        || data.contains_key("models")
    {
        return Some(v4_problem_with_code(
            method,
            StatusCode::BAD_REQUEST,
            "legacy_model_routing_state_removed",
            "providers[].models, server-config models, and model_catalog/v1 were removed as write authorities; use /api/v1/model-routing with revision CAS",
            path,
            request_id,
        ));
    }
    // Validate search.skip_domains type natively.
    if let Some(Value::Object(search)) = data.get("search") {
        if let Some(sd) = search.get("skip_domains") {
            if !sd.is_array() {
                return Some(v4_bad_request(
                    method,
                    "search.skip_domains: must be a list of saved URL rules",
                    path,
                    request_id,
                ));
            }
        }
    }
    let mut data = data;

    // Proxy pool credentials are split into the encrypted vault before the
    // config write, exactly as the retired Python owner did.
    let mut pool_prep: Option<Value> = None;
    if let Some(raw_pool) = data.get("proxy_pool") {
        let sanitized = tofu_core_utils::network_auth::sanitize_proxy_pool(raw_pool);
        let error = sanitized
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if !error.is_empty() {
            return Some(v4_bad_request(
                method,
                &format!("proxy_pool: {error}"),
                path,
                request_id,
            ));
        }
        let creds = sanitized
            .get("creds")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        for (id, secret) in creds {
            let Some(secret) = secret.as_str().filter(|s| !s.is_empty()) else {
                continue;
            };
            if let Err(error) = crate::routes::fernet::vault_set_entry_async(
                routes.config_dir(),
                format!("proxy_{id}_auth"),
                secret.to_owned(),
                Some("proxy pool credential".to_owned()),
            )
            .await
            {
                let detail = match error {
                    crate::routes::fernet::VaultError::BadInput(detail) => detail,
                    crate::routes::fernet::VaultError::Internal(detail) => detail,
                };
                return Some(v4_bad_request(
                    method,
                    &format!("proxy_pool credential: {detail}"),
                    path,
                    request_id,
                ));
            }
        }
        pool_prep = sanitized.get("entries").cloned();
    }

    let mut bypass_prep: Option<Value> = None;
    if let Some(raw_bypass) = data.get("proxy_bypass_domains") {
        let sanitized = tofu_core_utils::network_auth::sanitize_bypass_domains(raw_bypass);
        let error = sanitized
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if !error.is_empty() {
            return Some(v4_bad_request(
                method,
                &format!("proxy_bypass_domains: {error}"),
                path,
                request_id,
            ));
        }
        bypass_prep = sanitized.get("values").cloned();
    }

    if let Some(search) = data.get("search").and_then(Value::as_object).cloned() {
        if let Some(raw_skip) = search.get("skip_domains") {
            if !raw_skip.is_array() {
                return Some(v4_bad_request(
                    method,
                    "search.skip_domains: must be a list of saved URL rules",
                    path,
                    request_id,
                ));
            }
        }
        if let Some(gateway) = search.get("gateway").and_then(Value::as_object).cloned() {
            let mut gateway = gateway;
            let api_key = gateway
                .remove("api_key")
                .and_then(|value| value.as_str().map(str::trim).map(str::to_owned))
                .filter(|value| !value.is_empty());
            if let Some(api_key) = api_key {
                let name = gateway
                    .get("id")
                    .and_then(Value::as_str)
                    .map(|id| format!("search_gateway_{id}_key"))
                    .unwrap_or_else(|| "search_gateway_key".to_owned());
                if let Err(error) = crate::routes::fernet::vault_set_entry_async(
                    routes.config_dir(),
                    name,
                    api_key,
                    Some("search gateway api key".to_owned()),
                )
                .await
                {
                    let detail = match error {
                        crate::routes::fernet::VaultError::BadInput(detail) => detail,
                        crate::routes::fernet::VaultError::Internal(detail) => detail,
                    };
                    return Some(v4_bad_request(
                        method,
                        &format!("search.gateway api_key: {detail}"),
                        path,
                        request_id,
                    ));
                }
                gateway.insert("has_key".to_owned(), Value::Bool(true));
            }
            if let Some(search) = data.get_mut("search").and_then(Value::as_object_mut) {
                search.insert("gateway".to_owned(), Value::Object(gateway));
            }
        }
    }

    let cfg_path = routes.config_dir().join("server_config.json");
    let data_clone = data.clone();
    let pool_prep = pool_prep.clone();
    let bypass_prep = bypass_prep.clone();
    let res = crate::spawn_blocking(move || {
        update_json_file_atomic(&cfg_path, Value::Object(Map::new()), true, |current| {
            let mut existing = current.as_object().cloned().unwrap_or_default();
            let before = serde_json::to_string(&existing).unwrap_or_default();
            let mut changes: Vec<String> = Vec::new();

            if let Some(raw_cost) = data_clone.get("cost_experiment") {
                if let Some(updated) = cost_experiments::update_config(
                    existing.get("cost_experiment"),
                    raw_cost,
                    now_millis(),
                )? {
                    changes.push(format!(
                        "cost_experiment (lifecycle={} traffic={}% optimized={}%)",
                        updated["lifecycle"].as_str().unwrap_or("draft"),
                        updated["traffic_percent"],
                        updated["treatment_percent"],
                    ));
                    existing.insert("cost_experiment".to_owned(), updated);
                }
            }

            if let Some(Value::Object(presets)) = data_clone.get("presets") {
                existing.insert("presets".to_owned(), Value::Object(presets.clone()));
                changes.push("presets".to_owned());
            }
            if let Some(Value::Object(search)) = data_clone.get("search") {
                let prior_search = existing
                    .get("search")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                let mut updated_search = Map::new();
                if let Some(skip) = search.get("skip_domains") {
                    updated_search.insert("skip_domains".to_owned(), skip.clone());
                    updated_search.insert("skip_domains_schema".to_owned(), json!(2));
                } else if let Some(skip) = prior_search.get("skip_domains") {
                    updated_search.insert("skip_domains".to_owned(), skip.clone());
                    if let Some(schema) = prior_search.get("skip_domains_schema") {
                        updated_search.insert("skip_domains_schema".to_owned(), schema.clone());
                    }
                }
                if let Some(gateway) = search.get("gateway") {
                    updated_search.insert("gateway".to_owned(), gateway.clone());
                } else if let Some(gateway) = prior_search.get("gateway") {
                    updated_search.insert("gateway".to_owned(), gateway.clone());
                }
                if let Some(skips) = prior_search.get("fetch_skip_domains") {
                    updated_search.insert("fetch_skip_domains".to_owned(), skips.clone());
                }
                existing.insert("search".to_owned(), Value::Object(updated_search));
                changes.push("search.*".to_owned());
            }
            if let Some(bypass) = bypass_prep.clone() {
                existing.insert("proxy_bypass_domains".to_owned(), bypass);
                changes.push("proxy_bypass_domains".to_owned());
            }
            if let Some(pool) = pool_prep.clone() {
                let pool_len = pool.as_array().map(Vec::len).unwrap_or(0);
                existing.insert("proxy_pool".to_owned(), pool);
                let legacy_has_proxy = existing
                    .get("proxy_config")
                    .and_then(Value::as_object)
                    .is_some_and(|pc| {
                        ["http_proxy", "https_proxy"].iter().any(|key| {
                            pc.get(*key)
                                .and_then(Value::as_str)
                                .is_some_and(|value| !value.is_empty())
                        })
                    });
                if legacy_has_proxy {
                    existing.insert(
                        "proxy_config".to_owned(),
                        json!({"http_proxy": "", "https_proxy": ""}),
                    );
                    changes.push("proxy_config retired (migrated to pool)".to_owned());
                }
                changes.push(format!("proxy_pool ({pool_len} entries)"));
            }
            if let Some(Value::Object(feishu)) = data_clone.get("feishu") {
                let mut block = Map::new();
                for key in ["app_id", "app_secret", "allowed_users"] {
                    if let Some(value) = feishu.get(key) {
                        block.insert(key.to_owned(), value.clone());
                    }
                }
                if !block.contains_key("app_secret") {
                    if let Some(secret) = existing
                        .get("feishu")
                        .and_then(Value::as_object)
                        .and_then(|prior| prior.get("app_secret"))
                    {
                        block.insert("app_secret".to_owned(), secret.clone());
                    }
                }
                existing.insert("feishu".to_owned(), Value::Object(block));
                changes.push("feishu".to_owned());
            }
            if let Some(Value::Array(hm)) = data_clone.get("hidden_models") {
                existing.insert("hidden_models".to_owned(), Value::Array(hm.clone()));
                changes.push("hidden_models".to_owned());
            }
            if let Some(Value::Array(hig)) = data_clone.get("hidden_ig_models") {
                existing.insert("hidden_ig_models".to_owned(), Value::Array(hig.clone()));
                changes.push("hidden_ig_models".to_owned());
            }
            if let Some(Value::Object(md)) = data_clone.get("model_defaults") {
                existing.insert("model_defaults".to_owned(), Value::Object(md.clone()));
                if let Some(dm) = md
                    .get("default_model")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    let presets_entry = existing
                        .entry("presets".to_owned())
                        .or_insert_with(|| Value::Object(Map::new()));
                    if let Some(po) = presets_entry.as_object_mut() {
                        po.insert("opus".to_owned(), Value::String(dm.to_owned()));
                    }
                    let models_entry = existing
                        .entry("models".to_owned())
                        .or_insert_with(|| Value::Object(Map::new()));
                    if let Some(mo) = models_entry.as_object_mut() {
                        mo.insert("LLM_MODEL".to_owned(), Value::String(dm.to_owned()));
                    }
                }
                let fb = md
                    .get("fallback_model")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let models_entry = existing
                    .entry("models".to_owned())
                    .or_insert_with(|| Value::Object(Map::new()));
                if let Some(mo) = models_entry.as_object_mut() {
                    mo.insert("fallback_model".to_owned(), Value::String(fb));
                }
                changes.push("model_defaults".to_owned());
            }
            if let Some(Value::Object(pc)) = data_clone.get("proxy_config") {
                existing.insert(
                    "proxy_config".to_owned(),
                    json!({
                        "http_proxy": value_as_trimmed_str(pc.get("http_proxy")),
                        "https_proxy": value_as_trimmed_str(pc.get("https_proxy")),
                    }),
                );
                changes.push("proxy_config".to_owned());
            }
            if let Some(Value::Object(mt)) = data_clone.get("mt_provider") {
                let prov = value_as_trimmed_str(mt.get("provider"));
                existing.insert(
                    "mt_provider".to_owned(),
                    json!({
                        "provider": if prov.is_empty() { "niutrans".to_owned() } else { prov },
                        "api_url": value_as_trimmed_str(mt.get("api_url")),
                        "api_key": value_as_trimmed_str(mt.get("api_key")),
                        "app_id": value_as_trimmed_str(mt.get("app_id")),
                        "enabled": mt.get("enabled").and_then(Value::as_bool).unwrap_or(false),
                    }),
                );
                changes.push("mt_provider".to_owned());
            }

            let after = serde_json::to_string(&existing).unwrap_or_default();
            if after == before {
                Ok::<_, CoreUtilsError>((None, Vec::new()))
            } else {
                Ok((Some(Value::Object(existing)), changes))
            }
        })
    })
    .await;

    match res {
        Ok(Ok(changes)) => Some(v4_json_response(
            method,
            StatusCode::OK,
            &json!({
                "needs_restart": false,
                "changes": changes,
            }),
            request_id,
        )),
        Ok(Err(JsonFileError::Mutator(error)))
            if matches!(
                error.error_type.as_str(),
                "CostExperimentBadRequest" | "CostExperimentTransitionError"
            ) =>
        {
            Some(v4_bad_request(
                method,
                &format!("cost_experiment: {}", error.message),
                path,
                request_id,
            ))
        }
        Ok(Err(_)) | Err(_) => Some(v4_internal_error(
            method,
            "Failed to write config file",
            path,
            request_id,
        )),
    }
}

enum ProxyHostCheck {
    Allowed,
    ResolveDns { host: String, port: u16 },
    Invalid(&'static str),
    Blocked,
}

fn clean_host(raw: &str) -> String {
    raw.trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

fn is_loopback_hostname(host_clean: &str) -> bool {
    host_clean == "localhost" || host_clean.ends_with(".localhost")
}

fn is_reserved_internal_hostname(host_clean: &str) -> bool {
    host_clean.ends_with(".local")
        || host_clean.ends_with(".internal")
        || host_clean.ends_with(".home.arpa")
}

/// Validate a proxy URL against outbound SSRF policy:
/// - Only `http`, `https`, `socks5`, `socks5h` with no path/query/fragment and non-zero port.
/// - Loopback (`localhost` / `*.localhost` / `127.0.0.0/8` / `::1`) is allowed only for a
///   host-level personal admin (`tenant_id.is_none()`) in `Open` or `Private` mode so local
///   proxies such as `http://127.0.0.1:17890` (`mihomo`) remain testable.
/// - All other non-public IPs (RFC1918, link-local / cloud metadata `169.254.0.0/16`,
///   `0.0.0.0`, CGNAT, ULA, multicast, broadcast) and internal host suffixes are blocked.
fn check_proxy_url_policy(parsed: &url::Url, allow_loopback: bool) -> ProxyHostCheck {
    if !(parsed.path().is_empty() || parsed.path() == "/")
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return ProxyHostCheck::Invalid(
            "proxy-test: proxy url must not include a path, query, or fragment",
        );
    }
    if parsed.port() == Some(0) {
        return ProxyHostCheck::Invalid("proxy-test: proxy port must be between 1 and 65535");
    }
    let Some(host) = parsed.host_str() else {
        return ProxyHostCheck::Invalid("proxy-test: proxy url missing host");
    };
    let host_clean = clean_host(host);
    if host_clean.is_empty() {
        return ProxyHostCheck::Invalid("proxy-test: proxy url missing host");
    }
    if is_loopback_hostname(&host_clean) {
        return if allow_loopback {
            ProxyHostCheck::Allowed
        } else {
            ProxyHostCheck::Blocked
        };
    }
    if is_reserved_internal_hostname(&host_clean) {
        return ProxyHostCheck::Blocked;
    }
    if let Ok(ip) = host_clean.parse::<IpAddr>() {
        if ip_is_public(ip) || (allow_loopback && is_loopback_ip(ip)) {
            return ProxyHostCheck::Allowed;
        }
        return ProxyHostCheck::Blocked;
    }
    let port = parsed.port_or_known_default().unwrap_or(1080);
    ProxyHostCheck::ResolveDns {
        host: host_clean,
        port,
    }
}

fn probe_target_is_public_https(target: &str) -> bool {
    let Ok(parsed) = url::Url::parse(target) else {
        return false;
    };
    if parsed.scheme() != "https" || !parsed.username().is_empty() || parsed.password().is_some() {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let host_clean = clean_host(host);
    if host_clean.is_empty()
        || is_loopback_hostname(&host_clean)
        || is_reserved_internal_hostname(&host_clean)
    {
        return false;
    }
    if let Ok(ip) = host_clean.parse::<IpAddr>() {
        return ip_is_public(ip);
    }
    true
}

fn redact_proxy_url(parsed: &url::Url, scheme_lower: &str) -> String {
    let host = parsed.host_str().unwrap_or("");
    match parsed.port() {
        Some(port) => format!("{scheme_lower}://{host}:{port}"),
        None => format!("{scheme_lower}://{host}"),
    }
}

fn classify_proxy_probe_error(err: &reqwest::Error) -> (&'static str, &'static str, &'static str) {
    if err.is_timeout() {
        ("timeout", "timeout", "Proxy probe timed out")
    } else if err.is_connect() {
        ("network_error", "connect_failed", "Proxy connection failed")
    } else if err.is_request() {
        ("network_error", "request_failed", "Proxy request failed")
    } else {
        (
            "network_error",
            "network_error",
            "Proxy network probe failed",
        )
    }
}

async fn handle_network_proxy_test(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let ctx = match require_admin(method, path, principal, request_id) {
        Ok(ctx) => ctx,
        Err(resp) => return Some(resp),
    };
    let data = match parse_json_body(body, headers, false, false, Some(&PROXY_TEST_FIELDS)) {
        Ok(m) => m,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };
    let url = value_as_trimmed_str(data.get("url"));
    if url.is_empty() {
        return Some(v4_problem_with_code(
            method,
            StatusCode::BAD_REQUEST,
            "invalid_proxy_url",
            "proxy-test: proxy entry requires a url",
            path,
            request_id,
        ));
    }
    let lower = url.to_ascii_lowercase();
    if !(lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("socks5://")
        || lower.starts_with("socks5h://"))
    {
        return Some(v4_problem_with_code(
            method,
            StatusCode::BAD_REQUEST,
            "invalid_proxy_scheme",
            "proxy-test: unsupported proxy scheme (use http://, https://, socks5://, or socks5h://)",
            path,
            request_id,
        ));
    }
    let scope = value_as_trimmed_str(data.get("scope"));
    let scope = if scope.is_empty() {
        "subscription"
    } else {
        scope.as_str()
    };
    if !matches!(scope, "subscription" | "global" | "search") {
        return Some(v4_problem_with_code(
            method,
            StatusCode::BAD_REQUEST,
            "invalid_proxy_scope",
            "proxy-test: invalid scope (use subscription, global, or search)",
            path,
            request_id,
        ));
    }
    let Ok(parsed) = url::Url::parse(&url) else {
        return Some(v4_problem_with_code(
            method,
            StatusCode::BAD_REQUEST,
            "invalid_proxy_url",
            "proxy-test: invalid proxy url",
            path,
            request_id,
        ));
    };
    let allow_loopback = ctx.tenant_id.is_none()
        && matches!(
            routes.auth_mode_state().mode,
            AuthMode::Open | AuthMode::Private
        );
    let resolve_host = match check_proxy_url_policy(&parsed, allow_loopback) {
        ProxyHostCheck::Allowed => None,
        ProxyHostCheck::ResolveDns { host, port } => Some((host, port)),
        ProxyHostCheck::Invalid(detail) => {
            return Some(v4_problem_with_code(
                method,
                StatusCode::BAD_REQUEST,
                "invalid_proxy_url",
                detail,
                path,
                request_id,
            ));
        }
        ProxyHostCheck::Blocked => {
            return Some(v4_problem_with_code(
                method,
                StatusCode::BAD_REQUEST,
                "proxy_host_blocked",
                "proxy-test: proxy host is blocked by outbound network policy",
                path,
                request_id,
            ));
        }
    };
    // Upgrade `socks5://` to `socks5h://` so DNS resolves on the proxy side.
    let scheme_lower = if parsed.scheme().eq_ignore_ascii_case("socks5") {
        "socks5h"
    } else {
        parsed.scheme()
    };
    let probe_proxy_url = if parsed.scheme().eq_ignore_ascii_case("socks5") {
        if let Some((_, rest)) = url.split_once("://") {
            format!("socks5h://{rest}")
        } else {
            url.clone()
        }
    } else {
        url.clone()
    };
    let redacted_proxy = redact_proxy_url(&parsed, scheme_lower);
    let probe_target = match scope {
        "search" => "https://www.bing.com/robots.txt",
        "global" => "https://connectivitycheck.gstatic.com/generate_204",
        _ => "https://api.openai.com/",
    };
    if !probe_target_is_public_https(probe_target) {
        return Some(v4_problem_with_code(
            method,
            StatusCode::BAD_REQUEST,
            "invalid_probe_target",
            "proxy-test: probe target must be a public HTTPS endpoint",
            path,
            request_id,
        ));
    }
    let started = std::time::Instant::now();
    let mut pinned_proxy_addrs: Option<(String, Vec<std::net::SocketAddr>)> = None;
    if let Some((host, port)) = resolve_host {
        let lookup = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            tokio::net::lookup_host((host.as_str(), port)),
        )
        .await;
        match lookup {
            Ok(Ok(addrs)) => {
                let mut resolved = Vec::new();
                for addr in addrs {
                    if !ip_is_public(addr.ip()) {
                        return Some(v4_problem_with_code(
                            method,
                            StatusCode::BAD_REQUEST,
                            "proxy_host_blocked",
                            "proxy-test: proxy host resolves to a blocked address",
                            path,
                            request_id,
                        ));
                    }
                    resolved.push(addr);
                }
                if resolved.is_empty() {
                    return Some(v4_json_response(
                        method,
                        StatusCode::OK,
                        &json!({
                            "results": [{
                                "label": scope,
                                "target": probe_target,
                                "proxy": redacted_proxy,
                                "verdict": "network_error",
                                "status": 0,
                                "latency_ms": started.elapsed().as_millis() as i64,
                                "error_code": "dns_resolution_failed",
                                "error": "Proxy hostname could not be resolved",
                            }],
                            "any_ok": false,
                            "scope": scope,
                        }),
                        request_id,
                    ));
                }
                pinned_proxy_addrs = Some((host.clone(), resolved));
            }
            Ok(Err(_)) | Err(_) => {
                return Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({
                        "results": [{
                            "label": scope,
                            "target": probe_target,
                            "proxy": redacted_proxy,
                            "verdict": "network_error",
                            "status": 0,
                            "latency_ms": started.elapsed().as_millis() as i64,
                            "error_code": "dns_resolution_failed",
                            "error": "Proxy hostname could not be resolved",
                        }],
                        "any_ok": false,
                        "scope": scope,
                    }),
                    request_id,
                ));
            }
        }
    }
    let username = value_as_trimmed_str(data.get("username"));
    let password = value_as_trimmed_str(data.get("password"));
    let (auth_user, auth_pass) = if !username.is_empty() || !password.is_empty() {
        (username, password)
    } else {
        let cred = value_as_trimmed_str(data.get("credential"));
        if let Some((u, p)) = cred.split_once(':') {
            (u.to_owned(), p.to_owned())
        } else {
            (String::new(), String::new())
        }
    };
    crate::ensure_tls_crypto_provider();
    let (verdict, status, error_code, error) =
        match reqwest::Proxy::all(&probe_proxy_url).and_then(|proxy| {
            let proxy = if !auth_user.is_empty() || !auth_pass.is_empty() {
                proxy.basic_auth(&auth_user, &auth_pass)
            } else {
                proxy
            };
            let mut builder = reqwest::Client::builder()
                .proxy(proxy)
                .connect_timeout(std::time::Duration::from_secs(5))
                .timeout(std::time::Duration::from_secs(8))
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never());
            if let Some((ref host, ref addrs)) = pinned_proxy_addrs {
                builder = builder.resolve_to_addrs(host, addrs);
            }
            builder.build()
        }) {
            Err(_) => (
                "invalid_proxy",
                0,
                Some("invalid_proxy"),
                "Invalid proxy configuration".to_owned(),
            ),
            Ok(client) => match client.head(probe_target).send().await {
                Ok(resp) => {
                    let code = resp.status().as_u16() as i64;
                    if code == 407 {
                        (
                            "proxy_auth_required",
                            407,
                            Some("proxy_auth_required"),
                            "Proxy requires authentication (HTTP 407)".to_owned(),
                        )
                    } else if (200..500).contains(&code) {
                        ("ok", code, None, String::new())
                    } else {
                        (
                            "upstream_error",
                            code,
                            Some("upstream_error"),
                            format!("Proxy tunnel returned HTTP {code}"),
                        )
                    }
                }
                Err(err) => {
                    let (verdict, code, message) = classify_proxy_probe_error(&err);
                    (verdict, 0, Some(code), message.to_owned())
                }
            },
        };
    let latency_ms = started.elapsed().as_millis() as i64;
    let ok = verdict == "ok";
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "results": [{
                "label": scope,
                "target": probe_target,
                "proxy": redacted_proxy,
                "verdict": verdict,
                "status": status,
                "latency_ms": latency_ms,
                "error_code": error_code,
                "error": error,
            }],
            "any_ok": ok,
            "scope": scope,
        }),
        request_id,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::{local_admin_context, AuthContext};
    use crate::auth_mode::AuthModeState;
    use crate::authz::{self, AuthDecision};
    use crate::routes::{ApiStoragePort, RouteStorageError};
    use crate::storage_auth::{AuthError, AuthGate, CredentialValidator, GateDecision};
    use http_body_util::BodyExt;
    use std::collections::{BTreeSet, HashMap};
    use std::net::SocketAddr;
    use std::sync::Arc;

    struct StubStore;
    impl ApiStoragePort for StubStore {
        fn query(&self, _: &str, _: &Map<String, Value>) -> Result<Value, RouteStorageError> {
            Ok(Value::Null)
        }
        fn command(
            &self,
            _: &str,
            _: &Map<String, Value>,
            _: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            Ok(json!({}))
        }
    }

    struct MapValidator(HashMap<&'static str, AuthContext>);
    impl CredentialValidator for MapValidator {
        fn validate(&self, token: &str) -> Result<Option<AuthContext>, AuthError> {
            Ok(self.0.get(token).cloned())
        }
    }

    fn principal(scopes: &[&str], tenant_id: Option<&str>) -> AuthContext {
        AuthContext {
            key_id: "k".into(),
            name: "u".into(),
            scopes: scopes
                .iter()
                .map(|s| (*s).to_owned())
                .collect::<BTreeSet<_>>(),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(1),
            account_user_id: String::new(),
            tenant_id: tenant_id.map(str::to_owned),
        }
    }

    fn routes_with_mode(dir: &std::path::Path, mode: AuthMode) -> Arc<NativeRoutes> {
        NativeRoutes::with_store(Arc::new(StubStore))
            .with_data_dir(dir)
            .with_auth_mode_provider(Arc::new(move || AuthModeState {
                mode,
                since: 0.0,
                set_by: "test".into(),
                source: "test",
            }))
    }

    async fn read_json_resp(resp: Response<BoxBody>) -> (StatusCode, Value) {
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, body)
    }

    fn json_headers() -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(
            http::header::CONTENT_TYPE,
            "application/json".parse().unwrap(),
        );
        h
    }

    #[tokio::test]
    async fn admin_authz_gate_and_server_config_redaction_work_in_private_and_open_modes() {
        let member = principal(&["chat", "capabilities", "providers"], None);
        let admin = principal(&["admin"], None);
        let open = local_admin_context();

        for (method, path) in [
            ("POST", "/api/v4/server-config"),
            ("POST", "/api/v4/network/proxy-test"),
            ("POST", "/api/v4/site-packs"),
            ("DELETE", "/api/v4/site-packs/demo_pack"),
            ("POST", "/api/v4/browser/open-extensions"),
        ] {
            assert_eq!(
                authz::decide(method, path, Some(&member)),
                AuthDecision::Forbidden {
                    missing_scope: "admin".into()
                },
                "{method} {path} must reject non-admin"
            );
            assert_eq!(
                authz::decide(method, path, Some(&admin)),
                AuthDecision::Allow,
                "{method} {path} must admit admin"
            );
            assert_eq!(
                authz::decide(method, path, Some(&open)),
                AuthDecision::Allow,
                "{method} {path} must admit open mode"
            );
        }
        assert_eq!(
            authz::decide("GET", "/api/v4/site-packs", Some(&member)),
            AuthDecision::Allow
        );
        assert_eq!(
            authz::decide("GET", "/api/v4/server-config", Some(&member)),
            AuthDecision::Allow
        );

        let mut tokens = HashMap::new();
        tokens.insert("tofu_live_member", member.clone());
        tokens.insert("tofu_admin_root", admin.clone());
        let validator = Arc::new(MapValidator(tokens));
        let private_gate = AuthGate::with_policy(validator.clone(), AuthMode::Private, false);
        let open_gate = AuthGate::with_policy(validator, AuthMode::Open, false);
        let peer = SocketAddr::from(([127, 0, 0, 1], 44444));
        let mut member_hdr = HeaderMap::new();
        member_hdr.insert(
            http::header::AUTHORIZATION,
            "Bearer tofu_live_member".parse().unwrap(),
        );
        assert_eq!(
            private_gate
                .authorize(
                    &member_hdr,
                    "POST",
                    "/api/v4/server-config",
                    None,
                    peer,
                    "127.0.0.1:15000"
                )
                .await,
            GateDecision::Forbidden {
                missing_scope: "admin".into()
            }
        );
        assert!(matches!(
            open_gate
                .authorize(
                    &HeaderMap::new(),
                    "POST",
                    "/api/v4/server-config",
                    None,
                    peer,
                    "127.0.0.1:15000"
                )
                .await,
            GateDecision::Allow(Some(ctx)) if ctx.via_open_mode
        ));

        // Defensive handler checks + GET /api/v4/server-config non-admin redaction.
        let tmp = tempfile::tempdir().unwrap();
        let routes = routes_with_mode(tmp.path(), AuthMode::Private);
        std::fs::create_dir_all(routes.config_dir()).unwrap();
        std::fs::write(
            routes.config_dir().join("server_config.json"),
            serde_json::to_vec(&json!({
                "feishu": {"app_id": "cli_secret_9999", "app_secret": "fs_sec"},
                "mt_provider": {"provider": "niutrans", "api_key": "mt_secret_key", "api_url": "https://mt.example", "enabled": true},
                "proxy_pool": [{"id": "p1", "url": "http://127.0.0.1:17890", "scope": "global", "enabled": true}],
                "search": {"skip_domains": ["secret.internal"], "gateway": {"id": "gw", "endpoint": "https://gw.example", "enabled": true}},
                "presets": {"opus": "gpt-6"},
            }))
            .unwrap(),
        )
        .unwrap();

        let (st, _) = read_json_resp(
            handle(
                &routes,
                &Method::POST,
                "/api/v4/server-config",
                None,
                &json_headers(),
                br#"{"hidden_models":["x"]}"#,
                Some(&member),
                "r-post-member",
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);

        let (st, member_cfg) = read_json_resp(
            handle(
                &routes,
                &Method::GET,
                "/api/v4/server-config",
                None,
                &HeaderMap::new(),
                b"",
                Some(&member),
                "r-get-member",
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let d = &member_cfg["data"];
        assert!(d["server_info"].get("Config Path").is_none());
        assert_eq!(d["mt_provider"]["api_key"], "");
        assert_eq!(d["feishu"]["app_id"], "");
        assert_eq!(d["network"]["proxy_pool"], json!([]));
        assert_eq!(d["search"]["skip_domains"], json!([]));
        assert_eq!(d["search"]["gateway"]["endpoint"], "");
        assert_eq!(d["presets"]["opus"], "gpt-6");

        let (st, admin_cfg) = read_json_resp(
            handle(
                &routes,
                &Method::GET,
                "/api/v4/server-config",
                None,
                &HeaderMap::new(),
                b"",
                Some(&admin),
                "r-get-admin",
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert!(admin_cfg["data"]["server_info"]["Config Path"].is_string());
        assert_eq!(admin_cfg["data"]["mt_provider"]["api_key"], "mt_secret_key");
        assert_eq!(admin_cfg["data"]["feishu"]["app_id_masked"], "***9999");
        assert_eq!(
            admin_cfg["data"]["network"]["proxy_pool"][0]["url"],
            "http://127.0.0.1:17890"
        );
    }

    #[tokio::test]
    async fn proxy_test_blocks_ssrf_invalid_inputs_and_returns_closed_error_codes() {
        assert!(probe_target_is_public_https("https://api.openai.com/"));
        assert!(!probe_target_is_public_https("http://api.openai.com/"));
        assert!(!probe_target_is_public_https("https://127.0.0.1/"));
        assert!(!probe_target_is_public_https(
            "https://169.254.169.254/latest/meta-data/"
        ));
        assert!(!probe_target_is_public_https(
            "https://metadata.google.internal/"
        ));
        assert!(!probe_target_is_public_https(
            "https://user:pass@api.openai.com/"
        ));

        let tmp = tempfile::tempdir().unwrap();
        let private_routes = routes_with_mode(tmp.path(), AuthMode::Private);
        let multi_routes = routes_with_mode(tmp.path(), AuthMode::MultiUser);
        let member = principal(&["chat"], None);
        let admin = principal(&["admin"], None);
        let tenant_admin = principal(&["admin"], Some("tenant-a"));
        let hdrs = json_headers();

        // Non-admin -> 403
        let (st, _) = read_json_resp(
            handle(
                &private_routes,
                &Method::POST,
                "/api/v4/network/proxy-test",
                None,
                &hdrs,
                br#"{"url":"http://127.0.0.1:17890"}"#,
                Some(&member),
                "r-member",
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);

        // Caller-supplied `target`, invalid schemes, path/query, port 0, and blocked SSRF hosts -> 400
        for (label, routes, actor, payload) in [
            (
                "unknown target field",
                &private_routes,
                &admin,
                r#"{"url":"http://127.0.0.1:17890","target":"http://169.254.169.254/"}"#,
            ),
            (
                "file scheme",
                &private_routes,
                &admin,
                r#"{"url":"file:///etc/passwd"}"#,
            ),
            (
                "gopher scheme",
                &private_routes,
                &admin,
                r#"{"url":"gopher://127.0.0.1:70"}"#,
            ),
            (
                "path in proxy",
                &private_routes,
                &admin,
                r#"{"url":"http://127.0.0.1:17890/admin"}"#,
            ),
            (
                "query in proxy",
                &private_routes,
                &admin,
                r#"{"url":"http://127.0.0.1:17890?a=1"}"#,
            ),
            (
                "port zero",
                &private_routes,
                &admin,
                r#"{"url":"http://127.0.0.1:0"}"#,
            ),
            (
                "imds ipv4",
                &private_routes,
                &admin,
                r#"{"url":"http://169.254.169.254:80"}"#,
            ),
            (
                "imds mapped ipv6",
                &private_routes,
                &admin,
                r#"{"url":"http://[::ffff:169.254.169.254]:80"}"#,
            ),
            (
                "rfc1918 10/8",
                &private_routes,
                &admin,
                r#"{"url":"http://10.0.0.1:8080"}"#,
            ),
            (
                "rfc1918 192.168",
                &private_routes,
                &admin,
                r#"{"url":"http://192.168.1.1:8080"}"#,
            ),
            (
                "unspecified",
                &private_routes,
                &admin,
                r#"{"url":"http://0.0.0.0:8080"}"#,
            ),
            (
                "internal suffix",
                &private_routes,
                &admin,
                r#"{"url":"http://metadata.google.internal:80"}"#,
            ),
            (
                "tenant loopback",
                &private_routes,
                &tenant_admin,
                r#"{"url":"http://127.0.0.1:17890"}"#,
            ),
            (
                "multi-user loopback",
                &multi_routes,
                &admin,
                r#"{"url":"http://127.0.0.1:17890"}"#,
            ),
        ] {
            let (st, body) = read_json_resp(
                handle(
                    routes,
                    &Method::POST,
                    "/api/v4/network/proxy-test",
                    None,
                    &hdrs,
                    payload.as_bytes(),
                    Some(actor),
                    "r-bad",
                )
                .await
                .unwrap(),
            )
            .await;
            assert_eq!(st, StatusCode::BAD_REQUEST, "{label}: {body}");
        }

        // Personal admin targeting a closed loopback port passes SSRF validation,
        // redacts embedded proxy credentials, and returns closed error codes (no raw OS/reqwest text).
        let listener = tokio::net::TcpSocket::new_v4().unwrap();
        listener.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let closed_port = listener.local_addr().unwrap().port();
        let body_str = format!(
            r#"{{"url":"http://alice:super-secret-pw@127.0.0.1:{closed_port}","scope":"global"}}"#
        );
        let (st, resp_body) = read_json_resp(
            handle(
                &private_routes,
                &Method::POST,
                "/api/v4/network/proxy-test",
                None,
                &hdrs,
                body_str.as_bytes(),
                Some(&admin),
                "r-closed",
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{resp_body}");
        assert_eq!(resp_body["data"]["any_ok"], false);
        let row = &resp_body["data"]["results"][0];
        assert_eq!(row["proxy"], format!("http://127.0.0.1:{closed_port}"));
        assert_eq!(row["verdict"], "network_error");
        let err_code = row["error_code"].as_str().unwrap_or("");
        assert!(
            matches!(
                err_code,
                "connect_failed" | "request_failed" | "network_error"
            ),
            "unexpected error_code: {err_code}"
        );
        let raw_text = resp_body.to_string();
        assert!(
            !raw_text.contains("super-secret-pw"),
            "proxy password leaked"
        );
        assert!(
            !raw_text.contains("Connection refused"),
            "raw OS error leaked: {raw_text}"
        );
        assert!(
            !raw_text.contains("tcp connect error"),
            "raw reqwest error leaked: {raw_text}"
        );
        assert!(
            !raw_text.contains("error sending request"),
            "raw reqwest error leaked: {raw_text}"
        );
    }

    struct RecordingRoutingStore {
        calls: std::sync::Mutex<Vec<(i64, String)>>,
        row: Value,
        fail: bool,
    }

    impl ApiStoragePort for RecordingRoutingStore {
        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            if operation == "model_routing.get" {
                let owner = payload
                    .get("owner_user_id")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let tenant = payload
                    .get("tenant_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                self.calls.lock().unwrap().push((owner, tenant.clone()));
                if self.fail {
                    return Err(RouteStorageError::new(
                        "database_unavailable",
                        "boom",
                        true,
                        None,
                        None,
                    ));
                }
                return Ok(self.row.clone());
            }
            Ok(Value::Null)
        }

        fn command(
            &self,
            _: &str,
            _: &Map<String, Value>,
            _: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            Ok(json!({}))
        }
    }

    fn routes_with_store(
        dir: &std::path::Path,
        mode: AuthMode,
        store: Arc<dyn ApiStoragePort>,
    ) -> Arc<NativeRoutes> {
        NativeRoutes::with_store(store)
            .with_data_dir(dir)
            .with_auth_mode_provider(Arc::new(move || AuthModeState {
                mode,
                since: 0.0,
                set_by: "test".into(),
                source: "test",
            }))
    }

    #[tokio::test]
    async fn server_config_get_is_private_no_store_without_etag_or_gzip() {
        let tmp = tempfile::tempdir().unwrap();
        let routes = routes_with_mode(tmp.path(), AuthMode::Private);
        std::fs::create_dir_all(routes.config_dir()).unwrap();
        std::fs::write(
            routes.config_dir().join("server_config.json"),
            serde_json::to_vec(&json!({
                "mt_provider": {
                    "provider": "niutrans",
                    "api_key": "mt_live_secret",
                    "api_url": "https://mt.example",
                    "enabled": true,
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let admin = principal(&["admin"], None);
        let member = principal(&["chat"], None);
        let mut req_headers = HeaderMap::new();
        req_headers.insert(http::header::ACCEPT_ENCODING, "gzip".parse().unwrap());
        req_headers.insert(
            http::header::IF_NONE_MATCH,
            "W/\"anything\"".parse().unwrap(),
        );

        for (label, actor) in [("admin", &admin), ("member", &member)] {
            let resp = handle(
                &routes,
                &Method::GET,
                "/api/v4/server-config",
                None,
                &req_headers,
                b"",
                Some(actor),
                "r-cache",
            )
            .await
            .unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "{label}");
            assert_eq!(
                resp.headers()
                    .get(http::header::CACHE_CONTROL)
                    .and_then(|v| v.to_str().ok()),
                Some("private, no-store"),
                "{label}"
            );
            assert!(resp.headers().get(http::header::ETAG).is_none(), "{label}");
            assert!(
                resp.headers().get(http::header::CONTENT_ENCODING).is_none(),
                "{label}"
            );
            let (_, body) = read_json_resp(resp).await;
            if label == "admin" {
                assert_eq!(body["data"]["mt_provider"]["api_key"], "mt_live_secret");
            } else {
                assert_eq!(body["data"]["mt_provider"]["api_key"], "");
            }
        }

        let head = handle(
            &routes,
            &Method::HEAD,
            "/api/v4/server-config",
            None,
            &req_headers,
            b"",
            Some(&admin),
            "r-head",
        )
        .await
        .unwrap();
        assert_eq!(head.status(), StatusCode::OK);
        assert_eq!(
            head.headers()
                .get(http::header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("private, no-store")
        );
        assert!(head.headers().get(http::header::ETAG).is_none());
    }

    #[tokio::test]
    async fn server_config_passes_tenant_id_and_queries_model_routing_once() {
        let bound = tofu_oauth::accounts::accounts_bind_local_cli(
            &[],
            "antigravity",
            "test-ag-subject",
            4_102_444_800.0,
        )
        .unwrap();
        let row = json!({
            "revision": 1,
            "document": {
                "offerings": [{
                    "provider_id": "acme",
                    "model": {"creator_id": "acme", "model_id": "alpha"},
                    "context_window": 128_000,
                    "enabled": true,
                }],
                "subscription_accounts": bound["rows"],
            }
        });

        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(RecordingRoutingStore {
            calls: std::sync::Mutex::new(Vec::new()),
            row: row.clone(),
            fail: false,
        });
        let routes = routes_with_store(tmp.path(), AuthMode::Private, store.clone());

        // Tenant-scoped admin must forward its tenant_id (never "") and query once.
        let tenant_admin = principal(&["admin"], Some("tenant-alpha"));
        let (st, body) = read_json_resp(
            handle(
                &routes,
                &Method::GET,
                "/api/v4/server-config",
                None,
                &HeaderMap::new(),
                b"",
                Some(&tenant_admin),
                "r-tenant",
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(
            *store.calls.lock().unwrap(),
            vec![(1, "tenant-alpha".to_owned())]
        );
        assert_eq!(body["data"]["context"]["per_model"]["alpha"], 128_000);
        assert_eq!(body["data"]["context"]["per_model"]["acme::alpha"], 128_000);

        // Personal admin (where supports_antigravity is true on unix) must still query only once
        // while projecting the verified Antigravity runtime from the same read.
        store.calls.lock().unwrap().clear();
        let personal_admin = principal(&["admin"], None);
        let (st, body) = read_json_resp(
            handle(
                &routes,
                &Method::GET,
                "/api/v4/server-config",
                None,
                &HeaderMap::new(),
                b"",
                Some(&personal_admin),
                "r-personal",
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(*store.calls.lock().unwrap(), vec![(1, String::new())]);
        #[cfg(unix)]
        assert!(body["data"]["external_runtimes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["subscription"] == "antigravity" && item["connected"] == true));

        // Even when model_routing.get errors, server-config must not issue a second query.
        let err_store = Arc::new(RecordingRoutingStore {
            calls: std::sync::Mutex::new(Vec::new()),
            row,
            fail: true,
        });
        let err_routes = routes_with_store(tmp.path(), AuthMode::Private, err_store.clone());
        let (st, body) = read_json_resp(
            handle(
                &err_routes,
                &Method::GET,
                "/api/v4/server-config",
                None,
                &HeaderMap::new(),
                b"",
                Some(&personal_admin),
                "r-err",
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(err_store.calls.lock().unwrap().len(), 1);
        assert_eq!(body["data"]["context"]["per_model"], json!({}));

        // Passing a preloaded routing row avoids issuing any model_routing.get query.
        store.calls.lock().unwrap().clear();
        let (st, pre_body) = read_json_resp(
            handle_get_with_model_routing(
                &routes,
                &Method::GET,
                "/api/v4/server-config",
                Some(&personal_admin),
                "r-preloaded",
                Some(&store.row),
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert!(store.calls.lock().unwrap().is_empty());
        assert_eq!(pre_body["data"]["context"]["per_model"]["alpha"], 128_000);
    }

    #[tokio::test]
    async fn server_config_omits_python_and_exposes_read_only_sandbox_posture() {
        let tmp = tempfile::tempdir().unwrap();
        let routes = routes_with_mode(tmp.path(), AuthMode::Private);
        let admin = AuthContext {
            key_id: "k-admin".into(),
            name: "admin".into(),
            scopes: ["admin".to_owned()].into_iter().collect(),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(1),
            account_user_id: String::new(),
            tenant_id: None,
        };
        let member = AuthContext {
            scopes: ["chat".to_owned()].into_iter().collect(),
            ..admin.clone()
        };

        for actor in [&admin, &member] {
            let (st, body) = read_json_resp(
                handle(
                    &routes,
                    &Method::GET,
                    "/api/v4/server-config",
                    None,
                    &HeaderMap::new(),
                    b"",
                    Some(actor),
                    "r-sandbox",
                )
                .await
                .unwrap(),
            )
            .await;
            assert_eq!(st, StatusCode::OK);
            assert!(
                body["data"]["server_info"].get("Python").is_none(),
                "stale Python version must not appear in server_info"
            );
            let sandbox = &body["data"]["sandbox"];
            assert_eq!(sandbox["mode"], json!("workspace"));
            assert!(matches!(
                sandbox["mechanism"].as_str(),
                Some("landlock" | "seatbelt" | "static_guards")
            ));
            assert!(sandbox["available"].is_boolean());
            assert_eq!(sandbox["read_only"], json!(true));
        }
    }
}
