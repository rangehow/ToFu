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

const EXPERIMENTS_STATIC_JSON: &str = include_str!("experiments_static.json");
const SERVER_CONFIG_STATIC_JSON: &str = include_str!("server_config_static.json");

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

fn server_config_static_doc() -> &'static Value {
    static DOC: OnceLock<Value> = OnceLock::new();
    DOC.get_or_init(|| {
        serde_json::from_str(SERVER_CONFIG_STATIC_JSON).unwrap_or_else(|_| json!({}))
    })
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    *method == Method::POST
        && matches!(path, "/api/v4/server-config" | "/api/v4/network/proxy-test")
}

fn read_saved_server_config(routes: &NativeRoutes) -> Map<String, Value> {
    let path = routes.config_dir().join("server_config.json");
    std::fs::read_to_string(&path)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

/// The server default for conversations without a model selection.
pub(super) fn default_conversation_model(routes: &NativeRoutes) -> String {
    let saved = read_saved_server_config(routes);
    let model = [
        saved.get("model_defaults").and_then(|defaults| defaults.get("default_model")),
        saved.get("models").and_then(|models| models.get("LLM_MODEL")),
        server_config_static_doc().pointer("/default_model_defaults/default_model"),
    ]
    .into_iter()
    .map(value_as_trimmed_str)
    .find(|model| !model.is_empty())
    .unwrap_or_default();
    model
}

fn value_as_trimmed_str(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.trim().to_owned(),
        _ => String::new(),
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
            handle_network_proxy_test(method, path, headers, body, principal, request_id)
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
    if saved.get("cost_experiment").is_some_and(Value::is_object) {
        // Custom active/sealed experiment config falls through to Python's full aggregator.
        return None;
    }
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
    match routes
        .query("task_results.cost_experiment_scan", scan_payload)
        .await
    {
        Ok(Value::Object(obj)) => {
            let empty = obj
                .get("records")
                .and_then(Value::as_array)
                .is_none_or(Vec::is_empty);
            if !empty {
                return None;
            }
        }
        Ok(Value::Array(arr)) if arr.is_empty() => {}
        Ok(_) => return None,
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

async fn handle_get_server_config(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    if routes.has_recent_mcp_activity() {
        return None;
    }
    let saved = read_saved_server_config(routes);
    // If Feishu, custom cost_experiment, or proxy_pool are actively configured, fall through
    // so live runtime state (Feishu connection, proxy pool vault masks, external CLI runtimes) matches 100%.
    if saved
        .get("feishu")
        .and_then(Value::as_object)
        .is_some_and(|f| {
            !value_as_trimmed_str(f.get("app_id")).is_empty()
                || !value_as_trimmed_str(f.get("app_secret")).is_empty()
        })
        || saved
            .get("proxy_pool")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
        || saved.get("cost_experiment").is_some_and(Value::is_object)
        || std::env::var("FEISHU_APP_ID").is_ok_and(|v| !v.trim().is_empty())
    {
        return None;
    }

    // Serve server-config natively when no Feishu/proxy_pool/custom cost_experiment
    // overrides are active; default built-in model_routing catalogs do not require fallback.
    let _ = owner_id;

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
        "gateway": {
            "provider": "",
            "enabled": false,
            "has_key": false,
            "key_hint": "",
            "endpoint": "",
            "mode": "fallback",
        },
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

    let feishu_info = json!({
        "enabled": false,
        "app_id": "",
        "app_id_masked": "",
        "has_secret": false,
        "allowed_users": [],
        "connected": false,
        "status": {
            "state": "disabled",
            "reason": "not_configured",
        },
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
        "proxy_pool": [],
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
        "cost_experiment": sdoc.get("default_cost_experiment").cloned().unwrap_or_else(|| json!({})),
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
    // Fall through if complex hot-reload / vault / experiment-transition keys are present.
    if data.contains_key("cost_experiment")
        || data.contains_key("feishu")
        || data.contains_key("proxy_pool")
        || data.contains_key("proxy_bypass_domains")
        || data
            .get("search")
            .and_then(Value::as_object)
            .is_some_and(|s| {
                s.contains_key("gateway")
                    || s.get("skip_domains")
                        .and_then(Value::as_array)
                        .is_some_and(|a| !a.is_empty())
            })
    {
        return None;
    }

    let cfg_path = routes.config_dir().join("server_config.json");
    let data_clone = data.clone();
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
                let mut updated_search = existing
                    .get("search")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                if search.contains_key("skip_domains") {
                    updated_search.insert("skip_domains".to_owned(), json!([]));
                    updated_search.insert("skip_domains_schema".to_owned(), json!(2));
                }
                existing.insert("search".to_owned(), Value::Object(updated_search));
                changes.push("search.*".to_owned());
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

fn handle_network_proxy_test(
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
    // Live outbound HTTP proxy canary probe falls through to Python.
    None
}
