//! Scheduler backup isolation, builtin maintenance, and bounded shell tests.

use super::*;

/// The scheduled storage backup's `system.backup` request waits for one
/// online-backup epoch's outcome, which the native contract bounds by the
/// recovery point (`nativeOnlineBackup.scheduledWait`): hours, not one
/// sweep tick. The claimed occurrence therefore runs on its own task: the
/// sweep returns while the request is still waiting, the request is
/// dispatched, and the occurrence records its result only when it answers.
#[tokio::test]
async fn scheduler_sweep_does_not_hold_the_loop_for_a_running_backup_epoch() {
    let tmp = tempfile::tempdir().unwrap();
    let owner = 9_i64;
    let inner = Arc::new(InMemoryDispatchStore::new());
    *inner.tasks.lock().unwrap() = vec![json!({
        "id": "system-9-storage-backup",
        "user_id": owner,
        "system_key": "storage-backup",
        "name": "Storage Backup",
        "schedule": "* * * * *",
        "task_type": "storage_backup",
        "command": "storage.system.backup",
        "enabled": true
    })];
    let store: Arc<dyn crate::routes::ApiStoragePort> = Arc::new(PendingBackupStore {
        inner: Arc::clone(&inner),
    });
    let routes = NativeRoutes::with_store(store).with_data_dir(tmp.path());
    let port = Arc::new(RecordingPort {
        spawned: Default::default(),
        wakes: Default::default(),
        wake_error: None,
        wake_outcome: std::sync::Mutex::new(CoordinatorWakeOutcome::Dispatched),
    });
    let started = std::time::Instant::now();
    let _ = sweep_due_router_scheduler_tasks_at_settled(
        &routes,
        owner,
        port,
        "2026-12-10T02:00:05",
        1_796_897_100_000,
    )
    .await
    .unwrap();
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "the sweep must return while the backup epoch is still running"
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if inner
            .commands
            .lock()
            .unwrap()
            .iter()
            .any(|(op, _)| op == "system.backup")
        {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the claimed backup occurrence never issued system.backup"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        !inner.commands.lock().unwrap().iter().any(|(op, payload)| {
            op == "scheduler.task.record_result"
                && payload.get("task_id").and_then(Value::as_str) == Some("system-9-storage-backup")
        }),
        "an unanswered system.backup request must not record an outcome"
    );
}

/// Owns the slow-command regression: a claimed shell task runs on its own
/// task after the synchronous claim, so the sequential owner walk still
/// completes the next owner's DAG sweep, scheduler sweep, and stall reaper
/// while the slow command is still running, and still settles its outcome.
#[tokio::test]
async fn slow_scheduled_shell_task_does_not_hold_next_owner_dag_and_stall_sweeps() {
    struct RecordingQueriesStore {
        inner: Arc<InMemoryDispatchStore>,
        queries: std::sync::Mutex<Vec<(String, i64)>>,
    }

    impl crate::routes::ApiStoragePort for RecordingQueriesStore {
        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, crate::routes::RouteStorageError> {
            let owner = payload
                .get("user_id")
                .and_then(Value::as_i64)
                .unwrap_or_default();
            self.queries
                .lock()
                .unwrap()
                .push((operation.to_owned(), owner));
            if operation == "scheduler.task.list" {
                let tasks: Vec<Value> = self
                    .inner
                    .tasks
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|task| task.get("user_id").and_then(Value::as_i64) == Some(owner))
                    .cloned()
                    .collect();
                return Ok(Value::Array(tasks));
            }
            self.inner.query(operation, payload)
        }

        fn command(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
            command_id: Option<&str>,
        ) -> Result<Value, crate::routes::RouteStorageError> {
            self.inner.command(operation, payload, command_id)
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let started_marker = tmp.path().join("slow-started");
    let release_marker = tmp.path().join("slow-release");
    let slow_owner = 9_i64;
    let next_owner = 10_i64;
    let inner = Arc::new(InMemoryDispatchStore::new());
    *inner.tasks.lock().unwrap() = vec![
        json!({
            "id": "slow-shell-owner-9",
            "user_id": slow_owner,
            "name": "Slow shell",
            "schedule": "* * * * *",
            "task_type": "command",
            "command": format!(
                "touch '{}'; while [ ! -f '{}' ]; do sleep 0.05; done",
                started_marker.display(),
                release_marker.display()
            ),
            "enabled": true,
            "max_runtime": 5
        }),
        json!({
            "id": "next-owner-prompt",
            "user_id": next_owner,
            "name": "Next owner reminder",
            "schedule": "* * * * *",
            "task_type": "prompt",
            "command": "Check next owner work",
            "target_conv_id": "conv-owner-10",
            "enabled": true
        }),
    ];
    let store = Arc::new(RecordingQueriesStore {
        inner: Arc::clone(&inner),
        queries: Default::default(),
    });
    let routes = NativeRoutes::with_store(store.clone()).with_data_dir(tmp.path());
    let port = Arc::new(RecordingPort {
        spawned: Default::default(),
        wakes: Default::default(),
        wake_error: None,
        wake_outcome: std::sync::Mutex::new(CoordinatorWakeOutcome::Dispatched),
    });
    let port_dyn: Arc<dyn DispatchEffectPort> = port.clone();

    let started = std::time::Instant::now();
    sweep_owners_tick(
        &routes,
        &[slow_owner, next_owner],
        &port_dyn,
        1_796_897_100_000,
    )
    .await;
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "slow due shell task held the owner tick for {:?}",
        started.elapsed()
    );

    // The slow task was claimed synchronously in the tick.
    assert!(inner.commands.lock().unwrap().iter().any(|(op, payload)| {
        op == "scheduler.task.claim_due"
            && payload.get("task_id").and_then(Value::as_str) == Some("slow-shell-owner-9")
    }));
    // Wait until the spawned shell is actually running before asserting the
    // next owner already completed its sweeps.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !started_marker.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "spawned slow shell task never started"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        !inner.commands.lock().unwrap().iter().any(|(op, payload)| {
            op == "scheduler.task.record_result"
                && payload.get("task_id").and_then(Value::as_str) == Some("slow-shell-owner-9")
        }),
        "slow shell task must still be running while the next owner was swept"
    );
    {
        let queries = store.queries.lock().unwrap();
        assert!(
            queries
                .iter()
                .any(|(op, owner)| op == "project.dispatch.projects" && *owner == next_owner),
            "DAG sweep did not run for the next owner while the slow task ran: {queries:?}"
        );
        assert!(
            queries
                .iter()
                .any(|(op, owner)| op == "record.list" && *owner == next_owner),
            "stall reaper did not run for the next owner while the slow task ran: {queries:?}"
        );
    }
    assert!(
        port.wakes
            .lock()
            .unwrap()
            .iter()
            .any(|(_, conv, _)| conv == "conv-owner-10"),
        "next owner's due scheduler task was not executed while the slow task ran"
    );

    // Releasing the slow command lets its spawned execution record its own
    // outcome exactly as the inline sweep did before.
    std::fs::write(&release_marker, b"go").unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let (recorded, updated) = {
            let commands = inner.commands.lock().unwrap();
            let recorded = commands.iter().any(|(op, payload)| {
                op == "scheduler.task.record_result"
                    && payload.get("task_id").and_then(Value::as_str) == Some("slow-shell-owner-9")
            });
            let updated = commands.iter().any(|(op, payload)| {
                op == "scheduler.task.update"
                    && payload.get("task_id").and_then(Value::as_str) == Some("slow-shell-owner-9")
            });
            (recorded, updated)
        };
        if recorded && updated {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "released slow shell task never recorded its outcome"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn scheduler_sweep_handles_once_target_project_path_poll_lane_paused_gate_and_python_refusal()
{
    let store = Arc::new(InMemoryDispatchStore::new());
    let data_dir =
        std::env::temp_dir().join(format!("tofu-sched-sweep-test-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&data_dir);
    let owner = 9i64;
    // Ordinary chat conversation (no projectPath -> must NOT be hijacked into router_home).
    store.conversations.lock().unwrap().insert(
        "conv-ordinary".into(),
        json!({"metadata": {"settings": {"model": "m"}}}),
    );
    // Active project conversation.
    store.conversations.lock().unwrap().insert(
        "conv-proj-active".into(),
        json!({"metadata": {"settings": {"model": "m", "projectPath": "/work/active"}}}),
    );
    // Paused project conversation.
    store.conversations.lock().unwrap().insert(
        "conv-proj-paused".into(),
        json!({"metadata": {"settings": {"model": "m", "projectPath": "/work/paused"}}}),
    );
    // Mark `/work/paused` lifecycle as Paused in dispatch head.
    store.docs.lock().unwrap().insert(
        ("/work/paused".into(), "head".into(), "root".into()),
        (
            1,
            json!({
                "owner": owner,
                "projectPath": "/work/paused",
                "state": {
                    "projectLifecycle": {
                        "state": "paused",
                        "revision": 1,
                        "reason": "owner pause",
                        "updatedAtMs": 1000
                    }
                }
            }),
        ),
    );
    *store.tasks.lock().unwrap() = vec![
        // 1. Due `once:` targeting ordinary chat (must fire once, pass empty project, auto-disable).
        json!({
            "id": "t-once-due",
            "user_id": owner,
            "name": "One-shot reminder",
            "schedule": "once:2026-12-10 10:00",
            "task_type": "prompt",
            "command": "Remind me",
            "target_conv_id": "conv-ordinary",
            "enabled": true,
            "run_count": 0
        }),
        // 2. Future `once:` (must NOT fire yet).
        json!({
            "id": "t-once-future",
            "user_id": owner,
            "name": "Future reminder",
            "schedule": "once:2026-12-10 12:00",
            "task_type": "prompt",
            "command": "Later",
            "target_conv_id": "conv-ordinary",
            "enabled": true,
            "run_count": 0
        }),
        // 3. Due `agent` cron targeting active project (must claim with lane="poll").
        json!({
            "id": "t-agent-active",
            "user_id": owner,
            "name": "Active agent",
            "schedule": "* * * * *",
            "task_type": "agent",
            "command": "Check active project",
            "target_conv_id": "conv-proj-active",
            "enabled": true
        }),
        // 4. Due `agent` cron targeting paused project (must skip wake).
        json!({
            "id": "t-agent-paused",
            "user_id": owner,
            "name": "Paused agent",
            "schedule": "* * * * *",
            "task_type": "agent",
            "command": "Should not wake",
            "target_conv_id": "conv-proj-paused",
            "enabled": true
        }),
        // 5. Due retired `python` task (must refuse cleanly).
        json!({
            "id": "t-python-retired",
            "user_id": owner,
            "name": "Legacy py",
            "schedule": "* * * * *",
            "task_type": "python",
            "command": "print(1)",
            "enabled": true
        }),
    ];

    let routes = NativeRoutes::with_store(store.clone()).with_data_dir(&data_dir);
    let port = Arc::new(RecordingPort {
        spawned: Default::default(),
        wakes: Default::default(),
        wake_error: None,
        wake_outcome: std::sync::Mutex::new(CoordinatorWakeOutcome::Dispatched),
    });
    let executed = sweep_due_router_scheduler_tasks_at_settled(
        &routes,
        owner,
        port.clone(),
        "2026-12-10T10:05:00",
        1_796_897_100_000,
    )
    .await
    .unwrap();
    assert_eq!(executed, 2);

    let wakes = port.wakes.lock().unwrap();
    assert_eq!(wakes.len(), 2, "{wakes:?}");
    // 1. Ordinary chat was NOT hijacked into router_home!
    assert_eq!(wakes[0].0, "");
    assert_eq!(wakes[0].1, "conv-ordinary");
    // 2. Active project got its own projectPath; paused project was NOT woken!
    assert_eq!(wakes[1].0, "/work/active");
    assert_eq!(wakes[1].1, "conv-proj-active");
    assert!(!wakes.iter().any(|(_, c, _)| c == "conv-proj-paused"));

    let cmds = store.commands.lock().unwrap();
    // Verify `agent` task claimed on `"poll"` lane, `prompt` on `"run"` lane.
    let agent_claim = cmds
        .iter()
        .find(|(op, p)| op == "scheduler.task.claim_due" && p["task_id"] == "t-agent-active")
        .expect("agent claim recorded");
    assert_eq!(agent_claim.1["lane"], "poll");
    let once_claim = cmds
        .iter()
        .find(|(op, p)| op == "scheduler.task.claim_due" && p["task_id"] == "t-once-due")
        .expect("once claim recorded");
    assert_eq!(once_claim.1["lane"], "run");
    // Verify `once:` task was auto-disabled and execution metadata persisted.
    let once_update = cmds
        .iter()
        .find(|(op, p)| op == "scheduler.task.update" && p["task_id"] == "t-once-due")
        .expect("once update recorded");
    assert_eq!(once_update.1["enabled"], false);
    assert_eq!(once_update.1["last_execution_status"], "ok");
    assert!(once_update.1["last_execution_task_id"]
        .as_str()
        .is_some_and(|s| s.starts_with("sched-wake:t-once-due:")));
    // Verify paused project task recorded `"skipped"` status.
    let paused_update = cmds
        .iter()
        .find(|(op, p)| op == "scheduler.task.update" && p["task_id"] == "t-agent-paused")
        .expect("paused update recorded");
    assert_eq!(paused_update.1["last_execution_status"], "skipped");
    // Verify retired `python` task recorded failure cleanly.
    let py_result = cmds
        .iter()
        .find(|(op, p)| op == "scheduler.task.record_result" && p["task_id"] == "t-python-retired")
        .expect("python refusal recorded");
    assert_eq!(py_result.1["success"], false);
    assert!(py_result.1["result"]
        .as_str()
        .unwrap_or("")
        .contains("retired"));
    // Verify future `once:` never claimed.
    assert!(!cmds
        .iter()
        .any(|(op, p)| op == "scheduler.task.claim_due" && p["task_id"] == "t-once-future"));

    let _ = std::fs::remove_dir_all(data_dir);
}

#[tokio::test]
async fn builtin_maintenance_tasks_execute_natively_and_never_wake_chat() {
    let store = Arc::new(InMemoryDispatchStore::new());
    let owner = 11i64;
    let data_dir = std::env::temp_dir().join(format!(
        "tofu-builtin-maint-test-{}",
        crate::routes::random_hex(6).unwrap()
    ));
    let bound_project = data_dir.join("bound_proj");
    std::fs::create_dir_all(&bound_project).unwrap();
    let proj_store = tofu_memory::project_memory::ProjectMemoryStore::new(&bound_project);
    proj_store.ensure_initialized().unwrap();

    // Seed OpenRouter disk cache so `model_intelligence_daily` fills missing list pricing.
    let or_dir = data_dir.join("openrouter");
    std::fs::create_dir_all(&or_dir).unwrap();
    let or_cache = or_dir.join("models.json");
    std::fs::write(
        &or_cache,
        serde_json::to_vec(&json!({
            "fetched_at": crate::routes::now_seconds(),
            "models": [{
                "or_id": "acme/custom-mini",
                "or_author": "acme",
                "or_slug": "custom-mini",
                "input": 0.15,
                "output": 0.60,
                "cache_read": 0.075,
                "positive": true
            }]
        }))
        .unwrap(),
    )
    .unwrap();

    *store.model_routing.lock().unwrap() = Some(json!({
        "revision": 3,
        "document": {
            "contract_version": "tofu.model-routing/v2",
            "revision": 3,
            "providers": [{ "id": "openai", "enabled": true }],
            "deployments": [{ "id": "dep-1", "provider": "openai", "enabled": true }],
            "models": [{
                "id": "acme::custom-mini",
                "creator_id": "acme",
                "model_id": "custom-mini",
                "name": "Acme Custom Mini"
            }]
        }
    }));

    // Seed owner question, watchdog signal, quiet-hours held relay, and project binding.
    {
        let mut recs = store.records.lock().unwrap();
        recs.insert(
            (
                "router.proactive.questions.v1".into(),
                format!("{owner}:q1"),
            ),
            (
                1,
                json!({
                    "owner": owner,
                    "status": "open",
                    "question": "Approve staging migration?",
                    "blocking": true,
                    "createdAt": 1_796_890_000_000i64,
                    "coordinatorId": "coord-1"
                }),
            ),
        );
        recs.insert(
            ("watchdog.signals.v1".into(), "sig:m1".into()),
            (
                1,
                json!({
                    "id": "sig:m1",
                    "status": "open",
                    "createdAt": 1_796_890_000_000i64,
                    "error": { "kind": "provider_timeout" },
                    "subject": { "conversationId": "c-1", "role": "worker" }
                }),
            ),
        );
        recs.insert(
            ("router.proactive.held.v1".into(), format!("{owner}:held-1")),
            (
                1,
                json!({
                    "kind": "question",
                    "held_at": 1_796_890_000_000i64,
                    "released": false,
                    "payload": {
                        "question": "Ship hotfix?",
                        "blocking": false
                    }
                }),
            ),
        );
        recs.insert(
            (
                "project.coordination.binding.v1".into(),
                format!("{owner}:proj-bind-1"),
            ),
            (
                1,
                json!({
                    "projectPath": bound_project.to_string_lossy(),
                    "conversationId": "coord-1"
                }),
            ),
        );
    }

    *store.tasks.lock().unwrap() = vec![
        json!({
            "id": "sys-proactive-digest",
            "user_id": owner,
            "system_key": "proactive-digest",
            "name": "Proactive Digest",
            "schedule": "* * * * *",
            "task_type": "proactive_digest",
            "command": "Deterministic daily digest",
            "enabled": true
        }),
        json!({
            "id": "sys-quiet-release",
            "user_id": owner,
            "system_key": "proactive-quiet-release",
            "name": "Quiet-Hours Release",
            "schedule": "* * * * *",
            "task_type": "proactive_quiet_release",
            "command": "Release held relays",
            "enabled": true
        }),
        json!({
            "id": "sys-provider-probe",
            "user_id": owner,
            "system_key": "daily-provider-probe",
            "name": "Daily Provider Detection",
            "schedule": "* * * * *",
            "task_type": "provider_probe_daily",
            "command": "Probe configured providers",
            "enabled": true
        }),
        json!({
            "id": "sys-model-intel",
            "user_id": owner,
            "system_key": "model-intelligence-update",
            "name": "Model Intelligence Update",
            "schedule": "* * * * *",
            "task_type": "model_intelligence_daily",
            "command": "Refresh model pricing and scores",
            "enabled": true
        }),
        json!({
            "id": "sys-daily-optimizer",
            "user_id": owner,
            "system_key": "daily-optimizer",
            "name": "Daily Optimizer",
            "schedule": "* * * * *",
            "task_type": "daily_optimizer",
            "command": "Storage and memory hygiene",
            "enabled": true
        }),
    ];

    let routes = NativeRoutes::with_store(store.clone()).with_data_dir(&data_dir);
    let port = Arc::new(RecordingPort {
        spawned: Default::default(),
        wakes: Default::default(),
        wake_error: None,
        wake_outcome: std::sync::Mutex::new(CoordinatorWakeOutcome::Dispatched),
    });

    let executed = sweep_due_router_scheduler_tasks_at_settled(
        &routes,
        owner,
        port.clone(),
        "2026-12-10T10:05:00",
        1_796_897_100_000,
    )
    .await
    .unwrap();

    assert_eq!(executed, 5, "all 5 built-in maintenance tasks must execute");
    assert!(
        port.wakes.lock().unwrap().is_empty(),
        "built-in maintenance tasks must NEVER wake chat"
    );

    // Verify durable receipts persisted for each runner.
    {
        let recs = store.records.lock().unwrap();
        let digest = recs
            .get(&(
                "router.proactive.digest.v1".into(),
                format!("{owner}:2026-12-10"),
            ))
            .expect("proactive digest record must be written");
        assert_eq!(digest.1["questionCount"], 1);
        assert_eq!(digest.1["faultCount"], 1);
        assert_eq!(digest.1["empty"], false);

        let held = recs
            .get(&("router.proactive.held.v1".into(), format!("{owner}:held-1")))
            .expect("held record must remain updated");
        assert_eq!(held.1["released"], true);
        let release_receipt = recs
            .get(&(
                "router.proactive.quiet_release.v1".into(),
                format!("{owner}:2026-12-10T10:05:00"),
            ))
            .expect("quiet-release receipt must be written");
        assert_eq!(release_receipt.1["count"], 1);

        let probe = recs
            .get(&(
                "model_routing.probe_audit.v1".into(),
                format!("{owner}:latest"),
            ))
            .expect("provider probe audit must be written");
        assert_eq!(probe.1["providersTotal"], 1);
        assert_eq!(probe.1["deploymentsTotal"], 1);

        let opt = recs
            .get(&(
                "system.daily_optimizer.v1".into(),
                format!("{owner}:latest"),
            ))
            .expect("daily optimizer receipt must be written");
        assert_eq!(opt.1["projectsChecked"], 1);
        assert_eq!(opt.1["metricsObserved"], true);
    }

    // Verify every task recorded `last_execution_status == "ok"` (not `"skipped"`).
    let cmds = store.commands.lock().unwrap();
    for task_id in [
        "sys-proactive-digest",
        "sys-quiet-release",
        "sys-provider-probe",
        "sys-model-intel",
        "sys-daily-optimizer",
    ] {
        let update = cmds
            .iter()
            .find(|(op, p)| {
                op == "scheduler.task.update"
                    && p.get("task_id").and_then(Value::as_str) == Some(task_id)
            })
            .unwrap_or_else(|| panic!("missing scheduler.task.update for {task_id}"));
        assert_eq!(
            update.1["last_execution_status"], "ok",
            "task {task_id} must record ok, got {:?}",
            update.1
        );
    }

    let _ = std::fs::remove_dir_all(data_dir);
}

#[tokio::test]
async fn scheduler_sweep_dispatches_builtins_natively_and_never_pollutes_global_router() {
    let store = Arc::new(InMemoryDispatchStore::new());
    let data_dir =
        std::env::temp_dir().join(format!("tofu-sched-builtins-test-{}", std::process::id()));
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
    store.records.lock().unwrap().insert(
        (
            "project.coordination.binding.v1".into(),
            format!("{owner}:{router_digest}"),
        ),
        (
            1,
            json!({
                "conversationId": "coordinator-global",
                "projectPath": router_home.to_string_lossy(),
            }),
        ),
    );
    store.records.lock().unwrap().insert(
        (
            "project.coordination.binding.v1".into(),
            format!("{owner}:{wd_digest}"),
        ),
        (
            1,
            json!({
                "conversationId": "coordinator-watchdog",
                "projectPath": watchdog_home.to_string_lossy(),
            }),
        ),
    );
    *store.tasks.lock().unwrap() = vec![
        json!({
            "id": "system-9-daily-report-backfill",
            "user_id": owner,
            "system_key": "daily-report-backfill",
            "name": "Daily Report Backfill",
            "schedule": "* * * * *",
            "task_type": "daily_report_backfill",
            "command": "lib.daily_report._backfill_yesterday_if_missing()",
            "enabled": true
        }),
        json!({
            "id": "system-9-storage-backup",
            "user_id": owner,
            "system_key": "storage-backup",
            "name": "Storage Backup",
            "schedule": "* * * * *",
            "task_type": "storage_backup",
            "command": "storage.system.backup",
            "enabled": true
        }),
        json!({
            "id": "system-9-storage-reclaim",
            "user_id": owner,
            "system_key": "storage-reclaim",
            "name": "Storage Reclaim",
            "schedule": "* * * * *",
            "task_type": "storage_reclaim",
            "command": "storage.system.reclaim",
            "enabled": true
        }),
        json!({
            "id": "system-9-provider-probe",
            "user_id": owner,
            "system_key": "daily-provider-probe",
            "name": "Daily Provider Detection",
            "schedule": "* * * * *",
            "task_type": "provider_probe_daily",
            "command": "Fresh detection and recommended grant removal",
            "enabled": true
        }),
        json!({
            "id": "system-9-router-watchdog-review",
            "user_id": owner,
            "system_key": "router-watchdog-review",
            "name": "Watchdog review",
            "schedule": "* * * * *",
            "task_type": "router_watchdog_review",
            "command": "Periodic Router Watchdog review (docs/ROUTER.md R7). Informational: docstring",
            "enabled": true
        }),
        json!({
            "id": "system-9-router-portfolio-review",
            "user_id": owner,
            "system_key": "router-portfolio-review",
            "name": "Portfolio review",
            "schedule": "* * * * *",
            "task_type": "router_portfolio_review",
            "command": "Deterministic portfolio review (docs/ROUTER.md R10): docstring",
            "enabled": true
        }),
        json!({
            "id": "commitment-due-1",
            "user_id": owner,
            "name": "Coordinator commitment due",
            "schedule": "once:2026-12-10 10:00",
            "task_type": "coordinator_commitment_due",
            "command": "{\"bindingRevision\":1,\"coordinatorId\":\"coordinator-global\",\"owner\":9,\"projectPath\":\"/work/p\"}",
            "target_conv_id": "coordinator-global",
            "enabled": true,
            "run_count": 0
        }),
    ];

    let routes = NativeRoutes::with_store(store.clone()).with_data_dir(&data_dir);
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
        "2026-12-10T10:05:00",
        1_796_897_100_000,
    )
    .await
    .unwrap();

    {
        let wakes = port.wakes.lock().unwrap();
        // ONLY the structured commitment-due notice may wake a conversation —
        // zero built-ins (`daily_report_backfill`, `storage_backup`, `storage_reclaim`,
        // `provider_probe_daily`) and zero quiet watchdog/portfolio reviews may wake chat!
        assert_eq!(wakes.len(), 1, "{wakes:?}");
        assert_eq!(wakes[0].1, "coordinator-global");
        assert!(
            wakes[0].2.contains("[Coordinator commitment due]")
                && !wakes[0].2.contains("bindingRevision")
                && !wakes[0].2.contains("_backfill_yesterday_if_missing"),
            "unexpected wake brief: {:?}",
            wakes[0].2
        );
    }

    // Verify storage_backup and storage_reclaim ran native storage commands
    // directly. The backup waits for its epoch on its own task, so wait for
    // the occurrence it dispatched to issue the command.
    let wait = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if store
            .commands
            .lock()
            .unwrap()
            .iter()
            .any(|(op, _)| op == "system.backup")
        {
            break;
        }
        assert!(
            std::time::Instant::now() < wait,
            "the claimed storage backup occurrence never issued system.backup"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    {
        let cmds = store.commands.lock().unwrap();
        assert!(cmds.iter().any(|(op, _)| op == "system.backup"));
        assert!(cmds.iter().any(|(op, _)| op == "system.reclaim"));
    }

    // Now add an open watchdog fault signal and verify Watchdog wakes with a
    // structured prompt (NEVER the informational docstring and NEVER Global Router).
    store.records.lock().unwrap().insert(
        ("watchdog.signals.v1".into(), "sig:fault-1".into()),
        (1, json!({"id": "sig:fault-1", "status": "open"})),
    );
    let _ = sweep_due_router_scheduler_tasks_at_settled(
        &routes,
        owner,
        port.clone(),
        "2026-12-10T10:06:00",
        1_796_897_160_000,
    )
    .await
    .unwrap();
    let wd_wakes_before_active = {
        let wakes = port.wakes.lock().unwrap();
        let wd_wake = wakes
            .iter()
            .find(|(_, conv, _)| conv == "coordinator-watchdog")
            .expect("watchdog must wake when an open fault signal exists");
        assert!(
            wd_wake.2.contains("1 open fault signal")
                && !wd_wake.2.contains("Informational: docstring"),
            "unexpected watchdog wake brief: {:?}",
            wd_wake.2
        );
        let count = wakes
            .iter()
            .filter(|(_, conv, _)| conv == "coordinator-watchdog")
            .count();
        assert_eq!(count, 1);
        count
    };

    // When Watchdog already has an active running `conversation-attempt` job,
    // periodic review sweep must NOT enqueue a duplicate overlapping wake!
    store.active_jobs.lock().unwrap().push(json!({
        "taskId": "conversation-attempt:wd-live-1",
        "taskKind": "conversation-attempt",
        "status": "running",
        "payload": {"conversationId": "coordinator-watchdog"},
    }));
    let _ = sweep_due_router_scheduler_tasks_at_settled(
        &routes,
        owner,
        port.clone(),
        "2026-12-10T10:07:00",
        1_796_897_220_000,
    )
    .await
    .unwrap();
    let wd_wakes_after_active = port
        .wakes
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, conv, _)| conv == "coordinator-watchdog")
        .count();
    assert_eq!(
        wd_wakes_after_active, wd_wakes_before_active,
        "watchdog periodic review must skip while watchdog already has an active running job"
    );

    // Once Watchdog finishes a review (watermark >= newest signal `last_seen_ms`)
    // and no active job remains, periodic sweep must NOT re-wake Watchdog until
    // a newer or recurred fault signal arrives (change-driven invalidation).
    store.active_jobs.lock().unwrap().clear();
    store.records.lock().unwrap().insert(
        ("watchdog.signals.v1".into(), "sig:fault-1".into()),
        (
            2,
            json!({"id": "sig:fault-1", "status": "open", "last_seen_ms": 1_796_897_160_000u64}),
        ),
    );
    store.records.lock().unwrap().insert(
        ("watchdog.meta.v1".into(), format!("{owner}:last_review")),
        (
            1,
            json!({"owner": owner, "reviewed_at_ms": 1_796_897_200_000u64}),
        ),
    );
    let _ = sweep_due_router_scheduler_tasks_at_settled(
        &routes,
        owner,
        port.clone(),
        "2026-12-10T10:08:00",
        1_796_897_280_000,
    )
    .await
    .unwrap();
    let wd_wakes_after_watermark = port
        .wakes
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, conv, _)| conv == "coordinator-watchdog")
        .count();
    assert_eq!(
        wd_wakes_after_watermark, wd_wakes_before_active,
        "watchdog periodic review must skip when no signal is newer than the last review watermark"
    );

    // A newer fault signal occurrence (`last_seen_ms > reviewed_at_ms`) must
    // immediately re-enable the next Watchdog wake.
    store.records.lock().unwrap().insert(
        ("watchdog.signals.v1".into(), "sig:fault-2".into()),
        (
            1,
            json!({"id": "sig:fault-2", "status": "open", "last_seen_ms": 1_796_897_300_000u64}),
        ),
    );
    let _ = sweep_due_router_scheduler_tasks_at_settled(
        &routes,
        owner,
        port.clone(),
        "2026-12-10T10:09:00",
        1_796_897_340_000,
    )
    .await
    .unwrap();
    let wd_wakes_after_new_signal = port
        .wakes
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, conv, _)| conv == "coordinator-watchdog")
        .count();
    assert_eq!(
        wd_wakes_after_new_signal,
        wd_wakes_before_active + 1,
        "watchdog periodic review must wake immediately when a newer signal arrives"
    );

    // Board revival attention test: clear all fault signals and verify that
    // (1) terminal limits + genuinely live open owner decisions do NOT wake Watchdog,
    // (2) dangling_decision + orphaned pending active_dispatch + actionable
    //     needs_external_resource DO wake Watchdog even with 0 fault signals,
    // (3) a currently busy coordinator is skipped cleanly.
    {
        let mut recs = store.records.lock().unwrap();
        recs.retain(|(ns, _), _| ns != "watchdog.signals.v1" && ns != "router.watchdog.open.v1");
        let proj_clean = "/tmp/wd_board_clean";
        let clean_bkey = format!(
            "{owner}:{}",
            crate::routes::sha256_hex(proj_clean.as_bytes())
        );
        recs.insert(
            ("project.coordination.binding.v1".into(), clean_bkey),
            (
                1,
                json!({
                    "user_id": owner,
                    "projectPath": proj_clean,
                    "conversationId": "coord-clean",
                    "availability": "available"
                }),
            ),
        );
        recs.insert(
            (
                crate::routes::router::QUESTIONS_NAMESPACE.into(),
                format!("{owner}:q-live-1"),
            ),
            (
                1,
                json!({
                    "owner": owner,
                    "coordinatorId": "coord-clean",
                    "guidanceId": "q-live-1",
                    "status": "open",
                    "question": "Approve rollout?"
                }),
            ),
        );
        let clean_pkey =
            tofu_turn_lifecycle::task_history::progress_head_key(owner as u64, proj_clean);
        recs.insert(
            ("project.coordinator.progress.v1".into(), clean_pkey),
            (
                1,
                json!({
                    "board": {
                        "revision": 1,
                        "updatedAt": 1_796_897_300_000i64,
                        "summary": "Waiting on live question and terminal limit",
                        "tasks": [
                            {
                                "title": "Await owner reply",
                                "status": "pending",
                                "blocker": { "kind": "needs_owner_decision", "questionId": "q-live-1", "question": "Approve rollout?" }
                            },
                            {
                                "title": "Unsupported cluster tier",
                                "status": "pending",
                                "blocker": { "kind": "needs_external_resource", "resource": "H200", "check": "nvidia-smi", "unavailable": true, "limit": "Hardware not provisioned" }
                            },
                            {
                                "title": "Owner chooses arming flag",
                                "status": "pending",
                                "blocker": { "kind": "needs_external_resource", "resource": "Owner 选择 arming 旗标", "check": "owner 在本对话的答复", "ownerAction": "在本对话回答：选 `--pad fixed` 还是 `--pad-width N`" }
                            }
                        ]
                    }
                }),
            ),
        );
    }
    let wd_wakes_before_clean_board = port
        .wakes
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, conv, _)| conv == "coordinator-watchdog")
        .count();
    let _ = sweep_due_router_scheduler_tasks_at_settled(
        &routes,
        owner,
        port.clone(),
        "2026-12-10T10:10:00",
        1_796_897_400_000,
    )
    .await
    .unwrap();
    let wd_wakes_after_clean_board = port
        .wakes
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, conv, _)| conv == "coordinator-watchdog")
        .count();
    assert_eq!(
        wd_wakes_after_clean_board, wd_wakes_before_clean_board,
        "live owner decisions, terminal limits, and owner-reply waits mislabeled as external resources must NOT wake Watchdog"
    );

    // Seed an idle project with dangling_decision + orphaned pending dispatch + actionable external wait.
    {
        let mut recs = store.records.lock().unwrap();
        let proj_stalled = "/tmp/wd_board_stalled";
        let stalled_bkey = format!(
            "{owner}:{}",
            crate::routes::sha256_hex(proj_stalled.as_bytes())
        );
        recs.insert(
            ("project.coordination.binding.v1".into(), stalled_bkey),
            (
                1,
                json!({
                    "user_id": owner,
                    "projectPath": proj_stalled,
                    "conversationId": "coord-stalled",
                    "availability": "available"
                }),
            ),
        );
        let stalled_pkey =
            tofu_turn_lifecycle::task_history::progress_head_key(owner as u64, proj_stalled);
        recs.insert(
            ("project.coordinator.progress.v1".into(), stalled_pkey),
            (
                1,
                json!({
                    "board": {
                        "revision": 2,
                        "updatedAt": 1_796_897_350_000i64,
                        "summary": "Three stranded pending rows",
                        "tasks": [
                            {
                                "title": "Dangling decision row",
                                "status": "pending",
                                "blocker": { "kind": "needs_owner_decision", "questionId": "fabricated-qid", "question": "Pick option" }
                            },
                            {
                                "title": "Orphaned pending dispatch",
                                "status": "pending",
                                "blocker": { "kind": "active_dispatch", "assignmentId": "asgn-dead-99" }
                            },
                            {
                                "title": "Wait for GPU slot",
                                "status": "pending",
                                "blocker": { "kind": "needs_external_resource", "resource": "GPU 0", "check": "nvidia-smi free > 40GB" }
                            },
                            {
                                "title": "Owner chooses arming flag",
                                "status": "pending",
                                "blocker": { "kind": "needs_external_resource", "resource": "Owner 选择 arming 旗标", "check": "owner 在本对话的答复", "ownerAction": "在本对话回答：选 `--pad fixed` 还是 `--pad-width N`" }
                            }
                        ]
                    }
                }),
            ),
        );
    }
    let _ = sweep_due_router_scheduler_tasks_at_settled(
        &routes,
        owner,
        port.clone(),
        "2026-12-10T10:11:00",
        1_796_897_460_000,
    )
    .await
    .unwrap();
    {
        let wakes = port.wakes.lock().unwrap();
        let wd_wakes: Vec<_> = wakes
            .iter()
            .filter(|(_, conv, _)| conv == "coordinator-watchdog")
            .collect();
        assert_eq!(
            wd_wakes.len(),
            wd_wakes_before_clean_board + 1,
            "watchdog periodic review must wake for dangling_decision / orphaned_dispatch / recheckable_external_wait even with 0 fault signals"
        );
        let brief = &wd_wakes.last().unwrap().2;
        assert!(brief.contains("/tmp/wd_board_stalled"), "brief: {brief}");
        assert!(brief.contains("1 dangling_decision"), "brief: {brief}");
        assert!(brief.contains("1 orphaned_dispatch"), "brief: {brief}");
        assert!(
            brief.contains("1 recheckable_external_wait"),
            "brief: {brief}"
        );
    }

    // If `coord-stalled` is currently busy, Watchdog must NOT wake for it.
    store.active_jobs.lock().unwrap().push(json!({
        "taskId": "conversation-attempt:stalled-busy-1",
        "taskKind": "conversation-attempt",
        "status": "running",
        "payload": {"conversationId": "coord-stalled"},
    }));
    let _ = sweep_due_router_scheduler_tasks_at_settled(
        &routes,
        owner,
        port.clone(),
        "2026-12-10T10:12:00",
        1_796_897_520_000,
    )
    .await
    .unwrap();
    let wd_wakes_while_lead_busy = port
        .wakes
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, conv, _)| conv == "coordinator-watchdog")
        .count();
    assert_eq!(
        wd_wakes_while_lead_busy,
        wd_wakes_before_clean_board + 1,
        "busy coordinator must not trigger Watchdog board-revival wake"
    );

    let _ = std::fs::remove_dir_all(data_dir);
}

fn is_lower_hex_of_len(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[test]
fn scheduled_task_command_id_is_content_addressed_and_bounded() {
    let now_iso = "2026-12-17T10:05:00";
    let mut p1 = Map::new();
    p1.insert("namespace".into(), json!("router.proactive.held.v1"));
    p1.insert("key".into(), json!("7:held-1"));
    p1.insert("user_id".into(), json!(7));
    p1.insert(
        "value".into(),
        json!({
            "released": true,
            "releasedAt": now_iso,
            "meta": {"b": 2, "a": [{"d": 4, "c": 3}]},
        }),
    );

    let mut p2 = Map::new();
    p2.insert(
        "value".into(),
        json!({
            "meta": {"a": [{"c": 3, "d": 4}], "b": 2},
            "releasedAt": now_iso,
            "released": true,
        }),
    );
    p2.insert("user_id".into(), json!(7));
    p2.insert("key".into(), json!("7:held-1"));
    p2.insert("namespace".into(), json!("router.proactive.held.v1"));

    for (op, kind, scope) in [
        ("record.put", "proactive.digest", "7"),
        ("record.put", "proactive.quiet-release.mark", "7:held-1"),
        ("record.put", "proactive.quiet-release", "7"),
        ("record.put", "provider.probe.daily", "7"),
        ("record.put", "daily.optimizer", "7"),
        (
            "scheduler.task.update",
            "scheduler.disable-invalid-once",
            "task-1",
        ),
        ("scheduler.task.record_result", "scheduler.result", "task-1"),
        ("scheduler.task.update", "scheduler.exec-meta", "task-1"),
    ] {
        let (ret1, id1) = scheduled_task_command_id(op, 7, kind, scope, now_iso, p1.clone());
        let (_, id2) = scheduled_task_command_id(op, 7, kind, scope, now_iso, p2.clone());
        assert_eq!(ret1, p1);
        assert_eq!(
            id1, id2,
            "{kind}: key insertion order must not change cmd_id"
        );
        let expected_prefix = format!("{kind}:{scope}:{now_iso}:");
        let suffix = id1
            .strip_prefix(&expected_prefix)
            .unwrap_or_else(|| panic!("{kind}: expected prefix {expected_prefix}, got {id1}"));
        assert!(
            is_lower_hex_of_len(suffix, 16),
            "{kind}: expected 16-hex suffix, got {suffix}"
        );

        let mut p_changed = p1.clone();
        p_changed.insert(
            "value".into(),
            json!({"released": true, "releasedAt": now_iso, "summary": "updated"}),
        );
        let (_, id_changed) = scheduled_task_command_id(op, 7, kind, scope, now_iso, p_changed);
        assert_ne!(
            id1, id_changed,
            "{kind}: same-second distinct payload must differ"
        );

        let mut p_meta = p1.clone();
        p_meta.insert("expected_version".into(), json!(2));
        let (_, id_meta) = scheduled_task_command_id(op, 7, kind, scope, now_iso, p_meta);
        assert_ne!(
            id1, id_meta,
            "{kind}: differing expected_version must differ"
        );

        let (_, id_owner) = scheduled_task_command_id(op, 8, kind, scope, now_iso, p1.clone());
        assert_ne!(id1, id_owner, "{kind}: differing owner_user_id must differ");

        let (_, id_other_op) =
            scheduled_task_command_id("other.op", 7, kind, scope, now_iso, p1.clone());
        assert_ne!(id1, id_other_op, "{kind}: differing operation must differ");

        let (_, id_other_ts) =
            scheduled_task_command_id(op, 7, kind, scope, "2026-12-17T10:05:01", p1.clone());
        assert_ne!(id1, id_other_ts, "{kind}: differing timestamp must differ");

        for bad_scope in [
            "k".repeat(250),
            "记".repeat(100),
            "bad\0key".to_owned(),
            "bad\nkey".to_owned(),
        ] {
            let (_, fb1) = scheduled_task_command_id(op, 7, kind, &bad_scope, now_iso, p1.clone());
            let (_, fb2) = scheduled_task_command_id(op, 7, kind, &bad_scope, now_iso, p1.clone());
            let mut p_diff = p1.clone();
            p_diff.insert("tenant_id".into(), json!(3));
            let (_, fb_diff) = scheduled_task_command_id(op, 7, kind, &bad_scope, now_iso, p_diff);
            let (_, fb_owner) =
                scheduled_task_command_id(op, 8, kind, &bad_scope, now_iso, p1.clone());
            assert_eq!(fb1, fb2);
            assert_ne!(fb1, fb_diff);
            assert_ne!(fb1, fb_owner);
            assert!(fb1.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
            assert!(fb1.chars().count() <= MAX_RECEIPT_COMMAND_ID_BYTES);
            assert!(!fb1.bytes().any(|b| b.is_ascii_control()));
            let fb_suffix = fb1
                .strip_prefix(&format!("{kind}:7:"))
                .unwrap_or_else(|| panic!("{kind}: bad fallback {fb1}"));
            assert!(is_lower_hex_of_len(fb_suffix, 64));
        }

        let (_, fb_ts) =
            scheduled_task_command_id(op, i64::MIN, kind, scope, &"t".repeat(250), p1.clone());
        assert!(fb_ts.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
        assert!(!fb_ts.bytes().any(|b| b.is_ascii_control()));
        let (_, fb_ts_nul) =
            scheduled_task_command_id(op, 7, kind, scope, "2026-12-17\0T10:05:00", p1.clone());
        assert!(fb_ts_nul.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
        assert!(!fb_ts_nul.bytes().any(|b| b.is_ascii_control()));
    }
}

#[cfg(unix)]
#[tokio::test]
async fn run_bounded_scheduler_shell_bounds_output_scrubs_env_and_preserves_contract() {
    struct EnvGuard(Vec<(&'static str, Option<std::ffi::OsString>)>);
    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (k, prev) in self.0.drain(..).rev() {
                match prev {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
    }

    let vars = [
        ("TOFU_W25_SCHED_TEST_SECRET", "s1"),
        ("TOFU_W25_SCHED_TEST_TOKEN", "s2"),
        ("TOFU_W25_SCHED_TEST_PASSWORD", "s3"),
        ("TOFU_W25_SCHED_TEST_API_KEY", "s4"),
        ("TOFU_W25_SCHED_TEST_PRIVATE_KEY", "s5"),
        ("TOFU_STORAGE_W25_SCHED_TEST", "s6"),
        ("TOFU_W25_SCHED_TEST_PUBLIC", "visible"),
    ];
    let _guard = EnvGuard(
        vars.iter()
            .map(|&(k, v)| {
                let prev = std::env::var_os(k);
                std::env::set_var(k, v);
                (k, prev)
            })
            .collect(),
    );

    let tmp = tempfile::tempdir().expect("tempdir");
    let canon_cwd = std::fs::canonicalize(tmp.path()).expect("canonical cwd");

    // Normal stdout, empty stdout, combined stdout/stderr, stdin=/dev/null, cwd, exit codes.
    assert_eq!(
        run_bounded_scheduler_shell("printf ' hello world \\n'", tmp.path(), 5).await,
        (true, "hello world".to_owned())
    );
    assert_eq!(
        run_bounded_scheduler_shell("cat", tmp.path(), 5).await,
        (true, "exit 0".to_owned())
    );
    assert_eq!(
        run_bounded_scheduler_shell("printf 'out\\n'; printf 'err\\n' >&2", tmp.path(), 5).await,
        (true, "out\nerr".to_owned())
    );
    assert_eq!(
        run_bounded_scheduler_shell("printf 'boom\\n' >&2; exit 7", tmp.path(), 5).await,
        (false, "exit 7: boom".to_owned())
    );
    assert_eq!(
        run_bounded_scheduler_shell("exit 3", tmp.path(), 5).await,
        (false, "exit 3".to_owned())
    );
    assert_eq!(
        run_bounded_scheduler_shell("pwd -P", tmp.path(), 5).await,
        (true, canon_cwd.display().to_string())
    );

    // Sensitive env vars are scrubbed while non-sensitive ones pass through.
    let (ok, env_out) = run_bounded_scheduler_shell(
        "printf '%s|%s|%s|%s|%s|%s|%s' \"$TOFU_W25_SCHED_TEST_SECRET\" \"$TOFU_W25_SCHED_TEST_TOKEN\" \"$TOFU_W25_SCHED_TEST_PASSWORD\" \"$TOFU_W25_SCHED_TEST_API_KEY\" \"$TOFU_W25_SCHED_TEST_PRIVATE_KEY\" \"$TOFU_STORAGE_W25_SCHED_TEST\" \"$TOFU_W25_SCHED_TEST_PUBLIC\"",
        tmp.path(),
        5,
    )
    .await;
    assert!(ok);
    assert_eq!(env_out, "||||||visible");

    // Runaway stdout (> MAX_NATIVE_JSON_BODY_BYTES) is drained and truncated to 4000 chars.
    let pad_bytes = crate::MAX_NATIVE_JSON_BODY_BYTES + 262_144;
    let (ok, big_out) = run_bounded_scheduler_shell(
        &format!("head -c {pad_bytes} /dev/zero | tr '\\0' 'x'"),
        tmp.path(),
        10,
    )
    .await;
    assert!(ok);
    assert_eq!(big_out, "x".repeat(4000));

    // Bytes past MAX_NATIVE_JSON_BODY_BYTES are never buffered prior to trim/truncation.
    let (ok, ws_out) = run_bounded_scheduler_shell(
        &format!("head -c {pad_bytes} /dev/zero | tr '\\0' ' '; printf 'AFTER_CAP'"),
        tmp.path(),
        10,
    )
    .await;
    assert!(ok);
    assert_eq!(
        ws_out, "exit 0",
        "expected stdout past MAX_NATIVE_JSON_BODY_BYTES to be discarded before trim"
    );

    // Concurrent runaway stderr alongside normal stdout does not deadlock.
    let (ok, mixed_out) = run_bounded_scheduler_shell(
        &format!("head -c {pad_bytes} /dev/zero | tr '\\0' 'e' >&2; printf 'ok\\n'"),
        tmp.path(),
        10,
    )
    .await;
    assert!(ok);
    assert!(mixed_out.starts_with("ok\n"));
    assert_eq!(mixed_out.chars().count(), 4000);

    // Spawn error (missing cwd) retains the `spawn failed:` prefix.
    let missing_cwd = tmp.path().join("no-such-dir");
    let (ok, err_out) = run_bounded_scheduler_shell("echo hi", &missing_cwd, 5).await;
    assert!(!ok);
    assert!(
        err_out.starts_with("spawn failed: "),
        "unexpected spawn error: {err_out}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn run_bounded_scheduler_shell_times_out_and_kills_process_group() {
    fn pid_is_alive(pid: u32) -> bool {
        std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    let pid_file = tmp.path().join("grandchild.pid");
    let cmd = format!(
        "sleep 15 & echo $! > \"{pid}.tmp\" && mv \"{pid}.tmp\" \"{pid}\"; wait",
        pid = pid_file.display()
    );
    let started = tokio::time::Instant::now();
    // timeout_secs=1 clamps to 5s while preserving the caller-visible format string.
    let (ok, msg) = run_bounded_scheduler_shell(&cmd, tmp.path(), 1).await;
    let elapsed = started.elapsed();
    assert!(!ok);
    assert_eq!(msg, "timed out after 1s");
    assert!(
        elapsed >= Duration::from_secs(4) && elapsed < Duration::from_secs(10),
        "expected clamped 5s timeout, got {elapsed:?}"
    );
    let grandchild_pid: u32 = std::fs::read_to_string(&pid_file)
        .expect("grandchild pid recorded")
        .trim()
        .parse()
        .expect("numeric pid");
    let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
    while pid_is_alive(grandchild_pid) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let alive = pid_is_alive(grandchild_pid);
    if alive {
        let _ = std::process::Command::new("kill")
            .args(["-9", &grandchild_pid.to_string()])
            .status();
    }
    assert!(
        !alive,
        "scheduler shell timeout left grandchild pid {grandchild_pid} alive"
    );
}
