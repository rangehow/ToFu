//! Flow child accounting: settled invocation -> phase -> distinct run summary
//! (`packages/tofu-orchestration/src`).

use serde_json::{json, Map, Value};

const ROUND_FIELDS: &[&str] = &[
    "round",
    "model",
    "provider_id",
    "providerId",
    "resolvedModel",
    "tag",
    "kind",
    "responseAuthoring",
    "requestId",
    "requestTag",
];

const USAGE_FIELDS: &[&str] = &[
    "prompt_tokens",
    "input_tokens",
    "completion_tokens",
    "output_tokens",
    "total_tokens",
    "cache_write_tokens",
    "cache_creation_input_tokens",
    "cache_read_tokens",
    "cache_read_input_tokens",
    "cached_tokens",
    "effectiveCachedTokens",
    "prompt_cache_hit_tokens",
    "cached_content_token_count",
    "reasoning_tokens",
    "thinking_tokens",
];

const DETAIL_FIELDS: &[(&str, &[&str])] = &[
    ("prompt_tokens_details", &["cached_tokens", "audio_tokens"]),
    (
        "completion_tokens_details",
        &[
            "reasoning_tokens",
            "audio_tokens",
            "accepted_prediction_tokens",
            "rejected_prediction_tokens",
        ],
    ),
    ("input_tokens_details", &["cached_tokens", "audio_tokens"]),
    (
        "output_tokens_details",
        &["reasoning_tokens", "audio_tokens"],
    ),
    (
        "cache_creation",
        &["ephemeral_5m_input_tokens", "ephemeral_1h_input_tokens"],
    ),
];

const COST_AMOUNTS: &[&str] = &[
    "costUsd",
    "costCny",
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

const ADDITIVE_USAGE_DETAILS: &[&str] = &[
    "prompt_tokens_details",
    "completion_tokens_details",
    "input_tokens_details",
    "output_tokens_details",
    "cache_creation",
];

fn is_valid_nonneg_number(v: Option<&Value>) -> bool {
    let Some(val) = v else {
        return false;
    };
    if val.is_boolean() {
        return false;
    }
    match val {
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

fn add_json_numbers(a: &Value, b: &Value) -> Option<Value> {
    if let (Some(ai), Some(bi)) = (a.as_i64(), b.as_i64()) {
        if let Some(sum) = ai.checked_add(bi) {
            return Some(json!(sum));
        }
    }
    let af = a.as_f64()?;
    let bf = b.as_f64()?;
    let sum = af + bf;
    if sum.is_finite() {
        serde_json::Number::from_f64(sum).map(Value::Number)
    } else {
        None
    }
}

pub fn accumulate_usage_into(total: &mut Map<String, Value>, usage: &Value) {
    let Some(usage_obj) = usage.as_object() else {
        return;
    };
    fn add_counts(dest: &mut Map<String, Value>, src: &Map<String, Value>) {
        for (key, value) in src {
            if key.starts_with('_') || !is_valid_nonneg_number(Some(value)) {
                continue;
            }
            let prev = match dest.get(key) {
                Some(p) if is_valid_nonneg_number(Some(p)) => p.clone(),
                _ => json!(0),
            };
            if let Some(combined) = add_json_numbers(&prev, value) {
                dest.insert(key.clone(), combined);
            }
        }
    }
    add_counts(total, usage_obj);
    for &key in ADDITIVE_USAGE_DETAILS {
        let Some(details) = usage_obj.get(key).and_then(Value::as_object) else {
            continue;
        };
        let mut combined = total
            .get(key)
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        add_counts(&mut combined, details);
        if !combined.is_empty() {
            total.insert(key.to_string(), Value::Object(combined));
        }
    }
}

fn value_as_int_truthy(v: &Value) -> Option<i64> {
    match v {
        Value::Null => None,
        Value::Bool(true) => Some(1),
        Value::Bool(false) => None,
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                if i != 0 {
                    Some(i)
                } else {
                    None
                }
            } else if let Some(u) = n.as_u64() {
                if u != 0 {
                    i64::try_from(u).ok()
                } else {
                    None
                }
            } else if let Some(f) = n.as_f64() {
                if f != 0.0 && f.is_finite() {
                    Some(f.trunc() as i64)
                } else {
                    None
                }
            } else {
                None
            }
        }
        Value::String(s) if !s.is_empty() => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn value_to_i64_or_zero(v: Option<&Value>) -> i64 {
    match v {
        None | Some(Value::Null) => 0,
        Some(Value::Bool(b)) => i64::from(*b),
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_u64().and_then(|u| i64::try_from(u).ok()))
            .or_else(|| n.as_f64().map(|f| f.trunc() as i64))
            .unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    }
}

struct NormalizedUsage {
    input: i64,
    output: i64,
    cache_write: i64,
    cache_read: i64,
    thinking: i64,
}

fn normalize_usage(usage: &Map<String, Value>) -> NormalizedUsage {
    let pick = |keys: &[&str]| -> i64 {
        for &k in keys {
            if let Some(v) = usage.get(k) {
                if let Some(n) = value_as_int_truthy(v) {
                    return n;
                }
            }
        }
        0
    };
    let input = pick(&["prompt_tokens", "input_tokens"]);
    let output = pick(&["completion_tokens", "output_tokens"]);
    let cache_write = pick(&["cache_write_tokens", "cache_creation_input_tokens"]);
    let mut cache_read = pick(&[
        "cache_read_tokens",
        "cache_read_input_tokens",
        "cached_tokens",
        "effectiveCachedTokens",
        "prompt_cache_hit_tokens",
        "cached_content_token_count",
    ]);
    let mut thinking = pick(&["reasoning_tokens", "thinking_tokens"]);

    if cache_read == 0 {
        if let Some(v) = usage
            .get("prompt_tokens_details")
            .and_then(Value::as_object)
            .and_then(|p| p.get("cached_tokens"))
        {
            if let Some(n) = value_as_int_truthy(v) {
                cache_read = n;
            }
        }
    }
    if thinking == 0 {
        if let Some(v) = usage
            .get("completion_tokens_details")
            .and_then(Value::as_object)
            .and_then(|p| p.get("reasoning_tokens"))
        {
            if let Some(n) = value_as_int_truthy(v) {
                thinking = n;
            }
        }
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
    for k in [
        "cached_tokens",
        "effectiveCachedTokens",
        "prompt_cache_hit_tokens",
        "cached_content_token_count",
    ] {
        if let Some(v) = usage.get(k) {
            if let Some(n) = value_as_int_truthy(v) {
                return n;
            }
        }
    }
    if let Some(v) = usage
        .get("prompt_tokens_details")
        .and_then(Value::as_object)
        .and_then(|p| p.get("cached_tokens"))
    {
        return value_to_i64_or_zero(Some(v));
    }
    0
}

fn usage_cache_convention(usage: &Map<String, Value>) -> &'static str {
    if usage
        .get("cache_read_input_tokens")
        .is_some_and(|v| !v.is_null())
        || usage
            .get("cache_creation_input_tokens")
            .is_some_and(|v| !v.is_null())
    {
        return "anthropic";
    }
    if usage.get("prompt_tokens").is_some_and(|v| !v.is_null()) {
        let cached = {
            let direct = value_to_i64_or_zero(usage.get("cache_read_tokens"));
            if direct != 0 {
                direct
            } else {
                nested_cached(usage)
            }
        };
        let written = value_to_i64_or_zero(usage.get("cache_write_tokens"));
        let prompt = value_to_i64_or_zero(usage.get("prompt_tokens"));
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
    if let Some(native) = usage.get("input_tokens").filter(|v| !v.is_null()) {
        return value_to_i64_or_zero(Some(native));
    }
    normalized_input
}

fn split_input_tokens(usage: &Map<String, Value>) -> (i64, i64) {
    let u = normalize_usage(usage);
    if u.cache_write == 0 && u.cache_read == 0 {
        return (u.input, u.input);
    }
    if usage_cache_convention(usage) == "anthropic" {
        let res = anthropic_residual_input(usage, u.input);
        return (res, res + u.cache_write + u.cache_read);
    }
    let uncached = (u.input - u.cache_write - u.cache_read).max(0);
    let total = if u.input == 0 {
        u.cache_write + u.cache_read
    } else {
        u.input
    };
    (uncached, total)
}

fn counters(value: Option<&Value>) -> Map<String, Value> {
    let Some(obj) = value.and_then(Value::as_object) else {
        return Map::new();
    };
    let mut selected = Map::new();
    for &key in USAGE_FIELDS {
        if let Some(v) = obj.get(key) {
            selected.insert(key.to_string(), v.clone());
        }
    }
    for &(key, fields) in DETAIL_FIELDS {
        if let Some(details) = obj.get(key).and_then(Value::as_object) {
            let mut sub = Map::new();
            for &name in fields {
                if let Some(v) = details.get(name) {
                    sub.insert(name.to_string(), v.clone());
                }
            }
            selected.insert(key.to_string(), Value::Object(sub));
        }
    }
    let mut result = Map::new();
    accumulate_usage_into(&mut result, &Value::Object(selected));
    result
}

fn project_cost(value: Option<&Value>) -> Option<Map<String, Value>> {
    let obj = value.and_then(Value::as_object)?;
    let mut result = Map::new();
    for &key in COST_AMOUNTS
        .iter()
        .chain(&["cacheWrite1hTokens", "peakMultiplier"])
    {
        if is_valid_nonneg_number(obj.get(key)) {
            result.insert(key.to_string(), obj[key].clone());
        }
    }
    if !result.contains_key("costUsd") && !result.contains_key("costCny") {
        return None;
    }
    if let Some(ps) = obj.get("pricingSource").and_then(Value::as_str) {
        let trunc: String = ps.chars().take(160).collect();
        result.insert("pricingSource".into(), json!(trunc));
    }
    if let Some(snapshot) = obj.get("pricingSnapshot").and_then(Value::as_object) {
        let mut clean = Map::new();
        for key in [
            "model",
            "provider",
            "source",
            "currency",
            "tierId",
            "kind",
            "selectedPromptTokens",
            "maxPromptTokens",
            "rounds",
        ] {
            if let Some(item) = snapshot.get(key) {
                if item.is_string() || item.is_null() || is_valid_nonneg_number(Some(item)) {
                    clean.insert(key.to_string(), item.clone());
                }
            }
        }
        if let Some(rates) = snapshot.get("rates").and_then(Value::as_object) {
            let mut clean_rates = Map::new();
            for key in [
                "input",
                "output",
                "cacheWriteMul",
                "cacheReadMul",
                "cacheWrite1hMul",
            ] {
                if is_valid_nonneg_number(rates.get(key)) {
                    clean_rates.insert(key.to_string(), rates[key].clone());
                }
            }
            clean.insert("rates".into(), Value::Object(clean_rates));
        }
        result.insert("pricingSnapshot".into(), Value::Object(clean));
    }
    Some(result)
}

fn sum_costs(costs: &[Map<String, Value>], source: &str) -> Option<Map<String, Value>> {
    if costs.is_empty() {
        return None;
    }
    let has_usd = costs.iter().all(|row| row.contains_key("costUsd"));
    let has_cny = costs.iter().all(|row| row.contains_key("costCny"));
    if !has_usd && !has_cny {
        return None;
    }
    let mut out = Map::new();
    for &key in COST_AMOUNTS {
        if costs.iter().all(|row| row.contains_key(key)) {
            if let Some(sum) = costs.iter().try_fold(0i64, |acc, row| {
                row.get(key)
                    .and_then(Value::as_i64)
                    .and_then(|n| acc.checked_add(n))
            }) {
                out.insert(key.to_string(), json!(sum));
            } else {
                let sum: f64 = costs
                    .iter()
                    .map(|row| row.get(key).and_then(Value::as_f64).unwrap_or(0.0))
                    .sum();
                out.insert(key.to_string(), json!(sum));
            }
        }
    }
    out.insert("pricingSource".into(), json!(source));
    Some(out)
}

fn coverage(total: usize, reported: usize) -> &'static str {
    if total == 0 {
        "empty"
    } else if reported == 0 {
        "missing"
    } else if total == reported {
        "complete"
    } else {
        "partial"
    }
}

fn token_totals(usages: &[Map<String, Value>]) -> Map<String, Value> {
    let mut uncached_total: i64 = 0;
    let mut total_input: i64 = 0;
    let mut output_total: i64 = 0;
    let mut cache_write_total: i64 = 0;
    let mut cache_read_total: i64 = 0;
    let mut thinking_total: i64 = 0;
    for usage in usages {
        let normalized = normalize_usage(usage);
        let (uncached, total) = split_input_tokens(usage);
        uncached_total += uncached;
        total_input += total;
        output_total += normalized.output;
        cache_write_total += normalized.cache_write;
        cache_read_total += normalized.cache_read;
        thinking_total += normalized.thinking;
    }
    let mut out = Map::new();
    out.insert("uncachedInputTokens".into(), json!(uncached_total));
    out.insert("totalInputTokens".into(), json!(total_input));
    out.insert("outputTokens".into(), json!(output_total));
    out.insert("cacheWriteTokens".into(), json!(cache_write_total));
    out.insert("cacheReadTokens".into(), json!(cache_read_total));
    out.insert("thinkingTokens".into(), json!(thinking_total));
    out
}

fn numbers_equal(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(na), Value::Number(nb)) => {
            if let (Some(ia), Some(ib)) = (na.as_i64(), nb.as_i64()) {
                ia == ib
            } else {
                na.as_f64() == nb.as_f64()
            }
        }
        (Value::Object(oa), Value::Object(ob)) => {
            oa.len() == ob.len()
                && oa
                    .iter()
                    .all(|(k, va)| ob.get(k).is_some_and(|vb| numbers_equal(va, vb)))
        }
        _ => a == b,
    }
}

pub fn project_child_accounting(source: &Value, invocation_id_arg: &str) -> Value {
    let empty_map = Map::new();
    let src = source.as_object().unwrap_or(&empty_map);
    let receipt = src
        .get("usageAccounting")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    let invocation_id = if !invocation_id_arg.is_empty() {
        invocation_id_arg.to_string()
    } else {
        receipt
            .get("invocationId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    };

    let mut result = Map::new();
    let usage = counters(src.get("usage"));
    if !usage.is_empty() {
        result.insert("usage".into(), Value::Object(usage.clone()));
    }

    let rounds_opt = src.get("apiRounds").and_then(Value::as_array);
    let mut recorded: Vec<Map<String, Value>> = Vec::new();
    if let Some(rounds) = rounds_opt {
        for (index, raw) in rounds.iter().enumerate() {
            let row = raw.as_object().unwrap_or(&empty_map);
            let mut clean = Map::new();
            for &key in ROUND_FIELDS {
                if let Some(v) = row.get(key) {
                    if v.is_string() || v.is_boolean() || v.as_i64().is_some() {
                        clean.insert(key.to_string(), v.clone());
                    }
                }
            }
            if !invocation_id.is_empty() {
                clean.insert("invocationId".into(), json!(invocation_id));
                clean.insert("ledgerIndex".into(), json!(index as i64));
            }
            let row_counters = counters(row.get("usage"));
            let has_counters = !row_counters.is_empty();
            if has_counters {
                clean.insert("usage".into(), Value::Object(row_counters));
            }
            clean.insert(
                "usageStatus".into(),
                json!(if has_counters { "reported" } else { "missing" }),
            );
            if let Some(dispatch) = row
                .get("usage")
                .and_then(Value::as_object)
                .and_then(|u| u.get("_dispatch"))
                .and_then(Value::as_object)
            {
                for key in ["provider_id", "requestId", "requestTag"] {
                    if !clean.contains_key(key) {
                        if let Some(s) = dispatch.get(key).and_then(Value::as_str) {
                            clean.insert(key.to_string(), json!(s));
                        }
                    }
                }
                let has_resolved = clean
                    .get("resolvedModel")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty());
                if !has_resolved {
                    if let Some(m) = dispatch.get("model").and_then(Value::as_str) {
                        clean.insert("resolvedModel".into(), json!(m));
                    }
                }
            }
            if let Some(cost) = project_cost(row.get("cost")) {
                clean.insert("cost".into(), Value::Object(cost));
            }
            recorded.push(clean);
        }
        result.insert(
            "apiRounds".into(),
            Value::Array(recorded.iter().cloned().map(Value::Object).collect()),
        );
    }

    if let Some(compaction) = src.get("compactionUsage").and_then(Value::as_object) {
        let mut clean = counters(Some(&Value::Object(compaction.clone())));
        if is_valid_nonneg_number(compaction.get("n_calls")) {
            clean.insert("n_calls".into(), compaction["n_calls"].clone());
        }
        if !clean.is_empty() {
            result.insert("compactionUsage".into(), Value::Object(clean));
        }
    }

    let compaction_calls: f64 = result
        .get("compactionUsage")
        .and_then(Value::as_object)
        .and_then(|c| c.get("n_calls"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let compaction_rows = recorded
        .iter()
        .filter(|row| row.get("kind").and_then(Value::as_str) == Some("compaction"))
        .count();
    let truncated = compaction_calls > compaction_rows as f64;

    let reported: Vec<Map<String, Value>> = recorded
        .iter()
        .filter_map(|row| {
            row.get("usage")
                .and_then(Value::as_object)
                .filter(|u| !u.is_empty())
                .cloned()
        })
        .collect();
    let priced: Vec<Map<String, Value>> = recorded
        .iter()
        .filter_map(|row| row.get("cost").and_then(Value::as_object).cloned())
        .collect();

    let source_cost = project_cost(src.get("cost"));
    let cost = source_cost
        .clone()
        .or_else(|| sum_costs(&priced, "flow_child_round_snapshot_aggregate"));

    let mut represented_usage = Map::new();
    for c in &reported {
        accumulate_usage_into(&mut represented_usage, &Value::Object(c.clone()));
    }
    let usage_covered = !usage.is_empty()
        && numbers_equal(
            &Value::Object(represented_usage),
            &Value::Object(usage.clone()),
        );
    let round_cost_status = coverage(recorded.len(), priced.len());

    let receipt_status = receipt.get("costStatus").and_then(Value::as_str);
    let cost_status = match receipt_status {
        Some(s @ ("complete" | "partial" | "missing" | "empty")) => s,
        _ => {
            if source_cost.is_some() {
                "complete"
            } else if !priced.is_empty() && (truncated || !usage_covered || cost.is_none()) {
                "partial"
            } else if priced.is_empty() {
                "missing"
            } else {
                round_cost_status
            }
        }
    };

    if let Some(ref c) = cost {
        if cost_status == "complete" {
            result.insert("cost".into(), Value::Object(c.clone()));
        }
    }

    let token_totals_status = if !recorded.is_empty()
        && reported.len() == recorded.len()
        && !truncated
        && usage_covered
    {
        "complete"
    } else if !reported.is_empty() {
        "partial"
    } else {
        "missing"
    };

    let mut accounting = Map::new();
    accounting.insert("invocationId".into(), json!(invocation_id));
    accounting.insert(
        "usageStatus".into(),
        json!(if !usage.is_empty() {
            "reported"
        } else {
            "missing"
        }),
    );
    accounting.insert("recordedApiRoundCount".into(), json!(recorded.len() as i64));
    accounting.insert("roundsWithUsage".into(), json!(reported.len() as i64));
    accounting.insert("roundsWithCost".into(), json!(priced.len() as i64));
    accounting.insert(
        "apiRoundsStatus".into(),
        json!(if rounds_opt.is_some() {
            "reported"
        } else {
            "missing"
        }),
    );
    accounting.insert("compactionIncludedInUsage".into(), json!(true));
    accounting.insert("compactionRoundDetailTruncated".into(), json!(truncated));
    accounting.insert("costStatus".into(), json!(cost_status));
    accounting.insert("tokenTotalsStatus".into(), json!(token_totals_status));
    if let Some(c) = cost {
        accounting.insert("recordedCost".into(), Value::Object(c));
    }
    if !reported.is_empty() {
        accounting.insert(
            "recordedTokenTotals".into(),
            Value::Object(token_totals(&reported)),
        );
    }
    result.insert("usageAccounting".into(), Value::Object(accounting));
    Value::Object(result)
}

pub fn summarize_usage_receipts(receipts: &[Value]) -> Value {
    let mut accounts: Vec<&Map<String, Value>> = Vec::with_capacity(receipts.len());
    for row in receipts {
        if let Some(acc) = row.get("usageAccounting").and_then(Value::as_object) {
            accounts.push(acc);
        }
    }
    let reported = accounts
        .iter()
        .filter(|row| row.get("usageStatus").and_then(Value::as_str) == Some("reported"))
        .count();
    let priced: Vec<Map<String, Value>> = accounts
        .iter()
        .filter_map(|row| row.get("recordedCost").and_then(Value::as_object).cloned())
        .collect();
    let mut cost_status = coverage(receipts.len(), priced.len());
    if !priced.is_empty()
        && accounts
            .iter()
            .any(|row| row.get("costStatus").and_then(Value::as_str) != Some("complete"))
    {
        cost_status = "partial";
    }
    let recorded_api_rounds: i64 = accounts
        .iter()
        .map(|row| value_to_i64_or_zero(row.get("recordedApiRoundCount")))
        .sum();
    let rounds_with_usage: i64 = accounts
        .iter()
        .map(|row| value_to_i64_or_zero(row.get("roundsWithUsage")))
        .sum();
    let rounds_with_cost: i64 = accounts
        .iter()
        .map(|row| value_to_i64_or_zero(row.get("roundsWithCost")))
        .sum();
    let compaction_truncated = accounts.iter().any(|row| {
        row.get("compactionRoundDetailTruncated")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    });
    let token_totals_status = if accounts.is_empty() {
        "empty"
    } else if accounts
        .iter()
        .all(|row| row.get("tokenTotalsStatus").and_then(Value::as_str) == Some("complete"))
    {
        "complete"
    } else if accounts.iter().any(|row| {
        row.get("recordedTokenTotals")
            .and_then(Value::as_object)
            .is_some_and(|m| !m.is_empty())
    }) {
        "partial"
    } else {
        "missing"
    };

    let mut result = Map::new();
    result.insert("scope".into(), json!("flow_children"));
    result.insert("invocations".into(), json!(receipts.len() as i64));
    result.insert("invocationsWithUsage".into(), json!(reported as i64));
    result.insert(
        "invocationsMissingUsage".into(),
        json!((receipts.len() - reported) as i64),
    );
    result.insert(
        "usageStatus".into(),
        json!(coverage(receipts.len(), reported)),
    );
    result.insert("recordedApiRoundCount".into(), json!(recorded_api_rounds));
    result.insert("roundsWithUsage".into(), json!(rounds_with_usage));
    result.insert("roundsWithCost".into(), json!(rounds_with_cost));
    result.insert("invocationsWithCost".into(), json!(priced.len() as i64));
    result.insert("costStatus".into(), json!(cost_status));
    result.insert(
        "compactionRoundDetailTruncated".into(),
        json!(compaction_truncated),
    );
    result.insert("tokenTotalsStatus".into(), json!(token_totals_status));

    let mut totals = Map::new();
    for row in &accounts {
        if let Some(rt) = row.get("recordedTokenTotals") {
            accumulate_usage_into(&mut totals, rt);
        }
    }
    if !totals.is_empty() {
        result.insert("recordedTokenTotals".into(), Value::Object(totals));
    }
    if let Some(cost) = sum_costs(&priced, "flow_child_snapshot_aggregate") {
        result.insert("cost".into(), Value::Object(cost));
    } else if !priced.is_empty() {
        result.insert("costStatus".into(), json!("partial"));
    }
    Value::Object(result)
}
