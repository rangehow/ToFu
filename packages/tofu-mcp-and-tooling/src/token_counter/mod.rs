//! Token-counter pure-Rust domain module.

pub mod backends;
pub mod base_and_heuristic;
pub mod cache;
pub mod usage_and_serving;

use serde_json::Value;

use crate::error::{RpcError, RpcResult};

#[derive(Default)]
pub struct TokenCounterState {
    pub text_cache: cache::TextCountCacheState,
    pub usage_cache: usage_and_serving::UsageCacheState,
}

pub const OPS: &[&str] = &[
    "tc_iter_message_texts",
    "tc_count_images",
    "tc_replays_opaque_reasoning",
    "tc_cheap_estimate_text",
    "tc_cheap_estimate",
    "tc_encoding_for_model",
    "tc_model_family",
    "tc_resolve_backends",
    "tc_force_backend",
    "tc_hf_resolve_repo",
    "tc_anthropic_count_url",
    "tc_anthropic_count_body",
    "tc_gemini_count_url",
    "tc_gemini_count_body",
    "tc_text_cache_lookup_exact",
    "tc_text_cache_put_exact",
    "tc_text_cache_lookup_heuristic",
    "tc_text_cache_put_heuristic",
    "tc_text_cache_batch_lookup",
    "tc_text_cache_batch_put",
    "tc_text_cache_keys",
    "tc_text_cache_snapshot",
    "tc_text_cache_reset",
    "tc_usage_record",
    "tc_usage_get",
    "tc_usage_invalidate",
    "tc_usage_clear",
    "tc_usage_snapshot",
    "tc_usage_reset",
    "tc_measure_request",
    "tc_measure_body",
];

pub fn dispatch(state: &mut TokenCounterState, op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "tc_iter_message_texts" => base_and_heuristic::op_iter_message_texts(payload),
        "tc_count_images" => base_and_heuristic::op_count_images(payload),
        "tc_replays_opaque_reasoning" => base_and_heuristic::op_replays_opaque_reasoning(payload),
        "tc_cheap_estimate_text" => base_and_heuristic::op_cheap_estimate_text(payload),
        "tc_cheap_estimate" => base_and_heuristic::op_cheap_estimate(payload),
        "tc_encoding_for_model" => backends::op_encoding_for_model(payload),
        "tc_model_family" => backends::op_model_family(payload),
        "tc_resolve_backends" => backends::op_resolve_backends(payload),
        "tc_force_backend" => backends::op_force_backend(payload),
        "tc_hf_resolve_repo" => backends::op_hf_resolve_repo(payload),
        "tc_anthropic_count_url" => backends::op_anthropic_count_url(payload),
        "tc_anthropic_count_body" => backends::op_anthropic_count_body(payload),
        "tc_gemini_count_url" => backends::op_gemini_count_url(payload),
        "tc_gemini_count_body" => backends::op_gemini_count_body(payload),
        "tc_text_cache_lookup_exact" => {
            cache::op_text_cache_lookup_exact(&mut state.text_cache, payload)
        }
        "tc_text_cache_put_exact" => cache::op_text_cache_put_exact(&mut state.text_cache, payload),
        "tc_text_cache_lookup_heuristic" => {
            cache::op_text_cache_lookup_heuristic(&mut state.text_cache, payload)
        }
        "tc_text_cache_put_heuristic" => {
            cache::op_text_cache_put_heuristic(&mut state.text_cache, payload)
        }
        "tc_text_cache_batch_lookup" => {
            cache::op_text_cache_batch_lookup(&mut state.text_cache, payload)
        }
        "tc_text_cache_batch_put" => cache::op_text_cache_batch_put(&mut state.text_cache, payload),
        "tc_text_cache_keys" => cache::op_text_cache_keys(&state.text_cache),
        "tc_text_cache_snapshot" => cache::op_text_cache_snapshot(&state.text_cache, payload),
        "tc_text_cache_reset" => cache::op_text_cache_reset(&mut state.text_cache),
        "tc_usage_record" => usage_and_serving::op_usage_record(&mut state.usage_cache, payload),
        "tc_usage_get" => usage_and_serving::op_usage_get(&mut state.usage_cache, payload),
        "tc_usage_invalidate" => {
            usage_and_serving::op_usage_invalidate(&mut state.usage_cache, payload)
        }
        "tc_usage_clear" => usage_and_serving::op_usage_clear(&mut state.usage_cache),
        "tc_usage_snapshot" => usage_and_serving::op_usage_snapshot(&state.usage_cache, payload),
        "tc_usage_reset" => usage_and_serving::op_usage_reset(&mut state.usage_cache),
        "tc_measure_request" => {
            usage_and_serving::op_measure_request(&mut state.usage_cache, payload)
        }
        "tc_measure_body" => usage_and_serving::op_measure_body(payload),
        _ => Err(RpcError::value_error(format!(
            "unknown token_counter op: {op}"
        ))),
    }
}
