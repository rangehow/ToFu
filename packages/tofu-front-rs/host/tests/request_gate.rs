//! Composition gate: a host with a `RequestGate` refuses a path with a typed
//! status after authentication and before native routing, while every other
//! path keeps its standalone `404` behavior.

use std::path::PathBuf;
use std::sync::Arc;
use tofu_front_host::{serve, Config, FrontHost, RequestGate, RequestRefusal};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

struct RefuseExecution;

impl RequestGate for RefuseExecution {
    fn refuse(&self, method: &http::Method, path: &str) -> Option<RequestRefusal> {
        (*method == http::Method::POST && path == "/api/v4/tasks/start").then(|| {
            RequestRefusal::new(
                http::StatusCode::SERVICE_UNAVAILABLE,
                "execution_host_unavailable",
                "Execution host unavailable",
                "The Rust-only composition has no resident execution host.",
            )
        })
    }
}

async fn host(static_root: PathBuf) -> std::net::SocketAddr {
    let config = Config {
        listen: "127.0.0.1:0".parse().unwrap(),
        upstream: "http://127.0.0.1:1".parse().unwrap(),
        static_root: static_root.clone(),
        index_file: static_root.join("index.html"),
        push_secret: None,
        push_bridge: None,
        proxy_secret: None,
    };
    let host = FrontHost::new(config)
        .unwrap()
        .with_standalone(true)
        .with_request_gate(Arc::new(RefuseExecution));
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
    .expect("host did not close the test response")
    .unwrap();
    String::from_utf8_lossy(&response).into_owned()
}

#[tokio::test]
async fn request_gate_refuses_before_native_routing() {
    let root = std::env::temp_dir().join(format!("tofu-front-gate-{}", std::process::id()));
    let address = host(root).await;

    let refused = request(
        address,
        "POST /api/v4/tasks/start HTTP/1.1\r\nHost: front\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(refused.starts_with("HTTP/1.1 503"), "{refused}");
    assert!(
        refused.contains("application/problem+json"),
        "gate refusal keeps the v4 problem envelope: {refused}"
    );
    assert!(
        refused.contains("execution_host_unavailable"),
        "gate refusal carries its typed code: {refused}"
    );

    let health = request(
        address,
        "GET /healthz HTTP/1.1\r\nHost: front\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(health.starts_with("HTTP/1.1 200"), "{health}");
    assert!(
        health.contains("\"service\":\"tofu-front-host\""),
        "{health}"
    );

    let unknown = request(
        address,
        "GET /not-a-route HTTP/1.1\r\nHost: front\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(unknown.starts_with("HTTP/1.1 404"), "{unknown}");
}
