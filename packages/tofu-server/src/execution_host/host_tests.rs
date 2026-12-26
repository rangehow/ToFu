use super::*;
use crate::execution_host::engine::{NullEventSink, SessionLauncher};
use crate::execution_host::ops::StartRequest;
use crate::execution_host::task::{SessionReport, TaskStatus};
use crate::execution_host::CancelToken;
use std::sync::Arc;

struct BlockingLauncher {
    entered: Option<Arc<std::sync::Barrier>>,
}

impl BlockingLauncher {
    fn new() -> Self {
        Self { entered: None }
    }

    fn with_barrier(entered: Arc<std::sync::Barrier>) -> Self {
        Self {
            entered: Some(entered),
        }
    }
}

impl SessionLauncher for BlockingLauncher {
    fn launch(
        &self,
        task: &StartRequest,
        _control: Arc<TaskControl>,
        cancel: CancelToken,
        _sink: Arc<dyn EventSink>,
    ) -> Result<SessionReport, HostError> {
        let (tx, rx) = std::sync::mpsc::channel();
        let _guard = cancel.on_cancel(move || {
            let _ = tx.send(());
        });
        if let Some(entered) = &self.entered {
            entered.wait();
        }
        let _ = rx.recv();
        Ok(SessionReport {
            task_id: task.identity.task_id.clone(),
            attempt_id: task.identity.attempt_id.clone(),
            terminal: "aborted",
            terminal_committed: true,
            finish_reason: Some("aborted".to_owned()),
            content: String::new(),
            error_kind: None,
            error_detail: None,
            requests: 0,
            tools: Vec::new(),
            published_events: 0,
        })
    }
}

fn request(conversation_id: &str) -> StartRequest {
    StartRequest {
        identity: crate::execution_host::ops::TaskIdentity {
            owner_user_id: 7,
            task_id: format!("dag-{conversation_id}"),
            conversation_id: conversation_id.to_owned(),
            turn_id: "turn-1".to_owned(),
            attempt_id: "attempt-1".to_owned(),
        },
        model: "worker-model".to_owned(),
        fallback_model: None,
        auto_turn_retry_max: 0,
        messages: vec![crate::execution_host::Message::text(
            crate::execution_host::Role::User,
            "Implement n1",
        )],
        content: String::new(),
        base_revision: 0,
        context: serde_json::json!({}),
    }
}

#[test]
fn rejected_replacement_preserves_terminal_receipt_and_duplicate_start() {
    let host = NativeExecutionHost::new(Arc::new(BlockingLauncher::new()));
    let original = request("conv-replacement");
    let task_id = &original.identity.task_id;
    host.start(original.clone()).unwrap();
    assert!(
        host.abort_conversation(7, "conv-replacement", "user_abort")
            .unwrap()
            .accepted
    );
    let terminal = wait_for_terminal(&host, 7, task_id, Duration::from_secs(5))
        .unwrap()
        .unwrap();

    let mut replacement = original.clone();
    replacement.identity.attempt_id = "attempt-2".into();
    let mut invalid = replacement.clone();
    invalid.model.clear();
    assert!(matches!(
        host.start(invalid),
        Err(HostError::InvalidRequest { field: "model", .. })
    ));
    assert_eq!(
        host.status(7, task_id).unwrap().terminal,
        Some(terminal.clone())
    );

    FAIL_NEXT_WORKER_SPAWN.with(|fail| fail.set(true));
    assert!(matches!(
        host.start(replacement.clone()),
        Err(HostError::ThreadSpawn { .. })
    ));
    let status = host.status(7, task_id).unwrap();
    assert_eq!(status.attempt_id, "attempt-1");
    assert_eq!(status.terminal, Some(terminal));
    assert!(host.start(original.clone()).unwrap().duplicate);

    assert!(!host.start(replacement.clone()).unwrap().duplicate);
    let status = host.status(7, task_id).unwrap();
    assert_eq!(status.attempt_id, "attempt-2");
    assert!(status.terminal.is_none());
    assert!(host.start(replacement).unwrap().duplicate);
}

#[test]
fn abort_conversation_finds_the_task_by_worker_conversation() {
    let entered = Arc::new(std::sync::Barrier::new(2));
    let host = NativeExecutionHost::with_event_sink(
        Arc::new(BlockingLauncher::with_barrier(Arc::clone(&entered))),
        Arc::new(NullEventSink),
    );
    let (settled_tx, settled_rx) = std::sync::mpsc::channel();
    host.observe_settlements(Arc::new(move |task, report| {
        let _ = settled_tx.send((task.identity.task_id.clone(), report.status()));
    }));
    let receipt = host.start(request("conv-worker")).expect("start");
    assert!(!receipt.duplicate);
    entered.wait();

    let aborted = host
        .abort_conversation(7, "conv-worker", "parked for redline")
        .expect("abort by conversation");
    assert!(aborted.accepted);
    assert_eq!(aborted.task_id, "dag-conv-worker");

    // A foreign owner can never address the worker.
    assert!(matches!(
        host.abort_conversation(8, "conv-worker", "not mine"),
        Err(HostError::TaskNotFound { .. })
    ));
    // Unknown conversation is a typed not-found, never a silent Ok.
    assert!(matches!(
        host.abort_conversation(7, "conv-unknown", "missing"),
        Err(HostError::TaskNotFound { .. })
    ));

    // Wait deterministically for the cancelled launcher to settle and move
    // from `active` to `settled`, then verify a second abort is an
    // idempotent no-op that still resolves the same conversation.
    let report = wait_for_terminal(&host, 7, "dag-conv-worker", Duration::from_secs(5))
        .expect("status lookup succeeds")
        .expect("cancelled task reports terminal settlement");
    assert_eq!(report.terminal, "aborted");
    assert_eq!(report.status(), TaskStatus::Aborted);
    assert_eq!(
        settled_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("settlement observer fires"),
        ("dag-conv-worker".to_owned(), TaskStatus::Aborted)
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while host
        .inner
        .settled
        .lock()
        .unwrap()
        .get("dag-conv-worker")
        .is_none()
    {
        assert!(
            std::time::Instant::now() < deadline,
            "settled row was not published after observer returned"
        );
        std::thread::yield_now();
    }
    let settled = host
        .abort_conversation(7, "conv-worker", "again")
        .expect("settled task stays addressable");
    assert!(!settled.accepted);
    assert!(settled.already_cancelled);
    assert_eq!(settled.task_id, "dag-conv-worker");
}

#[test]
fn joining_a_slow_settling_task_does_not_stall_other_conversations() {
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
                content: String::new(),
                error_kind: None,
                error_detail: None,
                requests: 0,
                tools: Vec::new(),
                published_events: 0,
            })
        }
    }

    let observer_entered = Arc::new(std::sync::Barrier::new(2));
    let observer_release = Arc::new(std::sync::Barrier::new(2));
    let host = Arc::new(NativeExecutionHost::with_event_sink(
        Arc::new(InstantLauncher),
        Arc::new(NullEventSink),
    ));
    let entered_clone = Arc::clone(&observer_entered);
    let release_clone = Arc::clone(&observer_release);
    host.observe_settlements(Arc::new(move |task, _report| {
        if task.identity.task_id == "dag-conv-slow" && task.identity.attempt_id == "attempt-1" {
            entered_clone.wait();
            release_clone.wait();
        }
    }));

    host.start(request("conv-slow"))
        .expect("start first attempt");
    // Worker is now terminal in `active` but still blocked inside settlement observer.
    observer_entered.wait();

    let retry_host = Arc::clone(&host);
    let retry_handle = std::thread::spawn(move || {
        let mut next = request("conv-slow");
        next.identity.attempt_id = "attempt-2".to_owned();
        retry_host.start(next)
    });

    // Wait deterministically until the retry thread has taken the stale
    // join handle out of `active` and released the admission lock to block
    // on `join()`.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while host
        .inner
        .active
        .lock()
        .unwrap()
        .get("dag-conv-slow")
        .is_none_or(|entry| entry.join.is_some())
    {
        assert!(
            std::time::Instant::now() < deadline,
            "retry thread did not take the stale join handle"
        );
        std::thread::yield_now();
    }

    // An unrelated conversation must be admitted immediately without waiting
    // for `conv-slow`'s exiting thread.
    let other = host
        .start(request("conv-other"))
        .expect("unrelated conversation starts while stale task joins");
    assert!(other.accepted);
    assert!(!other.duplicate);

    observer_release.wait();
    let retry_receipt = retry_handle
        .join()
        .expect("retry thread exited cleanly")
        .expect("second attempt starts after stale join");
    assert!(retry_receipt.accepted);
    assert!(!retry_receipt.duplicate);
    assert_eq!(retry_receipt.attempt_id, "attempt-2");
}

#[test]
fn prepare_runs_unlocked_and_passes_payload_without_double_setup() {
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    use std::sync::Barrier;

    struct PreparedToken(usize);

    struct BarrierLauncher {
        entered: Arc<Barrier>,
        release: Arc<Barrier>,
        prepare_calls: Arc<AtomicUsize>,
        launch_calls: Arc<AtomicUsize>,
        prepared_hits: Arc<AtomicUsize>,
    }

    impl SessionLauncher for BarrierLauncher {
        fn prepare(
            &self,
            task: &StartRequest,
        ) -> Result<crate::execution_host::engine::PreparedLaunch, HostError> {
            let n = self.prepare_calls.fetch_add(1, AtomicOrdering::SeqCst) + 1;
            if task.identity.conversation_id == "conv-slow-prepare" {
                self.entered.wait();
                self.release.wait();
            }
            Ok(Box::new(PreparedToken(n)))
        }

        fn launch(
            &self,
            _task: &StartRequest,
            _control: Arc<TaskControl>,
            _cancel: CancelToken,
            _sink: Arc<dyn EventSink>,
        ) -> Result<SessionReport, HostError> {
            self.launch_calls.fetch_add(1, AtomicOrdering::SeqCst);
            panic!("launch_prepared must be invoked instead of launch");
        }

        fn launch_prepared(
            &self,
            task: &StartRequest,
            prepared: crate::execution_host::engine::PreparedLaunch,
            _control: Arc<TaskControl>,
            _cancel: CancelToken,
            _sink: Arc<dyn EventSink>,
        ) -> Result<SessionReport, HostError> {
            let token = prepared
                .downcast::<PreparedToken>()
                .expect("prepared payload must reach worker thread");
            assert!(token.0 > 0);
            self.prepared_hits.fetch_add(1, AtomicOrdering::SeqCst);
            Ok(SessionReport {
                task_id: task.identity.task_id.clone(),
                attempt_id: task.identity.attempt_id.clone(),
                terminal: "done",
                terminal_committed: true,
                finish_reason: Some("stop".to_owned()),
                content: String::new(),
                error_kind: None,
                error_detail: None,
                requests: 1,
                tools: Vec::new(),
                published_events: 0,
            })
        }
    }

    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let prepare_calls = Arc::new(AtomicUsize::new(0));
    let launch_calls = Arc::new(AtomicUsize::new(0));
    let prepared_hits = Arc::new(AtomicUsize::new(0));
    let host = Arc::new(NativeExecutionHost::with_event_sink(
        Arc::new(BarrierLauncher {
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
            prepare_calls: Arc::clone(&prepare_calls),
            launch_calls: Arc::clone(&launch_calls),
            prepared_hits: Arc::clone(&prepared_hits),
        }),
        Arc::new(NullEventSink),
    ));

    let slow_host = Arc::clone(&host);
    let slow_thread = std::thread::spawn(move || slow_host.start(request("conv-slow-prepare")));
    entered.wait();

    // While conv-slow-prepare is blocked inside prepare(), another
    // conversation must admit and complete without waiting on any lock.
    let fast = host
        .start(request("conv-fast"))
        .expect("fast start must not block on slow prepare");
    assert!(fast.accepted);
    let fast_report = wait_for_terminal(host.as_ref(), 7, "dag-conv-fast", Duration::from_secs(5))
        .unwrap()
        .expect("fast task settled");
    assert_eq!(fast_report.terminal, "done");

    release.wait();
    let slow = slow_thread.join().unwrap().expect("slow start succeeds");
    assert!(slow.accepted);
    let slow_report = wait_for_terminal(
        host.as_ref(),
        7,
        "dag-conv-slow-prepare",
        Duration::from_secs(5),
    )
    .unwrap()
    .expect("slow task settled");
    assert_eq!(slow_report.terminal, "done");

    assert_eq!(prepare_calls.load(AtomicOrdering::SeqCst), 2);
    assert_eq!(launch_calls.load(AtomicOrdering::SeqCst), 0);
    assert_eq!(prepared_hits.load(AtomicOrdering::SeqCst), 2);
}

#[test]
fn compact_settled_reports_strips_committed_payloads_after_observer() {
    use crate::execution_host::task::ToolCallReport;

    struct HeavyLauncher {
        committed: bool,
    }

    impl SessionLauncher for HeavyLauncher {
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
                terminal_committed: self.committed,
                finish_reason: Some("stop".to_owned()),
                content: "large assistant body".to_owned(),
                error_kind: None,
                error_detail: None,
                requests: 2,
                tools: vec![ToolCallReport {
                    round: 1,
                    call_id: "c1".to_owned(),
                    name: "read_file".to_owned(),
                    effect_state: Some("returned".to_owned()),
                    is_error: false,
                    result_chars: 100,
                    result_preview: "preview".to_owned(),
                }],
                published_events: 5,
            })
        }
    }

    let (observed_tx, observed_rx) = std::sync::mpsc::channel();
    let committed_host = NativeExecutionHost::with_event_sink(
        Arc::new(HeavyLauncher { committed: true }),
        Arc::new(NullEventSink),
    )
    .with_compact_settled_reports(true);
    committed_host.observe_settlements(Arc::new(move |_, report| {
        let _ = observed_tx.send(report.content.clone());
    }));
    committed_host.start(request("conv-compact")).unwrap();
    assert_eq!(
        observed_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("settlement observer receives uncompacted content"),
        "large assistant body"
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while committed_host
        .inner
        .settled
        .lock()
        .unwrap()
        .get("dag-conv-compact")
        .is_none()
    {
        assert!(
            std::time::Instant::now() < deadline,
            "compacted settled report was not published"
        );
        std::thread::yield_now();
    }
    let snap = committed_host.status(7, "dag-conv-compact").unwrap();
    let report = snap.terminal.expect("settled report");
    assert!(report.terminal_committed);
    assert!(report.content.is_empty());
    assert!(report.tools.is_empty());
    assert_eq!(report.requests, 2);
    assert_eq!(report.published_events, 5);

    // Uncommitted reports retain their payload so diagnostics are preserved.
    let uncommitted_host = NativeExecutionHost::with_event_sink(
        Arc::new(HeavyLauncher { committed: false }),
        Arc::new(NullEventSink),
    )
    .with_compact_settled_reports(true);
    uncommitted_host.start(request("conv-uncommitted")).unwrap();
    let report = wait_for_terminal(
        &uncommitted_host,
        7,
        "dag-conv-uncommitted",
        Duration::from_secs(5),
    )
    .unwrap()
    .expect("uncommitted report");
    assert!(!report.terminal_committed);
    assert_eq!(report.content, "large assistant body");
    assert_eq!(report.tools.len(), 1);
}

#[test]
fn owner_snapshot_lists_a_task_once_while_it_settles() {
    let host = NativeExecutionHost::with_event_sink(
        Arc::new(BlockingLauncher::new()),
        Arc::new(NullEventSink),
    );
    let publishing = Arc::new(std::sync::Barrier::new(2));
    let worker = Arc::clone(&publishing);
    host.observe_settlements(Arc::new(move |_, _| {
        worker.wait();
    }));
    host.start(request("handoff")).unwrap();
    host.abort_conversation(7, "handoff", "stop").unwrap();

    // The terminal report precedes the move between the two task tables.
    publishing.wait();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let rows = host.snapshot_owned(7);
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0]["task_id"], "dag-handoff");
        if !rows[0]["finished_at"].is_null() {
            assert_eq!(rows[0]["status"], "aborted");
            break;
        }
        assert!(Instant::now() < deadline, "missing settled receipt");
        std::thread::yield_now();
    }
}

#[test]
fn owner_snapshot_and_secondary_index_stay_isolated_across_owners() {
    let host = NativeExecutionHost::with_event_sink(
        Arc::new(BlockingLauncher::new()),
        Arc::new(NullEventSink),
    );
    let mut r1 = request("conv-a");
    r1.identity.owner_user_id = 7;
    r1.identity.task_id = "task-owner7".into();
    let mut r2 = request("conv-a");
    r2.identity.owner_user_id = 8;
    r2.identity.task_id = "task-owner8".into();

    host.start(r1).unwrap();
    host.start(r2).unwrap();

    let rows7 = host.snapshot_owned(7);
    assert_eq!(rows7.len(), 1);
    assert_eq!(rows7[0]["task_id"], "task-owner7");

    let rows8 = host.snapshot_owned(8);
    assert_eq!(rows8.len(), 1);
    assert_eq!(rows8[0]["task_id"], "task-owner8");

    let aborted = host.abort_conversation(7, "conv-a", "stop").unwrap();
    assert_eq!(aborted.task_id, "task-owner7");
    assert!(aborted.accepted);

    // Owner 8's task on the same conversation id remains running.
    assert_eq!(host.status(8, "task-owner8").unwrap().status, "running");
    let _ = host.shutdown("test_done");
}

#[test]
fn panicking_settlement_observer_never_wedges_task_in_active() {
    struct QuickLauncher;
    impl SessionLauncher for QuickLauncher {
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
                content: "ok".to_owned(),
                error_kind: None,
                error_detail: None,
                requests: 1,
                tools: Vec::new(),
                published_events: 1,
            })
        }
    }

    let host =
        NativeExecutionHost::with_event_sink(Arc::new(QuickLauncher), Arc::new(NullEventSink));
    host.observe_settlements(Arc::new(|_, _| {
        panic!("simulated observer failure");
    }));

    host.start(request("conv-panic-observer")).expect("start");
    let report = wait_for_terminal(&host, 7, "dag-conv-panic-observer", Duration::from_secs(5))
        .expect("wait succeeds")
        .expect("report ready");
    assert_eq!(report.terminal, "done");

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while host
        .inner
        .active
        .lock()
        .unwrap()
        .get("dag-conv-panic-observer")
        .is_some()
    {
        assert!(
            std::time::Instant::now() < deadline,
            "task stayed wedged in active after observer panic"
        );
        std::thread::yield_now();
    }
    assert!(host
        .inner
        .settled
        .lock()
        .unwrap()
        .get("dag-conv-panic-observer")
        .is_some());
}

#[test]
fn settled_retention_evicts_by_capacity_and_ttl() {
    let base = Instant::now();
    let mut table = SettledTable::new(SettledRetentionPolicy {
        ttl_ms: 1_000,
        max_entries: 2,
    });
    let make_row = |task_id: &str, offset_ms: u64| SettledTask {
        owner_user_id: 7,
        conversation_id: "conv-ret".to_owned(),
        attempt_id: "att-1".to_owned(),
        kind: "native-turn".to_owned(),
        meta_extra: Map::new(),
        created_at_ms: offset_ms,
        finished_at_ms: offset_ms,
        finished_at: base + Duration::from_millis(offset_ms),
        status: TaskStatus::Completed,
        report: SessionReport {
            task_id: task_id.to_owned(),
            attempt_id: "att-1".to_owned(),
            terminal: "done",
            terminal_committed: true,
            finish_reason: Some("stop".to_owned()),
            content: String::new(),
            error_kind: None,
            error_detail: None,
            requests: 1,
            tools: Vec::new(),
            published_events: 0,
        },
        last_activity_at_ms: offset_ms,
        retention_gen: 0,
    };

    table.insert(
        "t-1".into(),
        make_row("t-1", 100),
        base + Duration::from_millis(100),
    );
    table.insert(
        "t-2".into(),
        make_row("t-2", 200),
        base + Duration::from_millis(200),
    );
    table.insert(
        "t-3".into(),
        make_row("t-3", 300),
        base + Duration::from_millis(300),
    );

    // Capacity cap evicts oldest (t-1) while retaining t-2 and t-3.
    assert!(table.get("t-1").is_none());
    assert!(table.get("t-2").is_some());
    assert!(table.get("t-3").is_some());

    // TTL eviction drops t-2 at now=+1200ms (age 1000 >= 1000) while keeping t-3 (age 900).
    table.evict_expired(base + Duration::from_millis(1_200));
    assert!(table.get("t-2").is_none());
    assert!(table.get("t-3").is_some());

    // At now=+1300ms, t-3 expires as well.
    table.evict_expired(base + Duration::from_millis(1_300));
    assert!(table.get("t-3").is_none());
    assert_eq!(table.owner_task_ids(7).count(), 0);
}

#[test]
fn with_storage_readiness_fence_preserves_attached_registries_and_shutdown_drains_fence() {
    use crate::execution_host::storage_fence::StorageReadinessState;

    let commands = ActiveTurnRegistry::new();
    let human_gates = PendingHumanGateRegistry::new();
    let fence = StorageReadinessFence::shared();
    let host = NativeExecutionHost::with_event_sink(
        Arc::new(BlockingLauncher::new()),
        Arc::new(NullEventSink),
    )
    .with_command_registry(Arc::clone(&commands))
    .with_human_gates(Arc::clone(&human_gates));
    host.observe_settlements(Arc::new(|_, _| {}));

    let host = host.with_storage_readiness_fence(Arc::clone(&fence));
    assert!(host.inner.settlement.get().is_some());
    assert!(host.inner.commands.get().is_some());
    assert!(host.inner.human_gates.get().is_some());

    assert!(!matches!(
        fence.state(),
        StorageReadinessState::Draining { .. }
    ));
    let _ = host.shutdown("test_shutdown");
    assert!(matches!(
        fence.state(),
        StorageReadinessState::Draining { .. }
    ));
}

#[test]
fn abort_conversation_cancels_all_non_terminal_tasks_on_conversation() {
    let entered = Arc::new(std::sync::Barrier::new(3));
    let host = NativeExecutionHost::with_event_sink(
        Arc::new(BlockingLauncher::with_barrier(Arc::clone(&entered))),
        Arc::new(NullEventSink),
    );

    let mut r1 = request("conv-multi");
    r1.identity.task_id = "task-a".into();
    let mut r2 = request("conv-multi");
    r2.identity.task_id = "task-b".into();
    host.start(r1).expect("start task-a");
    host.start(r2).expect("start task-b");
    entered.wait();

    let receipt = host
        .abort_conversation(7, "conv-multi", "stop_all")
        .expect("abort all tasks on conversation");
    assert!(receipt.accepted);

    // Both tasks must settle as aborted, not only the first lexicographic ID.
    let rep_a = wait_for_terminal(&host, 7, "task-a", Duration::from_secs(5))
        .expect("wait task-a")
        .expect("task-a settled");
    let rep_b = wait_for_terminal(&host, 7, "task-b", Duration::from_secs(5))
        .expect("wait task-b")
        .expect("task-b settled");
    assert_eq!(rep_a.status(), TaskStatus::Aborted);
    assert_eq!(rep_b.status(), TaskStatus::Aborted);
}

#[test]
fn shutdown_until_detaches_wedged_worker_and_joins_cooperative_worker() {
    use std::sync::{mpsc, Barrier};

    struct MixedLauncher {
        both_entered: Arc<Barrier>,
        coop_exited: Arc<AtomicBool>,
        wedged_release_rx: Mutex<Option<mpsc::Receiver<()>>>,
        wedged_exited: Arc<AtomicBool>,
    }

    impl SessionLauncher for MixedLauncher {
        fn launch(
            &self,
            task: &StartRequest,
            _control: Arc<TaskControl>,
            cancel: CancelToken,
            _sink: Arc<dyn EventSink>,
        ) -> Result<SessionReport, HostError> {
            if task.identity.task_id == "task-coop" {
                let (tx, rx) = mpsc::channel();
                let _guard = cancel.on_cancel(move || {
                    let _ = tx.send(());
                });
                self.both_entered.wait();
                let _ = rx.recv();
                self.coop_exited.store(true, Ordering::SeqCst);
            } else {
                let release_rx = self.wedged_release_rx.lock().unwrap().take().unwrap();
                self.both_entered.wait();
                // Deliberately ignore `cancel` until the test releases us.
                let _ = release_rx.recv();
                self.wedged_exited.store(true, Ordering::SeqCst);
            }
            Ok(SessionReport {
                task_id: task.identity.task_id.clone(),
                attempt_id: task.identity.attempt_id.clone(),
                terminal: "aborted",
                terminal_committed: true,
                finish_reason: Some("aborted".to_owned()),
                content: String::new(),
                error_kind: None,
                error_detail: None,
                requests: 0,
                tools: Vec::new(),
                published_events: 0,
            })
        }
    }

    struct ReleaseOnDrop(Option<mpsc::Sender<()>>);
    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            if let Some(tx) = self.0.take() {
                let _ = tx.send(());
            }
        }
    }

    let both_entered = Arc::new(Barrier::new(3));
    let coop_exited = Arc::new(AtomicBool::new(false));
    let wedged_exited = Arc::new(AtomicBool::new(false));
    let (release_tx, release_rx) = mpsc::channel();
    let _release_guard = ReleaseOnDrop(Some(release_tx));

    let host = Arc::new(NativeExecutionHost::with_event_sink(
        Arc::new(MixedLauncher {
            both_entered: Arc::clone(&both_entered),
            coop_exited: Arc::clone(&coop_exited),
            wedged_release_rx: Mutex::new(Some(release_rx)),
            wedged_exited: Arc::clone(&wedged_exited),
        }),
        Arc::new(NullEventSink),
    ));

    let mut coop = request("conv-coop");
    coop.identity.task_id = "task-coop".into();
    let mut wedged = request("conv-wedged");
    wedged.identity.task_id = "task-wedged".into();
    wedged.identity.attempt_id = "attempt-wedged".into();
    host.start(coop).expect("start coop");
    host.start(wedged).expect("start wedged");
    both_entered.wait();

    let (done_tx, done_rx) = mpsc::channel::<ShutdownSummary>();
    let shutdown_host = Arc::clone(&host);
    let started = Instant::now();
    let deadline = started + Duration::from_millis(80);
    let waiter = std::thread::spawn(move || {
        let summary = shutdown_host.shutdown_until("test_shutdown", deadline);
        let _ = done_tx.send(summary);
    });

    let summary = match done_rx.recv_timeout(Duration::from_millis(300)) {
        Ok(summary) => summary,
        Err(_) => {
            drop(_release_guard);
            let _ = waiter.join();
            panic!("shutdown_until hung past deadline with a wedged worker");
        }
    };
    let elapsed = started.elapsed();
    waiter.join().expect("shutdown caller exited");

    assert!(
        elapsed < Duration::from_millis(300),
        "shutdown_until took too long: {elapsed:?}"
    );
    assert!(
        coop_exited.load(Ordering::SeqCst),
        "cooperative worker must be joined before shutdown_until returns"
    );
    assert!(
        !wedged_exited.load(Ordering::SeqCst),
        "wedged worker must still be running when detached at deadline"
    );
    assert_eq!(summary.active, 2);
    assert_eq!(summary.joined, 1);
    assert_eq!(summary.detached, 1);
    assert!(
        summary
            .detached_threads
            .iter()
            .any(|entry| entry.contains("task-wedged") && entry.contains("attempt-wedged")),
        "detached thread detail missing identity: {:?}",
        summary.detached_threads
    );

    // Dropping the host after `shutdown_until` must not block waiting on the detached worker.
    let drop_started = Instant::now();
    drop(host);
    assert!(
        drop_started.elapsed() < Duration::from_millis(200),
        "Drop blocked after shutdown_until already drained"
    );
}

#[test]
fn shutdown_until_returns_promptly_when_all_workers_cooperate() {
    let entered = Arc::new(std::sync::Barrier::new(2));
    let host = NativeExecutionHost::with_event_sink(
        Arc::new(BlockingLauncher::with_barrier(Arc::clone(&entered))),
        Arc::new(NullEventSink),
    );
    host.start(request("conv-fast-stop")).expect("start");
    entered.wait();

    let started = Instant::now();
    let summary = host.shutdown_until("test_shutdown", started + Duration::from_secs(5));
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "cooperative shutdown waited unnecessarily: {:?}",
        started.elapsed()
    );
    assert_eq!(summary.active, 1);
    assert_eq!(summary.joined, 1);
    assert_eq!(summary.detached, 0);
    assert!(summary.detached_threads.is_empty());
}
