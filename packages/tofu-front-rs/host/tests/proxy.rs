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
    let address = host_with_auth(upstream, root, gate).await;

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
    server.abort();
}
