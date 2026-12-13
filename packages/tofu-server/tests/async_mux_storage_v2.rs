//! End-to-end verification of the async multiplexed `storage.v2` transport
//! (`tofu-storage-client` `async` feature) against a real `tofu-db`
//! `LoopbackServer` (AF_UNIX + TCP):
//! - Unlimited concurrent reads, writes, batch `query_many_async`, and an
//!   active 10s `conversation_watch_async` multiplex over **one** socket
//!   (`accepted_connections == 1`);
//! - Cancelling the parked `conversation_watch_async` via `Cancellation`
//!   returns promptly without disrupting sibling RPCs or closing the shared
//!   multiplexed socket.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};
use tofu_contracts::storage_protocol::derive_auth_token;
use tofu_db::authority::AuthorityDatabase;
use tofu_db::listener::{LoopbackListenerConfig, LoopbackServer};
use tofu_db::semantic::AuthenticatedScope;
use tofu_db::server::{FrameAdmissionBudget, StorageV2Authenticator};
use tofu_storage_client::{
    Cancellation, ClientConfig, StorageBackend, StorageV2Client, WriteRedactor,
};

struct PassThroughRedactor;
impl WriteRedactor for PassThroughRedactor {
    fn redact<'a>(
        &self,
        payload: &'a Map<String, Value>,
        _owner_id: u64,
    ) -> std::borrow::Cow<'a, Map<String, Value>> {
        std::borrow::Cow::Borrowed(payload)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn async_mux_multiplexes_watch_reads_writes_and_cancel_over_single_socket() {
    let dir = tempfile::tempdir().unwrap();
    let secret = b"tofu-async-mux-test-secret-0123456789abcdef".to_vec();
    let token = derive_auth_token(&secret).unwrap();

    let db = Arc::new(Mutex::new(
        AuthorityDatabase::initialize(dir.path()).unwrap(),
    ));
    let authenticator = Arc::new(
        StorageV2Authenticator::new(
            &token,
            AuthenticatedScope {
                owner_id: 1,
                tenant_id: Some(1),
            },
        )
        .unwrap(),
    );
    let budget = FrameAdmissionBudget::new(16 * 1024 * 1024).unwrap();

    let listener = LoopbackServer::bind(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        LoopbackListenerConfig::default(),
    )
    .unwrap();
    let port = listener.local_addr().unwrap().port();

    #[cfg(unix)]
    let (listener, unix_socket) = {
        let sock = dir.path().join("storage.sock");
        let listener = listener.with_unix_socket(sock.clone()).unwrap();
        (listener, Some(sock))
    };
    #[cfg(not(unix))]
    let unix_socket = None;

    let parent_alive = Arc::new(AtomicBool::new(true));
    let server_alive = Arc::clone(&parent_alive);
    let server_thread = thread::spawn(move || {
        listener.run(db, authenticator, budget, || {
            Ok(server_alive.load(Ordering::Acquire))
        })
    });

    let client = Arc::new(
        StorageV2Client::new(ClientConfig {
            backend: StorageBackend::TofuDb,
            host: "127.0.0.1".to_owned(),
            port,
            unix_socket,
            secret,
            owner_id: 1,
            tenant_id: Some(1),
            timeout: Duration::from_secs(5),
            read_attempts: 2,
            session_pool_size: None,
        })
        .unwrap(),
    );
    client.set_write_redactor(Arc::new(PassThroughRedactor));
    assert!(client.has_async_mux());

    let now_ms = || {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
    };

    // 1. Prime cursor via conversation_watch_async.
    let initial_watch = client
        .conversation_watch_async(Value::Null, now_ms() + 5_000, None)
        .await
        .unwrap();
    let cursor = initial_watch["cursor"].clone();
    assert!(cursor.is_object());

    // 2. Park a 30s long-poll conversation_watch_async on the shared multiplexed socket.
    let watch_cancel = Arc::new(Cancellation::new());
    let watch_client = Arc::clone(&client);
    let watch_cancel_task = Arc::clone(&watch_cancel);
    let watch_deadline = now_ms() + 30_000;
    let watch_handle = tokio::spawn(async move {
        watch_client
            .conversation_watch_async(cursor, watch_deadline, Some(&watch_cancel_task))
            .await
    });

    // Give the watch frame a brief moment to park inside tofu-db WorkerControl.
    tokio::time::sleep(Duration::from_millis(50)).await;

    // 3. Fire 16 concurrent writes + reads + batch query_many_async over the SAME socket.
    let started = Instant::now();
    let mut handles = Vec::new();
    for i in 0..8_u32 {
        let c = Arc::clone(&client);
        handles.push(tokio::spawn(async move {
            let mut put = Map::new();
            put.insert("namespace".to_owned(), Value::String("mux_test_v1".into()));
            put.insert("key".to_owned(), Value::String(format!("k-{i}")));
            put.insert("expected_version".to_owned(), Value::from(0));
            put.insert("value".to_owned(), json!({"i": i}));
            c.command_async("record.put", Some(&put), None, None)
                .await
                .unwrap();

            let mut get = Map::new();
            get.insert("namespace".to_owned(), Value::String("mux_test_v1".into()));
            get.insert("key".to_owned(), Value::String(format!("k-{i}")));
            let row = c
                .query_async("record.get", Some(&get), None, None)
                .await
                .unwrap();
            assert_eq!(row["value"]["i"], json!(i));
        }));
    }
    for handle in handles {
        handle.await.unwrap();
    }

    let batch_reqs: Vec<(String, Option<Map<String, Value>>)> = (0..8_u32)
        .map(|i| {
            let mut get = Map::new();
            get.insert("namespace".to_owned(), Value::String("mux_test_v1".into()));
            get.insert("key".to_owned(), Value::String(format!("k-{i}")));
            ("record.get".to_owned(), Some(get))
        })
        .collect();
    let batch_res = client.query_many_async(&batch_reqs, None).await;
    assert_eq!(batch_res.len(), 8);
    for (i, res) in batch_res.into_iter().enumerate() {
        let row = res.unwrap();
        assert_eq!(row["value"]["i"], json!(i));
    }
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "concurrent async mux RPCs must not block behind parked 30s watch; took {:?}",
        started.elapsed()
    );

    // 4. Cancel the parked watch locally; it must return promptly without killing the shared socket.
    let cancel_started = Instant::now();
    watch_cancel.cancel();
    let watch_res = watch_handle.await.unwrap();
    assert!(watch_res.is_err());
    assert!(
        cancel_started.elapsed() < Duration::from_secs(1),
        "async cancellation must return immediately without waiting 10s"
    );

    // 5. Shared multiplexed connection MUST still be healthy for subsequent RPCs.
    let count = client
        .query_async("conversation.count", Some(&Map::new()), None, None)
        .await
        .unwrap();
    assert!(count.is_number() || count.is_object());

    client.close();
    parent_alive.store(false, Ordering::Release);
    let metrics = server_thread.join().unwrap().unwrap();
    assert_eq!(
        metrics.accepted_connections, 1,
        "all concurrent reads, writes, batch reads, and watches must share ONE multiplexed socket"
    );
}
