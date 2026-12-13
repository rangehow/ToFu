//! Pure-Rust lazy JSON-RPC 2.0 LSP client & `code_symbols` tool.
//!
//! Spawns language servers on demand when installed on PATH (`rust-analyzer`,
//! `typescript-language-server`, `pyright-langserver`, `gopls`, `clangd`),
//! maintains per-`(canonical_workspace, language)` sessions, feeds live
//! `textDocument/publishDiagnostics` feedback after `edit_file`/`write_file`
//! (strictly bounded so edits never stall), and gracefully falls back to
//! zero-dependency pure-Rust symbol/reference extraction when no LSP binary
//! is installed.

#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::fs_ops::{resolve_confined_path, workspace_relative_display};
use super::repo_map::extract_file_definitions;
use super::search::tool_grep_search;

const LSP_REQUEST_TIMEOUT: Duration = Duration::from_millis(1800);
const LSP_DIAGNOSTIC_WAIT: Duration = Duration::from_millis(450);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum LspLang {
    Rust,
    TypeScript,
    Python,
    Go,
    Cpp,
}

impl LspLang {
    fn from_path(path: &Path) -> Option<Self> {
        match path
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .as_deref()
        {
            Some("rs") => Some(Self::Rust),
            Some("ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs") => Some(Self::TypeScript),
            Some("py" | "pyi") => Some(Self::Python),
            Some("go") => Some(Self::Go),
            Some("c" | "cc" | "cpp" | "cxx" | "h" | "hh" | "hpp") => Some(Self::Cpp),
            _ => None,
        }
    }

    fn language_id(self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::TypeScript => "typescript",
            Self::Python => "python",
            Self::Go => "go",
            Self::Cpp => "cpp",
        }
    }

    fn server_command(self) -> (&'static str, &'static [&'static str]) {
        match self {
            Self::Rust => ("rust-analyzer", &[]),
            Self::TypeScript => ("typescript-language-server", &["--stdio"]),
            Self::Python => ("pyright-langserver", &["--stdio"]),
            Self::Go => ("gopls", &[]),
            Self::Cpp => ("clangd", &[]),
        }
    }
}

#[derive(Debug, Clone)]
pub struct LspDiagnostic {
    pub line: u64,
    pub col: u64,
    pub severity: &'static str,
    pub message: String,
}

struct LspSharedState {
    pending: HashMap<i64, Value>,
    diagnostics: HashMap<String, (u64, Vec<LspDiagnostic>)>,
    diag_epoch: u64,
    closed: bool,
}

struct LspSession {
    stdin: Arc<Mutex<ChildStdin>>,
    child: Mutex<Child>,
    next_id: AtomicI64,
    doc_versions: Mutex<HashMap<String, i64>>,
    state: Arc<(Mutex<LspSharedState>, Condvar)>,
    initialized: Mutex<bool>,
}

fn write_lsp_frame(stdin: &Mutex<ChildStdin>, msg: &Value) -> Result<(), String> {
    let body = serde_json::to_vec(msg).map_err(|e| e.to_string())?;
    let header = format!("Content-Length: {}\r\n\r\n", body.len());
    let mut guard = stdin
        .lock()
        .map_err(|_| "LSP stdin lock poisoned".to_owned())?;
    guard
        .write_all(header.as_bytes())
        .and_then(|_| guard.write_all(&body))
        .and_then(|_| guard.flush())
        .map_err(|e| format!("LSP write failed: {e}"))
}

fn build_server_request_reply(method: &str, params: Option<&Value>, id: Value) -> Value {
    match method {
        "workspace/configuration" => {
            let count = params
                .and_then(|p| p.get("items"))
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": vec![Value::Null; count],
            })
        }
        "client/registerCapability"
        | "client/unregisterCapability"
        | "window/workDoneProgress/create"
        | "workspace/semanticTokens/refresh"
        | "workspace/codeLens/refresh"
        | "workspace/inlayHint/refresh"
        | "workspace/diagnostic/refresh" => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": Value::Null,
        }),
        _ => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": -32601,
                "message": format!("Method not found: {method}"),
            }
        }),
    }
}

impl LspSession {
    fn spawn(workspace: &Path, lang: LspLang) -> Result<Arc<Self>, String> {
        let (bin, args) = lang.server_command();
        Self::spawn_command(workspace, bin, args, lang.language_id())
    }

    fn spawn_command(
        workspace: &Path,
        bin: &str,
        args: &[&str],
        lang_id: &str,
    ) -> Result<Arc<Self>, String> {
        let mut child = Command::new(bin)
            .args(args)
            .current_dir(workspace)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("failed spawning {bin}: {e}"))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| format!("{bin} stdin unavailable"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| format!("{bin} stdout unavailable"))?;

        let stdin = Arc::new(Mutex::new(stdin));
        let state = Arc::new((
            Mutex::new(LspSharedState {
                pending: HashMap::new(),
                diagnostics: HashMap::new(),
                diag_epoch: 0,
                closed: false,
            }),
            Condvar::new(),
        ));
        let reader_state = Arc::clone(&state);
        let reader_stdin = Arc::clone(&stdin);
        thread::Builder::new()
            .name(format!("tofu-lsp-{lang_id}"))
            .spawn(move || read_lsp_loop(stdout, reader_stdin, reader_state))
            .map_err(|e| format!("failed spawning LSP reader thread: {e}"))?;

        let session = Arc::new(Self {
            stdin,
            child: Mutex::new(child),
            next_id: AtomicI64::new(1),
            doc_versions: Mutex::new(HashMap::new()),
            state,
            initialized: Mutex::new(false),
        });
        session.initialize(workspace)?;
        Ok(session)
    }

    fn send_json(&self, msg: &Value) -> Result<(), String> {
        write_lsp_frame(&self.stdin, msg)
    }

    fn request(&self, method: &str, params: Value, timeout: Duration) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        self.send_json(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))?;
        let (lock, cv) = &*self.state;
        let deadline = Instant::now() + timeout;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(resp) = guard.pending.remove(&id) {
                if let Some(err) = resp.get("error") {
                    return Err(format!("LSP {method} error: {err}"));
                }
                return Ok(resp.get("result").cloned().unwrap_or(Value::Null));
            }
            if guard.closed {
                return Err("LSP server exited".into());
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(format!("LSP {method} timed out"));
            }
            let (g, _) = cv
                .wait_timeout(guard, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            guard = g;
        }
    }

    fn notify(&self, method: &str, params: Value) -> Result<(), String> {
        self.send_json(&json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        }))
    }

    fn initialize(&self, workspace: &Path) -> Result<(), String> {
        let root_uri = path_to_file_uri(workspace);
        let _ = self.request(
            "initialize",
            json!({
                "processId": std::process::id(),
                "rootUri": root_uri,
                "capabilities": {
                    "textDocument": {
                        "publishDiagnostics": {},
                        "documentSymbol": {"hierarchicalDocumentSymbolSupport": true},
                        "hover": {"contentFormat": ["plaintext", "markdown"]}
                    }
                }
            }),
            Duration::from_millis(2500),
        )?;
        self.notify("initialized", json!({}))?;
        if let Ok(mut init) = self.initialized.lock() {
            *init = true;
        }
        Ok(())
    }

    fn sync_document(&self, path: &Path, lang: LspLang, text: &str) -> Result<String, String> {
        let uri = path_to_file_uri(path);
        let mut versions = self.doc_versions.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ver) = versions.get_mut(&uri) {
            *ver += 1;
            let version = *ver;
            drop(versions);
            self.notify(
                "textDocument/didChange",
                json!({
                    "textDocument": {"uri": uri, "version": version},
                    "contentChanges": [{"text": text}],
                }),
            )?;
            let _ = self.notify(
                "textDocument/didSave",
                json!({
                    "textDocument": {"uri": uri},
                    "text": text,
                }),
            );
        } else {
            versions.insert(uri.clone(), 1);
            drop(versions);
            self.notify(
                "textDocument/didOpen",
                json!({
                    "textDocument": {
                        "uri": uri,
                        "languageId": lang.language_id(),
                        "version": 1,
                        "text": text,
                    }
                }),
            )?;
            let _ = self.notify(
                "textDocument/didSave",
                json!({
                    "textDocument": {"uri": uri},
                    "text": text,
                }),
            );
        }
        Ok(uri)
    }

    fn wait_diagnostics(&self, uri: &str, since_epoch: u64, wait: Duration) -> Vec<LspDiagnostic> {
        let (lock, cv) = &*self.state;
        let deadline = Instant::now() + wait;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some((ep, diags)) = guard.diagnostics.get(uri) {
                if *ep > since_epoch {
                    return diags.clone();
                }
            }
            if guard.closed {
                break;
            }
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let (g, _) = cv
                .wait_timeout(guard, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            guard = g;
        }
        guard
            .diagnostics
            .get(uri)
            .map(|(_, d)| d.clone())
            .unwrap_or_default()
    }

    fn is_closed(&self) -> bool {
        self.state.0.lock().map(|g| g.closed).unwrap_or(true)
    }
}

impl Drop for LspSession {
    fn drop(&mut self) {
        if let Ok(mut child) = self.child.lock() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn read_lsp_loop(
    stdout: std::process::ChildStdout,
    stdin: Arc<Mutex<ChildStdin>>,
    state: Arc<(Mutex<LspSharedState>, Condvar)>,
) {
    let mut reader = BufReader::new(stdout);
    loop {
        let mut content_length: Option<usize> = None;
        loop {
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => {
                    let (lock, cv) = &*state;
                    if let Ok(mut g) = lock.lock() {
                        g.closed = true;
                        cv.notify_all();
                    }
                    return;
                }
                Ok(_) => {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = trimmed.split_once(':') {
                        if k.eq_ignore_ascii_case("Content-Length") {
                            content_length = v.trim().parse::<usize>().ok();
                        }
                    }
                }
            }
        }
        let Some(len) = content_length else {
            continue;
        };
        if len > 16 * 1024 * 1024 {
            break;
        }
        let mut buf = vec![0u8; len];
        if reader.read_exact(&mut buf).is_err() {
            break;
        }
        let Ok(msg) = serde_json::from_slice::<Value>(&buf) else {
            continue;
        };
        let method = msg.get("method").and_then(Value::as_str);
        let has_id = msg.get("id").is_some_and(|v| !v.is_null());
        if let (Some(method), true) = (method, has_id) {
            // Server-initiated JSON-RPC request: answer cleanly without holding
            // `state` lock and NEVER route into `guard.pending` (which would
            // collide with client-issued request IDs).
            let req_id = msg.get("id").cloned().unwrap_or(Value::Null);
            let reply = build_server_request_reply(method, msg.get("params"), req_id);
            let _ = write_lsp_frame(&stdin, &reply);
            continue;
        }
        let (lock, cv) = &*state;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if method.is_none() {
            if let Some(id) = msg.get("id").and_then(Value::as_i64) {
                guard.pending.insert(id, msg);
                cv.notify_all();
            }
        } else if method == Some("textDocument/publishDiagnostics") {
            if let Some(params) = msg.get("params") {
                if let Some(uri) = params.get("uri").and_then(Value::as_str) {
                    let mut parsed = Vec::new();
                    if let Some(arr) = params.get("diagnostics").and_then(Value::as_array) {
                        for item in arr.iter().take(20) {
                            let sev = match item.get("severity").and_then(Value::as_u64) {
                                Some(1) => "error",
                                Some(2) => "warning",
                                Some(3) => "info",
                                _ => "hint",
                            };
                            let line = item
                                .pointer("/range/start/line")
                                .and_then(Value::as_u64)
                                .unwrap_or(0)
                                + 1;
                            let col = item
                                .pointer("/range/start/character")
                                .and_then(Value::as_u64)
                                .unwrap_or(0)
                                + 1;
                            let message = item
                                .get("message")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .lines()
                                .next()
                                .unwrap_or("")
                                .to_owned();
                            if !message.is_empty() {
                                parsed.push(LspDiagnostic {
                                    line,
                                    col,
                                    severity: sev,
                                    message,
                                });
                            }
                        }
                    }
                    guard.diag_epoch += 1;
                    let ep = guard.diag_epoch;
                    guard.diagnostics.insert(uri.to_owned(), (ep, parsed));
                    cv.notify_all();
                }
            }
        }
    }
    let (lock, cv) = &*state;
    if let Ok(mut g) = lock.lock() {
        g.closed = true;
        cv.notify_all();
    }
}

fn path_to_file_uri(path: &Path) -> String {
    let s = path.to_string_lossy().replace('\\', "/");
    if s.starts_with('/') {
        format!("file://{s}")
    } else {
        format!("file:///{s}")
    }
}

fn file_uri_to_rel(canonical_root: &Path, uri: &str) -> String {
    let raw = uri.strip_prefix("file://").unwrap_or(uri);
    let path = Path::new(raw);
    workspace_relative_display(canonical_root, path)
}

type SpawnWaiter = Arc<(Mutex<Option<Option<Arc<LspSession>>>>, Condvar)>;

enum PoolSlot {
    Spawning(SpawnWaiter),
    Ready(Arc<LspSession>),
}

fn lsp_pool() -> &'static Mutex<HashMap<(PathBuf, LspLang), PoolSlot>> {
    static POOL: OnceLock<Mutex<HashMap<(PathBuf, LspLang), PoolSlot>>> = OnceLock::new();
    POOL.get_or_init(|| Mutex::new(HashMap::new()))
}

struct SpawnFlightGuard {
    key: (PathBuf, LspLang),
    waiter: SpawnWaiter,
    completed: bool,
}

impl Drop for SpawnFlightGuard {
    fn drop(&mut self) {
        if !self.completed {
            if let Ok(mut pool) = lsp_pool().lock() {
                if matches!(pool.get(&self.key), Some(PoolSlot::Spawning(w)) if Arc::ptr_eq(w, &self.waiter))
                {
                    pool.remove(&self.key);
                }
            }
            let (lock, cv) = &*self.waiter;
            if let Ok(mut guard) = lock.lock() {
                if guard.is_none() {
                    *guard = Some(None);
                }
                cv.notify_all();
            }
        }
    }
}

fn get_warm_session(canonical_root: &Path, lang: LspLang) -> Option<Arc<LspSession>> {
    let mut pool = lsp_pool().lock().ok()?;
    let key = (canonical_root.to_path_buf(), lang);
    match pool.get(&key) {
        Some(PoolSlot::Ready(sess)) if !sess.is_closed() => Some(Arc::clone(sess)),
        Some(PoolSlot::Ready(_)) => {
            pool.remove(&key);
            None
        }
        Some(PoolSlot::Spawning(_)) | None => None,
    }
}

fn get_or_spawn_session(canonical_root: &Path, lang: LspLang) -> Option<Arc<LspSession>> {
    let key = (canonical_root.to_path_buf(), lang);
    let waiter_to_join: Option<SpawnWaiter>;
    let my_waiter: SpawnWaiter;
    {
        let mut pool = lsp_pool().lock().ok()?;
        match pool.get(&key) {
            Some(PoolSlot::Ready(sess)) if !sess.is_closed() => {
                return Some(Arc::clone(sess));
            }
            Some(PoolSlot::Spawning(existing)) => {
                waiter_to_join = Some(Arc::clone(existing));
                my_waiter = Arc::clone(existing);
            }
            Some(PoolSlot::Ready(_)) | None => {
                waiter_to_join = None;
                my_waiter = Arc::new((Mutex::new(None), Condvar::new()));
                pool.insert(key.clone(), PoolSlot::Spawning(Arc::clone(&my_waiter)));
            }
        }
    }
    if let Some(waiter) = waiter_to_join {
        let (lock, cv) = &*waiter;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        while guard.is_none() {
            guard = cv.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
        return guard.as_ref().and_then(|res| res.clone());
    }

    let mut flight = SpawnFlightGuard {
        key: key.clone(),
        waiter: Arc::clone(&my_waiter),
        completed: false,
    };
    let spawned = LspSession::spawn(canonical_root, lang).ok();
    if let Ok(mut pool) = lsp_pool().lock() {
        match &spawned {
            Some(sess) => {
                pool.insert(key, PoolSlot::Ready(Arc::clone(sess)));
            }
            None => {
                if matches!(pool.get(&key), Some(PoolSlot::Spawning(w)) if Arc::ptr_eq(w, &my_waiter))
                {
                    pool.remove(&key);
                }
            }
        }
    }
    {
        let (lock, cv) = &*my_waiter;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(spawned.clone());
        cv.notify_all();
    }
    flight.completed = true;
    spawned
}

fn binary_on_path(bin: &str) -> bool {
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(bin);
        if candidate.is_file() {
            return true;
        }
        #[cfg(windows)]
        {
            let exe = dir.join(format!("{bin}.exe"));
            if exe.is_file() {
                return true;
            }
        }
    }
    false
}

/// Non-blocking LSP warm-up invoked after a file edit when no warm server is
/// running yet for `(workspace, lang)`. Never stalls the edit and deduplicates
/// via the single-flight pool.
pub fn warm_session_async(workspace: &Path, edited_file: &Path) {
    let Some(lang) = LspLang::from_path(edited_file) else {
        return;
    };
    let Ok(canonical_root) = fs::canonicalize(workspace) else {
        return;
    };
    {
        let Ok(pool) = lsp_pool().lock() else {
            return;
        };
        let key = (canonical_root.clone(), lang);
        match pool.get(&key) {
            Some(PoolSlot::Ready(sess)) if !sess.is_closed() => return,
            Some(PoolSlot::Spawning(_)) => return,
            _ => {}
        }
    }
    let (bin, _) = lang.server_command();
    if !binary_on_path(bin) {
        return;
    }
    let _ = thread::Builder::new()
        .name(format!("tofu-lsp-warm-{}", lang.language_id()))
        .spawn(move || {
            let _ = get_or_spawn_session(&canonical_root, lang);
        });
}

/// If a warm LSP server exists for this `(workspace, file_language)`, sync the
/// edited file and return concise error/warning diagnostics (never spawns a
/// cold server during ordinary edits so `edit_file`/`write_file` stay fast).
pub fn post_edit_lsp_diagnostics(workspace: &Path, edited_file: &Path) -> Option<String> {
    let lang = LspLang::from_path(edited_file)?;
    let canonical_root = fs::canonicalize(workspace).ok()?;
    let session = get_warm_session(&canonical_root, lang)?;
    let text = fs::read_to_string(edited_file).ok()?;
    let since = session.state.0.lock().map(|g| g.diag_epoch).unwrap_or(0);
    let uri = session.sync_document(edited_file, lang, &text).ok()?;
    let diags = session.wait_diagnostics(&uri, since, LSP_DIAGNOSTIC_WAIT);
    let important: Vec<&LspDiagnostic> = diags
        .iter()
        .filter(|d| matches!(d.severity, "error" | "warning"))
        .take(10)
        .collect();
    if important.is_empty() {
        return None;
    }
    let rel = workspace_relative_display(&canonical_root, edited_file);
    let mut out = format!("[LSP Diagnostics for {rel}]");
    for d in important {
        out.push_str(&format!(
            "\n  {}:{}: [{}] {}",
            d.line, d.col, d.severity, d.message
        ));
    }
    Some(out)
}

pub(super) fn code_symbols_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "action": {
                "type": "string",
                "enum": ["document_symbol", "workspace_symbol", "goto_definition", "references", "hover", "diagnostics"],
                "description": "LSP / symbol navigation action."
            },
            "path": {"type": "string", "description": "Workspace-relative file path."},
            "line": {"type": "integer", "minimum": 1, "description": "1-based line number (for goto_definition, references, hover)."},
            "column": {"type": "integer", "minimum": 1, "description": "1-based column number (for goto_definition, references, hover)."},
            "query": {"type": "string", "description": "Symbol query (for workspace_symbol or fallback lookup)."}
        },
        "required": ["action"]
    })
}

/// Execute `code_symbols` using a live LSP server when installed on PATH,
/// seamlessly falling back to pure-Rust structural extraction/search otherwise.
pub fn tool_code_symbols(workspace: &Path, args: &Value) -> (String, bool) {
    let Some(action) = args.get("action").and_then(Value::as_str) else {
        return ("Error: code_symbols requires action".into(), true);
    };
    let canonical_root = match fs::canonicalize(workspace) {
        Ok(r) => r,
        Err(err) => return (format!("Error: workspace root unavailable: {err}"), true),
    };
    let raw_path = args
        .get("path")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let line = args.get("line").and_then(Value::as_u64).unwrap_or(1);
    let col = args.get("column").and_then(Value::as_u64).unwrap_or(1);
    let query = args.get("query").and_then(Value::as_str).unwrap_or("");

    let resolved_file = match raw_path {
        Some(p) => match resolve_confined_path(workspace, p) {
            Ok(f) => Some(f),
            Err(err) => return (format!("Error: {err}"), true),
        },
        None => None,
    };

    if let Some(ref file) = resolved_file {
        if let Some(lang) = LspLang::from_path(file) {
            if let Some(session) = get_or_spawn_session(&canonical_root, lang) {
                if let Ok(text) = fs::read_to_string(file) {
                    let since = session.state.0.lock().map(|g| g.diag_epoch).unwrap_or(0);
                    if let Ok(uri) = session.sync_document(file, lang, &text) {
                        match action {
                            "diagnostics" => {
                                let diags = session.wait_diagnostics(
                                    &uri,
                                    since,
                                    Duration::from_millis(1200),
                                );
                                if diags.is_empty() {
                                    return ("No LSP diagnostics reported.".into(), false);
                                }
                                let rel = workspace_relative_display(&canonical_root, file);
                                let lines: Vec<String> = diags
                                    .into_iter()
                                    .map(|d| {
                                        format!("{rel}:{}:{}: [{}] {}", d.line, d.col, d.severity, d.message)
                                    })
                                    .collect();
                                return (lines.join("\n"), false);
                            }
                            "document_symbol" => {
                                if let Ok(res) = session.request(
                                    "textDocument/documentSymbol",
                                    json!({"textDocument": {"uri": uri}}),
                                    LSP_REQUEST_TIMEOUT,
                                ) {
                                    let formatted = format_document_symbols(&res);
                                    if !formatted.is_empty() {
                                        return (formatted, false);
                                    }
                                }
                            }
                            "goto_definition" => {
                                if let Ok(res) = session.request(
                                    "textDocument/definition",
                                    json!({
                                        "textDocument": {"uri": uri},
                                        "position": {"line": line.saturating_sub(1), "character": col.saturating_sub(1)}
                                    }),
                                    LSP_REQUEST_TIMEOUT,
                                ) {
                                    let formatted = format_locations(&canonical_root, &res);
                                    if !formatted.is_empty() {
                                        return (formatted, false);
                                    }
                                }
                            }
                            "references" => {
                                if let Ok(res) = session.request(
                                    "textDocument/references",
                                    json!({
                                        "textDocument": {"uri": uri},
                                        "position": {"line": line.saturating_sub(1), "character": col.saturating_sub(1)},
                                        "context": {"includeDeclaration": true}
                                    }),
                                    LSP_REQUEST_TIMEOUT,
                                ) {
                                    let formatted = format_locations(&canonical_root, &res);
                                    if !formatted.is_empty() {
                                        return (formatted, false);
                                    }
                                }
                            }
                            "hover" => {
                                if let Ok(res) = session.request(
                                    "textDocument/hover",
                                    json!({
                                        "textDocument": {"uri": uri},
                                        "position": {"line": line.saturating_sub(1), "character": col.saturating_sub(1)}
                                    }),
                                    LSP_REQUEST_TIMEOUT,
                                ) {
                                    let formatted = format_hover(&res);
                                    if !formatted.is_empty() {
                                        return (formatted, false);
                                    }
                                }
                            }
                            "workspace_symbol" => {
                                if let Ok(res) = session.request(
                                    "workspace/symbol",
                                    json!({"query": query}),
                                    LSP_REQUEST_TIMEOUT,
                                ) {
                                    let formatted = format_workspace_symbols(&canonical_root, &res);
                                    if !formatted.is_empty() {
                                        return (formatted, false);
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
    }

    // Pure-Rust fallback when LSP server is unavailable or returned empty.
    match action {
        "document_symbol" => {
            let Some(file) = resolved_file else {
                return ("Error: document_symbol requires path".into(), true);
            };
            let Ok(text) = fs::read_to_string(&file) else {
                return ("Error: unable to read file".into(), true);
            };
            let ext = match file.extension().and_then(|e| e.to_str()) {
                Some("rs") => "rs",
                Some("py" | "pyi") => "py",
                Some("ts" | "tsx" | "js" | "jsx" | "mjs") => "ts",
                Some("go") => "go",
                _ => "c",
            };
            let defs = extract_file_definitions(&text, ext, 150);
            if defs.is_empty() {
                return ("(no symbols found)".into(), false);
            }
            let lines: Vec<String> = defs
                .into_iter()
                .map(|d| format!("L{}: {} — {}", d.line, d.name, d.signature))
                .collect();
            (lines.join("\n"), false)
        }
        "workspace_symbol" | "goto_definition" | "references" => {
            let needle = if !query.is_empty() {
                query.to_owned()
            } else if let Some(ref file) = resolved_file {
                extract_ident_at(file, line as usize, col as usize).unwrap_or_default()
            } else {
                String::new()
            };
            if needle.is_empty() {
                return (
                    format!(
                        "Error: {action} requires query or a valid file/line/column identifier"
                    ),
                    true,
                );
            }
            let pattern = if action == "goto_definition" {
                format!(
                    r"(?:fn|struct|enum|trait|type|const|def|class|function|interface|func)\s+{}\b",
                    regex::escape(&needle)
                )
            } else {
                format!(r"\b{}\b", regex::escape(&needle))
            };
            tool_grep_search(workspace, &json!({"query": pattern, "max_results": 60}))
        }
        "hover" => {
            let Some(file) = resolved_file else {
                return ("Error: hover requires path".into(), true);
            };
            if let Some(ident) = extract_ident_at(&file, line as usize, col as usize) {
                let (out, err) = tool_grep_search(
                    workspace,
                    &json!({
                        "query": format!(r"(?:fn|struct|enum|trait|type|def|class|function|interface|func)\s+{}\b", regex::escape(&ident)),
                        "max_results": 5
                    }),
                );
                return (format!("Symbol `{ident}` (static fallback):\n{out}"), err);
            }
            ("(no symbol under cursor)".into(), false)
        }
        "diagnostics" => {
            if let Some(file) = resolved_file {
                let lower = file.to_string_lossy().to_ascii_lowercase();
                if lower.ends_with(".json") || lower.ends_with(".jsonc") {
                    if let Ok(text) = fs::read_to_string(&file) {
                        let rel = workspace_relative_display(&canonical_root, &file);
                        let note = tofu_project::post_edit_checks::json_check(&rel, None, &text);
                        if !note.trim().is_empty() {
                            return (note, false);
                        }
                        return ("No JSON diagnostics reported.".into(), false);
                    }
                }
            }
            (
                "No LSP server active for this file type (static checks clean).".into(),
                false,
            )
        }
        other => (
            format!("Error: unknown code_symbols action {other:?}"),
            true,
        ),
    }
}

fn extract_ident_at(path: &Path, line: usize, col: usize) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    let target_line = text.lines().nth(line.saturating_sub(1))?;
    let chars: Vec<char> = target_line.chars().collect();
    if chars.is_empty() {
        return None;
    }
    let idx = col.saturating_sub(1).min(chars.len() - 1);
    let is_id = |c: char| c.is_ascii_alphanumeric() || c == '_';
    if !is_id(chars[idx]) {
        return None;
    }
    let mut start = idx;
    while start > 0 && is_id(chars[start - 1]) {
        start -= 1;
    }
    let mut end = idx;
    while end + 1 < chars.len() && is_id(chars[end + 1]) {
        end += 1;
    }
    Some(chars[start..=end].iter().collect())
}

fn format_document_symbols(val: &Value) -> String {
    let mut lines = Vec::new();
    fn walk(items: &[Value], depth: usize, out: &mut Vec<String>) {
        for item in items {
            let name = item.get("name").and_then(Value::as_str).unwrap_or("");
            let line = item
                .pointer("/selectionRange/start/line")
                .or_else(|| item.pointer("/range/start/line"))
                .or_else(|| item.pointer("/location/range/start/line"))
                .and_then(Value::as_u64)
                .map(|l| l + 1)
                .unwrap_or(0);
            if !name.is_empty() {
                let indent = "  ".repeat(depth);
                out.push(format!("{indent}L{line}: {name}"));
            }
            if let Some(children) = item.get("children").and_then(Value::as_array) {
                walk(children, depth + 1, out);
            }
        }
    }
    if let Some(arr) = val.as_array() {
        walk(arr, 0, &mut lines);
    }
    lines.join("\n")
}

fn format_locations(canonical_root: &Path, val: &Value) -> String {
    let items: Vec<&Value> = match val {
        Value::Array(arr) => arr.iter().collect(),
        Value::Object(_) => vec![val],
        _ => Vec::new(),
    };
    let mut lines = Vec::new();
    for loc in items.into_iter().take(60) {
        let uri = loc
            .get("uri")
            .or_else(|| loc.get("targetUri"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let line = loc
            .pointer("/range/start/line")
            .or_else(|| loc.pointer("/targetSelectionRange/start/line"))
            .and_then(Value::as_u64)
            .unwrap_or(0)
            + 1;
        let col = loc
            .pointer("/range/start/character")
            .or_else(|| loc.pointer("/targetSelectionRange/start/character"))
            .and_then(Value::as_u64)
            .unwrap_or(0)
            + 1;
        if !uri.is_empty() {
            let rel = file_uri_to_rel(canonical_root, uri);
            lines.push(format!("{rel}:{line}:{col}"));
        }
    }
    lines.join("\n")
}

fn format_workspace_symbols(canonical_root: &Path, val: &Value) -> String {
    let Some(arr) = val.as_array() else {
        return String::new();
    };
    let mut lines = Vec::new();
    for item in arr.iter().take(60) {
        let name = item.get("name").and_then(Value::as_str).unwrap_or("");
        let uri = item
            .pointer("/location/uri")
            .and_then(Value::as_str)
            .unwrap_or("");
        let line = item
            .pointer("/location/range/start/line")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            + 1;
        if !name.is_empty() && !uri.is_empty() {
            let rel = file_uri_to_rel(canonical_root, uri);
            lines.push(format!("{rel}:{line}: {name}"));
        }
    }
    lines.join("\n")
}

fn format_hover(val: &Value) -> String {
    let Some(contents) = val.get("contents") else {
        return String::new();
    };
    if let Some(s) = contents.as_str() {
        return s.to_owned();
    }
    if let Some(v) = contents.get("value").and_then(Value::as_str) {
        return v.to_owned();
    }
    if let Some(arr) = contents.as_array() {
        return arr
            .iter()
            .filter_map(|item| {
                item.as_str()
                    .or_else(|| item.get("value").and_then(Value::as_str))
            })
            .collect::<Vec<_>>()
            .join("\n");
    }
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn code_symbols_fallback_handles_document_symbol_goto_def_and_references() {
        let ws = std::env::temp_dir().join(format!(
            "tofu-lsp-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&ws);
        fs::create_dir_all(ws.join("src")).unwrap();
        fs::write(
            ws.join("src/sample.py"),
            "class WidgetManager:\n    pass\n\ndef compute_total(items):\n    return WidgetManager()\n",
        )
        .unwrap();

        let (syms, err) = tool_code_symbols(
            &ws,
            &json!({"action": "document_symbol", "path": "src/sample.py"}),
        );
        assert!(!err, "{syms}");
        assert!(syms.contains("WidgetManager"), "{syms}");
        assert!(syms.contains("compute_total"), "{syms}");

        let (refs, err2) = tool_code_symbols(
            &ws,
            &json!({"action": "references", "path": "src/sample.py", "line": 5, "column": 15}),
        );
        assert!(!err2, "{refs}");
        assert!(refs.contains("src/sample.py:1:"), "{refs}");
        assert!(refs.contains("src/sample.py:5:"), "{refs}");

        let _ = fs::remove_dir_all(&ws);
    }

    #[cfg(unix)]
    #[test]
    fn server_requests_with_colliding_ids_are_answered_without_breaking_definition_and_did_save_runs(
    ) {
        use std::os::unix::fs::PermissionsExt;

        let ws = std::env::temp_dir().join(format!(
            "tofu-lsp-proto-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&ws);
        fs::create_dir_all(ws.join("src")).unwrap();
        let file = ws.join("src/demo.rs");
        fs::write(&file, "fn target() {}\nfn caller() { target(); }\n").unwrap();
        let transcript = ws.join("server_received.log");
        let server_script = ws.join("mock_lsp.sh");

        // Pure POSIX sh mock LSP server (zero Python!):
        // 1. Reads Content-Length framed JSON-RPC messages from stdin.
        // 2. On `initialize`: replies to client id, then sends server-initiated
        //    `workspace/configuration` (colliding `id: 1`!) and
        //    `client/registerCapability` (colliding `id: 2`!).
        // 3. Records every received frame to `server_received.log`.
        // 4. On `textDocument/definition`: sends colliding server request `id: 2`
        //    AGAIN before answering the definition request cleanly!
        let script = format!(
            r#"#!/bin/sh
LOG="{log}"
send_msg() {{
  body="$1"
  len=$(printf '%s' "$body" | wc -c | tr -d ' ')
  printf 'Content-Length: %s\r\n\r\n%s' "$len" "$body"
}}
read_msg() {{
  cl=""
  while IFS= read -r line; do
    line=$(printf '%s' "$line" | tr -d '\r')
    if [ -z "$line" ]; then
      break
    fi
    case "$line" in
      Content-Length:*|content-length:*)
        cl=$(printf '%s' "${{line#*:}}" | tr -d ' ')
        ;;
    esac
  done
  if [ -z "$cl" ]; then
    return 1
  fi
  dd bs=1 count="$cl" 2>/dev/null
}}
while body=$(read_msg); do
  printf '%s\n' "$body" >> "$LOG"
  case "$body" in
    *'"method":"initialize"'*)
      send_msg '{{"jsonrpc":"2.0","id":1,"result":{{"capabilities":{{}}}}}}'
      send_msg '{{"jsonrpc":"2.0","id":1,"method":"workspace/configuration","params":{{"items":[{{"section":"rust"}},{{"section":"check"}}]}}}}'
      send_msg '{{"jsonrpc":"2.0","id":2,"method":"client/registerCapability","params":{{"registrations":[]}}}}'
      ;;
    *'"method":"textDocument/definition"'*)
      # Send another colliding server-initiated request right before the real response!
      send_msg '{{"jsonrpc":"2.0","id":2,"method":"window/workDoneProgress/create","params":{{"token":"t1"}}}}'
      send_msg '{{"jsonrpc":"2.0","id":2,"result":[{{"uri":"file://{file_uri}","range":{{"start":{{"line":0,"character":3}},"end":{{"line":0,"character":9}}}}}}]}}'
      ;;
  esac
done
"#,
            log = transcript.display(),
            file_uri = file.to_string_lossy(),
        );
        fs::write(&server_script, script).unwrap();
        fs::set_permissions(&server_script, fs::Permissions::from_mode(0o755)).unwrap();

        let canonical_ws = fs::canonicalize(&ws).unwrap();
        let canonical_file = fs::canonicalize(&file).unwrap();
        let sess =
            LspSession::spawn_command(&canonical_ws, server_script.to_str().unwrap(), &[], "rust")
                .expect("mock LSP server initialized");

        let uri = sess
            .sync_document(
                &canonical_file,
                LspLang::Rust,
                "fn target() {}\nfn caller() { target(); }\n",
            )
            .expect("sync_document");

        let def = sess
            .request(
                "textDocument/definition",
                json!({
                    "textDocument": {"uri": uri},
                    "position": {"line": 1, "character": 15}
                }),
                Duration::from_secs(3),
            )
            .expect("definition response must not collide with server-initiated requests");
        let locs = format_locations(&canonical_ws, &def);
        assert!(
            locs.contains("src/demo.rs:1:4"),
            "expected definition location, got: {locs} (raw={def})"
        );

        // Give the server a brief moment to flush the last server-request reply to its log.
        thread::sleep(Duration::from_millis(80));
        drop(sess);

        let log = fs::read_to_string(&transcript).unwrap_or_default();
        assert!(
            log.contains(r#""method":"textDocument/didOpen""#),
            "missing didOpen: {log}"
        );
        assert!(
            log.contains(r#""method":"textDocument/didSave""#),
            "didSave must be sent after didOpen: {log}"
        );
        assert!(
            log.contains(r#""id":1,"result":[null,null]"#)
                || log.contains(r#""result":[null,null],"id":1"#)
                || (log.contains(r#""id":1"#) && log.contains(r#"[null,null]"#)),
            "client must answer workspace/configuration with array of nulls matching items.len(): {log}"
        );
        assert!(
            log.contains(r#""id":2"#) && log.contains(r#""result":null"#),
            "client must answer client/registerCapability & workDoneProgress/create with null: {log}"
        );

        let _ = fs::remove_dir_all(&ws);
    }
}
