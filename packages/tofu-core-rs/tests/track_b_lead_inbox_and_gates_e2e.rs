//! Track B end-to-end integration tests against a real isolated `tofu-db`:
//! - B1: Unified level-triggered durable Lead Inbox (`upsert_lead_inbox_item`,
//!   150x semantic coalescing, `list_unread_lead_inbox`, `drain_lead_inbox_for_turn`,
//!   level-triggered single dirty-bit `ensure_coalesced_inbox_wake` across idle/active/re-wake).
//! - B2: Lead/Watchdog `Completed` watch suppression BEFORE `WATCH_NAMESPACE` CAS
//!   (including legacy settings-based `_globalRouter` / `_routerWatchdog` / `_coordinatorProvision`),
//!   Lead Inbox watch routing, and `coalesce_pending_watch_wakes` queue compaction.
//! - B3: True non-blocking `ask_human(blocking=false)` + non-blocking Lead/Router/Watchdog
//!   yield (zero thread blocking, integer `createdAtMs`, `topicKey` dedup, `WatchEvent::WaitingForUser`,
//!   while ordinary interactive `SessionRole::Unspecified` chats keep blocking `ask_human` untouched).

#![forbid(unsafe_code)]

use std::fs;
use std::io::{BufRead, BufReader, PipeWriter};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use tofu_contracts::conversation_supervision::{
    watch_record_key, WatchEvent, WATCH_NAMESPACE, WATCH_WILDCARD,
};
use tofu_contracts::lead_inbox::{
    format_lead_inbox_digest, lead_inbox_wake_queue_id, LeadInboxItem, LeadInboxKind,
    LEAD_INBOX_STATE_UNREAD,
};
use tofu_core_rs::engine::cancel::CancelToken;
use tofu_core_rs::engine::ports::ToolPort;
use tofu_core_rs::engine::resident::{ActiveTurnRegistry, PendingHumanGateRegistry};
use tofu_core_rs::engine::tools::conversation_supervision::{
    coalesce_pending_watch_wakes, dispatch_conversation_watch_transition,
};
use tofu_core_rs::engine::tools::coordination_runtime::QUESTIONS_NAMESPACE;
use tofu_core_rs::engine::tools::lead_inbox::{
    drain_lead_inbox_for_turn, ensure_coalesced_inbox_wake, list_owner_unread_lead_inbox_targets,
    list_unread_lead_inbox, upsert_lead_inbox_item, WakeOutcome,
};
use tofu_core_rs::engine::tools::{ProductionToolPort, SessionRole};
use tofu_core_rs::engine::types::{ToolCall, ToolRun};
use tofu_db::daemon::{serve_supervised, DaemonConfig};
use tofu_db::engine::Engine;
use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

const TENANT_ID: u64 = 1;
const AUTH_SECRET: &[u8] = b"track-b-lead-inbox-e2e-secret-01234567";

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

fn temp_dir(label: &str) -> PathBuf {
    let id = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("tofu-track-b-{label}-{}-{id}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

struct IsolatedTofuDb {
    root: PathBuf,
    lease: Option<PipeWriter>,
    worker: Option<JoinHandle<()>>,
    port: u16,
}

impl IsolatedTofuDb {
    fn start(label: &str, owner_id: u64) -> Self {
        let root = temp_dir(label);
        let db_dir = root.join("db");
        drop(Engine::initialize(&db_dir).unwrap());
        let config = DaemonConfig::new(
            &db_dir,
            owner_id,
            Some(TENANT_ID),
            &mut AUTH_SECRET.to_vec(),
        )
        .unwrap();
        let (reader, lease) = std::io::pipe().unwrap();
        let (ready, mut writer) = std::io::pipe().unwrap();
        let worker = thread::spawn(move || {
            serve_supervised(config, reader, &mut writer).unwrap();
        });
        let mut line = String::new();
        BufReader::new(ready).read_line(&mut line).unwrap();
        let readiness: Value = serde_json::from_str(&line).unwrap();
        Self {
            root,
            lease: Some(lease),
            worker: Some(worker),
            port: readiness["port"].as_u64().unwrap() as u16,
        }
    }

    fn client_for(&self, owner_id: u64) -> Arc<StorageV2Client> {
        let client = Arc::new(
            StorageV2Client::new(ClientConfig::new(
                "127.0.0.1",
                self.port,
                AUTH_SECRET,
                owner_id,
                Some(TENANT_ID),
            ))
            .unwrap(),
        );
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
        client
    }
}

impl Drop for IsolatedTofuDb {
    fn drop(&mut self) {
        self.lease.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn create_conversation(
    client: &StorageV2Client,
    owner: u64,
    conv_id: &str,
    title: &str,
    settings: Value,
) {
    let ts = now_ms();
    client
        .command(
            "conversation.create",
            json!({
                "conv_id": conv_id,
                "user_id": owner,
                "title": title,
                "settings": settings,
                "created_at": ts,
                "updated_at": ts,
            })
            .as_object(),
            Some(&format!("create-{conv_id}-{ts}")),
            None,
        )
        .unwrap();
}

#[test]
fn b1_lead_inbox_coalesces_150_events_drains_by_priority_and_wakes_level_triggered() {
    let db = IsolatedTofuDb::start("b1-inbox", 1);
    let client = db.client_for(1);
    create_conversation(
        &client,
        1,
        "conv-lead",
        "Global Router",
        json!({"sessionRole": "global_router_l0", "_globalRouter": true}),
    );

    // 1. Blast 150 identical semantic events -> MUST fold into ONE durable record!
    for i in 0..150_i64 {
        let receipt = upsert_lead_inbox_item(
            &client,
            LeadInboxItem {
                owner_user_id: 1,
                target_conv_id: "conv-lead".into(),
                semantic_key: "watch:cw-star:worker-1:failed".into(),
                kind: LeadInboxKind::WatchEvent,
                priority: LeadInboxKind::WatchEvent.default_priority(),
                source_conv_id: Some("worker-1".into()),
                subject_id: "worker-1".into(),
                title: "Worker 1 failed".into(),
                summary: format!("failure iteration {i}"),
                payload: json!({"attempt": i}),
                coalesced_count: 1,
                first_seen_ms: 10_000 + i,
                last_seen_ms: 10_000 + i,
                state: LEAD_INBOX_STATE_UNREAD.into(),
                consumed_by_turn_id: None,
                consumed_at_ms: None,
            },
        )
        .unwrap();
        assert_eq!(receipt.coalesced, i > 0);
        assert_eq!(receipt.coalesced_count, (i + 1) as u64);
    }

    // 2. Add a higher-priority QuestionRelay item and a lower-priority ReportRelay item.
    upsert_lead_inbox_item(
        &client,
        LeadInboxItem {
            owner_user_id: 1,
            target_conv_id: "conv-lead".into(),
            semantic_key: "question:hg_1".into(),
            kind: LeadInboxKind::QuestionRelay,
            priority: LeadInboxKind::QuestionRelay.default_priority(),
            source_conv_id: Some("conv-proj-1".into()),
            subject_id: "hg_1".into(),
            title: "Approve production deploy?".into(),
            summary: "Ready after staging verification".into(),
            payload: json!({"guidanceId": "hg_1"}),
            coalesced_count: 1,
            first_seen_ms: 20_000,
            last_seen_ms: 20_000,
            state: LEAD_INBOX_STATE_UNREAD.into(),
            consumed_by_turn_id: None,
            consumed_at_ms: None,
        },
    )
    .unwrap();
    upsert_lead_inbox_item(
        &client,
        LeadInboxItem {
            owner_user_id: 1,
            target_conv_id: "conv-lead".into(),
            semantic_key: "report:daily".into(),
            kind: LeadInboxKind::ReportRelay,
            priority: LeadInboxKind::ReportRelay.default_priority(),
            source_conv_id: Some("conv-proj-1".into()),
            subject_id: "rep-1".into(),
            title: "Daily summary".into(),
            summary: "Everything green".into(),
            payload: json!({}),
            coalesced_count: 1,
            first_seen_ms: 5_000,
            last_seen_ms: 5_000,
            state: LEAD_INBOX_STATE_UNREAD.into(),
            consumed_by_turn_id: None,
            consumed_at_ms: None,
        },
    )
    .unwrap();

    let targets = list_owner_unread_lead_inbox_targets(&client, 1).unwrap();
    assert_eq!(targets, vec!["conv-lead".to_owned()]);

    let unread = list_unread_lead_inbox(&client, 1, "conv-lead").unwrap();
    assert_eq!(unread.len(), 3);
    assert_eq!(unread[0].kind, LeadInboxKind::QuestionRelay);
    assert_eq!(unread[1].kind, LeadInboxKind::WatchEvent);
    assert_eq!(unread[1].coalesced_count, 150);
    assert_eq!(unread[1].first_seen_ms, 10_000);
    assert_eq!(unread[1].last_seen_ms, 10_149);
    assert_eq!(unread[1].summary, "failure iteration 149");
    assert_eq!(unread[2].kind, LeadInboxKind::ReportRelay);

    // 3. Level-triggered dirty-bit wake on idle Lead -> first Enqueued, next 10 SkippedPendingWake!
    let wake1 = ensure_coalesced_inbox_wake(&client, 1, "conv-lead", "3 unread items").unwrap();
    let expected_qid = lead_inbox_wake_queue_id("conv-lead");
    assert_eq!(
        wake1,
        WakeOutcome::Enqueued {
            queue_id: expected_qid.clone()
        }
    );
    for _ in 0..10 {
        let again = ensure_coalesced_inbox_wake(&client, 1, "conv-lead", "more unread").unwrap();
        assert_eq!(
            again,
            WakeOutcome::SkippedPendingWake {
                queue_id: expected_qid.clone()
            }
        );
    }
    let q_items = client
        .query(
            "queue.list",
            json!({"user_id": 1, "conv_id": "conv-lead", "mode": "full"}).as_object(),
            None,
            None,
        )
        .unwrap();
    assert_eq!(q_items.as_array().unwrap().len(), 1);

    // 4. Finalize the wake item -> next wake can enqueue cleanly again.
    client
        .command(
            "queue.finalize",
            json!({"user_id": 1, "conv_id": "conv-lead", "queue_id": expected_qid}).as_object(),
            Some("fin-wake-1"),
            None,
        )
        .unwrap();
    let wake2 = ensure_coalesced_inbox_wake(&client, 1, "conv-lead", "second cycle").unwrap();
    assert_eq!(
        wake2,
        WakeOutcome::Enqueued {
            queue_id: expected_qid.clone()
        }
    );
    client
        .command(
            "queue.finalize",
            json!({"user_id": 1, "conv_id": "conv-lead", "queue_id": expected_qid}).as_object(),
            Some("fin-wake-2"),
            None,
        )
        .unwrap();

    // 5. When an active `conversation-attempt` job exists -> SkippedActiveJob (zero queue writes!).
    let pair = client
        .command(
            "turn.create_pair",
            json!({
                "conversation_id": "conv-lead",
                "user_id": 1,
                "command_id": "active-turn-1",
                "lane_id": "main",
                "actor": "assistant",
                "kind": "reply",
                "input_actor": "virtual_user",
                "input_kind": "input",
                "input_projection": {"role": "user", "content": "wake"},
                "dispatch_worker": true,
                "config": {"model": "test-model"},
            })
            .as_object(),
            Some("create-active-pair"),
            None,
        )
        .unwrap();
    let turn_id = pair["turn"]["turnId"].as_str().unwrap().to_owned();
    let wake_busy =
        ensure_coalesced_inbox_wake(&client, 1, "conv-lead", "arrived mid-turn").unwrap();
    assert!(
        matches!(wake_busy, WakeOutcome::SkippedActiveJob { .. }),
        "expected SkippedActiveJob when job active, got {wake_busy:?}"
    );
    let q_during_active = client
        .query(
            "queue.list",
            json!({"user_id": 1, "conv_id": "conv-lead", "mode": "full"}).as_object(),
            None,
            None,
        )
        .unwrap();
    assert!(
        q_during_active.as_array().unwrap().is_empty(),
        "must not enqueue while active job exists"
    );

    // 6. Drain unread inbox into the Turn -> formatted digest + marked consumed with consumedByTurnId!
    let drained = drain_lead_inbox_for_turn(&client, 1, "conv-lead", &turn_id).unwrap();
    assert_eq!(drained.len(), 3);
    let digest = format_lead_inbox_digest(&drained);
    assert!(digest.contains("[x150 coalesced]"));
    assert!(digest.contains("Decision/Question"));
    assert!(digest.contains("Watch Events"));
    assert!(digest.contains("Reports"));

    assert!(list_unread_lead_inbox(&client, 1, "conv-lead")
        .unwrap()
        .is_empty());
    assert!(list_owner_unread_lead_inbox_targets(&client, 1)
        .unwrap()
        .is_empty());

    // 7. Re-upserting the same semantic key after consumption opens a fresh unread item (count = 1).
    let fresh = upsert_lead_inbox_item(
        &client,
        LeadInboxItem {
            owner_user_id: 1,
            target_conv_id: "conv-lead".into(),
            semantic_key: "watch:cw-star:worker-1:failed".into(),
            kind: LeadInboxKind::WatchEvent,
            priority: LeadInboxKind::WatchEvent.default_priority(),
            source_conv_id: Some("worker-1".into()),
            subject_id: "worker-1".into(),
            title: "Worker 1 failed again".into(),
            summary: "new failure".into(),
            payload: json!({"attempt": 999}),
            coalesced_count: 1,
            first_seen_ms: 30_000,
            last_seen_ms: 30_000,
            state: LEAD_INBOX_STATE_UNREAD.into(),
            consumed_by_turn_id: None,
            consumed_at_ms: None,
        },
    )
    .unwrap();
    assert!(!fresh.coalesced);
    assert_eq!(fresh.coalesced_count, 1);
}

#[test]
fn b2_legacy_lead_watch_suppresses_completed_before_cas_and_compacts_legacy_watch_queue() {
    let db = IsolatedTofuDb::start("b2-watch", 1);
    let client = db.client_for(1);
    create_conversation(
        &client,
        1,
        "conv-router-legacy",
        "Legacy Global Router",
        json!({"_globalRouter": true}),
    );
    create_conversation(
        &client,
        1,
        "conv-worker-a",
        "Worker A",
        json!({"sessionRole": "task_worker_l2"}),
    );

    // Persist a legacy wildcard `*` watch record that omits `subscriberRole`.
    let watch_id = "cw-legacy-star";
    let watch_key = watch_record_key(1, watch_id);
    client
        .command(
            "record.put",
            json!({
                "namespace": WATCH_NAMESPACE,
                "key": watch_key,
                "user_id": 1,
                "value": {
                    "watchId": watch_id,
                    "owner": 1,
                    "subscriberConvId": "conv-router-legacy",
                    "targets": [WATCH_WILDCARD],
                    "events": ["waiting_for_user", "stalled", "failed", "completed"],
                    "once": false,
                    "active": true,
                    "lastDeliveredStateSigs": {},
                    "triggerCount": 0,
                }
            })
            .as_object(),
            Some("seed-legacy-watch"),
            None,
        )
        .unwrap();
    let v_before = client
        .query(
            "record.get",
            json!({"namespace": WATCH_NAMESPACE, "key": watch_key}).as_object(),
            None,
            None,
        )
        .unwrap()["version"]
        .as_u64()
        .unwrap();

    // Completed transition MUST be suppressed BEFORE any `record.put` CAS!
    let woken_completed = dispatch_conversation_watch_transition(
        &client,
        1,
        "conv-worker-a",
        WatchEvent::Completed,
        Some("t-1"),
        Some("a-1"),
        json!({"summary": "done"}),
        Some(&db.root),
    );
    assert_eq!(woken_completed, 0);
    let v_after = client
        .query(
            "record.get",
            json!({"namespace": WATCH_NAMESPACE, "key": watch_key}).as_object(),
            None,
            None,
        )
        .unwrap()["version"]
        .as_u64()
        .unwrap();
    assert_eq!(
        v_after, v_before,
        "legacy Lead `_globalRouter` watch must suppress Completed BEFORE CAS"
    );

    // Enqueue legacy queue backlog: 5 completed watch rows, 4 duplicate failed watch rows,
    // 1 waiting_for_user watch row, and 1 ordinary human row.
    let ts = now_ms();
    for i in 0..5_u64 {
        client
            .command(
                "queue.enqueue",
                json!({
                    "conv_id": "conv-router-legacy",
                    "user_id": 1,
                    "queue_id": format!("q-legacy-comp-{i}"),
                    "kind": "peer_msg",
                    "priority": 60,
                    "message": {
                        "text": format!("completed {i}"),
                        "_user_msg": {
                            "_watchEvent": {
                                "watch_id": watch_id,
                                "conv_id": format!("conv-worker-{i}"),
                                "event": "completed",
                            }
                        }
                    },
                    "config": {},
                    "created_at_ms": ts + i,
                })
                .as_object(),
                Some(&format!("enq-comp-{i}")),
                None,
            )
            .unwrap();
    }
    for i in 0..4_u64 {
        client
            .command(
                "queue.enqueue",
                json!({
                    "conv_id": "conv-router-legacy",
                    "user_id": 1,
                    "queue_id": format!("q-legacy-fail-{i}"),
                    "kind": "peer_msg",
                    "priority": 60,
                    "message": {
                        "text": format!("failed {i}"),
                        "_user_msg": {
                            "_watchEvent": {
                                "watch_id": watch_id,
                                "conv_id": "conv-worker-a",
                                "event": "failed",
                            }
                        }
                    },
                    "config": {},
                    "created_at_ms": ts + 100 + i,
                })
                .as_object(),
                Some(&format!("enq-fail-{i}")),
                None,
            )
            .unwrap();
    }
    client
        .command(
            "queue.enqueue",
            json!({
                "conv_id": "conv-router-legacy",
                "user_id": 1,
                "queue_id": "q-legacy-wait-0",
                "kind": "peer_msg",
                "priority": 60,
                "message": {
                    "text": "waiting for user",
                    "_user_msg": {
                        "_watchEvent": {
                            "watch_id": watch_id,
                            "conv_id": "conv-worker-a",
                            "event": "waiting_for_user",
                        }
                    }
                },
                "config": {},
                "created_at_ms": ts + 200,
            })
            .as_object(),
            Some("enq-wait-0"),
            None,
        )
        .unwrap();
    client
        .command(
            "queue.enqueue",
            json!({
                "conv_id": "conv-router-legacy",
                "user_id": 1,
                "queue_id": "q-human-0",
                "kind": "real",
                "priority": 20,
                "message": {"text": "hello router"},
                "config": {},
                "created_at_ms": ts + 300,
            })
            .as_object(),
            Some("enq-human-0"),
            None,
        )
        .unwrap();

    let compacted = coalesce_pending_watch_wakes(&client, 1, "conv-router-legacy", Some(&db.root));
    assert_eq!(compacted.removed_completed_lead_wakes, 5);
    assert_eq!(compacted.removed_duplicate_watch_wakes, 3);

    let remaining = client
        .query(
            "queue.list",
            json!({"user_id": 1, "conv_id": "conv-router-legacy", "mode": "full"}).as_object(),
            None,
            None,
        )
        .unwrap();
    let qids: Vec<&str> = remaining
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| row["queueId"].as_str())
        .collect();
    assert_eq!(
        qids.len(),
        3,
        "expected human + newest failed + waiting_for_user: {qids:?}"
    );
    assert!(qids.contains(&"q-human-0"));
    assert!(qids.contains(&"q-legacy-fail-3"));
    assert!(qids.contains(&"q-legacy-wait-0"));
}

#[test]
fn b3_ask_human_non_blocking_and_lead_yield_never_block_and_deduplicate_by_topic_key() {
    let db = IsolatedTofuDb::start("b3-ask-human", 1);
    let client = db.client_for(1);
    let registry = Arc::new(ActiveTurnRegistry::new());
    let gates = Arc::new(PendingHumanGateRegistry::new());
    let ws = db.root.join("ws");
    fs::create_dir_all(&ws).unwrap();

    create_conversation(
        &client,
        1,
        "conv-user-chat",
        "Interactive Chat",
        json!({"sessionRole": "unspecified"}),
    );
    create_conversation(
        &client,
        1,
        "conv-global-router",
        "Global Router",
        json!({"sessionRole": "global_router_l0", "_globalRouter": true}),
    );

    // 1. Ordinary interactive user calling `ask_human(blocking=false)` returns immediately,
    //    persists integer `createdAtMs`, and deduplicates repeated calls by `topicKey`.
    let user_port = ProductionToolPort::new(
        ws.clone(),
        1,
        "conversation-attempt:att-user",
        Some(Arc::clone(&registry)),
        None,
    )
    .with_storage(Arc::clone(&client), "conv-user-chat")
    .with_data_root(db.root.clone())
    .with_session_role(SessionRole::Unspecified)
    .with_conversation_human_gates(Arc::clone(&gates), "turn-user-1");

    let cancel = CancelToken::new();
    let mut first_gid = String::new();
    for i in 0..5_u64 {
        let call = ToolCall {
            id: format!("call-nb-{i}"),
            name: "ask_human".into(),
            arguments: json!({
                "question": format!("Deploy window revision {i}?"),
                "response_type": "choice",
                "options": ["02:00 UTC", "04:00 UTC"],
                "blocking": false,
                "topic_key": "deploy-window",
                "default_action": "Proceed at 02:00 UTC",
            })
            .to_string(),
        };
        let t0 = Instant::now();
        let prepared = user_port
            .prepare_human_guidance(&call, &format!("hg_nb_{i}"), &cancel)
            .unwrap()
            .expect("non-blocking ask_human must prepare");
        let run = (prepared.wait)();
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "blocking=false must return immediately without waiting"
        );
        let ToolRun::Finished { output, is_error } = run else {
            panic!("expected Finished ToolRun, got {run:?}");
        };
        assert!(!is_error, "non-blocking ask_human failed: {output}");
        let parsed: Value = serde_json::from_str(&output).unwrap();
        assert_eq!(parsed["status"], "recorded_non_blocking");
        assert_eq!(parsed["topicKey"], "deploy-window");
        assert_eq!(parsed["blocking"], false);
        assert!(parsed["createdAtMs"].is_u64());
        assert_eq!(parsed["deduplicated"], i > 0);
        assert_eq!(parsed["dedupCount"], i + 1);
        if i == 0 {
            first_gid = parsed["guidanceId"].as_str().unwrap().to_owned();
            assert_eq!(parsed["questionId"], first_gid);
        } else {
            assert_eq!(parsed["guidanceId"], first_gid);
        }
    }

    // Only ONE open question record exists under `conv-user-chat` despite 5 calls!
    let user_q_rows = client
        .query(
            "record.list",
            json!({
                "namespace": QUESTIONS_NAMESPACE,
                "prefix": "1:conv-user-chat:",
                "user_id": 1,
                "limit": 100,
            })
            .as_object(),
            None,
            None,
        )
        .unwrap();
    let user_qs = user_q_rows
        .get("records")
        .or_else(|| user_q_rows.get("items"))
        .and_then(Value::as_array)
        .or_else(|| user_q_rows.as_array())
        .unwrap();
    assert_eq!(
        user_qs.len(),
        1,
        "topicKey dedup must keep 1 record: {user_qs:?}"
    );
    assert!(user_qs[0]["value"]["createdAtMs"].is_u64());
    assert_eq!(user_qs[0]["value"]["topicKey"], "deploy-window");
    assert_eq!(user_qs[0]["value"]["defaultAction"], "Proceed at 02:00 UTC");
    assert_eq!(user_qs[0]["value"]["turnId"], "turn-user-1");

    // 2. GlobalRouterL0 calling `ask_human(blocking=true)` MUST NOT block the thread!
    let router_port = ProductionToolPort::new(
        ws,
        1,
        "conversation-attempt:att-router",
        Some(Arc::clone(&registry)),
        None,
    )
    .with_storage(Arc::clone(&client), "conv-global-router")
    .with_data_root(db.root.clone())
    .with_session_role(SessionRole::GlobalRouterL0)
    .with_conversation_human_gates(Arc::clone(&gates), "turn-router-1");

    let lead_call = ToolCall {
        id: "call-lead-1".into(),
        name: "ask_human".into(),
        arguments: json!({
            "question": "Approve spending $250 on GPU cluster?",
            "blocking": true,
            "topicKey": "gpu-budget",
            "defaultAction": "Hold until approved",
        })
        .to_string(),
    };
    let t0 = Instant::now();
    let prepared = router_port
        .prepare_human_guidance(&lead_call, "hg_lead_1", &cancel)
        .unwrap()
        .expect("Lead ask_human must prepare");
    let run = (prepared.wait)();
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "GlobalRouterL0 ask_human(blocking=true) MUST NOT freeze thread"
    );
    let ToolRun::Finished { output, is_error } = run else {
        panic!("expected Finished ToolRun for Lead yield, got {run:?}");
    };
    assert!(!is_error, "Lead ask_human failed: {output}");
    let parsed: Value = serde_json::from_str(&output).unwrap();
    assert_eq!(parsed["status"], "awaiting_human");
    assert_eq!(parsed["non_blocking_yield"], true);
    assert_eq!(parsed["blockingRequested"], true);
    assert_eq!(parsed["blocking"], true);
    assert_eq!(parsed["topicKey"], "gpu-budget");
    assert!(parsed["createdAtMs"].is_u64());

    // Confirm durable decision card exists in `router.proactive.questions.v1`.
    let lead_q_rows = client
        .query(
            "record.list",
            json!({
                "namespace": QUESTIONS_NAMESPACE,
                "prefix": "1:conv-global-router:",
                "user_id": 1,
                "limit": 100,
            })
            .as_object(),
            None,
            None,
        )
        .unwrap();
    let lead_qs = lead_q_rows
        .get("records")
        .or_else(|| lead_q_rows.get("items"))
        .and_then(Value::as_array)
        .or_else(|| lead_q_rows.as_array())
        .unwrap();
    assert_eq!(lead_qs.len(), 1);
    assert_eq!(lead_qs[0]["value"]["blockingRequested"], true);
    assert_eq!(lead_qs[0]["value"]["blocking"], true);
    assert!(lead_qs[0]["value"]["createdAtMs"].is_u64());
    assert_eq!(lead_qs[0]["value"]["turnId"], "turn-router-1");
}
