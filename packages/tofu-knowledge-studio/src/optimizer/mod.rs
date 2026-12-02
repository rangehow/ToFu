//! Pure-Rust optimizer domain module (Wave 12C cutover).

pub mod actions;
pub mod applier;
pub mod audit;
pub mod cache;
pub mod common;
pub mod domains;
pub mod issues;
pub mod logs;
pub mod metrics;
pub mod model;
pub mod orchestrator;
pub mod proposer;
pub mod signals;
pub mod storage;

use crate::error::{StudioError, StudioResult};
use serde_json::Value;

#[derive(Default)]
pub struct OptimizerState;

pub const OPS: &[&str] = &[
    "optimizer_tail_lines",
    "optimizer_parse_app_log_ts",
    "optimizer_collect_app_log_signals",
    "optimizer_entry_matches_owner",
    "optimizer_parse_audit_line",
    "optimizer_audit_ts_aware",
    "optimizer_scan_audit_log",
    "optimizer_classify_error_signature",
    "optimizer_scan_error_log",
    "optimizer_merge_recurring_issues",
    "optimizer_collect_cache_read_share_divergence",
    "optimizer_domain_of",
    "optimizer_collect_daily_report_snippets",
    "optimizer_count_irrelevant_dropped_for_domain",
    "optimizer_summarize_block_search_log_metrics",
    "optimizer_compute_post_apply_metrics",
    "optimizer_analyze_scheduler_signals",
    "optimizer_analyze_cost_outliers",
    "optimizer_aggregate_conversation_tools",
    "optimizer_count_tool_errors",
    "optimizer_finalize_evidence_bundle",
    "optimizer_redact",
    "optimizer_serialise_prior_actions",
    "optimizer_build_user_prompt",
    "optimizer_validate_proposal",
    "optimizer_validate_proposals_batch",
    "optimizer_block_domain_mutate_apply",
    "optimizer_block_domain_mutate_revert",
    "optimizer_applier_gate_decision",
    "optimizer_applier_plan_expired_reverts",
    "optimizer_finalize_run_summary",
    "optimizer_storage_prepare",
];

pub fn dispatch(_state: &mut OptimizerState, op: &str, payload: &Value) -> StudioResult<Value> {
    match op {
        "optimizer_tail_lines" => logs::op_tail_lines(payload),
        "optimizer_parse_app_log_ts" => logs::op_parse_app_log_ts(payload),
        "optimizer_collect_app_log_signals" => logs::op_collect_app_log_signals(payload),
        "optimizer_entry_matches_owner" => audit::op_entry_matches_owner(payload),
        "optimizer_parse_audit_line" => audit::op_parse_audit_line(payload),
        "optimizer_audit_ts_aware" => audit::op_audit_ts_aware(payload),
        "optimizer_scan_audit_log" => audit::op_scan_audit_log(payload),
        "optimizer_classify_error_signature" => issues::op_classify_error_signature(payload),
        "optimizer_scan_error_log" => issues::op_scan_error_log(payload),
        "optimizer_merge_recurring_issues" => issues::op_merge_recurring_issues(payload),
        "optimizer_collect_cache_read_share_divergence" => {
            cache::op_collect_cache_read_share_divergence(payload)
        }
        "optimizer_domain_of" => domains::op_domain_of(payload),
        "optimizer_collect_daily_report_snippets" => {
            domains::op_collect_daily_report_snippets(payload)
        }
        "optimizer_count_irrelevant_dropped_for_domain" => {
            domains::op_count_irrelevant_dropped_for_domain(payload)
        }
        "optimizer_summarize_block_search_log_metrics" => {
            metrics::op_summarize_block_search_log_metrics(payload)
        }
        "optimizer_compute_post_apply_metrics" => metrics::op_compute_post_apply_metrics(payload),
        "optimizer_analyze_scheduler_signals" => signals::op_analyze_scheduler_signals(payload),
        "optimizer_analyze_cost_outliers" => signals::op_analyze_cost_outliers(payload),
        "optimizer_aggregate_conversation_tools" => {
            signals::op_aggregate_conversation_tools(payload)
        }
        "optimizer_count_tool_errors" => signals::op_count_tool_errors(payload),
        "optimizer_finalize_evidence_bundle" => model::op_finalize_evidence_bundle(payload),
        "optimizer_redact" => proposer::op_redact(payload),
        "optimizer_serialise_prior_actions" => proposer::op_serialise_prior_actions(payload),
        "optimizer_build_user_prompt" => proposer::op_build_user_prompt(payload),
        "optimizer_validate_proposal" => proposer::op_validate_proposal(payload),
        "optimizer_validate_proposals_batch" => proposer::op_validate_proposals_batch(payload),
        "optimizer_block_domain_mutate_apply" => actions::op_block_domain_mutate_apply(payload),
        "optimizer_block_domain_mutate_revert" => actions::op_block_domain_mutate_revert(payload),
        "optimizer_applier_gate_decision" => applier::op_applier_gate_decision(payload),
        "optimizer_applier_plan_expired_reverts" => {
            applier::op_applier_plan_expired_reverts(payload)
        }
        "optimizer_finalize_run_summary" => orchestrator::op_finalize_run_summary(payload),
        "optimizer_storage_prepare" => storage::op_storage_prepare(payload),
        _ => Err(StudioError::value_error(format!(
            "unknown optimizer op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_ops_all_prefixed_and_dispatched() {
        let mut state = OptimizerState;
        for &op in OPS {
            assert!(op.starts_with("optimizer_"), "op missing prefix: {op}");
            let res = dispatch(&mut state, op, &json!({}));
            if let Err(err) = res {
                assert!(
                    !err.message.starts_with("unknown optimizer op"),
                    "op not dispatched: {op}"
                );
            }
        }
        let unknown = dispatch(&mut state, "optimizer_nonexistent", &json!({})).unwrap_err();
        assert_eq!(unknown.error_type, "ValueError");
    }
}
