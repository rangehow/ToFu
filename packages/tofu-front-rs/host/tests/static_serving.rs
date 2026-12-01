//! Contract parity tests for static asset and public root file serving.
//!
//! Pins:
//! - GET and HEAD parity (same status, Content-Type, Cache-Control,
//!   Content-Length; empty body on HEAD)
//! - Declared public root files (`/`, `/index.html`, `/sw.js`, `/manifest.json`,
//!   `/favicon.ico`, `/favicon.svg`, `/robots.txt`, `/login`, `/signup`,
//!   `/dashboard`)
//! - Exact Cache-Control contract matching `compat_middleware.py` and commit
//!   `f4fe7c6f`: `public, max-age=31536000, immutable` ONLY for 200 OK hashed
//!   `/static/vite/assets/*` and `/vendor/*`; `no-store` for HTML, Vite
//!   manifest, and ALL 404/error responses; `no-cache` for `/sw.js`
//! - Anonymous font CORS (`Access-Control-Allow-Origin: *`) on `.woff2`/`.woff`/`.ttf`
//! - Traversal refusal on raw, percent-encoded, backslash, and NUL paths.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use tofu_front_host::{serve, Config, FrontHost};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

static NEXT_DIR_ID: AtomicUsize = AtomicUsize::new(1);

struct ParsedResponse {
    status: u16,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

fn temp_static_dir(label: &str) -> PathBuf {
    let id = NEXT_DIR_ID.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "tofu-front-static-parity-{label}-{}-{id}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

async fn dummy_upstream() -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf).await;
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 201 Created\r\nContent-Type: text/plain\r\nContent-Length: 8\r\nConnection: close\r\n\r\nupstream",
                    )
                    .await;
                let _ = stream.shutdown().await;
            });
        }
    });
    (address, handle)
}

async fn start_host(
    upstream: std::net::SocketAddr,
    static_root: PathBuf,
    index_file: PathBuf,
) -> std::net::SocketAddr {
    let config = Config {
        listen: "127.0.0.1:0".parse().unwrap(),
        upstream: format!("http://{upstream}").parse().unwrap(),
        static_root,
        index_file,
        push_secret: None,
        push_bridge: None,
        proxy_secret: None,
    };
    let host = FrontHost::new(config).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (shutdown, receiver) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let _ = serve(listener, host, receiver).await;
        drop(shutdown);
    });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    address
}

async fn send(address: std::net::SocketAddr, method: &str, path: &str) -> ParsedResponse {
    let mut stream = TcpStream::connect(address).await.unwrap();
    let raw = format!("{method} {path} HTTP/1.1\r\nHost: front\r\nConnection: close\r\n\r\n");
    stream.write_all(raw.as_bytes()).await.unwrap();
    let mut bytes = Vec::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        stream.read_to_end(&mut bytes),
    )
    .await
    .expect("host did not finish response")
    .unwrap();
    let split = bytes
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("valid HTTP response");
    let head = String::from_utf8_lossy(&bytes[..split]);
    let mut lines = head.lines();
    let status_line = lines.next().expect("status line");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse()
        .expect("numeric status");
    let mut headers = BTreeMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }
    ParsedResponse {
        status,
        headers,
        body: bytes[split + 4..].to_vec(),
    }
}

#[tokio::test]
async fn get_and_head_enforce_exact_cache_control_and_mime_across_static_routes() {
    let (upstream, server) = dummy_upstream().await;
    let root = temp_static_dir("full");
    std::fs::create_dir_all(root.join("vite/assets")).unwrap();
    std::fs::create_dir_all(root.join("vendor/katex")).unwrap();
    std::fs::create_dir_all(root.join("fonts")).unwrap();

    let index_bytes = b"<!doctype html><title>Tofu</title>";
    let login_bytes = b"<!doctype html><title>Login</title>";
    let dashboard_bytes = b"<!doctype html><title>Dashboard</title>";
    let sw_bytes = b"self.addEventListener('fetch', () => {});";
    let manifest_bytes = br#"{"name":"Tofu"}"#;
    let robots_bytes = b"User-agent: *\nDisallow:\n";
    let vite_manifest_bytes = br#"{"main":{"file":"assets/main-abc12345.js"}}"#;
    let vite_js_bytes = b"export const ready = true;";
    let vite_css_bytes = b".app{color:black}";
    let vendor_js_bytes = b"window.katex={};";
    let app_js_bytes = b"console.log('hi');";
    let page_html_bytes = b"<!doctype html><p>static html</p>";
    let font_bytes = b"wOF2fontbytes";

    let index_file = root.join("index.html");
    std::fs::write(&index_file, index_bytes).unwrap();
    std::fs::write(root.join("login.html"), login_bytes).unwrap();
    std::fs::write(root.join("dashboard.html"), dashboard_bytes).unwrap();
    std::fs::write(root.join("sw.js"), sw_bytes).unwrap();
    std::fs::write(root.join("manifest.json"), manifest_bytes).unwrap();
    std::fs::write(root.join("robots.txt"), robots_bytes).unwrap();
    std::fs::write(root.join("vite/manifest.json"), vite_manifest_bytes).unwrap();
    std::fs::write(root.join("vite/assets/main-abc12345.js"), vite_js_bytes).unwrap();
    std::fs::write(root.join("vite/assets/style-def67890.css"), vite_css_bytes).unwrap();
    std::fs::write(root.join("vendor/katex/katex.min.js"), vendor_js_bytes).unwrap();
    std::fs::write(root.join("app.js"), app_js_bytes).unwrap();
    std::fs::write(root.join("page.html"), page_html_bytes).unwrap();
    std::fs::write(root.join("fonts/inter.woff2"), font_bytes).unwrap();

    let address = start_host(upstream, root.clone(), index_file).await;

    let cases: &[(&str, &[u8], &str, &str)] = &[
        ("/", index_bytes, "text/html; charset=utf-8", "no-store"),
        (
            "/index.html",
            index_bytes,
            "text/html; charset=utf-8",
            "no-store",
        ),
        (
            "/login",
            login_bytes,
            "text/html; charset=utf-8",
            "no-store",
        ),
        (
            "/login/",
            login_bytes,
            "text/html; charset=utf-8",
            "no-store",
        ),
        (
            "/signup",
            login_bytes,
            "text/html; charset=utf-8",
            "no-store",
        ),
        (
            "/signup/",
            login_bytes,
            "text/html; charset=utf-8",
            "no-store",
        ),
        (
            "/dashboard",
            dashboard_bytes,
            "text/html; charset=utf-8",
            "no-store",
        ),
        (
            "/dashboard/",
            dashboard_bytes,
            "text/html; charset=utf-8",
            "no-store",
        ),
        (
            "/sw.js",
            sw_bytes,
            "text/javascript; charset=utf-8",
            "no-cache",
        ),
        (
            "/manifest.json",
            manifest_bytes,
            "application/json; charset=utf-8",
            "public, max-age=86400",
        ),
        (
            "/robots.txt",
            robots_bytes,
            "text/plain; charset=utf-8",
            "public, max-age=86400",
        ),
        (
            "/static/vite/manifest.json",
            vite_manifest_bytes,
            "application/json; charset=utf-8",
            "no-store",
        ),
        (
            "/static/vite/assets/main-abc12345.js",
            vite_js_bytes,
            "text/javascript; charset=utf-8",
            "public, max-age=31536000, immutable",
        ),
        (
            "/static/vite/assets/style-def67890.css",
            vite_css_bytes,
            "text/css; charset=utf-8",
            "public, max-age=31536000, immutable",
        ),
        (
            "/static/vendor/katex/katex.min.js",
            vendor_js_bytes,
            "text/javascript; charset=utf-8",
            "public, max-age=31536000, immutable",
        ),
        (
            "/static/app.js?v=1.0",
            app_js_bytes,
            "text/javascript; charset=utf-8",
            "public, max-age=604800, immutable",
        ),
        (
            "/static/app.js",
            app_js_bytes,
            "text/javascript; charset=utf-8",
            "public, max-age=300, must-revalidate",
        ),
        (
            "/static/page.html",
            page_html_bytes,
            "text/html; charset=utf-8",
            "no-store",
        ),
        (
            "/static/fonts/inter.woff2",
            font_bytes,
            "font/woff2",
            "public, max-age=86400",
        ),
    ];

    for (path, expected_body, expected_ct, expected_cc) in cases {
        let get = send(address, "GET", path).await;
        assert_eq!(get.status, 200, "GET {path}");
        assert_eq!(get.body.as_slice(), *expected_body, "GET body {path}");
        assert_eq!(
            get.headers.get("content-type").map(String::as_str),
            Some(*expected_ct),
            "GET content-type {path}"
        );
        assert_eq!(
            get.headers.get("cache-control").map(String::as_str),
            Some(*expected_cc),
            "GET cache-control {path}"
        );
        assert_eq!(
            get.headers.get("content-length").map(String::as_str),
            Some(expected_body.len().to_string().as_str()),
            "GET content-length {path}"
        );

        let head = send(address, "HEAD", path).await;
        assert_eq!(head.status, 200, "HEAD {path}");
        assert!(head.body.is_empty(), "HEAD body must be empty for {path}");
        assert_eq!(
            head.headers.get("content-type"),
            get.headers.get("content-type"),
            "HEAD content-type parity {path}"
        );
        assert_eq!(
            head.headers.get("cache-control"),
            get.headers.get("cache-control"),
            "HEAD cache-control parity {path}"
        );
        assert_eq!(
            head.headers.get("content-length"),
            get.headers.get("content-length"),
            "HEAD content-length parity {path}"
        );
    }

    // Embedded SVG favicon parity when no disk favicon exists.
    for path in ["/favicon.ico", "/favicon.svg"] {
        let get = send(address, "GET", path).await;
        assert_eq!(get.status, 200, "GET {path}");
        assert_eq!(
            get.headers.get("content-type").map(String::as_str),
            Some("image/svg+xml"),
            "{path}"
        );
        assert_eq!(
            get.headers.get("cache-control").map(String::as_str),
            Some("public, max-age=86400"),
            "{path}"
        );
        assert!(
            String::from_utf8_lossy(&get.body).starts_with("<svg "),
            "{path}"
        );

        let head = send(address, "HEAD", path).await;
        assert_eq!(head.status, 200, "HEAD {path}");
        assert!(head.body.is_empty(), "HEAD body empty for {path}");
        assert_eq!(
            head.headers.get("content-length"),
            get.headers.get("content-length")
        );
    }

    // Public fonts carry anonymous CORS; JS does not.
    let font = send(address, "GET", "/static/fonts/inter.woff2").await;
    assert_eq!(
        font.headers
            .get("access-control-allow-origin")
            .map(String::as_str),
        Some("*")
    );
    let font_head = send(address, "HEAD", "/static/fonts/inter.woff2").await;
    assert_eq!(
        font_head
            .headers
            .get("access-control-allow-origin")
            .map(String::as_str),
        Some("*")
    );
    let script = send(address, "GET", "/static/app.js").await;
    assert!(!script.headers.contains_key("access-control-allow-origin"));

    // /healthz supports HEAD as well.
    let health_head = send(address, "HEAD", "/healthz").await;
    assert_eq!(health_head.status, 200);
    assert!(health_head.body.is_empty());
    assert_eq!(
        health_head.headers.get("cache-control").map(String::as_str),
        Some("no-store")
    );

    let _ = std::fs::remove_dir_all(root);
    server.abort();
}

#[tokio::test]
async fn static_404_and_traversal_never_receive_immutable_cache_or_asset_mime() {
    let (upstream, server) = dummy_upstream().await;
    let root = temp_static_dir("errors");
    std::fs::create_dir_all(root.join("vite/assets")).unwrap();
    std::fs::write(root.join("vite/assets/exists.js"), b"ok").unwrap();

    let address = start_host(upstream, root.clone(), root.join("index.html")).await;

    let not_found_paths = [
        "/static/vite/assets/missing-deadbeef.js",
        "/static/vite/assets/missing-deadbeef.css",
        "/static/vite/assets/zh.generated-deadbeef.json",
        "/static/vendor/missing.js",
        "/static/app.js?v=0.19.3",
        "/static/vite/assets",
        "/sw.js",
        "/manifest.json",
        "/robots.txt",
        "/static/../Cargo.toml",
        "/static/vite/../../Cargo.toml",
        "/static/%2e%2e/Cargo.toml",
        "/static/..%2f..%2fetc%2fpasswd",
        "/static/a%5c..%5cCargo.toml",
        "/static/app.js%00.txt",
        "/static/bad%ZZescape.js",
    ];

    for path in not_found_paths {
        for method in ["GET", "HEAD"] {
            let reply = send(address, method, path).await;
            assert_eq!(reply.status, 404, "{method} {path}");
            assert_eq!(
                reply.headers.get("cache-control").map(String::as_str),
                Some("no-store"),
                "404 must carry Cache-Control: no-store for {method} {path}"
            );
            let ct = reply
                .headers
                .get("content-type")
                .map(String::as_str)
                .unwrap_or_default();
            assert_eq!(
                ct, "text/plain; charset=utf-8",
                "404 must never be retyped as JS/CSS for {method} {path}"
            );
            assert!(
                !reply.headers.contains_key("access-control-allow-origin"),
                "404 must not expose font CORS for {method} {path}"
            );
            if method == "HEAD" {
                assert!(reply.body.is_empty(), "HEAD 404 body must be empty: {path}");
            }
        }
    }

    let _ = std::fs::remove_dir_all(root);
    server.abort();
}
