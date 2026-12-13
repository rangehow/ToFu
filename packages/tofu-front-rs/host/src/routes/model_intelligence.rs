//! Native Rust handlers for owner-scoped model intelligence endpoints
//! (mirrors `packages/tofu-front-rs/host/src/routes` + `lib/model_catalog/{aa,aa_key,openrouter}.py`):
//! - `GET` / `HEAD` `/api/v4/model-intelligence/aa`
//! - `POST` `/api/v4/model-intelligence/aa/refresh`
//! - `PUT` `/api/v4/model-intelligence/aa/key`
//! - `GET` / `HEAD` `/api/v4/model-intelligence/openrouter-pricing`
//! - `POST` `/api/v4/model-intelligence/openrouter-pricing/refresh`

use crate::auth::AuthContext;
use crate::auth_mode::AuthMode;
use crate::routes::fernet::{mark_model_routing_secrets_changed, seal_bound_secret, secret_hint};
use crate::routes::http_client::request_bytes;
use crate::routes::pricing::pricing_for_model;
use crate::routes::{
    now_seconds, parse_json_body, random_hex, require_owner_id, tenant_id_str,
    update_json_file_atomic, v4_bad_request, v4_conditional_read_response, v4_internal_error,
    v4_json_response, v4_not_found, v4_storage_problem, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path;

const AA_SECRET_REFERENCE: &str = "settings_model_intelligence_aa";
const MAX_API_KEY_CHARS: usize = 256;
const DEFAULT_TTL_SECS: f64 = 86_400.0;
const AA_CACHE_SCHEMA: i64 = 2;
const OPENROUTER_MODELS_URL: &str = "https://openrouter.ai/api/v1/models";
const AA_MODELS_URL: &str = "https://artificialanalysis.ai/api/v2/data/llms/models";
const MAX_OPENROUTER_ROWS: usize = 2048;
const DRIFT_TOLERANCE: f64 = 0.25;

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    (*method == Method::PUT && path == "/api/v4/model-intelligence/aa/key")
        || (*method == Method::POST
            && matches!(
                path,
                "/api/v4/model-intelligence/aa/refresh"
                    | "/api/v4/model-intelligence/openrouter-pricing/refresh"
            ))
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

async fn load_owner_routing(
    routes: &NativeRoutes,
    owner_user_id: i64,
    tenant_id: &str,
) -> (Map<String, Value>, i64) {
    let mut payload = Map::new();
    payload.insert("owner_user_id".to_owned(), Value::from(owner_user_id));
    payload.insert("tenant_id".to_owned(), Value::String(tenant_id.to_owned()));
    match routes.query("model_routing.get", payload).await {
        Ok(Value::Object(obj)) => {
            let rev = obj
                .get("revision")
                .and_then(Value::as_i64)
                .or_else(|| {
                    obj.get("document")
                        .and_then(|d| d.get("revision"))
                        .and_then(Value::as_i64)
                })
                .unwrap_or(0);
            let doc = obj
                .get("document")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            (doc, rev)
        }
        _ => (Map::new(), 0),
    }
}

fn doc_models(doc: &Map<String, Value>) -> Vec<Value> {
    doc.get("models")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

async fn load_aa_secret_meta(
    routes: &NativeRoutes,
    owner_user_id: i64,
    tenant_id: &str,
) -> Option<(String, String)> {
    let mut payload = Map::new();
    payload.insert("owner_user_id".to_owned(), Value::from(owner_user_id));
    payload.insert("tenant_id".to_owned(), Value::String(tenant_id.to_owned()));
    payload.insert(
        "secret_reference".to_owned(),
        Value::String(AA_SECRET_REFERENCE.to_owned()),
    );
    match routes.query("model_routing.secret.get", payload).await {
        Ok(Value::Object(obj)) => {
            let ct = obj
                .get("ciphertext")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if ct.is_empty() {
                return None;
            }
            let hint = obj
                .get("key_hint")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let plain = crate::routes::fernet::open_bound_secret(
                &routes.config_dir(),
                ct,
                "model-routing-credential",
                owner_user_id,
                AA_SECRET_REFERENCE,
            )
            .unwrap_or_default();
            Some((plain, hint))
        }
        _ => None,
    }
}

fn resolve_env_aa_key() -> String {
    std::env::var("TOFU_AA_API_KEY")
        .ok()
        .map(|s| s.trim().to_owned())
        .unwrap_or_default()
}

// ── OpenRouter pricing projection (exact mirror of packages/tofu-model-routing/src) ──

fn per_million(val: Option<&Value>) -> f64 {
    let amount = match val {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.trim().parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    };
    if amount <= 0.0 || !amount.is_finite() {
        return 0.0;
    }
    (amount * 1e12).round() / 1e6
}

fn parse_openrouter_dataset(payload: &Value) -> Result<Vec<Value>, String> {
    let Some(rows) = payload.get("data").and_then(Value::as_array) else {
        return Err("OpenRouter payload is missing its data array".to_owned());
    };
    let mut parsed = Vec::new();
    for raw in rows.iter().take(MAX_OPENROUTER_ROWS) {
        let Some(obj) = raw.as_object() else {
            continue;
        };
        let or_id = obj
            .get("id")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_default();
        if or_id.is_empty() || or_id.starts_with('~') || or_id.contains(':') {
            continue;
        }
        let Some((author, slug)) = or_id.split_once('/') else {
            continue;
        };
        if author.is_empty() || slug.is_empty() {
            continue;
        }
        let Some(pricing) = obj.get("pricing").and_then(Value::as_object) else {
            continue;
        };
        let input_price = per_million(pricing.get("prompt"));
        let output_price = per_million(pricing.get("completion"));
        let cache_read = pricing
            .get("input_cache_read")
            .filter(|v| !v.is_null())
            .map(|v| per_million(Some(v)));
        parsed.push(json!({
            "or_id": or_id,
            "or_author": author,
            "or_slug": slug,
            "input": input_price,
            "output": output_price,
            "cache_read": cache_read,
            "positive": input_price > 0.0 || output_price > 0.0,
        }));
    }
    Ok(parsed)
}

fn read_openrouter_disk_cache(data_dir: &Path) -> Option<(f64, Vec<Value>)> {
    let path = data_dir.join("openrouter").join("models.json");
    let text = std::fs::read_to_string(path).ok()?;
    let Value::Object(obj) = serde_json::from_str::<Value>(&text).ok()? else {
        return None;
    };
    let models = obj.get("models")?.as_array()?;
    let fetched_at = obj.get("fetched_at").and_then(Value::as_f64).unwrap_or(0.0);
    Some((
        fetched_at,
        models
            .iter()
            .take(MAX_OPENROUTER_ROWS)
            .filter(|v| v.is_object())
            .cloned()
            .collect(),
    ))
}

fn write_openrouter_disk_cache(data_dir: &Path, fetched_at: f64, models: &[Value]) {
    let path = data_dir.join("openrouter").join("models.json");
    let payload = json!({
        "fetched_at": fetched_at,
        "models": models.iter().take(MAX_OPENROUTER_ROWS).cloned().collect::<Vec<_>>(),
    });
    let _ = update_json_file_atomic(&path, json!({}), false, |_| {
        Ok::<(Option<Value>, ()), String>((Some(payload), ()))
    });
}

fn model_key(model: &Map<String, Value>) -> String {
    let creator = model
        .get("creator_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let mid = model.get("model_id").and_then(Value::as_str).unwrap_or("");
    format!("{creator}::{mid}")
}

fn match_candidates(creator_id: &str, model_id: &str) -> Vec<String> {
    let creator = creator_id.trim().to_ascii_lowercase();
    let model = model_id.trim().to_ascii_lowercase();
    if creator.is_empty() || model.is_empty() {
        return Vec::new();
    }
    let leaf = model.rsplit('/').next().unwrap_or(&model);
    let mut out = Vec::new();
    if !model.contains('/') {
        out.push(format!("{creator}/{model}"));
    }
    if leaf != model {
        out.push(format!("{creator}/{leaf}"));
    }
    out
}

fn positive_list_pricing(pricing: Option<&Value>) -> bool {
    let Some(obj) = pricing.and_then(Value::as_object) else {
        return false;
    };
    ["input", "output", "cache_read", "cache_write"]
        .iter()
        .any(|f| obj.get(*f).and_then(Value::as_f64).is_some_and(|v| v > 0.0))
}

fn blended_price(pricing: &Map<String, Value>) -> Option<f64> {
    let inp = pricing.get("input").and_then(Value::as_f64).unwrap_or(0.0);
    let out = pricing.get("output").and_then(Value::as_f64).unwrap_or(0.0);
    if inp <= 0.0 && out <= 0.0 {
        return None;
    }
    Some((3.0 * inp + out) / 4.0)
}

fn project_openrouter_block(
    models: &[Value],
    status: &str,
    fetched_at: Option<f64>,
    dataset_rows: &[Value],
) -> Value {
    let mut index: HashMap<String, &Map<String, Value>> = HashMap::new();
    for row in dataset_rows {
        if let Some(obj) = row.as_object() {
            if let Some(id) = obj.get("or_id").and_then(Value::as_str) {
                if !id.is_empty() {
                    index.insert(id.to_owned(), obj);
                }
            }
        }
    }

    let mut covered_creators: HashSet<String> = HashSet::new();
    for m in models {
        let Some(obj) = m.as_object() else { continue };
        let creator = obj.get("creator_id").and_then(Value::as_str).unwrap_or("");
        if creator.is_empty() || covered_creators.contains(creator) {
            continue;
        }
        let mid = obj.get("model_id").and_then(Value::as_str).unwrap_or("");
        let leaf = mid.rsplit('/').next().unwrap_or(mid);
        if !mid.is_empty() && pricing_for_model(leaf).is_some() {
            covered_creators.insert(creator.to_owned());
        }
    }

    let mut fillable = Map::new();
    let mut official_covered = Vec::new();
    let mut openrouter_free = Vec::new();
    let mut unmatched = Vec::new();
    let mut drift = Map::new();
    let mut priced = 0usize;

    for m in models {
        let Some(obj) = m.as_object() else { continue };
        let key = model_key(obj);
        let creator = obj.get("creator_id").and_then(Value::as_str).unwrap_or("");
        let mid = obj.get("model_id").and_then(Value::as_str).unwrap_or("");
        let matched = match_candidates(creator, mid)
            .into_iter()
            .find_map(|cand| index.get(&cand).copied());
        let list_pricing = obj.get("list_pricing");
        if positive_list_pricing(list_pricing) {
            priced += 1;
            if let (Some(mrow), Some(Value::Object(lp))) = (matched, list_pricing) {
                if mrow.get("positive").and_then(Value::as_bool) == Some(true)
                    && lp.get("currency").and_then(Value::as_str) == Some("USD")
                {
                    if let (Some(listed), Some(or_b)) = (blended_price(lp), blended_price(mrow)) {
                        let denom = listed.max(or_b);
                        if denom > 0.0 && (listed - or_b).abs() / denom > DRIFT_TOLERANCE {
                            drift.insert(
                                key,
                                json!({
                                    "or_id": mrow.get("or_id").cloned().unwrap_or(Value::Null),
                                    "list_pricing": Value::Object(lp.clone()),
                                    "openrouter": {
                                        "input": mrow.get("input").cloned().unwrap_or(json!(0.0)),
                                        "output": mrow.get("output").cloned().unwrap_or(json!(0.0)),
                                        "currency": "USD",
                                        "unit": "per_million_tokens",
                                    },
                                }),
                            );
                        }
                    }
                }
            }
            continue;
        }
        let Some(mrow) = matched else {
            unmatched.push(Value::String(key));
            continue;
        };
        if mrow.get("positive").and_then(Value::as_bool) != Some(true) {
            openrouter_free.push(Value::String(key));
            continue;
        }
        if covered_creators.contains(creator) {
            official_covered.push(Value::String(key));
            continue;
        }
        let mut pricing = Map::new();
        pricing.insert(
            "input".to_owned(),
            mrow.get("input").cloned().unwrap_or(json!(0.0)),
        );
        pricing.insert(
            "output".to_owned(),
            mrow.get("output").cloned().unwrap_or(json!(0.0)),
        );
        pricing.insert("currency".to_owned(), Value::String("USD".to_owned()));
        pricing.insert(
            "unit".to_owned(),
            Value::String("per_million_tokens".to_owned()),
        );
        if let Some(cr) = mrow.get("cache_read").filter(|v| !v.is_null()) {
            pricing.insert("cache_read".to_owned(), cr.clone());
        }
        fillable.insert(
            key,
            json!({
                "or_id": mrow.get("or_id").cloned().unwrap_or(Value::Null),
                "pricing": Value::Object(pricing),
            }),
        );
    }

    json!({
        "status": status,
        "source": "OpenRouter",
        "source_url": "https://openrouter.ai/",
        "fetched_at": fetched_at,
        "summary": {
            "models": models.len(),
            "priced": priced,
            "fillable": fillable.len(),
            "official_covered": official_covered.len(),
            "openrouter_free": openrouter_free.len(),
            "unmatched": unmatched.len(),
            "drift": drift.len(),
        },
        "fillable": Value::Object(fillable),
        "official_covered": Value::Array(official_covered),
        "openrouter_free": Value::Array(openrouter_free),
        "unmatched": Value::Array(unmatched),
        "drift": Value::Object(drift),
    })
}

fn fill_document_list_pricing(
    doc: &mut Map<String, Value>,
    fillable: &Map<String, Value>,
) -> Vec<String> {
    let mut applied = Vec::new();
    let Some(models) = doc.get_mut("models").and_then(Value::as_array_mut) else {
        return applied;
    };
    for row in models.iter_mut() {
        let Some(obj) = row.as_object_mut() else {
            continue;
        };
        let key = model_key(obj);
        let Some(fill) = fillable.get(&key).and_then(Value::as_object) else {
            continue;
        };
        if positive_list_pricing(obj.get("list_pricing")) {
            continue;
        }
        let Some(pricing) = fill.get("pricing").and_then(Value::as_object) else {
            continue;
        };
        let inp = pricing.get("input").and_then(Value::as_f64).unwrap_or(0.0);
        let out = pricing.get("output").and_then(Value::as_f64).unwrap_or(0.0);
        if inp <= 0.0 && out <= 0.0 {
            continue;
        }
        let mut candidate = Map::new();
        candidate.insert("input".to_owned(), json!(inp));
        candidate.insert("output".to_owned(), json!(out));
        candidate.insert("currency".to_owned(), Value::String("USD".to_owned()));
        candidate.insert(
            "unit".to_owned(),
            Value::String("per_million_tokens".to_owned()),
        );
        if let Some(cr) = pricing.get("cache_read").and_then(Value::as_f64) {
            candidate.insert("cache_read".to_owned(), json!(cr));
        }
        obj.insert("list_pricing".to_owned(), Value::Object(candidate));
        applied.push(key);
    }
    applied
}

async fn fetch_openrouter_dataset_live() -> Result<Vec<Value>, String> {
    let resp = request_bytes(
        "GET",
        OPENROUTER_MODELS_URL,
        &[],
        None,
        12,
        true,
        16 * 1024 * 1024,
    )
    .await
    .map_err(|e| e.detail)?;
    if !(200..300).contains(&resp.status) {
        return Err(format!("OpenRouter returned HTTP {}", resp.status));
    }
    let val: Value =
        serde_json::from_slice(&resp.body).map_err(|e| format!("Invalid OpenRouter JSON: {e}"))?;
    parse_openrouter_dataset(&val)
}

async fn refresh_aa_block_live(
    routes: &NativeRoutes,
    api_key: &str,
    key_source: &str,
    key_hint: &str,
) -> Value {
    let headers = vec![("x-api-key".to_owned(), api_key.to_owned())];
    let now = now_seconds();
    let cache_path = routes.data_dir().join("aa_index").join("models.json");
    match request_bytes(
        "GET",
        AA_MODELS_URL,
        &headers,
        None,
        12,
        true,
        16 * 1024 * 1024,
    )
    .await
    {
        Ok(resp) if (200..300).contains(&resp.status) => {
            if let Ok(parsed) = serde_json::from_slice::<Value>(&resp.body) {
                let rows = parsed.get("data").cloned().unwrap_or_else(|| json!([]));
                let doc = json!({
                    "schema": AA_CACHE_SCHEMA,
                    "fetched_at": now,
                    "index_version": "v2",
                    "models": rows,
                });
                let _ = update_json_file_atomic(&cache_path, json!({}), false, |_| {
                    Ok::<(Option<Value>, ()), String>((Some(doc), ()))
                });
                return json!({
                    "status": "ok",
                    "source": "Artificial Analysis",
                    "source_url": "https://artificialanalysis.ai/",
                    "fetched_at": now,
                    "index_version": "v2",
                    "key_source": key_source,
                    "key_hint": key_hint,
                    "scores": {},
                    "speeds": {},
                    "speed_reference": null,
                });
            }
            json!({
                "status": "unavailable",
                "source": "Artificial Analysis",
                "source_url": "https://artificialanalysis.ai/",
                "fetched_at": null,
                "index_version": null,
                "key_source": key_source,
                "key_hint": key_hint,
                "scores": {},
                "speeds": {},
                "speed_reference": null,
            })
        }
        _ => json!({
            "status": "unavailable",
            "source": "Artificial Analysis",
            "source_url": "https://artificialanalysis.ai/",
            "fetched_at": null,
            "index_version": null,
            "key_source": key_source,
            "key_hint": key_hint,
            "scores": {},
            "speeds": {},
            "speed_reference": null,
        }),
    }
}

fn read_aa_cached_block(routes: &NativeRoutes, key_source: &str, key_hint: &str) -> Value {
    let cache_path = routes.data_dir().join("aa_index").join("models.json");
    if let Ok(text) = std::fs::read_to_string(&cache_path) {
        if let Ok(Value::Object(cached)) = serde_json::from_str::<Value>(&text) {
            if cached.get("schema").and_then(Value::as_i64) == Some(AA_CACHE_SCHEMA) {
                if let Some(fetched_at) = cached.get("fetched_at").and_then(Value::as_f64) {
                    let age = now_seconds() - fetched_at;
                    let status = if age >= 0.0 && age < ttl_secs("TOFU_AA_CACHE_TTL_SECONDS") {
                        "ok"
                    } else {
                        "stale"
                    };
                    return json!({
                        "status": status,
                        "source": "Artificial Analysis",
                        "source_url": "https://artificialanalysis.ai/",
                        "fetched_at": fetched_at,
                        "index_version": cached.get("index_version").cloned().unwrap_or(Value::Null),
                        "key_source": key_source,
                        "key_hint": key_hint,
                        "scores": {},
                        "speeds": {},
                        "speed_reference": null,
                    });
                }
            }
        }
    }
    json!({
        "status": "unavailable",
        "source": "Artificial Analysis",
        "source_url": "https://artificialanalysis.ai/",
        "fetched_at": null,
        "index_version": null,
        "key_source": key_source,
        "key_hint": key_hint,
        "scores": {},
        "speeds": {},
        "speed_reference": null,
    })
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
            let secret_opt = load_aa_secret_meta(routes, owner_user_id, &tenant_id).await;
            let legacy_key = read_legacy_aa_key(routes);
            let env_key = resolve_env_aa_key();
            if secret_opt.is_none() && legacy_key.is_empty() && env_key.is_empty() {
                return Some(v4_conditional_read_response(
                    method,
                    headers,
                    &json!({ "aa": aa_no_key_block() }),
                    request_id,
                ));
            }
            let (key_source, key_hint) = if let Some((_, hint)) = secret_opt {
                ("settings", hint)
            } else if !legacy_key.is_empty() {
                ("legacy_config", secret_hint(&legacy_key))
            } else {
                ("env", secret_hint(&env_key))
            };
            let block = read_aa_cached_block(routes, key_source, &key_hint);
            Some(v4_conditional_read_response(
                method,
                headers,
                &json!({ "aa": block }),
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
            let secret_opt = load_aa_secret_meta(routes, owner_user_id, &tenant_id).await;
            let legacy_key = read_legacy_aa_key(routes);
            let env_key = resolve_env_aa_key();
            let (effective_key, key_source, key_hint) = if let Some((plain, hint)) = secret_opt {
                (plain, "settings", hint)
            } else if !legacy_key.is_empty() {
                let h = secret_hint(&legacy_key);
                (legacy_key, "legacy_config", h)
            } else if !env_key.is_empty() {
                let h = secret_hint(&env_key);
                (env_key, "env", h)
            } else {
                return Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({ "aa": aa_no_key_block() }),
                    request_id,
                ));
            };
            let block = refresh_aa_block_live(routes, &effective_key, key_source, &key_hint).await;
            Some(v4_json_response(
                method,
                StatusCode::OK,
                &json!({ "aa": block }),
                request_id,
            ))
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
            let tenant_id = tenant_id_str(principal);
            if normalized.is_empty() {
                let mut del_payload = Map::new();
                del_payload.insert("owner_user_id".to_owned(), Value::from(owner_user_id));
                del_payload.insert("tenant_id".to_owned(), Value::String(tenant_id));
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
                mark_model_routing_secrets_changed(&routes.config_dir(), owner_user_id);
                let env_key = resolve_env_aa_key();
                let block = if env_key.is_empty() {
                    aa_no_key_block()
                } else {
                    let h = secret_hint(&env_key);
                    read_aa_cached_block(routes, "env", &h)
                };
                return Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({ "aa": block }),
                    request_id,
                ));
            }
            let sealed = match seal_bound_secret(
                &routes.config_dir(),
                normalized,
                "model-routing-credential",
                owner_user_id,
                AA_SECRET_REFERENCE,
            ) {
                Ok(ct) => ct,
                Err(e) => return Some(v4_internal_error(method, &e, path, request_id)),
            };
            let hint = secret_hint(normalized);
            let mut put_payload = Map::new();
            put_payload.insert("owner_user_id".to_owned(), Value::from(owner_user_id));
            put_payload.insert("tenant_id".to_owned(), Value::String(tenant_id));
            put_payload.insert(
                "secret_reference".to_owned(),
                Value::String(AA_SECRET_REFERENCE.to_owned()),
            );
            put_payload.insert("ciphertext".to_owned(), Value::String(sealed));
            put_payload.insert("key_hint".to_owned(), Value::String(hint.clone()));
            if let Err(err) = routes
                .command("model_routing.secret.put", put_payload, None)
                .await
            {
                return Some(v4_internal_error(method, &err.message, path, request_id));
            }
            remove_legacy_aa_key(routes);
            mark_model_routing_secrets_changed(&routes.config_dir(), owner_user_id);
            let block = read_aa_cached_block(routes, "settings", &hint);
            Some(v4_json_response(
                method,
                StatusCode::OK,
                &json!({ "aa": block }),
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
            let (doc, _) = load_owner_routing(routes, owner_user_id, &tenant_id).await;
            let models = doc_models(&doc);
            let ttl = ttl_secs("TOFU_OPENROUTER_CACHE_TTL_SECONDS");
            let block = match read_openrouter_disk_cache(&routes.data_dir()) {
                Some((fetched_at, rows)) => {
                    let age = now_seconds() - fetched_at;
                    let status = if age >= 0.0 && age < ttl {
                        "ok"
                    } else {
                        "stale"
                    };
                    project_openrouter_block(&models, status, Some(fetched_at), &rows)
                }
                None => project_openrouter_block(&models, "unavailable", None, &[]),
            };
            Some(v4_conditional_read_response(
                method,
                headers,
                &json!({ "openrouter_pricing": block }),
                request_id,
            ))
        }
        "/api/v4/model-intelligence/openrouter-pricing/refresh" if *method == Method::POST => {
            let Some(owner_user_id) = require_owner_id(principal) else {
                return Some(v4_not_found(
                    method,
                    "Model intelligence settings not found",
                    path,
                    request_id,
                ));
            };
            let tenant_id = tenant_id_str(principal);
            let (mut doc, mut revision) =
                load_owner_routing(routes, owner_user_id, &tenant_id).await;
            let models = doc_models(&doc);
            let data_dir = routes.data_dir();
            let block = match fetch_openrouter_dataset_live().await {
                Ok(rows) => {
                    let now = now_seconds();
                    write_openrouter_disk_cache(&data_dir, now, &rows);
                    project_openrouter_block(&models, "ok", Some(now), &rows)
                }
                Err(_) => match read_openrouter_disk_cache(&data_dir) {
                    Some((fetched_at, rows)) => {
                        project_openrouter_block(&models, "stale", Some(fetched_at), &rows)
                    }
                    None => project_openrouter_block(&models, "unavailable", None, &[]),
                },
            };

            let mut applied = Vec::new();
            if block.get("status").and_then(Value::as_str) == Some("ok") {
                if let Some(fillable) = block.get("fillable").and_then(Value::as_object) {
                    if !fillable.is_empty() {
                        applied = fill_document_list_pricing(&mut doc, fillable);
                        if !applied.is_empty() {
                            let next_revision = revision + 1;
                            doc.entry("contract_version".to_owned()).or_insert_with(|| {
                                Value::String("tofu.model-routing/v2".to_owned())
                            });
                            doc.insert("revision".to_owned(), Value::from(next_revision));
                            let commit_suffix = random_hex(8).unwrap_or_else(|_| "0".to_owned());
                            let mut commit_payload = Map::new();
                            commit_payload
                                .insert("owner_user_id".to_owned(), Value::from(owner_user_id));
                            commit_payload
                                .insert("tenant_id".to_owned(), Value::String(tenant_id.clone()));
                            commit_payload
                                .insert("expected_revision".to_owned(), Value::from(revision));
                            commit_payload
                                .insert("document".to_owned(), Value::Object(doc.clone()));
                            commit_payload
                                .insert("updated_at".to_owned(), Value::from(now_seconds()));
                            let committed = match routes
                                .command(
                                    "model_routing.commit",
                                    commit_payload,
                                    Some(format!(
                                        "model_routing.commit:{owner_user_id}:{commit_suffix}"
                                    )),
                                )
                                .await
                            {
                                Ok(val) => val,
                                Err(err) => {
                                    return Some(v4_storage_problem(
                                        method, &err, path, request_id, false,
                                    ));
                                }
                            };
                            revision = committed
                                .get("revision")
                                .and_then(Value::as_i64)
                                .unwrap_or(next_revision);
                            routes.notify_model_routing_changed(owner_user_id);
                        }
                    }
                }
            }

            Some(v4_json_response(
                method,
                StatusCode::OK,
                &json!({
                    "openrouter_pricing": block,
                    "applied": applied,
                    "revision": revision,
                }),
                request_id,
            ))
        }
        _ => None,
    }
}

/// Deterministic scheduled model-intelligence refresh invoked by the native
/// scheduler's `model_intelligence_daily` runner. Reconciles cached OpenRouter
/// list pricing into the owner's model-routing authority (committing only when
/// missing prices are filled) and inspects Artificial Analysis cache status
/// without blocking on external network calls.
pub(crate) async fn run_scheduled_model_intelligence_refresh(
    routes: &NativeRoutes,
    owner_user_id: i64,
) -> Value {
    let tenant_id = String::new();
    let (mut doc, mut revision) = load_owner_routing(routes, owner_user_id, &tenant_id).await;
    let models = doc_models(&doc);
    let data_dir = routes.data_dir();
    let ttl = ttl_secs("TOFU_OPENROUTER_CACHE_TTL_SECONDS");
    let openrouter_block = match read_openrouter_disk_cache(&data_dir) {
        Some((fetched_at, rows)) => {
            let age = now_seconds() - fetched_at;
            let status = if age >= 0.0 && age < ttl {
                "ok"
            } else {
                "stale"
            };
            project_openrouter_block(&models, status, Some(fetched_at), &rows)
        }
        None => project_openrouter_block(&models, "unavailable", None, &[]),
    };

    let mut applied = Vec::new();
    if let Some(fillable) = openrouter_block.get("fillable").and_then(Value::as_object) {
        if !fillable.is_empty() {
            applied = fill_document_list_pricing(&mut doc, fillable);
            if !applied.is_empty() {
                let next_revision = revision + 1;
                doc.entry("contract_version".to_owned())
                    .or_insert_with(|| Value::String("tofu.model-routing/v2".to_owned()));
                doc.insert("revision".to_owned(), Value::from(next_revision));
                let commit_suffix = random_hex(8).unwrap_or_else(|_| "0".to_owned());
                let mut commit_payload = Map::new();
                commit_payload.insert("owner_user_id".to_owned(), Value::from(owner_user_id));
                commit_payload.insert("tenant_id".to_owned(), Value::String(tenant_id.clone()));
                commit_payload.insert("expected_revision".to_owned(), Value::from(revision));
                commit_payload.insert("document".to_owned(), Value::Object(doc.clone()));
                commit_payload.insert("updated_at".to_owned(), Value::from(now_seconds()));
                match routes
                    .command(
                        "model_routing.commit",
                        commit_payload,
                        Some(format!(
                            "model_routing.commit:{owner_user_id}:{commit_suffix}"
                        )),
                    )
                    .await
                {
                    Ok(val) => {
                        revision = val
                            .get("revision")
                            .and_then(Value::as_i64)
                            .unwrap_or(next_revision);
                        routes.notify_model_routing_changed(owner_user_id);
                    }
                    Err(_) => {
                        applied.clear();
                    }
                }
            }
        }
    }

    let aa_secret = load_aa_secret_meta(routes, owner_user_id, &tenant_id).await;
    let legacy_key = read_legacy_aa_key(routes);
    let env_key = resolve_env_aa_key();
    let aa_block = if let Some((_, hint)) = aa_secret {
        read_aa_cached_block(routes, "settings", &hint)
    } else if !legacy_key.is_empty() {
        let h = secret_hint(&legacy_key);
        read_aa_cached_block(routes, "legacy_config", &h)
    } else if !env_key.is_empty() {
        let h = secret_hint(&env_key);
        read_aa_cached_block(routes, "env", &h)
    } else {
        aa_no_key_block()
    };

    json!({
        "models_checked": models.len(),
        "openrouter_status": openrouter_block.get("status").and_then(Value::as_str).unwrap_or("unavailable"),
        "pricing_applied": applied,
        "aa_status": aa_block.get("status").and_then(Value::as_str).unwrap_or("no_key"),
        "revision": revision,
    })
}
