//! Retry, deadline, streaming and publication specifications of the client,
//! mirrored from `packages/tofu-storage-client/tests` and its neighbours.

mod fake_daemon;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use fake_daemon::{Action, FakeDaemon};
use serde_json::{json, Map, Value};
use tofu_storage_client::{
    Cancellation, ClientConfig, KnownCredentialRedactor, RetryNotice, RuntimeRecovery,
    StorageError, StorageObserver, StorageResult, StorageV2Client,
};

const SECRET: &[u8] = b"0123456789abcdef0123456789abcdef";

fn client(daemon: &FakeDaemon) -> StorageV2Client {
    let mut config = ClientConfig::new("127.0.0.1", daemon.port, SECRET, 7, Some(1));
    config.timeout = Duration::from_secs(5);
    StorageV2Client::new(config).unwrap()
}

fn object(value: Value) -> Map<String, Value> {
    value.as_object().unwrap().clone()
}

#[test]
fn constructor_validation_matches_the_python_client() {
    let cases = [
        (
            ClientConfig::new("10.0.0.1", 1, SECRET, 7, None),
            "storage.v2 is loopback-only",
        ),
        (
            ClientConfig::new("127.0.0.1", 1, b"short", 7, None),
            "storage.v2 secret must contain 32..256 bytes",
        ),
        (
            ClientConfig::new("127.0.0.1", 1, SECRET, 0, None),
            "storage.v2 owner/tenant IDs must be positive",
        ),
        (
            ClientConfig::new("127.0.0.1", 1, SECRET, 7, Some(0)),
            "storage.v2 owner/tenant IDs must be positive",
        ),
    ];
    for (config, expected_message) in cases {
        let error = StorageV2Client::new(config)
            .err()
            .expect("invalid client config must be rejected");
        assert_eq!(error.code, "database_protocol_error");
        assert_eq!(error.message, expected_message);
        assert!(!error.retryable);
    }
}

#[test]
fn queries_inject_the_owner_and_never_send_a_command_id() {
    let daemon = FakeDaemon::start(|_, _| Action::Ok(json!({"ok": 1})));
    let storage = client(&daemon);
    let result = storage
        .query(
            "conversation.get",
            Some(&object(json!({"id": "c"}))),
            None,
            None,
        )
        .unwrap();
    assert_eq!(result, json!({"ok": 1}));
    storage
        .command("conversation.delete", None, Some("cmd-1"), None)
        .unwrap();
    storage.maintenance("turn.repair", None, None).unwrap();
    let seen = daemon.seen();
    assert_eq!(seen[0].payload, json!({"id": "c", "user_id": 7}));
    assert_eq!(seen[0].command_id, None);
    assert_eq!(seen[1].command_id.as_deref(), Some("cmd-1"));
    let generated = seen[2].command_id.as_deref().unwrap();
    assert!(generated.starts_with("turn.repair:") && generated.len() == "turn.repair:".len() + 32);
    // One pooled session served all three calls.
    assert!(seen
        .iter()
        .all(|item| item.connection == seen[0].connection));
}

#[test]
fn a_closed_connection_replays_the_command_under_its_identity_then_raises() {
    let daemon = FakeDaemon::start(|_, _| Action::Close);
    let storage = client(&daemon);
    let error = storage
        .command(
            "conversation.delete",
            None,
            Some("same-id"),
            Some(Duration::from_secs(2)),
        )
        .unwrap_err();
    assert_eq!(
        (
            error.code.as_str(),
            error.message.as_str(),
            error.retryable,
            error.retry_after_ms
        ),
        (
            "database_unavailable",
            "storage.v2 authority closed the connection",
            true,
            Some(50)
        )
    );
    let seen = daemon.seen();
    assert_eq!(seen.len(), 3);
    assert!(seen
        .iter()
        .all(|item| item.command_id.as_deref() == Some("same-id")));
}

#[test]
fn deadline_elapsed_maps_to_timeout_and_is_replayed() {
    let daemon = FakeDaemon::start(|_, index| {
        if index <= 3 {
            Action::Error("deadline_elapsed", "deadline", false)
        } else {
            Action::Ok(json!(1))
        }
    });
    let storage = client(&daemon);
    let error = storage
        .query("conversation.count", None, None, None)
        .unwrap_err();
    assert_eq!(
        (error.code.as_str(), error.retryable),
        ("database_timeout", false)
    );
    assert_eq!(daemon.seen().len(), 3);
}

#[test]
fn a_non_transient_error_is_raised_once_with_its_operation() {
    let daemon = FakeDaemon::start(|_, _| Action::Error("database_conflict", "lost race", false));
    let storage = client(&daemon);
    let error = storage
        .command("conversation.delete", None, None, None)
        .unwrap_err();
    assert_eq!(
        (
            error.code.as_str(),
            error.message.as_str(),
            error.operation_id.as_str()
        ),
        ("database_conflict", "lost race", "conversation.delete")
    );
    assert_eq!(daemon.seen().len(), 1);
}

#[test]
fn a_busy_command_uses_its_own_sixteen_attempt_schedule() {
    let daemon = FakeDaemon::start(|_, _| Action::Error("database_busy", "busy", true));
    let storage = client(&daemon);
    let error = storage
        .command("conversation.delete", None, None, None)
        .unwrap_err();
    assert_eq!(error.code, "database_busy");
    assert_eq!(daemon.seen().len(), 16);
}

#[test]
fn resource_exhaustion_splits_by_retry_policy() {
    let shed =
        FakeDaemon::start(|_, _| Action::Error("database_resource_exhausted", "quota", true));
    let storage = client(&shed);
    let error = storage
        .query("conversation.count", None, None, None)
        .unwrap_err();
    assert_eq!(
        (
            error.code.as_str(),
            error.wire_code.as_str(),
            error.message.as_str(),
            error.retry_after_ms,
            error.is_transient()
        ),
        (
            "database_unavailable",
            "database_resource_exhausted",
            "quota",
            Some(500),
            true
        )
    );
    assert_eq!(shed.seen().len(), 3);

    let bound =
        FakeDaemon::start(|_, _| Action::Error("database_resource_exhausted", "bound", false));
    let storage = client(&bound);
    let error = storage
        .query("conversation.count", None, None, None)
        .unwrap_err();
    assert_eq!(
        (
            error.code.as_str(),
            error.wire_code.as_str(),
            error.message.as_str(),
            error.retry_after_ms,
            error.is_transient()
        ),
        (
            "database_resource_exhausted",
            "database_resource_exhausted",
            "bound",
            None,
            false
        )
    );
    assert_eq!(bound.seen().len(), 1);
}

#[test]
fn a_command_payload_without_a_write_redactor_is_refused_before_sending() {
    let daemon = FakeDaemon::start(|_, _| Action::Ok(json!({"ok": 1})));
    let storage = client(&daemon);
    let error = storage
        .command(
            "turn.event.append",
            Some(&object(json!({"text": "tool output"}))),
            None,
            None,
        )
        .unwrap_err();
    assert_eq!(
        (error.code.as_str(), error.message.as_str(), error.retryable),
        (
            "database_protocol_error",
            "storage.v2 command refused: no write redactor is installed",
            false
        )
    );
    assert!(daemon.seen().is_empty());
    // A payload-free command carries no output to redact.
    storage
        .command("conversation.delete", None, None, None)
        .unwrap();
    assert_eq!(daemon.seen().len(), 1);
}

#[test]
fn large_requests_upload_in_chunks_and_large_responses_reassemble() {
    let big = "x".repeat(9 * 1024 * 1024);
    let echo = big.clone();
    let daemon = FakeDaemon::start(move |_, _| Action::Chunked(json!({"text": echo}), 1024 * 1024));
    let storage = client(&daemon);
    storage.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    let result = storage
        .command(
            "artifact.create",
            Some(&object(json!({"text": big}))),
            None,
            None,
        )
        .unwrap();
    assert_eq!(result["text"].as_str().unwrap().len(), 9 * 1024 * 1024);
    let seen = daemon.seen();
    assert_eq!(seen[0].chunks, 10);
    assert_eq!(seen[0].payload["user_id"], 7);
}

fn check_bad_terminator(daemon: &FakeDaemon, err: StorageError) {
    assert_eq!(err.code, "database_protocol_error");
    assert!(err
        .message
        .contains("invalid storage.v2 streamed response terminator"));
    assert_eq!(daemon.seen().len(), 1);
}

#[test]
fn sync_preserves_bad_stream_terminator_as_a_terminal_protocol_error() {
    let daemon = FakeDaemon::start(|_, _| Action::Unfinished);
    let error = client(&daemon)
        .query("conversation.get", None, None, None)
        .unwrap_err();
    check_bad_terminator(&daemon, error);
}

#[cfg(feature = "async")]
#[tokio::test]
async fn mux_preserves_bad_stream_terminator_as_a_terminal_protocol_error() {
    let daemon = FakeDaemon::start(|_, _| Action::Unfinished);
    let err = Arc::new(client(&daemon))
        .query_async("conversation.get", None, None, None)
        .await
        .unwrap_err();
    check_bad_terminator(&daemon, err);
}

#[cfg(feature = "async")]
#[tokio::test]
async fn cancelled_mux_read_drains_late_chunks_without_reconnecting() {
    let cancel = Arc::new(Cancellation::new());
    let stop = cancel.clone();
    let daemon = FakeDaemon::start(move |seen, _| {
        if seen.operation == "conversation.get" {
            stop.cancel();
            Action::Chunked(json!("late"), 1)
        } else {
            Action::Ok(json!("next"))
        }
    });
    let storage = Arc::new(client(&daemon));
    storage
        .query_async("conversation.get", None, None, Some(&cancel))
        .await
        .unwrap_err();
    let result = storage
        .query_async("conversation.count", None, None, None)
        .await
        .unwrap();
    assert_eq!(result, json!("next"));
    let seen = daemon.seen();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].connection, seen[1].connection);
}

#[cfg(feature = "async")]
#[tokio::test]
async fn mux_round_trips_streamed_requests_and_responses() {
    let daemon = FakeDaemon::start(|seen, _| Action::Chunked(seen.payload.clone(), 1024 * 1024));
    let storage = Arc::new(client(&daemon));
    storage.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    let text = "z".repeat(9 * 1024 * 1024);
    let body = object(json!({"text": text}));
    let result = storage
        .command_async("artifact.create", Some(&body), Some("upload"), None)
        .await
        .unwrap();
    assert_eq!(result["text"], text);
    assert_eq!(result["user_id"], 7);
    let seen = daemon.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].chunks, 10);
    assert_eq!(seen[0].command_id.as_deref(), Some("upload"));
}

#[test]
fn query_many_pipelines_and_rereads_transient_answers_through_query() {
    let daemon = FakeDaemon::start(|seen, index| match seen.operation.as_str() {
        "conversation.count" if index == 1 => Action::Error("database_busy", "busy", true),
        "conversation.get" => Action::Error("database_not_found", "missing", false),
        _ => Action::Ok(json!(index)),
    });
    let storage = client(&daemon);
    let outcomes = storage.query_many(
        &[
            ("conversation.count".to_owned(), None),
            ("conversation.get".to_owned(), None),
            ("conversation.list".to_owned(), None),
        ],
        None,
    );
    assert_eq!(outcomes[0].as_ref().unwrap(), &json!(2));
    assert_eq!(outcomes[1].as_ref().unwrap_err().code, "database_not_found");
    assert_eq!(outcomes[2].as_ref().unwrap(), &json!(1));
    let seen = daemon.seen();
    assert_eq!(seen.len(), 4);
    assert!(seen[..3]
        .iter()
        .all(|item| item.connection == seen[0].connection));
}

#[derive(Default)]
struct Recorder {
    events: Mutex<Vec<Value>>,
    operations: Mutex<Vec<String>>,
}

fn mixed_batch_peer() -> FakeDaemon {
    FakeDaemon::start(|request, n| match request.operation.as_str() {
        "conversation.get" if n == 1 => Action::Error("database_busy", "again", true),
        "conversation.list" => Action::Error("database_not_found", "gone", false),
        _ => Action::Ok(json!([request.operation, n])),
    })
}

fn mixed_batch() -> Vec<(String, Option<Map<String, Value>>)> {
    vec![
        ("Bad name".into(), None),
        ("conversation.get".into(), None),
        ("turn.cleanup".into(), Some(object(json!({"limit": 0})))),
        ("conversation.list".into(), None),
        ("conversation.count".into(), None),
    ]
}

fn check_mixed_batch(peer: &FakeDaemon, results: Vec<StorageResult<Value>>) {
    assert_eq!(results.len(), 5);
    assert_eq!(
        results[0].as_ref().unwrap_err().message,
        "Invalid storage operation name"
    );
    assert_eq!(
        results[1].as_ref().unwrap(),
        &json!(["conversation.get", 2])
    );
    assert_eq!(
        results[2].as_ref().unwrap_err().message,
        "Invalid turn.cleanup limit"
    );
    assert_eq!(results[3].as_ref().unwrap_err().code, "database_not_found");
    assert_eq!(
        results[4].as_ref().unwrap(),
        &json!(["conversation.count", 1])
    );
    let seen = peer.seen();
    assert_eq!(
        seen.iter()
            .map(|s| s.operation.as_str())
            .collect::<Vec<_>>(),
        [
            "conversation.get",
            "conversation.list",
            "conversation.count",
            "conversation.get"
        ]
    );
    assert!(seen
        .iter()
        .all(|s| s.payload["user_id"] == 7 && s.command_id.is_none()));
}

#[test]
fn mixed_batch_preserves_independent_results_and_replays_only_transients() {
    let peer = mixed_batch_peer();
    check_mixed_batch(&peer, client(&peer).query_many(&mixed_batch(), None));
}

#[cfg(feature = "async")]
#[tokio::test(flavor = "current_thread")]
async fn mux_mixed_batch_has_the_same_order_and_failure_isolation() {
    let peer = mixed_batch_peer();
    let storage = Arc::new(client(&peer));
    assert!(storage.has_async_mux());
    check_mixed_batch(&peer, storage.query_many_async(&mixed_batch(), None).await);
}

impl StorageObserver for Recorder {
    fn committed_events(&self, events: &[Value]) {
        self.events.lock().unwrap().extend_from_slice(events);
    }
    fn committed_operation(&self, operation: &str) {
        self.operations.lock().unwrap().push(operation.to_owned());
    }
}

#[test]
fn refuses_to_commit_a_response_file_that_requires_credential_redaction() {
    let daemon = FakeDaemon::start(|_, _| Action::Ok(json!({})));
    let storage = client(&daemon);
    storage.set_write_redactor(Arc::new(KnownCredentialRedactor::build([(
        "GITHUB_TOKEN",
        Some("ghp_0123456789abcdef"),
    )])));
    let refused = storage
        .command(
            "artifact.create",
            Some(&object(
                json!({"source":"response_file","content":"Token ghp_0123456789abcdef"}),
            )),
            Some("must-not-issue"),
            None,
        )
        .unwrap_err();
    assert_eq!(refused.code, "database_forbidden");
    assert!(refused.request_not_dispatched);
    assert!(daemon.seen().is_empty());
}

#[test]
fn commands_redact_known_credentials_and_publish_committed_notices() {
    let contract = tofu_storage_client::contract::contract();
    let envelope = json!({
        "_storageCommitContract": contract.committed_events_contract,
        "value": {"saved": true},
        "events": [{"contract": contract.commit_notice_contract, "topic": "conversation",
                    "userId": 7, "key": "c1", "sequence": 4}],
    });
    let daemon = FakeDaemon::start(move |_, _| Action::Ok(envelope.clone()));
    let storage = client(&daemon);
    storage.set_write_redactor(Arc::new(KnownCredentialRedactor::build([(
        "GITHUB_TOKEN",
        Some("ghp_0123456789abcdef"),
    )])));
    let recorder = Arc::new(Recorder::default());
    storage.set_observer(recorder.clone());
    let value = storage
        .command(
            "turn.event.append",
            Some(&object(
                json!({"text": "token ghp_0123456789abcdef used", "n": 1}),
            )),
            None,
            None,
        )
        .unwrap();
    assert_eq!(value, json!({"saved": true}));
    assert_eq!(
        daemon.seen()[0].payload,
        json!({"text": "token [redacted credential: GITHUB_TOKEN] used", "n": 1, "user_id": 7})
    );
    assert_eq!(
        recorder.events.lock().unwrap().as_slice(),
        &[
            json!({"contract": "storage.conversation-commit/v1", "userId": 7,
                 "event": {"conversationId": "c1", "syncSeq": 4}})
        ]
    );
    assert_eq!(
        recorder.operations.lock().unwrap().as_slice(),
        &["turn.event.append".to_owned()]
    );
}

#[test]
fn health_falls_back_to_a_semantic_round_trip_on_old_daemons() {
    let daemon = FakeDaemon::start(|seen, _| match seen.operation.as_str() {
        "system.health" => Action::Error("unknown_operation", "unknown", false),
        _ => Action::Ok(json!(3)),
    });
    let storage = client(&daemon);
    let health = storage.health(None);
    assert_eq!(health["ready"], true);
    assert_eq!(health["owner_id"], 7);
    let current =
        FakeDaemon::start(|_, _| Action::Ok(json!({"ready": true, "walDurability": "strict"})));
    let health = client(&current).health(None);
    assert_eq!(
        (health["ready"].clone(), health["walDurability"].clone()),
        (json!(true), json!("strict"))
    );
}

#[test]
fn health_replaces_a_socket_closed_after_the_previous_reply() {
    let (closed, observed_close) = mpsc::channel();
    let daemon = FakeDaemon::start(move |_, call| {
        let value = json!({"ready":true,"ownerScopedOrchestrationFirstEdgeChecklist":1});
        if call == 1 {
            Action::AnswerAndClose(value, closed.clone())
        } else {
            Action::Ok(value)
        }
    });
    let storage = client(&daemon);
    assert_eq!(storage.health(None)["ready"], true);
    observed_close.recv_timeout(Duration::from_secs(2)).unwrap();
    let next = storage.health(None);
    assert_eq!(next["ready"], true, "{next}");
    assert_eq!(next["ownerScopedOrchestrationFirstEdgeChecklist"], 1);
    let exchanges = daemon.seen();
    assert_eq!(exchanges.len(), 2);
    assert_ne!(exchanges[0].connection, exchanges[1].connection);
}

#[test]
fn health_does_not_replay_a_dispatched_rpc_after_the_peer_closes() {
    let daemon = FakeDaemon::start(|_, call| {
        if call == 1 {
            Action::Close
        } else {
            Action::Ok(json!({"ready":true}))
        }
    });
    let storage = client(&daemon);
    let interrupted = storage.health(None);
    assert_eq!(interrupted["ready"], false);
    assert_eq!(interrupted["probe_error"], "database_unavailable");
    assert_eq!(daemon.seen().len(), 1);
    assert_eq!(storage.health(None)["ready"], true);
    assert_eq!(daemon.seen().len(), 2);
}

#[test]
fn a_wedged_peer_times_out_as_a_request_timeout() {
    let daemon = FakeDaemon::start(|_, _| Action::Delay(Duration::from_secs(3), json!(1)));
    let mut config = ClientConfig::new("127.0.0.1", daemon.port, SECRET, 7, None);
    config.read_attempts = 1;
    let storage = StorageV2Client::new(config).unwrap();
    let error = storage
        .query(
            "conversation.count",
            None,
            Some(Duration::from_millis(100)),
            None,
        )
        .unwrap_err();
    assert_eq!(
        (
            error.code.as_str(),
            error.message.as_str(),
            error.retry_after_ms
        ),
        (
            "database_timeout",
            "storage.v2 request timed out awaiting the authority",
            Some(25)
        )
    );
}

#[cfg(feature = "async")]
#[tokio::test]
async fn mux_timeout_is_a_request_timeout_not_an_authority_outage() {
    let daemon = FakeDaemon::start(|_, _| Action::Delay(Duration::from_secs(3), json!(1)));
    let mut config = ClientConfig::new("127.0.0.1", daemon.port, SECRET, 7, None);
    config.read_attempts = 1;
    let storage = Arc::new(StorageV2Client::new(config).unwrap());
    let error = storage
        .query_async(
            "conversation.count",
            None,
            Some(Duration::from_millis(100)),
            None,
        )
        .await
        .unwrap_err();
    assert_eq!(
        (
            error.code.as_str(),
            error.message.as_str(),
            error.retry_after_ms
        ),
        (
            "database_timeout",
            "storage.v2 request timed out awaiting the authority",
            Some(25)
        )
    );
}

#[test]
fn an_unreachable_authority_is_unavailable() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let storage =
        StorageV2Client::new(ClientConfig::new("127.0.0.1", port, SECRET, 7, None)).unwrap();
    let error = storage
        .query("conversation.count", None, None, None)
        .unwrap_err();
    assert_eq!(
        (error.code.as_str(), error.retryable),
        ("database_unavailable", true)
    );
}

#[test]
fn a_cancelled_call_is_not_replayed() {
    let daemon = FakeDaemon::start(|_, _| Action::Error("database_busy", "busy", true));
    let storage = client(&daemon);
    let cancellation = Cancellation::new();
    cancellation.cancel();
    let error = storage
        .query("conversation.count", None, None, Some(&cancellation))
        .unwrap_err();
    assert_eq!(error.code, "database_unavailable");
    assert_eq!(error.message, "storage.v2 authority is unavailable");
    assert!(error.retryable);
    // A binding made after cancellation shuts down the socket before Hello: zero dispatches.
    assert_eq!(daemon.seen().len(), 0);
}

#[test]
fn a_cold_hello_is_cancellable() {
    // A peer that accepts TCP and reads Hello without answering must not hold
    // a caller for the whole socket timeout: cancelling wakes the blocked read
    // immediately via socket shutdown.
    use std::io::Read;
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let cancellation = Arc::new(Cancellation::new());
    let cancel = cancellation.clone();
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let peer = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        // Wait until the client has written Hello so we know it is blocked
        // waiting on the Hello acknowledgement, then cancel deterministically.
        let mut first_byte = [0u8; 1];
        stream.read_exact(&mut first_byte).unwrap();
        cancel.cancel();
        // Keep the socket open until the client returns so cancellation, not
        // peer EOF, is what releases the call.
        done_rx.recv().expect("client returns after cancellation");
    });
    let mut config = ClientConfig::new("127.0.0.1", port, SECRET, 7, Some(1));
    config.timeout = Duration::from_secs(30);
    let storage = StorageV2Client::new(config).unwrap();
    let started = Instant::now();
    let error = storage
        .query("conversation.count", None, None, Some(&cancellation))
        .unwrap_err();
    done_tx.send(()).unwrap();
    assert_eq!(error.code, "database_unavailable");
    assert!(error.retryable);
    assert!(started.elapsed() < Duration::from_secs(2));
    peer.join().unwrap();
}

struct Generation {
    next: Arc<StorageV2Client>,
    calls: AtomicUsize,
}

#[derive(Default)]
struct CancelOnRetry {
    cancel: Arc<Cancellation>,
    finished: Mutex<Vec<(String, u32)>>,
}

impl StorageObserver for CancelOnRetry {
    fn retry(&self, retry: &RetryNotice<'_>) {
        assert_eq!(retry.next_attempt, 2);
        self.cancel.cancel();
    }

    fn rpc(
        &self,
        _: &str,
        _: &str,
        _: Duration,
        outcome: &str,
        _: &str,
        _: Option<&str>,
        attempts: u32,
    ) {
        self.finished
            .lock()
            .unwrap()
            .push((outcome.into(), attempts));
    }
}

#[test]
fn stop_on_retry_skips_recovery_and_reports_only_dispatched_attempts() {
    let peer = FakeDaemon::start(|_, _| Action::Error("database_busy", "again", true));
    let storage = client(&peer);
    let recovery = Arc::new(Generation {
        next: Arc::new(client(&peer)),
        calls: AtomicUsize::new(0),
    });
    storage.bind_runtime_recovery(recovery.clone());
    let observer = Arc::new(CancelOnRetry::default());
    storage.set_observer(observer.clone());
    let err = storage
        .query("conversation.get", None, None, Some(&observer.cancel))
        .unwrap_err();
    assert_eq!(recovery.calls.load(Ordering::SeqCst), 0);
    assert_eq!(peer.seen().len(), 1);
    assert_eq!(err.code, "database_busy");
    assert_eq!(
        *observer.finished.lock().unwrap(),
        [("cancelled".to_owned(), 1)]
    );
}

#[cfg(feature = "async")]
#[tokio::test(flavor = "current_thread")]
async fn mux_command_reuses_generated_receipt_and_payload_across_generations() {
    let peer = FakeDaemon::start(|_, n| {
        if n == 1 {
            Action::Error("database_busy", "busy", true)
        } else {
            Action::Ok(json!("done"))
        }
    });
    let storage = Arc::new(client(&peer));
    storage.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    storage.bind_runtime_recovery(Arc::new(Generation {
        next: Arc::new(client(&peer)),
        calls: AtomicUsize::new(0),
    }));
    assert_eq!(
        storage
            .command_async("record.put", Some(&object(json!({"key": "a"}))), None, None)
            .await
            .unwrap(),
        json!("done")
    );
    let seen = peer.seen();
    assert_eq!(seen.len(), 2);
    assert_ne!(seen[0].connection, seen[1].connection);
    assert!(seen[0].command_id.is_some());
    assert_eq!(seen[0].command_id, seen[1].command_id);
    assert_eq!(seen[0].payload["key"], "a");
    assert_eq!(seen[0].payload, seen[1].payload);
}

impl RuntimeRecovery for Generation {
    fn resolve(&self, _pause: Duration) -> StorageResult<Arc<StorageV2Client>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.next.clone())
    }
}

#[test]
fn a_bound_runtime_waits_past_the_attempt_bound_and_fences_scope() {
    let daemon = FakeDaemon::start(|_, index| {
        if index <= 5 {
            Action::Error("database_unavailable", "restarting", true)
        } else {
            Action::Ok(json!("live"))
        }
    });
    let storage = client(&daemon);
    let recovery = Arc::new(Generation {
        next: Arc::new(client(&daemon)),
        calls: AtomicUsize::new(0),
    });
    storage.bind_runtime_recovery(recovery.clone());
    assert_eq!(
        storage
            .query("conversation.count", None, None, None)
            .unwrap(),
        json!("live")
    );
    assert_eq!(recovery.calls.load(Ordering::SeqCst), 5);

    let failing = FakeDaemon::start(|_, _| Action::Error("database_unavailable", "down", true));
    let storage = client(&failing);
    storage.bind_runtime_recovery(Arc::new(Generation {
        next: Arc::new(
            StorageV2Client::new(ClientConfig::new(
                "127.0.0.1",
                failing.port,
                SECRET,
                8,
                Some(1),
            ))
            .unwrap(),
        ),
        calls: AtomicUsize::new(0),
    }));
    let error: StorageError = storage
        .query("conversation.count", None, None, None)
        .unwrap_err();
    assert_eq!(error.code, "database_integrity");
}

#[test]
fn commit_watches_send_only_the_cursor_and_honor_their_deadline() {
    let daemon = FakeDaemon::start(|_, _| Action::Ok(json!({"cursor": {"queue": 1}})));
    let storage = client(&daemon);
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    storage
        .worker_watch(Value::Null, now_ms + 2_000, None)
        .unwrap();
    assert_eq!(daemon.seen()[0].payload, json!({"cursor": null}));
    assert_eq!(daemon.seen()[0].operation, "worker_control.watch");
    let expired = storage
        .conversation_watch(Value::Null, now_ms - 1, None)
        .unwrap_err();
    assert_eq!(
        (expired.code.as_str(), expired.message.as_str()),
        ("database_timeout", "Commit watch deadline elapsed")
    );
}

#[test]
fn successful_calls_feed_the_observed_service_deadline() {
    let daemon = FakeDaemon::start(|_, _| Action::Ok(json!(1)));
    let storage = client(&daemon);
    assert_eq!(
        storage.storage_service_estimate("query", "conversation.count"),
        None
    );
    assert_eq!(
        storage.storage_write_deadline("conversation.count", "query", None, None),
        1.0
    );
    for _ in 0..8 {
        storage
            .query("conversation.count", None, None, None)
            .unwrap();
    }
    assert!(storage
        .storage_service_estimate("query", "conversation.count")
        .is_some());
    assert!(storage.storage_write_deadline("conversation.count", "query", None, None) >= 1.0);
    storage.reset_storage_service_observations();
    assert_eq!(
        storage.storage_service_estimate("query", "conversation.count"),
        None
    );
}

#[test]
fn failed_calls_do_not_feed_the_service_window() {
    let daemon = FakeDaemon::start(|_, _| Action::Error("database_conflict", "lost race", false));
    let storage = client(&daemon);
    let error = storage
        .query("conversation.count", None, None, None)
        .unwrap_err();
    assert_eq!(error.code, "database_conflict");
    assert_eq!(error.message, "lost race");
    assert!(!error.retryable);
    assert_eq!(
        storage.storage_service_estimate("query", "conversation.count"),
        None
    );
}
