//! The host foundation proxies streaming requests and serves static files.

use std::path::PathBuf;
use tofu_front_host::{serve, Config, FrontHost};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

async fn upstream() -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        loop {
            let (mut stream, _) = match listener.accept().await {
                Ok(value) => value,
                Err(_) => return,
            };
            tokio::spawn(async move {
                let mut buffer = Vec::new();
                let mut chunk = [0u8; 1024];
                loop {
                    let read = stream.read(&mut chunk).await.unwrap_or(0);
                    if read == 0 {
                        break;
                    }
                    buffer.extend_from_slice(&chunk[..read]);
                    let Some(head) = find(&buffer, b"\r\n\r\n") else {
                        continue;
                    };
                    let headers = String::from_utf8_lossy(&buffer[..head]);
                    let length = headers
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length: "))
                        .and_then(|value| value.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    if buffer.len() >= head + 4 + length {
                        break;
                    }
                }
                let request = String::from_utf8_lossy(&buffer);
                let first = request.lines().next().unwrap_or_default().to_owned();
                let body = format!("echo:{first}");
                let response = format!(
                    "HTTP/1.1 201 Created\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nX-Upstream: yes\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    (address, handle)
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

async fn host(upstream: std::net::SocketAddr, static_root: PathBuf) -> std::net::SocketAddr {
    host_with_secret(upstream, static_root, None).await
}

async fn host_with_secret(
    upstream: std::net::SocketAddr,
    static_root: PathBuf,
    proxy_secret: Option<String>,
) -> std::net::SocketAddr {
    let config = Config {
        listen: "127.0.0.1:0".parse().unwrap(),
        upstream: format!("http://{upstream}").parse().unwrap(),
        static_root: static_root.clone(),
        index_file: static_root.join("index.html"),
        push_secret: None,
        push_bridge: None,
        proxy_secret,
    };
    let host = FrontHost::new(config).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (shutdown, receiver) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let _ = serve(listener, host, receiver).await;
        drop(shutdown);
    });
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    address
}

async fn request(address: std::net::SocketAddr, raw: &str) -> String {
    let mut stream = TcpStream::connect(address).await.unwrap();
    stream.write_all(raw.as_bytes()).await.unwrap();
    let mut response = Vec::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        stream.read_to_end(&mut response),
    )
    .await
    .expect("host did not close the HTTP/1.1 test response")
    .unwrap();
    String::from_utf8_lossy(&response).into_owned()
}

#[tokio::test]
async fn proxies_method_path_headers_and_body() {
    let (upstream, server) = upstream().await;
    let root = std::env::temp_dir().join(format!("tofu-front-test-{}", std::process::id()));
    let address = host(upstream, root).await;
    let response = request(
        address,
        "POST /api/echo?x=1 HTTP/1.1\r\nHost: front\r\nContent-Length: 4\r\nX-Client: keep\r\nConnection: close\r\n\r\nbody",
    )
    .await;
    assert!(response.starts_with("HTTP/1.1 201"), "{response}");
    assert!(response.contains("x-upstream: yes") || response.contains("X-Upstream: yes"));
    assert!(
        response.contains("echo:POST /api/echo?x=1 HTTP/1.1"),
        "{response}"
    );
    server.abort();
}

#[tokio::test]
async fn health_and_static_are_local() {
    let (upstream, server) = upstream().await;
    let root = std::env::temp_dir().join(format!("tofu-front-static-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("app.css"), b"body{}").unwrap();
    std::fs::write(
        root.join("index.html"),
        b"<!doctype html><title>tofu</title>",
    )
    .unwrap();
    let address = host(upstream, root.clone()).await;
    let index = request(
        address,
        "GET / HTTP/1.1\r\nHost: front\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(index.starts_with("HTTP/1.1 200"), "{index}");
    assert!(index.contains("text/html"), "{index}");
    assert!(index.ends_with("<title>tofu</title>"), "{index}");

    let health = request(
        address,
        "GET /healthz HTTP/1.1\r\nHost: front\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(health.starts_with("HTTP/1.1 200"), "{health}");
    assert!(health.contains("tofu-front-host"), "{health}");

    let css = request(
        address,
        "GET /static/app.css HTTP/1.1\r\nHost: front\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(css.starts_with("HTTP/1.1 200"), "{css}");
    assert!(css.contains("text/css"), "{css}");
    assert!(css.ends_with("body{}"), "{css}");

    let escape = request(
        address,
        "GET /static/../Cargo.toml HTTP/1.1\r\nHost: front\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(escape.starts_with("HTTP/1.1 404"), "{escape}");

    let _ = std::fs::remove_dir_all(root);
    server.abort();
}

#[tokio::test]
async fn a_missing_index_falls_back_to_the_upstream() {
    let (upstream, server) = upstream().await;
    let root = std::env::temp_dir().join(format!("tofu-front-noindex-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let address = host(upstream, root.clone()).await;
    let response = request(
        address,
        "GET / HTTP/1.1\r\nHost: front\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(response.starts_with("HTTP/1.1 201"), "{response}");
    assert!(response.contains("echo:GET / HTTP/1.1"), "{response}");
    let _ = std::fs::remove_dir_all(root);
    server.abort();
}

#[tokio::test]
async fn streams_sse_chunks_before_the_upstream_finishes() {
    use std::time::{Duration, Instant};
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = [0u8; 1024];
        let _ = stream.read(&mut request).await;
        stream
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
        stream.write_all(b"data: one\n\n").await.unwrap();
        tokio::time::sleep(Duration::from_millis(600)).await;
        stream.write_all(b"data: two\n\n").await.unwrap();
        let _ = stream.shutdown().await;
    });
    let root = std::env::temp_dir().join(format!("tofu-front-sse-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let address = host(upstream, root.clone()).await;
    let mut client = TcpStream::connect(address).await.unwrap();
    client
        .write_all(
            b"GET /api/v4/conversations/one/events HTTP/1.1\r\nHost: front\r\nConnection: close\r\n\r\n",
        )
        .await
        .unwrap();
    let started = Instant::now();
    let mut first = Vec::new();
    let mut chunk = [0u8; 4096];
    while !String::from_utf8_lossy(&first).contains("data: one") {
        let read = client.read(&mut chunk).await.unwrap();
        assert!(read > 0, "front closed before the first event");
        first.extend_from_slice(&chunk[..read]);
        assert!(
            started.elapsed() < Duration::from_millis(400),
            "the first SSE event was buffered behind the upstream's 600 ms pause"
        );
    }
    assert!(String::from_utf8_lossy(&first).contains("text/event-stream"));
    let mut rest = Vec::new();
    client.read_to_end(&mut rest).await.unwrap();
    assert!(String::from_utf8_lossy(&rest).contains("data: two"));
    let _ = std::fs::remove_dir_all(root);
    server.abort();
}

#[tokio::test]
async fn signs_the_real_peer_and_drops_a_client_supplied_claim() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        let mut chunk = [0u8; 1024];
        loop {
            let read = stream.read(&mut chunk).await.unwrap();
            request.extend_from_slice(&chunk[..read]);
            if request.windows(4).any(|window| window == b"\r\n\r\n") {
                break;
            }
        }
        let body = String::from_utf8_lossy(&request).into_owned();
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = stream.write_all(response.as_bytes()).await;
        let _ = stream.shutdown().await;
    });
    let root = std::env::temp_dir().join(format!("tofu-front-peer-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let address = host_with_secret(upstream, root.clone(), Some("secret".into())).await;
    let response = request(
        address,
        "GET /api/v1/keys/whoami HTTP/1.1\r\nHost: front\r\nX-Tofu-Proxy-Peer: 6.6.6.6\r\nX-Tofu-Proxy-Peer-Ts: 1\r\nX-Tofu-Proxy-Peer-Proof: forged\r\nConnection: close\r\n\r\n",
    )
    .await;
    let body = response.split("\r\n\r\n").nth(1).unwrap_or_default();
    assert!(body.contains("x-tofu-proxy-peer: 127.0.0.1"), "{body}");
    assert!(!body.contains("6.6.6.6"), "{body}");
    let mut timestamp = None;
    let mut proof = None;
    for line in body.lines() {
        let lower = line.to_ascii_lowercase();
        if let Some(value) = lower.strip_prefix("x-tofu-proxy-peer-ts: ") {
            timestamp = value.trim().parse::<i64>().ok();
        }
        if let Some(value) = lower.strip_prefix("x-tofu-proxy-peer-proof: ") {
            proof = Some(value.trim().to_owned());
        }
    }
    let timestamp = timestamp.expect("host must sign a timestamp");
    let expected = tofu_front_host::proxy_identity::proof("secret", "127.0.0.1", timestamp);
    assert_eq!(proof.as_deref(), Some(expected.as_str()));
    let _ = std::fs::remove_dir_all(root);
    server.abort();
}

#[tokio::test]
async fn a_client_disconnect_releases_the_upstream_stream() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = listener.local_addr().unwrap();
    let (closed_tx, closed_rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = [0u8; 1024];
        let _ = stream.read(&mut request).await;
        stream
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
        stream.write_all(b"data: one\n\n").await.unwrap();
        let mut chunk = [0u8; 64];
        loop {
            match stream.read(&mut chunk).await {
                Ok(0) | Err(_) => {
                    let _ = closed_tx.send(());
                    break;
                }
                Ok(_) => {}
            }
        }
    });
    let root = std::env::temp_dir().join(format!("tofu-front-drop-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let address = host(upstream, root.clone()).await;
    let mut client = TcpStream::connect(address).await.unwrap();
    client
        .write_all(
            b"GET /api/v4/conversations/one/events HTTP/1.1\r\nHost: front\r\nConnection: close\r\n\r\n",
        )
        .await
        .unwrap();
    let mut seen = Vec::new();
    let mut chunk = [0u8; 4096];
    while !String::from_utf8_lossy(&seen).contains("data: one") {
        let read = client.read(&mut chunk).await.unwrap();
        assert!(read > 0);
        seen.extend_from_slice(&chunk[..read]);
    }
    drop(client);
    tokio::time::timeout(std::time::Duration::from_secs(3), closed_rx)
        .await
        .expect("host kept the upstream SSE stream alive after the client left")
        .expect("upstream close notification");
    let _ = std::fs::remove_dir_all(root);
    server.abort();
}

struct FakeValidator {
    token: &'static str,
    context: tofu_front_host::auth::AuthContext,
}

impl tofu_front_host::storage_auth::CredentialValidator for FakeValidator {
    fn validate(
        &self,
        token: &str,
    ) -> Result<Option<tofu_front_host::auth::AuthContext>, tofu_front_host::storage_auth::AuthError>
    {
        if token == self.token {
            Ok(Some(self.context.clone()))
        } else {
            Ok(None)
        }
    }
}

async fn host_with_auth(
    upstream: std::net::SocketAddr,
    static_root: PathBuf,
    gate: std::sync::Arc<tofu_front_host::storage_auth::AuthGate>,
) -> std::net::SocketAddr {
    let config = Config {
        listen: "127.0.0.1:0".parse().unwrap(),
        upstream: format!("http://{upstream}").parse().unwrap(),
        static_root: static_root.clone(),
        index_file: static_root.join("index.html"),
        push_secret: None,
        push_bridge: None,
        proxy_secret: None,
    };
    let host = FrontHost::new(config).unwrap().with_auth(gate);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (shutdown, receiver) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let _ = serve(listener, host, receiver).await;
        drop(shutdown);
    });
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    address
}

fn auth_context(scopes: &[&str]) -> tofu_front_host::auth::AuthContext {
    tofu_front_host::auth::AuthContext {
        key_id: "key".to_string(),
        name: "key".to_string(),
        scopes: scopes.iter().map(|scope| (*scope).to_string()).collect(),
        rate_limit_rpm: 0,
        rate_limit_tpd: 0,
        via_open_mode: false,
        owner_user_id: Some(7),
        account_user_id: String::new(),
        tenant_id: None,
    }
    .validate()
    .unwrap()
}

#[tokio::test]
async fn auth_gate_decides_before_proxy() {
    let (upstream, server) = upstream().await;
    let root = std::env::temp_dir().join(format!("tofu-front-auth-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let gate = std::sync::Arc::new(tofu_front_host::storage_auth::AuthGate::with_policy(
        std::sync::Arc::new(FakeValidator {
            token: "tofu_live_valid",
            context: auth_context(&["usage"]),
        }),
        tofu_front_host::auth_mode::AuthMode::Private,
        false,
    ));
    let address = host_with_auth(upstream, root.clone(), gate).await;

    let unauthorized = request(
        address,
        "GET /api/v4/usage HTTP/1.1\r\nHost: front\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(unauthorized.starts_with("HTTP/1.1 401"), "{unauthorized}");

    let forbidden = request(
        address,
        "GET /api/v4/oauth/subscriptions HTTP/1.1\r\nHost: front\r\nAuthorization: Bearer tofu_live_valid\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(forbidden.starts_with("HTTP/1.1 403"), "{forbidden}");

    let allowed = request(
        address,
        "GET /api/v4/usage HTTP/1.1\r\nHost: front\r\nAuthorization: Bearer tofu_live_valid\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(allowed.starts_with("HTTP/1.1 201"), "{allowed}");
    assert!(allowed.contains("echo:GET /api/v4/usage HTTP/1.1"));

    let unknown = request(
        address,
        "GET /api/v4/not-a-route HTTP/1.1\r\nHost: front\r\nAuthorization: Bearer tofu_live_valid\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(unknown.starts_with("HTTP/1.1 404"), "{unknown}");
    let v1_unauthorized = request(
        address,
        "POST /v1/chat/completions HTTP/1.1\r\nHost: front\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(
        v1_unauthorized.starts_with("HTTP/1.1 401"),
        "{v1_unauthorized}"
    );

    let metrics_forbidden = request(
        address,
        "GET /metrics HTTP/1.1\r\nHost: front\r\nAuthorization: Bearer tofu_live_valid\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(
        metrics_forbidden.starts_with("HTTP/1.1 403"),
        "{metrics_forbidden}"
    );

    let upgrade_not_a_bypass = request(
        address,
        "GET /api/v4/usage HTTP/1.1\r\nHost: front\r\nUpgrade: websocket\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(
        upgrade_not_a_bypass.starts_with("HTTP/1.1 401"),
        "{upgrade_not_a_bypass}"
    );
    let _ = std::fs::remove_dir_all(root);
    server.abort();
}

async fn echo_headers_upstream() -> (
    std::net::SocketAddr,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let hits_clone = std::sync::Arc::clone(&hits);
    let handle = tokio::spawn(async move {
        loop {
            let (mut stream, _) = match listener.accept().await {
                Ok(value) => value,
                Err(_) => return,
            };
            let hits = std::sync::Arc::clone(&hits_clone);
            tokio::spawn(async move {
                hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut buffer = Vec::new();
                let mut chunk = [0u8; 1024];
                loop {
                    let read = stream.read(&mut chunk).await.unwrap_or(0);
                    if read == 0 {
                        break;
                    }
                    buffer.extend_from_slice(&chunk[..read]);
                    if find(&buffer, b"\r\n\r\n").is_some() {
                        break;
                    }
                }
                let body = String::from_utf8_lossy(&buffer).into_owned();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    (address, hits, handle)
}

async fn host_with_auth_and_secret(
    upstream: std::net::SocketAddr,
    static_root: PathBuf,
    gate: std::sync::Arc<tofu_front_host::storage_auth::AuthGate>,
    proxy_secret: Option<String>,
) -> std::net::SocketAddr {
    let config = Config {
        listen: "127.0.0.1:0".parse().unwrap(),
        upstream: format!("http://{upstream}").parse().unwrap(),
        static_root: static_root.clone(),
        index_file: static_root.join("index.html"),
        push_secret: None,
        push_bridge: None,
        proxy_secret,
    };
    let host = FrontHost::new(config).unwrap().with_auth(gate);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (shutdown, receiver) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let _ = serve(listener, host, receiver).await;
        drop(shutdown);
    });
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    address
}

fn header_values(raw_request: &str, header_name: &str) -> Vec<String> {
    let prefix = format!("{}: ", header_name.to_ascii_lowercase());
    raw_request
        .lines()
        .filter_map(|line| {
            let lower = line.to_ascii_lowercase();
            lower
                .starts_with(&prefix)
                .then(|| line[prefix.len()..].trim().to_owned())
        })
        .collect()
}

#[tokio::test]
async fn strips_forged_principal_headers_and_signs_validated_principal_on_allow() {
    let (upstream, hits, server) = echo_headers_upstream().await;
    let root = std::env::temp_dir().join(format!("tofu-front-principal-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let expected_context = tofu_front_host::auth::AuthContext {
        key_id: "key-1".to_string(),
        name: "Owner Key".to_string(),
        scopes: ["usage", "chat"].into_iter().map(str::to_string).collect(),
        rate_limit_rpm: 60,
        rate_limit_tpd: 10_000,
        via_open_mode: false,
        owner_user_id: Some(7),
        account_user_id: "acct-7".to_string(),
        tenant_id: Some("tenant-a".to_string()),
    }
    .validate()
    .unwrap();
    let gate = std::sync::Arc::new(tofu_front_host::storage_auth::AuthGate::with_policy(
        std::sync::Arc::new(FakeValidator {
            token: "tofu_live_valid",
            context: expected_context.clone(),
        }),
        tofu_front_host::auth_mode::AuthMode::Private,
        false,
    ));
    let address = host_with_auth_and_secret(
        upstream,
        root.clone(),
        gate,
        Some("front-door-secret".into()),
    )
    .await;

    let response = request(
        address,
        "GET /api/v4/usage HTTP/1.1\r\n\
         Host: front\r\n\
         Authorization: Bearer tofu_live_valid\r\n\
         X-Tofu-Proxy-Peer: 6.6.6.6\r\n\
         X-Tofu-Proxy-Principal: forged-principal\r\n\
         X-Tofu-Proxy-Principal-Ts: 1\r\n\
         X-Tofu-Proxy-Principal-Proof: 0000000000000000000000000000000000000000000000000000000000000000\r\n\
         Connection: close\r\n\r\n",
    )
    .await;
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);

    let forwarded = response.split("\r\n\r\n").nth(1).unwrap_or_default();
    assert!(!forwarded.contains("forged-principal"), "{forwarded}");
    assert!(!forwarded.contains("6.6.6.6"), "{forwarded}");

    let principals = header_values(forwarded, "x-tofu-proxy-principal");
    let timestamps = header_values(forwarded, "x-tofu-proxy-principal-ts");
    let proofs = header_values(forwarded, "x-tofu-proxy-principal-proof");
    assert_eq!(principals.len(), 1, "{forwarded}");
    assert_eq!(timestamps.len(), 1, "{forwarded}");
    assert_eq!(proofs.len(), 1, "{forwarded}");

    let expected_encoded = tofu_front_host::proxy_identity::encode_principal(&expected_context);
    assert_eq!(principals[0], expected_encoded);
    let ts: i64 = timestamps[0].parse().expect("integer timestamp");
    let expected_proof = tofu_front_host::proxy_identity::principal_proof(
        "front-door-secret",
        &expected_encoded,
        ts,
    );
    assert_eq!(proofs[0], expected_proof);

    // Public route with a valid credential also forwards the signed principal.
    let whoami = request(
        address,
        "GET /api/v4/keys/whoami HTTP/1.1\r\n\
         Host: front\r\n\
         Authorization: Bearer tofu_live_valid\r\n\
         Connection: close\r\n\r\n",
    )
    .await;
    assert!(whoami.starts_with("HTTP/1.1 200"), "{whoami}");
    let whoami_forwarded = whoami.split("\r\n\r\n").nth(1).unwrap_or_default();
    assert_eq!(
        header_values(whoami_forwarded, "x-tofu-proxy-principal"),
        vec![expected_encoded]
    );

    let _ = std::fs::remove_dir_all(root);
    server.abort();
}

#[tokio::test]
async fn strips_client_principal_headers_without_secret_or_auth_gate() {
    let (upstream, hits, server) = echo_headers_upstream().await;
    let root = std::env::temp_dir().join(format!("tofu-front-strip-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let address = host(upstream, root.clone()).await;

    let response = request(
        address,
        "GET /api/v4/usage HTTP/1.1\r\n\
         Host: front\r\n\
         X-Tofu-Proxy-Peer: 127.0.0.1\r\n\
         X-Tofu-Proxy-Peer-Ts: 1\r\n\
         X-Tofu-Proxy-Peer-Proof: forged\r\n\
         X-Tofu-Proxy-Principal: forged\r\n\
         X-Tofu-Proxy-Principal-Ts: 1\r\n\
         X-Tofu-Proxy-Principal-Proof: forged\r\n\
         X-Keep-Me: yes\r\n\
         Connection: close\r\n\r\n",
    )
    .await;
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    let forwarded = response.split("\r\n\r\n").nth(1).unwrap_or_default();
    assert!(forwarded.to_ascii_lowercase().contains("x-keep-me: yes"));
    assert!(
        !forwarded.to_ascii_lowercase().contains("x-tofu-proxy-"),
        "all client-supplied proxy claim headers must be stripped: {forwarded}"
    );

    let _ = std::fs::remove_dir_all(root);
    server.abort();
}

#[tokio::test]
async fn does_not_forward_principal_on_reject_public_without_token_or_open_mode_grant() {
    let (upstream, hits, server) = echo_headers_upstream().await;
    let root = std::env::temp_dir().join(format!("tofu-front-nonfwd-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();

    // 1. Private mode: reject never reaches upstream; public without token strips & omits principal.
    let private_gate = std::sync::Arc::new(tofu_front_host::storage_auth::AuthGate::with_policy(
        std::sync::Arc::new(FakeValidator {
            token: "tofu_live_valid",
            context: auth_context(&["usage"]),
        }),
        tofu_front_host::auth_mode::AuthMode::Private,
        false,
    ));
    let private_addr = host_with_auth_and_secret(
        upstream,
        root.clone(),
        private_gate,
        Some("front-door-secret".into()),
    )
    .await;

    let rejected_401 = request(
        private_addr,
        "GET /api/v4/usage HTTP/1.1\r\nHost: front\r\nX-Tofu-Proxy-Principal: evil\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(rejected_401.starts_with("HTTP/1.1 401"), "{rejected_401}");
    assert!(
        rejected_401
            .to_ascii_lowercase()
            .contains("cache-control: no-store"),
        "{rejected_401}"
    );
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);

    let rejected_403 = request(
        private_addr,
        "GET /api/v4/oauth/subscriptions HTTP/1.1\r\nHost: front\r\nAuthorization: Bearer tofu_live_valid\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(rejected_403.starts_with("HTTP/1.1 403"), "{rejected_403}");
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);

    let public_no_token = request(
        private_addr,
        "GET /api/health HTTP/1.1\r\n\
         Host: front\r\n\
         X-Tofu-Proxy-Principal: evil\r\n\
         X-Tofu-Proxy-Principal-Ts: 1\r\n\
         X-Tofu-Proxy-Principal-Proof: evil\r\n\
         Connection: close\r\n\r\n",
    )
    .await;
    assert!(
        public_no_token.starts_with("HTTP/1.1 200"),
        "{public_no_token}"
    );
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    let public_forwarded = public_no_token.split("\r\n\r\n").nth(1).unwrap_or_default();
    assert!(
        public_forwarded
            .to_ascii_lowercase()
            .contains("x-tofu-proxy-peer: 127.0.0.1"),
        "{public_forwarded}"
    );
    assert!(
        !public_forwarded
            .to_ascii_lowercase()
            .contains("x-tofu-proxy-principal"),
        "public route without token must not forward principal headers: {public_forwarded}"
    );

    // 2. Open mode: synthetic loopback grant forwards peer claim only, never principal claim.
    let open_gate = std::sync::Arc::new(tofu_front_host::storage_auth::AuthGate::with_policy(
        std::sync::Arc::new(FakeValidator {
            token: "tofu_live_bridge",
            context: auth_context(&["agents:bridge"]),
        }),
        tofu_front_host::auth_mode::AuthMode::Open,
        false,
    ));
    let open_addr = host_with_auth_and_secret(
        upstream,
        root.clone(),
        open_gate,
        Some("front-door-secret".into()),
    )
    .await;

    let open_no_token = request(
        open_addr,
        "GET /api/v4/usage HTTP/1.1\r\n\
         Host: front\r\n\
         X-Tofu-Proxy-Principal: evil\r\n\
         Connection: close\r\n\r\n",
    )
    .await;
    assert!(open_no_token.starts_with("HTTP/1.1 200"), "{open_no_token}");
    let open_forwarded = open_no_token.split("\r\n\r\n").nth(1).unwrap_or_default();
    assert!(
        open_forwarded
            .to_ascii_lowercase()
            .contains("x-tofu-proxy-peer: 127.0.0.1"),
        "{open_forwarded}"
    );
    assert!(
        !open_forwarded
            .to_ascii_lowercase()
            .contains("x-tofu-proxy-principal"),
        "open-mode synthetic grant must not forward principal headers: {open_forwarded}"
    );

    // Bridge route with valid credential DOES forward the signed principal claim.
    let bridge_ok = request(
        open_addr,
        "POST /api/browser/poll HTTP/1.1\r\n\
         Host: front\r\n\
         X-Bridge-Secret: tofu_live_bridge\r\n\
         Content-Length: 0\r\n\
         Connection: close\r\n\r\n",
    )
    .await;
    assert!(bridge_ok.starts_with("HTTP/1.1 200"), "{bridge_ok}");
    let bridge_forwarded = bridge_ok.split("\r\n\r\n").nth(1).unwrap_or_default();
    assert_eq!(
        header_values(bridge_forwarded, "x-tofu-proxy-principal").len(),
        1,
        "{bridge_forwarded}"
    );

    let _ = std::fs::remove_dir_all(root);
    server.abort();
}

#[tokio::test]
async fn auth_gate_v4_rfc7807_head_fallback_405_and_retired_prefix_parity() {
    let (upstream, server) = upstream().await;
    let root = std::env::temp_dir().join(format!("tofu-front-v4parity-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let open_gate = std::sync::Arc::new(tofu_front_host::storage_auth::AuthGate::with_policy(
        std::sync::Arc::new(FakeValidator {
            token: "tofu_live_valid",
            context: auth_context(&["usage"]),
        }),
        tofu_front_host::auth_mode::AuthMode::Open,
        false,
    ));
    let address = host_with_auth(upstream, root.clone(), open_gate).await;

    // 1. HEAD falls back to GET operation in authz (public GET /api/v4/meta -> allowed).
    let head_meta = request(
        address,
        "HEAD /api/v4/meta HTTP/1.1\r\nHost: front\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(head_meta.starts_with("HTTP/1.1 201"), "{head_meta}");

    // 2. Wrong method on known v4 route -> 405 RFC 7807 problem+json.
    let bad_method = request(
        address,
        "POST /api/v4/auth/mode HTTP/1.1\r\nHost: front\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(bad_method.starts_with("HTTP/1.1 405"), "{bad_method}");
    assert!(
        bad_method
            .to_ascii_lowercase()
            .contains("content-type: application/problem+json"),
        "{bad_method}"
    );
    assert!(
        bad_method
            .to_ascii_lowercase()
            .contains("cache-control: no-store"),
        "{bad_method}"
    );

    // 3. Unknown /api/v4/* route -> 404 RFC 7807 problem+json.
    let not_found = request(
        address,
        "GET /api/v4/not-a-real-route HTTP/1.1\r\nHost: front\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(not_found.starts_with("HTTP/1.1 404"), "{not_found}");
    assert!(
        not_found
            .to_ascii_lowercase()
            .contains("content-type: application/problem+json"),
        "{not_found}"
    );

    // 4. Cross-site unauthenticated POST in open mode -> 401 RFC 7807 with code=permission.
    let cross_site = request(
        address,
        "POST /api/v4/messages/cost HTTP/1.1\r\n\
         Host: front\r\n\
         Origin: https://evil.example\r\n\
         Sec-Fetch-Site: cross-site\r\n\
         Content-Length: 0\r\n\
         Connection: close\r\n\r\n",
    )
    .await;
    assert!(cross_site.starts_with("HTTP/1.1 401"), "{cross_site}");
    assert!(
        cross_site
            .to_ascii_lowercase()
            .contains("content-type: application/problem+json"),
        "{cross_site}"
    );
    assert!(
        cross_site.contains("\"code\":\"permission\""),
        "{cross_site}"
    );

    // 5. Retired /api/v1/* and /api/v3/* bypass AuthGate so upstream can return 426.
    for retired in ["/api/v1/conversations", "/api/v3/conversations"] {
        let reply = request(
            address,
            &format!("GET {retired} HTTP/1.1\r\nHost: front\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert!(
            reply.starts_with("HTTP/1.1 201"),
            "retired prefix {retired} should reach upstream: {reply}"
        );
    }

    let _ = std::fs::remove_dir_all(root);
    server.abort();
}

#[tokio::test]
async fn proxies_websocket_upgrade_bidirectionally_when_push_is_unconfigured() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut req_buf = Vec::new();
        let mut chunk = [0u8; 1024];
        loop {
            let n = stream.read(&mut chunk).await.unwrap();
            req_buf.extend_from_slice(&chunk[..n]);
            if find(&req_buf, b"\r\n\r\n").is_some() {
                break;
            }
        }
        let req_text = String::from_utf8_lossy(&req_buf).to_ascii_lowercase();
        assert!(req_text.contains("upgrade: websocket"), "{req_text}");
        stream
            .write_all(
                b"HTTP/1.1 101 Switching Protocols\r\n\
                  Upgrade: websocket\r\n\
                  Connection: Upgrade\r\n\
                  Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n\r\n",
            )
            .await
            .unwrap();
        // Echo one upgraded payload back to prove bidirectional tunneling.
        let mut payload = [0u8; 4];
        stream.read_exact(&mut payload).await.unwrap();
        assert_eq!(&payload, b"ping");
        stream.write_all(b"pong").await.unwrap();
        let _ = stream.shutdown().await;
    });

    let root = std::env::temp_dir().join(format!("tofu-front-wsproxy-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let address = host(upstream, root.clone()).await;

    let mut client = TcpStream::connect(address).await.unwrap();
    client
        .write_all(
            b"GET /api/push HTTP/1.1\r\n\
              Host: front\r\n\
              Upgrade: websocket\r\n\
              Connection: Upgrade\r\n\
              Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
              Sec-WebSocket-Version: 13\r\n\r\n",
        )
        .await
        .unwrap();

    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        let n = client.read(&mut byte).await.unwrap();
        assert!(n > 0, "closed before 101 headers");
        head.push(byte[0]);
    }
    let head_text = String::from_utf8_lossy(&head);
    assert!(
        head_text.starts_with("HTTP/1.1 101"),
        "expected 101 Switching Protocols, got: {head_text}"
    );
    client.write_all(b"ping").await.unwrap();
    let mut reply = [0u8; 4];
    tokio::time::timeout(
        std::time::Duration::from_secs(3),
        client.read_exact(&mut reply),
    )
    .await
    .expect("timed out reading tunneled bytes")
    .unwrap();
    assert_eq!(&reply, b"pong");

    let _ = std::fs::remove_dir_all(root);
    server.abort();
}
