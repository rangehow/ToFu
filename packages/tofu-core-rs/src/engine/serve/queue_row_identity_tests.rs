use super::settlement_and_queue_tests::test_serve_context;
use super::*;
use crate::engine::events::Emitter;
use crate::engine::storage_v2::{
    claim_next_worker_job, read_turn_record, start_attempt, WorkerClaim,
};
use std::io::{BufRead, BufReader};
use std::net::TcpStream;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicUsize;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use tofu_db::daemon::{serve_supervised, DaemonConfig};
use tofu_db::engine::Engine;
use tofu_sql_authority::backend::{Backend as SqlBackend, Config as SqlBackendConfig};
use tofu_sql_authority::server::Server as SqlServer;
use tofu_sql_authority::session::SqlValue;
use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageBackend, StorageV2Client};

const SECRET: &[u8] = b"0123456789abcdef0123456789abcdef";
const OWNER: u64 = 31;

#[derive(Clone, Copy, Debug)]
enum TestBackend {
    TofuDb,
    Sqlite,
}

enum TestAuthority {
    TofuDb {
        lease: Option<UnixStream>,
        worker: Option<JoinHandle<()>>,
        port: u16,
    },
    Sqlite {
        server: Arc<SqlServer>,
        backend: Arc<SqlBackend>,
        accept: Option<JoinHandle<()>>,
        port: u16,
    },
}

impl TestAuthority {
    fn start(backend: TestBackend, root: &Path) -> Self {
        match backend {
            TestBackend::TofuDb => {
                let db_dir = root.join("tofudb");
                if !db_dir.exists() {
                    drop(Engine::initialize(&db_dir).unwrap());
                }
                let config =
                    DaemonConfig::new(&db_dir, OWNER, Some(1), &mut SECRET.to_vec()).unwrap();
                let (lease, reader) = UnixStream::pair().unwrap();
                let (ready, mut writer) = UnixStream::pair().unwrap();
                let worker = thread::spawn(move || {
                    serve_supervised(config, reader, &mut writer).unwrap();
                });
                let mut line = String::new();
                BufReader::new(ready).read_line(&mut line).unwrap();
                let readiness: Value = serde_json::from_str(&line).unwrap();
                Self::TofuDb {
                    lease: Some(lease),
                    worker: Some(worker),
                    port: readiness["port"].as_u64().unwrap() as u16,
                }
            }
            TestBackend::Sqlite => {
                let data_dir = root.join("sqlite-authority");
                std::fs::create_dir_all(&data_dir).unwrap();
                let backend =
                    Arc::new(SqlBackend::start(SqlBackendConfig::for_data_dir(data_dir)).unwrap());
                let token = std::str::from_utf8(SECRET).unwrap().to_owned();
                let server = SqlServer::new(Arc::clone(&backend), token, false);
                let listener = SqlServer::bind().unwrap();
                let port = listener.local_addr().unwrap().port();
                let accept = {
                    let owner = Arc::clone(&server);
                    thread::spawn(move || owner.serve(listener))
                };
                Self::Sqlite {
                    server,
                    backend,
                    accept: Some(accept),
                    port,
                }
            }
        }
    }

    fn port(&self) -> u16 {
        match self {
            Self::TofuDb { port, .. } | Self::Sqlite { port, .. } => *port,
        }
    }

    fn client(&self) -> Arc<StorageV2Client> {
        let sqlite = matches!(self, Self::Sqlite { .. });
        let mut config = ClientConfig::new(
            "127.0.0.1",
            self.port(),
            SECRET,
            OWNER,
            if sqlite { None } else { Some(1) },
        );
        if sqlite {
            config.backend = StorageBackend::Sqlite;
        }
        let client = Arc::new(StorageV2Client::new(config).unwrap());
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
        client
    }

    fn raw_sql(&self, sql: &str, args: &[SqlValue]) {
        let Self::Sqlite { backend, .. } = self else {
            panic!("raw SQL fixtures require the SQL authority backend");
        };
        backend
            .command(
                "queue.dequeue",
                "queue-row-identity-fixture",
                Some("queue-row-identity-fixture-write"),
                &|session| {
                    session.execute(sql, args)?;
                    Ok(json!({"ok": true}))
                },
                Instant::now() + Duration::from_secs(15),
                false,
                None,
            )
            .expect("raw SQL fixture write");
    }

    fn fixture_command(&self, operation: &str, command_id: &str, payload: Value) {
        let Self::Sqlite { backend, .. } = self else {
            panic!("fixture_command requires the SQL authority backend");
        };
        let spec = &tofu_sql_authority::ops::registry()[operation];
        let digest = tofu_bytes_util::sha256_hex(payload.to_string().as_bytes());
        backend
            .command(
                operation,
                &digest,
                Some(command_id),
                &|session| (spec.handler)(session, payload.as_object().unwrap()),
                Instant::now() + Duration::from_secs(15),
                spec.receipt_required,
                spec.transaction_timeout_s,
            )
            .expect("SQL authority fixture command");
    }
}

impl Drop for TestAuthority {
    fn drop(&mut self) {
        match self {
            Self::TofuDb { lease, worker, .. } => {
                lease.take();
                if let Some(worker) = worker.take() {
                    let _ = worker.join();
                }
            }
            Self::Sqlite {
                server,
                backend,
                accept,
                port,
            } => {
                server.stop();
                let _ = TcpStream::connect(("127.0.0.1", *port));
                if let Some(accept) = accept.take() {
                    let _ = accept.join();
                }
                backend.close();
            }
        }
    }
}

fn test_root(label: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "tofu-queue-row-identity-{label}-{}-{}",
        std::process::id(),
        now_unix_ms()
    ));
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn create_conversation(client: &StorageV2Client, conv: &str) {
    client
        .command(
            "conversation.create",
            json!({
                "conv_id": conv,
                "user_id": OWNER,
                "settings": {"model": "test-model"},
            })
            .as_object(),
            Some(&format!("seed-{conv}")),
            None,
        )
        .unwrap();
}

fn enqueue_fixed_row(
    authority: &TestAuthority,
    client: &StorageV2Client,
    conv: &str,
    queue_id: &str,
    text: &str,
    created_at_ms: i64,
    command_id: &str,
) {
    let origin = json!({"blockId": "origin", "initiator": "proactive"});
    let message = json!({
        "text": text,
        "input_actor": "virtual_user",
        "timestamp": created_at_ms,
        "_isVirtualUser": true,
        "origin": origin,
        "author": {"actor": "virtual_user", "text": text, "origin": origin},
        "_user_msg": {
            "role": "user",
            "content": text,
            "origin": origin,
            "_isVirtualUser": true,
        },
    });
    let payload = json!({
        "conv_id": conv,
        "user_id": OWNER,
        "queue_id": queue_id,
        "kind": "peer_msg",
        "priority": tofu_contracts::turn_steer::QUEUE_PRIORITY_PEER_OR_WAKE,
        "message": message,
        "config": {"model": "test-model"},
        "created_at_ms": created_at_ms,
    });
    if matches!(authority, TestAuthority::Sqlite { .. }) {
        authority.fixture_command("queue.enqueue", command_id, payload);
    } else {
        client
            .command("queue.enqueue", payload.as_object(), Some(command_id), None)
            .unwrap();
    }
}

fn queue_rows(client: &StorageV2Client, conv: &str) -> Vec<Value> {
    client
        .query(
            "queue.list",
            json!({"user_id": OWNER, "conv_id": conv}).as_object(),
            None,
            None,
        )
        .unwrap()
        .as_array()
        .cloned()
        .unwrap_or_default()
}

fn assistant_turns(client: &StorageV2Client, conv: &str) -> Vec<Value> {
    client
        .query(
            "turn.list",
            json!({
                "user_id": OWNER,
                "conversation_id": conv,
                "include_projection": true,
            })
            .as_object(),
            None,
            None,
        )
        .unwrap()
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|turn| {
            turn["actor"].as_str() == Some("assistant")
                && turn["currentAttemptId"]
                    .as_str()
                    .is_some_and(|id| !id.is_empty())
        })
        .collect()
}

fn active_conversation_job_count(client: &StorageV2Client, conv: &str) -> usize {
    client
        .query(
            "worker_job.active.list",
            json!({
                "user_id": OWNER,
                "task_kinds": ["conversation-attempt"],
            })
            .as_object(),
            None,
            None,
        )
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .filter(|job| {
            job["conversationId"].as_str() == Some(conv)
                || job
                    .pointer("/payload/conversationId")
                    .and_then(Value::as_str)
                    == Some(conv)
        })
        .count()
}

fn settle_assistant_turn(client: &StorageV2Client, conv: &str, output_turn: &Value) {
    let turn_id = output_turn["turnId"].as_str().unwrap().to_owned();
    let attempt_id = output_turn["currentAttemptId"].as_str().unwrap().to_owned();
    let job = claim_next_worker_job(
        client,
        "queue-row-identity-worker",
        &["conversation-attempt"],
        now_unix_ms(),
        30_000,
        &format!("claim-{attempt_id}"),
    )
    .unwrap();
    let task_id = job["taskId"].as_str().unwrap().to_owned();
    assert_eq!(task_id, format!("conversation-attempt:{attempt_id}"));
    let claim = WorkerClaim::from_job_document(&job, "queue-row-identity-worker").unwrap();
    start_attempt(
        client,
        OWNER,
        &attempt_id,
        &task_id,
        &claim,
        None,
        &format!("start-{attempt_id}"),
    )
    .unwrap();
    let turn_doc = read_turn_record(client, OWNER, conv, &turn_id).unwrap();
    let base_revision = turn_doc["projectionRevision"].as_u64().unwrap();
    let mut events = Emitter::new(&task_id, &attempt_id);
    let done_event = events
        .emit(
            "done",
            json!({"finishReason": "stop", "model": "test-model"}),
        )
        .unwrap();
    let settled = client
        .command(
            "turn.event.record",
            json!({
                "attempt_id": attempt_id,
                "user_id": OWNER,
                "task_id": task_id,
                "worker_claim": claim.to_json(),
                "terminal": true,
                "status": "completed",
                "event_type": "terminal_settlement",
                "error": Value::Null,
                "settlement": {
                    "outcome": "completed",
                    "cause": "submitted",
                    "resumeOptions": [],
                },
                "task_event": {
                    "task_id": task_id,
                    "sequence": 1,
                    "user_id": OWNER,
                    "event": done_event,
                },
                "projection_patch": {
                    "version": 1,
                    "baseRevision": base_revision,
                    "targetRevision": base_revision + 1,
                    "operations": [{
                        "op": "set",
                        "path": [],
                        "value": turn_doc["projection"],
                    }],
                },
            })
            .as_object(),
            Some(&format!("settle-{attempt_id}")),
            None,
        )
        .unwrap();
    assert_eq!(settled["applied"], true, "turn must settle: {settled}");
    assert!(
        finish_worker_job(client, &task_id, &claim, "succeeded", json!({})).is_some(),
        "settled worker job must close"
    );
}

fn manual_create_pair(
    client: &StorageV2Client,
    conv: &str,
    text: &str,
    command_id: &str,
    receipt_cmd: &str,
) -> Value {
    let mut input_projection = json!({
        "role": "user",
        "content": text,
        "timestamp": now_unix_ms() as i64,
        "_msgId": command_id,
        "_isVirtualUser": true,
        "origin": {"blockId": "origin", "initiator": "proactive"},
    })
    .as_object()
    .unwrap()
    .clone();
    tofu_contracts::turn_steer::enforce_turn_projection_wire_contract(&mut input_projection);
    client
        .command(
            "turn.create_pair",
            json!({
                "conversation_id": conv,
                "user_id": OWNER,
                "command_id": command_id,
                "lane_id": "main",
                "actor": "assistant",
                "kind": "reply",
                "input_actor": "virtual_user",
                "input_kind": "input",
                "input_projection": Value::Object(input_projection),
                "dispatch_worker": true,
                "dispatch_mode": tofu_contracts::conversation_dispatch::CONVERSATION_EXECUTOR_DISPATCH_MODE,
                "require_lane_idle": true,
                "reject_if_human_queued": false,
                "config": {"model": "test-model"},
            })
            .as_object(),
            Some(receipt_cmd),
            None,
        )
        .unwrap()
}

#[test]
fn queue_drain_isolates_same_ms_same_field_reused_queue_ids_on_every_backend() {
    for backend in [TestBackend::TofuDb, TestBackend::Sqlite] {
        let root = test_root(&format!("{backend:?}-reuse"));
        let authority = TestAuthority::start(backend, &root);
        let client = authority.client();
        let wake_hits = Arc::new(AtomicUsize::new(0));
        let outbox_hits = Arc::new(AtomicUsize::new(0));
        let ctx = test_serve_context(
            Arc::clone(&client),
            root.clone(),
            OWNER,
            Arc::clone(&wake_hits),
            Arc::clone(&outbox_hits),
        );
        let conv_a = "conv-row-id-a";
        let conv_b = "conv-row-id-b";
        create_conversation(&client, conv_a);
        create_conversation(&client, conv_b);
        let queue_id = "lead-inbox-wake:shared-row";
        let text = "[Lead Inbox Wake]\nReview pending Lead Inbox items.";
        let tab_ms = now_unix_ms() as i64;

        enqueue_fixed_row(
            &authority,
            &client,
            conv_a,
            queue_id,
            text,
            tab_ms,
            "row-id-enq-a1",
        );
        assert_eq!(
            drain_next_queued_turn(&ctx, conv_a, &Map::new()),
            QueueDrainOutcome::Dispatched,
            "{backend:?}: first wake drains"
        );
        assert!(
            queue_rows(&client, conv_a).is_empty(),
            "{backend:?}: first wake row must finalize"
        );
        let turns_a1 = assistant_turns(&client, conv_a);
        assert_eq!(turns_a1.len(), 1, "{backend:?}: {turns_a1:?}");

        // Same deterministic queue ID, same millisecond timestamp and
        // byte-identical fields, but a different conversation: the new row
        // instance must create/finalize its own Turn.
        enqueue_fixed_row(
            &authority,
            &client,
            conv_b,
            queue_id,
            text,
            tab_ms,
            "row-id-enq-b1",
        );
        assert_eq!(
            drain_next_queued_turn(&ctx, conv_b, &Map::new()),
            QueueDrainOutcome::Dispatched,
            "{backend:?}: reused queue id in another conversation drains"
        );
        assert!(
            queue_rows(&client, conv_b).is_empty(),
            "{backend:?}: reused-id row in another conversation must finalize"
        );
        let turns_b1 = assistant_turns(&client, conv_b);
        assert_eq!(turns_b1.len(), 1, "{backend:?}: {turns_b1:?}");
        assert_ne!(
            turns_a1[0]["currentAttemptId"], turns_b1[0]["currentAttemptId"],
            "{backend:?}: cross-conversation same-ms row must not replay"
        );

        // Same conversation cycles again in the same millisecond with the
        // same deterministic queue ID and identical fields.
        settle_assistant_turn(&client, conv_a, &turns_a1[0]);
        enqueue_fixed_row(
            &authority,
            &client,
            conv_a,
            queue_id,
            text,
            tab_ms,
            "row-id-enq-a2",
        );
        assert_eq!(
            drain_next_queued_turn(&ctx, conv_a, &Map::new()),
            QueueDrainOutcome::Dispatched,
            "{backend:?}: second same-ms cycle drains a fresh turn"
        );
        assert!(
            queue_rows(&client, conv_a).is_empty(),
            "{backend:?}: second same-ms row must finalize"
        );
        let turns_a2 = assistant_turns(&client, conv_a);
        assert_eq!(
            turns_a2.len(),
            2,
            "{backend:?}: second cycle must create a fresh output Turn: {turns_a2:?}"
        );
        let second_attempt = turns_a2
            .iter()
            .find(|turn| turn["currentAttemptId"] != turns_a1[0]["currentAttemptId"])
            .expect("second cycle must pair a new attempt");
        assert_ne!(
            turns_a1[0]["currentAttemptId"], second_attempt["currentAttemptId"],
            "{backend:?}: same-ms identical row must not replay the settled attempt"
        );
        drop(ctx);
        drop(client);
        drop(authority);
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[test]
fn queue_drain_recovers_lost_response_takeover_and_legacy_old_command_on_every_backend() {
    for backend in [TestBackend::TofuDb, TestBackend::Sqlite] {
        let root = test_root(&format!("{backend:?}-recover"));
        let authority = TestAuthority::start(backend, &root);
        let client = authority.client();
        let wake_hits = Arc::new(AtomicUsize::new(0));
        let outbox_hits = Arc::new(AtomicUsize::new(0));
        let ctx = test_serve_context(
            Arc::clone(&client),
            root.clone(),
            OWNER,
            Arc::clone(&wake_hits),
            Arc::clone(&outbox_hits),
        );
        let tab_ms = now_unix_ms() as i64;
        let text = "[Lead Inbox Wake]\nRecovery cycle.";

        // 1. Committed Turn pair with a lost response: retry must replay the
        // same row-scoped command instead of creating a second Turn.
        let conv_lost = "conv-row-id-lost";
        create_conversation(&client, conv_lost);
        enqueue_fixed_row(
            &authority,
            &client,
            conv_lost,
            "row-id:lost",
            text,
            tab_ms,
            "lost-enqueue",
        );
        let leased = client
            .command(
                "queue.dequeue",
                json!({
                    "user_id": OWNER,
                    "conv_id": conv_lost,
                    "now_ms": tab_ms + 1,
                    "lease_ms": 30_000,
                })
                .as_object(),
                Some("lost-manual-dequeue"),
                None,
            )
            .unwrap();
        let (lost_scope, has_row_identity) = queue_row_instance_scope(&leased, conv_lost);
        assert!(
            has_row_identity,
            "{backend:?}: new rows must carry a persisted identity: {leased}"
        );
        let lost_command_id =
            queue_row_drain_command_id(OWNER, conv_lost, "row-id:lost", &lost_scope);
        let lost_pair = manual_create_pair(
            &client,
            conv_lost,
            text,
            &lost_command_id,
            "lost-response-create",
        );
        assert_eq!(lost_pair["idempotentReplay"], json!(false), "{lost_pair}");
        let lost_attempt_id = lost_pair["attempt"]["attemptId"]
            .as_str()
            .unwrap()
            .to_owned();
        client
            .command(
                "queue.lease.release",
                json!({"user_id": OWNER, "queue_id": "row-id:lost"}).as_object(),
                Some("lost-release-lease"),
                None,
            )
            .unwrap();
        assert_eq!(
            drain_next_queued_turn(&ctx, conv_lost, &Map::new()),
            QueueDrainOutcome::Dispatched,
            "{backend:?}: lost-response retry replays and finalizes"
        );
        assert!(
            queue_rows(&client, conv_lost).is_empty(),
            "{backend:?}: lost-response row must finalize"
        );
        let lost_turns = assistant_turns(&client, conv_lost);
        assert_eq!(
            lost_turns.len(),
            1,
            "{backend:?}: lost-response retry must not duplicate the Turn: {lost_turns:?}"
        );
        assert_eq!(lost_turns[0]["currentAttemptId"], json!(lost_attempt_id));
        assert_eq!(
            active_conversation_job_count(&client, conv_lost),
            1,
            "{backend:?}: lost-response retry must not dispatch a duplicate worker job"
        );
        assert_eq!(
            drain_next_queued_turn(&ctx, conv_lost, &Map::new()),
            QueueDrainOutcome::Empty
        );
        assert_eq!(assistant_turns(&client, conv_lost).len(), 1);

        // 2. Lease expiry takeover after a timeout before commit.
        let conv_timeout = "conv-row-id-timeout";
        create_conversation(&client, conv_timeout);
        enqueue_fixed_row(
            &authority,
            &client,
            conv_timeout,
            "row-id:timeout",
            text,
            tab_ms,
            "timeout-enqueue",
        );
        let leased_timeout = client
            .command(
                "queue.dequeue",
                json!({
                    "user_id": OWNER,
                    "conv_id": conv_timeout,
                    "now_ms": now_unix_ms(),
                    "lease_ms": 5,
                })
                .as_object(),
                Some("timeout-manual-dequeue"),
                None,
            )
            .unwrap();
        assert_eq!(leased_timeout["queueId"], "row-id:timeout");
        thread::sleep(Duration::from_millis(20));
        assert_eq!(
            drain_next_queued_turn(&ctx, conv_timeout, &Map::new()),
            QueueDrainOutcome::Dispatched,
            "{backend:?}: expired-lease takeover drains"
        );
        assert!(queue_rows(&client, conv_timeout).is_empty());
        let timeout_turns = assistant_turns(&client, conv_timeout);
        assert_eq!(timeout_turns.len(), 1, "{backend:?}: {timeout_turns:?}");
        assert_eq!(
            drain_next_queued_turn(&ctx, conv_timeout, &Map::new()),
            QueueDrainOutcome::Empty
        );
        assert_eq!(assistant_turns(&client, conv_timeout).len(), 1);

        // 3. Pre-upgrade row with no persisted identity whose old command
        // already committed a Turn pair but lost its response.
        if matches!(backend, TestBackend::Sqlite) {
            for (conv, committed) in [
                ("conv-row-id-legacy-committed", true),
                ("conv-row-id-legacy-fresh", false),
            ] {
                create_conversation(&client, conv);
                let queue_id = format!("legacy:{conv}");
                enqueue_fixed_row(
                    &authority,
                    &client,
                    conv,
                    &queue_id,
                    text,
                    tab_ms,
                    &format!("legacy-enq-{committed}"),
                );
                authority.raw_sql(
                    "UPDATE storage_queue_items SET row_instance_id = '' WHERE id = ? AND user_id = ?",
                    &[
                        SqlValue::Text(queue_id.clone()),
                        SqlValue::Integer(OWNER as i64),
                    ],
                );
                let legacy_command_id = format!("queue-drain:{queue_id}");
                let legacy_attempt = if committed {
                    // Old drain committed `turn.create_pair` under the
                    // legacy command ID and the response was lost.
                    let leased = client
                        .command(
                            "queue.dequeue",
                            json!({
                                "user_id": OWNER,
                                "conv_id": conv,
                                "now_ms": now_unix_ms(),
                                "lease_ms": 30_000,
                            })
                            .as_object(),
                            Some(&format!("legacy-manual-dequeue-{conv}")),
                            None,
                        )
                        .unwrap();
                    assert!(
                        leased.get("rowInstanceId").is_none(),
                        "{backend:?}: legacy row must stay identityless: {leased}"
                    );
                    let pair = manual_create_pair(
                        &client,
                        conv,
                        text,
                        &legacy_command_id,
                        &format!("legacy-old-pair-{conv}"),
                    );
                    client
                        .command(
                            "queue.lease.release",
                            json!({"user_id": OWNER, "queue_id": queue_id}).as_object(),
                            Some(&format!("legacy-release-{conv}")),
                            None,
                        )
                        .unwrap();
                    Some(pair["attempt"]["attemptId"].as_str().unwrap().to_owned())
                } else {
                    None
                };
                assert_eq!(
                    drain_next_queued_turn(&ctx, conv, &Map::new()),
                    QueueDrainOutcome::Dispatched,
                    "{backend:?}: legacy row drains without duplicating its Turn"
                );
                assert!(
                    queue_rows(&client, conv).is_empty(),
                    "{backend:?}: legacy row must finalize"
                );
                let legacy_turns = assistant_turns(&client, conv);
                assert_eq!(legacy_turns.len(), 1, "{backend:?}: {legacy_turns:?}");
                if let Some(attempt_id) = legacy_attempt {
                    assert_eq!(
                        legacy_turns[0]["currentAttemptId"],
                        json!(attempt_id),
                        "{backend:?}: old committed attempt must replay, not duplicate"
                    );
                }
                assert_eq!(
                    drain_next_queued_turn(&ctx, conv, &Map::new()),
                    QueueDrainOutcome::Empty
                );
                assert_eq!(assistant_turns(&client, conv).len(), 1);
            }
        }
        drop(ctx);
        drop(client);
        drop(authority);
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[test]
fn queue_drain_keeps_row_identity_across_authority_restart_on_every_backend() {
    for backend in [TestBackend::TofuDb, TestBackend::Sqlite] {
        let root = test_root(&format!("{backend:?}-restart"));
        let conv = "conv-row-id-restart";
        let tab_ms = now_unix_ms() as i64;
        {
            let authority = TestAuthority::start(backend, &root);
            let client = authority.client();
            create_conversation(&client, conv);
            enqueue_fixed_row(
                &authority,
                &client,
                conv,
                "row-id:restart",
                "[Lead Inbox Wake]\nRestart cycle.",
                tab_ms,
                "restart-enqueue",
            );
        }
        let authority = TestAuthority::start(backend, &root);
        let client = authority.client();
        let wake_hits = Arc::new(AtomicUsize::new(0));
        let outbox_hits = Arc::new(AtomicUsize::new(0));
        let ctx = test_serve_context(
            Arc::clone(&client),
            root.clone(),
            OWNER,
            Arc::clone(&wake_hits),
            Arc::clone(&outbox_hits),
        );
        assert_eq!(
            drain_next_queued_turn(&ctx, conv, &Map::new()),
            QueueDrainOutcome::Dispatched,
            "{backend:?}: drain after restart dispatches the persisted row"
        );
        assert!(
            queue_rows(&client, conv).is_empty(),
            "{backend:?}: persisted row finalizes after restart"
        );
        assert_eq!(assistant_turns(&client, conv).len(), 1);
        assert_eq!(
            drain_next_queued_turn(&ctx, conv, &Map::new()),
            QueueDrainOutcome::Empty,
            "{backend:?}: another drain must not duplicate the Turn"
        );
        assert_eq!(assistant_turns(&client, conv).len(), 1);
        drop(ctx);
        drop(client);
        drop(authority);
        let _ = std::fs::remove_dir_all(&root);
    }
}
