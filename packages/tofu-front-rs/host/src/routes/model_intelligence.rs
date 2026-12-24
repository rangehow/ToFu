//! Native Rust handlers for owner-scoped model intelligence endpoints:
//! - `GET` / `HEAD` `/api/v4/model-intelligence/aa`
//! - `POST` `/api/v4/model-intelligence/aa/refresh`
//! - `PUT` `/api/v4/model-intelligence/aa/key`
//! - `GET` / `HEAD` `/api/v4/model-intelligence/openrouter-pricing`
//! - `POST` `/api/v4/model-intelligence/openrouter-pricing/refresh`

use crate::auth::AuthContext;
use crate::auth_mode::AuthMode;
use crate::routes::database_panel::read_regular_nofollow_to_string_bounded;
use crate::routes::fernet::{mark_model_routing_secrets_changed, seal_bound_secret, secret_hint};
use crate::routes::http_client::request_bytes;
use crate::routes::{
    now_seconds, parse_json_body, random_hex, require_owner_id, tenant_id_str,
    update_json_file_atomic, v4_bad_request, v4_conditional_read_response, v4_internal_error,
    v4_json_response, v4_not_found, v4_storage_problem, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use tofu_model_routing::aa_index::{effort_from_name, AaDatasetIndex, AA_CACHE_SCHEMA};

const AA_SECRET_REFERENCE: &str = "settings_model_intelligence_aa";
const MAX_API_KEY_CHARS: usize = 256;
const DEFAULT_TTL_SECS: f64 = 86_400.0;
const OPENROUTER_MODELS_URL: &str = "https://openrouter.ai/api/v1/models";
/// Current Artificial Analysis v2 paginated language-models endpoint
/// (replaces retired `/api/v2/data/llms/models` which returns HTTP 410 Gone).
const AA_MODELS_URL: &str = "https://artificialanalysis.ai/api/v2/language/models/free";
const AA_MAX_DATASET_ROWS: usize = 4096;
const AA_MAX_DATASET_PAGES: usize = 24;
const AA_FETCH_TIMEOUT_SECS: u64 = 8;
const AA_PERFORMANCE_FIELDS: &[(&str, &str)] = &[
    ("output_tokens_per_second", "mean_output_tokens_per_second"),
    (
        "time_to_first_token_seconds",
        "mean_time_to_first_token_seconds",
    ),
    (
        "time_to_first_answer_token_seconds",
        "mean_time_to_first_answer_token_seconds",
    ),
];
const MAX_OPENROUTER_ROWS: usize = 2048;
/// Fetch and disk-cache byte ceiling shared by OpenRouter and Artificial
/// Analysis payloads (reuses the existing 16 MiB `request_bytes` limit).
const MAX_MODEL_INTELLIGENCE_PAYLOAD_BYTES: usize = 16 * 1024 * 1024;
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
    let Ok(text) =
        read_regular_nofollow_to_string_bounded(&path, crate::MAX_NATIVE_JSON_BODY_BYTES)
    else {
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

async fn resolve_owner_aa_key(
    routes: &NativeRoutes,
    owner_user_id: i64,
    tenant_id: &str,
) -> Option<(String, &'static str, String)> {
    if let Some((plain, hint)) = load_aa_secret_meta(routes, owner_user_id, tenant_id).await {
        if !plain.trim().is_empty() {
            return Some((plain, "settings", hint));
        }
    }
    let legacy_key = read_legacy_aa_key(routes);
    if !legacy_key.is_empty() {
        let hint = secret_hint(&legacy_key);
        return Some((legacy_key, "legacy_config", hint));
    }
    let env_key = resolve_env_aa_key();
    if !env_key.is_empty() {
        let hint = secret_hint(&env_key);
        return Some((env_key, "env", hint));
    }
    None
}

fn aa_refresh_in_flight() -> &'static Mutex<HashSet<PathBuf>> {
    static LOCK: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(HashSet::new()))
}

fn openrouter_refresh_in_flight() -> &'static Mutex<HashSet<PathBuf>> {
    static LOCK: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(HashSet::new()))
}

struct InFlightPathGuard {
    lock: &'static Mutex<HashSet<PathBuf>>,
    path: PathBuf,
}

impl Drop for InFlightPathGuard {
    fn drop(&mut self) {
        if let Ok(mut set) = self.lock.lock() {
            set.remove(&self.path);
        }
    }
}

fn try_acquire_in_flight(
    lock: &'static Mutex<HashSet<PathBuf>>,
    path: &Path,
) -> Option<InFlightPathGuard> {
    let key = path.to_path_buf();
    let mut set = lock.lock().unwrap_or_else(|e| e.into_inner());
    if set.insert(key.clone()) {
        Some(InFlightPathGuard { lock, path: key })
    } else {
        None
    }
}

fn is_openrouter_cache_fresh(data_dir: &Path) -> bool {
    let ttl = ttl_secs("TOFU_OPENROUTER_CACHE_TTL_SECONDS");
    let Some((fetched_at, rows)) = read_openrouter_disk_cache(data_dir) else {
        return false;
    };
    if rows.is_empty() {
        return false;
    }
    let age = now_seconds() - fetched_at;
    age.is_finite() && age >= 0.0 && age < ttl
}

fn is_aa_cache_fresh(data_dir: &Path) -> bool {
    let ttl = ttl_secs("TOFU_AA_CACHE_TTL_SECONDS");
    let Some((fetched_at, _, rows)) = read_aa_disk_cache(data_dir) else {
        return false;
    };
    if rows.is_empty() {
        return false;
    }
    let age = now_seconds() - fetched_at;
    age.is_finite() && age >= 0.0 && age < ttl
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
    let text = read_regular_nofollow_to_string_bounded(&path, MAX_MODEL_INTELLIGENCE_PAYLOAD_BYTES)
        .ok()?;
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
    // Artificial Analysis' published blend (7:2:1 cache-hit : input : output).
    // A missing cache-hit price assumes no cache discount (input price).
    let cache_hit = pricing
        .get("cache_read")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value >= 0.0)
        .unwrap_or(inp);
    Some(0.7 * cache_hit + 0.2 * inp + 0.1 * out)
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
        if !mid.is_empty() && tofu_core_utils::pricing::pricing_for_model_owned(leaf).is_some() {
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

async fn fetch_openrouter_dataset_from_url(url: &str) -> Result<Vec<Value>, String> {
    let resp = request_bytes(
        "GET",
        url,
        &[],
        None,
        12,
        true,
        MAX_MODEL_INTELLIGENCE_PAYLOAD_BYTES,
    )
    .await
    .map_err(|e| e.detail)?;
    if !(200..300).contains(&resp.status) {
        return Err(format!("OpenRouter returned HTTP {}", resp.status));
    }
    let val: Value =
        serde_json::from_slice(&resp.body).map_err(|e| format!("Invalid OpenRouter JSON: {e}"))?;
    let rows = parse_openrouter_dataset(&val)?;
    if rows.is_empty() {
        return Err("OpenRouter returned an empty model list".to_owned());
    }
    Ok(rows)
}

async fn fetch_openrouter_dataset_live() -> Result<Vec<Value>, String> {
    fetch_openrouter_dataset_from_url(OPENROUTER_MODELS_URL).await
}

/// Update `<data_dir>/openrouter/models.json` from an already-fetched OpenRouter
/// `/api/v1/models` payload (e.g., from `model_catalog_sync` public registry
/// refresh) so OpenRouter pricing stays fresh without a duplicate HTTP fetch.
pub(crate) fn write_openrouter_cache_from_raw_payload(data_dir: &Path, payload: &Value) -> bool {
    let Ok(rows) = parse_openrouter_dataset(payload) else {
        return false;
    };
    if rows.is_empty() {
        return false;
    }
    write_openrouter_disk_cache(data_dir, now_seconds(), &rows);
    true
}

/// Hydrate `<data_dir>/openrouter/models.json` from a fresher cached OpenRouter
/// payload when the OpenRouter pricing cache is missing or older than `fetched_at`.
pub(crate) fn sync_openrouter_cache_if_older(
    data_dir: &Path,
    fetched_at: f64,
    payload: &Value,
) -> bool {
    if !fetched_at.is_finite() || fetched_at <= 0.0 {
        return false;
    }
    if let Some((existing_ts, existing_rows)) = read_openrouter_disk_cache(data_dir) {
        if !existing_rows.is_empty() && existing_ts >= fetched_at {
            return false;
        }
    }
    let Ok(rows) = parse_openrouter_dataset(payload) else {
        return false;
    };
    if rows.is_empty() {
        return false;
    }
    write_openrouter_disk_cache(data_dir, fetched_at, &rows);
    true
}

// ── Artificial Analysis dataset parsing, disk cache, score & speed projection ──

fn aa_index_version(value: Option<&Value>) -> Value {
    match value {
        Some(Value::Number(n)) if n.as_f64().is_some_and(|v| v.is_finite() && v > 0.0) => {
            Value::Number(n.clone())
        }
        _ => Value::Null,
    }
}

fn aa_measurement(value: Option<&Value>) -> Option<f64> {
    match value {
        Some(Value::Number(n)) => n.as_f64().filter(|&v| v.is_finite() && v >= 0.0),
        _ => None,
    }
}

fn aa_opt_f64(value: Option<f64>) -> Value {
    value.map_or(Value::Null, |v| json!(v))
}

fn aa_str_trimmed(value: Option<&Value>) -> String {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned()
}

fn aa_pricing_fields(
    raw_obj: &Map<String, Value>,
) -> (Option<f64>, Option<f64>, Option<f64>, Option<f64>) {
    let Some(pricing) = raw_obj.get("pricing").and_then(Value::as_object) else {
        return (None, None, None, None);
    };
    let pick = |keys: &[&str]| -> Option<f64> {
        keys.iter()
            .find_map(|key| aa_measurement(pricing.get(*key)))
    };
    (
        pick(&["price_1m_input_tokens", "input"]),
        pick(&["price_1m_output_tokens", "output"]),
        pick(&[
            "price_1m_cache_hit_tokens",
            "price_1m_cache_hit",
            "cache_hit",
        ]),
        pick(&[
            "price_1m_cache_write_tokens",
            "price_1m_cache_write",
            "cache_write",
        ]),
    )
}

fn aa_cost_fields(raw_obj: &Map<String, Value>) -> (Option<f64>, Option<f64>) {
    let Some(cost) = raw_obj
        .get("artificial_analysis_intelligence_index_cost")
        .and_then(Value::as_object)
    else {
        return (None, None);
    };
    let per_task = cost
        .get("cost_per_task")
        .and_then(Value::as_object)
        .and_then(|per| aa_measurement(per.get("total_cost")));
    let total = aa_measurement(cost.get("total_cost"));
    (per_task, total)
}

fn aa_scored(row: &Value) -> bool {
    ["intelligence", "coding", "agentic", "math"]
        .iter()
        .any(|field| aa_measurement(row.get(*field)).is_some())
}

fn aa_pricing_json(row: &Value) -> Option<Value> {
    let mut pricing = Map::new();
    for (field, source) in [
        ("input", "input_price"),
        ("output", "output_price"),
        ("cache_read", "cache_hit_price"),
        ("cache_write", "cache_write_price"),
    ] {
        if let Some(value) = aa_measurement(row.get(source)) {
            pricing.insert(field.to_owned(), json!(value));
        }
    }
    (!pricing.is_empty()).then_some(Value::Object(pricing))
}

fn aa_variant_entry(row: &Value) -> Value {
    let name = aa_str_trimmed(row.get("aa_name"));
    let mut entry = Map::new();
    entry.insert(
        "effort".to_owned(),
        effort_from_name(&name)
            .map(|effort| Value::String(effort.to_owned()))
            .unwrap_or(Value::Null),
    );
    entry.insert("aa_name".to_owned(), Value::String(name));
    entry.insert(
        "aa_slug".to_owned(),
        Value::String(aa_str_trimmed(row.get("aa_slug"))),
    );
    for field in ["intelligence", "coding", "agentic", "math"] {
        entry.insert(field.to_owned(), aa_opt_f64(aa_measurement(row.get(field))));
    }
    for (field, source) in [
        ("cost_per_task", "cost_per_task"),
        ("total_cost", "total_cost"),
    ] {
        if let Some(value) = aa_measurement(row.get(source)) {
            entry.insert(field.to_owned(), json!(value));
        }
    }
    Value::Object(entry)
}

fn parse_aa_dataset(payload: &Value) -> Result<Vec<Value>, String> {
    let Some(rows) = payload
        .as_object()
        .and_then(|obj| obj.get("data"))
        .and_then(Value::as_array)
    else {
        return Err("Artificial Analysis payload is missing its data array".to_owned());
    };

    let mut parsed = Vec::new();
    let empty_perf = Map::new();
    for raw in rows.iter().take(AA_MAX_DATASET_ROWS) {
        let Some(raw_obj) = raw.as_object() else {
            continue;
        };
        let Some(evaluations) = raw_obj.get("evaluations").and_then(Value::as_object) else {
            continue;
        };
        let performance = raw_obj
            .get("performance_v3")
            .and_then(Value::as_object)
            .unwrap_or(&empty_perf);

        let name = aa_str_trimmed(raw_obj.get("name"));
        let slug = aa_str_trimmed(raw_obj.get("slug"));
        let creator_name = raw_obj
            .get("model_creator")
            .and_then(Value::as_object)
            .map_or_else(String::new, |c| aa_str_trimmed(c.get("name")));

        if name.is_empty() && slug.is_empty() {
            continue;
        }
        let (input_price, output_price, cache_hit_price, cache_write_price) =
            aa_pricing_fields(raw_obj);
        let (cost_per_task, total_cost) = aa_cost_fields(raw_obj);

        let mut row = Map::new();
        row.insert("aa_name".to_owned(), Value::String(name));
        row.insert("aa_slug".to_owned(), Value::String(slug));
        row.insert("aa_creator".to_owned(), Value::String(creator_name));
        row.insert(
            "intelligence".to_owned(),
            aa_opt_f64(aa_measurement(
                evaluations.get("artificial_analysis_intelligence_index"),
            )),
        );
        row.insert(
            "coding".to_owned(),
            aa_opt_f64(aa_measurement(
                evaluations.get("artificial_analysis_coding_index"),
            )),
        );
        row.insert(
            "agentic".to_owned(),
            aa_opt_f64(aa_measurement(
                evaluations.get("artificial_analysis_agentic_index"),
            )),
        );
        row.insert(
            "math".to_owned(),
            aa_opt_f64(aa_measurement(
                evaluations.get("artificial_analysis_math_index"),
            )),
        );
        for &(field, source) in AA_PERFORMANCE_FIELDS {
            row.insert(
                field.to_owned(),
                aa_opt_f64(aa_measurement(performance.get(source))),
            );
        }
        for (field, value) in [
            ("input_price", input_price),
            ("output_price", output_price),
            ("cache_hit_price", cache_hit_price),
            ("cache_write_price", cache_write_price),
            ("cost_per_task", cost_per_task),
            ("total_cost", total_cost),
        ] {
            row.insert(field.to_owned(), aa_opt_f64(value));
        }
        if let Some(release) = raw_obj
            .get("release_date")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            row.insert("release_date".to_owned(), Value::String(release.to_owned()));
        }
        parsed.push(Value::Object(row));
    }
    Ok(parsed)
}

fn parse_aa_page(
    payload: &Value,
    page: usize,
) -> Result<(Vec<Value>, Value, Option<usize>), String> {
    let models = parse_aa_dataset(payload)?;
    let idx_ver = payload.as_object().map_or(Value::Null, |o| {
        aa_index_version(o.get("intelligence_index_version"))
    });
    let next_page = payload
        .as_object()
        .and_then(|o| o.get("pagination"))
        .and_then(Value::as_object)
        .and_then(|p| {
            if p.get("has_more") != Some(&Value::Bool(true)) {
                return None;
            }
            let reported = p
                .get("page")
                .and_then(Value::as_u64)
                .and_then(|v| usize::try_from(v).ok())
                .unwrap_or(page);
            let next = reported.saturating_add(1);
            (next > page).then_some(next)
        });
    Ok((models, idx_ver, next_page))
}

fn hydrate_aa_cached_rows(raw_models: &[Value]) -> Vec<Value> {
    let mut models = Vec::with_capacity(raw_models.len().min(AA_MAX_DATASET_ROWS));
    for raw in raw_models.iter().take(AA_MAX_DATASET_ROWS) {
        if raw.as_object().is_none() {
            continue;
        };
        models.push(raw.clone());
    }
    models
}

fn read_aa_disk_cache(data_dir: &Path) -> Option<(f64, Value, Vec<Value>)> {
    let path = data_dir.join("aa_index").join("models.json");
    let text = read_regular_nofollow_to_string_bounded(&path, MAX_MODEL_INTELLIGENCE_PAYLOAD_BYTES)
        .ok()?;
    let Value::Object(cached) = serde_json::from_str::<Value>(&text).ok()? else {
        return None;
    };
    if cached.get("schema").and_then(Value::as_i64) != Some(AA_CACHE_SCHEMA) {
        return None;
    }
    let fetched_at = cached.get("fetched_at").and_then(Value::as_f64)?;
    if !fetched_at.is_finite() {
        return None;
    }
    let raw_models = cached.get("models").and_then(Value::as_array)?;
    let idx_ver = aa_index_version(cached.get("index_version"));
    let rows = hydrate_aa_cached_rows(raw_models);
    Some((fetched_at, idx_ver, rows))
}

fn write_aa_disk_cache(data_dir: &Path, fetched_at: f64, index_version: &Value, rows: &[Value]) {
    let path = data_dir.join("aa_index").join("models.json");
    let mut public_rows = Vec::with_capacity(rows.len().min(AA_MAX_DATASET_ROWS));
    for row in rows.iter().take(AA_MAX_DATASET_ROWS) {
        if let Some(obj) = row.as_object() {
            let mut clean = Map::with_capacity(obj.len());
            for (k, v) in obj {
                if k != "_keys" && k != "_creator_keys" {
                    clean.insert(k.clone(), v.clone());
                }
            }
            public_rows.push(Value::Object(clean));
        }
    }
    let payload = json!({
        "schema": AA_CACHE_SCHEMA,
        "fetched_at": fetched_at,
        "index_version": index_version,
        "models": public_rows,
    });
    let _ = update_json_file_atomic(&path, json!({}), false, |_| {
        Ok::<(Option<Value>, ()), String>((Some(payload), ()))
    });
}

fn speed_reference_stats(rows: &[Value]) -> Option<(f64, usize)> {
    let mut speeds: Vec<f64> = rows
        .iter()
        .filter_map(|row| aa_measurement(row.get("output_tokens_per_second")))
        .collect();
    if speeds.is_empty() {
        return None;
    }
    speeds.sort_by(f64::total_cmp);
    let n = speeds.len();
    let median = if n % 2 == 1 {
        speeds[n / 2]
    } else {
        (speeds[n / 2 - 1] + speeds[n / 2]) / 2.0
    };
    Some((median, n))
}

fn project_aa_block(
    models: &[Value],
    status: &str,
    fetched_at: Option<f64>,
    index_version: Value,
    rows: &[Value],
    key_source: &str,
    key_hint: &str,
) -> Value {
    let reference = speed_reference_stats(rows);
    let dataset = AaDatasetIndex::build(rows);
    let mut scores = Map::new();
    let mut speeds = Map::new();

    for model in models {
        let Some(model_obj) = model.as_object() else {
            continue;
        };
        let Some(idx) = dataset.match_primary(rows, model) else {
            continue;
        };
        let matched = &rows[idx];
        let skey = model_key(model_obj);
        if let Some(tps) = aa_measurement(matched.get("output_tokens_per_second")) {
            let fast = reference.is_some_and(|(median, _)| tps > median);
            speeds.insert(
                skey.clone(),
                json!({
                    "output_tokens_per_second": tps,
                    "time_to_first_token_seconds": aa_opt_f64(aa_measurement(
                        matched.get("time_to_first_token_seconds"),
                    )),
                    "time_to_first_answer_token_seconds": aa_opt_f64(aa_measurement(
                        matched.get("time_to_first_answer_token_seconds"),
                    )),
                    "fast": fast,
                    "aa_name": aa_str_trimmed(matched.get("aa_name")),
                    "aa_slug": aa_str_trimmed(matched.get("aa_slug")),
                }),
            );
        }
        let metrics = [
            (
                "intelligence",
                matched.get("intelligence").cloned().unwrap_or(Value::Null),
            ),
            (
                "coding",
                matched.get("coding").cloned().unwrap_or(Value::Null),
            ),
            (
                "agentic",
                matched.get("agentic").cloned().unwrap_or(Value::Null),
            ),
            ("math", matched.get("math").cloned().unwrap_or(Value::Null)),
        ];
        let mut variant_entries = Vec::new();
        let variant_indices = dataset.match_variants(rows, model);
        for vidx in variant_indices {
            let Some(vrow) = rows.get(vidx) else {
                continue;
            };
            if aa_scored(vrow) {
                variant_entries.push(aa_variant_entry(vrow));
            }
        }
        let primary_scored = metrics.iter().any(|(_, v)| !v.is_null());
        if !primary_scored && variant_entries.is_empty() {
            continue;
        }
        let mut entry = Map::new();
        for (metric, val) in metrics {
            entry.insert(metric.to_owned(), val);
        }
        entry.insert(
            "aa_name".to_owned(),
            Value::String(aa_str_trimmed(matched.get("aa_name"))),
        );
        entry.insert(
            "aa_slug".to_owned(),
            Value::String(aa_str_trimmed(matched.get("aa_slug"))),
        );
        if let Some(effort) = effort_from_name(aa_str_trimmed(matched.get("aa_name")).as_str()) {
            entry.insert("effort".to_owned(), Value::String(effort.to_owned()));
        }
        if let Some(pricing) = aa_pricing_json(matched) {
            entry.insert("pricing".to_owned(), pricing);
        }
        for field in ["cost_per_task", "total_cost"] {
            if let Some(value) = aa_measurement(matched.get(field)) {
                entry.insert(field.to_owned(), json!(value));
            }
        }
        if variant_entries.len() > 1 || (!primary_scored && !variant_entries.is_empty()) {
            entry.insert("variants".to_owned(), Value::Array(variant_entries));
        }
        scores.insert(skey, Value::Object(entry));
    }

    let speed_ref_json = reference.map_or(Value::Null, |(median, count)| {
        json!({
            "median_output_tokens_per_second": median,
            "measured_models": count,
        })
    });

    json!({
        "status": status,
        "source": "Artificial Analysis",
        "source_url": "https://artificialanalysis.ai/",
        "fetched_at": fetched_at,
        "index_version": index_version,
        "key_source": key_source,
        "key_hint": key_hint,
        "scores": scores,
        "speeds": speeds,
        "speed_reference": speed_ref_json,
    })
}

async fn fetch_aa_dataset_from_base_url(
    base_url: &str,
    api_key: &str,
) -> Result<(Value, Vec<Value>), String> {
    if api_key.trim().is_empty() {
        return Err("Artificial Analysis API key is empty".to_owned());
    }
    let headers = vec![
        ("x-api-key".to_owned(), api_key.to_owned()),
        ("accept".to_owned(), "application/json".to_owned()),
    ];
    let mut all_rows: Vec<Value> = Vec::new();
    let mut index_version = Value::Null;
    let mut page = 1usize;

    while page <= AA_MAX_DATASET_PAGES && all_rows.len() < AA_MAX_DATASET_ROWS {
        let url = if page == 1 {
            base_url.to_owned()
        } else {
            let sep = if base_url.contains('?') { '&' } else { '?' };
            format!("{base_url}{sep}page={page}")
        };
        let resp = request_bytes(
            "GET",
            &url,
            &headers,
            None,
            AA_FETCH_TIMEOUT_SECS,
            true,
            MAX_MODEL_INTELLIGENCE_PAYLOAD_BYTES,
        )
        .await
        .map_err(|e| format!("AA fetch failed on page {page}: {}", e.detail))?;
        if !(200..300).contains(&resp.status) {
            return Err(format!(
                "Artificial Analysis returned HTTP {} on page {page}",
                resp.status
            ));
        }
        let parsed: Value = serde_json::from_slice(&resp.body)
            .map_err(|e| format!("Invalid Artificial Analysis JSON on page {page}: {e}"))?;
        let (page_rows, page_ver, next_page) = parse_aa_page(&parsed, page)?;
        if index_version.is_null() && !page_ver.is_null() {
            index_version = page_ver;
        }
        all_rows.extend(page_rows);
        let Some(next) = next_page else {
            break;
        };
        page = next;
    }
    all_rows.truncate(AA_MAX_DATASET_ROWS);
    if all_rows.is_empty() {
        return Err("Artificial Analysis returned an empty model list".to_owned());
    }
    Ok((index_version, all_rows))
}

async fn refresh_aa_cache_from_url(
    routes: &NativeRoutes,
    owner_user_id: i64,
    api_key: &str,
    base_url: &str,
    force: bool,
) -> Result<bool, String> {
    let data_dir = routes.data_dir();
    if !force && is_aa_cache_fresh(&data_dir) {
        return Ok(false);
    }
    let Some(_guard) = try_acquire_in_flight(aa_refresh_in_flight(), &data_dir) else {
        return Ok(false);
    };
    // Double-check freshness after acquiring single-flight lock in case a
    // preceding caller just populated the cache.
    if !force && is_aa_cache_fresh(&data_dir) {
        return Ok(false);
    }
    let (index_version, rows) = fetch_aa_dataset_from_base_url(base_url, api_key).await?;
    write_aa_disk_cache(&data_dir, now_seconds(), &index_version, &rows);
    routes.notify_model_routing_changed(owner_user_id);
    Ok(true)
}

async fn refresh_openrouter_cache_from_url(
    routes: &NativeRoutes,
    owner_user_id: i64,
    url: &str,
    force: bool,
) -> Result<bool, String> {
    let data_dir = routes.data_dir();
    if !force && is_openrouter_cache_fresh(&data_dir) {
        return Ok(false);
    }
    let Some(_guard) = try_acquire_in_flight(openrouter_refresh_in_flight(), &data_dir) else {
        return Ok(false);
    };
    if !force && is_openrouter_cache_fresh(&data_dir) {
        return Ok(false);
    }
    let rows = fetch_openrouter_dataset_from_url(url).await?;
    write_openrouter_disk_cache(&data_dir, now_seconds(), &rows);
    routes.notify_model_routing_changed(owner_user_id);
    Ok(true)
}

/// Refresh the Artificial Analysis disk cache when an owner AA API key is
/// configured and either `force` is true or the cache is missing/stale.
/// Coalesced single-flight per `data_dir` and fail-soft on network errors.
pub(crate) async fn refresh_aa_cache_if_needed(
    routes: &NativeRoutes,
    owner_user_id: i64,
    tenant_id: &str,
    force: bool,
) -> bool {
    #[cfg(test)]
    {
        let _ = (routes, owner_user_id, tenant_id, force);
        false
    }
    #[cfg(not(test))]
    {
        let Some((api_key, _, _)) = resolve_owner_aa_key(routes, owner_user_id, tenant_id).await
        else {
            return false;
        };
        match refresh_aa_cache_from_url(routes, owner_user_id, &api_key, AA_MODELS_URL, force).await
        {
            Ok(updated) => updated,
            Err(err) => {
                eprintln!("[model-intelligence] AA auto-refresh failed: {err}");
                false
            }
        }
    }
}

/// Non-blocking stale-while-revalidate refresh triggered by ordinary
/// `GET /api/v4/model-intelligence/aa` reads when a key is configured and the
/// bounded 24-hour disk cache is missing or stale (`docs/contracts/API_CONTRACT.md`).
fn maybe_spawn_background_aa_refresh(routes: &NativeRoutes, owner_user_id: i64, api_key: String) {
    #[cfg(test)]
    {
        let _ = (routes, owner_user_id, api_key);
    }
    #[cfg(not(test))]
    {
        if std::env::var("TOFU_DISABLE_BACKGROUND_AUTO_DISCOVERY")
            .ok()
            .as_deref()
            == Some("1")
        {
            return;
        }
        let data_dir = routes.data_dir();
        let Some(guard) = try_acquire_in_flight(aa_refresh_in_flight(), &data_dir) else {
            return;
        };
        let bg_routes = routes.clone_for_background(routes.store_arc(), data_dir.clone(), None);
        crate::spawn_task(async move {
            let _guard = guard;
            match fetch_aa_dataset_from_base_url(AA_MODELS_URL, &api_key).await {
                Ok((index_version, rows)) => {
                    write_aa_disk_cache(&data_dir, now_seconds(), &index_version, &rows);
                    bg_routes.notify_model_routing_changed(owner_user_id);
                }
                Err(err) => {
                    eprintln!("[model-intelligence] AA background refresh failed: {err}");
                }
            }
        });
    }
}

/// Non-blocking stale-while-revalidate refresh triggered by ordinary
/// `GET /api/v4/model-intelligence/openrouter-pricing` reads when the 24-hour
/// disk cache is missing or stale (`docs/contracts/API_CONTRACT.md`).
fn maybe_spawn_background_openrouter_refresh(routes: &NativeRoutes, owner_user_id: i64) {
    #[cfg(test)]
    {
        let _ = (routes, owner_user_id);
    }
    #[cfg(not(test))]
    {
        if std::env::var("TOFU_DISABLE_BACKGROUND_AUTO_DISCOVERY")
            .ok()
            .as_deref()
            == Some("1")
        {
            return;
        }
        let data_dir = routes.data_dir();
        let Some(guard) = try_acquire_in_flight(openrouter_refresh_in_flight(), &data_dir) else {
            return;
        };
        let bg_routes = routes.clone_for_background(routes.store_arc(), data_dir.clone(), None);
        crate::spawn_task(async move {
            let _guard = guard;
            match fetch_openrouter_dataset_live().await {
                Ok(rows) => {
                    write_openrouter_disk_cache(&data_dir, now_seconds(), &rows);
                    bg_routes.notify_model_routing_changed(owner_user_id);
                }
                Err(err) => {
                    eprintln!("[model-intelligence] OpenRouter background refresh failed: {err}");
                }
            }
        });
    }
}

async fn refresh_aa_block_live(
    routes: &NativeRoutes,
    models: &[Value],
    api_key: &str,
    key_source: &str,
    key_hint: &str,
) -> Value {
    let now = now_seconds();
    let data_dir = routes.data_dir();
    match fetch_aa_dataset_from_base_url(AA_MODELS_URL, api_key).await {
        Ok((index_version, rows)) => {
            write_aa_disk_cache(&data_dir, now, &index_version, &rows);
            project_aa_block(
                models,
                "ok",
                Some(now),
                index_version,
                &rows,
                key_source,
                key_hint,
            )
        }
        Err(err) => {
            eprintln!("[model-intelligence] AA live refresh failed: {err}");
            if let Some((fetched_at, index_version, rows)) = read_aa_disk_cache(&data_dir) {
                return project_aa_block(
                    models,
                    "stale",
                    Some(fetched_at),
                    index_version,
                    &rows,
                    key_source,
                    key_hint,
                );
            }
            project_aa_block(
                models,
                "unavailable",
                None,
                Value::Null,
                &[],
                key_source,
                key_hint,
            )
        }
    }
}

fn read_aa_cached_block(
    routes: &NativeRoutes,
    models: &[Value],
    key_source: &str,
    key_hint: &str,
) -> Value {
    if let Some((fetched_at, index_version, rows)) = read_aa_disk_cache(&routes.data_dir()) {
        let age = now_seconds() - fetched_at;
        let status = if age >= 0.0 && age < ttl_secs("TOFU_AA_CACHE_TTL_SECONDS") {
            "ok"
        } else {
            "stale"
        };
        return project_aa_block(
            models,
            status,
            Some(fetched_at),
            index_version,
            &rows,
            key_source,
            key_hint,
        );
    }
    project_aa_block(
        models,
        "unavailable",
        None,
        Value::Null,
        &[],
        key_source,
        key_hint,
    )
}

#[inline(never)]
pub(crate) fn handle<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    path: &'a str,
    headers: &'a HeaderMap,
    body: &'a [u8],
    principal: Option<&'a AuthContext>,
    request_id: &'a str,
) -> crate::routes::DispatchFuture<'a> {
    Box::pin(handle_inner(
        routes, method, path, headers, body, principal, request_id,
    ))
}

async fn handle_inner(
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
            let Some((effective_key, key_source, key_hint)) =
                resolve_owner_aa_key(routes, owner_user_id, &tenant_id).await
            else {
                return Some(v4_conditional_read_response(
                    method,
                    headers,
                    &json!({ "aa": aa_no_key_block() }),
                    request_id,
                ));
            };
            let (doc, _) = load_owner_routing(routes, owner_user_id, &tenant_id).await;
            let models = doc_models(&doc);
            let block = read_aa_cached_block(routes, &models, key_source, &key_hint);
            if *method == Method::GET
                && matches!(
                    block.get("status").and_then(Value::as_str),
                    Some("stale" | "unavailable")
                )
            {
                maybe_spawn_background_aa_refresh(routes, owner_user_id, effective_key);
            }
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
            let Some((effective_key, key_source, key_hint)) =
                resolve_owner_aa_key(routes, owner_user_id, &tenant_id).await
            else {
                return Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({ "aa": aa_no_key_block() }),
                    request_id,
                ));
            };
            let (doc, _) = load_owner_routing(routes, owner_user_id, &tenant_id).await;
            let models = doc_models(&doc);
            let block =
                refresh_aa_block_live(routes, &models, &effective_key, key_source, &key_hint).await;
            if block.get("status").and_then(Value::as_str) == Some("ok") {
                routes.notify_model_routing_changed(owner_user_id);
            }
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
                    let (doc, _) =
                        load_owner_routing(routes, owner_user_id, &tenant_id_str(principal)).await;
                    let models = doc_models(&doc);
                    let h = secret_hint(&env_key);
                    read_aa_cached_block(routes, &models, "env", &h)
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
            put_payload.insert("tenant_id".to_owned(), Value::String(tenant_id.clone()));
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
            let (doc, _) = load_owner_routing(routes, owner_user_id, &tenant_id).await;
            let models = doc_models(&doc);
            let block = refresh_aa_block_live(routes, &models, normalized, "settings", &hint).await;
            if block.get("status").and_then(Value::as_str) == Some("ok") {
                routes.notify_model_routing_changed(owner_user_id);
            }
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
            if *method == Method::GET
                && matches!(
                    block.get("status").and_then(Value::as_str),
                    Some("stale" | "unavailable")
                )
            {
                maybe_spawn_background_openrouter_refresh(routes, owner_user_id);
            }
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

/// Scheduled daily model-intelligence refresh invoked by the native
/// scheduler's `model_intelligence_daily` runner (`30 8 * * *`):
/// 1. Refreshes OpenRouter pricing live when the bounded 24-hour disk cache is
///    missing or stale, then CAS-fills missing USD list pricing on unpriced
///    non-official-covered models.
/// 2. Refreshes Artificial Analysis scores live when an owner AA API key is
///    configured and the bounded 24-hour disk cache is missing or stale (or
///    when daily catalog discovery found newly listed models).
/// 3. Fails soft on external network errors while preserving last-good caches.
pub(crate) async fn run_scheduled_model_intelligence_refresh(
    routes: &NativeRoutes,
    owner_user_id: i64,
) -> Value {
    #[cfg(test)]
    {
        return run_scheduled_model_intelligence_refresh_with_urls(
            routes,
            owner_user_id,
            None,
            None,
            false,
        )
        .await;
    }
    #[cfg(not(test))]
    {
        let mut force_aa = false;
        if crate::routes::model_catalog_sync::is_owner_auto_discovery_enabled(
            &routes.config_dir(),
            owner_user_id,
            "",
        ) {
            let disc = crate::routes::model_catalog_sync::run_full_owner_auto_discovery(
                routes,
                owner_user_id,
                "",
                false,
                tofu_model_routing::auto_discovery::ReconcileScope::Targeted,
                None,
            )
            .await;
            if disc.discovered_models > 0 {
                force_aa = true;
            }
        }
        run_scheduled_model_intelligence_refresh_with_urls(
            routes,
            owner_user_id,
            Some(OPENROUTER_MODELS_URL),
            Some(AA_MODELS_URL),
            force_aa,
        )
        .await
    }
}

async fn run_scheduled_model_intelligence_refresh_with_urls(
    routes: &NativeRoutes,
    owner_user_id: i64,
    openrouter_url: Option<&str>,
    aa_url: Option<&str>,
    force_aa: bool,
) -> Value {
    let tenant_id = String::new();
    let data_dir = routes.data_dir();

    if let Some(url) = openrouter_url {
        if !is_openrouter_cache_fresh(&data_dir) {
            if let Err(err) =
                refresh_openrouter_cache_from_url(routes, owner_user_id, url, false).await
            {
                eprintln!("[model-intelligence] scheduled OpenRouter refresh failed: {err}");
            }
        }
    }

    let (mut doc, mut revision) = load_owner_routing(routes, owner_user_id, &tenant_id).await;
    let models = doc_models(&doc);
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

    let mut aa_refreshed = false;
    let aa_block = if let Some((effective_key, key_source, key_hint)) =
        resolve_owner_aa_key(routes, owner_user_id, &tenant_id).await
    {
        if let Some(url) = aa_url {
            if force_aa || !is_aa_cache_fresh(&data_dir) {
                match refresh_aa_cache_from_url(
                    routes,
                    owner_user_id,
                    &effective_key,
                    url,
                    force_aa,
                )
                .await
                {
                    Ok(updated) => aa_refreshed = updated,
                    Err(err) => {
                        eprintln!("[model-intelligence] scheduled AA refresh failed: {err}");
                    }
                }
            }
        }
        read_aa_cached_block(routes, &models, key_source, &key_hint)
    } else {
        aa_no_key_block()
    };

    json!({
        "models_checked": models.len(),
        "openrouter_status": openrouter_block.get("status").and_then(Value::as_str).unwrap_or("unavailable"),
        "pricing_applied": applied,
        "aa_status": aa_block.get("status").and_then(Value::as_str).unwrap_or("no_key"),
        "aa_refreshed": aa_refreshed,
        "revision": revision,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn blended_price_uses_aa_7_2_1_cache_hit_weights() {
        let priced = json!({"input": 8.0, "output": 40.0, "cache_read": 0.4})
            .as_object()
            .unwrap()
            .clone();
        assert!((blended_price(&priced).unwrap() - 5.88).abs() < 1e-9);
        let uncached = json!({"input": 2.0, "output": 10.0})
            .as_object()
            .unwrap()
            .clone();
        assert!((blended_price(&uncached).unwrap() - 2.8).abs() < 1e-9);
    }

    #[test]
    fn aa_parse_page_and_project_scores_speeds_and_creator_aliases() {
        let page1 = json!({
            "intelligence_index_version": 5,
            "pagination": { "page": 1, "has_more": true },
            "data": [
                {
                    "name": "Grok 4.1 Fast (Reasoning)",
                    "slug": "grok-4-1-fast-reasoning",
                    "model_creator": { "name": "SpaceX AI" },
                    "evaluations": {
                        "artificial_analysis_intelligence_index": 71.5,
                        "artificial_analysis_coding_index": 64.0,
                        "artificial_analysis_agentic_index": 58.2,
                        "artificial_analysis_math_index": 82.0
                    },
                    "performance_v3": {
                        "mean_output_tokens_per_second": 180.0,
                        "mean_time_to_first_token_seconds": 0.42,
                        "mean_time_to_first_answer_token_seconds": 1.15
                    }
                },
                {
                    "name": "Ling-1T",
                    "slug": "ling-1t",
                    "model_creator": { "name": "InclusionAI" },
                    "evaluations": {
                        "artificial_analysis_intelligence_index": 66.0,
                        "artificial_analysis_coding_index": null,
                        "artificial_analysis_agentic_index": null,
                        "artificial_analysis_math_index": null
                    },
                    "performance_v3": {
                        "mean_output_tokens_per_second": 60.0,
                        "mean_time_to_first_token_seconds": 0.90,
                        "mean_time_to_first_answer_token_seconds": 1.80
                    }
                }
            ]
        });

        let (rows, ver, next) = parse_aa_page(&page1, 1).expect("parse page 1");
        assert_eq!(ver, json!(5));
        assert_eq!(next, Some(2));
        assert_eq!(rows.len(), 2);

        let catalog_models = vec![
            json!({
                "creator_id": "xai",
                "model_id": "grok-4.1-fast-reasoning",
                "display_name": "Grok 4.1 Fast (Reasoning)"
            }),
            json!({
                "creator_id": "bailing",
                "model_id": "Ling-1T",
                "display_name": "Ling-1T"
            }),
            json!({
                "creator_id": "meta",
                "model_id": "Ling-1T",
                "display_name": "Ling-1T"
            }),
        ];

        let block = project_aa_block(
            &catalog_models,
            "ok",
            Some(1_797_000_000.0),
            ver,
            &rows,
            "settings",
            "aa_v***test",
        );
        assert_eq!(block["status"], json!("ok"));
        assert_eq!(block["index_version"], json!(5));
        assert_eq!(
            block["scores"]["xai::grok-4.1-fast-reasoning"]["intelligence"],
            json!(71.5)
        );
        assert_eq!(
            block["scores"]["bailing::Ling-1T"]["intelligence"],
            json!(66.0)
        );
        assert!(block["scores"].get("meta::Ling-1T").is_none());
        assert_eq!(
            block["speeds"]["xai::grok-4.1-fast-reasoning"]["fast"],
            json!(true)
        );
        assert_eq!(block["speeds"]["bailing::Ling-1T"]["fast"], json!(false));
        assert_eq!(
            block["speed_reference"],
            json!({
                "median_output_tokens_per_second": 120.0,
                "measured_models": 2,
            })
        );
    }

    #[test]
    fn aa_projects_reasoning_depth_variants_official_pricing_and_cost_per_task() {
        let page = json!({
            "intelligence_index_version": 5.1,
            "pagination": { "page": 1, "has_more": false },
            "data": [
                {
                    "name": "GPT-6.3 Astra (Low)",
                    "slug": "gpt-6-3-astra-low",
                    "model_creator": { "name": "OpenAI" },
                    "evaluations": { "artificial_analysis_intelligence_index": 43.0 },
                    "artificial_analysis_intelligence_index_cost": {
                        "total_cost": 1200.0,
                        "cost_per_task": { "total_cost": 1.43 }
                    },
                    "pricing": {
                        "price_1m_input_tokens": 8.0,
                        "price_1m_output_tokens": 40.0,
                        "price_1m_cache_hit_tokens": 0.4,
                        "price_1m_cache_write_tokens": null
                    }
                },
                {
                    "name": "GPT-6.3 Astra (High)",
                    "slug": "gpt-6-3-astra-high",
                    "model_creator": { "name": "OpenAI" },
                    "evaluations": { "artificial_analysis_intelligence_index": 61.0 },
                    "pricing": {
                        "price_1m_input_tokens": 8.0,
                        "price_1m_output_tokens": 40.0,
                        "price_1m_cache_hit_tokens": 0.4
                    }
                },
                {
                    "name": "GPT-6.3 Astra (Max)",
                    "slug": "gpt-6-3-astra",
                    "model_creator": { "name": "OpenAI" },
                    "evaluations": {
                        "artificial_analysis_intelligence_index": 64.0,
                        "artificial_analysis_coding_index": 60.0,
                        "artificial_analysis_agentic_index": 55.0,
                        "artificial_analysis_math_index": 80.0
                    },
                    "artificial_analysis_intelligence_index_cost": {
                        "total_cost": 3500.0,
                        "cost_per_task": { "total_cost": 8.06 }
                    },
                    "pricing": {
                        "price_1m_input_tokens": 8.0,
                        "price_1m_output_tokens": 40.0,
                        "price_1m_cache_hit_tokens": 0.4,
                        "price_1m_cache_write_tokens": 10.0
                    }
                },
                {
                    "name": "GPT-6 Astra (Max)",
                    "slug": "gpt-6-astra",
                    "model_creator": { "name": "OpenAI" },
                    "evaluations": { "artificial_analysis_intelligence_index": 57.0 }
                },
                {
                    "name": "Kimi K3 (Max)",
                    "slug": "kimi-k3",
                    "model_creator": { "name": "Moonshot" },
                    "evaluations": { "artificial_analysis_intelligence_index": null }
                },
                {
                    "name": "Kimi K3 (Low)",
                    "slug": "kimi-k3-low",
                    "model_creator": { "name": "Moonshot" },
                    "evaluations": { "artificial_analysis_intelligence_index": 17.0 }
                }
            ]
        });
        let (rows, ver, next) = parse_aa_page(&page, 1).expect("parse page");
        assert_eq!(ver, json!(5.1));
        assert_eq!(next, None);
        let catalog = vec![
            json!({
                "creator_id": "openai",
                "model_id": "gpt-6.3-astra",
                "display_name": "GPT-6.3 Astra"
            }),
            json!({
                "creator_id": "moonshot",
                "model_id": "kimi-k3",
                "display_name": "Kimi K3"
            }),
        ];
        let block = project_aa_block(
            &catalog,
            "ok",
            Some(1_797_000_000.0),
            ver,
            &rows,
            "settings",
            "aa_v***test",
        );
        let score = &block["scores"]["openai::gpt-6.3-astra"];
        assert_eq!(score["intelligence"], json!(64.0));
        assert_eq!(score["effort"], json!("max"));
        assert_eq!(
            score["pricing"],
            json!({"input": 8.0, "output": 40.0, "cache_read": 0.4, "cache_write": 10.0})
        );
        assert_eq!(score["cost_per_task"], json!(8.06));
        assert_eq!(score["total_cost"], json!(3500.0));
        let variants = score["variants"].as_array().expect("variants");
        let summary: Vec<(&str, &str, f64)> = variants
            .iter()
            .map(|variant| {
                (
                    variant["effort"].as_str().unwrap(),
                    variant["aa_slug"].as_str().unwrap(),
                    variant["intelligence"].as_f64().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                ("low", "gpt-6-3-astra-low", 43.0),
                ("high", "gpt-6-3-astra-high", 61.0),
                ("max", "gpt-6-3-astra", 64.0),
            ]
        );
        assert_eq!(variants[0]["cost_per_task"], json!(1.43));
        assert_eq!(variants[0]["total_cost"], json!(1200.0));
        let variant_only = &block["scores"]["moonshot::kimi-k3"];
        assert!(variant_only["intelligence"].is_null());
        let fallback_variants = variant_only["variants"]
            .as_array()
            .expect("variant-only ladder");
        assert_eq!(fallback_variants.len(), 1);
        assert_eq!(fallback_variants[0]["effort"], json!("low"));
        assert_eq!(fallback_variants[0]["intelligence"], json!(17.0));
    }

    #[test]
    fn aa_disk_cache_roundtrip_strips_internal_keys_and_rehydrates() {
        let dir = tempfile::tempdir().expect("tempdir");
        let page = json!({
            "intelligence_index_version": 5,
            "pagination": { "page": 1, "has_more": false },
            "data": [{
                "name": "GPT-5.2",
                "slug": "gpt-5-2",
                "model_creator": { "name": "OpenAI" },
                "evaluations": {
                    "artificial_analysis_intelligence_index": 78.4
                },
                "performance_v3": {
                    "mean_output_tokens_per_second": 110.5
                }
            }]
        });
        let (rows, ver, next) = parse_aa_page(&page, 1).expect("parse");
        assert_eq!(next, None);
        write_aa_disk_cache(dir.path(), 1_797_000_123.0, &ver, &rows);

        let raw_text =
            std::fs::read_to_string(dir.path().join("aa_index").join("models.json")).expect("read");
        assert!(!raw_text.contains("\"_keys\""));
        assert!(!raw_text.contains("\"_creator_keys\""));

        let (fetched_at, cached_ver, cached_rows) =
            read_aa_disk_cache(dir.path()).expect("read disk cache");
        assert_eq!(fetched_at, 1_797_000_123.0);
        assert_eq!(cached_ver, json!(5));
        let catalog = vec![json!({
            "creator_id": "openai",
            "model_id": "gpt-5.2",
            "display_name": "GPT-5.2"
        })];
        let block = project_aa_block(
            &catalog,
            "stale",
            Some(fetched_at),
            cached_ver,
            &cached_rows,
            "settings",
            "aa_v***test",
        );
        assert_eq!(
            block["scores"]["openai::gpt-5.2"]["intelligence"],
            json!(78.4)
        );
        assert_eq!(
            block["speeds"]["openai::gpt-5.2"]["output_tokens_per_second"],
            json!(110.5)
        );
    }

    #[tokio::test]
    async fn aa_paginated_http_fetch_collects_all_pages() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut sock, _) = listener.accept().await.expect("accept");
                let mut buf = [0u8; 2048];
                let n = sock.read(&mut buf).await.expect("read");
                let req = String::from_utf8_lossy(&buf[..n]);
                let body = if req.contains("page=2") {
                    json!({
                        "intelligence_index_version": 5,
                        "pagination": { "page": 2, "has_more": false },
                        "data": [{
                            "name": "Model B",
                            "slug": "model-b",
                            "model_creator": { "name": "OpenAI" },
                            "evaluations": { "artificial_analysis_intelligence_index": 72.0 },
                            "performance_v3": { "mean_output_tokens_per_second": 95.0 }
                        }]
                    })
                    .to_string()
                } else {
                    json!({
                        "intelligence_index_version": 5,
                        "pagination": { "page": 1, "has_more": true },
                        "data": [{
                            "name": "Model A",
                            "slug": "model-a",
                            "model_creator": { "name": "Anthropic" },
                            "evaluations": { "artificial_analysis_intelligence_index": 80.0 },
                            "performance_v3": { "mean_output_tokens_per_second": 85.0 }
                        }]
                    })
                    .to_string()
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                sock.write_all(resp.as_bytes()).await.expect("write");
            }
        });

        let url = format!("http://{addr}/api/v2/language/models/free");
        let (ver, rows) = fetch_aa_dataset_from_base_url(&url, "aa_test_key")
            .await
            .expect("paginated fetch");
        server.await.expect("server");
        assert_eq!(ver, json!(5));
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["aa_slug"], json!("model-a"));
        assert_eq!(rows[1]["aa_slug"], json!("model-b"));
    }

    struct StubStore;
    impl crate::routes::ApiStoragePort for StubStore {
        fn query(
            &self,
            _op: &str,
            _payload: &Map<String, Value>,
        ) -> Result<Value, crate::routes::RouteStorageError> {
            Ok(Value::Null)
        }
        fn command(
            &self,
            _op: &str,
            _payload: &Map<String, Value>,
            _cid: Option<&str>,
        ) -> Result<Value, crate::routes::RouteStorageError> {
            Ok(Value::Null)
        }
    }

    fn padded_json(prefix: &str, suffix: &str, total_len: usize) -> String {
        let pad = "a".repeat(total_len - prefix.len() - suffix.len());
        format!("{prefix}{pad}{suffix}")
    }

    #[cfg(unix)]
    fn make_fifo(path: &Path) {
        let status = std::process::Command::new("mkfifo")
            .arg(path)
            .status()
            .expect("run mkfifo");
        assert!(status.success(), "mkfifo failed");
    }

    #[cfg(unix)]
    fn run_sync_without_blocking<T: Send + 'static>(
        fifo: &Path,
        label: &str,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        match rx.recv_timeout(std::time::Duration::from_secs(2)) {
            Ok(val) => {
                let _ = handle.join();
                val
            }
            Err(_) => {
                let _ = rustix::fs::open(
                    fifo,
                    rustix::fs::OFlags::WRONLY
                        | rustix::fs::OFlags::NONBLOCK
                        | rustix::fs::OFlags::CLOEXEC,
                    rustix::fs::Mode::empty(),
                );
                let _ = handle.join();
                panic!("{label} blocked on FIFO");
            }
        }
    }

    #[test]
    fn bounded_nofollow_model_intelligence_reads_and_16mib_cache_ceiling() {
        const EXPECTED_CACHE_LIMIT: usize = 16 * 1024 * 1024;
        let between_2_and_16_mib = crate::MAX_NATIVE_JSON_BODY_BYTES + 4096;
        let tmp = tempfile::tempdir().unwrap();

        let make_routes = |data_dir: &Path, mode: AuthMode| {
            NativeRoutes::with_store(std::sync::Arc::new(StubStore))
                .with_data_dir(data_dir.to_path_buf())
                .with_auth_mode_provider(std::sync::Arc::new(move || {
                    crate::auth_mode::AuthModeState {
                        mode,
                        since: 0.0,
                        set_by: "test".to_owned(),
                        source: "test",
                    }
                }))
        };

        // Missing files return empty/None.
        let empty = tmp.path().join("empty");
        assert_eq!(read_legacy_aa_key(&make_routes(&empty, AuthMode::Open)), "");
        assert!(read_openrouter_disk_cache(&empty).is_none());
        assert!(read_aa_disk_cache(&empty).is_none());

        // Normal regular files load cleanly (and MultiUser skips legacy server_config key).
        let ok_data = tmp.path().join("ok");
        std::fs::create_dir_all(ok_data.join("config")).unwrap();
        std::fs::create_dir_all(ok_data.join("openrouter")).unwrap();
        std::fs::create_dir_all(ok_data.join("aa_index")).unwrap();
        let sc_ok = ok_data.join("config").join("server_config.json");
        let or_ok = ok_data.join("openrouter").join("models.json");
        let aa_ok = ok_data.join("aa_index").join("models.json");
        std::fs::write(&sc_ok, r#"{"aa_api_key":"aa-secret"}"#).unwrap();
        std::fs::write(&or_ok, r#"{"fetched_at":1.0,"models":[{"or_id":"a/b"}]}"#).unwrap();
        std::fs::write(
            &aa_ok,
            format!(
                r#"{{"schema":{AA_CACHE_SCHEMA},"fetched_at":1.0,"index_version":5,"models":[]}}"#
            ),
        )
        .unwrap();
        assert_eq!(
            read_legacy_aa_key(&make_routes(&ok_data, AuthMode::Open)),
            "aa-secret"
        );
        assert_eq!(
            read_legacy_aa_key(&make_routes(&ok_data, AuthMode::MultiUser)),
            ""
        );
        assert!(read_openrouter_disk_cache(&ok_data).is_some());
        assert!(read_aa_disk_cache(&ok_data).is_some());

        // Cache JSON in (2 MiB, 16 MiB] is accepted (must NOT clamp to 2 MiB).
        let mid_data = tmp.path().join("mid");
        std::fs::create_dir_all(mid_data.join("openrouter")).unwrap();
        std::fs::create_dir_all(mid_data.join("aa_index")).unwrap();
        std::fs::write(
            mid_data.join("openrouter").join("models.json"),
            padded_json(
                r#"{"fetched_at":2.0,"models":[{"or_id":"a/b"}],"pad":""#,
                r#""}"#,
                between_2_and_16_mib,
            ),
        )
        .unwrap();
        std::fs::write(
            mid_data.join("aa_index").join("models.json"),
            padded_json(
                &format!(
                    r#"{{"schema":{AA_CACHE_SCHEMA},"fetched_at":2.0,"index_version":5,"models":[],"pad":""#
                ),
                r#""}"#,
                between_2_and_16_mib,
            ),
        )
        .unwrap();
        assert!(
            read_openrouter_disk_cache(&mid_data).is_some(),
            "openrouter cache > 2 MiB and <= 16 MiB must be accepted"
        );
        assert!(
            read_aa_disk_cache(&mid_data).is_some(),
            "aa cache > 2 MiB and <= 16 MiB must be accepted"
        );

        // Oversized server_config (> 2 MiB) and caches (> 16 MiB) are rejected.
        let big_data = tmp.path().join("big");
        std::fs::create_dir_all(big_data.join("config")).unwrap();
        std::fs::create_dir_all(big_data.join("openrouter")).unwrap();
        std::fs::create_dir_all(big_data.join("aa_index")).unwrap();
        std::fs::write(
            big_data.join("config").join("server_config.json"),
            padded_json(
                r#"{"aa_api_key":"aa-secret","pad":""#,
                r#""}"#,
                crate::MAX_NATIVE_JSON_BODY_BYTES + 1,
            ),
        )
        .unwrap();
        std::fs::write(
            big_data.join("openrouter").join("models.json"),
            padded_json(
                r#"{"fetched_at":3.0,"models":[{"or_id":"a/b"}],"pad":""#,
                r#""}"#,
                EXPECTED_CACHE_LIMIT + 1,
            ),
        )
        .unwrap();
        std::fs::write(
            big_data.join("aa_index").join("models.json"),
            padded_json(
                &format!(
                    r#"{{"schema":{AA_CACHE_SCHEMA},"fetched_at":3.0,"index_version":5,"models":[],"pad":""#
                ),
                r#""}"#,
                EXPECTED_CACHE_LIMIT + 1,
            ),
        )
        .unwrap();
        assert_eq!(
            read_legacy_aa_key(&make_routes(&big_data, AuthMode::Open)),
            ""
        );
        assert!(read_openrouter_disk_cache(&big_data).is_none());
        assert!(read_aa_disk_cache(&big_data).is_none());

        #[cfg(unix)]
        {
            let link_data = tmp.path().join("link");
            std::fs::create_dir_all(link_data.join("config")).unwrap();
            std::fs::create_dir_all(link_data.join("openrouter")).unwrap();
            std::fs::create_dir_all(link_data.join("aa_index")).unwrap();
            std::os::unix::fs::symlink(&sc_ok, link_data.join("config").join("server_config.json"))
                .unwrap();
            std::os::unix::fs::symlink(&or_ok, link_data.join("openrouter").join("models.json"))
                .unwrap();
            std::os::unix::fs::symlink(&aa_ok, link_data.join("aa_index").join("models.json"))
                .unwrap();
            assert_eq!(
                read_legacy_aa_key(&make_routes(&link_data, AuthMode::Open)),
                ""
            );
            assert!(read_openrouter_disk_cache(&link_data).is_none());
            assert!(read_aa_disk_cache(&link_data).is_none());

            let fifo_data = tmp.path().join("fifo");
            std::fs::create_dir_all(fifo_data.join("config")).unwrap();
            std::fs::create_dir_all(fifo_data.join("openrouter")).unwrap();
            std::fs::create_dir_all(fifo_data.join("aa_index")).unwrap();
            let sc_fifo = fifo_data.join("config").join("server_config.json");
            let or_fifo = fifo_data.join("openrouter").join("models.json");
            let aa_fifo = fifo_data.join("aa_index").join("models.json");
            make_fifo(&sc_fifo);
            make_fifo(&or_fifo);
            make_fifo(&aa_fifo);

            let routes_bg = make_routes(&fifo_data, AuthMode::Open);
            assert_eq!(
                run_sync_without_blocking(&sc_fifo, "read_legacy_aa_key", move || {
                    read_legacy_aa_key(&routes_bg)
                }),
                ""
            );
            let d1 = fifo_data.clone();
            assert!(
                run_sync_without_blocking(&or_fifo, "read_openrouter_disk_cache", move || {
                    read_openrouter_disk_cache(&d1)
                },)
                .is_none()
            );
            let d2 = fifo_data.clone();
            assert!(
                run_sync_without_blocking(&aa_fifo, "read_aa_disk_cache", move || {
                    read_aa_disk_cache(&d2)
                })
                .is_none()
            );
        }
    }

    #[test]
    fn aa_projection_matches_effort_only_dated_models_creator_prefixes_helium_and_kimi() {
        let page = json!({
            "intelligence_index_version": 5.1,
            "pagination": { "page": 1, "has_more": false },
            "data": [
                {
                    "name": "DeepSeek V4.1 Flash 1214 (Max)",
                    "slug": "deepseek-v4-1-flash",
                    "model_creator": { "name": "DeepSeek" },
                    "evaluations": { "artificial_analysis_intelligence_index": 38.0 }
                },
                {
                    "name": "DeepSeek V4.1 Flash 1214 (High)",
                    "slug": "deepseek-v4-1-flash-1214-high",
                    "model_creator": { "name": "DeepSeek" },
                    "evaluations": { "artificial_analysis_intelligence_index": 36.0 }
                },
                {
                    "name": "Tencent Hy4 Flash",
                    "slug": "tencent-hy4-flash",
                    "model_creator": { "name": "Tencent" },
                    "evaluations": { "artificial_analysis_intelligence_index": 22.0 }
                },
                {
                    "name": "Gemini Helium (Xhigh)",
                    "slug": "gemini-helium",
                    "model_creator": { "name": "Google" },
                    "evaluations": { "artificial_analysis_intelligence_index": 55.0 }
                },
                {
                    "name": "Gemini Helium (High)",
                    "slug": "gemini-helium-high",
                    "model_creator": { "name": "Google" },
                    "evaluations": { "artificial_analysis_intelligence_index": 50.0 }
                },
                {
                    "name": "Kimi K3.2 Flash (Max)",
                    "slug": "kimi-k3-2-flash",
                    "model_creator": { "name": "Kimi" },
                    "evaluations": { "artificial_analysis_intelligence_index": 43.0 }
                }
            ]
        });
        let (rows, ver, _) = parse_aa_page(&page, 1).expect("parse page");
        let catalog = vec![
            json!({
                "creator_id": "deepseek",
                "model_id": "deepseek-v4.1-flash-1214",
                "display_name": "DeepSeek V4.1 Flash 1214"
            }),
            json!({
                "creator_id": "tencent",
                "model_id": "hy4-flash",
                "display_name": "Hy4 flash"
            }),
            json!({
                "creator_id": "google",
                "model_id": "gemini-helium",
                "display_name": "Gemini Helium"
            }),
            json!({
                "creator_id": "moonshot",
                "model_id": "kimi-k3.2-flash",
                "display_name": "Kimi K3.2 Flash"
            }),
        ];
        let block = project_aa_block(
            &catalog,
            "ok",
            Some(1_798_046_000.0),
            ver,
            &rows,
            "settings",
            "aa_v***test",
        );
        assert_eq!(
            block["scores"]["deepseek::deepseek-v4.1-flash-1214"]["intelligence"],
            json!(38.0)
        );
        assert_eq!(
            block["scores"]["deepseek::deepseek-v4.1-flash-1214"]["variants"]
                .as_array()
                .map(Vec::len),
            Some(2)
        );
        assert_eq!(
            block["scores"]["tencent::hy4-flash"]["intelligence"],
            json!(22.0)
        );
        assert_eq!(
            block["scores"]["google::gemini-helium"]["intelligence"],
            json!(55.0)
        );
        assert_eq!(
            block["scores"]["moonshot::kimi-k3.2-flash"]["intelligence"],
            json!(43.0)
        );
    }

    #[tokio::test]
    async fn scheduled_refresh_refetches_stale_openrouter_and_aa_caches_and_preserves_cache_on_empty_payload(
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join("config")).unwrap();
        std::fs::write(
            dir.path().join("config").join("server_config.json"),
            r#"{"aa_api_key":"aa_live_test_key"}"#,
        )
        .unwrap();

        // Seed stale caches (7 days old) that lack gemini-helium and kimi-k3.2-flash.
        let stale_ts = now_seconds() - (7.0 * 86_400.0);
        write_aa_disk_cache(
            dir.path(),
            stale_ts,
            &json!(5),
            &[json!({
                "aa_name": "Old Model",
                "aa_slug": "old-model",
                "aa_creator": "OpenAI",
                "intelligence": 10.0
            })],
        );
        write_openrouter_disk_cache(
            dir.path(),
            stale_ts,
            &[json!({
                "or_id": "acme/old-model",
                "or_author": "acme",
                "or_slug": "old-model",
                "input": 1.0,
                "output": 2.0,
                "cache_read": null,
                "positive": true
            })],
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            for _ in 0..3 {
                let (mut sock, _) = listener.accept().await.expect("accept");
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.expect("read");
                let req = String::from_utf8_lossy(&buf[..n]);
                let body = if req.contains("/openrouter") {
                    json!({
                        "data": [{
                            "id": "moonshot/kimi-k3.2-flash",
                            "pricing": { "prompt": "0.0000003", "completion": "0.0000012" }
                        }]
                    })
                    .to_string()
                } else if req.contains("/aa-empty") {
                    json!({
                        "intelligence_index_version": 5.1,
                        "pagination": { "page": 1, "has_more": false },
                        "data": []
                    })
                    .to_string()
                } else {
                    json!({
                        "intelligence_index_version": 5.1,
                        "pagination": { "page": 1, "has_more": false },
                        "data": [
                            {
                                "name": "Gemini Helium (Xhigh)",
                                "slug": "gemini-helium",
                                "model_creator": { "name": "Google" },
                                "evaluations": { "artificial_analysis_intelligence_index": 55.0 }
                            },
                            {
                                "name": "Kimi K3.2 Flash (Max)",
                                "slug": "kimi-k3-2-flash",
                                "model_creator": { "name": "Kimi" },
                                "evaluations": { "artificial_analysis_intelligence_index": 43.0 }
                            }
                        ]
                    })
                    .to_string()
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                sock.write_all(resp.as_bytes()).await.expect("write");
            }
        });

        let routes = NativeRoutes::with_store(std::sync::Arc::new(StubStore))
            .with_data_dir(dir.path().to_path_buf())
            .with_auth_mode_provider(std::sync::Arc::new(|| crate::auth_mode::AuthModeState {
                mode: AuthMode::Open,
                since: 0.0,
                set_by: "test".to_owned(),
                source: "test",
            }));

        let or_url = format!("http://{addr}/openrouter");
        let aa_url = format!("http://{addr}/aa");
        let receipt = run_scheduled_model_intelligence_refresh_with_urls(
            &routes,
            1,
            Some(&or_url),
            Some(&aa_url),
            false,
        )
        .await;
        assert_eq!(receipt["openrouter_status"], json!("ok"));
        assert_eq!(receipt["aa_status"], json!("ok"));
        assert_eq!(receipt["aa_refreshed"], json!(true));

        let (_, idx_ver, cached_rows) = read_aa_disk_cache(dir.path()).expect("fresh AA cache");
        assert_eq!(idx_ver, json!(5.1));
        assert_eq!(cached_rows.len(), 2);

        // An empty upstream AA response must fail closed and preserve the existing
        // 2-row cache rather than overwriting it with zero models.
        let aa_empty_url = format!("http://{addr}/aa-empty");
        let empty_err =
            refresh_aa_cache_from_url(&routes, 1, "aa_live_test_key", &aa_empty_url, true)
                .await
                .expect_err("empty AA dataset must be rejected");
        assert!(empty_err.contains("empty"));
        let (_, _, preserved_rows) = read_aa_disk_cache(dir.path()).expect("preserved AA cache");
        assert_eq!(preserved_rows.len(), 2);

        server.await.expect("mock server");
    }
}
