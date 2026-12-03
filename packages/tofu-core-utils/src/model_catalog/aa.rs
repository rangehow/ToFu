//! Artificial Analysis dataset parsing, disk cache, score projection, and speed index.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::Path;

use serde_json::{json, Map, Value};

use crate::error::{CoreUtilsError, CoreUtilsResult};

use super::creator_identity::normalize_alnum;
use super::score_matching::{match_model_index, normalize_name};

pub const AA_SOURCE_LABEL: &str = "Artificial Analysis";
pub const AA_SOURCE_URL: &str = "https://artificialanalysis.ai/";
pub const CACHE_SCHEMA: i64 = 2;
pub const MAX_DATASET_ROWS: usize = 4096;

const PERFORMANCE_FIELDS: &[(&str, &str)] = &[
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

fn py_str_trimmed(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) | Some(Value::Bool(false)) => String::new(),
        Some(Value::Bool(true)) => "True".to_owned(),
        Some(Value::String(s)) => s.trim().to_owned(),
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

pub fn index_version(value: Option<&Value>) -> Value {
    match value {
        Some(Value::Number(n)) if n.as_f64().is_some_and(|v| v.is_finite() && v > 0.0) => {
            Value::Number(n.clone())
        }
        _ => Value::Null,
    }
}

pub fn measurement(value: Option<&Value>) -> Option<f64> {
    match value {
        Some(Value::Number(n)) => n.as_f64().filter(|&v| v.is_finite() && v >= 0.0),
        _ => None,
    }
}

fn opt_f64_json(value: Option<f64>) -> Value {
    value.map_or(Value::Null, |v| json!(v))
}

fn make_key_array(parts: &[String]) -> Vec<Value> {
    let mut set = BTreeSet::new();
    for part in parts {
        let norm = normalize_alnum(part);
        if !norm.is_empty() {
            set.insert(norm);
        }
    }
    set.into_iter().map(Value::String).collect()
}

pub fn parse_dataset(payload: &Value) -> CoreUtilsResult<Vec<Value>> {
    let Some(rows) = payload
        .as_object()
        .and_then(|obj| obj.get("data"))
        .and_then(Value::as_array)
    else {
        return Err(CoreUtilsError::value_error(
            "Artificial Analysis payload is missing its data array",
        ));
    };

    let mut parsed = Vec::new();
    let empty_perf = Map::new();
    for raw in rows.iter().take(MAX_DATASET_ROWS) {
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

        let name = py_str_trimmed(raw_obj.get("name"));
        let slug = py_str_trimmed(raw_obj.get("slug"));
        let creator_name = raw_obj
            .get("model_creator")
            .and_then(Value::as_object)
            .map_or_else(String::new, |c| py_str_trimmed(c.get("name")));

        let keys = make_key_array(&[name.clone(), slug.clone()]);
        if keys.is_empty() {
            continue;
        }
        let creator_keys = make_key_array(std::slice::from_ref(&creator_name));

        let mut row = Map::new();
        row.insert("aa_name".to_owned(), Value::String(name));
        row.insert("aa_slug".to_owned(), Value::String(slug));
        row.insert("aa_creator".to_owned(), Value::String(creator_name));
        row.insert(
            "intelligence".to_owned(),
            opt_f64_json(measurement(
                evaluations.get("artificial_analysis_intelligence_index"),
            )),
        );
        row.insert(
            "coding".to_owned(),
            opt_f64_json(measurement(
                evaluations.get("artificial_analysis_coding_index"),
            )),
        );
        row.insert(
            "agentic".to_owned(),
            opt_f64_json(measurement(
                evaluations.get("artificial_analysis_agentic_index"),
            )),
        );
        row.insert(
            "math".to_owned(),
            opt_f64_json(measurement(
                evaluations.get("artificial_analysis_math_index"),
            )),
        );
        for &(field, source) in PERFORMANCE_FIELDS {
            row.insert(
                field.to_owned(),
                opt_f64_json(measurement(performance.get(source))),
            );
        }
        row.insert("_keys".to_owned(), Value::Array(keys));
        row.insert("_creator_keys".to_owned(), Value::Array(creator_keys));
        parsed.push(Value::Object(row));
    }
    Ok(parsed)
}

pub fn parse_page(payload: &Value, page: i64) -> CoreUtilsResult<Value> {
    let models = parse_dataset(payload)?;
    let idx_ver = payload.as_object().map_or(Value::Null, |o| {
        index_version(o.get("intelligence_index_version"))
    });
    let next_page = payload
        .as_object()
        .and_then(|o| o.get("pagination"))
        .and_then(Value::as_object)
        .and_then(|p| {
            if p.get("has_more") != Some(&Value::Bool(true)) {
                return None;
            }
            let next = p
                .get("page")
                .and_then(Value::as_i64)
                .map_or(page + 1, |reported| reported + 1);
            Some(next)
        });
    Ok(json!({
        "models": models,
        "index_version": idx_ver,
        "next_page": next_page,
    }))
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

    let mut models = Vec::new();
    for raw in raw_models.iter().take(MAX_DATASET_ROWS) {
        let Some(raw_obj) = raw.as_object() else {
            continue;
        };
        let mut row = raw_obj.clone();
        let name_norm = normalize_name(row.get("aa_name"));
        let slug_norm = normalize_name(row.get("aa_slug"));
        let mut key_set = BTreeSet::new();
        if !name_norm.is_empty() {
            key_set.insert(name_norm);
        }
        if !slug_norm.is_empty() {
            key_set.insert(slug_norm);
        }
        row.insert(
            "_keys".to_owned(),
            Value::Array(key_set.into_iter().map(Value::String).collect()),
        );
        let creator_norm = normalize_name(row.get("aa_creator"));
        let creator_keys = if creator_norm.is_empty() {
            Vec::new()
        } else {
            vec![Value::String(creator_norm)]
        };
        row.insert("_creator_keys".to_owned(), Value::Array(creator_keys));
        models.push(Value::Object(row));
    }

    json!({
        "schema": cached_obj.get("schema").cloned().unwrap_or(Value::Null),
        "fetched_at": cached_obj.get("fetched_at").cloned().unwrap_or(Value::Null),
        "index_version": index_version(cached_obj.get("index_version")),
        "models": models,
    })
}

pub fn write_disk_cache(path: &str, dataset: &Value) -> CoreUtilsResult<Value> {
    let Some(ds_obj) = dataset.as_object() else {
        return Err(CoreUtilsError::value_error("dataset must be an object"));
    };
    let models = ds_obj
        .get("models")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);

    if let Some(parent) = Path::new(path).parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| CoreUtilsError::os_error(e.to_string()))?;
        }
    }

    let mut public_rows = Vec::with_capacity(models.len().min(MAX_DATASET_ROWS));
    for row in models.iter().take(MAX_DATASET_ROWS) {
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
        "schema": CACHE_SCHEMA,
        "fetched_at": ds_obj.get("fetched_at").cloned().unwrap_or(Value::Null),
        "index_version": ds_obj.get("index_version").cloned().unwrap_or(Value::Null),
        "models": public_rows,
    });
    let serialized =
        serde_json::to_string(&payload).map_err(|e| CoreUtilsError::value_error(e.to_string()))?;
    let temp_path = format!("{path}.tmp");
    fs::write(&temp_path, serialized).map_err(|e| CoreUtilsError::os_error(e.to_string()))?;
    fs::rename(&temp_path, path).map_err(|e| CoreUtilsError::os_error(e.to_string()))?;
    Ok(json!({ "ok": true }))
}

fn score_key(model: &Value) -> String {
    let creator = py_str_raw(model.get("creator_id"));
    let model_id = py_str_raw(model.get("model_id"));
    format!("{creator}::{model_id}")
}

fn speed_reference_stats(rows: &[Value]) -> Option<(f64, usize)> {
    let mut speeds: Vec<f64> = rows
        .iter()
        .filter_map(|row| measurement(row.get("output_tokens_per_second")))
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

fn is_fast(row: &Value, reference: Option<(f64, usize)>) -> bool {
    let Some((median, _)) = reference else {
        return false;
    };
    measurement(row.get("output_tokens_per_second")).is_some_and(|speed| speed > median)
}

fn speed_entry(row: &Value, reference: Option<(f64, usize)>) -> Option<Value> {
    let speed = measurement(row.get("output_tokens_per_second"))?;
    Some(json!({
        "output_tokens_per_second": speed,
        "time_to_first_token_seconds": opt_f64_json(measurement(
            row.get("time_to_first_token_seconds"),
        )),
        "time_to_first_answer_token_seconds": opt_f64_json(measurement(
            row.get("time_to_first_answer_token_seconds"),
        )),
        "fast": is_fast(row, reference),
        "aa_name": py_str_raw(row.get("aa_name")),
        "aa_slug": py_str_raw(row.get("aa_slug")),
    }))
}

pub fn build_block(models: &[Value], dataset: &Value, key_source: &Value, key_hint: &str) -> Value {
    let rows = dataset
        .get("models")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    let reference = speed_reference_stats(rows);
    let mut scores = Map::new();
    let mut speeds = Map::new();

    for model in models {
        let Some(idx) = match_model_index(model, rows) else {
            continue;
        };
        let matched = &rows[idx];
        let skey = score_key(model);
        if let Some(speed) = speed_entry(matched, reference) {
            speeds.insert(skey.clone(), speed);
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
        if metrics.iter().all(|(_, v)| v.is_null()) {
            continue;
        }
        let mut entry = Map::new();
        for (metric, val) in metrics {
            entry.insert(metric.to_owned(), val);
        }
        entry.insert(
            "aa_name".to_owned(),
            Value::String(py_str_raw(matched.get("aa_name"))),
        );
        entry.insert(
            "aa_slug".to_owned(),
            Value::String(py_str_raw(matched.get("aa_slug"))),
        );
        scores.insert(skey, Value::Object(entry));
    }

    let speed_ref_json = reference.map_or(Value::Null, |(median, count)| {
        json!({
            "median_output_tokens_per_second": median,
            "measured_models": count,
        })
    });

    let status = dataset
        .get("status")
        .cloned()
        .unwrap_or_else(|| Value::String("unavailable".to_owned()));

    json!({
        "status": status,
        "source": AA_SOURCE_LABEL,
        "source_url": AA_SOURCE_URL,
        "fetched_at": dataset.get("fetched_at").cloned().unwrap_or(Value::Null),
        "index_version": dataset.get("index_version").cloned().unwrap_or(Value::Null),
        "key_source": key_source,
        "key_hint": key_hint,
        "scores": scores,
        "speeds": speeds,
        "speed_reference": speed_ref_json,
    })
}

fn parse_fetched_at(value: Option<&Value>) -> Option<f64> {
    match value {
        None | Some(Value::Null) | Some(Value::Bool(false)) => Some(0.0),
        Some(Value::Bool(true)) => Some(1.0),
        Some(Value::Number(n)) => n.as_f64().filter(|f| f.is_finite()),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Some(0.0)
            } else {
                trimmed.parse::<f64>().ok().filter(|f| f.is_finite())
            }
        }
        _ => None,
    }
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
            let ts = parse_fetched_at(candidate.get("fetched_at")).unwrap_or(0.0);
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
        let schema_ok = ds.get("schema").and_then(Value::as_i64) == Some(CACHE_SCHEMA);
        let fetched_at = parse_fetched_at(ds.get("fetched_at"));
        let is_current =
            schema_ok && fetched_at.is_some_and(|t| (0.0..ttl_seconds).contains(&(now - t)));
        if !force && is_current {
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

pub fn cached_routing_scores(
    models: &[Value],
    dataset: &Value,
    now: f64,
    ttl_seconds: f64,
) -> Value {
    let Some(ds_obj) = dataset.as_object() else {
        return json!({});
    };
    let Some(fetched_at) = parse_fetched_at(ds_obj.get("fetched_at")) else {
        return json!({});
    };
    let age = now - fetched_at;
    if !(0.0..=ttl_seconds).contains(&age) {
        return json!({});
    }
    let rows = ds_obj
        .get("models")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);

    let mut scores = Map::new();
    for model in models {
        let identity = normalize_name(model.get("model_id"));
        let exact_rows: Vec<Value> = rows
            .iter()
            .filter(|row| {
                row.get("_keys")
                    .and_then(Value::as_array)
                    .is_some_and(|keys| keys.iter().any(|k| k.as_str() == Some(identity.as_str())))
            })
            .cloned()
            .collect();

        let mut model_no_display = model.as_object().cloned().unwrap_or_default();
        model_no_display.insert("display_name".to_owned(), Value::String(String::new()));
        let model_val = Value::Object(model_no_display);

        if let Some(idx) = match_model_index(&model_val, &exact_rows) {
            let matched = &exact_rows[idx];
            let entry = json!({
                "intelligence": matched.get("intelligence").cloned().unwrap_or(Value::Null),
                "coding": matched.get("coding").cloned().unwrap_or(Value::Null),
                "agentic": matched.get("agentic").cloned().unwrap_or(Value::Null),
                "source": AA_SOURCE_LABEL,
                "match": "exact",
                "fetched_at": fetched_at,
                "aa_slug": matched.get("aa_slug").cloned().unwrap_or(Value::Null),
            });
            scores.insert(score_key(model), entry);
        }
    }
    Value::Object(scores)
}

pub fn build_routing_index(rows: &[Value]) -> Value {
    let reference = speed_reference_stats(rows);
    let mut claims: HashMap<String, Vec<&Value>> = HashMap::new();
    for row in rows {
        let mut seen: HashSet<&str> = HashSet::new();
        if let Some(keys) = row.get("_keys").and_then(Value::as_array) {
            for key in keys.iter().filter_map(Value::as_str) {
                if seen.insert(key) {
                    claims.entry(key.to_owned()).or_default().push(row);
                }
            }
        }
    }

    let mut entries = Map::new();
    for (key, claimed) in claims {
        if claimed.len() != 1 {
            continue;
        }
        let row = claimed[0];
        let Some(speed) = measurement(row.get("output_tokens_per_second")) else {
            continue;
        };
        entries.insert(
            key,
            json!({
                "output_tokens_per_second": speed,
                "intelligence": opt_f64_json(measurement(row.get("intelligence"))),
                "fast": is_fast(row, reference),
            }),
        );
    }
    Value::Object(entries)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn parse_and_build_block_with_speed_median() {
        let payload = json!({
            "intelligence_index_version": 5,
            "data": [
                {
                    "name": "Slow Smart",
                    "slug": "slow-smart",
                    "model_creator": {"name": "Moonshot"},
                    "evaluations": {"artificial_analysis_intelligence_index": 46.5},
                    "performance_v3": {"mean_output_tokens_per_second": 40.0, "mean_time_to_first_token_seconds": 4.0, "mean_time_to_first_answer_token_seconds": 170.0}
                },
                {
                    "name": "Middle Model",
                    "slug": "middle-model",
                    "model_creator": {"name": "Zhipu"},
                    "evaluations": {"artificial_analysis_intelligence_index": 27.8},
                    "performance_v3": {"mean_output_tokens_per_second": 80.0}
                },
                {
                    "name": "Quick Smart",
                    "slug": "quick-smart",
                    "model_creator": {"name": "DeepSeek"},
                    "evaluations": {"artificial_analysis_intelligence_index": 32.6},
                    "performance_v3": {"mean_output_tokens_per_second": 160.0, "mean_time_to_first_token_seconds": 1.3, "mean_time_to_first_answer_token_seconds": 49.4}
                },
                {
                    "name": "Quick Plain",
                    "slug": "quick-plain",
                    "model_creator": {"name": "OpenAI"},
                    "evaluations": {"artificial_analysis_intelligence_index": 27.9},
                    "performance_v3": {"mean_output_tokens_per_second": 120.0}
                },
                {
                    "name": "Invalid Row",
                    "slug": "invalid-row",
                    "model_creator": {"name": "OpenAI"},
                    "evaluations": {"artificial_analysis_intelligence_index": true},
                    "performance_v3": {"mean_output_tokens_per_second": -1}
                }
            ]
        });
        let rows = parse_dataset(&payload).expect("parse ok");
        assert_eq!(rows.len(), 5);
        assert!(rows[4]["intelligence"].is_null());
        assert!(rows[4]["output_tokens_per_second"].is_null());

        let models = vec![
            json!({"creator_id": "moonshot", "model_id": "slow-smart", "display_name": ""}),
            json!({"creator_id": "deepseek", "model_id": "quick-smart", "display_name": ""}),
        ];
        let dataset =
            json!({"status": "ok", "fetched_at": 1000.0, "index_version": 5, "models": rows});
        let block = build_block(&models, &dataset, &json!("settings"), "");
        assert_eq!(
            block["speed_reference"]["median_output_tokens_per_second"],
            100.0
        );
        assert_eq!(block["speed_reference"]["measured_models"], 4);
        assert_eq!(block["speeds"]["deepseek::quick-smart"]["fast"], true);
        assert_eq!(block["speeds"]["moonshot::slow-smart"]["fast"], false);
        assert_eq!(block["index_version"], 5);

        let idx = build_routing_index(&rows);
        assert_eq!(idx["quicksmart"]["fast"], true);
        assert_eq!(idx["slowsmart"]["fast"], false);
    }

    #[test]
    fn cached_routing_scores_enforces_exact_match_and_ttl() {
        let rows = parse_dataset(&json!({
            "data": [{
                "name": "GLM 5.3",
                "slug": "glm-5.3",
                "model_creator": {"name": "Zhipu"},
                "evaluations": {"artificial_analysis_coding_index": 50}
            }]
        }))
        .expect("parse ok");
        let ds = json!({"fetched_at": 1000.0, "models": rows});
        let models = vec![
            json!({"creator_id": "zhipu", "model_id": "glm-5.3"}),
            json!({"creator_id": "zhipu", "model_id": "glm-5.3-flash"}),
        ];
        let scores = cached_routing_scores(&models, &ds, 1050.0, 3600.0);
        assert_eq!(scores["zhipu::glm-5.3"]["coding"], 50.0);
        assert!(scores.get("zhipu::glm-5.3-flash").is_none());

        let stale = cached_routing_scores(&models, &ds, 5000.0, 3600.0);
        assert_eq!(stale, json!({}));
    }
}
