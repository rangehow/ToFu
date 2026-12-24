//! Scheduler cron/once claim gating, telemetry, and error surfacing tests.

use super::*;

#[tokio::test]
async fn scheduler_sweep_skips_claim_when_cron_occurrence_already_executed() {
    let store = Arc::new(InMemoryDispatchStore::new());
    let tmp = tempfile::tempdir().expect("tempdir");
    let data_dir = tmp.path().to_path_buf();
    let logs_dir = data_dir.join("logs");
    let owner = 9i64;
    // Cron matches 10:15; last_run belongs to this same occurrence (the
    // claim interval has already elapsed, so only occurrence semantics
    // prevent a duplicate claim of the 10:15 occurrence).
    *store.tasks.lock().unwrap() = vec![json!({
        "id": "system-9-router-watchdog-review",
        "user_id": owner,
        "system_key": "router-watchdog-review",
        "name": "Watchdog review",
        "schedule": "* * * * *",
        "task_type": "router_watchdog_review",
        "command": "Periodic Router Watchdog review",
        "enabled": true,
        "last_run": "2026-12-10T10:15:00"
    })];
    store
        .claim_refused
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let routes = NativeRoutes::with_store(store.clone())
        .with_data_dir(&data_dir)
        .with_logs_dir(&logs_dir);
    let port = Arc::new(RecordingPort {
        spawned: Default::default(),
        wakes: Default::default(),
        wake_error: None,
        wake_outcome: std::sync::Mutex::new(CoordinatorWakeOutcome::Dispatched),
    });

    let before_cmds = store.commands.lock().unwrap().len();
    let executed = sweep_due_router_scheduler_tasks_at_settled(
        &routes,
        owner,
        port.clone(),
        "2026-12-10T10:15:58",
        1_796_897_758_000,
    )
    .await
    .unwrap();
    assert_eq!(
        executed, 0,
        "already-executed occurrence must not be re-claimed"
    );

    let commands = store.commands.lock().unwrap();
    let new_cmds: Vec<_> = commands.iter().skip(before_cmds).collect();
    assert!(
        !new_cmds
            .iter()
            .any(|(op, _)| op == "scheduler.task.claim_due"),
        "already-executed occurrence must not issue a claim RPC: {new_cmds:?}"
    );
    drop(commands);

    let records = read_dispatch_lead_audit_records(&logs_dir);
    assert!(
        !records.iter().any(|r| r["kind"] == "scheduler.task"),
        "already-executed occurrence must not emit scheduler audit noise: {records:?}"
    );
}

#[test]
fn scheduler_cron_occurrence_already_claimed_ignores_non_canonical_once_and_missing_fields() {
    let schedule = "* * * * *";
    let task = json!({"last_run": "2026-12-10T10:15:00"});
    // Canonical same-occurrence claim suppresses even after the interval elapsed.
    assert!(cron_occurrence_already_claimed(
        &task,
        "command",
        schedule,
        "2026-12-10T10:15",
        "2026-12-10T10:15:58"
    ));
    // Non-canonical occurrence strings are never treated as a match.
    for bad_occurrence in [
        "",
        "2026-12-10T10:15:00",
        "2026-12-10 10:15",
        "not-a-minute",
        "2026-13-40T10:15",
    ] {
        assert!(
            !cron_occurrence_already_claimed(
                &task,
                "command",
                schedule,
                bad_occurrence,
                "2026-12-10T10:15:30"
            ),
            "non-canonical occurrence {bad_occurrence:?} must not match"
        );
    }
    // A minute key that is not this schedule's slot must not match.
    assert!(!cron_occurrence_already_claimed(
        &task,
        "command",
        "7,37 * * * *",
        "2026-12-10T10:15",
        "2026-12-10T10:15:30"
    ));
    // Missing or unparseable claim timestamps never skip.
    assert!(!cron_occurrence_already_claimed(
        &json!({}),
        "command",
        schedule,
        "2026-12-10T10:15",
        "2026-12-10T10:15:30"
    ));
    assert!(!cron_occurrence_already_claimed(
        &json!({"last_run": "not-a-timestamp"}),
        "command",
        schedule,
        "2026-12-10T10:15",
        "2026-12-10T10:15:30"
    ));
    // `once:` and `@once:` schedules keep their own due/claim guards.
    assert!(!cron_occurrence_already_claimed(
        &task,
        "command",
        "once:2026-12-10 10:15",
        "once:2026-12-10 10:15",
        "2026-12-10T10:15:30"
    ));
    assert!(!cron_occurrence_already_claimed(
        &task,
        "command",
        "@once:1796897700000",
        "@once:1796897700000",
        "2026-12-10T10:15:30"
    ));
    // A different occurrence is claimable once the 55s interval elapsed...
    let previous = json!({"last_run": "2026-12-10T10:14:00"});
    assert!(!cron_occurrence_already_claimed(
        &previous,
        "command",
        schedule,
        "2026-12-10T10:15",
        "2026-12-10T10:15:00"
    ));
    // ...but stays skipped while the minimum claim interval has not elapsed.
    assert!(cron_occurrence_already_claimed(
        &json!({"last_run": "2026-12-10T10:14:30"}),
        "command",
        schedule,
        "2026-12-10T10:15",
        "2026-12-10T10:15:00"
    ));
    // Manual command runs have a manual execution marker and never hide a
    // real cron occurrence once the interval has elapsed.
    let manual = json!({
        "last_run": "2026-12-10T10:15:00",
        "last_execution_task_id": "sched-cmd-manual:t:abc"
    });
    assert!(!cron_occurrence_already_claimed(
        &manual,
        "command",
        schedule,
        "2026-12-10T10:15",
        "2026-12-10T10:15:55"
    ));
    assert!(cron_occurrence_already_claimed(
        &manual,
        "command",
        schedule,
        "2026-12-10T10:15",
        "2026-12-10T10:15:54"
    ));
    // Agent tasks read `last_poll_at`, never `last_run`.
    let agent = json!({
        "last_poll_at": "2026-12-10T10:15:00",
        "last_run": "2026-12-10T10:14:00"
    });
    assert!(cron_occurrence_already_claimed(
        &agent,
        "agent",
        schedule,
        "2026-12-10T10:15",
        "2026-12-10T10:15:58"
    ));
    assert!(!cron_occurrence_already_claimed(
        &json!({"last_run": "2026-12-10T10:15:00"}),
        "agent",
        schedule,
        "2026-12-10T10:15",
        "2026-12-10T10:15:30"
    ));
}

#[tokio::test]
async fn scheduler_sweep_skips_cross_minute_claim_until_interval_elapses() {
    let store = Arc::new(InMemoryDispatchStore::new());
    let tmp = tempfile::tempdir().expect("tempdir");
    let data_dir = tmp.path().to_path_buf();
    let logs_dir = data_dir.join("logs");
    let owner = 9i64;
    // Last claim belongs to the 10:15 occurrence at 10:15:50. The next
    // minute's occurrence (10:16) is due, but the 55 s claim interval
    // still has not elapsed at 10:16:20.
    *store.tasks.lock().unwrap() = vec![json!({
        "id": "t-cmd-cross-minute",
        "user_id": owner,
        "name": "Cross-minute command",
        "schedule": "* * * * *",
        "task_type": "command",
        "command": "true",
        "enabled": true,
        "last_run": "2026-12-10T10:15:50"
    })];
    let routes = NativeRoutes::with_store(store.clone())
        .with_data_dir(&data_dir)
        .with_logs_dir(&logs_dir);
    let port = Arc::new(RecordingPort {
        spawned: Default::default(),
        wakes: Default::default(),
        wake_error: None,
        wake_outcome: std::sync::Mutex::new(CoordinatorWakeOutcome::Dispatched),
    });

    let before_cmds = store.commands.lock().unwrap().len();
    let executed = sweep_due_router_scheduler_tasks_at_settled(
        &routes,
        owner,
        port.clone(),
        "2026-12-10T10:16:20",
        1_796_897_780_000,
    )
    .await
    .unwrap();
    assert_eq!(
        executed, 0,
        "cross-minute claim inside the 55s interval must not be attempted"
    );
    {
        let commands = store.commands.lock().unwrap();
        let new_cmds: Vec<_> = commands.iter().skip(before_cmds).collect();
        assert!(
            !new_cmds
                .iter()
                .any(|(op, _)| op == "scheduler.task.claim_due"),
            "claim inside the interval must not issue a claim RPC: {new_cmds:?}"
        );
    }
    let records = read_dispatch_lead_audit_records(&logs_dir);
    assert!(
        !records.iter().any(|r| r["kind"] == "scheduler.task"),
        "claim inside the interval must not emit scheduler audit noise: {records:?}"
    );

    // At exactly 55 s after the previous claim the new occurrence is
    // claimable; the boundary matches the claim layer's `elapsed < 55 s`
    // refusal rule.
    let executed = sweep_due_router_scheduler_tasks_at_settled(
        &routes,
        owner,
        port.clone(),
        "2026-12-10T10:16:45",
        1_796_897_805_000,
    )
    .await
    .unwrap();
    assert_eq!(
        executed, 1,
        "new occurrence must be claimed once the 55s interval elapses"
    );
    {
        let commands = store.commands.lock().unwrap();
        let new_cmds: Vec<_> = commands.iter().skip(before_cmds).collect();
        assert!(
            new_cmds
                .iter()
                .any(|(op, p)| op == "scheduler.task.claim_due"
                    && p["task_id"] == "t-cmd-cross-minute"
                    && p["now"] == "2026-12-10T10:16:45"),
            "boundary claim RPC must be issued: {new_cmds:?}"
        );
    }
    let records = read_dispatch_lead_audit_records(&logs_dir);
    let executed_record = records
        .iter()
        .rev()
        .find(|r| r["kind"] == "scheduler.task")
        .expect("executed scheduler record");
    assert_eq!(executed_record["occurrence"], json!("2026-12-10T10:16"));
    assert_eq!(executed_record["outcome"], json!("executed"));
}

#[tokio::test]
async fn scheduler_sweep_claims_cron_after_manual_run_updated_last_run() {
    let store = Arc::new(InMemoryDispatchStore::new());
    let tmp = tempfile::tempdir().expect("tempdir");
    let data_dir = tmp.path().to_path_buf();
    let logs_dir = data_dir.join("logs");
    let owner = 9i64;
    // A manual `/trigger` of a command task records its result (updating
    // `last_run`) without claiming the cron occurrence. The 10:15 cron
    // occurrence must still execute when the sweep reaches it.
    *store.tasks.lock().unwrap() = vec![json!({
        "id": "t-cmd-manual",
        "user_id": owner,
        "name": "Manual command",
        "schedule": "* * * * *",
        "task_type": "command",
        "command": "true",
        "enabled": true,
        "last_run": "2026-12-10T10:15:00",
        "last_result": "manual ok",
        "last_status": "ok",
        "run_count": 1,
        "execution_count": 1,
        "last_execution_at": "2026-12-10T10:15:00",
        "last_execution_task_id": "sched-cmd-manual:t-cmd-manual:abc123",
        "last_execution_status": "ok"
    })];
    let routes = NativeRoutes::with_store(store.clone())
        .with_data_dir(&data_dir)
        .with_logs_dir(&logs_dir);
    let port = Arc::new(RecordingPort {
        spawned: Default::default(),
        wakes: Default::default(),
        wake_error: None,
        wake_outcome: std::sync::Mutex::new(CoordinatorWakeOutcome::Dispatched),
    });

    let before_cmds = store.commands.lock().unwrap().len();
    // Still inside the claim layer's 55s interval since the manual run:
    // no claim RPC is issued.
    let executed = sweep_due_router_scheduler_tasks_at_settled(
        &routes,
        owner,
        port.clone(),
        "2026-12-10T10:15:30",
        1_796_897_730_000,
    )
    .await
    .unwrap();
    assert_eq!(executed, 0);
    {
        let commands = store.commands.lock().unwrap();
        assert!(
            !commands
                .iter()
                .skip(before_cmds)
                .any(|(op, _)| op == "scheduler.task.claim_due"),
            "claim inside the interval must not issue a claim RPC: {commands:?}"
        );
    }

    // At 55s after the manual run the manual `last_run` must not be
    // mistaken for a cron claim of the 10:15 occurrence.
    let executed = sweep_due_router_scheduler_tasks_at_settled(
        &routes,
        owner,
        port.clone(),
        "2026-12-10T10:15:55",
        1_796_897_755_000,
    )
    .await
    .unwrap();
    assert_eq!(
        executed, 1,
        "manual last_run must not hide the real 10:15 cron occurrence"
    );
    {
        let commands = store.commands.lock().unwrap();
        assert!(
            commands
                .iter()
                .skip(before_cmds)
                .any(|(op, p)| op == "scheduler.task.claim_due"
                    && p["task_id"] == "t-cmd-manual"
                    && p["now"] == "2026-12-10T10:15:55"),
            "cron occurrence must issue a claim RPC: {commands:?}"
        );
    }
    let records = read_dispatch_lead_audit_records(&logs_dir);
    let executed_record = records
        .iter()
        .rev()
        .find(|r| r["kind"] == "scheduler.task")
        .expect("executed scheduler record");
    assert_eq!(executed_record["occurrence"], json!("2026-12-10T10:15"));
    assert_eq!(executed_record["outcome"], json!("executed"));
}

#[tokio::test]
async fn scheduler_sweep_agent_claim_uses_last_poll_at_not_last_run() {
    // Agent lane claims are recorded in `last_poll_at`; a same-occurrence
    // `last_poll_at` (beyond the 55s interval) still suppresses the claim.
    let store = Arc::new(InMemoryDispatchStore::new());
    let tmp = tempfile::tempdir().expect("tempdir");
    let data_dir = tmp.path().to_path_buf();
    let logs_dir = data_dir.join("logs");
    let owner = 9i64;
    *store.tasks.lock().unwrap() = vec![json!({
        "id": "t-agent-polled",
        "user_id": owner,
        "name": "Agent polled",
        "schedule": "* * * * *",
        "task_type": "agent",
        "command": "Check",
        "target_conv_id": "conv-ordinary",
        "enabled": true,
        "last_run": "2026-12-10T10:14:00",
        "last_poll_at": "2026-12-10T10:15:00"
    })];
    store
        .claim_refused
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let routes = NativeRoutes::with_store(store.clone())
        .with_data_dir(&data_dir)
        .with_logs_dir(&logs_dir);
    let port = Arc::new(RecordingPort {
        spawned: Default::default(),
        wakes: Default::default(),
        wake_error: None,
        wake_outcome: std::sync::Mutex::new(CoordinatorWakeOutcome::Dispatched),
    });
    let before_cmds = store.commands.lock().unwrap().len();
    let executed = sweep_due_router_scheduler_tasks_at_settled(
        &routes,
        owner,
        port.clone(),
        "2026-12-10T10:15:58",
        1_796_897_758_000,
    )
    .await
    .unwrap();
    assert_eq!(executed, 0);
    {
        let commands = store.commands.lock().unwrap();
        assert!(
            !commands
                .iter()
                .skip(before_cmds)
                .any(|(op, _)| op == "scheduler.task.claim_due"),
            "agent last_poll_at must suppress the already-claimed occurrence: {commands:?}"
        );
    }
    let records = read_dispatch_lead_audit_records(&logs_dir);
    assert!(!records.iter().any(|r| r["kind"] == "scheduler.task"));

    // Conversely a same-minute `last_run` (non-claim path) without
    // `last_poll_at` must not suppress the agent's real cron occurrence.
    let store2 = Arc::new(InMemoryDispatchStore::new());
    let tmp2 = tempfile::tempdir().expect("tempdir");
    let data_dir2 = tmp2.path().to_path_buf();
    let logs_dir2 = data_dir2.join("logs");
    store2.conversations.lock().unwrap().insert(
        "conv-ordinary".into(),
        json!({"metadata": {"settings": {"model": "m"}}}),
    );
    *store2.tasks.lock().unwrap() = vec![json!({
        "id": "t-agent-last-run-only",
        "user_id": owner,
        "name": "Agent last_run only",
        "schedule": "* * * * *",
        "task_type": "agent",
        "command": "Check",
        "target_conv_id": "conv-ordinary",
        "enabled": true,
        "last_run": "2026-12-10T10:15:00"
    })];
    let routes2 = NativeRoutes::with_store(store2.clone())
        .with_data_dir(&data_dir2)
        .with_logs_dir(&logs_dir2);
    let port2 = Arc::new(RecordingPort {
        spawned: Default::default(),
        wakes: Default::default(),
        wake_error: None,
        wake_outcome: std::sync::Mutex::new(CoordinatorWakeOutcome::Dispatched),
    });
    let executed = sweep_due_router_scheduler_tasks_at_settled(
        &routes2,
        owner,
        port2.clone(),
        "2026-12-10T10:15:30",
        1_796_897_730_000,
    )
    .await
    .unwrap();
    assert_eq!(
        executed, 1,
        "agent occurrence must not be skipped from non-poll last_run"
    );
    let commands = store2.commands.lock().unwrap();
    let claim = commands
        .iter()
        .find(|(op, p)| op == "scheduler.task.claim_due" && p["task_id"] == "t-agent-last-run-only")
        .expect("agent poll-lane claim RPC");
    assert_eq!(claim.1["lane"], json!("poll"));
}

#[tokio::test]
async fn scheduler_sweep_emits_structured_records_for_idle_busy_noop_claim_and_write_failures() {
    let store = Arc::new(InMemoryDispatchStore::new());
    let data_dir =
        std::env::temp_dir().join(format!("tofu-sched-records-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&data_dir);
    let logs_dir = data_dir.join("logs");
    let _ = std::fs::create_dir_all(&data_dir);
    let owner = 9i64;
    let router_home =
        crate::routes::resolve_realpath_lexical(&data_dir.join("router").join(owner.to_string()));
    let watchdog_home =
        crate::routes::resolve_realpath_lexical(&router_home.join(".tofu-watchdog"));
    let router_digest = crate::routes::sha256_hex(
        crate::routes::normalize_project_path(&router_home.to_string_lossy()).as_bytes(),
    );
    let wd_digest = crate::routes::sha256_hex(
        crate::routes::normalize_project_path(&watchdog_home.to_string_lossy()).as_bytes(),
    );
    {
        let mut recs = store.records.lock().unwrap();
        recs.insert(("project.coordination.binding.v1".into(), format!("{owner}:{router_digest}")), (1, json!({"conversationId": "coordinator-global", "projectPath": router_home.to_string_lossy()})));
        recs.insert(("project.coordination.binding.v1".into(), format!("{owner}:{wd_digest}")), (1, json!({"conversationId": "coordinator-watchdog", "projectPath": watchdog_home.to_string_lossy()})));
    }
    let stalled_project = "/tmp/wd_records_stalled";
    let stalled_binding_key = format!(
        "{owner}:{}",
        crate::routes::sha256_hex(stalled_project.as_bytes())
    );
    store.records.lock().unwrap().insert(
        ("project.coordination.binding.v1".into(), stalled_binding_key),
        (1, json!({"user_id": owner, "projectPath": stalled_project, "conversationId": "coord-stalled", "availability": "available"})),
    );
    let head_key =
        tofu_turn_lifecycle::task_history::progress_head_key(owner as u64, stalled_project);
    store.records.lock().unwrap().insert(
        ("project.coordinator.progress.v1".into(), head_key),
        (1, json!({
            "taskKeys": ["k1", "k2", "k3", "k4"],
            "board": {"revision": 1, "updatedAt": 1_796_897_300_000i64, "summary": "Stranded rows", "tasks": [
                {"title": "Dangling", "status": "pending", "blocker": {"kind": "needs_owner_decision", "questionId": "fabricated-qid", "question": "Pick"}},
                {"title": "Orphaned", "status": "pending", "blocker": {"kind": "active_dispatch", "assignmentId": "asgn-dead-99"}},
                {"title": "GPU wait", "status": "pending", "blocker": {"kind": "needs_external_resource", "resource": "GPU 0", "check": "nvidia-smi free > 40GB"}},
                {"title": "Owner choice", "status": "pending", "blocker": {"kind": "needs_external_resource", "resource": "Owner choice", "check": "owner 在本对话的答复", "ownerAction": "在本对话回答：选 A 还是 B"}}
            ]}
        })),
    );
    *store.tasks.lock().unwrap() = vec![json!({
        "id": "system-9-router-watchdog-review", "user_id": owner, "system_key": "router-watchdog-review",
        "name": "Watchdog review", "schedule": "* * * * *", "task_type": "router_watchdog_review",
        "command": "Periodic Router Watchdog review", "enabled": true
    })];
    let routes = NativeRoutes::with_store(store.clone())
        .with_data_dir(&data_dir)
        .with_logs_dir(&logs_dir);
    let port = Arc::new(RecordingPort {
        spawned: Default::default(),
        wakes: Default::default(),
        wake_error: None,
        wake_outcome: std::sync::Mutex::new(CoordinatorWakeOutcome::Dispatched),
    });

    let _ = sweep_due_router_scheduler_tasks_at_settled(
        &routes,
        owner,
        port.clone(),
        "2026-12-10T10:11:00",
        1_796_897_460_000,
    )
    .await
    .unwrap();
    let records = read_dispatch_lead_audit_records(&logs_dir);
    let executed = records
        .iter()
        .rev()
        .find(|r| r["kind"] == "scheduler.task")
        .expect("executed watchdog record");
    assert_eq!(
        executed["task_id"],
        json!("system-9-router-watchdog-review")
    );
    assert_eq!(executed["taskType"], json!("router_watchdog_review"));
    assert_eq!(executed["occurrence"], json!("2026-12-10T10:11"));
    assert_eq!(executed["outcome"], json!("executed"));
    assert_eq!(executed["reasonCode"], json!("wake_dispatched"));
    assert_eq!(executed["targetConv"], json!("coordinator-watchdog"));
    let executed_key = executed["wakeKey"].as_str().expect("wakeKey");
    assert!(executed_key.starts_with("sched-wake:system-9-router-watchdog-review:"));
    let review = records
        .iter()
        .rev()
        .find(|r| r["kind"] == "watchdog.review")
        .expect("watchdog.review record");
    assert_eq!(review["projectPath"], json!(stalled_project));
    assert_eq!(review["conversationId"], json!("coord-stalled"));
    assert_eq!(review["actionable"], json!(2));
    assert_eq!(review["recheckable"], json!(1));
    assert_eq!(review["revivable"], json!(3));
    assert_eq!(review["danglingDecision"], json!(1));
    assert_eq!(review["orphanedDispatch"], json!(1));
    assert_eq!(review["readyToDispatch"], json!(0));
    assert_eq!(review["recheckableExternalWait"], json!(1));
    assert_eq!(review["taskCount"], json!(4));
    assert_eq!(review["taskKeyCount"], json!(4));
    assert_eq!(review["openSignals"], json!(0));
    let wake = records
        .iter()
        .rev()
        .find(|r| r["kind"] == "coordinator.wake")
        .expect("dispatched wake record");
    assert_eq!(wake["outcome"], json!("dispatched"));
    assert_eq!(wake["targetConv"], json!("coordinator-watchdog"));
    assert_eq!(wake["wakeKey"], json!(executed_key));
    assert_eq!(wake["reason"], json!("watchdog_review"));

    store.active_jobs.lock().unwrap().push(json!({
        "taskId": "conversation-attempt:stalled-busy-1",
        "taskKind": "conversation-attempt",
        "status": "running",
        "payload": {"conversationId": "coord-stalled"},
    }));
    let review_count_before = records
        .iter()
        .filter(|r| r["kind"] == "watchdog.review")
        .count();
    let _ = sweep_due_router_scheduler_tasks_at_settled(
        &routes,
        owner,
        port.clone(),
        "2026-12-10T10:12:00",
        1_796_897_520_000,
    )
    .await
    .unwrap();
    let records = read_dispatch_lead_audit_records(&logs_dir);
    let skipped = records
        .iter()
        .rev()
        .find(|r| r["kind"] == "scheduler.task")
        .expect("skipped record");
    assert_eq!(skipped["outcome"], json!("skipped"));
    assert_eq!(skipped["reasonCode"], json!("watchdog_no_attention"));
    assert_eq!(skipped["targetConv"], Value::Null);
    assert_eq!(skipped["wakeKey"], Value::Null);
    assert_eq!(
        records
            .iter()
            .filter(|r| r["kind"] == "watchdog.review")
            .count(),
        review_count_before
    );

    store.active_jobs.lock().unwrap().clear();
    *port.wake_outcome.lock().unwrap() = CoordinatorWakeOutcome::Noop;
    let _ = sweep_due_router_scheduler_tasks_at_settled(
        &routes,
        owner,
        port.clone(),
        "2026-12-10T10:13:00",
        1_796_897_580_000,
    )
    .await
    .unwrap();
    let records = read_dispatch_lead_audit_records(&logs_dir);
    let noop_task = records
        .iter()
        .rev()
        .find(|r| r["kind"] == "scheduler.task")
        .unwrap();
    assert_eq!(noop_task["outcome"], json!("executed"));
    assert_eq!(noop_task["reasonCode"], json!("wake_noop"));
    let noop_wake = records
        .iter()
        .rev()
        .find(|r| r["kind"] == "coordinator.wake")
        .unwrap();
    assert_eq!(noop_wake["outcome"], json!("noop"));
    assert_eq!(noop_wake["targetConv"], json!("coordinator-watchdog"));
    assert_eq!(noop_wake["reason"], json!("watchdog_review"));

    store
        .claim_refused
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let _ = sweep_due_router_scheduler_tasks_at_settled(
        &routes,
        owner,
        port.clone(),
        "2026-12-10T10:14:00",
        1_796_897_640_000,
    )
    .await
    .unwrap();
    let records = read_dispatch_lead_audit_records(&logs_dir);
    let refused = records
        .iter()
        .rev()
        .find(|r| r["kind"] == "scheduler.task")
        .unwrap();
    assert_eq!(refused["outcome"], json!("claim-refused"));
    assert_eq!(refused["reasonCode"], json!("claim_not_granted"));

    store
        .claim_refused
        .store(false, std::sync::atomic::Ordering::SeqCst);
    store
        .fail_scheduler_writes
        .store(true, std::sync::atomic::Ordering::SeqCst);
    *port.wake_outcome.lock().unwrap() = CoordinatorWakeOutcome::Dispatched;
    let _ = sweep_due_router_scheduler_tasks_at_settled(
        &routes,
        owner,
        port.clone(),
        "2026-12-10T10:15:00",
        1_796_897_700_000,
    )
    .await
    .unwrap();
    let records = read_dispatch_lead_audit_records(&logs_dir);
    let failed = records
        .iter()
        .rev()
        .find(|r| r["kind"] == "scheduler.task")
        .unwrap();
    assert_eq!(failed["outcome"], json!("record-write-failed"));
    assert_eq!(failed["reasonCode"], json!("record_write_failed"));
    assert!(failed["recordError"]
        .as_str()
        .is_some_and(|e| e.contains("scheduler.task.record_result")));
    let _ = std::fs::remove_dir_all(&data_dir);
}

#[tokio::test]
async fn builtin_scheduler_runners_surface_record_put_failures() {
    let store = Arc::new(InMemoryDispatchStore::new());
    let data_dir = std::env::temp_dir().join(format!(
        "tofu-sched-record-put-fail-test-{}",
        std::process::id()
    ));
    let _ = std::fs::create_dir_all(&data_dir);
    let routes = NativeRoutes::with_store(store.clone()).with_data_dir(&data_dir);
    let owner = 9i64;
    store.records.lock().unwrap().insert(
        ("router.proactive.held.v1".into(), format!("{owner}:held-1")),
        (
            1,
            json!({
                "kind": "question",
                "held_at": 1_796_890_000_000i64,
                "released": false,
                "payload": {"question": "Ship hotfix?", "blocking": false}
            }),
        ),
    );
    store
        .fail_record_puts
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let now_iso = "2026-12-10T10:05:00";
    let now_ms = 1_796_897_100_000i64;

    let (ok, summary) = run_proactive_digest_task(&routes, owner, now_iso, now_ms).await;
    assert!(!ok, "digest must surface record.put failure: {summary}");
    assert!(
        summary.contains("Proactive digest persistence failed"),
        "{summary}"
    );
    assert!(summary.contains("injected record.put failure"), "{summary}");

    let (ok, summary) = run_proactive_quiet_release_task(&routes, owner, now_iso, now_ms).await;
    assert!(
        !ok,
        "quiet release must surface record.put failure: {summary}"
    );
    assert!(summary.contains("Quiet-hours release failed"), "{summary}");
    assert!(summary.contains("injected record.put failure"), "{summary}");

    let (ok, summary) = run_provider_probe_daily_task(&routes, owner, now_iso).await;
    assert!(
        !ok,
        "provider probe must surface record.put failure: {summary}"
    );
    assert!(
        summary.contains("Provider health audit failed to persist receipt"),
        "{summary}"
    );
    assert!(summary.contains("injected record.put failure"), "{summary}");

    let (ok, summary) = run_daily_optimizer_task(&routes, owner, now_iso).await;
    assert!(
        !ok,
        "daily optimizer must surface record.put failure: {summary}"
    );
    assert!(
        summary.contains("Daily optimizer failed to persist receipt"),
        "{summary}"
    );
    assert!(summary.contains("injected record.put failure"), "{summary}");

    let _ = std::fs::remove_dir_all(&data_dir);
}
