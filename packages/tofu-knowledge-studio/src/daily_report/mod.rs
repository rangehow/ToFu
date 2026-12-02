//! Pure-Rust daily report domain module.

pub mod calendar_overview;
pub mod conversations;
pub mod cost;
pub mod llm;
pub mod prompts;
pub mod request_quotes;
pub mod storage;
pub mod todos;
pub mod token_costs;

use crate::error::{StudioError, StudioResult};
use serde_json::Value;
use std::collections::HashMap;

#[derive(Default)]
pub struct DailyReportState {
    pub fold_sessions: HashMap<u64, cost::FoldSession>,
    pub next_fold_handle: u64,
}

pub const OPS: &[&str] = &[
    // prompts
    "daily_report_prompts_constants",
    // llm
    "daily_report_extract_json_result",
    "daily_report_pick_persona",
    // todos
    "daily_report_normalize_todo_text",
    "daily_report_fuzzy_todo_match",
    "daily_report_merge_manual_state",
    "daily_report_prev_date_iso",
    "daily_report_yesterday_carryover",
    "daily_report_today_inherited_todos",
    "daily_report_yesterday_todo_accountability",
    "daily_report_mark_yesterday_todos_done",
    "daily_report_close_yesterday_remaining_todos",
    // storage
    "daily_report_validate_report_date",
    "daily_report_is_report_date",
    "daily_report_normalize_report",
    "daily_report_redact_key_shapes",
    "daily_report_prepare_payload",
    // conversations
    "daily_report_safe_int_ts",
    "daily_report_collect_transcript_turns",
    "daily_report_render_transcript_turns",
    "daily_report_summarize_messages_for_day",
    "daily_report_build_empty_analysis",
    "daily_report_build_analysis_prompt",
    "daily_report_extract_stream_hints",
    "daily_report_postprocess_analysis",
    // token_costs
    "daily_report_token_costs_add_population",
    "daily_report_token_costs_reprice_plan",
    "daily_report_token_costs_finish",
    // cost
    "daily_report_qwen_cny",
    "daily_report_usage_rows_from_projections",
    "daily_report_cost_timestamps_for_messages",
    "daily_report_should_pin_day",
    "daily_report_parse_cached_day_costs",
    "daily_report_plan_monthly_past_days",
    "daily_report_merge_monthly_costs",
    "daily_report_fold_costs_prepare",
    "daily_report_fold_costs_finish",
    "daily_report_fold_costs_drop",
    // calendar_overview
    "daily_report_scan_report_days",
    "daily_report_project_cost_days",
];

pub fn dispatch(state: &mut DailyReportState, op: &str, payload: &Value) -> StudioResult<Value> {
    match op {
        // prompts
        "daily_report_prompts_constants" => Ok(prompts::constants_value()),
        // llm
        "daily_report_extract_json_result" => llm::op_extract_json_result(payload),
        "daily_report_pick_persona" => llm::op_pick_persona(payload),
        // todos
        "daily_report_normalize_todo_text" => todos::op_normalize_todo_text(payload),
        "daily_report_fuzzy_todo_match" => todos::op_fuzzy_todo_match(payload),
        "daily_report_merge_manual_state" => todos::op_merge_manual_state(payload),
        "daily_report_prev_date_iso" => todos::op_prev_date_iso(payload),
        "daily_report_yesterday_carryover" => todos::op_yesterday_carryover(payload),
        "daily_report_today_inherited_todos" => todos::op_today_inherited_todos(payload),
        "daily_report_yesterday_todo_accountability" => {
            todos::op_yesterday_todo_accountability(payload)
        }
        "daily_report_mark_yesterday_todos_done" => todos::op_mark_yesterday_todos_done(payload),
        "daily_report_close_yesterday_remaining_todos" => {
            todos::op_close_yesterday_remaining_todos(payload)
        }
        // storage
        "daily_report_validate_report_date" => storage::op_validate_report_date(payload),
        "daily_report_is_report_date" => storage::op_is_report_date(payload),
        "daily_report_normalize_report" => storage::op_normalize_report(payload),
        "daily_report_redact_key_shapes" => storage::op_redact_key_shapes(payload),
        "daily_report_prepare_payload" => storage::op_prepare_payload(payload),
        // conversations
        "daily_report_safe_int_ts" => conversations::op_safe_int_ts(payload),
        "daily_report_collect_transcript_turns" => {
            conversations::op_collect_transcript_turns(payload)
        }
        "daily_report_render_transcript_turns" => {
            conversations::op_render_transcript_turns(payload)
        }
        "daily_report_summarize_messages_for_day" => {
            conversations::op_summarize_messages_for_day(payload)
        }
        "daily_report_build_empty_analysis" => conversations::op_build_empty_analysis(payload),
        "daily_report_build_analysis_prompt" => conversations::op_build_analysis_prompt(payload),
        "daily_report_extract_stream_hints" => conversations::op_extract_stream_hints(payload),
        "daily_report_postprocess_analysis" => conversations::op_postprocess_analysis(payload),
        // token_costs
        "daily_report_token_costs_add_population" => {
            token_costs::op_token_costs_add_population(payload)
        }
        "daily_report_token_costs_reprice_plan" => {
            token_costs::op_token_costs_reprice_plan(payload)
        }
        "daily_report_token_costs_finish" => token_costs::op_token_costs_finish(payload),
        // cost
        "daily_report_qwen_cny" => cost::op_qwen_cny(payload),
        "daily_report_usage_rows_from_projections" => cost::op_usage_rows_from_projections(payload),
        "daily_report_cost_timestamps_for_messages" => {
            cost::op_cost_timestamps_for_messages(payload)
        }
        "daily_report_should_pin_day" => cost::op_should_pin_day(payload),
        "daily_report_parse_cached_day_costs" => cost::op_parse_cached_day_costs(payload),
        "daily_report_plan_monthly_past_days" => cost::op_plan_monthly_past_days(payload),
        "daily_report_merge_monthly_costs" => cost::op_merge_monthly_costs(payload),
        "daily_report_fold_costs_prepare" => cost::op_fold_costs_prepare(
            &mut state.fold_sessions,
            &mut state.next_fold_handle,
            payload,
        ),
        "daily_report_fold_costs_finish" => {
            cost::op_fold_costs_finish(&mut state.fold_sessions, payload)
        }
        "daily_report_fold_costs_drop" => {
            cost::op_fold_costs_drop(&mut state.fold_sessions, payload)
        }
        // calendar_overview
        "daily_report_scan_report_days" => calendar_overview::op_scan_report_days(payload),
        "daily_report_project_cost_days" => calendar_overview::op_project_cost_days(payload),
        _ => Err(StudioError::value_error(format!(
            "unknown daily_report op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_all_ops_prefixed_and_dispatched() {
        let mut state = DailyReportState::default();
        assert_eq!(OPS.len(), 40);
        for &op in OPS {
            assert!(op.starts_with("daily_report_"), "bad op prefix: {op}");
            // Verify dispatch recognizes every registered op (never returns "unknown daily_report op").
            if let Err(err) = dispatch(&mut state, op, &json!({})) {
                assert!(
                    !err.message.starts_with("unknown daily_report op:"),
                    "op listed in OPS but not dispatched: {op}"
                );
            }
        }
    }
}
