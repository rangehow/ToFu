//! Provider-scoped pricing resolution, context tiers, cliffs, and rate cards.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use serde_json::{json, Map, Value};

use crate::error::{CoreUtilsError, CoreUtilsResult};

use super::peak::evaluate_peak_from_row;
use super::{py_float, py_int, py_str, py_truthy};

const DEFAULT_CACHE_WRITE_MUL: f64 = 1.25;
const DEFAULT_CACHE_READ_MUL: f64 = 0.10;

fn strict_nonneg_finite_rate(val: Option<&Value>) -> CoreUtilsResult<f64> {
    match val {
        Some(Value::Number(n)) => {
            let f = n
                .as_f64()
                .ok_or_else(|| CoreUtilsError::value_error("Invalid declared price rate"))?;
            if !f.is_finite() || f < 0.0 {
                return Err(CoreUtilsError::value_error("Invalid declared price rate"));
            }
            Ok(f)
        }
        _ => Err(CoreUtilsError::value_error("Invalid declared price rate")),
    }
}

/// Validate and convert an admitted flat per-million route offering price.
pub fn declared_pricing(info: &Value) -> CoreUtilsResult<Value> {
    let Some(obj) = info.as_object() else {
        return Err(CoreUtilsError::value_error("Invalid declared price units"));
    };
    let unit_ok = obj.get("unit").and_then(Value::as_str) == Some("per_million_tokens");
    let currency_ok = matches!(
        obj.get("currency").and_then(Value::as_str),
        Some("USD" | "CNY")
    );
    if !unit_ok || !currency_ok {
        return Err(CoreUtilsError::value_error("Invalid declared price units"));
    }

    let input_val = strict_nonneg_finite_rate(obj.get("input"))?;
    let _ = strict_nonneg_finite_rate(obj.get("output"))?;

    let mut row = Map::new();
    row.insert(
        "input".into(),
        obj.get("input").cloned().unwrap_or(Value::Null),
    );
    row.insert(
        "output".into(),
        obj.get("output").cloned().unwrap_or(Value::Null),
    );
    row.insert(
        "currency".into(),
        obj.get("currency").cloned().unwrap_or(Value::Null),
    );

    for (source, target) in [
        ("cache_read", "cacheReadMul"),
        ("cache_write", "cacheWriteMul"),
    ] {
        if obj.contains_key(source) {
            let rate = strict_nonneg_finite_rate(obj.get(source))?;
            if input_val == 0.0 && rate != 0.0 {
                return Err(CoreUtilsError::value_error(
                    "Positive cache price with zero input price is not representable",
                ));
            }
            let multiplier = if input_val != 0.0 {
                rate / input_val
            } else {
                0.0
            };
            if !multiplier.is_finite() {
                return Err(CoreUtilsError::value_error(
                    "Declared cache price multiplier is not finite",
                ));
            }
            row.insert(target.into(), json!(multiplier));
        }
    }

    row.insert(
        "_pricingSource".into(),
        Value::String("route_offering".into()),
    );
    Ok(Value::Object(row))
}

/// Translate one legacy `QWEN_PRICING_CNY` row into canonical `contextTiers`.
pub fn legacy_context_tiers(row: &Value) -> CoreUtilsResult<Vec<Value>> {
    let Some(obj) = row.as_object() else {
        return Ok(Vec::new());
    };
    if obj.is_empty() {
        return Ok(Vec::new());
    }

    let mut by_limit: BTreeMap<i64, (Option<f64>, Option<f64>)> = BTreeMap::new();
    for (side_idx, side) in ["input", "output"].iter().enumerate() {
        let Some(entries) = obj.get(*side).and_then(Value::as_array) else {
            continue;
        };
        for pair in entries {
            let Some(arr) = pair.as_array() else {
                continue;
            };
            if arr.len() < 2 {
                continue;
            }
            let limit = py_int(&arr[0]).map_err(CoreUtilsError::value_error)?;
            let price = py_float(&arr[1]).map_err(CoreUtilsError::value_error)?;
            let slot = by_limit.entry(limit).or_insert((None, None));
            if side_idx == 0 {
                slot.0 = Some(price);
            } else {
                slot.1 = Some(price);
            }
        }
    }

    let mut declared_cache: Vec<(&'static str, f64)> = Vec::new();
    for key in ["cacheWriteMul", "cacheReadMul"] {
        if let Some(val) = obj.get(key) {
            let rate = py_float(val).map_err(CoreUtilsError::value_error)?;
            declared_cache.push((key, rate));
        }
    }

    let mut tiers = Vec::with_capacity(by_limit.len());
    let mut last_input = 0.0_f64;
    let mut last_output = 0.0_f64;
    for (index, (limit, (inp, out))) in by_limit.into_iter().enumerate() {
        if let Some(v) = inp {
            last_input = v;
        }
        if let Some(v) = out {
            last_output = v;
        }
        let mut tier = Map::new();
        tier.insert("id".into(), Value::String(format!("ctx_{limit}")));
        tier.insert("maxPromptTokens".into(), json!(limit));
        tier.insert("input".into(), json!(last_input));
        tier.insert("output".into(), json!(last_output));
        tier.insert("currency".into(), Value::String("CNY".into()));
        for (key, rate) in &declared_cache {
            tier.insert((*key).into(), json!(rate));
        }
        tier.insert("order".into(), json!(index));
        tiers.push(Value::Object(tier));
    }

    Ok(tiers)
}

fn float_or_error(v: &Value) -> CoreUtilsResult<f64> {
    let f = py_float(v).map_err(|msg| {
        if matches!(v, Value::String(_)) {
            CoreUtilsError::value_error(msg)
        } else {
            CoreUtilsError::type_error(msg)
        }
    })?;
    if !f.is_finite() {
        return Err(CoreUtilsError::value_error("non-finite float rate"));
    }
    Ok(f)
}

pub struct NormalizedTiers {
    pub tiers: Vec<Value>,
    pub warnings: Vec<String>,
}

/// Normalize and stable-sort context tiers against base row defaults.
pub fn normalize_context_tiers(
    model_id: &str,
    tiers_val: &Value,
    row_currency: Option<&Value>,
    row_cache_write_mul: Option<&Value>,
    row_cache_read_mul: Option<&Value>,
) -> CoreUtilsResult<NormalizedTiers> {
    let Some(tiers_arr) = tiers_val.as_array() else {
        return Ok(NormalizedTiers {
            tiers: Vec::new(),
            warnings: Vec::new(),
        });
    };

    let mut keyed: Vec<(i64, Value)> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();

    for (index, raw_val) in tiers_arr.iter().enumerate() {
        let Some(raw) = raw_val.as_object() else {
            continue;
        };
        let limit_val = if raw.contains_key("maxPromptTokens") {
            raw.get("maxPromptTokens")
        } else {
            raw.get("threshold")
        };
        let limit = match limit_val {
            Some(v) => match py_int(v) {
                Ok(n) => n,
                Err(exc) => {
                    warnings.push(format!(
                        "ignoring invalid context tier model={model_id} index={index} limit={v}: {exc}"
                    ));
                    continue;
                }
            },
            None => {
                warnings.push(format!(
                    "ignoring invalid context tier model={model_id} index={index} limit=None: int() argument must be a string or a real number"
                ));
                continue;
            }
        };
        if limit <= 0 {
            continue;
        }

        let id = match raw.get("id") {
            Some(v) if py_truthy(v) => py_str(v),
            _ => format!("ctx_{limit}"),
        };
        let input = match raw.get("input") {
            Some(v) if py_truthy(v) => float_or_error(v)?,
            _ => 0.0,
        };
        let output = match raw.get("output") {
            Some(v) if py_truthy(v) => float_or_error(v)?,
            _ => 0.0,
        };
        let currency = match raw.get("currency") {
            Some(v) if py_truthy(v) => py_str(v).to_uppercase(),
            _ => match row_currency {
                Some(v) if py_truthy(v) => py_str(v).to_uppercase(),
                _ => "USD".to_owned(),
            },
        };
        let cache_write_mul = match raw.get("cacheWriteMul").or(row_cache_write_mul) {
            Some(v) => float_or_error(v)?,
            None => DEFAULT_CACHE_WRITE_MUL,
        };
        let cache_read_mul = match raw.get("cacheReadMul").or(row_cache_read_mul) {
            Some(v) => float_or_error(v)?,
            None => DEFAULT_CACHE_READ_MUL,
        };

        let mut tier = Map::new();
        tier.insert("id".into(), Value::String(id));
        tier.insert("maxPromptTokens".into(), json!(limit));
        tier.insert("input".into(), json!(input));
        tier.insert("output".into(), json!(output));
        tier.insert("currency".into(), Value::String(currency));
        tier.insert("cacheWriteMul".into(), json!(cache_write_mul));
        tier.insert("cacheReadMul".into(), json!(cache_read_mul));
        tier.insert("order".into(), json!(index));
        keyed.push((limit, Value::Object(tier)));
    }

    // Rust's `sort_by_key` is stable, preserving declaration order on ties.
    keyed.sort_by_key(|(limit, _)| *limit);
    let tiers = keyed.into_iter().map(|(_, v)| v).collect();
    Ok(NormalizedTiers { tiers, warnings })
}

/// Select the single context tier covering `prompt_tokens` (clamped at 0).
pub fn choose_context_tier(
    tiers: &[Value],
    prompt_tokens: Option<&Value>,
) -> CoreUtilsResult<Option<Value>> {
    if tiers.is_empty() {
        return Ok(None);
    }
    let prompt = match prompt_tokens {
        Some(v) if py_truthy(v) => py_int(v)
            .map_err(|msg| {
                if matches!(v, Value::String(_)) {
                    CoreUtilsError::value_error(msg)
                } else {
                    CoreUtilsError::type_error(msg)
                }
            })?
            .max(0),
        _ => 0,
    };

    for tier in tiers {
        if tier
            .get("maxPromptTokens")
            .and_then(|v| py_int(v).ok())
            .is_some_and(|limit| prompt <= limit)
        {
            return Ok(Some(tier.clone()));
        }
    }
    Ok(tiers.last().cloned())
}

pub struct LookupRequest<'a> {
    pub model_id: &'a str,
    pub raw_row: Option<&'a Map<String, Value>>,
    pub source: &'a str,
    pub qwen_row: Option<&'a Value>,
    pub qwen_is_default: bool,
    pub at: Option<&'a Value>,
    pub prompt_tokens: Option<&'a Value>,
}

/// Single-RPC resolution: legacy tier expansion, normalization, tier selection,
/// provenance stamping, and peak-hour scaling.
pub fn lookup_pricing(req: &LookupRequest<'_>) -> CoreUtilsResult<Value> {
    let (mut info, final_source) = match req.raw_row {
        Some(row) => (row.clone(), req.source.to_owned()),
        None => {
            let Some(qwen_row) = req.qwen_row else {
                return Ok(json!({
                    "pricing": Value::Null,
                    "tier_warnings": [],
                    "peak_warning": Value::Null,
                    "peak_applied": Value::Null,
                }));
            };
            let legacy = legacy_context_tiers(qwen_row)?;
            if legacy.is_empty() {
                return Ok(json!({
                    "pricing": Value::Null,
                    "tier_warnings": [],
                    "peak_warning": Value::Null,
                    "peak_applied": Value::Null,
                }));
            }
            let src = if req.qwen_is_default {
                "qwen_default_estimate"
            } else {
                "model_table"
            };
            (Map::new(), src.to_owned())
        }
    };

    let has_row_tiers = info.get("contextTiers").is_some_and(py_truthy);
    let tiers_source = if has_row_tiers {
        info.get("contextTiers").cloned().unwrap_or(Value::Null)
    } else if let Some(qwen_row) = req.qwen_row {
        Value::Array(legacy_context_tiers(qwen_row)?)
    } else {
        Value::Null
    };

    let mut tier_warnings = Vec::new();
    if py_truthy(&tiers_source) {
        let normalized = normalize_context_tiers(
            req.model_id,
            &tiers_source,
            info.get("currency"),
            info.get("cacheWriteMul"),
            info.get("cacheReadMul"),
        )?;
        tier_warnings = normalized.warnings;
        if !normalized.tiers.is_empty() {
            info.insert("contextTiers".into(), Value::Array(normalized.tiers));
        }
    }

    let chosen_opt = info
        .get("contextTiers")
        .and_then(Value::as_array)
        .map(|tiers| choose_context_tier(tiers, req.prompt_tokens))
        .transpose()?
        .flatten();
    if let Some(Value::Object(chosen)) = chosen_opt {
        for key in [
            "input",
            "output",
            "cacheWriteMul",
            "cacheReadMul",
            "currency",
        ] {
            if let Some(v) = chosen.get(key) {
                info.insert(key.into(), v.clone());
            }
        }
        info.insert("selectedTier".into(), Value::Object(chosen));
    }

    info.insert("_pricingSource".into(), Value::String(final_source));

    let peak_outcome = evaluate_peak_from_row(&info, req.at);
    let mut peak_applied = Value::Null;
    if peak_outcome.multiplier != 1.0 {
        let cur_in = match info.get("input") {
            Some(v) if py_truthy(v) => py_float(v).unwrap_or(0.0),
            _ => 0.0,
        };
        let cur_out = match info.get("output") {
            Some(v) if py_truthy(v) => py_float(v).unwrap_or(0.0),
            _ => 0.0,
        };
        info.insert("input".into(), json!(cur_in * peak_outcome.multiplier));
        info.insert("output".into(), json!(cur_out * peak_outcome.multiplier));
        info.insert("peakMul".into(), json!(peak_outcome.multiplier));
        peak_applied = json!(peak_outcome.multiplier);
    }

    Ok(json!({
        "pricing": Value::Object(info),
        "tier_warnings": tier_warnings,
        "peak_warning": peak_outcome.warning,
        "peak_applied": peak_applied,
    }))
}

fn effective_tier_rates(tier: &Map<String, Value>) -> CoreUtilsResult<[f64; 4]> {
    let input_rate = match tier.get("input") {
        Some(v) if py_truthy(v) => float_or_error(v)?.max(0.0),
        _ => 0.0,
    };
    let output_rate = match tier.get("output") {
        Some(v) if py_truthy(v) => float_or_error(v)?.max(0.0),
        _ => 0.0,
    };
    let cw_mul = match tier.get("cacheWriteMul") {
        Some(v) => float_or_error(v)?.max(0.0),
        None => DEFAULT_CACHE_WRITE_MUL,
    };
    let cr_mul = match tier.get("cacheReadMul") {
        Some(v) => float_or_error(v)?.max(0.0),
        None => DEFAULT_CACHE_READ_MUL,
    };
    Ok([
        input_rate,
        output_rate,
        input_rate * cw_mul,
        input_rate * cr_mul,
    ])
}

fn tier_currency(tier: &Map<String, Value>, pricing: &Map<String, Value>) -> String {
    match tier.get("currency") {
        Some(v) if py_truthy(v) => py_str(v).to_uppercase(),
        _ => match pricing.get("currency") {
            Some(v) if py_truthy(v) => py_str(v).to_uppercase(),
            _ => "USD".to_owned(),
        },
    }
}

/// Find the first prompt boundary followed by a strictly dearer effective tier.
pub fn first_pricing_increase_boundary(pricing_val: &Value) -> CoreUtilsResult<Value> {
    let Some(pricing) = pricing_val.as_object() else {
        return Ok(Value::Null);
    };
    let Some(tiers) = pricing.get("contextTiers").and_then(Value::as_array) else {
        return Ok(Value::Null);
    };
    if tiers.len() < 2 {
        return Ok(Value::Null);
    }

    let Some(mut previous) = tiers[0].as_object() else {
        return Ok(Value::Null);
    };
    for current_val in &tiers[1..] {
        let Some(current) = current_val.as_object() else {
            return Ok(Value::Null);
        };
        let previous_currency = tier_currency(previous, pricing);
        let current_currency = tier_currency(current, pricing);
        if previous_currency != current_currency {
            return Ok(Value::Null);
        }
        let before = effective_tier_rates(previous)?;
        let after = effective_tier_rates(current)?;
        if before
            .iter()
            .zip(after.iter())
            .any(|(old, new)| *new > *old + 1e-12)
        {
            let max_prompt = previous
                .get("maxPromptTokens")
                .map(py_int)
                .transpose()
                .map_err(CoreUtilsError::value_error)?
                .ok_or_else(|| CoreUtilsError::key_error("maxPromptTokens"))?;
            let tier_id = match previous.get("id") {
                Some(v) if py_truthy(v) => py_str(v),
                _ => String::new(),
            };
            let next_tier_id = match current.get("id") {
                Some(v) if py_truthy(v) => py_str(v),
                _ => String::new(),
            };
            let pricing_source = match pricing.get("_pricingSource") {
                Some(v) if py_truthy(v) => py_str(v),
                _ => "resolved_price".to_owned(),
            };
            return Ok(json!({
                "maxPromptTokens": max_prompt,
                "tierId": tier_id,
                "nextTierId": next_tier_id,
                "currency": previous_currency,
                "beforeRates": before,
                "afterRates": after,
                "pricingSource": pricing_source,
            }));
        }
        previous = current;
    }

    Ok(Value::Null)
}

fn qwen_row_for_model<'a>(qwen_table: &'a Map<String, Value>, model_id: &str) -> Option<&'a Value> {
    let direct = qwen_table.get(model_id);
    if direct.is_some_and(py_truthy) {
        return direct;
    }
    if model_id.to_lowercase().contains("qwen") {
        let fallback = qwen_table.get("_default");
        if fallback.is_some_and(py_truthy) {
            return fallback;
        }
    }
    None
}

fn normalize_row_with_qwen(
    model_id: &str,
    raw_info: Option<&Map<String, Value>>,
    qwen_table: &Map<String, Value>,
) -> CoreUtilsResult<Map<String, Value>> {
    let mut row = raw_info.cloned().unwrap_or_default();
    let has_row_tiers = row.get("contextTiers").is_some_and(py_truthy);
    let tiers_source = if has_row_tiers {
        row.get("contextTiers").cloned().unwrap_or(Value::Null)
    } else if let Some(qwen_row) = qwen_row_for_model(qwen_table, model_id) {
        Value::Array(legacy_context_tiers(qwen_row)?)
    } else {
        Value::Null
    };
    if py_truthy(&tiers_source) {
        let normalized = normalize_context_tiers(
            model_id,
            &tiers_source,
            row.get("currency"),
            row.get("cacheWriteMul"),
            row.get("cacheReadMul"),
        )?;
        if !normalized.tiers.is_empty() {
            row.insert("contextTiers".into(), Value::Array(normalized.tiers));
        }
    }
    Ok(row)
}

fn flat_card_fields(row: &Map<String, Value>) -> CoreUtilsResult<Map<String, Value>> {
    let mut card = Map::new();
    let currency = match row.get("currency") {
        Some(v) if py_truthy(v) => py_str(v).to_uppercase(),
        _ => "USD".to_owned(),
    };
    let input = match row.get("input") {
        Some(v) if py_truthy(v) => float_or_error(v)?,
        _ => 0.0,
    };
    let output = match row.get("output") {
        Some(v) if py_truthy(v) => float_or_error(v)?,
        _ => 0.0,
    };
    let cw = match row.get("cacheWriteMul") {
        Some(v) => float_or_error(v)?,
        None => DEFAULT_CACHE_WRITE_MUL,
    };
    let cr = match row.get("cacheReadMul") {
        Some(v) => float_or_error(v)?,
        None => DEFAULT_CACHE_READ_MUL,
    };
    card.insert("currency".into(), Value::String(currency));
    card.insert("input".into(), json!(input));
    card.insert("output".into(), json!(output));
    card.insert("cacheWriteMul".into(), json!(cw));
    card.insert("cacheReadMul".into(), json!(cr));
    Ok(card)
}

/// Export the read-only rate card across global and provider pricing tables.
pub fn build_rate_card(
    model_pricing: &Map<String, Value>,
    qwen_pricing_cny: &Map<String, Value>,
    provider_pricing: &Map<String, Value>,
) -> CoreUtilsResult<Value> {
    let mut all_model_ids: BTreeSet<&str> = BTreeSet::new();
    for id in model_pricing.keys() {
        all_model_ids.insert(id.as_str());
    }
    for id in qwen_pricing_cny.keys() {
        if id != "_default" {
            all_model_ids.insert(id.as_str());
        }
    }

    let mut models = Map::new();
    for model_id in all_model_ids {
        let raw = model_pricing.get(model_id).and_then(Value::as_object);
        let row = normalize_row_with_qwen(model_id, raw, qwen_pricing_cny)?;
        let name = row
            .get("name")
            .cloned()
            .unwrap_or_else(|| Value::String(model_id.to_owned()));
        let mut entry = Map::new();
        entry.insert("name".into(), name);
        if let Some(tiers) = row.get("contextTiers").filter(|v| py_truthy(v)) {
            entry.insert("kind".into(), Value::String("tiered".into()));
            entry.insert("contextTiers".into(), tiers.clone());
        } else {
            entry.insert("kind".into(), Value::String("flat".into()));
            for (k, v) in flat_card_fields(&row)? {
                entry.insert(k, v);
            }
        }
        models.insert(model_id.to_owned(), Value::Object(entry));
    }

    let mut providers = Map::new();
    for (provider_id, rows_val) in provider_pricing {
        let Some(rows_obj) = rows_val.as_object() else {
            continue;
        };
        let mut sorted_ids: Vec<&str> = rows_obj.keys().map(String::as_str).collect();
        sorted_ids.sort_unstable();
        let mut prov_card = Map::new();
        for model_id in sorted_ids {
            let raw = rows_obj.get(model_id).and_then(Value::as_object);
            let row = normalize_row_with_qwen(model_id, raw, qwen_pricing_cny)?;
            let mut entry = Map::new();
            if let Some(tiers) = row.get("contextTiers").filter(|v| py_truthy(v)) {
                entry.insert("kind".into(), Value::String("tiered".into()));
                entry.insert("contextTiers".into(), tiers.clone());
            } else {
                entry.insert("kind".into(), Value::String("flat".into()));
                for (k, v) in flat_card_fields(&row)? {
                    entry.insert(k, v);
                }
            }
            prov_card.insert(model_id.to_owned(), Value::Object(entry));
        }
        providers.insert(provider_id.clone(), Value::Object(prov_card));
    }

    Ok(json!({
        "models": models,
        "providers": providers,
    }))
}

/// Overlay a gateway's Claude cache multipliers onto a map of Claude pricing rows.
pub fn gateway_claude_rows(
    claude_rows: &Map<String, Value>,
    multipliers: &Map<String, Value>,
) -> Value {
    let mut tier_multipliers = Map::new();
    for key in ["cacheWriteMul", "cacheReadMul"] {
        if let Some(v) = multipliers.get(key) {
            tier_multipliers.insert(key.into(), v.clone());
        }
    }

    let mut out = Map::new();
    for (model_id, row_val) in claude_rows {
        let Some(row) = row_val.as_object() else {
            continue;
        };
        let mut gateway_row = row.clone();
        for (k, v) in multipliers {
            gateway_row.insert(k.clone(), v.clone());
        }
        if let Some(tiers) = row
            .get("contextTiers")
            .and_then(Value::as_array)
            .filter(|t| !t.is_empty())
        {
            let adjusted: Vec<Value> = tiers
                .iter()
                .map(|tier_val| {
                    let Some(tier) = tier_val.as_object() else {
                        return tier_val.clone();
                    };
                    let mut merged = tier.clone();
                    for (k, v) in &tier_multipliers {
                        merged.insert(k.clone(), v.clone());
                    }
                    Value::Object(merged)
                })
                .collect();
            gateway_row.insert("contextTiers".into(), Value::Array(adjusted));
        }
        out.insert(model_id.clone(), Value::Object(gateway_row));
    }

    Value::Object(out)
}

/// Build `{provider_id: {model_id: row}}` entries for exact non-wildcard gateway profiles.
pub fn gateway_claude_install_rows(
    profiles: &[Value],
    claude_rows: &Map<String, Value>,
    existing_provider_ids: &HashSet<String>,
) -> Value {
    let mut updates = Map::new();
    for profile_val in profiles {
        let Some(profile) = profile_val.as_object() else {
            continue;
        };
        let Some(multipliers) = profile
            .get("traits")
            .and_then(Value::as_object)
            .and_then(|t| t.get("claude_cache_multipliers"))
            .and_then(Value::as_object)
        else {
            continue;
        };
        if multipliers.is_empty() {
            continue;
        }
        let Some(provider_ids) = profile.get("provider_ids").and_then(Value::as_array) else {
            continue;
        };
        for pid_val in provider_ids {
            let Some(pid) = pid_val.as_str() else {
                continue;
            };
            if pid.ends_with('*')
                || existing_provider_ids.contains(pid)
                || updates.contains_key(pid)
            {
                continue;
            }
            updates.insert(
                pid.to_owned(),
                gateway_claude_rows(claude_rows, multipliers),
            );
        }
    }
    Value::Object(updates)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn declared_pricing_validates_and_computes_cache_multipliers() {
        let valid = json!({
            "unit": "per_million_tokens",
            "currency": "CNY",
            "input": 4,
            "output": 0,
            "cache_read": 0,
            "cache_write": 8,
        });
        let row = declared_pricing(&valid).expect("valid declared price");
        assert_eq!(row["input"], json!(4));
        assert_eq!(row["output"], json!(0));
        assert_eq!(row["currency"], json!("CNY"));
        assert_eq!(row["cacheReadMul"], json!(0.0));
        assert_eq!(row["cacheWriteMul"], json!(2.0));
        assert_eq!(row["_pricingSource"], json!("route_offering"));

        let free = json!({
            "unit": "per_million_tokens",
            "currency": "USD",
            "input": 0,
            "output": 0,
            "cache_read": 0,
            "cache_write": 0,
        });
        let free_row = declared_pricing(&free).expect("free row");
        assert_eq!(free_row["cacheReadMul"], json!(0.0));
        assert_eq!(free_row["cacheWriteMul"], json!(0.0));

        let bad_zero = json!({
            "unit": "per_million_tokens",
            "currency": "USD",
            "input": 0,
            "output": 1,
            "cache_read": 1,
        });
        assert!(declared_pricing(&bad_zero).is_err());

        let overflow = json!({
            "unit": "per_million_tokens",
            "currency": "USD",
            "input": 1e-320,
            "output": 1.0,
            "cache_write": 1e308,
        });
        assert!(declared_pricing(&overflow).is_err());

        let bool_rate = json!({
            "unit": "per_million_tokens",
            "currency": "USD",
            "input": true,
            "output": 1.0,
        });
        assert!(declared_pricing(&bool_rate).is_err());
    }

    #[test]
    fn context_tiers_normalize_stable_sort_and_detect_cliff() {
        let tiers = json!([
            {"id": "large", "maxPromptTokens": 1000, "input": 3, "output": 4, "cacheReadMul": 0.1, "cacheWriteMul": 1.25},
            {"id": "same-a", "maxPromptTokens": 100, "input": 2, "output": 4, "cacheReadMul": 0.1, "cacheWriteMul": 1.25},
            {"id": "same-b", "maxPromptTokens": 200, "input": 2, "output": 4, "cacheReadMul": 0.1, "cacheWriteMul": 1.25},
        ]);
        let norm = normalize_context_tiers("m", &tiers, None, None, None).expect("norm");
        assert_eq!(norm.tiers.len(), 3);
        assert_eq!(norm.tiers[0]["id"], json!("same-a"));
        assert_eq!(norm.tiers[1]["id"], json!("same-b"));
        assert_eq!(norm.tiers[2]["id"], json!("large"));

        let chosen = choose_context_tier(&norm.tiers, Some(&json!(150)))
            .expect("choose")
            .expect("tier");
        assert_eq!(chosen["id"], json!("same-b"));

        let pricing = json!({
            "contextTiers": norm.tiers,
            "_pricingSource": "provider_override",
        });
        let cliff = first_pricing_increase_boundary(&pricing).expect("cliff");
        assert_eq!(cliff["maxPromptTokens"], json!(200));
        assert_eq!(cliff["tierId"], json!("same-b"));
        assert_eq!(cliff["nextTierId"], json!("large"));
    }

    #[test]
    fn legacy_qwen_tiers_preserve_declared_cache_rates() {
        let qwen_row = json!({
            "input": [[128_000, 0.8], [256_000, 2.0]],
            "output": [[128_000, 4.8], [256_000, 12.0]],
            "cacheWriteMul": 1.0,
        });
        let tiers = legacy_context_tiers(&qwen_row).expect("legacy");
        assert_eq!(tiers.len(), 2);
        assert_eq!(tiers[0]["id"], json!("ctx_128000"));
        assert_eq!(tiers[1]["input"], json!(2.0));
        assert_eq!(tiers[1]["cacheWriteMul"], json!(1.0));
        assert!(tiers[1].get("cacheReadMul").is_none());
    }
}
