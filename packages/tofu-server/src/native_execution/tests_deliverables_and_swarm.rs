use super::personal_timer::*;
use super::tests::*;
use super::*;
use crate::execution_host::{CancelToken, HostError, NativeExecutionHost, StartRequest};
use std::sync::Arc;

#[test]
fn abort_task_and_abort_conversation_forward_to_live_resident_control() {
    use tofu_core_rs::engine::resident::{
        ActiveTurnRegistration, ActiveTurnRegistry, CommandControlServer, ResidentControlHandler,
    };

    let registry = ActiveTurnRegistry::new();
    let cancel_one = CancelToken::new();
    let _guard_one = registry
        .register(ActiveTurnRegistration {
            owner_user_id: 7,
            task_id: "conversation-attempt:att-remote-1".into(),
            conversation_id: "conv-remote".into(),
            turn_id: "turn-1".into(),
            attempt_id: "att-remote-1".into(),
            status: "running".into(),
            cancel: cancel_one.clone(),
            pid: None,
        })
        .unwrap();
    let cancel_two = CancelToken::new();
    let _guard_two = registry
        .register(ActiveTurnRegistration {
            owner_user_id: 7,
            task_id: "conversation-attempt:att-remote-2".into(),
            conversation_id: "conv-stop-all".into(),
            turn_id: "turn-2".into(),
            attempt_id: "att-remote-2".into(),
            status: "running".into(),
            cancel: cancel_two.clone(),
            pid: None,
        })
        .unwrap();

    let handler = ResidentControlHandler::new(Arc::clone(&registry));
    let server = CommandControlServer::start_with_token(
        "svc-abort-test",
        "tok-abort-test",
        handler.clone(),
        Some(Arc::clone(&registry)),
    )
    .unwrap();
    let ep = server.endpoint().clone();
    handler.bind_endpoint(ep.clone());
    let tmp = tempfile::tempdir().unwrap();
    let state_path = tmp.path().join("execution-service.json");
    let mut state = json!({
        "format": "tofu.execution-service/v1",
        "serviceId": ep.service_id,
        "state": "ready",
        "commandControl": ep.to_json(),
        "pid": std::process::id(),
    });
    #[cfg(target_os = "linux")]
    {
        if let Some(started) =
            tofu_core_rs::engine::serve::read_proc_start_ticks(std::process::id())
        {
            state["processStartTime"] = json!(started);
        }
    }
    std::fs::write(&state_path, state.to_string()).unwrap();

    let host = Arc::new(NativeExecutionHost::new(Arc::new(RejectingLauncher)));
    let execution = NativeExecution::new(host).with_resident_control(state_path);

    // 1. abort_task forwards to resident_control even when task is absent from local host.
    let receipt = execution
        .abort_task(7, "conversation-attempt:att-remote-1")
        .expect("resident abort_task must succeed");
    assert_eq!(receipt["aborted"], true);
    assert!(cancel_one.is_cancelled());

    // 2. abort_conversation_before queries active_turns and aborts remote turn too.
    let count = execution.abort_conversation_before(7, "conv-stop-all", SystemTime::now());
    assert!(count >= 1);
    assert!(cancel_two.is_cancelled());

    server.close();
}

#[test]
fn parse_personal_timer_verdict_handles_json_fenced_and_invalid_outputs() {
    assert_eq!(
        parse_personal_timer_verdict(r#"{"ready": true, "reason": "Build green"}"#),
        (true, "Build green".into())
    );
    assert_eq!(
        parse_personal_timer_verdict(
            "```json\n{\"ready\": false, \"reason\": \"Still pending\"}\n```"
        ),
        (false, "Still pending".into())
    );
    let (ready, reason) = parse_personal_timer_verdict("not json at all");
    assert!(!ready);
    assert!(reason.contains("unparseable"));
}

#[cfg(unix)]
#[test]
fn storage_queue_steer_requeue_persists_undelivered_steer_into_tofudb_queue() {
    use std::io::{BufRead, BufReader};
    use std::os::unix::net::UnixStream;
    use tofu_core_rs::engine::serve::StorageQueueSteerRequeue;
    use tofu_core_rs::engine::storage_v2::{SteerRequeue, StorageIdentity};
    use tofu_db::daemon::{serve_supervised, DaemonConfig};
    use tofu_db::engine::Engine;
    use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

    const SECRET: &[u8] = b"0123456789abcdef0123456789abcdef";
    let root = tempfile::tempdir().unwrap();
    let db_dir = root.path().join("tofudb");
    drop(Engine::initialize(&db_dir).unwrap());
    let config = DaemonConfig::new(&db_dir, 7, Some(1), &mut SECRET.to_vec()).unwrap();
    let (lease, reader) = UnixStream::pair().unwrap();
    let (ready, mut writer) = UnixStream::pair().unwrap();
    let worker = std::thread::spawn(move || {
        serve_supervised(config, reader, &mut writer).unwrap();
    });
    let mut line = String::new();
    BufReader::new(ready).read_line(&mut line).unwrap();
    let readiness: Value = serde_json::from_str(&line).unwrap();
    let port = readiness["port"].as_u64().unwrap() as u16;
    let client = Arc::new(
        StorageV2Client::new(ClientConfig::new("127.0.0.1", port, SECRET, 7, Some(1))).unwrap(),
    );
    client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    client
        .command(
            "conversation.create",
            json!({
                "conv_id": "conv-requeue-1",
                "user_id": 7,
                "settings": {"model": "m"},
            })
            .as_object(),
            Some("seed-requeue-conv"),
            None,
        )
        .unwrap();

    let requeue = StorageQueueSteerRequeue::new(Arc::clone(&client), json!({"model": "m"}));
    let identity = StorageIdentity {
        owner_user_id: 7,
        conversation_id: "conv-requeue-1".into(),
        task_id: "conversation-attempt:att-1".into(),
        turn_id: "turn-1".into(),
        attempt_id: "att-1".into(),
    };
    let steer_record = json!({
        "text": "Don't forget edge case B",
        "images": [],
        "author": {
            "actor": "human",
            "origin": {
                "initiator": "human",
                "channel": {"channel": "wechat", "thread": "wx-requeue"}
            }
        }
    });
    requeue
        .requeue(&identity, &steer_record, "steer-cmd-99")
        .expect("requeue must enqueue into queue.enqueue");

    let queued = client
        .query(
            "queue.list",
            json!({"user_id": 7, "conv_id": "conv-requeue-1"}).as_object(),
            None,
            None,
        )
        .unwrap();
    let rows = queued.as_array().expect("queue.list array");
    assert_eq!(rows.len(), 1, "{queued}");
    assert_eq!(rows[0]["kind"], "real");
    assert_eq!(rows[0]["payload"]["content"], "Don't forget edge case B");
    assert_eq!(
        rows[0]["payload"]["origin"]["channel"]["thread"],
        "wx-requeue"
    );

    drop(client);
    drop(lease);
    worker.join().unwrap();
}

#[test]
fn start_task_dispatches_and_validates_standalone_deliverable_kinds() {
    use crate::execution_host::{
        CancelToken, EventSink, SessionLauncher, SessionReport, TaskControl,
    };

    struct CapturingLauncher {
        requests: Arc<Mutex<Vec<StartRequest>>>,
    }
    impl SessionLauncher for CapturingLauncher {
        fn launch(
            &self,
            task: &StartRequest,
            _control: Arc<TaskControl>,
            _cancel: CancelToken,
            _sink: Arc<dyn EventSink>,
        ) -> Result<SessionReport, HostError> {
            self.requests.lock().unwrap().push(task.clone());
            Ok(SessionReport {
                task_id: task.identity.task_id.clone(),
                attempt_id: task.identity.attempt_id.clone(),
                terminal: "done",
                terminal_committed: true,
                finish_reason: Some("stop".to_owned()),
                content: format!("deliverable done for {}", task.identity.task_id),
                error_kind: None,
                error_detail: None,
                requests: 1,
                tools: Vec::new(),
                published_events: 1,
            })
        }
    }

    let captured = Arc::new(Mutex::new(Vec::new()));
    let host = Arc::new(NativeExecutionHost::new(Arc::new(CapturingLauncher {
        requests: Arc::clone(&captured),
    })));
    let exec = NativeExecution::new(Arc::clone(&host));

    // 1. Validation failures return typed 400 invalid_request (never 501).
    for bad in [
        json!({}),
        json!({"kind": ""}),
        json!({"kind": "longform-report"}),
        json!({"kind": "longform-report", "topic": "   "}),
        json!({"kind": "slides-deck"}),
        json!({"kind": "slides-deck", "topic": "AI", "creative_mode": "invalid"}),
        json!({"kind": "research"}),
        json!({"kind": "research", "direction": "ML", "logical_budget": {"token_budget": -5}}),
        json!({"kind": "research", "direction": "ML", "logical_budget": {"extra": 1}}),
        json!({"kind": "research", "direction": "ML", "confirm_external_writes": "yes"}),
        json!({"kind": "research-action"}),
        json!({"kind": "research-action", "direction": "ML", "action": "bogus"}),
        json!({"kind": "research-action", "direction": "ML", "expected_revision": -1}),
    ] {
        let err = exec.start_task(7, &bad).unwrap_err();
        assert_eq!(
            err.status,
            StatusCode::BAD_REQUEST,
            "expected 400 for payload {bad}, got {err:?}"
        );
        assert_eq!(err.code, "invalid_request", "payload {bad}");
    }

    // Unauthenticated owner is 401.
    assert_eq!(
        exec.start_task(0, &json!({"kind": "longform-report", "topic": "x"}))
            .unwrap_err()
            .status,
        StatusCode::UNAUTHORIZED
    );

    // Unknown / retired kind is 501 execution_operation_unsupported.
    let retired = exec
        .start_task(7, &json!({"kind": "retired-legacy-kind", "topic": "x"}))
        .unwrap_err();
    assert_eq!(retired.status, StatusCode::NOT_IMPLEMENTED);
    assert_eq!(retired.code, "execution_operation_unsupported");

    // 2. All 4 standalone deliverable kinds dispatch with proper owner scoping & metadata.
    let cases = [
        (
            "longform-report",
            json!({"kind": "longform-report", "topic": "Rust Systems", "lang": "en", "taskId": "deliv-report-1", "attemptId": "att-1"}),
        ),
        (
            "slides-deck",
            json!({"kind": "slides-deck", "topic": "Q4 Roadmap", "creative_mode": "standard", "taskId": "deliv-slides-1", "attemptId": "att-1"}),
        ),
        (
            "research",
            json!({"kind": "research", "direction": "Efficient KV Caching", "logical_budget": {"token_budget": 100000, "dispatch_budget": 4}, "taskId": "deliv-research-1", "attemptId": "att-1"}),
        ),
        (
            "research-action",
            json!({"kind": "research-action", "direction": "Efficient KV Caching", "action": "analyze", "expected_revision": 3, "confirm_external_writes": false, "taskId": "deliv-action-1", "attemptId": "att-1"}),
        ),
    ];

    for (expected_kind, payload) in &cases {
        let receipt = exec
            .start_task(7, payload)
            .unwrap_or_else(|e| panic!("start failed for {expected_kind}: {e:?}"));
        assert_eq!(receipt["kind"], *expected_kind);
        assert_eq!(receipt["deduped"], false);
        assert_eq!(receipt["taskId"], payload["taskId"]);
        assert_eq!(receipt["task_id"], payload["taskId"]);

        // Idempotent replay with same taskId + attemptId deduplicates.
        let replay = exec.start_task(7, payload).unwrap();
        assert_eq!(replay["deduped"], true);
        assert_eq!(replay["kind"], *expected_kind);

        // Foreign owner cannot attach to owner 7's task.
        let foreign = exec.start_task(8, payload).unwrap_err();
        assert_eq!(foreign.status, StatusCode::NOT_FOUND);
    }

    // Wait for all 4 tasks to settle.
    for (_, payload) in &cases {
        let tid = payload["taskId"].as_str().unwrap();
        let report = crate::execution_host::wait_for_terminal(
            host.as_ref(),
            7,
            tid,
            std::time::Duration::from_secs(5),
        )
        .unwrap()
        .expect("deliverable task settled");
        assert_eq!(report.terminal, "done");
    }

    let requests = captured.lock().unwrap();
    assert_eq!(requests.len(), 4);
    assert!(requests.iter().all(|r| r.identity.owner_user_id == 7));
    assert!(requests.iter().all(|r| r.messages.len() >= 2));

    // snapshot_tasks surfaces each deliverable with its exact kind & metadata, strictly owner-scoped.
    let rows7 = exec.snapshot_tasks(7).unwrap();
    assert_eq!(rows7.len(), 4);
    for (expected_kind, payload) in &cases {
        let tid = payload["taskId"].as_str().unwrap();
        let row = rows7
            .iter()
            .find(|r| r["task_id"] == tid)
            .unwrap_or_else(|| panic!("missing {tid} in snapshot: {rows7:?}"));
        assert_eq!(row["kind"], *expected_kind);
    }
    assert!(
        exec.snapshot_tasks(8).unwrap().is_empty(),
        "foreign owner must see zero tasks"
    );
}

#[test]
fn split_process_snapshot_tasks_and_remove_task_enforce_owner_isolation_over_resident_control() {
    use crate::execution_host::{
        CancelToken, EventSink, SessionLauncher, SessionReport, TaskControl,
    };
    use tofu_core_rs::engine::resident::{
        ActiveTurnRegistration, CommandControlServer, ResidentControlHandler,
    };

    struct InstantLauncher;
    impl SessionLauncher for InstantLauncher {
        fn launch(
            &self,
            task: &StartRequest,
            _control: Arc<TaskControl>,
            _cancel: CancelToken,
            _sink: Arc<dyn EventSink>,
        ) -> Result<SessionReport, HostError> {
            Ok(SessionReport {
                task_id: task.identity.task_id.clone(),
                attempt_id: task.identity.attempt_id.clone(),
                terminal: "done",
                terminal_committed: true,
                finish_reason: Some("stop".to_owned()),
                content: "done".into(),
                error_kind: None,
                error_detail: None,
                requests: 1,
                tools: Vec::new(),
                published_events: 1,
            })
        }
    }

    let resident_registry = ActiveTurnRegistry::new();
    let live7_guard = resident_registry
        .register(ActiveTurnRegistration {
            owner_user_id: 7,
            task_id: "res-7-live".into(),
            conversation_id: "conv-res-7-live".into(),
            turn_id: "turn-1".into(),
            attempt_id: "att-1".into(),
            status: "running".into(),
            cancel: CancelToken::new(),
            pid: None,
        })
        .unwrap();
    {
        let _settled7_guard = resident_registry
            .register(ActiveTurnRegistration {
                owner_user_id: 7,
                task_id: "res-7-done".into(),
                conversation_id: "conv-res-7-done".into(),
                turn_id: "turn-2".into(),
                attempt_id: "att-2".into(),
                status: "completed".into(),
                cancel: CancelToken::new(),
                pid: None,
            })
            .unwrap();
        // Dropping guard moves res-7-done into resident settled_turns.
    }
    let live9_guard = resident_registry
        .register(ActiveTurnRegistration {
            owner_user_id: 9,
            task_id: "res-9-live".into(),
            conversation_id: "conv-res-9-live".into(),
            turn_id: "turn-9".into(),
            attempt_id: "att-9".into(),
            status: "running".into(),
            cancel: CancelToken::new(),
            pid: None,
        })
        .unwrap();
    {
        let _settled9_guard = resident_registry
            .register(ActiveTurnRegistration {
                owner_user_id: 9,
                task_id: "res-9-done".into(),
                conversation_id: "conv-res-9-done".into(),
                turn_id: "turn-9b".into(),
                attempt_id: "att-9b".into(),
                status: "completed".into(),
                cancel: CancelToken::new(),
                pid: None,
            })
            .unwrap();
    }

    let handler = ResidentControlHandler::new(Arc::clone(&resident_registry));
    let control = CommandControlServer::start("split-task-vis-svc", handler, None).unwrap();
    let endpoint = control.endpoint().clone();
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
    let start = stat.rfind(')').unwrap();
    let ticks: u64 = stat[start + 2..]
        .split_whitespace()
        .nth(19)
        .unwrap()
        .parse()
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("execution-service.json");
    std::fs::write(
        &state,
        json!({
            "format": "tofu.execution-service/v1",
            "state": "ready",
            "serviceId": endpoint.service_id,
            "pid": std::process::id(),
            "processStartTime": ticks,
            "commandControl": endpoint.to_json(),
        })
        .to_string(),
    )
    .unwrap();

    let host = Arc::new(NativeExecutionHost::new(Arc::new(InstantLauncher)));
    let exec = NativeExecution::new(Arc::clone(&host)).with_resident_control(state);

    // Also run a local task for owner 7 so we prove local + resident merge.
    exec.start_task(
        7,
        &json!({
            "kind": "longform-report",
            "topic": "Local report",
            "taskId": "local-7-done",
            "attemptId": "att-local-7"
        }),
    )
    .unwrap();
    crate::execution_host::wait_for_terminal(
        host.as_ref(),
        7,
        "local-7-done",
        std::time::Duration::from_secs(5),
    )
    .unwrap()
    .expect("local task settled");

    // Owner 7 observes local + resident tasks (active first), zero owner 9 tasks.
    let snap7 = exec.snapshot_tasks(7).unwrap();
    let ids7: Vec<&str> = snap7.iter().filter_map(|r| r["task_id"].as_str()).collect();
    assert_eq!(
        ids7[0], "res-7-live",
        "active resident task must appear first: {ids7:?}"
    );
    assert!(ids7.contains(&"res-7-done"), "{ids7:?}");
    assert!(ids7.contains(&"local-7-done"), "{ids7:?}");
    assert!(!ids7.contains(&"res-9-live"), "cross-owner leak: {ids7:?}");
    assert!(!ids7.contains(&"res-9-done"), "cross-owner leak: {ids7:?}");

    // Owner 9 observes only owner 9 tasks.
    let snap9 = exec.snapshot_tasks(9).unwrap();
    let ids9: Vec<&str> = snap9.iter().filter_map(|r| r["task_id"].as_str()).collect();
    assert_eq!(ids9, vec!["res-9-live", "res-9-done"]);

    // remove_task refuses active resident task with 409 task_active.
    let err_active = exec.remove_task(7, "res-7-live").unwrap_err();
    assert_eq!(err_active.status, StatusCode::CONFLICT);
    assert_eq!(err_active.code, "task_active");

    // remove_task refuses cross-owner removal with 404 task_not_found.
    let err_foreign = exec.remove_task(9, "res-7-done").unwrap_err();
    assert_eq!(err_foreign.status, StatusCode::NOT_FOUND);

    // remove_task forwards removal of owner 7's settled resident task and deletes it.
    let removed = exec.remove_task(7, "res-7-done").unwrap();
    assert_eq!(removed["status"], "deleted");
    assert_eq!(removed["taskId"], "res-7-done");
    let after7: Vec<String> = exec
        .snapshot_tasks(7)
        .unwrap()
        .iter()
        .filter_map(|r| r["task_id"].as_str().map(str::to_owned))
        .collect();
    assert!(!after7.contains(&"res-7-done".to_owned()), "{after7:?}");
    assert!(after7.contains(&"res-7-live".to_owned()));
    assert!(after7.contains(&"local-7-done".to_owned()));

    // Without resident_control, snapshot_tasks falls back cleanly to local tasks.
    let local_only = NativeExecution::new(Arc::clone(&host));
    let local_ids: Vec<String> = local_only
        .snapshot_tasks(7)
        .unwrap()
        .iter()
        .filter_map(|r| r["task_id"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(local_ids, vec!["local-7-done"]);

    drop(live7_guard);
    drop(live9_guard);
    drop(control);
}

#[test]
fn swarm_lifecycle_transitions_deliver_contracted_swarm_push_frames() {
    use crate::execution_host::{
        CancelToken, EventSink, SessionLauncher, SessionReport, TaskControl,
    };
    use tofu_contracts::generated_events_v1::ContractedPushFrame;
    use tofu_core_rs::engine::resident::{
        CommandControlServer, ResidentControlHandler, SwarmAgentState, SwarmSessionState,
    };
    use tofu_front_host::push::client::{Outgoing, PushClient};

    struct InstantLauncher;
    impl SessionLauncher for InstantLauncher {
        fn launch(
            &self,
            task: &StartRequest,
            _control: Arc<TaskControl>,
            _cancel: CancelToken,
            _sink: Arc<dyn EventSink>,
        ) -> Result<SessionReport, HostError> {
            Ok(SessionReport {
                task_id: task.identity.task_id.clone(),
                attempt_id: task.identity.attempt_id.clone(),
                terminal: "done",
                terminal_committed: true,
                finish_reason: Some("stop".to_owned()),
                content: "ok".into(),
                error_kind: None,
                error_detail: None,
                requests: 1,
                tools: Vec::new(),
                published_events: 0,
            })
        }
    }

    let hub = Arc::new(PushHub::new());
    let client7 = Arc::new(PushClient::new("7".into(), "swarm-7".into(), 64));
    let client8 = Arc::new(PushClient::new("8".into(), "swarm-8".into(), 64));
    let sid7 = hub
        .register(Arc::clone(&client7), hub.generation())
        .unwrap();
    let sid8 = hub
        .register(Arc::clone(&client8), hub.generation())
        .unwrap();
    hub.subscribe(sid7, "swarm", "*");
    hub.subscribe(sid8, "swarm", "*");

    let handler = ResidentControlHandler::new(ActiveTurnRegistry::new());
    handler.swarms.register(SwarmSessionState {
        owner_user_id: 7,
        swarm_id: "conv-swarm-7".into(),
        swarm_run_id: "run-swarm-7".into(),
        active: true,
        task_aliases: vec!["conv-swarm-7".into()],
        terminated: false,
        awaiting_continue: false,
        cancel: CancelToken::new(),
        agents: vec![SwarmAgentState {
            agent_id: "a1".into(),
            role: "researcher".into(),
            status: "running".into(),
            cancel: CancelToken::new(),
        }],
    });
    let control = CommandControlServer::start("swarm-push-svc", handler, None).unwrap();
    let endpoint = control.endpoint().clone();
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
    let start = stat.rfind(')').unwrap();
    let ticks: u64 = stat[start + 2..]
        .split_whitespace()
        .nth(19)
        .unwrap()
        .parse()
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("execution-service.json");
    std::fs::write(
        &state,
        json!({
            "format": "tofu.execution-service/v1",
            "state": "ready",
            "serviceId": endpoint.service_id,
            "pid": std::process::id(),
            "processStartTime": ticks,
            "commandControl": endpoint.to_json(),
        })
        .to_string(),
    )
    .unwrap();

    let host = Arc::new(NativeExecutionHost::new(Arc::new(InstantLauncher)));
    let exec = NativeExecution::new(Arc::clone(&host))
        .with_push_hub(Arc::clone(&hub))
        .with_resident_control(state);

    exec.start_task(
        7,
        &json!({
            "kind": "native-turn",
            "taskId": "task-swarm-auto-1",
            "conversationId": "conv-swarm-7",
            "turnId": "turn-1",
            "attemptId": "att-1",
            "model": "m",
            "prompt": "continue swarm",
            "swarmAutoContinue": true,
            "swarmId": "run-swarm-7"
        }),
    )
    .unwrap();

    exec.send_swarm_control(7, "conv-swarm-7", None).unwrap();

    let mut frames7 = Vec::new();
    while let Some(Outgoing::Text(text)) = client7.try_next() {
        frames7.push(serde_json::from_str::<Value>(&text).unwrap());
    }
    assert!(
        client8.try_next().is_none(),
        "foreign owner must receive zero swarm frames"
    );
    let parsed: Vec<ContractedPushFrame> = frames7
        .iter()
        .map(|f| {
            assert_eq!(f["channel"], "swarm");
            serde_json::from_value(f.clone())
                .unwrap_or_else(|e| panic!("invalid swarm push frame {f}: {e}"))
        })
        .collect();
    assert!(parsed.iter().any(|f| matches!(
        f,
        ContractedPushFrame::SwarmAutocontinueStarted(a)
            if a.conv_id == "conv-swarm-7" && a.new_task_id == "task-swarm-auto-1"
    )));
    assert!(parsed.iter().any(|f| matches!(
        f,
        ContractedPushFrame::SwarmStarted(s) if s.swarm_id.as_deref() == Some("run-swarm-7")
    )));
    assert!(parsed.iter().any(|f| matches!(
        f,
        ContractedPushFrame::SwarmComplete(c) if c.status.as_deref() == Some("aborted")
    )));

    drop(control);
}

#[test]
fn control_tenant_matches_admits_authenticated_personal_session_and_rejects_mismatches() {
    use std::collections::BTreeSet;
    use tofu_front_host::auth::AuthContext;

    let make_ctx = |owner: Option<i64>, tenant: Option<&str>, via_open_mode: bool| AuthContext {
        key_id: "k_test".into(),
        name: "owner".into(),
        scopes: BTreeSet::from(["admin".into()]),
        rate_limit_rpm: 0,
        rate_limit_tpd: 0,
        via_open_mode,
        owner_user_id: owner,
        account_user_id: String::new(),
        tenant_id: tenant.map(str::to_owned),
    };

    // Personal-mode authenticated session (via_open_mode == false, tenant_id == None)
    // MUST be admitted when owner_user_id matches storage_owner, even when TofuDB binds tenant Some(1).
    let personal_session = make_ctx(Some(1), None, false);
    assert!(NativeExecution::control_tenant_matches(
        &personal_session,
        Some(1),
        Some(1),
        false
    ));
    // Foreign owner is still rejected in personal mode.
    let foreign_owner = make_ctx(Some(2), None, false);
    assert!(!NativeExecution::control_tenant_matches(
        &foreign_owner,
        Some(1),
        Some(1),
        false
    ));
    // Explicit tenant_id mismatch is ALWAYS rejected even in personal mode.
    let wrong_tenant = make_ctx(Some(1), Some("99"), false);
    assert!(!NativeExecution::control_tenant_matches(
        &wrong_tenant,
        Some(1),
        Some(1),
        false
    ));
    // Explicit matching tenant_id is admitted.
    let exact_tenant = make_ctx(Some(1), Some("1"), false);
    assert!(NativeExecution::control_tenant_matches(
        &exact_tenant,
        Some(1),
        Some(1),
        false
    ));
    // Multi-tenant mode stays fail-closed when principal.tenant_id is None and storage binds a tenant.
    assert!(!NativeExecution::control_tenant_matches(
        &personal_session,
        Some(1),
        Some(1),
        true
    ));
    assert!(NativeExecution::control_tenant_matches(
        &exact_tenant,
        Some(1),
        Some(1),
        true
    ));
}

#[test]
fn remove_task_in_split_process_cancels_active_turn_before_409_and_503s_when_unreachable() {
    use tofu_core_rs::engine::resident::{
        ActiveTurnRegistration, ActiveTurnRegistry, CommandControlServer, ResidentControlHandler,
    };

    let tmp = tempfile::tempdir().unwrap();
    let missing_state_path = tmp.path().join("missing-execution-service.json");
    let host = Arc::new(NativeExecutionHost::new(Arc::new(RejectingLauncher)));
    let unreachable_exec =
        NativeExecution::new(Arc::clone(&host)).with_resident_control(missing_state_path);
    let err = unreachable_exec
        .remove_task(7, "task-unreachable-1")
        .expect_err("unreachable resident must fail with 503");
    assert_eq!(err.status, StatusCode::SERVICE_UNAVAILABLE);

    // Live resident with an active turn: DELETE cancels it BEFORE returning 409 Conflict.
    let registry = ActiveTurnRegistry::new();
    let cancel = CancelToken::new();
    let _guard = registry
        .register(ActiveTurnRegistration {
            owner_user_id: 7,
            task_id: "conversation-attempt:att-del-1".into(),
            conversation_id: "conv-del-1".into(),
            turn_id: "turn-del-1".into(),
            attempt_id: "att-del-1".into(),
            status: "running".into(),
            cancel: cancel.clone(),
            pid: None,
        })
        .unwrap();
    let handler = ResidentControlHandler::new(Arc::clone(&registry));
    let server = CommandControlServer::start_with_token(
        "svc-del-test",
        "tok-del-test",
        handler.clone(),
        Some(Arc::clone(&registry)),
    )
    .unwrap();
    let ep = server.endpoint().clone();
    handler.bind_endpoint(ep.clone());
    let state_path = tmp.path().join("execution-service.json");
    let mut state = json!({
        "format": "tofu.execution-service/v1",
        "serviceId": ep.service_id,
        "state": "ready",
        "commandControl": ep.to_json(),
        "pid": std::process::id(),
    });
    #[cfg(target_os = "linux")]
    {
        if let Some(started) =
            tofu_core_rs::engine::serve::read_proc_start_ticks(std::process::id())
        {
            state["processStartTime"] = json!(started);
        }
    }
    std::fs::write(&state_path, state.to_string()).unwrap();

    let exec = NativeExecution::new(host).with_resident_control(state_path);
    let err = exec
        .remove_task(7, "conversation-attempt:att-del-1")
        .expect_err("active split-process task delete must return 409");
    assert_eq!(err.status, StatusCode::CONFLICT);
    assert!(
        cancel.is_cancelled(),
        "DELETE /api/v4/tasks/{{id}} must cancel active split-process turn before returning 409"
    );
    server.close();
}
