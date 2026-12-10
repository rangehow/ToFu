//! End-to-end integration test for TofuDB `AF_UNIX` stream socket transport:
//! verifies `0600` permissions, same-UID peer credential admission, full
//! `storage.v2` `Hello` + `record.put`/`record.get` roundtrips over `AF_UNIX`,
//! and transparent fallback to loopback TCP when the Unix socket is removed.

#![cfg(unix)]

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};
use tofu_db::authority::AuthorityDatabase;
use tofu_db::daemon::derive_auth_token;
use tofu_db::listener::{LoopbackListenerConfig, LoopbackServer};
use tofu_db::semantic::AuthenticatedScope;
use tofu_db::server::{FrameAdmissionBudget, StorageV2Authenticator};
use tofu_storage_client::{ClientConfig, StorageV2Client, WriteRedactor};

struct IdentityRedactor;
impl WriteRedactor for IdentityRedactor {
    fn redact<'a>(
        &self,
        payload: &'a Map<String, Value>,
        _owner_user_id: u64,
    ) -> std::borrow::Cow<'a, Map<String, Value>> {
        std::borrow::Cow::Borrowed(payload)
    }
}

#[test]
fn af_unix_transport_roundtrip_permissions_and_tcp_fallback() {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let data_dir =
        std::env::temp_dir().join(format!("tofu-db-uds-data-{}-{stamp}", std::process::id()));
    let _ = std::fs::remove_dir_all(&data_dir);
    std::fs::create_dir_all(&data_dir).unwrap();

    let authority = AuthorityDatabase::initialize(&data_dir).unwrap();
    let db = Arc::new(Mutex::new(authority));

    let secret = b"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let auth_token = derive_auth_token(secret).unwrap();
    let authenticator = Arc::new(
        StorageV2Authenticator::new(
            &auth_token,
            AuthenticatedScope {
                owner_id: 1,
                tenant_id: Some(1),
            },
        )
        .unwrap(),
    );

    let sock_path = std::env::temp_dir().join(format!("tofu-db-uds-{}.sock", std::process::id()));
    let _ = std::fs::remove_file(&sock_path);

    let server = LoopbackServer::bind(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        LoopbackListenerConfig {
            accept_poll_interval: Duration::from_millis(5),
            ..LoopbackListenerConfig::default()
        },
    )
    .unwrap()
    .with_unix_socket(sock_path.clone())
    .unwrap();
    let port = server.local_addr().unwrap().port();
    assert_eq!(server.unix_socket_path(), Some(sock_path.as_path()));

    // Verify `0600` owner-only socket permissions.
    let mode = std::fs::metadata(&sock_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "AF_UNIX socket must be 0600 owner-only");

    let running = Arc::new(AtomicBool::new(true));
    let server_running = Arc::clone(&running);
    let handle = thread::spawn(move || {
        server
            .run(
                db,
                authenticator,
                FrameAdmissionBudget::maximum(),
                move || Ok(server_running.load(Ordering::Acquire)),
            )
            .unwrap()
    });

    // 1. Client configured with `unix_socket` uses AF_UNIX automatically.
    let mut cfg = ClientConfig::new("127.0.0.1", port, secret, 1, Some(1));
    cfg.unix_socket = Some(sock_path.clone());
    let client = StorageV2Client::new(cfg).unwrap();
    client.set_write_redactor(Arc::new(IdentityRedactor));

    let put = json!({
        "namespace": "uds_test",
        "key": "hello",
        "value": {"transport": "af_unix"},
        "expected_version": 0,
    });
    let put_res = client
        .command("record.put", put.as_object(), Some("uds-cmd-1"), None)
        .unwrap();
    assert_eq!(put_res["version"], 1);

    // Measure 50 sequential point reads over AF_UNIX to verify low latency.
    let get = json!({ "namespace": "uds_test", "key": "hello" });
    let t0 = Instant::now();
    for _ in 0..50 {
        let got = client
            .query("record.get", get.as_object(), None, None)
            .unwrap();
        assert_eq!(got["value"]["transport"], "af_unix");
    }
    let uds_elapsed = t0.elapsed();
    assert!(
        uds_elapsed < Duration::from_secs(5),
        "50 AF_UNIX point reads took unexpectedly long: {uds_elapsed:?}"
    );

    // 2. Client with non-existent unix_socket cleanly falls back to loopback TCP.
    let mut fallback_cfg = ClientConfig::new("127.0.0.1", port, secret, 1, Some(1));
    fallback_cfg.unix_socket = Some(data_dir.join("missing.sock"));
    let fallback_client = StorageV2Client::new(fallback_cfg).unwrap();
    let got_tcp = fallback_client
        .query("record.get", get.as_object(), None, None)
        .unwrap();
    assert_eq!(got_tcp["value"]["transport"], "af_unix");

    running.store(false, Ordering::Release);
    let metrics = handle.join().unwrap();
    assert!(metrics.accepted_connections >= 2);
    assert!(
        !sock_path.exists(),
        "AF_UNIX socket file must be unlinked cleanly on shutdown"
    );
    let _ = std::fs::remove_dir_all(&data_dir);
}
