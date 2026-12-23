//! Pure-Rust lazy JSON-RPC 2.0 LSP 3.17 client & `code_symbols` tool.
//!
//! Discovers language servers from repo-local toolchains (`node_modules/.bin`,
//! `.venv/bin`, `venv/bin`, `.cargo/bin`), `tofu.toolchains.json` bin paths,
//! and system `PATH` (`rust-analyzer`, `typescript-language-server`, `vtsls`,
//! `basedpyright-langserver`, `pyright-langserver`, `ruff server`, `gopls`,
//! `clangd`, `zls`, `jdtls`).
//!
//! Tracks `$/progress` workDone readiness, executes deterministic LSP 3.17
//! `textDocument/diagnostic` pull (with `relatedDocuments` & `workspace/diagnostic`
//! support), surfaces workspace-wide newly-introduced cross-file diagnostics
//! deltas on edits, runs pure-Rust TOML/YAML/JSON + `CcdbCache` C/C++ + fast
//! cold compiler/syntax fallbacks when no warm LSP confirmed clean, reaps idle
//! and deleted-worktree LSP sessions under `ResourceClass::Retention` hygiene,
//! and falls back seamlessly to pure-Rust AST intelligence (`ast_parser.rs` +
//! `repo_map.rs`).

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use super::ast_parser::{
    check_syntax_for_path, extract_doc_comment, parse_file, Language, SymbolNode,
};
use super::command::{
    default_toolchain_tmp_roots, execute_native_program_with_env, COMMAND_POLL_MS, REAP_GRACE_MS,
};
use super::command_background::{
    read_pipe_bounded_and_drain, wait_child_for_reap_grace, JoinableTask, PIPE_CAPTURE_MAX_BYTES,
};
use super::fs_ops::{
    atomic_write_file, looks_binary, resolve_confined_path, workspace_relative_display,
    FileEditMutex,
};
use super::repo_map::{index_workspace_ast, IndexedSourceFile};
use crate::engine::cancel::CancelToken;
use tofu_core_utils::network_auth::sync_http::{
    merge_content_length_header, read_http_line_bounded, MAX_HEADER_BYTES,
};

/// Protocol liveness deadline for JSON-RPC requests and push-only diagnostic updates.
const LSP_REQUEST_TIMEOUT: Duration = Duration::from_millis(2500);
/// `ResourceClass::Retention` idle sweep period aligned with `TOFU_EXECUTOR_IDLE_SECONDS`
/// (`contracts/resource_policy_v1.json`). Evict-only hygiene; never caps active work.
const DEFAULT_LSP_IDLE_RETENTION: Duration = Duration::from_secs(600);
const RETENTION_SWEEP_INTERVAL: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum LspLang {
    Rust,
    TypeScript,
    Python,
    Go,
    Cpp,
    Zig,
    Java,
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
            Some("ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" | "mts" | "cts") => {
                Some(Self::TypeScript)
            }
            Some("py" | "pyi") => Some(Self::Python),
            Some("go") => Some(Self::Go),
            Some("c" | "cc" | "cpp" | "cxx" | "c++" | "h" | "hh" | "hpp" | "hxx" | "h++") => {
                Some(Self::Cpp)
            }
            Some("zig" | "zon") => Some(Self::Zig),
            Some("java") => Some(Self::Java),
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
            Self::Zig => "zig",
            Self::Java => "java",
        }
    }

    fn server_candidates(self) -> &'static [(&'static str, &'static [&'static str])] {
        match self {
            Self::Rust => &[("rust-analyzer", &[])],
            Self::TypeScript => &[
                ("typescript-language-server", &["--stdio"]),
                ("vtsls", &["--stdio"]),
            ],
            Self::Python => &[
                ("basedpyright-langserver", &["--stdio"]),
                ("pyright-langserver", &["--stdio"]),
                ("ruff", &["server"]),
            ],
            Self::Go => &[("gopls", &[])],
            Self::Cpp => &[("clangd", &[])],
            Self::Zig => &[("zls", &[])],
            Self::Java => &[("jdtls", &[])],
        }
    }
}

#[derive(Debug, Clone)]
pub struct LspDiagnostic {
    pub line: u64,
    pub col: u64,
    pub severity: &'static str,
    pub message: String,
    pub raw: Value,
}

#[derive(Debug, Clone, Default)]
struct LspCapabilities {
    document_symbol: bool,
    definition: bool,
    references: bool,
    workspace_symbol: bool,
    hover: bool,
    rename: bool,
    prepare_rename: bool,
    code_action: bool,
    code_action_resolve: bool,
    call_hierarchy: bool,
    diagnostic_provider: bool,
    inter_file_dependencies: bool,
    workspace_diagnostics: bool,
    diagnostic_identifier: Option<String>,
}

fn provider_enabled(val: &Value) -> bool {
    match val {
        Value::Bool(b) => *b,
        Value::Object(_) => true,
        _ => false,
    }
}

impl LspCapabilities {
    fn update_from_server_capabilities(&mut self, caps: &Value) {
        if let Some(v) = caps.get("documentSymbolProvider") {
            self.document_symbol = provider_enabled(v);
        }
        if let Some(v) = caps.get("definitionProvider") {
            self.definition = provider_enabled(v);
        }
        if let Some(v) = caps.get("referencesProvider") {
            self.references = provider_enabled(v);
        }
        if let Some(v) = caps.get("workspaceSymbolProvider") {
            self.workspace_symbol = provider_enabled(v);
        }
        if let Some(v) = caps.get("hoverProvider") {
            self.hover = provider_enabled(v);
        }
        if let Some(v) = caps.get("renameProvider") {
            self.rename = provider_enabled(v);
            self.prepare_rename = v
                .get("prepareProvider")
                .and_then(Value::as_bool)
                .unwrap_or(false);
        }
        if let Some(v) = caps.get("codeActionProvider") {
            self.code_action = provider_enabled(v);
            self.code_action_resolve = v
                .get("resolveProvider")
                .and_then(Value::as_bool)
                .unwrap_or(false);
        }
        if let Some(v) = caps.get("callHierarchyProvider") {
            self.call_hierarchy = provider_enabled(v);
        }
        if let Some(v) = caps.get("diagnosticProvider") {
            self.update_from_diagnostic_provider(v);
        }
    }

    fn apply_dynamic_registration(&mut self, method: &str, opts: Option<&Value>) {
        match method {
            "textDocument/documentSymbol" => self.document_symbol = true,
            "textDocument/definition" => self.definition = true,
            "textDocument/references" => self.references = true,
            "workspace/symbol" => self.workspace_symbol = true,
            "textDocument/hover" => self.hover = true,
            "textDocument/rename" => {
                self.rename = true;
                if let Some(o) = opts {
                    self.prepare_rename = o
                        .get("prepareProvider")
                        .and_then(Value::as_bool)
                        .unwrap_or(self.prepare_rename);
                }
            }
            "textDocument/codeAction" => {
                self.code_action = true;
                if let Some(o) = opts {
                    self.code_action_resolve = o
                        .get("resolveProvider")
                        .and_then(Value::as_bool)
                        .unwrap_or(self.code_action_resolve);
                }
            }
            "textDocument/prepareCallHierarchy" => self.call_hierarchy = true,
            "textDocument/diagnostic" => {
                if let Some(o) = opts {
                    self.update_from_diagnostic_provider(o);
                } else {
                    self.diagnostic_provider = true;
                }
            }
            _ => {}
        }
    }

    fn apply_dynamic_unregistration(&mut self, method: &str) {
        match method {
            "textDocument/documentSymbol" => self.document_symbol = false,
            "textDocument/definition" => self.definition = false,
            "textDocument/references" => self.references = false,
            "workspace/symbol" => self.workspace_symbol = false,
            "textDocument/hover" => self.hover = false,
            "textDocument/rename" => {
                self.rename = false;
                self.prepare_rename = false;
            }
            "textDocument/codeAction" => {
                self.code_action = false;
                self.code_action_resolve = false;
            }
            "textDocument/prepareCallHierarchy" => self.call_hierarchy = false,
            "textDocument/diagnostic" => {
                self.diagnostic_provider = false;
                self.workspace_diagnostics = false;
                self.inter_file_dependencies = false;
                self.diagnostic_identifier = None;
            }
            _ => {}
        }
    }

    fn update_from_diagnostic_provider(&mut self, val: &Value) {
        match val {
            Value::Bool(enabled) => {
                self.diagnostic_provider = *enabled;
                if !enabled {
                    self.inter_file_dependencies = false;
                    self.workspace_diagnostics = false;
                    self.diagnostic_identifier = None;
                }
            }
            Value::Object(obj) => {
                self.diagnostic_provider = true;
                self.inter_file_dependencies = obj
                    .get("interFileDependencies")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                self.workspace_diagnostics = obj
                    .get("workspaceDiagnostics")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                self.diagnostic_identifier = obj
                    .get("identifier")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
            }
            _ => {}
        }
    }
}

struct LspSharedState {
    pending: HashMap<i64, Value>,
    diagnostics: HashMap<String, (u64, Vec<LspDiagnostic>)>,
    diag_result_ids: HashMap<String, String>,
    diag_epoch: u64,
    active_progress_tokens: HashSet<String>,
    server_quiescent: Option<bool>,
    capabilities: LspCapabilities,
    closed: bool,
}

impl LspSharedState {
    fn is_indexing(&self) -> bool {
        !self.active_progress_tokens.is_empty() || self.server_quiescent == Some(false)
    }
}

enum LspRpcError {
    ServerError {
        code: i64,
        message: String,
        raw: Value,
    },
    TimedOut(String),
    Closed,
    Transport(String),
}

impl LspRpcError {
    fn to_string_message(&self, method: &str) -> String {
        match self {
            Self::ServerError { raw, .. } => format!("LSP {method} error: {raw}"),
            Self::TimedOut(msg) => msg.clone(),
            Self::Closed => "LSP server exited".to_owned(),
            Self::Transport(msg) => msg.clone(),
        }
    }
}

enum PullDiagOutcome {
    Pulled,
    Unsupported,
    Indexing,
    TimedOut,
    Closed,
}

struct LspSession {
    stdin: Arc<Mutex<ChildStdin>>,
    child: Mutex<Child>,
    next_id: AtomicI64,
    doc_versions: Mutex<HashMap<String, i64>>,
    state: Arc<(Mutex<LspSharedState>, Condvar)>,
    initialized: Mutex<bool>,
    last_active: Mutex<Instant>,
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
        let tmp_roots = default_toolchain_tmp_roots(&BTreeMap::new());
        let (bin, args, env_updates) = discover_lsp_server_for_lang(workspace, lang, &tmp_roots)
            .ok_or_else(|| format!("no LSP server binary installed for {}", lang.language_id()))?;
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let bin_str = bin.to_string_lossy();
        Self::spawn_command_with_env(
            workspace,
            &bin_str,
            &arg_refs,
            lang.language_id(),
            &env_updates,
        )
    }

    fn spawn_command(
        workspace: &Path,
        bin: &str,
        args: &[&str],
        lang_id: &str,
    ) -> Result<Arc<Self>, String> {
        Self::spawn_command_with_env(workspace, bin, args, lang_id, &BTreeMap::new())
    }

    fn spawn_command_with_env(
        workspace: &Path,
        bin: &str,
        args: &[&str],
        lang_id: &str,
        extra_env: &BTreeMap<String, String>,
    ) -> Result<Arc<Self>, String> {
        let mut cmd = Command::new(bin);
        cmd.args(args)
            .current_dir(workspace)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let mut child = cmd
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
                diag_result_ids: HashMap::new(),
                diag_epoch: 0,
                active_progress_tokens: HashSet::new(),
                server_quiescent: None,
                capabilities: LspCapabilities::default(),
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
            last_active: Mutex::new(Instant::now()),
        });
        session.initialize(workspace)?;
        Ok(session)
    }

    fn touch(&self) {
        let mut last = self.last_active.lock().unwrap_or_else(|e| e.into_inner());
        *last = Instant::now();
    }

    fn idle_duration(&self) -> Duration {
        self.last_active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .elapsed()
    }

    fn is_indexing(&self) -> bool {
        self.state
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_indexing()
    }

    fn capabilities(&self) -> LspCapabilities {
        self.state
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .capabilities
            .clone()
    }

    fn supports_pull_diagnostics(&self) -> bool {
        self.capabilities().diagnostic_provider
    }

    fn send_json(&self, msg: &Value) -> Result<(), String> {
        self.touch();
        write_lsp_frame(&self.stdin, msg)
    }

    fn request_raw(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, LspRpcError> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        self.send_json(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))
        .map_err(LspRpcError::Transport)?;
        let (lock, cv) = &*self.state;
        let deadline = Instant::now() + timeout;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(resp) = guard.pending.remove(&id) {
                if let Some(err) = resp.get("error") {
                    let code = err.get("code").and_then(Value::as_i64).unwrap_or(0);
                    let message = err
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    return Err(LspRpcError::ServerError {
                        code,
                        message,
                        raw: err.clone(),
                    });
                }
                return Ok(resp.get("result").cloned().unwrap_or(Value::Null));
            }
            if guard.closed {
                return Err(LspRpcError::Closed);
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(LspRpcError::TimedOut(format!("LSP {method} timed out")));
            }
            let (g, _) = cv
                .wait_timeout(guard, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            guard = g;
        }
    }

    fn request(&self, method: &str, params: Value, timeout: Duration) -> Result<Value, String> {
        self.request_raw(method, params, timeout)
            .map_err(|err| err.to_string_message(method))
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
        let init_result = self.request(
            "initialize",
            json!({
                "processId": std::process::id(),
                "rootUri": root_uri,
                "capabilities": {
                    "window": {
                        "workDoneProgress": true
                    },
                    "workspace": {
                        "workspaceEdit": {
                            "documentChanges": true,
                            "resourceOperations": ["create", "rename", "delete"]
                        },
                        "diagnostics": {
                            "refreshSupport": true
                        }
                    },
                    "textDocument": {
                        "publishDiagnostics": {},
                        "diagnostic": {
                            "dynamicRegistration": false,
                            "relatedDocumentSupport": true
                        },
                        "documentSymbol": {"hierarchicalDocumentSymbolSupport": true},
                        "hover": {"contentFormat": ["plaintext", "markdown"]},
                        "rename": {"prepareSupport": true},
                        "codeAction": {
                            "codeActionLiteralSupport": {
                                "codeActionKind": {
                                    "valueSet": [
                                        "quickfix",
                                        "refactor",
                                        "refactor.extract",
                                        "refactor.inline",
                                        "refactor.rewrite",
                                        "source",
                                        "source.organizeImports"
                                    ]
                                }
                            },
                            "resolveSupport": {"properties": ["edit"]}
                        },
                        "callHierarchy": {"dynamicRegistration": false}
                    }
                }
            }),
            LSP_REQUEST_TIMEOUT,
        )?;
        if let Some(caps) = init_result.get("capabilities") {
            let mut guard = self.state.0.lock().unwrap_or_else(|e| e.into_inner());
            guard.capabilities.update_from_server_capabilities(caps);
        }
        self.notify("initialized", json!({}))?;
        let mut init = self.initialized.lock().unwrap_or_else(|e| e.into_inner());
        *init = true;
        Ok(())
    }

    fn sync_document(&self, path: &Path, lang: LspLang, text: &str) -> Result<String, String> {
        self.touch();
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

    /// Deterministic LSP 3.17 `textDocument/diagnostic` pull (with `relatedDocuments`
    /// and optional `workspace/diagnostic` ingestion into `state.diagnostics`).
    fn pull_document_diagnostics(&self, uri: &str, pull_workspace: bool) -> PullDiagOutcome {
        let (supports_pull, identifier, workspace_diags, prev_result_id, indexing, closed) = {
            let guard = self.state.0.lock().unwrap_or_else(|e| e.into_inner());
            (
                guard.capabilities.diagnostic_provider,
                guard.capabilities.diagnostic_identifier.clone(),
                guard.capabilities.workspace_diagnostics,
                guard.diag_result_ids.get(uri).cloned(),
                guard.is_indexing(),
                guard.closed,
            )
        };
        if closed {
            return PullDiagOutcome::Closed;
        }
        if indexing {
            return PullDiagOutcome::Indexing;
        }
        if !supports_pull {
            return PullDiagOutcome::Unsupported;
        }

        let mut params = Map::new();
        params.insert("textDocument".to_owned(), json!({"uri": uri}));
        if let Some(ref ident) = identifier {
            params.insert("identifier".to_owned(), Value::String(ident.clone()));
        }
        if let Some(prev) = prev_result_id {
            params.insert("previousResultId".to_owned(), Value::String(prev));
        }

        match self.request_raw(
            "textDocument/diagnostic",
            Value::Object(params),
            LSP_REQUEST_TIMEOUT,
        ) {
            Ok(result) => {
                let (lock, cv) = &*self.state;
                let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                ingest_document_diagnostic_report(&mut guard, uri, &result);
                if let Some(related) = result.get("relatedDocuments").and_then(Value::as_object) {
                    for (other_uri, report) in related {
                        ingest_document_diagnostic_report(&mut guard, other_uri, report);
                    }
                }
                cv.notify_all();
                drop(guard);

                if pull_workspace && workspace_diags && !self.is_indexing() {
                    let prev_ids: Vec<Value> = {
                        let guard = self.state.0.lock().unwrap_or_else(|e| e.into_inner());
                        guard
                            .diag_result_ids
                            .iter()
                            .map(|(u, v)| json!({"uri": u, "value": v}))
                            .collect()
                    };
                    let mut ws_params = Map::new();
                    ws_params.insert("previousResultIds".to_owned(), Value::Array(prev_ids));
                    if let Some(ref ident) = identifier {
                        ws_params.insert("identifier".to_owned(), Value::String(ident.clone()));
                    }
                    if let Ok(ws_res) = self.request_raw(
                        "workspace/diagnostic",
                        Value::Object(ws_params),
                        LSP_REQUEST_TIMEOUT,
                    ) {
                        if let Some(items) = ws_res.get("items").and_then(Value::as_array) {
                            let (lock, cv) = &*self.state;
                            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                            for item in items {
                                if let Some(item_uri) = item.get("uri").and_then(Value::as_str) {
                                    ingest_document_diagnostic_report(&mut guard, item_uri, item);
                                }
                            }
                            cv.notify_all();
                        }
                    }
                }

                PullDiagOutcome::Pulled
            }
            Err(LspRpcError::ServerError { code, message, .. }) => {
                if code == -32601 || is_lsp_method_unsupported(&message) {
                    let mut guard = self.state.0.lock().unwrap_or_else(|e| e.into_inner());
                    guard.capabilities.diagnostic_provider = false;
                    return PullDiagOutcome::Unsupported;
                }
                if code == -32802 || code == -32801 || self.is_indexing() {
                    return PullDiagOutcome::Indexing;
                }
                PullDiagOutcome::TimedOut
            }
            Err(LspRpcError::TimedOut(_)) => {
                if self.is_indexing() {
                    PullDiagOutcome::Indexing
                } else {
                    PullDiagOutcome::TimedOut
                }
            }
            Err(LspRpcError::Closed | LspRpcError::Transport(_)) => PullDiagOutcome::Closed,
        }
    }

    /// Wait on `Condvar` for a push-only server to publish fresh diagnostics for `uri`,
    /// returning immediately when fresh diagnostics arrive, indexing begins, or the server closes.
    fn wait_push_diagnostics(
        &self,
        uri: &str,
        since_epoch: u64,
        wait: Duration,
    ) -> PushWaitOutcome {
        let (lock, cv) = &*self.state;
        let deadline = Instant::now() + wait;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if guard.closed {
                return PushWaitOutcome::Closed;
            }
            if guard.is_indexing() {
                return PushWaitOutcome::Indexing;
            }
            if let Some((ep, _)) = guard.diagnostics.get(uri) {
                if *ep > since_epoch {
                    return PushWaitOutcome::Updated;
                }
            }
            let now = Instant::now();
            if now >= deadline {
                return PushWaitOutcome::TimedOut;
            }
            let (g, _) = cv
                .wait_timeout(guard, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            guard = g;
        }
    }

    fn cached_diagnostics_for_uri(&self, uri: &str) -> Vec<LspDiagnostic> {
        let guard = self.state.0.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .diagnostics
            .get(uri)
            .map(|(_, d)| d.clone())
            .unwrap_or_default()
    }

    fn cached_raw_diagnostics(&self, uri: &str, start_line_0: u64, end_line_0: u64) -> Vec<Value> {
        let (lock, _) = &*self.state;
        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let Some((_, diags)) = guard.diagnostics.get(uri) else {
            return Vec::new();
        };
        diags
            .iter()
            .filter(|d| {
                let dl = d.line.saturating_sub(1);
                dl >= start_line_0 && dl <= end_line_0
            })
            .map(|d| d.raw.clone())
            .collect()
    }

    fn is_closed(&self) -> bool {
        self.state.0.lock().map(|g| g.closed).unwrap_or(true)
    }
}

enum PushWaitOutcome {
    Updated,
    Indexing,
    TimedOut,
    Closed,
}

fn parse_lsp_diagnostics_array(arr: &[Value]) -> Vec<LspDiagnostic> {
    let mut parsed = Vec::new();
    for item in arr {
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
                raw: item.clone(),
            });
        }
    }
    parsed
}

fn ingest_document_diagnostic_report(guard: &mut LspSharedState, uri: &str, report: &Value) {
    if let Some(result_id) = report.get("resultId").and_then(Value::as_str) {
        if !result_id.is_empty() {
            guard
                .diag_result_ids
                .insert(uri.to_owned(), result_id.to_owned());
        }
    }
    let kind = report.get("kind").and_then(Value::as_str).unwrap_or("full");
    match kind {
        "unchanged" => {
            guard.diag_epoch = guard.diag_epoch.saturating_add(1);
            let ep = guard.diag_epoch;
            if let Some(entry) = guard.diagnostics.get_mut(uri) {
                entry.0 = ep;
            } else {
                guard.diagnostics.insert(uri.to_owned(), (ep, Vec::new()));
            }
        }
        _ => {
            let parsed = report
                .get("items")
                .and_then(Value::as_array)
                .map(|arr| parse_lsp_diagnostics_array(arr))
                .unwrap_or_default();
            guard.diag_epoch = guard.diag_epoch.saturating_add(1);
            let ep = guard.diag_epoch;
            guard.diagnostics.insert(uri.to_owned(), (ep, parsed));
        }
    }
}

fn progress_token_key(val: &Value) -> Option<String> {
    match val {
        Value::String(s) if !s.is_empty() => Some(format!("s:{s}")),
        Value::Number(n) => Some(format!("n:{n}")),
        _ => None,
    }
}

impl Drop for LspSession {
    fn drop(&mut self) {
        let mut child = self.child.lock().unwrap_or_else(|e| e.into_inner());
        let _ = child.kill();
        let _ = wait_child_for_reap_grace(&mut child, "lsp_session_drop");
    }
}

/// Maximum LSP JSON-RPC frame body size (64 MiB), matching the existing reader ceiling.
const MAX_LSP_FRAME_BODY_BYTES: usize = 64 * 1024 * 1024;

fn read_lsp_frame<R: BufRead>(reader: &mut R) -> io::Result<Option<Vec<u8>>> {
    let mut remaining = MAX_HEADER_BYTES;
    let raw_len = loop {
        let mut content_length: Option<u64> = None;
        loop {
            let mut line = String::new();
            let n = read_http_line_bounded(reader, &mut line, remaining)?;
            if n == 0 {
                return Ok(None);
            }
            remaining = remaining.checked_sub(n).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "LSP headers exceeded maximum length",
                )
            })?;
            let header = line.trim_end_matches(['\r', '\n']);
            if header.is_empty() {
                break;
            }
            if let Some((name, value)) = header.split_once(':') {
                if name.trim().eq_ignore_ascii_case("Content-Length") {
                    merge_content_length_header(&mut content_length, value.trim())?;
                }
            }
        }
        if let Some(len) = content_length {
            break len;
        }
    };
    let len = usize::try_from(raw_len).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "LSP Content-Length exceeds platform address space",
        )
    })?;
    if len > MAX_LSP_FRAME_BODY_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("LSP Content-Length {len} exceeds maximum {MAX_LSP_FRAME_BODY_BYTES}"),
        ));
    }
    let mut buf = Vec::new();
    reader.by_ref().take(raw_len).read_to_end(&mut buf)?;
    if buf.len() != len {
        return Ok(None);
    }
    Ok(Some(buf))
}

fn read_lsp_loop(
    stdout: std::process::ChildStdout,
    stdin: Arc<Mutex<ChildStdin>>,
    state: Arc<(Mutex<LspSharedState>, Condvar)>,
) {
    let mut reader = BufReader::new(stdout);
    while let Ok(Some(buf)) = read_lsp_frame(&mut reader) {
        let Ok(msg) = serde_json::from_slice::<Value>(&buf) else {
            continue;
        };
        let method = msg.get("method").and_then(Value::as_str);
        let has_id = msg.get("id").is_some_and(|v| !v.is_null());
        if let (Some(method), true) = (method, has_id) {
            if method == "client/registerCapability" {
                if let Some(regs) = msg
                    .pointer("/params/registrations")
                    .and_then(Value::as_array)
                {
                    let (lock, cv) = &*state;
                    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                    for reg in regs {
                        if let Some(reg_method) = reg.get("method").and_then(Value::as_str) {
                            guard
                                .capabilities
                                .apply_dynamic_registration(reg_method, reg.get("registerOptions"));
                        }
                    }
                    cv.notify_all();
                }
            } else if method == "client/unregisterCapability" {
                if let Some(unregs) = msg
                    .pointer("/params/unregisterations")
                    .and_then(Value::as_array)
                {
                    let (lock, cv) = &*state;
                    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                    for unreg in unregs {
                        if let Some(unreg_method) = unreg.get("method").and_then(Value::as_str) {
                            guard
                                .capabilities
                                .apply_dynamic_unregistration(unreg_method);
                        }
                    }
                    cv.notify_all();
                }
            } else if method == "workspace/diagnostic/refresh" {
                let (lock, _) = &*state;
                let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                guard.diag_result_ids.clear();
            }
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
                    let parsed = params
                        .get("diagnostics")
                        .and_then(Value::as_array)
                        .map(|arr| parse_lsp_diagnostics_array(arr))
                        .unwrap_or_default();
                    guard.diag_epoch = guard.diag_epoch.saturating_add(1);
                    let ep = guard.diag_epoch;
                    guard.diagnostics.insert(uri.to_owned(), (ep, parsed));
                    cv.notify_all();
                }
            }
        } else if method == Some("$/progress") {
            if let Some(params) = msg.get("params") {
                if let Some(tok) = params.get("token").and_then(progress_token_key) {
                    match params.pointer("/value/kind").and_then(Value::as_str) {
                        Some("begin" | "report") => {
                            guard.active_progress_tokens.insert(tok);
                            cv.notify_all();
                        }
                        Some("end") => {
                            guard.active_progress_tokens.remove(&tok);
                            cv.notify_all();
                        }
                        _ => {}
                    }
                }
            }
        } else if method == Some("experimental/serverStatus") {
            if let Some(quiescent) = msg.pointer("/params/quiescent").and_then(Value::as_bool) {
                guard.server_quiescent = Some(quiescent);
                cv.notify_all();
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

fn percent_decode_uri_path(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn file_uri_to_rel(canonical_root: &Path, uri: &str) -> String {
    let raw = uri.strip_prefix("file://").unwrap_or(uri);
    let decoded = percent_decode_uri_path(raw);
    let path = Path::new(&decoded);
    workspace_relative_display(canonical_root, path)
}

fn file_uri_to_confined_path(workspace: &Path, uri: &str) -> Result<PathBuf, String> {
    let Some(rest) = uri.strip_prefix("file://") else {
        return Err(format!(
            "unsupported non-file URI in WorkspaceEdit: {uri:?}"
        ));
    };
    let decoded = percent_decode_uri_path(rest);
    if decoded.is_empty() {
        return Err(format!("empty file URI in WorkspaceEdit: {uri:?}"));
    }
    let resolved = resolve_confined_path(workspace, &decoded)?;
    if resolved
        .components()
        .any(|c| matches!(c, Component::Normal(p) if p == ".git"))
    {
        return Err(format!(
            "refusing to modify .git path via WorkspaceEdit: {uri:?}"
        ));
    }
    Ok(resolved)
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

fn ensure_lsp_retention_sweeper() {
    static STARTED: OnceLock<()> = OnceLock::new();
    let _ = STARTED.get_or_init(|| {
        let _ = thread::Builder::new()
            .name("tofu-lsp-retention".to_owned())
            .spawn(|| loop {
                thread::sleep(RETENTION_SWEEP_INTERVAL);
                let _ = prune_lsp_sessions(Some(DEFAULT_LSP_IDLE_RETENTION));
            });
    });
}

/// `ResourceClass::Retention` hygiene sweep for pooled LSP sessions:
/// evicts and terminates (via `LspSession::drop`) any session whose:
/// 1. workspace/worktree root directory no longer exists on disk,
/// 2. child process has already exited (`is_closed()`), or
/// 3. idle duration meets or exceeds `idle_retention` (when supplied).
///
/// Evict-only hygiene: never caps or refuses active work (Principle 3).
pub fn prune_lsp_sessions(idle_retention: Option<Duration>) -> usize {
    let mut evicted: Vec<Arc<LspSession>> = Vec::new();
    let mut removed_slots = 0usize;
    {
        let mut pool = lsp_pool().lock().unwrap_or_else(|e| e.into_inner());
        let stale_keys: Vec<(PathBuf, LspLang)> = pool
            .iter()
            .filter_map(|(key, slot)| {
                let root_deleted = !key.0.is_dir();
                match slot {
                    PoolSlot::Ready(sess) => {
                        let idle_expired =
                            idle_retention.is_some_and(|max_idle| sess.idle_duration() >= max_idle);
                        (root_deleted || sess.is_closed() || idle_expired).then(|| key.clone())
                    }
                    PoolSlot::Spawning(_) => root_deleted.then(|| key.clone()),
                }
            })
            .collect();
        for key in stale_keys {
            if let Some(slot) = pool.remove(&key) {
                removed_slots += 1;
                if let PoolSlot::Ready(sess) = slot {
                    evicted.push(sess);
                }
            }
        }
    }
    if let Ok(mut counts) = warm_trigger_counts().lock() {
        counts.retain(|(root, _), _| root.is_dir());
    }
    // Drop evicted sessions strictly outside `lsp_pool()` lock so `child.kill()`/`wait()` never
    // blocks concurrent LSP lookups.
    drop(evicted);
    removed_slots
}

fn get_warm_session(canonical_root: &Path, lang: LspLang) -> Option<Arc<LspSession>> {
    let _ = prune_lsp_sessions(Some(DEFAULT_LSP_IDLE_RETENTION));
    let mut pool = lsp_pool().lock().ok()?;
    let key = (canonical_root.to_path_buf(), lang);
    match pool.get(&key) {
        Some(PoolSlot::Ready(sess)) if !sess.is_closed() => {
            sess.touch();
            Some(Arc::clone(sess))
        }
        Some(PoolSlot::Ready(_)) => {
            pool.remove(&key);
            None
        }
        Some(PoolSlot::Spawning(_)) | None => None,
    }
}

fn get_or_spawn_session(canonical_root: &Path, lang: LspLang) -> Option<Arc<LspSession>> {
    let _ = prune_lsp_sessions(Some(DEFAULT_LSP_IDLE_RETENTION));
    let key = (canonical_root.to_path_buf(), lang);
    let waiter_to_join: Option<SpawnWaiter>;
    let my_waiter: SpawnWaiter;
    {
        let mut pool = lsp_pool().lock().ok()?;
        match pool.get(&key) {
            Some(PoolSlot::Ready(sess)) if !sess.is_closed() => {
                sess.touch();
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
                ensure_lsp_retention_sweeper();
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

use tofu_bytes_util::is_executable_file;

fn find_binary_in_dirs(bin: &str, dirs: &[PathBuf]) -> Option<PathBuf> {
    if Path::new(bin).is_absolute() {
        let p = PathBuf::from(bin);
        return is_executable_file(&p).then_some(p);
    }
    for dir in dirs {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join(bin);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
        #[cfg(windows)]
        {
            for ext in ["exe", "cmd", "bat", "com"] {
                let with_ext = dir.join(format!("{bin}.{ext}"));
                if is_executable_file(&with_ext) {
                    return Some(with_ext);
                }
            }
        }
    }
    None
}

struct WorkspaceToolchainSearch {
    repo_local_dirs: Vec<PathBuf>,
    tc_prepend_dirs: Vec<PathBuf>,
    system_path_dirs: Vec<PathBuf>,
    tc_append_dirs: Vec<PathBuf>,
    env_updates: BTreeMap<String, String>,
}

impl WorkspaceToolchainSearch {
    fn collect(workspace: &Path, tmp_roots: &[String]) -> Self {
        let mut repo_local_dirs = vec![
            workspace.join("node_modules").join(".bin"),
            workspace.join(".venv").join("bin"),
            workspace.join("venv").join("bin"),
            workspace.join(".cargo").join("bin"),
        ];
        #[cfg(windows)]
        {
            repo_local_dirs.push(workspace.join(".venv").join("Scripts"));
            repo_local_dirs.push(workspace.join("venv").join("Scripts"));
        }
        repo_local_dirs.retain(|d| d.is_dir());

        let mut tc_prepend_dirs = Vec::new();
        let mut tc_append_dirs = Vec::new();
        let mut env_updates = BTreeMap::new();
        let root_str = workspace.to_string_lossy();
        if let Ok(Some(Value::Object(reg))) =
            tofu_project::toolchains_core::load_registry(Some(root_str.as_ref()), tmp_roots)
        {
            for (_name, spec) in reg {
                let loc = spec.get("location").and_then(Value::as_str).unwrap_or("");
                if loc.is_empty() || !Path::new(loc).is_dir() {
                    continue;
                }
                if let Some(arr) = spec.get("path").and_then(Value::as_array) {
                    for item in arr {
                        if let Some(rel) = item.as_str() {
                            let joined =
                                PathBuf::from(tofu_project::shlex_compat::posix_join(loc, rel));
                            if joined.is_dir() {
                                tc_prepend_dirs.push(joined);
                            }
                        }
                    }
                }
                if let Some(arr) = spec.get("path_append").and_then(Value::as_array) {
                    for item in arr {
                        if let Some(rel) = item.as_str() {
                            let joined =
                                PathBuf::from(tofu_project::shlex_compat::posix_join(loc, rel));
                            if joined.is_dir() {
                                tc_append_dirs.push(joined);
                            }
                        }
                    }
                }
                if let Some(env_obj) = spec.get("env").and_then(Value::as_object) {
                    for (k, v) in env_obj {
                        if let Some(vs) = v.as_str() {
                            env_updates.insert(k.clone(), vs.to_owned());
                        }
                    }
                }
            }
        }

        let system_path_dirs: Vec<PathBuf> = std::env::var_os("PATH")
            .map(|p| std::env::split_paths(&p).collect())
            .unwrap_or_default();

        // Build augmented PATH so spawned servers & compilers see repo-local + toolchain bins.
        let mut seen = HashSet::new();
        let mut combined_dirs = Vec::new();
        for dir in repo_local_dirs
            .iter()
            .chain(tc_prepend_dirs.iter())
            .chain(system_path_dirs.iter())
            .chain(tc_append_dirs.iter())
        {
            if seen.insert(dir.clone()) {
                combined_dirs.push(dir.clone());
            }
        }
        if let Ok(joined_path) = std::env::join_paths(&combined_dirs) {
            env_updates.insert(
                "PATH".to_owned(),
                joined_path.to_string_lossy().into_owned(),
            );
        }

        Self {
            repo_local_dirs,
            tc_prepend_dirs,
            system_path_dirs,
            tc_append_dirs,
            env_updates,
        }
    }

    fn find_binary(&self, bin: &str) -> Option<PathBuf> {
        find_binary_in_dirs(bin, &self.repo_local_dirs)
            .or_else(|| find_binary_in_dirs(bin, &self.tc_prepend_dirs))
            .or_else(|| find_binary_in_dirs(bin, &self.system_path_dirs))
            .or_else(|| find_binary_in_dirs(bin, &self.tc_append_dirs))
    }

    fn discover_for_lang(&self, lang: LspLang) -> Option<(PathBuf, Vec<String>)> {
        let candidates = lang.server_candidates();
        for tier in [
            &self.repo_local_dirs,
            &self.tc_prepend_dirs,
            &self.system_path_dirs,
            &self.tc_append_dirs,
        ] {
            for &(bin, args) in candidates {
                if let Some(found) = find_binary_in_dirs(bin, tier) {
                    return Some((found, args.iter().map(|s| (*s).to_owned()).collect()));
                }
            }
        }
        None
    }
}

fn discover_lsp_server_for_lang(
    workspace: &Path,
    lang: LspLang,
    tmp_roots: &[String],
) -> Option<(PathBuf, Vec<String>, BTreeMap<String, String>)> {
    let tc = WorkspaceToolchainSearch::collect(workspace, tmp_roots);
    let (bin, args) = tc.discover_for_lang(lang)?;
    Some((bin, args, tc.env_updates))
}

/// Discover the preferred LSP server binary and arguments for `(workspace, file)`,
/// checking repo-local toolchains (`node_modules/.bin`, `.venv/bin`, `venv/bin`,
/// `.cargo/bin`), `tofu.toolchains.json` bin paths, and system `PATH`.
pub fn discover_lsp_server(workspace: &Path, file: &Path) -> Option<(PathBuf, Vec<String>)> {
    let tmp_roots = default_toolchain_tmp_roots(&BTreeMap::new());
    discover_lsp_server_with_tmp_roots(workspace, file, &tmp_roots)
}

/// Same as [`discover_lsp_server`] with explicit disallowed temporary root prefixes
/// for `tofu.toolchains.json` validation (used by deterministic tests).
pub fn discover_lsp_server_with_tmp_roots(
    workspace: &Path,
    file: &Path,
    tmp_roots: &[String],
) -> Option<(PathBuf, Vec<String>)> {
    let lang = LspLang::from_path(file)?;
    let root = fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    let (bin, args, _) = discover_lsp_server_for_lang(&root, lang, tmp_roots)?;
    Some((bin, args))
}

fn warm_trigger_counts() -> &'static Mutex<HashMap<(PathBuf, LspLang), u64>> {
    static COUNTS: OnceLock<Mutex<HashMap<(PathBuf, LspLang), u64>>> = OnceLock::new();
    COUNTS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Number of times `warm_session_async` has been triggered for `(workspace, file_lang)`.
pub fn warm_trigger_count(workspace: &Path, file: &Path) -> u64 {
    let Some(lang) = LspLang::from_path(file) else {
        return 0;
    };
    let Ok(canonical_root) = fs::canonicalize(workspace) else {
        return 0;
    };
    warm_trigger_counts()
        .lock()
        .ok()
        .and_then(|map| map.get(&(canonical_root, lang)).copied())
        .unwrap_or(0)
}

/// Returns true if an LSP session for `(workspace, file_lang)` is currently
/// warm or spawning in the single-flight pool.
pub fn is_session_warm_or_spawning(workspace: &Path, file: &Path) -> bool {
    let Some(lang) = LspLang::from_path(file) else {
        return false;
    };
    let Ok(canonical_root) = fs::canonicalize(workspace) else {
        return false;
    };
    let Ok(pool) = lsp_pool().lock() else {
        return false;
    };
    match pool.get(&(canonical_root, lang)) {
        Some(PoolSlot::Ready(sess)) => !sess.is_closed(),
        Some(PoolSlot::Spawning(_)) => true,
        None => false,
    }
}

/// Warm and register a custom LSP server command into the session pool for
/// `(workspace, file_lang)` (used by live mock-LSP integration tests without
/// mutating process-global `PATH`).
pub fn register_warm_session_with_command(
    workspace: &Path,
    file: &Path,
    bin: &str,
    args: &[&str],
) -> Result<(), String> {
    let lang = LspLang::from_path(file)
        .ok_or_else(|| format!("unsupported LSP file extension: {}", file.display()))?;
    let canonical_root = fs::canonicalize(workspace)
        .map_err(|err| format!("cannot canonicalize workspace: {err}"))?;
    let session = LspSession::spawn_command(&canonical_root, bin, args, lang.language_id())?;
    ensure_lsp_retention_sweeper();
    let mut pool = lsp_pool()
        .lock()
        .map_err(|_| "LSP pool lock poisoned".to_owned())?;
    pool.insert((canonical_root, lang), PoolSlot::Ready(session));
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LspDiscoveryStamp {
    toolchains_mtime_ns: i128,
    path_env: String,
    node_bin_mtime_ns: i128,
    dot_venv_bin_mtime_ns: i128,
    venv_bin_mtime_ns: i128,
    dot_cargo_bin_mtime_ns: i128,
}

fn path_mtime_ns_opt(path: &Path) -> i128 {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i128)
        .unwrap_or(0)
}

fn lsp_discovery_stamp(canonical_root: &Path) -> LspDiscoveryStamp {
    LspDiscoveryStamp {
        toolchains_mtime_ns: path_mtime_ns_opt(&canonical_root.join("tofu.toolchains.json")),
        path_env: std::env::var("PATH").unwrap_or_default(),
        node_bin_mtime_ns: path_mtime_ns_opt(&canonical_root.join("node_modules").join(".bin")),
        dot_venv_bin_mtime_ns: path_mtime_ns_opt(&canonical_root.join(".venv").join("bin")),
        venv_bin_mtime_ns: path_mtime_ns_opt(&canonical_root.join("venv").join("bin")),
        dot_cargo_bin_mtime_ns: path_mtime_ns_opt(&canonical_root.join(".cargo").join("bin")),
    }
}

fn lsp_unavailable_cache() -> &'static Mutex<HashMap<(PathBuf, LspLang), LspDiscoveryStamp>> {
    static CACHE: OnceLock<Mutex<HashMap<(PathBuf, LspLang), LspDiscoveryStamp>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Non-blocking LSP warm-up invoked on first `read_file` of a code file (and on
/// post-edit miss) when no warm server is running yet for `(workspace, lang)`.
/// Never stalls the read/edit and deduplicates via the single-flight pool.
pub fn warm_session_async(workspace: &Path, edited_file: &Path) {
    let Some(lang) = LspLang::from_path(edited_file) else {
        return;
    };
    let Ok(canonical_root) = fs::canonicalize(workspace) else {
        return;
    };
    warm_session_async_canonical_lang(canonical_root, lang);
}

/// Same as [`warm_session_async`] when `canonical_root` is already canonicalized.
pub fn warm_session_async_canonical(canonical_root: &Path, edited_file: &Path) {
    let Some(lang) = LspLang::from_path(edited_file) else {
        return;
    };
    warm_session_async_canonical_lang(canonical_root.to_path_buf(), lang);
}

fn warm_session_async_canonical_lang(canonical_root: PathBuf, lang: LspLang) {
    let _ = prune_lsp_sessions(Some(DEFAULT_LSP_IDLE_RETENTION));
    if let Ok(mut counts) = warm_trigger_counts().lock() {
        *counts.entry((canonical_root.clone(), lang)).or_insert(0) += 1;
    }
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
    // Exact-invalidation negative cache so repeated `read_file` calls never
    // re-parse `tofu.toolchains.json` and re-stat every `PATH` directory when
    // no LSP server is installed for `(canonical_root, lang)`.
    let stamp = lsp_discovery_stamp(&canonical_root);
    let cache_key = (canonical_root.clone(), lang);
    if let Ok(cache) = lsp_unavailable_cache().lock() {
        if cache.get(&cache_key) == Some(&stamp) {
            return;
        }
    }
    let tmp_roots = default_toolchain_tmp_roots(&BTreeMap::new());
    if discover_lsp_server_for_lang(&canonical_root, lang, &tmp_roots).is_none() {
        if let Ok(mut cache) = lsp_unavailable_cache().lock() {
            cache.insert(cache_key, stamp);
        }
        return;
    }
    if let Ok(mut cache) = lsp_unavailable_cache().lock() {
        cache.remove(&cache_key);
    }
    let _ = thread::Builder::new()
        .name(format!("tofu-lsp-warm-{}", lang.language_id()))
        .spawn(move || {
            let _ = get_or_spawn_session(&canonical_root, lang);
        });
}

/// Outcome of querying a warm LSP server after a file mutation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PostEditLspStatus {
    /// A warm LSP session checked the file (and/or workspace) and reported errors/warnings.
    WarmDiagnostics(String),
    /// A warm LSP session completed checking and reported zero errors/warnings.
    WarmClean,
    /// A warm LSP session is actively indexing (`$/progress` workDone in flight or non-quiescent)
    /// and must NEVER masquerade as `WarmClean`.
    Indexing,
    /// A warm LSP session did not deliver fresh diagnostics before the protocol liveness deadline.
    TimedOut,
    /// No warm LSP session was ready yet for this `(workspace, file_language)`.
    NotWarm,
}

type DiagFingerprint = (u64, u64, &'static str, String);

fn diag_fingerprint(d: &LspDiagnostic) -> DiagFingerprint {
    (d.line, d.col, d.severity, d.message.clone())
}

fn uri_to_confined_rel(canonical_root: &Path, uri: &str) -> Option<String> {
    let rest = uri.strip_prefix("file://")?;
    let decoded = percent_decode_uri_path(rest);
    if decoded.is_empty() {
        return None;
    }
    let candidate = PathBuf::from(&decoded);
    let resolved = fs::canonicalize(&candidate).unwrap_or(candidate);
    if !resolved.starts_with(canonical_root) {
        return None;
    }
    Some(workspace_relative_display(canonical_root, &resolved))
}

fn collect_cross_file_delta(
    guard: &LspSharedState,
    canonical_root: &Path,
    edited_uri: &str,
    since_epoch: u64,
    pre_other: &HashMap<String, HashSet<DiagFingerprint>>,
) -> Vec<(String, u64, u64, &'static str, String)> {
    let mut newly_introduced = Vec::new();
    for (other_uri, (ep, diags)) in &guard.diagnostics {
        if other_uri == edited_uri || *ep <= since_epoch {
            continue;
        }
        let Some(other_rel) = uri_to_confined_rel(canonical_root, other_uri) else {
            continue;
        };
        let prev_set = pre_other.get(other_uri);
        for d in diags {
            if !matches!(d.severity, "error" | "warning") {
                continue;
            }
            let fp = diag_fingerprint(d);
            if prev_set.is_some_and(|set| set.contains(&fp)) {
                continue;
            }
            newly_introduced.push((
                other_rel.clone(),
                d.line,
                d.col,
                d.severity,
                d.message.clone(),
            ));
        }
    }
    newly_introduced.sort();
    newly_introduced.dedup();
    newly_introduced
}

fn format_post_edit_lsp_report(
    edited_rel: &str,
    edited_diags: &[LspDiagnostic],
    cross_file_new: &[(String, u64, u64, &'static str, String)],
) -> Option<String> {
    let important_edited: Vec<&LspDiagnostic> = edited_diags
        .iter()
        .filter(|d| matches!(d.severity, "error" | "warning"))
        .collect();
    if important_edited.is_empty() && cross_file_new.is_empty() {
        return None;
    }
    let mut sections = Vec::new();
    if !important_edited.is_empty() {
        let mut block = format!("[LSP Diagnostics for {edited_rel}]");
        for d in important_edited {
            block.push_str(&format!(
                "\n  {}:{}: [{}] {}",
                d.line, d.col, d.severity, d.message
            ));
        }
        sections.push(block);
    }
    if !cross_file_new.is_empty() {
        let mut block =
            format!("[LSP Cross-File Diagnostics (newly introduced after editing {edited_rel})]");
        for (other_rel, line, col, sev, msg) in cross_file_new {
            block.push_str(&format!("\n  {other_rel}:{line}:{col}: [{sev}] {msg}"));
        }
        sections.push(block);
    }
    Some(sections.join("\n"))
}

/// Check a warm LSP session for post-edit diagnostics without spawning a cold
/// server synchronously. Uses deterministic LSP 3.17 `textDocument/diagnostic`
/// pull (plus `relatedDocuments` & `workspace/diagnostic`) when advertised,
/// tracks `$/progress` workDone readiness, and surfaces newly-introduced
/// workspace-wide cross-file diagnostics deltas.
pub fn post_edit_lsp_status(workspace: &Path, edited_file: &Path) -> PostEditLspStatus {
    let Some(lang) = LspLang::from_path(edited_file) else {
        return PostEditLspStatus::NotWarm;
    };
    let Ok(canonical_root) = fs::canonicalize(workspace) else {
        return PostEditLspStatus::NotWarm;
    };
    let canonical_file =
        fs::canonicalize(edited_file).unwrap_or_else(|_| edited_file.to_path_buf());
    let Some(session) = get_warm_session(&canonical_root, lang) else {
        return PostEditLspStatus::NotWarm;
    };
    let Ok(text) = fs::read_to_string(&canonical_file) else {
        return PostEditLspStatus::NotWarm;
    };

    let edited_uri = path_to_file_uri(&canonical_file);
    let edited_rel = workspace_relative_display(&canonical_root, &canonical_file);

    // Snapshot pre-edit epoch and all other workspace files' diagnostics BEFORE syncing.
    let (since_epoch, pre_other) = {
        let guard = session.state.0.lock().unwrap_or_else(|e| e.into_inner());
        let mut pre_map: HashMap<String, HashSet<DiagFingerprint>> = HashMap::new();
        for (u, (_, diags)) in &guard.diagnostics {
            if u != &edited_uri {
                let fps: HashSet<DiagFingerprint> = diags
                    .iter()
                    .filter(|d| matches!(d.severity, "error" | "warning"))
                    .map(diag_fingerprint)
                    .collect();
                pre_map.insert(u.clone(), fps);
            }
        }
        (guard.diag_epoch, pre_map)
    };

    let Ok(uri) = session.sync_document(&canonical_file, lang, &text) else {
        return PostEditLspStatus::NotWarm;
    };

    // Never masquerade an actively indexing server as `WarmClean`.
    if session.is_indexing() {
        return PostEditLspStatus::Indexing;
    }

    // 1. Prefer deterministic LSP 3.17 pull diagnostics when supported by the server.
    match session.pull_document_diagnostics(&uri, true) {
        PullDiagOutcome::Pulled => {
            let guard = session.state.0.lock().unwrap_or_else(|e| e.into_inner());
            let edited_diags = guard
                .diagnostics
                .get(&uri)
                .map(|(_, d)| d.clone())
                .unwrap_or_default();
            let cross_file_new =
                collect_cross_file_delta(&guard, &canonical_root, &uri, since_epoch, &pre_other);
            let still_indexing = guard.is_indexing();
            drop(guard);

            if let Some(report) =
                format_post_edit_lsp_report(&edited_rel, &edited_diags, &cross_file_new)
            {
                return PostEditLspStatus::WarmDiagnostics(report);
            }
            if still_indexing {
                return PostEditLspStatus::Indexing;
            }
            return PostEditLspStatus::WarmClean;
        }
        PullDiagOutcome::Indexing => return PostEditLspStatus::Indexing,
        PullDiagOutcome::Closed => return PostEditLspStatus::NotWarm,
        PullDiagOutcome::TimedOut => {
            let guard = session.state.0.lock().unwrap_or_else(|e| e.into_inner());
            let cross_file_new =
                collect_cross_file_delta(&guard, &canonical_root, &uri, since_epoch, &pre_other);
            if let Some(report) = format_post_edit_lsp_report(&edited_rel, &[], &cross_file_new) {
                return PostEditLspStatus::WarmDiagnostics(report);
            }
            return PostEditLspStatus::TimedOut;
        }
        PullDiagOutcome::Unsupported => {
            // Fall through to push-only Condvar wait below.
        }
    }

    // 2. Push-only fallback: wake immediately on fresh `publishDiagnostics`, indexing, or exit.
    match session.wait_push_diagnostics(&uri, since_epoch, LSP_REQUEST_TIMEOUT) {
        PushWaitOutcome::Updated => {
            let guard = session.state.0.lock().unwrap_or_else(|e| e.into_inner());
            let edited_diags = guard
                .diagnostics
                .get(&uri)
                .map(|(_, d)| d.clone())
                .unwrap_or_default();
            let cross_file_new =
                collect_cross_file_delta(&guard, &canonical_root, &uri, since_epoch, &pre_other);
            let still_indexing = guard.is_indexing();
            drop(guard);

            if let Some(report) =
                format_post_edit_lsp_report(&edited_rel, &edited_diags, &cross_file_new)
            {
                return PostEditLspStatus::WarmDiagnostics(report);
            }
            if still_indexing {
                return PostEditLspStatus::Indexing;
            }
            PostEditLspStatus::WarmClean
        }
        PushWaitOutcome::Indexing => PostEditLspStatus::Indexing,
        PushWaitOutcome::Closed => PostEditLspStatus::NotWarm,
        PushWaitOutcome::TimedOut => {
            // Even if the edited file itself didn't trigger a fresh push (e.g. edited file was
            // already clean), check if a newly-introduced cross-file error arrived.
            let guard = session.state.0.lock().unwrap_or_else(|e| e.into_inner());
            let cross_file_new =
                collect_cross_file_delta(&guard, &canonical_root, &uri, since_epoch, &pre_other);
            if let Some(report) = format_post_edit_lsp_report(&edited_rel, &[], &cross_file_new) {
                return PostEditLspStatus::WarmDiagnostics(report);
            }
            PostEditLspStatus::TimedOut
        }
    }
}

/// If a warm LSP server exists for this `(workspace, file_language)`, sync the
/// edited file and return concise error/warning diagnostics (never spawns a
/// cold server during ordinary edits so `edit_file`/`write_file` stay fast).
pub fn post_edit_lsp_diagnostics(workspace: &Path, edited_file: &Path) -> Option<String> {
    match post_edit_lsp_status(workspace, edited_file) {
        PostEditLspStatus::WarmDiagnostics(out) => Some(out),
        PostEditLspStatus::WarmClean
        | PostEditLspStatus::Indexing
        | PostEditLspStatus::TimedOut
        | PostEditLspStatus::NotWarm => None,
    }
}

fn format_ast_syntax_diagnostics(
    rel: &str,
    diags: &[super::ast_parser::SyntaxDiagnostic],
) -> String {
    let mut out = format!("[Diagnostics for {rel}]");
    for d in diags {
        out.push_str(&format!("\n  {}:{}: [error] {}", d.line, d.col, d.message));
    }
    out
}

fn run_program_with_stdin_timeout(
    bin: &Path,
    args: &[String],
    cwd: &Path,
    extra_env: &BTreeMap<String, String>,
    stdin_bytes: &[u8],
    timeout: Duration,
) -> Option<(i64, String, String)> {
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().ok()?;
    let mut child_stdin = child.stdin.take();
    let child_stdout = child.stdout.take();
    let child_stderr = child.stderr.take();

    let input_owned = stdin_bytes.to_vec();
    let stdin_handle = JoinableTask::spawn(move || {
        if let Some(mut sin) = child_stdin.take() {
            let _ = sin.write_all(&input_owned);
            let _ = sin.flush();
        }
    });
    let stdout_handle = JoinableTask::spawn(move || {
        let Some(out) = child_stdout else {
            return String::new();
        };
        let buf = read_pipe_bounded_and_drain(out, PIPE_CAPTURE_MAX_BYTES);
        String::from_utf8_lossy(&buf).into_owned()
    });
    let stderr_handle = JoinableTask::spawn(move || {
        let Some(err) = child_stderr else {
            return String::new();
        };
        let buf = read_pipe_bounded_and_drain(err, PIPE_CAPTURE_MAX_BYTES);
        String::from_utf8_lossy(&buf).into_owned()
    });

    let deadline = Instant::now() + timeout;
    let reap_grace = Duration::from_millis(REAP_GRACE_MS);
    let poll = Duration::from_millis(COMMAND_POLL_MS);
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    let _ = child.kill();
                    let _ = wait_child_for_reap_grace(&mut child, "lsp");
                    break None;
                }
                thread::sleep(remaining.min(poll));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = wait_child_for_reap_grace(&mut child, "lsp");
                break None;
            }
        }
    };
    let join_deadline = if status.is_some() {
        deadline.max(Instant::now() + reap_grace)
    } else {
        Instant::now() + reap_grace
    };
    let _ = stdin_handle.join_until(join_deadline, "lsp", "stdin");
    let stdout = stdout_handle
        .join_until(join_deadline, "lsp", "stdout")
        .unwrap_or_default();
    let stderr = stderr_handle
        .join_until(join_deadline, "lsp", "stderr")
        .unwrap_or_default();
    let st = status?;
    let code = st.code().map(i64::from).unwrap_or(1);
    Some((code, stdout, stderr))
}

fn config_syntax_diagnostics(edited_file: &Path, rel: &str, text: &str) -> Option<String> {
    let ext = edited_file
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)?;
    let note = match ext.as_str() {
        "toml" => tofu_project::post_edit_checks::toml_check(rel, None, text),
        "yaml" | "yml" => tofu_project::post_edit_checks::yaml_check(rel, None, text),
        "json" | "jsonc" => tofu_project::post_edit_checks::json_check(rel, None, text),
        _ => return None,
    };
    (!note.trim().is_empty()).then(|| format!("[Diagnostics for {rel}]\n  [error] {note}"))
}

fn find_nearest_tsconfig(edited_file: &Path, canonical_root: &Path) -> Option<PathBuf> {
    let mut cur = edited_file.parent()?;
    loop {
        let candidate = cur.join("tsconfig.json");
        if candidate.is_file() {
            return Some(candidate);
        }
        if cur == canonical_root {
            break;
        }
        match cur.parent() {
            Some(parent) if parent != cur && parent.starts_with(canonical_root) => cur = parent,
            _ => break,
        }
    }
    None
}

fn create_pycheck_cache_dir() -> std::io::Result<tempfile::TempDir> {
    super::domain_cli::create_private_temp_dir("tofu-pycheck-")
}

fn native_cold_syntax_diagnostics(
    workspace: &Path,
    edited_file: &Path,
    rel: &str,
    text: &str,
) -> Option<String> {
    let ext = edited_file
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)?;

    let cancel = CancelToken::new();
    let tmp_roots = default_toolchain_tmp_roots(&BTreeMap::new());
    let tc = WorkspaceToolchainSearch::collect(workspace, &tmp_roots);

    // C / C++ via `tofu_project::post_edit_checks` (`CcdbCache` + `compile_commands.json` + `-fsyntax-only`).
    if let Some(c_cmd) =
        tofu_project::post_edit_checks::build_c_syntax_check_command(edited_file, workspace)
    {
        let compiler_path = tc.find_binary(&c_cmd.compiler).or_else(|| {
            c_cmd
                .fallback_compilers
                .iter()
                .find_map(|c| tc.find_binary(c))
        })?;
        let (code, _stdout, stderr) = run_program_with_stdin_timeout(
            &compiler_path,
            &c_cmd.args,
            &c_cmd.cwd,
            &tc.env_updates,
            text.as_bytes(),
            LSP_REQUEST_TIMEOUT,
        )?;
        let diags = tofu_project::post_edit_checks::classify_c_diagnostics(&stderr, code)?;
        if diags.is_empty() {
            return None;
        }
        let compiler_disp = compiler_path.to_string_lossy();
        let warning =
            tofu_project::post_edit_checks::format_c_warning(rel, &compiler_disp, &diags, true);
        if warning.is_empty() {
            return None;
        }
        return Some(format!("[Diagnostics for {rel}]\n  [error] {warning}"));
    }

    match ext.as_str() {
        "rs" => {
            let rustfmt = tc.find_binary("rustfmt")?;
            let args = vec!["--edition".to_owned(), "2021".to_owned()];
            let (code, _stdout, stderr) = run_program_with_stdin_timeout(
                &rustfmt,
                &args,
                workspace,
                &tc.env_updates,
                text.as_bytes(),
                LSP_REQUEST_TIMEOUT,
            )?;
            if code == 0 {
                return None;
            }
            let err_lines: Vec<String> = stderr
                .lines()
                .map(str::trim)
                .filter(|l| l.starts_with("error") || l.contains("--> <stdin>:"))
                .map(|l| format!("  [error] {}", l.replace("<stdin>", rel)))
                .collect();
            (!err_lines.is_empty())
                .then(|| format!("[Diagnostics for {rel}]\n{}", err_lines.join("\n")))
        }
        "go" => {
            let gofmt = tc.find_binary("gofmt")?;
            let mut cmd = Command::new(gofmt);
            cmd.arg("-e").arg(edited_file).current_dir(workspace);
            let output = execute_native_program_with_env(
                &mut cmd,
                tc.env_updates.clone(),
                LSP_REQUEST_TIMEOUT,
                &cancel,
            )
            .ok()?;
            if output.status.success() {
                return None;
            }
            let raw = String::from_utf8_lossy(&output.stderr);
            let summary = summarize_native_syntax_error(&raw, edited_file, rel);
            (!summary.is_empty()).then(|| format!("[Diagnostics for {rel}]\n{summary}"))
        }
        "ts" | "tsx" | "mts" | "cts" => {
            let tsc = tc.find_binary("tsc")?;
            let mut cmd = Command::new(tsc);
            let tsconfig = find_nearest_tsconfig(edited_file, workspace);
            if let Some(ref cfg) = tsconfig {
                cmd.args(["--noEmit", "--pretty", "false", "-p"])
                    .arg(cfg)
                    .current_dir(workspace);
            } else {
                cmd.args([
                    "--noEmit",
                    "--pretty",
                    "false",
                    "--allowJs",
                    "--jsx",
                    "react-jsx",
                    "--target",
                    "es2022",
                    "--module",
                    "esnext",
                    "--moduleResolution",
                    "bundler",
                ])
                .arg(edited_file)
                .current_dir(workspace);
            }
            let output = execute_native_program_with_env(
                &mut cmd,
                tc.env_updates.clone(),
                LSP_REQUEST_TIMEOUT,
                &cancel,
            )
            .ok()?;
            if output.status.success() {
                return None;
            }
            let combined = format!(
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            let abs_str = edited_file.to_string_lossy();
            let file_name = edited_file
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(rel);
            let standalone = tsconfig.is_none();
            let filtered: Vec<String> = combined
                .lines()
                .map(str::trim)
                .filter(|line| {
                    if !line.contains(": error TS") {
                        return false;
                    }
                    if standalone
                        && (line.contains("error TS2307:")
                            || line.contains("error TS2792:")
                            || line.contains("Cannot find module"))
                    {
                        return false;
                    }
                    line.contains(rel)
                        || line.contains(abs_str.as_ref())
                        || line.starts_with(file_name)
                })
                .map(|line| format!("  [error] {}", line.replace(abs_str.as_ref(), rel)))
                .collect();
            (!filtered.is_empty())
                .then(|| format!("[Diagnostics for {rel}]\n{}", filtered.join("\n")))
        }
        "py" | "pyi" => {
            let py = tc.find_binary("python3")?;
            let pycache_tmp = create_pycheck_cache_dir().ok()?;
            let mut cmd = Command::new(py);
            cmd.arg("-B")
                .arg("-m")
                .arg("py_compile")
                .arg(edited_file)
                .current_dir(workspace);
            let mut extra_env = tc.env_updates;
            extra_env.insert(
                "PYTHONPYCACHEPREFIX".to_owned(),
                pycache_tmp.path().to_string_lossy().into_owned(),
            );
            let output =
                execute_native_program_with_env(&mut cmd, extra_env, LSP_REQUEST_TIMEOUT, &cancel)
                    .ok()?;
            drop(pycache_tmp);
            if output.status.success() {
                return None;
            }
            let raw = String::from_utf8_lossy(&output.stderr);
            let summary = summarize_native_syntax_error(&raw, edited_file, rel);
            (!summary.is_empty()).then(|| format!("[Diagnostics for {rel}]\n{summary}"))
        }
        "js" | "mjs" | "cjs" => {
            let node = tc.find_binary("node")?;
            let mut cmd = Command::new(node);
            cmd.arg("--check").arg(edited_file).current_dir(workspace);
            let output = execute_native_program_with_env(
                &mut cmd,
                tc.env_updates,
                LSP_REQUEST_TIMEOUT,
                &cancel,
            )
            .ok()?;
            if output.status.success() {
                return None;
            }
            let raw = String::from_utf8_lossy(&output.stderr);
            // CommonJS vs ESM ambiguity on bare `.js` without `"type": "module"` is not a
            // syntax bug in the edited file; skip only that specific module-loader message.
            if ext == "js"
                && (raw.contains("Cannot use import statement outside a module")
                    || raw.contains("To load an ES module"))
            {
                return None;
            }
            let summary = summarize_native_syntax_error(&raw, edited_file, rel);
            (!summary.is_empty()).then(|| format!("[Diagnostics for {rel}]\n{summary}"))
        }
        "sh" | "bash" => {
            let shell_name = if ext == "bash" { "bash" } else { "sh" };
            let shell = tc.find_binary(shell_name)?;
            let mut cmd = Command::new(shell);
            cmd.arg("-n").arg(edited_file).current_dir(workspace);
            let output = execute_native_program_with_env(
                &mut cmd,
                tc.env_updates,
                LSP_REQUEST_TIMEOUT,
                &cancel,
            )
            .ok()?;
            if output.status.success() {
                return None;
            }
            let raw = String::from_utf8_lossy(&output.stderr);
            let summary = summarize_native_syntax_error(&raw, edited_file, rel);
            (!summary.is_empty()).then(|| format!("[Diagnostics for {rel}]\n{summary}"))
        }
        _ => None,
    }
}

fn summarize_native_syntax_error(stderr: &str, edited_file: &Path, rel: &str) -> String {
    let abs = edited_file.to_string_lossy();
    let lines: Vec<String> = stderr
        .lines()
        .map(str::trim_end)
        .filter(|line| {
            let t = line.trim();
            !t.is_empty() && !t.starts_with("Node.js v")
        })
        .map(|line| {
            let cleaned = line.replace(abs.as_ref(), rel);
            format!("  [error] {}", cleaned.trim())
        })
        .collect();
    lines.join("\n")
}

/// Zero-cold-start post-edit diagnostics pipeline:
/// 1. Query any warm LSP session (already pre-warmed by `read_file`) using
///    deterministic LSP 3.17 pull diagnostics + `$/progress` readiness +
///    workspace-wide cross-file delta; return live semantic diagnostics immediately.
/// 2. Run pure-Rust TOML / YAML / JSON validators (in-process, <1ms).
/// 3. Run sub-millisecond in-process AST structural syntax verification
///    (`ast_parser::check_syntax_for_path`) across all supported languages.
/// 4. On `NotWarm` miss (after structural syntax checks pass), trigger non-blocking
///    `warm_session_async`.
/// 5. Whenever no warm LSP confirmed `WarmClean` (`NotWarm`, `Indexing`, or
///    `TimedOut`), run fast native compiler/syntax validation (`CcdbCache`
///    `clang`/`gcc -fsyntax-only`, `rustfmt`, `gofmt`, `tsc`, `python3 -m py_compile`,
///    `node --check`, `sh -n` / `bash -n`).
pub fn post_edit_instant_diagnostics(workspace: &Path, edited_file: &Path) -> Option<String> {
    let lsp_status = post_edit_lsp_status(workspace, edited_file);
    if let PostEditLspStatus::WarmDiagnostics(diag) = lsp_status {
        return Some(diag);
    }
    let warm_clean = matches!(lsp_status, PostEditLspStatus::WarmClean);

    let bytes = fs::read(edited_file).ok()?;
    if looks_binary(&bytes) {
        return None;
    }
    let text = String::from_utf8(bytes).ok()?;
    let canonical_root = fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    let rel = workspace_relative_display(&canonical_root, edited_file);

    if let Some(cfg_diag) = config_syntax_diagnostics(edited_file, &rel, &text) {
        return Some(cfg_diag);
    }

    let ast_diags = check_syntax_for_path(edited_file, &text);
    if !ast_diags.is_empty() {
        return Some(format_ast_syntax_diagnostics(&rel, &ast_diags));
    }

    if matches!(lsp_status, PostEditLspStatus::NotWarm) {
        warm_session_async(workspace, edited_file);
    }

    if !warm_clean {
        return native_cold_syntax_diagnostics(&canonical_root, edited_file, &rel, &text);
    }
    None
}

// ── Atomic WorkspaceEdit Engine (changes + documentChanges) ──────────────────

#[derive(Debug, Clone)]
struct LspTextEdit {
    start_line: u64,
    start_char: u64,
    end_line: u64,
    end_char: u64,
    new_text: String,
}

#[derive(Debug, Clone)]
enum WorkspaceOp {
    TextEdits {
        path: PathBuf,
        edits: Vec<LspTextEdit>,
    },
    CreateFile {
        path: PathBuf,
        overwrite: bool,
        ignore_if_exists: bool,
    },
    RenameFile {
        old_path: PathBuf,
        new_path: PathBuf,
        overwrite: bool,
        ignore_if_exists: bool,
    },
    DeleteFile {
        path: PathBuf,
        recursive: bool,
        ignore_if_not_exists: bool,
    },
}

fn parse_lsp_text_edits(arr: &[Value]) -> Result<Vec<LspTextEdit>, String> {
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let start_line = item
            .pointer("/range/start/line")
            .and_then(Value::as_u64)
            .ok_or_else(|| "WorkspaceEdit text edit missing range.start.line".to_owned())?;
        let start_char = item
            .pointer("/range/start/character")
            .and_then(Value::as_u64)
            .ok_or_else(|| "WorkspaceEdit text edit missing range.start.character".to_owned())?;
        let end_line = item
            .pointer("/range/end/line")
            .and_then(Value::as_u64)
            .ok_or_else(|| "WorkspaceEdit text edit missing range.end.line".to_owned())?;
        let end_char = item
            .pointer("/range/end/character")
            .and_then(Value::as_u64)
            .ok_or_else(|| "WorkspaceEdit text edit missing range.end.character".to_owned())?;
        let new_text = item
            .get("newText")
            .and_then(Value::as_str)
            .ok_or_else(|| "WorkspaceEdit text edit missing newText".to_owned())?
            .to_owned();
        out.push(LspTextEdit {
            start_line,
            start_char,
            end_line,
            end_char,
            new_text,
        });
    }
    Ok(out)
}

fn parse_workspace_edit_ops(workspace: &Path, edit: &Value) -> Result<Vec<WorkspaceOp>, String> {
    let mut ops = Vec::new();
    if let Some(doc_changes) = edit.get("documentChanges").and_then(Value::as_array) {
        for item in doc_changes {
            if let Some(kind) = item.get("kind").and_then(Value::as_str) {
                match kind {
                    "create" => {
                        let uri = item
                            .get("uri")
                            .and_then(Value::as_str)
                            .ok_or_else(|| "CreateFile missing uri".to_owned())?;
                        let path = file_uri_to_confined_path(workspace, uri)?;
                        let overwrite = item
                            .pointer("/options/overwrite")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        let ignore_if_exists = item
                            .pointer("/options/ignoreIfExists")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        ops.push(WorkspaceOp::CreateFile {
                            path,
                            overwrite,
                            ignore_if_exists,
                        });
                    }
                    "rename" => {
                        let old_uri = item
                            .get("oldUri")
                            .and_then(Value::as_str)
                            .ok_or_else(|| "RenameFile missing oldUri".to_owned())?;
                        let new_uri = item
                            .get("newUri")
                            .and_then(Value::as_str)
                            .ok_or_else(|| "RenameFile missing newUri".to_owned())?;
                        let old_path = file_uri_to_confined_path(workspace, old_uri)?;
                        let new_path = file_uri_to_confined_path(workspace, new_uri)?;
                        let overwrite = item
                            .pointer("/options/overwrite")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        let ignore_if_exists = item
                            .pointer("/options/ignoreIfExists")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        ops.push(WorkspaceOp::RenameFile {
                            old_path,
                            new_path,
                            overwrite,
                            ignore_if_exists,
                        });
                    }
                    "delete" => {
                        let uri = item
                            .get("uri")
                            .and_then(Value::as_str)
                            .ok_or_else(|| "DeleteFile missing uri".to_owned())?;
                        let path = file_uri_to_confined_path(workspace, uri)?;
                        let recursive = item
                            .pointer("/options/recursive")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        let ignore_if_not_exists = item
                            .pointer("/options/ignoreIfNotExists")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        ops.push(WorkspaceOp::DeleteFile {
                            path,
                            recursive,
                            ignore_if_not_exists,
                        });
                    }
                    other => {
                        return Err(format!(
                            "unsupported documentChanges resource op kind {other:?}"
                        ));
                    }
                }
            } else if let (Some(uri), Some(edits_arr)) = (
                item.pointer("/textDocument/uri").and_then(Value::as_str),
                item.get("edits").and_then(Value::as_array),
            ) {
                let path = file_uri_to_confined_path(workspace, uri)?;
                let edits = parse_lsp_text_edits(edits_arr)?;
                ops.push(WorkspaceOp::TextEdits { path, edits });
            } else {
                return Err("malformed documentChanges entry in WorkspaceEdit".to_owned());
            }
        }
    } else if let Some(changes) = edit.get("changes").and_then(Value::as_object) {
        let mut sorted_uris: Vec<&String> = changes.keys().collect();
        sorted_uris.sort();
        for uri in sorted_uris {
            let path = file_uri_to_confined_path(workspace, uri)?;
            let edits_arr = changes
                .get(uri)
                .and_then(Value::as_array)
                .ok_or_else(|| format!("WorkspaceEdit changes[{uri:?}] is not an array"))?;
            let edits = parse_lsp_text_edits(edits_arr)?;
            ops.push(WorkspaceOp::TextEdits { path, edits });
        }
    }
    Ok(ops)
}

/// Convert 0-based LSP `(line, utf16_character)` to an exact UTF-8 byte offset in `text`.
fn lsp_pos_to_byte_offset(
    text: &str,
    target_line: u64,
    target_utf16: u64,
) -> Result<usize, String> {
    let mut line_start = 0usize;
    let mut cur_line = 0u64;
    let bytes = text.as_bytes();
    while cur_line < target_line {
        match bytes[line_start..].iter().position(|&b| b == b'\n') {
            Some(rel_nl) => {
                line_start += rel_nl + 1;
                cur_line += 1;
            }
            None => {
                // Allow pointing cleanly to the line right after EOF with col 0
                if cur_line + 1 == target_line && target_utf16 == 0 {
                    return Ok(text.len());
                }
                return Err(format!(
                    "LSP line {} out of range (file has {} lines)",
                    target_line + 1,
                    cur_line + 1
                ));
            }
        }
    }
    let line_end = match bytes[line_start..].iter().position(|&b| b == b'\n') {
        Some(rel_nl) => {
            let end = line_start + rel_nl;
            if end > line_start && bytes[end - 1] == b'\r' {
                end - 1
            } else {
                end
            }
        }
        None => text.len(),
    };

    let mut utf16_seen = 0u64;
    let mut offset = line_start;
    for ch in text[line_start..line_end].chars() {
        if utf16_seen >= target_utf16 {
            return Ok(offset);
        }
        utf16_seen += ch.len_utf16() as u64;
        offset += ch.len_utf8();
    }
    Ok(offset)
}

fn byte_offset_to_lsp_pos(text: &str, byte_offset: usize) -> (u64, u64) {
    let clamped = byte_offset.min(text.len());
    let mut line = 0u64;
    let mut line_start = 0usize;
    for (idx, b) in text.as_bytes()[..clamped].iter().enumerate() {
        if *b == b'\n' {
            line += 1;
            line_start = idx + 1;
        }
    }
    let utf16_col: u64 = text[line_start..clamped]
        .chars()
        .map(|c| c.len_utf16() as u64)
        .sum();
    (line, utf16_col)
}

fn apply_text_edits_to_string(text: &str, edits: &[LspTextEdit]) -> Result<String, String> {
    if edits.is_empty() {
        return Ok(text.to_owned());
    }
    let mut resolved: Vec<(usize, usize, &str)> = Vec::with_capacity(edits.len());
    for edit in edits {
        let start = lsp_pos_to_byte_offset(text, edit.start_line, edit.start_char)?;
        let end = lsp_pos_to_byte_offset(text, edit.end_line, edit.end_char)?;
        if start > end || end > text.len() {
            return Err(format!(
                "invalid TextEdit byte range {start}..{end} (file len {})",
                text.len()
            ));
        }
        resolved.push((start, end, edit.new_text.as_str()));
    }
    // Sort descending by (start, end) so reverse-offset splicing preserves all earlier indices
    resolved.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    for pair in resolved.windows(2) {
        // pair[0] is later in file than pair[1]; ensure non-overlapping
        if pair[0].0 < pair[1].1 {
            return Err("overlapping TextEdits in WorkspaceEdit".to_owned());
        }
    }
    let mut buf = text.to_owned();
    for (start, end, replacement) in resolved {
        buf.replace_range(start..end, replacement);
    }
    Ok(buf)
}

fn apply_workspace_edit(
    workspace: &Path,
    canonical_root: &Path,
    mutex: &FileEditMutex,
    edit: &Value,
    apply: bool,
    session: Option<&LspSession>,
) -> Result<(String, Vec<(String, PathBuf)>), String> {
    let ops = parse_workspace_edit_ops(workspace, edit)?;
    if ops.is_empty() {
        return Ok(("WorkspaceEdit produced no changes.".into(), Vec::new()));
    }

    let mut all_paths: BTreeSet<PathBuf> = BTreeSet::new();
    for op in &ops {
        match op {
            WorkspaceOp::TextEdits { path, .. }
            | WorkspaceOp::CreateFile { path, .. }
            | WorkspaceOp::DeleteFile { path, .. } => {
                all_paths.insert(path.clone());
            }
            WorkspaceOp::RenameFile {
                old_path, new_path, ..
            } => {
                all_paths.insert(old_path.clone());
                all_paths.insert(new_path.clone());
            }
        }
    }

    let lock_vec: Vec<PathBuf> = all_paths.iter().cloned().collect();
    let _guard = mutex.lock_paths(&lock_vec);

    // Load virtual overlay + disk preimages lazily; validate every operation in memory FIRST!
    let mut virtual_files: HashMap<PathBuf, Option<String>> = HashMap::new();
    let mut preimages: HashMap<PathBuf, Option<Vec<u8>>> = HashMap::new();
    let mut recursive_deletes: BTreeSet<PathBuf> = BTreeSet::new();

    let load_virtual = |path: &Path,
                        virtual_files: &mut HashMap<PathBuf, Option<String>>,
                        preimages: &mut HashMap<PathBuf, Option<Vec<u8>>>|
     -> Result<(), String> {
        if virtual_files.contains_key(path) {
            return Ok(());
        }
        match fs::read(path) {
            Ok(bytes) => {
                preimages.insert(path.to_path_buf(), Some(bytes.clone()));
                if looks_binary(&bytes) {
                    return Err(format!(
                        "refusing to apply text edit to binary file {}",
                        workspace_relative_display(canonical_root, path)
                    ));
                }
                let text = String::from_utf8(bytes).map_err(|_| {
                    format!(
                        "file {} is not valid UTF-8",
                        workspace_relative_display(canonical_root, path)
                    )
                })?;
                virtual_files.insert(path.to_path_buf(), Some(text));
                Ok(())
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                preimages.insert(path.to_path_buf(), None);
                virtual_files.insert(path.to_path_buf(), None);
                Ok(())
            }
            Err(err) => Err(format!(
                "failed reading {}: {err}",
                workspace_relative_display(canonical_root, path)
            )),
        }
    };

    let mut summary_lines: Vec<String> = Vec::new();
    let mut total_text_edits = 0usize;

    for op in &ops {
        match op {
            WorkspaceOp::TextEdits { path, edits } => {
                load_virtual(path, &mut virtual_files, &mut preimages)?;
                let rel = workspace_relative_display(canonical_root, path);
                let current = virtual_files
                    .get(path)
                    .and_then(|o| o.as_deref())
                    .ok_or_else(|| format!("cannot edit non-existent file {rel}"))?;
                let updated = apply_text_edits_to_string(current, edits)?;
                virtual_files.insert(path.clone(), Some(updated));
                total_text_edits += edits.len();
                summary_lines.push(format!("  edit {rel} ({} edit(s))", edits.len()));
            }
            WorkspaceOp::CreateFile {
                path,
                overwrite,
                ignore_if_exists,
            } => {
                load_virtual(path, &mut virtual_files, &mut preimages)?;
                let rel = workspace_relative_display(canonical_root, path);
                let exists = virtual_files.get(path).is_some_and(Option::is_some);
                if exists {
                    if *ignore_if_exists {
                        continue;
                    }
                    if !*overwrite {
                        return Err(format!("CreateFile target already exists: {rel}"));
                    }
                }
                virtual_files.insert(path.clone(), Some(String::new()));
                summary_lines.push(format!("  create {rel}"));
            }
            WorkspaceOp::RenameFile {
                old_path,
                new_path,
                overwrite,
                ignore_if_exists,
            } => {
                load_virtual(old_path, &mut virtual_files, &mut preimages)?;
                load_virtual(new_path, &mut virtual_files, &mut preimages)?;
                let old_rel = workspace_relative_display(canonical_root, old_path);
                let new_rel = workspace_relative_display(canonical_root, new_path);
                let Some(content) = virtual_files.get(old_path).and_then(Clone::clone) else {
                    return Err(format!("RenameFile source does not exist: {old_rel}"));
                };
                if virtual_files.get(new_path).is_some_and(Option::is_some) {
                    if *ignore_if_exists {
                        continue;
                    }
                    if !*overwrite {
                        return Err(format!("RenameFile destination already exists: {new_rel}"));
                    }
                }
                virtual_files.insert(new_path.clone(), Some(content));
                virtual_files.insert(old_path.clone(), None);
                summary_lines.push(format!("  rename {old_rel} -> {new_rel}"));
            }
            WorkspaceOp::DeleteFile {
                path,
                recursive,
                ignore_if_not_exists,
            } => {
                let rel = workspace_relative_display(canonical_root, path);
                if path == canonical_root {
                    return Err("refusing to delete workspace root".to_owned());
                }
                if path.is_dir() {
                    if !*recursive {
                        return Err(format!(
                            "DeleteFile refuses to delete directory {rel} without recursive=true"
                        ));
                    }
                    recursive_deletes.insert(path.clone());
                    summary_lines.push(format!("  delete dir {rel}"));
                    continue;
                }
                load_virtual(path, &mut virtual_files, &mut preimages)?;
                if virtual_files.get(path).is_none_or(Option::is_none) {
                    if *ignore_if_not_exists {
                        continue;
                    }
                    return Err(format!("DeleteFile target does not exist: {rel}"));
                }
                virtual_files.insert(path.clone(), None);
                summary_lines.push(format!("  delete {rel}"));
            }
        }
    }

    if !apply {
        let mut preview = format!(
            "[dry-run] WorkspaceEdit validated ({} operation(s), {} text edit(s), no files modified):\n",
            ops.len(),
            total_text_edits
        );
        preview.push_str(&summary_lines.join("\n"));
        return Ok((preview, Vec::new()));
    }

    // Publish every modified/created/deleted file atomically with full preimage rollback on partial failure!
    let ordered_paths: BTreeSet<PathBuf> = virtual_files.keys().cloned().collect();
    let mut published: Vec<PathBuf> = Vec::with_capacity(ordered_paths.len());
    let mut touched: Vec<(String, PathBuf)> = Vec::new();

    let rollback = |published: &[PathBuf], preimages: &HashMap<PathBuf, Option<Vec<u8>>>| {
        for prev in published.iter().rev() {
            match preimages.get(prev).and_then(|o| o.as_ref()) {
                Some(orig_bytes) => {
                    let _ = atomic_write_file(prev, orig_bytes);
                }
                None => {
                    let _ = fs::remove_file(prev);
                }
            }
        }
    };

    for path in &ordered_paths {
        let rel = workspace_relative_display(canonical_root, path);
        match virtual_files.get(path).and_then(|o| o.as_ref()) {
            Some(content) => {
                if let Err(err) = atomic_write_file(path, content.as_bytes()) {
                    rollback(&published, &preimages);
                    return Err(format!(
                        "failed writing {rel}: {err} (rolled back {} file(s))",
                        published.len()
                    ));
                }
                published.push(path.clone());
                touched.push((rel, path.clone()));
            }
            None => {
                if path.symlink_metadata().is_ok() {
                    if let Err(err) = fs::remove_file(path) {
                        rollback(&published, &preimages);
                        return Err(format!(
                            "failed deleting {rel}: {err} (rolled back {} file(s))",
                            published.len()
                        ));
                    }
                    published.push(path.clone());
                    touched.push((rel, path.clone()));
                }
            }
        }
    }
    for dir in &recursive_deletes {
        if dir.is_dir() {
            if let Err(err) = fs::remove_dir_all(dir) {
                rollback(&published, &preimages);
                return Err(format!(
                    "failed deleting directory {}: {err}",
                    workspace_relative_display(canonical_root, dir)
                ));
            }
        }
    }

    // Post-edit LSP sync & deterministic pull diagnostics (zero arbitrary per-file sleeps).
    let mut diag_notes: Vec<String> = Vec::new();
    if let Some(sess) = session {
        let mut synced_uris: Vec<(&str, String)> = Vec::new();
        for (rel, path) in &touched {
            if let (Some(lang), Ok(text)) = (LspLang::from_path(path), fs::read_to_string(path)) {
                if let Ok(uri) = sess.sync_document(path, lang, &text) {
                    synced_uris.push((rel.as_str(), uri));
                }
            }
        }
        let pull_supported = sess.supports_pull_diagnostics();
        for (rel, uri) in synced_uris {
            if pull_supported {
                let _ = sess.pull_document_diagnostics(&uri, false);
            }
            let diags = sess.cached_diagnostics_for_uri(&uri);
            for d in diags
                .iter()
                .filter(|d| matches!(d.severity, "error" | "warning"))
            {
                diag_notes.push(format!(
                    "  {rel}:{}:{}: [{}] {}",
                    d.line, d.col, d.severity, d.message
                ));
            }
        }
    }

    let mut receipt = format!(
        "Applied WorkspaceEdit ({} file(s), {} text edit(s)):\n{}",
        touched.len(),
        total_text_edits,
        summary_lines.join("\n")
    );
    if !diag_notes.is_empty() {
        receipt.push_str("\n[Post-edit LSP diagnostics]\n");
        receipt.push_str(&diag_notes.join("\n"));
    }
    Ok((receipt, touched))
}

// ── Schema & Tool Entry Points ───────────────────────────────────────────────

pub(super) fn code_symbols_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "action": {
                "type": "string",
                "enum": [
                    "document_symbol",
                    "workspace_symbol",
                    "goto_definition",
                    "references",
                    "hover",
                    "diagnostics",
                    "rename",
                    "code_action",
                    "call_hierarchy_incoming",
                    "call_hierarchy_outgoing"
                ],
                "description": "LSP/AST navigation, refactoring, or call-hierarchy action."
            },
            "path": {"type": "string", "description": "Workspace-relative file path."},
            "line": {"type": "integer", "minimum": 1, "description": "1-based start line."},
            "column": {"type": "integer", "minimum": 1, "description": "1-based start column."},
            "end_line": {"type": "integer", "minimum": 1, "description": "Optional 1-based end line (code_action)."},
            "end_column": {"type": "integer", "minimum": 1, "description": "Optional 1-based end column (code_action)."},
            "query": {"type": "string", "description": "Symbol query (workspace_symbol or fallback lookup)."},
            "new_name": {"type": "string", "description": "Replacement symbol name (rename)."},
            "action_title": {"type": "string", "description": "Code action title or 1-based index to apply (code_action)."},
            "apply": {"type": "boolean", "description": "Apply WorkspaceEdit (default true for rename, false for code_action unless action_title is set)."}
        },
        "required": ["action"]
    })
}

/// Whether a `code_symbols` call will mutate workspace files on disk.
pub fn is_mutating_code_symbols_args(args: &Value) -> bool {
    let action = args.get("action").and_then(Value::as_str).unwrap_or("");
    let apply_explicit = args.get("apply").and_then(Value::as_bool);
    match action {
        "rename" => apply_explicit.unwrap_or(true),
        "code_action" => {
            let has_title = args
                .get("action_title")
                .or_else(|| args.get("actionTitle"))
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
            apply_explicit.unwrap_or(has_title)
        }
        _ => false,
    }
}

/// Execute `code_symbols` using a live LSP server when installed on PATH,
/// seamlessly falling back to pure-Rust AST code intelligence otherwise.
pub fn tool_code_symbols(workspace: &Path, args: &Value) -> (String, bool) {
    let (out, err, _) = tool_code_symbols_with_edits(workspace, FileEditMutex::global(), args);
    (out, err)
}

/// Execute `code_symbols` and return any workspace files modified by `rename`
/// or `code_action` so callers can invalidate read caches and run post-edit hooks.
pub fn tool_code_symbols_with_edits(
    workspace: &Path,
    mutex: &FileEditMutex,
    args: &Value,
) -> (String, bool, Vec<(String, PathBuf)>) {
    execute_code_symbols_inner(workspace, mutex, args, None)
}

/// Execute `code_symbols` against an explicit stdio LSP server command (used by
/// integration tests and custom language-server configurations).
pub fn tool_code_symbols_with_server_command(
    workspace: &Path,
    mutex: &FileEditMutex,
    args: &Value,
    server_bin: &str,
    server_args: &[&str],
) -> (String, bool, Vec<(String, PathBuf)>) {
    let canonical_root = match fs::canonicalize(workspace) {
        Ok(r) => r,
        Err(err) => {
            return (
                format!(
                    "Error: workspace root unavailable ({}): {err}",
                    workspace.display()
                ),
                true,
                Vec::new(),
            )
        }
    };
    let session =
        match LspSession::spawn_command(&canonical_root, server_bin, server_args, "custom") {
            Ok(s) => s,
            Err(err) => {
                return (
                    format!("Error spawning LSP server: {err}"),
                    true,
                    Vec::new(),
                )
            }
        };
    execute_code_symbols_inner(workspace, mutex, args, Some(&session))
}

fn execute_code_symbols_inner(
    workspace: &Path,
    mutex: &FileEditMutex,
    args: &Value,
    explicit_session: Option<&LspSession>,
) -> (String, bool, Vec<(String, PathBuf)>) {
    let Some(action) = args.get("action").and_then(Value::as_str) else {
        return (
            "Error: code_symbols requires action".into(),
            true,
            Vec::new(),
        );
    };
    let canonical_root = match fs::canonicalize(workspace) {
        Ok(r) => r,
        Err(err) => {
            return (
                format!(
                    "Error: workspace root unavailable ({}): {err}",
                    workspace.display()
                ),
                true,
                Vec::new(),
            )
        }
    };
    let raw_path = args
        .get("path")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let line = args.get("line").and_then(Value::as_u64).unwrap_or(1);
    let col = args.get("column").and_then(Value::as_u64).unwrap_or(1);
    let end_line = args.get("end_line").and_then(Value::as_u64).unwrap_or(line);
    let end_col = args
        .get("end_column")
        .and_then(Value::as_u64)
        .unwrap_or(col);
    let query = args.get("query").and_then(Value::as_str).unwrap_or("");

    let resolved_file = match raw_path {
        Some(p) => match resolve_confined_path(workspace, p) {
            Ok(f) => Some(f),
            Err(err) => return (format!("Error: {err}"), true, Vec::new()),
        },
        None => None,
    };

    // Attempt live LSP execution when an explicit or PATH-installed LSP server is available.
    if let Some(ref file) = resolved_file {
        if let Some(lang) = LspLang::from_path(file) {
            let owned_session = if explicit_session.is_none() {
                get_or_spawn_session(&canonical_root, lang)
            } else {
                None
            };
            let session_ref: Option<&LspSession> = explicit_session.or(owned_session.as_deref());
            if let Some(session) = session_ref {
                if let Ok(text) = fs::read_to_string(file) {
                    let since = session.state.0.lock().map(|g| g.diag_epoch).unwrap_or(0);
                    if let Ok(uri) = session.sync_document(file, lang, &text) {
                        if let Some(result) = dispatch_live_lsp_action(
                            workspace,
                            &canonical_root,
                            mutex,
                            session,
                            file,
                            &uri,
                            since,
                            action,
                            line,
                            col,
                            end_line,
                            end_col,
                            query,
                            args,
                        ) {
                            return result;
                        }
                    }
                }
            }
        }
    }

    // Pure-Rust AST fallback when no LSP server is available or LSP returned empty.
    dispatch_ast_fallback(
        workspace,
        &canonical_root,
        mutex,
        resolved_file.as_deref(),
        action,
        line,
        col,
        query,
        args,
    )
}

fn dispatch_live_lsp_action(
    workspace: &Path,
    canonical_root: &Path,
    mutex: &FileEditMutex,
    session: &LspSession,
    file: &Path,
    uri: &str,
    since_epoch: u64,
    action: &str,
    line: u64,
    col: u64,
    end_line: u64,
    end_col: u64,
    query: &str,
    args: &Value,
) -> Option<(String, bool, Vec<(String, PathBuf)>)> {
    let caps = session.capabilities();
    let pos = json!({
        "line": line.saturating_sub(1),
        "character": col.saturating_sub(1)
    });
    match action {
        "diagnostics" => {
            let outcome = match session.pull_document_diagnostics(uri, true) {
                PullDiagOutcome::Pulled => PushWaitOutcome::Updated,
                PullDiagOutcome::Indexing => PushWaitOutcome::Indexing,
                PullDiagOutcome::TimedOut => PushWaitOutcome::TimedOut,
                PullDiagOutcome::Closed => PushWaitOutcome::Closed,
                PullDiagOutcome::Unsupported => {
                    session.wait_push_diagnostics(uri, since_epoch, LSP_REQUEST_TIMEOUT)
                }
            };
            match outcome {
                PushWaitOutcome::Indexing => Some((
                    "LSP server is still indexing; try again shortly (or inspect static checks)."
                        .into(),
                    false,
                    Vec::new(),
                )),
                PushWaitOutcome::Closed => None,
                PushWaitOutcome::Updated | PushWaitOutcome::TimedOut => {
                    let diags = session.cached_diagnostics_for_uri(uri);
                    if diags.is_empty() {
                        if matches!(outcome, PushWaitOutcome::TimedOut) {
                            return Some((
                                "LSP diagnostics timed out before server published fresh results."
                                    .into(),
                                false,
                                Vec::new(),
                            ));
                        }
                        return Some(("No LSP diagnostics reported.".into(), false, Vec::new()));
                    }
                    let rel = workspace_relative_display(canonical_root, file);
                    let lines: Vec<String> = diags
                        .into_iter()
                        .map(|d| {
                            format!("{rel}:{}:{}: [{}] {}", d.line, d.col, d.severity, d.message)
                        })
                        .collect();
                    Some((lines.join("\n"), false, Vec::new()))
                }
            }
        }
        "document_symbol" => {
            if !caps.document_symbol {
                return None;
            }
            if let Ok(res) = session.request(
                "textDocument/documentSymbol",
                json!({"textDocument": {"uri": uri}}),
                LSP_REQUEST_TIMEOUT,
            ) {
                let formatted = format_document_symbols(&res);
                if !formatted.is_empty() {
                    return Some((formatted, false, Vec::new()));
                }
            }
            None
        }
        "goto_definition" => {
            if !caps.definition {
                return None;
            }
            if let Ok(res) = session.request(
                "textDocument/definition",
                json!({"textDocument": {"uri": uri}, "position": pos}),
                LSP_REQUEST_TIMEOUT,
            ) {
                let formatted = format_locations(canonical_root, &res);
                if !formatted.is_empty() {
                    return Some((formatted, false, Vec::new()));
                }
            }
            None
        }
        "references" => {
            if !caps.references {
                return None;
            }
            if let Ok(res) = session.request(
                "textDocument/references",
                json!({
                    "textDocument": {"uri": uri},
                    "position": pos,
                    "context": {"includeDeclaration": true}
                }),
                LSP_REQUEST_TIMEOUT,
            ) {
                let formatted = format_locations(canonical_root, &res);
                if !formatted.is_empty() {
                    return Some((formatted, false, Vec::new()));
                }
            }
            None
        }
        "hover" => {
            if !caps.hover {
                return None;
            }
            if let Ok(res) = session.request(
                "textDocument/hover",
                json!({"textDocument": {"uri": uri}, "position": pos}),
                LSP_REQUEST_TIMEOUT,
            ) {
                let formatted = format_hover(&res);
                if !formatted.is_empty() {
                    return Some((formatted, false, Vec::new()));
                }
            }
            None
        }
        "workspace_symbol" => {
            if !caps.workspace_symbol {
                return None;
            }
            if let Ok(res) = session.request(
                "workspace/symbol",
                json!({"query": query}),
                LSP_REQUEST_TIMEOUT,
            ) {
                let formatted = format_workspace_symbols(canonical_root, &res);
                if !formatted.is_empty() {
                    return Some((formatted, false, Vec::new()));
                }
            }
            None
        }
        "rename" => {
            if !caps.rename {
                return None;
            }
            let new_name = match validate_new_name(args) {
                Ok(n) => n,
                Err(err) => return Some((err, true, Vec::new())),
            };
            let apply = args.get("apply").and_then(Value::as_bool).unwrap_or(true);
            // 1. Optional prepareRename gate (LSP 3.17: only invoke when advertised)
            if caps.prepare_rename {
                match session.request(
                    "textDocument/prepareRename",
                    json!({"textDocument": {"uri": uri}, "position": pos}),
                    LSP_REQUEST_TIMEOUT,
                ) {
                    Ok(Value::Null) => {
                        return Some((
                            "Error: symbol at position cannot be renamed (LSP prepareRename returned null)".into(),
                            true,
                            Vec::new(),
                        ));
                    }
                    Err(err) if !is_lsp_method_unsupported(&err) => {
                        return Some((format!("Error preparing rename: {err}"), true, Vec::new()));
                    }
                    _ => {}
                }
            }
            // 2. Semantic rename returning WorkspaceEdit
            match session.request(
                "textDocument/rename",
                json!({
                    "textDocument": {"uri": uri},
                    "position": pos,
                    "newName": new_name,
                }),
                LSP_REQUEST_TIMEOUT,
            ) {
                Ok(Value::Null) => {
                    Some(("LSP rename returned no edits.".into(), false, Vec::new()))
                }
                Ok(ws_edit) => {
                    match apply_workspace_edit(
                        workspace,
                        canonical_root,
                        mutex,
                        &ws_edit,
                        apply,
                        Some(session),
                    ) {
                        Ok((receipt, touched)) => Some((receipt, false, touched)),
                        Err(err) => Some((
                            format!("Error applying LSP rename WorkspaceEdit: {err}"),
                            true,
                            Vec::new(),
                        )),
                    }
                }
                Err(err) if is_lsp_method_unsupported(&err) => None,
                Err(err) => Some((format!("Error running LSP rename: {err}"), true, Vec::new())),
            }
        }
        "code_action" => {
            if !caps.code_action {
                return None;
            }
            let start_line_0 = line.saturating_sub(1);
            let start_char_0 = col.saturating_sub(1);
            let end_line_0 = end_line.saturating_sub(1).max(start_line_0);
            let end_char_0 = if end_line_0 == start_line_0 {
                end_col.saturating_sub(1).max(start_char_0)
            } else {
                end_col.saturating_sub(1)
            };
            let diags = session.cached_raw_diagnostics(uri, start_line_0, end_line_0);
            let res = match session.request(
                "textDocument/codeAction",
                json!({
                    "textDocument": {"uri": uri},
                    "range": {
                        "start": {"line": start_line_0, "character": start_char_0},
                        "end": {"line": end_line_0, "character": end_char_0}
                    },
                    "context": {"diagnostics": diags}
                }),
                LSP_REQUEST_TIMEOUT,
            ) {
                Ok(v) => v,
                Err(err) if is_lsp_method_unsupported(&err) => return None,
                Err(err) => {
                    return Some((
                        format!("Error querying LSP codeAction: {err}"),
                        true,
                        Vec::new(),
                    ))
                }
            };
            let Some(actions) = res.as_array() else {
                return Some(("(no code actions available)".into(), false, Vec::new()));
            };
            if actions.is_empty() {
                return Some(("(no code actions available)".into(), false, Vec::new()));
            }

            let action_title = args
                .get("action_title")
                .or_else(|| args.get("actionTitle"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let apply_opt = args.get("apply").and_then(Value::as_bool);

            if action_title.is_some() || apply_opt == Some(true) {
                let selected = select_code_action(actions, action_title);
                let Some(chosen) = selected else {
                    return Some((
                        format!(
                            "Error: no matching code action for {:?}. Available:\n{}",
                            action_title.unwrap_or(""),
                            format_code_actions(actions)
                        ),
                        true,
                        Vec::new(),
                    ));
                };
                let title = chosen
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("(untitled)");
                let mut resolved_action = chosen.clone();
                if resolved_action.get("edit").is_none_or(Value::is_null)
                    && caps.code_action_resolve
                {
                    if let Ok(resolved) = session.request(
                        "codeAction/resolve",
                        resolved_action.clone(),
                        LSP_REQUEST_TIMEOUT,
                    ) {
                        if resolved.is_object() {
                            resolved_action = resolved;
                        }
                    }
                }
                if let Some(ws_edit) = resolved_action.get("edit").filter(|e| !e.is_null()) {
                    let do_apply = apply_opt.unwrap_or(true);
                    return match apply_workspace_edit(
                        workspace,
                        canonical_root,
                        mutex,
                        ws_edit,
                        do_apply,
                        Some(session),
                    ) {
                        Ok((receipt, touched)) => {
                            Some((format!("Code action `{title}`:\n{receipt}"), false, touched))
                        }
                        Err(err) => Some((
                            format!("Error applying code action `{title}`: {err}"),
                            true,
                            Vec::new(),
                        )),
                    };
                }
                return Some((
                    format!(
                        "Code action `{title}` carries a server command without a client WorkspaceEdit."
                    ),
                    false,
                    Vec::new(),
                ));
            }

            Some((format_code_actions(actions), false, Vec::new()))
        }
        "call_hierarchy_incoming" | "call_hierarchy_outgoing" => {
            if !caps.call_hierarchy {
                return None;
            }
            let prep = match session.request(
                "textDocument/prepareCallHierarchy",
                json!({"textDocument": {"uri": uri}, "position": pos}),
                LSP_REQUEST_TIMEOUT,
            ) {
                Ok(v) => v,
                Err(_) => return None,
            };
            let item = match &prep {
                Value::Array(arr) => arr.first().cloned(),
                Value::Object(_) => Some(prep),
                _ => None,
            };
            let Some(item) = item else {
                return Some((
                    "(no call hierarchy item at position)".into(),
                    false,
                    Vec::new(),
                ));
            };
            if action == "call_hierarchy_incoming" {
                if let Ok(calls) = session.request(
                    "callHierarchy/incomingCalls",
                    json!({"item": item}),
                    LSP_REQUEST_TIMEOUT,
                ) {
                    return Some((
                        format_incoming_calls(canonical_root, &calls),
                        false,
                        Vec::new(),
                    ));
                }
            } else if let Ok(calls) = session.request(
                "callHierarchy/outgoingCalls",
                json!({"item": item}),
                LSP_REQUEST_TIMEOUT,
            ) {
                return Some((
                    format_outgoing_calls(canonical_root, &calls),
                    false,
                    Vec::new(),
                ));
            }
            None
        }
        _ => None,
    }
}

fn is_lsp_method_unsupported(err: &str) -> bool {
    err.contains("-32601")
        || err.to_ascii_lowercase().contains("method not found")
        || err.to_ascii_lowercase().contains("not supported")
}

fn validate_new_name(args: &Value) -> Result<String, String> {
    let raw = args
        .get("new_name")
        .or_else(|| args.get("newName"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Error: rename requires non-empty new_name".to_owned())?;
    if !raw
        .chars()
        .all(|c| c.is_alphanumeric() || c == '_' || c == '$')
    {
        return Err(format!(
            "Error: rename new_name {raw:?} is not a valid identifier"
        ));
    }
    Ok(raw.to_owned())
}

fn select_code_action<'a>(actions: &'a [Value], action_title: Option<&str>) -> Option<&'a Value> {
    if let Some(title) = action_title {
        if let Ok(idx) = title.parse::<usize>() {
            if idx >= 1 && idx <= actions.len() {
                return actions.get(idx - 1);
            }
        }
        if let Some(exact) = actions
            .iter()
            .find(|a| a.get("title").and_then(Value::as_str) == Some(title))
        {
            return Some(exact);
        }
        let lower = title.to_ascii_lowercase();
        if let Some(ci) = actions.iter().find(|a| {
            a.get("title")
                .and_then(Value::as_str)
                .is_some_and(|t| t.to_ascii_lowercase().contains(&lower))
        }) {
            return Some(ci);
        }
        return None;
    }
    actions
        .iter()
        .find(|a| a.get("isPreferred").and_then(Value::as_bool) == Some(true))
        .or_else(|| {
            actions
                .iter()
                .find(|a| a.get("edit").is_some_and(|e| !e.is_null()))
        })
        .or_else(|| actions.first())
}

fn format_code_actions(actions: &[Value]) -> String {
    let mut lines = Vec::with_capacity(actions.len());
    for (idx, item) in actions.iter().enumerate() {
        let title = item
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("(untitled)");
        let kind = item.get("kind").and_then(Value::as_str).unwrap_or("action");
        let preferred = if item.get("isPreferred").and_then(Value::as_bool) == Some(true) {
            " [preferred]"
        } else {
            ""
        };
        let has_edit = if item.get("edit").is_some_and(|e| !e.is_null()) {
            " [edit]"
        } else {
            ""
        };
        lines.push(format!(
            "{}. [{kind}] {title}{preferred}{has_edit}",
            idx + 1
        ));
    }
    lines.join("\n")
}

fn format_incoming_calls(canonical_root: &Path, val: &Value) -> String {
    let Some(arr) = val.as_array() else {
        return "(no incoming calls)".into();
    };
    if arr.is_empty() {
        return "(no incoming calls)".into();
    }
    let mut lines = Vec::with_capacity(arr.len());
    for item in arr {
        let name = item
            .pointer("/from/name")
            .and_then(Value::as_str)
            .unwrap_or("?");
        let uri = item
            .pointer("/from/uri")
            .and_then(Value::as_str)
            .unwrap_or("");
        let line = item
            .pointer("/from/selectionRange/start/line")
            .or_else(|| item.pointer("/from/range/start/line"))
            .and_then(Value::as_u64)
            .unwrap_or(0)
            + 1;
        let col = item
            .pointer("/from/selectionRange/start/character")
            .or_else(|| item.pointer("/from/range/start/character"))
            .and_then(Value::as_u64)
            .unwrap_or(0)
            + 1;
        let call_lines: Vec<String> = item
            .get("fromRanges")
            .and_then(Value::as_array)
            .map(|ranges| {
                ranges
                    .iter()
                    .filter_map(|r| r.pointer("/start/line").and_then(Value::as_u64))
                    .map(|l| format!("L{}", l + 1))
                    .collect()
            })
            .unwrap_or_default();
        let rel = file_uri_to_rel(canonical_root, uri);
        if call_lines.is_empty() {
            lines.push(format!("{rel}:{line}:{col} {name}"));
        } else {
            lines.push(format!(
                "{rel}:{line}:{col} {name} (calls at {})",
                call_lines.join(", ")
            ));
        }
    }
    lines.join("\n")
}

fn format_outgoing_calls(canonical_root: &Path, val: &Value) -> String {
    let Some(arr) = val.as_array() else {
        return "(no outgoing calls)".into();
    };
    if arr.is_empty() {
        return "(no outgoing calls)".into();
    }
    let mut lines = Vec::with_capacity(arr.len());
    for item in arr {
        let name = item
            .pointer("/to/name")
            .and_then(Value::as_str)
            .unwrap_or("?");
        let uri = item
            .pointer("/to/uri")
            .and_then(Value::as_str)
            .unwrap_or("");
        let line = item
            .pointer("/to/selectionRange/start/line")
            .or_else(|| item.pointer("/to/range/start/line"))
            .and_then(Value::as_u64)
            .unwrap_or(0)
            + 1;
        let col = item
            .pointer("/to/selectionRange/start/character")
            .or_else(|| item.pointer("/to/range/start/character"))
            .and_then(Value::as_u64)
            .unwrap_or(0)
            + 1;
        let call_lines: Vec<String> = item
            .get("fromRanges")
            .and_then(Value::as_array)
            .map(|ranges| {
                ranges
                    .iter()
                    .filter_map(|r| r.pointer("/start/line").and_then(Value::as_u64))
                    .map(|l| format!("L{}", l + 1))
                    .collect()
            })
            .unwrap_or_default();
        let rel = file_uri_to_rel(canonical_root, uri);
        if call_lines.is_empty() {
            lines.push(format!("{rel}:{line}:{col} {name}"));
        } else {
            lines.push(format!(
                "{rel}:{line}:{col} {name} (called at {})",
                call_lines.join(", ")
            ));
        }
    }
    lines.join("\n")
}

// ── Pure-Rust AST Code Intelligence Fallback ─────────────────────────────────

fn dispatch_ast_fallback(
    workspace: &Path,
    canonical_root: &Path,
    mutex: &FileEditMutex,
    resolved_file: Option<&Path>,
    action: &str,
    line: u64,
    col: u64,
    query: &str,
    args: &Value,
) -> (String, bool, Vec<(String, PathBuf)>) {
    match action {
        "document_symbol" => {
            let Some(file) = resolved_file else {
                return (
                    "Error: document_symbol requires path".into(),
                    true,
                    Vec::new(),
                );
            };
            let Ok(text) = fs::read_to_string(file) else {
                return ("Error: unable to read file".into(), true, Vec::new());
            };
            let Some(lang) = Language::from_path(file) else {
                return (
                    "(unsupported file extension for AST symbols)".into(),
                    false,
                    Vec::new(),
                );
            };
            let parsed = parse_file(&text, lang);
            if parsed.symbols.is_empty() {
                return ("(no symbols found)".into(), false, Vec::new());
            }
            let lines: Vec<String> = parsed
                .symbols
                .iter()
                .map(|s| {
                    let indent = if s.parent.is_some() { "  " } else { "" };
                    let span = if s.end_line > s.start_line {
                        format!("L{}-L{}", s.start_line, s.end_line)
                    } else {
                        format!("L{}", s.start_line)
                    };
                    format!(
                        "{indent}{span}: [{}] {} — {}",
                        s.kind.label(),
                        s.qualified_name,
                        s.signature
                    )
                })
                .collect();
            (lines.join("\n"), false, Vec::new())
        }
        "workspace_symbol" => {
            let needle = query.trim();
            if needle.is_empty() {
                return (
                    "Error: workspace_symbol requires non-empty query".into(),
                    true,
                    Vec::new(),
                );
            }
            let needle_lower = needle.to_ascii_lowercase();
            let indexed = index_workspace_ast(canonical_root, canonical_root, None);
            let mut exact = Vec::new();
            let mut partial = Vec::new();
            for entry in &indexed {
                for sym in &entry.parsed.symbols {
                    let name_l = sym.name.to_ascii_lowercase();
                    let qname_l = sym.qualified_name.to_ascii_lowercase();
                    if name_l == needle_lower || qname_l == needle_lower {
                        exact.push(format!(
                            "{}:{}: [{}] {} — {}",
                            entry.rel,
                            sym.start_line,
                            sym.kind.label(),
                            sym.qualified_name,
                            sym.signature
                        ));
                    } else if name_l.contains(&needle_lower) || qname_l.contains(&needle_lower) {
                        partial.push(format!(
                            "{}:{}: [{}] {} — {}",
                            entry.rel,
                            sym.start_line,
                            sym.kind.label(),
                            sym.qualified_name,
                            sym.signature
                        ));
                    }
                }
            }
            exact.extend(partial);
            if exact.is_empty() {
                return (
                    format!("(no workspace symbols matching {needle:?})"),
                    false,
                    Vec::new(),
                );
            }
            (exact.join("\n"), false, Vec::new())
        }
        "goto_definition" => {
            let needle = resolve_target_ident(resolved_file, line as usize, col as usize, query);
            if needle.is_empty() {
                return (
                    "Error: goto_definition requires query or a valid file/line/column identifier"
                        .into(),
                    true,
                    Vec::new(),
                );
            }
            let indexed = index_workspace_ast(canonical_root, canonical_root, None);
            let focus_rel = resolved_file.map(|f| workspace_relative_display(canonical_root, f));
            let mut same_file = Vec::new();
            let mut other_files = Vec::new();
            for entry in &indexed {
                for sym in &entry.parsed.symbols {
                    if sym.name == needle || sym.qualified_name == needle {
                        let row = format!(
                            "{}:{}:{} [{}] {} — {}",
                            entry.rel,
                            sym.name_line,
                            sym.name_col,
                            sym.kind.label(),
                            sym.qualified_name,
                            sym.signature
                        );
                        if focus_rel.as_deref() == Some(entry.rel.as_str()) {
                            same_file.push(row);
                        } else {
                            other_files.push(row);
                        }
                    }
                }
            }
            same_file.extend(other_files);
            if same_file.is_empty() {
                return (
                    format!("(no definition found for {needle:?})"),
                    false,
                    Vec::new(),
                );
            }
            (same_file.join("\n"), false, Vec::new())
        }
        "references" => {
            let needle = resolve_target_ident(resolved_file, line as usize, col as usize, query);
            if needle.is_empty() {
                return (
                    "Error: references requires query or a valid file/line/column identifier"
                        .into(),
                    true,
                    Vec::new(),
                );
            }
            let target_lang = resolved_file.and_then(Language::from_path);
            let indexed = index_workspace_ast(canonical_root, canonical_root, None);
            let mut hits = Vec::new();
            for entry in &indexed {
                if let Some(lang) = target_lang {
                    if !lang.same_family(entry.parsed.language) {
                        continue;
                    }
                }
                let src_lines: Vec<&str> = entry.source.lines().collect();
                for occ in &entry.parsed.references {
                    if occ.name == needle {
                        let preview = src_lines
                            .get(occ.line.saturating_sub(1))
                            .copied()
                            .unwrap_or("")
                            .trim();
                        hits.push(format!("{}:{}:{}: {preview}", entry.rel, occ.line, occ.col));
                    }
                }
            }
            if hits.is_empty() {
                return (
                    format!("(no references found for {needle:?})"),
                    false,
                    Vec::new(),
                );
            }
            (hits.join("\n"), false, Vec::new())
        }
        "hover" => {
            let Some(file) = resolved_file else {
                return ("Error: hover requires path".into(), true, Vec::new());
            };
            let needle = resolve_target_ident(Some(file), line as usize, col as usize, query);
            if needle.is_empty() {
                return ("(no symbol under cursor)".into(), false, Vec::new());
            }
            let indexed = index_workspace_ast(canonical_root, canonical_root, None);
            let focus_rel = workspace_relative_display(canonical_root, file);
            let mut matches: Vec<(&IndexedSourceFile, &SymbolNode)> = Vec::new();
            for entry in &indexed {
                for sym in &entry.parsed.symbols {
                    if sym.name == needle || sym.qualified_name == needle {
                        matches.push((entry, sym));
                    }
                }
            }
            matches.sort_by_key(|(e, _)| if e.rel == focus_rel { 0 } else { 1 });
            if let Some((entry, sym)) = matches.first() {
                let mut out = format!(
                    "Symbol `{}` ({}:L{}-L{})\n{}",
                    sym.qualified_name, entry.rel, sym.start_line, sym.end_line, sym.signature
                );
                if let Some(doc) =
                    extract_doc_comment(&entry.source, sym.start_line, entry.parsed.language)
                {
                    out.push_str("\n\n");
                    out.push_str(&doc);
                }
                return (out, false, Vec::new());
            }
            (
                format!("Symbol `{needle}` (no AST definition found in workspace)"),
                false,
                Vec::new(),
            )
        }
        "rename" => {
            let new_name = match validate_new_name(args) {
                Ok(n) => n,
                Err(err) => return (err, true, Vec::new()),
            };
            let apply = args.get("apply").and_then(Value::as_bool).unwrap_or(true);
            let Some(file) = resolved_file else {
                return ("Error: rename requires path".into(), true, Vec::new());
            };
            let Ok(text) = fs::read_to_string(file) else {
                return (
                    "Error: unable to read target file for rename".into(),
                    true,
                    Vec::new(),
                );
            };
            let Some(lang) = Language::from_path(file) else {
                return (
                    "Error: unsupported language for AST fallback rename".into(),
                    true,
                    Vec::new(),
                );
            };
            let parsed = parse_file(&text, lang);
            let occ_at_cursor = parsed.ident_at(line as usize, col as usize);
            let old_name = if let Some(occ) = occ_at_cursor {
                occ.name.clone()
            } else if !query.trim().is_empty() {
                query.trim().to_owned()
            } else {
                return (
                    "Error: rename requires a valid identifier at (line, column) or query".into(),
                    true,
                    Vec::new(),
                );
            };
            if old_name == new_name {
                return (
                    "Symbol already has that name; no edits required.".into(),
                    false,
                    Vec::new(),
                );
            }

            // Determine whether target is a function-local variable (restrict to enclosing callable)
            // or a file/workspace-level symbol (update all AST occurrences in compatible workspace files).
            let is_defined_symbol = parsed.symbols.iter().any(|s| s.name == old_name);
            let local_scope_range: Option<(usize, usize)> = if !is_defined_symbol {
                occ_at_cursor
                    .and_then(|occ| parsed.enclosing_symbol(occ.start_byte))
                    .filter(|sym| sym.kind.is_callable())
                    .map(|sym| (sym.start_byte, sym.end_byte))
            } else {
                None
            };

            let mut changes_map = Map::new();
            if let Some((scope_start, scope_end)) = local_scope_range {
                let edits: Vec<Value> = parsed
                    .references
                    .iter()
                    .filter(|r| {
                        r.name == old_name && r.start_byte >= scope_start && r.end_byte <= scope_end
                    })
                    .map(|r| {
                        let (sl, sc) = byte_offset_to_lsp_pos(&text, r.start_byte);
                        let (el, ec) = byte_offset_to_lsp_pos(&text, r.end_byte);
                        json!({
                            "range": {
                                "start": {"line": sl, "character": sc},
                                "end": {"line": el, "character": ec}
                            },
                            "newText": new_name
                        })
                    })
                    .collect();
                if !edits.is_empty() {
                    changes_map.insert(path_to_file_uri(file), Value::Array(edits));
                }
            } else {
                let indexed = index_workspace_ast(canonical_root, canonical_root, None);
                for entry in &indexed {
                    if !lang.same_family(entry.parsed.language) {
                        continue;
                    }
                    let edits: Vec<Value> = entry
                        .parsed
                        .references
                        .iter()
                        .filter(|r| r.name == old_name)
                        .map(|r| {
                            let (sl, sc) = byte_offset_to_lsp_pos(&entry.source, r.start_byte);
                            let (el, ec) = byte_offset_to_lsp_pos(&entry.source, r.end_byte);
                            json!({
                                "range": {
                                    "start": {"line": sl, "character": sc},
                                    "end": {"line": el, "character": ec}
                                },
                                "newText": new_name
                            })
                        })
                        .collect();
                    if !edits.is_empty() {
                        changes_map.insert(path_to_file_uri(&entry.path), Value::Array(edits));
                    }
                }
            }

            if changes_map.is_empty() {
                return (
                    format!("(no AST occurrences found for {old_name:?})"),
                    false,
                    Vec::new(),
                );
            }
            let ws_edit = json!({"changes": changes_map});
            match apply_workspace_edit(workspace, canonical_root, mutex, &ws_edit, apply, None) {
                Ok((receipt, touched)) => (
                    format!("AST-scoped rename `{old_name}` -> `{new_name}`:\n{receipt}"),
                    false,
                    touched,
                ),
                Err(err) => (
                    format!("Error applying AST rename: {err}"),
                    true,
                    Vec::new(),
                ),
            }
        }
        "code_action" => {
            if let Some(file) = resolved_file {
                let rel = workspace_relative_display(canonical_root, file);
                return (
                    format!("No LSP server active for code_action on {rel}."),
                    false,
                    Vec::new(),
                );
            }
            (
                "Error: code_action requires path and line".into(),
                true,
                Vec::new(),
            )
        }
        "call_hierarchy_incoming" => {
            let indexed = index_workspace_ast(canonical_root, canonical_root, None);
            let Some((target_rel, target_sym, target_lang)) = resolve_call_hierarchy_target(
                canonical_root,
                &indexed,
                resolved_file,
                line as usize,
                col as usize,
                query,
            ) else {
                return (
                    "Error: call_hierarchy_incoming could not locate a target symbol at position or query"
                        .into(),
                    true,
                    Vec::new(),
                );
            };
            let mut callers: Vec<String> = Vec::new();
            for entry in &indexed {
                if !target_lang.same_family(entry.parsed.language) {
                    continue;
                }
                for occ in &entry.parsed.references {
                    if !occ.is_call || occ.name != target_sym.name {
                        continue;
                    }
                    // Exclude the declaration header itself
                    if entry.rel == target_rel
                        && occ.line == target_sym.name_line
                        && occ.col == target_sym.name_col
                    {
                        continue;
                    }
                    if let Some(caller) = entry.parsed.enclosing_symbol(occ.start_byte) {
                        callers.push(format!(
                            "{}:{}:{} {} (calls `{}` at L{}:{})",
                            entry.rel,
                            caller.name_line,
                            caller.name_col,
                            caller.qualified_name,
                            target_sym.name,
                            occ.line,
                            occ.col
                        ));
                    } else {
                        callers.push(format!(
                            "{}:{}:{} <module> (calls `{}` at L{}:{})",
                            entry.rel, occ.line, occ.col, target_sym.name, occ.line, occ.col
                        ));
                    }
                }
            }
            if callers.is_empty() {
                return (
                    format!(
                        "(no incoming calls found for `{}`)",
                        target_sym.qualified_name
                    ),
                    false,
                    Vec::new(),
                );
            }
            (callers.join("\n"), false, Vec::new())
        }
        "call_hierarchy_outgoing" => {
            let indexed = index_workspace_ast(canonical_root, canonical_root, None);
            let Some((target_rel, target_sym, target_lang)) = resolve_call_hierarchy_target(
                canonical_root,
                &indexed,
                resolved_file,
                line as usize,
                col as usize,
                query,
            ) else {
                return (
                    "Error: call_hierarchy_outgoing could not locate a target symbol at position or query"
                        .into(),
                    true,
                    Vec::new(),
                );
            };
            let Some(owner_entry) = indexed.iter().find(|e| e.rel == target_rel) else {
                return ("(target file not indexed)".into(), false, Vec::new());
            };
            // Build workspace definition lookup for resolving callees
            let mut defs_by_name: BTreeMap<&str, Vec<(&str, &SymbolNode)>> = BTreeMap::new();
            for entry in &indexed {
                if !target_lang.same_family(entry.parsed.language) {
                    continue;
                }
                for sym in &entry.parsed.symbols {
                    defs_by_name
                        .entry(sym.name.as_str())
                        .or_default()
                        .push((entry.rel.as_str(), sym));
                }
            }
            let mut outgoing = Vec::new();
            let mut seen_sites: BTreeSet<(String, usize, usize)> = BTreeSet::new();
            for occ in &owner_entry.parsed.references {
                if !occ.is_call {
                    continue;
                }
                if occ.start_byte < target_sym.start_byte || occ.end_byte > target_sym.end_byte {
                    continue;
                }
                if occ.line == target_sym.name_line && occ.col == target_sym.name_col {
                    continue;
                }
                if !seen_sites.insert((occ.name.clone(), occ.line, occ.col)) {
                    continue;
                }
                if let Some(chosen) = defs_by_name.get(occ.name.as_str()).and_then(|defs| {
                    defs.iter()
                        .find(|(r, _)| *r == target_rel)
                        .or_else(|| defs.first())
                        .copied()
                }) {
                    outgoing.push(format!(
                        "{}:{}:{} {} (called at {target_rel}:L{}:{})",
                        chosen.0,
                        chosen.1.name_line,
                        chosen.1.name_col,
                        chosen.1.qualified_name,
                        occ.line,
                        occ.col
                    ));
                } else {
                    outgoing.push(format!(
                        "<external> {} (called at {target_rel}:L{}:{})",
                        occ.name, occ.line, occ.col
                    ));
                }
            }
            if outgoing.is_empty() {
                return (
                    format!(
                        "(no outgoing calls found inside `{}`)",
                        target_sym.qualified_name
                    ),
                    false,
                    Vec::new(),
                );
            }
            (outgoing.join("\n"), false, Vec::new())
        }
        "diagnostics" => {
            if let Some(file) = resolved_file {
                if let Ok(bytes) = fs::read(file) {
                    if !looks_binary(&bytes) {
                        if let Ok(text) = String::from_utf8(bytes) {
                            let rel = workspace_relative_display(canonical_root, file);
                            if let Some(cfg_diag) = config_syntax_diagnostics(file, &rel, &text) {
                                return (cfg_diag, false, Vec::new());
                            }
                            let ast_diags = check_syntax_for_path(file, &text);
                            if !ast_diags.is_empty() {
                                return (
                                    format_ast_syntax_diagnostics(&rel, &ast_diags),
                                    false,
                                    Vec::new(),
                                );
                            }
                            if let Some(native_diag) =
                                native_cold_syntax_diagnostics(canonical_root, file, &rel, &text)
                            {
                                return (native_diag, false, Vec::new());
                            }
                        }
                    }
                }
            }
            (
                "No LSP server active for this file type (static checks clean).".into(),
                false,
                Vec::new(),
            )
        }
        other => (
            format!("Error: unknown code_symbols action {other:?}"),
            true,
            Vec::new(),
        ),
    }
}

fn resolve_target_ident(
    resolved_file: Option<&Path>,
    line: usize,
    col: usize,
    query: &str,
) -> String {
    if !query.trim().is_empty() {
        return query.trim().to_owned();
    }
    let Some(file) = resolved_file else {
        return String::new();
    };
    if let (Ok(text), Some(lang)) = (fs::read_to_string(file), Language::from_path(file)) {
        let parsed = parse_file(&text, lang);
        if let Some(occ) = parsed.ident_at(line, col) {
            return occ.name.clone();
        }
    }
    extract_ident_at(file, line, col).unwrap_or_default()
}

fn resolve_call_hierarchy_target<'a>(
    canonical_root: &Path,
    indexed: &'a [IndexedSourceFile],
    resolved_file: Option<&Path>,
    line: usize,
    col: usize,
    query: &str,
) -> Option<(String, &'a SymbolNode, Language)> {
    if let Some(file) = resolved_file {
        let rel = workspace_relative_display(canonical_root, file);
        if let Some(entry) = indexed.iter().find(|e| e.rel == rel) {
            // If cursor sits on an identifier matching a defined symbol, prefer that symbol;
            // otherwise select the enclosing callable symbol at `line`.
            if let Some(occ) = entry.parsed.ident_at(line, col) {
                if let Some(sym) = entry
                    .parsed
                    .symbols
                    .iter()
                    .find(|s| s.name == occ.name && s.name_line == occ.line)
                {
                    return Some((entry.rel.clone(), sym, entry.parsed.language));
                }
                if let Some(sym) = entry.parsed.symbols.iter().find(|s| s.name == occ.name) {
                    return Some((entry.rel.clone(), sym, entry.parsed.language));
                }
                // Check cross-file definition matching cursor identifier
                for other in indexed {
                    if entry.parsed.language.same_family(other.parsed.language) {
                        if let Some(sym) = other.parsed.symbols.iter().find(|s| s.name == occ.name)
                        {
                            return Some((other.rel.clone(), sym, other.parsed.language));
                        }
                    }
                }
            }
            if let Some(sym) = entry.parsed.symbol_at_line(line) {
                return Some((entry.rel.clone(), sym, entry.parsed.language));
            }
        }
    }
    let needle = query.trim();
    if !needle.is_empty() {
        for entry in indexed {
            if let Some(sym) = entry
                .parsed
                .symbols
                .iter()
                .find(|s| s.name == needle || s.qualified_name == needle)
            {
                return Some((entry.rel.clone(), sym, entry.parsed.language));
            }
        }
    }
    None
}

fn extract_ident_at(path: &Path, line: usize, col: usize) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    let target_line = text.lines().nth(line.saturating_sub(1))?;
    let chars: Vec<char> = target_line.chars().collect();
    if chars.is_empty() {
        return None;
    }
    let idx = col.saturating_sub(1).min(chars.len() - 1);
    let is_id = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '$';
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
    for loc in items {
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
    for item in arr {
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
    fn code_symbols_fallback_handles_document_symbol_goto_def_references_rename_and_call_hierarchy()
    {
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
            "class WidgetManager:\n    pass\n\ndef compute_total(items):\n    # WidgetManager in comment must stay untouched\n    label = \"WidgetManager\"\n    return WidgetManager()\n\ndef entry_point():\n    return compute_total([1, 2])\n",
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
            &json!({"action": "references", "path": "src/sample.py", "line": 7, "column": 15}),
        );
        assert!(!err2, "{refs}");
        assert!(refs.contains("src/sample.py:1:"), "{refs}");
        assert!(refs.contains("src/sample.py:7:"), "{refs}");
        assert!(
            !refs.contains("src/sample.py:5:"),
            "comment must be ignored: {refs}"
        );
        assert!(
            !refs.contains("src/sample.py:6:"),
            "string must be ignored: {refs}"
        );

        // Pure-Rust AST call hierarchy
        let (inc, inc_err) = tool_code_symbols(
            &ws,
            &json!({"action": "call_hierarchy_incoming", "path": "src/sample.py", "line": 4, "column": 6}),
        );
        assert!(!inc_err, "{inc}");
        assert!(
            inc.contains("entry_point"),
            "expected entry_point caller: {inc}"
        );

        let (outg, outg_err) = tool_code_symbols(
            &ws,
            &json!({"action": "call_hierarchy_outgoing", "path": "src/sample.py", "line": 9, "column": 5}),
        );
        assert!(!outg_err, "{outg}");
        assert!(
            outg.contains("compute_total"),
            "expected compute_total callee: {outg}"
        );

        // Pure-Rust AST-scoped rename (dry-run then apply) — must NOT corrupt comment or string literal!
        let (dry, dry_err) = tool_code_symbols(
            &ws,
            &json!({"action": "rename", "path": "src/sample.py", "line": 1, "column": 7, "new_name": "GadgetManager", "apply": false}),
        );
        assert!(!dry_err, "{dry}");
        assert!(dry.contains("[dry-run]"), "{dry}");
        assert!(fs::read_to_string(ws.join("src/sample.py"))
            .unwrap()
            .contains("class WidgetManager:"));

        let (ren, ren_err) = tool_code_symbols(
            &ws,
            &json!({"action": "rename", "path": "src/sample.py", "line": 1, "column": 7, "new_name": "GadgetManager"}),
        );
        assert!(!ren_err, "{ren}");
        let after = fs::read_to_string(ws.join("src/sample.py")).unwrap();
        assert!(after.contains("class GadgetManager:"), "{after}");
        assert!(after.contains("return GadgetManager()"), "{after}");
        assert!(
            after.contains("# WidgetManager in comment"),
            "comment must not be corrupted by AST rename: {after}"
        );
        assert!(
            after.contains("\"WidgetManager\""),
            "string literal must not be corrupted by AST rename: {after}"
        );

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
      send_msg '{{"jsonrpc":"2.0","id":2,"method":"window/workDoneProgress/create","params":{{"token":"t1"}}}}'
      send_msg '{{"jsonrpc":"2.0","id":2,"result":[{{"uri":"file://{file_uri}","range":{{"start":{{"line":0,"character":3}},"end":{{"line":0,"character":9}}}}}}]}}'
      ;;
    *'"method":"shutdown"'*)
      send_msg '{{"jsonrpc":"2.0","id":3,"result":null}}'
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

        // The mock logs each inbound frame before replying. Its shutdown
        // acknowledgement proves it consumed all earlier client replies
        // before dropping the session kills the child.
        sess.request("shutdown", Value::Null, LSP_REQUEST_TIMEOUT)
            .expect("mock server acknowledged shutdown");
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
        let null_replies = log
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).expect("valid LSP transcript"))
            .filter(|msg| msg["id"] == 2 && msg.get("result") == Some(&Value::Null))
            .count();
        assert_eq!(
            null_replies, 2,
            "client must answer client/registerCapability & workDoneProgress/create with null: {log}"
        );

        let _ = fs::remove_dir_all(&ws);
    }

    #[cfg(unix)]
    #[test]
    fn run_program_with_stdin_timeout_detaches_grandchild_pipe_readers() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("tofu-lsp-gc-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        let gp = dir.join("grandchild.pid");
        let script = format!(
            "sleep 4 & echo $! > '{}'.tmp && mv '{}'.tmp '{}'; exec sleep 4",
            gp.display(),
            gp.display(),
            gp.display()
        );
        let dir_worker = dir.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = thread::spawn(move || {
            let res = run_program_with_stdin_timeout(
                Path::new("/bin/sh"),
                &["-c".to_owned(), script],
                &dir_worker,
                &BTreeMap::new(),
                b"hello",
                Duration::from_millis(60),
            );
            let _ = tx.send(res);
        });
        let received = rx.recv_timeout(Duration::from_millis(1200));
        if let Ok(raw) = fs::read_to_string(&gp) {
            let pid = raw.trim();
            if !pid.is_empty() {
                let _ = Command::new("kill").args(["-9", pid]).status();
            }
        }
        let _ = fs::remove_dir_all(&dir);
        match received {
            Ok(res) => {
                let _ = handle.join();
                assert!(res.is_none(), "expected None on timeout, got {res:?}");
            }
            Err(_) => {
                drop(handle);
                panic!("run_program_with_stdin_timeout hung waiting on grandchild pipe reader");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn run_program_with_stdin_timeout_returns_output_on_normal_exit() {
        let res = run_program_with_stdin_timeout(
            Path::new("/bin/cat"),
            &[],
            Path::new("/"),
            &BTreeMap::new(),
            b"ok-line\n",
            Duration::from_secs(2),
        )
        .expect("cat completes");
        assert_eq!(res, (0, "ok-line\n".to_owned(), String::new()));
    }

    #[test]
    fn pycheck_cache_dir_is_unique_private_and_raii_cleaned() {
        let dir_a = create_pycheck_cache_dir().expect("create pycheck dir a");
        let dir_b = create_pycheck_cache_dir().expect("create pycheck dir b");
        let path_a: PathBuf = AsRef::<Path>::as_ref(&dir_a).to_path_buf();
        let path_b: PathBuf = AsRef::<Path>::as_ref(&dir_b).to_path_buf();
        let pid_tag = format!("tofu-pycheck-{}-", std::process::id());
        let name_a = path_a.file_name().and_then(|s| s.to_str()).unwrap_or("");
        assert_ne!(path_a, path_b);
        assert!(path_a.is_dir());
        assert!(
            !name_a.starts_with(&pid_tag),
            "name must not be pid-based: {name_a}"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(fs::symlink_metadata(&path_a).unwrap().mode() & 0o777, 0o700);
        }
        drop(dir_a);
        drop(dir_b);
        assert!(!path_a.exists());
        assert!(!path_b.exists());
    }

    struct BoundedRepeatReader {
        pattern: Vec<u8>,
        pos: usize,
        limit: usize,
        chunk: usize,
        buf: Vec<u8>,
        consumed: usize,
    }

    impl BoundedRepeatReader {
        fn new(pattern: &[u8], limit: usize, chunk: usize) -> Self {
            Self {
                pattern: pattern.to_vec(),
                pos: 0,
                limit,
                chunk,
                buf: Vec::new(),
                consumed: 0,
            }
        }
    }

    impl Read for BoundedRepeatReader {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            let avail = self.fill_buf()?;
            let n = avail.len().min(out.len());
            out[..n].copy_from_slice(&avail[..n]);
            self.consume(n);
            Ok(n)
        }
    }

    impl BufRead for BoundedRepeatReader {
        fn fill_buf(&mut self) -> io::Result<&[u8]> {
            if self.pos >= self.buf.len() {
                self.buf.clear();
                self.pos = 0;
                let remaining = self.limit.saturating_sub(self.consumed);
                if remaining > 0 {
                    let produce = remaining.min(self.chunk);
                    self.buf.reserve(produce);
                    for i in 0..produce {
                        let idx = (self.consumed + i) % self.pattern.len();
                        self.buf.push(self.pattern[idx]);
                    }
                }
            }
            Ok(&self.buf[self.pos..])
        }

        fn consume(&mut self, amt: usize) {
            self.pos += amt;
            self.consumed += amt;
        }
    }

    struct InterruptOnceReader {
        data: Vec<u8>,
        pos: usize,
        interrupted_header: bool,
        interrupted_body: bool,
        body_start: usize,
    }

    impl Read for InterruptOnceReader {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            if !self.interrupted_header && self.pos > 0 && self.pos < self.body_start {
                self.interrupted_header = true;
                return Err(io::Error::new(io::ErrorKind::Interrupted, "retry header"));
            }
            if !self.interrupted_body && self.pos > self.body_start {
                self.interrupted_body = true;
                return Err(io::Error::new(io::ErrorKind::Interrupted, "retry body"));
            }
            let remaining = self.data.len().saturating_sub(self.pos);
            let n = remaining.min(out.len()).min(3);
            out[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }

    #[test]
    fn read_lsp_frame_parses_valid_and_identical_duplicate_headers_and_retries_eintr() {
        let mut cursor = io::Cursor::new(
            b"Content-Length: 11\r\nContent-Type: application/vscode-jsonrpc; charset=utf-8\r\n\r\n{\"ok\":true}Content-Length: 2\r\nContent-Length: 2\r\n\r\n{}".as_slice(),
        );
        assert_eq!(
            read_lsp_frame(&mut cursor).expect("first frame"),
            Some(br#"{"ok":true}"#.to_vec())
        );
        assert_eq!(
            read_lsp_frame(&mut cursor).expect("second frame with identical duplicate CL"),
            Some(b"{}".to_vec())
        );
        assert_eq!(read_lsp_frame(&mut cursor).expect("clean eof"), None);

        // Exact MAX_HEADER_BYTES header block succeeds.
        let max_hdr = tofu_core_utils::network_auth::sync_http::MAX_HEADER_BYTES;
        let prefix = b"Content-Length: 2\r\nX-Pad: ";
        let suffix = b"\r\n\r\n";
        let pad_len = max_hdr - prefix.len() - suffix.len();
        let mut exact = Vec::with_capacity(max_hdr + 2);
        exact.extend_from_slice(prefix);
        exact.resize(prefix.len() + pad_len, b'a');
        exact.extend_from_slice(suffix);
        exact.extend_from_slice(b"{}");
        let mut exact_cursor = io::Cursor::new(exact);
        assert_eq!(
            read_lsp_frame(&mut exact_cursor).expect("exact header limit"),
            Some(b"{}".to_vec())
        );

        // One byte over MAX_HEADER_BYTES fails with InvalidData.
        let mut over = Vec::with_capacity(max_hdr + 3);
        over.extend_from_slice(prefix);
        over.resize(prefix.len() + pad_len + 1, b'a');
        over.extend_from_slice(suffix);
        over.extend_from_slice(b"{}");
        let mut over_cursor = io::Cursor::new(over);
        let err = read_lsp_frame(&mut over_cursor).expect_err("header 1 byte over limit");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        // Zero-length body and mid-header EOF.
        let mut empty_body = io::Cursor::new(b"Content-Length: 0\r\n\r\n".as_slice());
        assert_eq!(
            read_lsp_frame(&mut empty_body).expect("zero-length body"),
            Some(Vec::new())
        );
        let mut mid_header_eof = io::Cursor::new(b"Content-Length: 5\r\n".as_slice());
        assert_eq!(
            read_lsp_frame(&mut mid_header_eof).expect("mid-header eof"),
            None
        );

        // Interrupted reads mid-header and mid-body are retried.
        let wire = b"Content-Length: 10\r\n\r\n{\"id\":123}".to_vec();
        let mut eintr = BufReader::with_capacity(
            4,
            InterruptOnceReader {
                data: wire,
                pos: 0,
                interrupted_header: false,
                interrupted_body: false,
                body_start: 22,
            },
        );
        assert_eq!(
            read_lsp_frame(&mut eintr).expect("retries interrupted"),
            Some(br#"{"id":123}"#.to_vec())
        );
    }

    #[test]
    fn read_lsp_frame_rejects_oversized_single_line_and_header_flood() {
        let max_hdr = tofu_core_utils::network_auth::sync_http::MAX_HEADER_BYTES;

        let mut single_line = BoundedRepeatReader::new(b"a", max_hdr + 4096, 1024);
        let err = read_lsp_frame(&mut single_line).expect_err("oversized single header line");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(
            single_line.consumed <= max_hdr,
            "consumed {} > {max_hdr}",
            single_line.consumed
        );

        let mut flood = BoundedRepeatReader::new(b"X-H: v\r\n", max_hdr + 4096, 1024);
        let err = read_lsp_frame(&mut flood).expect_err("header count/block flood");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(
            flood.consumed <= max_hdr,
            "consumed {} > {max_hdr}",
            flood.consumed
        );

        let mut blank_flood = BoundedRepeatReader::new(b"\r\n", max_hdr + 4096, 1024);
        let err = read_lsp_frame(&mut blank_flood).expect_err("blank line flood");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(blank_flood.consumed <= max_hdr);
    }

    #[test]
    fn read_lsp_frame_rejects_conflicting_malformed_and_oversized_content_length() {
        for bad in [
            b"Content-Length: 5\r\nContent-Length: 6\r\n\r\nhello".as_slice(),
            b"Content-Length: 5, 6\r\n\r\nhello".as_slice(),
            b"Content-Length: \r\n\r\n".as_slice(),
            b"Content-Length: abc\r\n\r\n".as_slice(),
            b"Content-Length: +5\r\n\r\nhello".as_slice(),
            b"Content-Length: 99999999999999999999999999\r\n\r\n".as_slice(),
            b"Content-Length: 18446744073709551615\r\n\r\n".as_slice(),
            b"Content-Length: 67108865\r\n\r\n".as_slice(),
            b"X-Bad: \xff\xfe\r\n\r\n".as_slice(),
        ] {
            let mut cursor = io::Cursor::new(bad);
            let err = read_lsp_frame(&mut cursor).expect_err("must reject invalid Content-Length");
            assert_eq!(
                err.kind(),
                io::ErrorKind::InvalidData,
                "for {:?}",
                String::from_utf8_lossy(bad)
            );
        }
    }

    #[test]
    fn read_lsp_frame_returns_none_on_eof_or_truncated_64mib_body() {
        let mut eof_64m = io::Cursor::new(b"Content-Length: 67108864\r\n\r\n".as_slice());
        assert_eq!(
            read_lsp_frame(&mut eof_64m).expect("eof returns None"),
            None
        );

        let mut trunc_64m =
            io::Cursor::new(b"Content-Length: 67108864\r\n\r\n{\"a\":1}".as_slice());
        assert_eq!(
            read_lsp_frame(&mut trunc_64m).expect("truncated returns None"),
            None
        );
    }
}
