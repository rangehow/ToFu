//! Pure-Rust native billing & request settlement operations:
//! - Direct-model request invoices (`request_settlement`)
//! - Frozen native cost folding & child fee grants (`native_cost`)
//! - Native actor fee evidence & checkpoint extraction (`native_actor_fees`)
//! - Native aggregate actor debt projection (`native_aggregate_fees`)
//! - Native billing settlement capsule decode & prefix restoration (`native_settlement`)

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use serde_json::{json, Map, Value};

use crate::billing::core_ops::py_json_dumps;
use crate::error::{RpcError, RpcResult};
use crate::schema::{
    as_strict_i64, as_strict_u64, compact_json_ascii, is_strict_int, json_schema_equal, sha256_hex,
    validate_schema,
};

const MAX_REQUEST_INVOICE_CHARACTERS: usize = 4000;
const I64_MAX_U128: u128 = i64::MAX as u128;

const CREDIT_KEYS: &[&str] = &[
    "input",
    "output",
    "cache_read",
    "cache_write",
    "base",
    "margin",
    "total",
];

const COMPONENT_TO_CREDIT: &[(&str, &str)] = &[
    ("input", "input"),
    ("output", "output"),
    ("cache_read", "cache_read"),
    ("cache_write", "cache_write"),
    ("baseMicro", "base"),
    ("marginMicro", "margin"),
    ("totalMicro", "total"),
];

const TOKENS: &[&str] = &[
    "inputTokens",
    "outputTokens",
    "totalInputTokens",
    "cacheWriteTokens",
    "cacheReadTokens",
    "thinkingTokens",
];

const MONEY: &[&str] = &[
    "costUsd",
    "costCny",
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

const ACTOR_FEES_FORMAT: &str = "tofu.native-actor-fees/v1";
const SETTLEMENT_FORMAT: &str = "tofu.native-billing/v1";
const AGGREGATE_COST_FORMAT: &str = "tofu.native-aggregate-cost/v1";

fn request_invoice_schema() -> &'static Value {
    static S: OnceLock<Value> = OnceLock::new();
    S.get_or_init(|| {
        json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "additionalProperties": false,
            "required": [
                "version", "request_id", "owner_user_id", "wallet_user_id",
                "reserved_micro", "prepared_attempt_count", "quotes", "cost_micro"
            ],
            "properties": {
                "version": {"const": 1, "type": "integer"},
                "request_id": {"type": "string", "minLength": 1},
                "owner_user_id": {"type": "integer", "minimum": 1},
                "wallet_user_id": {"type": "string", "minLength": 1},
                "reserved_micro": {"type": "integer", "minimum": 1, "maximum": 9223372036854775807i64},
                "prepared_attempt_count": {"type": "integer", "minimum": 1, "maximum": 4000},
                "quotes": {
                    "type": "array",
                    "maxItems": 4000,
                    "items": {
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["model", "provider_id", "usage", "cost_micro", "snapshot"],
                        "properties": {
                            "model": {"type": "string", "minLength": 1},
                            "provider_id": {"type": "string"},
                            "usage": {"type": "object"},
                            "cost_micro": {"type": "integer", "minimum": 0, "maximum": 9223372036854775807i64},
                            "snapshot": {"type": "object"}
                        }
                    }
                },
                "cost_micro": {"type": "integer", "minimum": 0, "maximum": 9223372036854775807i64}
            }
        })
    })
}

fn model_price_schema() -> &'static Value {
    static S: OnceLock<Value> = OnceLock::new();
    S.get_or_init(|| {
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": [
                "input", "output", "cache_write_multiplier", "cache_read_multiplier",
                "margin", "usd_to_cny", "prompt_tokens", "currency"
            ],
            "properties": {
                "input": {"type": "number", "minimum": 0},
                "output": {"type": "number", "minimum": 0},
                "cache_write_multiplier": {"type": "number", "minimum": 0},
                "cache_read_multiplier": {"type": "number", "minimum": 0},
                "margin": {"type": "number", "minimum": 0},
                "usd_to_cny": {"type": "number", "exclusiveMinimum": 0},
                "prompt_tokens": {"type": "integer", "minimum": 0, "maximum": 18446744073709551615u64},
                "currency": {"enum": ["USD", "CNY"]}
            }
        })
    })
}

fn registered_actor_fees_schema() -> &'static Value {
    static S: OnceLock<Value> = OnceLock::new();
    S.get_or_init(|| {
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["format", "owner_user_id", "root_task_id", "actor_task_id", "tokens", "rounds"],
            "properties": {
                "format": {"const": ACTOR_FEES_FORMAT},
                "owner_user_id": {"type": "integer", "minimum": 1, "maximum": 18446744073709551615u64},
                "root_task_id": {"type": "string", "minLength": 1, "maxLength": 512},
                "actor_task_id": {"type": "string", "minLength": 1, "maxLength": 512},
                "tokens": {"type": "integer", "minimum": 0, "maximum": 18446744073709551615u64},
                "rounds": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["round", "producer_task_id", "payer_task_id", "logical_model", "provider_id", "quote"],
                        "properties": {
                            "round": {"type": "integer", "minimum": 1, "maximum": 18446744073709551615u64},
                            "producer_task_id": {"type": "string", "minLength": 1, "maxLength": 512},
                            "payer_task_id": {"type": "string", "minLength": 1, "maxLength": 512},
                            "logical_model": {"type": "string", "minLength": 1},
                            "provider_id": {"type": "string", "minLength": 1},
                            "quote": {
                                "type": "object",
                                "additionalProperties": false,
                                "required": ["amounts", "price", "credits"],
                                "properties": {
                                    "amounts": {"type": ["object", "null"]},
                                    "price": {"type": "object"},
                                    "credits": {"type": "object"}
                                }
                            }
                        }
                    }
                }
            }
        })
    })
}

fn shared_account_schema() -> &'static Value {
    static S: OnceLock<Value> = OnceLock::new();
    S.get_or_init(|| {
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": [
                "format", "owner_user_id", "root_task_id", "tokens", "tool_calls",
                "control_tool_calls", "model_ordinal", "tool_ordinal", "complete",
                "limits", "counter_policy"
            ],
            "properties": {
                "format": {"enum": ["tofu.native-shared-account/v1"]},
                "owner_user_id": {"type": "integer", "minimum": 1, "maximum": 18446744073709551615u64},
                "root_task_id": {"type": "string", "minLength": 1},
                "tokens": {"type": "integer", "minimum": 0, "maximum": 18446744073709551615u64},
                "tool_calls": {"type": "integer", "minimum": 0, "maximum": 18446744073709551615u64},
                "control_tool_calls": {"type": "integer", "minimum": 0, "maximum": 18446744073709551615u64},
                "model_ordinal": {"type": "integer", "minimum": 0, "maximum": 18446744073709551615u64},
                "tool_ordinal": {"type": "integer", "minimum": 0, "maximum": 18446744073709551615u64},
                "complete": {"type": "boolean"},
                "limits": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["max_tokens", "max_tool_calls", "deadline"],
                    "properties": {
                        "max_tokens": {"type": ["integer", "null"], "minimum": 0, "maximum": 18446744073709551615u64},
                        "max_tool_calls": {"type": ["integer", "null"], "minimum": 0, "maximum": 18446744073709551615u64},
                        "deadline": {"type": ["number", "null"], "minimum": 0}
                    }
                },
                "counter_policy": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["encoding", "output_field", "wire_model"],
                    "properties": {
                        "encoding": {"enum": ["cl100k_base", "o200k_base"]},
                        "output_field": {"enum": ["max_tokens", "max_completion_tokens"]},
                        "wire_model": {"type": "string", "minLength": 1}
                    }
                },
                "root_tokens": {"type": "integer", "minimum": 0, "maximum": 18446744073709551615u64},
                "actor_task_id": {"type": "string", "minLength": 1}
            }
        })
    })
}

fn settlement_capsule_schema() -> &'static Value {
    static S: OnceLock<Value> = OnceLock::new();
    S.get_or_init(|| {
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": [
                "format", "task_id", "owner_user_id", "wallet_user_id",
                "model", "reserved_micro", "componentsMicro", "roundCount"
            ],
            "properties": {
                "format": {"enum": [SETTLEMENT_FORMAT]},
                "task_id": {"type": "string", "minLength": 1, "maxLength": 4096},
                "owner_user_id": {"type": "integer", "minimum": 1},
                "wallet_user_id": {"type": "string", "minLength": 1, "maxLength": 4096},
                "model": {"type": "string", "maxLength": 4096},
                "reserved_micro": {"type": "integer", "minimum": 0, "maximum": 9223372036854775807i64},
                "roundCount": {"type": "integer", "minimum": 0, "maximum": 9223372036854775807i64},
                "componentsMicro": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": [
                        "input", "output", "cache_read", "cache_write",
                        "baseMicro", "marginMicro", "totalMicro"
                    ],
                    "properties": {
                        "input": {"type": "integer", "minimum": 0, "maximum": 9223372036854775807i64},
                        "output": {"type": "integer", "minimum": 0, "maximum": 9223372036854775807i64},
                        "cache_read": {"type": "integer", "minimum": 0, "maximum": 9223372036854775807i64},
                        "cache_write": {"type": "integer", "minimum": 0, "maximum": 9223372036854775807i64},
                        "baseMicro": {"type": "integer", "minimum": 0, "maximum": 9223372036854775807i64},
                        "marginMicro": {"type": "integer", "minimum": 0, "maximum": 9223372036854775807i64},
                        "totalMicro": {"type": "integer", "minimum": 0, "maximum": 9223372036854775807i64}
                    }
                }
            }
        })
    })
}

fn fee_checkpoint_schema() -> &'static Value {
    static S: OnceLock<Value> = OnceLock::new();
    S.get_or_init(|| {
        let mut props = Map::new();
        props.insert(
            "format".to_owned(),
            json!({"enum": ["tofu.native-fee-checkpoint/v1"]}),
        );
        props.insert(
            "owner_user_id".to_owned(),
            json!({"type": "integer", "minimum": 1, "maximum": 18446744073709551615u64}),
        );
        props.insert("tenant_id".to_owned(), json!({"type": "string"}));
        props.insert(
            "task_id".to_owned(),
            json!({"type": "string", "minLength": 1}),
        );
        props.insert(
            "logical_model".to_owned(),
            json!({"type": "string", "minLength": 1}),
        );
        props.insert(
            "provider_id".to_owned(),
            json!({"type": "string", "minLength": 1}),
        );
        props.insert("wallet_user_id".to_owned(), json!({"type": "string"}));
        props.insert(
            "reserved_micro".to_owned(),
            json!({"type": "integer", "minimum": 0, "maximum": 18446744073709551615u64}),
        );
        props.insert(
            "rounds".to_owned(),
            json!({
                "type": "array",
                "minItems": 1,
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["round", "cost"],
                    "properties": {
                        "task_id": {"type": "string", "minLength": 1},
                        "round": {"type": "integer", "minimum": 1, "maximum": 18446744073709551615u64},
                        "cost": {
                            "type": "object",
                            "additionalProperties": false,
                            "required": ["amounts", "price", "credits"],
                            "properties": {
                                "amounts": {"type": ["object", "null"]},
                                "price": {"type": "object"},
                                "credits": {"type": "object"}
                            }
                        },
                        "usage_receipt_id": {"type": "string", "pattern": "^native:[0-9a-f]{64}$"},
                        "public_round": {"type": "integer", "minimum": 1, "maximum": 18446744073709551615u64},
                        "billable_task_id": {"type": "string", "minLength": 1, "maxLength": 512}
                    }
                }
            }),
        );
        props.insert(
            "child_rounds".to_owned(),
            json!({
                "type": "array",
                "minItems": 1,
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["round", "task_id", "source_round", "billable_task_id", "usage", "cost"],
                    "properties": {
                        "round": {"type": "integer", "minimum": 1, "maximum": 18446744073709551615u64},
                        "task_id": {"type": "string", "minLength": 1},
                        "usage_receipt_id": {"type": "string", "pattern": "^native:[0-9a-f]{64}$"},
                        "source_round": {"type": "integer", "minimum": 1, "maximum": 18446744073709551615u64},
                        "billable_task_id": {"type": "string", "minLength": 1},
                        "usage": {"type": "object"},
                        "cost": {
                            "type": "object",
                            "additionalProperties": false,
                            "required": ["amounts", "price", "credits"],
                            "properties": {
                                "amounts": {"type": ["object", "null"]},
                                "price": {"type": "object"},
                                "credits": {"type": "object"}
                            }
                        },
                        "route": {
                            "type": "object",
                            "additionalProperties": false,
                            "required": ["logical_model", "provider_id"],
                            "properties": {
                                "logical_model": {"type": "string", "minLength": 1},
                                "provider_id": {"type": "string", "minLength": 1}
                            }
                        }
                    }
                }
            }),
        );
        props.insert(
            "wallet_settlement".to_owned(),
            settlement_capsule_schema().clone(),
        );
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": [
                "format", "owner_user_id", "tenant_id", "task_id",
                "logical_model", "provider_id", "wallet_user_id",
                "reserved_micro", "rounds"
            ],
            "properties": Value::Object(props)
        })
    })
}

fn aggregate_cost_schema() -> &'static Value {
    static S: OnceLock<Value> = OnceLock::new();
    S.get_or_init(|| {
        serde_json::from_str(include_str!(
            "../../../../contracts/native_aggregate_cost_v1.schema.json"
        ))
        .expect("embedded native_aggregate_cost_v1.schema.json must be valid JSON")
    })
}

// ── Exact observed_usage_totals port (`packages/tofu-core-utils/src/cost_engine.rs`) ─────────────────────────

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

fn value_is_truthy(v: &Value) -> bool {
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

fn nested_cached(usage: &Map<String, Value>) -> i64 {
    for k in [
        "cached_tokens",
        "effectiveCachedTokens",
        "prompt_cache_hit_tokens",
        "cached_content_token_count",
        "cachedContentTokenCount",
        "cacheReadTokens",
    ] {
        if let Some(v) = usage.get(k) {
            if value_is_truthy(v) {
                let n = coerce_int_loose(Some(v));
                if n != 0 || matches!(v, Value::Number(_) | Value::String(_)) {
                    return n;
                }
            }
        }
    }
    for parent_key in ["prompt_tokens_details", "input_tokens_details"] {
        if let Some(details) = usage.get(parent_key).and_then(Value::as_object) {
            let n = coerce_int_loose(details.get("cached_tokens"));
            if n != 0 {
                return n;
            }
        }
    }
    0
}

fn usage_cache_convention(usage: &Map<String, Value>) -> &'static str {
    for k in ["cache_read_input_tokens", "cache_creation_input_tokens"] {
        if usage.get(k).is_some_and(|v| !v.is_null()) {
            return "anthropic";
        }
    }
    if usage.get("prompt_tokens").is_some_and(|v| !v.is_null()) {
        let mut cached = coerce_int_loose(usage.get("cache_read_tokens"));
        if cached == 0 {
            cached = nested_cached(usage);
        }
        let written = coerce_int_loose(usage.get("cache_write_tokens"));
        let prompt = coerce_int_loose(usage.get("prompt_tokens"));
        if cached + written > prompt {
            return "anthropic";
        }
        return "openai";
    }
    if usage.get("input_tokens").is_some_and(|v| !v.is_null()) {
        if usage
            .get("input_tokens_details")
            .is_some_and(Value::is_object)
        {
            let cached = nested_cached(usage);
            let written = coerce_int_loose(usage.get("cache_write_tokens"));
            let prompt = coerce_int_loose(usage.get("input_tokens"));
            return if cached + written > prompt {
                "anthropic"
            } else {
                "openai"
            };
        }
        return "anthropic";
    }
    if usage.get("inputTokens").is_some_and(|v| !v.is_null()) {
        let cached = coerce_int_loose(usage.get("cacheReadTokens"));
        let written = coerce_int_loose(usage.get("cacheWriteTokens"));
        let prompt = coerce_int_loose(usage.get("inputTokens"));
        if cached + written > prompt {
            return "anthropic";
        }
        return "openai";
    }
    "openai"
}

fn observed_usage_totals(usage: &Value, require_valid_cache: bool) -> (i64, bool) {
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
        res_inp + cw + cr
    } else if inp == 0 {
        cw + cr
    } else {
        inp
    };
    let cache_fallback = inp == 0 && (cr != 0 || cw != 0);
    let caches_needed = conv == "anthropic";
    let complete = *known.get("input").unwrap_or(&false)
        && *known.get("output").unwrap_or(&false)
        && !cache_fallback
        && (cache_valid || (!caches_needed && !require_valid_cache));
    (total_input.max(0) + output.max(0), complete)
}

// ── Direct-model Request Invoices (`request_settlement`) ──────────────────

fn encode_bounded_invoice(value: &Value) -> RpcResult<String> {
    let encoded = compact_json_ascii(value).map_err(RpcError::value_error)?;
    if encoded.chars().count() > MAX_REQUEST_INVOICE_CHARACTERS {
        return Err(RpcError::custom(
            "IncompleteRequestUsage",
            "Request invoice exceeds its durable evidence bound",
        ));
    }
    Ok(encoded)
}

pub fn request_invoice_encode_op(payload: &Value) -> RpcResult<Value> {
    let value = payload.get("value").unwrap_or(&Value::Null);
    Ok(Value::String(encode_bounded_invoice(value)?))
}

pub fn request_invoice_decode_op(payload: &Value) -> RpcResult<Value> {
    let note = payload.get("note").and_then(Value::as_str).unwrap_or("");
    let invoice: Value = serde_json::from_str(note)
        .map_err(|e| RpcError::value_error(format!("Invalid request invoice JSON: {e}")))?;
    let schema = request_invoice_schema();
    if validate_schema(schema, schema, &invoice).is_err() {
        return Err(RpcError::custom(
            "IncompleteRequestUsage",
            "Request invoice lacks complete bounded evidence",
        ));
    }
    let wallet = payload.get("wallet").and_then(Value::as_str).unwrap_or("");
    let request_id = payload
        .get("request_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let owner = payload.get("owner").and_then(as_strict_i64);
    let held = payload.get("held").and_then(as_strict_i64);
    let inv_obj = invoice
        .as_object()
        .ok_or_else(|| RpcError::value_error("Request invoice ownership or shape differs"))?;
    let quotes = inv_obj
        .get("quotes")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::value_error("Request invoice ownership or shape differs"))?;
    if inv_obj.get("request_id").and_then(Value::as_str) != Some(request_id)
        || inv_obj.get("owner_user_id").and_then(Value::as_i64) != owner
        || inv_obj.get("wallet_user_id").and_then(Value::as_str) != Some(wallet)
        || inv_obj.get("reserved_micro").and_then(Value::as_i64) != held
        || inv_obj
            .get("prepared_attempt_count")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            < (quotes.len() as u64)
    {
        return Err(RpcError::value_error(
            "Request invoice ownership or shape differs",
        ));
    }
    let mut total: i128 = 0;
    for quote in quotes {
        let qobj = quote
            .as_object()
            .ok_or_else(|| RpcError::value_error("Request invoice quote must be an object"))?;
        let usage = qobj.get("usage").unwrap_or(&Value::Null);
        if !observed_usage_totals(usage, true).1 {
            return Err(RpcError::value_error(
                "Request invoice lacks complete physical-attempt evidence",
            ));
        }
        total += qobj.get("cost_micro").and_then(Value::as_i64).unwrap_or(0) as i128;
    }
    let declared = inv_obj["cost_micro"].as_i64().unwrap_or(-1) as i128;
    if total != declared || total > (i64::MAX as i128) {
        return Err(RpcError::value_error("Request invoice total differs"));
    }
    let encoded = encode_bounded_invoice(&invoice)?;
    Ok(json!({
        "invoice": invoice,
        "encoded": encoded,
    }))
}

// ── Frozen Native Fee Digests & Native Cost Folding (`native_cost`) ───────

fn fee_row_digest_hex(row: &Value) -> RpcResult<String> {
    let encoded = py_json_dumps(row, true, true, ", ", ": ").map_err(RpcError::value_error)?;
    Ok(sha256_hex(encoded.as_bytes()))
}

fn transferred_child_row(row: &Value, parent_id: &str) -> RpcResult<Value> {
    let mut obj = row
        .as_object()
        .cloned()
        .ok_or_else(|| RpcError::value_error("row must be an object"))?;
    let round_val = obj
        .get("round")
        .cloned()
        .ok_or_else(|| RpcError::key_error("round"))?;
    obj.insert("sourceRound".to_owned(), round_val);
    if !obj.contains_key("billableTaskId") {
        obj.insert(
            "billableTaskId".to_owned(),
            Value::String(parent_id.to_owned()),
        );
    }
    Ok(Value::Object(obj))
}

pub fn fee_row_digest_op(payload: &Value) -> RpcResult<Value> {
    let row = payload.get("row").unwrap_or(&Value::Null);
    Ok(Value::String(fee_row_digest_hex(row)?))
}

pub fn transferred_child_row_op(payload: &Value) -> RpcResult<Value> {
    let row = payload.get("row").unwrap_or(&Value::Null);
    let parent_id = payload
        .get("parent_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    transferred_child_row(row, parent_id)
}

#[derive(Debug, Clone)]
struct SerializedGrant {
    kind: String, // "child" or "recovered"
    parent_id: String,
    owner: i64,
    // Map "(taskId, sourceRound)" -> digest_hex
    digests: HashMap<(String, i64), String>,
}

fn parse_serialized_grants(v: Option<&Value>) -> Vec<SerializedGrant> {
    let Some(arr) = v.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in arr {
        let Some(m) = item.as_object() else { continue };
        let Some(kind) = m.get("kind").and_then(Value::as_str) else {
            continue;
        };
        let Some(parent_id) = m.get("parent_id").and_then(Value::as_str) else {
            continue;
        };
        let Some(owner) = m.get("owner").and_then(as_strict_i64) else {
            continue;
        };
        let mut digests = HashMap::new();
        if let Some(entries) = m.get("entries").and_then(Value::as_array) {
            for e in entries {
                if let Some(earr) = e.as_array() {
                    if earr.len() == 3 {
                        if let (Some(tid), Some(sr), Some(dig)) =
                            (earr[0].as_str(), as_strict_i64(&earr[1]), earr[2].as_str())
                        {
                            digests.insert((tid.to_owned(), sr), dig.to_owned());
                        }
                    }
                }
            }
        }
        out.push(SerializedGrant {
            kind: kind.to_owned(),
            parent_id: parent_id.to_owned(),
            owner,
            digests,
        });
    }
    out
}

fn grant_allows_row(
    grant: &SerializedGrant,
    parent_id: Option<&str>,
    parent_owner: Option<i64>,
    row: &Value,
) -> bool {
    if parent_owner != Some(grant.owner) || parent_id != Some(grant.parent_id.as_str()) {
        return false;
    }
    let Some(row_obj) = row.as_object() else {
        return false;
    };
    let Some(tid) = row_obj.get("taskId").and_then(Value::as_str) else {
        return false;
    };
    let Some(sr) = row_obj.get("sourceRound").and_then(as_strict_i64) else {
        return false;
    };
    if grant.kind == "child" {
        if sr < 1 {
            return false;
        }
        let mut restored = row_obj.clone();
        restored.insert("round".to_owned(), json!(sr));
        let Ok(dig) = fee_row_digest_hex(&Value::Object(restored)) else {
            return false;
        };
        grant.digests.get(&(tid.to_owned(), sr)) == Some(&dig)
    } else {
        let Ok(dig) = fee_row_digest_hex(row) else {
            return false;
        };
        grant.digests.get(&(tid.to_owned(), sr)) == Some(&dig)
    }
}

fn compute_native_task_cost(
    task_id: Option<&str>,
    owner_user_id: Option<i64>,
    native_pricing_required: bool,
    native_frozen_projection: bool,
    account: Option<(i64, bool)>, // (consumed_tokens, complete)
    rounds: &Value,
    prefix: &Value,
    grants: &[SerializedGrant],
    model: &str,
) -> RpcResult<Value> {
    if !native_pricing_required && !native_frozen_projection {
        return Err(RpcError::value_error(
            "native wallet cost requires frozen task projection",
        ));
    }
    if native_pricing_required && account.is_none() {
        return Err(RpcError::value_error(
            "native wallet cost requires the owned financial account",
        ));
    }
    if let Some((_, complete)) = account {
        if !complete {
            return Err(RpcError::value_error(
                "native wallet cost has unknown financial usage",
            ));
        }
    }
    let Some(rounds_arr) = rounds.as_array() else {
        return Err(RpcError::value_error(
            "native wallet cost requires settled round evidence",
        ));
    };
    if rounds_arr.is_empty() && account.is_none_or(|(tok, _)| tok != 0) {
        return Err(RpcError::value_error(
            "native wallet cost requires settled round evidence",
        ));
    }
    let prefix_arr: &[Value] = match prefix {
        Value::Null => &[],
        Value::Array(a) => a.as_slice(),
        _ => {
            return Err(RpcError::value_error(
                "native wallet checkpoint prefix differs from accepted round evidence",
            ))
        }
    };
    if prefix_arr.len() > rounds_arr.len() {
        return Err(RpcError::value_error(
            "native wallet checkpoint prefix differs from accepted round evidence",
        ));
    }

    let mut totals: HashMap<&'static str, i128> = CREDIT_KEYS.iter().map(|&k| (k, 0i128)).collect();
    let mut previous: i64 = 0;
    let mut quoted_tokens: i128 = 0;
    let mut billable_rounds: i64 = 0;
    let mut transferred: HashSet<(String, i64)> = HashSet::new();

    for (position, row) in rounds_arr.iter().enumerate() {
        let Some(row_obj) = row.as_object() else {
            return Err(RpcError::value_error(
                "native wallet round evidence invalid",
            ));
        };
        let Some(round_no) = row_obj.get("round").and_then(as_strict_i64) else {
            return Err(RpcError::value_error(
                "native wallet round evidence invalid",
            ));
        };
        if round_no <= previous
            || !row_obj.contains_key("cost")
            || !row_obj.get("nativePrice").is_some_and(Value::is_object)
        {
            return Err(RpcError::value_error(
                "native wallet round evidence invalid",
            ));
        }
        let Some(credits) = row_obj.get("nativeCredits").and_then(Value::as_object) else {
            return Err(RpcError::value_error("native wallet credits invalid"));
        };
        if credits.len() != CREDIT_KEYS.len()
            || !CREDIT_KEYS.iter().all(|k| credits.contains_key(*k))
        {
            return Err(RpcError::value_error("native wallet credits invalid"));
        }
        let mut cvals: HashMap<&'static str, i64> = HashMap::new();
        for &k in CREDIT_KEYS {
            let Some(v) = credits.get(k).and_then(as_strict_i64).filter(|&v| v >= 0) else {
                return Err(RpcError::value_error("native wallet credits invalid"));
            };
            cvals.insert(k, v);
        }
        let base_sum = (cvals["input"] as i128)
            + (cvals["output"] as i128)
            + (cvals["cache_read"] as i128)
            + (cvals["cache_write"] as i128);
        if (cvals["base"] as i128) != base_sum
            || (cvals["total"] as i128) != (cvals["base"] as i128) + (cvals["margin"] as i128)
        {
            return Err(RpcError::value_error("native wallet credits invalid"));
        }
        previous = round_no;

        let Some(price) = row_obj.get("nativePrice").and_then(Value::as_object) else {
            return Err(RpcError::value_error(
                "native wallet round evidence invalid",
            ));
        };
        let Some(amounts) = row_obj.get("cost") else {
            return Err(RpcError::value_error(
                "native wallet round evidence invalid",
            ));
        };
        let Some(prompt) = price
            .get("prompt_tokens")
            .and_then(as_strict_i64)
            .filter(|&p| p >= 0)
        else {
            return Err(RpcError::value_error(
                "native wallet prompt evidence invalid",
            ));
        };
        let out_tokens: i64 = if amounts.is_null() {
            if prompt != 0 || cvals.values().any(|&v| v != 0) {
                return Err(RpcError::value_error(
                    "native empty quote cannot carry a charge",
                ));
            }
            0
        } else {
            let Some(am) = amounts.as_object() else {
                return Err(RpcError::value_error(
                    "native wallet amount evidence invalid",
                ));
            };
            let Some(out_t) = am
                .get("outputTokens")
                .and_then(as_strict_i64)
                .filter(|&v| v >= 0)
            else {
                return Err(RpcError::value_error(
                    "native wallet amount evidence invalid",
                ));
            };
            if am.get("pricingSource").and_then(Value::as_str) != Some("native_resolved_price")
                || am.get("totalInputTokens").and_then(as_strict_i64) != Some(prompt)
            {
                return Err(RpcError::value_error(
                    "native wallet amount evidence invalid",
                ));
            }
            out_t
        };
        quoted_tokens += (prompt as i128) + (out_tokens as i128);

        if position < prefix_arr.len() {
            if !json_schema_equal(row, &prefix_arr[position]) {
                return Err(RpcError::value_error(
                    "native wallet checkpoint prefix differs from accepted round evidence",
                ));
            }
            let src = row_obj.get("taskId").and_then(Value::as_str);
            if src.is_none_or(|s| s.is_empty() || Some(s) == task_id) {
                return Err(RpcError::value_error(
                    "native wallet resume requires distinct recorded executor provenance",
                ));
            }
            continue;
        }

        let row_tid = row_obj.get("taskId");
        let row_matches_task = match (row_tid, task_id) {
            (None, _) => true,
            (Some(Value::String(s)), Some(t)) => s.as_str() == t,
            (Some(Value::Null), None) => true,
            _ => false,
        };
        if !row_matches_task {
            let Some(rtid) = row_tid.and_then(Value::as_str) else {
                return Err(RpcError::value_error(
                    "native child quote provenance invalid",
                ));
            };
            let Some(sr) = row_obj.get("sourceRound").and_then(as_strict_i64) else {
                return Err(RpcError::value_error(
                    "native child quote provenance invalid",
                ));
            };
            let key = (rtid.to_owned(), sr);
            if transferred.contains(&key) {
                return Err(RpcError::value_error(
                    "native wallet fresh quote belongs to another executor",
                ));
            }
            let allowed = grants
                .iter()
                .filter(|g| g.digests.contains_key(&key))
                .any(|g| grant_allows_row(g, task_id, owner_user_id, row));
            if !allowed {
                return Err(RpcError::value_error(
                    "native wallet fresh quote belongs to another executor",
                ));
            }
            transferred.insert(key);
            if row_obj.get("billableTaskId").and_then(Value::as_str) != task_id {
                continue;
            }
        }
        billable_rounds += 1;
        for &k in CREDIT_KEYS {
            let v = totals.entry(k).or_insert(0);
            *v += cvals.get(k).copied().unwrap_or(0) as i128;
            if *v > (i64::MAX as i128) {
                return Err(RpcError::value_error(
                    "native wallet total exceeds storage integer range",
                ));
            }
        }
    }

    if let Some((acct_tokens, _)) = account {
        if (acct_tokens as i128) != quoted_tokens {
            return Err(RpcError::value_error(
                "native wallet quotes do not cover settled financial usage",
            ));
        }
    }

    let mut components = Map::new();
    for k in ["input", "output", "cache_read", "cache_write"] {
        components.insert(k.to_owned(), json!(totals[k] as i64));
    }
    let mut comp_micro = components.clone();
    comp_micro.insert("baseMicro".to_owned(), json!(totals["base"] as i64));
    comp_micro.insert("marginMicro".to_owned(), json!(totals["margin"] as i64));
    comp_micro.insert("totalMicro".to_owned(), json!(totals["total"] as i64));

    let snapshot = json!({
        "source": "native_resolved_price",
        "roundCount": billable_rounds,
        "componentsMicro": Value::Object(comp_micro),
    });

    Ok(json!({
        "micro": totals["total"] as i64,
        "base_micro": totals["base"] as i64,
        "margin_micro": totals["margin"] as i64,
        "matched_model": model,
        "components": Value::Object(components),
        "snapshot": snapshot,
    }))
}

pub fn native_task_cost_op(payload: &Value) -> RpcResult<Value> {
    let task_id = payload.get("task_id").and_then(Value::as_str);
    let owner_user_id = payload.get("owner_user_id").and_then(as_strict_i64);
    let native_pricing_required = payload
        .get("native_pricing_required")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let native_frozen_projection = payload
        .get("native_frozen_projection")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let account = match payload.get("account") {
        Some(Value::Array(a)) if a.len() >= 3 => {
            let tok = a[0].as_i64().unwrap_or(0);
            let complete = a[2] == Value::Bool(true);
            Some((tok, complete))
        }
        _ => None,
    };
    let rounds = payload.get("rounds").unwrap_or(&Value::Null);
    let prefix = payload.get("prefix").unwrap_or(&Value::Null);
    let grants = parse_serialized_grants(payload.get("grants"));
    let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
    compute_native_task_cost(
        task_id,
        owner_user_id,
        native_pricing_required,
        native_frozen_projection,
        account,
        rounds,
        prefix,
        &grants,
        model,
    )
}

fn sum_row_tokens(rows: &[Value]) -> i64 {
    rows.iter()
        .map(|row| {
            let p = row
                .get("nativePrice")
                .and_then(|v| v.get("prompt_tokens"))
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let o = row
                .get("cost")
                .and_then(|v| v.get("outputTokens"))
                .and_then(Value::as_i64)
                .unwrap_or(0);
            p + o
        })
        .sum()
}

pub fn build_child_grant_op(payload: &Value) -> RpcResult<Value> {
    let parent_id = payload
        .get("parent_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let child_id = payload
        .get("child_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let owner = payload.get("owner").and_then(as_strict_i64);
    let actual_tokens = payload
        .get("actual_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let rows_val = payload.get("rows").unwrap_or(&Value::Null);
    let Some(rows) = rows_val.as_array() else {
        return Err(RpcError::value_error("native child quote rows missing"));
    };
    let prefix_val = payload.get("prefix").unwrap_or(&Value::Null);
    let prefix: &[Value] = prefix_val.as_array().map(Vec::as_slice).unwrap_or(&[]);
    let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
    let grants = parse_serialized_grants(payload.get("child_grants"));
    if !rows.is_empty() {
        compute_native_task_cost(
            Some(child_id),
            owner,
            false,
            true,
            None,
            rows_val,
            prefix_val,
            &grants,
            model,
        )?;
    }
    let quoted = sum_row_tokens(rows);
    if quoted != actual_tokens {
        return Err(RpcError::value_error(
            "native child quote coverage differs from settled usage",
        ));
    }
    if !prefix.is_empty() {
        let inherited = payload
            .get("inherited_prefix_tokens")
            .and_then(as_strict_i64);
        let prefix_tokens = sum_row_tokens(prefix);
        if inherited != Some(prefix_tokens) {
            return Err(RpcError::value_error(
                "native child fee prefix has no acknowledged account rebind",
            ));
        }
    }
    let mut row_digests: Vec<Value> = Vec::with_capacity(rows.len());
    let mut projected_digests: Vec<Value> = Vec::with_capacity(rows.len());
    for (index, row) in rows.iter().enumerate() {
        let Some(robj) = row.as_object() else {
            return Err(RpcError::value_error(
                "native child fee producer or original payer differs",
            ));
        };
        let has_billable = robj.contains_key("billableTaskId");
        let payer = match robj.get("billableTaskId") {
            Some(Value::String(s)) if !s.is_empty() => Some(s.as_str()),
            None if !parent_id.is_empty() => Some(parent_id),
            _ => None,
        };
        let tid = robj.get("taskId").and_then(Value::as_str);
        let bad = robj.contains_key("sourceRound")
            || tid.is_none_or(|t| t.is_empty() || t == parent_id)
            || payer.is_none()
            || (index < prefix.len()
                && (!has_billable
                    || payer.is_some_and(|p| p == parent_id || p == child_id || Some(p) == tid)))
            || (index >= prefix.len() && (tid != Some(child_id) || payer != Some(parent_id)));
        if bad {
            return Err(RpcError::value_error(
                "native child fee producer or original payer differs",
            ));
        }
        let round_no = robj.get("round").and_then(Value::as_i64).ok_or_else(|| {
            RpcError::value_error("native child fee producer or original payer differs")
        })?;
        let tid_s = tid.ok_or_else(|| {
            RpcError::value_error("native child fee producer or original payer differs")
        })?;
        let rdig = fee_row_digest_hex(row)?;
        let transferred = transferred_child_row(row, parent_id)?;
        let pdig = fee_row_digest_hex(&transferred)?;
        row_digests.push(json!([round_no, rdig]));
        projected_digests.push(json!([tid_s, round_no, pdig]));
    }
    let prefix_digest = fee_row_digest_hex(&Value::Array(prefix.to_vec()))?;
    Ok(json!({
        "rows": row_digests,
        "projected_rows": projected_digests,
        "prefix_digest_hex": prefix_digest,
        "tokens": actual_tokens,
    }))
}

pub fn verify_child_source_rows_op(payload: &Value) -> RpcResult<Value> {
    let rows_val = payload.get("rows").unwrap_or(&Value::Null);
    let prefix_val = payload.get("prefix").unwrap_or(&Value::Null);
    let expected_prefix = payload
        .get("expected_prefix_hex")
        .and_then(Value::as_str)
        .unwrap_or("");
    let expected_rows: HashMap<i64, String> = payload
        .get("expected_rows")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|e| {
                    let pair = e.as_array()?;
                    Some((pair.first()?.as_i64()?, pair.get(1)?.as_str()?.to_owned()))
                })
                .collect()
        })
        .unwrap_or_default();
    let Some(rows) = rows_val.as_array() else {
        return Err(RpcError::value_error(
            "Native actor fee evidence changed after transfer",
        ));
    };
    let mut actual: HashMap<i64, String> = HashMap::new();
    for row in rows {
        let Some(rno) = row.get("round").and_then(as_strict_i64) else {
            return Err(RpcError::value_error(
                "Native actor fee evidence changed after transfer",
            ));
        };
        actual.insert(rno, fee_row_digest_hex(row)?);
    }
    let actual_prefix = fee_row_digest_hex(prefix_val)?;
    if actual != expected_rows || actual_prefix != expected_prefix {
        return Err(RpcError::value_error(
            "Native actor fee evidence changed after transfer",
        ));
    }
    Ok(json!({"ok": true}))
}

pub fn child_grant_allows_op(payload: &Value) -> RpcResult<Value> {
    let grant = parse_serialized_grants(payload.get("grants"))
        .into_iter()
        .next();
    let Some(grant) = grant else {
        return Ok(Value::Bool(false));
    };
    let parent_id = payload.get("parent_id").and_then(Value::as_str);
    let parent_owner = payload.get("parent_owner").and_then(as_strict_i64);
    let row = payload.get("row").unwrap_or(&Value::Null);
    Ok(Value::Bool(grant_allows_row(
        &grant,
        parent_id,
        parent_owner,
        row,
    )))
}

pub fn verify_child_retry_op(payload: &Value) -> RpcResult<Value> {
    let grant = parse_serialized_grants(payload.get("grants"))
        .into_iter()
        .next()
        .ok_or_else(|| RpcError::value_error("native child fee retry changed its candidate"))?;
    let expected_rows: HashMap<i64, String> = payload
        .get("expected_rows")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|e| {
                    let pair = e.as_array()?;
                    Some((pair.first()?.as_i64()?, pair.get(1)?.as_str()?.to_owned()))
                })
                .collect()
        })
        .unwrap_or_default();
    let expected_prefix = payload
        .get("expected_prefix_hex")
        .and_then(Value::as_str)
        .unwrap_or("");
    let Some(child_rows) = payload.get("child_rows").and_then(Value::as_array) else {
        return Err(RpcError::value_error(
            "native child fee retry changed its candidate",
        ));
    };
    let mut actual_rows: HashMap<i64, String> = HashMap::new();
    for r in child_rows {
        let Some(rno) = r.get("round").and_then(as_strict_i64) else {
            return Err(RpcError::value_error(
                "native child fee retry changed its candidate",
            ));
        };
        actual_rows.insert(rno, fee_row_digest_hex(r)?);
    }
    let actual_prefix = fee_row_digest_hex(payload.get("child_prefix").unwrap_or(&json!([])))?;
    if actual_rows != expected_rows || actual_prefix != expected_prefix {
        return Err(RpcError::value_error(
            "native child fee retry changed its candidate",
        ));
    }
    let parent_id = payload.get("parent_id").and_then(Value::as_str);
    let parent_owner = payload.get("parent_owner").and_then(as_strict_i64);
    let parent_rows = payload
        .get("parent_rows")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut accepted = 0usize;
    for row in parent_rows {
        let key = match (
            row.get("taskId").and_then(Value::as_str),
            row.get("sourceRound").and_then(as_strict_i64),
        ) {
            (Some(t), Some(sr)) => (t.to_owned(), sr),
            _ => continue,
        };
        if grant.digests.contains_key(&key) {
            if !grant_allows_row(&grant, parent_id, parent_owner, row) {
                return Err(RpcError::value_error(
                    "native parent lost its transferred child fee projection",
                ));
            }
            accepted += 1;
        }
    }
    if accepted != expected_rows.len() {
        return Err(RpcError::value_error(
            "native parent lost its transferred child fee projection",
        ));
    }
    Ok(json!({"ok": true}))
}

pub fn build_recovered_grant_op(payload: &Value) -> RpcResult<Value> {
    let parent_id = payload
        .get("parent_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let rows = payload
        .get("rows")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut seen: HashSet<(String, i64)> = HashSet::new();
    let mut entries: Vec<Value> = Vec::new();
    for row in rows {
        let Some(robj) = row.as_object() else {
            continue;
        };
        if robj.get("billableTaskId").and_then(Value::as_str) != Some(parent_id) {
            continue;
        }
        let mut original = robj.clone();
        let source_round = original
            .remove("sourceRound")
            .ok_or_else(|| RpcError::key_error("sourceRound"))?;
        original.remove("billableTaskId");
        original.insert("round".to_owned(), source_round.clone());
        let tid = robj
            .get("taskId")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::key_error("taskId"))?;
        let model = robj
            .get("model")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::key_error("model"))?;
        compute_native_task_cost(
            Some(tid),
            None,
            false,
            true,
            None,
            &Value::Array(vec![Value::Object(original)]),
            &Value::Array(Vec::new()),
            &[],
            model,
        )?;
        let sr = as_strict_i64(&source_round)
            .ok_or_else(|| RpcError::value_error("native wallet round evidence invalid"))?;
        let key = (tid.to_owned(), sr);
        if !seen.insert(key) {
            return Err(RpcError::value_error("recovered child fee duplicated"));
        }
        let dig = fee_row_digest_hex(row)?;
        entries.push(json!([tid, sr, dig]));
    }
    Ok(json!({"entries": entries}))
}

pub fn recovered_grant_allows_op(payload: &Value) -> RpcResult<Value> {
    child_grant_allows_op(payload)
}

// ── Native Quote & Actor Fees (`native_actor_fees`) ───────────────────────

fn validate_model_pricing(price: &Value) -> RpcResult<()> {
    let schema = model_price_schema();
    if validate_schema(schema, schema, price).is_err() {
        return Err(RpcError::value_error("native resolved price invalid"));
    }
    // Also verify encoded size <= 4096 bytes and no NaN/Inf.
    let encoded = compact_json_ascii(price).map_err(RpcError::value_error)?;
    if encoded.len() > 4096 {
        return Err(RpcError::value_error("native resolved price exceeds bound"));
    }
    Ok(())
}

fn validate_quote(quote: &Value) -> RpcResult<(u64, u64)> {
    let Some(qobj) = quote.as_object() else {
        return Err(RpcError::value_error("native fee projection shape differs"));
    };
    if qobj.len() != 3
        || !qobj.contains_key("amounts")
        || !qobj.contains_key("price")
        || !qobj.contains_key("credits")
    {
        return Err(RpcError::value_error("native fee projection shape differs"));
    }
    let price = &qobj["price"];
    validate_model_pricing(price)?;
    let prompt_tokens = price["prompt_tokens"]
        .as_u64()
        .ok_or_else(|| RpcError::value_error("native resolved price invalid"))?;

    let Some(credits) = qobj["credits"].as_object() else {
        return Err(RpcError::value_error("native credit projection invalid"));
    };
    if credits.len() != CREDIT_KEYS.len() || !CREDIT_KEYS.iter().all(|k| credits.contains_key(*k)) {
        return Err(RpcError::value_error("native credit projection invalid"));
    }
    let mut cvals: HashMap<&'static str, u64> = HashMap::new();
    for &k in CREDIT_KEYS {
        let Some(v) = credits.get(k).and_then(as_strict_u64) else {
            return Err(RpcError::value_error("native credit projection invalid"));
        };
        cvals.insert(k, v);
    }
    let base_sum = (cvals["input"] as u128)
        + (cvals["output"] as u128)
        + (cvals["cache_read"] as u128)
        + (cvals["cache_write"] as u128);
    if (cvals["base"] as u128) != base_sum
        || (cvals["total"] as u128) != (cvals["base"] as u128) + (cvals["margin"] as u128)
    {
        return Err(RpcError::value_error("native credit projection invalid"));
    }

    let amounts = &qobj["amounts"];
    let out_tokens = if amounts.is_null() {
        if cvals.values().any(|&v| v != 0) || prompt_tokens != 0 {
            return Err(RpcError::value_error(
                "empty native amounts cannot carry a charge",
            ));
        }
        0u64
    } else {
        let Some(am) = amounts.as_object() else {
            return Err(RpcError::value_error("native amount projection invalid"));
        };
        if am.len() != TOKENS.len() + MONEY.len() {
            return Err(RpcError::value_error("native amount projection invalid"));
        }
        for &k in TOKENS {
            if am.get(k).and_then(as_strict_u64).is_none() {
                return Err(RpcError::value_error("native amount projection invalid"));
            }
        }
        for &k in MONEY {
            let valid = am.get(k).is_some_and(|v| match v {
                Value::Number(n) => n.as_f64().is_some_and(|f| f.is_finite() && f >= 0.0),
                _ => false,
            });
            if !valid {
                return Err(RpcError::value_error("native amount projection invalid"));
            }
        }
        if am.get("totalInputTokens").and_then(Value::as_u64) != Some(prompt_tokens) {
            return Err(RpcError::value_error("native amount projection invalid"));
        }
        am.get("outputTokens")
            .and_then(Value::as_u64)
            .ok_or_else(|| RpcError::value_error("native amount projection invalid"))?
    };
    Ok((prompt_tokens, out_tokens))
}

pub fn validate_quote_op(payload: &Value) -> RpcResult<Value> {
    let quote = payload.get("quote").unwrap_or(&Value::Null);
    validate_quote(quote)?;
    Ok(json!({
        "price": quote["price"],
        "amounts": quote["amounts"],
        "credits": quote["credits"],
    }))
}

pub fn quote_from_round_op(payload: &Value) -> RpcResult<Value> {
    let row = payload
        .get("row")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("row must be an object"))?;
    let amounts = match row.get("cost") {
        None => return Err(RpcError::key_error("cost")),
        Some(Value::Null) => Value::Null,
        Some(Value::Object(m)) => {
            let mut out = Map::new();
            for &k in TOKENS.iter().chain(MONEY.iter()) {
                let v = m.get(k).ok_or_else(|| RpcError::key_error(k))?;
                out.insert(k.to_owned(), v.clone());
            }
            Value::Object(out)
        }
        _ => return Err(RpcError::type_error("invalid cost object")),
    };
    let price = row
        .get("nativePrice")
        .ok_or_else(|| RpcError::key_error("nativePrice"))?;
    let credits = row
        .get("nativeCredits")
        .ok_or_else(|| RpcError::key_error("nativeCredits"))?;
    Ok(json!({
        "amounts": amounts,
        "price": price,
        "credits": credits,
    }))
}

fn decode_actor_evidence(
    evidence: &Value,
    owner_user_id: Option<i64>,
    root_task_id: &str,
    actor_task_id: &str,
) -> RpcResult<Value> {
    let schema = registered_actor_fees_schema();
    validate_schema(schema, schema, evidence)
        .map_err(|_| RpcError::value_error("Native actor fee evidence is invalid"))?;
    let ev = evidence
        .as_object()
        .ok_or_else(|| RpcError::value_error("Native actor fee evidence is invalid"))?;
    let Some(expected_owner) = owner_user_id else {
        return Err(RpcError::value_error("Native actor fee ownership differs"));
    };
    if ev.get("owner_user_id").and_then(Value::as_i64) != Some(expected_owner)
        || ev.get("root_task_id").and_then(Value::as_str) != Some(root_task_id)
        || ev.get("actor_task_id").and_then(Value::as_str) != Some(actor_task_id)
        || root_task_id == actor_task_id
        || !ev.get("tokens").is_some_and(is_strict_int)
    {
        return Err(RpcError::value_error("Native actor fee ownership differs"));
    }
    let mut tokens: u128 = 0;
    let mut current_seen = false;
    let rounds = ev
        .get("rounds")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::value_error("Native actor fee evidence is invalid"))?;
    for (idx, row_val) in rounds.iter().enumerate() {
        let ordinal = (idx as u64) + 1;
        let row = row_val
            .as_object()
            .ok_or_else(|| RpcError::value_error("Native actor fee evidence is invalid"))?;
        let producer = row
            .get("producer_task_id")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::value_error("Native actor fee origins differ"))?;
        let payer = row
            .get("payer_task_id")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::value_error("Native actor fee origins differ"))?;
        if row.get("round").and_then(Value::as_u64) != Some(ordinal)
            || producer == root_task_id
            || payer == producer
            || payer == actor_task_id
        {
            return Err(RpcError::value_error("Native actor fee origins differ"));
        }
        if producer == actor_task_id {
            current_seen = true;
            if payer != root_task_id {
                return Err(RpcError::value_error("Fresh actor fee payer differs"));
            }
        } else if current_seen || payer == root_task_id {
            return Err(RpcError::value_error(
                "Historical actor fees must retain their preceding original payer",
            ));
        }
        let quote = row
            .get("quote")
            .ok_or_else(|| RpcError::value_error("Native actor fee evidence is invalid"))?;
        let (pt, ot) = validate_quote(quote)?;
        let public_cost = if quote.get("amounts").is_none_or(Value::is_null) {
            Value::Null
        } else {
            let mut m = quote
                .get("amounts")
                .and_then(Value::as_object)
                .ok_or_else(|| RpcError::value_error("native amount projection invalid"))?
                .clone();
            m.insert(
                "pricingSource".to_owned(),
                Value::String("native_resolved_price".to_owned()),
            );
            Value::Object(m)
        };
        let public_row = json!({
            "round": row["round"],
            "taskId": producer,
            "nativePrice": quote["price"],
            "nativeCredits": quote["credits"],
            "cost": public_cost,
        });
        compute_native_task_cost(
            Some(producer),
            None,
            false,
            true,
            None,
            &Value::Array(vec![public_row]),
            &Value::Array(Vec::new()),
            &[],
            row.get("logical_model")
                .and_then(Value::as_str)
                .unwrap_or(""),
        )?;
        tokens += (pt as u128) + (ot as u128);
    }
    let declared_tokens = ev
        .get("tokens")
        .and_then(Value::as_u64)
        .ok_or_else(|| RpcError::value_error("Native actor fee ownership differs"))?;
    if tokens != (declared_tokens as u128) {
        return Err(RpcError::value_error(
            "Native actor quotes do not cover the witnessed consumption",
        ));
    }
    Ok(evidence.clone())
}

pub fn actor_decode_op(payload: &Value) -> RpcResult<Value> {
    let evidence = payload.get("evidence").unwrap_or(&Value::Null);
    let owner_user_id = payload.get("owner_user_id").and_then(as_strict_i64);
    let root_task_id = payload
        .get("root_task_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let actor_task_id = payload
        .get("actor_task_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    decode_actor_evidence(evidence, owner_user_id, root_task_id, actor_task_id)
}

pub fn actor_from_checkpoint_op(payload: &Value) -> RpcResult<Value> {
    let state = payload
        .get("state")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("Native actor checkpoint fee evidence is invalid"))?;
    let owner_user_id = payload.get("owner_user_id").and_then(as_strict_i64);
    let root_task_id = payload
        .get("root_task_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let actor_task_id = payload
        .get("actor_task_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let tenant_id = payload
        .get("tenant_id")
        .and_then(Value::as_str)
        .unwrap_or("");

    let Some(projection_val) = state.get("host_fee_projection") else {
        return Err(RpcError::value_error(
            "Native actor checkpoint fee evidence is invalid",
        ));
    };
    let Some(account_val) = state.get("shared_model_account") else {
        return Err(RpcError::value_error(
            "Native actor checkpoint fee evidence is invalid",
        ));
    };
    let fee_s = fee_checkpoint_schema();
    let acct_s = shared_account_schema();
    if validate_schema(fee_s, fee_s, projection_val).is_err()
        || validate_schema(acct_s, acct_s, account_val).is_err()
    {
        return Err(RpcError::value_error(
            "Native actor checkpoint fee evidence is invalid",
        ));
    }
    let projection = projection_val
        .as_object()
        .ok_or_else(|| RpcError::value_error("Native actor checkpoint fee evidence is invalid"))?;
    let account = account_val
        .as_object()
        .ok_or_else(|| RpcError::value_error("Native actor checkpoint fee evidence is invalid"))?;
    let Some(expected_owner) = owner_user_id else {
        return Err(RpcError::value_error(
            "Native actor checkpoint fee binding differs",
        ));
    };
    let proj_rounds = projection
        .get("rounds")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::value_error("Native actor checkpoint fee evidence is invalid"))?;
    let next_round = state.get("next_round").and_then(as_strict_u64);
    let usage_arr = state.get("usage").and_then(Value::as_array);
    let bad = state.get("owner_user_id").and_then(as_strict_i64) != Some(expected_owner)
        || state.get("task_id").and_then(Value::as_str) != Some(actor_task_id)
        || projection.get("owner_user_id").and_then(Value::as_i64) != Some(expected_owner)
        || projection.get("task_id").and_then(Value::as_str) != Some(actor_task_id)
        || projection.get("tenant_id").and_then(Value::as_str) != Some(tenant_id)
        || !projection
            .get("wallet_user_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .is_empty()
        || projection
            .get("reserved_micro")
            .and_then(Value::as_u64)
            .unwrap_or(1)
            != 0
        || projection
            .get("child_rounds")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
        || projection.contains_key("wallet_settlement")
        || account.contains_key("root_tokens")
        || account.get("owner_user_id").and_then(Value::as_i64) != Some(expected_owner)
        || account.get("root_task_id").and_then(Value::as_str) != Some(root_task_id)
        || account.get("actor_task_id").and_then(Value::as_str) != Some(actor_task_id)
        || account.get("complete") != Some(&Value::Bool(true))
        || next_round != Some(proj_rounds.len() as u64)
        || usage_arr.is_none_or(|u| u.len() != proj_rounds.len());
    if bad {
        return Err(RpcError::value_error(
            "Native actor checkpoint fee binding differs",
        ));
    }
    let Some(usage_arr) = usage_arr else {
        return Err(RpcError::value_error(
            "Native actor checkpoint fee binding differs",
        ));
    };
    let mut rounds: Vec<Value> = Vec::with_capacity(proj_rounds.len());
    for (saved_val, usage_val) in proj_rounds.iter().zip(usage_arr.iter()) {
        let saved = saved_val.as_object().ok_or_else(|| {
            RpcError::value_error("Native actor checkpoint fee evidence is invalid")
        })?;
        if saved.contains_key("public_round") || !saved.contains_key("billable_task_id") {
            return Err(RpcError::value_error(
                "Native actor checkpoint lacks original fee origins",
            ));
        }
        let (pt, ot) = validate_quote(&saved["cost"])?;
        let (actual, complete) = observed_usage_totals(usage_val, false);
        if !complete || (actual as u128) != (pt as u128) + (ot as u128) {
            return Err(RpcError::value_error(
                "Native actor quote does not cover checkpoint usage",
            ));
        }
        let route = saved
            .get("route")
            .and_then(Value::as_object)
            .unwrap_or(projection);
        let producer = saved
            .get("task_id")
            .and_then(Value::as_str)
            .unwrap_or(actor_task_id);
        rounds.push(json!({
            "round": saved["round"],
            "producer_task_id": producer,
            "payer_task_id": saved["billable_task_id"],
            "logical_model": route["logical_model"],
            "provider_id": route["provider_id"],
            "quote": saved["cost"],
        }));
    }
    let candidate = json!({
        "format": ACTOR_FEES_FORMAT,
        "owner_user_id": expected_owner,
        "root_task_id": root_task_id,
        "actor_task_id": actor_task_id,
        "tokens": account["tokens"],
        "rounds": rounds,
    });
    decode_actor_evidence(
        &candidate,
        Some(expected_owner),
        root_task_id,
        actor_task_id,
    )
}

// ── Native Settlement Capsule (`native_settlement`) ───────────────────────

fn decode_settlement_capsule(
    capsule: &Value,
    task_id: &str,
    owner_user_id: Option<i64>,
    wallet_user_id: Option<&str>,
) -> RpcResult<Value> {
    let schema = settlement_capsule_schema();
    if validate_schema(schema, schema, capsule).is_err() {
        return Err(RpcError::value_error(
            "native billing settlement capsule invalid",
        ));
    }
    let cap = capsule
        .as_object()
        .ok_or_else(|| RpcError::value_error("native billing settlement capsule invalid"))?;
    let Some(expected_owner) = owner_user_id.filter(|&v| v >= 1) else {
        return Err(RpcError::value_error(
            "native billing settlement ownership differs",
        ));
    };
    if cap.get("task_id").and_then(Value::as_str) != Some(task_id)
        || cap.get("owner_user_id").and_then(Value::as_i64) != Some(expected_owner)
        || cap.get("wallet_user_id").and_then(Value::as_str) != wallet_user_id
    {
        return Err(RpcError::value_error(
            "native billing settlement ownership differs",
        ));
    }
    let values = cap
        .get("componentsMicro")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("native billing settlement capsule invalid"))?;
    if !cap.get("owner_user_id").is_some_and(is_strict_int)
        || !cap.get("reserved_micro").is_some_and(is_strict_int)
        || !cap.get("roundCount").is_some_and(is_strict_int)
        || values.values().any(|v| !is_strict_int(v))
    {
        return Err(RpcError::value_error(
            "native billing settlement requires exact integers",
        ));
    }
    let req_i64 = |k: &str| -> RpcResult<i64> {
        values.get(k).and_then(Value::as_i64).ok_or_else(|| {
            RpcError::value_error("native billing settlement requires exact integers")
        })
    };
    let inp = req_i64("input")?;
    let out = req_i64("output")?;
    let cr = req_i64("cache_read")?;
    let cw = req_i64("cache_write")?;
    let base = req_i64("baseMicro")?;
    let margin = req_i64("marginMicro")?;
    let total = req_i64("totalMicro")?;
    if (base as i128) != (inp as i128) + (out as i128) + (cr as i128) + (cw as i128)
        || (total as i128) != (base as i128) + (margin as i128)
    {
        return Err(RpcError::value_error(
            "native billing settlement arithmetic invalid",
        ));
    }
    // Preserve exact canonical key order in componentsMicro!
    let mut comp_micro = Map::new();
    comp_micro.insert("input".to_owned(), json!(inp));
    comp_micro.insert("output".to_owned(), json!(out));
    comp_micro.insert("cache_read".to_owned(), json!(cr));
    comp_micro.insert("cache_write".to_owned(), json!(cw));
    comp_micro.insert("baseMicro".to_owned(), json!(base));
    comp_micro.insert("marginMicro".to_owned(), json!(margin));
    comp_micro.insert("totalMicro".to_owned(), json!(total));

    let mut components = Map::new();
    components.insert("input".to_owned(), json!(inp));
    components.insert("output".to_owned(), json!(out));
    components.insert("cache_read".to_owned(), json!(cr));
    components.insert("cache_write".to_owned(), json!(cw));

    let snapshot = json!({
        "source": "native_resolved_price",
        "roundCount": cap["roundCount"],
        "componentsMicro": Value::Object(comp_micro),
    });
    Ok(json!({
        "micro": total,
        "base_micro": base,
        "margin_micro": margin,
        "matched_model": cap["model"],
        "components": Value::Object(components),
        "snapshot": snapshot,
    }))
}

pub fn settlement_decode_op(payload: &Value) -> RpcResult<Value> {
    let capsule = payload.get("capsule").unwrap_or(&Value::Null);
    let task_id = payload.get("task_id").and_then(Value::as_str).unwrap_or("");
    let owner_user_id = payload.get("owner_user_id").and_then(as_strict_i64);
    let wallet_user_id = payload.get("wallet_user_id").and_then(Value::as_str);
    decode_settlement_capsule(capsule, task_id, owner_user_id, wallet_user_id)
}

pub fn settlement_validate_restore_op(payload: &Value) -> RpcResult<Value> {
    let source_task_id = payload
        .get("source_task_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let owner_user_id = payload.get("owner_user_id").and_then(as_strict_i64);
    let conversation_id = payload
        .get("conversation_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let wallet_user_id = payload.get("wallet_user_id").and_then(Value::as_str);
    let prefix = payload
        .get("prefix")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            RpcError::value_error("native invoice source requires an exact pristine prefix")
        })?;
    let source = payload.get("source").and_then(Value::as_object);
    let Some(src) = source else {
        return Err(RpcError::value_error(
            "native invoice source is not an owned terminal result",
        ));
    };
    let status = src.get("status").and_then(Value::as_str).unwrap_or("");
    if src.get("task_id").and_then(Value::as_str) != Some(source_task_id)
        || src.get("user_id").and_then(as_strict_i64) != owner_user_id
        || src.get("conv_id").and_then(Value::as_str) != Some(conversation_id)
        || !matches!(status, "done" | "error" | "aborted" | "interrupted")
    {
        return Err(RpcError::value_error(
            "native invoice source is not an owned terminal result",
        ));
    }
    let metadata = match src.get("metadata") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(m)) => m.clone(),
        Some(_) => {
            return Err(RpcError::value_error(
                "native invoice source metadata invalid",
            ))
        }
    };
    if metadata.get("nativePricingRequired") != Some(&Value::Bool(true))
        || metadata.get("usageComplete") != Some(&Value::Bool(true))
    {
        return Err(RpcError::value_error(
            "native invoice source has unknown financial usage",
        ));
    }
    let Some(stored_rows) = metadata.get("apiRounds").and_then(Value::as_array) else {
        return Err(RpcError::value_error(
            "native invoice source round evidence missing",
        ));
    };
    let original: Vec<Value> = stored_rows
        .iter()
        .map(|row| {
            if let Some(m) = row.as_object() {
                let has_tid = m.get("taskId").is_some_and(value_is_truthy);
                let has_btid = m.get("billableTaskId").is_some_and(value_is_truthy);
                if !has_tid && !has_btid {
                    let mut cloned = m.clone();
                    cloned.insert(
                        "taskId".to_owned(),
                        Value::String(source_task_id.to_owned()),
                    );
                    return Value::Object(cloned);
                }
            }
            row.clone()
        })
        .collect();
    if original.len() != prefix.len()
        || !original
            .iter()
            .zip(prefix.iter())
            .all(|(a, b)| json_schema_equal(a, b))
    {
        return Err(RpcError::value_error(
            "native invoice prefix differs from the durable source",
        ));
    }
    let capsule = metadata
        .get("nativeBillingSettlement")
        .unwrap_or(&Value::Null);
    let cost = decode_settlement_capsule(capsule, source_task_id, owner_user_id, wallet_user_id)?;
    let fresh: Vec<&Map<String, Value>> = original
        .iter()
        .filter_map(Value::as_object)
        .filter(|row| {
            row.get("taskId").and_then(Value::as_str) == Some(source_task_id)
                || row.get("billableTaskId").and_then(Value::as_str) == Some(source_task_id)
        })
        .collect();
    let mut expected_components = Map::new();
    for &(comp_key, credit_key) in COMPONENT_TO_CREDIT {
        let sum: i64 = fresh
            .iter()
            .map(|row| row["nativeCredits"][credit_key].as_i64().unwrap_or(0))
            .sum();
        expected_components.insert(comp_key.to_owned(), json!(sum));
    }
    let cap_obj = capsule
        .as_object()
        .ok_or_else(|| RpcError::value_error("native billing settlement capsule invalid"))?;
    if cap_obj.get("roundCount").and_then(Value::as_u64) != Some(fresh.len() as u64)
        || cost["micro"].as_i64() != expected_components["totalMicro"].as_i64()
        || !json_schema_equal(
            cap_obj.get("componentsMicro").unwrap_or(&Value::Null),
            &Value::Object(expected_components),
        )
    {
        return Err(RpcError::value_error(
            "native source settlement differs from its executor quotes",
        ));
    }
    let mut root_origins: HashSet<String> = HashSet::new();
    for row in &original {
        if let Some(m) = row.as_object() {
            if !m.get("billableTaskId").is_some_and(value_is_truthy) {
                if let Some(tid) = m.get("taskId").and_then(Value::as_str) {
                    root_origins.insert(tid.to_owned());
                }
            }
        }
    }
    let mut identities: HashSet<(String, i64)> = HashSet::new();
    let mut total_tokens: i64 = 0;
    let mut root_tokens: i64 = 0;
    for row in &original {
        let m = row
            .as_object()
            .ok_or_else(|| RpcError::value_error("native invoice source round evidence missing"))?;
        let prompt = m["nativePrice"]["prompt_tokens"].as_i64().unwrap_or(0);
        let out_t = m
            .get("cost")
            .and_then(|c| c.get("outputTokens"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let quoted = prompt + out_t;
        total_tokens += quoted;
        if !m.get("billableTaskId").is_some_and(value_is_truthy) {
            root_tokens += quoted;
            continue;
        }
        let btid = m
            .get("billableTaskId")
            .and_then(Value::as_str)
            .unwrap_or("");
        let tid = m.get("taskId").and_then(Value::as_str).unwrap_or("");
        let sr = m.get("sourceRound").and_then(as_strict_i64);
        let Some(sr) = sr.filter(|&v| v >= 1) else {
            return Err(RpcError::value_error(
                "native invoice child provenance invalid",
            ));
        };
        let identity = (tid.to_owned(), sr);
        if !root_origins.contains(btid)
            || root_origins.contains(tid)
            || !identities.insert(identity)
        {
            return Err(RpcError::value_error(
                "native invoice child provenance invalid",
            ));
        }
    }
    Ok(json!({
        "root_tokens": root_tokens,
        "total_tokens": total_tokens,
    }))
}

// ── Native Aggregate Actor Debt Projection (`native_aggregate_fees`) ──────

pub fn aggregate_project_op(payload: &Value) -> RpcResult<Value> {
    let cut = payload
        .get("cut")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            RpcError::value_error("Aggregate fees require an exact settled account cut")
        })?;
    let account = cut
        .get("snapshot")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            RpcError::value_error("Aggregate fees require an exact settled account cut")
        })?;
    let owner_user_id = payload.get("owner_user_id").and_then(as_strict_i64);
    let root_task_id = payload
        .get("root_task_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let wallet_user_id_val = payload.get("wallet_user_id").unwrap_or(&Value::Null);
    let reserved_micro_val = payload.get("reserved_micro").unwrap_or(&Value::Null);
    let model = payload.get("model").unwrap_or(&Value::Null);

    let has_model_reqs = cut.get("model_requests").is_some_and(value_is_truthy);
    let has_pending_actors = cut
        .get("recovery")
        .and_then(Value::as_object)
        .and_then(|r| r.get("pending_actors"))
        .is_some_and(value_is_truthy);
    let Some(expected_owner) = owner_user_id else {
        return Err(RpcError::value_error(
            "Aggregate fees require an exact settled account cut",
        ));
    };
    if account.get("owner_user_id").and_then(as_strict_i64) != Some(expected_owner)
        || account.get("root_task_id").and_then(Value::as_str) != Some(root_task_id)
        || account.get("settled") != Some(&Value::Bool(true))
        || account.get("usage_known") != Some(&Value::Bool(true))
        || has_model_reqs
        || has_pending_actors
    {
        return Err(RpcError::value_error(
            "Aggregate fees require an exact settled account cut",
        ));
    }
    if account
        .get("root_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        != 0
    {
        return Err(RpcError::value_error(
            "Aggregate actor fees cannot cover root-owned consumption",
        ));
    }

    let actor_evidence = payload
        .get("actor_evidence")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let mut actors: HashMap<String, Value> = HashMap::new();
    let mut rounds: HashMap<(String, u64), Value> = HashMap::new();
    let mut producers: HashMap<String, String> = HashMap::new();

    for ev in actor_evidence {
        let Some(ev_obj) = ev.as_object() else {
            return Err(RpcError::value_error(
                "Aggregate actor fee identity is missing",
            ));
        };
        let (Some(ev_root), Some(ev_actor)) = (
            ev_obj.get("root_task_id").and_then(Value::as_str),
            ev_obj.get("actor_task_id").and_then(Value::as_str),
        ) else {
            if !ev_obj.contains_key("root_task_id") || !ev_obj.contains_key("actor_task_id") {
                return Err(RpcError::value_error(
                    "Aggregate actor fee identity is missing",
                ));
            }
            return Err(RpcError::value_error(
                "Native actor fee evidence is invalid",
            ));
        };
        let fees = decode_actor_evidence(ev, Some(expected_owner), ev_root, ev_actor)?;
        let actor_id = fees
            .get("actor_task_id")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::value_error("Native actor fee evidence is invalid"))?
            .to_owned();
        if actors.contains_key(&actor_id) {
            return Err(RpcError::value_error(
                "Aggregate actor fee evidence repeats an actor",
            ));
        }
        let fee_rounds = fees
            .get("rounds")
            .and_then(Value::as_array)
            .ok_or_else(|| RpcError::value_error("Native actor fee evidence is invalid"))?;
        for row in fee_rounds {
            let producer = row
                .get("producer_task_id")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("Native actor fee origins differ"))?
                .to_owned();
            let payer = row
                .get("payer_task_id")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("Native actor fee origins differ"))?
                .to_owned();
            let rno = row
                .get("round")
                .and_then(Value::as_u64)
                .ok_or_else(|| RpcError::value_error("Native actor fee origins differ"))?;
            if let Some(prev_payer) = producers.get(&producer) {
                if prev_payer != &payer {
                    return Err(RpcError::value_error(
                        "Aggregate original producer has conflicting payers",
                    ));
                }
            } else {
                producers.insert(producer.clone(), payer);
            }
            let identity = (producer, rno);
            if let Some(prev_row) = rounds.get(&identity) {
                if !json_schema_equal(prev_row, row) {
                    return Err(RpcError::value_error(
                        "Aggregate original quote changed across actor prefixes",
                    ));
                }
            } else {
                rounds.insert(identity, row.clone());
            }
        }
        actors.insert(actor_id, fees);
    }

    if let Some(cut_actors) = cut.get("actors").and_then(Value::as_object) {
        for (actor, counters_val) in cut_actors {
            if actor == root_task_id {
                continue;
            }
            let Some(fees) = actors.get(actor) else {
                return Err(RpcError::value_error(
                    "Aggregate fees lack an exact active actor",
                ));
            };
            let counters = counters_val.as_object();
            let ok = fees["root_task_id"].as_str() == Some(root_task_id)
                && counters
                    .and_then(|c| c.get("parent_task_id"))
                    .and_then(Value::as_str)
                    == Some(root_task_id)
                && fees["tokens"].as_u64()
                    == counters
                        .and_then(|c| c.get("tokens"))
                        .and_then(Value::as_u64);
            if !ok {
                return Err(RpcError::value_error(
                    "Aggregate fees lack an exact active actor",
                ));
            }
        }
    }

    let mut tokens: u128 = 0;
    for row in rounds.values() {
        let pt = row["quote"]["price"]["prompt_tokens"].as_u64().unwrap_or(0);
        let ot = row["quote"]["amounts"]
            .as_object()
            .and_then(|a| a.get("outputTokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        tokens += (pt as u128) + (ot as u128);
    }
    if tokens != (account["tokens"].as_u64().unwrap_or(0) as u128) {
        return Err(RpcError::value_error(
            "Aggregate original quotes do not cover whole-account consumption",
        ));
    }

    let owned: Vec<&Value> = rounds
        .values()
        .filter(|r| r["payer_task_id"].as_str() == Some(root_task_id))
        .collect();
    let mut components = Map::new();
    for &(comp_key, credit_key) in COMPONENT_TO_CREDIT {
        let mut sum: u128 = 0;
        for row in &owned {
            sum += row["quote"]["credits"][credit_key].as_u64().unwrap_or(0) as u128;
        }
        if sum > I64_MAX_U128 {
            return Err(RpcError::value_error(
                "Aggregate native fees exceed storage integer range",
            ));
        }
        components.insert(comp_key.to_owned(), json!(sum as i64));
    }

    if wallet_user_id_val.is_null() && as_strict_i64(reserved_micro_val) == Some(0) {
        let cost = json!({
            "format": AGGREGATE_COST_FORMAT,
            "task_id": root_task_id,
            "owner_user_id": expected_owner,
            "model": model,
            "componentsMicro": Value::Object(components),
            "roundCount": owned.len(),
        });
        let schema = aggregate_cost_schema();
        validate_schema(schema, schema, &cost).map_err(|e| RpcError::value_error(e.message))?;
        return Ok(cost);
    }

    let capsule = json!({
        "format": SETTLEMENT_FORMAT,
        "task_id": root_task_id,
        "owner_user_id": expected_owner,
        "wallet_user_id": wallet_user_id_val,
        "model": model,
        "reserved_micro": reserved_micro_val,
        "componentsMicro": Value::Object(components),
        "roundCount": owned.len(),
    });
    decode_settlement_capsule(
        &capsule,
        root_task_id,
        Some(expected_owner),
        wallet_user_id_val.as_str(),
    )?;
    Ok(capsule)
}
