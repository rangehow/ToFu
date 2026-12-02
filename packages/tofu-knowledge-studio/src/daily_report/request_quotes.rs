//! Pure-Rust port of request-quote receipt reconciliation (`lib/request_quotes.py`),
//! usage normalization & cache convention detection (`lib/cost.py`), exact `fsum`,
//! and union-find residual lower bounds (`lib/daily_report/cost.py`).

use crate::daily_report::todos::is_truthy;
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};

// ── Numeric helpers ───────────────────────────────────────────────────────

#[inline]
pub fn nonneg_finite_f64(val: Option<&Value>) -> Option<f64> {
    match val {
        Some(Value::Number(n)) => n.as_f64().filter(|f| f.is_finite() && *f >= 0.0),
        _ => None,
    }
}

#[inline]
fn try_py_int(val: &Value) -> Option<i64> {
    match val {
        Value::Bool(b) => Some(if *b { 1 } else { 0 }),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(i)
            } else if let Some(u) = n.as_u64() {
                i64::try_from(u).ok()
            } else {
                n.as_f64()
                    .filter(|f| f.is_finite())
                    .map(|f| f.trunc() as i64)
            }
        }
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

#[inline]
fn py_int_or_zero(val: Option<&Value>) -> i64 {
    match val {
        None | Some(Value::Null) => 0,
        Some(v) => {
            if !is_truthy(Some(v)) {
                0
            } else {
                try_py_int(v).unwrap_or(0)
            }
        }
    }
}

/// Shewchuk exact floating-point summation matching Python `math.fsum`.
pub fn py_fsum(values: &[f64]) -> f64 {
    let mut partials: Vec<f64> = Vec::with_capacity(values.len());
    for &x_init in values {
        if !x_init.is_finite() {
            return values.iter().copied().sum();
        }
        let mut x = x_init;
        let mut i = 0usize;
        let len = partials.len();
        for j in 0..len {
            let mut y = partials[j];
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
    let mut hi = 0.0f64;
    if n > 0 {
        n -= 1;
        hi = partials[n];
        while n > 0 {
            let x = hi;
            n -= 1;
            let y = partials[n];
            hi = x + y;
            let lo = y - (hi - x);
            if lo != 0.0 {
                if n > 0
                    && ((lo < 0.0 && partials[n - 1] < 0.0) || (lo > 0.0 && partials[n - 1] > 0.0))
                {
                    let y2 = lo * 2.0;
                    let x2 = hi + y2;
                    if y2 == x2 - hi {
                        hi = x2;
                    }
                }
                break;
            }
        }
    }
    hi
}

// ── Usage normalization & cache convention (mirrors lib/cost.py) ──────────

const INPUT_ALIASES: &[&str] = &["prompt_tokens", "input_tokens"];
const OUTPUT_ALIASES: &[&str] = &["completion_tokens", "output_tokens"];
const CACHE_WRITE_ALIASES: &[&str] = &["cache_write_tokens", "cache_creation_input_tokens"];
const CACHE_READ_ALIASES: &[&str] = &[
    "cache_read_tokens",
    "cache_read_input_tokens",
    "cached_tokens",
    "effectiveCachedTokens",
    "prompt_cache_hit_tokens",
    "cached_content_token_count",
];
const THINKING_ALIASES: &[&str] = &["reasoning_tokens", "thinking_tokens"];
const ANTHROPIC_RESIDUAL_KEYS: &[&str] =
    &["cache_read_input_tokens", "cache_creation_input_tokens"];

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct NormalizedUsage {
    pub input: i64,
    pub output: i64,
    pub cache_write: i64,
    pub cache_read: i64,
    pub thinking: i64,
}

fn first_truthy_int(usage: &Map<String, Value>, keys: &[&str]) -> i64 {
    for &k in keys {
        if let Some(v) = usage.get(k) {
            if is_truthy(Some(v)) {
                return try_py_int(v).unwrap_or(0);
            }
        }
    }
    0
}

fn nested_truthy_int(usage: &Map<String, Value>, parent_key: &str, child_key: &str) -> i64 {
    let Some(parent) = usage.get(parent_key).and_then(Value::as_object) else {
        return 0;
    };
    let Some(v) = parent.get(child_key) else {
        return 0;
    };
    if !is_truthy(Some(v)) {
        return 0;
    }
    try_py_int(v).unwrap_or(0)
}

pub fn normalize_usage(usage: &Map<String, Value>) -> NormalizedUsage {
    let input = first_truthy_int(usage, INPUT_ALIASES);
    let output = first_truthy_int(usage, OUTPUT_ALIASES);
    let cache_write = first_truthy_int(usage, CACHE_WRITE_ALIASES);
    let mut cache_read = first_truthy_int(usage, CACHE_READ_ALIASES);
    if cache_read == 0 {
        cache_read = nested_truthy_int(usage, "prompt_tokens_details", "cached_tokens");
    }
    let mut thinking = first_truthy_int(usage, THINKING_ALIASES);
    if thinking == 0 {
        thinking = nested_truthy_int(usage, "completion_tokens_details", "reasoning_tokens");
    }
    NormalizedUsage {
        input,
        output,
        cache_write,
        cache_read,
        thinking,
    }
}

fn nested_cached(usage: &Map<String, Value>) -> i64 {
    for &k in &[
        "cached_tokens",
        "effectiveCachedTokens",
        "prompt_cache_hit_tokens",
        "cached_content_token_count",
    ] {
        if let Some(v) = usage.get(k) {
            if is_truthy(Some(v)) {
                if let Some(n) = try_py_int(v) {
                    return n;
                }
            }
        }
    }
    if let Some(details) = usage
        .get("prompt_tokens_details")
        .and_then(Value::as_object)
    {
        return py_int_or_zero(details.get("cached_tokens"));
    }
    0
}

pub fn usage_cache_convention(usage: &Map<String, Value>) -> &'static str {
    if ANTHROPIC_RESIDUAL_KEYS
        .iter()
        .any(|&k| usage.get(k).is_some_and(|v| !v.is_null()))
    {
        return "anthropic";
    }
    if usage.get("prompt_tokens").is_some_and(|v| !v.is_null()) {
        let cr_flat = py_int_or_zero(usage.get("cache_read_tokens"));
        let cached = if cr_flat != 0 {
            cr_flat
        } else {
            nested_cached(usage)
        };
        let written = py_int_or_zero(usage.get("cache_write_tokens"));
        let prompt = py_int_or_zero(usage.get("prompt_tokens"));
        if cached + written > prompt {
            return "anthropic";
        }
        return "openai";
    }
    if usage.get("input_tokens").is_some_and(|v| !v.is_null()) {
        return "anthropic";
    }
    "openai"
}

fn anthropic_residual_input(usage: &Map<String, Value>, normalized_input: i64) -> i64 {
    if let Some(native) = usage.get("input_tokens") {
        if !native.is_null() {
            if !is_truthy(Some(native)) {
                return 0;
            }
            if let Some(n) = try_py_int(native) {
                return n;
            }
        }
    }
    normalized_input
}

pub fn split_input_tokens(usage: &Map<String, Value>) -> (i64, i64) {
    let u = normalize_usage(usage);
    if u.cache_write == 0 && u.cache_read == 0 {
        return (u.input, u.input);
    }
    if usage_cache_convention(usage) == "anthropic" {
        let cold = anthropic_residual_input(usage, u.input);
        return (cold, cold + u.cache_write + u.cache_read);
    }
    let uncached = (u.input - u.cache_write - u.cache_read).max(0);
    let total = if u.input == 0 {
        u.cache_write + u.cache_read
    } else {
        u.input
    };
    (uncached, total)
}

pub fn cache_write_1h_tokens(usage: &Map<String, Value>, cache_write: i64) -> i64 {
    let Some(detail) = usage.get("cache_creation").and_then(Value::as_object) else {
        return 0;
    };
    let Some(Value::Number(n)) = detail.get("ephemeral_1h_input_tokens") else {
        return 0;
    };
    let Some(f) = n.as_f64().filter(|f| f.is_finite()) else {
        return 0;
    };
    (f.trunc() as i64).min(cache_write).max(0)
}

// ── Request quotes & RequestEvidence ──────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ReceiptIdentity {
    Receipt(String),
    Native(String, i64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PopKey {
    InputTokens,
    OutputTokens,
    TotalInputTokens,
    CacheReadTokens,
    CacheWriteTokens,
    CacheWrite1hTokens,
}

const POP_FIVE_KEYS: [(&str, PopKey); 5] = [
    ("inputTokens", PopKey::InputTokens),
    ("outputTokens", PopKey::OutputTokens),
    ("totalInputTokens", PopKey::TotalInputTokens),
    ("cacheReadTokens", PopKey::CacheReadTokens),
    ("cacheWriteTokens", PopKey::CacheWriteTokens),
];

#[derive(Debug, Default, Clone)]
pub struct Population {
    pub input: Option<f64>,
    pub output: Option<f64>,
    pub total_input: Option<f64>,
    pub cache_read: Option<f64>,
    pub cache_write: Option<f64>,
    pub cache_write_1h: Option<f64>,
}

impl Population {
    pub fn get(&self, key: PopKey) -> Option<f64> {
        match key {
            PopKey::InputTokens => self.input,
            PopKey::OutputTokens => self.output,
            PopKey::TotalInputTokens => self.total_input,
            PopKey::CacheReadTokens => self.cache_read,
            PopKey::CacheWriteTokens => self.cache_write,
            PopKey::CacheWrite1hTokens => self.cache_write_1h,
        }
    }

    pub fn set(&mut self, key: PopKey, val: Option<f64>) {
        match key {
            PopKey::InputTokens => self.input = val,
            PopKey::OutputTokens => self.output = val,
            PopKey::TotalInputTokens => self.total_input = val,
            PopKey::CacheReadTokens => self.cache_read = val,
            PopKey::CacheWriteTokens => self.cache_write = val,
            PopKey::CacheWrite1hTokens => self.cache_write_1h = val,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.input.is_none()
            && self.output.is_none()
            && self.total_input.is_none()
            && self.cache_read.is_none()
            && self.cache_write.is_none()
            && self.cache_write_1h.is_none()
    }

    pub fn has_all_five(&self) -> bool {
        self.input.is_some()
            && self.output.is_some()
            && self.total_input.is_some()
            && self.cache_read.is_some()
            && self.cache_write.is_some()
    }

    fn iter_entries(&self) -> impl Iterator<Item = (PopKey, f64)> {
        [
            (PopKey::InputTokens, self.input),
            (PopKey::OutputTokens, self.output),
            (PopKey::TotalInputTokens, self.total_input),
            (PopKey::CacheReadTokens, self.cache_read),
            (PopKey::CacheWriteTokens, self.cache_write),
            (PopKey::CacheWrite1hTokens, self.cache_write_1h),
        ]
        .into_iter()
        .filter_map(|(k, v)| v.map(|n| (k, n)))
    }
}

pub fn population_total(pop: &Population) -> f64 {
    let input_count = pop.total_input.unwrap_or_else(|| {
        pop.input.unwrap_or(0.0) + pop.cache_read.unwrap_or(0.0) + pop.cache_write.unwrap_or(0.0)
    });
    input_count + pop.output.unwrap_or(0.0)
}

#[derive(Debug, Clone)]
pub struct PriceQuote {
    pub input_cost_usd: Option<f64>,
    pub output_cost_usd: Option<f64>,
    pub cache_write_cost_usd: Option<f64>,
    pub cache_read_cost_usd: Option<f64>,
    pub input_cost_cny: f64,
    pub output_cost_cny: f64,
    pub cache_write_cost_cny: f64,
    pub cache_read_cost_cny: f64,
    pub pricing_source: String,
}

impl PartialEq for PriceQuote {
    fn eq(&self, other: &Self) -> bool {
        self.input_cost_usd == other.input_cost_usd
            && self.output_cost_usd == other.output_cost_usd
            && self.cache_write_cost_usd == other.cache_write_cost_usd
            && self.cache_read_cost_usd == other.cache_read_cost_usd
            && self.input_cost_cny == other.input_cost_cny
            && self.output_cost_cny == other.output_cost_cny
            && self.cache_write_cost_cny == other.cache_write_cost_cny
            && self.cache_read_cost_cny == other.cache_read_cost_cny
            && self.pricing_source == other.pricing_source
    }
}

pub fn component_amount(quote: &PriceQuote) -> f64 {
    py_fsum(&[
        quote.input_cost_cny,
        quote.output_cost_cny,
        quote.cache_read_cost_cny,
        quote.cache_write_cost_cny,
    ])
}

pub fn receipt_identity(row: &Map<String, Value>) -> Option<ReceiptIdentity> {
    if let Some(receipt) = row.get("usageReceiptId").and_then(Value::as_str) {
        if !receipt.is_empty() {
            return Some(ReceiptIdentity::Receipt(receipt.to_owned()));
        }
    }
    let task_id = row.get("taskId").and_then(Value::as_str)?;
    if task_id.is_empty() {
        return None;
    }
    let origin_val = if row.contains_key("sourceRound") {
        row.get("sourceRound")
    } else {
        row.get("round")
    };
    let origin = match origin_val {
        Some(Value::Number(n)) => n.as_i64().filter(|&i| i > 0)?,
        _ => return None,
    };
    Some(ReceiptIdentity::Native(task_id.to_owned(), origin))
}

fn has_numbers(value: Option<&Value>, keys: &[&str]) -> bool {
    let Some(obj) = value.and_then(Value::as_object) else {
        return false;
    };
    keys.iter()
        .all(|&k| nonneg_finite_f64(obj.get(k)).is_some())
}

pub fn has_complete_price(quote: Option<&Value>) -> bool {
    const COMPONENT_KEYS: &[&str] = &[
        "inputCostCny",
        "outputCostCny",
        "cacheReadCostCny",
        "cacheWriteCostCny",
    ];
    let Some(obj) = quote.and_then(Value::as_object) else {
        return false;
    };
    COMPONENT_KEYS
        .iter()
        .all(|&k| nonneg_finite_f64(obj.get(k)).is_some())
        && obj.get("pricingSource").and_then(Value::as_str).is_some()
}

fn known_channel(usage: &Map<String, Value>, flat: &[&str], nested: &[(&str, &str)]) -> bool {
    if flat
        .iter()
        .any(|&k| nonneg_finite_f64(usage.get(k)).is_some())
    {
        return true;
    }
    for &(parent, key) in nested {
        if let Some(p_obj) = usage.get(parent).and_then(Value::as_object) {
            if nonneg_finite_f64(p_obj.get(key)).is_some() {
                return true;
            }
        }
    }
    false
}

pub fn usage_population(usage: Option<&Map<String, Value>>, sparse: bool) -> Option<Population> {
    let usage = usage?;
    if usage.is_empty() {
        return None;
    }
    let counts = normalize_usage(usage);
    let (cold, total) = split_input_tokens(usage);
    let mut pop = Population::default();

    if known_channel(usage, INPUT_ALIASES, &[]) {
        if !sparse {
            pop.input = Some(cold as f64);
            pop.total_input = Some(total as f64);
        } else if usage_cache_convention(usage) == "anthropic" {
            pop.input = Some(cold as f64);
        } else {
            pop.total_input = Some(total as f64);
        }
    }
    if known_channel(usage, OUTPUT_ALIASES, &[])
        || known_channel(
            usage,
            THINKING_ALIASES,
            &[("completion_tokens_details", "reasoning_tokens")],
        )
    {
        let out_val = if counts.output != 0 {
            counts.output
        } else {
            counts.thinking
        };
        pop.output = Some(out_val as f64);
    }
    if known_channel(
        usage,
        CACHE_READ_ALIASES,
        &[("prompt_tokens_details", "cached_tokens")],
    ) {
        pop.cache_read = Some(counts.cache_read as f64);
    }
    if known_channel(usage, CACHE_WRITE_ALIASES, &[]) {
        pop.cache_write = Some(counts.cache_write as f64);
        if !sparse || usage.contains_key("cache_creation") || counts.cache_write == 0 {
            pop.cache_write_1h = Some(cache_write_1h_tokens(usage, counts.cache_write) as f64);
        }
    }

    if pop.is_empty() {
        None
    } else {
        Some(pop)
    }
}

fn merge_usage_observations(
    target: &mut Map<String, Value>,
    usage: &Map<String, Value>,
    conflicts: &mut HashSet<Vec<String>>,
    path: &[String],
) {
    for (key, value) in usage {
        if key.starts_with('_') {
            continue;
        }
        let mut child_path = Vec::with_capacity(path.len() + 1);
        child_path.extend_from_slice(path);
        child_path.push(key.clone());
        if conflicts.contains(&child_path) {
            continue;
        }
        if let Value::Object(child_usage) = value {
            let entry = target
                .entry(key.clone())
                .or_insert_with(|| Value::Object(Map::new()));
            if let Value::Object(child_target) = entry {
                merge_usage_observations(child_target, child_usage, conflicts, &child_path);
            }
        } else if let Some(num) = nonneg_finite_f64(Some(value)) {
            match target.get(key) {
                None => {
                    target.insert(key.clone(), value.clone());
                }
                Some(existing) if nonneg_finite_f64(Some(existing)) == Some(num) => {
                    target.insert(key.clone(), value.clone());
                }
                Some(_) => {
                    target.remove(key);
                    conflicts.insert(child_path);
                }
            }
        }
    }
}

fn join_wire_population(wire: &Map<String, Value>, quoted: &Population) -> Population {
    let mut pop = usage_population(Some(wire), true).unwrap_or_default();
    if let (Some(total), Some(cold)) = (quoted.total_input, quoted.input) {
        let prompt = nonneg_finite_f64(wire.get("prompt_tokens"));
        let native = nonneg_finite_f64(wire.get("input_tokens"));
        if pop.total_input.is_some() && prompt == Some(cold) && total != cold {
            pop.total_input = None;
        }
        if pop.input.is_some()
            && native == Some(total)
            && total != cold
            && !wire.contains_key("cache_read_input_tokens")
            && !wire.contains_key("cache_creation_input_tokens")
        {
            pop.input = None;
        }
    }
    pop
}

fn extract_evidence(row: &Value) -> (Option<Population>, Option<PriceQuote>, bool) {
    let Some(obj) = row.as_object() else {
        return (None, None, true);
    };
    let quote = obj.get("cost");
    let pop_keys = [
        "inputTokens",
        "outputTokens",
        "totalInputTokens",
        "cacheReadTokens",
        "cacheWriteTokens",
    ];
    let population = if has_numbers(quote, &pop_keys) {
        quote.and_then(Value::as_object).map(|q| {
            let mut p = Population::default();
            for &(k, pk) in &POP_FIVE_KEYS {
                p.set(pk, nonneg_finite_f64(q.get(k)));
            }
            p.cache_write_1h = Some(nonneg_finite_f64(q.get("cacheWrite1hTokens")).unwrap_or(0.0));
            p
        })
    } else {
        usage_population(obj.get("usage").and_then(Value::as_object), true)
    };

    let price = if has_complete_price(quote) {
        quote.and_then(Value::as_object).map(|q| PriceQuote {
            input_cost_usd: q.get("inputCostUsd").and_then(Value::as_f64),
            output_cost_usd: q.get("outputCostUsd").and_then(Value::as_f64),
            cache_write_cost_usd: q.get("cacheWriteCostUsd").and_then(Value::as_f64),
            cache_read_cost_usd: q.get("cacheReadCostUsd").and_then(Value::as_f64),
            input_cost_cny: nonneg_finite_f64(q.get("inputCostCny")).unwrap_or(0.0),
            output_cost_cny: nonneg_finite_f64(q.get("outputCostCny")).unwrap_or(0.0),
            cache_write_cost_cny: nonneg_finite_f64(q.get("cacheWriteCostCny")).unwrap_or(0.0),
            cache_read_cost_cny: nonneg_finite_f64(q.get("cacheReadCostCny")).unwrap_or(0.0),
            pricing_source: q
                .get("pricingSource")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
        })
    } else {
        None
    };

    let uncertain = is_truthy(obj.get("pricingEvidence"));
    (population, price, uncertain)
}

fn derive_population(observed: &Population, conflicts: &HashSet<PopKey>) -> Option<Population> {
    let mut pop = Population::default();
    for (k, v) in observed.iter_entries() {
        if !conflicts.contains(&k) {
            pop.set(k, Some(v));
        }
    }
    if pop.total_input.is_none() && !conflicts.contains(&PopKey::TotalInputTokens) {
        if let (Some(inp), Some(cr), Some(cw)) = (pop.input, pop.cache_read, pop.cache_write) {
            pop.total_input = Some(inp + cr + cw);
        }
    }
    if pop.input.is_none() && !conflicts.contains(&PopKey::InputTokens) {
        if let (Some(total), Some(cr), Some(cw)) =
            (pop.total_input, pop.cache_read, pop.cache_write)
        {
            let residual = total - (cr + cw);
            if residual >= 0.0 {
                pop.input = Some(residual);
            }
        }
    }
    if pop.is_empty() {
        None
    } else {
        Some(pop)
    }
}

#[derive(Default)]
struct EvidenceRecord {
    quoted: Population,
    quoted_conflicts: HashSet<PopKey>,
    prices: Vec<PriceQuote>,
    uncertain: bool,
    wire: Map<String, Value>,
    wire_conflicts: HashSet<Vec<String>>,
    claims: HashMap<&'static str, Vec<f64>>,
    explicit: Map<String, Value>,
    explicit_conflicts: HashSet<Vec<String>>,
}

pub struct TakeResult {
    pub allocated: Vec<(Option<Population>, Option<PriceQuote>)>,
    pub covered: Vec<Population>,
    pub partial: bool,
    pub unknown_ids: Vec<Option<ReceiptIdentity>>,
}

#[derive(Default)]
pub struct RequestEvidence {
    records: HashMap<ReceiptIdentity, EvidenceRecord>,
    seen: HashSet<ReceiptIdentity>,
}

impl RequestEvidence {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn begin_fold(&mut self) {
        self.seen.clear();
    }

    pub fn observe(&mut self, rounds: &[Value]) {
        const POP_KEYS: &[&str] = &[
            "inputTokens",
            "outputTokens",
            "totalInputTokens",
            "cacheReadTokens",
            "cacheWriteTokens",
        ];
        for row in rounds {
            let Some(row_obj) = row.as_object() else {
                continue;
            };
            let Some(identity) = receipt_identity(row_obj) else {
                continue;
            };
            let (mut population, price, uncertain) = extract_evidence(row);
            let record = self.records.entry(identity).or_default();

            if let Some(raw) = row_obj.get("usage").and_then(Value::as_object) {
                for &key in &["prompt_tokens", "input_tokens"] {
                    if let Some(val) = nonneg_finite_f64(raw.get(key)) {
                        let claims = record.claims.entry(key).or_default();
                        if claims.len() < 3 && !claims.contains(&val) {
                            claims.push(val);
                        }
                    }
                }
                if ANTHROPIC_RESIDUAL_KEYS
                    .iter()
                    .any(|&k| raw.get(k).is_some_and(|v| !v.is_null()))
                {
                    if let Some(cold) = usage_population(Some(raw), true).and_then(|p| p.input) {
                        let mut one = Map::new();
                        one.insert("inputTokens".into(), serde_json::json!(cold));
                        merge_usage_observations(
                            &mut record.explicit,
                            &one,
                            &mut record.explicit_conflicts,
                            &[],
                        );
                    }
                }
                merge_usage_observations(&mut record.wire, raw, &mut record.wire_conflicts, &[]);
            }

            let quoted = row_obj.get("cost");
            if !has_numbers(quoted, POP_KEYS) {
                population = None;
            }
            if let Some(pop) = population {
                for (k, v) in pop.iter_entries() {
                    if let Some(prev) = record.quoted.get(k) {
                        if prev != v {
                            record.quoted_conflicts.insert(k);
                        }
                    }
                    record.quoted.set(k, Some(v));
                }
            }
            if let Some(pr) = price {
                if !record.prices.contains(&pr) && record.prices.len() < 2 {
                    record.prices.push(pr);
                }
            }
            record.uncertain |= uncertain;
        }
    }

    pub fn take(&mut self, rounds: &[Value], exclude_anonymous_usage: bool) -> TakeResult {
        let mut allocated = Vec::new();
        let mut covered = Vec::new();
        let mut partial = false;
        let mut unknown_ids = Vec::new();
        let mut visited: HashSet<ReceiptIdentity> = HashSet::new();

        for row in rounds {
            let identity = row.as_object().and_then(receipt_identity);
            let (population, price, uncertain, fresh) = if let Some(ref id) = identity {
                if !visited.insert(id.clone()) {
                    continue;
                }
                let record = &self.records[id];
                let mut wire_conflicts = record.wire_conflicts.clone();
                if let (Some(cold), Some(total)) = (record.quoted.input, record.quoted.total_input)
                {
                    wire_conflicts.retain(|path| {
                        if path.len() == 1 {
                            if let Some(claim_vals) = record.claims.get(path[0].as_str()) {
                                if claim_vals.iter().all(|&c| c == cold || c == total) {
                                    return false;
                                }
                            }
                        }
                        true
                    });
                }
                let mut observed = join_wire_population(&record.wire, &record.quoted);
                if wire_conflicts.contains(&vec!["prompt_tokens".to_owned()])
                    || wire_conflicts.contains(&vec!["input_tokens".to_owned()])
                {
                    observed.input = None;
                    observed.total_input = None;
                }
                let mut conflicts = record.quoted_conflicts.clone();
                for (k, obs_v) in observed.iter_entries() {
                    if let Some(q_v) = record.quoted.get(k) {
                        if obs_v != q_v {
                            conflicts.insert(k);
                        }
                    }
                }
                let mut unc = record.uncertain || !conflicts.is_empty();
                for protected in [PopKey::InputTokens, PopKey::TotalInputTokens] {
                    if !record.quoted_conflicts.contains(&protected) {
                        conflicts.remove(&protected);
                    }
                }
                let mut merged = observed;
                for (k, q_v) in record.quoted.iter_entries() {
                    merged.set(k, Some(q_v));
                }
                let pop = derive_population(&merged, &conflicts);
                let explicit_disagrees = record.explicit.get("inputTokens").is_some_and(|v| {
                    record
                        .quoted
                        .input
                        .is_some_and(|q_in| nonneg_finite_f64(Some(v)) != Some(q_in))
                });
                unc |= !wire_conflicts.is_empty()
                    || !record.explicit_conflicts.is_empty()
                    || explicit_disagrees
                    || !conflicts.is_empty();
                let pr = if record.prices.len() == 1 {
                    Some(record.prices[0].clone())
                } else {
                    None
                };
                let is_fresh = self.seen.insert(id.clone());
                (pop, pr, unc, is_fresh)
            } else {
                let (pop_raw, pr, unc) = extract_evidence(row);
                let empty_conflicts = HashSet::new();
                let pop = derive_population(&pop_raw.unwrap_or_default(), &empty_conflicts);
                (pop, pr, unc, true)
            };

            partial |= population.is_none()
                || !population.as_ref().is_some_and(Population::has_all_five)
                || price.is_none()
                || uncertain
                || !matches!(identity, Some(ReceiptIdentity::Receipt(_)));

            if exclude_anonymous_usage && identity.is_none() && price.is_none() {
                unknown_ids.push(None);
                continue;
            }
            if let Some(ref pop) = population {
                covered.push(pop.clone());
            }
            if population.is_none()
                || !population
                    .as_ref()
                    .is_some_and(|p| p.total_input.is_some() && p.output.is_some())
            {
                unknown_ids.push(identity.clone());
            }
            if fresh {
                allocated.push((population, price));
            }
        }

        TakeResult {
            allocated,
            covered,
            partial,
            unknown_ids,
        }
    }
}

// ── Union-Find residual lower bounds ──────────────────────────────────────

fn uf_root(
    parents: &mut HashMap<ReceiptIdentity, ReceiptIdentity>,
    key: &ReceiptIdentity,
) -> ReceiptIdentity {
    parents.entry(key.clone()).or_insert_with(|| key.clone());
    let mut cur = key.clone();
    loop {
        let p = parents[&cur].clone();
        if p == cur {
            return cur;
        }
        let gp = parents[&p].clone();
        parents.insert(cur.clone(), gp.clone());
        cur = gp;
    }
}

pub type RowUsageRef<'a> = (Option<&'a [Value]>, &'a Map<String, Value>);

/// Compute conservative lower-bound unallocated token counts per ordered row index.
pub fn residual_lower_bounds_slice<'a>(
    rows: &[RowUsageRef<'a>],
    evidence: &mut RequestEvidence,
) -> HashMap<usize, f64> {
    let mut parents: HashMap<ReceiptIdentity, ReceiptIdentity> = HashMap::new();
    let mut candidates: Vec<(ReceiptIdentity, usize, f64)> = Vec::new();
    let mut anonymous: (usize, f64) = (0, 0.0);

    for (index, &(rounds_opt, usage)) in rows.iter().enumerate() {
        let Some(rounds) = rounds_opt else {
            continue;
        };
        let taken = evidence.take(rounds, true);
        let covered = taken.covered;
        let unknown = taken.unknown_ids;
        if unknown.is_empty() {
            continue;
        }
        let named: Vec<ReceiptIdentity> = unknown.iter().filter_map(Clone::clone).collect();
        let has_none = unknown.iter().any(Option::is_none);
        let anonymous_observed = if has_none {
            rounds
                .iter()
                .filter_map(Value::as_object)
                .filter(|r| receipt_identity(r).is_none() && !has_complete_price(r.get("cost")))
                .map(|r| {
                    usage_population(r.get("usage").and_then(Value::as_object), true)
                        .map_or(0.0, |p| population_total(&p))
                })
                .fold(0.0f64, f64::max)
        } else {
            0.0
        };
        let aggregate = usage_population(Some(usage), false);
        let residual = match aggregate {
            Some(agg) => {
                let cov_sum: f64 = covered.iter().map(population_total).sum();
                population_total(&agg) - cov_sum
            }
            None => 0.0,
        };
        if !named.is_empty() && anonymous_observed == 0.0 {
            let first = uf_root(&mut parents, &named[0]);
            for key in &named[1..] {
                let rk = uf_root(&mut parents, key);
                parents.insert(rk, first.clone());
            }
            if residual > 0.0 {
                candidates.push((first, index, residual));
            }
        } else {
            let witness = residual.max(anonymous_observed);
            if witness > anonymous.1 {
                anonymous = (index, witness);
            }
        }
    }

    let mut best: HashMap<ReceiptIdentity, (usize, f64)> = HashMap::new();
    for (key, index, bound) in candidates {
        let group = uf_root(&mut parents, &key);
        let cur_best = best.get(&group).map_or(0.0, |v| v.1);
        if bound > cur_best {
            best.insert(group, (index, bound));
        }
    }

    let mut result: HashMap<usize, f64> = HashMap::new();
    for &(index, bound) in best.values() {
        result.insert(index, bound);
    }
    let sum_values: f64 = result.values().sum();
    let (anon_idx, witness) = anonymous;
    let excess = witness - sum_values;
    if excess > 0.0 {
        *result.entry(anon_idx).or_insert(0.0) += excess;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_py_fsum_precision() {
        let vals = [1e100, 1.0, -1e100, 1e-100, 1e50, -1.0, -1e50];
        assert_eq!(py_fsum(&vals), 1e-100);
    }

    #[test]
    fn test_cache_convention_and_split() {
        let openai = json!({"prompt_tokens": 6000, "prompt_tokens_details": {"cached_tokens": 6000}, "completion_tokens": 1000});
        let m = openai.as_object().unwrap();
        assert_eq!(usage_cache_convention(m), "openai");
        assert_eq!(split_input_tokens(m), (0, 6000));

        let anthropic = json!({"input_tokens": 10, "cache_read_input_tokens": 80, "cache_creation_input_tokens": 10});
        let ma = anthropic.as_object().unwrap();
        assert_eq!(usage_cache_convention(ma), "anthropic");
        assert_eq!(split_input_tokens(ma), (10, 100));

        let hybrid = json!({"prompt_tokens": 11, "cache_read_tokens": 79});
        let mh = hybrid.as_object().unwrap();
        assert_eq!(usage_cache_convention(mh), "anthropic");
        assert_eq!(split_input_tokens(mh), (11, 90));
    }

    #[test]
    fn test_request_evidence_reconcile_and_dedup() {
        let priced = json!({
            "usageReceiptId": "same",
            "cost": {
                "inputTokens": 150000, "outputTokens": 0, "totalInputTokens": 150000,
                "cacheReadTokens": 0, "cacheWriteTokens": 0,
                "inputCostCny": 0.30, "outputCostCny": 0.0,
                "cacheReadCostCny": 0.0, "cacheWriteCostCny": 0.0,
                "pricingSource": "resolved_price"
            }
        });
        let id_only = json!({"usageReceiptId": "same"});
        let rounds = vec![id_only, priced];
        let mut ev = RequestEvidence::new();
        ev.observe(&rounds);
        ev.begin_fold();
        let taken = ev.take(&rounds, true);
        assert!(!taken.partial);
        assert_eq!(taken.allocated.len(), 1);
        assert_eq!(
            component_amount(taken.allocated[0].1.as_ref().unwrap()),
            0.30
        );
    }
}
