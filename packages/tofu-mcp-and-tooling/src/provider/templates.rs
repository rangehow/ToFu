//! Provider template recipes validation, public catalog feed projection/merging,
//! and subscription catalog row projection.

use std::collections::{HashMap, HashSet};

use chrono::NaiveDate;
use indexmap::IndexMap;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use url::Url;

use crate::error::{RpcError, RpcResult};
use crate::model_info::taxonomy_and_facts::declares_chat_supply;

const RECIPE_VERSION: &str = "tofu.provider-offering-recipe/v1";
const MAX_TEMPLATE_OFFERINGS: usize = 1024;
const MAX_SOURCE_ROWS: usize = 4096;
const MAX_FEED_ROWS_PER_TEMPLATE: usize = 256;
const MAX_STALE_SECONDS: f64 = 7.0 * 86400.0;
const CACHE_VERSION: i64 = 2;

fn timestamp_val(v: Option<&Value>) -> f64 {
    let Some(val) = v else {
        return 0.0;
    };
    if val.is_boolean() {
        return 0.0;
    }
    let parsed = val
        .as_f64()
        .or_else(|| val.as_str().and_then(|s| s.trim().parse::<f64>().ok()));
    match parsed {
        Some(f) if f.is_finite() && f > 0.0 => f,
        _ => 0.0,
    }
}

fn amount_val(v: Option<&Value>) -> Option<f64> {
    let val = v?;
    if val.is_boolean() {
        return None;
    }
    let parsed = val
        .as_f64()
        .or_else(|| val.as_str().and_then(|s| s.trim().parse::<f64>().ok()))?;
    if parsed.is_finite() && parsed >= 0.0 {
        Some(parsed)
    } else {
        None
    }
}

fn round6(v: f64) -> f64 {
    (v * 1_000_000.0).round() / 1_000_000.0
}

fn valid_https_no_userinfo(url: &str, max_len: Option<usize>) -> bool {
    if let Some(m) = max_len {
        if url.chars().count() > m {
            return false;
        }
    }
    let Ok(parsed) = Url::parse(url) else {
        return false;
    };
    parsed.scheme() == "https"
        && parsed.host_str().is_some()
        && parsed.username().is_empty()
        && parsed.password().is_none()
}

pub fn op_validate_template_shell(payload: &Value) -> RpcResult<Value> {
    let err = |msg: String| RpcError::custom("ProviderTemplateRecipeError", msg);
    let raw = payload.get("raw").unwrap_or(&Value::Null);
    let allow_legacy = payload
        .get("allow_legacy")
        .and_then(Value::as_bool)
        .unwrap_or(true);

    let Some(obj) = raw.as_object() else {
        return Err(err("provider template must be an object".to_owned()));
    };
    let key = obj
        .get("key")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if key.is_empty() {
        return Err(err("provider template key is required".to_owned()));
    }
    if let Some(v) = obj.get("recipe_version").filter(|v| !v.is_null()) {
        if v.as_str() != Some(RECIPE_VERSION) {
            return Err(err(format!("recipe_version must be '{RECIPE_VERSION}'")));
        }
    }
    let category = match obj.get("category") {
        None => "relay",
        Some(v) => v.as_str().unwrap_or(""),
    };
    if !matches!(category, "official" | "relay" | "local" | "subscription") {
        return Err(err(
            "category must be official, relay, local, or subscription".to_owned(),
        ));
    }
    let plan = obj.get("subscription").filter(|v| !v.is_null());
    if category == "subscription" || plan.is_some() {
        let valid_plan = category == "subscription"
            && plan
                .and_then(Value::as_object)
                .map(|p| {
                    p.len() == 1
                        && p.get("key_console_url")
                            .and_then(Value::as_str)
                            .map(|u| valid_https_no_userinfo(u, Some(2048)))
                            .unwrap_or(false)
                })
                .unwrap_or(false);
        if !valid_plan {
            return Err(err(
                "a subscription template requires subscription.key_console_url (an HTTPS URL) and nothing else".to_owned(),
            ));
        }
    }
    let catalog_mode = match obj.get("catalog_mode") {
        None => "curated",
        Some(v) => v.as_str().unwrap_or(""),
    };
    if !matches!(catalog_mode, "curated" | "discovery") {
        return Err(err("catalog_mode must be curated or discovery".to_owned()));
    }
    if let Some(source) = obj.get("catalog_source").filter(|v| !v.is_null()) {
        let Some(sobj) = source.as_object() else {
            return Err(err("catalog_source requires url and checked_at".to_owned()));
        };
        if sobj.len() != 2 || !sobj.contains_key("url") || !sobj.contains_key("checked_at") {
            return Err(err("catalog_source requires url and checked_at".to_owned()));
        }
        let url_ok = sobj
            .get("url")
            .and_then(Value::as_str)
            .map(|u| valid_https_no_userinfo(u, Some(2048)))
            .unwrap_or(false);
        let date_ok = sobj
            .get("checked_at")
            .and_then(Value::as_str)
            .filter(|s| s.len() == 10)
            .and_then(|s| {
                NaiveDate::parse_from_str(s, "%Y-%m-%d")
                    .ok()
                    .map(|d| d.to_string() == s)
            })
            .unwrap_or(false);
        if !url_ok || !date_ok {
            return Err(err(
                "catalog_source requires an HTTPS URL and ISO date".to_owned()
            ));
        }
    }
    if catalog_mode == "discovery" {
        let base_url = obj.get("base_url").and_then(Value::as_str).unwrap_or("");
        if !valid_https_no_userinfo(base_url, None) {
            return Err(err(
                "discovery template requires a public HTTPS endpoint".to_owned()
            ));
        }
    }

    let authored = obj.get("offering_recipes").filter(|v| !v.is_null());
    let legacy = obj.get("models").filter(|v| !v.is_null());
    if let (Some(a), Some(l)) = (authored, legacy) {
        if a != l {
            return Err(err("offering_recipes and legacy models disagree".to_owned()));
        }
    }
    let empty_arr = Value::Array(Vec::new());
    let recipes_val = if let Some(a) = authored {
        a
    } else if allow_legacy {
        legacy.unwrap_or(&empty_arr)
    } else {
        &empty_arr
    };
    let Some(recipes) = recipes_val.as_array() else {
        return Err(err("offering_recipes must be an array".to_owned()));
    };
    if recipes.len() > MAX_TEMPLATE_OFFERINGS {
        return Err(err(format!(
            "too many offering recipes ({} > {MAX_TEMPLATE_OFFERINGS})",
            recipes.len()
        )));
    }
    Ok(json!({
        "key": key,
        "recipe_version": RECIPE_VERSION,
        "category": category,
        "catalog_mode": catalog_mode,
        "raw_recipes": recipes,
    }))
}

pub fn op_probe_supply_recipes(payload: &Value) -> RpcResult<Value> {
    let template = payload
        .get("template")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let probed_rows: Vec<&Value> = payload
        .get("probed_models")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter(|v| v.is_object()).collect())
        .unwrap_or_default();
    let probed: HashSet<String> = probed_rows
        .iter()
        .filter_map(|r| r.get("model_id").and_then(Value::as_str))
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect();

    let mut recipes: Vec<Value> = Vec::new();
    let mut authored: HashSet<String> = HashSet::new();

    if let Some(orig_recipes) = template.get("offering_recipes").and_then(Value::as_array) {
        for recipe in orig_recipes {
            let Some(robj) = recipe.as_object() else {
                continue;
            };
            let model_id = robj
                .get("model_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if model_id.is_empty() {
                continue;
            }
            let wires: Vec<String> = robj
                .get("request_ids")
                .and_then(Value::as_array)
                .filter(|a| !a.is_empty())
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(|s| s.trim().to_owned())
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .unwrap_or_else(|| vec![model_id.to_owned()]);
            authored.insert(model_id.to_owned());
            for w in &wires {
                authored.insert(w.clone());
            }
            let listed: Vec<String> = wires.into_iter().filter(|w| probed.contains(w)).collect();
            if listed.is_empty() {
                continue;
            }
            let mut kept = robj.clone();
            if kept
                .get("request_ids")
                .and_then(Value::as_array)
                .map(|a| !a.is_empty())
                .unwrap_or(false)
            {
                kept.insert("request_ids".to_owned(), json!(listed));
            }
            if let Some(faces) = kept
                .get("request_faces")
                .and_then(Value::as_object)
                .cloned()
            {
                let listed_set: HashSet<&str> = listed.iter().map(String::as_str).collect();
                let filtered: Map<String, Value> = faces
                    .into_iter()
                    .filter(|(w, _)| listed_set.contains(w.as_str()))
                    .collect();
                if filtered.is_empty() {
                    kept.remove("request_faces");
                } else {
                    kept.insert("request_faces".to_owned(), Value::Object(filtered));
                }
            }
            recipes.push(Value::Object(kept));
        }
    }

    for row in probed_rows {
        let mid = row
            .get("model_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if !mid.is_empty() && !authored.contains(mid) && declares_chat_supply(row) {
            recipes.push(json!({"model_id": mid}));
        }
    }
    Ok(Value::Array(recipes))
}

pub fn op_seed_times(payload: &Value) -> RpcResult<Value> {
    let times = payload.get("times").and_then(Value::as_object);
    let seeds = payload
        .get("seeds")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut out = Map::new();
    for seed in seeds {
        let Some(mid) = seed
            .as_object()
            .and_then(|o| o.get("model_id"))
            .and_then(Value::as_str)
        else {
            continue;
        };
        let ts = timestamp_val(times.and_then(|t| t.get(mid)));
        if ts > 0.0 {
            out.insert(mid.to_owned(), json!(ts));
        }
    }
    Ok(Value::Object(out))
}

pub fn op_listing_times(payload: &Value) -> RpcResult<Value> {
    let rows = payload
        .get("rows")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let seeds = payload
        .get("seeds")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut newest: HashMap<String, f64> = HashMap::new();
    for row in rows.iter().take(MAX_SOURCE_ROWS) {
        let Some(robj) = row.as_object() else {
            continue;
        };
        if let Some(mid) = robj.get("id").and_then(Value::as_str) {
            let trimmed = mid.trim().to_owned();
            let ts = timestamp_val(robj.get("created"));
            let entry = newest.entry(trimmed).or_insert(0.0);
            if ts > *entry {
                *entry = ts;
            }
        }
    }
    let mut out = Map::new();
    for seed in seeds {
        if let Some(mid) = seed
            .as_object()
            .and_then(|o| o.get("model_id"))
            .and_then(Value::as_str)
        {
            if let Some(&ts) = newest.get(mid) {
                if ts > 0.0 {
                    out.insert(mid.to_owned(), json!(ts));
                }
            }
        }
    }
    Ok(Value::Object(out))
}

pub fn op_project_catalog_feed_rows(payload: &Value) -> RpcResult<Value> {
    let template_key = payload
        .get("template_key")
        .and_then(Value::as_str)
        .unwrap_or("");
    let rows = payload
        .get("rows")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let audio_tasks = payload.get("audio_tasks").and_then(Value::as_object);

    let mut candidates: Vec<&Map<String, Value>> = rows
        .iter()
        .take(MAX_SOURCE_ROWS)
        .filter_map(Value::as_object)
        .collect();
    candidates.sort_by(|a, b| {
        let ta = timestamp_val(a.get("created"));
        let tb = timestamp_val(b.get("created"));
        let ida = a.get("id").and_then(Value::as_str).unwrap_or("");
        let idb = b.get("id").and_then(Value::as_str).unwrap_or("");
        (-ta)
            .partial_cmp(&(-tb))
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| ida.cmp(idb))
    });

    let mut seen: HashSet<String> = HashSet::new();
    let mut projected: Vec<Value> = Vec::new();

    for row in candidates {
        let Some(raw_id) = row.get("id").and_then(Value::as_str) else {
            continue;
        };
        let model_id = raw_id.trim();
        if model_id.is_empty()
            || raw_id.chars().count() > 240
            || raw_id.starts_with('~')
            || raw_id.contains(':')
            || raw_id.chars().any(|c| (c as u32) < 32)
        {
            continue;
        }
        if !seen.insert(model_id.to_owned()) {
            continue;
        }
        if row.get("deprecated") == Some(&Value::Bool(true)) {
            continue;
        }
        if matches!(template_key, "sambanova" | "ovhcloud")
            && (timestamp_val(row.get("max_completion_tokens")) == 0.0
                || timestamp_val(row.get("context_length")) == 0.0
                || row.get("owned_by").and_then(Value::as_str) == Some("qwen3guard"))
        {
            continue;
        }
        let arch = row.get("architecture").and_then(Value::as_object);
        let outputs: Vec<&str> = match arch.and_then(|a| a.get("output_modalities")) {
            None | Some(Value::Null) => vec!["text"],
            Some(Value::Array(arr)) if arr.is_empty() => vec!["text"],
            Some(Value::Array(arr)) => arr.iter().filter_map(Value::as_str).collect(),
            _ => continue,
        };
        let inputs: Vec<&str> = arch
            .and_then(|a| a.get("input_modalities"))
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();

        let mut caps: Vec<String> = if outputs.contains(&"video") {
            vec!["video_gen".to_owned()]
        } else if outputs.contains(&"image") {
            vec!["image_gen".to_owned()]
        } else if outputs.contains(&"audio") && !inputs.contains(&"audio") {
            let task = audio_tasks
                .and_then(|m| m.get(model_id))
                .and_then(Value::as_str)
                .unwrap_or("");
            if !matches!(task, "audio_gen" | "tts") {
                continue;
            }
            vec![task.to_owned()]
        } else if !outputs.contains(&"text") {
            continue;
        } else {
            let mut c = vec!["text".to_owned()];
            if inputs.contains(&"image") {
                c.push("vision".to_owned());
            }
            if row
                .get("supported_parameters")
                .and_then(Value::as_array)
                .map(|a| a.iter().any(|v| v.as_str() == Some("reasoning")))
                .unwrap_or(false)
            {
                c.push("thinking".to_owned());
            }
            c
        };

        let mut context = row.get("context_length").cloned();
        if template_key == "cerebras" {
            if let Some(declared) = row.get("capabilities").and_then(Value::as_object) {
                if caps.iter().any(|c| c == "text") {
                    if declared.get("vision") == Some(&Value::Bool(true)) {
                        caps.push("vision".to_owned());
                    }
                    if declared.get("reasoning") == Some(&Value::Bool(true)) {
                        caps.push("thinking".to_owned());
                    }
                }
            }
            if let Some(limits) = row.get("limits").and_then(Value::as_object) {
                context = limits.get("max_context_length").cloned();
            }
        }

        let mut recipe = Map::new();
        recipe.insert("model_id".to_owned(), Value::String(model_id.to_owned()));
        recipe.insert("capabilities".to_owned(), json!(caps));
        if let Some(ctx_val) = context {
            if !ctx_val.is_boolean() {
                if let Some(ctx) = ctx_val.as_i64() {
                    if (1..=10_000_000).contains(&ctx) {
                        recipe.insert("context_window".to_owned(), json!(ctx));
                    }
                }
            }
        }
        if let Some(pricing) = row.get("pricing").and_then(Value::as_object) {
            let currency = pricing
                .get("currency_unit")
                .and_then(Value::as_str)
                .unwrap_or("USD");
            if currency == "USD" {
                if let (Some(prompt), Some(completion)) = (
                    amount_val(pricing.get("prompt")),
                    amount_val(pricing.get("completion")),
                ) {
                    if prompt + completion > 0.0 && prompt + completion <= 1.0 {
                        recipe.insert(
                            "pricing".to_owned(),
                            json!({
                                "input": round6(prompt * 1e6),
                                "output": round6(completion * 1e6),
                                "currency": "USD",
                                "unit": "per_million_tokens",
                            }),
                        );
                    }
                }
            }
        }
        projected.push(Value::Object(recipe));
        if projected.len() >= MAX_FEED_ROWS_PER_TEMPLATE {
            break;
        }
    }
    Ok(Value::Array(projected))
}

pub fn op_merge_feed_recipes(payload: &Value) -> RpcResult<Value> {
    let templates = payload
        .get("templates")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let feed = payload.get("feed").unwrap_or(&Value::Null);
    let public_catalogs = payload
        .get("public_catalogs")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let current = payload
        .get("now")
        .and_then(Value::as_f64)
        .unwrap_or_else(|| chrono::Utc::now().timestamp() as f64);
    let ttl_seconds = payload
        .get("ttl_seconds")
        .and_then(Value::as_f64)
        .unwrap_or(86400.0);
    let excluded: HashSet<String> = payload
        .get("excluded_keys")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();

    let Some(fobj) = feed.as_object() else {
        return Ok(Value::Array(vec![Value::Null; templates.len()]));
    };
    if fobj.get("version").and_then(Value::as_i64) != Some(CACHE_VERSION) {
        return Ok(Value::Array(vec![Value::Null; templates.len()]));
    }
    let sources = fobj.get("sources").and_then(Value::as_object);
    let feed_templates = fobj.get("templates").and_then(Value::as_object);

    let mut merged: Vec<Value> = Vec::with_capacity(templates.len());
    for template in templates {
        let Some(tobj) = template.as_object() else {
            merged.push(Value::Null);
            continue;
        };
        let key = tobj.get("key").and_then(Value::as_str).unwrap_or("");
        let spec = public_catalogs.get(key).and_then(Value::as_object);
        let source = sources.and_then(|s| s.get(key)).and_then(Value::as_object);
        let rows = feed_templates
            .and_then(|t| t.get(key))
            .and_then(Value::as_array);
        let Some((spec, source, rows)) = spec.zip(source).zip(rows).map(|((a, b), c)| (a, b, c))
        else {
            merged.push(Value::Null);
            continue;
        };
        let spec_base = spec.get("base_url").and_then(Value::as_str).unwrap_or("");
        let spec_url = spec.get("url").and_then(Value::as_str).unwrap_or("");
        let tpl_base = tobj
            .get("base_url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim_end_matches('/');
        let fetched_at = timestamp_val(source.get("fetched_at"));
        let age = current - fetched_at;
        if excluded.contains(key)
            || tpl_base != spec_base
            || source.get("url").and_then(Value::as_str) != Some(spec_url)
            || rows.is_empty()
            || !(0.0..=MAX_STALE_SECONDS).contains(&age)
        {
            merged.push(Value::Null);
            continue;
        }

        let authored: HashMap<String, &Map<String, Value>> = tobj
            .get("offering_recipes")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_object)
                    .filter_map(|r| {
                        r.get("model_id")
                            .and_then(Value::as_str)
                            .map(|id| (id.to_owned(), r))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let retired: HashSet<&str> = tobj
            .get("retired_model_ids")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();

        let mut recipes: Vec<Value> = Vec::new();
        for row in rows.iter().take(MAX_FEED_ROWS_PER_TEMPLATE) {
            let Some(robj) = row.as_object() else {
                continue;
            };
            let mid = robj.get("model_id").and_then(Value::as_str).unwrap_or("");
            if retired.contains(mid) {
                continue;
            }
            let mut recipe = robj.clone();
            recipe.insert("request_ids".to_owned(), json!([mid]));
            if let Some(hints) = authored.get(mid) {
                if let Some(rpm) = hints.get("rpm") {
                    recipe.insert("rpm".to_owned(), rpm.clone());
                }
                let is_plain_text = recipe
                    .get("capabilities")
                    .and_then(Value::as_array)
                    .map(|a| a.len() == 1 && a[0].as_str() == Some("text"))
                    .unwrap_or(false);
                if is_plain_text {
                    if let Some(hcaps) = hints.get("capabilities").and_then(Value::as_array) {
                        if !hcaps.is_empty() {
                            recipe.insert("capabilities".to_owned(), Value::Array(hcaps.clone()));
                        }
                    }
                }
            }
            recipes.push(Value::Object(recipe));
        }

        let listed_at = op_seed_times(&json!({
            "times": source.get("listed_at").cloned().unwrap_or(Value::Null),
            "seeds": recipes,
        }))?;
        let mut out = tobj.clone();
        out.insert("offering_recipes".to_owned(), Value::Array(recipes));
        out.insert(
            "catalog_feed".to_owned(),
            json!({
                "url": spec_url,
                "fetched_at": source.get("fetched_at").cloned().unwrap_or(json!(fetched_at)),
                "stale": (current - fetched_at) >= ttl_seconds,
                "listed_at": listed_at,
            }),
        );
        merged.push(Value::Object(out));
    }
    Ok(Value::Array(merged))
}

pub fn op_boundary_digest(payload: &Value) -> RpcResult<Value> {
    let owner = payload
        .get("owner_user_id")
        .map(|v| match v {
            Value::String(s) => s.clone(),
            _ => v.to_string(),
        })
        .unwrap_or_default();
    let tenant = payload
        .get("tenant_id")
        .map(|v| match v {
            Value::String(s) => s.clone(),
            _ => v.to_string(),
        })
        .unwrap_or_default();
    let identity = format!("{owner}:{tenant}");
    Ok(Value::String(hex::encode(Sha256::digest(
        identity.as_bytes(),
    ))))
}

pub fn op_subscription_prepare_rows(payload: &Value) -> RpcResult<Value> {
    let max_rows = payload
        .get("max_rows")
        .and_then(Value::as_u64)
        .unwrap_or(2000) as usize;
    let Some(rows) = payload.get("rows").and_then(Value::as_array) else {
        return Err(RpcError::value_error(
            "subscription catalog must contain a bounded model list",
        ));
    };
    if rows.is_empty() || rows.len() > max_rows {
        return Err(RpcError::value_error(
            "subscription catalog must contain a bounded model list",
        ));
    }
    let mut prepared: IndexMap<String, Value> = IndexMap::new();
    for raw in rows {
        let Some(robj) = raw.as_object() else {
            continue;
        };
        let mut row = robj.clone();
        let mid_raw = row
            .get("model_id")
            .or_else(|| row.get("id"))
            .or_else(|| row.get("slug"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        if mid_raw.is_empty()
            || mid_raw.chars().count() > 240
            || mid_raw.chars().any(|c| (c as u32) < 32)
        {
            continue;
        }
        row.remove("id");
        row.remove("slug");
        row.insert("model_id".to_owned(), Value::String(mid_raw.clone()));
        let has_caps = row
            .get("capabilities")
            .and_then(Value::as_array)
            .map(|a| !a.is_empty())
            .unwrap_or(false);
        let has_auto = row
            .get("capabilities_auto")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !has_caps && !has_auto {
            row.remove("capabilities");
            let mut inherited: HashSet<String> = row
                .get("inherited_model_fields")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            inherited.insert("capabilities".to_owned());
            inherited.insert("context_window".to_owned());
            let mut sorted: Vec<String> = inherited.into_iter().collect();
            sorted.sort();
            row.insert("inherited_model_fields".to_owned(), json!(sorted));
        }
        prepared.insert(mid_raw, Value::Object(row));
    }
    Ok(Value::Array(prepared.into_values().collect()))
}
