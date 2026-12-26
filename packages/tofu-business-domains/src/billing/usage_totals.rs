//! Usage map normalization and overflow-safe token total calculation for billing
//! request invoices (aligned with `tofu-core-utils/src/cost_engine.rs`).

use std::collections::HashMap;

use serde_json::{json, Map, Value};

const USAGE_ALIASES: &[(&str, &[&str])] = &[
    (
        "input",
        &[
            "prompt_tokens",
            "input_tokens",
            "inputTokens",
            "promptTokenCount",
        ],
    ),
    (
        "output",
        &[
            "completion_tokens",
            "output_tokens",
            "outputTokens",
            "candidatesTokenCount",
        ],
    ),
    (
        "cache_write",
        &[
            "cache_write_tokens",
            "cache_creation_input_tokens",
            "cacheWriteTokens",
        ],
    ),
    (
        "cache_read",
        &[
            "cache_read_tokens",
            "cache_read_input_tokens",
            "cached_tokens",
            "effectiveCachedTokens",
            "prompt_cache_hit_tokens",
            "cached_content_token_count",
            "cachedContentTokenCount",
            "cacheReadTokens",
        ],
    ),
    (
        "thinking",
        &[
            "reasoning_tokens",
            "thinking_tokens",
            "thinkingTokens",
            "thoughtsTokenCount",
        ],
    ),
];

const USAGE_NESTED_ALIASES: &[(&str, &[(&str, &str)])] = &[
    (
        "cache_read",
        &[
            ("prompt_tokens_details", "cached_tokens"),
            ("input_tokens_details", "cached_tokens"),
        ],
    ),
    (
        "cache_write",
        &[
            ("prompt_tokens_details", "cache_write_tokens"),
            ("prompt_tokens_details", "cache_creation_input_tokens"),
            ("input_tokens_details", "cache_write_tokens"),
            ("input_tokens_details", "cache_creation_input_tokens"),
        ],
    ),
    (
        "thinking",
        &[
            ("completion_tokens_details", "reasoning_tokens"),
            ("output_tokens_details", "reasoning_tokens"),
        ],
    ),
];

fn coerce_usage_int_strict(v: &Value) -> Option<i64> {
    match v {
        Value::Bool(_) | Value::Null | Value::Array(_) | Value::Object(_) => None,
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                if i >= 0 {
                    Some(i)
                } else {
                    None
                }
            } else if let Some(f) = n.as_f64() {
                if f.is_finite() && f >= 0.0 && f.fract() == 0.0 && f <= (i64::MAX as f64) {
                    Some(f as i64)
                } else {
                    None
                }
            } else {
                None
            }
        }
        Value::String(s) => {
            let parsed = s.trim().parse::<i64>().ok()?;
            if parsed >= 0 {
                Some(parsed)
            } else {
                None
            }
        }
    }
}

fn coerce_int_loose(v: Option<&Value>) -> i64 {
    match v {
        None | Some(Value::Null) => 0,
        Some(Value::Bool(b)) => i64::from(*b),
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    }
}

pub(crate) fn value_is_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().unwrap_or(0.0) != 0.0,
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

fn normalize_usage_map(usage: &Map<String, Value>) -> HashMap<&'static str, i64> {
    let mut out: HashMap<&'static str, i64> = HashMap::new();
    for (canon, keys) in USAGE_ALIASES {
        let mut chosen: Option<&Value> = None;
        for k in *keys {
            if let Some(v) = usage.get(*k) {
                if value_is_truthy(v) {
                    chosen = Some(v);
                    break;
                }
            }
        }
        out.insert(*canon, coerce_int_loose(chosen));
    }
    for (canon, paths) in USAGE_NESTED_ALIASES {
        if *out.get(*canon).unwrap_or(&0) != 0 {
            continue;
        }
        for (parent_key, child_key) in *paths {
            if let Some(parent) = usage.get(*parent_key).and_then(Value::as_object) {
                if let Some(v) = parent.get(*child_key) {
                    if value_is_truthy(v) {
                        out.insert(*canon, coerce_int_loose(Some(v)));
                        break;
                    }
                }
            }
        }
    }
    out
}

fn usage_cache_convention(usage: &Map<String, Value>) -> &'static str {
    tofu_contracts::usage::usage_cache_convention_map(usage)
}

pub(crate) fn observed_usage_totals(usage: &Value, require_valid_cache: bool) -> (i64, bool) {
    let Some(orig) = usage.as_object() else {
        return (0, false);
    };
    let mut clean = orig.clone();
    let mut known: HashMap<&'static str, bool> = HashMap::new();
    let mut cache_valid = true;
    for (canon, keys) in USAGE_ALIASES {
        let mut present = false;
        let mut valid = true;
        for k in *keys {
            if let Some(val) = clean.get(*k).cloned() {
                if let Some(parsed) = coerce_usage_int_strict(&val) {
                    present = true;
                    clean.insert((*k).to_owned(), json!(parsed));
                } else {
                    valid = false;
                    clean.insert((*k).to_owned(), json!(0));
                }
            }
        }
        if let Some((_, paths)) = USAGE_NESTED_ALIASES.iter().find(|(c, _)| c == canon) {
            for (parent_key, child_key) in *paths {
                if let Some(Value::Object(mut parent_map)) = clean.get(*parent_key).cloned() {
                    if let Some(val) = parent_map.get(*child_key).cloned() {
                        if let Some(parsed) = coerce_usage_int_strict(&val) {
                            present = true;
                            parent_map.insert((*child_key).to_owned(), json!(parsed));
                        } else {
                            valid = false;
                            parent_map.insert((*child_key).to_owned(), json!(0));
                        }
                        clean.insert((*parent_key).to_owned(), Value::Object(parent_map));
                    }
                }
            }
        }
        known.insert(*canon, present && valid);
        if *canon == "cache_write" || *canon == "cache_read" {
            cache_valid = cache_valid && valid;
        }
    }
    let normalized = normalize_usage_map(&clean);
    let inp = *normalized.get("input").unwrap_or(&0);
    let cw = *normalized.get("cache_write").unwrap_or(&0);
    let cr = *normalized.get("cache_read").unwrap_or(&0);
    let output = *normalized.get("output").unwrap_or(&0);
    let conv = usage_cache_convention(&clean);
    let mut overflowed = false;
    let total_input = if cw == 0 && cr == 0 {
        inp
    } else if conv == "anthropic" {
        let res_inp = if let Some(native) = clean.get("input_tokens") {
            if !native.is_null() {
                coerce_int_loose(Some(native))
            } else {
                inp
            }
        } else {
            inp
        };
        match res_inp.checked_add(cw).and_then(|v| v.checked_add(cr)) {
            Some(sum) => sum,
            None => {
                overflowed = true;
                i64::MAX
            }
        }
    } else if inp == 0 {
        match cw.checked_add(cr) {
            Some(sum) => sum,
            None => {
                overflowed = true;
                i64::MAX
            }
        }
    } else {
        inp
    };
    let total_tokens = match total_input.max(0).checked_add(output.max(0)) {
        Some(sum) => sum,
        None => {
            overflowed = true;
            i64::MAX
        }
    };
    let cache_fallback = inp == 0 && (cr != 0 || cw != 0);
    let caches_needed = conv == "anthropic";
    let complete = !overflowed
        && *known.get("input").unwrap_or(&false)
        && *known.get("output").unwrap_or(&false)
        && !cache_fallback
        && (cache_valid || (!caches_needed && !require_valid_cache));
    (total_tokens, complete)
}
