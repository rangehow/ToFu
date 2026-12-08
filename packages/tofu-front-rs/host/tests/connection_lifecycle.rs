//! Connection lifecycle hardening tests for `tofu_front_host::serve_with_timeouts`.
//!
//! Pins:
//! - Stalled zero-byte TCP connections close after `first_byte` timeout
//!   (preventing `auto::Builder`'s `ReadVersion` from leaking sockets forever).
//! - Idle HTTP/1.1 keep-alive connections close after `header_and_idle` timeout.
//! - Keep-alive connections reuse the socket across requests before timeout and
//!   drain cleanly on graceful shutdown.

use std::net::SocketAddr;
use std::time::{Duration, Instant};
use tofu_front_host::{serve_with_timeouts, Config, FrontHost, ServeTimeouts};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

struct RunningHost {
    addr: SocketAddr,
    shutdown: Option<oneshot::Sender<()>>,
    task: JoinHandle<Result<(), String>>,
}

impl RunningHost {
    async fn shutdown(mut self) -> Result<(), String> {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        tokio::time::timeout(Duration::from_secs(2), self.task)
            .await
            .expect("serve_with_timeouts did not finish before test deadline")
            .expect("serve_with_timeouts task panicked")
    }
}

async fn start_host(label: &str, timeouts: ServeTimeouts) -> RunningHost {
    let root = std::env::temp_dir().join(format!(
        "tofu-front-conn-lifecycle-{label}-{}",
        std::process::id()
    ));
    let config = Config {
        listen: "127.0.0.1:0".parse().unwrap(),
        static_root: root.clone(),
        index_file: root.join("index.html"),
    };
    let host = FrontHost::new(config).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(async move {
        serve_with_timeouts(listener, host, shutdown_rx, timeouts)
            .await
            .map_err(|err| err.to_string())
    });
    RunningHost {
        addr,
        shutdown: Some(shutdown_tx),
        task,
    }
}

/// Read a single complete HTTP/1.1 response with a `Content-Length` header from
/// a keep-alive TCP stream without waiting for EOF.
async fn read_http1_response(stream: &mut TcpStream) -> String {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    let head_end = loop {
        if let Some(pos) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
            break pos + 4;
        }
        let n = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut chunk))
            .await
            .expect("timed out waiting for HTTP response headers")
            .expect("failed reading HTTP response headers");
        assert!(n > 0, "unexpected EOF while reading HTTP response headers");
        buf.extend_from_slice(&chunk[..n]);
    };

    let head = String::from_utf8_lossy(&buf[..head_end]);
    let content_length: usize = head
        .lines()
        .skip(1)
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.trim()
                .eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())
                .flatten()
        })
        .expect("HTTP/1.1 response must include Content-Length");

    while buf.len() < head_end + content_length {
        let n = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut chunk))
            .await
            .expect("timed out waiting for HTTP response body")
            .expect("failed reading HTTP response body");
        assert!(n > 0, "unexpected EOF while reading HTTP response body");
        buf.extend_from_slice(&chunk[..n]);
    }

    String::from_utf8_lossy(&buf[..head_end + content_length]).into_owned()
}

#[tokio::test]
async fn stalled_zero_byte_connection_closes_after_first_byte_timeout() {
    let timeouts = ServeTimeouts {
        first_byte: Duration::from_millis(120),
        header_and_idle: Duration::from_secs(5),
        shutdown_drain: Duration::from_secs(2),
    };
    let server = start_host("zero-byte", timeouts).await;

    let mut stream = TcpStream::connect(server.addr).await.unwrap();
    let started = Instant::now();

    let mut buf = [0u8; 64];
    let read = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut buf))
        .await
        .expect("server did not close stalled zero-byte connection in time");
    let elapsed = started.elapsed();

    match read {
        Ok(0) => {}
        Ok(n) => panic!("expected EOF on stalled zero-byte connection, read {n} bytes"),
        Err(err) if err.kind() == std::io::ErrorKind::ConnectionReset => {}
        Err(err) => panic!("unexpected read error on stalled zero-byte connection: {err}"),
    }
    assert!(
        elapsed >= Duration::from_millis(80),
        "connection closed too early before first_byte timeout ({elapsed:?})"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "connection closed too late after first_byte timeout ({elapsed:?})"
    );

    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn idle_http1_keep_alive_connection_closes_after_idle_timeout() {
    let timeouts = ServeTimeouts {
        first_byte: Duration::from_secs(5),
        header_and_idle: Duration::from_millis(150),
        shutdown_drain: Duration::from_secs(2),
    };
    let server = start_host("idle-ka", timeouts).await;

    let mut stream = TcpStream::connect(server.addr).await.unwrap();
    stream
        .write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: keep-alive\r\n\r\n")
        .await
        .unwrap();

    let response = read_http1_response(&mut stream).await;
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(
        response.contains("\"service\":\"tofu-front-host\""),
        "{response}"
    );

    let idle_started = Instant::now();
    let mut buf = [0u8; 64];
    let read = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut buf))
        .await
        .expect("server did not close idle keep-alive connection in time");
    let elapsed = idle_started.elapsed();

    match read {
        Ok(0) => {}
        Ok(n) => panic!(
            "expected EOF on idle keep-alive connection, read {n} bytes: {:?}",
            String::from_utf8_lossy(&buf[..n])
        ),
        Err(err) if err.kind() == std::io::ErrorKind::ConnectionReset => {}
        Err(err) => panic!("unexpected read error on idle keep-alive connection: {err}"),
    }
    assert!(
        elapsed >= Duration::from_millis(100),
        "idle keep-alive connection closed too early ({elapsed:?})"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "idle keep-alive connection closed too late ({elapsed:?})"
    );

    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn keep_alive_reuses_connection_before_timeout_and_graceful_shutdown_drains() {
    let timeouts = ServeTimeouts {
        first_byte: Duration::from_secs(5),
        header_and_idle: Duration::from_secs(2),
        shutdown_drain: Duration::from_secs(2),
    };
    let server = start_host("reuse-drain", timeouts).await;

    let mut stream = TcpStream::connect(server.addr).await.unwrap();
    let req = b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: keep-alive\r\n\r\n";

    stream.write_all(req).await.unwrap();
    let first = read_http1_response(&mut stream).await;
    assert!(first.starts_with("HTTP/1.1 200"), "{first}");
    assert!(first.contains("\"service\":\"tofu-front-host\""), "{first}");

    stream.write_all(req).await.unwrap();
    let second = read_http1_response(&mut stream).await;
    assert!(second.starts_with("HTTP/1.1 200"), "{second}");
    assert!(
        second.contains("\"service\":\"tofu-front-host\""),
        "{second}"
    );

    // Graceful shutdown should close the idle keep-alive socket and finish
    // promptly rather than waiting for the full `shutdown_drain` deadline.
    let shutdown_started = Instant::now();
    server.shutdown().await.unwrap();
    let shutdown_elapsed = shutdown_started.elapsed();
    assert!(
        shutdown_elapsed < Duration::from_millis(1500),
        "graceful shutdown did not drain idle keep-alive connection promptly ({shutdown_elapsed:?})"
    );

    let mut buf = [0u8; 64];
    let read = tokio::time::timeout(Duration::from_secs(1), stream.read(&mut buf))
        .await
        .expect("idle keep-alive socket did not observe EOF after graceful shutdown");
    match read {
        Ok(0) => {}
        Ok(n) => panic!("expected EOF after graceful shutdown, read {n} bytes"),
        Err(err) if err.kind() == std::io::ErrorKind::ConnectionReset => {}
        Err(err) => panic!("unexpected read error after graceful shutdown: {err}"),
    }
}
