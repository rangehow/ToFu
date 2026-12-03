//! Model-entry identity pools, official OpenAI normalization, native compaction
//! dialect classification, and measured-speed fast-tier verdicts.
//!
//! Pure-Rust authority for:
//!   - `lib/llm_dispatch/model_entry.py`
//!   - `lib/llm_dispatch/openai_provider.py`
//!   - `lib/llm_dispatch/compaction_policy.py`
//!   - `lib/llm_dispatch/measured_speed.py`

use std::collections::{BTreeMap, BTreeSet, HashSet};

use serde_json::{json, Map, Value};

use crate::url::parse_url;

// ── model_entry ──

pub fn clean_ids(value: Option<&Value>) -> Vec<String> {
    let Some(val) = value else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut push_one = |s: &str| {
        let trimmed = s.trim();
        if !trimmed.is_empty() && seen.insert(trimmed.to_owned()) {
            out.push(trimmed.to_owned());
        }
    };
    match val {
        Value::String(s) => push_one(s),
        Value::Array(arr) => {
            for item in arr {
                if let Some(s) = item.as_str() {
                    push_one(s);
                }
            }
        }
        _ => {}
    }
    out
}

pub fn has_explicit_pool(entry: &Value) -> bool {
    entry
        .as_object()
        .is_some_and(|obj| !clean_ids(obj.get("request_ids")).is_empty())
}

pub fn resolve_request_ids(entry: &Value, cell: Option<&Value>) -> Vec<String> {
    let Some(entry_obj) = entry.as_object() else {
        return Vec::new();
    };
    let model_id = entry_obj
        .get("model_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let cell_obj = cell.and_then(Value::as_object);

    let cell_explicit = cell_obj
        .map(|c| clean_ids(c.get("request_ids")))
        .unwrap_or_default();
    let explicit = if !cell_explicit.is_empty() {
        cell_explicit
    } else {
        clean_ids(entry_obj.get("request_ids"))
    };

    let mut pool = if !explicit.is_empty() {
        explicit
    } else {
        let aliases = if let Some(c) = cell_obj {
            if c.contains_key("aliases") {
                clean_ids(c.get("aliases"))
            } else {
                clean_ids(entry_obj.get("aliases"))
            }
        } else {
            clean_ids(entry_obj.get("aliases"))
        };
        let mut combined = Vec::with_capacity(aliases.len() + 1);
        combined.push(Value::String(model_id.to_owned()));
        for a in aliases {
            combined.push(Value::String(a));
        }
        clean_ids(Some(&Value::Array(combined)))
    };

    let disabled: HashSet<String> = cell_obj
        .map(|c| clean_ids(c.get("disabled_ids")).into_iter().collect())
        .unwrap_or_default();
    if !disabled.is_empty() {
        pool.retain(|mid| !disabled.contains(mid));
    }
    pool
}

pub fn routing_group(entry: &Value) -> BTreeSet<String> {
    let Some(entry_obj) = entry.as_object() else {
        return BTreeSet::new();
    };
    let mut group = BTreeSet::new();
    let model_id = entry_obj
        .get("model_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if !model_id.is_empty() {
        group.insert(model_id.to_owned());
    }
    for id in resolve_request_ids(entry, None) {
        if !id.is_empty() {
            group.insert(id);
        }
    }
    if let Some(cells) = entry_obj.get("key_access").and_then(Value::as_object) {
        for cell in cells.values() {
            let Some(c_obj) = cell.as_object() else {
                continue;
            };
            let mut stripped: Map<String, Value> = c_obj.clone();
            stripped.remove("disabled_ids");
            for id in resolve_request_ids(entry, Some(&Value::Object(stripped))) {
                if !id.is_empty() {
                    group.insert(id);
                }
            }
        }
    }
    group
}

// ── openai_provider ──

pub fn is_official_openai_provider(provider: &Value) -> bool {
    let Some(obj) = provider.as_object() else {
        return false;
    };
    if obj.get("oauth").and_then(Value::as_str) == Some("codex") {
        return false;
    }
    let raw_url = obj
        .get("base_url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if raw_url.is_empty() {
        return false;
    }
    let parsed = parse_url(raw_url);
    if parsed.port_invalid {
        return false;
    }
    parsed.hostname.as_deref() == Some("api.openai.com")
}

pub fn normalize_official_openai_provider(provider: &Value) -> Value {
    let Some(obj) = provider.as_object() else {
        return Value::Object(Map::new());
    };
    let mut normalized = Value::Object(obj.clone());
    if !is_official_openai_provider(&normalized) {
        return normalized;
    }
    let norm_obj = normalized.as_object_mut().unwrap();
    norm_obj.insert("protocol".into(), Value::String("responses".into()));
    norm_obj.insert("responses_profile".into(), Value::String("openai".into()));

    if let Some(Value::Array(models)) = norm_obj.get("models").cloned() {
        let mut result = Vec::new();
        let mut seen = HashSet::new();
        for raw_model in models {
            let Some(mut m_obj) = raw_model.as_object().cloned() else {
                continue;
            };
            if m_obj.get("model_id").and_then(Value::as_str) == Some("gpt-5.6-pro") {
                m_obj.insert("model_id".into(), Value::String("gpt-5.6".into()));
            }
            if let Some(Value::Array(aliases)) = m_obj.get("aliases").cloned() {
                let rewritten: Vec<Value> = aliases
                    .into_iter()
                    .map(|v| {
                        if v.as_str() == Some("gpt-5.6-pro") {
                            Value::String("gpt-5.6".into())
                        } else {
                            v
                        }
                    })
                    .collect();
                m_obj.insert("aliases".into(), Value::Array(rewritten));
            }
            let Some(mid) = m_obj.get("model_id").and_then(Value::as_str) else {
                continue;
            };
            if mid.is_empty() || !seen.insert(mid.to_owned()) {
                continue;
            }
            result.push(Value::Object(m_obj));
        }
        norm_obj.insert("models".into(), Value::Array(result));
    }
    normalized
}

// ── compaction_policy ──

pub const OPENAI_RESPONSES_COMPACTION: &str = "openai_responses";
pub const ANTHROPIC_MESSAGES_COMPACTION: &str = "anthropic_messages";

pub fn is_official_anthropic_api(base_url: &str) -> bool {
    let parsed = parse_url(base_url);
    !parsed.port_invalid && parsed.hostname.as_deref() == Some("api.anthropic.com")
}

pub fn supports_anthropic_compaction_model(model: &str) -> bool {
    let normalized = model.to_lowercase().replace('.', "-");
    const MARKERS: [&str; 8] = [
        "fable-5",
        "mythos-5",
        "opus-5",
        "sonnet-5",
        "opus-4-6",
        "opus-4-7",
        "opus-4-8",
        "sonnet-4-6",
    ];
    MARKERS.iter().any(|marker| normalized.contains(marker))
}

pub fn native_compaction_mode_for_route(
    protocol: &str,
    model: &str,
    responses_profile: &str,
    base_url: &str,
    oauth: &str,
    is_official_gpt56: bool,
) -> &'static str {
    let wire = {
        let trimmed = protocol.trim();
        if trimmed.is_empty() {
            "openai".to_owned()
        } else {
            trimmed.to_ascii_lowercase()
        }
    };
    let oauth_kind = oauth.trim().to_ascii_lowercase();
    if !oauth_kind.is_empty() {
        return "";
    }
    if wire == "responses" {
        if responses_profile.trim().eq_ignore_ascii_case("openai") && is_official_gpt56 {
            return OPENAI_RESPONSES_COMPACTION;
        }
        return "";
    }
    if wire == "anthropic"
        && is_official_anthropic_api(base_url)
        && supports_anthropic_compaction_model(model)
    {
        return ANTHROPIC_MESSAGES_COMPACTION;
    }
    ""
}

// ── measured_speed ──

pub fn median_f64(values: &[f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let n = sorted.len();
    if n % 2 == 1 {
        Some(sorted[n / 2])
    } else {
        Some((sorted[n / 2 - 1] + sorted[n / 2]) / 2.0)
    }
}

/// Compute `{logical_model: {"output_tokens_per_second": f64, "fast": bool}}`
/// from `(logical_model, throughput_ema)` pairs.
pub fn measured_speed_evidence(samples: &[(String, f64)]) -> Value {
    let mut by_model: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    for (identity, throughput) in samples {
        if *throughput > 0.0 && throughput.is_finite() {
            by_model
                .entry(identity.clone())
                .or_default()
                .push(*throughput);
        }
    }
    let speeds: BTreeMap<String, f64> = by_model
        .into_iter()
        .filter_map(|(model, vals)| median_f64(&vals).map(|m| (model, m)))
        .collect();
    if speeds.is_empty() {
        return Value::Object(Map::new());
    }
    let all_speeds: Vec<f64> = speeds.values().copied().collect();
    let reference = median_f64(&all_speeds).unwrap_or(0.0);
    let mut out = Map::new();
    for (model, speed) in speeds {
        out.insert(
            model,
            json!({
                "output_tokens_per_second": speed,
                "fast": speed > reference,
            }),
        );
    }
    Value::Object(out)
}

/// Validate a pluggable body-dialect key against built-in `THINKING_FORMATS` and existing plugins.
pub fn validate_dialect_key(key: &Value, existing_keys: &[String], replace: bool) -> Value {
    let Some(s) = key.as_str() else {
        return json!({
            "ok": false,
            "reason": "invalid_key",
            "is_builtin": false,
        });
    };
    if crate::slot::is_builtin_thinking_format(s) {
        return json!({
            "ok": false,
            "reason": "builtin_collision",
            "is_builtin": true,
        });
    }
    if s.is_empty() {
        return json!({
            "ok": false,
            "reason": "invalid_key",
            "is_builtin": false,
        });
    }
    if !replace && existing_keys.iter().any(|k| k == s) {
        return json!({
            "ok": false,
            "reason": "duplicate",
            "is_builtin": false,
        });
    }
    json!({
        "ok": true,
        "reason": "ok",
        "is_builtin": false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_entry_pools_and_routing_group() {
        let legacy =
            json!({"model_id": "claude-opus-5", "aliases": ["yuju-opus-5", "claude-opus-5"]});
        assert!(!has_explicit_pool(&legacy));
        assert_eq!(
            resolve_request_ids(&legacy, None),
            vec!["claude-opus-5", "yuju-opus-5"]
        );
        let explicit = json!({
            "model_id": "claude-opus-5",
            "request_ids": ["wire-a", "wire-b"],
            "key_access": {"0": {"disabled_ids": ["wire-a"]}}
        });
        assert!(has_explicit_pool(&explicit));
        assert_eq!(
            resolve_request_ids(&explicit, Some(&json!({"disabled_ids": ["wire-a"]}))),
            vec!["wire-b"]
        );
        let grp = routing_group(&explicit);
        assert!(grp.contains("claude-opus-5"));
        assert!(grp.contains("wire-a"));
        assert!(grp.contains("wire-b"));
    }

    #[test]
    fn official_openai_migration_rewrites_gpt56_pro() {
        let prov = json!({
            "base_url": "https://api.openai.com/v1",
            "models": [
                {"model_id": "gpt-5.6-pro", "aliases": ["gpt-5.6-pro"]},
                {"model_id": "gpt-5.6"}
            ]
        });
        let norm = normalize_official_openai_provider(&prov);
        assert_eq!(norm["protocol"], json!("responses"));
        assert_eq!(norm["responses_profile"], json!("openai"));
        assert_eq!(norm["models"].as_array().unwrap().len(), 1);
        assert_eq!(norm["models"][0]["model_id"], json!("gpt-5.6"));
    }

    #[test]
    fn measured_speed_marks_above_median_fast() {
        let ev = measured_speed_evidence(&[
            ("slow".into(), 20.0),
            ("mid".into(), 50.0),
            ("fast".into(), 120.0),
        ]);
        assert_eq!(ev["slow"]["fast"], json!(false));
        assert_eq!(ev["mid"]["fast"], json!(false));
        assert_eq!(ev["fast"]["fast"], json!(true));
    }
}
