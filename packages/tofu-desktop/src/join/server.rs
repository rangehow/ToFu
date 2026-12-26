//! Loopback CSRF-protected HTTP dialog server and cancellable executor for `tofu://pair`.

use super::{localized_join_error, render_join_html, ParsedJoinTarget};
use crate::EMBEDDED_FAVICON_SVG;
use serde_json::{json, Value};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tofu_desktop_shell::DesktopLang;

pub(crate) const MAX_JOIN_HEADER_LINE_BYTES: usize = 8 * 1024;
pub(crate) const MAX_JOIN_BODY_BYTES: usize = 16 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CapabilityPreset {
    Full,
    Developer,
    ReadOnly,
}

impl CapabilityPreset {
    pub(crate) fn from_action_payload(parsed: &Value) -> Self {
        if let Some(raw) = parsed.get("preset").and_then(Value::as_str) {
            match raw.trim().to_ascii_lowercase().as_str() {
                "full" => return Self::Full,
                "developer" | "dev" => return Self::Developer,
                "read_only" | "readonly" | "read-only" => return Self::ReadOnly,
                _ => {}
            }
        }
        match parsed.get("fullPermissions").and_then(Value::as_bool) {
            Some(false) => Self::ReadOnly,
            _ => Self::Full,
        }
    }

    pub(crate) fn set_permissions_args(self) -> &'static [&'static str] {
        match self {
            Self::Full => &[
                "config",
                "set-permissions",
                "--enable",
                "--allow-all",
                "--json",
            ],
            Self::Developer => &[
                "config",
                "set-permissions",
                "--enable",
                "--deny-all",
                "--allow-write",
                "--allow-exec",
                "--json",
            ],
            Self::ReadOnly => &[
                "config",
                "set-permissions",
                "--enable",
                "--deny-all",
                "--json",
            ],
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct JoinRequestOptions {
    pub(crate) preset: CapabilityPreset,
    pub(crate) share_folder: Option<String>,
    pub(crate) enable_autostart: bool,
    pub(crate) start_background: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct JoinResult {
    pub(crate) fingerprint: String,
    pub(crate) label: String,
    pub(crate) url: String,
    pub(crate) permissions_applied: bool,
    pub(crate) permissions_note: Option<String>,
    pub(crate) share_root_applied: Option<bool>,
    pub(crate) share_root_note: Option<String>,
    pub(crate) autostart_applied: bool,
    pub(crate) autostart_note: Option<String>,
    pub(crate) background_started: bool,
}

#[derive(Default)]
pub(crate) struct JoinCancelHandle {
    cancelled: AtomicBool,
    pub(crate) active_child: Mutex<Option<std::process::Child>>,
    pub(crate) wake: Condvar,
}

impl JoinCancelHandle {
    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub(crate) fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        let mut guard = self.active_child.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(mut child) = guard.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.wake.notify_all();
    }
}

#[derive(Clone, Debug)]
struct JoinState {
    phase: String,
    detail: String,
    result: Option<JoinResult>,
    error: Option<String>,
    closed: bool,
}

impl JoinState {
    fn initial() -> Self {
        Self {
            phase: "confirm".into(),
            detail: String::new(),
            result: None,
            error: None,
            closed: false,
        }
    }

    fn to_json(&self) -> Value {
        json!({
            "phase": self.phase,
            "detail": self.detail,
            "result": self.result.as_ref().map(|r| json!({
                "fingerprint": r.fingerprint,
                "label": r.label,
                "url": r.url,
                "permissionsApplied": r.permissions_applied,
                "permissionsNote": r.permissions_note,
                "shareRootApplied": r.share_root_applied,
                "shareRootNote": r.share_root_note,
                "autostartApplied": r.autostart_applied,
                "autostartNote": r.autostart_note,
                "backgroundStarted": r.background_started,
            })),
            "error": self.error,
            "closed": self.closed,
        })
    }
}

pub(crate) type JoinExecutor = Arc<
    dyn Fn(
            &ParsedJoinTarget,
            &JoinRequestOptions,
            &Arc<JoinCancelHandle>,
        ) -> Result<JoinResult, String>
        + Send
        + Sync,
>;

pub(crate) struct JoinServerInner {
    state: Mutex<JoinState>,
    done: Condvar,
    cancel: Arc<JoinCancelHandle>,
    pub(crate) csrf_token: String,
    lang: DesktopLang,
    target: ParsedJoinTarget,
    html: String,
    executor: JoinExecutor,
    shutting_down: AtomicBool,
}

pub(crate) struct DesktopJoinServer {
    pub(crate) addr: SocketAddr,
    pub(crate) inner: Arc<JoinServerInner>,
    handle: Option<JoinHandle<()>>,
}

fn generate_csrf_token() -> io::Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::getrandom(&mut bytes).map_err(|err| {
        io::Error::other(format!("CSPRNG unavailable for join CSRF token: {err}"))
    })?;
    Ok(hex::encode(bytes))
}

fn read_http_line_bounded(reader: &mut impl BufRead, max_bytes: usize) -> io::Result<String> {
    let mut out = Vec::new();
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            break;
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if out.len().saturating_add(take) > max_bytes {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "HTTP header line too large",
                ));
            }
            out.extend_from_slice(&available[..take]);
            reader.consume(take);
            break;
        }
        if out.len().saturating_add(available.len()) > max_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "HTTP header line too large",
            ));
        }
        out.extend_from_slice(available);
        let len = available.len();
        reader.consume(len);
    }
    String::from_utf8(out).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

impl DesktopJoinServer {
    pub(crate) fn start(
        lang: DesktopLang,
        version: String,
        target: ParsedJoinTarget,
        executor: JoinExecutor,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        let addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        let csrf_token = generate_csrf_token()?;
        let html = render_join_html(lang, &version, &target, &csrf_token);
        let inner = Arc::new(JoinServerInner {
            state: Mutex::new(JoinState::initial()),
            done: Condvar::new(),
            cancel: Arc::new(JoinCancelHandle::default()),
            csrf_token,
            lang,
            target,
            html,
            executor,
            shutting_down: AtomicBool::new(false),
        });
        let worker = Arc::clone(&inner);
        let handle = std::thread::Builder::new()
            .name("tofu-desktop-join-ui".into())
            .spawn(move || serve_join_loop(listener, worker))?;
        Ok(Self {
            addr,
            inner,
            handle: Some(handle),
        })
    }

    pub(crate) fn url(&self) -> String {
        format!("http://{}/", self.addr)
    }

    pub(crate) fn wait_until_closed(&self, max_wait: Duration) {
        let deadline = Instant::now() + max_wait;
        let mut guard = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        while !guard.closed {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let remaining = (deadline - now).min(Duration::from_millis(500));
            let (next, _) = self
                .inner
                .done
                .wait_timeout(guard, remaining)
                .unwrap_or_else(|e| e.into_inner());
            guard = next;
        }
    }

    pub(crate) fn shutdown(&mut self) {
        self.inner.shutting_down.store(true, Ordering::SeqCst);
        self.inner.cancel.cancel();
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(120));
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for DesktopJoinServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn serve_join_loop(listener: TcpListener, inner: Arc<JoinServerInner>) {
    while !inner.shutting_down.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _)) => {
                let conn_inner = Arc::clone(&inner);
                let _ = std::thread::Builder::new()
                    .name("tofu-desktop-join-conn".into())
                    .spawn(move || handle_join_conn(stream, &conn_inner));
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(_) => {
                std::thread::sleep(Duration::from_millis(40));
            }
        }
    }
}

fn handle_join_conn(mut stream: TcpStream, inner: &Arc<JoinServerInner>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let mut reader = BufReader::new(match stream.try_clone() {
        Ok(cloned) => cloned,
        Err(_) => return,
    });
    let request_line = match read_http_line_bounded(&mut reader, MAX_JOIN_HEADER_LINE_BYTES) {
        Ok(line) if !line.is_empty() => line,
        Ok(_) => return,
        Err(_) => {
            write_http(
                &mut stream,
                431,
                "Request Header Fields Too Large",
                "application/json; charset=utf-8",
                br#"{"ok":false,"error":"header_too_large"}"#,
            );
            return;
        }
    };
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let raw_target = parts.next().unwrap_or("/");
    let path = raw_target.split('?').next().unwrap_or("/");

    let mut content_length = 0usize;
    let mut csrf_header = String::new();
    for _ in 0..64 {
        let line = match read_http_line_bounded(&mut reader, MAX_JOIN_HEADER_LINE_BYTES) {
            Ok(line) => line,
            Err(_) => {
                write_http(
                    &mut stream,
                    431,
                    "Request Header Fields Too Large",
                    "application/json; charset=utf-8",
                    br#"{"ok":false,"error":"header_too_large"}"#,
                );
                return;
            }
        };
        if line.is_empty() {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                let Ok(parsed) = value.trim().parse::<usize>() else {
                    write_http(
                        &mut stream,
                        400,
                        "Bad Request",
                        "application/json; charset=utf-8",
                        br#"{"ok":false,"error":"invalid_content_length"}"#,
                    );
                    return;
                };
                if parsed > MAX_JOIN_BODY_BYTES {
                    write_http(
                        &mut stream,
                        413,
                        "Payload Too Large",
                        "application/json; charset=utf-8",
                        br#"{"ok":false,"error":"payload_too_large"}"#,
                    );
                    return;
                }
                content_length = parsed;
            } else if name.eq_ignore_ascii_case("x-tofu-token") {
                csrf_header = value.trim().to_owned();
            }
        }
    }

    let mut body = vec![0u8; content_length];
    if content_length > 0 && reader.read_exact(&mut body).is_err() {
        return;
    }

    match (method, path) {
        ("GET", "/") | ("GET", "/index.html") => {
            write_http(
                &mut stream,
                200,
                "OK",
                "text/html; charset=utf-8",
                inner.html.as_bytes(),
            );
        }
        ("GET", "/favicon.svg") => {
            write_http(
                &mut stream,
                200,
                "OK",
                "image/svg+xml; charset=utf-8",
                EMBEDDED_FAVICON_SVG.as_bytes(),
            );
        }
        ("GET", "/status") => {
            let payload = {
                let guard = inner.state.lock().unwrap_or_else(|e| e.into_inner());
                guard.to_json()
            };
            let bytes = serde_json::to_vec(&payload).unwrap_or_else(|_| b"{}".to_vec());
            write_http(
                &mut stream,
                200,
                "OK",
                "application/json; charset=utf-8",
                &bytes,
            );
        }
        ("POST", "/action") => {
            if csrf_header != inner.csrf_token {
                write_http(
                    &mut stream,
                    403,
                    "Forbidden",
                    "application/json; charset=utf-8",
                    br#"{"ok":false,"error":"forbidden"}"#,
                );
                return;
            }
            let parsed = serde_json::from_slice::<Value>(&body).unwrap_or(Value::Null);
            let action = parsed.get("action").and_then(Value::as_str).unwrap_or("");
            match action {
                "join" => {
                    let share_folder = parsed
                        .get("shareFolder")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                    let opts = JoinRequestOptions {
                        preset: CapabilityPreset::from_action_payload(&parsed),
                        share_folder,
                        enable_autostart: parsed
                            .get("autostart")
                            .and_then(Value::as_bool)
                            .unwrap_or(true),
                        start_background: parsed
                            .get("startBackground")
                            .and_then(Value::as_bool)
                            .unwrap_or(true),
                    };
                    let should_spawn = {
                        let mut guard = inner.state.lock().unwrap_or_else(|e| e.into_inner());
                        if guard.phase == "joining" || guard.phase == "joined" {
                            false
                        } else {
                            guard.phase = "joining".into();
                            guard.error = None;
                            guard.detail = if inner.lang.is_zh() {
                                "正在与服务器安全配对并同步节点配置…".into()
                            } else {
                                "Pairing securely with the server and syncing node config…".into()
                            };
                            true
                        }
                    };
                    if should_spawn {
                        let bg = Arc::clone(inner);
                        let _ = std::thread::Builder::new()
                            .name("tofu-desktop-join-exec".into())
                            .spawn(move || {
                                let outcome = (bg.executor)(&bg.target, &opts, &bg.cancel);
                                let mut guard = bg.state.lock().unwrap_or_else(|e| e.into_inner());
                                match outcome {
                                    Ok(res) => {
                                        guard.phase = "joined".into();
                                        guard.result = Some(res);
                                        guard.error = None;
                                    }
                                    Err(err) => {
                                        guard.phase = "error".into();
                                        guard.error = Some(localized_join_error(&err, bg.lang));
                                    }
                                }
                            });
                    }
                    write_http(
                        &mut stream,
                        200,
                        "OK",
                        "application/json; charset=utf-8",
                        br#"{"ok":true}"#,
                    );
                }
                "close" | "cancel" => {
                    inner.cancel.cancel();
                    {
                        let mut guard = inner.state.lock().unwrap_or_else(|e| e.into_inner());
                        guard.closed = true;
                    }
                    inner.done.notify_all();
                    write_http(
                        &mut stream,
                        200,
                        "OK",
                        "application/json; charset=utf-8",
                        br#"{"ok":true}"#,
                    );
                }
                _ => {
                    write_http(
                        &mut stream,
                        400,
                        "Bad Request",
                        "application/json; charset=utf-8",
                        br#"{"ok":false,"error":"unknown_action"}"#,
                    );
                }
            }
        }
        _ => {
            write_http(
                &mut stream,
                404,
                "Not Found",
                "text/plain; charset=utf-8",
                b"Not Found",
            );
        }
    }
}

fn write_http(stream: &mut TcpStream, status: u16, reason: &str, content_type: &str, body: &[u8]) {
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store, no-cache, must-revalidate\r\n\
         X-Content-Type-Options: nosniff\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}
