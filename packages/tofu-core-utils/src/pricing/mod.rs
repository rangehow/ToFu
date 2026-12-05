//! Pure-Rust `pricing` domain module (`pr_*` JSONL RPC operations).

mod peak;
mod provider;
mod refresh;
mod revision;
mod tables;

// Read-boundary consumers (the Rust front host) resolve a document model id
// through the same canonical/dated-pin keys the pricing engine uses.
pub use tables::{canonical_model_id, fold_dated_model_id, model_lookup_keys};

use std::collections::HashSet;

use serde_json::{json, Map, Value};

use crate::error::{CoreUtilsError, CoreUtilsResult};
use crate::rpc::RpcState;

pub const OP_NAMES: &[&str] = &[
    "pr_static_tables",
    "pr_model_lookup_keys",
    "pr_peak_multiplier",
    "pr_declared_pricing",
    "pr_legacy_context_tiers",
    "pr_normalize_context_tiers",
    "pr_choose_context_tier",
    "pr_lookup_pricing",
    "pr_first_pricing_increase_boundary",
    "pr_build_rate_card",
    "pr_gateway_claude_rows",
    "pr_gateway_claude_install_rows",
    "pr_display_policy",
    "pr_parse_exchange_rates",
    "pr_match_openrouter_pricing",
    "pr_merge_refresh_state",
    "pr_revision_get",
    "pr_revision_bump",
];

pub(super) fn py_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

pub(super) fn py_float(v: &Value) -> Result<f64, String> {
    match v {
        Value::Number(n) => n
            .as_f64()
            .ok_or_else(|| "cannot convert number to float".to_owned()),
        Value::Bool(b) => Ok(if *b { 1.0 } else { 0.0 }),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty()
                || trimmed.starts_with('_')
                || trimmed.ends_with('_')
                || trimmed.contains("__")
                || trimmed.contains("._")
                || trimmed.contains("_.")
            {
                return Err(format!("could not convert string to float: {s:?}"));
            }
            trimmed
                .replace('_', "")
                .parse::<f64>()
                .map_err(|_| format!("could not convert string to float: {s:?}"))
        }
        _ => Err("float() argument must be a string or a real number".to_owned()),
    }
}

pub(super) fn py_int(v: &Value) -> Result<i64, String> {
    match v {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(i)
            } else if let Some(u) = n.as_u64() {
                i64::try_from(u).map_err(|_| "integer overflow".to_owned())
            } else if let Some(f) = n.as_f64() {
                if f.is_finite() {
                    Ok(f.trunc() as i64)
                } else {
                    Err("cannot convert non-finite float to integer".to_owned())
                }
            } else {
                Err("invalid number for int()".to_owned())
            }
        }
        Value::Bool(b) => Ok(if *b { 1 } else { 0 }),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty()
                || trimmed.starts_with('_')
                || trimmed.ends_with('_')
                || trimmed.contains("__")
            {
                return Err(format!("invalid literal for int(): {s:?}"));
            }
            trimmed
                .replace('_', "")
                .parse::<i64>()
                .map_err(|_| format!("invalid literal for int(): {s:?}"))
        }
        _ => Err("int() argument must be a string or a real number".to_owned()),
    }
}

pub(super) fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

pub(super) fn py_round(val: f64, digits: i32) -> f64 {
    if !val.is_finite() {
        return val;
    }
    let scale = 10_f64.powi(digits);
    (val * scale).round_ties_even() / scale
}

fn empty_map() -> Map<String, Value> {
    Map::new()
}

pub fn dispatch(_state: &mut RpcState, op: &str, payload: &Value) -> CoreUtilsResult<Value> {
    match op {
        "pr_static_tables" => {
            let path = payload.get("openai_contract_path").and_then(Value::as_str);
            tables::static_tables_json(path)
        }
        "pr_model_lookup_keys" => {
            let model_id = payload
                .get("model_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(json!(tables::model_lookup_keys(model_id)))
        }
        "pr_peak_multiplier" => {
            let at = payload.get("at");
            let outcome = if let Some(peak) = payload.get("peak").and_then(Value::as_object) {
                peak::evaluate_peak_block(peak, at)
            } else if let Some(row) = payload.get("pricing").and_then(Value::as_object) {
                peak::evaluate_peak_from_row(row, at)
            } else {
                peak::PeakOutcome::inert()
            };
            Ok(outcome.to_value())
        }
        "pr_declared_pricing" => {
            let info = payload.get("info").unwrap_or(&Value::Null);
            provider::declared_pricing(info)
        }
        "pr_legacy_context_tiers" => {
            let row = payload.get("row").unwrap_or(&Value::Null);
            Ok(Value::Array(provider::legacy_context_tiers(row)?))
        }
        "pr_normalize_context_tiers" => {
            let model_id = payload
                .get("model_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let tiers = payload.get("tiers").unwrap_or(&Value::Null);
            let row_currency = payload.get("currency");
            let row_cw = if payload
                .get("has_cache_write_mul")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                payload.get("cache_write_mul")
            } else {
                None
            };
            let row_cr = if payload
                .get("has_cache_read_mul")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                payload.get("cache_read_mul")
            } else {
                None
            };
            let normalized =
                provider::normalize_context_tiers(model_id, tiers, row_currency, row_cw, row_cr)?;
            Ok(json!({
                "contextTiers": normalized.tiers,
                "warnings": normalized.warnings,
            }))
        }
        "pr_choose_context_tier" => {
            let tiers = payload
                .get("tiers")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let prompt_tokens = payload.get("prompt_tokens");
            Ok(provider::choose_context_tier(tiers, prompt_tokens)?.unwrap_or(Value::Null))
        }
        "pr_lookup_pricing" => {
            let model_id = payload
                .get("model_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let raw_row = payload.get("raw_row").and_then(Value::as_object);
            let source = payload.get("source").and_then(Value::as_str).unwrap_or("");
            let qwen_row = payload.get("qwen_row").filter(|v| !v.is_null());
            let qwen_is_default = payload
                .get("qwen_is_default")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let at = payload.get("at");
            let prompt_tokens = payload.get("prompt_tokens");
            provider::lookup_pricing(&provider::LookupRequest {
                model_id,
                raw_row,
                source,
                qwen_row,
                qwen_is_default,
                at,
                prompt_tokens,
            })
        }
        "pr_first_pricing_increase_boundary" => {
            let pricing = payload.get("pricing").unwrap_or(&Value::Null);
            provider::first_pricing_increase_boundary(pricing)
        }
        "pr_build_rate_card" => {
            let empty = empty_map();
            let model_pricing = payload
                .get("model_pricing")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            let qwen_pricing_cny = payload
                .get("qwen_pricing_cny")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            let provider_pricing = payload
                .get("provider_pricing")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            provider::build_rate_card(model_pricing, qwen_pricing_cny, provider_pricing)
        }
        "pr_gateway_claude_rows" => {
            let empty = empty_map();
            let claude_rows = payload
                .get("claude_rows")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            let multipliers = payload
                .get("multipliers")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            Ok(provider::gateway_claude_rows(claude_rows, multipliers))
        }
        "pr_gateway_claude_install_rows" => {
            let empty = empty_map();
            let profiles = payload
                .get("profiles")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let claude_rows = payload
                .get("claude_rows")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            let existing: HashSet<String> = payload
                .get("existing_provider_ids")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            Ok(provider::gateway_claude_install_rows(
                profiles,
                claude_rows,
                &existing,
            ))
        }
        "pr_display_policy" => {
            let data = payload.get("data").unwrap_or(&Value::Null);
            Ok(refresh::display_policy(data))
        }
        "pr_parse_exchange_rates" => {
            let raw = payload.get("payload").unwrap_or(&Value::Null);
            let root_key = payload
                .get("root_key")
                .and_then(Value::as_str)
                .unwrap_or("rates");
            Ok(refresh::parse_exchange_rates(raw, root_key))
        }
        "pr_match_openrouter_pricing" => {
            let model_name = payload
                .get("model_name")
                .and_then(Value::as_str)
                .unwrap_or("");
            let raw = payload.get("payload").unwrap_or(&Value::Null);
            Ok(refresh::match_openrouter_pricing(model_name, raw))
        }
        "pr_merge_refresh_state" => {
            let current = payload.get("pricing_data").unwrap_or(&Value::Null);
            let rates = payload.get("rates").filter(|v| !v.is_null());
            let online = payload.get("online").filter(|v| !v.is_null());
            let known_row = payload.get("known_row").filter(|v| !v.is_null());
            let now_ms = payload.get("now_ms").and_then(Value::as_i64).unwrap_or(0);
            Ok(refresh::merge_refresh_state(
                current, rates, online, known_row, now_ms,
            ))
        }
        "pr_revision_get" => Ok(json!(revision::revision_get())),
        "pr_revision_bump" => {
            let floor = payload.get("floor").and_then(Value::as_u64);
            Ok(json!(revision::revision_bump(floor)))
        }
        _ => Err(CoreUtilsError::value_error(format!(
            "unknown pricing op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_op_names_start_with_pr_and_dispatch() {
        let mut state = RpcState::new();
        for op in OP_NAMES {
            assert!(op.starts_with("pr_"), "unexpected op prefix: {op}");
        }
        let tables = dispatch(&mut state, "pr_static_tables", &json!({})).expect("tables");
        assert_eq!(tables["default_usd_cny_rate"], json!(7.24));

        let keys = dispatch(
            &mut state,
            "pr_model_lookup_keys",
            &json!({"model_id": "deepseek-v4-pro-0813"}),
        )
        .expect("keys");
        assert_eq!(keys, json!(["deepseek-v4-pro-0813", "deepseek-v4-pro"]));

        let rev1 = dispatch(&mut state, "pr_revision_bump", &json!({}))
            .expect("bump")
            .as_u64()
            .expect("u64");
        let rev2 = dispatch(&mut state, "pr_revision_get", &json!({}))
            .expect("get")
            .as_u64()
            .expect("u64");
        assert!(rev2 >= rev1);

        assert!(dispatch(&mut state, "pr_does_not_exist", &json!({})).is_err());
    }

    #[test]
    fn py_round_uses_bankers_rounding() {
        assert_eq!(py_round(2.5, 0), 2.0);
        assert_eq!(py_round(3.5, 0), 4.0);
        assert_eq!(py_round(0.000003 * 1e6, 4), 3.0);
    }
}
