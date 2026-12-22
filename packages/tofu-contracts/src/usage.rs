//! Canonical LLM provider usage cache-convention classifier shared across
//! cost accounting, billing, OAuth account usage, engine streaming, and
//! orchestration.
//!
//! Single authority preventing semantic drift where OpenAI Responses / Codex
//! OAuth payloads (`input_tokens` + `input_tokens_details.cached_tokens`) were
//! misclassified as Anthropic residual input and double-counted.

use serde_json::{Map, Value};

use crate::py_compat::py_truthy;

const ANTHROPIC_RESIDUAL_KEYS: &[&str] = &[
    "cache_creation_input_tokens",
    "cache_read_input_tokens",
    "cache_creation",
];

fn coerce_usage_int(value: &Value) -> Option<i64> {
    match value {
        Value::Bool(flag) => Some(i64::from(*flag)),
        Value::Number(num) => num
            .as_i64()
            .or_else(|| num.as_u64().and_then(|u| i64::try_from(u).ok()))
            .or_else(|| {
                num.as_f64()
                    .filter(|f| f.is_finite())
                    .map(|f| f.trunc() as i64)
            }),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn int_or_zero(value: Option<&Value>) -> i64 {
    match value {
        Some(v) if py_truthy(v) => coerce_usage_int(v).unwrap_or(0),
        _ => 0,
    }
}

/// Extract cached prompt/input token count from flat aliases or nested
/// `prompt_tokens_details` / `input_tokens_details`.
pub fn nested_cached(u_map: &Map<String, Value>) -> i64 {
    for k in [
        "cached_tokens",
        "effectiveCachedTokens",
        "prompt_cache_hit_tokens",
        "cached_content_token_count",
        "cachedContentTokenCount",
        "cacheReadTokens",
    ] {
        if let Some(v) = u_map.get(k) {
            if py_truthy(v) {
                if let Some(n) = coerce_usage_int(v) {
                    return n;
                }
            }
        }
    }
    for parent_key in ["prompt_tokens_details", "input_tokens_details"] {
        if let Some(Value::Object(details)) = u_map.get(parent_key) {
            if let Some(v) = details.get("cached_tokens") {
                if py_truthy(v) {
                    return coerce_usage_int(v).unwrap_or(0);
                }
            }
        }
    }
    0
}

/// Classify whether a usage map reports residual uncached input (`"anthropic"`)
/// or total inclusive prompt/input tokens (`"openai"`).
pub fn usage_cache_convention_map(u_map: &Map<String, Value>) -> &'static str {
    if ANTHROPIC_RESIDUAL_KEYS
        .iter()
        .any(|k| u_map.get(*k).is_some_and(|v| !v.is_null()))
    {
        return "anthropic";
    }
    if u_map.get("prompt_tokens").is_some_and(|v| !v.is_null()) {
        let cr_primary = int_or_zero(u_map.get("cache_read_tokens"));
        let cached = if cr_primary != 0 {
            cr_primary
        } else {
            nested_cached(u_map)
        };
        let written = int_or_zero(u_map.get("cache_write_tokens"));
        let prompt = int_or_zero(u_map.get("prompt_tokens"));
        if cached.saturating_add(written) > prompt {
            return "anthropic";
        }
        return "openai";
    }
    // OpenAI Responses / Codex raw usage uses `input_tokens` (total prompt)
    // together with `input_tokens_details` rather than Anthropic residual keys.
    if u_map.get("input_tokens").is_some_and(|v| !v.is_null()) {
        if u_map
            .get("input_tokens_details")
            .is_some_and(Value::is_object)
        {
            let cached = nested_cached(u_map);
            let written = int_or_zero(u_map.get("cache_write_tokens"));
            let prompt = int_or_zero(u_map.get("input_tokens"));
            return if cached.saturating_add(written) > prompt {
                "anthropic"
            } else {
                "openai"
            };
        }
        return "anthropic";
    }
    // Rust TurnUsageTotals camelCase projections record total input in `inputTokens`.
    if u_map.get("inputTokens").is_some_and(|v| !v.is_null()) {
        let cached = int_or_zero(u_map.get("cacheReadTokens"));
        let written = int_or_zero(u_map.get("cacheWriteTokens"));
        let prompt = int_or_zero(u_map.get("inputTokens"));
        if cached.saturating_add(written) > prompt {
            return "anthropic";
        }
        return "openai";
    }
    // Gemini camelCase usage (`promptTokenCount` + `cachedContentTokenCount`) is inclusive.
    if u_map.get("promptTokenCount").is_some_and(|v| !v.is_null()) {
        let cached = nested_cached(u_map);
        let prompt = int_or_zero(u_map.get("promptTokenCount"));
        if cached > prompt {
            return "anthropic";
        }
        return "openai";
    }
    "openai"
}

/// Classify whether a JSON usage value reports residual uncached input
/// (`"anthropic"`) or total inclusive prompt/input tokens (`"openai"`).
pub fn usage_cache_convention(usage: &Value) -> &'static str {
    let Some(u_map) = usage.as_object() else {
        return "openai";
    };
    usage_cache_convention_map(u_map)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn openai_responses_and_codex_cached_tokens_are_inclusive_openai_convention() {
        let responses_usage = json!({
            "input_tokens": 1000,
            "output_tokens": 200,
            "input_tokens_details": { "cached_tokens": 800 }
        });
        assert_eq!(usage_cache_convention(&responses_usage), "openai");
        assert_eq!(nested_cached(responses_usage.as_object().unwrap()), 800);
    }

    #[test]
    fn anthropic_residual_and_overflow_guards_behave_consistently() {
        let anthropic_usage = json!({
            "input_tokens": 100,
            "cache_read_input_tokens": 800,
            "output_tokens": 50
        });
        assert_eq!(usage_cache_convention(&anthropic_usage), "anthropic");

        let camel = json!({
            "inputTokens": 1000,
            "cacheReadTokens": 600,
            "cacheWriteTokens": 200
        });
        assert_eq!(usage_cache_convention(&camel), "openai");

        let huge = json!({
            "prompt_tokens": 100,
            "cache_read_tokens": i64::MAX,
            "cache_write_tokens": 10
        });
        assert_eq!(usage_cache_convention(&huge), "anthropic");
    }
}
