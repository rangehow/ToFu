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

#[derive(Clone, Debug)]
struct JoinRequestOptions {
    full_permissions: bool,
    enable_autostart: bool,
    start_background: bool,
}

#[derive(Clone, Debug)]
struct JoinResult {
    fingerprint: String,
    label: String,
    url: String,
    permissions_applied: bool,
    autostart_applied: bool,
    autostart_note: Option<String>,
    background_started: bool,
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
                "autostartApplied": r.autostart_applied,
                "autostartNote": r.autostart_note,
                "backgroundStarted": r.background_started,
            })),
            "error": self.error,
            "closed": self.closed,
        })
    }
}

type JoinExecutor =
    Arc<dyn Fn(&ParsedJoinTarget, &JoinRequestOptions) -> Result<JoinResult, String> + Send + Sync>;

struct JoinServerInner {
    state: Mutex<JoinState>,
    done: Condvar,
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

fn generate_csrf_token() -> String {
    let mut bytes = [0u8; 16];
    if getrandom::getrandom(&mut bytes).is_ok() {
        return hex::encode(bytes);
    }
    format!("join-{:x}", std::process::id())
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
        let csrf_token = generate_csrf_token();
        let html = render_join_html(lang, &version, &target, &csrf_token);
        let inner = Arc::new(JoinServerInner {
            state: Mutex::new(JoinState::initial()),
            done: Condvar::new(),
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
                    let opts = JoinRequestOptions {
                        full_permissions: parsed
                            .get("fullPermissions")
                            .and_then(Value::as_bool)
                            .unwrap_or(true),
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
                                let outcome = (bg.executor)(&bg.target, &opts);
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

fn run_node_json_command(node_bin: &Path, args: &[&str]) -> Result<Value, String> {
    let mut cmd = Command::new(node_bin);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    tofu_manager::win32::configure_background_command(&mut cmd);
    let output = cmd
        .output()
        .map_err(|err| format!("failed to launch {}: {err}", node_bin.display()))?;
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    let parsed = serde_json::from_str::<Value>(&stdout).ok();
    if output.status.success() {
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
        Err(format!("tofu-node exited with status {}", output.status))
    }
}

fn execute_node_join(
    project: &Path,
    node_bin: &Path,
    target: &ParsedJoinTarget,
    opts: &JoinRequestOptions,
) -> Result<JoinResult, String> {
    // 1. Redeem the one-shot pairing link via `tofu-node attach`.
    //    `tofu-node attach` tries direct/LAN routes first and automatically
    //    falls back to BrowserRelay (127.0.0.1:15180-15189) if behind SSO.
    let attach_res = run_node_json_command(
        node_bin,
        &[
            "attach",
            &target.pairing_link,
            "--kind",
            "computer",
            "--json",
        ],
    )?;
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

    // 2. Enable computer control and apply the user's chosen capability level.
    let perm_args: &[&str] = if opts.full_permissions {
        &[
            "config",
            "set-permissions",
            "--enable",
            "--allow-all",
            "--json",
        ]
    } else {
        &[
            "config",
            "set-permissions",
            "--enable",
            "--read-only",
            "--json",
        ]
    };
    let permissions_applied = run_node_json_command(node_bin, perm_args).is_ok();

    // 3. Optionally enable login autostart so this PC reconnects automatically after reboot.
    let (autostart_applied, autostart_note) = if opts.enable_autostart {
        let exe_str = std::env::current_exe()
            .ok()
            .map(tofu_manager::win32::normalize_path)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let cwd_str = project.to_string_lossy().into_owned();
        if !exe_str.is_empty() {
            match run_node_json_command(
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
            ) {
                Ok(_) => (true, None),
                Err(err) => (false, Some(err)),
            }
        } else {
            (false, None)
        }
    } else {
        (false, None)
    };

    // 4. Ensure the background desktop tray/node is running (or let the
    //    already-running tray hot-reload ~/.tofu/desktop_agent.json within 1s).
    let background_started = if opts.start_background {
        desktop_launcher::ensure_background_desktop_running(project)
    } else {
        false
    };

    Ok(JoinResult {
        fingerprint,
        label,
        url,
        permissions_applied,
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
    let executor: JoinExecutor =
        Arc::new(move |parsed, opts| execute_node_join(&exec_project, &exec_node, parsed, opts));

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

pub fn render_join_html(
    lang: DesktopLang,
    version: &str,
    target: &ParsedJoinTarget,
    csrf_token: &str,
) -> String {
    let zh = lang.is_zh();
    let heading = if zh {
        "将本机融入服务器资源网络"
    } else {
        "Join Server Resource Network"
    };
    let subtitle = if zh {
        "确认后，本机将作为节点自动上报硬件与工具链，与该服务器无缝协同。"
    } else {
        "Once confirmed, this computer joins the server's Resource Fabric and shares its hardware & toolchains."
    };
    let target_label = if zh {
        "目标服务器"
    } else {
        "Target Home Server"
    };
    let perm_title = if zh {
        "授予完整协同能力（推荐）"
    } else {
        "Full collaboration access (recommended)"
    };
    let perm_desc = if zh {
        "允许读写授权目录、运行构建/命令、桌面操作与网络协同；取消则仅只读。"
    } else {
        "Allow file edits, commands, desktop control, and network relay; uncheck for read-only."
    };
    let auto_title = if zh {
        "开机自动上线"
    } else {
        "Start automatically at login"
    };
    let auto_desc = if zh {
        "系统启动后在托盘静默重连，保持本机与服务器始终作为一个整体。"
    } else {
        "Reconnect quietly in the system tray on boot so this machine stays seamlessly connected."
    };
    let bg_title = if zh {
        "立即保持后台常驻"
    } else {
        "Keep background service active"
    };
    let bg_desc = if zh {
        "若后台节点尚未启动，自动在系统托盘拉起连接。"
    } else {
        "Ensure the background node stays running in your system tray."
    };
    let join_btn = if zh {
        "立即融入资源网络"
    } else {
        "Join Resource Network"
    };
    let joining_btn = if zh {
        "正在配对连接…"
    } else {
        "Connecting…"
    };
    let cancel_btn = if zh { "取消" } else { "Cancel" };
    let done_btn = if zh {
        "完成并关闭"
    } else {
        "Done & Close"
    };
    let retry_btn = if zh { "重试连接" } else { "Retry" };
    let fp_label = if zh {
        "设备核对指纹"
    } else {
        "Device Fingerprint"
    };
    let joined_title = if zh {
        "已发起接入，等待服务器确认"
    } else {
        "Connected — Confirm on Server"
    };
    let joined_hint = if zh {
        "请回到刚才打开的服务器页面核对上方指纹并点击「确认」，随后本机即刻融入资源网络。"
    } else {
        "Return to your server browser tab, verify this fingerprint, and click Confirm to finish."
    };
    let via_note = if target.via_candidates.is_empty() {
        String::new()
    } else {
        let joined = html_escape(&target.via_candidates.join(", "));
        if zh {
            format!("<div class=\"server-via\">直连候选：{joined}</div>")
        } else {
            format!("<div class=\"server-via\">Direct route: {joined}</div>")
        }
    };
    let safe_server = html_escape(&target.server_url);
    let safe_token = html_escape(csrf_token);
    let safe_lang = lang.html_lang();
    let version_text = if version.trim().is_empty() {
        String::new()
    } else {
        format!("v{} · ", html_escape(version.trim()))
    };
    let footer_hint = if zh {
        "单次有效配对 · 随时可在系统托盘退出或调整权限"
    } else {
        "One-time pairing · Adjust permissions or leave anytime from the tray"
    };

    format!(
        r##"<!doctype html>
<html lang="{safe_lang}">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="theme-color" content="#F1EADC" media="(prefers-color-scheme: light)">
<meta name="theme-color" content="#1C1B18" media="(prefers-color-scheme: dark)">
<title>Tofu</title>
<link rel="icon" type="image/svg+xml" href="/favicon.svg">
<style>
:root {{
  color-scheme: light;
  --bg: #F7F1E6;
  --surface: #FFFEFA;
  --border: #DED2B9;
  --border-subtle: rgba(44, 38, 29, 0.10);
  --ink: #2C261D;
  --muted: #6A5F4C;
  --faint: #8E7F69;
  --accent: #8F5126;
  --accent-hover: #7A441F;
  --accent-soft: rgba(143, 81, 38, 0.10);
  --on-accent: #FFFEFA;
  --ok: #3B6B32;
  --ok-soft: rgba(59, 107, 50, 0.10);
  --err-bg: rgba(158, 72, 56, 0.08);
  --err-border: rgba(158, 72, 56, 0.24);
  --err-ink: #9E4838;
  --btn-sec-bg: #EFE7D7;
  --btn-sec-hover: #E5DAC4;
}}
@media (prefers-color-scheme: dark) {{
  :root {{
    color-scheme: dark;
    --bg: #1C1B18;
    --surface: #24221F;
    --border: rgba(240, 231, 216, 0.14);
    --border-subtle: rgba(240, 231, 216, 0.09);
    --ink: #F0E7D8;
    --muted: #B9AE9C;
    --faint: #8E8372;
    --accent: #D9C3A1;
    --accent-hover: #E8D7BC;
    --accent-soft: rgba(217, 195, 161, 0.12);
    --on-accent: #1C1B18;
    --ok: #88B87E;
    --ok-soft: rgba(136, 184, 126, 0.12);
    --err-bg: rgba(226, 134, 118, 0.10);
    --err-border: rgba(226, 134, 118, 0.26);
    --err-ink: #E6A092;
    --btn-sec-bg: rgba(240, 231, 216, 0.08);
    --btn-sec-hover: rgba(240, 231, 216, 0.14);
  }}
}}
* {{ box-sizing: border-box; }}
html, body {{
  margin: 0;
  min-height: 100vh;
  background: var(--bg);
  color: var(--ink);
  font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", "PingFang SC",
    "Microsoft YaHei UI", "Hiragino Sans GB", sans-serif;
  -webkit-font-smoothing: antialiased;
}}
body {{
  display: flex;
  flex-direction: column;
  justify-content: space-between;
  padding: 18px 24px 14px;
  border-top: 1px solid var(--border);
}}
.shell {{
  width: 100%;
  max-width: 420px;
  margin: auto;
  display: flex;
  flex-direction: column;
  gap: 13px;
}}
.brand {{
  display: flex;
  flex-direction: column;
  align-items: center;
  text-align: center;
  gap: 8px;
}}
.logo {{
  width: 40px;
  height: 40px;
  border-radius: 10px;
  overflow: hidden;
  border: 1px solid var(--border-subtle);
}}
.logo svg {{ width: 100%; height: 100%; display: block; }}
h1 {{
  margin: 0;
  font-size: 16px;
  font-weight: 600;
  letter-spacing: -0.01em;
}}
.subtitle {{
  margin: 0;
  font-size: 12.5px;
  line-height: 1.5;
  color: var(--muted);
}}
.server-box {{
  background: var(--surface);
  border: 1px solid var(--border);
  border-radius: 10px;
  padding: 10px 12px;
}}
.server-label {{
  font-size: 11px;
  color: var(--faint);
  margin-bottom: 3px;
}}
.server-url {{
  font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
  font-size: 12.5px;
  font-weight: 600;
  word-break: break-all;
}}
.server-via {{
  margin-top: 4px;
  font-size: 11px;
  color: var(--muted);
  word-break: break-all;
}}
.options {{
  display: flex;
  flex-direction: column;
  gap: 10px;
}}
.opt {{
  display: flex;
  align-items: flex-start;
  gap: 10px;
  padding: 9px 11px;
  border-radius: 10px;
  border: 1px solid var(--border-subtle);
  background: var(--surface);
  cursor: pointer;
}}
.opt input {{
  margin: 3px 0 0;
  accent-color: var(--accent);
  width: 15px;
  height: 15px;
  flex: none;
}}
.opt-title {{
  font-size: 13px;
  font-weight: 500;
  line-height: 1.35;
}}
.opt-desc {{
  margin-top: 2px;
  font-size: 11.5px;
  line-height: 1.45;
  color: var(--muted);
}}
.actions {{
  display: flex;
  flex-direction: column;
  gap: 8px;
}}
button {{
  border: none;
  border-radius: 8px;
  padding: 10px 14px;
  font-size: 13px;
  font-weight: 500;
  cursor: pointer;
  transition: background .15s ease, opacity .15s ease;
  font-family: inherit;
}}
button:disabled {{ opacity: 0.6; cursor: wait; }}
.btn-primary {{
  background: var(--accent);
  color: var(--on-accent);
}}
.btn-primary:hover:not(:disabled) {{ background: var(--accent-hover); }}
.btn-secondary {{
  background: var(--btn-sec-bg);
  color: var(--ink);
}}
.btn-secondary:hover:not(:disabled) {{ background: var(--btn-sec-hover); }}
.status-panel {{
  display: none;
  flex-direction: column;
  gap: 12px;
}}
.status-panel.active {{ display: flex; }}
.err-box {{
  background: var(--err-bg);
  border: 1px solid var(--err-border);
  border-radius: 10px;
  padding: 12px 13px;
  font-size: 12.5px;
  line-height: 1.5;
  color: var(--err-ink);
}}
.ok-card {{
  background: var(--surface);
  border: 1px solid var(--border);
  border-radius: 12px;
  padding: 16px 14px;
  text-align: center;
  display: flex;
  flex-direction: column;
  align-items: center;
  gap: 8px;
}}
.ok-badge {{
  width: 34px;
  height: 34px;
  border-radius: 50%;
  background: var(--ok-soft);
  color: var(--ok);
  display: flex;
  align-items: center;
  justify-content: center;
  font-size: 17px;
  font-weight: 700;
}}
.fp-label {{
  font-size: 11px;
  color: var(--faint);
  margin-top: 2px;
}}
.fp-code {{
  font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
  font-size: 20px;
  font-weight: 700;
  letter-spacing: 0.08em;
  padding: 6px 14px;
  border-radius: 8px;
  background: var(--accent-soft);
  color: var(--accent);
}}
.ok-hint {{
  margin: 0;
  font-size: 12.5px;
  line-height: 1.5;
  color: var(--muted);
}}
.footer {{
  margin-top: 14px;
  text-align: center;
  font-size: 11px;
  color: var(--faint);
}}
</style>
</head>
<body>
<main class="shell">
  <header class="brand">
    <div class="logo" aria-hidden="true">{EMBEDDED_FAVICON_SVG}</div>
    <h1>{heading}</h1>
    <p class="subtitle">{subtitle}</p>
  </header>

  <section class="server-box">
    <div class="server-label">{target_label}</div>
    <div class="server-url">{safe_server}</div>
    {via_note}
  </section>

  <section id="confirm-panel" class="status-panel active">
    <div class="options">
      <label class="opt">
        <input id="opt-full" type="checkbox" checked>
        <div>
          <div class="opt-title">{perm_title}</div>
          <div class="opt-desc">{perm_desc}</div>
        </div>
      </label>
      <label class="opt">
        <input id="opt-autostart" type="checkbox" checked>
        <div>
          <div class="opt-title">{auto_title}</div>
          <div class="opt-desc">{auto_desc}</div>
        </div>
      </label>
      <label class="opt">
        <input id="opt-bg" type="checkbox" checked>
        <div>
          <div class="opt-title">{bg_title}</div>
          <div class="opt-desc">{bg_desc}</div>
        </div>
      </label>
    </div>
    <div id="err-box" class="err-box" style="display:none"></div>
    <div class="actions">
      <button id="btn-join" class="btn-primary" type="button">{join_btn}</button>
      <button id="btn-cancel" class="btn-secondary" type="button">{cancel_btn}</button>
    </div>
  </section>

  <section id="joined-panel" class="status-panel">
    <div class="ok-card">
      <div class="ok-badge" aria-hidden="true">&#x2713;</div>
      <div style="font-size:14px;font-weight:600">{joined_title}</div>
      <div class="fp-label" id="fp-label">{fp_label}</div>
      <div class="fp-code" id="fp-code"></div>
      <p class="ok-hint">{joined_hint}</p>
    </div>
    <div class="actions">
      <button id="btn-done" class="btn-primary" type="button">{done_btn}</button>
    </div>
  </section>
</main>
<footer class="footer">{version_text}{footer_hint}</footer>
<script>
(function () {{
  const TOKEN = "{safe_token}";
  const JOIN_LABEL = {join_btn_js};
  const JOINING_LABEL = {joining_btn_js};
  const RETRY_LABEL = {retry_btn_js};
  const confirmPanel = document.getElementById("confirm-panel");
  const joinedPanel = document.getElementById("joined-panel");
  const errBox = document.getElementById("err-box");
  const btnJoin = document.getElementById("btn-join");
  const btnCancel = document.getElementById("btn-cancel");
  const btnDone = document.getElementById("btn-done");
  const fpLabel = document.getElementById("fp-label");
  const fpCode = document.getElementById("fp-code");
  let polling = false;

  async function postAction(payload) {{
    await fetch("/action", {{
      method: "POST",
      headers: {{ "Content-Type": "application/json", "X-Tofu-Token": TOKEN }},
      body: JSON.stringify(payload)
    }});
  }}

  async function closeWindow() {{
    try {{ await postAction({{ action: "close" }}); }} catch (_) {{}}
    window.close();
  }}

  btnCancel.addEventListener("click", closeWindow);
  btnDone.addEventListener("click", closeWindow);
  btnJoin.addEventListener("click", async () => {{
    btnJoin.disabled = true;
    btnJoin.textContent = JOINING_LABEL;
    errBox.style.display = "none";
    try {{
      await postAction({{
        action: "join",
        fullPermissions: document.getElementById("opt-full").checked,
        autostart: document.getElementById("opt-autostart").checked,
        startBackground: document.getElementById("opt-bg").checked
      }});
      if (!polling) {{
        polling = true;
        poll();
      }}
    }} catch (_) {{
      btnJoin.disabled = false;
      btnJoin.textContent = RETRY_LABEL;
    }}
  }});

  async function poll() {{
    try {{
      const res = await fetch("/status", {{ cache: "no-store" }});
      if (!res.ok) return;
      const st = await res.json();
      if (st.phase === "joined") {{
        confirmPanel.classList.remove("active");
        joinedPanel.classList.add("active");
        const fp = (st.result && st.result.fingerprint) || "";
        if (fp) {{
          fpLabel.style.display = "";
          fpCode.style.display = "";
          fpCode.textContent = fp;
        }} else {{
          fpLabel.style.display = "none";
          fpCode.style.display = "none";
        }}
        polling = false;
        return;
      }}
      if (st.phase === "error") {{
        btnJoin.disabled = false;
        btnJoin.textContent = RETRY_LABEL;
        errBox.textContent = st.error || "Pairing failed";
        errBox.style.display = "";
        polling = false;
        return;
      }}
      if (st.phase === "joining") {{
        btnJoin.disabled = true;
        btnJoin.textContent = JOINING_LABEL;
      }} else {{
        btnJoin.disabled = false;
        btnJoin.textContent = JOIN_LABEL;
      }}
    }} catch (_) {{}}
    setTimeout(poll, 220);
  }}
}})();
</script>
</body>
</html>"##,
        join_btn_js = serde_json::to_string(join_btn).unwrap_or_else(|_| "\"Join\"".into()),
        joining_btn_js =
            serde_json::to_string(joining_btn).unwrap_or_else(|_| "\"Connecting\"".into()),
        retry_btn_js = serde_json::to_string(retry_btn).unwrap_or_else(|_| "\"Retry\"".into()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tofu_pair_uri_and_direct_pairing_links() {
        let raw_link =
            "https://home.example.com/proxy/15000/#tofu-pair=abcDEF_012345&via=http%3A%2F%2F192.168.1.9%3A15000";
        let uri = "tofu://pair?link=https%3A%2F%2Fhome.example.com%2Fproxy%2F15000%2F%23tofu-pair%3DabcDEF_012345%26via%3Dhttp%253A%252F%252F192.168.1.9%253A15000";
        assert!(is_tofu_uri(uri));
        assert!(is_tofu_uri("TOFU://PAIR?link=x"));
        assert!(!is_tofu_uri("https://example.com"));

        let parsed = parse_join_target(uri).expect("parse tofu://pair URI");
        assert_eq!(parsed.pairing_link, raw_link);
        assert_eq!(parsed.server_url, "https://home.example.com/proxy/15000");
        assert_eq!(parsed.via_candidates, vec!["http://192.168.1.9:15000"]);

        let direct = parse_join_target(raw_link).expect("parse direct pairing link");
        assert_eq!(direct, parsed);
    }

    #[test]
    fn rejects_invalid_or_unsafe_join_targets() {
        for bad in [
            "tofu://connect?url=https://example.com",
            "tofu://pair",
            "tofu://pair?link=javascript:alert(1)#tofu-pair=abcdef12",
            "tofu://pair?link=https%3A%2F%2Fuser%3Apass%40host%2F%23tofu-pair%3Dabcdef12",
            "https://home.example/#tofu-pair=short",
            "https://home.example/",
        ] {
            assert!(parse_join_target(bad).is_err(), "expected error for {bad}");
        }
    }

    #[test]
    fn join_html_escapes_server_and_matches_desktop_theme_palette() {
        let target = ParsedJoinTarget {
            pairing_link: "https://srv.test/#tofu-pair=abcdef1234".into(),
            server_url: "https://srv.test/<script>".into(),
            via_candidates: vec!["http://10.0.0.5:15000".into()],
        };
        let zh = render_join_html(DesktopLang::Zh, "0.19.4", &target, "tok1");
        assert!(zh.contains("lang=\"zh-CN\""));
        assert!(zh.contains("<title>Tofu</title>"));
        assert!(zh.contains("name=\"theme-color\" content=\"#F1EADC\""));
        assert!(zh.contains("name=\"theme-color\" content=\"#1C1B18\""));
        assert!(zh.contains("https://srv.test/&lt;script&gt;"));
        assert!(!zh.contains("https://srv.test/<script>"));
        assert!(zh.contains("http://10.0.0.5:15000"));
        assert!(zh.contains("立即融入资源网络"));
    }

    #[test]
    fn join_server_enforces_csrf_and_transitions_to_joined_with_fingerprint() {
        let target = ParsedJoinTarget {
            pairing_link: "https://home.test/#tofu-pair=abcdef1234".into(),
            server_url: "https://home.test".into(),
            via_candidates: vec![],
        };
        let seen_opts = Arc::new(Mutex::new(None::<JoinRequestOptions>));
        let seen_clone = Arc::clone(&seen_opts);
        let exec: JoinExecutor = Arc::new(move |parsed, opts| {
            *seen_clone.lock().unwrap() = Some(opts.clone());
            Ok(JoinResult {
                fingerprint: "AB12-CD34".into(),
                label: parsed.server_url.clone(),
                url: parsed.server_url.clone(),
                permissions_applied: opts.full_permissions,
                autostart_applied: opts.enable_autostart,
                autostart_note: None,
                background_started: opts.start_background,
            })
        });
        let mut srv = DesktopJoinServer::start(DesktopLang::En, "0.19.4".into(), target, exec)
            .expect("start join server");
        let addr = srv.addr;
        let csrf = srv.inner.csrf_token.clone();

        let send = |req: &str| -> String {
            let mut s = TcpStream::connect(addr).expect("connect");
            s.write_all(req.as_bytes()).expect("write");
            let mut resp = String::new();
            s.read_to_string(&mut resp).expect("read");
            resp
        };

        // Missing CSRF token must return 403.
        let unauth = send(
            "POST /action HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 17\r\n\r\n{\"action\":\"join\"}",
        );
        assert!(unauth.starts_with("HTTP/1.1 403"), "{unauth}");

        // Oversized body must return 413 Payload Too Large rather than silently truncating.
        let oversized = send(&format!(
            "POST /action HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Tofu-Token: {csrf}\r\nContent-Length: {}\r\n\r\n",
            MAX_JOIN_BODY_BYTES + 1
        ));
        assert!(oversized.starts_with("HTTP/1.1 413"), "{oversized}");

        // Valid CSRF triggers join executor.
        let body =
            r#"{"action":"join","fullPermissions":true,"autostart":true,"startBackground":false}"#;
        let ok = send(&format!(
            "POST /action HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Tofu-Token: {csrf}\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        ));
        assert!(ok.starts_with("HTTP/1.1 200"), "{ok}");

        // Poll /status until phase == "joined".
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut joined = false;
        while Instant::now() < deadline {
            let st = send("GET /status HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
            if st.contains("\"phase\":\"joined\"") && st.contains("AB12-CD34") {
                joined = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(joined, "join server did not transition to joined state");
        let opts = seen_opts.lock().unwrap().clone().expect("options captured");
        assert!(opts.full_permissions);
        assert!(opts.enable_autostart);
        assert!(!opts.start_background);

        // Close unblocks wait_until_closed.
        let close_body = r#"{"action":"close"}"#;
        let closed = send(&format!(
            "POST /action HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Tofu-Token: {csrf}\r\nContent-Length: {}\r\n\r\n{close_body}",
            close_body.len()
        ));
        assert!(closed.starts_with("HTTP/1.1 200"), "{closed}");
        srv.wait_until_closed(Duration::from_secs(1));
        srv.shutdown();
    }
}
