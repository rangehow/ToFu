//! Native Rust bootstrap status HTTP server (SSE EventBus + API config form),
//! bootstrap runtime config loader, and LLM diagnosis client.
//!
//! Replaces `bootstrap_pkg/status_page.py` (871L) and `bootstrap_pkg/runtime.py`
//! (226L) natively inside `tofu`.

use crate::bootstrap_providers;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tofu_manager::envpolicy::{self, Env};

pub const STATUS_HTML: &str = include_str!("bootstrap_status.html");

pub const MAX_EVENTS: usize = 200;
pub const MAX_BYTES: usize = 256 * 1024;
pub const MAX_EVENT_BYTES: usize = 16 * 1024;
pub const MAX_SUBSCRIBERS: usize = 8;
pub const MAX_JSON_BYTES: usize = 16 * 1024;
pub const MAX_HANDLERS: usize = 12;
const MAX_DIAGNOSIS_BYTES: usize = 64 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SseEvent {
    pub event: String,
    pub data: String,
}

#[derive(Default)]
struct SubscriberQueue {
    events: VecDeque<SseEvent>,
    closed: bool,
}

pub struct Subscriber {
    id: u64,
    queue: Arc<(Mutex<SubscriberQueue>, Condvar)>,
}

impl Subscriber {
    /// Wait up to `timeout` for the next event. Returns `Some(evt)` when an
    /// event arrives, or `None` on timeout/close.
    pub fn recv_timeout(&self, timeout: Duration) -> Option<SseEvent> {
        let (lock, cvar) = &*self.queue;
        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let (mut guard, _) = cvar
            .wait_timeout_while(guard, timeout, |q| q.events.is_empty() && !q.closed)
            .unwrap_or_else(|e| e.into_inner());
        guard.events.pop_front()
    }

    pub fn len(&self) -> usize {
        let (lock, _) = &*self.queue;
        lock.lock().unwrap_or_else(|e| e.into_inner()).events.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

struct EventBusInner {
    subscribers: HashMap<u64, Arc<(Mutex<SubscriberQueue>, Condvar)>>,
    history: VecDeque<(SseEvent, usize)>,
    history_bytes: usize,
    next_id: u64,
}

/// Bounded pub/sub SSE event bus supporting multiple browser tabs.
pub struct EventBus {
    inner: Mutex<EventBusInner>,
}

fn truncate_prefix_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

fn truncate_tail_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut start = text.len() - max_bytes;
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    text[start..].to_owned()
}

impl EventBus {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(EventBusInner {
                subscribers: HashMap::new(),
                history: VecDeque::new(),
                history_bytes: 0,
                next_id: 1,
            }),
        }
    }

    pub fn subscribe(&self) -> Result<Subscriber, String> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.subscribers.len() >= MAX_SUBSCRIBERS {
            return Err("Too many status streams".into());
        }
        let mut q = SubscriberQueue::default();
        for (evt, _) in &guard.history {
            q.events.push_back(evt.clone());
        }
        let id = guard.next_id;
        guard.next_id += 1;
        let arc = Arc::new((Mutex::new(q), Condvar::new()));
        guard.subscribers.insert(id, arc.clone());
        Ok(Subscriber { id, queue: arc })
    }

    pub fn unsubscribe(&self, sub: &Subscriber) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(arc) = guard.subscribers.remove(&sub.id) {
            let (lock, cvar) = &*arc;
            let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
            q.closed = true;
            cvar.notify_all();
        }
    }

    pub fn emit(&self, event: &str, data: &str) {
        let clean_event = truncate_prefix_utf8(&event.replace(['\r', '\n'], ""), 128);
        let clean_data = truncate_tail_utf8(data, MAX_EVENT_BYTES);
        let size = clean_event.len() + clean_data.len();
        let evt = SseEvent {
            event: clean_event,
            data: clean_data,
        };

        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.history.push_back((evt.clone(), size));
        guard.history_bytes += size;
        while guard.history.len() > MAX_EVENTS || guard.history_bytes > MAX_BYTES {
            if let Some((_, removed)) = guard.history.pop_front() {
                guard.history_bytes = guard.history_bytes.saturating_sub(removed);
            } else {
                break;
            }
        }
        let mut dead = Vec::new();
        for (&id, arc) in &guard.subscribers {
            let (lock, cvar) = &**arc;
            let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
            if q.events.len() >= MAX_EVENTS {
                q.closed = true;
                cvar.notify_all();
                dead.push(id);
            } else {
                q.events.push_back(evt.clone());
                cvar.notify_all();
            }
        }
        for id in dead {
            guard.subscribers.remove(&id);
        }
    }

    pub fn emit_json(&self, event: &str, data: &Value) {
        self.emit(event, &data.to_string());
    }

    pub fn subscriber_count(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .subscribers
            .len()
    }

    pub fn history_stats(&self) -> (usize, usize) {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        (guard.history.len(), guard.history_bytes)
    }

    pub fn close_all(&self) {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        for arc in guard.subscribers.values() {
            let (lock, cvar) = &**arc;
            let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
            q.closed = true;
            cvar.notify_all();
        }
    }
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Debug)]
pub struct BootstrapConfig {
    pub api_keys: Vec<String>,
    pub base_url: String,
    pub model: String,
    pub host: String,
    pub port: u16,
}

/// Validate `PORT` from environment (1..=65535, default 15000).
pub fn runtime_port(env: &Env) -> Result<u16, String> {
    let raw = env.get("PORT").map(String::as_str).unwrap_or("15000");
    envpolicy::valid_port(raw)
        .ok_or_else(|| format!("PORT must be an integer from 1 to 65535 (got '{raw}')"))
}

/// Read bootstrap LLM & server config from merged environment + dotenv.
pub fn get_config(env: &Env) -> Result<BootstrapConfig, String> {
    let api_keys: Vec<String> =
        if let Some(keys_env) = env.get("LLM_API_KEYS").filter(|s| !s.is_empty()) {
            keys_env
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        } else if let Some(single) = env.get("LLM_API_KEY").filter(|s| !s.is_empty()) {
            vec![single.clone()]
        } else {
            Vec::new()
        };
    let base_url = env
        .get("LLM_BASE_URL")
        .filter(|s| !s.is_empty())
        .cloned()
        .unwrap_or_else(|| "https://api.openai.com/v1".into());
    let model = env
        .get("LLM_MODEL")
        .filter(|s| !s.is_empty())
        .cloned()
        .unwrap_or_else(|| "gpt-4.1-mini".into());
    let host = env
        .get("BIND_HOST")
        .cloned()
        .unwrap_or_else(|| "0.0.0.0".into());
    let port = runtime_port(env)?;
    Ok(BootstrapConfig {
        api_keys,
        base_url,
        model,
        host,
        port,
    })
}

/// Merge `.env` values into process environment without overwriting existing vars.
pub fn load_dotenv_into_env(project: &Path) -> Result<Env, String> {
    let values = envpolicy::read_dotenv(&project.join(".env"))?;
    let mut merged = envpolicy::process_environment();
    for (k, v) in values {
        merged.entry(k).or_insert(v);
    }
    Ok(merged)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LlmDiagnosis {
    pub packages: Vec<String>,
    pub diagnosis: String,
    pub unresolvable: bool,
}

fn strip_markdown_fences(raw: &str) -> &str {
    let trimmed = raw.trim();
    let without_open = if let Some(rest) = trimmed.strip_prefix("```json") {
        rest.trim_start()
    } else if let Some(rest) = trimmed.strip_prefix("```") {
        rest.trim_start()
    } else {
        trimmed
    };
    without_open
        .strip_suffix("```")
        .map(str::trim_end)
        .unwrap_or(without_open)
}

/// Ask the configured LLM API to diagnose a startup traceback and suggest pip packages.
pub fn call_llm_diagnosis(error_text: &str, cfg: &BootstrapConfig, env: &Env) -> LlmDiagnosis {
    let url = format!("{}/chat/completions", cfg.base_url.trim_end_matches('/'));
    let tail = truncate_tail_utf8(error_text, 6000);
    let prompt = format!(
        "You are a Python dependency troubleshooter.\n\n\
         The user ran ``python server.py`` and got the error below.\n\
         Your job:\n\
         1. Diagnose the root cause.\n\
         2. If the fix is to ``pip install`` one or more packages, list them.\n\
         3. If the error is NOT fixable via pip (e.g. wrong Python version,\n\
            missing C libraries, code bugs), set \"unresolvable\" to true\n\
            and explain why in \"diagnosis\".\n\n\
         RULES:\n\
         - Return ONLY valid JSON — no markdown fences, no commentary.\n\
         - Package names must be pip-installable names\n\
           (e.g. \"python-dateutil\" not \"dateutil\").\n\
         - If a ModuleNotFoundError names a module like \"foo.bar\",\n\
           the pip package is usually just \"foo\" — but use your knowledge\n\
           to map correctly (e.g. module \"cv2\" → pip \"opencv-python\").\n\
         - When you see a missing package, suggest only dependencies actually\n\
           required by the failing native Quart stack.\n\
         - Never suggest system packages (apt/yum), only pip packages.\n\
         - Personal deployments use SQLite. Distributed PostgreSQL is an\n\
           externally managed platform dependency. Never suggest installing a\n\
           database server, changing deployment mode, or falling back between\n\
           storage authorities.\n\n\
         Respond with this JSON schema:\n\
         {{\n\
           \"packages\": [\"pkg1\", \"pkg2\"],\n\
           \"diagnosis\": \"Human-readable explanation\",\n\
           \"unresolvable\": false\n\
         }}\n\n\
         --- ERROR OUTPUT ---\n\
         {tail}\n\
         --- END ---\n"
    );

    let body = json!({
        "model": cfg.model,
        "messages": [{"role": "user", "content": prompt}],
        "max_tokens": 1024,
        "temperature": 0.2,
        "stream": false,
    })
    .to_string();

    let bypass_host = bootstrap_providers::parse_http_url(&url)
        .ok()
        .is_some_and(|parsed| {
            env.get("PROXY_BYPASS_DOMAINS")
                .map(|raw| {
                    raw.split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .any(|suffix| parsed.host.ends_with(suffix))
                })
                .unwrap_or(false)
        });

    let mut last_err = String::from("no API keys configured");
    for key in &cfg.api_keys {
        // Write Authorization header to a private 0600 temp file so neither key
        // nor request body leaks on process argv.
        let tmp_cfg = std::env::temp_dir().join(format!(
            ".tofu-llm-cfg-{}-{}.tmp",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let escaped_key = key.replace('\\', "\\\\").replace('"', "\\\"");
        let cfg_content = format!("header = \"Authorization: Bearer {escaped_key}\"\n");
        let write_ok = (|| -> io::Result<()> {
            use std::os::unix::fs::OpenOptionsExt;
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp_cfg)?;
            f.write_all(cfg_content.as_bytes())
        })();
        if let Err(err) = write_ok {
            last_err = err.to_string();
            continue;
        }
        let mut real_cmd = Command::new("curl");
        real_cmd.args([
            "-sS",
            "--max-time",
            "60",
            "--max-filesize",
            &(MAX_DIAGNOSIS_BYTES + 1).to_string(),
            "-X",
            "POST",
            "-H",
            "Content-Type: application/json",
            "-K",
            &tmp_cfg.to_string_lossy(),
            "--data-binary",
            "@-",
        ]);
        if bypass_host {
            real_cmd.args(["--noproxy", "*"]);
        }
        real_cmd.arg(&url);
        real_cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let result = (|| -> Result<LlmDiagnosis, String> {
            let mut child = real_cmd.spawn().map_err(|e| e.to_string())?;
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(body.as_bytes());
            }
            let out = child.wait_with_output().map_err(|e| e.to_string())?;
            if !out.status.success() {
                return Err(String::from_utf8_lossy(&out.stderr).trim().to_owned());
            }
            if out.stdout.len() > MAX_DIAGNOSIS_BYTES {
                return Err("Diagnosis response exceeds 64 KiB".into());
            }
            let raw: Value = serde_json::from_slice(&out.stdout).map_err(|e| e.to_string())?;
            let content = raw["choices"][0]["message"]["content"]
                .as_str()
                .ok_or_else(|| "missing message content".to_owned())?;
            let stripped = strip_markdown_fences(content);
            let diag: Value = serde_json::from_str(stripped).map_err(|e| e.to_string())?;
            let Some(obj) = diag.as_object() else {
                return Err("Invalid diagnosis response shape".into());
            };
            let packages = match obj.get("packages") {
                None => Vec::new(),
                Some(Value::Array(arr)) => {
                    let mut out = Vec::with_capacity(arr.len());
                    for item in arr {
                        let Some(s) = item.as_str() else {
                            return Err("Invalid diagnosis response shape".into());
                        };
                        out.push(s.to_owned());
                    }
                    out
                }
                _ => return Err("Invalid diagnosis response shape".into()),
            };
            let diagnosis = match obj.get("diagnosis") {
                None => String::new(),
                Some(Value::String(s)) => s.clone(),
                _ => return Err("Invalid diagnosis response shape".into()),
            };
            let unresolvable = match obj.get("unresolvable") {
                None => false,
                Some(Value::Bool(b)) => *b,
                _ => return Err("Invalid diagnosis response shape".into()),
            };
            Ok(LlmDiagnosis {
                packages,
                diagnosis,
                unresolvable,
            })
        })();
        let _ = std::fs::remove_file(&tmp_cfg);
        match result {
            Ok(diag) => return diag,
            Err(err) => last_err = err,
        }
    }

    LlmDiagnosis {
        packages: Vec::new(),
        diagnosis: format!("Could not reach LLM API to diagnose the error: {last_err}"),
        unresolvable: true,
    }
}

/// Validate a configuration text field identically to `status_page._config_text`.
pub fn validate_config_text(
    body: &Map<String, Value>,
    name: &str,
    required: bool,
) -> Result<String, String> {
    let raw = match body.get(name) {
        None => "",
        Some(Value::String(s)) => s.as_str(),
        Some(_) => return Err(format!("Invalid {name}")),
    };
    if raw.len() > 4096 {
        return Err(format!("Invalid {name}"));
    }
    if raw.chars().any(|ch| {
        matches!(
            ch,
            '\r' | '\n'
                | '\0'
                | '\u{0b}'
                | '\u{0c}'
                | '\u{1c}'
                | '\u{1d}'
                | '\u{1e}'
                | '\u{85}'
                | '\u{2028}'
                | '\u{2029}'
        )
    }) {
        return Err(format!("Invalid {name}"));
    }
    let value = raw.trim().to_owned();
    if required && value.is_empty() {
        return Err(format!("{name} is required"));
    }
    let roundtrip = envpolicy::parse_dotenv(&format!("VALUE={value}"));
    if roundtrip.get("VALUE").map(String::as_str).unwrap_or("") != value {
        return Err(format!("Invalid {name} quoting"));
    }
    Ok(value)
}

/// Scan upward from `start_port` to find a free TCP port on `host`.
pub fn find_free_port(host: &str, start_port: u16, max_tries: u16) -> Option<u16> {
    for offset in 0..max_tries {
        let Some(candidate) = start_port.checked_add(offset) else {
            break;
        };
        if candidate == 0 {
            continue;
        }
        if TcpListener::bind((host, candidate)).is_ok() {
            return Some(candidate);
        }
    }
    None
}

pub struct StatusServerOptions {
    pub project: PathBuf,
    pub skip_discovery: bool,
    pub empty_templates: bool,
}

struct ServerShared {
    project: PathBuf,
    port: u16,
    bus: Arc<EventBus>,
    restart_requested: Arc<AtomicBool>,
    stopping: Arc<AtomicBool>,
    config_lock: Mutex<()>,
    active_handlers: AtomicUsize,
    connections: Mutex<HashMap<u64, TcpStream>>,
    next_conn_id: AtomicU64,
    skip_discovery: bool,
    empty_templates: bool,
}

pub struct StatusServer {
    pub port: u16,
    shared: Arc<ServerShared>,
    accept_handle: Option<JoinHandle<()>>,
}

impl StatusServer {
    pub fn start(
        _requested_host: &str,
        requested_port: u16,
        bus: Arc<EventBus>,
        restart_requested: Arc<AtomicBool>,
        options: StatusServerOptions,
    ) -> Option<Self> {
        // This unauthenticated repair control plane must never inherit app exposure.
        let host = "127.0.0.1";
        let (listener, chosen_port) = match TcpListener::bind((host, requested_port)) {
            Ok(l) => {
                let p = l.local_addr().ok()?.port();
                (l, p)
            }
            Err(_) => {
                if requested_port == 0 {
                    return None;
                }
                let start = requested_port.saturating_add(1);
                let Some(free) = find_free_port(host, start, 20) else {
                    eprintln!(
                        "[bootstrap] ⚠ Cannot bind {host}:{requested_port} and no free port found in range {}-{}",
                        requested_port.saturating_add(1),
                        requested_port.saturating_add(20)
                    );
                    return None;
                };
                match TcpListener::bind((host, free)) {
                    Ok(l) => {
                        let p = l.local_addr().ok()?.port();
                        eprintln!(
                            "[bootstrap] ⚠ Port {requested_port} in use — local status page uses {p}; application PORT unchanged"
                        );
                        (l, p)
                    }
                    Err(err) => {
                        eprintln!("[bootstrap] ⚠ Cannot bind {host}:{free}: {err}");
                        return None;
                    }
                }
            }
        };

        let _ = listener.set_nonblocking(true);
        let shared = Arc::new(ServerShared {
            project: options.project,
            port: chosen_port,
            bus,
            restart_requested,
            stopping: Arc::new(AtomicBool::new(false)),
            config_lock: Mutex::new(()),
            active_handlers: AtomicUsize::new(0),
            connections: Mutex::new(HashMap::new()),
            next_conn_id: AtomicU64::new(1),
            skip_discovery: options.skip_discovery,
            empty_templates: options.empty_templates,
        });

        let accept_shared = shared.clone();
        let handle = std::thread::Builder::new()
            .name("BootstrapStatusServer".into())
            .spawn(move || {
                while !accept_shared.stopping.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            if accept_shared.stopping.load(Ordering::SeqCst) {
                                let _ = stream.shutdown(Shutdown::Both);
                                break;
                            }
                            let prev = accept_shared.active_handlers.fetch_add(1, Ordering::SeqCst);
                            if prev >= MAX_HANDLERS {
                                accept_shared.active_handlers.fetch_sub(1, Ordering::SeqCst);
                                let _ = stream.shutdown(Shutdown::Both);
                                drop(stream);
                                continue;
                            }
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                            let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                            let conn_id =
                                accept_shared.next_conn_id.fetch_add(1, Ordering::Relaxed);
                            if let Ok(cloned) = stream.try_clone() {
                                accept_shared
                                    .connections
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .insert(conn_id, cloned);
                            }
                            let worker_shared = accept_shared.clone();
                            let _ = std::thread::spawn(move || {
                                handle_connection(stream, &worker_shared);
                                worker_shared
                                    .connections
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .remove(&conn_id);
                                worker_shared.active_handlers.fetch_sub(1, Ordering::SeqCst);
                            });
                        }
                        Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(15));
                        }
                        Err(_) => break,
                    }
                }
            })
            .ok()?;

        eprintln!("[bootstrap] 🔧 Status page: http://localhost:{chosen_port}/");
        Some(Self {
            port: chosen_port,
            shared,
            accept_handle: Some(handle),
        })
    }

    pub fn active_connections(&self) -> usize {
        self.shared
            .connections
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    pub fn shutdown(&mut self) {
        self.shared.stopping.store(true, Ordering::SeqCst);
        self.shared.bus.close_all();
        {
            let conns = self
                .shared
                .connections
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for stream in conns.values() {
                let _ = stream.shutdown(Shutdown::Both);
            }
        }
        // Wake listener in case it is mid-accept.
        let _ = TcpStream::connect_timeout(
            &std::net::SocketAddr::from(([127, 0, 0, 1], self.port)),
            Duration::from_millis(100),
        );
        if let Some(handle) = self.accept_handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for StatusServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct HttpRequestHead {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
}

impl HttpRequestHead {
    fn get_all(&self, name: &str) -> Vec<&str> {
        self.headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
            .collect()
    }

    fn get_first(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

fn read_request_head(reader: &mut BufReader<TcpStream>) -> Option<HttpRequestHead> {
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).ok()? == 0 {
        return None;
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_owned();
    let path = parts.next()?.to_owned();

    let mut headers = Vec::new();
    let mut header_bytes = 0usize;
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).ok()?;
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        header_bytes += n;
        if header_bytes > 32 * 1024 || headers.len() >= 128 {
            return None;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_owned(), v.trim().to_owned()));
        }
    }

    Some(HttpRequestHead {
        method,
        path,
        headers,
    })
}

fn write_status_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    content_type: &str,
    body: &[u8],
) {
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

fn write_json_response(stream: &mut TcpStream, status: u16, value: &Value) {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        413 => "Payload Too Large",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Error",
    };
    let body = value.to_string();
    write_status_response(stream, status, reason, "application/json", body.as_bytes());
}

fn allowed_request(head: &HttpRequestHead, port: u16, write: bool) -> bool {
    let hosts = head.get_all("Host");
    if hosts.len() != 1 {
        return false;
    }
    let host = hosts[0];
    let allowed = host == format!("127.0.0.1:{port}")
        || host == format!("localhost:{port}")
        || (port == 80 && (host == "127.0.0.1" || host == "localhost"));
    if !allowed {
        return false;
    }
    let origins = head.get_all("Origin");
    let expected_origin = format!("http://{host}");
    if !origins.is_empty() && (origins.len() != 1 || origins[0] != expected_origin) {
        return false;
    }
    if write && origins.is_empty() {
        return false;
    }
    if let Some(sec_fetch) = head.get_first("Sec-Fetch-Site") {
        if sec_fetch != "same-origin" && sec_fetch != "none" {
            return false;
        }
    }
    true
}

fn handle_connection(stream: TcpStream, shared: &ServerShared) {
    let Ok(mut writer) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(stream);
    let Some(head) = read_request_head(&mut reader) else {
        return;
    };

    match head.method.as_str() {
        "GET" => {
            if !allowed_request(&head, shared.port, false) {
                write_status_response(&mut writer, 403, "Forbidden", "text/plain", b"Forbidden");
                return;
            }
            match head.path.as_str() {
                "/bootstrap/events" => serve_sse(&mut writer, shared),
                "/bootstrap/provider-templates" => {
                    let templates = if shared.empty_templates {
                        Vec::new()
                    } else {
                        let env = envpolicy::process_environment();
                        let data_root =
                            bootstrap_providers::bootstrap_data_root(&shared.project, &env);
                        bootstrap_providers::load_provider_templates(
                            &shared.project,
                            &data_root,
                            &[],
                        )
                    };
                    write_json_response(&mut writer, 200, &Value::Array(templates));
                }
                _ => {
                    write_status_response(
                        &mut writer,
                        200,
                        "OK",
                        "text/html; charset=utf-8",
                        STATUS_HTML.as_bytes(),
                    );
                }
            }
        }
        "POST" => {
            if !allowed_request(&head, shared.port, true) {
                write_status_response(&mut writer, 403, "Forbidden", "text/plain", b"Forbidden");
                return;
            }
            if head.path == "/bootstrap/save-config" {
                handle_save_config(&head, &mut reader, &mut writer, shared);
            } else {
                write_status_response(&mut writer, 404, "Not Found", "text/plain", b"Not Found");
            }
        }
        _ => {
            write_status_response(
                &mut writer,
                405,
                "Method Not Allowed",
                "text/plain",
                b"Method Not Allowed",
            );
        }
    }
}

fn serve_sse(writer: &mut TcpStream, shared: &ServerShared) {
    let sub = match shared.bus.subscribe() {
        Ok(s) => s,
        Err(_) => {
            write_status_response(
                writer,
                503,
                "Service Unavailable",
                "text/plain",
                b"Too many status streams",
            );
            return;
        }
    };
    let head = "HTTP/1.1 200 OK\r\n\
                Content-Type: text/event-stream\r\n\
                Cache-Control: no-cache\r\n\
                Connection: keep-alive\r\n\
                X-Accel-Buffering: no\r\n\r\n";
    if writer.write_all(head.as_bytes()).is_err() || writer.flush().is_err() {
        shared.bus.unsubscribe(&sub);
        return;
    }

    while !shared.stopping.load(Ordering::SeqCst) {
        match sub.recv_timeout(Duration::from_millis(250)) {
            None => {
                if shared.stopping.load(Ordering::SeqCst) {
                    break;
                }
                if writer.write_all(b": keepalive\n\n").is_err() || writer.flush().is_err() {
                    break;
                }
            }
            Some(evt) => {
                let mut frame = format!("event: {}\n", evt.event);
                for line in evt.data.split('\n') {
                    frame.push_str("data: ");
                    frame.push_str(line);
                    frame.push('\n');
                }
                frame.push('\n');
                if writer.write_all(frame.as_bytes()).is_err() || writer.flush().is_err() {
                    break;
                }
                if evt.event == "done" {
                    let deadline = Instant::now() + Duration::from_secs(1);
                    while !shared.stopping.load(Ordering::SeqCst) && Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(25));
                    }
                    break;
                }
            }
        }
    }
    shared.bus.unsubscribe(&sub);
}

fn handle_save_config(
    head: &HttpRequestHead,
    reader: &mut BufReader<TcpStream>,
    writer: &mut TcpStream,
    shared: &ServerShared,
) {
    let lengths = head.get_all("Content-Length");
    if head.get_first("Transfer-Encoding").is_some() || lengths.len() != 1 {
        write_json_response(
            writer,
            400,
            &json!({"ok": false, "error": "Invalid configuration"}),
        );
        return;
    }
    let Ok(length) = lengths[0].parse::<usize>() else {
        write_json_response(
            writer,
            400,
            &json!({"ok": false, "error": "Invalid configuration"}),
        );
        return;
    };
    if length == 0 || length > MAX_JSON_BYTES {
        write_json_response(
            writer,
            413,
            &json!({"ok": false, "error": "Invalid body size"}),
        );
        return;
    }
    let content_type = head
        .get_first("Content-Type")
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if content_type != "application/json" {
        write_json_response(
            writer,
            400,
            &json!({"ok": false, "error": "Invalid configuration"}),
        );
        return;
    }

    let mut raw = vec![0u8; length];
    if reader.read_exact(&mut raw).is_err() {
        write_json_response(
            writer,
            400,
            &json!({"ok": false, "error": "Invalid configuration"}),
        );
        return;
    }
    let Ok(text) = std::str::from_utf8(&raw) else {
        write_json_response(
            writer,
            400,
            &json!({"ok": false, "error": "Invalid configuration"}),
        );
        return;
    };
    let Ok(Value::Object(body)) = serde_json::from_str::<Value>(text) else {
        write_json_response(
            writer,
            400,
            &json!({"ok": false, "error": "Invalid configuration"}),
        );
        return;
    };
    const ALLOWED_FIELDS: &[&str] = &["api_key", "base_url", "model", "custom_model"];
    if body.keys().any(|k| !ALLOWED_FIELDS.contains(&k.as_str())) {
        write_json_response(
            writer,
            400,
            &json!({"ok": false, "error": "Invalid configuration"}),
        );
        return;
    }
    let Ok(api_key) = validate_config_text(&body, "api_key", true) else {
        write_json_response(
            writer,
            400,
            &json!({"ok": false, "error": "Invalid configuration"}),
        );
        return;
    };
    let Ok(base_url) = validate_config_text(&body, "base_url", false) else {
        write_json_response(
            writer,
            400,
            &json!({"ok": false, "error": "Invalid configuration"}),
        );
        return;
    };
    let Ok(mut model) = validate_config_text(&body, "model", false) else {
        write_json_response(
            writer,
            400,
            &json!({"ok": false, "error": "Invalid configuration"}),
        );
        return;
    };
    let custom_model = match body.get("custom_model") {
        None => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => {
            write_json_response(
                writer,
                400,
                &json!({"ok": false, "error": "Invalid configuration"}),
            );
            return;
        }
    };
    if !base_url.is_empty() && bootstrap_providers::parse_http_url(&base_url).is_err() {
        write_json_response(
            writer,
            400,
            &json!({"ok": false, "error": "Invalid configuration"}),
        );
        return;
    }

    let env = envpolicy::process_environment();
    let data_root = bootstrap_providers::bootstrap_data_root(&shared.project, &env);
    let templates = if shared.empty_templates {
        Vec::new()
    } else {
        bootstrap_providers::load_provider_templates(&shared.project, &data_root, &[])
    };
    let live_models = if shared.skip_discovery || base_url.is_empty() {
        Vec::new()
    } else {
        bootstrap_providers::discover_models(&base_url, &api_key, &templates, 10, &env)
    };
    if !live_models.is_empty() && !custom_model {
        let chosen = bootstrap_providers::choose_model(&live_models, &model);
        if !chosen.is_empty() {
            model = chosen;
        }
    }

    let mut persist_models = if !live_models.is_empty() {
        live_models.clone()
    } else {
        bootstrap_providers::template_models(&base_url, &templates)
    };
    let persist_ids: HashSet<String> = persist_models
        .iter()
        .filter_map(|m| m.get("model_id").and_then(Value::as_str).map(str::to_owned))
        .collect();
    if custom_model && persist_ids.contains(&model) {
        for persisted in &mut persist_models {
            if persisted.get("model_id").and_then(Value::as_str) == Some(model.as_str()) {
                if let Some(obj) = persisted.as_object_mut() {
                    obj.insert("catalog_pinned".into(), json!(true));
                    obj.insert("catalog_source".into(), json!("manual"));
                }
                break;
            }
        }
    } else if !model.is_empty() && !persist_ids.contains(&model) {
        let caps = bootstrap_providers::infer_capabilities(&model);
        let thinking = caps.iter().any(|c| c == "thinking");
        persist_models.push(json!({
            "model_id": model,
            "aliases": [],
            "capabilities": caps,
            "rpm": 30,
            "cost": 0.01,
            "thinking_default": thinking,
            "catalog_pinned": true,
            "catalog_source": "manual",
        }));
    }

    let mut updates = Env::new();
    if !api_key.is_empty() {
        updates.insert("LLM_API_KEYS".into(), api_key);
    }
    if !base_url.is_empty() {
        updates.insert("LLM_BASE_URL".into(), base_url.clone());
    }
    if !model.is_empty() {
        updates.insert("LLM_MODEL".into(), model.clone());
    }
    for (k, v) in &updates {
        let mut probe = Map::new();
        probe.insert(k.clone(), Value::String(v.clone()));
        if validate_config_text(&probe, k, false).is_err() {
            write_json_response(
                writer,
                400,
                &json!({"ok": false, "error": "Invalid configuration"}),
            );
            return;
        }
    }

    let env_path = shared.project.join(".env");
    {
        let _guard = shared.config_lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Err(err) = envpolicy::update_dotenv_file(&env_path, &updates, &[]) {
            eprintln!("[bootstrap] ❌ Save config failed: {err}");
            write_json_response(
                writer,
                500,
                &json!({"ok": false, "error": "Could not save configuration"}),
            );
            return;
        }
    }

    if !persist_models.is_empty() && !base_url.is_empty() && !shared.skip_discovery {
        if let Err(err) = bootstrap_providers::persist_provider(
            &data_root,
            &base_url,
            &persist_models,
            &templates,
            &model,
        ) {
            eprintln!("[bootstrap] Could not persist live model catalogue: {err}");
        }
    }

    eprintln!("[bootstrap] 💾 API config saved to {}", env_path.display());
    write_json_response(
        writer,
        200,
        &json!({
            "ok": true,
            "model": model,
            "catalog_size": live_models.len(),
        }),
    );

    shared
        .bus
        .emit("log", "💾 API config saved — restarting server…");
    shared.restart_requested.store(true, Ordering::SeqCst);
}

static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_stop_signal(_sig: libc::c_int) {
    STOP_REQUESTED.store(true, Ordering::SeqCst);
}

fn print_usage() {
    println!(
        "\
Usage: tofu status-page [OPTIONS]

Run the standalone loopback-only bootstrap status page (SSE + config form).

Options:
  --project PATH     Project directory containing .env (default: auto-detected)
  --host HOST        Requested host (status page always binds 127.0.0.1)
  --port N           Port to bind (0 for ephemeral, default: 15000)
  --skip-discovery   Skip live provider /models discovery on save-config
  --empty-templates  Serve empty template list (hermetic test mode)
  --print-ready      Print JSON {{\"host\":\"127.0.0.1\",\"port\":N}} when bound
  -h, --help         Show this help"
    );
}

/// CLI entrypoint for `tofu status-page ...`.
pub fn run_cli(args: &[String]) -> i32 {
    let mut project = crate::resolve_project_root(None);
    let mut host = "127.0.0.1".to_owned();
    let mut port: u16 = 15000;
    let mut skip_discovery = false;
    let mut empty_templates = false;
    let mut print_ready = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_usage();
                return 0;
            }
            "--skip-discovery" => {
                skip_discovery = true;
                i += 1;
            }
            "--empty-templates" => {
                empty_templates = true;
                i += 1;
            }
            "--print-ready" => {
                print_ready = true;
                i += 1;
            }
            "--project" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("error: --project requires a path");
                    return 2;
                };
                project = PathBuf::from(val);
                i += 2;
            }
            "--host" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("error: --host requires a value");
                    return 2;
                };
                host = val.clone();
                i += 2;
            }
            "--port" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("error: --port requires a value");
                    return 2;
                };
                match val.trim().parse::<u16>() {
                    Ok(p) => port = p,
                    Err(_) => {
                        eprintln!("error: --port must be an integer 0..=65535");
                        return 2;
                    }
                }
                i += 2;
            }
            other => {
                eprintln!("error: unknown option `{other}`");
                return 2;
            }
        }
    }

    STOP_REQUESTED.store(false, Ordering::SeqCst);
    unsafe {
        libc::signal(
            libc::SIGTERM,
            handle_stop_signal as *const () as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGINT,
            handle_stop_signal as *const () as libc::sighandler_t,
        );
    }

    let bus = Arc::new(EventBus::new());
    let restart = Arc::new(AtomicBool::new(false));
    let Some(mut server) = StatusServer::start(
        &host,
        port,
        bus,
        restart,
        StatusServerOptions {
            project,
            skip_discovery,
            empty_templates,
        },
    ) else {
        return 1;
    };

    if print_ready {
        println!("{}", json!({"host": "127.0.0.1", "port": server.port}));
        let _ = io::stdout().flush();
    }

    while !STOP_REQUESTED.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(50));
    }
    server.shutdown();
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_bus_replay_bytes_and_subscribers_are_bounded() {
        let bus = EventBus::new();
        for n in 0..1000 {
            bus.emit("log", &n.to_string());
        }
        let first = bus.subscribe().unwrap();
        assert_eq!(first.len(), MAX_EVENTS);
        assert_eq!(
            first.recv_timeout(Duration::from_millis(10)).unwrap().data,
            "800"
        );
        let mut subs = vec![first];
        for _ in 0..(MAX_SUBSCRIBERS - 1) {
            subs.push(bus.subscribe().unwrap());
        }
        assert!(bus.subscribe().is_err());
        // Full slow subscribers never block producers.
        bus.emit("log", "new");
        for s in &subs {
            bus.unsubscribe(s);
        }
        let huge = "界".repeat(30_000);
        for _ in 0..100 {
            bus.emit("log", &huge);
        }
        let (count, bytes) = bus.history_stats();
        assert!(count <= MAX_EVENTS);
        assert!(bytes <= MAX_BYTES);
        let sub = bus.subscribe().unwrap();
        let evt = sub.recv_timeout(Duration::from_millis(10)).unwrap();
        assert!(evt.data.len() <= MAX_EVENT_BYTES);
        bus.unsubscribe(&sub);
    }

    #[test]
    fn status_server_enforces_origin_fields_and_clean_sse_shutdown() {
        let dir =
            std::env::temp_dir().join(format!("tofu-cli-status-srv-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let bus = Arc::new(EventBus::new());
        let restart = Arc::new(AtomicBool::new(false));
        let mut srv = StatusServer::start(
            "0.0.0.0",
            0,
            bus.clone(),
            restart.clone(),
            StatusServerOptions {
                project: dir.clone(),
                skip_discovery: true,
                empty_templates: true,
            },
        )
        .unwrap();
        let port = srv.port;

        // Cross-origin denied with 403
        let mut s1 = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let req = format!(
            "POST /bootstrap/save-config HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://evil.test\r\nContent-Type: application/json\r\nContent-Length: 16\r\n\r\n{{\"api_key\":\"ok\"}}"
        );
        s1.write_all(req.as_bytes()).unwrap();
        let mut resp = String::new();
        let _ = s1.read_to_string(&mut resp);
        assert!(resp.starts_with("HTTP/1.1 403"), "{resp}");

        // Valid save writes .env 0600 and sets restart flag
        let mut s2 = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let payload = r#"{"api_key":"new-key","model":"private"}"#;
        let req2 = format!(
            "POST /bootstrap/save-config HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{payload}",
            payload.len()
        );
        s2.write_all(req2.as_bytes()).unwrap();
        let mut resp2 = String::new();
        let _ = s2.read_to_string(&mut resp2);
        assert!(resp2.starts_with("HTTP/1.1 200"), "{resp2}");
        assert!(restart.load(Ordering::SeqCst));
        let env_text = std::fs::read_to_string(dir.join(".env")).unwrap();
        assert!(env_text.contains("LLM_API_KEYS=new-key"));
        assert!(env_text.contains("LLM_MODEL=private"));

        // Open active SSE stream, then verify shutdown completes < 2s
        let mut sse = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let sse_req = format!("GET /bootstrap/events HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n");
        sse.write_all(sse_req.as_bytes()).unwrap();
        let mut head_buf = [0u8; 256];
        let n = sse.read(&mut head_buf).unwrap();
        assert!(String::from_utf8_lossy(&head_buf[..n]).starts_with("HTTP/1.1 200"));

        let t0 = Instant::now();
        srv.shutdown();
        assert!(t0.elapsed() < Duration::from_secs(2));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
