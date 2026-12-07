//! Shared outbound HTTP/HTTPS client, SSE channel body, SSRF guard, and
//! owner-scoped model-routing provider resolver (`unsafe_code = "forbid"`,
//! zero new Cargo crates).
//!
//! Transport strategy:
//! - Plain `http://` requests use `hyper-util`'s native async HTTP/1.1 client
//!   directly (zero subprocesses, true async streaming for SSE).
//! - `https://` requests invoke system `curl` via `spawn_blocking` (supporting
//!   system CA trust stores, TLS, timeouts, custom headers, multipart uploads,
//!   and unbuffered `-N` SSE streaming without adding TLS crates to `Cargo.toml`).

use crate::routes::fernet::open_bound_secret;
use crate::routes::{NativeRoutes, RouteStore};
use crate::{full_body, BoxBody, BoxError};
use bytes::Bytes;
use http::header::{HeaderName, HeaderValue, CACHE_CONTROL, CONTENT_TYPE};
use http::{Method, Request, Response, StatusCode, Uri};
use http_body_util::BodyExt;
use hyper::body::{Body, Frame};
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, ToSocketAddrs};
use std::pin::Pin;
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::sync::mpsc;

/// Zero-buffered streaming HTTP body fed by an async `mpsc::Receiver<Bytes>`.
pub(crate) struct StreamChannelBody {
    rx: mpsc::Receiver<Bytes>,
}

impl StreamChannelBody {
    // Deliberately returns the boxed body: this constructor exists to build
    // the erased streaming body, not to name the concrete struct.
    #[allow(clippy::new_ret_no_self)]
    pub(crate) fn new(rx: mpsc::Receiver<Bytes>) -> BoxBody {
        Self { rx }.boxed()
    }
}

impl Body for StreamChannelBody {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        match self.rx.poll_recv(cx) {
            Poll::Ready(Some(chunk)) => Poll::Ready(Some(Ok(Frame::data(chunk)))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
}

/// Build a streaming `text/event-stream; charset=utf-8` SSE response.
pub(crate) fn sse_channel_response(
    rx: mpsc::Receiver<Bytes>,
    request_id: &str,
    extra_headers: &[(HeaderName, HeaderValue)],
) -> Response<BoxBody> {
    let mut response = Response::new(StreamChannelBody::new(rx));
    *response.status_mut() = StatusCode::OK;
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream; charset=utf-8"),
    );
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    response.headers_mut().insert(
        HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
    if let Ok(val) = HeaderValue::from_str(request_id) {
        response
            .headers_mut()
            .insert(HeaderName::from_static("x-request-id"), val);
    }
    for (name, value) in extra_headers {
        response.headers_mut().insert(name.clone(), value.clone());
    }
    response
}

#[derive(Clone, Debug)]
pub(crate) struct OutboundResponse {
    pub(crate) status: u16,
    pub(crate) headers: HashMap<String, String>,
    pub(crate) body: Vec<u8>,
}

#[derive(Clone, Debug)]
pub(crate) struct OutboundError {
    pub(crate) timed_out: bool,
    pub(crate) detail: String,
}

impl OutboundError {
    fn timeout(msg: impl Into<String>) -> Self {
        Self {
            timed_out: true,
            detail: msg.into(),
        }
    }

    fn network(msg: impl Into<String>) -> Self {
        Self {
            timed_out: false,
            detail: msg.into(),
        }
    }
}

fn shared_http_client() -> &'static Client<HttpConnector, BoxBody> {
    static CLIENT: OnceLock<Client<HttpConnector, BoxBody>> = OnceLock::new();
    CLIENT.get_or_init(|| Client::builder(TokioExecutor::new()).build_http())
}

/// Check whether an IP address is publicly routable (not loopback, private,
/// link-local, multicast, or unspecified).
pub(crate) fn ip_is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            !v4.is_loopback()
                && !v4.is_private()
                && !v4.is_link_local()
                && !v4.is_broadcast()
                && !v4.is_multicast()
                && !v4.is_unspecified()
                && !v4.is_documentation()
                && !(o[0] == 100 && (o[1] & 0xc0) == 64) // CGNAT 100.64.0.0/10
                && o[0] != 0
                && o[0] < 240
        }
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return ip_is_public(IpAddr::V4(mapped));
            }
            let seg = v6.segments();
            !v6.is_loopback()
                && !v6.is_unspecified()
                && !v6.is_multicast()
                && (seg[0] & 0xfe00) != 0xfc00 // ULA fc00::/7
                && (seg[0] & 0xffc0) != 0xfe80 // link-local fe80::/10
        }
    }
}

/// SSRF guard for user-supplied remote URLs (e.g. image fetch).
pub(crate) fn validate_public_fetch_url(
    raw_url: &str,
    allow_hosts_env: Option<&str>,
) -> Result<(), String> {
    let parsed = url::Url::parse(raw_url).map_err(|e| format!("Invalid URL: {e}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("Only http and https URLs are allowed".to_owned());
    }
    let Some(host) = parsed.host_str() else {
        return Err("URL missing host".to_owned());
    };
    let host_lower = host.trim().to_ascii_lowercase();
    if let Some(env_name) = allow_hosts_env {
        if let Ok(raw) = std::env::var(env_name) {
            if raw
                .split(',')
                .any(|h| h.trim().eq_ignore_ascii_case(&host_lower))
            {
                return Ok(());
            }
        }
    }
    if host_lower == "localhost"
        || host_lower.ends_with(".localhost")
        || host_lower.ends_with(".internal")
    {
        return Err(format!("Host {host} is blocked by SSRF policy"));
    }
    if let Ok(ip) = host_lower
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<IpAddr>()
    {
        if !ip_is_public(ip) {
            return Err(format!("IP {ip} is blocked by SSRF policy"));
        }
        return Ok(());
    }
    let port = parsed.port_or_known_default().unwrap_or(80);
    let addrs = (host, port)
        .to_socket_addrs()
        .map_err(|e| format!("DNS resolution failed for {host}: {e}"))?;
    let mut saw_any = false;
    for addr in addrs {
        saw_any = true;
        if !ip_is_public(addr.ip()) {
            return Err(format!(
                "Resolved IP {} for {host} is blocked by SSRF policy",
                addr.ip()
            ));
        }
    }
    if !saw_any {
        return Err(format!("No IP addresses resolved for {host}"));
    }
    Ok(())
}

/// Perform a bounded outbound HTTP/HTTPS request.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn request_bytes(
    method: &str,
    raw_url: &str,
    headers: &[(String, String)],
    body: Option<Vec<u8>>,
    timeout_secs: u64,
    follow_redirects: bool,
    max_response_bytes: usize,
) -> Result<OutboundResponse, OutboundError> {
    let lower = raw_url.trim().to_ascii_lowercase();
    if lower.starts_with("http://") {
        return request_http_hyper(
            method,
            raw_url,
            headers,
            body,
            timeout_secs,
            follow_redirects,
            max_response_bytes,
        )
        .await;
    }
    if !lower.starts_with("https://") {
        return Err(OutboundError::network(format!(
            "Unsupported URL scheme: {raw_url}"
        )));
    }
    let method_owned = method.to_owned();
    let url_owned = raw_url.to_owned();
    let headers_owned = headers.to_vec();
    tokio::task::spawn_blocking(move || {
        request_https_curl(
            &method_owned,
            &url_owned,
            &headers_owned,
            body.as_deref(),
            timeout_secs,
            follow_redirects,
            max_response_bytes,
        )
    })
    .await
    .map_err(|e| OutboundError::network(format!("HTTP worker join failed: {e}")))?
}

async fn request_http_hyper(
    method_str: &str,
    raw_url: &str,
    headers: &[(String, String)],
    body: Option<Vec<u8>>,
    timeout_secs: u64,
    follow_redirects: bool,
    max_response_bytes: usize,
) -> Result<OutboundResponse, OutboundError> {
    let mut current_url = raw_url.to_owned();
    let mut current_method = method_str.to_owned();
    let mut current_body = body;
    let max_hops = if follow_redirects { 5 } else { 0 };

    for hop in 0..=max_hops {
        let uri: Uri = current_url
            .parse()
            .map_err(|e| OutboundError::network(format!("Invalid URI {current_url}: {e}")))?;
        if uri.scheme_str() == Some("https") {
            let m = current_method.clone();
            let u = current_url.clone();
            let h = headers.to_vec();
            let b = current_body.clone();
            return tokio::task::spawn_blocking(move || {
                request_https_curl(
                    &m,
                    &u,
                    &h,
                    b.as_deref(),
                    timeout_secs,
                    follow_redirects,
                    max_response_bytes,
                )
            })
            .await
            .map_err(|e| OutboundError::network(format!("HTTP worker join failed: {e}")))?;
        }
        let method = Method::from_bytes(current_method.as_bytes())
            .map_err(|e| OutboundError::network(format!("Invalid method: {e}")))?;
        let mut req_builder = Request::builder().method(method).uri(uri);
        for (k, v) in headers {
            req_builder = req_builder.header(k.as_str(), v.as_str());
        }
        let req_body = match &current_body {
            Some(bytes) => full_body(Bytes::copy_from_slice(bytes)),
            None => full_body(Bytes::new()),
        };
        let req = req_builder
            .body(req_body)
            .map_err(|e| OutboundError::network(format!("Build request failed: {e}")))?;

        let fut = shared_http_client().request(req);
        let resp = tokio::time::timeout(Duration::from_secs(timeout_secs.max(1)), fut)
            .await
            .map_err(|_| OutboundError::timeout(format!("Request timed out ({timeout_secs}s)")))?
            .map_err(|e| OutboundError::network(format!("HTTP request failed: {e}")))?;

        let status = resp.status().as_u16();
        let mut resp_headers = HashMap::new();
        for (k, v) in resp.headers() {
            if let Ok(s) = v.to_str() {
                resp_headers.insert(k.as_str().to_ascii_lowercase(), s.to_owned());
            }
        }
        if follow_redirects && matches!(status, 301 | 302 | 303 | 307 | 308) && hop < max_hops {
            if let Some(loc) = resp_headers.get("location") {
                if let Ok(base) = url::Url::parse(&current_url) {
                    if let Ok(next) = base.join(loc) {
                        current_url = next.to_string();
                        if status == 303 {
                            current_method = "GET".to_owned();
                            current_body = None;
                        }
                        continue;
                    }
                }
            }
        }
        let mut out_bytes = Vec::new();
        let mut body_stream = resp.into_body();
        while let Some(frame_res) = tokio::time::timeout(
            Duration::from_secs(timeout_secs.max(1)),
            body_stream.frame(),
        )
        .await
        .map_err(|_| OutboundError::timeout("Response body read timed out"))?
        {
            let frame =
                frame_res.map_err(|e| OutboundError::network(format!("Body read failed: {e}")))?;
            if let Ok(chunk) = frame.into_data() {
                if out_bytes.len().saturating_add(chunk.len()) > max_response_bytes {
                    return Err(OutboundError::network(format!(
                        "Response exceeded {max_response_bytes} byte limit"
                    )));
                }
                out_bytes.extend_from_slice(&chunk);
            }
        }
        return Ok(OutboundResponse {
            status,
            headers: resp_headers,
            body: out_bytes,
        });
    }
    Err(OutboundError::network("Too many redirects"))
}

fn parse_curl_headers(raw: &[u8]) -> (u16, HashMap<String, String>) {
    let text = String::from_utf8_lossy(raw);
    let mut status = 0u16;
    let mut headers = HashMap::new();
    for block in text.split("\r\n\r\n") {
        let trimmed = block.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut lines = trimmed.lines();
        let Some(first) = lines.next() else {
            continue;
        };
        if !first.starts_with("HTTP/") {
            continue;
        }
        if let Some(code_str) = first.split_whitespace().nth(1) {
            if let Ok(code) = code_str.parse::<u16>() {
                status = code;
                headers.clear();
                for line in lines {
                    if let Some((k, v)) = line.split_once(':') {
                        headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
                    }
                }
            }
        }
    }
    (status, headers)
}

struct CurlFiles {
    directory: tempfile::TempDir,
    #[cfg(target_os = "linux")]
    _request_headers: std::fs::File,
}

impl CurlFiles {
    fn configure(cmd: &mut Command, headers: &[(String, String)]) -> Result<Self, OutboundError> {
        let setup_error = |_| OutboundError::network("Could not prepare private HTTPS headers");
        let directory = tempfile::tempdir().map_err(setup_error)?;
        cmd.arg("--dump-header")
            .arg(directory.path().join("response"));

        #[cfg(target_os = "linux")]
        let (mut file, path) = {
            use std::os::fd::AsRawFd;

            let fd = rustix::fs::memfd_create("tofu-http-headers", rustix::fs::MemfdFlags::CLOEXEC)
                .map_err(|_| OutboundError::network("Could not open private HTTPS headers"))?;
            let path = std::path::PathBuf::from(format!(
                "/proc/{}/fd/{}",
                std::process::id(),
                fd.as_raw_fd()
            ));
            (std::fs::File::from(fd), path)
        };
        #[cfg(not(target_os = "linux"))]
        let (mut file, path) = {
            let path = directory.path().join("request");
            (std::fs::File::create(&path).map_err(setup_error)?, path)
        };

        for (name, value) in headers {
            HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| OutboundError::network("Invalid HTTPS header name"))?;
            HeaderValue::from_str(value)
                .map_err(|_| OutboundError::network("Invalid HTTPS header value"))?;
            writeln!(file, "{name}: {value}").map_err(setup_error)?;
        }
        let mut input = std::ffi::OsString::from("@");
        input.push(path);
        cmd.arg("--header").arg(input);
        Ok(Self {
            directory,
            #[cfg(target_os = "linux")]
            _request_headers: file,
        })
    }

    fn response_headers(&self) -> Vec<u8> {
        std::fs::read(self.directory.path().join("response")).unwrap_or_default()
    }
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn curl_sends_authorization_without_exposing_it_in_process_arguments() {
    use std::io::BufRead;
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://{}/private-headers", listener.local_addr().unwrap());
    let authorization = "Bearer local-test-secret";
    std::thread::scope(|scope| {
        let request = scope.spawn(|| {
            request_https_curl(
                "POST",
                &url,
                &[("Authorization".into(), authorization.into())],
                Some(b"{}"),
                5,
                false,
                1024,
            )
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut connection = loop {
            match listener.accept() {
                Ok((connection, _)) => break connection,
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        && std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("curl did not connect: {error}"),
            }
        };
        connection
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = BufReader::new(&mut connection);
        let mut header_block = String::new();
        loop {
            let mut line = String::new();
            assert_ne!(reader.read_line(&mut line).unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            header_block.push_str(&line);
        }
        let mut body = [0; 2];
        reader.read_exact(&mut body).unwrap();

        let curl_arguments = std::fs::read_dir("/proc/self/task")
            .unwrap()
            .filter_map(Result::ok)
            .filter_map(|thread| std::fs::read_to_string(thread.path().join("children")).ok())
            .flat_map(|children| {
                children
                    .split_whitespace()
                    .filter_map(|pid| std::fs::read_to_string(format!("/proc/{pid}/cmdline")).ok())
                    .collect::<Vec<_>>()
            })
            .find(|args| args.split('\0').any(|arg| arg == url));
        connection
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
            .unwrap();
        let response = request.join().unwrap().unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(body, *b"{}");
        assert!(header_block.contains(&format!("Authorization: {authorization}\r\n")));
        let arguments = curl_arguments.expect("the live curl child was visible");
        assert!(
            !arguments.contains(authorization),
            "a credential was visible in curl arguments"
        );
    });
}

fn configure_curl_request(
    method: &str,
    raw_url: &str,
    headers: &[(String, String)],
    has_body: bool,
    timeout_secs: u64,
    follow_redirects: bool,
) -> Result<(Command, CurlFiles), OutboundError> {
    let mut cmd = Command::new("curl");
    cmd.args([
        "--disable",
        "-sS",
        "--max-time",
        &timeout_secs.max(1).to_string(),
        "--connect-timeout",
        &timeout_secs.clamp(1, 15).to_string(),
        "-X",
        method,
    ]);
    if follow_redirects {
        cmd.args(["-L", "--max-redirs", "5"]);
    }
    let files = CurlFiles::configure(&mut cmd, headers)?;
    if has_body {
        cmd.args(["--data-binary", "@-"]);
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    cmd.arg("--");
    cmd.arg(raw_url);
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());

    Ok((cmd, files))
}

fn request_https_curl(
    method: &str,
    raw_url: &str,
    headers: &[(String, String)],
    body: Option<&[u8]>,
    timeout_secs: u64,
    follow_redirects: bool,
    max_response_bytes: usize,
) -> Result<OutboundResponse, OutboundError> {
    let (mut cmd, files) = configure_curl_request(
        method,
        raw_url,
        headers,
        body.is_some_and(|bytes| !bytes.is_empty()),
        timeout_secs,
        follow_redirects,
    )?;
    let mut child = cmd
        .spawn()
        .map_err(|e| OutboundError::network(format!("Failed to invoke curl: {e}")))?;

    if let (Some(bytes), Some(mut stdin)) = (body.filter(|b| !b.is_empty()), child.stdin.take()) {
        let _ = stdin.write_all(bytes);
    }

    let mut out_bytes = Vec::new();
    let mut exceeded = false;
    if let Some(mut stdout) = child.stdout.take() {
        let mut buf = [0u8; 16_384];
        loop {
            match stdout.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if out_bytes.len().saturating_add(n) > max_response_bytes {
                        exceeded = true;
                        let _ = child.kill();
                        break;
                    }
                    out_bytes.extend_from_slice(&buf[..n]);
                }
                Err(_) => break,
            }
        }
    }
    let mut stderr_str = String::new();
    if let Some(mut stderr) = child.stderr.take() {
        let _ = stderr.read_to_string(&mut stderr_str);
    }
    let exit = child.wait();
    let hdr_bytes = files.response_headers();

    if exceeded {
        return Err(OutboundError::network(format!(
            "Response exceeded {max_response_bytes} byte limit"
        )));
    }
    decode_curl_response(
        &hdr_bytes,
        exit.ok().and_then(|status| status.code()).unwrap_or(-1),
        out_bytes,
        &stderr_str,
        timeout_secs,
    )
}

fn decode_curl_response(
    hdr_bytes: &[u8],
    exit_code: i32,
    out_bytes: Vec<u8>,
    stderr_str: &str,
    timeout_secs: u64,
) -> Result<OutboundResponse, OutboundError> {
    if exit_code == 28 {
        return Err(OutboundError::timeout(format!(
            "Request timed out ({timeout_secs}s)"
        )));
    }
    let (status, resp_headers) = parse_curl_headers(hdr_bytes);
    if status == 0 {
        let msg = stderr_str.trim();
        return Err(OutboundError::network(if msg.is_empty() {
            format!("curl exited with code {exit_code}")
        } else {
            msg.chars().take(300).collect()
        }));
    }
    Ok(OutboundResponse {
        status,
        headers: resp_headers,
        body: out_bytes,
    })
}

/// Send a non-redirecting provider POST with a local cancellation acknowledgement.
/// A stopped result means Hyper dropped the request or the curl child was reaped.
pub(super) async fn post_bytes_until_stopped(
    raw_url: &str,
    headers: &[(String, String)],
    body: Vec<u8>,
    timeout_secs: u64,
    max_response_bytes: usize,
    stop: &mut tokio::sync::watch::Receiver<bool>,
) -> Result<Option<OutboundResponse>, OutboundError> {
    if raw_url.trim().to_ascii_lowercase().starts_with("https://") {
        return post_curl_until_stopped(
            raw_url,
            headers,
            body,
            timeout_secs,
            max_response_bytes,
            stop,
        )
        .await;
    }

    tokio::select! {
        biased;
        _ = stop.wait_for(|requested| *requested) => Ok(None),
        result = request_bytes("POST", raw_url, headers, Some(body), timeout_secs, false, max_response_bytes) => result.map(Some),
    }
}

async fn post_curl_until_stopped(
    raw_url: &str,
    headers: &[(String, String)],
    body: Vec<u8>,
    timeout_secs: u64,
    max_response_bytes: usize,
    stop: &mut tokio::sync::watch::Receiver<bool>,
) -> Result<Option<OutboundResponse>, OutboundError> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    if *stop.borrow() {
        return Ok(None);
    }
    let (command, files) = configure_curl_request(
        "POST",
        raw_url,
        headers,
        !body.is_empty(),
        timeout_secs,
        false,
    )?;
    let error = |err| OutboundError::network(format!("curl transport failed: {err}"));
    let mut child = tokio::process::Command::from(command)
        .kill_on_drop(true)
        .spawn()
        .map_err(error)?;
    let stdin = child.stdin.take();
    let stdout = child.stdout.take().expect("piped curl stdout");
    let mut stderr = child.stderr.take().expect("piped curl stderr");
    let exchange = async {
        let send = async {
            if let Some(mut stdin) = stdin {
                // Match the existing transport when the peer refuses before consuming stdin.
                let _ = stdin.write_all(&body).await;
            }
            Ok(())
        };
        let receive = async {
            let mut bytes = Vec::new();
            stdout
                .take((max_response_bytes as u64).saturating_add(1))
                .read_to_end(&mut bytes)
                .await
                .map_err(error)?;
            if bytes.len() > max_response_bytes {
                return Err(OutboundError::network(format!(
                    "Response exceeded {max_response_bytes} byte limit"
                )));
            }
            Ok(bytes)
        };
        let diagnostics = async {
            let mut text = String::new();
            let _ = stderr.read_to_string(&mut text).await;
            Ok(text)
        };
        let ((), bytes, stderr) = tokio::try_join!(send, receive, diagnostics)?;
        let exit_code = child.wait().await.map_err(error)?.code().unwrap_or(-1);
        decode_curl_response(
            &files.response_headers(),
            exit_code,
            bytes,
            &stderr,
            timeout_secs,
        )
    };
    let outcome = tokio::select! {
        biased;
        _ = stop.wait_for(|requested| *requested) => None,
        result = exchange => Some(result),
    };

    match outcome {
        Some(Ok(response)) => Ok(Some(response)),
        failed => {
            // Await the owned process so cancellation acknowledgement never
            // depends on Tokio's background child reaper.
            if child.try_wait().map_err(error)?.is_none() {
                if let Err(kill_error) = child.kill().await {
                    if child.try_wait().map_err(error)?.is_none() {
                        return Err(error(kill_error));
                    }
                }
            }
            failed.transpose()
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
#[tokio::test]
async fn paper_stop_reaps_the_https_curl_transport() {
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;

    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("https://{}/paper-stop-curl", provider.local_addr().unwrap());
    let target = url.clone();
    let (cancel, mut stop) = tokio::sync::watch::channel(false);
    let request = tokio::spawn(async move {
        post_bytes_until_stopped(&target, &[], b"{}".to_vec(), 10, 1024, &mut stop).await
    });
    let (mut socket, _) = tokio::time::timeout(Duration::from_secs(5), provider.accept())
        .await
        .unwrap()
        .unwrap();
    let mut client_hello = [0; 5];
    tokio::time::timeout(Duration::from_secs(5), socket.read_exact(&mut client_hello))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        client_hello[0], 0x16,
        "curl must start an actual TLS handshake"
    );
    let child = std::fs::read_dir("/proc/self/task")
        .unwrap()
        .filter_map(Result::ok)
        .filter_map(|thread| std::fs::read_to_string(thread.path().join("children")).ok())
        .flat_map(|children| {
            children
                .split_whitespace()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .find(|pid| {
            std::fs::read_to_string(format!("/proc/{pid}/cmdline"))
                .ok()
                .is_some_and(|arguments| arguments.split('\0').any(|arg| arg == url))
        })
        .expect("the TLS handshake belongs to the active curl child");

    cancel.send_replace(true);
    let result = tokio::time::timeout(Duration::from_secs(5), request)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(result.is_none());
    assert!(!std::path::Path::new(&format!("/proc/{child}")).exists());
    let mut pending = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), socket.read_to_end(&mut pending))
        .await
        .unwrap()
        .unwrap();
}

/// Stream SSE lines from an upstream HTTP/HTTPS POST endpoint into `line_tx`.
/// Returns `Ok(status)` or `Err(OutboundError)`.
pub(crate) async fn stream_post_lines(
    raw_url: &str,
    headers: &[(String, String)],
    body: Vec<u8>,
    timeout_secs: u64,
    line_tx: mpsc::Sender<String>,
) -> Result<u16, OutboundError> {
    let lower = raw_url.trim().to_ascii_lowercase();
    if lower.starts_with("http://") {
        let uri: Uri = raw_url
            .parse()
            .map_err(|e| OutboundError::network(format!("Invalid URI: {e}")))?;
        let mut req_builder = Request::builder().method(Method::POST).uri(uri);
        for (k, v) in headers {
            req_builder = req_builder.header(k.as_str(), v.as_str());
        }
        let req = req_builder
            .body(full_body(Bytes::from(body)))
            .map_err(|e| OutboundError::network(format!("Build request failed: {e}")))?;
        let resp = tokio::time::timeout(
            Duration::from_secs(timeout_secs.max(1)),
            shared_http_client().request(req),
        )
        .await
        .map_err(|_| OutboundError::timeout("Upstream connect timed out"))?
        .map_err(|e| OutboundError::network(format!("Upstream connect failed: {e}")))?;
        let status = resp.status().as_u16();
        let mut body_stream = resp.into_body();
        let mut pending = Vec::<u8>::new();
        while let Some(frame_res) = tokio::time::timeout(
            Duration::from_secs(timeout_secs.max(1)),
            body_stream.frame(),
        )
        .await
        .map_err(|_| OutboundError::timeout("Upstream stream timed out"))?
        {
            let frame =
                frame_res.map_err(|e| OutboundError::network(format!("Stream read error: {e}")))?;
            if let Ok(chunk) = frame.into_data() {
                pending.extend_from_slice(&chunk);
                while let Some(pos) = pending.iter().position(|&b| b == b'\n') {
                    let line_bytes: Vec<u8> = pending.drain(..=pos).collect();
                    let line = String::from_utf8_lossy(&line_bytes)
                        .trim_end_matches(['\r', '\n'])
                        .to_owned();
                    if line_tx.send(line).await.is_err() {
                        return Ok(status);
                    }
                }
            }
        }
        if !pending.is_empty() {
            let tail = String::from_utf8_lossy(&pending)
                .trim_end_matches(['\r', '\n'])
                .to_owned();
            let _ = line_tx.send(tail).await;
        }
        return Ok(status);
    }

    // HTTPS via streaming `curl -N --no-buffer`
    let url_owned = raw_url.to_owned();
    let headers_owned = headers.to_vec();
    tokio::task::spawn_blocking(move || {
        let mut cmd = Command::new("curl");
        cmd.args([
            "--disable",
            "-sS",
            "-N",
            "--no-buffer",
            "--max-time",
            &timeout_secs.max(1).to_string(),
            "--connect-timeout",
            &timeout_secs.clamp(1, 15).to_string(),
            "-X",
            "POST",
        ]);
        let files = CurlFiles::configure(&mut cmd, &headers_owned)?;
        cmd.args(["--data-binary", "@-", "--", &url_owned]);
        cmd.stdin(Stdio::piped());
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());
        let mut child = cmd
            .spawn()
            .map_err(|e| OutboundError::network(format!("Failed to invoke curl: {e}")))?;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(&body);
        }
        if let Some(stdout) = child.stdout.take() {
            let reader = BufReader::new(stdout);
            for line_res in reader.lines() {
                let Ok(line) = line_res else { break };
                if line_tx.blocking_send(line).is_err() {
                    let _ = child.kill();
                    break;
                }
            }
        }
        let exit = child.wait();
        let hdr_bytes = files.response_headers();
        let (status, _) = parse_curl_headers(&hdr_bytes);
        let exit_code = exit.ok().and_then(|s| s.code()).unwrap_or(-1);
        stream_curl_result(status, exit_code)
    })
    .await
    .map_err(|e| OutboundError::network(format!("Stream worker join failed: {e}")))?
}

fn stream_curl_result(status: u16, exit_code: i32) -> Result<u16, OutboundError> {
    if exit_code == 28 {
        return Err(OutboundError::timeout("Upstream stream timed out"));
    }
    if exit_code != 0 || status == 0 {
        return Err(OutboundError::network(format!(
            "Upstream stream failed (exit {exit_code})"
        )));
    }
    Ok(status)
}

#[cfg(test)]
mod stream_curl_tests {
    #[test]
    fn a_received_status_does_not_hide_transport_failure() {
        assert!(super::stream_curl_result(200, 18).is_err());
        assert!(super::stream_curl_result(200, 28).unwrap_err().timed_out);
        assert_eq!(super::stream_curl_result(200, 0).unwrap(), 200);
        assert_eq!(super::stream_curl_result(503, 0).unwrap(), 503);
    }
}

mod canonical_chat;
mod speech;
pub(super) use speech::request_wav_speech;

/// Resolved provider target for live LLM / image / audio / embedding calls.
#[derive(Clone, Debug)]
pub(crate) struct ResolvedProviderTarget {
    pub(crate) model_id: String,
    pub(crate) wire_model: String,
    pub(crate) provider_id: String,
    pub(crate) base_url: String,
    pub(crate) protocol: String,
    pub(crate) api_key: String,
    pub(crate) extra_headers: Vec<(String, String)>,
    pub(crate) paid_chat: Option<PaidChatRoute>,
}

#[derive(Clone, Debug)]
pub(crate) struct PaidChatRoute {
    pub(crate) revision: u64,
    pub(crate) offering: String,
    pub(crate) deployment: String,
    pub(crate) output_limit: u64,
}

fn str_field<'a>(obj: &'a Map<String, Value>, key: &str) -> &'a str {
    obj.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
}

pub(super) async fn resolve_secret_plaintext(
    store: &RouteStore,
    config_dir: &std::path::Path,
    owner_user_id: i64,
    tenant_id: &str,
    secret_ref: &str,
) -> Option<String> {
    if secret_ref.is_empty() {
        return None;
    }
    let mut payload = Map::new();
    payload.insert("owner_user_id".to_owned(), Value::from(owner_user_id));
    payload.insert("tenant_id".to_owned(), Value::String(tenant_id.to_owned()));
    payload.insert(
        "secret_reference".to_owned(),
        Value::String(secret_ref.to_owned()),
    );
    let Value::Object(row) = store
        .query("model_routing.secret.get", payload)
        .await
        .ok()?
    else {
        return None;
    };
    let ciphertext = str_field(&row, "ciphertext");
    if ciphertext.is_empty() {
        return None;
    }
    open_bound_secret(
        config_dir,
        ciphertext,
        "model-routing-credential",
        owner_user_id,
        secret_ref,
    )
    .ok()
}

/// Resolve an owner's configured provider target from `model_routing.get` for a
/// requested model/capability (`chat`, `image_gen`, `transcription`, `embedding`).
pub(crate) async fn resolve_owner_provider_target(
    routes: &NativeRoutes,
    owner_user_id: i64,
    tenant_id: &str,
    requested_model: Option<&str>,
    preferred_provider: Option<&str>,
    capability: &str,
) -> Result<ResolvedProviderTarget, String> {
    resolve_provider_target(
        routes, owner_user_id, tenant_id, requested_model, preferred_provider, capability, OwnedRouteCatalog::Flat,
    ).await
}

pub(crate) async fn resolve_owner_chat_target(
    routes: &NativeRoutes,
    owner_user_id: i64,
    tenant_id: &str,
    requested_model: Option<&str>,
    preferred_provider: Option<&str>,
    structured: Option<&tofu_model_routing::domain::NativeModelSelection>,
) -> Result<ResolvedProviderTarget, String> {
    resolve_provider_target(
        routes, owner_user_id, tenant_id, requested_model, preferred_provider, "chat", OwnedRouteCatalog::Chat { structured, policy: canonical_chat::RoutePolicy::Owned },
    ).await
}

pub(super) async fn resolve_owner_free_local_chat_selection(
    routes: &NativeRoutes,
    owner_user_id: i64,
    tenant_id: &str,
    structured: &tofu_model_routing::domain::NativeModelSelection,
) -> Result<ResolvedProviderTarget, String> {
    resolve_provider_target(
        routes, owner_user_id, tenant_id, None, None, "chat",
        OwnedRouteCatalog::Chat { structured: Some(structured), policy: canonical_chat::RoutePolicy::ExplicitZeroLocal },
    ).await
}

pub(super) async fn resolve_owner_direct_chat_target(
    routes: &NativeRoutes,
    owner_user_id: i64,
    tenant_id: &str,
    requested_model: Option<&str>,
    preferred_provider: Option<&str>,
    structured: Option<&tofu_model_routing::domain::NativeModelSelection>,
    wallet_bound: bool,
) -> Result<ResolvedProviderTarget, String> {
    resolve_provider_target(
        routes,
        owner_user_id,
        tenant_id,
        requested_model,
        preferred_provider,
        "chat",
        OwnedRouteCatalog::DirectChat { structured, wallet_bound, free_policy: canonical_chat::RoutePolicy::ExplicitZeroLocal, paid_policy: canonical_chat::RoutePolicy::PaidLocal },
    )
    .await
}

pub(super) async fn resolve_owner_headless_chat_target(
    routes: &NativeRoutes,
    owner_user_id: i64,
    tenant_id: &str,
    structured: &tofu_model_routing::domain::NativeModelSelection,
    wallet_bound: bool,
    tofudb: bool,
) -> Result<ResolvedProviderTarget, String> {
    let free_policy = if tofudb {
        canonical_chat::RoutePolicy::ExplicitZeroOwned
    } else {
        canonical_chat::RoutePolicy::ExplicitZeroLocal
    };
    resolve_provider_target(
        routes, owner_user_id, tenant_id, None, None, "chat",
        OwnedRouteCatalog::DirectChat { structured: Some(structured), wallet_bound, free_policy, paid_policy: canonical_chat::RoutePolicy::PaidHeadlessLocal },
    ).await
}

pub(super) async fn resolve_free_local_owner_chat_target(
    routes: &NativeRoutes,
    owner_user_id: i64,
    tenant_id: &str,
    requested_model: Option<&str>,
) -> Result<ResolvedProviderTarget, String> {
    resolve_provider_target(
        routes, owner_user_id, tenant_id, requested_model, None, "chat", OwnedRouteCatalog::Chat { structured: None, policy: canonical_chat::RoutePolicy::FreeLocal },
    ).await
}

pub(super) async fn resolve_free_local_owner_speech_target(
    routes: &NativeRoutes,
    owner_user_id: i64,
    tenant_id: &str,
) -> Result<ResolvedProviderTarget, String> {
    resolve_provider_target(
        routes, owner_user_id, tenant_id, None, None, "tts",
        OwnedRouteCatalog::Chat { structured: None, policy: canonical_chat::RoutePolicy::FreeLocal },
    ).await
}

enum OwnedRouteCatalog<'a> {
    Flat,
    Chat {
        structured: Option<&'a tofu_model_routing::domain::NativeModelSelection>,
        policy: canonical_chat::RoutePolicy,
    },
    DirectChat {
        structured: Option<&'a tofu_model_routing::domain::NativeModelSelection>,
        wallet_bound: bool,
        free_policy: canonical_chat::RoutePolicy,
        paid_policy: canonical_chat::RoutePolicy,
    },
}

async fn resolve_provider_target(
    routes: &NativeRoutes,
    owner_user_id: i64,
    tenant_id: &str,
    requested_model: Option<&str>,
    preferred_provider: Option<&str>,
    capability: &str,
    catalog: OwnedRouteCatalog<'_>,
) -> Result<ResolvedProviderTarget, String> {
    let mut payload = Map::new();
    payload.insert("owner_user_id".to_owned(), Value::from(owner_user_id));
    payload.insert("tenant_id".to_owned(), Value::String(tenant_id.to_owned()));
    let doc_root = routes
        .query("model_routing.get", payload)
        .await
        .map_err(|e| format!("model-routing storage unavailable: {}", e.message))?;
    let Some(doc) = doc_root
        .as_object()
        .and_then(|o| o.get("document"))
        .and_then(Value::as_object)
    else {
        return Err(format!(
            "No {capability} model configured in owner model routing"
        ));
    };

    if let OwnedRouteCatalog::DirectChat { structured, wallet_bound, free_policy, paid_policy } = catalog {
        if doc.contains_key("contract_version") {
            let free = canonical_chat::resolve(
                routes, &doc_root, owner_user_id, tenant_id, requested_model, preferred_provider,
                structured, free_policy, capability,
            )
            .await;
            if free.is_ok() || !wallet_bound || !super::billing::billing_enabled(&routes.data_dir()) {
                return free;
            }
            return canonical_chat::resolve(
                routes, &doc_root, owner_user_id, tenant_id, requested_model, preferred_provider,
                structured, paid_policy, capability,
            )
            .await;
        }
        if structured.is_some() {
            return Err("No authorized chat route is configured for this model.".to_owned());
        }
    }

    if let OwnedRouteCatalog::Chat { structured, policy } = catalog {
        if doc.contains_key("contract_version") {
            return canonical_chat::resolve(
                routes, &doc_root, owner_user_id, tenant_id, requested_model, preferred_provider, structured, policy, capability,
            ).await;
        }
        if policy != canonical_chat::RoutePolicy::Owned || structured.is_some() {
            return Err("No authorized chat route is configured for this model.".to_owned());
        }
    }

    let providers = doc
        .get("providers")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let connections = doc
        .get("connections")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let credentials = doc
        .get("credentials")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let offerings = doc
        .get("offerings")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let deployments = doc
        .get("deployments")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let req_model = requested_model.map(str::trim).filter(|s| !s.is_empty());
    let pref_prov = preferred_provider.map(str::trim).filter(|s| !s.is_empty());

    let mut matched: Option<(String, String, String, String)> = None; // (model_id, wire_model, provider_id, conn_id)

    // Search offerings first, then deployments.
    let mut candidates: Vec<&Map<String, Value>> = Vec::new();
    for item in offerings.iter().chain(deployments.iter()) {
        if let Some(obj) = item.as_object() {
            if obj.get("enabled").and_then(Value::as_bool) == Some(false) {
                continue;
            }
            candidates.push(obj);
        }
    }

    for obj in &candidates {
        let prov_id = str_field(obj, "provider_id");
        if let Some(pref) = pref_prov {
            if !prov_id.eq_ignore_ascii_case(pref) {
                continue;
            }
        }
        let offering_id = str_field(obj, "offering_id");
        let model_id = str_field(obj, "model_id");
        let wire_model = {
            let wm = str_field(obj, "wire_model");
            if !wm.is_empty() {
                wm
            } else if !model_id.is_empty() {
                model_id
            } else {
                offering_id
            }
        };
        let cap_matches = if capability == "chat" {
            true
        } else {
            obj.get("capabilities")
                .and_then(Value::as_array)
                .is_some_and(|arr| {
                    arr.iter().any(|c| {
                        c.as_str()
                            .is_some_and(|s| s.eq_ignore_ascii_case(capability))
                    })
                })
                || obj
                    .get("capabilities")
                    .and_then(Value::as_object)
                    .is_some_and(|m| m.get(capability).and_then(Value::as_bool) == Some(true))
                || str_field(obj, "kind").eq_ignore_ascii_case(capability)
        };
        if !cap_matches {
            continue;
        }
        if let Some(want) = req_model {
            let matches_model = model_id.eq_ignore_ascii_case(want)
                || wire_model.eq_ignore_ascii_case(want)
                || offering_id.eq_ignore_ascii_case(want);
            if !matches_model {
                continue;
            }
        }
        let conn_id = str_field(obj, "connection_id");
        let canonical = if !model_id.is_empty() {
            model_id
        } else {
            wire_model
        };
        matched = Some((
            canonical.to_owned(),
            wire_model.to_owned(),
            prov_id.to_owned(),
            conn_id.to_owned(),
        ));
        break;
    }

    let Some((model_id, wire_model, provider_id, conn_id)) = matched else {
        return Err(match req_model {
            Some(m) => format!("Model {m:?} is not configured in owner model routing"),
            None => format!("No {capability} model configured in owner model routing"),
        });
    };

    // Find connection for base_url + protocol.
    let conn_obj = connections.iter().filter_map(Value::as_object).find(|c| {
        (!conn_id.is_empty() && str_field(c, "connection_id") == conn_id)
            || str_field(c, "provider_id") == provider_id
    });
    let prov_obj = providers
        .iter()
        .filter_map(Value::as_object)
        .find(|p| str_field(p, "provider_id") == provider_id);

    let base_url = conn_obj
        .map(|c| str_field(c, "base_url"))
        .filter(|s| !s.is_empty())
        .or_else(|| {
            prov_obj
                .map(|p| str_field(p, "base_url"))
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("")
        .trim_end_matches('/')
        .to_owned();
    if base_url.is_empty() {
        return Err(format!(
            "Provider {provider_id:?} has no configured base_url"
        ));
    }

    let protocol = conn_obj
        .map(|c| str_field(c, "protocol"))
        .filter(|s| !s.is_empty())
        .or_else(|| {
            prov_obj
                .map(|p| str_field(p, "protocol"))
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("openai")
        .to_ascii_lowercase();

    // Resolve credential secret if present.
    let cred_obj = credentials.iter().filter_map(Value::as_object).find(|c| {
        c.get("enabled").and_then(Value::as_bool) != Some(false)
            && str_field(c, "provider_id") == provider_id
    });
    let api_key = if let Some(cred) = cred_obj {
        let secret_ref = str_field(cred, "secret_reference");
        if !secret_ref.is_empty() {
            resolve_secret_plaintext(routes.route_store(), &routes.config_dir(), owner_user_id, tenant_id, secret_ref)
                .await
                .unwrap_or_default()
        } else {
            String::new()
        }
    } else {
        String::new()
    };

    let mut extra_headers = Vec::new();
    if let Some(hdrs) = conn_obj
        .and_then(|c| c.get("headers"))
        .and_then(Value::as_object)
    {
        for (k, v) in hdrs {
            if let Some(vs) = v.as_str() {
                extra_headers.push((k.clone(), vs.to_owned()));
            }
        }
    }

    Ok(ResolvedProviderTarget {
        model_id,
        wire_model,
        provider_id,
        base_url,
        protocol,
        api_key,
        extra_headers,
        paid_chat: None,
    })
}
