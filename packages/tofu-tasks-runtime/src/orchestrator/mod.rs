//! Pure-Rust orchestrator domain engine (`lib/tasks_pkg/orchestrator/`).

pub mod finalize_assembly;
pub mod finalize_plan;
pub mod leaves;
pub mod loop_and_inbox;
pub mod loop_breaker;
pub mod programmatic;
pub mod resume_state;
pub mod round_leaves;

use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};

use crate::rpc::RpcError;

pub fn dispatch(op: &str, payload: &Value) -> Result<Value, RpcError> {
    match op {
        // ── loop_breaker.rs ──
        "orchestrator.loop_guard_state" => Ok(Value::Object(loop_breaker::normalize_guard_state(
            payload.get("state"),
        ))),
        "orchestrator.loop_reset" => Ok(loop_breaker::reset_guard(payload.get("state"))),
        "orchestrator.loop_round_digest" => {
            let rows = payload
                .get("rows")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(Value::String(loop_breaker::round_loop_digest(rows)))
        }
        "orchestrator.loop_shell_is_observation" => {
            let cmd = payload.get("command").and_then(Value::as_str).unwrap_or("");
            Ok(Value::Bool(loop_breaker::shell_command_is_observation(cmd)))
        }
        "orchestrator.loop_shell_exit_code" => {
            let empty = Map::new();
            let row = payload
                .get("row")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            Ok(loop_breaker::shell_exit_code(row)
                .map(|c| json!(c))
                .unwrap_or(Value::Null))
        }
        "orchestrator.loop_failure_fingerprint" => {
            let empty = Map::new();
            let row = payload
                .get("row")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            Ok(Value::String(loop_breaker::failure_fingerprint(row)))
        }
        "orchestrator.loop_round_action_kind" => {
            let rows = payload
                .get("rows")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let write_tools: HashSet<&str> = payload
                .get("write_tools")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let shell_args: HashMap<String, String> = payload
                .get("shell_command_args")
                .and_then(Value::as_object)
                .map(|m| {
                    m.iter()
                        .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
                        .collect()
                })
                .unwrap_or_default();
            Ok(Value::String(
                loop_breaker::round_action_kind(rows, &write_tools, &shell_args).into(),
            ))
        }
        "orchestrator.loop_classify_rows" => {
            let rows = payload
                .get("rows")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let write_tools: HashSet<&str> = payload
                .get("write_tools")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let readonly_tools: HashSet<&str> = payload
                .get("readonly_tools")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let shell_args: HashMap<String, String> = payload
                .get("shell_command_args")
                .and_then(Value::as_object)
                .map(|m| {
                    m.iter()
                        .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
                        .collect()
                })
                .unwrap_or_default();
            Ok(json!(loop_breaker::classify_round_rows(
                rows,
                &write_tools,
                &readonly_tools,
                &shell_args
            )))
        }
        "orchestrator.loop_live_read_coverage" => {
            let state = loop_breaker::normalize_guard_state(payload.get("state"));
            Ok(json!(loop_breaker::live_read_coverage(&state)))
        }
        "orchestrator.loop_live_evidence_ids" => {
            let state = loop_breaker::normalize_guard_state(payload.get("state"));
            Ok(json!(loop_breaker::live_evidence_ids(&state)))
        }
        "orchestrator.loop_visible_action_tools" => {
            let cat = payload
                .get("catalog")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(json!(loop_breaker::visible_action_tools(cat)))
        }
        "orchestrator.loop_nudge_text" => {
            let actions: Vec<String> = payload
                .get("visible_action_tools")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let reason = payload.get("reason").and_then(Value::as_str).unwrap_or("");
            Ok(Value::String(loop_breaker::nudge_text(&actions, reason)))
        }
        "orchestrator.loop_update_stagnation" => {
            let mut state = loop_breaker::normalize_guard_state(payload.get("state"));
            let rows = payload
                .get("rows")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let write_tools: HashSet<&str> = payload
                .get("write_tools")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let readonly_tools: HashSet<&str> = payload
                .get("readonly_tools")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let shell_args: HashMap<String, String> = payload
                .get("shell_command_args")
                .and_then(Value::as_object)
                .map(|m| {
                    m.iter()
                        .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
                        .collect()
                })
                .unwrap_or_default();
            let empty_t = Map::new();
            let t = payload
                .get("thresholds")
                .and_then(Value::as_object)
                .unwrap_or(&empty_t);
            let prev_vis = payload
                .get("previous_round_visible")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let verdict = loop_breaker::update_stagnation_detectors(
                &mut state,
                rows,
                &write_tools,
                &readonly_tools,
                &shell_args,
                t.get("fail_nudge").and_then(Value::as_i64).unwrap_or(4),
                t.get("fail_grace").and_then(Value::as_i64).unwrap_or(2),
                t.get("poll_nudge").and_then(Value::as_i64).unwrap_or(4),
                t.get("poll_grace").and_then(Value::as_i64).unwrap_or(2),
                prev_vis,
            );
            Ok(json!({
                "state": Value::Object(state),
                "verdict": verdict.map(|(d, a)| json!([d, a])).unwrap_or(Value::Null),
            }))
        }
        "orchestrator.loop_evaluate_round" => Ok(loop_breaker::evaluate_round(payload)),

        // ── resume_state.rs ──
        "orchestrator.validate_todo_state" => resume_state::validate_todo_state(payload),
        "orchestrator.validate_resume_fields" => resume_state::validate_resume_fields(payload),
        "orchestrator.resume_view_holds_turn_block" => Ok(Value::Bool(
            resume_state::resume_view_holds_turn_block(payload),
        )),
        "orchestrator.plan_apply_resume_state" => {
            Ok(resume_state::plan_apply_resume_state(payload))
        }
        "orchestrator.format_interrupted_effect_note" => {
            Ok(resume_state::format_interrupted_effect_note(payload))
        }

        // ── programmatic.rs ──
        "orchestrator.program_canonicalize_ids" => Ok(programmatic::canonicalize_ids(payload)),
        "orchestrator.program_reject_call" => Ok(programmatic::reject_programmatic_call(payload)),
        "orchestrator.program_admit_continuation" => {
            Ok(programmatic::admit_program_continuation(payload))
        }
        "orchestrator.program_next_round_num" => {
            let rounds = payload
                .get("rounds")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(json!(programmatic::next_program_round_num(rounds)))
        }
        "orchestrator.program_project_run" => programmatic::program_project_run(payload),
        "orchestrator.program_reconcile_items" => programmatic::program_reconcile_items(payload),
        "orchestrator.program_settle_call" => Ok(programmatic::program_settle_call(payload)),

        // ── finalize_assembly.rs ──
        "orchestrator.check_suspicious_completion" => {
            Ok(finalize_assembly::check_suspicious_completion(payload))
        }
        "orchestrator.recover_accumulated_narration" => {
            Ok(finalize_assembly::recover_accumulated_narration(payload))
        }
        "orchestrator.opened_page_url" => {
            let v = payload.get("value").and_then(Value::as_str).unwrap_or("");
            Ok(Value::String(finalize_assembly::opened_page_url(v)))
        }
        "orchestrator.opened_page_urls" => {
            let rounds = payload
                .get("tool_rounds")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(json!(finalize_assembly::opened_page_urls(rounds)))
        }
        "orchestrator.append_sources_footer" => {
            Ok(finalize_assembly::append_sources_footer(payload))
        }
        "orchestrator.classify_dangling_tool_rounds" => {
            Ok(finalize_assembly::classify_dangling_tool_rounds(payload))
        }
        "orchestrator.settle_post_loop_finish_reason" => Ok(
            finalize_assembly::settle_post_loop_finish_reason_plan(payload),
        ),
        "orchestrator.project_dispatch_file_tools" => {
            Ok(finalize_assembly::project_dispatch_file_tools(payload))
        }
        "orchestrator.filter_dispatch_grant_tools" => {
            Ok(finalize_assembly::filter_dispatch_grant_tools(payload))
        }

        // ── leaves.rs ──
        "orchestrator.last_authoring_model" => {
            let ar = payload
                .get("api_rounds")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(Value::String(leaves::last_authoring_model(ar)))
        }
        "orchestrator.fallback_rounds" => {
            let ar = payload
                .get("api_rounds")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(Value::Object(leaves::fallback_rounds(ar)))
        }
        "orchestrator.model_fallback_receipt" => {
            let ar = payload
                .get("api_rounds")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let model = payload
                .get("accepted_model")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(leaves::model_fallback_receipt(ar, model))
        }
        "orchestrator.plan_sanitize_tool_call_args" => {
            Ok(leaves::plan_sanitize_tool_call_args(payload))
        }
        "orchestrator.eval_tool_timeout_breaker" => Ok(leaves::eval_tool_timeout_breaker(payload)),
        "orchestrator.build_done_event_projection" => {
            Ok(leaves::build_done_event_projection(payload))
        }
        "orchestrator.project_execution_facts" => Ok(leaves::project_execution_facts(payload)),
        "orchestrator.apply_tool_orchestration_decision" => {
            Ok(leaves::apply_tool_orchestration_decision(payload))
        }
        "orchestrator.extract_codex_cache_break" => Ok(leaves::extract_codex_cache_break(payload)),
        "orchestrator.validate_cache_fact_candidate" => {
            Ok(json!(leaves::validate_cache_fact_candidate(payload)?))
        }

        // ── finalize_plan.rs ──
        "orchestrator.plan_auto_retry_turn"
        | "orchestrator.plan_terminal_tool_rejection"
        | "orchestrator.format_terminal_runtime_stats"
        | "orchestrator.plan_tool_round_phase"
        | "orchestrator.plan_steer_salvage"
        | "orchestrator.plan_finalize_predicates"
        | "orchestrator.disabled_tools_task_patch"
        | "orchestrator.apply_assembled_tool_policy_plan"
        | "orchestrator.prepare_initial_tool_surface_plan"
        | "orchestrator.plan_root_mcp_refresh"
        | "orchestrator.collect_root_mcp_tool_names"
        | "orchestrator.classify_task_fatal"
        | "orchestrator.plan_base_exception_envelope" => {
            finalize_plan::dispatch_finalize_plan(op, payload)
        }

        // ── loop_and_inbox.rs ──
        "orchestrator.plan_round_directive"
        | "orchestrator.extract_tool_round_results_and_attribution"
        | "orchestrator.plan_open_round_predicates"
        | "orchestrator.loop_plan_clean_finish"
        | "orchestrator.plan_inbox_injection"
        | "orchestrator.plan_deferred_inbox_flush" => {
            loop_and_inbox::dispatch_loop_and_inbox(op, payload)
        }

        // ── round_leaves.rs ──
        "orchestrator.extract_tool_wire_baseline_inputs"
        | "orchestrator.plan_round_cache_stamps"
        | "orchestrator.plan_startup_project_roots"
        | "orchestrator.plan_external_edit_event"
        | "orchestrator.build_round_request_metadata"
        | "orchestrator.format_completion_summary"
        | "orchestrator.plan_memory_prefetch"
        | "orchestrator.plan_single_turn_lifecycle"
        | "orchestrator.plan_context_inject"
        | "orchestrator.plan_llm_round_settlement"
        | "orchestrator.plan_tool_call_prelude"
        | "orchestrator.plan_round_hygiene_and_stream" => {
            round_leaves::dispatch_round_leaves(op, payload)
        }

        _ => Err(RpcError::unknown_op(op)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_observation_classifier_distinguishes_safe_vs_mutating() {
        assert!(loop_breaker::shell_command_is_observation(
            "ls -la | head -n 20"
        ));
        assert!(loop_breaker::shell_command_is_observation(
            "git -C /tmp status && true"
        ));
        assert!(!loop_breaker::shell_command_is_observation(
            "echo hi > out.txt"
        ));
        assert!(!loop_breaker::shell_command_is_observation(
            "find . -delete"
        ));
        assert!(!loop_breaker::shell_command_is_observation(
            "git commit -m x"
        ));
        assert!(!loop_breaker::shell_command_is_observation("pytest tests/"));
        assert!(!loop_breaker::shell_command_is_observation("cat $(echo x)"));
    }

    #[test]
    fn sources_footer_escapes_markdown_and_dedups() {
        let res = finalize_assembly::append_sources_footer(&json!({
            "content": "Summary without link.",
            "aborted": false,
            "tool_rounds": [
                {
                    "toolName": "fetch_url",
                    "status": "done",
                    "results": [
                        { "fetched": true, "url": "https://example.com/a(1)#frag" },
                        { "fetched": true, "url": "https://example.com/a(1)#other" }
                    ]
                }
            ]
        }));
        assert_eq!(res["appended"], true);
        assert_eq!(res["count"], 1);
        assert!(res["content"]
            .as_str()
            .unwrap()
            .contains("https://example.com/a%281%29"));
    }

    #[test]
    fn fallback_receipt_summarizes_non_primary_rounds() {
        let rcpt = leaves::model_fallback_receipt(
            &[
                json!({"round": 1, "model": "claude-sonnet", "responseAuthoring": true}),
                json!({"round": 2, "model": "gpt-4o", "responseAuthoring": true}),
                json!({"round": 3, "model": "claude-sonnet", "tag": "REFUSED", "responseAuthoring": false}),
            ],
            "claude-sonnet",
        );
        assert_eq!(rcpt["fallbackRounds"], json!([2]));
        assert!(rcpt["notice"]
            .as_str()
            .unwrap()
            .contains("later rounds retried the primary"));
    }

    #[test]
    fn evaluate_round_accepts_raw_task_slices_and_env() {
        let out = dispatch(
            "orchestrator.loop_evaluate_round",
            &json!({
                "state": null,
                "round_num": 1,
                "tool_rounds": [
                    { "llmRound": 0, "roundNum": 1, "toolName": "read_files", "status": "done", "toolContent": "old" },
                    { "llmRound": 1, "roundNum": 2, "toolName": "run_command", "toolArgs": {"command": "true"}, "status": "done", "toolContent": "", "toolCallId": "c2" },
                    { "llmRound": 1, "roundNum": 3, "toolName": "run_command", "status": "aborted", "_providerAttemptDiscarded": true }
                ],
                "messages": [
                    { "role": "tool", "tool_call_id": "c2", "content": "" }
                ],
                "tool_catalog": [
                    { "function": { "name": "edit_file" } },
                    { "function": { "name": "read_files" } }
                ],
                "env": { "TOFU_LOOP_EXTENDED": "1", "TOFU_LOOP_EXACT_REMIND": "2" },
                "write_tools": ["edit_file"],
                "readonly_tools": ["read_files"]
            }),
        )
        .unwrap();
        assert_eq!(out["visible_action_tools"], json!(["edit_file"]));
        assert_eq!(out["stop"], false);
        assert_eq!(out["actions"][0]["kind"], "semantic_nudge");
        assert_eq!(out["actions"][0]["reason"], "explicit_noop");
    }

    #[test]
    fn dispatch_routes_all_new_orchestrator_ops() {
        let patch = dispatch("orchestrator.disabled_tools_task_patch", &json!({})).unwrap();
        assert_eq!(patch["pop_keys"].as_array().unwrap().len(), 5);
        assert_eq!(patch["set_fields"].as_object().unwrap().len(), 24);

        let phase = dispatch(
            "orchestrator.plan_tool_round_phase",
            &json!({ "round_num": 1, "tool_names": ["read_files", "read_files", "write_file"] }),
        )
        .unwrap();
        assert_eq!(phase["roundNum"], 2);
        assert_eq!(
            phase["toolContextTools"],
            json!(["read_files", "write_file"])
        );
        assert!(phase["detail"].as_str().unwrap().contains("(round 2)"));

        let err = dispatch(
            "orchestrator.plan_startup_project_roots",
            &json!({ "phase_stage": "nonexistent" }),
        )
        .unwrap_err();
        assert_eq!(err.error_type, "KeyError");
    }
}
