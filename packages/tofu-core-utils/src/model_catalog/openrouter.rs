//! OpenRouter pricing dataset parsing, disk cache, policy projection, and fills.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;

use serde_json::{json, Map, Value};

use crate::error::{CoreUtilsError, CoreUtilsResult};

pub const OPENROUTER_SOURCE_LABEL: &str = "OpenRouter";
pub const OPENROUTER_SOURCE_URL: &str = "https://openrouter.ai/";
pub const MAX_DATASET_ROWS: usize = 2048;
pub const DRIFT_TOLERANCE: f64 = 0.25;

fn py_str_raw(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) | Some(Value::Bool(false)) => String::new(),
        Some(Value::Bool(true)) => "True".to_owned(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => {
            if n.as_f64() == Some(0.0) {
                String::new()
            } else {
                n.to_string()
            }
        }
        Some(Value::Array(a)) if a.is_empty() => String::new(),
        Some(Value::Object(m)) if m.is_empty() => String::new(),
        Some(other) => other.to_string(),
    }
}

fn parse_float_loose(value: Option<&Value>) -> Option<f64> {
    match value {
        Some(Value::Number(n)) => n.as_f64().filter(|f| f.is_finite()),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok().filter(|f| f.is_finite()),
        Some(Value::Bool(b)) => Some(if *b { 1.0 } else { 0.0 }),
        _ => None,
    }
}

fn parse_float_or_zero_strict(value: Option<&Value>) -> CoreUtilsResult<f64> {
    match value {
        None | Some(Value::Null) | Some(Value::Bool(false)) => Ok(0.0),
        Some(Value::Bool(true)) => Ok(1.0),
        Some(Value::Number(n)) => n
            .as_f64()
            .filter(|f| f.is_finite())
            .ok_or_else(|| CoreUtilsError::value_error("non-finite pricing value")),
        Some(Value::String(s)) => {
            if s.is_empty() {
                Ok(0.0)
            } else {
                s.trim()
                    .parse::<f64>()
                    .ok()
                    .filter(|f| f.is_finite())
                    .ok_or_else(|| {
                        CoreUtilsError::value_error(format!("invalid pricing float: {s}"))
                    })
            }
        }
        _ => Err(CoreUtilsError::type_error("invalid pricing value type")),
    }
}

pub fn per_million(value: Option<&Value>) -> f64 {
    let Some(amount) = parse_float_loose(value) else {
        return 0.0;
    };
    if amount <= 0.0 {
        return 0.0;
    }
    let scaled = amount * 1e6;
    if !scaled.is_finite() || scaled <= 0.0 {
        return 0.0;
    }
    if scaled >= 1e15 {
        scaled
    } else {
        (scaled * 1e6).round_ties_even() / 1e6
    }
}

pub fn parse_dataset(payload: &Value) -> CoreUtilsResult<Vec<Value>> {
    let Some(rows) = payload
        .as_object()
        .and_then(|o| o.get("data"))
        .and_then(Value::as_array)
    else {
        return Err(CoreUtilsError::value_error(
            "OpenRouter payload is missing its data array",
        ));
    };

    let mut parsed = Vec::new();
    for raw in rows.iter().take(MAX_DATASET_ROWS) {
        let Some(raw_obj) = raw.as_object() else {
            continue;
        };
        let or_id = py_str_raw(raw_obj.get("id")).trim().to_lowercase();
        if or_id.is_empty() || or_id.starts_with('~') || or_id.contains(':') {
            continue;
        }
        let Some((author, slug)) = or_id.split_once('/') else {
            continue;
        };
        if author.is_empty() || slug.is_empty() {
            continue;
        }
        let Some(pricing) = raw_obj.get("pricing").and_then(Value::as_object) else {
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

pub fn read_disk_cache(path: &str) -> Value {
    let Ok(raw_text) = fs::read_to_string(path) else {
        return Value::Null;
    };
    let Ok(cached) = serde_json::from_str::<Value>(&raw_text) else {
        return Value::Null;
    };
    let Some(cached_obj) = cached.as_object() else {
        return Value::Null;
    };
    let Some(raw_models) = cached_obj.get("models").and_then(Value::as_array) else {
        return Value::Null;
    };

    let models: Vec<Value> = raw_models
        .iter()
        .take(MAX_DATASET_ROWS)
        .filter(|row| row.is_object())
        .cloned()
        .collect();

    json!({
        "fetched_at": cached_obj.get("fetched_at").cloned().unwrap_or(Value::Null),
        "models": models,
    })
}

pub fn write_disk_cache(
    path: &str,
    models: &[Value],
    fetched_at: &Value,
) -> CoreUtilsResult<Value> {
    if let Some(parent) = Path::new(path).parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| CoreUtilsError::os_error(e.to_string()))?;
        }
    }
    let slice: Vec<Value> = models.iter().take(MAX_DATASET_ROWS).cloned().collect();
    let payload = json!({
        "fetched_at": fetched_at,
        "models": slice,
    });
    let serialized =
        serde_json::to_string(&payload).map_err(|e| CoreUtilsError::value_error(e.to_string()))?;
    let temp_path = format!("{path}.tmp");
    fs::write(&temp_path, serialized).map_err(|e| CoreUtilsError::os_error(e.to_string()))?;
    fs::rename(&temp_path, path).map_err(|e| CoreUtilsError::os_error(e.to_string()))?;
    Ok(json!({ "ok": true }))
}

fn model_key(model: &Value) -> String {
    let creator = py_str_raw(model.get("creator_id"));
    let model_id = py_str_raw(model.get("model_id"));
    format!("{creator}::{model_id}")
}

fn match_candidates(creator_id: Option<&Value>, model_id: Option<&Value>) -> Vec<String> {
    let creator = py_str_raw(creator_id).trim().to_lowercase();
    let model = py_str_raw(model_id).trim().to_lowercase();
    if creator.is_empty() || model.is_empty() {
        return Vec::new();
    }
    let leaf = model.rsplit('/').next().unwrap_or(&model);
    let mut candidates = Vec::new();
    if !model.contains('/') {
        candidates.push(format!("{creator}/{model}"));
    }
    if leaf != model {
        candidates.push(format!("{creator}/{leaf}"));
    }
    candidates
}

fn positive_list_pricing(pricing: Option<&Value>) -> bool {
    let Some(obj) = pricing.and_then(Value::as_object) else {
        return false;
    };
    for field in ["input", "output", "cache_read", "cache_write"] {
        let val = obj.get(field);
        let amount = match val {
            None | Some(Value::Null) | Some(Value::Bool(false)) => 0.0,
            _ => match parse_float_loose(val) {
                Some(v) => v,
                None => continue,
            },
        };
        if amount > 0.0 {
            return true;
        }
    }
    false
}

fn blended(pricing: &Map<String, Value>) -> Option<f64> {
    let input_price = match pricing.get("input") {
        None | Some(Value::Null) | Some(Value::Bool(false)) => 0.0,
        other => parse_float_loose(other)?,
    };
    let output_price = match pricing.get("output") {
        None | Some(Value::Null) | Some(Value::Bool(false)) => 0.0,
        other => parse_float_loose(other)?,
    };
    if input_price <= 0.0 && output_price <= 0.0 {
        return None;
    }
    Some((3.0 * input_price + output_price) / 4.0)
}

pub fn plan_dataset(
    memo: &Value,
    disk: &Value,
    now: f64,
    ttl_seconds: f64,
    force: bool,
    allow_fetch: bool,
) -> Value {
    let mut freshest: Option<&Value> = None;
    let mut best_ts = f64::NEG_INFINITY;
    for candidate in [memo, disk] {
        if candidate.as_object().is_some_and(|m| !m.is_empty()) {
            let ts = parse_float_loose(candidate.get("fetched_at")).unwrap_or(0.0);
            if freshest.is_none() || ts > best_ts {
                freshest = Some(candidate);
                best_ts = ts;
            }
        }
    }
    let with_status = |ds: &Value, status: &str| -> Value {
        let mut obj = ds.as_object().cloned().unwrap_or_default();
        obj.insert("status".to_owned(), Value::String(status.to_owned()));
        Value::Object(obj)
    };
    let unavailable = json!({"status": "unavailable", "fetched_at": Value::Null, "models": []});
    if let Some(ds) = freshest {
        let ts = parse_float_loose(ds.get("fetched_at")).unwrap_or(0.0);
        if !force && (now - ts) < ttl_seconds {
            return json!({
                "action": "ok",
                "freshest": ds,
                "response": with_status(ds, "ok"),
            });
        }
    }
    if !allow_fetch && !force {
        let response = freshest.map_or(unavailable, |ds| with_status(ds, "stale"));
        return json!({
            "action": "background",
            "freshest": freshest.cloned().unwrap_or(Value::Null),
            "response": response,
        });
    }
    json!({
        "action": "fetch",
        "freshest": freshest.cloned().unwrap_or(Value::Null),
        "response": Value::Null,
    })
}

pub fn build_block(models: &[Value], dataset: &Value, covered_creators: &[String]) -> Value {
    let mut index: HashMap<String, &Map<String, Value>> = HashMap::new();
    if let Some(source_rows) = dataset.get("models").and_then(Value::as_array) {
        for row in source_rows {
            if let Some(obj) = row.as_object() {
                if let Some(or_id) = obj.get("or_id").filter(|v| !v.is_null()) {
                    let key = py_str_raw(Some(or_id));
                    if !key.is_empty() {
                        index.insert(key, obj);
                    }
                }
            }
        }
    }

    let covered: HashSet<&str> = covered_creators.iter().map(String::as_str).collect();
    let mut fillable = Map::new();
    let mut official_covered: Vec<Value> = Vec::new();
    let mut openrouter_free: Vec<Value> = Vec::new();
    let mut unmatched: Vec<Value> = Vec::new();
    let mut drift = Map::new();
    let mut priced: usize = 0;

    for model in models {
        let key = model_key(model);
        let matched = match_candidates(model.get("creator_id"), model.get("model_id"))
            .into_iter()
            .find_map(|candidate| index.get(&candidate).copied());
        let list_pricing = model.get("list_pricing");
        if positive_list_pricing(list_pricing) {
            priced += 1;
            if let (Some(m), Some(lp_obj)) = (matched, list_pricing.and_then(Value::as_object)) {
                let m_positive = m.get("positive") == Some(&Value::Bool(true));
                let is_usd = lp_obj.get("currency").and_then(Value::as_str) == Some("USD");
                if m_positive && is_usd {
                    if let (Some(listed), Some(or_blended)) = (blended(lp_obj), blended(m)) {
                        let denom = listed.max(or_blended);
                        if denom > 0.0 && (listed - or_blended).abs() / denom > DRIFT_TOLERANCE {
                            drift.insert(
                                key,
                                json!({
                                    "or_id": m.get("or_id").cloned().unwrap_or(Value::Null),
                                    "list_pricing": Value::Object(lp_obj.clone()),
                                    "openrouter": {
                                        "input": m.get("input").cloned().unwrap_or(Value::Null),
                                        "output": m.get("output").cloned().unwrap_or(Value::Null),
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
        let Some(m) = matched else {
            unmatched.push(Value::String(key));
            continue;
        };
        if m.get("positive") != Some(&Value::Bool(true)) {
            openrouter_free.push(Value::String(key));
            continue;
        }
        let creator = py_str_raw(model.get("creator_id"));
        if covered.contains(creator.as_str()) {
            official_covered.push(Value::String(key));
            continue;
        }
        let mut pricing = Map::new();
        pricing.insert(
            "input".to_owned(),
            m.get("input").cloned().unwrap_or(Value::Null),
        );
        pricing.insert(
            "output".to_owned(),
            m.get("output").cloned().unwrap_or(Value::Null),
        );
        pricing.insert("currency".to_owned(), Value::String("USD".to_owned()));
        pricing.insert(
            "unit".to_owned(),
            Value::String("per_million_tokens".to_owned()),
        );
        if let Some(cr) = m.get("cache_read").filter(|v| !v.is_null()) {
            pricing.insert("cache_read".to_owned(), cr.clone());
        }
        fillable.insert(
            key,
            json!({
                "or_id": m.get("or_id").cloned().unwrap_or(Value::Null),
                "pricing": Value::Object(pricing),
            }),
        );
    }

    let status = dataset
        .get("status")
        .cloned()
        .unwrap_or_else(|| Value::String("unavailable".to_owned()));

    json!({
        "status": status,
        "source": OPENROUTER_SOURCE_LABEL,
        "source_url": OPENROUTER_SOURCE_URL,
        "fetched_at": dataset.get("fetched_at").cloned().unwrap_or(Value::Null),
        "summary": {
            "models": models.len(),
            "priced": priced,
            "fillable": fillable.len(),
            "official_covered": official_covered.len(),
            "openrouter_free": openrouter_free.len(),
            "unmatched": unmatched.len(),
            "drift": drift.len(),
        },
        "fillable": fillable,
        "official_covered": official_covered,
        "openrouter_free": openrouter_free,
        "unmatched": unmatched,
        "drift": drift,
    })
}

pub fn fill_document_list_pricing(models: &[Value], fillable: &Value) -> CoreUtilsResult<Value> {
    let Some(fillable_obj) = fillable.as_object() else {
        return Ok(json!({ "updates": [] }));
    };
    let mut updates = Vec::new();
    for (idx, row) in models.iter().enumerate() {
        if !row.is_object() {
            continue;
        }
        let key = model_key(row);
        let Some(fill) = fillable_obj.get(&key).and_then(Value::as_object) else {
            continue;
        };
        if positive_list_pricing(row.get("list_pricing")) {
            continue;
        }
        let Some(pricing) = fill.get("pricing").and_then(Value::as_object) else {
            continue;
        };
        let input = parse_float_or_zero_strict(pricing.get("input"))?;
        let output = parse_float_or_zero_strict(pricing.get("output"))?;
        if input <= 0.0 && output <= 0.0 {
            continue;
        }
        let mut candidate = Map::new();
        candidate.insert("input".to_owned(), json!(input));
        candidate.insert("output".to_owned(), json!(output));
        candidate.insert("currency".to_owned(), Value::String("USD".to_owned()));
        candidate.insert(
            "unit".to_owned(),
            Value::String("per_million_tokens".to_owned()),
        );
        if let Some(cr) = pricing.get("cache_read").filter(|v| !v.is_null()) {
            let cr_val = parse_float_or_zero_strict(Some(cr))?;
            candidate.insert("cache_read".to_owned(), json!(cr_val));
        }
        updates.push(json!({
            "index": idx,
            "key": key,
            "list_pricing": Value::Object(candidate),
        }));
    }
    Ok(json!({ "updates": updates }))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn parse_block_and_fill_policy() {
        let payload = json!({
            "data": [
                {
                    "id": "thinkingmachines/inkling",
                    "pricing": {"prompt": "0.000001", "completion": "0.00000405", "input_cache_read": "0.00000017"}
                },
                {
                    "id": "thinkingmachines/inkling:free",
                    "pricing": {"prompt": "0", "completion": "0"}
                },
                {
                    "id": "~z-ai/glm-flash-latest",
                    "pricing": {"prompt": "0.000000075", "completion": "0.00000025"}
                },
                {
                    "id": "acme/toy-model",
                    "pricing": {"prompt": "0", "completion": "0"}
                },
                {
                    "id": "coveredco/covered-alpha",
                    "pricing": {"prompt": "0.00001", "completion": "0.00005"}
                },
                {
                    "id": "coveredco/covered-beta",
                    "pricing": {"prompt": "0.000003", "completion": "0.000009"}
                }
            ]
        });
        let rows = parse_dataset(&payload).expect("parse ok");
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0]["input"], 1.0);
        assert_eq!(rows[0]["output"], 4.05);
        assert_eq!(rows[0]["cache_read"], 0.17);
        assert_eq!(rows[1]["positive"], false);

        let models = vec![
            json!({"creator_id": "thinkingmachines", "model_id": "thinkingmachines/thinkingmachines/inkling"}),
            json!({"creator_id": "acme", "model_id": "toy-model"}),
            json!({"creator_id": "coveredco", "model_id": "covered-alpha", "list_pricing": {"input": 1.0, "output": 1.0, "currency": "USD", "unit": "per_million_tokens"}}),
            json!({"creator_id": "coveredco", "model_id": "covered-beta"}),
            json!({"creator_id": "ghost", "model_id": "ghost-1"}),
        ];
        let ds = json!({"status": "ok", "fetched_at": 1000.0, "models": rows});
        let block = build_block(&models, &ds, &["coveredco".to_owned()]);
        assert!(
            block["fillable"]["thinkingmachines::thinkingmachines/thinkingmachines/inkling"]
                .is_object()
        );
        assert_eq!(
            block["official_covered"],
            json!(["coveredco::covered-beta"])
        );
        assert_eq!(block["openrouter_free"], json!(["acme::toy-model"]));
        assert_eq!(block["unmatched"], json!(["ghost::ghost-1"]));
        assert!(block["drift"]["coveredco::covered-alpha"].is_object());

        let filled = fill_document_list_pricing(&models, &block["fillable"]).expect("fill ok");
        assert_eq!(filled["updates"].as_array().expect("arr").len(), 1);
        assert_eq!(filled["updates"][0]["index"], 0);
        assert_eq!(filled["updates"][0]["list_pricing"]["cache_read"], 0.17);
    }
}
