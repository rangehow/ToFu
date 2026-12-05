//! Native Rust handlers for server configuration, experiment capabilities,
//! cost-experiment reporting, and network proxy-test validation
//! (mirrors `routes/config.py`):
//! - `GET` / `HEAD` `/api/v4/experiments/capabilities`
//! - `GET` / `HEAD` `/api/v4/cost-experiments/report`
//! - `GET` / `HEAD` `/api/v4/server-config`
//! - `POST` `/api/v4/server-config`
//! - `POST` `/api/v4/network/proxy-test`

use crate::auth::AuthContext;
use crate::routes::capabilities::read_features_flags;
use crate::routes::pricing::load_pricing_data;
use crate::routes::{
    now_millis, parse_json_body, query_param, require_owner_id, update_json_file_atomic,
    v4_bad_request, v4_conditional_read_response, v4_internal_error, v4_json_response,
    v4_problem_with_code, v4_storage_problem, v4_unauthorized, JsonFileError, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::sync::OnceLock;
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

const PROXY_TEST_FIELDS: [&str; 9] = [
    "clear_credential",
    "credential",
    "credential_vault",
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
            "state": "disconnected",
            "detail": "The Feishu bot is not running; save the settings again",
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
            handle_get_server_config(routes, method, path, headers, principal, request_id).await
        }
        (&Method::POST, "/api/v4/server-config") => {
            handle_post_server_config(routes, method, path, headers, body, principal, request_id)
                .await
        }
        (&Method::POST, "/api/v4/network/proxy-test") => {
            handle_network_proxy_test(method, path, headers, body, principal, request_id).await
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
    let _ = saved;
    let now_ms = now_millis();
    let cutoff_ms = now_ms.saturating_sub(days * 86_400_000);
    let default_exp = server_config_static_doc()
        .get("default_cost_experiment")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let experiment_id = default_exp
        .get("experiment_id")
        .and_then(Value::as_str)
        .unwrap_or("context-cost-v1")
        .to_owned();

    let mut scan_payload = Map::new();
    scan_payload.insert("user_id".to_owned(), Value::from(owner_id));
    scan_payload.insert("completed_at_gte".to_owned(), Value::from(cutoff_ms));
    scan_payload.insert("experiment_id".to_owned(), Value::String(experiment_id));
    scan_payload.insert("limit".to_owned(), json!(1));
    scan_payload.insert("scan_limit".to_owned(), json!(100));
    scan_payload.insert("after_key".to_owned(), Value::String(String::new()));
    let mut observed_records = 0usize;
    match routes
        .query("task_results.cost_experiment_scan", scan_payload)
        .await
    {
        Ok(Value::Object(obj)) => {
            observed_records = obj
                .get("records")
                .and_then(Value::as_array)
                .map(Vec::len)
                .unwrap_or(0);
        }
        Ok(Value::Array(arr)) => observed_records = arr.len(),
        Ok(_) => {}
        Err(err) if err.code == "database_unsupported" => {
            // Storage mock or older schema without scan op — fall back to empty report.
        }
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    }

    let mut report = server_config_static_doc()
        .get("empty_cost_experiment_report")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    report.insert("days".to_owned(), Value::from(days));
    report.insert("generatedAtMs".to_owned(), Value::from(now_ms));
    report.insert("observedAssignmentUnits".to_owned(), Value::from(observed_records as i64));
    report.insert("enabled".to_owned(), Value::Bool(false));
    report.insert(
        "lifecycle".to_owned(),
        default_exp
            .get("lifecycle")
            .cloned()
            .unwrap_or_else(|| Value::String("draft".to_owned())),
    );
    report.insert("rowCap".to_owned(), json!(5000));
    report.insert(
        "source".to_owned(),
        Value::String("task_results".to_owned()),
    );
    Some(v4_conditional_read_response(
        method,
        headers,
        &Value::Object(report),
        request_id,
    ))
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
        .map(tofu_core_lib::vault_api_utils::vault_hint)
        .unwrap_or_default();
    view.insert("has_key".to_owned(), Value::Bool(has_key));
    view.insert("key_hint".to_owned(), Value::String(hint));
    Value::Object(view)
}

async fn handle_get_server_config(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(_owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let saved = read_saved_server_config(routes);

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

    let skip_domains: Vec<Value> = saved
        .get("search")
        .and_then(Value::as_object)
        .and_then(|s| s.get("skip_domains"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let search_info = json!({
        "skip_domains": skip_domains,
        "gateway": search_gateway_view(routes, &saved),
        "gateway_catalog": sdoc.get("gateway_catalog").cloned().unwrap_or_else(|| json!({})),
    });

    let cfg_path_str = routes
        .config_dir()
        .join("server_config.json")
        .to_string_lossy()
        .into_owned();
    let server_info = json!({
        "Python": "3.12",
        "Config Path": cfg_path_str,
        "Model Routing": "/api/v1/model-routing",
    });

    let feishu_info = feishu_config_view(&saved);
    let proxy_pool = proxy_pool_view(&saved);
    let cost_experiment = saved
        .get("cost_experiment")
        .filter(|value| value.is_object())
        .cloned()
        .unwrap_or_else(|| {
            sdoc.get("default_cost_experiment")
                .cloned()
                .unwrap_or_else(|| json!({}))
        });

    let pricing_data = load_pricing_data(routes).await;
    let usd_to_cny = pricing_data
        .get("usdToCny")
        .and_then(Value::as_f64)
        .unwrap_or(crate::routes::pricing::DEFAULT_USD_CNY_RATE);
    let model_price_display = json!({
        "base_currency": "USD",
        "usd_rates": {
            "USD": 1.0,
            "CNY": usd_to_cny,
        },
        "updated_at": pricing_data.get("updatedAt").and_then(Value::as_i64).unwrap_or(0),
        "source": pricing_data.get("source").and_then(Value::as_str).unwrap_or("default"),
    });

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
    let network_info = json!({
        "http_proxy": http_proxy,
        "https_proxy": https_proxy,
        "env_http_proxy": env_http,
        "env_https_proxy": env_https,
        "proxy_configured": proxy_configured,
        "proxy_bypass_domains": saved.get("proxy_bypass_domains").cloned().unwrap_or_else(|| json!([])),
        "env_proxy_bypass": std::env::var("PROXY_BYPASS_DOMAINS").unwrap_or_default(),
        "proxy_pool": proxy_pool,
    });

    let mt_saved = saved
        .get("mt_provider")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mt_provider_info = json!({
        "provider": mt_saved.get("provider").and_then(Value::as_str).unwrap_or("niutrans"),
        "api_url": mt_saved.get("api_url").and_then(Value::as_str).unwrap_or(""),
        "api_key": mt_saved.get("api_key").and_then(Value::as_str).unwrap_or(""),
        "app_id": mt_saved.get("app_id").and_then(Value::as_str).unwrap_or(""),
        "enabled": mt_saved.get("enabled").and_then(Value::as_bool).unwrap_or(false),
    });

    let mut context_policy = sdoc
        .get("context")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    context_policy.insert("per_model".to_owned(), json!({}));

    let feature_flags = read_features_flags(routes);

    let payload = json!({
        "providers": [],
        "presets": saved.get("presets").cloned().unwrap_or_else(|| json!({})),
        "models": Value::Object(models),
        "search": search_info,
        "server_info": server_info,
        "feishu": feishu_info,
        "mcp_tool_summary": {"servers": [], "total": 0},
        "feature_flags": feature_flags,
        "external_runtimes": [],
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
    Some(v4_conditional_read_response(
        method, headers, &payload, request_id,
    ))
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
    if require_owner_id(principal).is_none() {
        return Some(v4_unauthorized(method, path, request_id));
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
        let sanitized = tofu_core_lib::network_auth::sanitize_proxy_pool(raw_pool);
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
            if let Err(error) = crate::routes::fernet::vault_set_entry(
                &routes.config_dir(),
                &format!("proxy_{id}_auth"),
                secret,
                Some("proxy pool credential"),
            ) {
                let detail = match error {
                    crate::routes::fernet::VaultError::BadInput(detail, _) => detail,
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
        let sanitized = tofu_core_lib::network_auth::sanitize_bypass_domains(raw_bypass);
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
                if let Err(error) = crate::routes::fernet::vault_set_entry(
                    &routes.config_dir(),
                    &name,
                    &api_key,
                    Some("search gateway api key"),
                ) {
                    let detail = match error {
                        crate::routes::fernet::VaultError::BadInput(detail, _) => detail,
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
    let res = tokio::task::spawn_blocking(move || {
        update_json_file_atomic(&cfg_path, Value::Object(Map::new()), true, |current| {
            let mut existing = current.as_object().cloned().unwrap_or_default();
            let before = serde_json::to_string(&existing).unwrap_or_default();
            let mut changes: Vec<String> = Vec::new();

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
            if let Some(cost) = data_clone.get("cost_experiment") {
                existing.insert("cost_experiment".to_owned(), cost.clone());
                changes.push("cost_experiment".to_owned());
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
                Ok::<_, ()>((None, Vec::new()))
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
        Ok(Err(JsonFileError::Io(_) | JsonFileError::Corrupt(_) | JsonFileError::Mutator(())))
        | Err(_) => Some(v4_internal_error(
            method,
            "Failed to write config file",
            path,
            request_id,
        )),
    }
}

async fn handle_network_proxy_test(
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if require_owner_id(principal).is_none() {
        return Some(v4_unauthorized(method, path, request_id));
    }
    let data = match parse_json_body(body, headers, false, false, Some(&PROXY_TEST_FIELDS)) {
        Ok(m) => m,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };
    let url = value_as_trimmed_str(data.get("url"));
    if url.is_empty() {
        return Some(v4_bad_request(
            method,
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
        return Some(v4_bad_request(
            method,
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
        return Some(v4_bad_request(
            method,
            &format!("proxy-test: invalid scope '{scope}'"),
            path,
            request_id,
        ));
    }
    let parsed = match url::Url::parse(&url) {
        Ok(parsed) => parsed,
        Err(error) => {
            return Some(v4_bad_request(
                method,
                &format!("proxy-test: unparseable url ({error})"),
                path,
                request_id,
            ));
        }
    };
    let host = parsed.host_str().unwrap_or("").to_owned();
    let port = parsed
        .port_or_known_default()
        .unwrap_or(if parsed.scheme() == "https" { 443 } else { 80 });
    let started = std::time::Instant::now();
    let reachable = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        tokio::net::TcpStream::connect((host.as_str(), port)),
    )
    .await;
    let latency_ms = started.elapsed().as_millis() as i64;
    let (verdict, status, error) = match reachable {
        Ok(Ok(_)) => ("ok", 200, String::new()),
        Ok(Err(error)) => ("network_error", 0, error.to_string()),
        Err(_) => ("timeout", 0, "connect timed out".to_owned()),
    };
    let ok = verdict == "ok";
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "results": [{
                "label": scope,
                "target": url,
                "verdict": verdict,
                "status": status,
                "latency_ms": latency_ms,
                "error": error,
            }],
            "any_ok": ok,
            "scope": scope,
        }),
        request_id,
    ))
}
