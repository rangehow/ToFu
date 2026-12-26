use super::mock_storage_tests::{MockReply, MockStorage};
use super::*;

#[test]
fn active_turn_registry_deferred_attempt_helpers_and_same_pid_recovery() {
    let reg = ActiveTurnRegistry::new();
    assert!(!reg.is_deferred_attempt("att-def-1"));
    assert!(!reg.take_deferred_attempt("att-def-1"));
    reg.mark_deferred_attempt("att-def-1");
    assert!(reg.is_deferred_attempt("att-def-1"));
    assert!(reg.take_deferred_attempt("att-def-1"));
    assert!(!reg.is_deferred_attempt("att-def-1"));
    assert!(!reg.take_deferred_attempt("att-def-1"));

    let same_pid_attempt = json!({
        "attemptId": "att-live",
        "config": {
            WORKER_EXECUTION_CONFIG_KEY: {
                "process": { "pid": std::process::id() }
            }
        }
    });
    let claim = WorkerClaim {
        worker_id: "w-1".into(),
        fencing_token: 3,
    };

    // 1. Same-PID attempt still actively registered in `ActiveTurnRegistry`:
    //    must fail closed without issuing ANY storage retirement or job finish.
    let live_mock = MockStorage::start("same-pid-live", |req, _| {
        panic!(
            "live same-PID attempt must not touch storage, got {}",
            req.operation
        );
    });
    let _live_guard = live_mock
        .ctx()
        .registry
        .register(crate::engine::resident::ActiveTurnRegistration {
            owner_user_id: 7,
            task_id: "task-live".into(),
            conversation_id: "conv-1".into(),
            turn_id: "turn-1".into(),
            attempt_id: "att-live".into(),
            status: "running".into(),
            cancel: CancelToken::new(),
            pid: Some(std::process::id()),
        })
        .unwrap();
    assert!(live_mock.ctx().registry.has_live_attempt("att-live"));
    assert_eq!(
        recover_crashed_running_attempt(
            live_mock.ctx(),
            &json!({"status": "claimed"}),
            "task-live",
            &claim,
            &same_pid_attempt,
            "conv-1",
            "turn-1",
            "att-live",
        ),
        super::execute_job::JobSettlement::Deferred
    );

    // 2. Same-PID deferred attempt whose terminal commit ALREADY landed in
    //    storage (`completed`): must finish the worker job as `succeeded`
    //    without retiring the attempt as `server_restart`.
    let completed_job_code = Arc::new(Mutex::new(Option::<String>::None));
    let completed_job_code_w = Arc::clone(&completed_job_code);
    let completed_mock = MockStorage::start("same-pid-already-completed", move |req, _| match req
        .operation
        .as_str()
    {
        "turn.attempt.get" => MockReply::Ok(json!({
            "attemptId": "att-done",
            "status": "completed",
        })),
        "worker_job.complete" => {
            assert_eq!(req.payload["terminal_status"], "succeeded");
            *completed_job_code_w.lock().unwrap() =
                req.payload["error"]["code"].as_str().map(str::to_owned);
            MockReply::Ok(json!({"ok": true, "job": {"status": "succeeded"}}))
        }
        "queue.list" | "queue.dequeue" => MockReply::Ok(json!([])),
        other => panic!("unexpected op during already-terminal deferred recovery: {other}"),
    });
    completed_mock
        .ctx()
        .registry
        .mark_deferred_attempt("att-done");
    assert_eq!(
        recover_crashed_running_attempt(
            completed_mock.ctx(),
            &json!({"status": "suspended"}),
            "task-done",
            &claim,
            &json!({
                "attemptId": "att-done",
                "config": {
                    WORKER_EXECUTION_CONFIG_KEY: {
                        "process": { "pid": std::process::id() }
                    }
                }
            }),
            "conv-1",
            "turn-1",
            "att-done",
        ),
        super::execute_job::JobSettlement::Completed
    );
    assert_eq!(
        completed_job_code.lock().unwrap().as_deref(),
        Some("deferred_attempt_already_terminal")
    );
    assert!(
        !completed_mock
            .ctx()
            .registry
            .is_deferred_attempt("att-done"),
        "deferred flag must be consumed on recovery"
    );

    // 3. Same-PID deferred attempt still `running` in storage: must retire
    //    with `cause: "deferred_terminal_recovery"` (NEVER `server_restart`)
    //    and close the job with `deferred_terminal_recovery_retired`.
    let saw_cause = Arc::new(Mutex::new(Option::<String>::None));
    let saw_job_code = Arc::new(Mutex::new(Option::<String>::None));
    let saw_cause_w = Arc::clone(&saw_cause);
    let saw_job_code_w = Arc::clone(&saw_job_code);
    let deferred_running_mock = MockStorage::start("same-pid-deferred-running", move |req, _| {
        match req.operation.as_str() {
            "turn.attempt.get" => MockReply::Ok(json!({
                "attemptId": "att-def",
                "conversationId": "conv-1",
                "turnId": "turn-1",
                "taskId": "task-def",
                "status": "running",
            })),
            "turn.get" => MockReply::Ok(json!({
                "turnId": "turn-1",
                "currentAttemptId": "att-def",
                "projectionRevision": 2,
                "projection": {},
                "settlement": {"outcome": "interrupted", "resumeOptions": []},
            })),
            "worker_job.claim_state" => MockReply::Ok(json!({"ok": true})),
            "event.list" => MockReply::Ok(json!([])),
            "turn.event.record" => {
                let cause = req.payload["settlement"]["cause"]
                    .as_str()
                    .unwrap_or("")
                    .to_owned();
                *saw_cause_w.lock().unwrap() = Some(cause);
                MockReply::Ok(json!({"applied": true}))
            }
            "turn.resume.plan.read" => MockReply::Ok(json!({
                "status": "source_pinned",
                "conversationId": "conv-1",
                "turnId": "turn-1",
                "attemptId": "att-def",
                "projectionRevision": 2,
                "sourceStatus": "interrupted",
            })),
            "worker_job.complete" => {
                let code = req.payload["error"]["code"]
                    .as_str()
                    .unwrap_or("")
                    .to_owned();
                *saw_job_code_w.lock().unwrap() = Some(code);
                MockReply::Ok(json!({"ok": true, "job": {"status": "cancelled"}}))
            }
            "queue.list" | "queue.dequeue" | "compaction_archive.list" => MockReply::Ok(json!([])),
            _other => MockReply::Err("not_found", "unexpected storage op"),
        }
    });
    deferred_running_mock
        .ctx()
        .registry
        .mark_deferred_attempt("att-def");
    assert_eq!(
        recover_crashed_running_attempt(
            deferred_running_mock.ctx(),
            &json!({"status": "suspended"}),
            "task-def",
            &claim,
            &json!({
                "attemptId": "att-def",
                "config": {
                    WORKER_EXECUTION_CONFIG_KEY: {
                        "process": { "pid": std::process::id() }
                    }
                }
            }),
            "conv-1",
            "turn-1",
            "att-def",
        ),
        super::execute_job::JobSettlement::Completed
    );
    assert_eq!(
        saw_cause.lock().unwrap().as_deref(),
        Some("deferred_terminal_recovery"),
        "same-PID deferred attempt must never stamp phantom server_restart"
    );
    assert_eq!(
        saw_job_code.lock().unwrap().as_deref(),
        Some("deferred_terminal_recovery_retired")
    );
}

#[test]
fn recover_crashed_running_attempt_refuses_missing_pid_live_registry_attempt() {
    // 缺PID + suspended + attempt running, but attempt is still live in this
    // process registry: real in-flight must NOT be prematurely retired.
    let touched = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let touched_w = Arc::clone(&touched);
    let mock = MockStorage::start("no-pid-live-registry", move |_req, _| {
        touched_w.store(true, Ordering::SeqCst);
        MockReply::Err(
            "unexpected",
            "live missing-PID attempt must not touch storage",
        )
    });
    let _live_guard = mock
        .ctx()
        .registry
        .register(crate::engine::resident::ActiveTurnRegistration {
            owner_user_id: 7,
            task_id: "task-nopid-live".into(),
            conversation_id: "conv-1".into(),
            turn_id: "turn-1".into(),
            attempt_id: "att-nopid-live".into(),
            status: "running".into(),
            cancel: CancelToken::new(),
            pid: Some(std::process::id()),
        })
        .unwrap();
    assert!(mock.ctx().registry.has_live_attempt("att-nopid-live"));
    assert_eq!(
        recover_crashed_running_attempt(
            mock.ctx(),
            &json!({"status": "suspended"}),
            "task-nopid-live",
            &WorkerClaim {
                worker_id: "w-1".into(),
                fencing_token: 3,
            },
            &json!({
                "attemptId": "att-nopid-live",
                "status": "running",
                "config": {}
            }),
            "conv-1",
            "turn-1",
            "att-nopid-live",
        ),
        super::execute_job::JobSettlement::Deferred
    );
    assert!(
        !touched.load(Ordering::SeqCst),
        "real in-flight missing-PID attempt must not be prematurely retired"
    );
}

#[test]
fn recover_crashed_running_attempt_recovers_missing_pid_suspended_orphan_without_live_registry() {
    // 缺PID + suspended + attempt running, no live registry, valid claim:
    // dead/orphaned attempt can be recovered (no in-process liveness proof).
    let saw_cause = Arc::new(Mutex::new(Option::<String>::None));
    let saw_job_code = Arc::new(Mutex::new(Option::<String>::None));
    let saw_cause_w = Arc::clone(&saw_cause);
    let saw_job_code_w = Arc::clone(&saw_job_code);
    let mock = MockStorage::start("no-pid-orphan-recover", move |req, _| {
        match req.operation.as_str() {
            "turn.attempt.get" => MockReply::Ok(json!({
                "attemptId": "att-orphan",
                "conversationId": "conv-1",
                "turnId": "turn-1",
                "taskId": "task-orphan",
                "status": "running",
            })),
            "turn.get" => MockReply::Ok(json!({
                "turnId": "turn-1",
                "currentAttemptId": "att-orphan",
                "projectionRevision": 2,
                "projection": {},
                "settlement": {"outcome": "interrupted", "resumeOptions": []},
            })),
            "worker_job.claim_state" => MockReply::Ok(json!({"ok": true})),
            "event.list" => MockReply::Ok(json!([])),
            "turn.event.record" => {
                let cause = req.payload["settlement"]["cause"]
                    .as_str()
                    .unwrap_or("")
                    .to_owned();
                *saw_cause_w.lock().unwrap() = Some(cause);
                MockReply::Ok(json!({"applied": true}))
            }
            "turn.resume.plan.read" => MockReply::Ok(json!({
                "status": "source_pinned",
                "conversationId": "conv-1",
                "turnId": "turn-1",
                "attemptId": "att-orphan",
                "projectionRevision": 2,
                "sourceStatus": "interrupted",
            })),
            "worker_job.complete" => {
                let code = req.payload["error"]["code"]
                    .as_str()
                    .unwrap_or("")
                    .to_owned();
                *saw_job_code_w.lock().unwrap() = Some(code);
                MockReply::Ok(json!({"ok": true, "job": {"status": "cancelled"}}))
            }
            "queue.list" | "queue.dequeue" | "compaction_archive.list" => MockReply::Ok(json!([])),
            _other => MockReply::Err("not_found", "unexpected storage op"),
        }
    });
    assert_eq!(
        recover_crashed_running_attempt(
            mock.ctx(),
            &json!({"status": "suspended"}),
            "task-orphan",
            &WorkerClaim {
                worker_id: "w-1".into(),
                fencing_token: 3,
            },
            &json!({
                "attemptId": "att-orphan",
                "status": "running",
                "config": {}
            }),
            "conv-1",
            "turn-1",
            "att-orphan",
        ),
        super::execute_job::JobSettlement::Completed
    );
    assert_eq!(
        saw_cause.lock().unwrap().as_deref(),
        Some("deferred_terminal_recovery"),
        "suspended no-PID orphan should recover via deferred_terminal_recovery, not server_restart"
    );
    assert_eq!(
        saw_job_code.lock().unwrap().as_deref(),
        Some("deferred_terminal_recovery_retired")
    );
}

#[test]
fn recover_crashed_running_attempt_storage_fault_does_not_replay_or_fake_success() {
    // 缺PID + claimed (not suspended) + attempt running, no live registry, valid claim.
    // Storage fault during retirement: no side-effect replay, no fake success.
    // Re-read shows attempt already terminal => close job as failed with storage error.
    let attempt_gets = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let attempt_gets_w = Arc::clone(&attempt_gets);
    let saw_job_code = Arc::new(Mutex::new(Option::<String>::None));
    let saw_job_status = Arc::new(Mutex::new(Option::<String>::None));
    let saw_job_code_w = Arc::clone(&saw_job_code);
    let saw_job_status_w = Arc::clone(&saw_job_status);
    let event_record_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let event_record_calls_w = Arc::clone(&event_record_calls);
    let mock = MockStorage::start("no-pid-storage-fault", move |req, _| {
        match req.operation.as_str() {
            "turn.attempt.get" => {
                let n = attempt_gets_w.fetch_add(1, Ordering::SeqCst);
                let status = if n == 0 { "running" } else { "interrupted" };
                MockReply::Ok(json!({
                    "attemptId": "att-fault",
                    "conversationId": "conv-1",
                    "turnId": "turn-1",
                    "taskId": "task-fault",
                    "status": status,
                    "config": {}
                }))
            }
            "turn.get" => MockReply::Ok(json!({
                "turnId": "turn-1",
                "currentAttemptId": "att-fault",
                "projectionRevision": 2,
                "projection": {},
                "settlement": {"outcome": "interrupted", "resumeOptions": []},
            })),
            "worker_job.claim_state" => MockReply::Ok(json!({"ok": true})),
            "event.list" => MockReply::Ok(json!([])),
            "turn.event.record" => {
                event_record_calls_w.fetch_add(1, Ordering::SeqCst);
                MockReply::Err("unavailable", "injected storage fault")
            }
            "turn.resume.plan.read" => MockReply::Ok(json!({
                "status": "source_pinned",
                "conversationId": "conv-1",
                "turnId": "turn-1",
                "attemptId": "att-fault",
                "projectionRevision": 2,
                "sourceStatus": "interrupted",
            })),
            "worker_job.complete" => {
                *saw_job_status_w.lock().unwrap() =
                    req.payload["terminal_status"].as_str().map(str::to_owned);
                *saw_job_code_w.lock().unwrap() =
                    req.payload["error"]["code"].as_str().map(str::to_owned);
                MockReply::Ok(json!({"ok": true, "job": {"status": "failed"}}))
            }
            "queue.list" | "queue.dequeue" | "compaction_archive.list" => MockReply::Ok(json!([])),
            _other => MockReply::Err("not_found", "unexpected storage op"),
        }
    });
    assert_eq!(
        recover_crashed_running_attempt(
            mock.ctx(),
            &json!({"status": "claimed"}),
            "task-fault",
            &WorkerClaim {
                worker_id: "w-1".into(),
                fencing_token: 3,
            },
            &json!({
                "attemptId": "att-fault",
                "status": "running",
                "config": {}
            }),
            "conv-1",
            "turn-1",
            "att-fault",
        ),
        super::execute_job::JobSettlement::Completed
    );
    assert!(
        event_record_calls.load(Ordering::SeqCst) >= 1,
        "retirement should have been attempted"
    );
    assert_eq!(
        saw_job_status.lock().unwrap().as_deref(),
        Some("failed"),
        "storage fault with non-live source must not fake success"
    );
    assert_eq!(
        saw_job_code.lock().unwrap().as_deref(),
        Some("storage_failure"),
        "error should surface storage failure, not replay side effects"
    );
}

#[test]
fn retire_dead_external_runtime_attempt_advertises_only_regenerate_without_checkpoint() {
    let saw_options = Arc::new(Mutex::new(Vec::<Value>::new()));
    let saw_options_w = Arc::clone(&saw_options);
    let mock = MockStorage::start("retire-ext-no-ckpt", move |req, _| {
        match req.operation.as_str() {
            "turn.attempt.get" => MockReply::Ok(json!({
                "attemptId": "att-ext",
                "conversationId": "conv-ext",
                "turnId": "turn-ext",
                "taskId": "conversation-attempt:att-ext",
                "status": "running",
                "config": {
                    "model": "opencode-go/muse-ember-1.1",
                    "externalRuntime": {"runtime": "opencode_acp", "subscription": "opencode"},
                },
            })),
            "turn.get" => MockReply::Ok(json!({
                "turnId": "turn-ext",
                "currentAttemptId": "att-ext",
                "projectionRevision": 4,
                "projection": {"content": "", "thinking": "", "toolRounds": []},
                "settlement": {},
            })),
            "worker_job.claim_state" => MockReply::Ok(json!({"ok": true})),
            "event.list" => MockReply::Ok(json!([])),
            "compaction_archive.get" => {
                MockReply::Err("database_not_found", "no checkpoint archive")
            }
            "turn.event.record" => {
                if let Some(opts) = req.payload["settlement"]["resumeOptions"].as_array() {
                    *saw_options_w.lock().unwrap() = opts.clone();
                }
                MockReply::Ok(json!({"applied": true}))
            }
            "turn.resume.plan.read" => MockReply::Ok(json!({
                "status": "source_pinned",
                "conversationId": "conv-ext",
                "turnId": "turn-ext",
                "attemptId": "att-ext",
                "projectionRevision": 4,
                "sourceStatus": "interrupted",
            })),
            _ => MockReply::Err("not_found", "unexpected"),
        }
    });
    let claim = WorkerClaim {
        worker_id: "worker-test".into(),
        fencing_token: 9,
    };
    let retired = crate::engine::recovery::retire_dead_source_attempt(
        &mock.ctx().client,
        &crate::engine::recovery::RetireSourceRequest {
            owner_user_id: mock.ctx().owner_user_id,
            conversation_id: "conv-ext".into(),
            turn_id: "turn-ext".into(),
            source_attempt_id: "att-ext".into(),
            proof: crate::engine::recovery::DeadProcessProof::WorkerTakeoverClaim(claim),
            cause: "deferred_terminal_recovery".into(),
            now_ms: 1_800_000_000_000,
            command_id: "retire-ext-1".into(),
        },
    )
    .expect("retiring dead external attempt must succeed");
    assert_eq!(retired.source_status, "interrupted");
    assert_eq!(
        *saw_options.lock().unwrap(),
        vec![json!({"operation": "regenerate", "anchor": {"type": "turn_start"}})],
        "external-runtime attempt without a checkpoint must not advertise continue/checkpoint_resume"
    );
}

#[test]
fn retire_dead_produced_native_attempt_gates_continue_on_actual_checkpoint() {
    for (tag, has_checkpoint, expected_ops) in [
        ("no-ckpt", false, vec!["regenerate"]),
        (
            "with-ckpt",
            true,
            vec!["continue", "checkpoint_resume", "regenerate"],
        ),
    ] {
        let saw_options = Arc::new(Mutex::new(Vec::<Value>::new()));
        let saw_options_w = Arc::clone(&saw_options);
        let mock = MockStorage::start(tag, move |req, _| match req.operation.as_str() {
            "turn.attempt.get" => MockReply::Ok(json!({
                "attemptId": "att-native",
                "conversationId": "conv-native",
                "turnId": "turn-native",
                "taskId": "conversation-attempt:att-native",
                "status": "running",
                "config": {"model": "gemini-4-neon"},
            })),
            "turn.get" => MockReply::Ok(json!({
                "turnId": "turn-native",
                "currentAttemptId": "att-native",
                "projectionRevision": 7,
                "projection": {
                    "content": "",
                    "thinking": "planning",
                    "toolRounds": [{"toolCallId": "c1", "toolName": "list_files", "status": "searching"}],
                    "usage": {"rounds": 1, "totalTokens": 500},
                },
                "settlement": {},
            })),
            "worker_job.claim_state" => MockReply::Ok(json!({"ok": true})),
            "event.list" => MockReply::Ok(json!([])),
            "compaction_archive.get" if has_checkpoint => MockReply::Ok(json!({
                "archive": {
                    "resultStatus": "completed",
                    "taskId": "conversation-attempt:att-native",
                    "receipt": {
                        "implementation": "suspended_working_context",
                        "trigger": "checkpoint",
                        "turnId": "turn-native",
                        "attemptId": "att-native",
                    },
                },
            })),
            "compaction_archive.get" => {
                MockReply::Err("database_not_found", "no checkpoint archive")
            }
            "compaction_archive.list" => MockReply::Ok(json!({"archives": []})),
            "turn.event.record" => {
                if let Some(opts) = req.payload["settlement"]["resumeOptions"].as_array() {
                    *saw_options_w.lock().unwrap() = opts.clone();
                }
                MockReply::Ok(json!({"applied": true}))
            }
            "turn.resume.plan.read" => MockReply::Ok(json!({
                "status": "source_pinned",
                "conversationId": "conv-native",
                "turnId": "turn-native",
                "attemptId": "att-native",
                "projectionRevision": 7,
                "sourceStatus": "interrupted",
            })),
            _ => MockReply::Err("not_found", "unexpected"),
        });
        let claim = WorkerClaim {
            worker_id: "worker-test".into(),
            fencing_token: 11,
        };
        let retired = crate::engine::recovery::retire_dead_source_attempt(
            &mock.ctx().client,
            &crate::engine::recovery::RetireSourceRequest {
                owner_user_id: mock.ctx().owner_user_id,
                conversation_id: "conv-native".into(),
                turn_id: "turn-native".into(),
                source_attempt_id: "att-native".into(),
                proof: crate::engine::recovery::DeadProcessProof::WorkerTakeoverClaim(claim),
                cause: "server_restart".into(),
                now_ms: 1_800_000_000_000,
                command_id: format!("retire-native-{tag}"),
            },
        )
        .expect("retiring dead produced native attempt must succeed");
        assert_eq!(retired.source_status, "interrupted");
        let ops: Vec<String> = saw_options
            .lock()
            .unwrap()
            .iter()
            .filter_map(|o| o["operation"].as_str().map(str::to_owned))
            .collect();
        assert_eq!(ops, expected_ops, "case {tag}");
    }
}

#[test]
fn load_initial_messages_recovers_legacy_null_parent_turn_on_main_lane_including_paged_turns() {
    let t0 = json!({
        "turnId": "t0",
        "laneId": "main",
        "ordinal": 0,
        "parentTurnId": null,
        "actor": "human",
        "kind": "input",
        "status": "completed",
        "projection": {"content": "first question"},
    });
    let t1_full = json!({
        "turnId": "t1",
        "laneId": "main",
        "ordinal": 1,
        "parentTurnId": "t0",
        "actor": "assistant",
        "kind": "reply",
        "status": "completed",
        "projection": {"content": "detailed round 1 diagnosis"},
    });
    let t1_paged = json!({
        "pagedTurn": {
            "turnId": "t1",
            "laneId": "main",
            "ordinal": 1,
            "parentTurnId": "t0",
            "actor": "assistant",
            "kind": "reply",
            "status": "completed",
            "projection": {"content": "truncated"},
        }
    });
    let t2 = json!({
        "turnId": "t2",
        "laneId": "main",
        "ordinal": 2,
        "parentTurnId": null,
        "actor": "human",
        "kind": "input",
        "status": "completed",
        "projection": {"content": "可以，根源性修复"},
    });
    let t3 = json!({
        "turnId": "t3",
        "laneId": "main",
        "ordinal": 3,
        "parentTurnId": "t2",
        "actor": "assistant",
        "kind": "reply",
        "status": "pending",
        "projection": {"content": ""},
    });
    let t0_c = t0.clone();
    let t1_full_c = t1_full.clone();
    let t1_paged_c = t1_paged.clone();
    let t2_c = t2.clone();
    let t3_c = t3.clone();
    let mock = MockStorage::start("legacy-null-parent-main", move |req, _| {
        match req.operation.as_str() {
            "turn.context.read" => MockReply::Ok(json!({
                "supported": true,
                "turns": [t0_c, t1_paged_c, t2_c, t3_c],
                "nextTurnId": null,
            })),
            "turn.get" => match req.payload["turn_id"].as_str() {
                Some("t1") => MockReply::Ok(t1_full_c.clone()),
                Some("t0") => MockReply::Ok(t0_c.clone()),
                Some("t2") => MockReply::Ok(t2_c.clone()),
                _ => MockReply::Err("database_not_found", "missing turn"),
            },
            _ => MockReply::Err("database_protocol_error", "unexpected op"),
        }
    });

    let messages = load_initial_messages(
        &mock.ctx().client,
        mock.ctx().owner_user_id,
        "mxxtr070bhr8bl",
        &t3,
        &Map::new(),
    )
    .expect("legacy main-lane history must be reconstructed completely");
    let summary: Vec<(Role, String)> = messages.into_iter().map(|m| (m.role, m.content)).collect();
    assert_eq!(
        summary,
        vec![
            (Role::User, "first question".to_owned()),
            (Role::Assistant, "detailed round 1 diagnosis".to_owned()),
            (Role::User, "可以，根源性修复".to_owned()),
        ]
    );
}

#[test]
fn load_initial_messages_respects_fresh_plan_execution_boundary_even_with_main_lane_predecessors() {
    let t0 = json!({
        "turnId": "t0",
        "laneId": "main",
        "ordinal": 0,
        "parentTurnId": null,
        "actor": "human",
        "kind": "input",
        "status": "completed",
        "projection": {"content": "old planning question"},
    });
    let t1 = json!({
        "turnId": "t1",
        "laneId": "main",
        "ordinal": 1,
        "parentTurnId": "t0",
        "actor": "planner",
        "kind": "plan",
        "status": "completed",
        "projection": {"content": "<proposed_plan>step 1</proposed_plan>"},
    });
    let t2 = json!({
        "turnId": "t2",
        "laneId": "main",
        "ordinal": 2,
        "parentTurnId": null,
        "actor": "human",
        "kind": "plan_execution",
        "status": "completed",
        "projection": {
            "content": "",
            "planExecution": {
                "planText": "Execute step 1",
                "contextMode": "fresh",
                "sourceTurnId": "t1",
                "sourceProjectionRevision": 1,
                "planHash": "0".repeat(64),
                "acceptedAt": 1_700_000_000_000u64,
            },
        },
    });
    let t3 = json!({
        "turnId": "t3",
        "laneId": "main",
        "ordinal": 3,
        "parentTurnId": "t2",
        "actor": "assistant",
        "kind": "plan_execution_result",
        "status": "pending",
        "projection": {"content": ""},
    });
    let t0_c = t0.clone();
    let t1_c = t1.clone();
    let t2_c = t2.clone();
    let t3_c = t3.clone();
    let mock = MockStorage::start("fresh-plan-boundary", move |req, _| {
        match req.operation.as_str() {
            "turn.context.read" => MockReply::Ok(json!({
                "supported": true,
                "turns": [t0_c, t1_c, t2_c, t3_c],
                "nextTurnId": null,
            })),
            _ => MockReply::Err("database_protocol_error", "unexpected op"),
        }
    });

    let messages = load_initial_messages(
        &mock.ctx().client,
        mock.ctx().owner_user_id,
        "conv-fresh-plan",
        &t3,
        &Map::new(),
    )
    .expect("fresh plan execution must succeed");
    assert_eq!(
        messages.len(),
        1,
        "fresh plan boundary must not leak earlier main turns"
    );
    assert_eq!(messages[0].role, Role::User);
    assert!(messages[0].content.contains("Execute step 1"));
}

#[test]
fn load_trailing_user_messages_from_parent_is_o1_and_recovers_empty_failed_assistant() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let u1 = json!({
        "turnId": "u1", "laneId": "main", "ordinal": 0, "parentTurnId": null,
        "actor": "human", "kind": "input", "status": "completed",
        "projection": {"content": "first question"},
    });
    let a1 = json!({
        "turnId": "a1", "laneId": "main", "ordinal": 1, "parentTurnId": "u1",
        "actor": "assistant", "kind": "reply", "status": "done",
        "projection": {"content": "first answer"},
    });
    let u2 = json!({
        "turnId": "u2", "laneId": "main", "ordinal": 2, "parentTurnId": "a1",
        "actor": "human", "kind": "input", "status": "completed",
        "projection": {"content": "second question"},
    });
    let a2_failed_empty = json!({
        "turnId": "a2", "laneId": "main", "ordinal": 3, "parentTurnId": "u2",
        "actor": "assistant", "kind": "reply", "status": "error",
        "projection": {"content": ""},
    });
    let u3 = json!({
        "turnId": "u3", "laneId": "main", "ordinal": 4, "parentTurnId": "a2",
        "actor": "human", "kind": "input", "status": "completed",
        "projection": {"content": "third question"},
    });
    let r1 = json!({"turnId": "r1", "laneId": "main", "ordinal": 1, "parentTurnId": "u1"});
    let r2 = json!({"turnId": "r2", "laneId": "main", "ordinal": 3, "parentTurnId": "u2"});
    let r3 = json!({"turnId": "r3", "laneId": "main", "ordinal": 5, "parentTurnId": "u3"});

    let turn_get_calls = Arc::new(AtomicUsize::new(0));
    let turn_get_calls_c = Arc::clone(&turn_get_calls);
    let a1_c = a1.clone();
    let u2_c = u2.clone();
    let a2_c = a2_failed_empty.clone();
    let mock = MockStorage::start("trailing-user-o1", move |req, _| {
        match req.operation.as_str() {
            "turn.get" => {
                turn_get_calls_c.fetch_add(1, Ordering::SeqCst);
                match req.payload["turn_id"].as_str() {
                    Some("a1") => MockReply::Ok(a1_c.clone()),
                    Some("u2") => MockReply::Ok(u2_c.clone()),
                    Some("a2") => MockReply::Ok(a2_c.clone()),
                    other => panic!("must never read historical ancestor {other:?}"),
                }
            }
            other => panic!("O(1) trailing loader must not call {other}"),
        }
    });

    // 1) Turn 1: prefetched ordinal-0 parent hydrates in 0 storage RPCs.
    let m1 = load_trailing_user_messages_from_parent(
        &mock.ctx().client,
        mock.ctx().owner_user_id,
        "conv-o1",
        &r1,
        &Map::new(),
        Some(&u1),
    )
    .unwrap()
    .expect("Turn 1 must hydrate from prefetched parent");
    assert_eq!(m1.len(), 1);
    assert_eq!(m1[0].content, "first question");
    assert_eq!(turn_get_calls.load(Ordering::SeqCst), 0);

    // 2) Normal Turn 2: prefetched U2 + single `turn.get(a1)` stops at settled A1
    //    without ever reading U1 or paginating `turn.context.read`.
    let m2 = load_trailing_user_messages_from_parent(
        &mock.ctx().client,
        mock.ctx().owner_user_id,
        "conv-o1",
        &r2,
        &Map::new(),
        Some(&u2),
    )
    .unwrap()
    .expect("Turn 2 must hydrate O(1)");
    assert_eq!(m2.len(), 1);
    assert_eq!(m2[0].content, "second question");
    assert_eq!(turn_get_calls.load(Ordering::SeqCst), 1);

    // 3) Recovery after empty failed assistant A2: walks through A2 -> U2 -> settled A1.
    let m3 = load_trailing_user_messages_from_parent(
        &mock.ctx().client,
        mock.ctx().owner_user_id,
        "conv-o1",
        &r3,
        &Map::new(),
        Some(&u3),
    )
    .unwrap()
    .expect("Turn 3 must recover U2 and U3 across empty failed A2");
    let texts: Vec<&str> = m3.iter().map(|m| m.content.as_str()).collect();
    assert_eq!(texts, vec!["second question", "third question"]);
}

#[test]
fn load_initial_messages_recovers_legacy_main_chain_from_branch_lane_and_skips_deleted_ancestor() {
    let t0 = json!({
        "turnId": "t0",
        "laneId": "main",
        "ordinal": 0,
        "parentTurnId": null,
        "actor": "human",
        "kind": "input",
        "status": "completed",
        "projection": {"content": "r1 user"},
    });
    let t1 = json!({
        "turnId": "t1",
        "laneId": "main",
        "ordinal": 1,
        "parentTurnId": "t0",
        "actor": "assistant",
        "kind": "reply",
        "status": "completed",
        "projection": {"content": "r1 assistant"},
    });
    let t2 = json!({
        "turnId": "t2",
        "laneId": "main",
        "ordinal": 2,
        "parentTurnId": null,
        "actor": "human",
        "kind": "input",
        "status": "completed",
        "projection": {"content": "r2 user"},
    });
    let t3 = json!({
        "turnId": "t3",
        "laneId": "main",
        "ordinal": 3,
        "parentTurnId": "t2",
        "actor": "assistant",
        "kind": "reply",
        "status": "completed",
        "projection": {"content": "r2 assistant"},
    });
    let b0 = json!({
        "turnId": "b0",
        "laneId": "branch-1",
        "ordinal": 0,
        "parentTurnId": "t3",
        "actor": "human",
        "kind": "input",
        "status": "completed",
        "projection": {"content": "branch question"},
    });
    let b1 = json!({
        "turnId": "b1",
        "laneId": "branch-1",
        "ordinal": 1,
        "parentTurnId": "b0",
        "actor": "assistant",
        "kind": "branch_reply",
        "status": "pending",
        "projection": {"content": ""},
    });
    let t0_c = t0.clone();
    let t1_c = t1.clone();
    let t2_c = t2.clone();
    let t3_c = t3.clone();
    let b0_c = b0.clone();
    let mock = MockStorage::start("branch-over-legacy-main", move |req, _| {
        match req.operation.as_str() {
            "turn.context.read" => {
                assert_eq!(req.payload["turn_id"], "t2");
                MockReply::Ok(json!({
                    "supported": true,
                    "turns": [t0_c, t1_c, t2_c],
                    "nextTurnId": null,
                }))
            }
            "turn.get" => match req.payload["turn_id"].as_str() {
                Some("b0") => MockReply::Ok(b0_c.clone()),
                Some("t3") => MockReply::Ok(t3_c.clone()),
                Some("t2") => MockReply::Ok(t2_c.clone()),
                Some("t1") => MockReply::Ok(t1_c.clone()),
                Some("t0") => MockReply::Ok(t0_c.clone()),
                _ => MockReply::Err("database_not_found", "missing turn"),
            },
            _ => MockReply::Err("database_protocol_error", "unexpected op"),
        }
    });
    let messages = load_initial_messages(
        &mock.ctx().client,
        mock.ctx().owner_user_id,
        "conv-branch-legacy",
        &b1,
        &Map::new(),
    )
    .expect("branch lane over legacy main chain must recover full history");
    let summary: Vec<(Role, String)> = messages.into_iter().map(|m| (m.role, m.content)).collect();
    assert_eq!(
        summary,
        vec![
            (Role::User, "r1 user".to_owned()),
            (Role::Assistant, "r1 assistant".to_owned()),
            (Role::User, "r2 user".to_owned()),
            (Role::Assistant, "r2 assistant".to_owned()),
            (Role::User, "branch question".to_owned()),
        ]
    );

    // Deleted intermediate turn on main lane: fall back to surviving predecessor instead of failing,
    // while a transient storage timeout must still propagate as Err.
    let d_t0 = json!({
        "turnId": "t0", "laneId": "main", "ordinal": 0, "parentTurnId": null,
        "actor": "human", "kind": "input", "status": "completed",
        "projection": {"content": "surviving t0"},
    });
    let d_t2 = json!({
        "turnId": "t2", "laneId": "main", "ordinal": 2, "parentTurnId": "deleted-t1",
        "actor": "human", "kind": "input", "status": "completed",
        "projection": {"content": "surviving t2"},
    });
    let d_t3 = json!({
        "turnId": "t3", "laneId": "main", "ordinal": 3, "parentTurnId": "t2",
        "actor": "assistant", "kind": "reply", "status": "pending",
        "projection": {"content": ""},
    });
    let d_t0_c = d_t0.clone();
    let d_t2_c = d_t2.clone();
    let d_t3_c = d_t3.clone();
    let del_mock = MockStorage::start("deleted-ancestor-main", move |req, _| {
        match req.operation.as_str() {
            "turn.context.read" => MockReply::Ok(json!({
                "supported": true,
                "turns": [d_t0_c, d_t2_c, d_t3_c],
                "nextTurnId": null,
            })),
            "turn.get" => match req.payload["turn_id"].as_str() {
                Some("deleted-t1") => MockReply::Err("database_not_found", "Turn not found"),
                _ => MockReply::Err("database_not_found", "missing turn"),
            },
            _ => MockReply::Err("database_protocol_error", "unexpected op"),
        }
    });
    let del_messages = load_initial_messages(
        &del_mock.ctx().client,
        del_mock.ctx().owner_user_id,
        "conv-deleted-ancestor",
        &d_t3,
        &Map::new(),
    )
    .expect("deleted ancestor on main lane must fall back to surviving predecessor");
    let del_summary: Vec<(Role, String)> = del_messages
        .into_iter()
        .map(|m| (m.role, m.content))
        .collect();
    assert_eq!(
        del_summary,
        vec![
            (Role::User, "surviving t0".to_owned()),
            (Role::User, "surviving t2".to_owned()),
        ]
    );

    let timeout_t2 = json!({
        "turnId": "t2", "laneId": "main", "ordinal": 2, "parentTurnId": null,
        "actor": "human", "kind": "input", "status": "completed",
        "projection": {"content": "r2 user"},
    });
    let timeout_t3 = json!({
        "turnId": "t3", "laneId": "main", "ordinal": 3, "parentTurnId": "t2",
        "actor": "assistant", "kind": "reply", "status": "pending",
        "projection": {"content": ""},
    });
    let timeout_t2_c = timeout_t2.clone();
    let timeout_mock = MockStorage::start("timeout-main-context", move |req, _| {
        match req.operation.as_str() {
            "turn.context.read" => MockReply::Err("database_timeout", "storage timed out"),
            "turn.get" => match req.payload["turn_id"].as_str() {
                Some("t2") => MockReply::Ok(timeout_t2_c.clone()),
                _ => MockReply::Err("database_not_found", "missing turn"),
            },
            _ => MockReply::Err("database_protocol_error", "unexpected op"),
        }
    });
    let timeout_err = load_initial_messages(
        &timeout_mock.ctx().client,
        timeout_mock.ctx().owner_user_id,
        "conv-timeout",
        &timeout_t3,
        &Map::new(),
    )
    .unwrap_err();
    assert!(
        timeout_err.contains("storage timed out") || timeout_err.contains("database_timeout"),
        "transient turn.context.read failure on legacy ordinal>0 turn must fail loudly: {timeout_err}"
    );
}

#[test]
fn cheap_tagged_primary_turn_keeps_quality_and_recency_first_fallback_order() {
    assert!(!fallback_prefers_cheap_fast(&Map::new()));
    let mut watchdog_cfg = Map::new();
    watchdog_cfg.insert("_routerWatchdog".into(), json!(true));
    assert!(fallback_prefers_cheap_fast(&watchdog_cfg));
    let mut bulk_cfg = Map::new();
    bulk_cfg.insert("workClass".into(), json!("bulk_free"));
    assert!(fallback_prefers_cheap_fast(&bulk_cfg));

    let doc = json!({
        "contract_version": "tofu.model-routing/v2",
        "revision": 1,
        "creators": [
            {"creator_id": "deepseek", "name": "DeepSeek"},
            {"creator_id": "google", "name": "Google"}
        ],
        "models": [
            {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-1214", "display_name": "DeepSeek V4.1 Flash 1214", "capabilities": ["text", "thinking", "cheap"], "context_window": 1_048_576, "quality_rank": 50.0},
            {"creator_id": "google", "model_id": "gemini-3.5-flash-lite", "display_name": "Gemini 3.5 Flash-Lite", "capabilities": ["text", "thinking"], "context_window": 1_000_000, "quality_rank": 50.0},
            {"creator_id": "google", "model_id": "gemini-4-neon", "display_name": "Gemini 4 Neon", "capabilities": ["text", "thinking"], "context_window": 1_048_576, "quality_rank": 50.0}
        ],
        "providers": [
            {"provider_id": "opencode_go", "name": "OpenCode Go", "scope": "public"},
            {"provider_id": "sub_credit_antigravity", "name": "Antigravity Credit", "scope": "public"}
        ],
        "provider_accesses": [
            {"provider_access_id": "pa-oc", "provider_id": "opencode_go", "enabled": true, "quota_policy": {}},
            {"provider_access_id": "pa-ag", "provider_id": "sub_credit_antigravity", "enabled": true, "quota_policy": {}}
        ],
        "connections": [
            {"connection_id": "c-oc", "provider_access_id": "pa-oc", "protocol": "openai_chat", "base_url": "https://opencode.ai/inference/go/openai/v1", "enabled": true, "priority": 100},
            {"connection_id": "c-ag", "provider_access_id": "pa-ag", "protocol": "openai_chat", "base_url": "https://generativelanguage.googleapis.com/v1beta/openai", "enabled": true, "priority": 100}
        ],
        "credentials": [
            {
                "credential_id": "k-oc",
                "provider_access_id": "pa-oc",
                "kind": "local_identity",
                "secret_reference": "",
                "enabled": true,
                "authorization": {
                    "connection_ids": ["c-oc"],
                    "models": [{"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-1214"}]
                }
            },
            {
                "credential_id": "k-ag",
                "provider_access_id": "pa-ag",
                "kind": "local_identity",
                "secret_reference": "",
                "enabled": true,
                "authorization": {
                    "connection_ids": ["c-ag"],
                    "models": [
                        {"creator_id": "google", "model_id": "gemini-3.5-flash-lite"},
                        {"creator_id": "google", "model_id": "gemini-4-neon"}
                    ]
                }
            }
        ],
        "offerings": [
            {"offering_id": "off-ds", "provider_access_id": "pa-oc", "identity_state": "confirmed", "model": {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-1214"}, "capabilities": ["text", "thinking"], "context_window": 1_048_576, "enabled": true, "stale": false, "priority": 100, "actual_pricing": {"input": 0.15, "output": 0.60, "currency": "USD"}},
            {"offering_id": "off-35-lite", "provider_access_id": "pa-ag", "identity_state": "confirmed", "model": {"creator_id": "google", "model_id": "gemini-3.5-flash-lite"}, "capabilities": ["text", "thinking"], "context_window": 1_000_000, "enabled": true, "stale": false, "priority": 100, "actual_pricing": {"input": 0.30, "output": 2.49, "currency": "USD"}},
            {"offering_id": "off-4-neon", "provider_access_id": "pa-ag", "identity_state": "confirmed", "model": {"creator_id": "google", "model_id": "gemini-4-neon"}, "capabilities": ["text", "thinking"], "context_window": 1_048_576, "enabled": true, "stale": false, "priority": 100, "actual_pricing": {"input": 3.00, "output": 15.00, "currency": "USD"}}
        ],
        "deployments": [
            {"deployment_id": "d-ds", "offering_id": "off-ds", "connection_id": "c-oc", "wire_model_id": "deepseek-v4.1-flash", "priority": 100, "identity_confidence": "high", "probe_status": "passed"},
            {"deployment_id": "d-35-lite", "offering_id": "off-35-lite", "connection_id": "c-ag", "wire_model_id": "models/gemini-3.5-flash-lite", "priority": 100, "identity_confidence": "high", "probe_status": "passed"},
            {"deployment_id": "d-4-neon", "offering_id": "off-4-neon", "connection_id": "c-ag", "wire_model_id": "models/gemini-4-neon", "priority": 100, "identity_confidence": "high", "probe_status": "passed"}
        ]
    });
    let doc_c = doc.clone();
    let mock = MockStorage::start("cheap-primary-fallback-order", move |req, _| {
        match req.operation.as_str() {
            "model_routing.get" => MockReply::Ok(json!({ "revision": 1, "document": doc_c })),
            "record.get" => MockReply::Err("database_not_found", "not found"),
            _ => MockReply::Ok(json!({})),
        }
    });

    let (_, normal_route_ctx) = build_provider_with_routing_store(
        mock.ctx(),
        &Map::new(),
        "deepseek-v4.1-flash-1214",
        None,
        "coordinator-test",
        "att-normal",
        None,
    )
    .expect("build normal provider");
    assert_eq!(
        normal_route_ctx.fallback_models,
        vec![
            "gemini-4-neon".to_owned(),
            "gemini-3.5-flash-lite".to_owned()
        ],
        "normal/coordinator turn on a cheap-tagged primary must rank newer frontier model ahead of legacy flash-lite"
    );

    let (_, bulk_route_ctx) = build_provider_with_routing_store(
        mock.ctx(),
        &bulk_cfg,
        "deepseek-v4.1-flash-1214",
        None,
        "worker-bulk-test",
        "att-bulk",
        None,
    )
    .expect("build bulk provider");
    assert_eq!(
        bulk_route_ctx.fallback_models,
        vec![
            "gemini-3.5-flash-lite".to_owned(),
            "gemini-4-neon".to_owned()
        ],
        "explicit bulk_free workload must retain cheapest-first fallback ordering"
    );
}

#[test]
fn image_turn_excludes_text_only_explicit_and_catalog_fallback_models() {
    let mut img_cfg = Map::new();
    img_cfg.insert("hasImages".into(), json!(true));
    assert_eq!(
        required_turn_media_capabilities(&img_cfg),
        vec!["text".to_owned(), "vision".to_owned()]
    );
    assert!(capabilities_satisfy_required(
        &["text".into(), "vision".into()],
        &["text".into(), "vision".into()]
    ));
    assert!(!capabilities_satisfy_required(
        &["text".into(), "thinking".into()],
        &["text".into(), "vision".into()]
    ));
    assert!(!capabilities_satisfy_required(
        &[],
        &["text".into(), "vision".into()]
    ));

    let doc = json!({
        "contract_version": "tofu.model-routing/v2",
        "revision": 1,
        "creators": [
            {"creator_id": "openai", "name": "OpenAI"},
            {"creator_id": "deepseek", "name": "DeepSeek"},
            {"creator_id": "google", "name": "Google"}
        ],
        "models": [
            {"creator_id": "openai", "model_id": "gpt-6.3-astra", "display_name": "GPT-6.3 Astra", "capabilities": ["text", "thinking", "vision"], "context_window": 400_000, "quality_rank": 10.0, "release_date": "2026-10-01"},
            {"creator_id": "deepseek", "model_id": "text-only-default-fb", "display_name": "Text Only FB", "capabilities": ["text", "thinking"], "context_window": 256_000, "quality_rank": 20.0, "release_date": "2026-12-01"},
            {"creator_id": "google", "model_id": "vision-capable-fb", "display_name": "Vision FB", "capabilities": ["text", "thinking", "vision"], "context_window": 1_000_000, "quality_rank": 30.0, "release_date": "2026-11-01"}
        ],
        "providers": [
            {"provider_id": "sub_credit_codex", "name": "OpenAI", "scope": "public"},
            {"provider_id": "opencode_go", "name": "OpenCode Go", "scope": "public"}
        ],
        "provider_accesses": [
            {"provider_access_id": "pa-oai", "provider_id": "sub_credit_codex", "enabled": true, "quota_policy": {}},
            {"provider_access_id": "pa-oc", "provider_id": "opencode_go", "enabled": true, "quota_policy": {}}
        ],
        "connections": [
            {"connection_id": "c-oai", "provider_access_id": "pa-oai", "protocol": "openai_responses", "base_url": "https://api.openai.com/v1", "enabled": true, "priority": 100},
            {"connection_id": "c-oc", "provider_access_id": "pa-oc", "protocol": "openai_chat", "base_url": "https://opencode.ai/zen/go/v1", "enabled": true, "priority": 100}
        ],
        "credentials": [
            {
                "credential_id": "k-oai",
                "provider_access_id": "pa-oai",
                "kind": "local_identity",
                "secret_reference": "",
                "enabled": true,
                "authorization": {
                    "connection_ids": ["c-oai"],
                    "models": [{"creator_id": "openai", "model_id": "gpt-6.3-astra"}]
                }
            },
            {
                "credential_id": "k-oc",
                "provider_access_id": "pa-oc",
                "kind": "local_identity",
                "secret_reference": "",
                "enabled": true,
                "authorization": {
                    "connection_ids": ["c-oc"],
                    "models": [
                        {"creator_id": "deepseek", "model_id": "text-only-default-fb"},
                        {"creator_id": "google", "model_id": "vision-capable-fb"}
                    ]
                }
            }
        ],
        "offerings": [
            {"offering_id": "off-oai", "provider_access_id": "pa-oai", "identity_state": "confirmed", "model": {"creator_id": "openai", "model_id": "gpt-6.3-astra"}, "capabilities": ["text", "thinking", "vision"], "context_window": 400_000, "enabled": true, "stale": false, "priority": 100},
            {"offering_id": "off-text", "provider_access_id": "pa-oc", "identity_state": "confirmed", "model": {"creator_id": "deepseek", "model_id": "text-only-default-fb"}, "capabilities": ["text", "thinking"], "context_window": 256_000, "enabled": true, "stale": false, "priority": 100},
            {"offering_id": "off-vis", "provider_access_id": "pa-oc", "identity_state": "confirmed", "model": {"creator_id": "google", "model_id": "vision-capable-fb"}, "capabilities": ["text", "thinking", "vision"], "context_window": 1_000_000, "enabled": true, "stale": false, "priority": 100}
        ],
        "deployments": [
            {"deployment_id": "d-oai", "offering_id": "off-oai", "connection_id": "c-oai", "wire_model_id": "gpt-6.3-astra", "priority": 100, "identity_confidence": "high", "probe_status": "passed"},
            {"deployment_id": "d-text", "offering_id": "off-text", "connection_id": "c-oc", "wire_model_id": "text-only-default-fb", "priority": 100, "identity_confidence": "high", "probe_status": "passed"},
            {"deployment_id": "d-vis", "offering_id": "off-vis", "connection_id": "c-oc", "wire_model_id": "vision-capable-fb", "priority": 100, "identity_confidence": "high", "probe_status": "passed"}
        ]
    });
    let doc_c = doc.clone();
    let mock = MockStorage::start("vision-fallback-filtering", move |req, _| {
        match req.operation.as_str() {
            "model_routing.get" => MockReply::Ok(json!({ "revision": 1, "document": doc_c })),
            "record.get" => MockReply::Err("database_not_found", "not found"),
            _ => MockReply::Ok(json!({})),
        }
    });

    let (_, vision_ctx) = build_provider_with_routing_store(
        mock.ctx(),
        &img_cfg,
        "gpt-6.3-astra",
        Some("text-only-default-fb"),
        "conv-vision-fb",
        "att-vision-fb",
        None,
    )
    .expect("build provider for vision turn");
    assert_eq!(
        vision_ctx.fallback_models,
        vec!["vision-capable-fb".to_owned()],
        "image turn must exclude text-only explicit fallback_model and catalog candidates"
    );
}

#[test]
fn sanitize_successor_config_strips_engine_synthesized_tool_surface_only() {
    // Engine-synthesized surface (injected during execution) must be stripped
    // so restart successors re-run `resolve_turn_tool_surface_filtered`.
    let poisoned = json!({
        "model": "gpt-6.3-astra",
        "chatMode": "chat",
        "tools": [{"type": "function", "function": {"name": "read_file"}}],
        "_tool_wire_catalog": [{"type": "function", "function": {"name": "read_file"}}],
        "_executable_tool_catalog": [],
        "_tool_search_mode": "local",
        "_tool_discovery_policy_by_name": {"read_file": "eager"},
        "_programmatic_tool_calling": "auto",
        "_force_local_programmatic": true
    });
    let cleaned = sanitize_successor_config(poisoned.as_object().unwrap());
    let obj = cleaned.as_object().unwrap();
    assert_eq!(obj.get("model"), Some(&json!("gpt-6.3-astra")));
    assert!(obj.get("tools").is_none());
    assert!(obj.get("_tool_wire_catalog").is_none());
    assert!(obj.get("_executable_tool_catalog").is_none());
    assert!(obj.get("_tool_search_mode").is_none());

    // Genuine caller-supplied `tools` (without engine markers) stays intact.
    let caller = json!({
        "model": "gpt-6.3-astra",
        "tools": [{"type": "function", "function": {"name": "custom_api_tool"}}]
    });
    let kept = sanitize_successor_config(caller.as_object().unwrap());
    assert!(kept.get("tools").is_some());
}

#[test]
fn unsolicited_failover_ceiling_blocks_worker_and_watchdog_flagship_escalation() {
    let doc = json!({
        "contract_version": crate::engine::provider_routing::MODEL_ROUTING_CONTRACT_VERSION,
        "revision": 1,
        "creators": [
            {"creator_id": "deepseek", "name": "DeepSeek"},
            {"creator_id": "moonshot", "name": "Moonshot"},
            {"creator_id": "openai", "name": "OpenAI"}
        ],
        "models": [
            {
                "creator_id": "deepseek",
                "model_id": "deepseek-v4.1-flash-1214",
                "capabilities": ["text", "cheap"],
                "list_pricing": {"input_per_million": 0.15, "output_per_million": 0.6}
            },
            {
                "creator_id": "moonshot",
                "model_id": "kimi-k3.2-flash",
                "capabilities": ["text", "cheap"],
                "list_pricing": {"input_per_million": 0.3, "output_per_million": 1.2}
            },
            {
                "creator_id": "openai",
                "model_id": "gpt-6.3-astra",
                "capabilities": ["text", "thinking"],
                "list_pricing": {"input_per_million": 8.0, "output_per_million": 40.0}
            }
        ],
        "providers": [
            {"provider_id": "opencode_go", "name": "OpenCode Go", "enabled": true},
            {"provider_id": "oauth_codex", "name": "Codex", "enabled": true}
        ],
        "provider_accesses": [
            {"provider_access_id": "pa-og", "provider_id": "opencode_go", "enabled": true},
            {"provider_access_id": "pa-cx", "provider_id": "oauth_codex", "enabled": true}
        ],
        "connections": [],
        "credentials": [],
        "offerings": [],
        "deployments": []
    });
    let compiled =
        tofu_model_routing::selection::CompiledAuthority::from_normalized(doc).expect("compile");

    // Flagship subscription offering with `$0` actual_pricing override.
    let codex_offering = json!({
        "actual_pricing": {"input_per_million": 0.0, "output_per_million": 0.0},
        "capabilities": ["text", "thinking"]
    });
    let astra_model = json!({
        "model_id": "gpt-6.3-astra",
        "capabilities": ["text", "thinking"],
        "list_pricing": {"input_per_million": 8.0, "output_per_million": 40.0}
    });
    let kimi_offering = json!({
        "actual_pricing": {"input_per_million": 0.0, "output_per_million": 0.0},
        "capabilities": ["text", "cheap"]
    });
    let kimi_model = json!({
        "model_id": "kimi-k3.2-flash",
        "capabilities": ["text", "cheap"],
        "list_pricing": {"input_per_million": 0.3, "output_per_million": 1.2}
    });

    // 1. Delegated worker (`task_worker_l2`, coding_impl) refuses flagship escalation
    //    even when `oauth_codex` advertises `$0` actual_pricing, while admitting cheap peers.
    let worker_cfg = json!({
        "sessionRole": "task_worker_l2",
        "workClass": "coding_impl",
        "_delegatedWorkerScope": {"project_path": "/tmp/p"}
    });
    let worker_ceiling = UnsolicitedFailoverCeiling::resolve(
        worker_cfg.as_object().unwrap(),
        &compiled,
        "deepseek-v4.1-flash-1214",
        Some("deepseek"),
    )
    .expect("delegated non-deep worker must carry a failover ceiling");
    assert!(
        !worker_ceiling.admits_candidate(
            "gpt-6.3-astra",
            "oauth_codex",
            "responses",
            codex_offering.as_object(),
            astra_model.as_object(),
            &["text".into(), "thinking".into()],
        ),
        "delegated cheap worker must NEVER silently escalate to $0-subscription gpt-6.3-astra"
    );
    assert!(worker_ceiling.admits_candidate(
        "kimi-k3.2-flash",
        "opencode_go",
        "openai",
        kimi_offering.as_object(),
        kimi_model.as_object(),
        &["text".into(), "cheap".into()],
    ));

    // 2. Watchdog refuses flagship escalation and admits cheap peers.
    let wd_cfg = json!({"sessionRole": "watchdog"});
    let wd_ceiling = UnsolicitedFailoverCeiling::resolve(
        wd_cfg.as_object().unwrap(),
        &compiled,
        "deepseek-v4.1-flash-1214",
        Some("deepseek"),
    )
    .expect("watchdog must carry a failover ceiling");
    assert!(!wd_ceiling.admits_candidate(
        "gpt-6.3-astra",
        "oauth_codex",
        "responses",
        codex_offering.as_object(),
        astra_model.as_object(),
        &["text".into(), "thinking".into()],
    ));
    assert!(wd_ceiling.admits_candidate(
        "kimi-k3.2-flash",
        "opencode_go",
        "openai",
        kimi_offering.as_object(),
        kimi_model.as_object(),
        &["text".into(), "cheap".into()],
    ));

    // 3. `local_private` only admits local-hosted endpoints.
    let priv_cfg = json!({"workClass": "local_private"});
    let priv_ceiling = UnsolicitedFailoverCeiling::resolve(
        priv_cfg.as_object().unwrap(),
        &compiled,
        "qwen2.5-7b-instruct",
        None,
    )
    .expect("local_private must carry a failover ceiling");
    assert!(!priv_ceiling.admits_candidate(
        "kimi-k3.2-flash",
        "opencode_go",
        "openai",
        kimi_offering.as_object(),
        kimi_model.as_object(),
        &["text".into(), "cheap".into()],
    ));
    assert!(priv_ceiling.admits_candidate(
        "qwen2.5-14b-instruct",
        "auto_ollama",
        "openai",
        None,
        None,
        &["text".into()],
    ));

    // 4. Interactive chat, Coordinator, and explicit `deep_reasoning` worker stay unrestricted.
    for cfg in [
        json!({"chatMode": "chat"}),
        json!({"sessionRole": "project_coordinator_l1"}),
        json!({
            "sessionRole": "task_worker_l2",
            "workClass": "deep_reasoning",
            "_delegatedWorkerScope": {"project_path": "/tmp/p"}
        }),
    ] {
        assert!(
            UnsolicitedFailoverCeiling::resolve(
                cfg.as_object().unwrap(),
                &compiled,
                "deepseek-v4.1-flash-1214",
                Some("deepseek"),
            )
            .is_none(),
            "unexpected ceiling for {cfg}"
        );
    }
}

#[test]
fn recover_crashed_running_attempt_dispatches_successor_before_closing_source_job() {
    let ops = Arc::new(Mutex::new(Vec::<String>::new()));
    let ops_w = Arc::clone(&ops);
    let mock = MockStorage::start("recover-order-successor-before-close", move |req, _| {
        ops_w.lock().unwrap().push(req.operation.clone());
        match req.operation.as_str() {
            "turn.attempt.get" => MockReply::Ok(json!({
                "attemptId": "att-dead",
                "conversationId": "conv-1",
                "turnId": "turn-1",
                "taskId": "conversation-attempt:att-dead",
                "status": "running",
                "config": {"model": "gpt-4.1"},
            })),
            "turn.get" => MockReply::Ok(json!({
                "turnId": "turn-1",
                "currentAttemptId": "att-dead",
                "projectionRevision": 3,
                "projection": {"content": "partial"},
                "settlement": {
                    "outcome": "interrupted",
                    "resumeOptions": [{"operation": "continue", "anchor": {}}]
                },
            })),
            "worker_job.claim_state" => MockReply::Ok(json!({"ok": true})),
            "event.list" => MockReply::Ok(json!([])),
            "turn.event.record" => MockReply::Ok(json!({"applied": true})),
            "turn.resume.plan.read" => MockReply::Ok(json!({
                "status": "source_pinned",
                "conversationId": "conv-1",
                "turnId": "turn-1",
                "attemptId": "att-dead",
                "projectionRevision": 3,
                "sourceStatus": "interrupted",
            })),
            "compaction_archive.get" => MockReply::Ok(json!({
                "archive": {
                    "resultStatus": "completed",
                    "taskId": "conversation-attempt:att-dead",
                    "receipt": {
                        "implementation": crate::engine::checkpoint::CHECKPOINT_IMPLEMENTATION,
                        "trigger": "checkpoint",
                        "turnId": "turn-1",
                        "attemptId": "att-dead",
                    }
                }
            })),
            "turn.attempt.create" => MockReply::Ok(json!({
                "attempt": {"attemptId": "att-succ-1", "status": "pending"}
            })),
            "worker_job.dispatch" | "turn.attempt.dispatch" | "turn.attempt.dispatch_worker" => {
                MockReply::Ok(json!({
                    "attempt": {"attemptId": "att-succ-1", "taskId": "conversation-attempt:att-succ-1"},
                    "job": {"taskId": "conversation-attempt:att-succ-1"},
                }))
            }
            "worker_job.complete" => {
                MockReply::Ok(json!({"ok": true, "job": {"status": "cancelled"}}))
            }
            "worker_job.defer" => MockReply::Ok(json!({"ok": true})),
            "queue.list" | "queue.dequeue" | "compaction_archive.list" => MockReply::Ok(json!([])),
            _other => MockReply::Err("not_found", "unexpected storage op"),
        }
    });
    let claim = WorkerClaim {
        worker_id: "w-1".into(),
        fencing_token: 3,
    };
    let job = json!({
        "taskId": "conversation-attempt:att-dead",
        "status": "running",
        "replayCursor": 0,
        "cancelSequence": 0,
        "wakeSequence": 0,
    });
    let settlement = recover_crashed_running_attempt(
        mock.ctx(),
        &job,
        "conversation-attempt:att-dead",
        &claim,
        &json!({
            "attemptId": "att-dead",
            "status": "running",
            "config": {
                "model": "gpt-4.1",
                WORKER_EXECUTION_CONFIG_KEY: {
                    "process": {"pid": 999_999_999u64}
                }
            }
        }),
        "conv-1",
        "turn-1",
        "att-dead",
    );
    assert_eq!(settlement, super::execute_job::JobSettlement::Completed);
    let recorded = ops.lock().unwrap();
    let create_pos = recorded
        .iter()
        .position(|op| op == "turn.attempt.create")
        .expect("successor attempt must be created");
    let complete_pos = recorded
        .iter()
        .position(|op| op == "worker_job.complete")
        .expect("source job must be closed");
    assert!(
        create_pos < complete_pos,
        "idempotent successor dispatch must happen BEFORE closing source worker_job: {recorded:?}"
    );
}

#[test]
fn recover_crashed_running_attempt_defers_claim_when_refusing_live_process_takeover() {
    let saw_defer = Arc::new(Mutex::new(false));
    let saw_defer_w = Arc::clone(&saw_defer);
    let mock = MockStorage::start("recover-live-refusal-defers", move |req, _| {
        match req.operation.as_str() {
            "worker_job.defer" => {
                *saw_defer_w.lock().unwrap() = true;
                MockReply::Ok(json!({"ok": true}))
            }
            other => panic!("refusing takeover must only defer, not call {other}"),
        }
    });
    let _live_guard = mock
        .ctx()
        .registry
        .register(crate::engine::resident::ActiveTurnRegistration {
            owner_user_id: 7,
            task_id: "conversation-attempt:att-still-live".into(),
            conversation_id: "conv-1".into(),
            turn_id: "turn-1".into(),
            attempt_id: "att-still-live".into(),
            status: "running".into(),
            cancel: CancelToken::new(),
            pid: Some(std::process::id()),
        })
        .unwrap();
    let job = json!({
        "taskId": "conversation-attempt:att-still-live",
        "status": "running",
        "replayCursor": 0,
        "cancelSequence": 0,
        "wakeSequence": 0,
    });
    let settlement = recover_crashed_running_attempt(
        mock.ctx(),
        &job,
        "conversation-attempt:att-still-live",
        &WorkerClaim {
            worker_id: "w-1".into(),
            fencing_token: 2,
        },
        &json!({
            "attemptId": "att-still-live",
            "config": {
                WORKER_EXECUTION_CONFIG_KEY: {
                    "process": {"pid": std::process::id()}
                }
            }
        }),
        "conv-1",
        "turn-1",
        "att-still-live",
    );
    assert_eq!(settlement, super::execute_job::JobSettlement::Deferred);
    assert!(*saw_defer.lock().unwrap());
}

#[test]
fn load_trailing_user_messages_accepts_completed_and_control_outcome_silent() {
    let mock = MockStorage::start("trailing-user-completed-silent", move |req, _| {
        match req.operation.as_str() {
            "turn.get" if req.payload["turn_id"] == "turn-parent-assistant" => {
                MockReply::Ok(json!({
                    "turnId": "turn-parent-assistant",
                    "actor": "assistant",
                    "status": "completed",
                    "parentTurnId": "turn-older-user",
                    "projection": {
                        "content": "",
                        "controlOutcome": {"silent": true},
                    },
                }))
            }
            "turn.get" if req.payload["turn_id"] == "turn-older-user" => {
                panic!("must stop at settled completed/silent assistant turn without re-reading older user turns")
            }
            other => panic!("unexpected op: {other}"),
        }
    });
    let prefetched_user = json!({
        "turnId": "turn-cur-user",
        "actor": "human",
        "status": "completed",
        "parentTurnId": "turn-parent-assistant",
        "projection": {"role": "user", "content": "current prompt"},
    });
    let current_turn = json!({
        "turnId": "turn-cur-assistant",
        "parentTurnId": "turn-cur-user",
    });
    let msgs = load_trailing_user_messages_from_parent(
        &mock.ctx().client,
        7,
        "conv-1",
        &current_turn,
        &Map::new(),
        Some(&prefetched_user),
    )
    .unwrap()
    .expect("must resolve O(1) trailing user prompt");
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0].content, "current prompt");
}

#[test]
fn attended_recovery_usage_rejects_non_finite_or_negative_cost_and_checks_cache_totals() {
    use crate::engine::recovery::{AcceptedRecoveryLineage, AdoptedGuidance, AdoptedRecoveryView};

    let make_lineage = || AcceptedRecoveryLineage {
        owner_user_id: 7,
        conversation_id: "conv-1".into(),
        turn_id: "turn-1".into(),
        successor_attempt_id: "att-2".into(),
        successor_task_id: "conversation-attempt:att-2".into(),
        successor_operation: "answer_guidance".into(),
        source_attempt_id: "att-1".into(),
        source_task_id: "conversation-attempt:att-1".into(),
        source_status: "interrupted".into(),
        source_cause: "user_abort".into(),
        source_inherits_working_view: false,
    };
    let make_view = |cost: Value, proj_cache_read: u64| AdoptedRecoveryView {
        lineage: make_lineage(),
        claim: WorkerClaim {
            worker_id: "w-1".into(),
            fencing_token: 1,
        },
        archive_id: "ckpt-att-1".into(),
        checkpoint_receipt: json!({}),
        messages: Vec::new(),
        prior_turn_tool_count: 0,
        tool_round_count: 0,
        committed_content: String::new(),
        committed_thinking: String::new(),
        adopted_tool_rounds: Vec::new(),
        settled_tools: Vec::new(),
        interrupted_effects: Vec::new(),
        announced_without_entry: Vec::new(),
        projection_revision: 1,
        prior_usage: crate::engine::cost::TurnUsageTotals {
            rounds: 1,
            input_tokens: 100,
            output_tokens: 20,
            cache_read_tokens: proj_cache_read,
            estimated_cost_usd: 0.25,
            ..Default::default()
        },
        prior_timing: Default::default(),
        prior_fallback_from: None,
        prior_fallback_model: None,
        prior_fallback_kind: None,
        prior_fallback_reason: None,
        prior_activity_timeline: None,
        bg_command_injects: Vec::new(),
        rolled_back: Vec::new(),
        source_events: Vec::new(),
        attempt_tool_rounds: 0,
        guidance: Some(AdoptedGuidance {
            round: json!({}),
            paid_usage: json!({
                "model": "gpt-4.1",
                "usage": {
                    "prompt_tokens": 100,
                    "completion_tokens": 20,
                    "cache_read_input_tokens": 80,
                    "estimated_cost_usd": cost,
                }
            }),
        }),
    };

    // Negative cost is rejected.
    assert!(attended_recovery_usage(&make_view(json!(-0.5), 80)).is_none());
    // When prior_usage under-reports cache_read_tokens relative to verified, verified wins.
    let resolved = attended_recovery_usage(&make_view(json!(0.25), 10)).unwrap();
    assert_eq!(resolved.cache_read_tokens, 80);
}
