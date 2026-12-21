//! Pure-Rust ports of `packages/tofu-core-utils/src/cost_engine.rs` (cost arithmetic, usage normalization,
//! Responses evidence, cache convention detection) and `packages/tofu-core-utils/src`.

#![forbid(unsafe_code)]

use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Number, Value};

use crate::error::{CoreError, CoreResult};
use crate::pycompat::{py_eq, py_str, py_strip, py_truthy, strict_int};

pub const DEFAULT_USD_CNY_RATE: f64 = 7.25;
pub const ANTHROPIC_CACHE_WRITE_1H_MUL: f64 = 2.0;
pub const RESPONSES_INPUT_USAGE_KEY: &str = "_wire_responses_input_usage";

const INPUT_ALIASES: &[&str] = &[
    "prompt_tokens",
    "input_tokens",
    "inputTokens",
    "promptTokenCount",
];
const OUTPUT_ALIASES: &[&str] = &[
    "completion_tokens",
    "output_tokens",
    "outputTokens",
    "candidatesTokenCount",
];
const CACHE_WRITE_ALIASES: &[&str] = &[
    "cache_write_tokens",
    "cache_creation_input_tokens",
    "cacheWriteTokens",
];
const CACHE_READ_ALIASES: &[&str] = &[
    "cache_read_tokens",
    "cache_read_input_tokens",
    "cached_tokens",
    "effectiveCachedTokens",
    "prompt_cache_hit_tokens",
    "cached_content_token_count",
    "cachedContentTokenCount",
    "cacheReadTokens",
];
const THINKING_ALIASES: &[&str] = &[
    "reasoning_tokens",
    "thinking_tokens",
    "thinkingTokens",
    "thoughtsTokenCount",
];

const USAGE_KEY_ALIASES: &[(&str, &[&str])] = &[
    ("input", INPUT_ALIASES),
    ("output", OUTPUT_ALIASES),
    ("cache_write", CACHE_WRITE_ALIASES),
    ("cache_read", CACHE_READ_ALIASES),
    ("thinking", THINKING_ALIASES),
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

const ADDITIVE_USAGE_DETAILS: &[&str] = &[
    "prompt_tokens_details",
    "completion_tokens_details",
    "input_tokens_details",
    "output_tokens_details",
    "cache_creation",
];

const ANTHROPIC_RESIDUAL_KEYS: &[&str] =
    &["cache_read_input_tokens", "cache_creation_input_tokens"];

const RESPONSES_COUNTER_FIELDS: &[&str] = &["input_tokens", "cache_read", "cache_write"];
const RESPONSES_COUNTER_STATUSES: &[&str] =
    &["missing", "null", "invalid", "unverified", "observed"];

const POPULATION_KEYS: &[&str] = &[
    "inputTokens",
    "outputTokens",
    "totalInputTokens",
    "cacheReadTokens",
    "cacheWriteTokens",
];

const COMPONENT_KEYS: &[&str] = &[
    "inputCostCny",
    "outputCostCny",
    "cacheReadCostCny",
    "cacheWriteCostCny",
];

const AGGREGATE_PRICE_KEYS: &[&str] = &[
    "inputCostUsd",
    "outputCostUsd",
    "cacheWriteCostUsd",
    "cacheReadCostUsd",
    "inputCostCny",
    "outputCostCny",
    "cacheWriteCostCny",
    "cacheReadCostCny",
    "cacheSavingsUsd",
    "cacheSavingsCny",
    "pricingSource",
];

/// Python `round(value * 10**places) / 10**places` (IEEE round-half-to-even).
pub fn py_round(value: f64, places: i32) -> f64 {
    let factor = 10_f64.powi(places);
    let out = (value * factor).round_ties_even() / factor;
    if out == 0.0 {
        0.0
    } else {
        out
    }
}

/// Exact floating-point summation matching Python `math.fsum` (Shewchuk's algorithm).
pub fn py_fsum(values: &[f64]) -> f64 {
    let mut partials: Vec<f64> = Vec::new();
    for &raw_x in values {
        if !raw_x.is_finite() {
            return values.iter().copied().sum();
        }
        let mut x = raw_x;
        let mut i = 0usize;
        for idx in 0..partials.len() {
            let mut y = partials[idx];
            if x.abs() < y.abs() {
                std::mem::swap(&mut x, &mut y);
            }
            let hi = x + y;
            let lo = y - (hi - x);
            if lo != 0.0 {
                partials[i] = lo;
                i += 1;
            }
            x = hi;
        }
        partials.truncate(i);
        partials.push(x);
    }
    let mut n = partials.len();
    let mut hi = 0.0_f64;
    if n > 0 {
        n -= 1;
        hi = partials[n];
        while n > 0 {
            n -= 1;
            let x = hi;
            let y = partials[n];
            hi = x + y;
            let lo = y - (hi - x);
            if lo != 0.0 {
                if n > 0 {
                    let prev = partials[n - 1];
                    if (lo < 0.0 && prev < 0.0) || (lo > 0.0 && prev > 0.0) {
                        let y2 = lo * 2.0;
                        let x2 = hi + y2;
                        if y2 == x2 - hi {
                            hi = x2;
                        }
                    }
                }
                break;
            }
        }
    }
    hi
}

fn py_int_coerce(val: &Value) -> Option<i64> {
    match val {
        Value::Null => Some(0),
        Value::Bool(b) => Some(if *b { 1 } else { 0 }),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(i)
            } else if let Some(u) = n.as_u64() {
                i64::try_from(u).ok()
            } else if let Some(f) = n.as_f64() {
                if f.is_finite() {
                    Some(f.trunc() as i64)
                } else {
                    None
                }
            } else {
                None
            }
        }
        Value::String(s) => {
            let trimmed = py_strip(s);
            if trimmed.is_empty() {
                return None;
            }
            trimmed.parse::<i64>().ok()
        }
        _ => None,
    }
}

fn py_int_or_zero(val: Option<&Value>) -> i64 {
    let Some(v) = val else {
        return 0;
    };
    if !py_truthy(v) {
        return 0;
    }
    py_int_coerce(v).unwrap_or(0)
}

fn is_nonneg_finite_num(v: &Value) -> bool {
    match v {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i >= 0
            } else if n.as_u64().is_some() {
                true
            } else {
                n.as_f64().is_some_and(|f| f.is_finite() && f >= 0.0)
            }
        }
        _ => false,
    }
}

fn as_nonneg_f64(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64().filter(|f| f.is_finite() && *f >= 0.0),
        _ => None,
    }
}

fn add_numeric_values(prev: &Value, val: &Value) -> Option<Value> {
    if let (Some(a), Some(b)) = (prev.as_i64(), val.as_i64()) {
        if let Some(sum) = a.checked_add(b) {
            return Some(Value::from(sum));
        }
    }
    if let (Some(a), Some(b)) = (prev.as_u64(), val.as_u64()) {
        if let Some(sum) = a.checked_add(b) {
            return Some(Value::from(sum));
        }
    }
    let a = prev.as_f64()?;
    let b = val.as_f64()?;
    let sum = a + b;
    if sum.is_finite() {
        Number::from_f64(sum).map(Value::Number)
    } else {
        None
    }
}

fn add_counts_into(dest: &mut Map<String, Value>, src: &Map<String, Value>) {
    for (key, value) in src {
        if key.starts_with('_') || !is_nonneg_finite_num(value) {
            continue;
        }
        let prev = match dest.get(key) {
            Some(p) if is_nonneg_finite_num(p) => p.clone(),
            _ => Value::from(0),
        };
        if let Some(combined) = add_numeric_values(&prev, value) {
            dest.insert(key.clone(), combined);
        }
    }
}

pub fn accumulate_usage_into(total: &mut Map<String, Value>, usage: &Value) {
    let Some(u_map) = usage.as_object() else {
        return;
    };
    add_counts_into(total, u_map);
    for key in ADDITIVE_USAGE_DETAILS {
        let Some(Value::Object(details)) = u_map.get(*key) else {
            continue;
        };
        let mut combined = total
            .get(*key)
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        add_counts_into(&mut combined, details);
        if !combined.is_empty() {
            total.insert((*key).into(), Value::Object(combined));
        }
    }
}

pub fn merge_usage_totals(base: &Value, extra: &Value) -> Map<String, Value> {
    let mut out = base.as_object().cloned().unwrap_or_default();
    accumulate_usage_into(&mut out, extra);
    out
}

pub fn normalize_usage(usage: &Value) -> Map<String, Value> {
    normalize_usage_custom(usage, None, None)
}

pub fn normalize_usage_custom(
    usage: &Value,
    custom_aliases: Option<&Map<String, Value>>,
    custom_nested: Option<&Map<String, Value>>,
) -> Map<String, Value> {
    let mut out = Map::new();
    let Some(u_map) = usage.as_object() else {
        for (canon, _) in USAGE_KEY_ALIASES {
            out.insert((*canon).into(), Value::from(0));
        }
        return out;
    };
    if u_map.is_empty() {
        for (canon, _) in USAGE_KEY_ALIASES {
            out.insert((*canon).into(), Value::from(0));
        }
        return out;
    }
    for (canon, default_keys) in USAGE_KEY_ALIASES {
        let mut chosen: Option<&Value> = None;
        if let Some(ca) = custom_aliases {
            if let Some(arr) = ca.get(*canon).and_then(Value::as_array) {
                for kv in arr {
                    if let Some(k) = kv.as_str() {
                        if let Some(v) = u_map.get(k) {
                            if py_truthy(v) {
                                chosen = Some(v);
                                break;
                            }
                        }
                    }
                }
            }
        } else {
            for k in *default_keys {
                if let Some(v) = u_map.get(*k) {
                    if py_truthy(v) {
                        chosen = Some(v);
                        break;
                    }
                }
            }
        }
        let coerced = chosen.and_then(py_int_coerce).unwrap_or(0);
        out.insert((*canon).into(), Value::from(coerced));
    }
    for (canon, default_paths) in USAGE_NESTED_ALIASES {
        if out.get(*canon).and_then(Value::as_i64).unwrap_or(0) != 0 {
            continue;
        }
        if let Some(cn) = custom_nested {
            if let Some(arr) = cn.get(*canon).and_then(Value::as_array) {
                for pair in arr {
                    let Some(pa) = pair.as_array() else {
                        continue;
                    };
                    let (Some(pk), Some(ck)) = (
                        pa.first().and_then(Value::as_str),
                        pa.get(1).and_then(Value::as_str),
                    ) else {
                        continue;
                    };
                    let Some(Value::Object(parent)) = u_map.get(pk) else {
                        continue;
                    };
                    let Some(v) = parent.get(ck) else {
                        continue;
                    };
                    if !py_truthy(v) {
                        continue;
                    }
                    if let Some(n) = py_int_coerce(v) {
                        out.insert((*canon).into(), Value::from(n));
                    }
                    break;
                }
            }
        } else {
            for (parent_key, child_key) in *default_paths {
                let Some(Value::Object(parent)) = u_map.get(*parent_key) else {
                    continue;
                };
                let Some(v) = parent.get(*child_key) else {
                    continue;
                };
                if !py_truthy(v) {
                    continue;
                }
                if let Some(n) = py_int_coerce(v) {
                    out.insert((*canon).into(), Value::from(n));
                }
                break;
            }
        }
    }
    out
}

fn reported_token_count(val: &Value) -> Option<i64> {
    strict_int(val).filter(|&n| n >= 0)
}

#[derive(Clone, Copy)]
enum FieldLookup<'a> {
    Present(&'a Value),
    Missing,
    NullParent,
    InvalidParent,
}

fn responses_usage_field<'a>(parent: FieldLookup<'a>, key: &str) -> FieldLookup<'a> {
    match parent {
        FieldLookup::Present(Value::Object(m)) => match m.get(key) {
            Some(v) => FieldLookup::Present(v),
            None => FieldLookup::Missing,
        },
        FieldLookup::Present(Value::Null) | FieldLookup::NullParent => FieldLookup::NullParent,
        FieldLookup::Missing => FieldLookup::Missing,
        FieldLookup::Present(_) | FieldLookup::InvalidParent => FieldLookup::InvalidParent,
    }
}

fn responses_counter(lookup: FieldLookup<'_>) -> (Option<i64>, &'static str) {
    match lookup {
        FieldLookup::Missing => (None, "missing"),
        FieldLookup::NullParent | FieldLookup::Present(Value::Null) => (None, "null"),
        FieldLookup::InvalidParent => (None, "invalid"),
        FieldLookup::Present(v) => match reported_token_count(v) {
            Some(c) => (Some(c), "observed"),
            None => (None, "invalid"),
        },
    }
}

pub fn responses_input_usage_evidence(response: &Value) -> Map<String, Value> {
    if response.is_null() {
        let mut status = Map::new();
        let mut out = Map::new();
        for f in RESPONSES_COUNTER_FIELDS {
            out.insert((*f).into(), Value::Null);
            status.insert((*f).into(), Value::String("unavailable".into()));
        }
        out.insert("status".into(), Value::Object(status));
        return out;
    }
    let root = FieldLookup::Present(response);
    let usage = responses_usage_field(root, "usage");
    let details = responses_usage_field(usage, "input_tokens_details");
    let (total, total_status) = responses_counter(responses_usage_field(usage, "input_tokens"));
    let mut status_map = Map::new();
    status_map.insert("input_tokens".into(), Value::String(total_status.into()));
    let mut evidence = Map::new();
    evidence.insert(
        "input_tokens".into(),
        total.map(Value::from).unwrap_or(Value::Null),
    );
    for (field, key) in [
        ("cache_read", "cached_tokens"),
        ("cache_write", "cache_write_tokens"),
    ] {
        let (mut count, mut status) = responses_counter(responses_usage_field(details, key));
        if let Some(c) = count {
            match total {
                None => {
                    count = None;
                    status = "unverified";
                }
                Some(t) if c > t => {
                    count = None;
                    status = "invalid";
                }
                _ => {}
            }
        }
        evidence.insert(field.into(), count.map(Value::from).unwrap_or(Value::Null));
        status_map.insert(field.into(), Value::String(status.into()));
    }
    evidence.insert("status".into(), Value::Object(status_map));
    evidence
}

pub fn is_responses_usage(usage: &Value) -> bool {
    let Some(u_map) = usage.as_object() else {
        return false;
    };
    if let Some(Value::Object(dispatch)) = u_map.get("_dispatch") {
        if let Some(proto) = dispatch.get("protocol").filter(|v| py_truthy(v)) {
            return proto.as_str() == Some("responses");
        }
    }
    u_map.contains_key(RESPONSES_INPUT_USAGE_KEY)
}

pub fn reported_responses_input_usage(usage: &Value) -> Option<Map<String, Value>> {
    if !is_responses_usage(usage) {
        return None;
    }
    let u_map = usage.as_object()?;
    let evidence = u_map.get(RESPONSES_INPUT_USAGE_KEY)?.as_object()?;
    let states = evidence.get("status")?.as_object()?;
    if states.len() != RESPONSES_COUNTER_FIELDS.len() {
        return None;
    }
    let total = evidence.get("input_tokens").and_then(reported_token_count);
    for field in RESPONSES_COUNTER_FIELDS {
        let state = states.get(*field)?.as_str()?;
        if !RESPONSES_COUNTER_STATUSES.contains(&state) || !evidence.contains_key(*field) {
            return None;
        }
        let count = &evidence[*field];
        if state == "observed" {
            let c = reported_token_count(count)?;
            let t = total?;
            if c > t {
                return None;
            }
        } else if !count.is_null() {
            return None;
        }
    }
    Some(evidence.clone())
}

pub fn observed_cache_read(usage: &Value) -> Option<i64> {
    let u_map = usage.as_object()?;
    if is_responses_usage(usage) {
        let ev = reported_responses_input_usage(usage)?;
        return ev.get("cache_read").and_then(strict_int);
    }
    let mut values: Vec<&Value> = Vec::new();
    for k in CACHE_READ_ALIASES {
        if let Some(v) = u_map.get(*k) {
            values.push(v);
        }
    }
    for (parent_key, child_key) in [
        ("prompt_tokens_details", "cached_tokens"),
        ("input_tokens_details", "cached_tokens"),
    ] {
        if let Some(Value::Object(parent)) = u_map.get(parent_key) {
            if let Some(v) = parent.get(child_key) {
                values.push(v);
            }
        }
    }
    let mut observed: Option<i64> = None;
    for value in values {
        let parsed = match value {
            Value::Number(n) => {
                if n.is_f64() {
                    continue;
                }
                n.as_i64()
            }
            Value::String(s) => py_strip(s).parse::<i64>().ok(),
            _ => continue,
        };
        let Some(count) = parsed else {
            continue;
        };
        if count < 0 {
            continue;
        }
        if count != 0 {
            return Some(count);
        }
        observed = Some(0);
    }
    observed
}

/// Presence of canonical usage counters after resolving the shared alias tables.
/// A key that is absent or `null` is unreported (`false`); a reported zero is `true`.
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct UsageFieldPresence {
    pub input: bool,
    pub output: bool,
    pub cache_read: bool,
    pub cache_write: bool,
}

fn canonical_field_reported(u_map: &Map<String, Value>, canonical: &str) -> bool {
    let Some((_, aliases)) = USAGE_KEY_ALIASES
        .iter()
        .find(|(name, _)| *name == canonical)
    else {
        return false;
    };
    if aliases
        .iter()
        .any(|key| u_map.get(*key).is_some_and(|value| !value.is_null()))
    {
        return true;
    }
    USAGE_NESTED_ALIASES
        .iter()
        .find(|(name, _)| *name == canonical)
        .is_some_and(|(_, nested)| {
            nested.iter().any(|(parent_key, child_key)| {
                u_map
                    .get(*parent_key)
                    .and_then(Value::as_object)
                    .and_then(|parent| parent.get(*child_key))
                    .is_some_and(|value| !value.is_null())
            })
        })
}

pub fn usage_field_presence(usage: &Value) -> UsageFieldPresence {
    let Some(u_map) = usage.as_object() else {
        return UsageFieldPresence::default();
    };
    UsageFieldPresence {
        input: canonical_field_reported(u_map, "input"),
        output: canonical_field_reported(u_map, "output"),
        cache_read: canonical_field_reported(u_map, "cache_read"),
        cache_write: canonical_field_reported(u_map, "cache_write"),
    }
}

pub fn canonicalize_usage_cache_keys(usage: &Value) -> Value {
    let Some(u_map) = usage.as_object() else {
        return usage.clone();
    };
    let norm = normalize_usage(usage);
    let cr = norm.get("cache_read").and_then(Value::as_i64).unwrap_or(0);
    let cw = norm.get("cache_write").and_then(Value::as_i64).unwrap_or(0);
    let mut out = u_map.clone();
    if cr != 0
        && !(out.get("cache_read_tokens").is_some_and(py_truthy)
            || out.get("cache_read_input_tokens").is_some_and(py_truthy))
    {
        out.insert("cache_read_tokens".into(), Value::from(cr));
    }
    if cw != 0
        && !(out.get("cache_write_tokens").is_some_and(py_truthy)
            || out
                .get("cache_creation_input_tokens")
                .is_some_and(py_truthy))
    {
        out.insert("cache_write_tokens".into(), Value::from(cw));
    }
    Value::Object(out)
}

fn nested_cached(u_map: &Map<String, Value>) -> i64 {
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
                if let Some(n) = py_int_coerce(v) {
                    return n;
                }
            }
        }
    }
    for parent_key in ["prompt_tokens_details", "input_tokens_details"] {
        if let Some(Value::Object(details)) = u_map.get(parent_key) {
            if let Some(v) = details.get("cached_tokens") {
                if py_truthy(v) {
                    return py_int_coerce(v).unwrap_or(0);
                }
            }
        }
    }
    0
}

pub fn usage_cache_convention(usage: &Value) -> &'static str {
    let Some(u_map) = usage.as_object() else {
        return "openai";
    };
    if ANTHROPIC_RESIDUAL_KEYS
        .iter()
        .any(|k| u_map.get(*k).is_some_and(|v| !v.is_null()))
    {
        return "anthropic";
    }
    if u_map.get("prompt_tokens").is_some_and(|v| !v.is_null()) {
        let cr_primary = py_int_or_zero(u_map.get("cache_read_tokens"));
        let cached = if cr_primary != 0 {
            cr_primary
        } else {
            nested_cached(u_map)
        };
        let written = py_int_or_zero(u_map.get("cache_write_tokens"));
        let prompt = py_int_or_zero(u_map.get("prompt_tokens"));
        if cached.saturating_add(written) > prompt {
            return "anthropic";
        }
        return "openai";
    }
    // OpenAI Responses raw usage uses `input_tokens` (total prompt) together
    // with `input_tokens_details` rather than Anthropic's residual keys.
    if u_map.get("input_tokens").is_some_and(|v| !v.is_null()) {
        if u_map
            .get("input_tokens_details")
            .is_some_and(Value::is_object)
        {
            let cached = nested_cached(u_map);
            let written = py_int_or_zero(u_map.get("cache_write_tokens"));
            let prompt = py_int_or_zero(u_map.get("input_tokens"));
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
        let cached = py_int_or_zero(u_map.get("cacheReadTokens"));
        let written = py_int_or_zero(u_map.get("cacheWriteTokens"));
        let prompt = py_int_or_zero(u_map.get("inputTokens"));
        if cached.saturating_add(written) > prompt {
            return "anthropic";
        }
        return "openai";
    }
    "openai"
}

fn anthropic_residual_input(usage: &Value, normalized_input: i64) -> i64 {
    let Some(u_map) = usage.as_object() else {
        return normalized_input;
    };
    if let Some(native) = u_map.get("input_tokens") {
        if !native.is_null() {
            if !py_truthy(native) {
                return 0;
            }
            if let Some(n) = py_int_coerce(native) {
                return n;
            }
        }
    }
    normalized_input
}

pub fn split_input_tokens(usage: &Value) -> (i64, i64) {
    let norm = normalize_usage(usage);
    let inp = norm.get("input").and_then(Value::as_i64).unwrap_or(0);
    let cw = norm.get("cache_write").and_then(Value::as_i64).unwrap_or(0);
    let cr = norm.get("cache_read").and_then(Value::as_i64).unwrap_or(0);
    if cw == 0 && cr == 0 {
        return (inp, inp);
    }
    if usage_cache_convention(usage) == "anthropic" {
        let residual = anthropic_residual_input(usage, inp);
        return (residual, residual + cw + cr);
    }
    let uncached = (inp - cw - cr).max(0);
    let mut total = inp;
    if total == 0 {
        total = cw + cr;
    }
    (uncached, total)
}

fn accept_observed_int(value: &Value) -> Option<i64> {
    match value {
        Value::Bool(_) => None,
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                (i >= 0).then_some(i)
            } else if let Some(u) = n.as_u64() {
                i64::try_from(u).ok()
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
        Value::String(s) => py_strip(s).parse::<i64>().ok().filter(|&i| i >= 0),
        _ => None,
    }
}

pub fn observed_usage_totals(usage: &Value, require_valid_cache: bool) -> (i64, bool) {
    let Some(u_map) = usage.as_object() else {
        return (0, false);
    };
    let mut clean = u_map.clone();
    let mut known: HashMap<&'static str, bool> = HashMap::new();
    let mut cache_valid = true;

    for (canon, flat_aliases) in USAGE_KEY_ALIASES {
        let mut present = false;
        let mut valid = true;
        for key in *flat_aliases {
            if let Some(val) = clean.get(*key).cloned() {
                if let Some(parsed) = accept_observed_int(&val) {
                    present = true;
                    clean.insert((*key).into(), Value::from(parsed));
                } else {
                    valid = false;
                    clean.insert((*key).into(), Value::from(0));
                }
            }
        }
        if let Some((_, nested)) = USAGE_NESTED_ALIASES.iter().find(|(c, _)| c == canon) {
            for (parent_key, child_key) in *nested {
                if let Some(Value::Object(mut parent_map)) = clean.get(*parent_key).cloned() {
                    if let Some(val) = parent_map.get(*child_key).cloned() {
                        if let Some(parsed) = accept_observed_int(&val) {
                            present = true;
                            parent_map.insert((*child_key).into(), Value::from(parsed));
                        } else {
                            valid = false;
                            parent_map.insert((*child_key).into(), Value::from(0));
                        }
                        clean.insert((*parent_key).into(), Value::Object(parent_map));
                    }
                }
            }
        }
        known.insert(*canon, present && valid);
        if matches!(*canon, "cache_write" | "cache_read") {
            cache_valid = cache_valid && valid;
        }
    }
    let clean_val = Value::Object(clean);
    let total_input = split_input_tokens(&clean_val).1;
    let normalized = normalize_usage(&clean_val);
    let norm_in = normalized.get("input").and_then(Value::as_i64).unwrap_or(0);
    let output = normalized
        .get("output")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let cr = normalized
        .get("cache_read")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let cw = normalized
        .get("cache_write")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let cache_fallback = norm_in == 0 && (cr != 0 || cw != 0);
    let caches_needed = usage_cache_convention(&clean_val) == "anthropic";
    let complete = known.get("input").copied().unwrap_or(false)
        && known.get("output").copied().unwrap_or(false)
        && !cache_fallback
        && (cache_valid || (!caches_needed && !require_valid_cache));
    (total_input.max(0) + output.max(0), complete)
}

pub fn validate_reported_usage_counters(usage: &Value) -> CoreResult<()> {
    let Some(u_map) = usage.as_object() else {
        return Err(CoreError::value("provider usage must be an object"));
    };
    for (canonical, aliases) in USAGE_KEY_ALIASES {
        let mut fields: Vec<(&Value, String)> = Vec::new();
        for key in *aliases {
            if let Some(val) = u_map.get(*key) {
                fields.push((val, (*key).to_owned()));
            }
        }
        if let Some((_, nested)) = USAGE_NESTED_ALIASES.iter().find(|(c, _)| c == canonical) {
            for (parent_key, child_key) in *nested {
                let Some(details) = u_map.get(*parent_key) else {
                    continue;
                };
                if details.is_null() {
                    continue;
                }
                let Some(d_map) = details.as_object() else {
                    return Err(CoreError::value(format!(
                        "provider usage.{parent_key} must be an object"
                    )));
                };
                if let Some(val) = d_map.get(*child_key) {
                    fields.push((val, format!("{parent_key}.{child_key}")));
                }
            }
        }
        if matches!(*canonical, "input" | "output") && fields.is_empty() {
            return Err(CoreError::value(format!(
                "provider usage is missing {canonical} tokens"
            )));
        }
        for (value, label) in fields {
            if reported_token_count(value).is_none() {
                return Err(CoreError::value(format!(
                    "provider usage.{label} must be a non-negative integer"
                )));
            }
        }
    }
    if let Some(total) = u_map.get("total_tokens") {
        if reported_token_count(total).is_none() {
            return Err(CoreError::value(
                "provider usage.total_tokens must be a non-negative integer",
            ));
        }
    }
    Ok(())
}

pub fn billable_usage_evidence(usage: &Value) -> Map<String, Value> {
    let mut result = Map::new();
    let Some(u_map) = usage.as_object() else {
        return result;
    };
    for (_, aliases) in USAGE_KEY_ALIASES {
        for key in *aliases {
            if let Some(v) = u_map.get(*key) {
                result.insert((*key).into(), v.clone());
            }
        }
    }
    for (_, nested) in USAGE_NESTED_ALIASES {
        for (parent_key, child_key) in *nested {
            if let Some(Value::Object(pm)) = u_map.get(*parent_key) {
                if let Some(v) = pm.get(*child_key) {
                    let entry = result
                        .entry((*parent_key).to_owned())
                        .or_insert_with(|| Value::Object(Map::new()));
                    if let Some(em) = entry.as_object_mut() {
                        em.insert((*child_key).into(), v.clone());
                    }
                }
            }
        }
    }
    result
}

pub fn synthesize_usage(
    input_tokens: i64,
    output_tokens: i64,
    cache_read_tokens: i64,
    cache_write_tokens: i64,
    reasoning_tokens: i64,
) -> Map<String, Value> {
    let mut base = Map::new();
    base.insert("reasoning_tokens".into(), Value::from(reasoning_tokens));
    if cache_read_tokens.saturating_add(cache_write_tokens) > input_tokens {
        base.insert("input_tokens".into(), Value::from(input_tokens));
        base.insert("output_tokens".into(), Value::from(output_tokens));
        base.insert(
            "cache_read_input_tokens".into(),
            Value::from(cache_read_tokens),
        );
        base.insert(
            "cache_creation_input_tokens".into(),
            Value::from(cache_write_tokens),
        );
    } else {
        base.insert("prompt_tokens".into(), Value::from(input_tokens));
        base.insert("completion_tokens".into(), Value::from(output_tokens));
        base.insert("cache_read_tokens".into(), Value::from(cache_read_tokens));
        base.insert("cache_write_tokens".into(), Value::from(cache_write_tokens));
    }
    base
}

pub fn cache_write_1h_tokens(usage: &Value, cache_write: i64) -> i64 {
    let Some(detail) = usage
        .as_object()
        .and_then(|m| m.get("cache_creation"))
        .and_then(Value::as_object)
    else {
        return 0;
    };
    let Some(val) = detail.get("ephemeral_1h_input_tokens") else {
        return 0;
    };
    let parsed = match val {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i
            } else if let Some(f) = n.as_f64() {
                if !f.is_finite() {
                    return 0;
                }
                f.trunc() as i64
            } else {
                return 0;
            }
        }
        _ => return 0,
    };
    parsed.min(cache_write).max(0)
}

pub fn compute_cost(
    usage: &Value,
    model_id: &str,
    provider_id: Option<&str>,
    resolved_pricing: Option<&Map<String, Value>>,
    pricing_data: &Map<String, Value>,
    is_claude_model: bool,
    unrounded_cny_components: bool,
) -> Option<Map<String, Value>> {
    let u_map = usage.as_object()?;
    if u_map.is_empty() {
        return None;
    }
    let norm = normalize_usage(usage);
    let inp = norm.get("input").and_then(Value::as_i64).unwrap_or(0);
    let mut out = norm.get("output").and_then(Value::as_i64).unwrap_or(0);
    let cache_write = norm.get("cache_write").and_then(Value::as_i64).unwrap_or(0);
    let cache_read = norm.get("cache_read").and_then(Value::as_i64).unwrap_or(0);
    let think_tok = norm.get("thinking").and_then(Value::as_i64).unwrap_or(0);

    if think_tok > 0 && out == 0 {
        out = think_tok;
    }
    if inp == 0 && out == 0 && cache_write == 0 && cache_read == 0 {
        return None;
    }
    let rate = pricing_data
        .get("usdToCny")
        .filter(|v| py_truthy(v))
        .and_then(Value::as_f64)
        .unwrap_or(DEFAULT_USD_CNY_RATE);

    let (base_in, out_p, cw_mul, cr_mul, peak_mul, pricing_source, currency, selected_tier) =
        if let Some(mp) = resolved_pricing.filter(|m| !m.is_empty()) {
            let base_in = mp
                .get("input")
                .filter(|v| py_truthy(v))
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let out_p = mp
                .get("output")
                .filter(|v| py_truthy(v))
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let cw_mul = mp
                .get("cacheWriteMul")
                .and_then(Value::as_f64)
                .unwrap_or(1.25);
            let cr_mul = mp
                .get("cacheReadMul")
                .and_then(Value::as_f64)
                .unwrap_or(0.10);
            let peak_mul = mp.get("peakMul").cloned().filter(py_truthy);
            let source = mp
                .get("_pricingSource")
                .filter(|v| py_truthy(v))
                .map(py_str)
                .unwrap_or_else(|| "resolved_price".to_owned());
            let currency = mp
                .get("currency")
                .filter(|v| py_truthy(v))
                .map(py_str)
                .unwrap_or_else(|| "USD".to_owned())
                .to_uppercase();
            let tier = mp.get("selectedTier").and_then(Value::as_object).cloned();
            (
                base_in, out_p, cw_mul, cr_mul, peak_mul, source, currency, tier,
            )
        } else {
            let base_in = pricing_data
                .get("inputPrice")
                .filter(|v| py_truthy(v))
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let out_p = pricing_data
                .get("outputPrice")
                .filter(|v| py_truthy(v))
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let cw_mul = pricing_data
                .get("cacheWriteMul")
                .filter(|v| py_truthy(v))
                .and_then(Value::as_f64)
                .unwrap_or(1.25);
            let cr_mul = pricing_data
                .get("cacheReadMul")
                .filter(|v| py_truthy(v))
                .and_then(Value::as_f64)
                .unwrap_or(0.10);
            (
                base_in,
                out_p,
                cw_mul,
                cr_mul,
                None,
                "default_estimate".to_owned(),
                "USD".to_owned(),
                None,
            )
        };

    let cache_write_1h = cache_write_1h_tokens(usage, cache_write);
    let cw_1h_mul: Option<f64> = if cache_write_1h != 0 {
        let explicit = resolved_pricing
            .and_then(|mp| mp.get("cacheWrite1hMul"))
            .filter(|v| !v.is_null())
            .and_then(Value::as_f64);
        Some(match explicit {
            Some(v) => v,
            None => {
                // Python math.isclose(cw_mul, 1.25) -> rel_tol=1e-9
                let official_schedule = (cw_mul - 1.25).abs() <= 1e-9 * cw_mul.abs().max(1.25);
                if official_schedule && !model_id.is_empty() && is_claude_model {
                    ANTHROPIC_CACHE_WRITE_1H_MUL
                } else {
                    cw_mul
                }
            }
        })
    } else {
        None
    };

    let unit_to_usd = if currency == "CNY" { 1.0 / rate } else { 1.0 };
    let base_in_usd = base_in * unit_to_usd;
    let out_p_usd = out_p * unit_to_usd;
    let output_cost_usd = (out as f64 * out_p_usd) / 1e6;

    let (uncached, total_input, input_cost_usd, cw_cost_usd, cr_cost_usd) =
        if cache_write > 0 || cache_read > 0 {
            let (unc, tot) = split_input_tokens(usage);
            let in_c = (unc as f64 * base_in_usd) / 1e6;
            let cw_c = (((cache_write - cache_write_1h) as f64) * base_in_usd * cw_mul
                + (cache_write_1h as f64) * base_in_usd * cw_1h_mul.unwrap_or(0.0))
                / 1e6;
            let cr_c = (cache_read as f64 * base_in_usd * cr_mul) / 1e6;
            (unc, tot, in_c, cw_c, cr_c)
        } else {
            (inp, inp, (inp as f64 * base_in_usd) / 1e6, 0.0, 0.0)
        };

    let cost_usd = input_cost_usd + cw_cost_usd + cr_cost_usd + output_cost_usd;
    let no_cache_input_usd = (total_input as f64 * base_in_usd) / 1e6;
    let cache_savings_usd = no_cache_input_usd - (input_cost_usd + cw_cost_usd + cr_cost_usd);

    let (input_cny, output_cny, write_cny, read_cny) = if unrounded_cny_components {
        (
            input_cost_usd * rate,
            output_cost_usd * rate,
            cw_cost_usd * rate,
            cr_cost_usd * rate,
        )
    } else {
        (
            py_round(input_cost_usd * rate, 6),
            py_round(output_cost_usd * rate, 6),
            py_round(cw_cost_usd * rate, 6),
            py_round(cr_cost_usd * rate, 6),
        )
    };

    let mut rates = Map::new();
    rates.insert("input".into(), json!(base_in));
    rates.insert("output".into(), json!(out_p));
    rates.insert("cacheWriteMul".into(), json!(cw_mul));
    rates.insert("cacheReadMul".into(), json!(cr_mul));
    if cache_write_1h != 0 {
        rates.insert("cacheWrite1hMul".into(), json!(cw_1h_mul));
    }

    let mut snapshot = Map::new();
    snapshot.insert("model".into(), Value::String(model_id.to_owned()));
    snapshot.insert(
        "provider".into(),
        provider_id
            .map(|s| Value::String(s.to_owned()))
            .unwrap_or(Value::Null),
    );
    snapshot.insert("source".into(), Value::String(pricing_source.clone()));
    snapshot.insert("currency".into(), Value::String(currency));
    snapshot.insert("selectedPromptTokens".into(), Value::from(total_input));
    snapshot.insert(
        "tierId".into(),
        selected_tier
            .as_ref()
            .and_then(|t| t.get("id"))
            .cloned()
            .unwrap_or(Value::Null),
    );
    snapshot.insert(
        "maxPromptTokens".into(),
        selected_tier
            .as_ref()
            .and_then(|t| t.get("maxPromptTokens"))
            .cloned()
            .unwrap_or(Value::Null),
    );
    snapshot.insert("rates".into(), Value::Object(rates));

    let mut res = Map::new();
    res.insert("costUsd".into(), json!(py_round(cost_usd, 4)));
    res.insert("costCny".into(), json!(py_round(cost_usd * rate, 4)));
    res.insert("pricingSource".into(), Value::String(pricing_source));
    res.insert("pricingSnapshot".into(), Value::Object(snapshot));
    res.insert("inputTokens".into(), Value::from(uncached));
    res.insert("outputTokens".into(), Value::from(out));
    res.insert("totalInputTokens".into(), Value::from(total_input));
    res.insert("cacheWriteTokens".into(), Value::from(cache_write));
    if cache_write_1h != 0 {
        res.insert("cacheWrite1hTokens".into(), Value::from(cache_write_1h));
    }
    res.insert("cacheReadTokens".into(), Value::from(cache_read));
    res.insert("thinkingTokens".into(), Value::from(think_tok));
    res.insert("inputCostCny".into(), json!(input_cny));
    res.insert("outputCostCny".into(), json!(output_cny));
    res.insert("cacheWriteCostCny".into(), json!(write_cny));
    res.insert("cacheReadCostCny".into(), json!(read_cny));
    res.insert("inputCostUsd".into(), json!(py_round(input_cost_usd, 9)));
    res.insert("outputCostUsd".into(), json!(py_round(output_cost_usd, 9)));
    res.insert("cacheWriteCostUsd".into(), json!(py_round(cw_cost_usd, 9)));
    res.insert("cacheReadCostUsd".into(), json!(py_round(cr_cost_usd, 9)));
    res.insert(
        "cacheSavingsCny".into(),
        json!(py_round(
            if cache_savings_usd > 0.0 {
                cache_savings_usd * rate
            } else {
                0.0
            },
            6,
        )),
    );
    res.insert(
        "cacheSavingsUsd".into(),
        json!(py_round(
            if cache_savings_usd > 0.0 {
                cache_savings_usd
            } else {
                0.0
            },
            6,
        )),
    );
    if let Some(pm) = peak_mul {
        res.insert("peakMultiplier".into(), pm);
    }
    Some(res)
}

// ============================================================================
// 2. packages/tofu-core-utils/src
// ============================================================================

fn has_numbers(value: Option<&Value>, keys: &[&str]) -> bool {
    let Some(m) = value.and_then(Value::as_object) else {
        return false;
    };
    keys.iter()
        .all(|k| m.get(*k).is_some_and(is_nonneg_finite_num))
}

pub fn receipt_identity(row: &Value) -> Option<Value> {
    let m = row.as_object()?;
    if let Some(receipt) = m.get("usageReceiptId").and_then(Value::as_str) {
        if !receipt.is_empty() {
            return Some(json!(["receipt", receipt]));
        }
    }
    let task_id = m.get("taskId").and_then(Value::as_str)?;
    if task_id.is_empty() {
        return None;
    }
    let origin_val = m.get("sourceRound").or_else(|| m.get("round"))?;
    let origin = strict_int(origin_val)?;
    if origin > 0 {
        return Some(json!(["native", task_id, origin]));
    }
    None
}

pub fn usage_population(usage: &Value, sparse: bool) -> Option<Map<String, Value>> {
    let u_map = usage.as_object()?;
    if u_map.is_empty() {
        return None;
    }
    let known = |channel: &str| -> bool {
        if let Some((_, aliases)) = USAGE_KEY_ALIASES.iter().find(|(c, _)| *c == channel) {
            if aliases
                .iter()
                .any(|k| u_map.get(*k).is_some_and(is_nonneg_finite_num))
            {
                return true;
            }
        }
        if let Some((_, nested)) = USAGE_NESTED_ALIASES.iter().find(|(c, _)| *c == channel) {
            for (parent, key) in *nested {
                if let Some(Value::Object(pm)) = u_map.get(*parent) {
                    if pm.get(*key).is_some_and(is_nonneg_finite_num) {
                        return true;
                    }
                }
            }
        }
        false
    };

    let counts = normalize_usage(usage);
    let (cold, total) = split_input_tokens(usage);
    let mut pop = Map::new();
    if known("input") {
        if !sparse {
            pop.insert("inputTokens".into(), Value::from(cold));
            pop.insert("totalInputTokens".into(), Value::from(total));
        } else if usage_cache_convention(usage) == "anthropic" {
            pop.insert("inputTokens".into(), Value::from(cold));
        } else {
            pop.insert("totalInputTokens".into(), Value::from(total));
        }
    }
    if known("output") || known("thinking") {
        let out = counts.get("output").and_then(Value::as_i64).unwrap_or(0);
        let th = counts.get("thinking").and_then(Value::as_i64).unwrap_or(0);
        pop.insert(
            "outputTokens".into(),
            Value::from(if out != 0 { out } else { th }),
        );
    }
    if known("cache_read") {
        let cr = counts
            .get("cache_read")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        pop.insert("cacheReadTokens".into(), Value::from(cr));
    }
    if known("cache_write") {
        let cw = counts
            .get("cache_write")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        pop.insert("cacheWriteTokens".into(), Value::from(cw));
        if !sparse || u_map.contains_key("cache_creation") || cw == 0 {
            pop.insert(
                "cacheWrite1hTokens".into(),
                Value::from(cache_write_1h_tokens(usage, cw)),
            );
        }
    }
    if pop.is_empty() {
        None
    } else {
        Some(pop)
    }
}

pub fn merge_usage_observations(
    target: &mut Map<String, Value>,
    usage: &Value,
    conflicts: &mut HashSet<Vec<String>>,
    path: &[String],
) {
    let Some(u_map) = usage.as_object() else {
        return;
    };
    for (key, value) in u_map {
        let mut cur_path = path.to_vec();
        cur_path.push(key.clone());
        if conflicts.contains(&cur_path) || key.starts_with('_') {
            continue;
        }
        if value.is_object() {
            if !target.contains_key(key) {
                target.insert(key.clone(), Value::Object(Map::new()));
            }
            if let Some(Value::Object(sub_target)) = target.get_mut(key) {
                merge_usage_observations(sub_target, value, conflicts, &cur_path);
            }
        } else if is_nonneg_finite_num(value) {
            match target.get(key) {
                None => {
                    target.insert(key.clone(), value.clone());
                }
                Some(existing) if py_eq(existing, value) => {
                    target.insert(key.clone(), value.clone());
                }
                Some(_) => {
                    target.shift_remove(key);
                    conflicts.insert(cur_path);
                }
            }
        }
    }
}

fn join_wire_population(
    wire: &Map<String, Value>,
    quoted: &Map<String, Value>,
) -> Map<String, Value> {
    let mut pop = usage_population(&Value::Object(wire.clone()), true).unwrap_or_default();
    if let (Some(total), Some(cold)) = (quoted.get("totalInputTokens"), quoted.get("inputTokens")) {
        let prompt = wire.get("prompt_tokens");
        let native = wire.get("input_tokens");
        if pop.contains_key("totalInputTokens")
            && prompt.is_some_and(|p| py_eq(p, cold))
            && !py_eq(total, cold)
        {
            pop.shift_remove("totalInputTokens");
        }
        if pop.contains_key("inputTokens")
            && native.is_some_and(|n| py_eq(n, total))
            && !py_eq(total, cold)
            && !wire.contains_key("cache_read_input_tokens")
            && !wire.contains_key("cache_creation_input_tokens")
        {
            pop.shift_remove("inputTokens");
        }
    }
    pop
}

pub fn has_complete_price(quote: &Value) -> bool {
    has_numbers(Some(quote), COMPONENT_KEYS)
        && quote
            .as_object()
            .and_then(|m| m.get("pricingSource"))
            .is_some_and(Value::is_string)
}

type RowEvidence = (Option<Map<String, Value>>, Option<Map<String, Value>>, bool);

fn evidence_for_row(row: &Value) -> RowEvidence {
    let Some(rm) = row.as_object() else {
        return (None, None, true);
    };
    let quote = rm.get("cost");
    let quote_map = quote.and_then(Value::as_object);
    let population = if let Some(qm) = quote_map.filter(|_| has_numbers(quote, POPULATION_KEYS)) {
        let mut p = Map::new();
        for k in POPULATION_KEYS {
            p.insert((*k).into(), qm[*k].clone());
        }
        p.insert(
            "cacheWrite1hTokens".into(),
            qm.get("cacheWrite1hTokens")
                .cloned()
                .unwrap_or_else(|| Value::from(0)),
        );
        Some(p)
    } else {
        rm.get("usage").and_then(|u| usage_population(u, true))
    };
    let price = quote_map
        .filter(|_| quote.is_some_and(has_complete_price))
        .map(|qm| {
            let mut pr = Map::new();
            for k in AGGREGATE_PRICE_KEYS {
                if let Some(v) = qm.get(*k) {
                    pr.insert((*k).into(), v.clone());
                }
            }
            pr
        });
    let uncertain = rm.get("pricingEvidence").is_some_and(py_truthy);
    (population, price, uncertain)
}

fn derive_population(
    observed: &Map<String, Value>,
    conflicts: &HashSet<String>,
) -> Option<Map<String, Value>> {
    let mut pop = Map::new();
    for (k, v) in observed {
        if !conflicts.contains(k) {
            pop.insert(k.clone(), v.clone());
        }
    }
    if !pop.contains_key("totalInputTokens")
        && !conflicts.contains("totalInputTokens")
        && pop.contains_key("inputTokens")
        && pop.contains_key("cacheReadTokens")
        && pop.contains_key("cacheWriteTokens")
    {
        if let Some(s) = add_numeric_values(&pop["inputTokens"], &pop["cacheReadTokens"])
            .and_then(|s1| add_numeric_values(&s1, &pop["cacheWriteTokens"]))
        {
            pop.insert("totalInputTokens".into(), s);
        }
    }
    if !pop.contains_key("inputTokens")
        && !conflicts.contains("inputTokens")
        && pop.contains_key("totalInputTokens")
        && pop.contains_key("cacheReadTokens")
        && pop.contains_key("cacheWriteTokens")
    {
        let total = pop["totalInputTokens"].as_f64();
        let cr = pop["cacheReadTokens"].as_f64();
        let cw = pop["cacheWriteTokens"].as_f64();
        if let (Some(ti), Some(cri), Some(cwi)) = (
            pop["totalInputTokens"].as_i64(),
            pop["cacheReadTokens"].as_i64(),
            pop["cacheWriteTokens"].as_i64(),
        ) {
            let residual = ti - (cri + cwi);
            if residual >= 0 {
                pop.insert("inputTokens".into(), Value::from(residual));
            }
        } else if let (Some(t), Some(r), Some(w)) = (total, cr, cw) {
            let residual = t - (r + w);
            if residual >= 0.0 {
                if let Some(n) = Number::from_f64(residual) {
                    pop.insert("inputTokens".into(), Value::Number(n));
                }
            }
        }
    }
    if pop.is_empty() {
        None
    } else {
        Some(pop)
    }
}

pub fn component_amount(quote: &Value) -> CoreResult<f64> {
    let Some(qm) = quote.as_object() else {
        return Err(CoreError::type_err("quote must be a dict"));
    };
    let mut vals = Vec::with_capacity(COMPONENT_KEYS.len());
    for k in COMPONENT_KEYS {
        let v = qm
            .get(*k)
            .and_then(Value::as_f64)
            .ok_or_else(|| CoreError::key(format!("missing or invalid component {k}")))?;
        vals.push(v);
    }
    Ok(py_fsum(&vals))
}

pub fn has_receipt_evidence(rounds: &Value) -> bool {
    let Some(arr) = rounds.as_array() else {
        return false;
    };
    arr.iter().any(|row| {
        row.as_object()
            .is_some_and(|m| receipt_identity(row).is_some() || m.contains_key("cost"))
    })
}

fn identity_key_str(id: &Value) -> String {
    serde_json::to_string(id).unwrap_or_default()
}

fn path_vec_from_value(v: &Value) -> Option<Vec<String>> {
    v.as_array().map(|a| {
        a.iter()
            .filter_map(Value::as_str)
            .map(ToOwned::to_owned)
            .collect()
    })
}

fn paths_to_value(set: &HashSet<Vec<String>>) -> Value {
    let mut list: Vec<&Vec<String>> = set.iter().collect();
    list.sort();
    Value::Array(
        list.into_iter()
            .map(|p| Value::Array(p.iter().cloned().map(Value::String).collect()))
            .collect(),
    )
}

fn paths_from_value(val: Option<&Value>) -> HashSet<Vec<String>> {
    val.and_then(Value::as_array)
        .map(|a| a.iter().filter_map(path_vec_from_value).collect())
        .unwrap_or_default()
}

fn str_set_from_value(val: Option<&Value>) -> HashSet<String> {
    val.and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn str_set_to_value(set: &HashSet<String>) -> Value {
    let mut list: Vec<&String> = set.iter().collect();
    list.sort();
    Value::Array(list.into_iter().cloned().map(Value::String).collect())
}

pub fn evidence_observe(state: &Value, rounds: &Value) -> Map<String, Value> {
    let mut st = state.as_object().cloned().unwrap_or_default();
    let mut records = st
        .get("records")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let seen = st
        .get("seen")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let empty = Vec::new();
    let round_list = rounds.as_array().unwrap_or(&empty);
    for row in round_list {
        let Some(identity) = receipt_identity(row) else {
            continue;
        };
        let id_key = identity_key_str(&identity);
        let (mut population, price, uncertain) = evidence_for_row(row);
        let mut rec = records
            .get(&id_key)
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_else(|| {
                let mut m = Map::new();
                m.insert("quoted".into(), json!({}));
                m.insert("conflicts".into(), json!([]));
                m.insert("prices".into(), json!([]));
                m.insert("uncertain".into(), Value::Bool(false));
                m.insert("wire".into(), json!({}));
                m.insert("wire_conflicts".into(), json!([]));
                m.insert("claims".into(), json!({}));
                m.insert("explicit".into(), json!({}));
                m.insert("explicit_conflicts".into(), json!([]));
                m
            });

        let mut quoted_map = rec
            .get("quoted")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let mut conflicts = str_set_from_value(rec.get("conflicts"));
        let mut prices = rec
            .get("prices")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut rec_uncertain = rec
            .get("uncertain")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mut wire = rec
            .get("wire")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let mut wire_conflicts = paths_from_value(rec.get("wire_conflicts"));
        let mut claims = rec
            .get("claims")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let mut explicit = rec
            .get("explicit")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let mut explicit_conflicts = paths_from_value(rec.get("explicit_conflicts"));

        if let Some(raw_val @ Value::Object(raw_map)) = row.as_object().and_then(|m| m.get("usage"))
        {
            for key in ["prompt_tokens", "input_tokens"] {
                if let Some(val) = raw_map.get(key) {
                    if is_nonneg_finite_num(val) {
                        let arr = claims
                            .entry(key.to_owned())
                            .or_insert_with(|| Value::Array(Vec::new()));
                        if let Some(list) = arr.as_array_mut() {
                            if list.len() < 3 && !list.iter().any(|x| py_eq(x, val)) {
                                list.push(val.clone());
                            }
                        }
                    }
                }
            }
            if ANTHROPIC_RESIDUAL_KEYS
                .iter()
                .any(|k| raw_map.get(*k).is_some_and(|v| !v.is_null()))
            {
                if let Some(exp_pop) = usage_population(raw_val, true) {
                    if let Some(cold) = exp_pop.get("inputTokens") {
                        let mut one = Map::new();
                        one.insert("inputTokens".into(), cold.clone());
                        merge_usage_observations(
                            &mut explicit,
                            &Value::Object(one),
                            &mut explicit_conflicts,
                            &[],
                        );
                    }
                }
            }
            merge_usage_observations(&mut wire, raw_val, &mut wire_conflicts, &[]);
        }

        let quoted_raw = row.as_object().and_then(|m| m.get("cost"));
        if !has_numbers(quoted_raw, POPULATION_KEYS) {
            population = None;
        }
        if let Some(pop_map) = population {
            for (k, v) in pop_map {
                if let Some(existing) = quoted_map.get(&k) {
                    if !py_eq(existing, &v) {
                        conflicts.insert(k.clone());
                    }
                }
                quoted_map.insert(k, v);
            }
        }
        if let Some(pr_map) = price {
            let pr_val = Value::Object(pr_map);
            if prices.len() < 2 && !prices.iter().any(|p| py_eq(p, &pr_val)) {
                prices.push(pr_val);
            }
        }
        rec_uncertain |= uncertain;

        rec.insert("quoted".into(), Value::Object(quoted_map));
        rec.insert("conflicts".into(), str_set_to_value(&conflicts));
        rec.insert("prices".into(), Value::Array(prices));
        rec.insert("uncertain".into(), Value::Bool(rec_uncertain));
        rec.insert("wire".into(), Value::Object(wire));
        rec.insert("wire_conflicts".into(), paths_to_value(&wire_conflicts));
        rec.insert("claims".into(), Value::Object(claims));
        rec.insert("explicit".into(), Value::Object(explicit));
        rec.insert(
            "explicit_conflicts".into(),
            paths_to_value(&explicit_conflicts),
        );
        records.insert(id_key, Value::Object(rec));
    }

    st.insert("records".into(), Value::Object(records));
    st.insert("seen".into(), Value::Array(seen));
    st
}

pub fn evidence_take(
    state: &Value,
    rounds: &Value,
    exclude_anonymous_usage: bool,
) -> CoreResult<Map<String, Value>> {
    let mut st = state.as_object().cloned().unwrap_or_default();
    let records = st
        .get("records")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut seen: HashSet<String> = st
        .get("seen")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();

    let mut allocated: Vec<Value> = Vec::new();
    let mut covered: Vec<Value> = Vec::new();
    let mut partial = false;
    let mut unknown_ids: Vec<Value> = Vec::new();
    let mut visited: HashSet<String> = HashSet::new();

    let empty = Vec::new();
    let round_list = rounds.as_array().unwrap_or(&empty);
    for row in round_list {
        let identity = receipt_identity(row);
        let (population, price, uncertain, fresh) = if let Some(ref id_val) = identity {
            let id_key = identity_key_str(id_val);
            if visited.contains(&id_key) {
                continue;
            }
            visited.insert(id_key.clone());
            let rec = records
                .get(&id_key)
                .and_then(Value::as_object)
                .ok_or_else(|| CoreError::key(format!("unobserved receipt identity: {id_key}")))?;
            let quoted = rec
                .get("quoted")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let orig_conflicts = str_set_from_value(rec.get("conflicts"));
            let prices = rec
                .get("prices")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let mut rec_uncertain = rec
                .get("uncertain")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let wire = rec
                .get("wire")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let mut wire_conflicts = paths_from_value(rec.get("wire_conflicts"));
            let claims = rec
                .get("claims")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let explicit = rec
                .get("explicit")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let explicit_conflicts = paths_from_value(rec.get("explicit_conflicts"));

            if let (Some(q_in), Some(q_tot)) =
                (quoted.get("inputTokens"), quoted.get("totalInputTokens"))
            {
                let witnessed = [q_in, q_tot];
                wire_conflicts.retain(|path| {
                    if path.len() == 1 {
                        if let Some(claim_vals) = claims.get(&path[0]).and_then(Value::as_array) {
                            let all_witnessed = claim_vals
                                .iter()
                                .all(|cv| witnessed.iter().any(|w| py_eq(cv, w)));
                            if all_witnessed {
                                return false;
                            }
                        }
                    }
                    true
                });
            }
            let mut observed = join_wire_population(&wire, &quoted);
            let pt_conflict = wire_conflicts.contains(&vec!["prompt_tokens".to_owned()]);
            let it_conflict = wire_conflicts.contains(&vec!["input_tokens".to_owned()]);
            if pt_conflict || it_conflict {
                observed.shift_remove("inputTokens");
                observed.shift_remove("totalInputTokens");
            }
            let mut conflicts = orig_conflicts.clone();
            for (k, obs_v) in &observed {
                if let Some(q_v) = quoted.get(k) {
                    if !py_eq(obs_v, q_v) {
                        conflicts.insert(k.clone());
                    }
                }
            }
            rec_uncertain |= !conflicts.is_empty();
            for protected in ["inputTokens", "totalInputTokens"] {
                if !orig_conflicts.contains(protected) {
                    conflicts.remove(protected);
                }
            }
            let mut merged = observed;
            for (k, v) in &quoted {
                merged.insert(k.clone(), v.clone());
            }
            let pop = derive_population(&merged, &conflicts);
            let explicit_disagrees = explicit
                .iter()
                .any(|(k, v)| quoted.get(k).is_some_and(|qv| !py_eq(qv, v)));
            rec_uncertain |=
                !wire_conflicts.is_empty() || !explicit_conflicts.is_empty() || explicit_disagrees;
            let pr = if prices.len() == 1 {
                prices[0].as_object().cloned()
            } else {
                None
            };
            rec_uncertain |= !conflicts.is_empty();
            let is_fresh = !seen.contains(&id_key);
            seen.insert(id_key);
            (pop, pr, rec_uncertain, is_fresh)
        } else {
            let (raw_pop, pr, unc) = evidence_for_row(row);
            let pop = derive_population(&raw_pop.unwrap_or_default(), &HashSet::new());
            (pop, pr, unc, true)
        };

        let id_is_receipt = identity
            .as_ref()
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(Value::as_str)
            == Some("receipt");
        let pop_complete = population
            .as_ref()
            .is_some_and(|p| POPULATION_KEYS.iter().all(|k| p.contains_key(*k)));
        partial |= !pop_complete || price.is_none() || uncertain || !id_is_receipt;

        if exclude_anonymous_usage && identity.is_none() && price.is_none() {
            unknown_ids.push(Value::Null);
            continue;
        }
        if let Some(ref p) = population {
            covered.push(Value::Object(p.clone()));
        }
        let has_tot_out = population
            .as_ref()
            .is_some_and(|p| p.contains_key("totalInputTokens") && p.contains_key("outputTokens"));
        if !has_tot_out {
            unknown_ids.push(identity.unwrap_or(Value::Null));
        }
        if fresh {
            allocated.push(json!([
                population.map(Value::Object).unwrap_or(Value::Null),
                price.map(Value::Object).unwrap_or(Value::Null),
            ]));
        }
    }

    let mut seen_sorted: Vec<String> = seen.into_iter().collect();
    seen_sorted.sort();
    st.insert(
        "seen".into(),
        Value::Array(seen_sorted.into_iter().map(Value::String).collect()),
    );
    let mut out = Map::new();
    out.insert("state".into(), Value::Object(st));
    out.insert("allocated".into(), Value::Array(allocated));
    out.insert("covered".into(), Value::Array(covered));
    out.insert("partial".into(), Value::Bool(partial));
    out.insert("unknown_ids".into(), Value::Array(unknown_ids));
    Ok(out)
}

pub fn fold_stored_quotes(
    rounds: &Value,
    usage: &Value,
    model: &str,
    provider: Option<&str>,
) -> CoreResult<Value> {
    let empty_state = json!({"records": {}, "seen": []});
    let observed_state = Value::Object(evidence_observe(&empty_state, rounds));
    let taken = evidence_take(&observed_state, rounds, false)?;
    let allocated = taken["allocated"].as_array().cloned().unwrap_or_default();
    let mut partial = taken["partial"].as_bool().unwrap_or(false);
    let unknown_nonempty = !taken["unknown_ids"]
        .as_array()
        .map(Vec::is_empty)
        .unwrap_or(true);

    // Build rows with price != None and fold frozen costs with Neumaier column sums
    let mut entries: Vec<Map<String, Value>> = Vec::new();
    let mut sources: HashSet<String> = HashSet::new();
    for pair in &allocated {
        let Some(arr) = pair.as_array() else {
            continue;
        };
        let Some(price_map) = arr.get(1).and_then(Value::as_object) else {
            continue;
        };
        let mut combined = price_map.clone();
        if let Some(pop_map) = arr.first().and_then(Value::as_object) {
            for (k, v) in pop_map {
                combined.insert(k.clone(), v.clone());
            }
        }
        if let Some(src) = combined.get("pricingSource").filter(|v| py_truthy(v)) {
            sources.insert(py_str(src));
        }
        entries.push(combined);
    }
    if entries.is_empty() {
        return Ok(Value::Null);
    }

    const AGG_KEYS: &[&str] = &[
        "inputTokens",
        "outputTokens",
        "totalInputTokens",
        "cacheWriteTokens",
        "cacheReadTokens",
        "thinkingTokens",
        "inputCostUsd",
        "outputCostUsd",
        "cacheWriteCostUsd",
        "cacheReadCostUsd",
        "inputCostCny",
        "outputCostCny",
        "cacheWriteCostCny",
        "cacheReadCostCny",
        "cacheSavingsUsd",
        "cacheSavingsCny",
    ];
    let mut sums = vec![0.0_f64; AGG_KEYS.len()];
    let mut comps = vec![0.0_f64; AGG_KEYS.len()];
    for (idx_e, entry) in entries.iter().enumerate() {
        for (i, k) in AGG_KEYS.iter().enumerate() {
            let val = entry.get(*k).and_then(Value::as_f64).unwrap_or(0.0);
            if idx_e == 0 {
                sums[i] = 0.0 + val;
            } else {
                let total = sums[i];
                let step = total + val;
                if total.abs() >= val.abs() {
                    comps[i] += (total - step) + val;
                } else {
                    comps[i] += (val - step) + total;
                }
                sums[i] = step;
            }
        }
    }
    let totals: HashMap<&str, f64> = AGG_KEYS
        .iter()
        .enumerate()
        .map(|(i, k)| {
            let t = if comps[i] != 0.0 && comps[i].is_finite() {
                sums[i] + comps[i]
            } else {
                sums[i]
            };
            (*k, t)
        })
        .collect();

    let usd_total = py_fsum(&[
        totals["inputCostUsd"],
        totals["outputCostUsd"],
        totals["cacheWriteCostUsd"],
        totals["cacheReadCostUsd"],
    ]);
    let cny_total = py_fsum(&[
        totals["inputCostCny"],
        totals["outputCostCny"],
        totals["cacheWriteCostCny"],
        totals["cacheReadCostCny"],
    ]);

    let mut result = Map::new();
    result.insert("costUsd".into(), json!(py_round(usd_total, 4)));
    result.insert("costCny".into(), json!(py_round(cny_total, 4)));
    result.insert(
        "pricingSource".into(),
        Value::String("api_round_aggregate".into()),
    );
    result.insert("pricingSnapshot".into(), Value::Object(Map::new()));
    for k in &AGG_KEYS[0..6] {
        result.insert((*k).into(), Value::from(totals[*k] as i64));
    }
    for k in &AGG_KEYS[6..10] {
        result.insert((*k).into(), json!(py_round(totals[*k], 9)));
    }
    for k in &AGG_KEYS[10..14] {
        result.insert((*k).into(), json!(py_round(totals[*k], 6)));
    }
    result.insert(
        "cacheSavingsUsd".into(),
        json!(py_round(totals["cacheSavingsUsd"], 6)),
    );
    result.insert(
        "cacheSavingsCny".into(),
        json!(py_round(totals["cacheSavingsCny"], 6)),
    );

    // Override population keys with measured sums across all allocated pairs
    for k in POPULATION_KEYS {
        let mut has_any = false;
        let mut int_sum: i64 = 0;
        let mut float_vals: Vec<f64> = Vec::new();
        let mut any_float = false;
        for pair in &allocated {
            if let Some(v) = pair
                .as_array()
                .and_then(|a| a.first())
                .and_then(Value::as_object)
                .and_then(|p| p.get(*k))
            {
                has_any = true;
                if let Some(i) = v.as_i64() {
                    int_sum = int_sum.saturating_add(i);
                    float_vals.push(i as f64);
                } else if let Some(f) = v.as_f64() {
                    any_float = true;
                    float_vals.push(f);
                }
            }
        }
        if has_any {
            if any_float {
                result.insert((*k).into(), json!(py_fsum(&float_vals)));
            } else {
                result.insert((*k).into(), Value::from(int_sum));
            }
        }
    }

    if let Some(u_pop) = usage_population(usage, false) {
        for (k, val) in u_pop {
            if unknown_nonempty && matches!(k.as_str(), "totalInputTokens" | "outputTokens") {
                let v_num = as_nonneg_f64(&val).unwrap_or(0.0);
                let cur_num = result.get(&k).and_then(Value::as_f64).unwrap_or(0.0);
                if v_num > cur_num {
                    result.insert(k, val);
                    partial = true;
                }
            }
        }
    }

    let empty_rounds = Vec::new();
    let round_list = rounds.as_array().unwrap_or(&empty_rounds);
    let collect_routes =
        |route_key: &str, aliases: &[&str], fallback: Option<&str>| -> Vec<Value> {
            let mut set: HashSet<String> = HashSet::new();
            for row in round_list {
                let Some(rm) = row.as_object() else {
                    continue;
                };
                let Some(cost_m) = rm.get("cost").and_then(Value::as_object) else {
                    continue;
                };
                let stored_val = cost_m
                    .get("pricingSnapshot")
                    .and_then(Value::as_object)
                    .and_then(|s| s.get(route_key))
                    .filter(|v| py_truthy(v));
                let val = stored_val
                    .or_else(|| {
                        aliases
                            .iter()
                            .find_map(|a| rm.get(*a).filter(|v| py_truthy(v)))
                    })
                    .and_then(Value::as_str)
                    .or(fallback);
                if let Some(s) = val {
                    if !s.is_empty() {
                        set.insert(s.to_owned());
                    }
                }
            }
            let mut sorted: Vec<String> = set.into_iter().collect();
            sorted.sort();
            sorted.into_iter().map(Value::String).collect()
        };

    let mut sources_sorted: Vec<String> = sources.into_iter().collect();
    sources_sorted.sort();
    let mut snapshot = Map::new();
    snapshot.insert("kind".into(), Value::String("apiRoundAggregate".into()));
    snapshot.insert("rounds".into(), Value::from(entries.len()));
    snapshot.insert(
        "models".into(),
        Value::Array(collect_routes(
            "model",
            &["model"],
            if model.is_empty() { None } else { Some(model) },
        )),
    );
    snapshot.insert(
        "providers".into(),
        Value::Array(collect_routes(
            "provider",
            &["provider_id", "providerId"],
            provider.filter(|s| !s.is_empty()),
        )),
    );
    snapshot.insert(
        "sources".into(),
        Value::Array(sources_sorted.into_iter().map(Value::String).collect()),
    );
    if partial
        && round_list.iter().any(|row| {
            row.as_object().is_some_and(|m| {
                receipt_identity(row).is_some() || m.contains_key("pricingEvidence")
            })
        })
    {
        snapshot.insert("partial".into(), Value::Bool(true));
    }
    result.insert("pricingSnapshot".into(), Value::Object(snapshot));
    Ok(Value::Object(result))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn py_round_and_py_fsum_match_ieee_ties_to_even_and_shewchuk_precision() {
        assert_eq!(py_round(2.5, 0), 2.0);
        assert_eq!(py_round(3.5, 0), 4.0);
        assert_eq!(py_round(0.125, 2), 0.12);
        assert_eq!(py_round(0.135, 2), 0.14);
        assert!(!py_round(-0.0001, 2).is_sign_negative());

        // Catastrophic cancellation that naive f64 summation loses
        assert_eq!(py_fsum(&[1e16, 1.0, -1e16]), 1.0);
        assert_eq!(py_fsum(&[0.1; 10]), 1.0);
        assert!(py_fsum(&[1.0, f64::NAN]).is_nan());
        assert_eq!(py_fsum(&[1.0, f64::INFINITY]), f64::INFINITY);
    }

    #[test]
    fn usage_accumulation_normalization_and_cache_convention_across_providers() {
        // Accumulation merges nested details and ignores private/negative/non-numeric fields
        let merged = merge_usage_totals(
            &json!({
                "prompt_tokens": 100,
                "completion_tokens": 20,
                "prompt_tokens_details": {"cached_tokens": 40},
            }),
            &json!({
                "prompt_tokens": 50,
                "completion_tokens": 10,
                "_private": 999,
                "bad_neg": -5,
                "prompt_tokens_details": {"cached_tokens": 30},
            }),
        );
        assert_eq!(merged["prompt_tokens"], 150);
        assert_eq!(merged["completion_tokens"], 30);
        assert_eq!(merged["prompt_tokens_details"]["cached_tokens"], 70);
        assert!(!merged.contains_key("_private"));
        assert!(!merged.contains_key("bad_neg"));

        // OpenAI nested prompt_tokens_details & completion_tokens_details
        let openai = json!({
            "prompt_tokens": 1000,
            "completion_tokens": 200,
            "prompt_tokens_details": {"cached_tokens": 600},
            "completion_tokens_details": {"reasoning_tokens": 80},
        });
        let norm_oai = normalize_usage(&openai);
        assert_eq!(norm_oai["input"], 1000);
        assert_eq!(norm_oai["output"], 200);
        assert_eq!(norm_oai["cache_read"], 600);
        assert_eq!(norm_oai["thinking"], 80);
        assert_eq!(usage_cache_convention(&openai), "openai");
        assert_eq!(split_input_tokens(&openai), (400, 1000));
        assert_eq!(observed_cache_read(&openai), Some(600));

        let canon = canonicalize_usage_cache_keys(&openai);
        assert_eq!(canon["cache_read_tokens"], 600);

        // Anthropic residual convention (input_tokens excludes cache read/write)
        let anthropic = json!({
            "input_tokens": 300,
            "output_tokens": 120,
            "cache_creation_input_tokens": 500,
            "cache_read_input_tokens": 2000,
        });
        assert_eq!(usage_cache_convention(&anthropic), "anthropic");
        assert_eq!(split_input_tokens(&anthropic), (300, 2800));
        assert_eq!(observed_cache_read(&anthropic), Some(2000));

        // OpenAI-keyed payload with impossible cache > prompt_tokens triggers anthropic residual convention
        let impossible_cache = json!({
            "prompt_tokens": 100,
            "completion_tokens": 50,
            "cache_read_tokens": 500,
        });
        assert_eq!(usage_cache_convention(&impossible_cache), "anthropic");
        assert_eq!(split_input_tokens(&impossible_cache), (100, 600));

        // Gemini alias (`cached_content_token_count`)
        let gemini = json!({
            "prompt_tokens": 800,
            "completion_tokens": 100,
            "cached_content_token_count": 300,
        });
        assert_eq!(normalize_usage(&gemini)["cache_read"], 300);

        // Synthesize chooses OpenAI vs Anthropic keys based on whether caches exceed input
        let syn_oai = synthesize_usage(1000, 100, 400, 200, 50);
        assert_eq!(syn_oai["prompt_tokens"], 1000);
        assert_eq!(syn_oai["cache_read_tokens"], 400);
        let syn_anth = synthesize_usage(100, 50, 400, 200, 10);
        assert_eq!(syn_anth["input_tokens"], 100);
        assert_eq!(syn_anth["cache_read_input_tokens"], 400);
    }

    #[test]
    fn responses_evidence_observed_totals_and_counter_validation() {
        // Null response -> unavailable
        let unavail = responses_input_usage_evidence(&Value::Null);
        assert_eq!(unavail["status"]["input_tokens"], "unavailable");

        // Valid Responses payload
        let resp = json!({
            "usage": {
                "input_tokens": 1000,
                "input_tokens_details": {"cached_tokens": 700, "cache_write_tokens": 100},
            }
        });
        let ev = responses_input_usage_evidence(&resp);
        assert_eq!(ev["input_tokens"], 1000);
        assert_eq!(ev["cache_read"], 700);
        assert_eq!(ev["status"]["cache_read"], "observed");

        // Cached tokens > total -> invalid
        let bad_resp = json!({
            "usage": {
                "input_tokens": 100,
                "input_tokens_details": {"cached_tokens": 500},
            }
        });
        let bad_ev = responses_input_usage_evidence(&bad_resp);
        assert_eq!(bad_ev["cache_read"], Value::Null);
        assert_eq!(bad_ev["status"]["cache_read"], "invalid");

        // Missing input_tokens makes nested cached_tokens unverified
        let unverified = responses_input_usage_evidence(&json!({
            "usage": {"input_tokens_details": {"cached_tokens": 50}}
        }));
        assert_eq!(unverified["status"]["cache_read"], "unverified");

        // reported_responses_input_usage & observed_cache_read on Responses usage
        let usage_with_ev = json!({
            "_dispatch": {"protocol": "responses"},
            RESPONSES_INPUT_USAGE_KEY: Value::Object(ev),
        });
        assert!(is_responses_usage(&usage_with_ev));
        assert_eq!(observed_cache_read(&usage_with_ev), Some(700));

        // observed_usage_totals completeness rules
        assert_eq!(
            observed_usage_totals(
                &json!({"prompt_tokens": 500, "completion_tokens": 100}),
                false
            ),
            (600, true)
        );
        // Negative / invalid cache fails when require_valid_cache=true or anthropic convention
        assert_eq!(
            observed_usage_totals(
                &json!({"prompt_tokens": 500, "completion_tokens": 100, "cache_read_tokens": -1}),
                true,
            ),
            (600, false)
        );
        assert_eq!(
            observed_usage_totals(
                &json!({"input_tokens": 0, "output_tokens": 50, "cache_read_input_tokens": 400}),
                false,
            ),
            (450, false)
        );

        // validate_reported_usage_counters accepts valid counters and rejects bad shapes
        validate_reported_usage_counters(&json!({
            "prompt_tokens": 100,
            "completion_tokens": 20,
            "total_tokens": 120,
            "prompt_tokens_details": {"cached_tokens": 50},
        }))
        .unwrap();

        let err = validate_reported_usage_counters(&json!("not-object")).unwrap_err();
        assert_eq!(err.error_type, "ValueError");
        assert!(err.message.contains("must be an object"));

        let err = validate_reported_usage_counters(&json!({"prompt_tokens": 10})).unwrap_err();
        assert!(err.message.contains("missing output tokens"));

        let err = validate_reported_usage_counters(&json!({
            "prompt_tokens": -5,
            "completion_tokens": 10
        }))
        .unwrap_err();
        assert!(err
            .message
            .contains("prompt_tokens must be a non-negative integer"));

        let err = validate_reported_usage_counters(&json!({
            "prompt_tokens": 10,
            "completion_tokens": 5,
            "prompt_tokens_details": "bad"
        }))
        .unwrap_err();
        assert!(err
            .message
            .contains("prompt_tokens_details must be an object"));

        // billable_usage_evidence strips non-billing metadata
        let billable = billable_usage_evidence(&json!({
            "prompt_tokens": 100,
            "completion_tokens": 20,
            "prompt_tokens_details": {"cached_tokens": 40, "audio_tokens": 10},
            "_dispatch": {"model": "gpt-4o"},
        }));
        assert_eq!(billable["prompt_tokens"], 100);
        assert_eq!(
            billable["prompt_tokens_details"],
            json!({"cached_tokens": 40})
        );
        assert!(!billable.contains_key("_dispatch"));
    }

    #[test]
    fn compute_cost_bills_usd_cny_1h_ephemeral_cache_thinking_fallback_and_savings() {
        let pricing_data = json!({
            "usdToCny": 7.0,
            "inputPrice": 2.0,
            "outputPrice": 8.0,
            "cacheWriteMul": 1.25,
            "cacheReadMul": 0.10,
        })
        .as_object()
        .unwrap()
        .clone();

        // Empty usage returns None
        assert_eq!(
            compute_cost(
                &json!({}),
                "claude-sonnet-4",
                None,
                None,
                &pricing_data,
                true,
                false
            ),
            None
        );

        // Claude model with 5m + 1h ephemeral cache writes (1h gets 2.0x official schedule)
        let resolved = json!({
            "input": 3.0,
            "output": 15.0,
            "cacheWriteMul": 1.25,
            "cacheReadMul": 0.10,
            "currency": "USD",
            "_pricingSource": "catalog",
            "peakMul": 1.5,
            "selectedTier": {"id": "base", "maxPromptTokens": 200000},
        })
        .as_object()
        .unwrap()
        .clone();
        let usage = json!({
            "input_tokens": 1_000_000,
            "output_tokens": 0,
            "reasoning_tokens": 200_000,
            "cache_creation_input_tokens": 1_000_000,
            "cache_read_input_tokens": 2_000_000,
            "cache_creation": {"ephemeral_1h_input_tokens": 400_000},
        });
        let cost = compute_cost(
            &usage,
            "claude-sonnet-4",
            Some("anthropic"),
            Some(&resolved),
            &pricing_data,
            true,
            false,
        )
        .expect("cost should compute");

        // input: 1M * $3 = $3
        // cache_write: 0.6M * $3 * 1.25 ($2.25) + 0.4M * $3 * 2.0 ($2.40) = $4.65
        // cache_read: 2M * $3 * 0.10 = $0.60
        // output (thinking fallback since output==0): 0.2M * $15 = $3.00
        // total USD = $11.25, total CNY (@7.0) = 78.75
        assert_eq!(cost["outputTokens"], 200_000);
        assert_eq!(cost["totalInputTokens"], 4_000_000);
        assert_eq!(cost["cacheWrite1hTokens"], 400_000);
        assert_eq!(cost["costUsd"], 11.25);
        assert_eq!(cost["costCny"], 78.75);
        assert_eq!(cost["pricingSource"], "catalog");
        assert_eq!(cost["peakMultiplier"], 1.5);
        assert_eq!(cost["pricingSnapshot"]["tierId"], "base");
        assert_eq!(cost["pricingSnapshot"]["rates"]["cacheWrite1hMul"], 2.0);
        // No-cache input = 4M * $3 = $12.00; actual input+cache = $8.25 -> savings = $3.75
        assert_eq!(cost["cacheSavingsUsd"], 3.75);
        assert_eq!(cost["cacheSavingsCny"], 26.25);

        // CNY-denominated pricing converts back to USD by dividing by rate
        let cny_price = json!({
            "input": 7.0,
            "output": 14.0,
            "currency": "CNY",
        })
        .as_object()
        .unwrap()
        .clone();
        let cny_cost = compute_cost(
            &json!({"prompt_tokens": 1_000_000, "completion_tokens": 500_000}),
            "qwen-max",
            Some("dashscope"),
            Some(&cny_price),
            &pricing_data,
            false,
            true,
        )
        .unwrap();
        assert_eq!(cny_cost["costCny"], 14.0);
        assert_eq!(cny_cost["costUsd"], 2.0);
    }

    #[test]
    fn receipt_evidence_conflict_detection_and_fold_stored_quotes() {
        assert_eq!(
            receipt_identity(&json!({"usageReceiptId": "rcpt-1"})),
            Some(json!(["receipt", "rcpt-1"]))
        );
        assert_eq!(
            receipt_identity(&json!({"taskId": "task-9", "sourceRound": 2})),
            Some(json!(["native", "task-9", 2]))
        );
        assert_eq!(
            receipt_identity(&json!({"taskId": "task-9", "round": 0})),
            None
        );
        assert_eq!(receipt_identity(&json!({})), None);

        let complete_quote = json!({
            "inputCostUsd": 0.01,
            "outputCostUsd": 0.02,
            "cacheWriteCostUsd": 0.0,
            "cacheReadCostUsd": 0.005,
            "inputCostCny": 0.07,
            "outputCostCny": 0.14,
            "cacheWriteCostCny": 0.0,
            "cacheReadCostCny": 0.035,
            "pricingSource": "catalog",
            "inputTokens": 1000,
            "outputTokens": 500,
            "totalInputTokens": 1500,
            "cacheReadTokens": 500,
            "cacheWriteTokens": 0,
            "pricingSnapshot": {"model": "gpt-4o", "provider": "openai"},
        });
        assert!(has_complete_price(&complete_quote));
        assert!((component_amount(&complete_quote).unwrap() - 0.245).abs() < 1e-12);
        let err = component_amount(&json!({"inputCostCny": 1.0})).unwrap_err();
        assert_eq!(err.error_type, "KeyError");
        assert!(err.message.contains("missing or invalid component"));
        let err = component_amount(&json!("not-object")).unwrap_err();
        assert_eq!(err.error_type, "TypeError");
        assert!(err.message.contains("quote must be a dict"));

        let rounds = json!([
            {
                "usageReceiptId": "r-1",
                "model": "gpt-4o",
                "provider_id": "openai",
                "usage": {"prompt_tokens": 1500, "completion_tokens": 500, "cache_read_tokens": 500},
                "cost": complete_quote,
            },
            {
                "usageReceiptId": "r-2",
                "model": "gpt-4o",
                "provider_id": "openai",
                "usage": {"prompt_tokens": 1500, "completion_tokens": 500, "cache_read_tokens": 500},
                "cost": complete_quote,
            },
        ]);
        assert!(has_receipt_evidence(&rounds));

        // Taking an unobserved receipt returns KeyError
        let err = evidence_take(&json!({"records": {}, "seen": []}), &rounds, false).unwrap_err();
        assert_eq!(err.error_type, "KeyError");
        assert!(err.message.contains("unobserved receipt identity"));

        // Observe then fold across two clean receipt rounds
        let folded = fold_stored_quotes(&rounds, &json!({}), "gpt-4o", Some("openai")).unwrap();
        assert_eq!(folded["totalInputTokens"], 3000);
        assert_eq!(folded["outputTokens"], 1000);
        assert_eq!(folded["cacheReadTokens"], 1000);
        assert_eq!(folded["pricingSnapshot"]["kind"], "apiRoundAggregate");
        assert_eq!(folded["pricingSnapshot"]["rounds"], 2);
        assert_eq!(folded["pricingSnapshot"]["models"], json!(["gpt-4o"]));
        assert_eq!(folded["pricingSnapshot"]["providers"], json!(["openai"]));
        assert!(folded["pricingSnapshot"].get("partial").is_none());

        // Conflicting observations for the same receipt mark partial=true
        let conflicting = json!([
            {
                "usageReceiptId": "r-dup",
                "usage": {"prompt_tokens": 100, "completion_tokens": 20},
                "cost": complete_quote,
            },
            {
                "usageReceiptId": "r-dup",
                "usage": {"prompt_tokens": 999, "completion_tokens": 20},
                "cost": complete_quote,
            },
        ]);
        let st = Value::Object(evidence_observe(
            &json!({"records": {}, "seen": []}),
            &conflicting,
        ));
        let taken = evidence_take(&st, &conflicting, false).unwrap();
        assert_eq!(taken["partial"], true);
        assert_eq!(taken["allocated"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn usage_field_presence_distinguishes_missing_and_null_from_reported_zero() {
        // Absent keys and explicit null are unreported; a reported zero is reported.
        let missing = usage_field_presence(&json!({}));
        assert_eq!(missing, UsageFieldPresence::default());
        assert!(!missing.input && !missing.output && !missing.cache_read && !missing.cache_write);

        let nulls = usage_field_presence(&json!({
            "prompt_tokens": null,
            "completion_tokens": null,
            "cache_read_tokens": null,
            "cache_write_tokens": null,
            "prompt_tokens_details": { "cached_tokens": null, "cache_write_tokens": null },
            "input_tokens_details": { "cached_tokens": null, "cache_creation_input_tokens": null }
        }));
        assert_eq!(nulls, UsageFieldPresence::default());

        let zeros = usage_field_presence(&json!({
            "prompt_tokens": 0,
            "completion_tokens": 0,
            "cache_read_tokens": 0,
            "cache_write_tokens": 0
        }));
        assert_eq!(
            zeros,
            UsageFieldPresence {
                input: true,
                output: true,
                cache_read: true,
                cache_write: true,
            }
        );

        // Every shared flat alias and nested detail path reports presence the same way.
        for alias in [
            "prompt_tokens",
            "input_tokens",
            "inputTokens",
            "promptTokenCount",
        ] {
            let presence = usage_field_presence(&json!({ alias: 0 }));
            assert!(presence.input, "input alias {alias} must be reported");
            let presence = usage_field_presence(&json!({ alias: null }));
            assert!(
                !presence.input,
                "null input alias {alias} must stay unreported"
            );
        }
        for alias in [
            "completion_tokens",
            "output_tokens",
            "outputTokens",
            "candidatesTokenCount",
        ] {
            let presence = usage_field_presence(&json!({ alias: 0 }));
            assert!(presence.output, "output alias {alias} must be reported");
            let presence = usage_field_presence(&json!({ alias: null }));
            assert!(
                !presence.output,
                "null output alias {alias} must stay unreported"
            );
        }
        for alias in [
            "cache_read_tokens",
            "cache_read_input_tokens",
            "cached_tokens",
            "effectiveCachedTokens",
            "prompt_cache_hit_tokens",
            "cached_content_token_count",
            "cachedContentTokenCount",
            "cacheReadTokens",
        ] {
            let presence = usage_field_presence(&json!({ alias: 0 }));
            assert!(
                presence.cache_read,
                "cache_read alias {alias} must be reported"
            );
            let presence = usage_field_presence(&json!({ alias: null }));
            assert!(
                !presence.cache_read,
                "null cache_read alias {alias} must stay unreported"
            );
        }
        for alias in [
            "cache_write_tokens",
            "cache_creation_input_tokens",
            "cacheWriteTokens",
        ] {
            let presence = usage_field_presence(&json!({ alias: 0 }));
            assert!(
                presence.cache_write,
                "cache_write alias {alias} must be reported"
            );
            let presence = usage_field_presence(&json!({ alias: null }));
            assert!(
                !presence.cache_write,
                "null cache_write alias {alias} must stay unreported"
            );
        }
        for parent in ["prompt_tokens_details", "input_tokens_details"] {
            let reported = usage_field_presence(&json!({ parent: { "cached_tokens": 0 } }));
            assert!(
                reported.cache_read,
                "nested {parent}.cached_tokens=0 must be reported"
            );
            let nulled = usage_field_presence(&json!({ parent: { "cached_tokens": null } }));
            assert!(
                !nulled.cache_read,
                "nested {parent}.cached_tokens=null must stay unreported"
            );
            for child in ["cache_write_tokens", "cache_creation_input_tokens"] {
                let reported = usage_field_presence(&json!({ parent: { child: 0 } }));
                assert!(
                    reported.cache_write,
                    "nested {parent}.{child}=0 must be reported"
                );
                let nulled = usage_field_presence(&json!({ parent: { child: null } }));
                assert!(
                    !nulled.cache_write,
                    "nested {parent}.{child}=null must stay unreported"
                );
            }
        }
        // Non-object usage reports nothing.
        assert_eq!(
            usage_field_presence(&Value::Null),
            UsageFieldPresence::default()
        );
        assert_eq!(
            usage_field_presence(&json!([1, 2])),
            UsageFieldPresence::default()
        );
    }

    #[test]
    fn usage_field_presence_names_match_normalized_metric_semantics() {
        // The canonical metric names (input/output/cache_read/cache_write) are shared by
        // normalize_usage and UsageFieldPresence; total_tokens is derived separately from
        // split_input_tokens (total input) + output and never adds cache twice.
        let norm = normalize_usage(&json!({
            "prompt_tokens": 1000,
            "completion_tokens": 50,
            "cache_write_tokens": 100,
            "prompt_tokens_details": { "cached_tokens": 600 }
        }));
        for key in ["input", "output", "cache_read", "cache_write"] {
            assert!(norm.contains_key(key), "normalize_usage must expose {key}");
        }
        assert_eq!(norm["input"], 1000);
        assert_eq!(norm["output"], 50);
        assert_eq!(norm["cache_read"], 600);
        assert_eq!(norm["cache_write"], 100);
        let (uncached, total_input) = split_input_tokens(&json!({
            "prompt_tokens": 1000,
            "completion_tokens": 50,
            "cache_write_tokens": 100,
            "prompt_tokens_details": { "cached_tokens": 600 }
        }));
        assert_eq!(uncached, 300);
        assert_eq!(total_input, 1000);
        assert_eq!(total_input + 50, 1050);
    }
}
