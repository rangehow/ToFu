//! Pure-Rust translation domain module (`packages/tofu-knowledge-studio/src/translate`).

pub mod commit;
pub mod completed_cache;
pub mod dedup;
pub mod display_texts;
pub mod engine_candidate;
pub mod engine_core;
pub mod engine_quality;
pub mod engine_split;
pub mod errors;
pub mod execution;
pub mod incremental;
pub mod model_gate;
pub mod notranslate;
pub mod operation_buffer;
pub mod pptx;
pub mod prompt;
pub mod segments;
pub mod skip_policy;
pub mod status;
pub mod terminal;
pub mod text_ratios;
pub mod worker;

use crate::error::{StudioError, StudioResult};
use serde_json::Value;

#[derive(Default)]
pub struct TranslateState {
    pub completed_caches: completed_cache::CompletedCacheRegistry,
    pub op_buffers: operation_buffer::OpBufferRegistry,
}

pub const OPS: &[&str] = &[
    // status
    "translate_format_status_message",
    // prompt
    "translate_build_prompt",
    "translate_wrap_for_translation",
    "translate_strip_notranslate_tags",
    // errors
    "translate_format_error_message",
    // notranslate
    "translate_extract_notranslate_blocks",
    "translate_has_translatable_text",
    "translate_reattach_notranslate_blocks_partial",
    "translate_reattach_notranslate_blocks",
    // dedup
    "translate_dedup_repetition_loop",
    "translate_dedup_inline_loop",
    // skip_policy
    "translate_identity_invariant_reason",
    "translate_skip_policy_check",
    // display_texts
    "translate_display_texts_dedup",
    "translate_display_texts_build_plan",
    "translate_display_texts_assemble",
    // execution
    "translate_execution_job_id",
    "translate_execution_start_failed_spec",
    // model_gate
    "translate_model_gate_snapshot",
    // pptx
    "translate_pptx_output_plan",
    "translate_pptx_progress_payload",
    "translate_pptx_result_payload",
    // completed_cache
    "translate_completed_cache_new",
    "translate_completed_cache_drop",
    "translate_completed_cache_validate_field",
    "translate_completed_cache_put_pair",
    "translate_completed_cache_set",
    "translate_completed_cache_set_stored_bytes",
    "translate_completed_cache_get_range",
    "translate_completed_cache_delete",
    "translate_completed_cache_clear_field",
    "translate_completed_cache_clear",
    "translate_completed_cache_commit_reclaim",
    "translate_completed_cache_contains",
    "translate_completed_cache_len",
    "translate_completed_cache_keys",
    "translate_completed_cache_snapshot",
    "translate_completed_cache_freeze",
    "translate_completed_cache_drop_frozen",
    "translate_completed_cache_frozen_get_range",
    "translate_completed_cache_frozen_contains",
    "translate_completed_cache_frozen_len",
    "translate_completed_cache_frozen_keys",
    "translate_completed_cache_frozen_clear",
    // operation_buffer
    "translate_op_buffer_segment_kind",
    "translate_op_buffer_new",
    "translate_op_buffer_drop",
    "translate_op_buffer_set_stored_bytes",
    "translate_op_buffer_put_segment",
    "translate_op_buffer_put_terminal",
    "translate_op_buffer_begin_get",
    "translate_op_buffer_finish_get_segment",
    "translate_op_buffer_commit_truncate",
    "translate_op_buffer_commit_reclaim",
    "translate_op_buffer_close",
    "translate_op_buffer_retired_for_idle",
    "translate_op_buffer_snapshot",
    // engine_split
    "translate_ends_in_open_link",
    "translate_ends_midsentence",
    // engine_quality
    "translate_strip_model_thinking",
    "translate_targets_chinese",
    "translate_truncation_verdict",
    "translate_noop_verdict",
    "translate_flip_verdict",
    "translate_overgeneration_verdict",
    "translate_source_identifiers",
    "translate_identifier_verdict",
    "translate_candidate_verdict",
    // engine_candidate
    "translate_normalize_candidate_content",
    "translate_assess_candidate",
    // engine_core
    "translate_chunk_attempt_limits",
    "translate_budget_timeouts",
    "translate_build_trace",
    "translate_engine_fast_path_result",
    "translate_engine_cached_refusal_plan",
    "translate_engine_pre_attempt_plan",
    "translate_classify_dispatch_error",
    "translate_engine_unaccepted_plan",
    "translate_engine_finalize_accepted",
    // commit
    "translate_commit_stamp_segments",
    "translate_commit_merge",
    "translate_commit_plan_failure",
    "translate_commit_plan_complete",
    "translate_commit_plan_input_verdict",
    "translate_commit_verdict_predicates",
    "translate_commit_retry_plan",
    // terminal
    "translate_terminal_visible_candidates",
    "translate_terminal_classify_visible_turn",
    "translate_terminal_settled_candidates",
    "translate_terminal_classify_settled_turn",
    "translate_terminal_filter_boot_rows",
    "translate_terminal_classify_sweep_turn",
    "translate_terminal_active_whole_turn_keys",
    "translate_terminal_build_payloads",
    // segments
    "translate_segment_enrichment_deadline",
    "translate_segment_pass_budget_admits",
    "translate_segment_prepare_item",
    "translate_segment_batch_would_overflow",
    "translate_segment_batch_pack",
    "translate_segment_batch_unpack",
    "translate_segment_collect_sources",
    // worker
    "translate_worker_validate_binding",
    "translate_worker_frame_identity",
    "translate_worker_prepare_text",
    "translate_worker_progress_plan",
    "translate_worker_finalize_translation",
    "translate_worker_classify_error",
    "translate_worker_commit_retry_delay",
    // incremental
    "translate_incremental_preview_deadline",
    "translate_incremental_check_admission",
    "translate_incremental_parse_thinking_key",
    "translate_incremental_preview_paused",
    "translate_incremental_on_contention",
    "translate_incremental_on_failure",
    "translate_incremental_on_success",
    "translate_incremental_defer_plan",
    "translate_incremental_prepare_translate",
    "translate_incremental_finalize_translate",
    "translate_incremental_push_payload",
    "translate_incremental_rehydrate_filter",
];

pub fn dispatch(state: &mut TranslateState, op: &str, payload: &Value) -> StudioResult<Value> {
    match op {
        // status
        "translate_format_status_message" => status::op_format_status_message(payload),
        // prompt
        "translate_build_prompt" => prompt::op_build_prompt(payload),
        "translate_wrap_for_translation" => prompt::op_wrap_for_translation(payload),
        "translate_strip_notranslate_tags" => prompt::op_strip_notranslate_tags(payload),
        // errors
        "translate_format_error_message" => errors::op_format_error_message(payload),
        // notranslate
        "translate_extract_notranslate_blocks" => {
            notranslate::op_extract_notranslate_blocks(payload)
        }
        "translate_has_translatable_text" => notranslate::op_has_translatable_text(payload),
        "translate_reattach_notranslate_blocks_partial" => {
            notranslate::op_reattach_notranslate_blocks_partial(payload)
        }
        "translate_reattach_notranslate_blocks" => {
            notranslate::op_reattach_notranslate_blocks(payload)
        }
        // dedup
        "translate_dedup_repetition_loop" => dedup::op_dedup_repetition_loop(payload),
        "translate_dedup_inline_loop" => dedup::op_dedup_inline_loop(payload),
        // skip_policy
        "translate_identity_invariant_reason" => skip_policy::op_identity_invariant_reason(payload),
        "translate_skip_policy_check" => skip_policy::op_skip_policy_check(payload),
        // display_texts
        "translate_display_texts_dedup" => display_texts::op_display_texts_dedup(payload),
        "translate_display_texts_build_plan" => display_texts::op_display_texts_build_plan(payload),
        "translate_display_texts_assemble" => display_texts::op_display_texts_assemble(payload),
        // execution
        "translate_execution_job_id" => execution::op_execution_job_id(payload),
        "translate_execution_start_failed_spec" => {
            execution::op_execution_start_failed_spec(payload)
        }
        // model_gate
        "translate_model_gate_snapshot" => model_gate::op_model_gate_snapshot(payload),
        // pptx
        "translate_pptx_output_plan" => pptx::op_pptx_output_plan(payload),
        "translate_pptx_progress_payload" => pptx::op_pptx_progress_payload(payload),
        "translate_pptx_result_payload" => pptx::op_pptx_result_payload(payload),
        // completed_cache
        "translate_completed_cache_new" => state.completed_caches.op_new(),
        "translate_completed_cache_drop" => state.completed_caches.op_drop(payload),
        "translate_completed_cache_validate_field" => {
            state.completed_caches.op_validate_field(payload)
        }
        "translate_completed_cache_put_pair" => state.completed_caches.op_put_pair(payload),
        "translate_completed_cache_set" => state.completed_caches.op_set(payload),
        "translate_completed_cache_set_stored_bytes" => {
            state.completed_caches.op_set_stored_bytes(payload)
        }
        "translate_completed_cache_get_range" => state.completed_caches.op_get_range(payload),
        "translate_completed_cache_delete" => state.completed_caches.op_delete(payload),
        "translate_completed_cache_clear_field" => state.completed_caches.op_clear_field(payload),
        "translate_completed_cache_clear" => state.completed_caches.op_clear(payload),
        "translate_completed_cache_commit_reclaim" => {
            state.completed_caches.op_commit_reclaim(payload)
        }
        "translate_completed_cache_contains" => state.completed_caches.op_contains(payload),
        "translate_completed_cache_len" => state.completed_caches.op_len(payload),
        "translate_completed_cache_keys" => state.completed_caches.op_keys(payload),
        "translate_completed_cache_snapshot" => state.completed_caches.op_snapshot(payload),
        "translate_completed_cache_freeze" => state.completed_caches.op_freeze(payload),
        "translate_completed_cache_drop_frozen" => state.completed_caches.op_drop_frozen(payload),
        "translate_completed_cache_frozen_get_range" => {
            state.completed_caches.op_frozen_get_range(payload)
        }
        "translate_completed_cache_frozen_contains" => {
            state.completed_caches.op_frozen_contains(payload)
        }
        "translate_completed_cache_frozen_len" => state.completed_caches.op_frozen_len(payload),
        "translate_completed_cache_frozen_keys" => state.completed_caches.op_frozen_keys(payload),
        "translate_completed_cache_frozen_clear" => state.completed_caches.op_frozen_clear(payload),
        // operation_buffer
        "translate_op_buffer_segment_kind" => state.op_buffers.op_segment_kind(payload),
        "translate_op_buffer_new" => state.op_buffers.op_new(),
        "translate_op_buffer_drop" => state.op_buffers.op_drop(payload),
        "translate_op_buffer_set_stored_bytes" => state.op_buffers.op_set_stored_bytes(payload),
        "translate_op_buffer_put_segment" => state.op_buffers.op_put_segment(payload),
        "translate_op_buffer_put_terminal" => state.op_buffers.op_put_terminal(payload),
        "translate_op_buffer_begin_get" => state.op_buffers.op_begin_get(payload),
        "translate_op_buffer_finish_get_segment" => state.op_buffers.op_finish_get_segment(payload),
        "translate_op_buffer_commit_truncate" => state.op_buffers.op_commit_truncate(payload),
        "translate_op_buffer_commit_reclaim" => state.op_buffers.op_commit_reclaim(payload),
        "translate_op_buffer_close" => state.op_buffers.op_close(payload),
        "translate_op_buffer_retired_for_idle" => state.op_buffers.op_retired_for_idle(payload),
        "translate_op_buffer_snapshot" => state.op_buffers.op_snapshot(payload),
        // engine_split
        "translate_ends_in_open_link" => engine_split::op_ends_in_open_link(payload),
        "translate_ends_midsentence" => engine_split::op_ends_midsentence(payload),
        // engine_quality
        "translate_strip_model_thinking" => engine_quality::op_strip_model_thinking(payload),
        "translate_targets_chinese" => engine_quality::op_targets_chinese(payload),
        "translate_truncation_verdict" => engine_quality::op_truncation_verdict(payload),
        "translate_noop_verdict" => engine_quality::op_noop_verdict(payload),
        "translate_flip_verdict" => engine_quality::op_flip_verdict(payload),
        "translate_overgeneration_verdict" => engine_quality::op_overgeneration_verdict(payload),
        "translate_source_identifiers" => engine_quality::op_source_identifiers(payload),
        "translate_identifier_verdict" => engine_quality::op_identifier_verdict(payload),
        "translate_candidate_verdict" => engine_quality::op_candidate_verdict(payload),
        // engine_candidate
        "translate_normalize_candidate_content" => {
            engine_candidate::op_normalize_candidate_content(payload)
        }
        "translate_assess_candidate" => engine_candidate::op_assess_candidate(payload),
        // engine_core
        "translate_chunk_attempt_limits" => engine_core::op_chunk_attempt_limits(payload),
        "translate_budget_timeouts" => engine_core::op_budget_timeouts(payload),
        "translate_build_trace" => engine_core::op_build_trace(payload),
        "translate_engine_fast_path_result" => engine_core::op_engine_fast_path_result(payload),
        "translate_engine_cached_refusal_plan" => {
            engine_core::op_engine_cached_refusal_plan(payload)
        }
        "translate_engine_pre_attempt_plan" => engine_core::op_engine_pre_attempt_plan(payload),
        "translate_classify_dispatch_error" => engine_core::op_classify_dispatch_error(payload),
        "translate_engine_unaccepted_plan" => engine_core::op_engine_unaccepted_plan(payload),
        "translate_engine_finalize_accepted" => engine_core::op_engine_finalize_accepted(payload),
        // commit
        "translate_commit_stamp_segments" => commit::op_commit_stamp_segments(payload),
        "translate_commit_merge" => commit::op_commit_merge(payload),
        "translate_commit_plan_failure" => commit::op_commit_plan_failure(payload),
        "translate_commit_plan_complete" => commit::op_commit_plan_complete(payload),
        "translate_commit_plan_input_verdict" => commit::op_commit_plan_input_verdict(payload),
        "translate_commit_verdict_predicates" => commit::op_commit_verdict_predicates(payload),
        "translate_commit_retry_plan" => commit::op_commit_retry_plan(payload),
        // terminal
        "translate_terminal_visible_candidates" => {
            terminal::op_terminal_visible_candidates(payload)
        }
        "translate_terminal_classify_visible_turn" => {
            terminal::op_terminal_classify_visible_turn(payload)
        }
        "translate_terminal_settled_candidates" => {
            terminal::op_terminal_settled_candidates(payload)
        }
        "translate_terminal_classify_settled_turn" => {
            terminal::op_terminal_classify_settled_turn(payload)
        }
        "translate_terminal_filter_boot_rows" => terminal::op_terminal_filter_boot_rows(payload),
        "translate_terminal_classify_sweep_turn" => {
            terminal::op_terminal_classify_sweep_turn(payload)
        }
        "translate_terminal_active_whole_turn_keys" => {
            terminal::op_terminal_active_whole_turn_keys(payload)
        }
        "translate_terminal_build_payloads" => terminal::op_terminal_build_payloads(payload),
        // segments
        "translate_segment_enrichment_deadline" => {
            segments::op_segment_enrichment_deadline(payload)
        }
        "translate_segment_pass_budget_admits" => segments::op_segment_pass_budget_admits(payload),
        "translate_segment_prepare_item" => segments::op_segment_prepare_item(payload),
        "translate_segment_batch_would_overflow" => {
            segments::op_segment_batch_would_overflow(payload)
        }
        "translate_segment_batch_pack" => segments::op_segment_batch_pack(payload),
        "translate_segment_batch_unpack" => segments::op_segment_batch_unpack(payload),
        "translate_segment_collect_sources" => segments::op_segment_collect_sources(payload),
        // worker
        "translate_worker_validate_binding" => worker::op_worker_validate_binding(payload),
        "translate_worker_frame_identity" => worker::op_worker_frame_identity(payload),
        "translate_worker_prepare_text" => worker::op_worker_prepare_text(payload),
        "translate_worker_progress_plan" => worker::op_worker_progress_plan(payload),
        "translate_worker_finalize_translation" => worker::op_worker_finalize_translation(payload),
        "translate_worker_classify_error" => worker::op_worker_classify_error(payload),
        "translate_worker_commit_retry_delay" => worker::op_worker_commit_retry_delay(payload),
        // incremental
        "translate_incremental_preview_deadline" => {
            incremental::op_incremental_preview_deadline(payload)
        }
        "translate_incremental_check_admission" => {
            incremental::op_incremental_check_admission(payload)
        }
        "translate_incremental_parse_thinking_key" => {
            incremental::op_incremental_parse_thinking_key(payload)
        }
        "translate_incremental_preview_paused" => {
            incremental::op_incremental_preview_paused(payload)
        }
        "translate_incremental_on_contention" => incremental::op_incremental_on_contention(payload),
        "translate_incremental_on_failure" => incremental::op_incremental_on_failure(payload),
        "translate_incremental_on_success" => incremental::op_incremental_on_success(payload),
        "translate_incremental_defer_plan" => incremental::op_incremental_defer_plan(payload),
        "translate_incremental_prepare_translate" => {
            incremental::op_incremental_prepare_translate(payload)
        }
        "translate_incremental_finalize_translate" => {
            incremental::op_incremental_finalize_translate(payload)
        }
        "translate_incremental_push_payload" => incremental::op_incremental_push_payload(payload),
        "translate_incremental_rehydrate_filter" => {
            incremental::op_incremental_rehydrate_filter(payload)
        }
        _ => Err(StudioError::value_error(format!(
            "unknown translate op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::HashSet;

    #[test]
    fn test_all_ops_unique_prefixed_and_dispatched() {
        let mut seen = HashSet::new();
        let mut state = TranslateState::default();
        for &op in OPS {
            assert!(op.starts_with("translate_"), "bad op prefix: {op}");
            assert!(seen.insert(op), "duplicate op: {op}");
            let res = dispatch(&mut state, op, &json!({}));
            if let Err(err) = res {
                assert!(
                    !err.message.starts_with("unknown translate op:"),
                    "op in OPS not dispatched: {op}"
                );
            }
        }
    }
}
