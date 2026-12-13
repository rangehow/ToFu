//! Behavioral specs for `lifecycle`, `chat_projection`, `usage_accounting`, and `runtime_state`
//! in `tofu-orchestration`.

use serde_json::{json, Map, Value};
use tofu_orchestration::{chat_projection, lifecycle, runtime_state, specs, usage_accounting};

#[test]
fn lifecycle_terminal_outcome_matrix_headers_and_result_projections() {
    // Success
    let ok = lifecycle::classify_terminal_outcome("completed", "", "", "", Some(true), &[], &[]);
    assert_eq!(ok.category, "success");
    assert_eq!(ok.lifecycle_status, "done");
    assert_eq!(ok.chat_status, "done");
    assert_eq!(ok.finish_reason, "stop");
    assert!(ok.ok);
    assert_eq!(ok.runtime_error(), "");
    assert_eq!(ok.as_dict()["format"], json!(lifecycle::OUTCOME_FORMAT));
    assert_eq!(ok.event_fields()["outcome_category"], json!("success"));
    assert_eq!(ok.to_wire()["lifecycle_status"], json!("done"));

    // Aborted via status or stop_reason
    let ab1 = lifecycle::classify_terminal_outcome("aborted", "", "", "", None, &[], &[]);
    assert_eq!(ab1.category, "aborted");
    assert_eq!(ab1.lifecycle_status, "aborted");
    assert_eq!(ab1.chat_status, "aborted");
    assert_eq!(ab1.finish_reason, "aborted");
    assert!(!ab1.ok);
    let ab2 = lifecycle::classify_terminal_outcome("completed", "", "", "aborted", None, &[], &[]);
    assert_eq!(ab2.category, "aborted");

    // Explicit failure_kind & empty status default to failure
    let fk =
        lifecycle::classify_terminal_outcome("completed", "boom", "timeout", "", None, &[], &[]);
    assert_eq!(fk.category, "failure");
    assert_eq!(fk.stop_reason, "timeout");
    assert_eq!(fk.lifecycle_status, "error");
    assert_eq!(fk.runtime_error(), "boom");

    let empty_st = lifecycle::classify_terminal_outcome("", "", "", "", None, &[], &[]);
    assert_eq!(empty_st.category, "failure");
    assert_eq!(empty_st.stop_reason, "failed");
    assert_eq!(empty_st.runtime_error(), "failed");

    // Node failures override completed status
    let nf = lifecycle::classify_terminal_outcome(
        "completed",
        "fallback",
        "",
        "",
        Some(true),
        &[],
        &[json!({"node_id": "w1", "error": "disk full"})],
    );
    assert_eq!(nf.category, "failure");
    assert_eq!(nf.stop_reason, "node_failed");
    assert_eq!(nf.error, "disk full");

    // Every INCOMPLETE_STOP_REASON via loop_exits and reported_stop_reason
    for &reason in lifecycle::INCOMPLETE_STOP_REASONS {
        assert!(lifecycle::is_incomplete_stop(reason));
        let via_loop = lifecycle::classify_terminal_outcome(
            "completed",
            "",
            "",
            "",
            Some(true),
            &[json!({"reason": reason})],
            &[],
        );
        assert_eq!(via_loop.category, "incomplete");
        assert_eq!(via_loop.stop_reason, reason);
        assert_eq!(via_loop.lifecycle_status, "error");
        assert_eq!(via_loop.chat_status, "done");
        assert_eq!(via_loop.finish_reason, "incomplete");
        assert_eq!(via_loop.runtime_error(), reason);
    }

    // reported_ok == Some(false) without incomplete stop reason becomes failure
    let bad_ok = lifecycle::classify_terminal_outcome(
        "completed",
        "rejected",
        "",
        "custom_fail",
        Some(false),
        &[],
        &[],
    );
    assert_eq!(bad_ok.category, "failure");
    assert_eq!(bad_ok.stop_reason, "custom_fail");

    // outcome_from_result prefers embedded outcome fields
    let from_res = lifecycle::outcome_from_result(
        &json!({
            "status": "completed",
            "outcome": {"engine_status": "failed", "stop_reason": "rate_limit", "error": "429"},
        }),
        "",
    );
    assert_eq!(from_res.category, "failure");
    assert_eq!(from_res.stop_reason, "rate_limit");
    assert_eq!(from_res.error, "429");

    // outcome_from_run_header & project_run_header_outcome
    assert_eq!(
        lifecycle::outcome_from_run_header(&json!({"status": "running", "terminal": false})),
        None
    );
    assert_eq!(
        lifecycle::outcome_from_run_header(&json!({"status": "done"}))
            .unwrap()
            .category,
        "success"
    );
    assert_eq!(
        lifecycle::outcome_from_run_header(&json!({"status": "aborted"}))
            .unwrap()
            .category,
        "aborted"
    );
    let incomplete_hdr = lifecycle::outcome_from_run_header(&json!({
        "status": "error",
        "error": {"message": "stalled"}
    }))
    .unwrap();
    assert_eq!(incomplete_hdr.category, "incomplete");
    assert_eq!(incomplete_hdr.stop_reason, "stalled");

    let embedded_hdr = lifecycle::outcome_from_run_header(&json!({
        "status": "error",
        "error": {
            "detail": "child crashed",
            "outcome": {"engine_status": "failed", "stop_reason": "node_failed"}
        }
    }))
    .unwrap();
    assert_eq!(embedded_hdr.stop_reason, "node_failed");
    assert_eq!(embedded_hdr.error, "child crashed");

    assert_eq!(
        lifecycle::project_run_header_outcome(&Value::Null),
        Value::Null
    );
    let projected_hdr = lifecycle::project_run_header_outcome(&json!({
        "status": "done",
        "definition": {
            "schema": specs::SCHEMA_ID,
            "name": "H",
            "nodes": [{"id": "s", "type": "control", "kind": "start"}],
            "edges": []
        }
    }));
    assert_eq!(projected_hdr["outcome"]["category"], json!("success"));
    assert!(projected_hdr["definition"]["nodes"][0]["pos"]["x"].is_number());

    // failure_result_from_detail & aborted_result
    let fail_res = lifecycle::failure_result_from_detail("network reset", "transport");
    assert_eq!(fail_res["ok"], json!(false));
    assert_eq!(fail_res["status"], json!("failed"));
    assert_eq!(fail_res["stop_reason"], json!("transport"));
    assert_eq!(fail_res["error"], json!("network reset"));

    let abort_res = lifecycle::aborted_result(&json!({"final": "partial", "error": "stale"}));
    assert_eq!(abort_res["final"], json!(""));
    assert!(abort_res.get("error").is_none());
    assert_eq!(abort_res["status"], json!("aborted"));
    assert_eq!(abort_res["outcome"]["category"], json!("aborted"));
}

#[test]
fn lifecycle_transitions_preconditions_idempotence_and_mutation_envelopes() {
    // classify_transition: committed, missing, idempotent terminal, mismatched payload, conflict, non-terminal failure
    let committed = lifecycle::classify_transition("r1", "running", true, None, None, None);
    assert!(committed.ok);
    assert_eq!(committed.canonical_reason(), lifecycle::MUTATION_ACCEPTED);
    assert!(!committed.retryable());
    assert!(!committed.reconcile_required());
    assert_eq!(committed.target_exists(), Some(true));
    assert_eq!(committed.resource_terminal(), Some(false));
    assert_eq!(lifecycle::mutation_http_status(&committed), 200);
    assert_eq!(lifecycle::mutation_error_message(&committed), "");

    let missing = lifecycle::classify_transition("r1", "done", false, None, None, None);
    assert!(!missing.ok);
    assert_eq!(missing.canonical_reason(), lifecycle::MUTATION_NOT_FOUND);
    assert_eq!(missing.target_exists(), Some(false));
    assert_eq!(missing.resource_terminal(), None);
    assert_eq!(lifecycle::mutation_http_status(&missing), 404);

    // Terminal run with different requested status -> conflict (409)
    let conflict = lifecycle::classify_transition(
        "r1",
        "done",
        false,
        Some(&json!({"status": "aborted", "terminal": true})),
        None,
        None,
    );
    assert_eq!(conflict.canonical_reason(), lifecycle::MUTATION_CONFLICT);
    assert_eq!(conflict.resource_terminal(), Some(true));
    assert_eq!(lifecycle::mutation_http_status(&conflict), 409);

    // Terminal run with same status & matching final/error -> idempotent accepted (200)
    let idempotent = lifecycle::classify_transition(
        "r1",
        "error",
        false,
        Some(&json!({"status": "error", "terminal": true, "final": "", "error": "boom"})),
        Some(&json!("")),
        Some(&json!("boom")),
    );
    assert!(idempotent.ok);
    assert_eq!(idempotent.canonical_reason(), lifecycle::MUTATION_ACCEPTED);

    // Terminal run with same status but DIFFERENT final payload -> persistence_failed (500, retryable)
    let mismatch = lifecycle::classify_transition(
        "r1",
        "done",
        false,
        Some(&json!({"status": "done", "terminal": true, "final": "old"})),
        Some(&json!("new")),
        None,
    );
    assert!(!mismatch.ok);
    assert_eq!(
        mismatch.canonical_reason(),
        lifecycle::MUTATION_PERSISTENCE_FAILED
    );
    assert!(mismatch.retryable());
    assert!(mismatch.reconcile_required());
    assert_eq!(lifecycle::mutation_http_status(&mismatch), 500);

    // Abort preconditions & abort transition remapping
    assert_eq!(
        lifecycle::abort_precondition("r1", None).unwrap().reason,
        lifecycle::MUTATION_NOT_FOUND
    );
    assert_eq!(
        lifecycle::abort_precondition("r1", Some(&json!({"status": "done"})))
            .unwrap()
            .reason,
        lifecycle::MUTATION_TERMINAL
    );
    assert!(lifecycle::abort_precondition("r1", Some(&json!({"status": "running"}))).is_none());

    let rt_conflict = lifecycle::abort_runtime_conflict("r1", &json!({"status": "paused"}));
    assert_eq!(rt_conflict.reason, lifecycle::MUTATION_CONFLICT);
    assert_eq!(
        lifecycle::mutation_error_message(&rt_conflict),
        "Run status changed before abort could be recorded"
    );

    let abort_lost =
        lifecycle::classify_abort_transition("r1", &json!({"status": "running"}), &missing);
    assert_eq!(abort_lost.reason, lifecycle::MUTATION_PERSISTENCE_FAILED);
    assert_eq!(abort_lost.run_status, "running");
    assert_eq!(
        lifecycle::mutation_error_message(&abort_lost),
        "Failed to record orchestration run abort"
    );
    let abort_ok =
        lifecycle::classify_abort_transition("", &json!({"status": "running"}), &committed);
    assert!(abort_ok.ok);
    assert_eq!(abort_ok.target_id, "r1");
    assert_eq!(abort_ok.action, lifecycle::MUTATION_ACTION_ABORT_RUN);

    // Delete preconditions & commit
    assert_eq!(
        lifecycle::delete_precondition("r1", None).unwrap().reason,
        lifecycle::MUTATION_NOT_FOUND
    );
    let active_del =
        lifecycle::delete_precondition("r1", Some(&json!({"status": "paused"}))).unwrap();
    assert_eq!(active_del.reason, lifecycle::MUTATION_ACTIVE);
    assert_eq!(active_del.target_exists(), Some(true));
    let (del_body, del_status) = lifecycle::mutation_response(&active_del);
    assert_eq!(del_status, 409);
    assert_eq!(
        del_body["error"],
        json!("Active run must be aborted before deletion")
    );
    assert!(lifecycle::delete_precondition("r1", Some(&json!({"status": "done"}))).is_none());

    let del_ok = lifecycle::classify_delete_commit("r1", &json!({"status": "done"}), true);
    assert!(del_ok.ok);
    assert_eq!(del_ok.target_exists(), Some(false));
    let del_fail = lifecycle::classify_delete_commit("r1", &json!({"status": "done"}), false);
    assert_eq!(del_fail.reason, lifecycle::MUTATION_PERSISTENCE_FAILED);
    assert_eq!(del_fail.target_exists(), None);
    assert_eq!(
        del_fail.to_wire()["action"],
        json!(lifecycle::MUTATION_ACTION_DELETE_RUN)
    );

    // Gate mutation messages & endpoint contracts
    let gate_nf = lifecycle::MutationResult {
        ok: false,
        reason: lifecycle::MUTATION_NOT_FOUND.into(),
        run_status: String::new(),
        action: lifecycle::MUTATION_ACTION_APPROVE_GATE.into(),
        target_id: "req-1".into(),
    };
    assert_eq!(gate_nf.target_exists(), Some(false));
    assert_eq!(
        lifecycle::mutation_error_message(&gate_nf),
        "Approval request not found or expired"
    );
    assert_eq!(
        lifecycle::mutation_endpoint_contract("task-abort").unwrap()["action"],
        json!(lifecycle::MUTATION_ACTION_ABORT_RUN)
    );
    assert_eq!(
        lifecycle::mutation_endpoint_contract("nope"),
        Err("unknown orchestration mutation 'nope'".to_string())
    );
}

#[test]
fn chat_projection_covers_phases_budgets_tools_extractors_and_adapter_lifecycle() {
    // Emits & turn metadata
    assert_eq!(chat_projection::flow_emits_for_role("critic"), "user");
    assert_eq!(chat_projection::flow_emits_for_role("coder"), "assistant");
    let vu_meta = chat_projection::project_flow_turn_metadata(
        "virtual_user",
        "",
        "autopilot",
        "vu-1",
        "goal-7",
    );
    assert_eq!(
        vu_meta,
        json!({
            "flowProjection": "autopilot",
            "turnRole": "virtual_user",
            "emits": "user",
            "vuMsgId": "vu-1",
            "autopilotRunId": "goal-7",
        })
    );

    // Next phase precedence
    assert_eq!(
        chat_projection::project_flow_next_phase("[VU: TASK_DONE]", true),
        "planner"
    );
    assert_eq!(
        chat_projection::project_flow_next_phase("All checks pass [vu: task_done]", false),
        "stop"
    );
    assert_eq!(
        chat_projection::project_flow_next_phase("Verdict: STOP", false),
        "stop"
    );
    assert_eq!(
        chat_projection::project_flow_next_phase("Please continue_planner", false),
        "planner"
    );
    assert_eq!(
        chat_projection::project_flow_next_phase("Keep iterating", false),
        "worker"
    );

    // Phase, budget checkpoint, and blocked-rejected projections
    let phase_ev = chat_projection::project_flow_phase_event(&json!({
        "phase": "retrying",
        "detail": "rate limited",
        "attempt": 2,
        "status_code": 429,
        "detailKey": "retry.rate",
        "detailArgs": {"wait": 5},
        "model": "gpt-5",
        "modelRoute": {"resolved": "gpt-5"},
    }));
    assert_eq!(phase_ev["type"], json!("phase"));
    assert_eq!(phase_ev["statusCode"], json!(429));
    assert_eq!(phase_ev["attempt"], json!(2));
    assert_eq!(phase_ev["modelRoute"], json!({"resolved": "gpt-5"}));

    let ext = chat_projection::project_goal_budget_checkpoint_phase(&json!({
        "action": "extend",
        "checkpoint": 2,
        "new_max": 80,
    }));
    assert_eq!(ext["detailKey"], json!("stream.phase.goalBudgetExtended"));
    assert_eq!(ext["detailArgs"], json!({"checkpoint": 2, "newMax": 80}));

    let stall = chat_projection::project_goal_budget_checkpoint_phase(&json!({"action": "stall"}));
    assert_eq!(stall["detailKey"], json!("stream.phase.goalStalledBreaker"));

    let blocked =
        chat_projection::project_goal_blocked_rejected_phase(&json!({"reason": "evidence"}));
    assert_eq!(
        blocked["detailKey"],
        json!("stream.phase.goalBlockedRejected")
    );
    assert_eq!(blocked["detailArgs"]["reason"], json!("evidence"));

    // Tool rounds: canonical_round + raw rows (aborted, fetchedChars without preview, result_meta merge)
    let rounds = chat_projection::project_flow_tool_rounds(&json!([
        "skip-non-object",
        {"tool": ""},
        {
            "tool": "run_command",
            "status": "failed",
            "error": "exit 1",
            "round": 2,
            "timestamp": 1700.5,
            "tool_args": {"cmd": "cargo test"},
            "inspectorRef": {"id": "ref-1"},
            "canonical_round": {"toolCallId": "tc-1"},
        },
        {"tool": "read_file", "args_brief": "src/lib.rs"},
        {"tool": "search", "status": "done", "preview_full_chars": 500, "result_meta": {"matches": 4}},
        {"tool": "noop", "status": "done", "result_meta": {"empty": true}},
    ]));
    assert_eq!(rounds.len(), 4);
    assert_eq!(rounds[0]["status"], json!("error"));
    assert_eq!(rounds[0]["toolCallId"], json!("tc-1"));
    assert_eq!(rounds[0]["toolContent"], json!("exit 1"));
    assert_eq!(rounds[0]["toolArgs"], json!({"cmd": "cargo test"}));
    assert_eq!(rounds[0]["tEnd"], json!(1_700_500));
    assert_eq!(rounds[1]["status"], json!("aborted"));
    assert_eq!(rounds[2]["results"][0]["fetched"], json!(false));
    assert_eq!(rounds[2]["results"][0]["fetchedChars"], json!(500));
    assert_eq!(rounds[2]["results"][0]["matches"], json!(4));
    assert_eq!(rounds[3]["results"][0]["empty"], json!(true));

    // Message extractors & chat flow selection
    let msgs = json!([
        {"role": "system", "content": "Rule 1"},
        {"role": "system", "content": [{"type": "text", "text": "Rule 2"}, {"type": "image", "url": "x"}]},
        {"role": "user", "content": "Old question"},
        {"role": "assistant", "content": "Answer"},
        {"role": "user", "content": [{"type": "text", "text": "Line A"}, {"type": "text", "text": "Line B"}]},
    ]);
    assert_eq!(
        chat_projection::extract_system_prompt(&msgs),
        "Rule 1\n\nRule 2"
    );
    assert_eq!(
        chat_projection::extract_user_request(&msgs),
        "Line A\nLine B"
    );

    assert_eq!(
        chat_projection::select_chat_flow_entry(&json!({"flowId": "f1"})),
        "selected"
    );
    assert_eq!(
        chat_projection::select_chat_flow_entry(&json!({"autopilot": true})),
        "autopilot"
    );
    assert_eq!(chat_projection::select_chat_flow_entry(&json!({})), "");
    assert_eq!(
        chat_projection::unavailable_selected_flow_reference(&json!({"flowId": "f1"})),
        "stored:f1"
    );
    assert_eq!(
        chat_projection::unavailable_selected_flow_reference(&json!({"flowBuiltin": "fanout"})),
        "builtin:fanout"
    );
    assert_eq!(
        chat_projection::unavailable_selected_flow_reference(&json!({})),
        "inline"
    );

    // Stateful FlowEventAdapter across planner, deltas, tool events, step_phase gating, VU stripping,
    // zero_deliverable_guard (critic vs autopilot), and budget/blocked events.
    let mut state = json!({
        "vu_run_id": "goal-9",
        "vu_flow": true,
        "projection": "autopilot",
        "vu_msg_id": "",
        "iteration": 0,
        "planner_iteration": 0,
        "next_phase": "worker",
        "pending_replan": false,
        "cur_role": "",
        "terminal_fingerprints": {},
    });

    // Planner start + thinking/content deltas + step_event + step_tool_event + planner complete
    let s1 = chat_projection::adapter_on_event(
        &state,
        &json!({"type": "step_start", "role": "planner"}),
        "t1",
        "vu-new",
        None,
        &[],
    )
    .unwrap();
    assert_eq!(s1["actions"][0]["event"]["phase"], json!("planning"));
    state = s1["state"].clone();

    let s2 = chat_projection::adapter_on_event(
        &state,
        &json!({"type": "step_delta", "kind": "thinking", "chunk": "hmm"}),
        "t2",
        "",
        None,
        &[],
    )
    .unwrap();
    assert_eq!(s2["actions"][0]["event"]["thinking"], json!("hmm"));
    state = s2["state"].clone();

    let s3 = chat_projection::adapter_on_event(
        &state,
        &json!({"type": "step_tool_event", "event": {"type": "tool_start", "tool": "read_file"}}),
        "t3",
        "",
        None,
        &[],
    )
    .unwrap();
    assert_eq!(s3["actions"][0]["event"]["turnRole"], json!("planner"));
    state = s3["state"].clone();

    let s4 = chat_projection::adapter_on_event(
        &state,
        &json!({
            "type": "step_complete",
            "role": "planner",
            "status": "completed",
            "output": "Plan v1",
            "modelRoute": {"selectedModel": "m1", "resolvedModel": "m2", "role": "planner", "tier": "heavy"},
        }),
        "t4",
        "",
        None,
        &[],
    )
    .unwrap();
    assert_eq!(s4["state"]["planner_iteration"], json!(1));
    assert_eq!(s4["actions"][0]["message"]["_isFlowPlanner"], json!(true));
    assert_eq!(
        s4["actions"][0]["message"]["orchestration"]["goalRunId"],
        json!("goal-9")
    );
    assert_eq!(
        s4["actions"][1]["event"]["type"],
        json!("flow_planner_done")
    );
    state = s4["state"].clone();

    // Autopilot allows step_phase for virtual_user and suppresses zero_deliverable_guard
    let s5 = chat_projection::adapter_on_event(
        &state,
        &json!({"type": "step_phase", "role": "virtual_user", "phase": "reviewing"}),
        "t5",
        "",
        None,
        &[],
    )
    .unwrap();
    assert_eq!(s5["actions"].as_array().unwrap().len(), 1);
    let s6 = chat_projection::adapter_on_event(
        &s5["state"],
        &json!({"type": "zero_deliverable_guard"}),
        "t6",
        "",
        None,
        &[],
    )
    .unwrap();
    assert_eq!(s6["actions"], json!([]));

    // Virtual user start + complete with vu_stripped_out clears vu_msg_id and marks _isVirtualUser
    let s7 = chat_projection::adapter_on_event(
        &s6["state"],
        &json!({"type": "step_start", "role": "virtual_user"}),
        "t7",
        "vu-msg-7",
        None,
        &[],
    )
    .unwrap();
    assert_eq!(s7["state"]["vu_msg_id"], json!("vu-msg-7"));
    let s8 = chat_projection::adapter_on_event(
        &s7["state"],
        &json!({"type": "step_complete", "role": "virtual_user", "output": "Done [VU: TASK_DONE]", "status": "stalled"}),
        "t8",
        "vu-fallback",
        Some("Done"),
        &[],
    )
    .unwrap();
    assert_eq!(s8["actions"][0]["message"]["content"], json!("Done"));
    assert_eq!(s8["actions"][0]["message"]["_isVirtualUser"], json!(true));
    assert_eq!(s8["actions"][0]["message"]["_msgId"], json!("vu-msg-7"));
    assert_eq!(
        s8["actions"][0]["message"]["finishReason"],
        json!("incomplete")
    );
    assert_eq!(s8["state"]["next_phase"], json!("stop"));
    assert_eq!(s8["state"]["vu_msg_id"], json!(""));

    // Critic projection emits zero_deliverable_guard and suppresses user-side step_phase
    let critic_state = json!({"projection": "critic", "iteration": 2});
    let sup = chat_projection::adapter_on_event(
        &critic_state,
        &json!({"type": "step_phase", "role": "critic", "phase": "reviewing"}),
        "t9",
        "",
        None,
        &[],
    )
    .unwrap();
    assert_eq!(sup["actions"], json!([]));
    let guard = chat_projection::adapter_on_event(
        &critic_state,
        &json!({"type": "zero_deliverable_guard"}),
        "t10",
        "",
        None,
        &[],
    )
    .unwrap();
    assert_eq!(guard["actions"].as_array().unwrap().len(), 3);
    assert_eq!(
        guard["actions"][1]["message"]["_isSyntheticCritic"],
        json!(true)
    );
    assert_eq!(guard["actions"][1]["message"]["_isFlowReview"], json!(true));
}

#[test]
fn usage_accounting_accumulates_conventions_dispatch_costs_and_summaries() {
    // accumulate_usage_into skips private/bool/negative keys, handles overflow to float, merges details
    let mut total = Map::new();
    usage_accounting::accumulate_usage_into(
        &mut total,
        &json!({
            "prompt_tokens": 100,
            "_internal": 999,
            "bad_neg": -5,
            "bad_bool": true,
            "prompt_tokens_details": {"cached_tokens": 40, "audio_tokens": 2},
            "completion_tokens_details": {"reasoning_tokens": 15},
        }),
    );
    usage_accounting::accumulate_usage_into(
        &mut total,
        &json!({
            "prompt_tokens": 50,
            "prompt_tokens_details": {"cached_tokens": 60},
            "completion_tokens_details": {"reasoning_tokens": 25},
        }),
    );
    assert_eq!(total["prompt_tokens"], json!(150));
    assert!(total.get("_internal").is_none());
    assert!(total.get("bad_neg").is_none());
    assert!(total.get("bad_bool").is_none());
    assert_eq!(
        total["prompt_tokens_details"],
        json!({"cached_tokens": 100, "audio_tokens": 2})
    );
    assert_eq!(
        total["completion_tokens_details"],
        json!({"reasoning_tokens": 40})
    );

    // OpenAI prompt_tokens convention (cached subset of prompt_tokens) + _dispatch backfill + pricingSnapshot sanitization
    let openai_child = usage_accounting::project_child_accounting(
        &json!({
            "usage": {
                "prompt_tokens": 1000,
                "completion_tokens": 200,
                "prompt_tokens_details": {"cached_tokens": 400},
                "completion_tokens_details": {"reasoning_tokens": 50},
            },
            "apiRounds": [{
                "round": 1,
                "usage": {
                    "prompt_tokens": 1000,
                    "completion_tokens": 200,
                    "prompt_tokens_details": {"cached_tokens": 400},
                    "completion_tokens_details": {"reasoning_tokens": 50},
                    "_dispatch": {
                        "provider_id": "openai",
                        "requestId": "req-9",
                        "requestTag": "main",
                        "model": "gpt-5-resolved",
                    }
                },
                "cost": {
                    "costUsd": 0.025,
                    "inputTokens": 1000,
                    "outputTokens": 200,
                    "pricingSource": "p".repeat(200),
                    "pricingSnapshot": {
                        "model": "gpt-5",
                        "currency": "USD",
                        "rates": {"input": 2.5, "output": 10.0, "bad": -1}
                    }
                }
            }],
        }),
        "inv-openai",
    );
    assert_eq!(openai_child["apiRounds"][0]["provider_id"], json!("openai"));
    assert_eq!(
        openai_child["apiRounds"][0]["resolvedModel"],
        json!("gpt-5-resolved")
    );
    assert_eq!(
        openai_child["apiRounds"][0]["cost"]["pricingSource"]
            .as_str()
            .unwrap()
            .len(),
        160
    );
    assert_eq!(
        openai_child["apiRounds"][0]["cost"]["pricingSnapshot"]["rates"],
        json!({"input": 2.5, "output": 10.0})
    );
    assert_eq!(
        openai_child["usageAccounting"]["recordedTokenTotals"],
        json!({
            "uncachedInputTokens": 600,
            "totalInputTokens": 1000,
            "outputTokens": 200,
            "cacheWriteTokens": 0,
            "cacheReadTokens": 400,
            "thinkingTokens": 50,
        })
    );
    assert_eq!(
        openai_child["usageAccounting"]["costStatus"],
        json!("complete")
    );
    assert_eq!(openai_child["cost"]["costUsd"], json!(0.025));

    // Compaction truncation degrades costStatus & tokenTotalsStatus to partial and omits top-level cost
    let truncated_child = usage_accounting::project_child_accounting(
        &json!({
            "usage": {"input_tokens": 300, "output_tokens": 100},
            "compactionUsage": {"input_tokens": 100, "n_calls": 2},
            "apiRounds": [{
                "round": 1,
                "kind": "compaction",
                "usage": {"input_tokens": 100, "output_tokens": 50},
                "cost": {"costCny": 0.12},
            }],
        }),
        "inv-trunc",
    );
    assert_eq!(
        truncated_child["usageAccounting"]["compactionRoundDetailTruncated"],
        json!(true)
    );
    assert_eq!(
        truncated_child["usageAccounting"]["costStatus"],
        json!("partial")
    );
    assert_eq!(
        truncated_child["usageAccounting"]["tokenTotalsStatus"],
        json!("partial")
    );
    assert!(truncated_child.get("cost").is_none());

    // summarize_usage_receipts: empty, mixed currencies -> partial costStatus, complete aggregation
    let empty_sum = usage_accounting::summarize_usage_receipts(&[]);
    assert_eq!(empty_sum["usageStatus"], json!("empty"));
    assert_eq!(empty_sum["costStatus"], json!("empty"));
    assert_eq!(empty_sum["tokenTotalsStatus"], json!("empty"));

    let mixed_sum =
        usage_accounting::summarize_usage_receipts(&[openai_child.clone(), truncated_child]);
    assert_eq!(mixed_sum["invocations"], json!(2));
    assert_eq!(mixed_sum["invocationsWithUsage"], json!(2));
    assert_eq!(mixed_sum["usageStatus"], json!("complete"));
    assert_eq!(mixed_sum["costStatus"], json!("partial"));
    assert_eq!(mixed_sum["tokenTotalsStatus"], json!("partial"));
    assert_eq!(mixed_sum["compactionRoundDetailTruncated"], json!(true));
    assert!(mixed_sum.get("cost").is_none());

    let two_usd = usage_accounting::summarize_usage_receipts(&[openai_child.clone(), openai_child]);
    assert_eq!(two_usd["costStatus"], json!("complete"));
    assert_eq!(two_usd["tokenTotalsStatus"], json!("complete"));
    assert_eq!(two_usd["cost"]["costUsd"], json!(0.05));
    assert_eq!(
        two_usd["recordedTokenTotals"]["totalInputTokens"],
        json!(2000)
    );
}

#[test]
fn runtime_state_tool_usage_normalization_transcript_progress_and_replan() {
    // classify_orchestration_tool_usage: verified write_file created/append, verified edit_file nontrivial,
    // rejected trivial/failed/unverified entries
    let usage = runtime_state::classify_orchestration_tool_usage(&json!({
        "tool_log": [
            {
                "tool": "write_file",
                "status": "done",
                "toolContent": "File created: a.rs",
                "results": [{"writeOk": true}]
            },
            {
                "tool": "write_file",
                "status": "done",
                "toolArgs": {"append": true, "content": "more"},
                "results": [{"writeOk": true}]
            },
            {
                "tool": "edit_file",
                "status": "done",
                "toolArgs": {"edits": [{"operation": "replace", "anchor": "old", "content": "new"}]},
                "results": [{"writeOk": true, "editSummaries": [{"status": "ok"}]}]
            },
            // Trivial whitespace-only edit -> exploratory
            {
                "tool": "edit_file",
                "status": "done",
                "toolArgs": {"edits": [{"operation": "replace", "anchor": "a b", "content": "a  b"}]},
                "results": [{"writeOk": true, "editSummaries": [{"status": "ok"}]}]
            },
            // Non-zero exitCode -> exploratory
            {
                "tool": "apply_diff",
                "status": "done",
                "toolArgs": {"search": "x", "replace": "y"},
                "results": [{"writeOk": true, "exitCode": 1}]
            },
            // Verified apply_diff without edits wrapper
            {
                "tool": "apply_diff",
                "status": "done",
                "toolArgs": {"search": "foo", "replace": "bar"},
                "results": [{"writeOk": true}]
            },
            // Failed toolResultEvidence -> exploratory
            {
                "tool": "insert_content",
                "status": "done",
                "toolResultEvidence": {"status": "error"},
                "toolArgs": {"anchor": "top", "content": "line"},
                "results": [{"writeOk": true}]
            },
            "read_file",
        ]
    }));
    assert_eq!(usage["reported"], json!(true));
    assert_eq!(
        usage["state_changing_tools"],
        json!(["write_file", "write_file", "edit_file", "apply_diff"])
    );
    assert_eq!(
        usage["exploratory_tools"],
        json!(["edit_file", "apply_diff", "insert_content", "read_file"])
    );

    // normalize_orchestration_model_route & normalize_orchestration_agent_result
    let route = runtime_state::normalize_orchestration_model_route(&json!({
        "selectedModel": "default-m",
        "resolvedModel": "heavy-m",
        "role": "coder",
        "tier": "heavy",
    }));
    assert_eq!(route["kind"], json!("role_tier"));
    assert_eq!(route["resolved_model"], json!("heavy-m"));

    let null_res = runtime_state::normalize_orchestration_agent_result(&Value::Null, None);
    assert_eq!(null_res["status"], json!("completed"));
    let bad_scalar = runtime_state::normalize_orchestration_agent_result(&json!(123), None);
    assert_eq!(bad_scalar["status"], json!("failed"));
    assert_eq!(
        bad_scalar["error"],
        json!(
            "invalid agent runner result: expected a mapping or OrchestrationAgentResult, got int"
        )
    );
    let ok_res = runtime_state::normalize_orchestration_agent_result(
        &json!({
            "output": "done",
            "thinking": "step 1",
            "toolLog": [{"tool": "read_file"}, "skip-str"],
            "modelRoute": {"resolvedModel": "gpt-5"},
        }),
        None,
    );
    assert_eq!(ok_res["output"], json!("done"));
    assert_eq!(ok_res["tool_log"].as_array().unwrap().len(), 1);
    assert_eq!(ok_res["model_route"]["resolved_model"], json!("gpt-5"));

    // Transcript & deliverables helpers
    let verifiers = vec!["critic".to_string(), "reviewer".to_string()];
    let entries = vec![
        runtime_state::build_transcript_entry(
            &json!("w1"),
            &json!("worker"),
            &json!("wrote code"),
            &json!("done"),
            &json!(""),
            1.235,
            &json!(2),
            &json!(1),
        ),
        runtime_state::build_transcript_entry(
            &json!("c1"),
            &json!("critic"),
            &json!("looks good"),
            &json!("done"),
            &json!(""),
            0.5,
            &json!(0),
            &json!(2),
        ),
    ];
    assert_eq!(entries[0]["elapsed"], json!(1.24));
    assert_eq!(
        runtime_state::last_verifier_output(&entries, &verifiers),
        "looks good"
    );
    assert_eq!(
        runtime_state::last_verifier_role(&entries, &verifiers),
        "critic"
    );
    assert_eq!(
        runtime_state::subflow_deliverable(
            &json!({"transcript": entries, "final": "fallback"}),
            &verifiers
        ),
        "wrote code"
    );
    assert_eq!(
        runtime_state::append_role_context("prior", "worker", "patch"),
        "prior\n\n[worker]\npatch"
    );

    // aggregate_iteration & append_deliverables_snapshot
    assert_eq!(runtime_state::aggregate_iteration(&[]), json!({}));
    let agg = runtime_state::aggregate_iteration(&[
        json!({"node_id": "a", "sc_count": 1, "explore_count": 2, "names": ["edit_file"], "reported": true}),
        json!({"node_id": "b", "sc_count": 2, "explore_count": 0, "names": ["edit_file", "write_file"], "reported": true}),
    ]);
    assert_eq!(agg["node_id"], json!("a,b"));
    assert_eq!(agg["sc_count"], json!(3));
    assert_eq!(agg["explore_count"], json!(2));

    let snap_pos = runtime_state::append_deliverables_snapshot("ctx", &agg);
    assert!(snap_pos.contains("edit_file×2, write_file"));
    assert!(snap_pos.contains("producer made real edits"));
    let snap_zero = runtime_state::append_deliverables_snapshot(
        "ctx",
        &json!({"sc_count": 0, "explore_count": 4, "names": [], "reported": true}),
    );
    assert!(snap_zero.contains("ZERO state-changing calls"));
    assert_eq!(
        runtime_state::append_deliverables_snapshot("ctx", &json!({"reported": false})),
        "ctx"
    );

    // build_replan_summary, compose_shared_context, compute_vu_progress_entry, build_replan_payload
    let replan_sum = runtime_state::build_replan_summary(&entries, &verifiers, 200);
    assert_eq!(replan_sum, "- worker: 2 state-changing calls. wrote code");

    let shared = runtime_state::compose_shared_context(
        "upstream",
        "0123456789",
        "fix bug",
        "stay focused",
        true,
        5,
        20,
    );
    assert!(shared.contains("upstream"));
    assert!(shared.contains("## Your previous attempt\n56789"));
    assert!(shared.contains("## Reviewer feedback to address\nfix bug"));
    assert!(shared.contains("## ⚠️ Directive\nstay focused"));

    let vu_prog = runtime_state::compute_vu_progress_entry(
        Some(5),
        &[json!({"cum_resolved": 2})],
        &json!({"names": ["b.rs", "a.rs", "b.rs"]}),
    );
    assert_eq!(
        vu_prog,
        json!({"resolved_delta": 3, "cum_resolved": 5, "targets": ["a.rs", "b.rs"]})
    );

    let (replan_node, replan_ctx) = runtime_state::build_replan_payload(
        &json!({
            "id": "plan",
            "type": "role",
            "role": "planner",
            "params": {
                "objective": "Original plan",
                "tier": "heavy",
                "deliverables": ["a.rs"],
                "extra_dropped": true,
            }
        }),
        "base ctx",
        Some("missing edge case"),
        "step 1 done",
        2,
    );
    assert!(replan_node["params"]["objective"]
        .as_str()
        .unwrap()
        .contains("[RE-PLAN #2]"));
    assert_eq!(replan_node["params"]["tier"], json!("heavy"));
    assert!(replan_node["params"].get("deliverables").is_none());
    assert!(replan_node["params"].get("extra_dropped").is_none());
    assert!(replan_ctx.contains("## Structural plan defect to fix\nmissing edge case"));
    assert!(replan_ctx.contains("## Progress so far"));
}
