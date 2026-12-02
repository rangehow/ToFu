//! Codex dynamic model catalogue normalization, registration evidence checks,
//! refresh backoff scheduling, and client version cache evaluation.

use std::collections::HashSet;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::cloaking::{CODEX_CLIENT_VERSION, CODEX_USER_AGENT};
use crate::error::OAuthError;
use crate::json_util::{as_exact_i64, py_str_or_empty, safe_expiry_f64};
use crate::providers::TOKEN_REFRESH_BUFFER_SECS;

pub const CODEX_CATALOG_TTL_S: f64 = 3600.0;
pub const CODEX_CATALOG_REFRESH_INTERVAL_S: f64 = 180.0;
pub const CODEX_CATALOG_MAX_REFRESH_INTERVAL_S: f64 = 3600.0;
pub const CODEX_VERSION_CACHE_TTL_S: f64 = 24.0 * 3600.0;

fn version_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\d+\.\d+\.\d+$").unwrap())
}

fn declared_context_window(row: &Map<String, Value>) -> Option<Value> {
    for field in ["context_window", "context_length"] {
        if let Some(val) = row.get(field) {
            if let Some(i) = as_exact_i64(val) {
                if i > 0 {
                    return Some(val.clone());
                }
            } else if let Some(u) = val.as_u64() {
                if u > 0 {
                    return Some(val.clone());
                }
            }
        }
    }
    None
}

/// Validate and normalize a Codex `/models` payload (exact port of `codex_catalog._normalise_models`).
pub fn normalise_codex_models(payload: &Value) -> Result<Vec<Value>, OAuthError> {
    let Some(raw_models) = payload
        .as_object()
        .and_then(|o| o.get("models"))
        .and_then(Value::as_array)
    else {
        return Err(OAuthError::value_error(
            "Codex model catalogue has no models array",
        ));
    };
    if raw_models.len() > 2000 {
        return Err(OAuthError::value_error(
            "Codex model catalogue exceeds model budget",
        ));
    }

    let mut rows: Vec<(i64, String, Value)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for (index, raw) in raw_models.iter().enumerate() {
        let Some(obj) = raw.as_object() else {
            continue;
        };
        let slug = py_str_or_empty(obj.get("slug")).trim().to_owned();
        if slug.is_empty() || !seen.insert(slug.clone()) {
            continue;
        }

        let mut modalities: Vec<String> = Vec::new();
        if let Some(raw_mods) = obj.get("input_modalities").and_then(Value::as_array) {
            for m in raw_mods {
                let s = py_str_or_empty(Some(m)).trim().to_ascii_lowercase();
                if !s.is_empty() && !modalities.contains(&s) {
                    modalities.push(s);
                }
            }
        }
        if modalities.is_empty() {
            modalities.push("text".to_owned());
        }

        let mut reasoning_levels: Vec<Value> = Vec::new();
        let mut seen_efforts: HashSet<String> = HashSet::new();
        if let Some(raw_levels) = obj
            .get("supported_reasoning_levels")
            .and_then(Value::as_array)
        {
            for level in raw_levels {
                let Some(lobj) = level.as_object() else {
                    continue;
                };
                let effort = py_str_or_empty(lobj.get("effort"))
                    .trim()
                    .to_ascii_lowercase();
                if effort.is_empty() || !seen_efforts.insert(effort.clone()) {
                    continue;
                }
                let mut item = Map::new();
                item.insert("effort".to_owned(), Value::String(effort));
                let desc = py_str_or_empty(lobj.get("description")).trim().to_owned();
                if !desc.is_empty() {
                    item.insert("description".to_owned(), Value::String(desc));
                }
                reasoning_levels.push(Value::Object(item));
                if reasoning_levels.len() > 32 {
                    return Err(OAuthError::value_error(
                        "Codex reasoning levels exceed profile budget",
                    ));
                }
            }
        }

        let priority = match obj.get("priority") {
            Some(Value::Number(n)) => n
                .as_i64()
                .or_else(|| n.as_f64().map(|f| f as i64))
                .unwrap_or(index as i64),
            Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(index as i64),
            Some(Value::Bool(b)) => i64::from(*b),
            _ => index as i64,
        };
        let raw_vis = py_str_or_empty(obj.get("visibility"))
            .trim()
            .to_ascii_lowercase();
        let visibility = if raw_vis.is_empty() || raw_vis == "list" {
            "list"
        } else {
            "hide"
        };
        let display_name = {
            let d = py_str_or_empty(obj.get("display_name")).trim().to_owned();
            if d.is_empty() {
                slug.clone()
            } else {
                d
            }
        };
        let description = py_str_or_empty(obj.get("description")).trim().to_owned();
        let supported_in_api = obj.get("supported_in_api").is_some_and(|v| match v {
            Value::Bool(b) => *b,
            Value::Number(n) => n.as_i64() != Some(0),
            Value::String(s) => !s.is_empty(),
            _ => false,
        });
        let default_reasoning_level = py_str_or_empty(obj.get("default_reasoning_level"))
            .trim()
            .to_ascii_lowercase();

        let mut inherited: Vec<Value> = obj
            .get("inherited_model_fields")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let window = declared_context_window(obj);
        if window.is_none()
            && !inherited
                .iter()
                .any(|v| v.as_str() == Some("context_window"))
        {
            inherited.push(Value::String("context_window".to_owned()));
        }

        let mut row_map = Map::new();
        row_map.insert("slug".to_owned(), Value::String(slug.clone()));
        row_map.insert("display_name".to_owned(), Value::String(display_name));
        row_map.insert("description".to_owned(), Value::String(description));
        row_map.insert(
            "visibility".to_owned(),
            Value::String(visibility.to_owned()),
        );
        row_map.insert("priority".to_owned(), Value::from(priority));
        row_map.insert("supported_in_api".to_owned(), Value::Bool(supported_in_api));
        row_map.insert(
            "default_reasoning_level".to_owned(),
            Value::String(default_reasoning_level),
        );
        row_map.insert(
            "supported_reasoning_levels".to_owned(),
            Value::Array(reasoning_levels),
        );
        row_map.insert(
            "input_modalities".to_owned(),
            Value::Array(modalities.into_iter().map(Value::String).collect()),
        );
        row_map.insert("inherited_model_fields".to_owned(), Value::Array(inherited));
        if let Some(w) = window {
            row_map.insert("context_window".to_owned(), w);
        }
        rows.push((priority, slug, Value::Object(row_map)));
    }

    if rows.is_empty() {
        return Err(OAuthError::value_error(
            "Codex model catalogue is empty after validation",
        ));
    }
    rows.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
    Ok(rows.into_iter().map(|(_, _, v)| v).collect())
}

/// Evaluate whether a live Codex `/models` payload establishes lossless registration evidence.
pub fn evaluate_registration_evidence(
    payload: &Value,
    rows: &[Value],
    fingerprint: &str,
) -> Option<Value> {
    if fingerprint.is_empty() {
        return None;
    }
    let raw_models = payload.as_object()?.get("models")?.as_array()?;
    if raw_models.len() != rows.len() {
        return None;
    }
    for row in raw_models {
        let slug = row.as_object()?.get("slug")?.as_str()?;
        if slug != slug.trim() {
            return None;
        }
    }
    let mut wires: Vec<String> = rows
        .iter()
        .filter_map(|r| r.as_object()?.get("slug")?.as_str().map(str::to_owned))
        .collect();
    wires.sort();
    wires.dedup();
    let mut visible_wires: Vec<String> = raw_models
        .iter()
        .filter_map(|r| {
            let obj = r.as_object()?;
            if obj.get("visibility").and_then(Value::as_str) == Some("list") {
                obj.get("slug").and_then(Value::as_str).map(str::to_owned)
            } else {
                None
            }
        })
        .collect();
    visible_wires.sort();
    visible_wires.dedup();
    Some(json!({
        "account_fingerprint": fingerprint,
        "wires": wires,
        "visible_wires": visible_wires,
    }))
}

/// True when registration history requires bypassing ETag 304 validation.
pub fn registration_requires_catalog(
    document: Option<&Value>,
    cache_models: &[Value],
    fingerprint: &str,
) -> bool {
    let Some(doc) = document.and_then(Value::as_object) else {
        return false;
    };
    let wires: HashSet<&str> = cache_models
        .iter()
        .filter_map(|r| r.as_object()?.get("slug")?.as_str())
        .collect();
    let mut pending: HashSet<&str> = HashSet::new();
    if let Some(histories) = doc.get("codex_seen_history").and_then(Value::as_array) {
        for row in histories.iter().filter_map(Value::as_object) {
            if row.get("complete").and_then(Value::as_bool) != Some(true)
                || row.get("account_fingerprint").and_then(Value::as_str) != Some(fingerprint)
            {
                continue;
            }
            let seen_wires: HashSet<&str> = row
                .get("wire_model_ids")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            if !wires.is_subset(&seen_wires) {
                return true;
            }
            if let Some(pw) = row.get("pending_wire_model_ids").and_then(Value::as_array) {
                for w in pw.iter().filter_map(Value::as_str) {
                    pending.insert(w);
                }
            }
        }
    }
    if pending.is_empty() {
        return false;
    }
    doc.get("models")
        .and_then(Value::as_array)
        .is_some_and(|models| {
            models.iter().filter_map(Value::as_object).any(|m| {
                m.get("creator_id").and_then(Value::as_str) == Some("openai")
                    && m.get("model_id")
                        .and_then(Value::as_str)
                        .is_some_and(|id| pending.contains(id))
                    && m.get("registration_state").and_then(Value::as_str) == Some("ready")
            })
        })
}

/// Build the public `codex_catalog_status` dict from cache + clock + last_error.
pub fn codex_catalog_status(cache: &Value, now: f64, last_error: &str) -> Value {
    let empty_vec: Vec<Value> = Vec::new();
    let cache_obj = cache.as_object();
    let rows = cache_obj
        .and_then(|c| c.get("models"))
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec);
    let has_rows = !rows.is_empty();
    let fetched_at_unix = cache_obj.and_then(|c| c.get("fetched_at_unix"));
    let age = match fetched_at_unix.and_then(|v| {
        v.as_f64()
            .or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))
    }) {
        Some(ts) if ts.is_finite() => (now - ts).max(0.0),
        _ => f64::INFINITY,
    };
    let version_stale = cache_obj
        .and_then(|c| c.get("client_version_stale"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let visible_count = rows
        .iter()
        .filter(|r| {
            r.as_object()
                .and_then(|o| o.get("visibility"))
                .and_then(Value::as_str)
                == Some("list")
        })
        .count();
    let updated_at = if has_rows {
        cache_obj
            .and_then(|c| c.get("fetched_at"))
            .cloned()
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    let etag = if has_rows {
        cache_obj
            .and_then(|c| c.get("etag"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    } else {
        String::new()
    };
    json!({
        "catalog_source": if has_rows { "remote_cache" } else { "static_fallback" },
        "catalog_updated_at": updated_at,
        "catalog_stale": has_rows && (version_stale || age > CODEX_CATALOG_TTL_S),
        "catalog_etag": etag,
        "catalog_model_count": rows.len(),
        "catalog_visible_model_count": visible_count,
        "catalog_error": last_error,
    })
}

/// Compute next polling backoff interval (`codex_catalog._next_refresh_interval`).
pub fn next_refresh_interval(current: f64, result: &Value, explicit_wake: bool) -> f64 {
    let obj = result.as_object();
    if obj.and_then(|o| o.get("skipped")).and_then(Value::as_str) == Some("not_authenticated") {
        return CODEX_CATALOG_MAX_REFRESH_INTERVAL_S;
    }
    if explicit_wake
        || obj
            .and_then(|o| o.get("catalog_changed"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
    {
        return CODEX_CATALOG_REFRESH_INTERVAL_S;
    }
    let ok = obj
        .and_then(|o| o.get("ok"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let doubled = current.max(CODEX_CATALOG_REFRESH_INTERVAL_S) * 2.0;
    if !ok {
        doubled.min(900.0)
    } else {
        doubled.min(CODEX_CATALOG_MAX_REFRESH_INTERVAL_S)
    }
}

/// Cap catalog poll wait to wake before Codex access token expiry (`_token_refresh_poll_interval`).
pub fn token_refresh_poll_interval(interval: f64, stored: Option<&Value>, now: f64) -> f64 {
    let Some(obj) = stored.and_then(Value::as_object) else {
        return interval;
    };
    let has_access = !py_str_or_empty(obj.get("access_token")).is_empty();
    let has_refresh = !py_str_or_empty(obj.get("refresh_token")).is_empty();
    let invalidated = obj
        .get("refresh_invalidated_at")
        .is_some_and(|v| !v.is_null() && v.as_f64() != Some(0.0) && v.as_bool() != Some(false));
    if !has_access || !has_refresh || invalidated {
        return interval;
    }
    let expires_at = safe_expiry_f64(obj.get("expire"));
    if expires_at <= 0.0 {
        return interval;
    }
    interval
        .min((expires_at - now - TOKEN_REFRESH_BUFFER_SECS).max(CODEX_CATALOG_REFRESH_INTERVAL_S))
}

/// Parse a dotted numeric version string into a comparable tuple.
pub fn parse_semver_tuple(version: &str) -> Result<Vec<u64>, OAuthError> {
    let mut parts = Vec::new();
    for part in version.split('.') {
        let num = part
            .parse::<u64>()
            .map_err(|_| OAuthError::value_error(format!("invalid version: {version:?}")))?;
        parts.push(num);
    }
    Ok(parts)
}

pub fn max_codex_version(a: &str, b: &str) -> String {
    match (parse_semver_tuple(a), parse_semver_tuple(b)) {
        (Ok(va), Ok(vb)) => {
            if vb > va {
                b.to_owned()
            } else {
                a.to_owned()
            }
        }
        _ => a.to_owned(),
    }
}

/// Evaluate a cached Codex npm version JSON record against the pinned floor and TTL.
pub fn evaluate_codex_version_cache(cached: Option<&Value>, floor: &str, now: f64) -> Value {
    let obj = cached.and_then(Value::as_object);
    let version = obj
        .map(|o| py_str_or_empty(o.get("version")))
        .unwrap_or_default();
    let valid = version_re().is_match(&version);
    let age = obj
        .and_then(|o| o.get("fetched_at_unix"))
        .and_then(|v| {
            v.as_f64()
                .or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))
        })
        .filter(|ts| ts.is_finite())
        .map(|ts| now - ts)
        .unwrap_or(f64::INFINITY);
    let remaining = if valid && age.is_finite() && (0.0..CODEX_VERSION_CACHE_TTL_S).contains(&age) {
        CODEX_VERSION_CACHE_TTL_S - age
    } else {
        0.0
    };
    let resolved = if valid {
        max_codex_version(floor, &version)
    } else {
        floor.to_owned()
    };
    json!({
        "version": resolved,
        "remaining": remaining,
        "valid": valid,
    })
}

pub fn validate_codex_version_string(version: &str) -> bool {
    version_re().is_match(version.trim())
}

pub fn codex_user_agent_for_version(resolved: &str) -> String {
    if resolved == CODEX_CLIENT_VERSION {
        CODEX_USER_AGENT.to_owned()
    } else {
        CODEX_USER_AGENT.replace(CODEX_CLIENT_VERSION, resolved)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalise_codex_models_sorts_dedupes_and_handles_context_window() {
        let payload = json!({
            "models": [
                {"slug": "gpt-5.6-luna", "priority": 2, "visibility": "list", "input_modalities": ["text", "image"]},
                {"slug": "gpt-5.5", "priority": 1, "visibility": "hide", "context_window": 272000,
                 "supported_reasoning_levels": [{"effort": "medium", "description": "Balanced"}]},
                {"slug": "gpt-5.5", "priority": 99}
            ]
        });
        let rows = normalise_codex_models(&payload).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["slug"], "gpt-5.5");
        assert_eq!(rows[0]["context_window"], 272000);
        assert_eq!(rows[1]["slug"], "gpt-5.6-luna");
        assert_eq!(rows[1]["inherited_model_fields"], json!(["context_window"]));
    }

    #[test]
    fn version_cache_prefers_higher_version_over_floor() {
        let res = evaluate_codex_version_cache(
            Some(&json!({"version": "0.150.0", "fetched_at_unix": 1000.0})),
            "0.146.0",
            1100.0,
        );
        assert_eq!(res["version"], "0.150.0");
        assert!(res["remaining"].as_f64().unwrap() > 80_000.0);
    }
}
