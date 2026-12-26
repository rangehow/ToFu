#![deny(warnings)]

use serde_json::{json, Map, Value};
use tofu_orchestration::{
    engine_runtime::{
        branch_classifier_spec, fanout_build_nodes, fanout_finalize, fanout_prepare,
        human_gate_build_request, human_gate_prepare, human_gate_request_id, human_gate_resolve,
        parallel_branch_failure, parse_approval_timeout,
    },
    journal::INVOCATION_COMPLETION_FORMAT,
    loop_engine::{
        evaluate_iteration, finalize_exit_reason, init_loop_state, loop_constants,
        should_inject_zero_deliverable, validate_budget_policy, BUDGET_POLICY_BOUNDED,
        BUDGET_POLICY_CHECKPOINT_EXTEND, GOAL_BLOCKED_MIN_JUSTIFICATION_CHARS, MAX_REPLANS,
        MAX_ZERO_DELIVERABLE_TURNS,
    },
    recovery_runtime::{
        build_admit_event, build_completion_candidate, build_continuity_failure_event,
        build_continuity_post_resume_event, build_human_request, is_retryable_storage_code,
        parse_and_validate_resolve_args, plan_cancel_human_wait, plan_continuation_resolution,
        scan_claim_events, scan_recovery_page, validate_actor_binding,
        validate_actor_frontier_inputs, validate_actor_frontier_state, validate_aggregate_cut,
        validate_checkpoint_ack, validate_pending_file_tools, validate_pending_observation,
        validate_preparations, validate_receipt_account_match, verify_actor_account_cut,
        verify_completion_envelope, verify_reconciled_record,
    },
    runner_policy::{
        adapter_init_state, autopilot_closeout_plan, build_chat_terminal_events,
        final_assistant_text, last_vu_user_content, launch_executor_policy, launch_task_projection,
        model_switched_event, plan_model_route, project_child_event, project_completed_child,
        sink_finalize_turn, sink_flow_iteration_plan, unavailable_failure_spec,
        validate_allowed_tools, validate_runner_config,
    },
    specs::DEFAULT_HUMAN_APPROVAL_TIMEOUT,
};

const VALID_INPUT_HASH: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const VALID_NONCE: &str = "0123456789abcdef0123456789abcdef";

fn sample_completion_binding(
    owner: i64,
    conv: &str,
    parent: &str,
    child: &str,
    root: &str,
) -> Value {
    json!({
        "format": INVOCATION_COMPLETION_FORMAT,
        "nonce": VALID_NONCE,
        "account_root_task_id": root,
        "identity": {
            "user_id": owner,
            "conversation_id": conv,
            "parent_task_id": parent,
            "child_task_id": child,
            "archive_scope": format!("invocation:{owner}:{child}"),
        }
    })
}

#[test]
fn recovery_runtime_admission_completion_and_checkpoint_contracts() {
    let binding = sample_completion_binding(7, "conv-1", "root-1", "child-1", "root-1");
    let prep = json!({
        "type": "execution_effect_prepared",
        "key": "step-1",
        "kind": "agent",
        "input_hash": VALID_INPUT_HASH,
        "invocation_id": "child-1",
        "invocation_completion": binding,
    });

    // validate_preparations accepts null or exact binding map, rejects non-map, short hash, bad nonce/scope
    assert!(validate_preparations(&Value::Null).is_ok());
    assert!(validate_preparations(&json!({"step-1": prep})).is_ok());
    assert!(validate_preparations(&json!(["bad"])).is_err());
    assert!(validate_preparations(&json!({"step-1": {"kind": "agent"}})).is_err());
    let mut bad_hash = prep.clone();
    bad_hash["input_hash"] = json!("short-hash");
    assert!(validate_preparations(&json!({"step-1": bad_hash})).is_err());
    let mut bad_scope = prep.clone();
    bad_scope["invocation_completion"]["identity"]["archive_scope"] = json!("wrong-scope");
    assert!(validate_preparations(&json!({"step-1": bad_scope})).is_err());

    // build_admit_event enforces exact preparation match
    let admitted = build_admit_event(
        "step-1",
        "agent",
        VALID_INPUT_HASH,
        Some(&json!("child-1")),
        Some(&binding),
        Some(&prep),
    )
    .unwrap();
    assert_eq!(admitted["invocation_id"], "child-1");
    assert!(build_admit_event(
        "step-1",
        "agent",
        "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
        Some(&json!("child-1")),
        Some(&binding),
        Some(&prep),
    )
    .is_err());

    let admission = &admitted["event"];
    // verify_reconciled_record accepts result with/without execution_account, rejects tampering or extra keys
    let rec = json!({
        "kind": "agent",
        "input_hash": VALID_INPUT_HASH,
        "invocation_id": "child-1",
        "invocation_completion": binding,
        "result": {"output": "ok"}
    });
    assert!(verify_reconciled_record(admission, &rec).is_ok());
    let mut rec_with_acct = rec.clone();
    rec_with_acct["execution_account"] = json!({"tokens": 10});
    assert!(verify_reconciled_record(admission, &rec_with_acct).is_ok());
    let mut rec_extra = rec.clone();
    rec_extra["unexpected"] = json!(1);
    assert!(verify_reconciled_record(admission, &rec_extra).is_err());
    let mut rec_tampered = rec.clone();
    rec_tampered["input_hash"] = json!("other");
    assert!(verify_reconciled_record(admission, &rec_tampered).is_err());

    // build_completion_candidate & verify_completion_envelope
    let base_ev = json!({
        "type": "execution_effect_started",
        "key": "step-1",
        "kind": "agent",
        "input_hash": VALID_INPUT_HASH,
        "invocation_id": "child-1",
    });
    let cand = build_completion_candidate(
        &base_ev,
        &json!("child-1"),
        &json!(7),
        &json!("conv-1"),
        &json!("root-1"),
        &json!("invocation:7:child-1"),
        &json!("root-1"),
        VALID_NONCE,
        Some(&prep),
    )
    .unwrap();
    assert_eq!(cand["candidate"], *admission);
    assert!(build_completion_candidate(
        &base_ev,
        &json!("child-other"),
        &json!(7),
        &json!("conv-1"),
        &json!("root-1"),
        &json!("invocation:7:child-other"),
        &json!("root-1"),
        VALID_NONCE,
        None,
    )
    .is_err());

    let verified = verify_completion_envelope(
        &json!({"admission": admission, "receipt": rec, "native_fees": []}),
        admission,
    )
    .unwrap();
    assert_eq!(verified["has_native_fees"], true);
    assert!(verified["binding"].is_object());
    assert!(verify_completion_envelope(
        &json!({"admission": admission, "receipt": rec, "extra": 1}),
        admission,
    )
    .is_err());

    // validate_checkpoint_ack rejects bool version, lower version, wrong guard, unowned
    assert!(validate_checkpoint_ack(
        &json!({"owned": true, "guard_contract": "g1", "version": 5}),
        "g1",
        5
    )
    .is_ok());
    for bad in [
        json!({"owned": false, "guard_contract": "g1", "version": 5}),
        json!({"owned": true, "guard_contract": "g2", "version": 5}),
        json!({"owned": true, "guard_contract": "g1", "version": 4}),
        json!({"owned": true, "guard_contract": "g1", "version": true}),
    ] {
        assert!(validate_checkpoint_ack(&bad, "g1", 5).is_err());
    }

    // validate_actor_binding distinguishes missing vs mismatch messages
    assert!(validate_actor_binding(
        admission,
        7,
        Some("conv-1"),
        Some("root-1"),
        "missing",
        "mismatch"
    )
    .is_ok());
    assert_eq!(
        validate_actor_binding(
            admission,
            8,
            Some("conv-1"),
            Some("root-1"),
            "missing",
            "mismatch"
        )
        .unwrap_err(),
        "missing"
    );
    assert_eq!(
        validate_actor_binding(
            admission,
            7,
            Some("conv-2"),
            Some("root-1"),
            "missing",
            "mismatch"
        )
        .unwrap_err(),
        "mismatch"
    );
}

#[test]
fn recovery_runtime_frontier_aggregate_cut_and_observation_contracts() {
    let binding = sample_completion_binding(7, "conv-1", "root-1", "child-1", "root-1");
    let admission = json!({
        "kind": "agent",
        "input_hash": "h1",
        "invocation_id": "child-1",
        "invocation_completion": binding,
    });

    // validate_actor_frontier_inputs enforces positive non-bool bounds and matching ownership
    let b1 = json!(10);
    let b_zero = json!(0);
    let b_bool = json!(true);
    assert!(validate_actor_frontier_inputs(&admission, 7, "conv-1", "root-1", &[&b1]).is_ok());
    assert!(validate_actor_frontier_inputs(&admission, 7, "conv-1", "root-1", &[&b_zero]).is_err());
    assert!(validate_actor_frontier_inputs(&admission, 7, "conv-1", "root-1", &[&b_bool]).is_err());
    assert!(validate_actor_frontier_inputs(&admission, 7, "conv-1", "other", &[&b1]).is_err());

    // validate_actor_frontier_state checks phase/tools_pending parity & account invariants
    let frontier = json!({
        "owner_user_id": 7,
        "task_id": "child-1",
        "epoch": 2,
        "binding": "b1",
        "phase": "tools_pending",
        "snapshot": {
            "format": "tofu.native-agent-checkpoint/v1",
            "owner_user_id": 7,
            "task_id": "child-1",
            "epoch": 2,
            "binding": "b1",
            "tools_pending": true,
            "next_round": 1,
            "shared_model_account": {
                "owner_user_id": 7,
                "actor_task_id": "child-1",
                "root_task_id": "root-1",
                "complete": true,
                "tool_calls": 3,
                "control_tool_calls": 3,
            }
        }
    });
    assert!(validate_actor_frontier_state(&frontier, &binding, 7, "child-1").is_ok());

    let mut bad_frontier = frontier.clone();
    bad_frontier["snapshot"]["shared_model_account"]["root_tokens"] = json!(100);
    assert!(validate_actor_frontier_state(&bad_frontier, &binding, 7, "child-1").is_err());

    let mut bad_phase = frontier.clone();
    bad_phase["snapshot"]["tools_pending"] = json!(false);
    assert!(validate_actor_frontier_state(&bad_phase, &binding, 7, "child-1").is_err());

    // validate_aggregate_cut excludes root actor, validates settled + usage_known + no pending actors
    let cut = json!({
        "snapshot": {
            "root_task_id": "root-1",
            "owner_user_id": 7,
            "settled": true,
            "usage_known": true,
        },
        "actors": {
            "root-1": {"parent_task_id": null},
            "child-1": {"parent_task_id": "root-1"},
        },
        "model_requests": [],
        "recovery": {"pending_actors": []},
    });
    let res = validate_aggregate_cut(&cut, std::slice::from_ref(&admission), 7, "root-1").unwrap();
    assert_eq!(res["actors"].as_object().unwrap().len(), 1);
    let mut pending_cut = cut.clone();
    pending_cut["recovery"]["pending_actors"] = json!(["child-2"]);
    assert!(
        validate_aggregate_cut(&pending_cut, std::slice::from_ref(&admission), 7, "root-1")
            .is_err()
    );

    // verify_actor_account_cut computes charged tool call delta and rejects mismatched limits/ordinals
    let limits = json!({"max_tokens": 1000});
    let actor_cut = json!({"tokens": 50, "model_ordinal": 1, "tool_ordinal": 2, "tool_calls": 5});
    let observed = json!({"limits": limits, "tokens": 50, "model_ordinal": 1, "tool_ordinal": 2, "tool_calls": 3});
    assert_eq!(
        verify_actor_account_cut(&actor_cut, &limits, &observed),
        Ok(2)
    );
    let mut bad_obs = observed.clone();
    bad_obs["tokens"] = json!(51);
    assert!(verify_actor_account_cut(&actor_cut, &limits, &bad_obs).is_err());

    // validate_pending_file_tools synthesizes origin and rejects charged <= 0
    let origin = validate_pending_file_tools(&frontier, 2, None).unwrap();
    assert_eq!(
        origin,
        json!({"task_id": "child-1", "parent_task_id": "root-1"})
    );
    assert!(validate_pending_file_tools(&frontier, 0, None).is_err());

    // validate_pending_observation enforces byte allowance & duplicate refusal
    let expected = json!({"kind": "agent", "input_hash": "h1"});
    let payload = json!({"k": "12345"});
    let len = serde_json::to_string(&payload).unwrap().len() as i64;
    assert_eq!(
        validate_pending_observation(
            "k1",
            "agent",
            "h1",
            true,
            true,
            Some(&expected),
            false,
            &payload,
            len
        ),
        Ok(0)
    );
    assert!(validate_pending_observation(
        "k1",
        "agent",
        "h1",
        true,
        true,
        Some(&expected),
        false,
        &payload,
        len - 1
    )
    .is_err());
    assert!(validate_pending_observation(
        "k1",
        "agent",
        "h1",
        true,
        true,
        Some(&expected),
        true,
        &payload,
        1000
    )
    .is_err());

    // validate_receipt_account_match checks owner, invocation_id, and root_task_id
    assert!(validate_receipt_account_match(
        &admission,
        &json!({"owner_user_id": 7, "root_task_id": "root-1"})
    )
    .is_ok());
    assert!(validate_receipt_account_match(
        &admission,
        &json!({"owner_user_id": 7, "root_task_id": "other-root"})
    )
    .is_err());
}

#[test]
fn recovery_runtime_continuation_cancel_claim_and_boot_scan_contracts() {
    // parse_and_validate_resolve_args boundaries
    assert!(
        parse_and_validate_resolve_args("dg.run1.abcd", &json!("yes"), "approve", 100).is_err()
    );
    assert!(parse_and_validate_resolve_args("dg.run1.abcd", &json!("   "), "input", 100).is_err());
    assert!(
        parse_and_validate_resolve_args("dg.run1.abcd", &json!("a".repeat(11)), "input", 10)
            .is_err()
    );
    assert_eq!(
        parse_and_validate_resolve_args("ephemeral-1", &json!(true), "approve", 100).unwrap(),
        json!({"status": "not_durable"})
    );
    assert_eq!(
        parse_and_validate_resolve_args("dg.no_dot_here", &json!(true), "approve", 100).unwrap(),
        json!({"status": "invalid_id"})
    );
    assert_eq!(
        parse_and_validate_resolve_args("dg.run.1.hash", &json!(true), "approve", 100).unwrap(),
        json!({"status": "ok", "run_id": "run.1"})
    );

    // plan_continuation_resolution: idempotency, conflict, expiry, and cancel
    let node = json!({"id": "gate-1", "name": "Deploy Gate", "params": {"mode": "approve", "timeout_sec": 60}});
    let req = build_human_request("run-1", "key-1", &node, "ctx", "digest-1", 1000.0);
    let rid = req["request_id"].as_str().unwrap().to_owned();

    // Late user approval after expiry is rejected without persisting decision_answer
    let late_user = plan_continuation_resolution(
        &rid,
        &json!(true),
        "approve",
        "paused",
        std::slice::from_ref(&req),
        1060.0,
        "deadbeef",
    );
    assert_eq!(late_user["action"], "return");
    assert_eq!(late_user["value"], false);
    assert_eq!(late_user["expired"], true);

    // System expiry settlement (Value::Null answer) cancels & aborts cleanly
    let expired_plan = plan_continuation_resolution(
        &rid,
        &Value::Null,
        "approve",
        "paused",
        std::slice::from_ref(&req),
        1060.0,
        "deadbeef",
    );
    assert_eq!(expired_plan["action"], "claim");
    assert_eq!(expired_plan["resolved_request"]["resolution"], "cancelled");
    assert_eq!(expired_plan["record"]["result"]["aborted"], true);

    // Already resolved request returns idempotent bool matching previous decision
    let with_prev = vec![
        req.clone(),
        json!({"decision_request_id": rid, "decision_answer": true}),
    ];
    assert_eq!(
        plan_continuation_resolution(
            &rid,
            &json!(true),
            "approve",
            "running",
            &with_prev,
            1010.0,
            "cc"
        ),
        json!({"action": "return", "value": true})
    );
    assert_eq!(
        plan_continuation_resolution(
            &rid,
            &json!(false),
            "approve",
            "running",
            &with_prev,
            1010.0,
            "cc"
        ),
        json!({"action": "return", "value": false})
    );

    // plan_cancel_human_wait sets cancelled_by_owner=true and ignores notify events
    let cancelled = plan_cancel_human_wait(&req, "cafe").unwrap();
    assert_eq!(cancelled["resolved_request"]["cancelled_by_owner"], true);
    assert_eq!(cancelled["record"]["result"]["aborted"], true);
    assert!(
        plan_cancel_human_wait(&json!({"type": "human_request", "mode": "notify"}), "cafe")
            .is_none()
    );

    // scan_recovery_page & scan_claim_events
    let goal_fmts = vec!["tofu.chat-goal/v1".to_owned()];
    assert!(scan_recovery_page(
        &[json!({"type": "execution_recovery_claim", "successor_run_id": "r2"})],
        true,
        &goal_fmts
    )
    .is_err());
    assert!(scan_recovery_page(
        &[json!({"type": "execution_journal_start", "launch_metadata": {"format": "tofu.chat-goal/v1"}})],
        false,
        &goal_fmts
    )
    .is_err());
    let kept = scan_recovery_page(
        &[
            json!({"type": "step_delta", "chunk": "ignored"}),
            json!({"type": "execution_journal_start"}),
        ],
        false,
        &goal_fmts,
    )
    .unwrap();
    assert_eq!(kept.len(), 1);

    assert_eq!(
        scan_claim_events(
            &[
                json!({"type": "execution_recovery_claim", "successor_run_id": "r2"}),
                json!({"type": "execution_recovery_claim", "successor_run_id": "r2"}),
            ],
            ""
        )
        .unwrap(),
        "r2"
    );
    assert!(scan_claim_events(
        &[json!({"type": "execution_recovery_claim", "successor_run_id": "r3"})],
        "r2"
    )
    .is_err());

    // Continuity events & retryable storage codes
    assert!(is_retryable_storage_code("database_busy"));
    assert!(is_retryable_storage_code("database_timeout"));
    assert!(!is_retryable_storage_code("database_integrity"));
    let post_ack = build_continuity_post_resume_event(true, "succ-1");
    assert!(post_ack.get("reason").is_none());
    let post_wait = build_continuity_post_resume_event(false, "succ-1");
    assert_eq!(post_wait["reason"], "awaiting_successor_journal");

    let fail_retry = build_continuity_failure_event(true, &"e".repeat(400));
    assert_eq!(fail_retry["summary_key"], "deferred");
    assert_eq!(fail_retry["reason"].as_str().unwrap().chars().count(), 300);
    assert_eq!(fail_retry["event"]["retryable"], true);
    let fail_perm = build_continuity_failure_event(false, "fatal");
    assert_eq!(fail_perm["summary_key"], "refused");
    assert!(fail_perm["event"].get("retryable").is_none());
}

#[test]
fn runner_policy_routing_tools_child_projection_and_terminal_events() {
    // validate_runner_config rejects invalid policies and missing selected model
    assert!(validate_runner_config("handoff", "role_tier", "").is_ok());
    assert!(validate_runner_config("conversation", "selected", "gpt-5").is_ok());
    assert!(validate_runner_config("invalid", "role_tier", "").is_err());
    assert!(validate_runner_config("handoff", "invalid", "").is_err());
    assert!(validate_runner_config("handoff", "selected", "").is_err());

    // plan_model_route enforces selected authority, 256-char override cap, and resolver_kwargs
    let node_with_override = json!({"role": "coder", "params": {"model_override": "claude-4"}});
    assert!(plan_model_route(
        &node_with_override,
        "gpt-5",
        "selected",
        "prov-1",
        None,
        None,
        None,
        None
    )
    .is_err());
    let routed = plan_model_route(
        &node_with_override,
        "gpt-5",
        "role_tier",
        "prov-1",
        None,
        None,
        None,
        None,
    )
    .unwrap();
    assert_eq!(routed["resolved"], true);
    assert_eq!(routed["route"]["resolved_model"], "claude-4");

    let overlong_node = json!({"role": "coder", "params": {"model_override": "m".repeat(257)}});
    assert!(plan_model_route(
        &overlong_node,
        "gpt-5",
        "role_tier",
        "prov-1",
        None,
        None,
        None,
        None
    )
    .is_err());

    let dynamic = plan_model_route(
        &json!({"role": "researcher", "params": {"tier": "heavy"}}),
        "gpt-5",
        "role_tier",
        "prov-1",
        Some(7),
        Some(&json!("t-1")),
        Some("native-prov"),
        Some(&json!("t-native")),
    )
    .unwrap();
    assert_eq!(dynamic["resolved"], false);
    assert_eq!(dynamic["resolver_kwargs"]["provider_id"], "native-prov");
    assert_eq!(dynamic["resolver_kwargs"]["tenant_id"], "t-native");

    // validate_allowed_tools enforces null/<=128 items/1..=256 chars
    assert_eq!(validate_allowed_tools(&json!({})).unwrap(), Value::Null);
    assert_eq!(
        validate_allowed_tools(&json!({"params": {"tools": ["read_file", "rg"]}})).unwrap(),
        json!(["read_file", "rg"])
    );
    let too_many: Vec<Value> = (0..129).map(|i| json!(format!("t{i}"))).collect();
    assert!(validate_allowed_tools(&json!({"params": {"tools": too_many}})).is_err());
    assert!(validate_allowed_tools(&json!({"params": {"tools": [""]}})).is_err());
    assert!(validate_allowed_tools(&json!({"params": {"tools": ["x".repeat(257)]}})).is_err());
    assert!(validate_allowed_tools(&json!({"params": {"tools": "not-list"}})).is_err());

    // model_switched_event & project_child_event & project_completed_child
    let switched = model_switched_event(
        &json!("n1"),
        "coder",
        &json!("assistant"),
        "gpt-5",
        "claude-4",
        "coder",
        "heavy",
        &json!({"kind": "tier"}),
    );
    assert_eq!(switched["detailKey"], "stream.phase.modelRouted");
    assert_eq!(switched["model"], "claude-4");

    assert!(project_child_event(
        &json!({"type": "unknown"}),
        &json!("n1"),
        "r",
        &json!("assistant"),
        &json!({})
    )
    .is_empty());
    let phase_ev = project_child_event(
        &json!({"type": "phase", "phase": "", "detail": "working", "attempt": 2}),
        &json!("n1"),
        "coder",
        &json!("assistant"),
        &json!({}),
    );
    assert_eq!(phase_ev[0]["phase"], "working");
    assert_eq!(phase_ev[0]["attempt"], 2);

    assert_eq!(
        project_completed_child(&json!({}), "completed")["status"],
        "completed"
    );
    assert_eq!(
        project_completed_child(&json!({}), "interrupted")["status"],
        "cancelled"
    );
    assert_eq!(
        project_completed_child(&json!({}), "truncated")["status"],
        "stalled"
    );
    assert_eq!(
        project_completed_child(&json!({}), "failed")["status"],
        "failed"
    );

    // Launch, extraction, terminal events, closeout, sink, and adapter defaults
    assert_eq!(
        launch_task_projection("autopilot", "planning", "lbl")["_flow_phase"],
        "planning"
    );
    assert_eq!(
        launch_executor_policy("autopilot", "conversation")["loop_budget_policy"],
        BUDGET_POLICY_CHECKPOINT_EXTEND
    );
    assert_eq!(
        launch_executor_policy("flow", "conversation")["loop_budget_policy"],
        BUDGET_POLICY_BOUNDED
    );

    let msgs = vec![
        json!({"role": "user", "content": "first"}),
        json!({"role": "assistant", "content": "reply 1"}),
        json!({"role": "user", "content": "  "}),
        json!({"role": "assistant", "content": ""}),
    ];
    assert_eq!(final_assistant_text(&msgs, "fallback"), "reply 1");
    assert_eq!(final_assistant_text(&[], "fallback"), "fallback");
    assert_eq!(last_vu_user_content(&msgs), "first");

    let term = build_chat_terminal_events(
        3,
        "max_iterations",
        "incomplete",
        "flow",
        &json!({"category": "incomplete"}),
        &json!({"total_tokens": 50}),
        Some(&json!("err detail")),
        Some(&json!("gpt-5")),
    );
    assert_eq!(term["done"]["incomplete"], true);
    assert_eq!(term["done"]["error"], "err detail");
    assert_eq!(term["done"]["model"], "gpt-5");

    let unavail =
        unavailable_failure_spec(&json!({"orchestration_flow_id": "missing-1", "model": "m1"}));
    assert_eq!(unavail["envelope_args"]["kind"], "bad_request");

    let closeout = autopilot_closeout_plan(
        "task-1",
        "",
        "run-2",
        "success",
        "other",
        "short",
        "much longer report",
    );
    assert_eq!(closeout["reason"], "task_done");
    assert_eq!(closeout["goal_run_id"], "run-2");
    assert_eq!(closeout["has_full_report"], true);

    let iter_plan =
        sink_flow_iteration_plan(&json!({"iteration": 2, "turnRole": "critic"}), "reviewing");
    assert_eq!(iter_plan["phase"], "reviewing");
    assert_eq!(iter_plan["current_turn"]["turnRole"], "critic");

    assert_eq!(
        sink_finalize_turn(&json!({"discard": true, "content": "x"}), "prev", "th"),
        json!({"content": "", "thinking": ""})
    );
    assert_eq!(
        sink_finalize_turn(&json!({"content": ""}), "prev", "th"),
        json!({"content": "prev", "thinking": "th"})
    );
    assert_eq!(
        adapter_init_state("r1", false, "unknown")["projection"],
        "flow"
    );
}

#[test]
fn loop_engine_budget_replan_challenge_and_exit_reason_contracts() {
    let consts = loop_constants();
    assert_eq!(consts["MAX_REPLANS"], MAX_REPLANS);
    assert_eq!(
        consts["MAX_ZERO_DELIVERABLE_TURNS"],
        MAX_ZERO_DELIVERABLE_TURNS
    );
    assert!(validate_budget_policy(BUDGET_POLICY_BOUNDED).is_ok());
    assert!(validate_budget_policy(BUDGET_POLICY_CHECKPOINT_EXTEND).is_ok());
    assert!(validate_budget_policy("infinite").is_err());

    assert!(!should_inject_zero_deliverable(
        MAX_ZERO_DELIVERABLE_TURNS - 1
    ));
    assert!(should_inject_zero_deliverable(MAX_ZERO_DELIVERABLE_TURNS));

    // init_loop_state clamps window to min(max_iterations, configured_cap).max(1)
    let init = init_loop_state("loop-1", Some("planner-1"), 0, 10, BUDGET_POLICY_BOUNDED).unwrap();
    assert_eq!(init["state"]["window"], 1);
    let init2 = init_loop_state("loop-1", Some("planner-1"), 10, 5, BUDGET_POLICY_BOUNDED).unwrap();
    assert_eq!(init2["state"]["window"], 5);

    // Virtual user stop evidence gates: missing remaining, remaining > 0, vacuous stop
    let mut state = init2["state"].clone();
    state["iteration"] = json!(1);
    let missing = evaluate_iteration(
        &state,
        "virtual_user",
        "stop",
        None,
        None,
        None,
        None,
        0,
        0,
        false,
        0,
    )
    .unwrap();
    assert_eq!(missing["action"], "continue");
    assert_eq!(
        missing["events"][0]["type"],
        "goal_completion_evidence_missing"
    );

    let rem_pos = evaluate_iteration(
        &state,
        "virtual_user",
        "stop",
        None,
        Some(2),
        Some(1),
        Some(1),
        1,
        0,
        false,
        0,
    )
    .unwrap();
    assert_eq!(rem_pos["action"], "continue");
    assert_eq!(rem_pos["events"][0]["reason"], "remaining");

    let vacuous = evaluate_iteration(
        &state,
        "virtual_user",
        "stop",
        None,
        Some(0),
        Some(0),
        Some(0),
        0,
        0,
        false,
        0,
    )
    .unwrap();
    assert_eq!(vacuous["action"], "continue");
    assert_eq!(vacuous["events"][0]["reason"], "vacuous");
    assert_eq!(vacuous["state"]["stop_challenged"], true);

    // Second stop after challenge succeeds and breaks.
    let stop_ok = evaluate_iteration(
        &vacuous["state"],
        "virtual_user",
        "stop",
        None,
        Some(0),
        Some(0),
        Some(0),
        0,
        0,
        false,
        0,
    )
    .unwrap();
    assert_eq!(stop_ok["action"], "break");
    assert_eq!(stop_ok["exit_reason"], "stop");

    // Blocked justification boundary: 79 chars rejected as vacuous, 80 chars challenged, next breaks vu_blocked
    let short_blocked = evaluate_iteration(
        &state,
        "virtual_user",
        "blocked",
        None,
        Some(1),
        Some(0),
        Some(0),
        0,
        GOAL_BLOCKED_MIN_JUSTIFICATION_CHARS - 1,
        false,
        0,
    )
    .unwrap();
    assert_eq!(short_blocked["events"][0]["reason"], "vacuous");
    assert_eq!(short_blocked["state"]["blocked_challenged"], false);

    let min_blocked = evaluate_iteration(
        &state,
        "virtual_user",
        "blocked",
        None,
        Some(1),
        Some(0),
        Some(0),
        0,
        GOAL_BLOCKED_MIN_JUSTIFICATION_CHARS,
        false,
        0,
    )
    .unwrap();
    assert_eq!(min_blocked["events"][0]["reason"], "challenged");
    assert_eq!(min_blocked["state"]["blocked_challenged"], true);

    let confirmed_blocked = evaluate_iteration(
        &min_blocked["state"],
        "virtual_user",
        "blocked",
        None,
        Some(1),
        Some(0),
        Some(0),
        0,
        GOAL_BLOCKED_MIN_JUSTIFICATION_CHARS,
        false,
        0,
    )
    .unwrap();
    assert_eq!(confirmed_blocked["action"], "break");
    assert_eq!(confirmed_blocked["exit_reason"], "vu_blocked");

    // Replan exhaustion & finalize_exit_reason mapping
    let mut replan_state = state.clone();
    replan_state["replans"] = json!(MAX_REPLANS);
    let exhausted = evaluate_iteration(
        &replan_state,
        "critic",
        "planner",
        Some("defect"),
        None,
        None,
        None,
        0,
        0,
        true,
        0,
    )
    .unwrap();
    assert_eq!(exhausted["action"], "continue");
    assert_eq!(exhausted["state"]["replan_exhausted"], true);
    assert_eq!(exhausted["state"]["strategy_nudged"], true);
    assert_eq!(
        finalize_exit_reason(&exhausted["state"]),
        "replan_exhausted"
    );
}

#[test]
fn engine_runtime_fanout_branch_and_human_gate_contracts() {
    let fail = parallel_branch_failure("b-1", "RuntimeError", "boom");
    assert_eq!(
        fail["output_marker"],
        "[branch b-1 FAILED: RuntimeError: boom]"
    );
    assert_eq!(fail["envelope_args"]["retryable"], false);

    let mut labels = Map::new();
    labels.insert("e1".into(), json!("approve"));
    labels.insert("e2".into(), json!("reject"));
    let spec = branch_classifier_spec(
        "br-1",
        &json!({"name": "Gate", "params": {"classifier": "critic"}}),
        "summary",
        &labels,
    );
    assert_eq!(spec["id"], "br-1__classifier");
    assert_eq!(spec["params"]["tier"], "light");
    assert!(spec["params"]["objective"]
        .as_str()
        .unwrap()
        .contains("'approve', 'reject'"));

    // fanout_prepare builds planner node when specs_json absent, omits when provided
    let prep_plan = fanout_prepare(&json!({"id": "fo-1", "params": {}}), "scope-a", "fb");
    assert!(prep_plan["planner_node"].is_object());
    assert_eq!(
        prep_plan["scope"],
        fanout_prepare(&json!({"id": "fo-1", "params": {}}), "scope-a", "fb")["scope"]
    );
    let prep_static = fanout_prepare(
        &json!({"id": "fo-1", "params": {"specs_json": "[{\"id\":\"a\"}]"}}),
        "",
        "fb-1",
    );
    assert_eq!(prep_static["scope"], "fo-1:fb-1");
    assert!(prep_static["planner_node"].is_null());

    let built = fanout_build_nodes(
        "fo-1:fb-1",
        &[
            json!({"id": "t1", "role": "coder", "objective": "fix", "model_override": "m1", "tools": ["rg"]}),
            json!("ignored-non-object"),
        ],
    );
    assert_eq!(built["t1"]["id"], "fo-1:fb-1:t1");
    assert_eq!(built["t1"]["params"]["model_override"], "m1");
    assert_eq!(built["t1"]["params"]["tools"], json!(["rg"]));

    let mut outs = Map::new();
    outs.insert("t1".into(), json!("done 1"));
    let fin = fanout_finalize("fo-1", "fo-1:fb-1", "prior", &["t1".to_owned()], &outs);
    assert_eq!(fin["next_context"], "prior\n\n[t1]\ndone 1");
    assert_eq!(fin["complete_event"]["type"], "fanout_complete");

    // Human gate timeout parsing, prepare, request ID, and resolve contracts
    assert_eq!(
        parse_approval_timeout(&Value::Null),
        DEFAULT_HUMAN_APPROVAL_TIMEOUT
    );
    assert_eq!(
        parse_approval_timeout(&json!("")),
        DEFAULT_HUMAN_APPROVAL_TIMEOUT
    );
    assert_eq!(
        parse_approval_timeout(&json!("bad")),
        DEFAULT_HUMAN_APPROVAL_TIMEOUT
    );
    assert_eq!(parse_approval_timeout(&json!(" 90 ")), 90);
    assert_eq!(parse_approval_timeout(&json!(true)), 1);

    let notify_prep = human_gate_prepare(
        &json!({"id": "h1", "name": "FYI", "params": {"mode": "notify", "prompt": "  hello  "}}),
    );
    assert_eq!(notify_prep["notify_event"]["type"], "human_notify");
    assert_eq!(notify_prep["prompt"], "hello");

    let approve_prep = human_gate_prepare(&json!({"id": "h2", "params": {"mode": "approve"}}));
    assert!(approve_prep["notify_event"].is_null());
    assert_eq!(approve_prep["label"], "Human");

    let req_id = human_gate_request_id("run1", "node/with spaces", 3);
    assert!(req_id.starts_with("orch_run1_node-with-spaces-"));
    assert!(req_id.ends_with("_3"));
    let req_ev = human_gate_build_request(&json!("h2"), "Human", "approve", "Approve?", &req_id);
    assert_eq!(req_ev["type"], "human_request");
    assert_eq!(req_ev["request_id"], req_id);

    // Cancelled approval overrides approved_in=true and sets aborted=true
    let cancelled = human_gate_resolve(
        &json!("h2"),
        "Human",
        "approve",
        &req_id,
        "ctx",
        true,
        None,
        true,
    );
    assert_eq!(cancelled["aborted"], true);
    assert_eq!(cancelled["resolved_event"]["resolution"], "cancelled");
    assert_eq!(cancelled["resolved_event"]["approved"], false);

    // Input gate on empty context formats without leading blank lines
    let answered = human_gate_resolve(
        &json!("h2"),
        "Reviewer",
        "input",
        &req_id,
        "",
        false,
        Some("ship it"),
        false,
    );
    assert_eq!(answered["aborted"], false);
    assert_eq!(
        answered["context"],
        "[Human input \u{2014} Reviewer]\nship it"
    );
}
