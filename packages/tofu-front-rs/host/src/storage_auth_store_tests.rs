use super::*;
use serde_json::json;

struct FakeStore {
    row: Option<Value>,
    validate_error: Option<AuthError>,
    touch_error: Option<AuthError>,
    seen_hash: Mutex<Option<String>>,
    touches: Mutex<Vec<Map<String, Value>>>,
}

impl CredentialStore for FakeStore {
    fn validate(&self, secret_hash: &str, _now: f64) -> Result<Option<Value>, AuthError> {
        *self.seen_hash.lock().unwrap() = Some(secret_hash.to_string());
        if let Some(error) = &self.validate_error {
            return Err(error.clone());
        }
        Ok(self.row.clone())
    }

    fn touch(&self, payload: &Map<String, Value>) -> Result<(), AuthError> {
        self.touches.lock().unwrap().push(payload.clone());
        if let Some(error) = &self.touch_error {
            return Err(error.clone());
        }
        Ok(())
    }
}

fn auth(store: FakeStore) -> StorageAuth {
    StorageAuth::with_store(Arc::new(store), 1)
}

fn row() -> Value {
    json!({
        "id": "key-1",
        "name": "owner key",
        "scopes": ["usage"],
        "rate_limit_rpm": 10,
        "rate_limit_tpd": 20,
        "owner_user_id": 7,
        "account_user_id": "acct-1",
        "tenant_id": "tenant-1",
        "last_used_at": 1.0
    })
}

#[test]
fn unknown_prefix_never_reaches_storage() {
    let store = Arc::new(FakeStore {
        row: Some(row()),
        validate_error: None,
        touch_error: None,
        seen_hash: Mutex::new(None),
        touches: Mutex::new(Vec::new()),
    });
    let auth = StorageAuth::with_store(store.clone(), 1);
    assert_eq!(auth.validate("not-a-tofu-token").unwrap(), None);
    assert!(store.seen_hash.lock().unwrap().is_none());
}

#[test]
fn valid_token_hashes_and_returns_the_auth_context() {
    let auth = auth(FakeStore {
        row: Some(row()),
        validate_error: None,
        touch_error: None,
        seen_hash: Mutex::new(None),
        touches: Mutex::new(Vec::new()),
    });
    let context = auth.validate("  tofu_live_abc  ").unwrap().unwrap();
    assert_eq!(context.key_id, "key-1");
    assert_eq!(context.owner_user_id, Some(7));
    assert_eq!(context.tenant_id.as_deref(), Some("tenant-1"));
}

#[test]
fn unknown_token_and_storage_failure_are_distinct() {
    let absent = auth(FakeStore {
        row: None,
        validate_error: None,
        touch_error: None,
        seen_hash: Mutex::new(None),
        touches: Mutex::new(Vec::new()),
    });
    assert_eq!(absent.validate("tofu_live_none").unwrap(), None);
    let failed = auth(FakeStore {
        row: None,
        validate_error: Some(AuthError::Storage("database_timeout".to_string())),
        touch_error: None,
        seen_hash: Mutex::new(None),
        touches: Mutex::new(Vec::new()),
    });
    assert!(matches!(
        failed.validate("tofu_live_none"),
        Err(AuthError::Storage(code)) if code == "database_timeout"
    ));
}

#[test]
fn concurrent_validations_of_one_token_coalesce_to_one_store_call() {
    struct GatedCountingStore {
        row: Value,
        calls: std::sync::atomic::AtomicUsize,
        entered: Mutex<Option<std::sync::mpsc::Sender<()>>>,
        release: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    }

    impl CredentialStore for GatedCountingStore {
        fn validate(&self, _secret_hash: &str, _now: f64) -> Result<Option<Value>, AuthError> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if let Some(tx) = self.entered.lock().unwrap().take() {
                let _ = tx.send(());
            }
            if let Some(rx) = self.release.lock().unwrap().take() {
                let _ = rx.recv_timeout(Duration::from_secs(5));
            }
            Ok(Some(self.row.clone()))
        }

        fn touch(&self, _payload: &Map<String, Value>) -> Result<(), AuthError> {
            Ok(())
        }
    }

    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let store = Arc::new(GatedCountingStore {
        row: row(),
        calls: std::sync::atomic::AtomicUsize::new(0),
        entered: Mutex::new(Some(entered_tx)),
        release: Mutex::new(Some(release_rx)),
    });
    let auth = Arc::new(StorageAuth::with_store(store.clone(), 1));
    let secret_hash = sha256_hex("tofu_live_abc");

    // Start leader thread and wait deterministically until it is inside `store.validate`.
    let leader_auth = Arc::clone(&auth);
    let leader = std::thread::spawn(move || {
        leader_auth
            .validate("tofu_live_abc")
            .unwrap()
            .unwrap()
            .key_id
    });
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("leader must enter store.validate");

    // Spawn 7 followers and wait until every follower has attached to the
    // single in-flight entry (leader + InflightGuard + inflight map + 7 followers = 10).
    let mut handles = Vec::with_capacity(8);
    handles.push(leader);
    for _ in 0..7 {
        let follower_auth = Arc::clone(&auth);
        handles.push(std::thread::spawn(move || {
            follower_auth
                .validate("tofu_live_abc")
                .unwrap()
                .unwrap()
                .key_id
        }));
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let count = auth
            .inflight
            .lock()
            .unwrap()
            .get(&secret_hash)
            .map(Arc::strong_count)
            .unwrap_or(0);
        if count >= 10 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "followers did not attach to in-flight validation (strong_count={count})"
        );
        std::thread::yield_now();
    }
    release_tx.send(()).expect("release leader");

    for handle in handles {
        assert_eq!(handle.join().unwrap(), "key-1");
    }
    assert_eq!(
        store.calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "concurrent same-token validations must share one storage RPC"
    );

    // A later sequential validation re-checks the authority directly so
    // any revocation committed in-process or out-of-process takes effect
    // immediately (no stale TTL window).
    assert!(auth.validate("tofu_live_abc").unwrap().is_some());
    assert_eq!(store.calls.load(std::sync::atomic::Ordering::SeqCst), 2);
}

#[tokio::test]
async fn revoked_desktop_session_and_api_credentials_immediately_return_unauthorized() {
    struct RevocableStore {
        rows: Mutex<BTreeMap<String, Value>>,
        calls: std::sync::atomic::AtomicUsize,
    }

    impl RevocableStore {
        fn new() -> Self {
            Self {
                rows: Mutex::new(BTreeMap::new()),
                calls: std::sync::atomic::AtomicUsize::new(0),
            }
        }

        fn insert_token(&self, token: &str, row: Value) {
            self.rows
                .lock()
                .unwrap()
                .insert(sha256_hex(token.trim()), row);
        }

        fn revoke_token(&self, token: &str) {
            self.rows.lock().unwrap().remove(&sha256_hex(token.trim()));
        }
    }

    impl CredentialStore for RevocableStore {
        fn validate(&self, secret_hash: &str, _now: f64) -> Result<Option<Value>, AuthError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.rows.lock().unwrap().get(secret_hash).cloned())
        }

        fn touch(&self, _payload: &Map<String, Value>) -> Result<(), AuthError> {
            Ok(())
        }

        fn validate_async<'a>(
            &'a self,
            secret_hash: String,
            _now: f64,
        ) -> Option<Pin<Box<dyn Future<Output = Result<Option<Value>, AuthError>> + Send + 'a>>>
        {
            Some(Box::pin(async move {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(self.rows.lock().unwrap().get(&secret_hash).cloned())
            }))
        }
    }

    let store = Arc::new(RevocableStore::new());
    let desktop_token = "tofu_live_desktop_bridge_1";
    let session_token = "tofu_live_password_session_1";
    let api_token = "tofu_live_owner_api_key_1";
    store.insert_token(
        desktop_token,
        json!({
            "id": "desktop-1",
            "name": "Desktop Node",
            "scopes": ["agents:bridge"],
            "owner_user_id": 7,
            "account_user_id": "",
            "tenant_id": null,
        }),
    );
    store.insert_token(
        session_token,
        json!({
            "id": "session-1",
            "name": "Browser Session",
            "scopes": ["usage", "chat"],
            "owner_user_id": 7,
            "account_user_id": "acct-1",
            "tenant_id": null,
        }),
    );
    store.insert_token(
        api_token,
        json!({
            "id": "api-key-1",
            "name": "API Key",
            "scopes": ["usage", "conversations"],
            "owner_user_id": 7,
            "account_user_id": "acct-1",
            "tenant_id": null,
        }),
    );

    let auth = Arc::new(StorageAuth::with_store(
        Arc::clone(&store) as Arc<dyn CredentialStore>,
        7,
    ));
    let gate = AuthGate::with_policy(
        Arc::clone(&auth) as Arc<dyn CredentialValidator>,
        AuthMode::Private,
        false,
    );
    let loopback = SocketAddr::from(([127, 0, 0, 1], 50000));

    // 1. Desktop bridge token: allowed before revocation, IMMEDIATELY 401 after revoke/replace.
    let mut desktop_headers = HeaderMap::new();
    desktop_headers.insert(
        "x-bridge-secret",
        http::HeaderValue::from_static(desktop_token),
    );
    assert!(matches!(
        gate.authorize(
            &desktop_headers,
            "POST",
            "/api/desktop/poll",
            None,
            loopback,
            "front"
        )
        .await,
        GateDecision::Allow(Some(_))
    ));
    assert!(auth.try_cached(desktop_token).is_none());
    store.revoke_token(desktop_token);
    gate.invalidate_key_id("desktop-1");
    assert_eq!(
        gate.authorize(
            &desktop_headers,
            "POST",
            "/api/desktop/poll",
            None,
            loopback,
            "front"
        )
        .await,
        GateDecision::Unauthorized,
        "revoked desktop token must never return a stale cached 200 OK"
    );

    // 2. Session cookie token: allowed before logout, IMMEDIATELY 401 after logout/revoke
    //    (even when revoked out-of-process without calling gate.invalidate_*).
    let mut session_headers = HeaderMap::new();
    session_headers.insert(
        http::header::COOKIE,
        http::HeaderValue::from_str(&format!("tofu_session={session_token}")).unwrap(),
    );
    assert!(matches!(
        gate.authorize(
            &session_headers,
            "GET",
            "/api/v4/usage",
            None,
            loopback,
            "front"
        )
        .await,
        GateDecision::Allow(Some(_))
    ));
    store.revoke_token(session_token);
    assert_eq!(
        gate.authorize(
            &session_headers,
            "GET",
            "/api/v4/usage",
            None,
            loopback,
            "front"
        )
        .await,
        GateDecision::Unauthorized,
        "logged-out session cookie must immediately fail with 401"
    );

    // 3. API bearer token: allowed before revocation, IMMEDIATELY 401 on HTTP & push after revoke.
    let mut api_headers = HeaderMap::new();
    api_headers.insert(
        http::header::AUTHORIZATION,
        http::HeaderValue::from_str(&format!("Bearer {api_token}")).unwrap(),
    );
    assert!(matches!(
        gate.authorize(
            &api_headers,
            "GET",
            "/api/v4/usage",
            None,
            loopback,
            "front"
        )
        .await,
        GateDecision::Allow(Some(_))
    ));
    assert!(matches!(
        gate.authorize_push(&api_headers, loopback, "front").await,
        GateDecision::Allow(Some(_))
    ));
    store.revoke_token(api_token);
    assert_eq!(
        gate.authorize(
            &api_headers,
            "GET",
            "/api/v4/usage",
            None,
            loopback,
            "front"
        )
        .await,
        GateDecision::Unauthorized
    );
    assert_eq!(
        gate.authorize_push(&api_headers, loopback, "front").await,
        GateDecision::Unauthorized
    );
    assert!(auth.validate(api_token).unwrap().is_none());
    assert_eq!(auth.invalidation_generation(), 1);
    gate.invalidate_all();
    assert_eq!(auth.invalidation_generation(), 2);
}

#[test]
fn audit_touch_failure_never_rejects_a_validated_credential() {
    let auth = auth(FakeStore {
        row: Some(row()),
        validate_error: None,
        touch_error: Some(AuthError::Storage("database_busy".to_string())),
        seen_hash: Mutex::new(None),
        touches: Mutex::new(Vec::new()),
    });
    assert!(auth.validate("tofu_live_abc").unwrap().is_some());
}

#[tokio::test]
async fn authorize_push_does_not_block_on_slow_audit_touch() {
    struct BlockingTouchStore {
        row: Value,
        started: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        release: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    }

    impl CredentialStore for BlockingTouchStore {
        fn validate(&self, _secret_hash: &str, _now: f64) -> Result<Option<Value>, AuthError> {
            Ok(Some(self.row.clone()))
        }

        fn touch(&self, _payload: &Map<String, Value>) -> Result<(), AuthError> {
            if let Some(tx) = self.started.lock().unwrap().take() {
                let _ = tx.send(());
            }
            let rx = self.release.lock().unwrap().take();
            if let Some(rx) = rx {
                let _ = rx.recv_timeout(Duration::from_secs(5));
            }
            Ok(())
        }
    }

    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let mut push_row = row();
    push_row["scopes"] = json!(["usage", "conversations"]);
    let store = Arc::new(BlockingTouchStore {
        row: push_row,
        started: Mutex::new(Some(started_tx)),
        release: Mutex::new(Some(release_rx)),
    });
    let gate = AuthGate::with_policy(
        Arc::new(StorageAuth::with_store(store, 1)),
        AuthMode::Private,
        false,
    );
    let mut headers = HeaderMap::new();
    headers.insert(
        "authorization",
        http::header::HeaderValue::from_static("Bearer tofu_live_abc"),
    );
    let decision = gate
        .authorize_push(&headers, SocketAddr::from(([127, 0, 0, 1], 50000)), "front")
        .await;
    assert!(matches!(decision, GateDecision::Allow(Some(_))));
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(2), started_rx).await,
        Ok(Ok(()))
    ));
    let _ = release_tx.send(());
}

#[tokio::test]
async fn tunnel_traffic_never_bypasses_auth_in_open_mode() {
    let protected = ProtectedHosts::default();
    let store = Arc::new(FakeStore {
        row: Some(row()),
        validate_error: None,
        touch_error: None,
        seen_hash: Mutex::new(None),
        touches: Mutex::new(Vec::new()),
    });
    let gate = AuthGate::with_policy(
        Arc::new(StorageAuth::with_store(store, 1)),
        AuthMode::Open,
        true, // even with open_allow_remote, tunneled requests MUST require auth
    )
    .with_protected_hosts(protected.clone());
    let loopback = SocketAddr::from(([127, 0, 0, 1], 51234));

    // 1. Plain loopback request without tunnel headers is allowed in Open mode.
    let plain = HeaderMap::new();
    assert!(matches!(
        gate.authorize(&plain, "GET", "/", None, loopback, "localhost:15000")
            .await,
        GateDecision::Allow(Some(_))
    ));

    // 2. Cloudflare tunnel headers force auth even from loopback TCP peer.
    let mut cf_headers = HeaderMap::new();
    cf_headers.insert(
        "cf-connecting-ip",
        http::header::HeaderValue::from_static("203.0.113.10"),
    );
    assert!(matches!(
        gate.authorize(&cf_headers, "GET", "/", None, loopback, "localhost:15000")
            .await,
        GateDecision::Unauthorized
    ));
    assert!(matches!(
        gate.authorize(
            &cf_headers,
            "GET",
            "/api/v4/resources/hub",
            None,
            loopback,
            "localhost:15000"
        )
        .await,
        GateDecision::Unauthorized
    ));
    assert!(matches!(
        gate.authorize_push(&cf_headers, loopback, "localhost:15000")
            .await,
        GateDecision::Unauthorized
    ));

    // 3. *.trycloudflare.com host blocks open bypass even without CF headers.
    assert!(matches!(
        gate.authorize(
            &plain,
            "GET",
            "/",
            None,
            loopback,
            "campus-demo-42.trycloudflare.com"
        )
        .await,
        GateDecision::Unauthorized
    ));

    // 4. Registered custom tunnel host blocks open bypass until cleared.
    protected.replace_single(Some("tofu.lab.example.com"));
    assert!(matches!(
        gate.authorize(
            &plain,
            "GET",
            "/api/v4/resources/hub",
            None,
            loopback,
            "tofu.lab.example.com"
        )
        .await,
        GateDecision::Unauthorized
    ));

    // 5. Valid bearer token passes cleanly through the protected tunnel host.
    let mut authed = HeaderMap::new();
    authed.insert(
        "authorization",
        http::header::HeaderValue::from_static("Bearer tofu_live_abc"),
    );
    authed.insert(
        "cf-ray",
        http::header::HeaderValue::from_static("9abc1234-HKG"),
    );
    assert!(matches!(
        gate.authorize(&authed, "GET", "/", None, loopback, "tofu.lab.example.com")
            .await,
        GateDecision::Allow(Some(_))
    ));

    // 6. Stopping the tunnel clears the custom host protection.
    protected.replace_single(None);
    assert!(matches!(
        gate.authorize(&plain, "GET", "/", None, loopback, "tofu.lab.example.com")
            .await,
        GateDecision::Allow(Some(_))
    ));
}

#[tokio::test]
async fn authorize_push_accepts_valid_origin_proof_across_proxy_host_rewrite_and_rejects_forged() {
    let store = Arc::new(FakeStore {
        row: Some(row()),
        validate_error: None,
        touch_error: None,
        seen_hash: Mutex::new(None),
        touches: Mutex::new(Vec::new()),
    });
    let gate = AuthGate::with_policy(
        Arc::new(StorageAuth::with_store(store, 1)),
        AuthMode::Open,
        false,
    );
    let loopback = SocketAddr::from(([127, 0, 0, 1], 51235));
    let nonce = "abcdef0123456789abcdef0123456789";
    let secret = std::env::var("TOFU_PUSH_SECRET")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_PUSH_PROOF_SECRET.to_owned());
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(b"push-origin-proof::");
    mac.update(nonce.as_bytes());
    let valid_proof = hex::encode(mac.finalize().into_bytes());

    // 1. Reverse-proxied / port-forwarded browser: Origin != Host, valid proof + cookie -> Allow.
    let mut proxied = HeaderMap::new();
    proxied.insert(
        http::header::ORIGIN,
        http::header::HeaderValue::from_static("https://ide.example.com"),
    );
    proxied.insert(
        http::header::COOKIE,
        http::header::HeaderValue::from_str(&format!("{PUSH_SESSION_COOKIE}={nonce}")).unwrap(),
    );
    proxied.insert(
        http::header::SEC_WEBSOCKET_PROTOCOL,
        http::header::HeaderValue::from_str(&format!(
            "tofu.push.v1, tofu.origin-proof.{valid_proof}"
        ))
        .unwrap(),
    );
    assert!(matches!(
        gate.authorize_push(&proxied, loopback, "127.0.0.1:15000")
            .await,
        GateDecision::Allow(Some(_))
    ));
    // Also works when reverse proxy forwards external/LAN Host to loopback.
    assert!(matches!(
        gate.authorize_push(&proxied, loopback, "10.0.0.5:15000")
            .await,
        GateDecision::Allow(Some(_))
    ));

    // 2. Missing proof when Origin != Host -> 403 ForbiddenCrossSite.
    let mut missing_proof = HeaderMap::new();
    missing_proof.insert(
        http::header::ORIGIN,
        http::header::HeaderValue::from_static("https://evil.example.com"),
    );
    missing_proof.insert(
        http::header::COOKIE,
        http::header::HeaderValue::from_str(&format!("{PUSH_SESSION_COOKIE}={nonce}")).unwrap(),
    );
    assert_eq!(
        gate.authorize_push(&missing_proof, loopback, "127.0.0.1:15000")
            .await,
        GateDecision::ForbiddenCrossSite
    );

    // 3. Forged proof -> 403 ForbiddenCrossSite.
    let mut forged = proxied.clone();
    forged.insert(
        http::header::SEC_WEBSOCKET_PROTOCOL,
        http::header::HeaderValue::from_str(&format!(
            "tofu.push.v1, tofu.origin-proof.{}",
            "0".repeat(64)
        ))
        .unwrap(),
    );
    assert_eq!(
        gate.authorize_push(&forged, loopback, "127.0.0.1:15000")
            .await,
        GateDecision::ForbiddenCrossSite
    );

    // 4. Explicit Sec-Fetch-Site: cross-site -> always 403 even with proof.
    let mut cross_fetch = proxied.clone();
    cross_fetch.insert(
        "sec-fetch-site",
        http::header::HeaderValue::from_static("cross-site"),
    );
    assert_eq!(
        gate.authorize_push(&cross_fetch, loopback, "127.0.0.1:15000")
            .await,
        GateDecision::ForbiddenCrossSite
    );
}

#[tokio::test]
async fn authorize_push_and_shell_enforce_scope_boundary() {
    struct FixedContextValidator(AuthContext);
    impl CredentialValidator for FixedContextValidator {
        fn validate(&self, _token: &str) -> Result<Option<AuthContext>, AuthError> {
            Ok(Some(self.0.clone()))
        }
    }
    let make_gate = |scopes: &[&str]| {
        let ctx = AuthContext {
            key_id: "k-push".to_string(),
            name: "push".to_string(),
            scopes: scopes.iter().map(|s| (*s).to_string()).collect(),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(7),
            account_user_id: "acct-7".to_string(),
            tenant_id: None,
        };
        AuthGate::with_policy(
            Arc::new(FixedContextValidator(ctx)),
            AuthMode::Private,
            false,
        )
    };
    let loopback = SocketAddr::from(([127, 0, 0, 1], 51236));
    let mut headers = HeaderMap::new();
    headers.insert(
        http::header::AUTHORIZATION,
        http::HeaderValue::from_static("Bearer tofu_live_push_scope_test"),
    );

    for denied in [&[][..], &["mobile:apk"][..], &["usage"][..]] {
        let decision = make_gate(denied)
            .authorize_push(&headers, loopback, "127.0.0.1:15000")
            .await;
        assert!(
            matches!(decision, GateDecision::Forbidden { .. }),
            "authorize_push must reject {denied:?} with Forbidden, got {decision:?}"
        );
    }
    for allowed in [&["conversations"][..], &["admin"][..]] {
        let decision = make_gate(allowed)
            .authorize_push(&headers, loopback, "127.0.0.1:15000")
            .await;
        assert!(
            matches!(decision, GateDecision::Allow(Some(_))),
            "authorize_push must allow {allowed:?}, got {decision:?}"
        );
    }
    for shell_denied in [&[][..], &["mobile:apk"][..]] {
        let decision = make_gate(shell_denied)
            .authorize(&headers, "GET", "/", None, loopback, "127.0.0.1:15000")
            .await;
        assert!(
            matches!(decision, GateDecision::Forbidden { .. }),
            "GET / must reject {shell_denied:?} with Forbidden, got {decision:?}"
        );
    }
    let usage_shell = make_gate(&["usage"])
        .authorize(&headers, "GET", "/", None, loopback, "127.0.0.1:15000")
        .await;
    assert!(matches!(usage_shell, GateDecision::Allow(Some(_))));
}
