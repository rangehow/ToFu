//! The adapter's public storage boundary, using P3a framing and real TofuDB.
//! The host projection remains a fixture, not rich Turn projection parity.

// This adapter uses a subset of the storage client's transport fault fixture.
#[allow(dead_code)]
#[path = "../../tofu-storage-client/tests/fake_daemon/mod.rs"]
mod fake_daemon;

use fake_daemon::{Action, FakeDaemon};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tofu_core_rs::engine::ports::{DurableStore, StoreError};
use tofu_core_rs::engine::storage_v2::{
    retire_attempt_interrupted, CheckpointArchive, PreparedTurnEvent, SteerRequeue,
    StorageIdentity, StorageProjection, StorageV2DurableStore,
};
use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

struct Projection(AtomicU64, u64);
impl StorageProjection for Projection {
    fn prepare(
        &self,
        _: &StorageIdentity,
        event: &Value,
        terminal: Option<&Value>,
    ) -> Result<PreparedTurnEvent, StoreError> {
        Ok(PreparedTurnEvent {
            base_revision: self.1 + event["seq"].as_u64().unwrap_or(1).saturating_sub(1),
            projection: json!({"content": "host-owned", "toolRounds": [{"opaque": true}]})
                .as_object()
                .unwrap()
                .clone(),
            patch_operations: None,
            segments_stable: false,
            status: if terminal.is_some() {
                "completed"
            } else {
                "running"
            }
            .into(),
            settlement: json!({}).as_object().unwrap().clone(),
            error: Value::Null,
            event_type: if terminal.is_some() {
                "terminal_settlement"
            } else {
                "projection_updated"
            }
            .into(),
            event_payload: json!({"updateKind": event["type"]})
                .as_object()
                .unwrap()
                .clone(),
            sequence: event["seq"]
                .as_u64()
                .unwrap_or_else(|| self.0.fetch_add(1, Ordering::SeqCst)),
            // Fixed post-cutover timestamp so idempotent replays remain byte-identical
            // without falling before TofuDB's sync retention locator cutoff.
            now_ms: 1_800_000_000_000,
        })
    }
}
#[derive(Default)]
struct Requeue(Mutex<Vec<(Value, String)>>);
impl SteerRequeue for Requeue {
    fn confirm(&self, _: &StorageIdentity, _: &[Value]) -> Result<(), StoreError> {
        Ok(())
    }
    fn requeue(
        &self,
        _: &StorageIdentity,
        record: &Value,
        command: &str,
    ) -> Result<(), StoreError> {
        self.0
            .lock()
            .unwrap()
            .push((record.clone(), command.into()));
        Ok(())
    }
}
fn identity() -> StorageIdentity {
    StorageIdentity {
        owner_user_id: 7,
        conversation_id: "conv".into(),
        task_id: "task".into(),
        turn_id: "turn".into(),
        attempt_id: "attempt".into(),
    }
}
fn store(daemon: &FakeDaemon, requeue: Arc<Requeue>) -> StorageV2DurableStore {
    let client = Arc::new(
        StorageV2Client::new(ClientConfig::new(
            "127.0.0.1",
            daemon.port,
            b"0123456789abcdef0123456789abcdef",
            7,
            Some(1),
        ))
        .unwrap(),
    );
    client.set_write_redactor(Arc::new(KnownCredentialRedactor::build([(
        "GITHUB_TOKEN",
        Some("secret-value-0123456789"),
    )])));
    StorageV2DurableStore::new(
        client,
        identity(),
        CheckpointArchive {
            archive_id: "archive".into(),
            created_at_ms: 100,
        },
        Arc::new(Projection(AtomicU64::new(100), 0)),
        requeue,
    )
    .unwrap()
}
fn event(seq: u64) -> Value {
    json!({"type": "round_start", "roundNum": 1, "seq": seq, "taskId": "task", "attemptId": "attempt"})
}

#[test]
fn owner_request_source_reads_the_parent_human_turn_not_the_reply_turn() {
    let daemon = FakeDaemon::start(|seen, _| match seen.operation.as_str() {
        "turn.get" => {
            let turn_id = seen.payload["turn_id"].as_str().unwrap_or("");
            Action::Ok(if turn_id == "owner-turn" {
                json!({
                    "turnId": "owner-turn",
                    "conversationId": "conv",
                    "actor": "human",
                    "user_id": 7,
                    "projection": {
                        "role": "user",
                        "content": "fix the welcome icons",
                        "origin": {"initiator": "human"}
                    }
                })
            } else {
                json!({
                    "turnId": turn_id,
                    "conversationId": "conv",
                    "actor": "assistant",
                    "parentTurnId": "owner-turn",
                    "projection": {}
                })
            })
        }
        _ => Action::Ok(json!({})),
    });
    let client = StorageV2Client::new(ClientConfig::new(
        "127.0.0.1",
        daemon.port,
        b"0123456789abcdef0123456789abcdef",
        7,
        Some(1),
    ))
    .unwrap();
    let reply = json!({
        "turnId": "reply-turn",
        "conversationId": "conv",
        "actor": "assistant",
        "parentTurnId": "owner-turn",
        "projection": {}
    });
    let source =
        tofu_core_rs::engine::storage_v2::resolve_owner_request_source(&client, 7, "conv", &reply)
            .expect("owner request source");
    assert_eq!(source["turnId"], "owner-turn");
    assert!(source.get("steerId").is_none());
    let seen = daemon.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].operation, "turn.get");
    assert_eq!(seen[0].payload["conversation_id"], "conv");
    assert_eq!(seen[0].payload["turn_id"], "owner-turn");

    // A nonhuman notice parent without a delivered human steer produces no owner source.
    let notice_daemon = FakeDaemon::start(|seen, _| match seen.operation.as_str() {
        "turn.get" => Action::Ok(json!({
            "turnId": "notice-turn",
            "conversationId": "conv",
            "actor": "virtual_user",
            "projection": {
                "role": "user",
                "content": "[Watchdog Notice]",
                "origin": {"initiator": "proactive"}
            }
        })),
        _ => Action::Ok(json!({})),
    });
    let notice_client = StorageV2Client::new(ClientConfig::new(
        "127.0.0.1",
        notice_daemon.port,
        b"0123456789abcdef0123456789abcdef",
        7,
        Some(1),
    ))
    .unwrap();
    let notice_reply = json!({
        "turnId": "notice-reply",
        "conversationId": "conv",
        "actor": "assistant",
        "parentTurnId": "notice-turn",
        "projection": {}
    });
    assert!(
        tofu_core_rs::engine::storage_v2::resolve_owner_request_source(
            &notice_client,
            7,
            "conv",
            &notice_reply
        )
        .is_none()
    );
}

#[test]
fn terminal_and_full_host_projection_are_one_command_and_refusal_is_not_ack() {
    let daemon = FakeDaemon::start(|_, index| {
        Action::Ok(json!({"applied": index > 1, "task_event_count": 1}))
    });
    let store = store(&daemon, Arc::new(Requeue::default()));
    let terminal = json!({"type": "done", "finishReason": "stop"});
    let summary = json!({"turnId": "turn", "attemptId": "attempt", "status": "done", "content": "small-summary"});
    let error = store.settle_terminal(&terminal, &summary).unwrap_err();
    assert!(!error.transient && !error.not_dispatched);
    store.settle_terminal(&terminal, &summary).unwrap();
    let seen = daemon.seen();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].operation, "turn.event.record");
    assert_eq!(seen[0].command_id, seen[1].command_id);
    assert_eq!(seen[0].payload, seen[1].payload);
    assert_eq!(
        seen[0].payload["projection_patch"]["operations"][0]["value"]["content"],
        "host-owned"
    );
    assert_eq!(seen[0].payload["task_event"]["event"], terminal);
    assert_eq!(seen[0].payload["terminal"], true);
    assert_eq!(seen[0].payload["user_id"], 7);
}

#[test]
fn interrupted_attempt_settlement_always_advertises_regenerate() {
    for cause in ["server_restart", "user_abort"] {
        let daemon = FakeDaemon::start(|seen, _| match seen.operation.as_str() {
            "turn.event.record" => Action::Ok(json!({"applied": true, "task_event_count": 1})),
            other => panic!("unexpected operation {other}"),
        });
        let client = StorageV2Client::new(ClientConfig::new(
            "127.0.0.1",
            daemon.port,
            b"0123456789abcdef0123456789abcdef",
            7,
            Some(1),
        ))
        .unwrap();
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::build([(
            "GITHUB_TOKEN",
            Some("secret-value-0123456789"),
        )])));
        let ack = retire_attempt_interrupted(
            &client,
            &identity(),
            3,
            json!({"content": "", "thinking": "", "toolRounds": []})
                .as_object()
                .unwrap()
                .clone(),
            1,
            cause,
            1_800_000_000_000,
            None,
            &format!("retire-{cause}"),
        )
        .unwrap();
        assert_eq!(ack["applied"], true, "{ack}");
        let seen = daemon.seen();
        assert_eq!(seen.len(), 1);
        let options = seen[0].payload["settlement"]["resumeOptions"]
            .as_array()
            .unwrap();
        let operations: Vec<&str> = options
            .iter()
            .map(|option| option["operation"].as_str().unwrap())
            .collect();
        assert_eq!(
            operations,
            vec!["continue", "checkpoint_resume", "regenerate"],
            "cause={cause}"
        );
        assert_eq!(
            options.last().unwrap()["anchor"],
            json!({"type": "turn_start"})
        );
    }
}

#[test]
fn structural_batch_is_one_atomic_operation_and_barriers_stay_separate() {
    let daemon = FakeDaemon::start(|seen, _| {
        if seen.operation == "turn.event.record_batch" {
            Action::Ok(
                json!([{"applied": true, "task_event_count": 1}, {"applied": true, "task_event_count": 1}]),
            )
        } else {
            Action::Ok(json!({"applied": true, "task_event_count": 1}))
        }
    });
    let store = store(&daemon, Arc::new(Requeue::default()));
    store.record_events(&[event(1), event(2)]).unwrap();
    let intent = json!({"type": "tool_effect", "roundNum": 1, "toolName": "write_file", "toolCallId": "call", "executionEffect": {"operationId": "operation", "state": "entered", "recovery": "reconcile", "scope": "attempt"}});
    store.commit_tool_intent(&intent).unwrap();
    assert!(store.record_events(&[event(3), intent]).is_err());
    let seen = daemon.seen();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].operation, "turn.event.record_batch");
    assert_eq!(seen[0].payload["entries"][1]["task_event"]["sequence"], 2);
    assert_eq!(seen[1].operation, "turn.event.record");
}

/// Deterministic high-entropy text no block codec shrinks much.
fn noise_text(state: &mut u64, bytes: usize) -> String {
    const SYMBOLS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    (0..bytes)
        .map(|_| {
            *state ^= *state << 13;
            *state ^= *state >> 7;
            *state ^= *state << 17;
            char::from(SYMBOLS[((*state >> 24) & 63) as usize])
        })
        .collect()
}

#[test]
fn structural_batch_refused_for_size_is_bisected_in_order_with_sequences() {
    const REFUSAL: &str =
        "Turn event batch exceeds one ordinary commit; record fewer entries per batch";
    let daemon = FakeDaemon::start(|seen, _| {
        if seen.operation == "turn.event.record_batch" {
            let count = seen.payload["entries"].as_array().unwrap().len();
            if count > 2 {
                return Action::Error("database_resource_exhausted", REFUSAL, false);
            }
            Action::Ok(Value::Array(
                (0..count)
                    .map(|_| json!({"applied": true, "task_event_count": 1}))
                    .collect(),
            ))
        } else {
            Action::Ok(json!({"applied": true, "task_event_count": 1}))
        }
    });
    let store = store(&daemon, Arc::new(Requeue::default()));
    let events: Vec<_> = (1..=5).map(event).collect();
    let sequences = store.record_event_sequences(&events).unwrap();
    assert_eq!(sequences, Some((1..=5).collect::<Vec<_>>()));
    let recorded: Vec<Vec<u64>> = daemon
        .seen()
        .iter()
        .filter_map(|seen| match seen.operation.as_str() {
            "turn.event.record_batch" => {
                let entries = seen.payload["entries"].as_array().unwrap();
                (entries.len() <= 2).then(|| {
                    entries
                        .iter()
                        .map(|entry| entry["task_event"]["sequence"].as_u64().unwrap())
                        .collect()
                })
            }
            "turn.event.record" => Some(vec![seen.payload["task_event"]["sequence"]
                .as_u64()
                .unwrap()]),
            _ => None,
        })
        .collect();
    assert_eq!(
        recorded,
        vec![vec![1, 2], vec![3], vec![4, 5]],
        "the refused batch must split in FIFO order into compliant commits"
    );
}

#[test]
fn checkpoint_pending_create_precedes_atomic_view_and_receipt_update() {
    let daemon = FakeDaemon::start(|seen, _| {
        Action::Ok(match seen.operation.as_str() {
            "compaction_archive.create" => json!({"created": true, "archiveId": "archive"}),
            "compaction_archive.update_summary" => json!({"updated": true}),
            _ => panic!("unexpected operation"),
        })
    });
    let store = store(&daemon, Arc::new(Requeue::default()));
    let checkpoint = json!({"turnId": "turn", "attemptId": "attempt", "status": "completed", "implementation": "suspended_working_context", "trigger": "checkpoint", "resumeWitness": {"version": 1, "turnId": "turn"}, "postMessages": [{"role": "user", "content": "secret-value-0123456789"}]});
    store.save_checkpoint(&checkpoint).unwrap();
    store.save_checkpoint(&checkpoint).unwrap();
    let seen = daemon.seen();
    // Round 1 creates pending archive then atomically updates view + receipt;
    // subsequent rounds on the same bound attempt skip redundant `create` and
    // retain deterministic command_id idempotency on `update_summary`.
    assert_eq!(seen.len(), 3);
    assert_eq!(seen[0].operation, "compaction_archive.create");
    assert_eq!(seen[1].operation, "compaction_archive.update_summary");
    assert_eq!(seen[2].operation, "compaction_archive.update_summary");
    assert_eq!(seen[0].payload["receipt"]["status"], "pending");
    assert_eq!(seen[1].payload["receipt"]["status"], "completed");
    assert!(seen[1].payload["receipt"].get("postMessages").is_none());
    assert!(!seen[1]
        .payload
        .to_string()
        .contains("secret-value-0123456789"));
    assert_eq!(seen[1].command_id, seen[2].command_id);
    // A fresh store for the same attempt (e.g. crash recovery) produces the
    // exact same deterministic create/update command_ids.
    let recovered = self::store(&daemon, Arc::new(Requeue::default()));
    recovered.save_checkpoint(&checkpoint).unwrap();
    let seen = daemon.seen();
    assert_eq!(seen.len(), 5);
    assert_eq!(seen[0].command_id, seen[3].command_id);
    assert_eq!(seen[1].command_id, seen[4].command_id);
}

#[test]
fn reads_committed_steers_and_requeues_original_author_with_stable_id() {
    let record = json!({"blockId": "injection:user-steer:command", "deliveryState": "pending", "author": {"actor": "human", "text": "original"}, "previews": [{"text": "original", "images": [{"opaque": true}]}]});
    let original = record.clone();
    let daemon = FakeDaemon::start(move |_, _| {
        Action::Ok(
            json!({"currentAttemptId": "attempt", "projection": {"_userSteerInjects": [record]}}),
        )
    });
    let requeue = Arc::new(Requeue::default());
    let store = store(&daemon, requeue.clone());
    assert_eq!(store.take_steers().unwrap(), vec![original.clone()]);
    store
        .requeue_steers(&[
            json!({"blockId": "injection:user-steer:command", "deliveryState": "queued"}),
        ])
        .unwrap();
    assert_eq!(
        requeue.0.lock().unwrap()[0],
        (
            original,
            "steer-requeue:injection:user-steer:command".into()
        )
    );
    assert!(daemon
        .seen()
        .iter()
        .all(|seen| seen.operation == "turn.get"));
}

#[test]
fn foreign_events_are_rejected_before_transport() {
    let daemon = FakeDaemon::start(|_, _| panic!("must not dispatch"));
    let store = store(&daemon, Arc::new(Requeue::default()));
    let mut foreign = event(1);
    foreign["attemptId"] = json!("foreign");
    assert!(store.record_events(&[foreign]).unwrap_err().not_dispatched);
    assert!(daemon.seen().is_empty());
}

#[cfg(unix)]
#[cfg(unix)]
#[path = "support/engine_recovery.rs"]
mod scratch_recovery;

#[cfg(unix)]
mod real_authority {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::os::unix::net::UnixStream;
    use std::path::PathBuf;
    use std::thread::JoinHandle;
    use std::time::{SystemTime, UNIX_EPOCH};
    use tofu_db::daemon::{serve_supervised, DaemonConfig};
    use tofu_db::engine::Engine;

    pub(super) struct Daemon {
        pub(super) root: PathBuf,
        lease: Option<UnixStream>,
        worker: Option<JoinHandle<()>>,
        pub(super) port: u16,
    }
    impl Daemon {
        pub(super) fn start() -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(1);
            let seq = COUNTER.fetch_add(1, Ordering::SeqCst);
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root = std::env::temp_dir().join(format!(
                "engine-storage-v2-{}-{seq}-{nonce}",
                std::process::id()
            ));
            let db = root.join("db");
            std::fs::create_dir_all(&root).unwrap();
            drop(Engine::initialize(&db).unwrap());
            let config = DaemonConfig::new(
                &db,
                7,
                Some(1),
                &mut b"0123456789abcdef0123456789abcdef".to_vec(),
            )
            .unwrap();
            let (lease, reader) = UnixStream::pair().unwrap();
            let (ready, mut writer) = UnixStream::pair().unwrap();
            let worker = std::thread::spawn(move || {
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
        pub(super) fn client(&self) -> Arc<StorageV2Client> {
            fixture_client(self.port)
        }
    }

    pub(super) fn fixture_client(port: u16) -> Arc<StorageV2Client> {
        let client = Arc::new(
            StorageV2Client::new(ClientConfig::new(
                "127.0.0.1",
                port,
                b"0123456789abcdef0123456789abcdef",
                7,
                Some(1),
            ))
            .unwrap(),
        );
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
        client
    }
    impl Drop for Daemon {
        fn drop(&mut self) {
            self.lease.take();
            if let Some(worker) = self.worker.take() {
                worker.join().unwrap();
            }
            std::fs::remove_dir_all(&self.root).unwrap();
        }
    }
    pub(super) fn command(
        client: &StorageV2Client,
        operation: &str,
        payload: Value,
        id: &str,
    ) -> Value {
        client
            .command(operation, payload.as_object(), Some(id), None)
            .unwrap()
    }

    #[test]
    fn real_storage_commits_events_checkpoint_and_terminal_projection() {
        let daemon = Daemon::start();
        let client = daemon.client();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let pair = command(
            &client,
            "turn.create_pair",
            json!({
                "conversation_id": "real-conversation", "user_id": 7, "command_id": "create-real-pair",
                "input_projection": {"content": "synthetic input"}, "config": {"model": "fixture"},
                "now": now, "conversation_defaults": {"allowCreate": true, "title": "storage binding", "createdAt": now, "settings": {}},
            }),
            "create-real-pair",
        );
        let attempt = pair["attempt"]["attemptId"].as_str().unwrap().to_owned();
        let turn = pair["attempt"]["turnId"].as_str().unwrap().to_owned();
        command(
            &client,
            "turn.attempt.bind",
            json!({"attempt_id": attempt, "task_id": "task", "user_id": 7}),
            "bind-real-attempt",
        );
        let identity = StorageIdentity {
            owner_user_id: 7,
            conversation_id: "real-conversation".into(),
            task_id: "task".into(),
            turn_id: turn.clone(),
            attempt_id: attempt.clone(),
        };
        let head = client
            .query(
                "turn.get",
                json!({
                    "conversation_id": "real-conversation", "turn_id": turn, "user_id": 7,
                })
                .as_object(),
                None,
                None,
            )
            .unwrap();
        let base_revision = head["projectionRevision"].as_u64().unwrap();
        let store = StorageV2DurableStore::new(
            client.clone(),
            identity,
            CheckpointArchive {
                archive_id: "real-checkpoint".into(),
                created_at_ms: 100,
            },
            Arc::new(Projection(AtomicU64::new(100), base_revision)),
            Arc::new(Requeue::default()),
        )
        .unwrap();
        let events = [
            json!({"type": "round_start", "roundNum": 1, "seq": 1}),
            json!({"type": "round_end", "roundNum": 1, "reason": "complete", "seq": 2}),
        ];
        let initial_revision = store.read_turn().unwrap()["projectionRevision"].clone();
        assert!(store
            .record_events(&[
                events[0].clone(),
                json!({"type": "round_start", "roundNum": 2, "seq": 3})
            ])
            .is_err());
        assert_eq!(
            store.read_turn().unwrap()["projectionRevision"],
            initial_revision
        );
        assert!(store
            .read_task_events(0, 100)
            .unwrap()
            .as_array()
            .unwrap()
            .is_empty());
        store.record_events(&events).unwrap();
        let checkpoint = json!({"turnId": turn, "attemptId": attempt, "status": "completed", "implementation": "suspended_working_context", "trigger": "checkpoint", "resumeWitness": {"version": 1, "turnId": turn}, "postMessages": [{"role": "user", "content": "synthetic input"}]});
        store.save_checkpoint(&checkpoint).unwrap();
        let readback = store.read_checkpoint("real-checkpoint").unwrap();
        assert_eq!(readback["postMessages"], checkpoint["postMessages"]);
        assert_eq!(readback["archive"]["receipt"]["status"], "completed");
        let intent = json!({"type": "tool_effect", "seq": 3, "roundNum": 1, "toolName": "write_file", "toolCallId": "call", "executionEffect": {"operationId": "operation", "state": "entered", "recovery": "reconcile", "scope": "attempt"}});
        store.commit_tool_intent(&intent).unwrap();
        let revision = store.read_turn().unwrap()["projectionRevision"].clone();
        assert!(store.commit_tool_intent(&intent).is_err());
        assert_eq!(store.read_turn().unwrap()["projectionRevision"], revision);
        let terminal = json!({"type": "done", "finishReason": "stop", "seq": 4});
        store
            .settle_terminal(&terminal, &json!({"turnId": turn, "attemptId": attempt}))
            .unwrap();
        let settled_revision = store.read_turn().unwrap()["projectionRevision"].clone();
        store
            .settle_terminal(&terminal, &json!({"turnId": turn, "attemptId": attempt}))
            .unwrap();
        let turn = store.read_turn().unwrap();
        assert_eq!(turn["projectionRevision"], settled_revision);
        assert_eq!(turn["status"], "completed");
        assert_eq!(turn["projection"]["content"], "host-owned");
        let rows = store.read_task_events(0, 100).unwrap();
        assert_eq!(rows.as_array().unwrap().len(), 4);
        assert_eq!(rows[2]["event"]["type"], "tool_effect");
        assert_eq!(rows[3]["event"]["type"], "done");
        assert!(store
            .record_events(&[json!({"type": "round_start", "roundNum": 2, "seq": 5})])
            .is_err());
    }

    #[test]
    fn real_storage_rebases_batch_and_terminal_after_concurrent_steer_commits() {
        let daemon = Daemon::start();
        let client = daemon.client();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let pair = command(
            &client,
            "turn.create_pair",
            json!({
                "conversation_id": "steer-rebase-conv",
                "user_id": 7,
                "command_id": "create-steer-rebase-pair",
                "input_projection": {"content": "start"},
                "config": {"model": "fixture"},
                "now": now,
                "conversation_defaults": {
                    "allowCreate": true,
                    "title": "steer rebase",
                    "createdAt": now,
                    "settings": {},
                },
            }),
            "create-steer-rebase-pair",
        );
        let attempt = pair["attempt"]["attemptId"].as_str().unwrap().to_owned();
        let turn_id = pair["attempt"]["turnId"].as_str().unwrap().to_owned();
        command(
            &client,
            "turn.attempt.bind",
            json!({"attempt_id": attempt, "task_id": "task-steer-rebase", "user_id": 7}),
            "bind-steer-rebase",
        );
        let identity = StorageIdentity {
            owner_user_id: 7,
            conversation_id: "steer-rebase-conv".into(),
            task_id: "task-steer-rebase".into(),
            turn_id: turn_id.clone(),
            attempt_id: attempt.clone(),
        };
        let head = client
            .query(
                "turn.get",
                json!({
                    "conversation_id": "steer-rebase-conv",
                    "turn_id": turn_id,
                    "user_id": 7,
                })
                .as_object(),
                None,
                None,
            )
            .unwrap();
        let base_revision = head["projectionRevision"].as_u64().unwrap();
        let projection = Arc::new(tofu_core_rs::engine::serve::LiveProjection::new(
            base_revision,
            1,
            String::new(),
            String::new(),
            Vec::new(),
        ));
        let store = StorageV2DurableStore::new(
            client.clone(),
            identity,
            CheckpointArchive {
                archive_id: "steer-rebase-ckpt".into(),
                created_at_ms: now,
            },
            projection,
            Arc::new(Requeue::default()),
        )
        .unwrap();

        // Advance two revisions normally: full init + delta append_text.
        store
            .record_events(&[json!({"type": "round_start", "roundNum": 1})])
            .unwrap();
        store
            .record_events(&[json!({"type": "delta", "content": "Hello "})])
            .unwrap();

        // Concurrent steer bumps TofuDB's projectionRevision ahead of LiveProjection.
        command(
            &client,
            "turn.steer.commit",
            json!({
                "conversation_id": "steer-rebase-conv",
                "attempt_id": attempt,
                "command_id": "steer-mid-turn-1",
                "text": "Check edge case",
                "author": {"actor": "human", "text": "Check edge case"},
                "user_id": 7,
                "now": now + 10,
            }),
            "steer-mid-turn-1",
        );

        // The steer is visible in the Turn projection immediately (before any
        // model boundary or Turn settlement): transcript consumers read it live.
        let immediate = client
            .query(
                "turn.get",
                json!({
                    "conversation_id": "steer-rebase-conv",
                    "turn_id": turn_id,
                    "user_id": 7,
                    "include_projection": true,
                })
                .as_object(),
                None,
                None,
            )
            .unwrap();
        let steer_records = immediate["projection"]["_userSteerInjects"]
            .as_array()
            .expect("pending steer in turn projection immediately");
        assert_eq!(steer_records.len(), 1);
        assert_eq!(steer_records[0]["deliveryState"], "pending");
        assert_eq!(steer_records[0]["commandId"], "steer-mid-turn-1");
        assert_eq!(steer_records[0]["author"]["text"], "Check edge case");

        // Recording a 2-event batch must rebase onto the post-steer revision,
        // preserve the steer, append text cleanly, and keep future events aligned.
        store
            .record_events(&[
                json!({"type": "delta", "content": "world"}),
                json!({"type": "round_end", "roundNum": 1, "reason": "complete"}),
            ])
            .unwrap();
        let mid_turn = store.read_turn().unwrap();
        assert_eq!(mid_turn["projectionRevision"], base_revision + 5);
        assert_eq!(mid_turn["projection"]["content"], "Hello world");
        assert_eq!(
            mid_turn["projection"]["_userSteerInjects"]
                .as_array()
                .unwrap()
                .len(),
            1
        );

        // A second steer right before terminal settlement must also rebase cleanly.
        command(
            &client,
            "turn.steer.commit",
            json!({
                "conversation_id": "steer-rebase-conv",
                "attempt_id": attempt,
                "command_id": "steer-pre-terminal-2",
                "text": "One more note",
                "author": {"actor": "human", "text": "One more note"},
                "user_id": 7,
                "now": now + 20,
            }),
            "steer-pre-terminal-2",
        );
        let done = json!({"type": "done", "finishReason": "stop"});
        store
            .settle_terminal(
                &done,
                &json!({"turnId": turn_id, "attemptId": attempt, "status": "done"}),
            )
            .unwrap();

        let settled = store.read_turn().unwrap();
        assert_eq!(settled["status"], "completed");
        assert_eq!(settled["projection"]["content"], "Hello world");
        assert_eq!(
            settled["projection"]["_userSteerInjects"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        // Settled attempts must never rebase new events.
        assert!(store
            .record_events(&[json!({"type": "round_start", "roundNum": 2})])
            .is_err());
    }

    #[test]
    fn real_storage_bisects_an_oversized_event_batch_preserving_order_and_sequences() {
        let daemon = Daemon::start();
        let client = daemon.client();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let pair = command(
            &client,
            "turn.create_pair",
            json!({
                "conversation_id": "oversize-conv",
                "user_id": 7,
                "command_id": "create-oversize-pair",
                "input_projection": {"content": "start"},
                "config": {"model": "fixture"},
                "now": now,
                "conversation_defaults": {
                    "allowCreate": true,
                    "title": "oversize",
                    "createdAt": now,
                    "settings": {},
                },
            }),
            "create-oversize-pair",
        );
        let attempt = pair["attempt"]["attemptId"].as_str().unwrap().to_owned();
        let turn_id = pair["attempt"]["turnId"].as_str().unwrap().to_owned();
        command(
            &client,
            "turn.attempt.bind",
            json!({"attempt_id": attempt, "task_id": "task-oversize", "user_id": 7}),
            "bind-oversize",
        );
        let identity = StorageIdentity {
            owner_user_id: 7,
            conversation_id: "oversize-conv".into(),
            task_id: "task-oversize".into(),
            turn_id: turn_id.clone(),
            attempt_id: attempt.clone(),
        };
        let head = client
            .query(
                "turn.get",
                json!({
                    "conversation_id": "oversize-conv",
                    "turn_id": turn_id,
                    "user_id": 7,
                })
                .as_object(),
                None,
                None,
            )
            .unwrap();
        let base_revision = head["projectionRevision"].as_u64().unwrap();
        let store = StorageV2DurableStore::new(
            client.clone(),
            identity,
            CheckpointArchive {
                archive_id: "oversize-ckpt".into(),
                created_at_ms: now,
            },
            Arc::new(Projection(AtomicU64::new(100), base_revision)),
            Arc::new(Requeue::default()),
        )
        .unwrap();
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let events: Vec<_> = (1..=4)
            .map(|seq| {
                json!({
                    "type": "delta",
                    "content": noise_text(&mut state, 700 * 1024),
                    "taskId": "task-oversize",
                    "attemptId": attempt,
                    "seq": seq,
                })
            })
            .collect();
        store
            .record_events(&events)
            .expect("an oversized event batch splits into compliant commits");
        let rows = store.read_task_events(0, 100).unwrap();
        let rows = rows.as_array().unwrap();
        assert_eq!(rows.len(), 4);
        for (index, row) in rows.iter().enumerate() {
            assert_eq!(row["sequence"], index as u64 + 1);
            assert_eq!(row["event"]["type"], "delta");
            assert_eq!(row["event"]["content"], events[index]["content"]);
        }
        assert_eq!(
            store.read_turn().unwrap()["projectionRevision"],
            base_revision + 4
        );
    }

    #[test]
    fn real_storage_adopts_already_committed_event_after_lost_response() {
        let daemon = Daemon::start();
        let client = daemon.client();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let pair = command(
            &client,
            "turn.create_pair",
            json!({
                "conversation_id": "adopt-conv",
                "user_id": 7,
                "command_id": "create-adopt-pair",
                "input_projection": {"content": "start"},
                "config": {"model": "fixture"},
                "now": now,
                "conversation_defaults": {
                    "allowCreate": true,
                    "title": "adopt",
                    "createdAt": now,
                    "settings": {},
                },
            }),
            "create-adopt-pair",
        );
        let attempt = pair["attempt"]["attemptId"].as_str().unwrap().to_owned();
        let turn_id = pair["attempt"]["turnId"].as_str().unwrap().to_owned();
        command(
            &client,
            "turn.attempt.bind",
            json!({"attempt_id": attempt, "task_id": "task-adopt", "user_id": 7}),
            "bind-adopt",
        );
        let identity = StorageIdentity {
            owner_user_id: 7,
            conversation_id: "adopt-conv".into(),
            task_id: "task-adopt".into(),
            turn_id: turn_id.clone(),
            attempt_id: attempt.clone(),
        };
        let head = client
            .query(
                "turn.get",
                json!({
                    "conversation_id": "adopt-conv",
                    "turn_id": turn_id,
                    "user_id": 7,
                })
                .as_object(),
                None,
                None,
            )
            .unwrap();
        let base_revision = head["projectionRevision"].as_u64().unwrap();
        let new_store = || {
            StorageV2DurableStore::new(
                client.clone(),
                identity.clone(),
                CheckpointArchive {
                    archive_id: "adopt-ckpt".into(),
                    created_at_ms: now,
                },
                Arc::new(Projection(AtomicU64::new(100), base_revision)),
                Arc::new(Requeue::default()),
            )
            .unwrap()
        };
        let first = new_store();
        let event = json!({"type": "round_start", "roundNum": 1, "seq": 1});
        first.record_events(std::slice::from_ref(&event)).unwrap();
        let committed = first.read_turn().unwrap()["projectionRevision"]
            .as_u64()
            .unwrap();
        // Simulate a response lost after the commit: a fresh binding (empty
        // pending map) resumes at the pre-commit revision and replays the
        // identical event. The durable task row proves it already committed.
        let resumed = new_store();
        resumed.record_events(std::slice::from_ref(&event)).unwrap();
        assert_eq!(
            resumed
                .read_task_events(0, 10)
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            resumed.read_turn().unwrap()["projectionRevision"],
            json!(committed)
        );
        // Adoption resyncs the revision cursor so later events continue past
        // the committed row.
        resumed
            .record_events(&[json!({"type": "round_start", "roundNum": 2, "seq": 2})])
            .unwrap();
        assert_eq!(
            resumed.read_turn().unwrap()["projectionRevision"],
            json!(committed + 1)
        );
    }
}
