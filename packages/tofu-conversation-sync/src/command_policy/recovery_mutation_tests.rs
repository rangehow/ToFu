use serde_json::{json, Map, Value};

use super::*;

#[test]
fn file_changes_transition_and_settlement() {
    let turn = json!({
        "projection": {
            "fileChanges": {
                "state": "applied",
                "files": [{"path": "a.py"}],
                "taskId": "task-1"
            }
        }
    });
    let plan =
        plan_file_changes_transition("undo", "cmd-1", turn.as_object().unwrap(), true).unwrap();
    assert_eq!(plan["action"], "proceed");
    assert_eq!(plan["needsPendingWrite"], true);
    assert_eq!(plan["pendingProjection"]["fileChanges"]["state"], "undoing");
}

#[test]
fn create_attempt_and_deliver_while_running_policies() {
    let bad = validate_create_attempt_request(
        json!({"commandId": "c1", "operation": "continue", "expectedProjectionRevision": 1, "humanResponse": "x"})
            .as_object()
            .unwrap(),
        false,
        100,
    );
    assert_eq!(
        bad,
        Err((
            "humanResponse".to_owned(),
            "humanResponse is only valid for answer_guidance".to_owned()
        ))
    );

    let ok = validate_create_attempt_request(
        json!({"commandId": "c1", "operation": "answer_guidance", "expectedProjectionRevision": 1, "guidanceId": "g1", "humanResponse": "yes"})
            .as_object()
            .unwrap(),
        false,
        100,
    )
    .unwrap();
    assert_eq!(ok["mode"], "live_guidance");
    assert_eq!(ok["humanResponseValid"], true);

    let prep = prepare_deliver_while_running(
        json!({"injectMode": "steer", "commandId": "cmd-9"})
            .as_object()
            .unwrap(),
        &json!({"content": "do it", "replyQuotes": ["q1"]}),
        &Value::Null,
        Some(&json!({"currentAttemptId": "att-1"})),
        "injection:user-steer:",
    );
    assert_eq!(prep["active"], true);
    assert_eq!(prep["steerText"], "> q1\n\ndo it");
    assert_eq!(prep["blockId"], "injection:user-steer:cmd-9");
}

#[test]
fn local_undo_and_task_start_planners_match_contract() {
    assert!(local_undo_available(
        &json!([{"path": "a", "undoAvailable": 0}]),
        false
    ));
    assert!(!local_undo_available(
        &json!([{"path": "a", "undoAvailable": false}]),
        false
    ));
    assert!(!local_undo_available(
        &json!([{"path": "a", "source": "remote"}]),
        false
    ));
    assert!(!local_undo_available(
        &json!([{"path": "a", "rootPath": "remote:x"}]),
        false
    ));
    assert!(!local_undo_available(&json!([{"path": "a"}]), true));
    assert!(!local_undo_available(&json!([]), false));

    assert!(owes_input_translation_text(&json!({"content": "hi"})));
    assert!(!owes_input_translation_text(
        &json!({"content": "hi", "_translateDone": true})
    ));
    assert!(!owes_input_translation_text(&json!({"content": "   "})));

    let err_spec = build_attempt_start_error_spec(Some("timeout"), Some("retry"), Some("raw"));
    assert_eq!(err_spec["errorType"], "task_start_failed");
    assert_eq!(err_spec["kwargs"]["hint"], "retry");
    let err_no_hint = build_attempt_start_error_spec(Some("boom"), None, Some("raw"));
    assert_eq!(err_no_hint["kwargs"]["hint"], Value::Null);

    let start = plan_attempt_start(
        json!({"_needsStart": true, "turn": {"conversationId": "c1"}, "attempt": {"attemptId": "a1"}}).as_object().unwrap(),
        json!({"_goalRecoverySourceRunId": "r1", "_goalRecoveryAbortAfterTs": 50.0}).as_object().unwrap(),
        Some(100.0),
        120.0,
    ).unwrap();
    assert_eq!(start["active"], true);
    assert_eq!(start["abortAfterTs"], 50.0);

    let prep = plan_task_start_preparation(
        json!({"flowId": "f1", "autopilot": true, "_resumeModelSwitchFrom": "old", "model": "new"})
            .as_object()
            .unwrap(),
        true,
        true,
        true,
        10.5,
        None,
    );
    assert_eq!(prep["flowSelected"], true);
    assert_eq!(prep["dropAutopilot"], true);
    assert_eq!(prep["abortTaskUpdates"]["_abort_reason"], "send_abort_race");
    assert_eq!(
        prep["externalRuntimeError"]["code"],
        "external_runtime_interactive_only"
    );
    assert_eq!(prep["fallbackEventKwargs"]["fallbackFrom"], "old");
    assert_eq!(prep["flowTaskUpdates"]["_flow_projection"], "flow");
    let prep_override = plan_task_start_preparation(
        json!({"flowId": "f1"}).as_object().unwrap(),
        false,
        false,
        true,
        1.0,
        Some(false),
    );
    assert!(prep_override["flowTaskUpdates"]
        .get("_flow_projection")
        .is_none());

    let lane = validate_create_lane_request(
        json!({"expectedProjectionRevision": 4, "title": ""})
            .as_object()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(lane["title"], "Branch");
    assert_eq!(lane["expected_projection_revision"], 4);

    let restore = plan_restore_accepted_attempt(
        json!({}).as_object().unwrap(),
        json!({"turnId": "t1", "actor": "assistant", "kind": "reply", "settlement": {"cause": "restart_recovery"}}).as_object().unwrap(),
        json!({"conversationId": "c1", "turnId": "t1", "attemptId": "a1", "operation": "continue"}).as_object().unwrap(),
        &json!(7),
        Some(&[json!("c1"), json!("t1"), json!("a1")]),
        &["restart_recovery".to_owned()],
        false,
    ).unwrap();
    assert_eq!(restore["needsRepeatableCut"], true);
    assert_eq!(restore["needsResumeDigest"], true);
    assert_eq!(restore["needsJournalFileCarry"], true);

    let steer = build_steer_response(None, "cmd1", "blk1", "c1", true, Some(9));
    assert_eq!(steer["steered"], true);
    assert_eq!(steer["idempotentReplay"], true);
    assert_eq!(steer["conversationRevision"], 9);
}

#[test]
fn file_changes_undo_redo_settlement_and_mutation_outcomes() {
    // Invalid op / missing commandId / missing revision fail with exact kinds.
    let empty_turn = json!({});
    assert_eq!(
        plan_file_changes_command("delete", &Map::new(), empty_turn.as_object().unwrap(), None)
            ["kind"],
        "value_error"
    );
    assert_eq!(
        plan_file_changes_command("undo", &Map::new(), empty_turn.as_object().unwrap(), None)
            ["field"],
        "commandId"
    );
    assert_eq!(
        plan_file_changes_command(
            "undo",
            json!({"commandId": "c1"}).as_object().unwrap(),
            empty_turn.as_object().unwrap(),
            None
        )["field"],
        "expectedProjectionRevision"
    );

    // Full undo -> idempotent pending -> settlement -> idempotent replay -> redo cycle.
    let applied_turn = json!({
        "currentAttemptId": "att-1",
        "projection": {
            "fileChanges": {
                "state": "applied",
                "files": [{"path": "a.rs"}],
                "taskId": "task-1"
            }
        }
    });
    // Cannot redo when already applied.
    assert_eq!(
        plan_file_changes_transition("redo", "c-redo", applied_turn.as_object().unwrap(), true),
        Err((
            "bad_request".to_owned(),
            "file changes are applied; cannot redo".to_owned()
        ))
    );
    // Undo unavailable refuses.
    assert_eq!(
        plan_file_changes_transition("undo", "c-undo", applied_turn.as_object().unwrap(), false),
        Err((
            "bad_request".to_owned(),
            "Undo is unavailable for these file changes".to_owned()
        ))
    );

    // Command planner computes local_undo_ok automatically from files.
    let cmd_ok = plan_file_changes_command(
        "undo",
        json!({"commandId": "c-undo", "expectedProjectionRevision": 1})
            .as_object()
            .unwrap(),
        applied_turn.as_object().unwrap(),
        None,
    );
    assert_eq!(cmd_ok["ok"], true);
    assert_eq!(cmd_ok["currentAttemptId"], "att-1");
    assert_eq!(cmd_ok["plan"]["needsPendingWrite"], true);

    let pending_turn = json!({"projection": cmd_ok["plan"]["pendingProjection"]});
    // Replaying the same commandId while undoing proceeds without rewriting pending state.
    let replay_pending =
        plan_file_changes_transition("undo", "c-undo", pending_turn.as_object().unwrap(), true)
            .unwrap();
    assert_eq!(replay_pending["action"], "proceed");
    assert_eq!(replay_pending["needsPendingWrite"], false);

    // Settlement fails when block disappeared or commandId was superseded.
    assert_eq!(
        merge_file_changes_settlement(
            json!({}).as_object().unwrap(),
            "c-undo",
            "undone",
            None,
            None
        ),
        Err("The file changes block disappeared before this command settled.".to_owned())
    );
    assert_eq!(
        merge_file_changes_settlement(
            pending_turn.as_object().unwrap(),
            "c-other",
            "undone",
            None,
            None
        ),
        Err("A newer file changes command replaced this command.".to_owned())
    );

    let settled_proj = merge_file_changes_settlement(
        pending_turn.as_object().unwrap(),
        "c-undo",
        "undone",
        Some(&json!({"undone": 1})),
        None,
    )
    .unwrap();
    assert_eq!(settled_proj["fileChanges"]["state"], "undone");
    assert!(settled_proj["fileChanges"].get("error").is_none());

    let settled_turn = json!({"projection": Value::Object(settled_proj)});
    // Replaying same commandId after target state reached returns idempotent_replay.
    let idemp =
        plan_file_changes_transition("undo", "c-undo", settled_turn.as_object().unwrap(), true)
            .unwrap();
    assert_eq!(idemp["action"], "idempotent_replay");
    assert_eq!(idemp["effect"], json!({"undone": 1}));

    // Redo from undone transitions to redoing.
    let redo =
        plan_file_changes_transition("redo", "c-redo", settled_turn.as_object().unwrap(), true)
            .unwrap();
    assert_eq!(redo["pendingProjection"]["fileChanges"]["state"], "redoing");
    assert_eq!(redo["targetState"], "applied");

    // classify_file_mutation_outcome covers fault, bad_request, and ok across undo/redo.
    assert_eq!(
        classify_file_mutation_outcome("undo", &Value::Null)["kind"],
        "fault"
    );
    assert_eq!(
        classify_file_mutation_outcome("undo", &json!({"ok": false, "refused": false}))["kind"],
        "fault"
    );
    assert_eq!(
        classify_file_mutation_outcome(
            "undo",
            &json!({"ok": false, "refused": true, "error": "conflict"})
        ),
        json!({"kind": "bad_request", "message": "conflict"})
    );
    assert_eq!(
        classify_file_mutation_outcome(
            "undo",
            &json!({"ok": true, "details": {"failed": [{"path": "a.rs", "reason": "dirty", "refused": false}]}})
        )["kind"],
        "fault"
    );
    assert_eq!(
        classify_file_mutation_outcome(
            "undo",
            &json!({"ok": true, "details": {"failed": [{"path": "a.rs", "reason": "dirty", "refused": true}]}})
        ),
        json!({"kind": "bad_request", "message": "Could not undo a.rs: dirty"})
    );
    assert_eq!(
        classify_file_mutation_outcome("undo", &json!({"ok": true, "undone": 0})),
        json!({"kind": "bad_request", "message": "No recorded file changes remain to undo for this turn"})
    );
    assert_eq!(
        classify_file_mutation_outcome("undo", &json!({"ok": true, "undone": 2}))["kind"],
        "ok"
    );
    assert_eq!(
        classify_file_mutation_outcome("redo", &json!({"ok": true}))["kind"],
        "ok"
    );
}

#[test]
fn guidance_checkpoint_carry_delivery_guards_and_recovery_edge_paths() {
    // Guidance anchor, answer validation, replay conflict, gap round, and built round.
    let turn_with_anchor = json!({
        "settlement": {
            "resumeOptions": [
                {"operation": "continue"},
                {"operation": "answer_guidance", "anchor": {"guidanceId": "g-1", "toolCallId": "tc-1"}}
            ]
        }
    });
    assert_eq!(
        answer_guidance_anchor(turn_with_anchor.as_object().unwrap()),
        Some(json!({"guidanceId": "g-1", "toolCallId": "tc-1"}))
    );
    let fresh_ans =
        validate_answer_guidance_turn(turn_with_anchor.as_object().unwrap(), None, "proceed")
            .unwrap();
    assert_eq!(fresh_ans["needsChoiceCheck"], true);
    assert_eq!(fresh_ans["answer"]["guidanceId"], "g-1");

    // Accepted replay matches verbatim response and rejects conflicting response.
    let acc = json!({"guidanceId": "g-1", "toolCallId": "tc-1", "response": "proceed"});
    let replay_ok =
        validate_answer_guidance_turn(turn_with_anchor.as_object().unwrap(), Some(&acc), "proceed")
            .unwrap();
    assert_eq!(replay_ok["needsChoiceCheck"], false);
    assert_eq!(
        validate_answer_guidance_turn(turn_with_anchor.as_object().unwrap(), Some(&acc), "abort"),
        Err((
            "humanResponse".to_owned(),
            "answer_guidance command already accepted a different response".to_owned()
        ))
    );
    assert_eq!(
        validate_answer_guidance_turn(json!({}).as_object().unwrap(), None, "proceed"),
        Err((
            "operation".to_owned(),
            "answer_guidance is not available for the current settlement".to_owned()
        ))
    );

    // build_answered_guidance_round and validate_answer_guidance_gap_round.
    let gap = json!({
        "toolName": "ask_human",
        "status": "awaiting_human",
        "guidanceId": "g-1",
        "guidanceQuestion": "Ship?"
    });
    assert_eq!(
        validate_answer_guidance_gap_round(
            &json!({"guidanceId": "g-1", "response": "yes"}),
            Some(&gap),
            Some(0),
            Some("missing_tool_result")
        ),
        Ok(json!({"guidanceId": "g-1", "response": "yes"}))
    );
    assert_eq!(
        validate_answer_guidance_gap_round(
            &Value::Null,
            Some(&gap),
            Some(0),
            Some("missing_tool_result")
        ),
        Err("answer_guidance requires a human answer".to_owned())
    );
    assert_eq!(
        validate_answer_guidance_gap_round(
            &json!({"guidanceId": "g-1", "response": "yes"}),
            Some(&gap),
            None,
            Some("missing_tool_result")
        ),
        Err("the interrupted question no longer matches this answer".to_owned())
    );
    let built = build_answered_guidance_round(gap.as_object().unwrap(), "g-1", "yes");
    assert_eq!(built["status"], "done");
    assert_eq!(built["toolContent"], "Human response: yes");
    assert_eq!(built["results"][0]["badge"], "answered");
    assert_eq!(built["results"][0]["title"], "Ship?");

    // Resume checkpoint carry fields (files + progress + notes filtered by surviving attemptIds).
    let proj = json!({
        "modifiedFileList": ["a.rs", "", {"path": "b.rs"}, {}],
        "modifiedFiles": 5,
        "modifiedFilesTruncated": true,
        "todoState": [{"id": "1"}],
        "usage": {"total": 100},
        "usageComplete": false,
        "apiRounds": 3,
        "segments": [
            {"type": "system_note", "text": "kept", "attemptId": "a1", "reason": "r1"},
            {"type": "system_note", "text": "dropped", "attemptId": "a-gone"},
            {"type": "system_note", "text": "global", "noteKind": "warn", "action": "stop"}
        ]
    });
    let rounds = vec![json!({"attemptId": "a1"})];
    let carried = resume_checkpoint_carry_fields(proj.as_object().unwrap(), &rounds);
    assert_eq!(
        carried["checkpointModifiedFileList"],
        json!(["a.rs", {"path": "b.rs"}])
    );
    assert_eq!(carried["checkpointModifiedFiles"], 5);
    assert_eq!(carried["checkpointModifiedFilesTruncated"], true);
    assert_eq!(carried["checkpointApiRounds"], 3);
    let notes = carried["checkpointInjectedNotes"].as_array().unwrap();
    assert_eq!(notes.len(), 2);
    assert_eq!(notes[0]["text"], "kept");
    assert_eq!(notes[1]["kind"], "warn");
    assert_eq!(notes[1]["action"], "stop");

    // Model switch detection & journal resume floor ms-vs-sec normalization.
    let parent = json!({"projection": {"contextSnapshot": {"snapshot": {"model": "m-old"}}}});
    assert_eq!(
        extract_resume_model_switch_from(Some(&parent), "m-new"),
        "m-old"
    );
    assert_eq!(extract_resume_model_switch_from(Some(&parent), "m-old"), "");
    assert_eq!(extract_resume_model_switch_from(Some(&parent), ""), "");

    let floor_ms = normalize_journal_resume_floor(
        json!({"createdAt": 1_700_000_000_000_i64, "conversationId": "c1"})
            .as_object()
            .unwrap(),
        json!({"projectPath": "/repo", "projectPaths": ["/repo", ""]})
            .as_object()
            .unwrap(),
    );
    assert_eq!(floor_ms["active"], true);
    assert_eq!(floor_ms["floor"], 1_700_000_000.0);
    assert_eq!(floor_ms["projectPaths"], json!(["/repo"]));
    assert_eq!(
        normalize_journal_resume_floor(
            json!({"createdAt": 0}).as_object().unwrap(),
            json!({"projectPath": "/repo"}).as_object().unwrap()
        ),
        json!({"active": false})
    );

    // parse_dispatchable_attempt_row handles string ms, fallback createdAt, and invalid shape.
    assert_eq!(
        parse_dispatchable_attempt_row(&Value::Null),
        Err("Dispatchable attempt has an invalid shape".to_owned())
    );
    assert!(parse_dispatchable_attempt_row(&json!({
        "turn": {"turnId": "t1"},
        "attempt": {"attemptId": "a1"},
        "config": {"model": "m1"}
    }))
    .is_err());
    assert!(parse_dispatchable_attempt_row(&json!({
        "userId": 0,
        "turn": {"turnId": "t1"},
        "attempt": {"attemptId": "a1"},
        "config": {"model": "m1"}
    }))
    .is_err());
    assert!(parse_dispatchable_attempt_row(&json!({
        "userId": -3,
        "turn": {"turnId": "t1"},
        "attempt": {"attemptId": "a1"},
        "config": {"model": "m1"}
    }))
    .is_err());
    let parsed_row = parse_dispatchable_attempt_row(&json!({
        "userId": 7,
        "turn": {"turnId": "t1"},
        "attempt": {"attemptId": "a1", "createdAt": 5000.0},
        "config": {"model": "m1", "_dispatchRequestStartedAtMs": "12000"}
    }))
    .unwrap();
    assert_eq!(parsed_row["abortAfterTs"], 12.0);
    assert!(parsed_row["runtimeConfig"]
        .get(ATTEMPT_DISPATCH_REQUEST_STARTED_AT_MS_CONFIG_KEY)
        .is_none());

    // Deliver-while-running preFallbackReason branches and alreadyCommitted.
    assert_eq!(
        prepare_deliver_while_running(
            json!({"injectMode": "other"}).as_object().unwrap(),
            &Value::Null,
            &Value::Null,
            None,
            "p:"
        ),
        json!({"active": false})
    );
    let no_text = prepare_deliver_while_running(
        json!({"injectMode": "steer", "commandId": "c1"})
            .as_object()
            .unwrap(),
        &json!({"content": "   "}),
        &Value::Null,
        Some(&json!({"currentAttemptId": "a1"})),
        "p:",
    );
    assert_eq!(no_text["preFallbackReason"], "no_steer_text");
    let no_attempt = prepare_deliver_while_running(
        json!({"injectMode": "steer", "commandId": "c1"})
            .as_object()
            .unwrap(),
        &json!({"content": "hi"}),
        &Value::Null,
        Some(&json!({"projection": {"_userSteerInjects": [{"blockId": "p:c1"}]}})),
        "p:",
    );
    assert_eq!(no_attempt["preFallbackReason"], "no_live_attempt");
    assert_eq!(no_attempt["alreadyCommitted"], true);

    // validate_create_turn_guards refuses untrusted recovery and review without recovery source.
    assert_eq!(
        validate_create_turn_guards(
            false,
            true,
            100.0,
            Some("obj"),
            Some("run-1"),
            None,
            false,
            None,
            false
        ),
        Err("Goal recovery requires a trusted Goal continuation".to_owned())
    );
    assert_eq!(
        validate_create_turn_guards(true, false, 100.0, None, None, None, true, None, false),
        Err("Review continuity requires an accepted recovery source".to_owned())
    );
    let guarded = validate_create_turn_guards(
        true,
        true,
        100.0,
        Some("obj"),
        Some("run-1"),
        Some(90.0),
        true,
        Some(70.0),
        false,
    )
    .unwrap();
    assert_eq!(guarded["cancellationStartedAt"], 70.0);
    assert_eq!(guarded["strictLane"], true);

    // plan_restore_accepted_attempt binding mismatch & plan_attempt_start missing identity.
    assert_eq!(
        plan_restore_accepted_attempt(
            &Map::new(),
            json!({}).as_object().unwrap(),
            json!({"conversationId": "c1", "turnId": "t1", "attemptId": "a1"})
                .as_object()
                .unwrap(),
            &json!(1),
            Some(&[json!("c1"), json!("t1"), json!("a-wrong")]),
            &[],
            false
        ),
        Err("Detect command references a different accepted attempt".to_owned())
    );
    assert_eq!(
        plan_attempt_start(
            json!({"_needsStart": false}).as_object().unwrap(),
            &Map::new(),
            None,
            10.0
        ),
        Ok(json!({"active": false}))
    );
    assert_eq!(
        plan_attempt_start(
            json!({"_needsStart": true}).as_object().unwrap(),
            &Map::new(),
            None,
            10.0
        ),
        Err("Accepted attempt is missing its identity".to_owned())
    );

    // validate_update_turn_request & phase2 missing data/config.
    assert_eq!(
        validate_update_turn_request(json!({}).as_object().unwrap(), None),
        Err((
            "expectedProjectionRevision".to_owned(),
            "expectedProjectionRevision required".to_owned()
        ))
    );
    assert_eq!(
        validate_update_turn_request(
            json!({"expectedProjectionRevision": 1, "projection": "bad"})
                .as_object()
                .unwrap(),
            None
        ),
        Err((
            "projection".to_owned(),
            "projection object required".to_owned()
        ))
    );
    assert_eq!(
        plan_create_turn_phase2(json!({}).as_object().unwrap()),
        Err("missing data".to_owned())
    );
    assert_eq!(
        plan_create_turn_phase2(json!({"data": {}}).as_object().unwrap()),
        Err("missing config".to_owned())
    );
    assert_eq!(
        plan_queued_delivery(json!({}).as_object().unwrap()),
        Err("missing data".to_owned())
    );
}
