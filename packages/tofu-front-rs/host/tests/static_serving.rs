//! Contract parity tests for static asset and public root file serving.
//!
//! Pins:
//! - GET and HEAD parity (same status, Content-Type, Cache-Control,
//!   Content-Length; empty body on HEAD)
//! - Declared public root files (`/`, `/index.html`, `/sw.js`, `/manifest.json`,
//!   `/favicon.ico`, `/favicon.svg`, `/robots.txt`, `/login`, `/signup`,
//!   `/dashboard`)
//! - Exact Cache-Control contract matching `compat_middleware` and commit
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

async fn start_host(static_root: PathBuf, index_file: PathBuf) -> std::net::SocketAddr {
    let config = Config {
        listen: "127.0.0.1:0".parse().unwrap(),
        static_root,
        index_file,
    };
    let host = FrontHost::new(config).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (shutdown, receiver) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let _ = serve(listener, host, receiver).await;
        drop(shutdown);
    });
    address
}

async fn send(address: std::net::SocketAddr, method: &str, path: &str) -> ParsedResponse {
    send_with_headers(address, method, path, &[]).await
}

async fn send_with_headers(
    address: std::net::SocketAddr,
    method: &str,
    path: &str,
    extra_headers: &[(&str, &str)],
) -> ParsedResponse {
    let mut stream = TcpStream::connect(address).await.unwrap();
    let mut raw = format!("{method} {path} HTTP/1.1\r\nHost: front\r\n");
    for (name, value) in extra_headers {
        raw.push_str(&format!("{name}: {value}\r\n"));
    }
    raw.push_str("Connection: close\r\n\r\n");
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

    let address = start_host(root.clone(), index_file).await;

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
            "public, max-age=43200",
        ),
        (
            "/dashboard/",
            dashboard_bytes,
            "text/html; charset=utf-8",
            "public, max-age=43200",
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
            "application/json",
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
            "application/json",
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

    // Favicon fallbacks match the app-shell logo: direct document tabs
    // (PDFs, images) have no HTML <link rel="icon"> and fall back to these
    // routes, so `/favicon.ico` must be a real multi-size ICO rather than the
    // old padded 32x32 SVG.
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .canonicalize()
        .unwrap();
    let expected_ico = std::fs::read(repo_root.join("static/icons/tofu.ico")).unwrap();
    let expected_svg = std::fs::read(repo_root.join("static/icons/tofu-welcome.svg")).unwrap();

    let ico = send(address, "GET", "/favicon.ico").await;
    assert_eq!(ico.status, 200, "GET /favicon.ico");
    assert_eq!(
        ico.headers.get("content-type").map(String::as_str),
        Some("image/x-icon"),
        "/favicon.ico"
    );
    assert_eq!(
        ico.headers.get("cache-control").map(String::as_str),
        Some("public, max-age=86400"),
        "/favicon.ico"
    );
    assert_eq!(ico.body, expected_ico, "/favicon.ico body");
    assert_eq!(&ico.body[..4], b"\x00\x00\x01\x00");

    let ico_head = send(address, "HEAD", "/favicon.ico").await;
    assert_eq!(ico_head.status, 200, "HEAD /favicon.ico");
    assert!(ico_head.body.is_empty(), "HEAD /favicon.ico body empty");
    assert_eq!(
        ico_head.headers.get("content-type"),
        ico.headers.get("content-type"),
        "HEAD content-type parity /favicon.ico"
    );
    assert_eq!(
        ico_head.headers.get("content-length"),
        ico.headers.get("content-length"),
        "HEAD content-length parity /favicon.ico"
    );

    let svg = send(address, "GET", "/favicon.svg").await;
    assert_eq!(svg.status, 200, "GET /favicon.svg");
    assert_eq!(
        svg.headers.get("content-type").map(String::as_str),
        Some("image/svg+xml; charset=utf-8"),
        "/favicon.svg"
    );
    assert_eq!(
        svg.headers.get("cache-control").map(String::as_str),
        Some("public, max-age=86400"),
        "/favicon.svg"
    );
    assert_eq!(svg.body, expected_svg, "/favicon.svg body");
    assert!(
        String::from_utf8_lossy(&svg.body).contains("viewBox=\"47 33 166 188\""),
        "/favicon.svg must stay tightly cropped to the app logo artwork"
    );

    let svg_head = send(address, "HEAD", "/favicon.svg").await;
    assert_eq!(svg_head.status, 200, "HEAD /favicon.svg");
    assert!(svg_head.body.is_empty(), "HEAD /favicon.svg body empty");
    assert_eq!(
        svg_head.headers.get("content-type"),
        svg.headers.get("content-type"),
        "HEAD content-type parity /favicon.svg"
    );
    assert_eq!(
        svg_head.headers.get("content-length"),
        svg.headers.get("content-length"),
        "HEAD content-length parity /favicon.svg"
    );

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
}

#[tokio::test]
async fn static_404_and_traversal_never_receive_immutable_cache_or_asset_mime() {
    let root = temp_static_dir("errors");
    std::fs::create_dir_all(root.join("vite/assets")).unwrap();
    std::fs::write(root.join("vite/assets/exists.js"), b"ok").unwrap();

    let address = start_host(root.clone(), root.join("index.html")).await;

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
}

#[tokio::test]
async fn conditional_etag_last_modified_and_304_preserve_cache_and_font_cors() {
    let root = temp_static_dir("conditional");
    std::fs::create_dir_all(root.join("vite/assets")).unwrap();
    std::fs::create_dir_all(root.join("fonts")).unwrap();

    let asset_bytes = b"export const answer = 42;\n";
    let font_bytes = b"wOF2font-payload-bytes";
    std::fs::write(root.join("vite/assets/main-deadbeef.js"), asset_bytes).unwrap();
    std::fs::write(root.join("fonts/inter.woff2"), font_bytes).unwrap();

    let address = start_host(root.clone(), root.join("index.html")).await;

    let path = "/static/vite/assets/main-deadbeef.js";
    let get = send_with_headers(address, "GET", path, &[("X-Request-ID", "static-cond-1")]).await;
    assert_eq!(get.status, 200);
    assert_eq!(get.body.as_slice(), asset_bytes);
    assert_eq!(
        get.headers.get("accept-ranges").map(String::as_str),
        Some("bytes")
    );
    assert_eq!(
        get.headers.get("x-request-id").map(String::as_str),
        Some("static-cond-1")
    );
    let etag = get
        .headers
        .get("etag")
        .expect("200 static response must carry ETag")
        .clone();
    let last_modified = get
        .headers
        .get("last-modified")
        .expect("200 static response must carry Last-Modified")
        .clone();
    assert!(etag.starts_with('"') && etag.ends_with('"'), "etag={etag}");
    assert!(last_modified.ends_with(" GMT"), "lm={last_modified}");

    // HEAD carries identical ETag, Last-Modified, Accept-Ranges, Cache-Control, Content-Length.
    let head = send(address, "HEAD", path).await;
    assert_eq!(head.status, 200);
    assert!(head.body.is_empty());
    assert_eq!(head.headers.get("etag"), Some(&etag));
    assert_eq!(head.headers.get("last-modified"), Some(&last_modified));
    assert_eq!(
        head.headers.get("accept-ranges").map(String::as_str),
        Some("bytes")
    );

    // Exact strong If-None-Match -> 304 Not Modified with empty body and preserved Cache-Control & ETag.
    for method in ["GET", "HEAD"] {
        let not_mod = send_with_headers(address, method, path, &[("If-None-Match", &etag)]).await;
        assert_eq!(not_mod.status, 304, "{method} strong ETag 304");
        assert!(not_mod.body.is_empty(), "{method} 304 body must be empty");
        assert_eq!(not_mod.headers.get("etag"), Some(&etag));
        assert_eq!(not_mod.headers.get("last-modified"), Some(&last_modified));
        assert_eq!(
            not_mod.headers.get("cache-control").map(String::as_str),
            Some("public, max-age=31536000, immutable")
        );
    }

    // Weak ETag and multi-tag list match under RFC 9110 weak comparison.
    let weak = format!("\"stale\", W/{etag}, \"other\"");
    let weak_304 = send_with_headers(address, "GET", path, &[("If-None-Match", &weak)]).await;
    assert_eq!(weak_304.status, 304);
    assert!(weak_304.body.is_empty());

    // Wildcard If-None-Match -> 304.
    let wild_304 = send_with_headers(address, "GET", path, &[("If-None-Match", "*")]).await;
    assert_eq!(wild_304.status, 304);
    assert!(wild_304.body.is_empty());

    // Mismatched If-None-Match -> 200 OK even if If-Modified-Since matches (RFC 9110 §13.1.3).
    let mismatch = send_with_headers(
        address,
        "GET",
        path,
        &[
            ("If-None-Match", "\"wrong-etag\""),
            ("If-Modified-Since", &last_modified),
        ],
    )
    .await;
    assert_eq!(mismatch.status, 200);
    assert_eq!(mismatch.body.as_slice(), asset_bytes);

    // If-Modified-Since without If-None-Match -> 304 when unchanged, 200 when older.
    let ims_304 = send_with_headers(
        address,
        "GET",
        path,
        &[("If-Modified-Since", &last_modified)],
    )
    .await;
    assert_eq!(ims_304.status, 304);
    assert!(ims_304.body.is_empty());

    let ims_200 = send_with_headers(
        address,
        "GET",
        path,
        &[("If-Modified-Since", "Thu, 01 Jan 1970 00:00:00 GMT")],
    )
    .await;
    assert_eq!(ims_200.status, 200);
    assert_eq!(ims_200.body.as_slice(), asset_bytes);

    // Public font 304 preserves Access-Control-Allow-Origin: *.
    let font_200 = send(address, "GET", "/static/fonts/inter.woff2").await;
    let font_etag = font_200.headers.get("etag").unwrap().clone();
    let font_304 = send_with_headers(
        address,
        "GET",
        "/static/fonts/inter.woff2",
        &[("If-None-Match", &font_etag)],
    )
    .await;
    assert_eq!(font_304.status, 304);
    assert!(font_304.body.is_empty());
    assert_eq!(
        font_304
            .headers
            .get("access-control-allow-origin")
            .map(String::as_str),
        Some("*")
    );

    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn byte_ranges_if_range_and_416_enforce_rfc9110_and_no_store_on_error() {
    let root = temp_static_dir("ranges");
    std::fs::create_dir_all(root.join("vite/assets")).unwrap();
    std::fs::create_dir_all(root.join("fonts")).unwrap();

    let payload = b"0123456789abcdef"; // 16 bytes
    std::fs::write(root.join("vite/assets/chunk-1234.js"), payload).unwrap();
    std::fs::write(root.join("vite/assets/empty.js"), b"").unwrap();
    std::fs::write(root.join("fonts/glyphs.woff2"), payload).unwrap();

    let address = start_host(root.clone(), root.join("index.html")).await;
    let path = "/static/vite/assets/chunk-1234.js";

    let full = send(address, "GET", path).await;
    assert_eq!(full.status, 200);
    let etag = full.headers.get("etag").unwrap().clone();
    let last_modified = full.headers.get("last-modified").unwrap().clone();

    // 1. Bounded range: bytes=2-5 -> "2345"
    let bounded = send_with_headers(address, "GET", path, &[("Range", "bytes=2-5")]).await;
    assert_eq!(bounded.status, 206);
    assert_eq!(bounded.body.as_slice(), b"2345");
    assert_eq!(
        bounded.headers.get("content-range").map(String::as_str),
        Some("bytes 2-5/16")
    );
    assert_eq!(
        bounded.headers.get("content-length").map(String::as_str),
        Some("4")
    );
    assert_eq!(
        bounded.headers.get("accept-ranges").map(String::as_str),
        Some("bytes")
    );
    assert_eq!(bounded.headers.get("etag"), Some(&etag));
    assert_eq!(bounded.headers.get("last-modified"), Some(&last_modified));
    assert_eq!(
        bounded.headers.get("cache-control").map(String::as_str),
        Some("public, max-age=31536000, immutable")
    );

    // HEAD parity on 206 Partial Content.
    let bounded_head = send_with_headers(address, "HEAD", path, &[("Range", "bytes=2-5")]).await;
    assert_eq!(bounded_head.status, 206);
    assert!(bounded_head.body.is_empty());
    assert_eq!(
        bounded_head.headers.get("content-range"),
        bounded.headers.get("content-range")
    );
    assert_eq!(
        bounded_head.headers.get("content-length"),
        bounded.headers.get("content-length")
    );
    assert_eq!(bounded_head.headers.get("etag"), Some(&etag));

    // 2. Open-ended range: bytes=12- -> "cdef"
    let open = send_with_headers(address, "GET", path, &[("Range", "bytes=12-")]).await;
    assert_eq!(open.status, 206);
    assert_eq!(open.body.as_slice(), b"cdef");
    assert_eq!(
        open.headers.get("content-range").map(String::as_str),
        Some("bytes 12-15/16")
    );
    assert_eq!(
        open.headers.get("content-length").map(String::as_str),
        Some("4")
    );

    // 3. Suffix range: bytes=-5 -> "bcdef", and suffix exceeding length clamps to 0-15.
    let suffix = send_with_headers(address, "GET", path, &[("Range", "bytes=-5")]).await;
    assert_eq!(suffix.status, 206);
    assert_eq!(suffix.body.as_slice(), b"bcdef");
    assert_eq!(
        suffix.headers.get("content-range").map(String::as_str),
        Some("bytes 11-15/16")
    );

    let huge_suffix = send_with_headers(address, "GET", path, &[("Range", "bytes=-999")]).await;
    assert_eq!(huge_suffix.status, 206);
    assert_eq!(huge_suffix.body.as_slice(), payload);
    assert_eq!(
        huge_suffix.headers.get("content-range").map(String::as_str),
        Some("bytes 0-15/16")
    );

    // 4. End past EOF clamps to total - 1.
    let clamped = send_with_headers(address, "GET", path, &[("Range", "bytes=10-99")]).await;
    assert_eq!(clamped.status, 206);
    assert_eq!(clamped.body.as_slice(), b"abcdef");
    assert_eq!(
        clamped.headers.get("content-range").map(String::as_str),
        Some("bytes 10-15/16")
    );

    // 5. If-Range strong ETag match -> 206; weak ETag or mismatch -> full 200;
    //    matching Last-Modified -> 206; older Last-Modified -> full 200.
    let if_range_match = send_with_headers(
        address,
        "GET",
        path,
        &[("Range", "bytes=0-3"), ("If-Range", &etag)],
    )
    .await;
    assert_eq!(if_range_match.status, 206);
    assert_eq!(if_range_match.body.as_slice(), b"0123");

    let weak_etag = format!("W/{etag}");
    let if_range_weak = send_with_headers(
        address,
        "GET",
        path,
        &[("Range", "bytes=0-3"), ("If-Range", &weak_etag)],
    )
    .await;
    assert_eq!(if_range_weak.status, 200);
    assert_eq!(if_range_weak.body.as_slice(), payload);

    let if_range_mismatch = send_with_headers(
        address,
        "GET",
        path,
        &[("Range", "bytes=0-3"), ("If-Range", "\"stale\"")],
    )
    .await;
    assert_eq!(if_range_mismatch.status, 200);
    assert_eq!(if_range_mismatch.body.as_slice(), payload);

    let if_range_date_ok = send_with_headers(
        address,
        "GET",
        path,
        &[("Range", "bytes=0-3"), ("If-Range", &last_modified)],
    )
    .await;
    assert_eq!(if_range_date_ok.status, 206);
    assert_eq!(if_range_date_ok.body.as_slice(), b"0123");

    let if_range_date_old = send_with_headers(
        address,
        "GET",
        path,
        &[
            ("Range", "bytes=0-3"),
            ("If-Range", "Thu, 01 Jan 1970 00:00:00 GMT"),
        ],
    )
    .await;
    assert_eq!(if_range_date_old.status, 200);
    assert_eq!(if_range_date_old.body.as_slice(), payload);

    // 6. Unsatisfiable ranges -> 416 with Content-Range: bytes */<size> and Cache-Control: no-store.
    for (target, range, expected_cr) in [
        (path, "bytes=16-20", "bytes */16"),
        (path, "bytes=16-", "bytes */16"),
        (path, "bytes=-0", "bytes */16"),
        ("/static/vite/assets/empty.js", "bytes=0-0", "bytes */0"),
        ("/static/fonts/glyphs.woff2", "bytes=99-100", "bytes */16"),
    ] {
        for method in ["GET", "HEAD"] {
            let reply = send_with_headers(address, method, target, &[("Range", range)]).await;
            assert_eq!(reply.status, 416, "{method} {target} {range}");
            assert!(reply.body.is_empty());
            assert_eq!(
                reply.headers.get("content-range").map(String::as_str),
                Some(expected_cr)
            );
            assert_eq!(
                reply.headers.get("accept-ranges").map(String::as_str),
                Some("bytes")
            );
            assert_eq!(
                reply.headers.get("cache-control").map(String::as_str),
                Some("no-store")
            );
            assert_eq!(
                reply.headers.get("content-type").map(String::as_str),
                Some("text/plain; charset=utf-8")
            );
            assert!(!reply.headers.contains_key("access-control-allow-origin"));
        }
    }

    // 7. Font 206 preserves anonymous CORS; multi-range or invalid range falls back to 200.
    let font_206 = send_with_headers(
        address,
        "GET",
        "/static/fonts/glyphs.woff2",
        &[("Range", "bytes=0-3")],
    )
    .await;
    assert_eq!(font_206.status, 206);
    assert_eq!(font_206.body.as_slice(), b"0123");
    assert_eq!(
        font_206
            .headers
            .get("access-control-allow-origin")
            .map(String::as_str),
        Some("*")
    );

    for ignored_range in ["bytes=0-1, 4-5", "bytes=9-2", "items=0-3"] {
        let reply = send_with_headers(address, "GET", path, &[("Range", ignored_range)]).await;
        assert_eq!(reply.status, 200, "ignored range {ignored_range}");
        assert_eq!(reply.body.as_slice(), payload);
    }

    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn unrendered_index_template_returns_not_found_without_native_routes() {
    let root = temp_static_dir("index-template");
    let index_file = root.join("index.html");
    std::fs::write(
        &index_file,
        b"<!doctype html><html><body><!-- TOFU_APP_ASSETS --></body></html>",
    )
    .unwrap();

    let address = start_host(root.clone(), index_file).await;
    let reply = send(address, "GET", "/").await;
    assert_eq!(reply.status, 404);

    let _ = std::fs::remove_dir_all(root);
}

/// The strong-validator cache must serve repeat conditional requests without
/// changing semantics: unchanged bytes keep the same ETag (304), and a
/// same-size rewrite with a newer mtime invalidates to the new ETag (200).
/// Range requests after the validator is cached stream the exact slice.
#[tokio::test]
async fn validator_cache_revalidates_and_invalidates_on_mtime_change() {
    let root = temp_static_dir("validator-cache");
    std::fs::create_dir_all(root.join("vite/assets")).unwrap();
    let index_file = root.join("index.html");
    std::fs::write(&index_file, b"<!doctype html><title>x</title>").unwrap();
    let asset = root.join("vite/assets/main-cachetest.js");
    // 4 KiB payload so the streaming body crosses chunk boundaries.
    let payload_v1 = vec![b'a'; 4096];
    std::fs::write(&asset, &payload_v1).unwrap();

    let address = start_host(root.clone(), index_file).await;
    let path = "/static/vite/assets/main-cachetest.js";

    let first = send(address, "GET", path).await;
    assert_eq!(first.status, 200);
    assert_eq!(first.body, payload_v1);
    let etag_v1 = first.headers.get("etag").expect("etag").clone();

    // Repeat conditional request: same identity, still 304.
    let second = send_with_headers(address, "GET", path, &[("If-None-Match", &etag_v1)]).await;
    assert_eq!(second.status, 304);
    assert!(second.body.is_empty());

    // Range after caching: exact streamed slice.
    let ranged = send_with_headers(address, "GET", path, &[("Range", "bytes=10-19")]).await;
    assert_eq!(ranged.status, 206);
    assert_eq!(ranged.body, vec![b'a'; 10]);
    assert_eq!(
        ranged.headers.get("content-range").map(String::as_str),
        Some("bytes 10-19/4096")
    );

    // Same-size rewrite with a strictly newer mtime: validator must change.
    let payload_v2 = vec![b'b'; 4096];
    std::fs::write(&asset, &payload_v2).unwrap();
    let later = std::time::SystemTime::now() + std::time::Duration::from_secs(10);
    std::fs::File::open(&asset)
        .unwrap()
        .set_modified(later)
        .unwrap();

    let stale = send_with_headers(address, "GET", path, &[("If-None-Match", &etag_v1)]).await;
    assert_eq!(stale.status, 200);
    assert_eq!(stale.body, payload_v2);
    let etag_v2 = stale.headers.get("etag").expect("etag").clone();
    assert_ne!(etag_v1, etag_v2);

    let fresh = send_with_headers(address, "GET", path, &[("If-None-Match", &etag_v2)]).await;
    assert_eq!(fresh.status, 304);

    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn gzip_negotiation_caches_compressed_assets_preserves_range_and_skips_fonts() {
    use flate2::read::GzDecoder;
    use std::io::Read as _;

    let root = temp_static_dir("gzip");
    std::fs::create_dir_all(root.join("vite/assets")).unwrap();
    std::fs::create_dir_all(root.join("fonts")).unwrap();
    let index_file = root.join("index.html");
    std::fs::write(&index_file, b"<!doctype html><title>x</title>").unwrap();

    let js_payload = "export const tofu = '数据不出本地，交付逐项可溯源';\n".repeat(120);
    let font_payload = vec![0x5a_u8; 4096];
    std::fs::write(
        root.join("vite/assets/app-gztest.js"),
        js_payload.as_bytes(),
    )
    .unwrap();
    std::fs::write(root.join("fonts/inter.woff2"), &font_payload).unwrap();

    let address = start_host(root.clone(), index_file).await;
    let js_path = "/static/vite/assets/app-gztest.js";

    // 1. Gzip request compresses JS dramatically, emits Vary + distinct -gz ETag, and decodes identically.
    let gz = send_with_headers(address, "GET", js_path, &[("Accept-Encoding", "gzip, br")]).await;
    assert_eq!(gz.status, 200);
    assert_eq!(
        gz.headers.get("content-encoding").map(String::as_str),
        Some("gzip")
    );
    assert_eq!(
        gz.headers.get("vary").map(String::as_str),
        Some("Accept-Encoding")
    );
    assert!(
        gz.body.len() * 5 < js_payload.len(),
        "expected >5x gzip compression on JS"
    );
    let gz_etag = gz.headers.get("etag").expect("gz etag").clone();
    assert!(gz_etag.ends_with("-gz\""), "gz_etag={gz_etag}");

    let mut decoded = String::new();
    GzDecoder::new(&gz.body[..])
        .read_to_string(&mut decoded)
        .unwrap();
    assert_eq!(decoded, js_payload);

    // 2. HEAD parity with Accept-Encoding: gzip matches exact compressed Content-Length and -gz ETag.
    let gz_head = send_with_headers(address, "HEAD", js_path, &[("Accept-Encoding", "gzip")]).await;
    assert_eq!(gz_head.status, 200);
    assert!(gz_head.body.is_empty());
    assert_eq!(
        gz_head.headers.get("content-encoding").map(String::as_str),
        Some("gzip")
    );
    assert_eq!(
        gz_head.headers.get("content-length"),
        gz.headers.get("content-length")
    );
    assert_eq!(gz_head.headers.get("etag"), Some(&gz_etag));

    // 3. Conditional 304 matches the -gz ETag immediately.
    let gz_304 = send_with_headers(
        address,
        "GET",
        js_path,
        &[("Accept-Encoding", "gzip"), ("If-None-Match", &gz_etag)],
    )
    .await;
    assert_eq!(gz_304.status, 304);
    assert!(gz_304.body.is_empty());

    // 4. Explicit gzip;q=0 refuses compression and serves raw bytes.
    let refused =
        send_with_headers(address, "GET", js_path, &[("Accept-Encoding", "gzip;q=0")]).await;
    assert_eq!(refused.status, 200);
    assert!(!refused.headers.contains_key("content-encoding"));
    assert_eq!(refused.body, js_payload.as_bytes());

    // 5. Range request with Accept-Encoding: gzip always serves exact raw byte slice (206).
    let ranged = send_with_headers(
        address,
        "GET",
        js_path,
        &[("Accept-Encoding", "gzip"), ("Range", "bytes=0-15")],
    )
    .await;
    assert_eq!(ranged.status, 206);
    assert!(!ranged.headers.contains_key("content-encoding"));
    assert_eq!(ranged.body.as_slice(), &js_payload.as_bytes()[..16]);

    // 6. Already-compressed WOFF2 font is never re-compressed.
    let font = send_with_headers(
        address,
        "GET",
        "/static/fonts/inter.woff2",
        &[("Accept-Encoding", "gzip")],
    )
    .await;
    assert_eq!(font.status, 200);
    assert!(!font.headers.contains_key("content-encoding"));
    assert_eq!(font.body, font_payload);

    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn apple_touch_icon_routes_never_404_with_or_without_png_and_repo_robots_exists() {
    let root = temp_static_dir("apple-touch-icon");
    std::fs::create_dir_all(root.join("icons")).unwrap();
    let png_bytes = b"\x89PNG\r\n\x1a\nfake-pwa-192";
    std::fs::write(root.join("icons/pwa-192.png"), png_bytes).unwrap();
    let address = start_host(root.clone(), root.join("index.html")).await;

    for path in ["/apple-touch-icon.png", "/apple-touch-icon-precomposed.png"] {
        let reply = send(address, "GET", path).await;
        assert_eq!(reply.status, 200, "GET {path}");
        assert_eq!(
            reply.headers.get("content-type").map(String::as_str),
            Some("image/png"),
            "GET {path}"
        );
        assert_eq!(reply.body.as_slice(), png_bytes, "GET {path}");

        let head = send(address, "HEAD", path).await;
        assert_eq!(head.status, 200, "HEAD {path}");
        assert!(head.body.is_empty(), "HEAD {path}");
    }
    let _ = std::fs::remove_dir_all(root);

    // Without pwa-192.png on disk, falls back to embedded SVG instead of 404.
    let empty_root = temp_static_dir("apple-touch-icon-fallback");
    let fallback_addr = start_host(empty_root.clone(), empty_root.join("index.html")).await;
    for path in ["/apple-touch-icon.png", "/apple-touch-icon-precomposed.png"] {
        let reply = send(fallback_addr, "GET", path).await;
        assert_eq!(reply.status, 200, "fallback GET {path}");
        assert_eq!(
            reply.headers.get("content-type").map(String::as_str),
            Some("image/svg+xml; charset=utf-8"),
            "fallback GET {path}"
        );
    }
    let _ = std::fs::remove_dir_all(empty_root);

    // Repository static/robots.txt exists so live deployments serve /robots.txt with 200.
    let repo_robots = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .join("static/robots.txt");
    assert!(
        repo_robots.is_file(),
        "expected static/robots.txt to exist at {}",
        repo_robots.display()
    );
}

#[tokio::test]
async fn favicon_routes_prefer_static_overrides_then_icons_dir() {
    let root = temp_static_dir("favicons-icons");
    std::fs::create_dir_all(root.join("icons")).unwrap();
    let ico = b"\x00\x00\x01\x00preferred-ico";
    let svg = b"<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 32 32\"/>";
    std::fs::write(root.join("icons/tofu.ico"), ico).unwrap();
    std::fs::write(root.join("icons/tofu-welcome.svg"), svg).unwrap();
    let address = start_host(root.clone(), root.join("index.html")).await;

    let served_ico = send(address, "GET", "/favicon.ico").await;
    assert_eq!(served_ico.status, 200);
    assert_eq!(
        served_ico.headers.get("content-type").map(String::as_str),
        Some("image/x-icon")
    );
    assert_eq!(served_ico.body.as_slice(), ico);

    let served_svg = send(address, "GET", "/favicon.svg").await;
    assert_eq!(served_svg.status, 200);
    assert_eq!(
        served_svg.headers.get("content-type").map(String::as_str),
        Some("image/svg+xml; charset=utf-8")
    );
    assert_eq!(served_svg.body.as_slice(), svg);
    let _ = std::fs::remove_dir_all(root);

    let override_root = temp_static_dir("favicons-override");
    std::fs::create_dir_all(override_root.join("icons")).unwrap();
    let override_ico = b"\x00\x00\x01\x00override-ico";
    let override_svg = b"<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 1 1\"/>";
    std::fs::write(override_root.join("favicon.ico"), override_ico).unwrap();
    std::fs::write(override_root.join("favicon.svg"), override_svg).unwrap();
    std::fs::write(override_root.join("icons/tofu.ico"), ico).unwrap();
    std::fs::write(override_root.join("icons/tofu-welcome.svg"), svg).unwrap();
    let override_address =
        start_host(override_root.clone(), override_root.join("index.html")).await;

    let served_override_ico = send(override_address, "GET", "/favicon.ico").await;
    assert_eq!(served_override_ico.status, 200);
    assert_eq!(served_override_ico.body.as_slice(), override_ico);
    let served_override_svg = send(override_address, "GET", "/favicon.svg").await;
    assert_eq!(served_override_svg.status, 200);
    assert_eq!(served_override_svg.body.as_slice(), override_svg);
    let _ = std::fs::remove_dir_all(override_root);
}
