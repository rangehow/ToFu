//! Zero-friction desktop Resource Fabric enrollment (`tofu://pair?link=...`
//! and `Tofu --join <link>`).
//!
//! Bridges the server's one-click pairing link into this computer's local
//! `tofu-node` with a single calm, bilingual desktop confirmation surface:
//! 1. Strictly validates the pairing link (`http(s)://...#tofu-pair=...`).
//! 2. Presents explicit local consent in one place (full collaboration vs
//!    read-only, start at login, keep background service running) instead of
//!    forcing users through copy-paste, PowerShell InputBox, and 5 tray clicks.
//! 3. Delegates actual credential redemption, permission persistence, and OS
//!    autostart to the single-authority sibling `tofu-node` binary (`attach`,
//!    `config set-permissions`, `autostart --enable`), then ensures the local
//!    background desktop tray/node is running (hot-reloading if already up).

use crate::desktop_launcher;
use crate::desktop_shell::{
    self, html_escape, DesktopLang, DesktopSurfaceOptions, SurfaceKind, EMBEDDED_FAVICON_SVG,
};
use serde_json::{json, Value};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedJoinTarget {
    pub pairing_link: String,
    pub server_url: String,
    pub via_candidates: Vec<String>,
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3])
                    .ok()
                    .and_then(|h| u8::from_str_radix(h, 16).ok());
                match hex {
                    Some(b) => {
                        out.push(b);
                        i += 3;
                    }
                    None => {
                        out.push(b'%');
                        i += 1;
                    }
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_qsl(text: &str) -> Vec<(String, String)> {
    text.split('&')
        .filter(|part| !part.is_empty())
        .map(|part| match part.split_once('=') {
            Some((k, v)) => (percent_decode(k), percent_decode(v)),
            None => (percent_decode(part), String::new()),
        })
        .collect()
}

fn normalize_http_base(value: &str) -> Result<String, &'static str> {
    let raw = value.trim();
    if raw.is_empty() || raw.chars().any(|c| c.is_whitespace() || (c as u32) < 32) {
        return Err("bad_url");
    }
    let Some((raw_scheme, rest)) = raw.split_once("://") else {
        return Err("bad_url");
    };
    let scheme = raw_scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return Err("bad_url");
    }
    let without_frag = rest.split('#').next().unwrap_or("");
    let without_query = without_frag.split('?').next().unwrap_or("");
    let (netloc, path) = match without_query.find('/') {
        Some(idx) => (&without_query[..idx], &without_query[idx..]),
        None => (without_query, ""),
    };
    if netloc.is_empty() || netloc.contains('@') {
        return Err("bad_url");
    }
    let host_ok = if let Some(inner) = netloc.strip_prefix('[') {
        inner.split_once(']').is_some_and(|(h, _)| !h.is_empty())
    } else {
        !netloc.contains(']') && !netloc.split(':').next().unwrap_or("").is_empty()
    };
    if !host_ok {
        return Err("bad_url");
    }
    Ok(format!("{scheme}://{netloc}{}", path.trim_end_matches('/')))
}

fn validate_pairing_link(raw: &str) -> Result<ParsedJoinTarget, &'static str> {
    let trimmed = raw.trim();
    let Some((head, fragment)) = trimmed.split_once('#') else {
        return Err("not_a_pairing_link");
    };
    let fields = parse_qsl(fragment.replace('?', "&").trim_start_matches('/'));
    let secrets: Vec<&String> = fields
        .iter()
        .filter(|(k, _)| k.rsplit('/').next() == Some("tofu-pair"))
        .map(|(_, v)| v)
        .collect();
    if secrets.len() != 1 {
        return Err("not_a_pairing_link");
    }
    let secret = secrets[0].trim();
    let len = secret.chars().count();
    if !(6..=64).contains(&len)
        || !secret
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err("bad_secret");
    }
    let server_url = normalize_http_base(head)?;
    let mut via_candidates = Vec::new();
    for (key, value) in &fields {
        if key == "via" {
            let candidate = normalize_http_base(value)?;
            if candidate != server_url && !via_candidates.contains(&candidate) {
                via_candidates.push(candidate);
            }
        }
    }
    via_candidates.truncate(8);
    Ok(ParsedJoinTarget {
        pairing_link: trimmed.to_owned(),
        server_url,
        via_candidates,
    })
}

/// Returns true when `arg` begins with the `tofu://` custom protocol scheme.
pub fn is_tofu_uri(arg: &str) -> bool {
    let trimmed = arg.trim();
    trimmed
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("tofu://"))
}

/// Parse either a `tofu://pair?link=...` custom protocol URI or a direct
/// HTTP(S) pairing link (`https://server/#tofu-pair=...`).
pub fn parse_join_target(raw: &str) -> Result<ParsedJoinTarget, String> {
    let trimmed = raw.trim();
    if is_tofu_uri(trimmed) {
        let rest = &trimmed[7..];
        let (authority, query_and_frag) = match rest.split_once('?') {
            Some((a, q)) => (a, Some(q)),
            None => (rest.split('#').next().unwrap_or(rest), None),
        };
        let action = authority.trim_end_matches('/').to_ascii_lowercase();
        if action != "pair" {
            return Err(format!("unsupported tofu:// action `{action}`"));
        }
        let query = query_and_frag
            .map(|q| q.split('#').next().unwrap_or(q))
            .unwrap_or("");
        let link = parse_qsl(query)
            .into_iter()
            .find(|(k, _)| k == "link")
            .map(|(_, v)| v)
            .filter(|v| !v.trim().is_empty())
            .ok_or_else(|| "missing `link` parameter in tofu://pair URI".to_owned())?;
        return validate_pairing_link(&link).map_err(|code| code.to_owned());
    }
    validate_pairing_link(trimmed).map_err(|code| code.to_owned())
}

fn localized_join_error(code: &str, lang: DesktopLang) -> String {
    let zh = lang.is_zh();
    match code {
        "not_a_pairing_link" | "bad_secret" => {
            if zh {
                "配对链接格式无效，请回到服务器页面重新生成一次。"
            } else {
                "Invalid pairing link. Please generate a fresh link on the server."
            }
            .to_owned()
        }
        "bad_url" => {
            if zh {
                "服务器地址必须是 http:// 或 https:// 开头。"
            } else {
                "Server address must start with http:// or https://."
            }
            .to_owned()
        }
        "invalid_code" => {
            if zh {
                "配对码已失效或已被使用，请回到服务器页面点击「新验证码」重试。"
            } else {
                "This pairing code expired or was already used. Generate a new code on the server."
            }
            .to_owned()
        }
        "rate_limited" => {
            if zh {
                "尝试过于频繁，请稍候几分钟再试。"
            } else {
                "Too many pairing attempts. Wait a few minutes and try again."
            }
            .to_owned()
        }
        "browser_unavailable" => {
            if zh {
                "无法通过当前浏览器中继完成配对。请保持已登录的服务器页面处于打开状态后重试。"
            } else {
                "Could not reach the signed-in server tab for relay pairing. Keep the server page open and retry."
            }
            .to_owned()
        }
        "unreachable" => {
            if zh {
                "暂时无法连接到服务器。如果服务器在登录墙或内网后，请保持服务器网页标签页打开后重试。"
            } else {
                "Could not reach the server. If it sits behind an SSO login wall, keep the signed-in server tab open and retry."
            }
            .to_owned()
        }
        other => {
            if let Some(status) = other.strip_prefix("http_") {
                if zh {
                    format!("服务器返回了 HTTP {status}，请确认服务器正常运行。")
                } else {
                    format!("Server answered HTTP {status}. Verify the server is healthy.")
                }
            } else {
                other.to_owned()
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CapabilityPreset {
    Full,
    Developer,
    ReadOnly,
}

impl CapabilityPreset {
    fn from_action_payload(parsed: &Value) -> Self {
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

    fn set_permissions_args(self) -> &'static [&'static str] {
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
struct JoinRequestOptions {
    preset: CapabilityPreset,
    share_folder: Option<String>,
    enable_autostart: bool,
    start_background: bool,
}

#[derive(Clone, Debug)]
struct JoinResult {
    fingerprint: String,
    label: String,
    url: String,
    permissions_applied: bool,
    permissions_note: Option<String>,
    share_root_applied: Option<bool>,
    share_root_note: Option<String>,
    autostart_applied: bool,
    autostart_note: Option<String>,
    background_started: bool,
}

#[derive(Default)]
struct JoinCancelHandle {
    cancelled: AtomicBool,
    active_child: Mutex<Option<std::process::Child>>,
    wake: Condvar,
}

impl JoinCancelHandle {
    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    fn cancel(&self) {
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
    phase: String, // "confirm" | "joining" | "joined" | "error"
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

type JoinExecutor = Arc<
    dyn Fn(
            &ParsedJoinTarget,
            &JoinRequestOptions,
            &Arc<JoinCancelHandle>,
        ) -> Result<JoinResult, String>
        + Send
        + Sync,
>;

struct JoinServerInner {
    state: Mutex<JoinState>,
    done: Condvar,
    cancel: Arc<JoinCancelHandle>,
    csrf_token: String,
    lang: DesktopLang,
    target: ParsedJoinTarget,
    html: String,
    executor: JoinExecutor,
    shutting_down: AtomicBool,
}

struct DesktopJoinServer {
    addr: SocketAddr,
    inner: Arc<JoinServerInner>,
    handle: Option<JoinHandle<()>>,
}

fn generate_csrf_token() -> io::Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::getrandom(&mut bytes).map_err(|err| {
        io::Error::other(format!("CSPRNG unavailable for join CSRF token: {err}"))
    })?;
    Ok(hex::encode(bytes))
}

const MAX_JOIN_HEADER_LINE_BYTES: usize = 8 * 1024;
const MAX_JOIN_BODY_BYTES: usize = 16 * 1024;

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
    fn start(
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

    fn url(&self) -> String {
        format!("http://{}/", self.addr)
    }

    fn wait_until_closed(&self, max_wait: Duration) {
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

    fn shutdown(&mut self) {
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

fn run_node_json_command_cancellable(
    node_bin: &Path,
    args: &[&str],
    cancel: &Arc<JoinCancelHandle>,
) -> Result<Value, String> {
    run_node_json_command_with_stdin_cancellable(node_bin, args, None, cancel)
}

fn run_node_json_command_with_stdin_cancellable(
    node_bin: &Path,
    args: &[&str],
    stdin_payload: Option<&[u8]>,
    cancel: &Arc<JoinCancelHandle>,
) -> Result<Value, String> {
    if cancel.is_cancelled() {
        return Err("cancelled".into());
    }
    let mut cmd = Command::new(node_bin);
    cmd.args(args)
        .stdin(if stdin_payload.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    tofu_manager::win32::configure_background_command(&mut cmd);
    let mut child = cmd
        .spawn()
        .map_err(|err| format!("failed to launch {}: {err}", node_bin.display()))?;
    if let Some(payload) = stdin_payload {
        if let Some(mut stdin) = child.stdin.take() {
            if let Err(err) = stdin.write_all(payload) {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "failed writing stdin to {}: {err}",
                    node_bin.display()
                ));
            }
        }
    }
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let stdout_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut pipe) = stdout_pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });
    let stderr_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut pipe) = stderr_pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });

    {
        let mut guard = cancel
            .active_child
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if cancel.is_cancelled() {
            let _ = child.kill();
            let _ = child.wait();
            drop(guard);
            let _ = stdout_reader.join();
            let _ = stderr_reader.join();
            return Err("cancelled".into());
        }
        *guard = Some(child);
    }

    let status = loop {
        let mut guard = cancel
            .active_child
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if cancel.is_cancelled() {
            if let Some(mut running) = guard.take() {
                let _ = running.kill();
                let _ = running.wait();
            }
            drop(guard);
            let _ = stdout_reader.join();
            let _ = stderr_reader.join();
            return Err("cancelled".into());
        }
        let Some(running) = guard.as_mut() else {
            drop(guard);
            let _ = stdout_reader.join();
            let _ = stderr_reader.join();
            return Err("cancelled".into());
        };
        match running.try_wait() {
            Ok(Some(st)) => {
                guard.take();
                break st;
            }
            Ok(None) => {
                let _ = cancel
                    .wake
                    .wait_timeout(guard, Duration::from_millis(25))
                    .unwrap_or_else(|e| e.into_inner());
            }
            Err(err) => {
                if let Some(mut running) = guard.take() {
                    let _ = running.kill();
                    let _ = running.wait();
                }
                drop(guard);
                let _ = stdout_reader.join();
                let _ = stderr_reader.join();
                return Err(format!("failed waiting on {}: {err}", node_bin.display()));
            }
        }
    };

    let stdout_bytes = stdout_reader.join().unwrap_or_default();
    let stderr_bytes = stderr_reader.join().unwrap_or_default();
    let stdout = String::from_utf8_lossy(&stdout_bytes).trim().to_owned();
    let stderr = String::from_utf8_lossy(&stderr_bytes).trim().to_owned();
    let parsed = serde_json::from_str::<Value>(&stdout).ok();
    if status.success() {
        return Ok(parsed.unwrap_or_else(|| json!({ "raw": stdout })));
    }
    if let Some(code) = parsed
        .as_ref()
        .and_then(|v| v.get("error"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return Err(code.to_owned());
    }
    if !stderr.is_empty() {
        Err(stderr)
    } else if !stdout.is_empty() {
        Err(stdout)
    } else {
        Err(format!("tofu-node exited with status {status}"))
    }
}

fn derive_share_root_name(folder: &str) -> String {
    let raw = Path::new(folder.trim())
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("shared");
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '/' | '\\' | ':'))
        .take(96)
        .collect();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." || cleaned.contains("..") {
        "shared".to_owned()
    } else {
        cleaned
    }
}

fn build_attach_stdin_payload(pairing_link: &str) -> String {
    json!({
        "input": pairing_link,
        "kind": "computer",
    })
    .to_string()
}

fn execute_node_join(
    project: &Path,
    node_bin: &Path,
    target: &ParsedJoinTarget,
    opts: &JoinRequestOptions,
    cancel: &Arc<JoinCancelHandle>,
) -> Result<JoinResult, String> {
    // 1. Redeem the one-shot pairing link via `tofu-node attach --stdin --json`
    //    so the `#tofu-pair=<secret>` token is NEVER exposed in CLI argv / `/proc/<pid>/cmdline`.
    let attach_payload = build_attach_stdin_payload(&target.pairing_link);
    let attach_res = run_node_json_command_with_stdin_cancellable(
        node_bin,
        &["attach", "--stdin", "--json"],
        Some(attach_payload.as_bytes()),
        cancel,
    )?;
    if cancel.is_cancelled() {
        return Err("cancelled".into());
    }
    let fingerprint = attach_res
        .get("fingerprint")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let label = attach_res
        .get("label")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(&target.server_url)
        .to_owned();
    let url = attach_res
        .get("url")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(&target.server_url)
        .to_owned();

    // 2. Enable computer control and apply the user's chosen capability preset.
    let perm_args = opts.preset.set_permissions_args();
    let (permissions_applied, permissions_note) =
        match run_node_json_command_cancellable(node_bin, perm_args, cancel) {
            Ok(_) => (true, None),
            Err(err) => (false, Some(err)),
        };

    // 2b. Optionally add a shared folder via `tofu-node config add-root`.
    let (share_root_applied, share_root_note) = match opts.share_folder.as_deref() {
        Some(folder) if !folder.trim().is_empty() && !cancel.is_cancelled() => {
            let root_name = derive_share_root_name(folder);
            let spec = format!("{root_name}={}", folder.trim());
            match run_node_json_command_cancellable(
                node_bin,
                &["config", "add-root", &spec, "--json"],
                cancel,
            ) {
                Ok(_) => (Some(true), None),
                Err(err) => (Some(false), Some(err)),
            }
        }
        _ => (None, None),
    };

    // 3. Optionally enable login autostart so this PC reconnects automatically after reboot.
    let (autostart_applied, autostart_note) = if opts.enable_autostart && !cancel.is_cancelled() {
        let exe_str = desktop_launcher::resolve_desktop_entry_executable(project)
            .map(tofu_manager::win32::normalize_path)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let cwd_str = project.to_string_lossy().into_owned();
        if !exe_str.is_empty() {
            match run_node_json_command_cancellable(
                node_bin,
                &[
                    "autostart",
                    "--enable",
                    "--app-path",
                    &exe_str,
                    "--arg",
                    "--no-browser",
                    "--cwd",
                    &cwd_str,
                    "--json",
                ],
                cancel,
            ) {
                Ok(_) => (true, None),
                Err(err) => (false, Some(err)),
            }
        } else {
            (
                false,
                Some("could not resolve Tofu desktop executable path for autostart".into()),
            )
        }
    } else {
        (false, None)
    };

    // 4. Ensure the background desktop tray/node is running (or let the
    //    already-running tray hot-reload ~/.tofu/desktop_agent.json within 1s).
    let background_started = if opts.start_background && !cancel.is_cancelled() {
        desktop_launcher::ensure_background_desktop_running(project)
    } else {
        false
    };

    Ok(JoinResult {
        fingerprint,
        label,
        url,
        permissions_applied,
        permissions_note,
        share_root_applied,
        share_root_note,
        autostart_applied,
        autostart_note,
        background_started,
    })
}

/// Interactive desktop join entry point invoked by `Tofu.exe "tofu://pair?..."`
/// or `Tofu.exe --join <link>`.
pub fn run_join_flow(
    raw_target: &str,
    project_override: Option<&Path>,
    node_override: Option<PathBuf>,
    browser_tab: bool,
) -> i32 {
    let lang = desktop_shell::detect_lang();
    let target = match parse_join_target(raw_target) {
        Ok(parsed) => parsed,
        Err(err) => {
            let msg = localized_join_error(&err, lang);
            let title = if lang.is_zh() {
                "Tofu — 无法解析接入链接"
            } else {
                "Tofu — Invalid Join Link"
            };
            desktop_shell::show_native_error_dialog(title, &msg);
            return 2;
        }
    };

    let project = project_override
        .map(tofu_manager::win32::canonical_path)
        .unwrap_or_else(desktop_launcher::default_project_root_for_join);
    let _ = desktop_launcher::materialize_bundle_hardlinks(&project);
    let Some(node_bin) = desktop_launcher::discover_node_for_join(&project, node_override) else {
        let title = if lang.is_zh() {
            "Tofu — 缺少节点组件"
        } else {
            "Tofu — Missing Node Binary"
        };
        let msg = if lang.is_zh() {
            format!(
                "未在 {} 下找到 tofu-node 程序，请重新安装 Tofu 桌面版。",
                project.display()
            )
        } else {
            format!(
                "Could not locate tofu-node under {}. Please reinstall Tofu Desktop.",
                project.display()
            )
        };
        desktop_shell::show_native_error_dialog(title, &msg);
        return 1;
    };

    let exec_project = project.clone();
    let exec_node = node_bin.clone();
    let executor: JoinExecutor = Arc::new(move |parsed, opts, cancel| {
        execute_node_join(&exec_project, &exec_node, parsed, opts, cancel)
    });

    let mut server = match DesktopJoinServer::start(
        lang,
        crate::BUILTIN_APP_VERSION.to_owned(),
        target,
        executor,
    ) {
        Ok(srv) => srv,
        Err(err) => {
            desktop_shell::show_native_error_dialog(
                "Tofu",
                &format!("Could not start local join dialog: {err}"),
            );
            return 1;
        }
    };

    let window_mode = desktop_shell::configured_window_mode(browser_tab);
    let url = server.url();
    let icon_path = project.join("static").join("icons").join("tofu.ico");
    let dialog_profile = tempfile::tempdir().ok();
    let surface_opts = DesktopSurfaceOptions {
        profile_dir: dialog_profile.as_ref().map(|d| d.path()),
        icon_path: icon_path.is_file().then_some(icon_path.as_path()),
        frame_style: Some(tofu_manager::win32::WindowFrameStyle::TOFU_LIGHT),
        geometry: None,
    };
    if let Err(err) = desktop_shell::open_desktop_surface_with_options(
        &url,
        SurfaceKind::Dialog,
        window_mode,
        &surface_opts,
    ) {
        desktop_shell::show_native_error_dialog(
            "Tofu",
            &format!("Could not open join window: {err}"),
        );
        server.shutdown();
        return 1;
    }

    // Wait up to 15 minutes for the user to confirm or close the join window.
    server.wait_until_closed(Duration::from_secs(15 * 60));
    server.shutdown();
    0
}

#[path = "desktop_join_html.rs"]
mod html;
pub use html::render_join_html;

#[cfg(test)]
#[path = "desktop_join_tests.rs"]
mod tests;
