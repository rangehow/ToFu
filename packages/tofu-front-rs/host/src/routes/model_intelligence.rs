//! Native Rust handlers for owner-scoped model intelligence endpoints
//! (mirrors `routes/api_v1/model_intelligence.py` + `lib/model_catalog/{aa,aa_key,openrouter}.py`):
//! - `GET` / `HEAD` `/api/v4/model-intelligence/aa` (`no_key` fast-path + fresh
//!   `data/aa_index/models.json` when owner has 0 models; stale/missing-with-key
//!   or non-empty model matching falls through cleanly to Python)
//! - `PUT` `/api/v4/model-intelligence/aa/key` (input validation + empty-key
//!   clear natively via `model_routing.secret.delete` + legacy config cleanup;
//!   non-empty key save falls through to Python for inline HTTPS AA refresh)
//! - `GET` / `HEAD` `/api/v4/model-intelligence/openrouter-pricing` (fresh
//!   `data/openrouter/models.json` cache with 0 models natively; stale/missing
//!   or non-empty model matching falls through cleanly to Python)

use crate::auth::AuthContext;
use crate::auth_mode::AuthMode;
use crate::routes::{
    now_seconds, parse_json_body, require_owner_id, tenant_id_str, update_json_file_atomic,
    v4_bad_request, v4_conditional_read_response, v4_internal_error, v4_json_response,
    v4_not_found, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};

const AA_SECRET_REFERENCE: &str = "settings_model_intelligence_aa";
const MAX_API_KEY_CHARS: usize = 256;
const DEFAULT_TTL_SECS: f64 = 86_400.0;
const AA_CACHE_SCHEMA: i64 = 2;

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    (*method == Method::PUT && path == "/api/v4/model-intelligence/aa/key")
        || (*method == Method::POST && path == "/api/v4/model-intelligence/aa/refresh")
}

fn ttl_secs(env_name: &str) -> f64 {
    std::env::var(env_name)
        .ok()
        .and_then(|s| s.trim().parse::<i64>().ok())
        .map(|v| v.max(60) as f64)
        .unwrap_or(DEFAULT_TTL_SECS)
}

fn read_legacy_aa_key(routes: &NativeRoutes) -> String {
    if routes.auth_mode_state().mode == AuthMode::MultiUser {
        return String::new();
    }
    let path = routes.config_dir().join("server_config.json");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return String::new();
    };
    let Ok(Value::Object(root)) = serde_json::from_str::<Value>(&text) else {
        return String::new();
    };
    root.get("aa_api_key")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned()
}

fn remove_legacy_aa_key(routes: &NativeRoutes) {
    let path = routes.config_dir().join("server_config.json");
    if !path.exists() {
        return;
    }
    let _ = update_json_file_atomic(&path, Value::Object(Map::new()), false, |current| {
        let Value::Object(mut obj) = current else {
            return Ok::<_, String>((None, ()));
        };
        if obj.remove("aa_api_key").is_some() {
            Ok((Some(Value::Object(obj)), ()))
        } else {
            Ok((None, ()))
        }
    });
}

fn aa_no_key_block() -> Value {
    json!({
        "status": "no_key",
        "source": "Artificial Analysis",
        "source_url": "https://artificialanalysis.ai/",
        "fetched_at": null,
        "index_version": null,
        "key_source": null,
        "key_hint": "",
        "scores": {},
        "speeds": {},
        "speed_reference": null,
    })
}

async fn load_owner_models(
    routes: &NativeRoutes,
    owner_user_id: i64,
    tenant_id: &str,
) -> Option<Vec<Value>> {
    let mut payload = Map::new();
    payload.insert("owner_user_id".to_owned(), Value::from(owner_user_id));
    payload.insert("tenant_id".to_owned(), Value::String(tenant_id.to_owned()));
    match routes.query("model_routing.get", payload).await {
        Ok(Value::Null) => Some(Vec::new()),
        Ok(Value::Object(obj)) => {
            let models = obj
                .get("document")
                .and_then(Value::as_object)
                .and_then(|d| d.get("models"))
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            Some(models)
        }
        Ok(_) | Err(_) => None,
    }
}

async fn load_aa_secret_meta(
    routes: &NativeRoutes,
    owner_user_id: i64,
    tenant_id: &str,
) -> Option<Option<String>> {
    let mut payload = Map::new();
    payload.insert("owner_user_id".to_owned(), Value::from(owner_user_id));
    payload.insert("tenant_id".to_owned(), Value::String(tenant_id.to_owned()));
    payload.insert(
        "secret_reference".to_owned(),
        Value::String(AA_SECRET_REFERENCE.to_owned()),
    );
    match routes.query("model_routing.secret.get", payload).await {
        Ok(Value::Null) => Some(None),
        Ok(Value::Object(obj)) => {
            let has_ct = obj
                .get("ciphertext")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
            if !has_ct {
                Some(None)
            } else {
                let hint = obj
                    .get("key_hint")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                Some(Some(hint))
            }
        }
        Ok(_) | Err(_) => None,
    }
}

fn has_env_aa_key() -> bool {
    std::env::var("TOFU_AA_API_KEY")
        .ok()
        .is_some_and(|v| !v.trim().is_empty())
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    match path {
        "/api/v4/model-intelligence/aa" if matches!(*method, Method::GET | Method::HEAD) => {
            let Some(owner_user_id) = require_owner_id(principal) else {
                return Some(v4_not_found(
                    method,
                    "Model intelligence settings not found",
                    path,
                    request_id,
                ));
            };
            let tenant_id = tenant_id_str(principal);
            let secret_opt = load_aa_secret_meta(routes, owner_user_id, &tenant_id).await?;
            let legacy_key = read_legacy_aa_key(routes);
            let env_present = has_env_aa_key();
            if secret_opt.is_none() && legacy_key.is_empty() && !env_present {
                // Verify storage authority is reachable (matches Python _models call).
                let _models = load_owner_models(routes, owner_user_id, &tenant_id).await?;
                return Some(v4_conditional_read_response(
                    method,
                    headers,
                    &json!({ "aa": aa_no_key_block() }),
                    request_id,
                ));
            }
            // Key exists: fast-path only when owner has 0 models AND disk cache is fresh schema v2.
            let models = load_owner_models(routes, owner_user_id, &tenant_id).await?;
            if !models.is_empty() {
                return None;
            }
            let cache_path = routes.data_dir().join("aa_index").join("models.json");
            let text = std::fs::read_to_string(&cache_path).ok()?;
            let Value::Object(cached) = serde_json::from_str::<Value>(&text).ok()? else {
                return None;
            };
            if cached.get("schema").and_then(Value::as_i64) != Some(AA_CACHE_SCHEMA) {
                return None;
            }
            let fetched_at = cached.get("fetched_at").and_then(Value::as_f64)?;
            let age = now_seconds() - fetched_at;
            if age < 0.0 || age >= ttl_secs("TOFU_AA_CACHE_TTL_SECONDS") {
                return None;
            }
            let (key_source, key_hint) = if let Some(hint) = secret_opt {
                ("settings", hint)
            } else if !legacy_key.is_empty() {
                (
                    "legacy_config",
                    crate::routes::fernet::secret_hint(&legacy_key),
                )
            } else {
                let env_val = std::env::var("TOFU_AA_API_KEY").unwrap_or_default();
                ("env", crate::routes::fernet::secret_hint(&env_val))
            };
            let index_version = cached.get("index_version").cloned().unwrap_or(Value::Null);
            Some(v4_conditional_read_response(
                method,
                headers,
                &json!({
                    "aa": {
                        "status": "ok",
                        "source": "Artificial Analysis",
                        "source_url": "https://artificialanalysis.ai/",
                        "fetched_at": fetched_at,
                        "index_version": index_version,
                        "key_source": key_source,
                        "key_hint": key_hint,
                        "scores": {},
                        "speeds": {},
                        "speed_reference": null,
                    }
                }),
                request_id,
            ))
        }
        "/api/v4/model-intelligence/aa/refresh" if *method == Method::POST => {
            let Some(owner_user_id) = require_owner_id(principal) else {
                return Some(v4_not_found(
                    method,
                    "Model intelligence settings not found",
                    path,
                    request_id,
                ));
            };
            let tenant_id = tenant_id_str(principal);
            let secret_opt = load_aa_secret_meta(routes, owner_user_id, &tenant_id).await?;
            let legacy_key = read_legacy_aa_key(routes);
            let env_key = std::env::var("TOFU_AA_API_KEY")
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false);
            if secret_opt.is_none() && legacy_key.is_empty() && !env_key {
                let _models = load_owner_models(routes, owner_user_id, &tenant_id).await?;
                return Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({ "aa": aa_no_key_block() }),
                    request_id,
                ));
            }
            // Key configured: live outbound HTTPS refresh to Artificial Analysis falls through.
            None
        }
        "/api/v4/model-intelligence/aa/key" if *method == Method::PUT => {
            let Some(owner_user_id) = require_owner_id(principal) else {
                return Some(v4_not_found(
                    method,
                    "Model intelligence settings not found",
                    path,
                    request_id,
                ));
            };
            let parsed = match parse_json_body(body, headers, false, false, Some(&["api_key"])) {
                Ok(map) => map,
                Err(err) => return Some(v4_bad_request(method, &err, path, request_id)),
            };
            let Some(api_key_str) = parsed.get("api_key").and_then(Value::as_str) else {
                return Some(v4_bad_request(
                    method,
                    "api_key must be a string",
                    path,
                    request_id,
                ));
            };
            let normalized = api_key_str.trim();
            if normalized.chars().count() > MAX_API_KEY_CHARS {
                return Some(v4_bad_request(
                    method,
                    &format!("api_key must be at most {MAX_API_KEY_CHARS} characters"),
                    path,
                    request_id,
                ));
            }
            // Non-empty key save triggers an inline HTTPS refresh to Artificial Analysis,
            // and env-configured fallback key also triggers refresh after clear -> fall through.
            if !normalized.is_empty() || has_env_aa_key() {
                return None;
            }
            let tenant_id = tenant_id_str(principal);
            let mut del_payload = Map::new();
            del_payload.insert("owner_user_id".to_owned(), Value::from(owner_user_id));
            del_payload.insert("tenant_id".to_owned(), Value::String(tenant_id.clone()));
            del_payload.insert(
                "secret_reference".to_owned(),
                Value::String(AA_SECRET_REFERENCE.to_owned()),
            );
            if let Err(err) = routes
                .command("model_routing.secret.delete", del_payload, None)
                .await
            {
                if err.code != "database_not_found" {
                    return Some(v4_internal_error(method, &err.message, path, request_id));
                }
            }
            remove_legacy_aa_key(routes);
            crate::routes::fernet::mark_model_routing_secrets_changed(
                &routes.config_dir(),
                owner_user_id,
            );
            Some(v4_json_response(
                method,
                StatusCode::OK,
                &json!({ "aa": aa_no_key_block() }),
                request_id,
            ))
        }
        "/api/v4/model-intelligence/openrouter-pricing"
            if matches!(*method, Method::GET | Method::HEAD) =>
        {
            let Some(owner_user_id) = require_owner_id(principal) else {
                return Some(v4_not_found(
                    method,
                    "Model intelligence settings not found",
                    path,
                    request_id,
                ));
            };
            let tenant_id = tenant_id_str(principal);
            let models = load_owner_models(routes, owner_user_id, &tenant_id).await?;
            if !models.is_empty() {
                return None;
            }
            let cache_path = routes.data_dir().join("openrouter").join("models.json");
            let text = std::fs::read_to_string(&cache_path).ok()?;
            let Value::Object(cached) = serde_json::from_str::<Value>(&text).ok()? else {
                return None;
            };
            if !cached.get("models").is_some_and(Value::is_array) {
                return None;
            }
            let fetched_at = cached.get("fetched_at").and_then(Value::as_f64)?;
            let age = now_seconds() - fetched_at;
            if age < 0.0 || age >= ttl_secs("TOFU_OPENROUTER_CACHE_TTL_SECONDS") {
                return None;
            }
            Some(v4_conditional_read_response(
                method,
                headers,
                &json!({
                    "openrouter_pricing": {
                        "status": "ok",
                        "source": "OpenRouter",
                        "source_url": "https://openrouter.ai/",
                        "fetched_at": fetched_at,
                        "summary": {
                            "models": 0,
                            "priced": 0,
                            "fillable": 0,
                            "official_covered": 0,
                            "openrouter_free": 0,
                            "unmatched": 0,
                            "drift": 0,
                        },
                        "fillable": {},
                        "official_covered": [],
                        "openrouter_free": [],
                        "unmatched": [],
                        "drift": {},
                    }
                }),
                request_id,
            ))
        }
        _ => None,
    }
}
