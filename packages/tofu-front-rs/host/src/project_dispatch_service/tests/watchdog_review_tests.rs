//! Watchdog review digest gating, severity, and owner notice tests.

use super::*;

#[test]
fn watchdog_review_state_digest_is_deterministic_and_tracks_change() {
    let a = attention_item("/a", "coord-a", 0, 0, 0, 1, 1);
    let b = attention_item("/b", "coord-b", 0, 1, 0, 0, 3);
    let attention = BoardRevivalAttention {
        projects: vec![a, b],
    };
    let reordered_attention = BoardRevivalAttention {
        projects: attention.projects.iter().rev().cloned().collect(),
    };
    let signals = OpenWatchdogSignals {
        total: 2,
        newest_seen_ms: 2_000,
        entries: vec![("sig:z".into(), 2_000), ("sig:a".into(), 1_000)],
    };
    let reordered_signals = OpenWatchdogSignals {
        total: 2,
        newest_seen_ms: 2_000,
        entries: vec![("sig:a".into(), 1_000), ("sig:z".into(), 2_000)],
    };
    let digest = watchdog_review_state_digest(&attention, &signals);
    assert_eq!(digest.len(), 64);
    assert_eq!(
        digest,
        watchdog_review_state_digest(&reordered_attention, &reordered_signals),
        "digest must be order-independent over projects and signals"
    );
    let mut revised = attention.clone();
    revised.projects[0].board_revision = 2;
    assert_ne!(
        digest,
        watchdog_review_state_digest(&revised, &signals),
        "board revision change must move the fingerprint"
    );
    let mut recheckable_changed = attention.clone();
    recheckable_changed.projects[0].recheckable_external_wait = 2;
    assert_ne!(
        digest,
        watchdog_review_state_digest(&recheckable_changed, &signals),
        "recheckable wait count change must move the fingerprint"
    );
    let mut actionable_changed = attention.clone();
    actionable_changed.projects[1].ready_to_dispatch = 1;
    assert_ne!(
        digest,
        watchdog_review_state_digest(&actionable_changed, &signals),
        "actionable count change must move the fingerprint"
    );
    let seen_changed = OpenWatchdogSignals {
        total: 2,
        newest_seen_ms: 3_000,
        entries: vec![("sig:z".into(), 3_000), ("sig:a".into(), 1_000)],
    };
    assert_ne!(
        digest,
        watchdog_review_state_digest(&attention, &seen_changed),
        "signal occurrence timestamp change must move the fingerprint"
    );
    let extra_signal = OpenWatchdogSignals {
        total: 3,
        newest_seen_ms: 2_000,
        entries: vec![
            ("sig:a".into(), 1_000),
            ("sig:new".into(), 500),
            ("sig:z".into(), 2_000),
        ],
    };
    assert_ne!(
        digest,
        watchdog_review_state_digest(&attention, &extra_signal),
        "added pending signal must move the fingerprint"
    );
}

#[tokio::test]
async fn watchdog_periodic_review_gates_unchanged_non_actionable_and_wakes_on_change() {
    let store = Arc::new(InMemoryDispatchStore::new());
    let tmp = tempfile::tempdir().expect("tempdir");
    let data_dir = tmp.path().to_path_buf();
    let logs_dir = data_dir.join("logs");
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
    let project = "/tmp/wd_fingerprint_recheckable";
    let project_binding_key = format!("{owner}:{}", crate::routes::sha256_hex(project.as_bytes()));
    let progress_key = tofu_turn_lifecycle::task_history::progress_head_key(owner as u64, project);
    let recheckable_board = |revision: u64| {
        json!({
            "taskKeys": ["k1"],
            "board": {
                "revision": revision,
                "updatedAt": 1_796_897_350_000i64,
                "summary": "Idle external wait",
                "tasks": [{
                    "title": "Wait for GPU slot",
                    "status": "pending",
                    "blocker": {
                        "kind": "needs_external_resource",
                        "resource": "GPU 0",
                        "check": "nvidia-smi free > 40GB"
                    }
                }]
            }
        })
    };
    {
        let mut recs = store.records.lock().unwrap();
        recs.insert(
            (
                "project.coordination.binding.v1".into(),
                format!("{owner}:{router_digest}"),
            ),
            (
                1,
                json!({
                    "conversationId": "coordinator-global",
                    "projectPath": router_home.to_string_lossy()
                }),
            ),
        );
        recs.insert(
            (
                "project.coordination.binding.v1".into(),
                format!("{owner}:{wd_digest}"),
            ),
            (
                1,
                json!({
                    "conversationId": "coordinator-watchdog",
                    "projectPath": watchdog_home.to_string_lossy()
                }),
            ),
        );
        recs.insert(
            (
                "project.coordination.binding.v1".into(),
                project_binding_key,
            ),
            (
                1,
                json!({
                    "user_id": owner,
                    "projectPath": project,
                    "conversationId": "coord-recheckable",
                    "availability": "available"
                }),
            ),
        );
        recs.insert(
            (
                "project.coordinator.progress.v1".into(),
                progress_key.clone(),
            ),
            (1, recheckable_board(1)),
        );
    }
    *store.tasks.lock().unwrap() = vec![json!({
        "id": "system-9-router-watchdog-review",
        "user_id": owner,
        "system_key": "router-watchdog-review",
        "name": "Watchdog review",
        "schedule": "* * * * *",
        "task_type": "router_watchdog_review",
        "command": "Periodic Router Watchdog review",
        "enabled": true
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
    let wd_wakes = || {
        port.wakes
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, conv, _)| conv == "coordinator-watchdog")
            .count()
    };
    let stored_fingerprint = || {
        store
            .records
            .lock()
            .unwrap()
            .get(&("watchdog.meta.v1".into(), format!("{owner}:review_state")))
            .and_then(|(_, value)| value["fingerprint"].as_str().map(str::to_owned))
    };

    // First sight of an idle recheckable board wakes Watchdog and stores its fingerprint.
    let _ = sweep_due_router_scheduler_tasks_at_settled(
        &routes,
        owner,
        port.clone(),
        "2026-12-10T10:11:00",
        1_796_897_460_000,
    )
    .await
    .unwrap();
    assert_eq!(wd_wakes(), 1);
    let digest_v1 = stored_fingerprint().expect("stored fingerprint after wake");
    assert_eq!(digest_v1.len(), 64);
    let records = read_dispatch_lead_audit_records(&logs_dir);
    let reviews: Vec<_> = records
        .iter()
        .filter(|r| r["kind"] == "watchdog.review")
        .collect();
    assert_eq!(reviews.len(), 1);
    assert_eq!(reviews[0]["stateDigest"], json!(digest_v1));
    assert_eq!(reviews[0]["boardRevision"], json!(1));
    let sched = records
        .iter()
        .rev()
        .find(|r| r["kind"] == "scheduler.task")
        .unwrap();
    assert_eq!(sched["outcome"], json!("executed"));
    assert_eq!(sched["stateDigest"], json!(digest_v1));

    // Unchanged non-actionable (recheckable only) state: lightweight no-op, no wake, no board spam.
    let _ = sweep_due_router_scheduler_tasks_at_settled(
        &routes,
        owner,
        port.clone(),
        "2026-12-10T10:12:00",
        1_796_897_520_000,
    )
    .await
    .unwrap();
    assert_eq!(wd_wakes(), 1);
    let records = read_dispatch_lead_audit_records(&logs_dir);
    assert_eq!(
        records
            .iter()
            .filter(|r| r["kind"] == "watchdog.review")
            .count(),
        1,
        "unchanged state must not repeat per-board watchdog.review records"
    );
    let sched = records
        .iter()
        .rev()
        .find(|r| r["kind"] == "scheduler.task")
        .unwrap();
    assert_eq!(sched["outcome"], json!("skipped"));
    assert_eq!(sched["reasonCode"], json!("watchdog_state_unchanged"));
    assert_eq!(sched["stateDigest"], json!(digest_v1));
    assert_eq!(stored_fingerprint().as_deref(), Some(digest_v1.as_str()));

    // A real board change (revision bump) wakes immediately with a new digest.
    store.records.lock().unwrap().insert(
        (
            "project.coordinator.progress.v1".into(),
            progress_key.clone(),
        ),
        (2, recheckable_board(2)),
    );
    let _ = sweep_due_router_scheduler_tasks_at_settled(
        &routes,
        owner,
        port.clone(),
        "2026-12-10T10:13:00",
        1_796_897_580_000,
    )
    .await
    .unwrap();
    assert_eq!(wd_wakes(), 2);
    let digest_v2 = stored_fingerprint().expect("stored fingerprint after revision change");
    assert_ne!(digest_v2, digest_v1);
    let records = read_dispatch_lead_audit_records(&logs_dir);
    let reviews: Vec<_> = records
        .iter()
        .filter(|r| r["kind"] == "watchdog.review")
        .collect();
    assert_eq!(reviews.len(), 2);
    assert_eq!(reviews[1]["stateDigest"], json!(digest_v2));
    assert_eq!(reviews[1]["boardRevision"], json!(2));

    // Same state again: lightweight unchanged skip.
    let _ = sweep_due_router_scheduler_tasks_at_settled(
        &routes,
        owner,
        port.clone(),
        "2026-12-10T10:14:00",
        1_796_897_640_000,
    )
    .await
    .unwrap();
    assert_eq!(wd_wakes(), 2);
    let records = read_dispatch_lead_audit_records(&logs_dir);
    let sched = records
        .iter()
        .rev()
        .find(|r| r["kind"] == "scheduler.task")
        .unwrap();
    assert_eq!(sched["reasonCode"], json!("watchdog_state_unchanged"));
    assert_eq!(sched["stateDigest"], json!(digest_v2));

    // A pending fault signal change alone wakes immediately.
    store.records.lock().unwrap().insert(
        ("watchdog.signals.v1".into(), "sig:gpu".into()),
        (
            1,
            json!({
                "id": "sig:gpu",
                "status": "open",
                "last_seen_ms": 1_796_897_600_000u64
            }),
        ),
    );
    let _ = sweep_due_router_scheduler_tasks_at_settled(
        &routes,
        owner,
        port.clone(),
        "2026-12-10T10:15:00",
        1_796_897_700_000,
    )
    .await
    .unwrap();
    assert_eq!(wd_wakes(), 3);
    let digest_v3 = stored_fingerprint().expect("stored fingerprint after signal change");
    assert_ne!(digest_v3, digest_v2);
    let records = read_dispatch_lead_audit_records(&logs_dir);
    let reviews: Vec<_> = records
        .iter()
        .filter(|r| r["kind"] == "watchdog.review")
        .collect();
    assert_eq!(reviews.len(), 3);
    assert_eq!(reviews[2]["openSignals"], json!(1));
    assert_eq!(reviews[2]["stateDigest"], json!(digest_v3));

    // Any actionable board state (dangling decision) wakes immediately even when unchanged.
    store
        .records
        .lock()
        .unwrap()
        .remove(&("watchdog.signals.v1".into(), "sig:gpu".into()));
    let actionable_board = json!({
        "taskKeys": ["k1"],
        "board": {
            "revision": 3,
            "updatedAt": 1_796_897_720_000i64,
            "summary": "Dangling decision",
            "tasks": [{
                "title": "Dangling decision row",
                "status": "pending",
                "blocker": {
                    "kind": "needs_owner_decision",
                    "questionId": "fabricated-qid",
                    "question": "Pick option"
                }
            }]
        }
    });
    store.records.lock().unwrap().insert(
        (
            "project.coordinator.progress.v1".into(),
            progress_key.clone(),
        ),
        (3, actionable_board),
    );
    let _ = sweep_due_router_scheduler_tasks_at_settled(
        &routes,
        owner,
        port.clone(),
        "2026-12-10T10:16:00",
        1_796_897_760_000,
    )
    .await
    .unwrap();
    assert_eq!(wd_wakes(), 4);
    let digest_v4 = stored_fingerprint().expect("stored fingerprint after actionable change");
    assert_ne!(digest_v4, digest_v3);
    let _ = sweep_due_router_scheduler_tasks_at_settled(
        &routes,
        owner,
        port.clone(),
        "2026-12-10T10:17:00",
        1_796_897_820_000,
    )
    .await
    .unwrap();
    assert_eq!(
        wd_wakes(),
        4,
        "unchanged actionable board state must not wake Watchdog again"
    );
    let records = read_dispatch_lead_audit_records(&logs_dir);
    let sched = records
        .iter()
        .rev()
        .find(|r| r["kind"] == "scheduler.task")
        .unwrap();
    assert_eq!(sched["outcome"], json!("skipped"));
    assert_eq!(sched["reasonCode"], json!("watchdog_state_unchanged"));
    assert_eq!(sched["stateDigest"], json!(digest_v4));
}

#[test]
fn watchdog_action_fields_and_notice_payload_are_deterministic_and_clock_free() {
    let actionable = attention_item("/p/action", "coord-action", 1, 0, 0, 0, 2);
    let recheckable = attention_item("/p/recheck", "coord-recheck", 0, 0, 0, 2, 5);
    let attention = BoardRevivalAttention {
        projects: vec![actionable.clone(), recheckable.clone()],
    };
    let reordered = BoardRevivalAttention {
        projects: vec![recheckable.clone(), actionable.clone()],
    };
    let signals = OpenWatchdogSignals {
        total: 1,
        newest_seen_ms: 1_000,
        entries: vec![("sig:x".into(), 1_000)],
    };
    let digest = watchdog_review_state_digest(&attention, &signals);
    assert_eq!(
        digest,
        watchdog_review_state_digest(&reordered, &signals),
        "digest must be order-independent and clock-free"
    );
    let dedupe = format!("watchdog-action:{digest}");
    assert_eq!(dedupe, watchdog_owner_dedupe_key(&digest));

    let actionable_fields = watchdog_action_fields(&actionable, &digest, 9);
    assert_eq!(actionable_fields["severity"], json!("attention"));
    assert_eq!(actionable_fields["action_kind"], json!("board_revival"));
    assert_eq!(
        actionable_fields["owner_action_target"],
        json!("/p/action#coord-action")
    );
    assert_eq!(actionable_fields["dedupe_key"], json!(dedupe));
    assert_eq!(actionable_fields["projectPath"], json!("/p/action"));
    assert_eq!(actionable_fields["actionable"], json!(1));
    assert_eq!(actionable_fields["boardRevision"], json!(2));

    let recheck_fields = watchdog_action_fields(&recheckable, &digest, 9);
    assert_eq!(recheck_fields["severity"], json!("info"));
    assert_eq!(recheck_fields["action_kind"], json!("external_recheck"));
    assert_eq!(
        recheck_fields["owner_action_target"],
        json!("/p/recheck#coord-recheck")
    );

    let payload_a = watchdog_owner_notice_payload(
        &attention.projects,
        &digest,
        9,
        1,
        "2026-12-10T10:00:00",
        1_796_897_460_000,
    );
    let payload_b = watchdog_owner_notice_payload(
        &reordered.projects,
        &digest,
        9,
        1,
        "2026-12-10T10:00:00",
        1_796_897_460_000,
    );
    assert_eq!(Value::Object(payload_a.clone()), Value::Object(payload_b));
    assert_eq!(payload_a["severity"], json!("attention"));
    assert_eq!(payload_a["action_kind"], json!("board_revival"));
    assert_eq!(
        payload_a["owner_action_target"],
        json!("/p/action#coord-action")
    );
    assert_eq!(payload_a["dedupe_key"], json!(dedupe));
    assert_eq!(payload_a["actionable"], json!(1));

    let info_only = watchdog_owner_notice_payload(
        std::slice::from_ref(&recheckable),
        &digest,
        9,
        0,
        "2026-12-10T10:00:00",
        1_796_897_460_000,
    );
    assert_eq!(info_only["severity"], json!("info"));
    assert_eq!(info_only["action_kind"], json!("external_recheck"));
    assert_eq!(info_only["actionable"], json!(0));
}

#[tokio::test]
async fn watchdog_actionable_wakes_once_per_digest_and_dedupes_owner_notice() {
    let store = Arc::new(InMemoryDispatchStore::new());
    let tmp = tempfile::tempdir().expect("tempdir");
    let data_dir = tmp.path().to_path_buf();
    let logs_dir = data_dir.join("logs");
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
    let project = "/tmp/wd_notice_actionable";
    let project_binding_key = format!("{owner}:{}", crate::routes::sha256_hex(project.as_bytes()));
    let progress_key = tofu_turn_lifecycle::task_history::progress_head_key(owner as u64, project);
    let actionable_board = |revision: u64| {
        json!({
            "taskKeys": ["k1"],
            "board": {
                "revision": revision,
                "updatedAt": 1_796_897_350_000i64,
                "summary": "Dangling decision",
                "tasks": [{
                    "title": "Dangling decision row",
                    "status": "pending",
                    "blocker": {
                        "kind": "needs_owner_decision",
                        "questionId": "fabricated-qid",
                        "question": "Pick option"
                    }
                }]
            }
        })
    };
    {
        let mut recs = store.records.lock().unwrap();
        recs.insert(
            ("project.coordination.binding.v1".into(), format!("{owner}:{router_digest}")),
            (1, json!({"conversationId": "coordinator-global", "projectPath": router_home.to_string_lossy()})),
        );
        recs.insert(
            ("project.coordination.binding.v1".into(), format!("{owner}:{wd_digest}")),
            (1, json!({"conversationId": "coordinator-watchdog", "projectPath": watchdog_home.to_string_lossy()})),
        );
        recs.insert(
            ("project.coordination.binding.v1".into(), project_binding_key),
            (1, json!({"user_id": owner, "projectPath": project, "conversationId": "coord-actionable", "availability": "available"})),
        );
        recs.insert(
            (
                "project.coordinator.progress.v1".into(),
                progress_key.clone(),
            ),
            (1, actionable_board(1)),
        );
    }
    *store.tasks.lock().unwrap() = vec![json!({
        "id": "system-9-router-watchdog-review",
        "user_id": owner,
        "system_key": "router-watchdog-review",
        "name": "Watchdog review",
        "schedule": "* * * * *",
        "task_type": "router_watchdog_review",
        "command": "Periodic Router Watchdog review",
        "enabled": true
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
    let wd_wakes = || {
        port.wakes
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, conv, _)| conv == "coordinator-watchdog")
            .count()
    };
    let stored_fingerprint = || {
        store
            .records
            .lock()
            .unwrap()
            .get(&("watchdog.meta.v1".into(), format!("{owner}:review_state")))
            .and_then(|(_, value)| value["fingerprint"].as_str().map(str::to_owned))
    };

    let _ = sweep_due_router_scheduler_tasks_at_settled(
        &routes,
        owner,
        port.clone(),
        "2026-12-10T10:11:00",
        1_796_897_460_000,
    )
    .await
    .unwrap();
    assert_eq!(wd_wakes(), 1);
    let digest_v1 = stored_fingerprint().expect("stored fingerprint");
    let notices = watchdog_notice_records(&store, owner);
    assert_eq!(
        notices.len(),
        1,
        "actionable watch writes exactly one owner notice"
    );
    assert_eq!(notices[0]["severity"], json!("attention"));
    assert_eq!(notices[0]["action_kind"], json!("board_revival"));
    assert_eq!(
        notices[0]["owner_action_target"],
        json!(format!("{project}#coord-actionable"))
    );
    assert_eq!(
        notices[0]["dedupe_key"],
        json!(format!("watchdog-action:{digest_v1}"))
    );
    let records = read_dispatch_lead_audit_records(&logs_dir);
    let reviews: Vec<_> = records
        .iter()
        .filter(|r| r["kind"] == "watchdog.review")
        .collect();
    assert_eq!(reviews.len(), 1);
    assert_eq!(reviews[0]["severity"], json!("attention"));
    assert_eq!(reviews[0]["action_kind"], json!("board_revival"));
    assert_eq!(
        reviews[0]["owner_action_target"],
        json!(format!("{project}#coord-actionable"))
    );
    assert_eq!(
        reviews[0]["dedupe_key"],
        json!(format!("watchdog-action:{digest_v1}"))
    );
    assert_eq!(reviews[0]["stateDigest"], json!(digest_v1));

    // Same digest with actionable rows pending: skip, zero wake, zero new notice.
    let _ = sweep_due_router_scheduler_tasks_at_settled(
        &routes,
        owner,
        port.clone(),
        "2026-12-10T10:12:00",
        1_796_897_520_000,
    )
    .await
    .unwrap();
    assert_eq!(wd_wakes(), 1, "same digest must never wake again");
    assert_eq!(watchdog_notice_records(&store, owner).len(), 1);
    let records = read_dispatch_lead_audit_records(&logs_dir);
    assert_eq!(
        records
            .iter()
            .filter(|r| r["kind"] == "watchdog.review")
            .count(),
        1
    );
    let sched = records
        .iter()
        .rev()
        .find(|r| r["kind"] == "scheduler.task")
        .unwrap();
    assert_eq!(sched["outcome"], json!("skipped"));
    assert_eq!(sched["reasonCode"], json!("watchdog_state_unchanged"));
    assert_eq!(sched["stateDigest"], json!(digest_v1));

    // Explicit repeat of the same notice digest is a no-op (deterministic dedupe).
    let projects = vec![attention_item(project, "coord-actionable", 1, 0, 0, 0, 1)];
    record_watchdog_owner_notice(
        &routes,
        owner,
        &digest_v1,
        &projects,
        0,
        "2026-12-10T10:12:30",
        1_796_897_550_000,
    )
    .await;
    assert_eq!(
        watchdog_notice_records(&store, owner).len(),
        1,
        "duplicate dedupe_key must not write again"
    );

    // A real board change produces a new digest: one new wake and one new notice.
    store.records.lock().unwrap().insert(
        ("project.coordinator.progress.v1".into(), progress_key),
        (2, actionable_board(2)),
    );
    let _ = sweep_due_router_scheduler_tasks_at_settled(
        &routes,
        owner,
        port.clone(),
        "2026-12-10T10:13:00",
        1_796_897_580_000,
    )
    .await
    .unwrap();
    assert_eq!(wd_wakes(), 2);
    let digest_v2 = stored_fingerprint().expect("stored fingerprint v2");
    assert_ne!(digest_v2, digest_v1);
    let notices = watchdog_notice_records(&store, owner);
    assert_eq!(notices.len(), 2);
    assert_eq!(
        notices[1]["dedupe_key"],
        json!(format!("watchdog-action:{digest_v2}"))
    );
    assert_eq!(notices[1]["severity"], json!("attention"));
}

#[tokio::test]
async fn watchdog_recheckable_only_wakes_with_info_and_never_notifies_owner() {
    let store = Arc::new(InMemoryDispatchStore::new());
    let tmp = tempfile::tempdir().expect("tempdir");
    let data_dir = tmp.path().to_path_buf();
    let logs_dir = data_dir.join("logs");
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
    let project = "/tmp/wd_notice_recheckable";
    let project_binding_key = format!("{owner}:{}", crate::routes::sha256_hex(project.as_bytes()));
    let progress_key = tofu_turn_lifecycle::task_history::progress_head_key(owner as u64, project);
    let recheckable_board = |revision: u64| {
        json!({
            "taskKeys": ["k1"],
            "board": {
                "revision": revision,
                "updatedAt": 1_796_897_350_000i64,
                "summary": "Idle external wait",
                "tasks": [{
                    "title": "Wait for GPU slot",
                    "status": "pending",
                    "blocker": {
                        "kind": "needs_external_resource",
                        "resource": "GPU 0",
                        "check": "nvidia-smi free > 40GB"
                    }
                }]
            }
        })
    };
    {
        let mut recs = store.records.lock().unwrap();
        recs.insert(
            ("project.coordination.binding.v1".into(), format!("{owner}:{router_digest}")),
            (1, json!({"conversationId": "coordinator-global", "projectPath": router_home.to_string_lossy()})),
        );
        recs.insert(
            ("project.coordination.binding.v1".into(), format!("{owner}:{wd_digest}")),
            (1, json!({"conversationId": "coordinator-watchdog", "projectPath": watchdog_home.to_string_lossy()})),
        );
        recs.insert(
            ("project.coordination.binding.v1".into(), project_binding_key),
            (1, json!({"user_id": owner, "projectPath": project, "conversationId": "coord-recheckable", "availability": "available"})),
        );
        recs.insert(
            (
                "project.coordinator.progress.v1".into(),
                progress_key.clone(),
            ),
            (1, recheckable_board(1)),
        );
    }
    *store.tasks.lock().unwrap() = vec![json!({
        "id": "system-9-router-watchdog-review",
        "user_id": owner,
        "system_key": "router-watchdog-review",
        "name": "Watchdog review",
        "schedule": "* * * * *",
        "task_type": "router_watchdog_review",
        "command": "Periodic Router Watchdog review",
        "enabled": true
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
    let wd_wakes = || {
        port.wakes
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, conv, _)| conv == "coordinator-watchdog")
            .count()
    };

    let _ = sweep_due_router_scheduler_tasks_at_settled(
        &routes,
        owner,
        port.clone(),
        "2026-12-10T10:11:00",
        1_796_897_460_000,
    )
    .await
    .unwrap();
    assert_eq!(wd_wakes(), 1, "first sight of recheckable state wakes once");
    let records = read_dispatch_lead_audit_records(&logs_dir);
    let reviews: Vec<_> = records
        .iter()
        .filter(|r| r["kind"] == "watchdog.review")
        .collect();
    assert_eq!(reviews.len(), 1);
    assert_eq!(
        reviews[0]["severity"],
        json!("info"),
        "recheckable-only rows are info, not attention"
    );
    assert_eq!(reviews[0]["action_kind"], json!("external_recheck"));
    assert_eq!(
        reviews[0]["owner_action_target"],
        json!(format!("{project}#coord-recheckable"))
    );
    assert!(reviews[0]["dedupe_key"]
        .as_str()
        .unwrap()
        .starts_with("watchdog-action:"));
    assert!(
        watchdog_notice_records(&store, owner).is_empty(),
        "non-actionable rows must not notify owner"
    );

    // Unchanged recheckable state: no wake, no review, no notice.
    let _ = sweep_due_router_scheduler_tasks_at_settled(
        &routes,
        owner,
        port.clone(),
        "2026-12-10T10:12:00",
        1_796_897_520_000,
    )
    .await
    .unwrap();
    assert_eq!(wd_wakes(), 1);
    assert!(watchdog_notice_records(&store, owner).is_empty());
    let records = read_dispatch_lead_audit_records(&logs_dir);
    assert_eq!(
        records
            .iter()
            .filter(|r| r["kind"] == "watchdog.review")
            .count(),
        1
    );
    let sched = records
        .iter()
        .rev()
        .find(|r| r["kind"] == "scheduler.task")
        .unwrap();
    assert_eq!(sched["reasonCode"], json!("watchdog_state_unchanged"));

    // Changed recheckable state still stays info and never notifies the owner.
    store.records.lock().unwrap().insert(
        ("project.coordinator.progress.v1".into(), progress_key),
        (2, recheckable_board(2)),
    );
    let _ = sweep_due_router_scheduler_tasks_at_settled(
        &routes,
        owner,
        port.clone(),
        "2026-12-10T10:13:00",
        1_796_897_580_000,
    )
    .await
    .unwrap();
    assert_eq!(wd_wakes(), 2);
    let records = read_dispatch_lead_audit_records(&logs_dir);
    let reviews: Vec<_> = records
        .iter()
        .filter(|r| r["kind"] == "watchdog.review")
        .collect();
    assert_eq!(reviews.len(), 2);
    assert_eq!(reviews[1]["severity"], json!("info"));
    assert_eq!(reviews[1]["action_kind"], json!("external_recheck"));
    assert!(watchdog_notice_records(&store, owner).is_empty());
}
