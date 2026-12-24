//! Unit tests for `crate::engine::resident`.

#[test]
fn command_control_method_inventories_match_the_contract() {
    let contract: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../../contracts/command_control_v1.json"
    ))
    .unwrap();
    assert_eq!(contract["methods"], serde_json::json!(super::METHODS));
    assert_eq!(
        contract["ownerMethods"],
        serde_json::json!(super::OWNER_METHODS)
    );
}

#[test]
fn paper_build_reply_waits_for_actual_completion() {
    assert_eq!(reply_read_timeout("paper_build", u64::MAX), None);
    let deadline = now_unix_ms() + 60_000;
    assert!(
        reply_read_timeout("paper_build", deadline).unwrap() > Duration::from_secs(50),
        "an explicit build deadline must be honored without the acknowledgement clamp"
    );
    assert_eq!(
        reply_read_timeout("interrupt", u64::MAX),
        Some(Duration::from_millis(ACKNOWLEDGEMENT_MS))
    );
}

use super::*;
use std::sync::mpsc;

#[test]
fn native_swarm_stop_survives_local_member_registration() {
    let registry = SwarmSessionRegistry::new();
    let pending_cancel = CancelToken::new();
    let member_cancel = CancelToken::new();
    let sibling_cancel = CancelToken::new();
    let snapshot = |run: &str, first: CancelToken, sibling: CancelToken| SwarmSessionState {
        owner_user_id: 7,
        swarm_id: "native-swarm".into(),
        swarm_run_id: run.into(),
        task_aliases: Vec::new(),
        active: true,
        terminated: false,
        awaiting_continue: false,
        cancel: CancelToken::new(),
        agents: vec![
            SwarmAgentState {
                agent_id: "first".into(),
                role: "researcher".into(),
                status: "running".into(),
                cancel: first,
            },
            SwarmAgentState {
                agent_id: "sibling".into(),
                role: "analyst".into(),
                status: "running".into(),
                cancel: sibling,
            },
        ],
    };

    // The authority has acknowledged both starts. The sibling publishes the
    // first roster locally while the first Worker still holds its own token.
    registry.register_native_member(
        snapshot("run-1", pending_cancel.clone(), sibling_cancel.clone()),
        "sibling",
    );
    assert!(registry.stop_agent_owned(8, "run-1", "first").is_none());
    assert_eq!(
        registry.stop_agent_owned(7, "run-1", "first").unwrap()["stopped"],
        true,
    );
    assert!(pending_cancel.is_cancelled());

    registry.register_native_member(
        snapshot("run-1", member_cancel.clone(), CancelToken::new()),
        "first",
    );

    assert_eq!(member_cancel.reason().as_deref(), Some("swarm_agent_stop"));
    assert!(!sibling_cancel.is_cancelled());
    let status = registry.status_owned(7, "native-swarm").unwrap();
    assert_eq!(status["agents"][0]["status"], "stopped");
    assert_eq!(status["agents"][0]["aborted"], true);
    assert_eq!(status["agents"][1]["status"], "running");
    assert_eq!(
        registry.stop_agent_owned(7, "run-1", "first").unwrap()["reason"],
        "not_running",
    );

    let next_cancel = CancelToken::new();
    registry.register_native_member(
        snapshot("run-2", next_cancel.clone(), CancelToken::new()),
        "first",
    );
    assert!(registry.stop_agent_owned(7, "run-1", "first").is_none());
    assert!(registry
        .stop_agent_owned(7, "native-swarm", "first")
        .is_none());
    assert!(!next_cancel.is_cancelled());
}

#[cfg(target_os = "linux")]
#[test]
fn swarm_abort_keeps_the_local_completion_owner_until_worker_settlement() {
    let registry = SwarmSessionRegistry::new();
    let member_cancel = CancelToken::new();
    registry.register_native_member(
        SwarmSessionState {
            owner_user_id: 7,
            swarm_id: "swarm".into(),
            swarm_run_id: "run".into(),
            task_aliases: Vec::new(),
            active: true,
            terminated: false,
            awaiting_continue: false,
            cancel: CancelToken::new(),
            agents: vec![SwarmAgentState {
                agent_id: "member".into(),
                role: "researcher".into(),
                status: "running".into(),
                cancel: member_cancel.clone(),
            }],
        },
        "member",
    );
    assert!(registry.observes_native_members(7, "swarm", "run", &["member"]));

    assert_eq!(registry.abort_owned(7, "swarm").unwrap()["aborted"], true);
    assert_eq!(member_cancel.reason().as_deref(), Some("swarm_abort"));
    assert!(registry.observes_native_members(7, "swarm", "run", &["member"]));

    assert!(registry.unregister_run(7, "swarm", "run"));
    assert!(!registry.observes_native_members(7, "swarm", "run", &["member"]));
}

fn register_turn(
    registry: &Arc<ActiveTurnRegistry>,
    owner: u64,
    task_id: &str,
    pid: Option<u32>,
) -> (CancelToken, ActiveTurnGuard) {
    let cancel = CancelToken::new();
    let guard = registry
        .register(ActiveTurnRegistration {
            owner_user_id: owner,
            task_id: task_id.into(),
            conversation_id: "conv-resident".into(),
            turn_id: "turn-1".into(),
            attempt_id: "att-1".into(),
            status: "running".into(),
            cancel: cancel.clone(),
            pid,
        })
        .unwrap();
    (cancel, guard)
}

#[test]
#[cfg(target_os = "linux")]
fn handed_off_child_keeps_its_original_execution_deadline() {
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::process::Command;
    use tofu_process_identity::checkpoint_writer::capture_pid;

    let mut command = Command::new("/bin/sleep");
    command.arg("60");
    // SAFETY: only the async-signal-safe setsid syscall runs before exec.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = command.spawn().unwrap();
    let identity = capture_pid(child.id()).unwrap();
    let state = HandoffStopState::new(true);
    let _stop = HandoffStop::new(None, Arc::clone(&state));
    let deadline = Instant::now() + Duration::from_millis(20);
    let (status, timed_out, interrupted) =
        wait_for_handoff_stop(child, identity, state, Some(deadline)).unwrap();
    assert!(Instant::now() >= deadline);
    assert!(matches!(
        status.signal(),
        Some(libc::SIGTERM | libc::SIGKILL)
    ));
    assert!(timed_out);
    assert!(!interrupted);
}

#[test]
#[cfg(target_os = "linux")]
fn handed_off_child_reacts_immediately_to_normal_exit_and_stop() {
    use std::os::unix::process::CommandExt;
    use std::process::Command;
    use tofu_process_identity::checkpoint_writer::capture_pid;

    // 1. Immediate normal exit reaction (no 10ms polling lag).
    let child = Command::new("/bin/true").spawn().unwrap();
    let identity = capture_pid(child.id()).unwrap();
    let state = HandoffStopState::new(true);
    let _stop = HandoffStop::new(None, Arc::clone(&state));
    let t0 = Instant::now();
    let (status, timed_out, interrupted) =
        wait_for_handoff_stop(child, identity, state, Some(t0 + Duration::from_secs(10))).unwrap();
    assert!(status.success());
    assert!(!timed_out);
    assert!(!interrupted);
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "event-driven wait must return promptly on exit"
    );

    // 2. Immediate stop-signal reaction while blocked on long-lived child.
    let mut cmd = Command::new("/bin/sleep");
    cmd.arg("60");
    // SAFETY: only async-signal-safe setsid runs before exec.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = cmd.spawn().unwrap();
    let identity = capture_pid(child.id()).unwrap();
    let state = HandoffStopState::new(true);
    let stop = HandoffStop::new(None, Arc::clone(&state));
    let waiter_state = Arc::clone(&state);
    let stopper = thread::spawn(move || {
        let (lock, cv) = &*waiter_state;
        let mut guard = lock.lock().unwrap();
        while !guard.waiter_entered {
            guard = cv.wait(guard).unwrap();
        }
        drop(guard);
        assert!(stop.request());
    });
    let t1 = Instant::now();
    let (_status, timed_out, interrupted) =
        wait_for_handoff_stop(child, identity, state, Some(t1 + Duration::from_secs(30))).unwrap();
    stopper.join().unwrap();
    assert!(!timed_out);
    assert!(interrupted);
    assert!(
        t1.elapsed() < Duration::from_secs(2),
        "event-driven stop must interrupt long child promptly"
    );
}

#[test]
#[cfg(target_os = "linux")]
fn handed_off_stop_uses_the_original_owner_tenant_conversation_and_backend() {
    use std::process::{Command, Stdio};

    let registry = ActiveTurnRegistry::new();
    let scope = BackgroundCommandScope {
        backend: StorageBackend::Sqlite,
        tenant: Some(3),
    };
    let mut child = Command::new("/bin/cat")
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let input = child.stdin.take().unwrap();
    let handle = BackgroundCommandHandle::spawn_tracker(
        7,
        "task".into(),
        "conv".into(),
        "handle".into(),
        "cat".into(),
        child.id(),
        child,
        None,
        None,
        None,
        Some(scope),
    );
    registry.register_background_command(handle);
    let target = |owner, conversation, scope| {
        registry.owned_background_stop(owner, conversation, "handle", scope)
    };
    assert!(matches!(
        target(7, "conv", scope),
        Some(BackgroundStopTarget::Handoff(_))
    ));
    assert!(target(8, "conv", scope).is_none());
    assert!(target(7, "other", scope).is_none());
    assert!(target(
        7,
        "conv",
        BackgroundCommandScope {
            tenant: Some(4),
            ..scope
        }
    )
    .is_none());
    assert!(target(
        7,
        "conv",
        BackgroundCommandScope {
            tenant: None,
            ..scope
        }
    )
    .is_none());
    assert!(target(
        7,
        "conv",
        BackgroundCommandScope {
            backend: StorageBackend::TofuDb,
            ..scope
        }
    )
    .is_none());
    drop(input);
    registry.shutdown_background_commands();
}

#[test]
fn loopback_server_supports_health_registry_abort_interrupt_guidance_and_owner_isolation() {
    let registry = ActiveTurnRegistry::new();
    let handler = ResidentControlHandler::with_source_fingerprint(
        Arc::clone(&registry),
        RetainedSourceFingerprint {
            source_sha256: "a".repeat(64),
            source_files: 42,
        },
    );
    let server =
        CommandControlServer::start("svc-test-1", handler.clone(), Some(Arc::clone(&registry)))
            .unwrap();
    assert_eq!(server.endpoint().host, "127.0.0.1");
    assert!(server.endpoint().port > 0);
    assert_eq!(server.endpoint().token.len(), 64);

    let (cancel_a, _guard_a) = register_turn(&registry, 7, "task-owner-7", Some(4242));
    let (cancel_b, _guard_b) = register_turn(&registry, 9, "task-owner-9", None);

    let health = server.health();
    assert_eq!(health.state, "ready");
    assert_eq!(health.active_turns, 2);
    assert_eq!(health.service_id, "svc-test-1");

    // Owner 7 can inspect its own turn; owner 9 sees null.
    let view = CommandControlClient::call(
        server.endpoint(),
        "task_view",
        "task-owner-7",
        7,
        json!({}),
        None,
    )
    .unwrap();
    assert_eq!(view["task"]["id"], "task-owner-7");
    assert_eq!(view["task"]["status"], "running");
    assert_eq!(view["task"]["aborted"], false);
    assert_eq!(view["workUnit"], Value::Null);

    let foreign_view = CommandControlClient::call(
        server.endpoint(),
        "task_view",
        "task-owner-7",
        9,
        json!({}),
        None,
    )
    .unwrap();
    assert_eq!(foreign_view, Value::Null);

    // Foreign owner CANNOT abort owner 7's turn.
    let foreign_abort = CommandControlClient::call(
        server.endpoint(),
        "task_abort",
        "task-owner-7",
        9,
        json!({}),
        None,
    )
    .unwrap();
    assert_eq!(foreign_abort, Value::Null);
    assert!(!cancel_a.is_cancelled());

    // Steer enqueue enforces owner isolation and preserves FIFO order.
    let foreign_steer_err = registry
        .enqueue_steer(9, "task-owner-7", json!({"blockId": "foreign"}))
        .unwrap_err();
    assert_eq!(
        foreign_steer_err,
        "active turn not found for authenticated owner"
    );
    assert_eq!(
        registry
            .enqueue_steer(
                7,
                "task-owner-7",
                json!({"blockId": "steer-1", "text": "first"})
            )
            .unwrap(),
        1
    );
    assert_eq!(
        registry
            .enqueue_steer(
                7,
                "task-owner-7",
                json!({"blockId": "steer-2", "text": "second"})
            )
            .unwrap(),
        2
    );
    let drained = registry.drain_steers("task-owner-7");
    assert_eq!(drained.len(), 2);
    assert_eq!(drained[0]["blockId"], "steer-1");
    assert_eq!(drained[1]["blockId"], "steer-2");

    // Guidance answer resolves owned turn.
    let resolved = CommandControlClient::call(
        server.endpoint(),
        "guidance_answer",
        "task-owner-7",
        7,
        json!({"response": "proceed with option A"}),
        None,
    )
    .unwrap();
    assert_eq!(resolved, json!({"resolved": true}));
    assert_eq!(
        registry.drain_guidance_answers("task-owner-7"),
        vec!["proceed with option A".to_owned()]
    );

    // A bare task PID is insufficient to interrupt a command occurrence.
    assert_eq!(
        registry.interrupt_owned(7, "task-owner-7", "interrupt"),
        Some(json!({"interrupted": false, "reason": "no_active_command"})),
    );
    let command = CancelToken::new();
    registry.register_foreground_command(
        "task-owner-7",
        "call-1",
        4242,
        command.clone(),
        Arc::new(|_| None),
    );
    let interrupted = CommandControlClient::call(
        server.endpoint(),
        "interrupt",
        "task-owner-7",
        7,
        json!({}),
        None,
    )
    .unwrap();
    assert_eq!(interrupted, json!({"interrupted": true, "pid": 4242}));
    assert!(command.is_cancelled());
    assert!(!cancel_a.is_cancelled());

    let next = CancelToken::new();
    registry.register_foreground_command(
        "task-owner-7",
        "call-2",
        4243,
        next.clone(),
        Arc::new(|_| None),
    );
    registry.clear_foreground_command("task-owner-7", 4242);
    assert_eq!(
        registry.interrupt_owned(9, "task-owner-7", "interrupt"),
        None
    );
    assert!(!next.is_cancelled());
    assert_eq!(
        registry.interrupt_owned(7, "task-owner-7", "interrupt"),
        Some(json!({"interrupted": true, "pid": 4243})),
    );
    assert!(next.is_cancelled());
    assert!(!cancel_a.is_cancelled());
    registry.clear_foreground_command("task-owner-7", 4243);
    assert_eq!(
        registry.interrupt_owned(7, "task-owner-7", "interrupt"),
        Some(json!({"interrupted": false, "reason": "no_active_command"})),
    );

    // Interrupt without a live PID omits `pid` per contract.
    let no_pid = CommandControlClient::call(
        server.endpoint(),
        "interrupt",
        "task-owner-9",
        9,
        json!({}),
        None,
    )
    .unwrap();
    assert_eq!(no_pid["interrupted"], false);
    assert!(no_pid.get("pid").is_none());
    assert!(!cancel_b.is_cancelled());

    // Owner methods work with empty taskId.
    let activity = CommandControlClient::call(
        server.endpoint(),
        "background_activity",
        "",
        7,
        json!({}),
        None,
    )
    .unwrap();
    assert_eq!(activity, json!({"swarms": [], "backgroundCommands": []}));

    let fp = CommandControlClient::call(
        server.endpoint(),
        "retained_source_fingerprint",
        "",
        7,
        json!({}),
        None,
    )
    .unwrap();
    assert_eq!(
        fp,
        json!({"sourceSha256": "a".repeat(64), "sourceFiles": 42})
    );

    let policy = CommandControlClient::call(
        server.endpoint(),
        "device_policy_reconcile",
        "",
        7,
        json!({}),
        None,
    )
    .unwrap();
    assert_eq!(policy, json!({"applied": true}));
    assert_eq!(
        handler.device_policy_invalidations.load(Ordering::SeqCst),
        1
    );

    drop(_guard_a);
    assert_eq!(server.health().active_turns, 1);
    server.close();
}

#[test]
fn server_fails_closed_on_bad_auth_malformed_requests_and_expired_deadlines() {
    let registry = ActiveTurnRegistry::new();
    let handler = ResidentControlHandler::new(Arc::clone(&registry));
    let server = CommandControlServer::start_with_token(
        "svc-auth",
        "expected-secret-token",
        handler,
        Some(Arc::clone(&registry)),
    )
    .unwrap();
    let ep = server.endpoint().clone();

    // Wrong token
    let mut wrong_token = ep.clone();
    wrong_token.token = "wrong-secret-token".into();
    let err =
        CommandControlClient::call(&wrong_token, "background_activity", "", 7, json!({}), None)
            .unwrap_err();
    assert_eq!(err.code, "control_refused");

    // Wrong serviceId
    let mut wrong_svc = ep.clone();
    wrong_svc.service_id = "other-service".into();
    let err = CommandControlClient::call(&wrong_svc, "background_activity", "", 7, json!({}), None)
        .unwrap_err();
    assert_eq!(err.code, "control_refused");

    // Owner method with non-empty taskId refused
    let err = CommandControlClient::call(
        &ep,
        "background_activity",
        "should-be-empty",
        7,
        json!({}),
        None,
    )
    .unwrap_err();
    assert_eq!(err.code, "control_refused");

    // Task method with empty taskId refused
    let err = CommandControlClient::call(&ep, "task_abort", "", 7, json!({}), None).unwrap_err();
    assert_eq!(err.code, "control_refused");

    // Uncontracted method refused
    let err =
        CommandControlClient::call(&ep, "invented_method", "t1", 7, json!({}), None).unwrap_err();
    assert_eq!(err.code, "control_refused");

    // Extra unknown field refused
    let bad_envelope = json!({
        "format": FORMAT,
        "serviceId": ep.service_id,
        "token": ep.token,
        "requestId": "req-extra",
        "ownerId": 7,
        "method": "background_activity",
        "taskId": "",
        "params": {},
        "deadlineUnixMs": now_unix_ms() + 2000,
        "extra": true,
    });
    let resp = CommandControlClient::send_raw_json(&ep, &bad_envelope).unwrap();
    assert_eq!(resp["error"], "control_refused");

    // Expired deadline returns control_unavailable
    let err = CommandControlClient::call(&ep, "background_activity", "", 7, json!({}), Some(1))
        .unwrap_err();
    assert_eq!(err.code, "control_unavailable");

    // Retained source fingerprint absent returns control_unavailable
    let err =
        CommandControlClient::call(&ep, "retained_source_fingerprint", "", 7, json!({}), None)
            .unwrap_err();
    assert_eq!(err.code, "control_unavailable");

    server.close();
}

#[test]
fn thread_per_connection_handles_concurrent_calls_and_close_joins_entered_callbacks() {
    struct BarrierHandler {
        entered_tx: Mutex<Option<mpsc::Sender<()>>>,
        release_rx: Mutex<mpsc::Receiver<()>>,
        completed: AtomicBool,
    }
    impl ControlHandler for BarrierHandler {
        fn handle(&self, req: &ControlRequest, _closing: bool) -> Result<Value, String> {
            if req.method == "mcp_reconcile" {
                if let Some(tx) = self.entered_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                let _ = self
                    .release_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5));
                self.completed.store(true, Ordering::SeqCst);
                return Ok(json!({"scheduled": true}));
            }
            Ok(json!({"applied": true}))
        }
    }

    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let handler = Arc::new(BarrierHandler {
        entered_tx: Mutex::new(Some(entered_tx)),
        release_rx: Mutex::new(release_rx),
        completed: AtomicBool::new(false),
    });
    let server = CommandControlServer::start("svc-join", handler.clone(), None).unwrap();
    let ep = server.endpoint().clone();

    // Start a blocking callback on connection 1.
    let ep_slow = ep.clone();
    let slow_client = thread::spawn(move || {
        CommandControlClient::call(
            &ep_slow,
            "mcp_reconcile",
            "",
            7,
            json!({"server": "srv-1", "action": "connect"}),
            Some(now_unix_ms() + 5000),
        )
    });
    entered_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("slow callback entered");

    // Connection 2 MUST complete concurrently while connection 1 is blocked.
    let fast =
        CommandControlClient::call(&ep, "device_policy_reconcile", "", 7, json!({}), None).unwrap();
    assert_eq!(fast, json!({"applied": true}));

    // Close must wait for entered connection 1 to finish before returning.
    let handler_check = Arc::clone(&handler);
    let closer_done = Arc::new(AtomicBool::new(false));
    let closer_done_bg = Arc::clone(&closer_done);
    let closer = thread::spawn(move || {
        server.close();
        assert!(
            handler_check.completed.load(Ordering::SeqCst),
            "close() returned before entered callback joined"
        );
        closer_done_bg.store(true, Ordering::SeqCst);
    });
    // Wait deterministically until close() has withdrawn admission on the
    // listening socket (new control calls fail with control_unavailable/refused),
    // then verify close() is still blocked waiting on entered connection 1.
    let close_guard = Instant::now() + Duration::from_secs(5);
    loop {
        match CommandControlClient::call(&ep, "device_policy_reconcile", "", 7, json!({}), None) {
            Err(err) => {
                assert!(
                    err.code == "control_unavailable" || err.code == "control_refused",
                    "unexpected close-probe error: {err}"
                );
                break;
            }
            Ok(_) => {
                assert!(
                    Instant::now() < close_guard,
                    "server.close() did not withdraw admission"
                );
                thread::yield_now();
            }
        }
    }
    assert!(!closer_done.load(Ordering::SeqCst));
    assert!(!handler.completed.load(Ordering::SeqCst));
    release_tx.send(()).unwrap();
    closer.join().unwrap();
    assert!(closer_done.load(Ordering::SeqCst));
    assert_eq!(
        slow_client.join().unwrap().unwrap(),
        json!({"scheduled": true})
    );
}

#[test]
fn resident_rpc_extensions_support_health_active_turns_steer_and_abort_with_owner_isolation() {
    let registry = ActiveTurnRegistry::new();
    let handler = ResidentControlHandler::new(Arc::clone(&registry));
    let server =
        CommandControlServer::start("svc-ext-1", handler.clone(), Some(Arc::clone(&registry)))
            .unwrap();
    handler.bind_endpoint(server.endpoint().clone());
    let ep = server.endpoint().clone();

    // ControlEndpoint round-trip via protocol/format field.
    let parsed = ControlEndpoint::from_json(&json!({
        "protocol": FORMAT,
        "serviceId": ep.service_id,
        "token": ep.token,
        "host": ep.host,
        "port": ep.port,
        "pid": std::process::id(),
    }))
    .unwrap();
    assert_eq!(parsed, ep);

    let (cancel_7, _guard_7) = register_turn(&registry, 7, "task-7", None);
    let (cancel_9, _guard_9) = register_turn(&registry, 9, "task-9", None);

    let health = CommandControlClient::call(&ep, "health", "", 7, json!({}), None).unwrap();
    assert_eq!(health["state"], "ready");
    assert_eq!(health["serviceId"], "svc-ext-1");
    assert_eq!(health["port"], ep.port);
    assert_eq!(health["activeTurns"], 2);

    let turns_7 = CommandControlClient::call(&ep, "active_turns", "", 7, json!({}), None).unwrap();
    assert_eq!(turns_7["turns"].as_array().unwrap().len(), 1);
    assert_eq!(turns_7["turns"][0]["id"], "task-7");

    // Owner 7 steers task-7; foreign owner 9 receives null.
    let foreign_steer =
        CommandControlClient::call(&ep, "steer", "task-7", 9, json!({"text": "hijack"}), None)
            .unwrap();
    assert_eq!(foreign_steer, Value::Null);

    let steer_ack = CommandControlClient::call(
        &ep,
        "steer",
        "task-7",
        7,
        json!({"text": "switch plan", "commandId": "cmd-steer-1"}),
        None,
    )
    .unwrap();
    assert_eq!(steer_ack["steered"], true);
    assert_eq!(steer_ack["pending"], 1);
    assert_eq!(steer_ack["blockId"], "injection:user-steer:cmd-steer-1");

    let drained = registry.drain_steers("task-7");
    assert_eq!(drained.len(), 1);
    assert_eq!(drained[0]["blockId"], "injection:user-steer:cmd-steer-1");
    assert_eq!(drained[0]["previews"][0]["text"], "switch plan");

    // Empty steer text or extra params fail closed.
    let bad_steer =
        CommandControlClient::call(&ep, "steer", "task-7", 7, json!({"text": "  "}), None)
            .unwrap_err();
    assert_eq!(bad_steer.code, "control_refused");

    // Owner 7 aborts task-7 via `abort` RPC; task-9 remains active.
    let aborted = CommandControlClient::call(
        &ep,
        "abort",
        "task-7",
        7,
        json!({"reason": "user_abort"}),
        None,
    )
    .unwrap();
    assert_eq!(aborted["aborting"], true);
    assert!(cancel_7.is_cancelled());
    assert!(!cancel_9.is_cancelled());

    // cancel_all cancels remaining active turns cleanly.
    assert_eq!(registry.cancel_all("server_shutdown"), 1);
    assert!(cancel_9.is_cancelled());
    assert_eq!(cancel_9.reason().as_deref(), Some("server_shutdown"));

    server.close();
}

#[test]
fn human_gate_rejects_duplicates_and_isolates_owners_with_the_same_id() {
    let gates = PendingHumanGateRegistry::new();
    let cancel = CancelToken::new();
    let first = gates.open_gate(7, "shared-id", &cancel).unwrap();
    assert!(gates.open_gate(7, "shared-id", &cancel).is_none());
    let second = gates.open_gate(9, "shared-id", &cancel).unwrap();

    assert!(gates.resolve_owned(8, "shared-id", "foreign").is_none());
    assert!(gates.resolve_owned(7, "shared-id", "first").is_some());
    assert!(gates.resolve_owned(7, "shared-id", "duplicate").is_none());
    assert_eq!(first.wait_timeout(Duration::ZERO).as_deref(), Some("first"));
    assert_eq!(second.wait_timeout(Duration::ZERO), None);
    assert!(gates.resolve_owned(9, "shared-id", "second").is_some());
    assert_eq!(
        second.wait_timeout(Duration::ZERO).as_deref(),
        Some("second")
    );
}

#[test]
fn scoped_human_gate_keeps_waiting_after_a_refused_commit() {
    let gates = PendingHumanGateRegistry::new();
    let commits = Arc::new(AtomicUsize::new(0));
    let attempts = Arc::clone(&commits);
    let cancel = CancelToken::new();
    let waiter = gates
        .open_scoped_gate(
            7,
            "scoped".into(),
            &cancel,
            None,
            Box::new(move |_, _| {
                if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                    return Err(super::super::ports::StoreError {
                        code: "database_unavailable".into(),
                        message: "test refusal".into(),
                        transient: true,
                        not_dispatched: true,
                    });
                }
                Ok(Value::Null)
            }),
        )
        .unwrap();
    assert!(gates
        .answer_owned(9, "scoped", "foreign")
        .unwrap()
        .is_none());
    assert_eq!(commits.load(Ordering::SeqCst), 0);
    let first_err = gates.answer_owned(7, "scoped", "first").unwrap_err();
    assert_eq!(first_err.code, "database_unavailable");
    assert_eq!(first_err.message, "test refusal");
    assert_eq!(waiter.wait_timeout(Duration::ZERO), None);
    assert!(gates
        .answer_owned(7, "scoped", "accepted")
        .unwrap()
        .is_some());
    assert_eq!(
        waiter.wait_timeout(Duration::ZERO).as_deref(),
        Some("accepted")
    );
    assert_eq!(commits.load(Ordering::SeqCst), 2);
}

#[test]
fn cancelled_or_dropped_human_gate_cannot_accept_an_answer() {
    let gates = PendingHumanGateRegistry::new();
    let cancel = CancelToken::new();
    let cancelled = gates.open_gate(7, "gate", &cancel).unwrap();
    assert!(cancel.cancel("user_stop"));
    assert!(gates.resolve_owned(7, "gate", "late").is_none());
    assert_eq!(cancelled.wait_timeout(Duration::ZERO), None);

    let next = CancelToken::new();
    let replacement = gates.open_gate(7, "gate", &next).unwrap();
    drop(cancelled);
    assert!(gates.resolve_owned(7, "gate", "replacement").is_some());
    assert_eq!(
        replacement.wait_timeout(Duration::ZERO).as_deref(),
        Some("replacement")
    );

    drop(gates.open_gate(7, "gate", &next).unwrap());
    assert!(gates.resolve_owned(7, "gate", "no waiter").is_none());
}

#[test]
fn all_contracted_command_control_v1_methods_work_end_to_end_with_owner_isolation() {
    let registry = ActiveTurnRegistry::new();
    let handler = ResidentControlHandler::with_source_fingerprint(
        Arc::clone(&registry),
        RetainedSourceFingerprint {
            source_sha256: "b".repeat(64),
            source_files: 7,
        },
    );

    let mcp_calls: Arc<Mutex<Vec<(u64, String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let (mcp_tx, mcp_rx) = mpsc::channel();
    {
        let mcp_calls = Arc::clone(&mcp_calls);
        handler.set_mcp_reconcile_hook(Arc::new(move |owner, srv, act| {
            mcp_calls
                .lock()
                .unwrap()
                .push((owner, srv.clone(), act.clone()));
            let _ = mcp_tx.send((owner, srv, act));
        }));
    }

    let wake_count = Arc::new(AtomicUsize::new(0));
    {
        let wc = Arc::clone(&wake_count);
        handler.bind_wake_hook(Arc::new(move || {
            wc.fetch_add(1, Ordering::SeqCst);
        }));
    }

    let shutdown_reasons: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    {
        let sr = Arc::clone(&shutdown_reasons);
        handler.bind_shutdown_hook(Arc::new(move |reason| {
            sr.lock().unwrap().push(reason.to_owned());
        }));
    }

    handler.set_manual_detect_hook(Arc::new(|owner, task_id, conv, turn, att, sched| {
        let oversized = format!(
            "ok:{owner}:{task_id}:{conv}:{turn}:{att}:{sched}:{}",
            "x".repeat(6000)
        );
        (Some(true), oversized)
    }));

    let channel_wakes = Arc::new(AtomicUsize::new(0));
    {
        let cw = Arc::clone(&channel_wakes);
        handler.register_channel_executor(
            7,
            "telegram",
            Arc::new(move || {
                cw.fetch_add(1, Ordering::SeqCst);
            }),
        );
    }
    handler.cache_device_policy(7, json!({"tier": "strict"}));
    handler.cache_device_policy(9, json!({"tier": "standard"}));

    // Seed storage_rpc_metrics observer with two RPC observations.
    handler.storage_metrics.rpc(
        "query",
        "worker_job.claim_horizon",
        Duration::from_millis(3),
        "success",
        "",
        None,
        1,
    );
    handler.storage_metrics.rpc(
        "command",
        "turn.commit_event",
        Duration::from_millis(20),
        "error",
        "",
        None,
        2,
    );

    let server =
        CommandControlServer::start("svc-all-16", handler.clone(), Some(Arc::clone(&registry)))
            .unwrap();
    handler.bind_endpoint(server.endpoint().clone());
    let ep = server.endpoint().clone();

    // 1. `background`: live foreground command handoff + negative cases + owner isolation.
    let (_cancel_7, _guard_7) = register_turn(&registry, 7, "task-bg-7", None);
    let _round = registry
        .bind_command_round("task-bg-7", "call-cmd-1", 1)
        .unwrap();
    let handoff_called = Arc::new(AtomicBool::new(false));
    {
        let flag = Arc::clone(&handoff_called);
        registry.register_foreground_command(
            "task-bg-7",
            "call-cmd-1",
            9876,
            CancelToken::new(),
            Arc::new(move |_budget| {
                flag.store(true, Ordering::SeqCst);
                Some("bg-9876-call-cmd-1".to_owned())
            }),
        );
    }
    // Foreign owner sees null and never triggers handoff.
    let foreign_bg = CommandControlClient::call(
        &ep,
        "background",
        "task-bg-7",
        9,
        json!({"round_num": 1, "tool_call_id": "call-cmd-1"}),
        None,
    )
    .unwrap();
    assert_eq!(foreign_bg, Value::Null);
    assert!(!handoff_called.load(Ordering::SeqCst));

    // Wrong tool_call_id reports no_active_command.
    let wrong_call_bg = CommandControlClient::call(
        &ep,
        "background",
        "task-bg-7",
        7,
        json!({"round_num": 1, "tool_call_id": "other-call"}),
        None,
    )
    .unwrap();
    assert_eq!(wrong_call_bg["backgrounded"], false);
    assert_eq!(wrong_call_bg["reason"], "no_active_command");

    let wrong_round = CommandControlClient::call(
        &ep,
        "background",
        "task-bg-7",
        7,
        json!({"round_num": 2, "tool_call_id": "call-cmd-1"}),
        None,
    )
    .unwrap();
    assert_eq!(wrong_round["reason"], "no_active_command");
    assert!(!handoff_called.load(Ordering::SeqCst));

    // Matching tool_call_id transfers cleanly.
    let ok_bg = CommandControlClient::call(
        &ep,
        "background",
        "task-bg-7",
        7,
        json!({"round_num": 1, "tool_call_id": "call-cmd-1"}),
        None,
    )
    .unwrap();
    assert_eq!(ok_bg["backgrounded"], true);
    assert_eq!(ok_bg["commandId"], "bg-9876-call-cmd-1");
    assert!(handoff_called.load(Ordering::SeqCst));

    // 2. `swarm_status`, `swarm_agent_stop`, `swarm_abort`, `background_activity`.
    let swarm_cancel = CancelToken::new();
    let agent_a_cancel = CancelToken::new();
    let agent_b_cancel = CancelToken::new();
    handler.swarms.register(SwarmSessionState {
        owner_user_id: 7,
        swarm_id: "swarm-1".into(),
        swarm_run_id: "run-1".into(),
        task_aliases: vec!["task-swarm-alias".into()],
        active: true,
        terminated: false,
        awaiting_continue: false,
        cancel: swarm_cancel.clone(),
        agents: vec![
            SwarmAgentState {
                agent_id: "agent-a".into(),
                role: "research".into(),
                status: "running".into(),
                cancel: agent_a_cancel.clone(),
            },
            SwarmAgentState {
                agent_id: "agent-b".into(),
                role: "coder".into(),
                status: "queued".into(),
                cancel: agent_b_cancel.clone(),
            },
        ],
    });

    // Owner 7 resolves swarm via alias; owner 9 sees null.
    let sw_status =
        CommandControlClient::call(&ep, "swarm_status", "task-swarm-alias", 7, json!({}), None)
            .unwrap();
    assert_eq!(sw_status["active"], true);
    assert_eq!(sw_status["swarm_id"], "swarm-1");
    assert_eq!(sw_status["agents"].as_array().unwrap().len(), 2);

    let foreign_sw =
        CommandControlClient::call(&ep, "swarm_status", "swarm-1", 9, json!({}), None).unwrap();
    assert_eq!(foreign_sw, Value::Null);

    let activity_7 =
        CommandControlClient::call(&ep, "background_activity", "", 7, json!({}), None).unwrap();
    assert_eq!(activity_7["swarms"].as_array().unwrap().len(), 1);
    assert_eq!(activity_7["swarms"][0]["swarm_id"], "run-1");
    assert_eq!(activity_7["swarms"][0]["swarm_key"], "swarm-1");
    let activity_9 =
        CommandControlClient::call(&ep, "background_activity", "", 9, json!({}), None).unwrap();
    assert!(activity_9["swarms"].as_array().unwrap().is_empty());

    for (key, owner) in [("task-swarm-alias", 7), ("swarm-1", 7), ("run-1", 9)] {
        let result = CommandControlClient::call(
            &ep,
            "swarm_agent_stop",
            key,
            owner,
            json!({"agent_id":"agent-a"}),
            None,
        )
        .unwrap();
        assert_eq!(result, Value::Null);
        assert!(!agent_a_cancel.is_cancelled());
    }

    // Stop single agent `agent-a`.
    let stop_a = CommandControlClient::call(
        &ep,
        "swarm_agent_stop",
        "run-1",
        7,
        json!({"agent_id": "agent-a"}),
        None,
    )
    .unwrap();
    assert_eq!(stop_a["stopped"], true);
    assert!(agent_a_cancel.is_cancelled());
    assert!(!agent_b_cancel.is_cancelled());

    let queued = CommandControlClient::call(
        &ep,
        "swarm_agent_stop",
        "run-1",
        7,
        json!({"agent_id":"agent-b"}),
        None,
    )
    .unwrap();
    assert_eq!(
        queued,
        json!({"stopped":false, "reason":"not_running", "status":"queued"})
    );
    assert!(!agent_b_cancel.is_cancelled());

    // Second stop on already-stopped agent reports not_running.
    let stop_a_again = CommandControlClient::call(
        &ep,
        "swarm_agent_stop",
        "run-1",
        7,
        json!({"agent_id": "agent-a"}),
        None,
    )
    .unwrap();
    assert_eq!(stop_a_again["stopped"], false);
    assert_eq!(stop_a_again["reason"], "not_running");

    // Abort entire swarm cancels swarm + remaining agent-b.
    let aborted_sw =
        CommandControlClient::call(&ep, "swarm_abort", "run-1", 7, json!({}), None).unwrap();
    assert_eq!(aborted_sw["aborted"], true);
    assert!(swarm_cancel.is_cancelled());
    assert!(agent_b_cancel.is_cancelled());

    // 3. `guidance_answer` waking a live blocking `PendingHumanGateRegistry` waiter.
    let waiter = handler
        .human_gates
        .open_gate(7, "gate-42", &CancelToken::new())
        .unwrap();
    let waiter_thread = thread::spawn(move || waiter.wait_timeout(Duration::from_secs(3)));
    // Foreign owner cannot resolve gate-42.
    let foreign_gate = CommandControlClient::call(
        &ep,
        "guidance_answer",
        "gate-42",
        9,
        json!({"response": "hijack"}),
        None,
    )
    .unwrap();
    assert_eq!(foreign_gate, Value::Null);
    let resolved_gate = CommandControlClient::call(
        &ep,
        "guidance_answer",
        "gate-42",
        7,
        json!({"response": "approved"}),
        None,
    )
    .unwrap();
    assert_eq!(resolved_gate, json!({"resolved": true}));
    assert_eq!(waiter_thread.join().unwrap().as_deref(), Some("approved"));

    // 4. `storage_rpc_metrics`.
    let metrics =
        CommandControlClient::call(&ep, "storage_rpc_metrics", "", 7, json!({}), None).unwrap();
    let hists = metrics["histograms"].as_array().unwrap();
    assert_eq!(hists.len(), 2);
    assert_eq!(hists[0]["buckets"].as_array().unwrap().len(), 13);
    assert_eq!(hists[0]["counts"].as_array().unwrap().len(), 13);

    // 5. `mcp_reconcile` queues asynchronously.
    let mcp_res = CommandControlClient::call(
        &ep,
        "mcp_reconcile",
        "",
        7,
        json!({"server": "filesystem", "action": "connect"}),
        None,
    )
    .unwrap();
    assert_eq!(mcp_res, json!({"scheduled": true}));
    let received = mcp_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(received, (7, "filesystem".into(), "connect".into()));
    assert_eq!(handler.recorded_mcp_reconciles().len(), 1);

    // 6. `device_policy_reconcile` evicts only caller's cached policy.
    let policy_res =
        CommandControlClient::call(&ep, "device_policy_reconcile", "", 7, json!({}), None).unwrap();
    assert_eq!(policy_res, json!({"applied": true}));
    assert!(handler.cached_device_policy(7).is_none());
    assert!(handler.cached_device_policy(9).is_some());

    // 7. `channel_outbox_state` & `channel_outbox_wake` (owner-scoped).
    let ch_state_7 =
        CommandControlClient::call(&ep, "channel_outbox_state", "", 7, json!({}), None).unwrap();
    assert_eq!(ch_state_7, json!({"channels": ["telegram"]}));
    let ch_state_9 =
        CommandControlClient::call(&ep, "channel_outbox_state", "", 9, json!({}), None).unwrap();
    assert_eq!(ch_state_9, json!({"channels": []}));
    let ch_wake_7 =
        CommandControlClient::call(&ep, "channel_outbox_wake", "", 7, json!({}), None).unwrap();
    assert_eq!(ch_wake_7, json!({"woken": true}));
    assert_eq!(channel_wakes.load(Ordering::SeqCst), 1);
    let ch_wake_9 =
        CommandControlClient::call(&ep, "channel_outbox_wake", "", 9, json!({}), None).unwrap();
    assert_eq!(ch_wake_9, json!({"woken": false}));

    // 8. `manual_detect` bounds result to 5000 chars and enforces exact params.
    let md_res = CommandControlClient::call(
        &ep,
        "manual_detect",
        "task-md-1",
        7,
        json!({
            "conversation_id": "conv-1",
            "turn_id": "turn-1",
            "attempt_id": "att-1",
            "schedule_id": "sched-1",
        }),
        None,
    )
    .unwrap();
    assert_eq!(md_res["success"], true);
    assert_eq!(
        md_res["result"].as_str().unwrap().chars().count(),
        MANUAL_DETECT_RESULT_MAX
    );

    // 9. Resident extensions: `wake` and `shutdown`.
    let wake_res = CommandControlClient::call(&ep, "wake", "", 7, json!({}), None).unwrap();
    assert_eq!(wake_res["woken"], true);
    assert_eq!(wake_count.load(Ordering::SeqCst), 1);

    let shutdown_res = CommandControlClient::call(
        &ep,
        "shutdown",
        "",
        7,
        json!({"reason": "planned_drain"}),
        None,
    )
    .unwrap();
    assert_eq!(shutdown_res["draining"], true);
    assert_eq!(
        shutdown_reasons.lock().unwrap().as_slice(),
        &["planned_drain".to_owned()]
    );

    // 10. `ControlEndpoint::from_service_state_file` validation (valid, non-ready, mismatch).
    let state_dir =
        std::env::temp_dir().join(format!("tofu-state-file-unit-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&state_dir);
    let state_path = state_dir.join("service.json");
    std::fs::write(
        &state_path,
        serde_json::to_vec(&json!({
            "format": "tofu.execution-service/v1",
            "serviceId": ep.service_id,
            "state": "ready",
            "commandControl": ep.to_json(),
        }))
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        ControlEndpoint::from_service_state_file(&state_path).unwrap(),
        ep
    );
    // Non-ready state fails closed.
    std::fs::write(
        &state_path,
        serde_json::to_vec(&json!({
            "format": "tofu.execution-service/v1",
            "serviceId": ep.service_id,
            "state": "stopped",
            "commandControl": ep.to_json(),
        }))
        .unwrap(),
    )
    .unwrap();
    let stopped_err = ControlEndpoint::from_service_state_file(&state_path).unwrap_err();
    assert_eq!(stopped_err, "execution service state is not ready");
    // Mismatched serviceId fails closed.
    std::fs::write(
        &state_path,
        serde_json::to_vec(&json!({
            "format": "tofu.execution-service/v1",
            "serviceId": "other-service",
            "state": "ready",
            "commandControl": ep.to_json(),
        }))
        .unwrap(),
    )
    .unwrap();
    let mismatch_err = ControlEndpoint::from_service_state_file(&state_path).unwrap_err();
    assert_eq!(
        mismatch_err,
        "commandControl.serviceId does not match state file serviceId"
    );
    #[cfg(target_os = "linux")]
    {
        let pid = std::process::id();
        let started = super::super::serve::read_proc_start_ticks(pid).unwrap();
        let mut current = json!({
            "format":"tofu.execution-service/v1","serviceId":ep.service_id,
            "state":"ready","commandControl":ep.to_json(),"pid":pid,
            "processStartTime":started,
        });
        std::fs::write(&state_path, current.to_string()).unwrap();
        assert_eq!(
            ControlEndpoint::probe_current_service_state(&state_path).unwrap(),
            Some(ep)
        );
        current["processStartTime"] = json!(started + 1);
        std::fs::write(&state_path, current.to_string()).unwrap();
        assert!(ControlEndpoint::probe_current_service_state(&state_path)
            .unwrap()
            .is_none());
        let stale_err = ControlEndpoint::from_current_service_state(&state_path).unwrap_err();
        assert_eq!(stale_err, "execution incarnation is no longer current");
        current["commandControl"]["serviceId"] = json!("wrong-service");
        std::fs::write(&state_path, current.to_string()).unwrap();
        let probe_mismatch_err =
            ControlEndpoint::probe_current_service_state(&state_path).unwrap_err();
        assert_eq!(
            probe_mismatch_err,
            "commandControl.serviceId does not match state file serviceId"
        );
    }
    let _ = std::fs::remove_dir_all(&state_dir);

    server.close();
}

#[test]
fn list_active_tasks_and_remove_settled_task_enforce_owner_isolation() {
    let registry = ActiveTurnRegistry::new();
    let handler = ResidentControlHandler::new(Arc::clone(&registry));
    let server = CommandControlServer::start(
        "svc-list-tasks",
        handler.clone(),
        Some(Arc::clone(&registry)),
    )
    .unwrap();
    handler.bind_endpoint(server.endpoint().clone());
    let ep = server.endpoint().clone();

    let (_c7_live, _g7_live) = register_turn(&registry, 7, "task-7-live", None);
    let (_c7_done, g7_done) = register_turn(&registry, 7, "task-7-done", None);
    let (_c9_live, _g9_live) = register_turn(&registry, 9, "task-9-live", None);
    let (_c9_done, g9_done) = register_turn(&registry, 9, "task-9-done", None);

    registry.set_status("task-7-done", "succeeded");
    registry.set_status("task-9-done", "succeeded");
    drop(g7_done);
    drop(g9_done);

    // Owner 7 sees both active and settled tasks belonging strictly to owner 7.
    let snap_7 = CommandControlClient::list_active_tasks(&ep, 7, true).unwrap();
    assert_eq!(snap_7["activeCount"], 1);
    assert_eq!(snap_7["settledCount"], 1);
    let tasks_7 = snap_7["tasks"].as_array().unwrap();
    assert_eq!(tasks_7.len(), 2);
    assert!(tasks_7
        .iter()
        .any(|t| t["id"] == "task-7-live" && t["active"] == true && t["settled"] == false));
    assert!(tasks_7.iter().any(|t| t["id"] == "task-7-done"
        && t["active"] == false
        && t["settled"] == true
        && t["status"] == "succeeded"
        && t["finishedAtMs"].as_u64().unwrap_or(0) > 0));
    assert!(!tasks_7
        .iter()
        .any(|t| t["id"].as_str().unwrap_or("").contains("-9-")));

    // Default empty params also succeeds and includes settled tasks.
    let default_7 =
        CommandControlClient::call(&ep, "list_active_tasks", "", 7, json!({}), None).unwrap();
    assert_eq!(default_7["tasks"].as_array().unwrap().len(), 2);

    // includeSettled=false returns only active tasks.
    let active_only_7 = CommandControlClient::list_active_tasks(&ep, 7, false).unwrap();
    assert_eq!(active_only_7["activeCount"], 1);
    assert_eq!(active_only_7["settledCount"], 0);
    assert_eq!(active_only_7["tasks"].as_array().unwrap().len(), 1);
    assert_eq!(active_only_7["tasks"][0]["id"], "task-7-live");

    // Owner 9 sees strictly owner 9's tasks.
    let snap_9 = CommandControlClient::list_active_tasks(&ep, 9, true).unwrap();
    assert_eq!(snap_9["activeCount"], 1);
    assert_eq!(snap_9["settledCount"], 1);
    assert!(snap_9["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .all(|t| t["id"].as_str().unwrap_or("").starts_with("task-9-")));

    // Active task cannot be removed while live.
    let refuse_live = CommandControlClient::remove_settled_task(&ep, 7, "task-7-live").unwrap();
    assert_eq!(refuse_live["removed"], false);
    assert_eq!(refuse_live["reason"], "task_still_active");

    // Foreign owner cannot remove or probe owner 7's settled task (returns null).
    let foreign_rm = CommandControlClient::remove_settled_task(&ep, 9, "task-7-done").unwrap();
    assert_eq!(foreign_rm, Value::Null);
    let foreign_live_rm = CommandControlClient::remove_settled_task(&ep, 9, "task-7-live").unwrap();
    assert_eq!(foreign_live_rm, Value::Null);

    // Owner 7 removes its own settled task cleanly.
    let removed = CommandControlClient::remove_settled_task(&ep, 7, "task-7-done").unwrap();
    assert_eq!(removed["removed"], true);
    assert_eq!(removed["taskId"], "task-7-done");
    let after_rm = CommandControlClient::list_active_tasks(&ep, 7, true).unwrap();
    assert_eq!(after_rm["activeCount"], 1);
    assert_eq!(after_rm["settledCount"], 0);

    // Invalid params fail closed with control_refused.
    let bad = CommandControlClient::call(
        &ep,
        "list_active_tasks",
        "",
        7,
        json!({"includeSettled": "yes"}),
        None,
    )
    .unwrap_err();
    assert_eq!(bad.code, "control_refused");

    server.close();
}

#[test]
fn supply_health_control_rpcs_sync_oauth_quota_revision_heal_and_operator_reset() {
    use tofu_model_routing::resilience::{
        FailureClass, ObservationSource, OutageHorizon, ScopeHealthRecord, SupplyObservation,
        SupplyScope,
    };

    let registry = ActiveTurnRegistry::new();
    let handler = ResidentControlHandler::new(Arc::clone(&registry));
    let cb = crate::engine::provider_wire::ProviderCircuitBreaker::new(
        3,
        std::time::Duration::from_secs(30),
    );
    handler.bind_circuit_breaker(Arc::clone(&cb));

    let server = CommandControlServer::start_with_token(
        "svc-supply-health",
        "tok-supply-health",
        handler,
        Some(Arc::clone(&registry)),
    )
    .unwrap();
    let ep = server.endpoint().clone();
    let now_ms = cb.now_ms();
    let future_reset = now_ms + 3_600_000;

    // 1. Ingest a 100%-exhausted OAuth plan quota reading for owner 7.
    let obs_quota = SupplyObservation::OAuthPlanQuota {
        provider_id: "oauth_codex".into(),
        credential_id: "cred-codex".into(),
        account_id: "acct-a".into(),
        used_percent: 100.0,
        resets_at_ms: Some(future_reset),
        has_credits_override: false,
        detail: Some("5h window reached 100%".into()),
        observed_at_ms: now_ms,
    };
    let ingest_res = CommandControlClient::call(
        &ep,
        "supply_health_ingest",
        "",
        7,
        json!({"tenantId": "", "observation": obs_quota}),
        None,
    )
    .unwrap();
    assert_eq!(ingest_res["bound"], true);
    assert_eq!(ingest_res["applied"], 1);

    // 2. Snapshot returns the active exhausted scope for owner 7 (and empty for owner 9).
    let snap7 = CommandControlClient::call(
        &ep,
        "supply_health_snapshot",
        "",
        7,
        json!({"tenantId": "", "routingRevision": 1}),
        None,
    )
    .unwrap();
    let recs7: Vec<ScopeHealthRecord> = serde_json::from_value(snap7["records"].clone()).unwrap();
    assert_eq!(recs7.len(), 1);
    assert_eq!(
        recs7[0].scope.canonical_id(),
        "cred:oauth_codex:cred-codex:acct-a"
    );

    let snap9 = CommandControlClient::call(
        &ep,
        "supply_health_snapshot",
        "",
        9,
        json!({"tenantId": "", "routingRevision": 1}),
        None,
    )
    .unwrap();
    assert_eq!(snap9["records"].as_array().unwrap().len(), 0);

    // 3. Ingest an AuthInvalid failure at revision 5 and verify ConfigRevisionAdvanced(6) heals it.
    let obs_auth = SupplyObservation::Failure {
        scope: SupplyScope::Credential {
            provider_id: "openai".into(),
            credential_id: "cred-oa".into(),
            account_id: String::new(),
        },
        class: FailureClass::AuthInvalid,
        horizon: OutageHorizon::UntilConfigChange {
            routing_revision: 5,
        },
        source: ObservationSource::LiveHttp,
        upstream_code: Some("invalid_api_key".into()),
        detail: Some("invalid api key".into()),
        persist_durable: true,
        observed_at_ms: now_ms,
    };
    CommandControlClient::call(
        &ep,
        "supply_health_ingest",
        "",
        7,
        json!({"tenantId": "", "observation": obs_auth}),
        None,
    )
    .unwrap();
    let healed = CommandControlClient::call(
        &ep,
        "supply_health_ingest",
        "",
        7,
        json!({
            "tenantId": "",
            "observation": SupplyObservation::ConfigRevisionAdvanced {
                new_revision: 6,
                observed_at_ms: now_ms + 1000,
            }
        }),
        None,
    )
    .unwrap();
    assert_eq!(healed["applied"], 1);

    // 4. OperatorReset clears the remaining OAuth quota exhaustion from BOTH authority and breaker.
    let reset = CommandControlClient::call(
        &ep,
        "supply_health_ingest",
        "",
        7,
        json!({
            "tenantId": "",
            "observation": SupplyObservation::OperatorReset {
                scope: None,
                legacy_supply_id: Some("cred:oauth_codex:cred-codex:acct-a".into()),
                observed_at_ms: now_ms + 2000,
            }
        }),
        None,
    )
    .unwrap();
    assert_eq!(reset["applied"], 1);
    let snap_after = CommandControlClient::call(
        &ep,
        "supply_health_snapshot",
        "",
        7,
        json!({"tenantId": "", "routingRevision": 6}),
        None,
    )
    .unwrap();
    assert_eq!(snap_after["records"].as_array().unwrap().len(), 0);
    assert!(cb.active_credential_cooldowns_for_owner(7).is_empty());

    server.close();
}

#[test]
#[cfg(target_os = "linux")]
fn abort_conversation_background_commands_reaps_only_target_owner_and_conversation() {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    let spawn_isolated_sleep = || {
        let mut cmd = Command::new("/bin/sleep");
        cmd.arg("60")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // SAFETY: only async-signal-safe setsid runs before exec.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        cmd.spawn().expect("spawn isolated sleep")
    };

    let registry = ActiveTurnRegistry::new();
    let handler = ResidentControlHandler::new(Arc::clone(&registry));
    let server =
        CommandControlServer::start("svc-bg-stop", handler, Some(Arc::clone(&registry))).unwrap();
    let ep = server.endpoint().clone();

    let child_stop = spawn_isolated_sleep();
    let pid_stop = child_stop.id();
    let child_keep_conv = spawn_isolated_sleep();
    let pid_keep_conv = child_keep_conv.id();
    let child_keep_owner = spawn_isolated_sleep();
    let pid_keep_owner = child_keep_owner.id();

    registry.register_background_command(BackgroundCommandHandle::spawn_tracker(
        7,
        "task-stop".into(),
        "conv-stop".into(),
        "bg_stop".into(),
        "sleep 60".into(),
        pid_stop,
        child_stop,
        None,
        None,
        None,
        None,
    ));
    registry.register_background_command(BackgroundCommandHandle::spawn_tracker(
        7,
        "task-keep".into(),
        "conv-keep".into(),
        "bg_keep_conv".into(),
        "sleep 60".into(),
        pid_keep_conv,
        child_keep_conv,
        None,
        None,
        None,
        None,
    ));
    registry.register_background_command(BackgroundCommandHandle::spawn_tracker(
        9,
        "task-other".into(),
        "conv-stop".into(),
        "bg_keep_owner".into(),
        "sleep 60".into(),
        pid_keep_owner,
        child_keep_owner,
        None,
        None,
        None,
        None,
    ));

    let res = CommandControlClient::call(
        &ep,
        "abort_conversation_background_commands",
        "",
        7,
        json!({"conversationId": "conv-stop", "reason": "user_abort"}),
        None,
    )
    .expect("abort_conversation_background_commands RPC must succeed");
    assert_eq!(res["stopped"], 1, "{res}");

    // Target process group must be physically terminated and no longer listed.
    let target_alive = unsafe { libc::kill(pid_stop as libc::pid_t, 0) == 0 };
    assert!(
        !target_alive,
        "target background pid {pid_stop} survived stop"
    );
    let owner7 = registry.list_background_commands_owned(7);
    assert_eq!(owner7.len(), 1, "{owner7:?}");
    assert_eq!(owner7[0]["command_id"], "bg_keep_conv");

    // Unrelated conversation and foreign owner must remain untouched and alive.
    assert_eq!(unsafe { libc::kill(pid_keep_conv as libc::pid_t, 0) }, 0);
    assert_eq!(unsafe { libc::kill(pid_keep_owner as libc::pid_t, 0) }, 0);
    let owner9 = registry.list_background_commands_owned(9);
    assert_eq!(owner9.len(), 1, "{owner9:?}");
    assert_eq!(owner9[0]["command_id"], "bg_keep_owner");

    registry.shutdown_background_commands();
    server.close();
}

#[test]
fn catalog_overlay_reload_rpc_verifies_hot_reloads_and_fails_closed_on_tamper() {
    use tofu_core_utils::catalog_bundle::{
        overlay_bundle_path, persist_verified_overlay_atomic, sign_bundle_value,
        CatalogOverlayMeta, MODEL_CATALOG_BUNDLE_SCHEMA,
    };
    use tofu_core_utils::self_update::ReleaseSigningKeypair;

    struct Cleanup(Option<String>);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            match &self.0 {
                Some(v) => std::env::set_var("TOFU_MODEL_CATALOG_PUBLIC_KEYS", v),
                None => std::env::remove_var("TOFU_MODEL_CATALOG_PUBLIC_KEYS"),
            }
            tofu_model_routing::catalog_overlay::clear_catalog_overlay();
            tofu_core_utils::pricing::clear_pricing_overlay();
        }
    }

    let _cleanup = Cleanup(std::env::var("TOFU_MODEL_CATALOG_PUBLIC_KEYS").ok());
    let tmp = tempfile::tempdir().unwrap();
    let config_dir = tmp.path().join("config");
    std::fs::create_dir_all(&config_dir).unwrap();

    let keypair = ReleaseSigningKeypair::generate().unwrap();
    let pub_path = tmp.path().join("pub.json");
    keypair.save_public_file(&pub_path).unwrap();
    std::env::set_var("TOFU_MODEL_CATALOG_PUBLIC_KEYS", &pub_path);

    let registry = ActiveTurnRegistry::new();
    let handler = ResidentControlHandler::new(Arc::clone(&registry));
    handler.bind_data_root(tmp.path().to_path_buf());
    let server =
        CommandControlServer::start("svc-catalog-reload", handler, Some(Arc::clone(&registry)))
            .unwrap();
    let ep = server.endpoint().clone();

    // 1. Missing overlay clears cleanly.
    let empty = CommandControlClient::call(&ep, "catalog_overlay_reload", "", 7, json!({}), None)
        .expect("reload empty");
    assert_eq!(empty["reloaded"], json!(true));
    assert_eq!(empty["catalog_version"], Value::Null);

    // 2. Persist a valid signed overlay and trigger live reload over loopback RPC.
    let mut bundle = json!({
        "contract_version": MODEL_CATALOG_BUNDLE_SCHEMA,
        "catalog_version": "2026.12.24.7",
        "published_at": "2026-12-24T01:00:00Z",
        "min_schema_version": 1,
        "creators": [{"creator_id": "openai", "name": "OpenAI"}],
        "models": [{
            "creator_id": "openai",
            "model_id": "gpt-hot-rpc-test",
            "display_name": "GPT Hot RPC Test",
            "capabilities": ["text"],
            "context_window": 256000,
            "quality_rank": 90.0
        }],
        "pricing_tables": {
            "model_pricing": {
                "gpt-hot-rpc-test": {
                    "name": "GPT Hot RPC Test",
                    "input": 4.25,
                    "output": 17.0
                }
            }
        }
    });
    sign_bundle_value(&mut bundle, &keypair).unwrap();
    let signed_raw = serde_json::to_vec(&bundle).unwrap();
    persist_verified_overlay_atomic(
        &config_dir,
        &signed_raw,
        &CatalogOverlayMeta {
            catalog_version: Some("2026.12.24.7".into()),
            ..CatalogOverlayMeta::default()
        },
    )
    .unwrap();

    let reloaded =
        CommandControlClient::call(&ep, "catalog_overlay_reload", "", 7, json!({}), None)
            .expect("reload verified");
    assert_eq!(reloaded["reloaded"], json!(true));
    assert_eq!(reloaded["catalog_version"], json!("2026.12.24.7"));
    assert_eq!(
        tofu_model_routing::catalog_overlay::active_catalog_overlay()
            .map(|o| o.catalog_version.clone()),
        Some("2026.12.24.7".to_owned())
    );
    assert_eq!(
        tofu_core_utils::pricing::active_pricing_overlay_version(),
        Some("2026.12.24.7".to_owned())
    );

    // 3. Tamper with disk overlay -> reload fails closed, keeping verified 2026.12.24.7 active!
    let mut tampered = bundle.clone();
    tampered["pricing_tables"]["model_pricing"]["gpt-hot-rpc-test"]["input"] = json!(0.01);
    std::fs::write(
        overlay_bundle_path(&config_dir),
        serde_json::to_vec(&tampered).unwrap(),
    )
    .unwrap();
    let rejected =
        CommandControlClient::call(&ep, "catalog_overlay_reload", "", 7, json!({}), None)
            .expect("reload tamper");
    assert_eq!(rejected["reloaded"], json!(false));
    assert_eq!(rejected["catalog_version"], json!("2026.12.24.7"));

    server.close();
}
