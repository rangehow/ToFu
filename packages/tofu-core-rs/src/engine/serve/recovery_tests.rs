use super::*;
use crate::engine::checkpoint::message_json;
use serde_json::json;

fn sample_lineage() -> AcceptedRecoveryLineage {
    AcceptedRecoveryLineage {
        owner_user_id: 7,
        conversation_id: "conv-1".into(),
        turn_id: "turn-1".into(),
        successor_attempt_id: "att-2".into(),
        successor_task_id: "conversation-attempt:att-2".into(),
        successor_operation: "continue".into(),
        source_attempt_id: "att-1".into(),
        source_task_id: "task-1".into(),
        source_status: "interrupted".into(),
        source_cause: "server_restart".into(),
        source_inherits_working_view: false,
    }
}

/// The same source Attempt, but one that itself resumed from a checkpoint
/// (`_resumeSource` present): its view began with its predecessor's rounds
/// and prose, which its own task log never recorded.
fn resumed_lineage() -> AcceptedRecoveryLineage {
    AcceptedRecoveryLineage {
        source_inherits_working_view: true,
        ..sample_lineage()
    }
}

/// Task log of a resumed source: two tool rounds of its own plus the prose it
/// streamed itself. `trailing` adds prose streamed after its last boundary.
fn resumed_source_events(trailing: bool) -> Vec<Value> {
    let mut rows = vec![
        json!({"sequence": 1, "event": {"type": "round_start", "roundNum": 1}}),
        json!({"sequence": 2, "event": {"type": "delta", "content": "Own prose. "}}),
        json!({"sequence": 3, "event": {"type": "tool_complete", "roundNum": 1, "toolCallId": "c21", "toolName": "write_file", "toolContent": "OWN-21", "isError": false}}),
        json!({"sequence": 4, "event": {"type": "round_end", "roundNum": 1, "reason": "tool_calls"}}),
        json!({"sequence": 5, "event": {"type": "round_start", "roundNum": 2}}),
        json!({"sequence": 6, "event": {"type": "tool_complete", "roundNum": 2, "toolCallId": "c22", "toolName": "read_file", "toolContent": "OWN-22", "isError": false}}),
        json!({"sequence": 7, "event": {"type": "round_end", "roundNum": 2, "reason": "tool_calls"}}),
    ];
    if trailing {
        rows.push(
            json!({"sequence": 8, "event": {"type": "delta", "content": "Trailing prose. "}}),
        );
    }
    rows
}

/// Checkpoint view of [`resumed_source_events`]: the two rounds its
/// predecessor committed, then the two rounds the source settled itself.
/// `own_tail` is the view's claim about those own rounds.
fn resumed_source_archive(execution_content: &str, own_tail: [(&str, &str, &str); 2]) -> Value {
    let assistant_call = |id: &str, name: &str| {
        let mut assistant = Message::text(Role::Assistant, "");
        assistant.tool_calls.push(ToolCall {
            id: id.into(),
            name: name.into(),
            arguments: "{}".into(),
        });
        assistant
    };
    json!({
        "archive": {
            "id": "arch-1",
            "convId": "conv-1",
            "resultStatus": "completed",
            "receipt": {
                "status": "completed",
                "implementation": CHECKPOINT_IMPLEMENTATION,
                "trigger": "checkpoint",
                "turnId": "turn-1",
                "attemptId": "att-1",
                "resumeWitness": {
                    "version": 1,
                    "turnId": "turn-1",
                    "toolRoundCount": 4,
                    "executionDigest": resume_execution_digest(execution_content, ""),
                }
            }
        },
        "postMessages": [
            message_json(&Message::text(Role::User, "write")),
            message_json(&assistant_call("c11", "write_file")),
            message_json(&Message::tool_result("c11", "INHERITED-11")),
            message_json(&assistant_call("c12", "read_file")),
            message_json(&Message::tool_result("c12", "INHERITED-12")),
            message_json(&assistant_call(own_tail[0].0, own_tail[0].1)),
            message_json(&Message::tool_result(own_tail[0].0, own_tail[0].2)),
            message_json(&assistant_call(own_tail[1].0, own_tail[1].1)),
            message_json(&Message::tool_result(own_tail[1].0, own_tail[1].2)),
        ]
    })
}

fn strict_expectations() -> CheckpointPolicyExpectations {
    CheckpointPolicyExpectations {
        forbid_uncertain_effects: true,
        ..Default::default()
    }
}

fn sample_source_events() -> Vec<Value> {
    vec![
        json!({"sequence": 1, "event": {"type": "round_start", "roundNum": 1}}),
        json!({"sequence": 2, "event": {"type": "delta", "content": "Writing. "}}),
        json!({"sequence": 3, "event": {"type": "tool_start", "roundNum": 1, "toolName": "write_file", "query": "{}"}}),
        json!({"sequence": 4, "event": {"type": "delta_reset", "roundNum": 1}}),
        json!({"sequence": 5, "event": {"type": "tool_effect", "roundNum": 1, "toolCallId": "c1", "toolName": "write_file", "executionEffect": {"operationId": "op-1", "state": "entered", "recovery": "reconcile", "scope": "attempt"}}}),
        json!({"sequence": 6, "event": {"type": "tool_effect", "roundNum": 1, "toolCallId": "c1", "toolName": "write_file", "executionEffect": {"operationId": "op-1", "state": "returned", "recovery": "reconcile", "scope": "attempt"}, "toolContent": "WROTE", "isError": false}}),
        json!({"sequence": 7, "event": {"type": "tool_complete", "roundNum": 1, "toolCallId": "c1", "toolName": "write_file", "toolContent": "WROTE", "isError": false}}),
        json!({"sequence": 8, "event": {"type": "round_end", "roundNum": 1, "reason": "tool_calls"}}),
    ]
}

fn sample_archive(content: &str, tool_result: &str) -> Value {
    let mut assistant = Message::text(Role::Assistant, "");
    assistant.tool_calls.push(ToolCall {
        id: "c1".into(),
        name: "write_file".into(),
        arguments: "{}".into(),
    });
    json!({
        "archive": {
            "id": "arch-1",
            "convId": "conv-1",
            "resultStatus": "completed",
            "receipt": {
                "status": "completed",
                "implementation": CHECKPOINT_IMPLEMENTATION,
                "trigger": "checkpoint",
                "turnId": "turn-1",
                "attemptId": "att-1",
                "resumeWitness": {
                    "version": 1,
                    "turnId": "turn-1",
                    "toolRoundCount": 1,
                    "executionDigest": resume_execution_digest(content, ""),
                    "policyDigest": "policy-abc",
                    "historyDigest": "history-xyz",
                }
            }
        },
        "postMessages": [
            message_json(&Message::text(Role::User, "write")),
            message_json(&assistant),
            message_json(&Message::tool_result("c1", tool_result)),
        ]
    })
}

#[test]
fn valid_checkpoint_and_lineage_pass_fail_closed_validation() {
    let lineage = sample_lineage();
    let summary = summarize_source_task_log(&sample_source_events()).unwrap();
    let archive = sample_archive("", "WROTE");
    let expectations = CheckpointPolicyExpectations {
        policy_digest: Some("policy-abc".into()),
        history_digest: Some("history-xyz".into()),
        tool_prefix_digest: None,
        forbid_uncertain_effects: true,
    };
    let validated =
        validate_checkpoint_view(&lineage, "arch-1", &archive, &summary, None, &expectations)
            .unwrap();
    assert_eq!(validated.tool_round_count, 1);
    assert_eq!(validated.messages.len(), 3);
    assert_eq!(validated.settled_tools.len(), 1);
    assert_eq!(validated.committed_content, "");
}

#[test]
fn rewound_checkpoint_revalidates_archived_boundary_and_source_draft() {
    let lineage = sample_lineage();
    let mut events = sample_source_events();
    events.extend([
        json!({"type":"round_start","roundNum":2}),
        json!({"type":"delta","content":"Draft after checkpoint","thinking":"unfinished reasoning"}),
        json!({"type":"round_end","roundNum":2,"reason":"complete"}),
    ]);
    let summary = summarize_source_task_log(&events).unwrap();
    let rolled = json!({"content":"","thinking":"","rolledBack":[{
        "attemptId":"att-1","content":"Draft after checkpoint","thinking":"unfinished reasoning",
    }]});
    validate_attended_rewind(rolled.as_object().unwrap(), &lineage, &summary).unwrap();
    for change in ["different text", ""] {
        let mut wrong = rolled.clone();
        wrong["rolledBack"][0]["content"] = json!(change);
        assert_eq!(
            validate_attended_rewind(wrong.as_object().unwrap(), &lineage, &summary)
                .unwrap_err()
                .code,
            RecoveryRefusalCode::CheckpointPresentationMismatch
        );
    }
    let mut wrong_source = rolled.clone();
    wrong_source["rolledBack"][0]["attemptId"] = json!("another-attempt");
    assert!(
        validate_attended_rewind(wrong_source.as_object().unwrap(), &lineage, &summary).is_err()
    );
    let expectations = CheckpointPolicyExpectations {
        policy_digest: Some("policy-abc".into()),
        history_digest: Some("history-xyz".into()),
        tool_prefix_digest: None,
        forbid_uncertain_effects: true,
    };
    assert_eq!(
        validate_checkpoint_view_for_recovery(
            &lineage,
            "arch-1",
            &sample_archive("", "WROTE"),
            &summary,
            None,
            &expectations,
            true,
            None,
        )
        .unwrap()
        .tool_round_count,
        1
    );
    assert_eq!(
        validate_checkpoint_view_for_recovery(
            &lineage,
            "arch-1",
            &sample_archive("Draft after checkpoint", "WROTE"),
            &summary,
            None,
            &expectations,
            true,
            None,
        )
        .unwrap_err()
        .code,
        RecoveryRefusalCode::CheckpointPresentationMismatch
    );

    // Multi-hop rewound checkpoint: source inherited 1 tool round from its
    // predecessor and committed 1 own tool round (total=2, attempt_tool_rounds=1).
    let mut multi_hop = lineage.clone();
    multi_hop.source_inherits_working_view = true;
    let multi_archive = checkpoint_archive_with_pairs(
        "arch-multi",
        "att-1",
        "",
        "",
        &[
            ("c-prev", "read_file", "OLD"),
            ("c1", "write_file", "WROTE"),
        ],
    );
    let multi_validated = validate_checkpoint_view_for_recovery(
        &multi_hop,
        "arch-multi",
        &multi_archive,
        &summary,
        None,
        &CheckpointPolicyExpectations::default(),
        true,
        Some(1),
    )
    .expect("multi-hop rewound checkpoint with verified inherited prefix must validate");
    assert_eq!(multi_validated.tool_round_count, 2);
    assert_eq!(multi_validated.attempt_tool_rounds, 1);

    // Single-hop (source_inherits_working_view == false) MUST still reject extra rounds.
    assert_eq!(
        validate_checkpoint_view_for_recovery(
            &lineage,
            "arch-multi",
            &multi_archive,
            &summary,
            None,
            &CheckpointPolicyExpectations::default(),
            true,
            None,
        )
        .unwrap_err()
        .code,
        RecoveryRefusalCode::CheckpointToolPrefixMismatch
    );
}

#[test]
fn tampered_checkpoint_fields_fail_closed_with_exact_refusal_codes() {
    let lineage = sample_lineage();
    let summary = summarize_source_task_log(&sample_source_events()).unwrap();
    let expectations = CheckpointPolicyExpectations {
        policy_digest: Some("policy-abc".into()),
        history_digest: Some("history-xyz".into()),
        tool_prefix_digest: None,
        forbid_uncertain_effects: true,
    };

    // Tampered tool output
    let err = validate_checkpoint_view(
        &lineage,
        "arch-1",
        &sample_archive("", "TAMPERED"),
        &summary,
        None,
        &expectations,
    )
    .unwrap_err();
    assert_eq!(err.code, RecoveryRefusalCode::CheckpointToolPrefixMismatch);

    // Tampered executionDigest (presentation mismatch)
    let err = validate_checkpoint_view(
        &lineage,
        "arch-1",
        &sample_archive("forged prose", "WROTE"),
        &summary,
        None,
        &expectations,
    )
    .unwrap_err();
    assert_eq!(
        err.code,
        RecoveryRefusalCode::CheckpointPresentationMismatch
    );

    // Policy digest mismatch
    let mut wrong_policy = expectations.clone();
    wrong_policy.policy_digest = Some("policy-other".into());
    let err = validate_checkpoint_view(
        &lineage,
        "arch-1",
        &sample_archive("", "WROTE"),
        &summary,
        None,
        &wrong_policy,
    )
    .unwrap_err();
    assert_eq!(err.code, RecoveryRefusalCode::CheckpointPolicyMismatch);

    // History digest mismatch
    let mut wrong_history = expectations.clone();
    wrong_history.history_digest = Some("history-other".into());
    let err = validate_checkpoint_view(
        &lineage,
        "arch-1",
        &sample_archive("", "WROTE"),
        &summary,
        None,
        &wrong_history,
    )
    .unwrap_err();
    assert_eq!(err.code, RecoveryRefusalCode::CheckpointHistoryMismatch);

    // Pending / uncompleted archive
    let mut pending = sample_archive("", "WROTE");
    pending["archive"]["resultStatus"] = json!("pending");
    let err = validate_checkpoint_view(&lineage, "arch-1", &pending, &summary, None, &expectations)
        .unwrap_err();
    assert_eq!(err.code, RecoveryRefusalCode::CheckpointNotCompleted);

    // Open tool batch in postMessages
    let mut open = sample_archive("", "WROTE");
    open["postMessages"].as_array_mut().unwrap().pop();
    let err = validate_checkpoint_view(&lineage, "arch-1", &open, &summary, None, &expectations)
        .unwrap_err();
    assert_eq!(err.code, RecoveryRefusalCode::CheckpointBoundaryInvalid);
}

/// The source Attempt of a crash/restart recovery: one mutating call entered
/// its handler and the restart destroyed the process before it returned.
fn restart_interrupted_source_events(call_id: &str, op_id: &str) -> Vec<Value> {
    vec![
        json!({"sequence": 1, "event": {"type": "round_start", "roundNum": 1}}),
        json!({"sequence": 2, "event": {"type": "tool_start", "roundNum": 1, "toolCallId": call_id, "toolName": "run_command", "query": "$ ./deploy", "toolArgs": "{\"command\":\"./deploy\"}", "tStart": 1_700_000_000_000.0f64}}),
        json!({"sequence": 3, "event": {"type": "tool_effect", "roundNum": 1, "toolCallId": call_id, "toolName": "run_command", "executionEffect": {"operationId": op_id, "state": "entered", "recovery": "reconcile", "scope": "attempt"}}}),
    ]
}

fn empty_tool_checkpoint() -> Value {
    json!({
        "archive": {
            "id": "arch-0",
            "convId": "conv-1",
            "resultStatus": "completed",
            "receipt": {
                "status": "completed",
                "implementation": CHECKPOINT_IMPLEMENTATION,
                "trigger": "checkpoint",
                "turnId": "turn-1",
                "attemptId": "att-1",
                "resumeWitness": {
                    "version": 1,
                    "turnId": "turn-1",
                    "toolRoundCount": 0,
                    "executionDigest": resume_execution_digest("", ""),
                }
            }
        },
        "postMessages": [message_json(&Message::text(Role::User, "write"))]
    })
}

fn uncertain_expectations() -> CheckpointPolicyExpectations {
    CheckpointPolicyExpectations {
        forbid_uncertain_effects: true,
        ..Default::default()
    }
}

/// The incident: a worker's mutating call was killed by a restart. Its
/// committed work must continue, the killed call must settle `unknown`
/// under the named restart, and the attempt must not settle `failed`.
#[test]
fn restart_interrupted_mutating_effect_settles_unknown_and_keeps_committed_work() {
    for (cause, label) in [
        ("planned_restart", "planned restart"),
        ("server_restart", "server restart"),
    ] {
        let mut lineage = sample_lineage();
        lineage.source_cause = cause.into();
        let summary =
            summarize_source_task_log(&restart_interrupted_source_events("call-7", "op-7"))
                .unwrap();
        assert_eq!(summary.unsettled_entered_effects.len(), 1);

        let validated = validate_checkpoint_view(
            &lineage,
            "arch-0",
            &empty_tool_checkpoint(),
            &summary,
            None,
            &uncertain_expectations(),
        )
        .unwrap_or_else(|err| panic!("{cause} must be attributable, refused: {err:?}"));

        // The killed call is settled `unknown` under the cause that cut it,
        // with the durable identity the source committed before entry.
        assert_eq!(validated.interrupted_effects.len(), 1);
        let interrupted = &validated.interrupted_effects[0];
        assert_eq!(interrupted.call_id, "call-7");
        assert_eq!(interrupted.tool_name, "run_command");
        assert_eq!(interrupted.operation_id, "op-7");
        assert_eq!(interrupted.cause, cause);
        assert_eq!(interrupted.arguments, "{\"command\":\"./deploy\"}");
        assert_eq!(interrupted.started_at_ms, Some(1_700_000_000_000));

        let receipt: Value = serde_json::from_str(&interrupted.receipt()).unwrap();
        assert_eq!(receipt["code"], json!("tool_effect_unknown"));
        assert_eq!(receipt["status"], json!("error"));
        assert_eq!(receipt["cause"], json!(cause));
        assert_eq!(receipt["operationId"], json!("op-7"));
        assert_eq!(receipt["retryable"], json!(false));
        let message = receipt["message"].as_str().unwrap();
        assert!(message.contains(label), "{message}");
        assert!(message.contains("run_command"), "{message}");
        assert!(message.contains("unknown"), "{message}");

        // The committed presentation still continues: nothing was discarded.
        assert_eq!(validated.messages.len(), 1);
        assert!(validated.settled_tools.is_empty());
    }
}

/// Only a restart and a durably identified effect are attributable. A
/// person's stop, or an effect with no durable identity, stays a refusal:
/// there the outcome is genuinely unknown and must be reported as such.
#[test]
fn unattributed_or_traceless_mutating_effect_still_fails_closed() {
    // (a) no restart names the interruption
    let mut stopped = sample_lineage();
    stopped.source_cause = "user_abort".into();
    let summary =
        summarize_source_task_log(&restart_interrupted_source_events("call-7", "op-7")).unwrap();
    let err = validate_checkpoint_view(
        &stopped,
        "arch-0",
        &empty_tool_checkpoint(),
        &summary,
        None,
        &uncertain_expectations(),
    )
    .unwrap_err();
    assert_eq!(err.code, RecoveryRefusalCode::UncertainToolEffect);
    assert!(
        err.detail.contains("no restart names this interruption"),
        "{err:?}"
    );

    // (b) a restart, but the effect carries no durable call/operation identity
    let lineage = sample_lineage();
    let summary =
        summarize_source_task_log(&restart_interrupted_source_events("call-8", "")).unwrap();
    assert_eq!(summary.unsettled_entered_effects.len(), 1);
    let err = validate_checkpoint_view(
        &lineage,
        "arch-0",
        &empty_tool_checkpoint(),
        &summary,
        None,
        &uncertain_expectations(),
    )
    .unwrap_err();
    assert_eq!(err.code, RecoveryRefusalCode::UncertainToolEffect);
    assert!(
        err.detail.contains("no durable call/operation identity"),
        "{err:?}"
    );
}

/// The attribution itself: the receipt never claims the effect landed and
/// never claims it did not.
#[test]
fn interrupted_effect_receipt_names_the_cause_and_never_claims_success() {
    let effect = InterruptedEffect {
        call_id: "call-9".into(),
        tool_name: "write_file".into(),
        operation_id: "op-9".into(),
        cause: "planned_restart".into(),
        arguments: "{\"path\":\"a.txt\"}".into(),
        started_at_ms: None,
    };
    let receipt: Value = serde_json::from_str(&effect.receipt()).unwrap();
    assert_eq!(receipt["code"], json!("tool_effect_unknown"));
    assert_eq!(receipt["nextAction"], json!("verify_effect_before_retry"));
    assert!(!receipt.as_object().unwrap().contains_key("isError"));

    let event = effect.settlement_event(3);
    assert_eq!(event["executionEffect"]["state"], json!("unknown"));
    assert_eq!(event["executionEffect"]["operationId"], json!("op-9"));
    assert_eq!(event["isError"], json!(true));
    assert_eq!(event["roundNum"], json!(3));
    assert_eq!(event["toolArgs"], json!("{\"path\":\"a.txt\"}"));
    // A traceless start time is simply absent, never invented.
    assert!(receipt["message"].as_str().unwrap().contains("write_file"));
}

/// Settlement writes the unknown down: one durable row, one transcript
/// pair that keeps the resumed view a protocol-valid boundary, and a
/// refusal when the row cannot be committed.
#[test]
fn settled_interrupted_effect_is_durable_and_keeps_the_transcript_boundary() {
    use crate::engine::memory_store::{MemoryStore, OP_TOOL_SETTLEMENT};

    let store = MemoryStore::new();
    let effect = InterruptedEffect {
        call_id: "call-7".into(),
        tool_name: "write_file".into(),
        operation_id: "op-7".into(),
        cause: "server_restart".into(),
        arguments: "{\"path\":\"a.txt\"}".into(),
        started_at_ms: Some(1_700_000_000_000),
    };
    let round = interrupted_round(&json!({"resumeWitness": {"toolRoundCount": 1}}));
    assert_eq!(round, 2);
    let mut transcript = vec![Message::text(Role::User, "finish the migration")];
    settle_interrupted_effects(
        &store,
        std::slice::from_ref(&effect),
        round,
        &mut transcript,
    )
    .unwrap();

    let settlements = store.settlements();
    assert_eq!(settlements.len(), 1, "{settlements:?}");
    assert_eq!(settlements[0]["type"], json!("tool_effect"));
    assert_eq!(settlements[0]["executionEffect"]["state"], json!("unknown"));
    assert_eq!(
        settlements[0]["executionEffect"]["recovery"],
        json!("reconcile")
    );
    assert_eq!(settlements[0]["roundNum"], json!(2));
    assert_eq!(settlements[0]["toolCallId"], json!("call-7"));
    assert_eq!(settlements[0]["toolArgs"], json!("{\"path\":\"a.txt\"}"));
    assert_eq!(settlements[0]["isError"], json!(true));

    assert_eq!(transcript.len(), 3, "{transcript:?}");
    assert_eq!(transcript[1].role, Role::Assistant);
    assert_eq!(transcript[1].tool_calls[0].id, "call-7");
    assert_eq!(transcript[2].role, Role::Tool);
    assert_eq!(transcript[2].tool_call_id.as_deref(), Some("call-7"));
    assert_eq!(transcript[2].content, settlements[0]["toolContent"]);
    assert!(
        is_protocol_valid_boundary(&transcript),
        "the receipt pair must close its batch so a checkpoint can save: {transcript:?}"
    );

    // A refused settlement write must not append a receipt it did not durably record.
    store.fail_next(
        OP_TOOL_SETTLEMENT,
        1,
        crate::engine::ports::StoreError {
            code: "storage_unavailable".into(),
            message: "settlement write refused".into(),
            transient: false,
            not_dispatched: false,
        },
    );
    let mut unrecorded = vec![Message::text(Role::User, "finish the migration")];
    let refused = settle_interrupted_effects(
        &store,
        std::slice::from_ref(&effect),
        round,
        &mut unrecorded,
    )
    .unwrap_err();
    assert_eq!(refused.code, RecoveryRefusalCode::UncertainToolEffect);
    assert!(
        refused.detail.contains("call-7"),
        "the refusal names the effect: {}",
        refused.detail
    );
    assert_eq!(unrecorded.len(), 1, "{unrecorded:?}");
}

#[test]
fn lineage_refuses_active_source_forged_resume_source_and_superseded_turn() {
    let succ = json!({
        "attemptId": "att-2",
        "taskId": "conversation-attempt:att-2",
        "turnId": "turn-1",
        "conversationId": "conv-1",
        "operation": "continue",
        "status": "running",
        "config": {
            "_resumeSource": {
                "attemptId": "att-1",
                "taskId": "task-1",
                "status": "interrupted",
                "cause": "server_restart",
            }
        }
    });
    let src_retired = json!({
        "attemptId": "att-1",
        "taskId": "task-1",
        "turnId": "turn-1",
        "conversationId": "conv-1",
        "status": "interrupted",
    });
    let turn_ok = json!({
        "turnId": "turn-1",
        "conversationId": "conv-1",
        "currentAttemptId": "att-2",
        "status": "running",
    });

    let target = SuccessorLineageTarget {
        owner_user_id: 7,
        conversation_id: "conv-1",
        turn_id: "turn-1",
        successor_attempt_id: "att-2",
        successor_task_id: "conversation-attempt:att-2",
    };

    // Happy path
    let lineage = validate_accepted_successor_lineage(target, &succ, &src_retired, &turn_ok)
        .expect("valid retired source and matching successor must pass lineage validation");
    assert_eq!(lineage.source_attempt_id, "att-1");

    // Active source refused
    let mut src_running = src_retired.clone();
    src_running["status"] = json!("running");
    let err =
        validate_accepted_successor_lineage(target, &succ, &src_running, &turn_ok).unwrap_err();
    assert_eq!(err.code, RecoveryRefusalCode::SourceAttemptStillActive);

    // Superseded turn refused
    let mut turn_superseded = turn_ok.clone();
    turn_superseded["currentAttemptId"] = json!("att-3");
    let err = validate_accepted_successor_lineage(target, &succ, &src_retired, &turn_superseded)
        .unwrap_err();
    assert_eq!(err.code, RecoveryRefusalCode::SuccessorSuperseded);

    // Missing _resumeSource refused
    let mut succ_no_source = succ.clone();
    succ_no_source["config"] = json!({});
    let err = validate_accepted_successor_lineage(target, &succ_no_source, &src_retired, &turn_ok)
        .unwrap_err();
    assert_eq!(err.code, RecoveryRefusalCode::SuccessorLineageMismatch);
}

#[test]
fn checkpoint_validation_ignores_gateway_child_events_and_orders_mixed_round_by_tool_start() {
    // Reproduces Global Router turn 5484363b: one round declares
    // `[search_tools (ReadOnly), execute (Mutating)]`; inside `execute`, a
    // gateway child `report_to_user` (`...__gw_8700000_0`) emits
    // `tool_start(parentToolCallId)`, `tool_effect` (even without
    // `parentToolCallId`, matching already-persisted logs), and
    // `tool_complete(parentToolCallId)`, AND `execute`'s direct
    // `tool_effect(returned)` commits before `search_tools`'s buffered
    // `tool_complete`.
    let lineage = sample_lineage();
    let events = vec![
        json!({"sequence": 1, "event": {"type": "round_start", "roundNum": 1}}),
        json!({"sequence": 2, "event": {"type": "tool_start", "roundNum": 1, "toolCallId": "call_search", "toolName": "search_tools", "toolArgs": "{}"}}),
        json!({"sequence": 3, "event": {"type": "tool_start", "roundNum": 2, "toolCallId": "call_exec", "toolName": "execute", "toolArgs": "{}"}}),
        json!({"sequence": 4, "event": {"type": "tool_effect", "roundNum": 2, "toolCallId": "call_exec", "toolName": "execute", "executionEffect": {"operationId": "op-exec", "state": "entered", "recovery": "reconcile", "scope": "attempt"}}}),
        json!({"sequence": 5, "event": {"type": "tool_start", "roundNum": 8700000, "toolCallId": "call_exec__gw_8700000_0", "parentToolCallId": "call_exec", "toolName": "report_to_user", "toolArgs": "{}"}}),
        json!({"sequence": 6, "event": {"type": "tool_effect", "roundNum": 8700000, "toolCallId": "call_exec__gw_8700000_0", "toolName": "report_to_user", "executionEffect": {"operationId": "op-child", "state": "entered", "recovery": "reconcile", "scope": "attempt"}}}),
        json!({"sequence": 7, "event": {"type": "tool_effect", "roundNum": 8700000, "toolCallId": "call_exec__gw_8700000_0", "toolName": "report_to_user", "executionEffect": {"operationId": "op-child", "state": "returned", "recovery": "reconcile", "scope": "attempt"}, "toolContent": "Refused", "isError": true}}),
        json!({"sequence": 8, "event": {"type": "tool_complete", "roundNum": 8700000, "toolCallId": "call_exec__gw_8700000_0", "parentToolCallId": "call_exec", "toolName": "report_to_user", "toolContent": "Refused", "isError": true}}),
        // Outer `execute` commits `tool_effect` before `search_tools`'s buffered `tool_complete`.
        json!({"sequence": 9, "event": {"type": "tool_effect", "roundNum": 2, "toolCallId": "call_exec", "toolName": "execute", "executionEffect": {"operationId": "op-exec", "state": "returned", "recovery": "reconcile", "scope": "attempt"}, "toolContent": "EXEC_OUT", "isError": false}}),
        json!({"sequence": 10, "event": {"type": "tool_complete", "roundNum": 1, "toolCallId": "call_search", "toolName": "search_tools", "toolContent": "SEARCH_OUT", "isError": false}}),
        json!({"sequence": 11, "event": {"type": "tool_complete", "roundNum": 2, "toolCallId": "call_exec", "toolName": "execute", "toolContent": "EXEC_OUT", "isError": false}}),
        json!({"sequence": 12, "event": {"type": "round_end", "roundNum": 2}}),
    ];

    let summary = summarize_source_task_log(&events).unwrap();
    assert_eq!(summary.settled_tools.len(), 2);
    assert_eq!(summary.settled_tools[0].call_id, "call_search");
    assert_eq!(summary.settled_tools[1].call_id, "call_exec");
    assert!(summary.unsettled_entered_effects.is_empty());

    let archive = json!({
        "archive": {
            "archiveId": "arch-gw",
            "convId": "conv-1",
            "resultStatus": "completed",
            "receipt": {
                "status": "completed",
                "implementation": CHECKPOINT_IMPLEMENTATION,
                "trigger": "checkpoint",
                "turnId": "turn-1",
                "attemptId": "att-1",
                "resumeWitness": {
                    "version": 1,
                    "turnId": "turn-1",
                    "toolRoundCount": 2,
                    "executionDigest": resume_execution_digest("", ""),
                }
            }
        },
        "postMessages": [
            {"role": "user", "content": "check status"},
            {
                "role": "assistant",
                "content": "",
                "tool_calls": [
                    {"id": "call_search", "type": "function", "function": {"name": "search_tools", "arguments": "{}"}},
                    {"id": "call_exec", "type": "function", "function": {"name": "execute", "arguments": "{}"}}
                ]
            },
            {"role": "tool", "tool_call_id": "call_search", "content": "SEARCH_OUT"},
            {"role": "tool", "tool_call_id": "call_exec", "content": "EXEC_OUT"}
        ]
    });
    let expectations = CheckpointPolicyExpectations {
        policy_digest: None,
        history_digest: None,
        tool_prefix_digest: None,
        forbid_uncertain_effects: true,
    };
    let validated =
        validate_checkpoint_view(&lineage, "arch-gw", &archive, &summary, None, &expectations)
            .expect(
            "gateway children and within-round read-only/mutating settlement order must validate",
        );
    assert_eq!(validated.tool_round_count, 2);
    assert!(validated.interrupted_effects.is_empty());
}

#[test]
fn checkpoint_validation_still_rejects_cross_round_swap_and_attributes_cut_gateway_child() {
    // Negative control 1: swapping tool order across two distinct rounds must fail closed.
    let lineage = sample_lineage();
    let two_rounds = vec![
        json!({"sequence": 1, "event": {"type": "round_start", "roundNum": 1}}),
        json!({"sequence": 2, "event": {"type": "tool_start", "roundNum": 1, "toolCallId": "c1", "toolName": "read_file", "toolArgs": "{}"}}),
        json!({"sequence": 3, "event": {"type": "tool_complete", "roundNum": 1, "toolCallId": "c1", "toolName": "read_file", "toolContent": "A", "isError": false}}),
        json!({"sequence": 4, "event": {"type": "round_end", "roundNum": 1}}),
        json!({"sequence": 5, "event": {"type": "round_start", "roundNum": 2}}),
        json!({"sequence": 6, "event": {"type": "tool_start", "roundNum": 2, "toolCallId": "c2", "toolName": "run_command", "toolArgs": "{}"}}),
        json!({"sequence": 7, "event": {"type": "tool_effect", "roundNum": 2, "toolCallId": "c2", "toolName": "run_command", "executionEffect": {"operationId": "op2", "state": "returned", "recovery": "reconcile", "scope": "attempt"}, "toolContent": "B", "isError": false}}),
        json!({"sequence": 8, "event": {"type": "round_end", "roundNum": 2}}),
    ];
    let summary = summarize_source_task_log(&two_rounds).unwrap();
    let swapped_archive = json!({
        "archive": {
            "archiveId": "arch-swap",
            "convId": "conv-1",
            "resultStatus": "completed",
            "receipt": {
                "status": "completed",
                "implementation": CHECKPOINT_IMPLEMENTATION,
                "trigger": "checkpoint",
                "turnId": "turn-1",
                "attemptId": "att-1",
                "resumeWitness": {
                    "version": 1,
                    "turnId": "turn-1",
                    "toolRoundCount": 2,
                    "executionDigest": resume_execution_digest("", ""),
                }
            }
        },
        "postMessages": [
            {"role": "user", "content": "hi"},
            {"role": "assistant", "content": "", "tool_calls": [
                {"id": "c2", "type": "function", "function": {"name": "run_command", "arguments": "{}"}},
                {"id": "c1", "type": "function", "function": {"name": "read_file", "arguments": "{}"}}
            ]},
            {"role": "tool", "tool_call_id": "c2", "content": "B"},
            {"role": "tool", "tool_call_id": "c1", "content": "A"}
        ]
    });
    let expectations = CheckpointPolicyExpectations {
        policy_digest: None,
        history_digest: None,
        tool_prefix_digest: None,
        forbid_uncertain_effects: true,
    };
    let err = validate_checkpoint_view(
        &lineage,
        "arch-swap",
        &swapped_archive,
        &summary,
        None,
        &expectations,
    )
    .unwrap_err();
    assert_eq!(err.code, RecoveryRefusalCode::CheckpointToolPrefixMismatch);

    // Negative control 2: a gateway child mutating effect cut mid-flight by
    // `server_restart` is still preserved in `unsettled_entered_effects` and
    // attributed on resume (and refused on a non-restart stop).
    let cut_child = vec![
        json!({"sequence": 1, "event": {"type": "tool_start", "roundNum": 1, "toolCallId": "call_exec", "toolName": "execute", "toolArgs": "{}"}}),
        json!({"sequence": 2, "event": {"type": "tool_start", "roundNum": 8700000, "toolCallId": "call_exec__gw_8700000_0", "parentToolCallId": "call_exec", "toolName": "write_file", "toolArgs": "{\"path\":\"a.txt\"}"}}),
        json!({"sequence": 3, "event": {"type": "tool_effect", "roundNum": 8700000, "toolCallId": "call_exec__gw_8700000_0", "parentToolCallId": "call_exec", "toolName": "write_file", "executionEffect": {"operationId": "op-child-cut", "state": "entered", "recovery": "reconcile", "scope": "attempt"}}}),
    ];
    let cut_summary = summarize_source_task_log(&cut_child).unwrap();
    assert!(cut_summary.settled_tools.is_empty());
    assert_eq!(cut_summary.unsettled_entered_effects.len(), 1);
    assert_eq!(
        cut_summary.unsettled_entered_effects[0].call_id,
        "call_exec__gw_8700000_0"
    );
    assert_eq!(
        cut_summary.unsettled_entered_effects[0].arguments,
        "{\"path\":\"a.txt\"}"
    );
}

#[test]
fn resumed_source_adopts_the_checkpoint_that_carries_its_inherited_rounds() {
    let summary = summarize_source_task_log(&resumed_source_events(false)).unwrap();
    assert_eq!(summary.settled_tools.len(), 2);
    assert_eq!(summary.committed_content, "Own prose. ");
    let projection = json!({"content": "Inherited prose. Own prose. ", "thinking": ""});
    let validated = validate_checkpoint_view(
        &resumed_lineage(),
        "arch-1",
        &resumed_source_archive(
            "Inherited prose. Own prose. ",
            [
                ("c21", "write_file", "OWN-21"),
                ("c22", "read_file", "OWN-22"),
            ],
        ),
        &summary,
        projection.as_object(),
        &strict_expectations(),
    )
    .expect("a resumed Attempt must be adoptable once its own rounds match its own log");

    // The view keeps every inherited round; the settlements stay attempt-scoped.
    assert_eq!(validated.tool_round_count, 4);
    assert_eq!(validated.messages.len(), 9);
    assert_eq!(validated.settled_tools.len(), 2);
    // The successor continues with the whole committed prose, not just its tail.
    assert_eq!(validated.committed_content, "Inherited prose. Own prose. ");
    assert_eq!(validated.committed_thinking, "");
}

#[test]
fn resumed_source_adopts_the_presentation_of_its_own_round_boundary() {
    let summary = summarize_source_task_log(&resumed_source_events(true)).unwrap();
    // The source streamed more prose after its last settled boundary, so the
    // checkpoint claims that boundary's presentation and not the cut's.
    assert_eq!(summary.committed_content, "Own prose. Trailing prose. ");
    let projection =
        json!({"content": "Inherited prose. Own prose. Trailing prose. ", "thinking": ""});
    let validated = validate_checkpoint_view(
        &resumed_lineage(),
        "arch-1",
        &resumed_source_archive(
            "Inherited prose. Own prose. ",
            [
                ("c21", "write_file", "OWN-21"),
                ("c22", "read_file", "OWN-22"),
            ],
        ),
        &summary,
        projection.as_object(),
        &strict_expectations(),
    )
    .expect("the boundary of the source's own rounds is a valid checkpoint");

    assert_eq!(
        validated.committed_content,
        "Inherited prose. Own prose. Trailing prose. "
    );
}

#[test]
fn fresh_source_still_refuses_a_checkpoint_claiming_rounds_it_never_settled() {
    let summary = summarize_source_task_log(&resumed_source_events(false)).unwrap();
    let projection = json!({"content": "Inherited prose. Own prose. ", "thinking": ""});
    // A source that never resumed cannot have inherited those two rounds, so
    // the same view is a real inconsistency and must still refuse.
    let err = validate_checkpoint_view(
        &sample_lineage(),
        "arch-1",
        &resumed_source_archive(
            "Inherited prose. Own prose. ",
            [
                ("c21", "write_file", "OWN-21"),
                ("c22", "read_file", "OWN-22"),
            ],
        ),
        &summary,
        projection.as_object(),
        &strict_expectations(),
    )
    .unwrap_err();

    assert_eq!(err.code, RecoveryRefusalCode::CheckpointToolPrefixMismatch);
    assert!(
        err.detail
            .contains("checkpoint claims 4 settled tool rounds but source only committed 2"),
        "{:?}",
        err.detail
    );
}

#[test]
fn resumed_source_still_refuses_a_round_it_never_settled() {
    let summary = summarize_source_task_log(&resumed_source_events(false)).unwrap();
    let projection = json!({"content": "Inherited prose. Own prose. ", "thinking": ""});
    // Inheriting the prefix is legitimate; claiming a further round the source
    // never settled is not.
    let err = validate_checkpoint_view(
        &resumed_lineage(),
        "arch-1",
        &resumed_source_archive(
            "Inherited prose. Own prose. ",
            [
                ("c21", "write_file", "OWN-21"),
                ("c99", "read_file", "FORGED-99"),
            ],
        ),
        &summary,
        projection.as_object(),
        &strict_expectations(),
    )
    .unwrap_err();

    assert_eq!(err.code, RecoveryRefusalCode::CheckpointToolPrefixMismatch);
    assert!(
        err.detail
            .contains("checkpoint tool pair 3 (c99/read_file)"),
        "{:?}",
        err.detail
    );
}

#[test]
fn aborted_round_end_does_not_overwrite_earlier_clean_boundary_presentation() {
    let lineage = AcceptedRecoveryLineage {
        owner_user_id: 7,
        conversation_id: "conv-1".into(),
        turn_id: "turn-1".into(),
        successor_attempt_id: "att-2".into(),
        successor_task_id: "task-2".into(),
        successor_operation: "continue".into(),
        source_attempt_id: "att-1".into(),
        source_task_id: "task-1".into(),
        source_status: "interrupted".into(),
        source_cause: "server_restart".into(),
        source_inherits_working_view: false,
    };
    let events = vec![
        json!({"type": "round_start", "roundNum": 1}),
        json!({"type": "delta", "content": "checking", "thinking": "plan"}),
        json!({"type": "tool_start", "toolCallId": "c1", "toolName": "read_file", "roundNum": 1}),
        json!({"type": "delta_reset", "roundNum": 1, "discard": false}),
        json!({"type": "tool_complete", "toolCallId": "c1", "toolName": "read_file", "toolContent": "ok", "isError": false}),
        json!({"type": "round_end", "roundNum": 1, "reason": "tool_calls"}),
        // Round 2 streams partial text/thinking then aborts with no new settled tools.
        json!({"type": "round_start", "roundNum": 2}),
        json!({"type": "delta", "content": "partial draft", "thinking": "half thought"}),
        json!({"type": "round_end", "roundNum": 2, "reason": "aborted"}),
    ];
    let summary = summarize_source_task_log(&events).unwrap();
    let boundary_set = summary.presentation_at_tool_round.get(&1).unwrap();
    assert!(boundary_set.contains(&(String::new(), String::new())));
    assert!(boundary_set.contains(&("partial draft".to_owned(), "half thought".to_owned())));

    let archive = json!({
        "archive": {
            "convId": "conv-1",
            "resultStatus": "completed",
            "receipt": {
                "status": "completed",
                "implementation": CHECKPOINT_IMPLEMENTATION,
                "trigger": "checkpoint",
                "turnId": "turn-1",
                "attemptId": "att-1",
                "resumeWitness": {
                    "version": 1,
                    "turnId": "turn-1",
                    "toolRoundCount": 1,
                    "executionDigest": resume_execution_digest("", ""),
                },
            },
        },
        "postMessages": [
            {"role": "user", "content": "hi"},
            {"role": "assistant", "content": "checking", "tool_calls": [
                {"id": "c1", "type": "function", "function": {"name": "read_file", "arguments": "{}"}}
            ]},
            {"role": "tool", "tool_call_id": "c1", "content": "ok"},
        ],
    });
    let proj = json!({"content": "partial draft", "thinking": "half thought"});
    let validated = validate_checkpoint_view(
        &lineage,
        "ckpt-att-1",
        &archive,
        &summary,
        proj.as_object(),
        &CheckpointPolicyExpectations::default(),
    )
    .expect("earlier clean boundary checkpoint at toolRoundCount=1 must still validate");
    assert_eq!(validated.tool_round_count, 1);
}

fn checkpoint_archive_with_pairs(
    archive_id: &str,
    attempt_id: &str,
    content: &str,
    thinking: &str,
    pairs: &[(&str, &str, &str)],
) -> Value {
    let mut post_messages = vec![message_json(&Message::text(Role::User, "work"))];
    for (call_id, tool_name, result) in pairs {
        let mut assistant = Message::text(Role::Assistant, "");
        assistant.tool_calls.push(ToolCall {
            id: (*call_id).into(),
            name: (*tool_name).into(),
            arguments: "{}".into(),
        });
        post_messages.push(message_json(&assistant));
        post_messages.push(message_json(&Message::tool_result(
            call_id,
            (*result).to_owned(),
        )));
    }
    json!({
        "archive": {
            "id": archive_id,
            "convId": "conv-1",
            "resultStatus": "completed",
            "receipt": {
                "status": "completed",
                "implementation": CHECKPOINT_IMPLEMENTATION,
                "trigger": "checkpoint",
                "turnId": "turn-1",
                "attemptId": attempt_id,
                "resumeWitness": {
                    "version": 1,
                    "turnId": "turn-1",
                    "toolRoundCount": pairs.len(),
                    "executionDigest": resume_execution_digest(content, thinking),
                }
            }
        },
        "postMessages": post_messages,
    })
}

#[test]
fn continue_accepts_source_thinking_moved_to_rolled_back_and_returns_empty_thinking() {
    let expectations = CheckpointPolicyExpectations::default();

    // Fresh source: round 1 settles `c1` with empty lanes, round 2 streams only thinking.
    let fresh_events = vec![
        json!({"sequence": 1, "event": {"type": "round_start", "roundNum": 1}}),
        json!({"sequence": 2, "event": {"type": "tool_complete", "roundNum": 1, "toolCallId": "c1", "toolName": "read_file", "toolContent": "OK", "isError": false}}),
        json!({"sequence": 3, "event": {"type": "round_end", "roundNum": 1, "reason": "tool_calls"}}),
        json!({"sequence": 4, "event": {"type": "round_start", "roundNum": 2}}),
        json!({"sequence": 5, "event": {"type": "delta", "thinking": "deep plan"}}),
    ];
    let fresh_summary = summarize_source_task_log(&fresh_events).unwrap();
    let fresh_proj = json!({
        "content": "",
        "thinking": "",
        "rolledBack": [{
            "blockId": "rolled-back:att-1",
            "at": 1_700_000_000_000u64,
            "attemptId": "att-1",
            "thinking": "deep plan",
        }]
    });
    for thinking_digest_input in ["", "deep plan"] {
        let archive = checkpoint_archive_with_pairs(
            "ckpt-att-1",
            "att-1",
            "",
            thinking_digest_input,
            &[("c1", "read_file", "OK")],
        );
        let validated = validate_checkpoint_view(
            &sample_lineage(),
            "ckpt-att-1",
            &archive,
            &fresh_summary,
            fresh_proj.as_object(),
            &expectations,
        )
        .unwrap_or_else(|err| {
            panic!("fresh continue with digest thinking={thinking_digest_input:?} failed: {err}")
        });
        assert_eq!(validated.committed_content, "");
        assert_eq!(validated.committed_thinking, "");
    }

    // `answer_guidance` also rolls back thinking-only projections on admission.
    let mut guidance_lineage = sample_lineage();
    guidance_lineage.successor_operation = "answer_guidance".into();
    let guidance_events = vec![
        json!({"sequence": 1, "event": {"type": "round_start", "roundNum": 1}}),
        json!({"sequence": 2, "event": {"type": "delta", "thinking": "deep plan"}}),
    ];
    let guidance_summary = summarize_source_task_log(&guidance_events).unwrap();
    let guidance_archive =
        checkpoint_archive_with_pairs("ckpt-att-1", "att-1", "", "deep plan", &[]);
    let validated = validate_checkpoint_view(
        &guidance_lineage,
        "ckpt-att-1",
        &guidance_archive,
        &guidance_summary,
        fresh_proj.as_object(),
        &expectations,
    )
    .expect("answer_guidance must accept thinking-only rollback");
    assert_eq!(validated.committed_thinking, "");

    // Inheriting source: supports both empty inherited thinking and non-empty inherited thinking.
    let resumed_events = vec![
        json!({"sequence": 1, "event": {"type": "round_start", "roundNum": 1}}),
        json!({"sequence": 2, "event": {"type": "tool_complete", "roundNum": 1, "toolCallId": "c21", "toolName": "read_file", "toolContent": "OWN", "isError": false}}),
        json!({"sequence": 3, "event": {"type": "round_end", "roundNum": 1, "reason": "tool_calls"}}),
        json!({"sequence": 4, "event": {"type": "round_start", "roundNum": 2}}),
        json!({"sequence": 5, "event": {"type": "delta", "thinking": "own plan"}}),
    ];
    let resumed_summary = summarize_source_task_log(&resumed_events).unwrap();
    for (inherited_thinking, rolled_thinking) in
        [("", "own plan"), ("prior plan\n", "prior plan\nown plan")]
    {
        let proj = json!({
            "content": "",
            "thinking": "",
            "rolledBack": [{
                "blockId": "rolled-back:att-1",
                "at": 1_700_000_000_000u64,
                "attemptId": "att-1",
                "thinking": rolled_thinking,
            }]
        });
        for digest_thinking in [inherited_thinking, rolled_thinking] {
            let archive = checkpoint_archive_with_pairs(
                "ckpt-att-1",
                "att-1",
                "",
                digest_thinking,
                &[("c11", "read_file", "INH"), ("c21", "read_file", "OWN")],
            );
            let validated = validate_checkpoint_view(
                &resumed_lineage(),
                "ckpt-att-1",
                &archive,
                &resumed_summary,
                proj.as_object(),
                &expectations,
            )
            .unwrap_or_else(|err| {
                panic!(
                    "resumed continue (inherited={inherited_thinking:?}, digest={digest_thinking:?}) failed: {err}"
                )
            });
            assert_eq!(validated.committed_content, "");
            assert_eq!(validated.committed_thinking, "");
        }
    }
}

#[test]
fn continue_rejects_mismatched_or_wrong_attempt_rolled_back_thinking() {
    let expectations = CheckpointPolicyExpectations::default();
    let events = vec![
        json!({"sequence": 1, "event": {"type": "round_start", "roundNum": 1}}),
        json!({"sequence": 2, "event": {"type": "delta", "thinking": "deep plan"}}),
    ];
    let summary = summarize_source_task_log(&events).unwrap();
    let archive = checkpoint_archive_with_pairs("ckpt-att-1", "att-1", "", "", &[]);

    let bad_projections = [
        // Tampered thinking
        json!({"content": "", "thinking": "", "rolledBack": [{"blockId": "rolled-back:att-1", "attemptId": "att-1", "thinking": "forged"}]}),
        // Wrong attemptId
        json!({"content": "", "thinking": "", "rolledBack": [{"blockId": "rolled-back:att-0", "attemptId": "att-0", "thinking": "deep plan"}]}),
        // Wrong blockId
        json!({"content": "", "thinking": "", "rolledBack": [{"blockId": "rolled-back:att-other", "attemptId": "att-1", "thinking": "deep plan"}]}),
        // Non-empty rolledBack.content
        json!({"content": "", "thinking": "", "rolledBack": [{"blockId": "rolled-back:att-1", "attemptId": "att-1", "content": "prose", "thinking": "deep plan"}]}),
        // Non-empty proj_content with empty proj_thinking
        json!({"content": "visible", "thinking": "", "rolledBack": [{"blockId": "rolled-back:att-1", "attemptId": "att-1", "thinking": "deep plan"}]}),
    ];
    for proj in bad_projections {
        let err = validate_checkpoint_view(
            &sample_lineage(),
            "ckpt-att-1",
            &archive,
            &summary,
            proj.as_object(),
            &expectations,
        )
        .unwrap_err();
        assert_eq!(
            err.code,
            RecoveryRefusalCode::CheckpointPresentationMismatch,
            "{proj}"
        );
        assert!(
            err.detail.starts_with(
                "durable turn projection content disagrees with acknowledged delta log"
            ),
            "{}",
            err.detail
        );
    }

    // Non-empty proj_content matching source content still rejects rolledBack thinking lookup.
    let content_events = vec![
        json!({"sequence": 1, "event": {"type": "round_start", "roundNum": 1}}),
        json!({"sequence": 2, "event": {"type": "delta", "content": "visible", "thinking": "deep plan"}}),
    ];
    let content_summary = summarize_source_task_log(&content_events).unwrap();
    let proj_with_content = json!({
        "content": "visible",
        "thinking": "",
        "rolledBack": [{"blockId": "rolled-back:att-1", "attemptId": "att-1", "thinking": "deep plan"}],
    });
    let err = validate_checkpoint_view(
        &sample_lineage(),
        "ckpt-att-1",
        &checkpoint_archive_with_pairs("ckpt-att-1", "att-1", "visible", "deep plan", &[]),
        &content_summary,
        proj_with_content.as_object(),
        &expectations,
    )
    .unwrap_err();
    assert_eq!(
        err.code,
        RecoveryRefusalCode::CheckpointPresentationMismatch
    );

    // Non-rewound `checkpoint_resume` does not reconstruct thinking-only rollback.
    let mut rewind_lineage = sample_lineage();
    rewind_lineage.successor_operation = "checkpoint_resume".into();
    let valid_proj = json!({
        "content": "",
        "thinking": "",
        "rolledBack": [{"blockId": "rolled-back:att-1", "attemptId": "att-1", "thinking": "deep plan"}],
    });
    let err = validate_checkpoint_view(
        &rewind_lineage,
        "ckpt-att-1",
        &archive,
        &summary,
        valid_proj.as_object(),
        &expectations,
    )
    .unwrap_err();
    assert_eq!(
        err.code,
        RecoveryRefusalCode::CheckpointPresentationMismatch
    );
}

#[test]
fn continue_with_no_deltas_accepts_inherited_thinking_rolled_back() {
    let expectations = CheckpointPolicyExpectations::default();
    let summary = summarize_source_task_log(&[]).unwrap();
    assert!(!summary.saw_deltas);
    let proj = json!({
        "content": "",
        "thinking": "",
        "rolledBack": [{
            "blockId": "rolled-back:att-1",
            "at": 1_700_000_000_000u64,
            "attemptId": "att-1",
            "thinking": "T0",
        }],
    });
    let matching_archive = checkpoint_archive_with_pairs(
        "ckpt-att-1",
        "att-1",
        "",
        "T0",
        &[("c11", "read_file", "INH")],
    );
    let validated = validate_checkpoint_view(
        &resumed_lineage(),
        "ckpt-att-1",
        &matching_archive,
        &summary,
        proj.as_object(),
        &expectations,
    )
    .expect("no-delta continue must hash rolledBack thinking into frontier_digest");
    assert_eq!(validated.committed_content, "");
    assert_eq!(validated.committed_thinking, "");

    let empty_digest_archive = checkpoint_archive_with_pairs(
        "ckpt-att-1",
        "att-1",
        "",
        "",
        &[("c11", "read_file", "INH")],
    );
    let err = validate_checkpoint_view(
        &resumed_lineage(),
        "ckpt-att-1",
        &empty_digest_archive,
        &summary,
        proj.as_object(),
        &expectations,
    )
    .unwrap_err();
    assert_eq!(
        err.code,
        RecoveryRefusalCode::CheckpointPresentationMismatch
    );
}

#[test]
fn resumed_source_with_lagging_checkpoint_aligns_at_inherited_boundary() {
    let events = vec![
        json!({"sequence": 1, "event": {"type": "round_start", "roundNum": 1}}),
        json!({"sequence": 2, "event": {"type": "delta", "content": "One. "}}),
        json!({"sequence": 3, "event": {"type": "tool_complete", "roundNum": 1, "toolCallId": "c21", "toolName": "read_file", "toolContent": "OWN-21", "isError": false}}),
        json!({"sequence": 4, "event": {"type": "round_end", "roundNum": 1, "reason": "tool_calls"}}),
        json!({"sequence": 5, "event": {"type": "round_start", "roundNum": 2}}),
        json!({"sequence": 6, "event": {"type": "delta", "content": "Two. "}}),
        json!({"sequence": 7, "event": {"type": "tool_complete", "roundNum": 2, "toolCallId": "c22", "toolName": "read_file", "toolContent": "OWN-22", "isError": false}}),
        json!({"sequence": 8, "event": {"type": "round_end", "roundNum": 2, "reason": "tool_calls"}}),
        json!({"sequence": 9, "event": {"type": "round_start", "roundNum": 3}}),
        json!({"sequence": 10, "event": {"type": "delta", "content": "Three. "}}),
        json!({"sequence": 11, "event": {"type": "tool_complete", "roundNum": 3, "toolCallId": "c23", "toolName": "read_file", "toolContent": "OWN-23", "isError": false}}),
        json!({"sequence": 12, "event": {"type": "round_end", "roundNum": 3, "reason": "tool_calls"}}),
    ];
    let summary = summarize_source_task_log(&events).unwrap();
    assert_eq!(summary.settled_tools.len(), 3);
    let proj = json!({"content": "Inherited. One. Two. Three. ", "thinking": ""});

    // 2 inherited + 1 checkpointed own tool + 2 lagging settled tools in log.
    let archive_m1 = checkpoint_archive_with_pairs(
        "ckpt-att-1",
        "att-1",
        "Inherited. One. ",
        "",
        &[
            ("c11", "read_file", "INH-11"),
            ("c12", "read_file", "INH-12"),
            ("c21", "read_file", "OWN-21"),
        ],
    );
    for expected in [Some(2), None] {
        let validated = validate_checkpoint_view_for_recovery(
            &resumed_lineage(),
            "ckpt-att-1",
            &archive_m1,
            &summary,
            proj.as_object(),
            &strict_expectations(),
            false,
            expected,
        )
        .unwrap_or_else(|err| panic!("expected={expected:?} should align at 2: {err}"));
        assert_eq!(validated.tool_round_count, 3);
        assert_eq!(validated.settled_tools.len(), 3);
        assert_eq!(validated.committed_content, "Inherited. One. Two. Three. ");
    }

    // Wrong round-boundary presentation (round 2 instead of round 1) is rejected.
    let wrong_boundary = checkpoint_archive_with_pairs(
        "ckpt-att-1",
        "att-1",
        "Inherited. One. Two. ",
        "",
        &[
            ("c11", "read_file", "INH-11"),
            ("c12", "read_file", "INH-12"),
            ("c21", "read_file", "OWN-21"),
        ],
    );
    let err = validate_checkpoint_view_for_recovery(
        &resumed_lineage(),
        "ckpt-att-1",
        &wrong_boundary,
        &summary,
        proj.as_object(),
        &strict_expectations(),
        false,
        Some(2),
    )
    .unwrap_err();
    assert_eq!(
        err.code,
        RecoveryRefusalCode::CheckpointPresentationMismatch
    );

    // `m == 0` checkpoint saved before source's first own tool call: passes with `Some(2)`,
    // fails closed with `None`.
    let archive_m0 = checkpoint_archive_with_pairs(
        "ckpt-att-1",
        "att-1",
        "Inherited. ",
        "",
        &[
            ("c11", "read_file", "INH-11"),
            ("c12", "read_file", "INH-12"),
        ],
    );
    let validated = validate_checkpoint_view_for_recovery(
        &resumed_lineage(),
        "ckpt-att-1",
        &archive_m0,
        &summary,
        proj.as_object(),
        &strict_expectations(),
        false,
        Some(2),
    )
    .expect("m == 0 checkpoint must align when expected_inherited_tool_rounds is known");
    assert_eq!(validated.tool_round_count, 2);
    assert_eq!(validated.settled_tools.len(), 3);

    let err = validate_checkpoint_view_for_recovery(
        &resumed_lineage(),
        "ckpt-att-1",
        &archive_m0,
        &summary,
        proj.as_object(),
        &strict_expectations(),
        false,
        None,
    )
    .unwrap_err();
    assert_eq!(err.code, RecoveryRefusalCode::CheckpointToolPrefixMismatch);
}

#[test]
fn resumed_source_with_known_inherited_count_rejects_extra_or_truncated_own_rounds() {
    let summary = summarize_source_task_log(&resumed_source_events(false)).unwrap();
    let proj = json!({"content": "Inherited prose. Own prose. ", "thinking": ""});

    // `Some(2)` with `toolRoundCount = 1` (truncated below inherited boundary).
    let truncated = checkpoint_archive_with_pairs(
        "ckpt-att-1",
        "att-1",
        "Inherited prose. ",
        "",
        &[("c11", "write_file", "INH-11")],
    );
    let err = validate_checkpoint_view_for_recovery(
        &resumed_lineage(),
        "ckpt-att-1",
        &truncated,
        &summary,
        proj.as_object(),
        &strict_expectations(),
        false,
        Some(2),
    )
    .unwrap_err();
    assert_eq!(err.code, RecoveryRefusalCode::CheckpointToolPrefixMismatch);

    // `Some(2)` with 3 own rounds when log settled 2.
    let extra = checkpoint_archive_with_pairs(
        "ckpt-att-1",
        "att-1",
        "Inherited prose. Own prose. ",
        "",
        &[
            ("c11", "write_file", "INH-11"),
            ("c12", "read_file", "INH-12"),
            ("c21", "write_file", "OWN-21"),
            ("c22", "read_file", "OWN-22"),
            ("c23", "read_file", "FORGED"),
        ],
    );
    for expected in [Some(2), None] {
        let err = validate_checkpoint_view_for_recovery(
            &resumed_lineage(),
            "ckpt-att-1",
            &extra,
            &summary,
            proj.as_object(),
            &strict_expectations(),
            false,
            expected,
        )
        .unwrap_err();
        assert_eq!(err.code, RecoveryRefusalCode::CheckpointToolPrefixMismatch);
    }

    // `Some(2)` replacing `own_0`.
    let replaced = checkpoint_archive_with_pairs(
        "ckpt-att-1",
        "att-1",
        "Inherited prose. Own prose. ",
        "",
        &[
            ("c11", "write_file", "INH-11"),
            ("c12", "read_file", "INH-12"),
            ("c99", "write_file", "FORGED"),
            ("c22", "read_file", "OWN-22"),
        ],
    );
    let err = validate_checkpoint_view_for_recovery(
        &resumed_lineage(),
        "ckpt-att-1",
        &replaced,
        &summary,
        proj.as_object(),
        &strict_expectations(),
        false,
        Some(2),
    )
    .unwrap_err();
    assert_eq!(err.code, RecoveryRefusalCode::CheckpointToolPrefixMismatch);

    // `None` with duplicate `first_own.call_id` (ambiguous alignment).
    let duplicate = checkpoint_archive_with_pairs(
        "ckpt-att-1",
        "att-1",
        "Inherited prose. Own prose. ",
        "",
        &[
            ("c21", "write_file", "OWN-21"),
            ("c12", "read_file", "INH-12"),
            ("c21", "write_file", "OWN-21"),
            ("c22", "read_file", "OWN-22"),
        ],
    );
    let err = validate_checkpoint_view_for_recovery(
        &resumed_lineage(),
        "ckpt-att-1",
        &duplicate,
        &summary,
        proj.as_object(),
        &strict_expectations(),
        false,
        None,
    )
    .unwrap_err();
    assert_eq!(err.code, RecoveryRefusalCode::CheckpointToolPrefixMismatch);
}

#[test]
fn verify_and_adopt_checkpoint_reads_grandparent_count_and_propagates_errors() {
    use std::io::Write;
    use std::net::TcpListener;
    use std::time::Duration;
    use tofu_contracts::storage_protocol::{
        read_frame, write_frame, Message as WireMessage, Response,
    };
    use tofu_storage_client::ClientConfig;

    fn run_case(
        source_op: &str,
        source_archive: Value,
        grandparent_reply: Result<Value, (&'static str, &'static str, bool)>,
        source_events: Vec<Value>,
    ) -> Result<AdoptedRecoveryView, RecoveryError> {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let source_op = source_op.to_owned();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            loop {
                let Ok(frame) = read_frame(&mut stream) else {
                    break;
                };
                match frame {
                    WireMessage::Hello(hello) => {
                        let ack = WireMessage::Response(Response {
                            correlation_id: hello.correlation_id,
                            schema_id: *hello.schema_ids.last().unwrap(),
                            payload: Vec::new(),
                            status: 0,
                            error_code: None,
                            error_message: None,
                            retryable: false,
                        });
                        write_frame(&mut stream, &ack).unwrap();
                        stream.flush().unwrap();
                    }
                    WireMessage::Request(req) => {
                        let payload: Value = serde_json::from_slice(&req.payload).unwrap();
                        let reply: Result<Value, (&str, &str, bool)> = match req.operation.as_str()
                        {
                            "worker_job.claim_state" => Ok(json!({"ok": true})),
                            "turn.attempt.get" => match payload["attempt_id"].as_str() {
                                Some("att-2") => Ok(json!({
                                    "attemptId": "att-2",
                                    "taskId": "conversation-attempt:att-2",
                                    "turnId": "turn-1",
                                    "conversationId": "conv-1",
                                    "operation": "continue",
                                    "status": "running",
                                    "config": {
                                        "_resumeSource": {
                                            "attemptId": "att-1",
                                            "taskId": "conversation-attempt:att-1",
                                            "status": "interrupted",
                                            "cause": "server_restart",
                                        }
                                    }
                                })),
                                Some("att-1") => Ok(json!({
                                    "attemptId": "att-1",
                                    "taskId": "conversation-attempt:att-1",
                                    "turnId": "turn-1",
                                    "conversationId": "conv-1",
                                    "operation": source_op,
                                    "status": "interrupted",
                                    "config": {
                                        "_resumeSource": {
                                            "attemptId": "att-0",
                                            "taskId": "conversation-attempt:att-0",
                                            "status": "interrupted",
                                            "cause": "server_restart",
                                        }
                                    }
                                })),
                                other => Err(("database_not_found", other.unwrap_or(""), false)),
                            },
                            "turn.get" => Ok(json!({
                                "turnId": "turn-1",
                                "conversationId": "conv-1",
                                "currentAttemptId": "att-2",
                                "status": "running",
                                "projectionRevision": 4,
                                "projection": {"content": "", "thinking": ""},
                            })),
                            "event.list" => Ok(Value::Array(source_events.clone())),
                            "compaction_archive.get" => match payload["archive_id"].as_str() {
                                Some("ckpt-att-1") => Ok(source_archive.clone()),
                                Some("ckpt-att-0") => grandparent_reply.clone(),
                                _ => Err(("database_not_found", "missing archive", false)),
                            },
                            _ => Err(("database_protocol_error", "unexpected op", false)),
                        };
                        let wire = match reply {
                            Ok(body) => Response {
                                correlation_id: req.correlation_id,
                                schema_id: req.schema_id,
                                payload: serde_json::to_vec(&body).unwrap(),
                                status: 0,
                                error_code: None,
                                error_message: None,
                                retryable: false,
                            },
                            Err((code, msg, retryable)) => Response {
                                correlation_id: req.correlation_id,
                                schema_id: req.schema_id,
                                payload: Vec::new(),
                                status: 1,
                                error_code: Some(code.to_owned()),
                                error_message: Some(msg.to_owned()),
                                retryable,
                            },
                        };
                        write_frame(&mut stream, &WireMessage::Response(wire)).unwrap();
                        stream.flush().unwrap();
                    }
                    other => panic!("unexpected frame: {other:?}"),
                }
            }
        });
        let mut cfg = ClientConfig::new(
            "127.0.0.1",
            port,
            b"0123456789abcdef0123456789abcdef",
            7,
            Some(1),
        );
        cfg.read_attempts = 1;
        cfg.session_pool_size = Some(1);
        cfg.timeout = Duration::from_secs(2);
        let client = StorageV2Client::new(cfg).unwrap();
        let result = verify_and_adopt_checkpoint(
            &client,
            &AdoptRecoveryRequest {
                owner_user_id: 7,
                conversation_id: "conv-1".into(),
                turn_id: "turn-1".into(),
                successor_attempt_id: "att-2".into(),
                successor_task_id: "conversation-attempt:att-2".into(),
                claim: WorkerClaim {
                    worker_id: "worker-1".into(),
                    fencing_token: 3,
                },
                archive_id: "ckpt-att-1".into(),
                expectations: strict_expectations(),
                now_ms: 1_700_000_000_000,
            },
        );
        drop(client);
        let _ = server.join();
        result
    }

    let one_own_event = vec![
        json!({"sequence": 1, "event": {"type": "round_start", "roundNum": 1}}),
        json!({"sequence": 2, "event": {"type": "tool_complete", "roundNum": 1, "toolCallId": "c21", "toolName": "read_file", "toolContent": "OWN-21", "isError": false}}),
        json!({"sequence": 3, "event": {"type": "round_end", "roundNum": 1, "reason": "tool_calls"}}),
    ];

    // 1. `continue` source with `m == 0` lagging checkpoint aligns using `ckpt-att-0` count=2.
    let src_m0 = checkpoint_archive_with_pairs(
        "ckpt-att-1",
        "att-1",
        "",
        "",
        &[
            ("c11", "read_file", "INH-11"),
            ("c12", "read_file", "INH-12"),
        ],
    );
    let gp_2 = checkpoint_archive_with_pairs(
        "ckpt-att-0",
        "att-0",
        "",
        "",
        &[
            ("c11", "read_file", "INH-11"),
            ("c12", "read_file", "INH-12"),
        ],
    );
    let adopted = run_case("continue", src_m0.clone(), Ok(gp_2), one_own_event.clone())
        .expect("grandparent checkpoint count=2 must align m==0 checkpoint");
    assert_eq!(adopted.settled_tools.len(), 1);
    assert_eq!(adopted.messages.len(), 5);

    // 2. `answer_guidance` source adds +1 for its appended `[ask_human, answer]` pair.
    let src_guidance = checkpoint_archive_with_pairs(
        "ckpt-att-1",
        "att-1",
        "",
        "",
        &[("ask-1", "ask_human", "{\"response\":\"yes\"}")],
    );
    let gp_0 = checkpoint_archive_with_pairs("ckpt-att-0", "att-0", "", "", &[]);
    let adopted = run_case(
        "answer_guidance",
        src_guidance.clone(),
        Ok(gp_0.clone()),
        one_own_event.clone(),
    )
    .expect("answer_guidance grandparent count 0 + 1 must align m==0 checkpoint");
    assert_eq!(adopted.settled_tools.len(), 1);
    // Without `answer_guidance`, the same `gp_0` count=0 does not add +1 and fails closed.
    let err = run_case(
        "continue",
        src_guidance,
        Ok(gp_0.clone()),
        one_own_event.clone(),
    )
    .unwrap_err();
    assert_eq!(err.code, RecoveryRefusalCode::CheckpointToolPrefixMismatch);

    // Pending grandparent archive is ignored (`None`), so `m == 0` fails closed.
    let mut gp_pending = gp_0;
    gp_pending["archive"]["resultStatus"] = json!("pending");
    let err = run_case("continue", src_m0, Ok(gp_pending), one_own_event.clone()).unwrap_err();
    assert_eq!(err.code, RecoveryRefusalCode::CheckpointToolPrefixMismatch);

    // 3. Missing grandparent archive (`database_not_found` or `null`) falls back cleanly to `None`.
    let src_m1 = checkpoint_archive_with_pairs(
        "ckpt-att-1",
        "att-1",
        "",
        "",
        &[
            ("c11", "read_file", "INH-11"),
            ("c21", "read_file", "OWN-21"),
        ],
    );
    let two_own_events = vec![
        json!({"sequence": 1, "event": {"type": "round_start", "roundNum": 1}}),
        json!({"sequence": 2, "event": {"type": "tool_complete", "roundNum": 1, "toolCallId": "c21", "toolName": "read_file", "toolContent": "OWN-21", "isError": false}}),
        json!({"sequence": 3, "event": {"type": "round_end", "roundNum": 1, "reason": "tool_calls"}}),
        json!({"sequence": 4, "event": {"type": "round_start", "roundNum": 2}}),
        json!({"sequence": 5, "event": {"type": "tool_complete", "roundNum": 2, "toolCallId": "c22", "toolName": "read_file", "toolContent": "OWN-22", "isError": false}}),
        json!({"sequence": 6, "event": {"type": "round_end", "roundNum": 2, "reason": "tool_calls"}}),
    ];
    assert!(run_case(
        "continue",
        src_m1.clone(),
        Err(("database_not_found", "not found", false)),
        two_own_events.clone(),
    )
    .is_ok());
    assert!(run_case("continue", src_m1.clone(), Ok(Value::Null), two_own_events).is_ok());

    // 4. Transient storage failure reading `ckpt-att-0` propagates as `StorageFailure`.
    let err = run_case(
        "continue",
        src_m1,
        Err(("database_unavailable", "busy", true)),
        one_own_event,
    )
    .unwrap_err();
    assert_eq!(err.code, RecoveryRefusalCode::StorageFailure);
    assert!(
        err.detail.contains("database_unavailable"),
        "{}",
        err.detail
    );
}

#[test]
fn checkpoint_message_json_and_parse_checkpoint_messages_preserve_is_meta() {
    let mut meta = Message::text(Role::User, "synthetic visual notice");
    meta.is_meta = true;
    let normal = Message::text(Role::User, "real human input");
    let raw = json!([message_json(&meta), message_json(&normal)]);
    assert_eq!(raw[0]["is_meta"], json!(true));
    assert!(raw[1].get("is_meta").is_none());

    let parsed = parse_checkpoint_messages(&raw).unwrap();
    assert_eq!(parsed.len(), 2);
    assert!(parsed[0].is_meta, "is_meta must round-trip as true");
    assert!(
        !parsed[1].is_meta,
        "ordinary user message stays is_meta=false"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn verify_worker_process_dead_handles_mismatched_boot_recycled_start_and_live_self() {
    let self_identity = tofu_process_identity::checkpoint_writer::capture().unwrap();
    let host = local_linux_hostname().unwrap();
    let live = json!({
        "host": host,
        "boot": self_identity["boot_id"],
        "pid_namespace": self_identity["pid_namespace"].as_u64().unwrap().to_string(),
        "pid": self_identity["pid"],
        "started": self_identity["start_ticks"].as_u64().unwrap().to_string(),
    });
    assert!(
        verify_worker_process_dead(&live).is_err(),
        "live current process must refuse takeover"
    );

    // Mismatched boot_id on same host proves reboot -> dead.
    let mut rebooted = live.clone();
    rebooted["boot"] = json!("00000000-0000-0000-0000-000000000000");
    assert!(
        verify_worker_process_dead(&rebooted).is_ok(),
        "mismatched boot_id on same host proves process is dead"
    );

    // Mismatched start_ticks on same PID proves PID reuse -> dead.
    let mut recycled = live.clone();
    recycled["started"] = json!((self_identity["start_ticks"].as_u64().unwrap() + 1).to_string());
    assert!(
        verify_worker_process_dead(&recycled).is_ok(),
        "mismatched start_ticks proves recycled PID is dead"
    );

    // Foreign host refuses takeover (fail closed).
    let mut foreign = live;
    foreign["host"] = json!("other-host.invalid");
    assert!(
        verify_worker_process_dead(&foreign).is_err(),
        "foreign host must fail closed"
    );
}

#[test]
fn announced_without_entry_tracks_distinct_call_ids_for_same_tool_name() {
    let rows = vec![
        json!({"sequence": 1, "event": {"type": "round_start", "roundNum": 1}}),
        json!({"sequence": 2, "event": {"type": "tool_start", "roundNum": 1, "toolCallId": "c1", "toolName": "read_file", "query": "a"}}),
        json!({"sequence": 3, "event": {"type": "tool_start", "roundNum": 1, "toolCallId": "c2", "toolName": "read_file", "query": "b"}}),
        json!({"sequence": 4, "event": {"type": "tool_effect", "toolCallId": "c1", "toolName": "read_file", "executionEffect": {"state": "entered", "operationId": "op1"}}}),
    ];
    let summary = summarize_source_task_log(&rows).unwrap();
    assert_eq!(summary.unsettled_entered_effects.len(), 1);
    assert_eq!(summary.unsettled_entered_effects[0].call_id, "c1");
    assert_eq!(
        summary.announced_without_entry.len(),
        1,
        "second call c2 to same tool name must not be masked by c1"
    );
    assert_eq!(summary.announced_without_entry[0].call_id, "c2");
}

#[test]
fn open_accepted_successor_defers_mismatched_claimed_job_before_returning_error() {
    use crate::engine::serve::bootstrap_turn::mock_storage_tests::{MockReply, MockStorage};
    use std::sync::{Arc, Mutex};

    let deferred_task = Arc::new(Mutex::new(Option::<String>::None));
    let deferred_task_w = Arc::clone(&deferred_task);
    let mock = MockStorage::start("open-successor-defers-mismatch", move |req, _| {
        match req.operation.as_str() {
            "turn.resume.plan.read" => MockReply::Ok(json!({
                "status": "source_pinned",
                "conversationId": "conv-1",
                "turnId": "turn-1",
                "attemptId": "att-1",
                "projectionRevision": 2,
            })),
            "turn.attempt.create" => MockReply::Ok(json!({
                "attempt": {"attemptId": "att-expected"}
            })),
            "worker_job.dispatch" | "turn.attempt.dispatch" | "turn.attempt.dispatch_worker" => {
                MockReply::Ok(json!({
                    "attempt": {"attemptId": "att-expected", "taskId": "conversation-attempt:att-expected"},
                    "job": {"taskId": "conversation-attempt:att-expected"},
                }))
            }
            "worker_job.claim_next" => MockReply::Ok(json!({
                "taskId": "conversation-attempt:att-unrelated",
                "claimOwner": "w-1",
                "fencingToken": 9,
                "replayCursor": 0,
                "cancelSequence": 0,
                "wakeSequence": 0,
            })),
            "worker_job.defer" => {
                *deferred_task_w.lock().unwrap() =
                    req.payload["task_id"].as_str().map(str::to_owned);
                MockReply::Ok(json!({"ok": true}))
            }
            _other => MockReply::Err("not_found", "unexpected storage op"),
        }
    });
    let err = open_accepted_successor(
        mock.client(),
        &OpenSuccessorRequest {
            owner_user_id: 7,
            source: RetiredSourceSnapshot {
                conversation_id: "conv-1".into(),
                turn_id: "turn-1".into(),
                source_attempt_id: "att-1".into(),
                source_task_id: "conversation-attempt:att-1".into(),
                projection_revision: 2,
                source_status: "interrupted".into(),
            },
            operation: "continue".into(),
            config: json!({}),
            worker_id: "w-1".into(),
            worker_process: None,
            now_ms: 1_700_000_000_000,
            lease_ms: 60_000,
            command_id: "cmd-open-1".into(),
        },
    )
    .unwrap_err();
    assert_eq!(err.code, RecoveryRefusalCode::PublicationFenceMismatch);
    assert_eq!(
        deferred_task.lock().unwrap().as_deref(),
        Some("conversation-attempt:att-unrelated"),
        "mismatched claimed job must be deferred immediately instead of leaked"
    );
}
