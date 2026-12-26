use super::*;
use serde_json::json;
use std::io::BufReader;
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use tofu_contracts::storage_protocol::{
    derive_auth_token, read_frame_or_eof_with_admission, write_frame, Message, Response,
};

/// Minimal hermetic loopback `storage.v2` wire responder for end-to-end
/// `StorageAuth::from_connection_file` -> `StorageV2Client` -> `AuthGate` testing.
struct MockStorageV2Server {
    addr: SocketAddr,
    unavailable: Arc<AtomicBool>,
    seen_hashes: Arc<Mutex<Vec<String>>>,
    shutdown: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl MockStorageV2Server {
    fn start(secret: &[u8], known_hash: String, known_row: Value) -> Self {
        let expected_auth = derive_auth_token(secret).expect("valid storage secret");
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind storage.v2 listener");
        let addr = listener.local_addr().expect("listener local_addr");
        let unavailable = Arc::new(AtomicBool::new(false));
        let seen_hashes = Arc::new(Mutex::new(Vec::new()));
        let shutdown = Arc::new(AtomicBool::new(false));

        let srv_unavailable = Arc::clone(&unavailable);
        let srv_hashes = Arc::clone(&seen_hashes);
        let srv_shutdown = Arc::clone(&shutdown);

        let handle = std::thread::spawn(move || {
            while !srv_shutdown.load(AtomicOrdering::Acquire) {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                if srv_shutdown.load(AtomicOrdering::Acquire) {
                    break;
                }
                let expected_auth = expected_auth;
                let known_hash = known_hash.clone();
                let known_row = known_row.clone();
                let unavailable = Arc::clone(&srv_unavailable);
                let seen_hashes = Arc::clone(&srv_hashes);
                let shutdown = Arc::clone(&srv_shutdown);

                std::thread::spawn(move || {
                    let Ok(reader_stream) = stream.try_clone() else {
                        return;
                    };
                    let mut reader = BufReader::new(reader_stream);
                    let Ok(Some(Message::Hello(hello))) =
                        read_frame_or_eof_with_admission(&mut reader, |_| Ok(()))
                    else {
                        return;
                    };
                    let schema_id = *hello.schema_ids.last().unwrap_or(&1);
                    let hello_resp = if hello.auth_token == expected_auth {
                        Message::Response(Response {
                            correlation_id: hello.correlation_id,
                            schema_id,
                            payload: Vec::new(),
                            status: 0,
                            error_code: None,
                            error_message: None,
                            retryable: false,
                        })
                    } else {
                        Message::Response(Response {
                            correlation_id: hello.correlation_id,
                            schema_id,
                            payload: Vec::new(),
                            status: 1,
                            error_code: Some("authentication_failed".to_owned()),
                            error_message: Some("invalid storage token".to_owned()),
                            retryable: false,
                        })
                    };
                    if write_frame(&mut stream, &hello_resp).is_err() {
                        return;
                    }
                    if hello.auth_token != expected_auth {
                        return;
                    }

                    while !shutdown.load(AtomicOrdering::Acquire) {
                        let Ok(Some(Message::Request(req))) =
                            read_frame_or_eof_with_admission(&mut reader, |_| Ok(()))
                        else {
                            break;
                        };
                        let response = if unavailable.load(AtomicOrdering::Acquire) {
                            Response {
                                correlation_id: req.correlation_id,
                                schema_id: req.schema_id,
                                payload: Vec::new(),
                                status: 1,
                                error_code: Some("database_unavailable".to_owned()),
                                error_message: Some("storage authority unavailable".to_owned()),
                                retryable: false,
                            }
                        } else {
                            match req.operation.as_str() {
                                "credential.validate" => {
                                    let body: Value =
                                        serde_json::from_slice(&req.payload).unwrap_or(Value::Null);
                                    let hash = body
                                        .get("secret_hash")
                                        .and_then(Value::as_str)
                                        .unwrap_or_default()
                                        .to_owned();
                                    seen_hashes.lock().unwrap().push(hash.clone());
                                    let payload = if hash == known_hash {
                                        serde_json::to_vec(&known_row).unwrap()
                                    } else {
                                        b"null".to_vec()
                                    };
                                    Response {
                                        correlation_id: req.correlation_id,
                                        schema_id: req.schema_id,
                                        payload,
                                        status: 0,
                                        error_code: None,
                                        error_message: None,
                                        retryable: false,
                                    }
                                }
                                "credential.touch" => Response {
                                    correlation_id: req.correlation_id,
                                    schema_id: req.schema_id,
                                    payload: b"{}".to_vec(),
                                    status: 0,
                                    error_code: None,
                                    error_message: None,
                                    retryable: false,
                                },
                                other => Response {
                                    correlation_id: req.correlation_id,
                                    schema_id: req.schema_id,
                                    payload: Vec::new(),
                                    status: 1,
                                    error_code: Some("unsupported_operation".to_owned()),
                                    error_message: Some(format!("unexpected op: {other}")),
                                    retryable: false,
                                },
                            }
                        };
                        if write_frame(&mut stream, &Message::Response(response)).is_err() {
                            break;
                        }
                    }
                });
            }
        });

        Self {
            addr,
            unavailable,
            seen_hashes,
            shutdown,
            handle: Some(handle),
        }
    }
}

impl Drop for MockStorageV2Server {
    fn drop(&mut self) {
        self.shutdown.store(true, AtomicOrdering::Release);
        let _ = std::net::TcpStream::connect(self.addr);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[tokio::test]
async fn real_storage_unknown_token_fails_closed() {
    let secret = "tofu_storage_v2_hermetic_test_secret_0123456789abcdef";
    let known_token = "tofu_live_valid_wire_token_1234";
    let unknown_token = "tofu_live_this_token_does_not_exist";
    let known_hash = sha256_hex(known_token);
    let unknown_hash = sha256_hex(unknown_token);

    let server = MockStorageV2Server::start(
        secret.as_bytes(),
        known_hash.clone(),
        json!({
            "id": "wire-key-1",
            "name": "Wire Key",
            "scopes": ["usage", "chat"],
            "rate_limit_rpm": 0,
            "rate_limit_tpd": 0,
            "owner_user_id": 7,
            "account_user_id": "acct-wire",
            "tenant_id": null,
        }),
    );

    let dir = tempfile::tempdir().expect("temp dir");
    let conn_path = dir.path().join("storage.connection.json");
    std::fs::write(
        &conn_path,
        json!({
            "host": "127.0.0.1",
            "port": server.addr.port(),
            "owner_user_id": 7,
            "backend": "tofudb",
            "protocol": "storage.v2",
            "token": secret,
        })
        .to_string(),
    )
    .expect("write connection file");

    let auth = Arc::new(
        StorageAuth::from_connection_file(&conn_path, 7).expect("hermetic storage.v2 connection"),
    );
    let gate = AuthGate::with_policy(
        Arc::clone(&auth) as Arc<dyn CredentialValidator>,
        AuthMode::Private,
        false,
    );
    let loopback = SocketAddr::from(([127, 0, 0, 1], 50001));

    // 1. Valid credential authenticates over real storage.v2 framing.
    let mut valid_headers = HeaderMap::new();
    valid_headers.insert(
        http::header::AUTHORIZATION,
        http::HeaderValue::from_str(&format!("Bearer {known_token}")).unwrap(),
    );
    match gate
        .authorize(
            &valid_headers,
            "GET",
            "/api/v4/usage",
            None,
            loopback,
            "front",
        )
        .await
    {
        GateDecision::Allow(Some(ctx)) => {
            assert_eq!(ctx.key_id, "wire-key-1");
            assert_eq!(ctx.owner_user_id, Some(7));
            assert_eq!(ctx.account_user_id, "acct-wire");
        }
        other => panic!("expected Allow for known wire token, got {other:?}"),
    }

    // 2. Unknown token fails closed with Ok(None) and 401 Unauthorized.
    assert_eq!(
        auth.validate(unknown_token).expect("unknown token query"),
        None
    );
    let mut unknown_headers = HeaderMap::new();
    unknown_headers.insert(
        http::header::AUTHORIZATION,
        http::HeaderValue::from_str(&format!("Bearer {unknown_token}")).unwrap(),
    );
    let decision = gate
        .authorize(
            &unknown_headers,
            "GET",
            "/api/v4/usage",
            None,
            loopback,
            "front",
        )
        .await;
    assert_eq!(decision, GateDecision::Unauthorized);
    assert_eq!(decision.status(), http::StatusCode::UNAUTHORIZED);

    // Verify the exact SHA-256 hashes (never raw tokens) crossed the wire.
    let seen = server.seen_hashes.lock().unwrap().clone();
    assert!(seen.contains(&known_hash), "expected known hash on wire");
    assert!(
        seen.contains(&unknown_hash),
        "expected unknown hash on wire"
    );

    // 3. Storage-unavailable fails closed with Err(AuthError::Storage) and 503 Service Unavailable.
    server.unavailable.store(true, AtomicOrdering::Release);
    assert_eq!(
        auth.validate(known_token),
        Err(AuthError::Storage("database_unavailable".to_owned()))
    );
    let unavailable_decision = gate
        .authorize(
            &valid_headers,
            "GET",
            "/api/v4/usage",
            None,
            loopback,
            "front",
        )
        .await;
    assert_eq!(
        unavailable_decision,
        GateDecision::Unavailable {
            code: "database_unavailable".to_owned(),
        }
    );
    assert_eq!(
        unavailable_decision.status(),
        http::StatusCode::SERVICE_UNAVAILABLE
    );
}

#[tokio::test]
async fn auth_gate_reloads_live_auth_json_without_restart() {
    struct RejectAllValidator;
    impl CredentialValidator for RejectAllValidator {
        fn validate(&self, _token: &str) -> Result<Option<AuthContext>, AuthError> {
            Ok(None)
        }
    }

    let dir = tempfile::tempdir().expect("tempdir");
    let auth_path = dir.path().join("auth.json");
    std::fs::write(&auth_path, r#"{"mode":"open","since":1.0,"set_by":"test"}"#).unwrap();

    let validator: Arc<dyn CredentialValidator> = Arc::new(RejectAllValidator);
    let mut gate = AuthGate::new(validator);
    gate.live_auth_path = Some(auth_path.clone());
    let headers = HeaderMap::new();
    let loopback = SocketAddr::from(([127, 0, 0, 1], 40000));

    assert_eq!(gate.mode(), AuthMode::Open);
    assert!(matches!(
        gate.authorize(&headers, "GET", "/api/v4/usage", None, loopback, "127.0.0.1")
            .await,
        GateDecision::Allow(Some(ctx)) if ctx.via_open_mode
    ));

    // Simulate runtime `PUT /api/v4/auth/mode` switching to private without restart.
    std::fs::write(
        &auth_path,
        r#"{"mode":"private","since":2.0,"set_by":"owner"}"#,
    )
    .unwrap();
    assert_eq!(gate.mode(), AuthMode::Private);
    assert_eq!(
        gate.authorize(
            &headers,
            "GET",
            "/api/v4/usage",
            None,
            loopback,
            "127.0.0.1"
        )
        .await,
        GateDecision::Unauthorized
    );

    // Switching back to open takes effect immediately too.
    std::fs::write(
        &auth_path,
        r#"{"mode":"open","since":3.0,"set_by":"owner"}"#,
    )
    .unwrap();
    assert_eq!(gate.mode(), AuthMode::Open);
    assert!(matches!(
        gate.authorize(&headers, "GET", "/api/v4/usage", None, loopback, "127.0.0.1")
            .await,
        GateDecision::Allow(Some(ctx)) if ctx.via_open_mode
    ));
}
