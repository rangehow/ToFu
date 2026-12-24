//! Native `tofu acp` JSON-RPC 2.0 Agent Client Protocol (ACP v1) server over stdio.
//!
//! Allows Zed, JetBrains, Neovim, VS Code, and ToFu's own `AcpRuntime` to plug
//! directly into ToFu's in-process `AgentRunner`, `JsonlTreeSession`,
//! `ApprovalGatePort`, and `ShadowGitCheckpointService` with zero daemon/DB:
//!
//! - `initialize` -> protocolVersion 1 capabilities handshake
//! - `session/new` -> creates persistent `JsonlTreeSession` + `AgentRunner`
//! - `session/load` / `session/resume` -> restores persisted JSONL session + replays history
//! - `session/fork` / `session/list` / `session/close`
//! - `session/set_model` / `session/set_mode` / `session/set_config_option`
//! - `session/prompt` -> streams live `session/update` notifications
//!   (`agent_message_chunk`, `agent_thought_chunk`, `tool_call`,
//!   `tool_call_update` with ACP `diff` blocks, `usage_update`) and bidirectional
//!   `session/request_permission` approval round-trips
//! - `session/cancel` -> cooperatively cancels active turn & approval waits immediately

#![forbid(unsafe_code)]

use std::collections::{HashMap, HashSet};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

use serde_json::{json, Map, Value};
use tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;
use tofu_core_rs::engine::agent_runner::{
    infer_protocol, parse_reasoning_effort, AgentRunner, StandaloneRunConfig,
    VALID_REASONING_EFFORTS,
};
use tofu_core_rs::engine::cancel::CancelToken;
use tofu_core_rs::engine::headless_cli::{
    resolve_default_api_key, resolve_default_model, resolve_default_provider_url,
};
use tofu_core_rs::engine::jsonl_session::JsonlTreeSession;
use tofu_core_rs::engine::ports::{ApprovalDecision, ApprovalGatePort, EventSink};
use tofu_core_rs::engine::settlement::TerminalKind;
use tofu_core_rs::engine::tools::checkpoint_git::{
    default_persistent_checkpoint_store_root, is_workspace_mutating_tool,
};
use tofu_core_rs::engine::tools::surface::ToolProfile;
use tofu_core_rs::engine::types::{Message, Role, ToolCall};

const ACP_PROTOCOL_VERSION: u64 = 1;
const RPC_ERR_INVALID_REQUEST: i64 = -32600;
const RPC_ERR_METHOD_NOT_FOUND: i64 = -32601;
const RPC_ERR_INVALID_PARAMS: i64 = -32602;
const RPC_ERR_INTERNAL: i64 = -32603;
const RPC_ERR_SESSION_NOT_FOUND: i64 = -32004;

const PLAN_MODE_MUTATING_TOOLS: &[&str] = &[
    "write_file",
    "edit_file",
    "multi_edit",
    "delete_file",
    "move_file",
    "apply_patch",
    "run_command",
];

const PLAN_MODE_NOTE: &str = "\
[ACP Plan Mode: Workspace-mutating tools are disabled. Explore the codebase and propose a concise implementation plan without editing files.]";

/// Configuration for `tofu acp` JSON-RPC 2.0 server instances.
#[derive(Debug, Clone)]
pub struct AcpServerConfig {
    pub default_cwd: PathBuf,
    pub model: String,
    pub provider_url: String,
    pub api_key_env: Option<String>,
    pub protocol_override: Option<String>,
    pub profile: ToolProfile,
    pub reasoning_effort: Option<String>,
    pub require_approval: bool,
    pub sessions_dir: PathBuf,
    pub checkpoint_store_root: Option<PathBuf>,
    pub mcp_config_paths: Vec<PathBuf>,
    pub hooks_config_path: Option<PathBuf>,
    pub disable_auto_hooks: bool,
}

impl AcpServerConfig {
    pub fn from_defaults(cwd: PathBuf) -> Self {
        Self {
            default_cwd: cwd,
            model: resolve_default_model(),
            provider_url: resolve_default_provider_url(),
            api_key_env: None,
            protocol_override: None,
            profile: ToolProfile::CodingWithSearch,
            reasoning_effort: None,
            require_approval: true,
            sessions_dir: JsonlTreeSession::default_sessions_dir(),
            checkpoint_store_root: None,
            mcp_config_paths: Vec::new(),
            hooks_config_path: None,
            disable_auto_hooks: false,
        }
    }
}

fn print_acp_usage() {
    println!(
        "\
Usage: tofu acp [OPTIONS]

Run ToFu's native JSON-RPC 2.0 Agent Client Protocol (ACP v1) server over stdio
for Zed, JetBrains, Neovim, VS Code, and ACP clients.

Options:
      --cwd <DIR>             Default workspace directory (when session/new omits cwd)
      --model <MODEL>         Default model identifier (auto-detected if omitted)
      --provider-url <URL>    Provider base URL (auto-detected if omitted)
      --api-key-env <VAR>     Env var holding provider API key
      --protocol <PROTO>      Wire protocol: openai | responses | anthropic | gemini (auto)
      --profile <PROFILE>     Tool profile: minimal | coding | full (default: coding)
      --reasoning-effort <L>  Reasoning effort: off | none | minimal | low | medium | high | xhigh | max
      --sessions-dir <DIR>    Directory for persistent JSONL tree sessions
      --mcp-config <FILE>     Load standalone .mcp.json server definitions (repeatable)
      --hooks <FILE>          Load declarative hooks JSON (.tofu/hooks.json format)
      --no-hooks              Disable auto-discovery of ~/.tofu/hooks.json & .tofu/hooks.json
      --approve               Request IDE permission before workspace mutations (default)
      --auto-approve          Start sessions in auto mode (skip permission prompts)
      --no-approve            Alias for --auto-approve
  -h, --help                  Show this help"
    );
}

/// CLI entry point for `tofu acp [OPTIONS]`.
pub fn run(args: &[String]) -> i32 {
    let mut cwd: Option<PathBuf> = None;
    let mut model: Option<String> = None;
    let mut provider_url: Option<String> = None;
    let mut api_key_env: Option<String> = None;
    let mut protocol_override: Option<String> = None;
    let mut profile = ToolProfile::CodingWithSearch;
    let mut reasoning_effort: Option<String> = None;
    let mut sessions_dir: Option<PathBuf> = None;
    let mut mcp_config_paths: Vec<PathBuf> = Vec::new();
    let mut hooks_config_path: Option<PathBuf> = None;
    let mut disable_auto_hooks = false;
    let mut require_approval = true;

    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_acp_usage();
                return 0;
            }
            "--cwd" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("tofu acp: --cwd requires a path");
                    return 2;
                };
                cwd = Some(PathBuf::from(val));
            }
            "--model" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("tofu acp: --model requires a value");
                    return 2;
                };
                model = Some(val.clone());
            }
            "--provider-url" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("tofu acp: --provider-url requires a URL");
                    return 2;
                };
                provider_url = Some(val.clone());
            }
            "--api-key-env" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("tofu acp: --api-key-env requires an env var name");
                    return 2;
                };
                api_key_env = Some(val.clone());
            }
            "--protocol" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("tofu acp: --protocol requires a value");
                    return 2;
                };
                protocol_override = Some(val.clone());
            }
            "--profile" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("tofu acp: --profile requires minimal|coding|full");
                    return 2;
                };
                match ToolProfile::parse(val) {
                    Some(p) => profile = p,
                    None => {
                        eprintln!("tofu acp: invalid --profile {val:?}");
                        return 2;
                    }
                }
            }
            "--reasoning-effort" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!(
                        "tofu acp: --reasoning-effort requires one of {}",
                        VALID_REASONING_EFFORTS.join("|")
                    );
                    return 2;
                };
                match parse_reasoning_effort(val) {
                    Some(eff) => reasoning_effort = Some(eff.to_owned()),
                    None => {
                        eprintln!("tofu acp: invalid --reasoning-effort {val:?}");
                        return 2;
                    }
                }
            }
            "--sessions-dir" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("tofu acp: --sessions-dir requires a directory");
                    return 2;
                };
                sessions_dir = Some(PathBuf::from(val));
            }
            "--mcp-config" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("tofu acp: --mcp-config requires a file path");
                    return 2;
                };
                mcp_config_paths.push(PathBuf::from(val));
            }
            "--hooks" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("tofu acp: --hooks requires a file path");
                    return 2;
                };
                hooks_config_path = Some(PathBuf::from(val));
            }
            "--no-hooks" => {
                disable_auto_hooks = true;
            }
            "--approve" => {
                require_approval = true;
            }
            "--auto-approve" | "--no-approve" => {
                require_approval = false;
            }
            other => {
                eprintln!("tofu acp: unknown option {other:?}");
                return 2;
            }
        }
        i += 1;
    }

    let default_cwd =
        cwd.unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let default_cwd = tofu_manager::win32::canonical_path(&default_cwd);
    let mut cfg = AcpServerConfig::from_defaults(default_cwd);
    if let Some(m) = model {
        cfg.model = m;
    }
    if let Some(u) = provider_url {
        cfg.provider_url = u;
    }
    cfg.api_key_env = api_key_env;
    cfg.protocol_override = protocol_override;
    cfg.profile = profile;
    cfg.reasoning_effort = reasoning_effort;
    if let Some(dir) = sessions_dir {
        cfg.sessions_dir = dir;
    }
    cfg.mcp_config_paths = mcp_config_paths;
    cfg.hooks_config_path = hooks_config_path;
    cfg.disable_auto_hooks = disable_auto_hooks;
    cfg.require_approval = require_approval;

    let stdin = io::stdin();
    let stdout = io::stdout();
    serve_acp_stdio(cfg, BufReader::new(stdin.lock()), stdout)
}

// ── Bidirectional JSON-RPC 2.0 Stdio Transport ───────────────────────────────

type PendingReplySlot = Arc<(Mutex<Option<Value>>, Condvar)>;

struct RpcTransport<W: Write + Send + 'static> {
    writer: Mutex<W>,
    next_server_req_id: AtomicU64,
    pending_replies: Mutex<HashMap<u64, PendingReplySlot>>,
}

impl<W: Write + Send + 'static> RpcTransport<W> {
    fn new(writer: W) -> Arc<Self> {
        Arc::new(Self {
            writer: Mutex::new(writer),
            next_server_req_id: AtomicU64::new(1),
            pending_replies: Mutex::new(HashMap::new()),
        })
    }

    fn write_frame(&self, frame: &Value) {
        let mut guard = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        if let Ok(line) = serde_json::to_string(frame) {
            let _ = writeln!(guard, "{line}");
            let _ = guard.flush();
        }
    }

    fn send_response(&self, id: &Value, result: Value) {
        self.write_frame(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result,
        }));
    }

    fn send_error(&self, id: &Value, code: i64, message: &str) {
        self.write_frame(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": code,
                "message": message,
            }
        }));
    }

    fn send_notification(&self, method: &str, params: Value) {
        self.write_frame(&json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        }));
    }

    fn send_client_request(&self, method: &str, params: Value) -> (u64, PendingReplySlot) {
        let req_id = self.next_server_req_id.fetch_add(1, Ordering::Relaxed);
        let slot: PendingReplySlot = Arc::new((Mutex::new(None), Condvar::new()));
        self.pending_replies
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(req_id, Arc::clone(&slot));
        self.write_frame(&json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "method": method,
            "params": params,
        }));
        (req_id, slot)
    }

    fn cancel_pending_request(&self, req_id: u64) {
        if let Some(slot) = self
            .pending_replies
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&req_id)
        {
            let (lock, cv) = &*slot;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            if guard.is_none() {
                *guard = Some(json!({"outcome": {"outcome": "cancelled"}}));
            }
            cv.notify_all();
        }
    }

    fn deliver_client_reply(&self, id: u64, payload: Value) {
        if let Some(slot) = self
            .pending_replies
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id)
        {
            let (lock, cv) = &*slot;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            *guard = Some(payload);
            cv.notify_all();
        }
    }

    fn cancel_all_pending(&self) {
        let drained: Vec<PendingReplySlot> = self
            .pending_replies
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
            .map(|(_, s)| s)
            .collect();
        for slot in drained {
            let (lock, cv) = &*slot;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            if guard.is_none() {
                *guard = Some(json!({"outcome": {"outcome": "cancelled"}}));
            }
            cv.notify_all();
        }
    }
}

// ── ACP Event Sink (Streaming Deltas, Tool Diffs, Usage) ─────────────────────

#[derive(Debug, Clone)]
struct PendingFileEditSnapshot {
    path: String,
    old_text: Option<String>,
}

struct AcpEventSink<W: Write + Send + 'static> {
    session_id: String,
    workspace: PathBuf,
    transport: Arc<RpcTransport<W>>,
    pending_snapshots: Mutex<HashMap<String, PendingFileEditSnapshot>>,
    streamed_text: Mutex<bool>,
}

impl<W: Write + Send + 'static> AcpEventSink<W> {
    fn new(session_id: String, workspace: PathBuf, transport: Arc<RpcTransport<W>>) -> Self {
        Self {
            session_id,
            workspace,
            transport,
            pending_snapshots: Mutex::new(HashMap::new()),
            streamed_text: Mutex::new(false),
        }
    }

    fn did_stream_text(&self) -> bool {
        *self.streamed_text.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn emit_update(&self, update: Value) {
        self.transport.send_notification(
            "session/update",
            json!({
                "sessionId": self.session_id,
                "update": update,
            }),
        );
    }

    fn resolve_target_path(&self, raw: &str) -> PathBuf {
        let p = Path::new(raw);
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            self.workspace.join(p)
        }
    }
}

fn acp_tool_kind(tool_name: &str) -> &'static str {
    match tool_name {
        "read_file" | "list_files" => "read",
        "write_file" | "edit_file" | "multi_edit" | "apply_patch" => "edit",
        "delete_file" => "delete",
        "move_file" => "move",
        "glob" | "grep_search" | "search_memories" | "search_tools" => "search",
        "run_command" => "execute",
        _ => "other",
    }
}

impl<W: Write + Send + 'static> EventSink for AcpEventSink<W> {
    fn publish(&self, event: &Value) {
        let Some(ev_type) = event.get("type").and_then(Value::as_str) else {
            return;
        };
        match ev_type {
            "delta" | "content_delta" => {
                if let Some(txt) = event
                    .get("content")
                    .or_else(|| event.get("delta"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    *self.streamed_text.lock().unwrap_or_else(|e| e.into_inner()) = true;
                    self.emit_update(json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": txt },
                    }));
                }
                if let Some(think) = event
                    .get("thinking")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    self.emit_update(json!({
                        "sessionUpdate": "agent_thought_chunk",
                        "content": { "type": "text", "text": think },
                    }));
                }
            }
            "tool_start" => {
                let tool_call_id = event
                    .get("toolCallId")
                    .or_else(|| event.get("tool_call_id"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let tool_name = event
                    .get("toolName")
                    .or_else(|| event.get("tool_name"))
                    .and_then(Value::as_str)
                    .unwrap_or("tool")
                    .to_owned();
                let raw_args = event
                    .get("arguments")
                    .or_else(|| event.get("toolArgs"))
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let parsed_args = match &raw_args {
                    Value::String(s) => serde_json::from_str::<Value>(s).unwrap_or(raw_args),
                    other => other.clone(),
                };

                // Capture pre-mutation file snapshot so `tool_complete` emits a real ACP diff block!
                if matches!(
                    tool_name.as_str(),
                    "write_file" | "edit_file" | "multi_edit"
                ) {
                    if let Some(path_str) = parsed_args
                        .get("path")
                        .or_else(|| parsed_args.get("Path"))
                        .and_then(Value::as_str)
                    {
                        let abs = self.resolve_target_path(path_str);
                        let old_text = std::fs::read_to_string(&abs).ok();
                        self.pending_snapshots
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(
                                tool_call_id.clone(),
                                PendingFileEditSnapshot {
                                    path: path_str.to_owned(),
                                    old_text,
                                },
                            );
                    }
                }

                let title = if let Some(path) = parsed_args
                    .get("path")
                    .or_else(|| parsed_args.get("command"))
                    .and_then(Value::as_str)
                {
                    format!("{tool_name}: {path}")
                } else {
                    tool_name.clone()
                };

                self.emit_update(json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": tool_call_id,
                    "title": title,
                    "kind": acp_tool_kind(&tool_name),
                    "status": "in_progress",
                    "rawInput": parsed_args,
                }));
            }
            "tool_complete" | "tool_end" => {
                let tool_call_id = event
                    .get("toolCallId")
                    .or_else(|| event.get("tool_call_id"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let tool_name = event
                    .get("toolName")
                    .or_else(|| event.get("tool_name"))
                    .and_then(Value::as_str)
                    .unwrap_or("tool");
                let is_error = event
                    .get("isError")
                    .or_else(|| event.get("is_error"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let output = event
                    .get("toolContent")
                    .or_else(|| event.get("content"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let status = if is_error { "failed" } else { "completed" };

                let mut content_blocks: Vec<Value> = Vec::new();
                if let Some(snap) = self
                    .pending_snapshots
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&tool_call_id)
                {
                    if !is_error {
                        let abs = self.resolve_target_path(&snap.path);
                        if let Ok(new_text) = std::fs::read_to_string(&abs) {
                            content_blocks.push(json!({
                                "type": "diff",
                                "path": snap.path,
                                "oldText": snap.old_text,
                                "newText": new_text,
                            }));
                        }
                    }
                }
                if !output.is_empty() {
                    content_blocks.push(json!({
                        "type": "content",
                        "content": { "type": "text", "text": output },
                    }));
                }

                self.emit_update(json!({
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": tool_call_id,
                    "title": tool_name,
                    "kind": acp_tool_kind(tool_name),
                    "status": status,
                    "content": content_blocks,
                    "rawOutput": {
                        "output": output,
                        "isError": is_error,
                    },
                }));
            }
            "round_usage" | "usage" => {
                let u = event.get("usage").unwrap_or(event);
                let input = u
                    .get("prompt_tokens")
                    .or_else(|| u.get("input_tokens"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let output = u
                    .get("completion_tokens")
                    .or_else(|| u.get("output_tokens"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let cache_read = u
                    .get("cache_read_tokens")
                    .or_else(|| u.pointer("/prompt_tokens_details/cached_tokens"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                self.emit_update(json!({
                    "sessionUpdate": "usage_update",
                    "inputTokens": input,
                    "outputTokens": output,
                    "totalTokens": input.saturating_add(output),
                    "cacheReadTokens": cache_read,
                }));
            }
            _ => {}
        }
    }
}

// ── ACP Bidirectional Approval Gate (`session/request_permission`) ───────────

struct AcpApprovalGate<W: Write + Send + 'static> {
    session_id: String,
    transport: Arc<RpcTransport<W>>,
    require_approval: bool,
    session_approved_tools: Arc<Mutex<HashSet<String>>>,
}

impl<W: Write + Send + 'static> ApprovalGatePort for AcpApprovalGate<W> {
    fn requires_approval(&self, call: &ToolCall) -> bool {
        if !self.require_approval || !is_workspace_mutating_tool(&call.name) {
            return false;
        }
        let approved = self
            .session_approved_tools
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        !approved.contains(&call.name)
    }

    fn await_approval(
        &self,
        _guidance_id: &str,
        call: &ToolCall,
        cancel: &CancelToken,
    ) -> ApprovalDecision {
        if cancel.is_cancelled() {
            return ApprovalDecision::Cancelled;
        }
        let raw_input = serde_json::from_str::<Value>(&call.arguments)
            .unwrap_or_else(|_| Value::String(call.arguments.clone()));
        let title = if let Some(target) = raw_input
            .get("path")
            .or_else(|| raw_input.get("command"))
            .and_then(Value::as_str)
        {
            format!("{}: {target}", call.name)
        } else {
            call.name.clone()
        };

        let params = json!({
            "sessionId": self.session_id,
            "toolCall": {
                "toolCallId": call.id,
                "title": title,
                "kind": acp_tool_kind(&call.name),
                "status": "pending",
                "rawInput": raw_input,
            },
            "options": [
                {
                    "optionId": "allow_once",
                    "kind": "allow_once",
                    "name": "Allow once",
                },
                {
                    "optionId": "allow_always",
                    "kind": "allow_always",
                    "name": "Always allow in session",
                },
                {
                    "optionId": "reject_once",
                    "kind": "reject_once",
                    "name": "Deny",
                },
            ],
        });

        let (req_id, slot) = self
            .transport
            .send_client_request("session/request_permission", params);
        let wake_slot = Arc::clone(&slot);
        let _cancel_guard = cancel.on_cancel(move || {
            let (lock, cv) = &*wake_slot;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            if guard.is_none() {
                *guard = Some(json!({"outcome": {"outcome": "cancelled"}}));
            }
            cv.notify_all();
        });

        let reply = {
            let (lock, cv) = &*slot;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            while guard.is_none() && !cancel.is_cancelled() {
                guard = cv.wait(guard).unwrap_or_else(|e| e.into_inner());
            }
            guard.take()
        };
        self.transport.cancel_pending_request(req_id);

        if cancel.is_cancelled() {
            return ApprovalDecision::Cancelled;
        }
        let Some(val) = reply else {
            return ApprovalDecision::Cancelled;
        };

        let outcome_obj = val.get("outcome").unwrap_or(&val);
        let outcome_kind = outcome_obj
            .get("outcome")
            .and_then(Value::as_str)
            .unwrap_or("");
        if outcome_kind == "cancelled" {
            return ApprovalDecision::Cancelled;
        }
        let selected = outcome_obj
            .get("optionId")
            .or_else(|| val.get("optionId"))
            .and_then(Value::as_str)
            .unwrap_or("");
        match selected {
            "allow_once" => ApprovalDecision::Approved,
            "allow_always" => {
                self.session_approved_tools
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(call.name.clone());
                ApprovalDecision::Approved
            }
            "reject_once" | "reject_always" => {
                ApprovalDecision::Denied(format!("IDE user denied permission for `{}`", call.name))
            }
            other if other.contains("allow") => ApprovalDecision::Approved,
            _ => ApprovalDecision::Denied(format!(
                "Permission rejected for `{}` (selection={selected:?})",
                call.name
            )),
        }
    }
}

// ── ACP Session State & Lifecycle Helpers ────────────────────────────────────

struct AcpSessionState {
    session: JsonlTreeSession,
    runner: AgentRunner,
    workspace: PathBuf,
    mode: String,
    saved_disabled_tools: HashSet<String>,
    saved_system_prompt: Option<String>,
    session_approved_tools: Arc<Mutex<HashSet<String>>>,
    turn_counter: u64,
}

impl AcpSessionState {
    fn set_mode(&mut self, new_mode: &str) -> Result<(), String> {
        match new_mode {
            "default" | "auto" => {
                if self.mode == "plan" {
                    self.runner.config_mut().disabled_tools = self.saved_disabled_tools.clone();
                    self.runner.config_mut().system_prompt = self.saved_system_prompt.clone();
                    self.runner.reset_context_ledger();
                }
                self.mode = new_mode.to_owned();
                Ok(())
            }
            "plan" => {
                if self.mode != "plan" {
                    self.saved_disabled_tools = self.runner.config().disabled_tools.clone();
                    self.saved_system_prompt = self.runner.config().system_prompt.clone();
                    for tool in PLAN_MODE_MUTATING_TOOLS {
                        self.runner
                            .config_mut()
                            .disabled_tools
                            .insert((*tool).to_owned());
                    }
                    let combined = match self.saved_system_prompt.as_deref() {
                        Some(base) if !base.trim().is_empty() => {
                            format!("{base}\n\n{PLAN_MODE_NOTE}")
                        }
                        _ => PLAN_MODE_NOTE.to_owned(),
                    };
                    self.runner.config_mut().system_prompt = Some(combined);
                    self.runner.reset_context_ledger();
                }
                self.mode = "plan".to_owned();
                Ok(())
            }
            other => Err(format!(
                "unsupported mode {other:?} (expected default|auto|plan)"
            )),
        }
    }

    fn descriptor_payload(&self) -> Value {
        let model = self.runner.config().model.clone();
        json!({
            "sessionId": self.session.session_id(),
            "models": {
                "currentModelId": model,
                "availableModels": [{ "modelId": model, "name": model }],
            },
            "modes": {
                "currentModeId": self.mode,
                "availableModes": [
                    {
                        "id": "default",
                        "name": "Ask",
                        "description": "Prompt for approval before workspace mutations",
                    },
                    {
                        "id": "auto",
                        "name": "Auto",
                        "description": "Execute tools automatically without prompting",
                    },
                    {
                        "id": "plan",
                        "name": "Plan",
                        "description": "Read-only codebase exploration and planning",
                    },
                ],
            },
            "configOptions": [
                {
                    "id": "model",
                    "name": "Model",
                    "category": "model",
                    "type": "select",
                    "currentValue": self.runner.config().model,
                    "options": [{
                        "value": self.runner.config().model,
                        "name": self.runner.config().model,
                    }],
                },
                {
                    "id": "mode",
                    "name": "Mode",
                    "category": "mode",
                    "type": "select",
                    "currentValue": self.mode,
                    "options": [
                        { "value": "default", "name": "Ask" },
                        { "value": "auto", "name": "Auto" },
                        { "value": "plan", "name": "Plan" },
                    ],
                },
            ],
        })
    }
}

fn parse_acp_mcp_servers(params: &Value) -> Map<String, Value> {
    let mut out = Map::new();
    let Some(raw) = params
        .get("mcpServers")
        .or_else(|| params.get("mcp_servers"))
    else {
        return out;
    };
    match raw {
        Value::Object(map) => {
            for (k, v) in map {
                out.insert(k.clone(), v.clone());
            }
        }
        Value::Array(items) => {
            for item in items {
                let Some(obj) = item.as_object() else {
                    continue;
                };
                let Some(name) = obj
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                let mut cfg = obj.clone();
                cfg.remove("name");
                // ACP spec represents stdio `env` as `[{"name": "K", "value": "V"}]`.
                if let Some(Value::Array(env_arr)) = cfg.get("env").cloned() {
                    let mut env_obj = Map::new();
                    for pair in env_arr {
                        if let (Some(k), Some(v)) = (
                            pair.get("name").and_then(Value::as_str),
                            pair.get("value").and_then(Value::as_str),
                        ) {
                            env_obj.insert(k.to_owned(), Value::String(v.to_owned()));
                        }
                    }
                    cfg.insert("env".into(), Value::Object(env_obj));
                }
                out.insert(name.to_owned(), Value::Object(cfg));
            }
        }
        _ => {}
    }
    out
}

fn build_runner_for_session(
    cfg: &AcpServerConfig,
    workspace: &Path,
    session_id: &str,
    model_override: Option<&str>,
    inline_mcp: Map<String, Value>,
    system_prompt_append: Option<String>,
) -> AgentRunner {
    let model = model_override
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(cfg.model.as_str())
        .to_owned();
    let protocol = infer_protocol(&cfg.provider_url, &model, cfg.protocol_override.as_deref());
    let api_key = resolve_default_api_key(cfg.api_key_env.as_deref(), protocol, &cfg.provider_url);

    let mut run_cfg = StandaloneRunConfig::new(
        workspace.to_path_buf(),
        model,
        cfg.provider_url.clone(),
        api_key,
    );
    run_cfg.protocol = protocol;
    run_cfg.profile = cfg.profile;
    run_cfg.reasoning_effort = cfg.reasoning_effort.clone();
    run_cfg.conversation_id = session_id.to_owned();
    run_cfg.system_prompt = system_prompt_append;
    run_cfg.checkpoint_store_root = cfg
        .checkpoint_store_root
        .clone()
        .or_else(|| default_persistent_checkpoint_store_root(workspace));
    run_cfg.mcp_config_paths = cfg.mcp_config_paths.clone();
    run_cfg.inline_mcp_servers = inline_mcp;
    run_cfg.hooks_config_path = cfg.hooks_config_path.clone();
    if cfg.disable_auto_hooks {
        run_cfg.enable_auto_hooks = Some(false);
    }
    AgentRunner::new(run_cfg)
}

fn extract_prompt_text(params: &Value) -> Result<String, String> {
    if let Some(text) = params.get("text").and_then(Value::as_str) {
        if !text.trim().is_empty() {
            return Ok(text.to_owned());
        }
    }
    let Some(blocks) = params.get("prompt").and_then(Value::as_array) else {
        return Err("missing `prompt` array in session/prompt".to_owned());
    };
    let mut parts: Vec<String> = Vec::new();
    for block in blocks {
        let block_type = block.get("type").and_then(Value::as_str).unwrap_or("text");
        match block_type {
            "text" => {
                if let Some(t) = block.get("text").and_then(Value::as_str) {
                    parts.push(t.to_owned());
                }
            }
            "resource" => {
                if let Some(res) = block.get("resource") {
                    let uri = res.get("uri").and_then(Value::as_str).unwrap_or("resource");
                    if let Some(t) = res.get("text").and_then(Value::as_str) {
                        parts.push(format!(
                            "<embedded_resource uri=\"{uri}\">\n{t}\n</embedded_resource>"
                        ));
                    }
                }
            }
            "resource_link" => {
                if let Some(uri) = block.get("uri").and_then(Value::as_str) {
                    parts.push(format!("@resource:{uri}"));
                }
            }
            _ => {}
        }
    }
    let joined = parts.join("\n").trim().to_owned();
    if joined.is_empty() {
        return Err("prompt contains no text content".to_owned());
    }
    Ok(joined)
}

fn session_file_for_id(sessions_dir: &Path, session_id: &str) -> PathBuf {
    let trimmed = session_id.trim();
    let p = PathBuf::from(trimmed);
    if p.extension().is_some_and(|e| e == "jsonl") || trimmed.contains('/') {
        return p;
    }
    let safe: String = trimmed
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    sessions_dir.join(format!("{safe}.jsonl"))
}

// ── Main ACP JSON-RPC 2.0 Server Loop ────────────────────────────────────────

/// Run the ACP v1 JSON-RPC 2.0 server over any `BufRead` / `Write` pair.
///
/// Runs `session/prompt` turns on worker threads so the reader loop remains live
/// to deliver `session/request_permission` client replies and `session/cancel`
/// cancellations concurrently without deadlocking.
pub fn serve_acp_stdio<R: BufRead, W: Write + Send + 'static>(
    config: AcpServerConfig,
    mut reader: R,
    writer: W,
) -> i32 {
    let transport = RpcTransport::new(writer);
    let sessions: Arc<Mutex<HashMap<String, Arc<Mutex<AcpSessionState>>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let active_cancels: Arc<Mutex<HashMap<String, CancelToken>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let session_seq = AtomicU64::new(1);
    let mut workers: Vec<JoinHandle<()>> = Vec::new();

    let mut line = String::new();
    loop {
        line.clear();
        match crate::http_client::read_line_bounded(&mut reader, &mut line, MAX_FRAME_BODY_BYTES) {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => break,
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(_) => {
                transport.send_error(&Value::Null, -32700, "Parse error");
                continue;
            }
        };

        // 1. Client response to our server->client request (e.g. `session/request_permission`).
        if msg.get("method").is_none() {
            if let Some(id_num) = msg.get("id").and_then(Value::as_u64) {
                let payload = if let Some(res) = msg.get("result") {
                    res.clone()
                } else {
                    json!({"outcome": {"outcome": "cancelled"}})
                };
                transport.deliver_client_reply(id_num, payload);
            }
            continue;
        }

        let Some(method) = msg.get("method").and_then(Value::as_str) else {
            if let Some(id) = msg.get("id") {
                transport.send_error(id, RPC_ERR_INVALID_REQUEST, "Invalid Request");
            }
            continue;
        };
        let req_id = msg.get("id").cloned();
        let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

        match method {
            "initialized" | "notifications/initialized" => {}
            "initialize" => {
                if let Some(id) = req_id {
                    transport.send_response(
                        &id,
                        json!({
                            "protocolVersion": ACP_PROTOCOL_VERSION,
                            "agentInfo": {
                                "name": "tofu",
                                "title": "ToFu Coding Agent",
                                "version": crate::BUILTIN_APP_VERSION,
                            },
                            "agentCapabilities": {
                                "loadSession": true,
                                "promptCapabilities": {
                                    "image": false,
                                    "audio": false,
                                    "embeddedContext": true,
                                },
                                "mcpCapabilities": {
                                    "http": true,
                                    "sse": false,
                                },
                                "sessionCapabilities": {
                                    "resume": {},
                                    "fork": {},
                                    "list": {},
                                    "close": {},
                                },
                            },
                            "authMethods": [],
                        }),
                    );
                }
            }
            "session/new" => {
                let Some(id) = req_id else {
                    continue;
                };
                let cwd = params
                    .get("cwd")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(PathBuf::from)
                    .unwrap_or_else(|| config.default_cwd.clone());
                let cwd = tofu_manager::win32::canonical_path(&cwd);
                let seq = session_seq.fetch_add(1, Ordering::Relaxed);
                let ts = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis())
                    .unwrap_or(0);
                let sid = format!("acp-{ts}-{seq}");
                let sess_path = config.sessions_dir.join(format!("{sid}.jsonl"));
                let inline_mcp = parse_acp_mcp_servers(&params);
                let sys_append = params
                    .pointer("/_meta/antigravity/systemPrompt/append")
                    .or_else(|| params.pointer("/_meta/systemPrompt"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);

                match JsonlTreeSession::open_or_create(
                    &sess_path,
                    &cwd,
                    &config.model,
                    config.profile.as_str(),
                ) {
                    Ok(session) => {
                        let actual_id = session.session_id().to_owned();
                        let runner = build_runner_for_session(
                            &config, &cwd, &actual_id, None, inline_mcp, sys_append,
                        );
                        let initial_mode = if config.require_approval {
                            "default".to_owned()
                        } else {
                            "auto".to_owned()
                        };
                        let state = AcpSessionState {
                            session,
                            runner,
                            workspace: cwd,
                            mode: initial_mode,
                            saved_disabled_tools: HashSet::new(),
                            saved_system_prompt: None,
                            session_approved_tools: Arc::new(Mutex::new(HashSet::new())),
                            turn_counter: 1,
                        };
                        let payload = state.descriptor_payload();
                        sessions
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(actual_id, Arc::new(Mutex::new(state)));
                        transport.send_response(&id, payload);
                    }
                    Err(e) => {
                        transport.send_error(
                            &id,
                            RPC_ERR_INTERNAL,
                            &format!("failed to create session: {e}"),
                        );
                    }
                }
            }
            "session/load" | "session/resume" => {
                let Some(id) = req_id else {
                    continue;
                };
                let Some(sid) = params
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    transport.send_error(&id, RPC_ERR_INVALID_PARAMS, "missing sessionId");
                    continue;
                };

                // Look up in memory first, else load JSONL from disk.
                let existing_arc = sessions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(sid)
                    .cloned();
                let loaded_arc = if let Some(arc) = existing_arc {
                    arc
                } else {
                    let path = session_file_for_id(&config.sessions_dir, sid);
                    match JsonlTreeSession::load(path) {
                        Ok(session) => {
                            let cwd = params
                                .get("cwd")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(PathBuf::from)
                                .unwrap_or_else(|| config.default_cwd.clone());
                            let cwd = tofu_manager::win32::canonical_path(&cwd);
                            let inline_mcp = parse_acp_mcp_servers(&params);
                            let model_opt =
                                (!session.model().is_empty()).then(|| session.model().to_owned());
                            let runner = build_runner_for_session(
                                &config,
                                &cwd,
                                session.session_id(),
                                model_opt.as_deref(),
                                inline_mcp,
                                None,
                            );
                            let initial_mode = if config.require_approval {
                                "default".to_owned()
                            } else {
                                "auto".to_owned()
                            };
                            let arc = Arc::new(Mutex::new(AcpSessionState {
                                session,
                                runner,
                                workspace: cwd,
                                mode: initial_mode,
                                saved_disabled_tools: HashSet::new(),
                                saved_system_prompt: None,
                                session_approved_tools: Arc::new(Mutex::new(HashSet::new())),
                                turn_counter: 1,
                            }));
                            sessions
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .insert(sid.to_owned(), Arc::clone(&arc));
                            arc
                        }
                        Err(e) => {
                            transport.send_error(
                                &id,
                                RPC_ERR_SESSION_NOT_FOUND,
                                &format!("session {sid:?} not found: {e}"),
                            );
                            continue;
                        }
                    }
                };

                let (history, payload) = {
                    let guard = loaded_arc.lock().unwrap_or_else(|e| e.into_inner());
                    (
                        guard.session.active_branch_messages(),
                        guard.descriptor_payload(),
                    )
                };
                // Per ACP `session/load`, replay conversation chunks before returning the result.
                for hist_msg in &history {
                    if hist_msg.content.trim().is_empty() {
                        continue;
                    }
                    let update_kind = match hist_msg.role {
                        Role::User => Some("user_message_chunk"),
                        Role::Assistant => Some("agent_message_chunk"),
                        _ => None,
                    };
                    if let Some(kind) = update_kind {
                        transport.send_notification(
                            "session/update",
                            json!({
                                "sessionId": sid,
                                "update": {
                                    "sessionUpdate": kind,
                                    "content": { "type": "text", "text": hist_msg.content },
                                },
                            }),
                        );
                    }
                }
                transport.send_response(&id, payload);
            }
            "session/fork" => {
                let Some(id) = req_id else {
                    continue;
                };
                let Some(src_id) = params
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    transport.send_error(&id, RPC_ERR_INVALID_PARAMS, "missing sessionId");
                    continue;
                };
                let src_arc = sessions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(src_id)
                    .cloned();
                let Some(src_arc) = src_arc else {
                    transport.send_error(
                        &id,
                        RPC_ERR_SESSION_NOT_FOUND,
                        &format!("unknown session {src_id:?}"),
                    );
                    continue;
                };
                let target_node = params.get("nodeId").and_then(Value::as_str);
                let (mut cloned_sess, cwd, model, mode) = {
                    let guard = src_arc.lock().unwrap_or_else(|e| e.into_inner());
                    (
                        guard.session.clone(),
                        guard.workspace.clone(),
                        guard.runner.config().model.clone(),
                        guard.mode.clone(),
                    )
                };
                if let Some(node) = target_node {
                    if !cloned_sess.checkout_node(node) {
                        transport.send_error(
                            &id,
                            RPC_ERR_INVALID_PARAMS,
                            &format!("unknown node {node:?}"),
                        );
                        continue;
                    }
                }
                let seq = session_seq.fetch_add(1, Ordering::Relaxed);
                let ts = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis())
                    .unwrap_or(0);
                let new_sid = format!("{src_id}-fork-{ts}-{seq}");
                let new_path = config.sessions_dir.join(format!("{new_sid}.jsonl"));
                match JsonlTreeSession::open_or_create(
                    &new_path,
                    &cwd,
                    &model,
                    config.profile.as_str(),
                ) {
                    Ok(mut forked) => {
                        let msgs = cloned_sess.active_branch_messages();
                        let active_cp = cloned_sess.active_leaf_checkpoint().map(str::to_owned);
                        let last_idx = msgs.len().saturating_sub(1);
                        for (idx, m) in msgs.iter().enumerate() {
                            let cp = if idx == last_idx {
                                active_cp.clone()
                            } else {
                                None
                            };
                            let _ = forked.append_message_with_checkpoint(m, cp);
                        }
                        let runner = build_runner_for_session(
                            &config,
                            &cwd,
                            &new_sid,
                            Some(&model),
                            Map::new(),
                            None,
                        );
                        let mut new_state = AcpSessionState {
                            session: forked,
                            runner,
                            workspace: cwd,
                            mode: "default".to_owned(),
                            saved_disabled_tools: HashSet::new(),
                            saved_system_prompt: None,
                            session_approved_tools: Arc::new(Mutex::new(HashSet::new())),
                            turn_counter: 1,
                        };
                        let _ = new_state.set_mode(&mode);
                        let payload = new_state.descriptor_payload();
                        sessions
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(new_sid, Arc::new(Mutex::new(new_state)));
                        transport.send_response(&id, payload);
                    }
                    Err(e) => {
                        transport.send_error(
                            &id,
                            RPC_ERR_INTERNAL,
                            &format!("failed to fork session: {e}"),
                        );
                    }
                }
            }
            "session/list" => {
                let Some(id) = req_id else {
                    continue;
                };
                let rows: Vec<Value> = sessions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .values()
                    .map(|arc| {
                        let g = arc.lock().unwrap_or_else(|e| e.into_inner());
                        json!({
                            "sessionId": g.session.session_id(),
                            "cwd": g.workspace.to_string_lossy(),
                            "model": g.runner.config().model,
                            "entryCount": g.session.entry_count(),
                        })
                    })
                    .collect();
                transport.send_response(&id, json!({ "sessions": rows }));
            }
            "session/close" => {
                let sid = params
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if let Some(tok) = active_cancels
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(sid)
                {
                    tok.cancel("acp_session_closed");
                }
                sessions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(sid);
                if let Some(id) = req_id {
                    transport.send_response(&id, json!({ "closed": true }));
                }
            }
            "session/set_model" => {
                let Some(id) = req_id else {
                    continue;
                };
                let sid = params
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let model_id = params
                    .get("modelId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                if sid.is_empty() || model_id.is_empty() {
                    transport.send_error(
                        &id,
                        RPC_ERR_INVALID_PARAMS,
                        "session/set_model requires sessionId and modelId",
                    );
                    continue;
                }
                let maybe_arc = sessions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(sid)
                    .cloned();
                if let Some(arc) = maybe_arc {
                    let mut g = arc.lock().unwrap_or_else(|e| e.into_inner());
                    g.runner.config_mut().model = model_id.to_owned();
                    let _ = g.session.append_model_change(model_id);
                    transport.send_response(&id, json!({ "modelId": model_id }));
                } else {
                    transport.send_error(&id, RPC_ERR_SESSION_NOT_FOUND, "unknown sessionId");
                }
            }
            "session/set_mode" => {
                let Some(id) = req_id else {
                    continue;
                };
                let sid = params
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let mode_id = params
                    .get("modeId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                let maybe_arc = sessions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(sid)
                    .cloned();
                if let Some(arc) = maybe_arc {
                    let mut g = arc.lock().unwrap_or_else(|e| e.into_inner());
                    match g.set_mode(mode_id) {
                        Ok(()) => {
                            transport.send_notification(
                                "session/update",
                                json!({
                                    "sessionId": sid,
                                    "update": {
                                        "sessionUpdate": "current_mode_update",
                                        "currentModeId": mode_id,
                                    },
                                }),
                            );
                            transport.send_response(&id, json!({ "modeId": mode_id }));
                        }
                        Err(err) => transport.send_error(&id, RPC_ERR_INVALID_PARAMS, &err),
                    }
                } else {
                    transport.send_error(&id, RPC_ERR_SESSION_NOT_FOUND, "unknown sessionId");
                }
            }
            "session/set_config_option" => {
                let Some(id) = req_id else {
                    continue;
                };
                let sid = params
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let cfg_id = params.get("configId").and_then(Value::as_str).unwrap_or("");
                let value = params.get("value").and_then(Value::as_str).unwrap_or("");
                let maybe_arc = sessions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(sid)
                    .cloned();
                let Some(arc) = maybe_arc else {
                    transport.send_error(&id, RPC_ERR_SESSION_NOT_FOUND, "unknown sessionId");
                    continue;
                };
                let mut g = arc.lock().unwrap_or_else(|e| e.into_inner());
                match cfg_id {
                    "model" if !value.trim().is_empty() => {
                        g.runner.config_mut().model = value.trim().to_owned();
                        let _ = g.session.append_model_change(value.trim());
                        let desc = g.descriptor_payload();
                        transport
                            .send_response(&id, json!({ "configOptions": desc["configOptions"] }));
                    }
                    "mode" => match g.set_mode(value.trim()) {
                        Ok(()) => {
                            let desc = g.descriptor_payload();
                            transport.send_response(
                                &id,
                                json!({ "configOptions": desc["configOptions"] }),
                            );
                        }
                        Err(err) => transport.send_error(&id, RPC_ERR_INVALID_PARAMS, &err),
                    },
                    other => {
                        transport.send_error(
                            &id,
                            RPC_ERR_INVALID_PARAMS,
                            &format!("unsupported configId {other:?}"),
                        );
                    }
                }
            }
            "session/cancel" => {
                let sid = params
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if let Some(tok) = active_cancels
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(sid)
                    .cloned()
                {
                    tok.cancel("acp_session_cancel");
                }
                if let Some(id) = req_id {
                    transport.send_response(&id, json!({ "cancelled": true }));
                }
            }
            "session/prompt" => {
                let Some(id) = req_id else {
                    continue;
                };
                let Some(sid) = params
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                else {
                    transport.send_error(&id, RPC_ERR_INVALID_PARAMS, "missing sessionId");
                    continue;
                };
                let prompt_text = match extract_prompt_text(&params) {
                    Ok(t) => t,
                    Err(err) => {
                        transport.send_error(&id, RPC_ERR_INVALID_PARAMS, &err);
                        continue;
                    }
                };
                let sess_arc = sessions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&sid)
                    .cloned();
                let Some(sess_arc) = sess_arc else {
                    transport.send_error(
                        &id,
                        RPC_ERR_SESSION_NOT_FOUND,
                        &format!("unknown sessionId {sid:?}"),
                    );
                    continue;
                };

                let cancel = CancelToken::new();
                active_cancels
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(sid.clone(), cancel.clone());

                let transport_bg = Arc::clone(&transport);
                let cancels_bg = Arc::clone(&active_cancels);
                let handle = thread::spawn(move || {
                    let mut state = sess_arc.lock().unwrap_or_else(|e| e.into_inner());
                    let mut history = state.session.active_branch_messages();
                    let user_msg = Message::text(Role::User, prompt_text);
                    history.push(user_msg.clone());
                    let prior_len = history.len();

                    let turn_num = state.turn_counter;
                    state.turn_counter = state.turn_counter.saturating_add(1);
                    state.runner.config_mut().task_id = format!("{sid}-t{turn_num}");

                    let sink = AcpEventSink::new(
                        sid.clone(),
                        state.workspace.clone(),
                        Arc::clone(&transport_bg),
                    );
                    let gate = AcpApprovalGate {
                        session_id: sid.clone(),
                        transport: Arc::clone(&transport_bg),
                        require_approval: state.mode == "default",
                        session_approved_tools: Arc::clone(&state.session_approved_tools),
                    };

                    let res = state
                        .runner
                        .run_turn(&history, Some(&sink), Some(&gate), &cancel);

                    cancels_bg
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&sid);

                    match res {
                        Ok(run_res) => {
                            if !sink.did_stream_text() && !run_res.output.is_empty() {
                                sink.emit_update(json!({
                                    "sessionUpdate": "agent_message_chunk",
                                    "content": { "type": "text", "text": run_res.output },
                                }));
                            }
                            let pre_cp_id = run_res
                                .pre_turn_checkpoint
                                .as_ref()
                                .map(|c| c.id.clone())
                                .or_else(|| {
                                    state.session.active_leaf_checkpoint().map(str::to_owned)
                                });
                            let _ = state
                                .session
                                .append_message_with_checkpoint(&user_msg, pre_cp_id);
                            let non_system: Vec<&Message> = run_res
                                .outcome
                                .messages
                                .iter()
                                .filter(|m| m.role != Role::System)
                                .collect();
                            let new_msgs: Vec<&Message> =
                                non_system.into_iter().skip(prior_len).collect();
                            let last_idx = new_msgs.len().saturating_sub(1);
                            let post_cp_id =
                                run_res.workspace_checkpoint.as_ref().map(|c| c.id.clone());
                            for (idx, m) in new_msgs.into_iter().enumerate() {
                                let cp = if idx == last_idx {
                                    post_cp_id.clone()
                                } else {
                                    None
                                };
                                let _ = state.session.append_message_with_checkpoint(m, cp);
                            }

                            let stop_reason = if cancel.is_cancelled()
                                || run_res.outcome.kind == TerminalKind::Aborted
                            {
                                "cancelled"
                            } else if run_res.outcome.finish_reason.as_deref() == Some("length") {
                                "max_tokens"
                            } else {
                                "end_turn"
                            };

                            let totals = &run_res.outcome.usage_totals;
                            transport_bg.send_response(
                                &id,
                                json!({
                                    "stopReason": stop_reason,
                                    "usage": {
                                        "inputTokens": totals.input_tokens,
                                        "outputTokens": totals.output_tokens,
                                        "totalTokens": totals.input_tokens.saturating_add(totals.output_tokens),
                                        "cacheReadTokens": totals.cache_read_tokens,
                                    },
                                    "_meta": {
                                        "preTurnCheckpointId": run_res.pre_turn_checkpoint.as_ref().map(|c| &c.id),
                                        "workspaceCheckpointId": run_res.workspace_checkpoint.as_ref().map(|c| &c.id),
                                    },
                                }),
                            );
                        }
                        Err(err) => {
                            transport_bg.send_error(&id, RPC_ERR_INTERNAL, &err);
                        }
                    }
                });
                workers.push(handle);
            }
            other => {
                if let Some(id) = req_id {
                    transport.send_error(
                        &id,
                        RPC_ERR_METHOD_NOT_FOUND,
                        &format!("Method not found: {other}"),
                    );
                }
            }
        }
    }

    // Cancel any active turns on stdin EOF and join all worker threads cleanly.
    for tok in active_cancels
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .values()
    {
        tok.cancel("acp_stdin_eof");
    }
    transport.cancel_all_pending();
    for handle in workers {
        let _ = handle.join();
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::net::TcpListener;
    use std::sync::mpsc;

    /// In-memory line channel implementing `BufRead` / `Write` for deterministic
    /// bidirectional JSON-RPC 2.0 ACP lifecycle tests (zero external processes).
    struct ChannelReader {
        rx: mpsc::Receiver<String>,
        buf: Vec<u8>,
        pos: usize,
    }

    impl Read for ChannelReader {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            let avail = self.fill_buf()?;
            let n = avail.len().min(out.len());
            out[..n].copy_from_slice(&avail[..n]);
            self.consume(n);
            Ok(n)
        }
    }

    impl BufRead for ChannelReader {
        fn fill_buf(&mut self) -> io::Result<&[u8]> {
            if self.pos >= self.buf.len() {
                self.buf.clear();
                self.pos = 0;
                if let Ok(line) = self.rx.recv() {
                    self.buf.extend_from_slice(line.as_bytes());
                }
            }
            Ok(&self.buf[self.pos..])
        }

        fn consume(&mut self, amt: usize) {
            self.pos = (self.pos + amt).min(self.buf.len());
        }
    }

    struct ChannelWriter {
        tx: mpsc::Sender<String>,
        acc: Vec<u8>,
    }

    impl Write for ChannelWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.acc.extend_from_slice(buf);
            while let Some(pos) = self.acc.iter().position(|&b| b == b'\n') {
                let line_bytes: Vec<u8> = self.acc.drain(..=pos).collect();
                let line = String::from_utf8_lossy(&line_bytes).into_owned();
                let _ = self.tx.send(line);
            }
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn spawn_mock_openai(responses: Vec<String>) -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            for sse in responses {
                let (mut stream, _) = listener.accept().expect("accept");
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                let head_end;
                loop {
                    let n = stream.read(&mut buf).unwrap();
                    if n == 0 {
                        head_end = raw.len();
                        break;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        head_end = pos + 4;
                        break;
                    }
                }
                let head = String::from_utf8_lossy(&raw[..head_end]);
                let cl = head
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                while raw.len() < head_end + cl {
                    let n = stream.read(&mut buf).unwrap();
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buf[..n]);
                }
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{sse}"
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });
        (format!("http://{addr}/v1"), handle)
    }

    fn sse_tool_call(id: &str, name: &str, args: &Value) -> String {
        let c1 = json!({
            "id": format!("chatcmpl-{id}"),
            "object": "chat.completion.chunk",
            "created": 1,
            "model": "test-model",
            "choices": [{
                "index": 0,
                "delta": {
                    "role": "assistant",
                    "tool_calls": [{
                        "index": 0,
                        "id": id,
                        "type": "function",
                        "function": {
                            "name": name,
                            "arguments": args.to_string(),
                        }
                    }]
                },
                "finish_reason": null
            }]
        });
        let c2 = json!({
            "id": format!("chatcmpl-{id}"),
            "object": "chat.completion.chunk",
            "created": 1,
            "model": "test-model",
            "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]
        });
        format!("data: {c1}\n\ndata: {c2}\n\ndata: [DONE]\n\n")
    }

    fn sse_final_text(text: &str) -> String {
        let c1 = json!({
            "id": "chatcmpl-final",
            "object": "chat.completion.chunk",
            "created": 1,
            "model": "test-model",
            "choices": [{
                "index": 0,
                "delta": {"role": "assistant", "content": text},
                "finish_reason": null
            }]
        });
        let c2 = json!({
            "id": "chatcmpl-final",
            "object": "chat.completion.chunk",
            "created": 1,
            "model": "test-model",
            "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]
        });
        format!("data: {c1}\n\ndata: {c2}\n\ndata: [DONE]\n\n")
    }

    #[test]
    fn acp_full_jsonrpc_lifecycle_approvals_diffs_cancel_and_session_load() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("workspace");
        let sessions_dir = tmp.path().join("sessions");
        let cp_dir = tmp.path().join("checkpoints");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&sessions_dir).unwrap();
        std::fs::write(ws.join("hello.txt"), "before\n").unwrap();

        let (base_url, mock_srv) = spawn_mock_openai(vec![
            // Turn 1: write_file (triggers approval + ACP diff!) -> final text
            sse_tool_call(
                "tc_write_1",
                "write_file",
                &json!({"path": "hello.txt", "content": "after\n"}),
            ),
            sse_final_text("Updated hello.txt cleanly."),
            // Turn 2: write_file that will be cancelled while waiting on permission!
            sse_tool_call(
                "tc_cancel_2",
                "write_file",
                &json!({"path": "never.txt", "content": "nope\n"}),
            ),
        ]);

        let cfg = AcpServerConfig {
            default_cwd: ws.clone(),
            model: "test-model".to_owned(),
            provider_url: base_url,
            api_key_env: None,
            protocol_override: Some("openai".to_owned()),
            profile: ToolProfile::MinimalCoding,
            reasoning_effort: None,
            require_approval: true,
            sessions_dir: sessions_dir.clone(),
            checkpoint_store_root: Some(cp_dir),
            mcp_config_paths: Vec::new(),
            hooks_config_path: None,
            disable_auto_hooks: true,
        };

        let (c2s_tx, c2s_rx) = mpsc::channel::<String>();
        let (s2c_tx, s2c_rx) = mpsc::channel::<String>();
        let cfg_clone = cfg.clone();
        let server_thread = thread::spawn(move || {
            serve_acp_stdio(
                cfg_clone,
                ChannelReader {
                    rx: c2s_rx,
                    buf: Vec::new(),
                    pos: 0,
                },
                ChannelWriter {
                    tx: s2c_tx,
                    acc: Vec::new(),
                },
            )
        });

        let send = |tx: &mpsc::Sender<String>, val: Value| {
            tx.send(format!("{val}\n")).unwrap();
        };
        let recv = |rx: &mpsc::Receiver<String>| -> Value {
            let line = rx
                .recv_timeout(std::time::Duration::from_secs(15))
                .expect("expected ACP frame from server");
            serde_json::from_str(line.trim()).expect("valid JSON-RPC frame")
        };

        // 1. initialize
        send(
            &c2s_tx,
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": 1}}),
        );
        let init_resp = recv(&s2c_rx);
        assert_eq!(init_resp["id"], 1);
        assert_eq!(init_resp["result"]["protocolVersion"], 1);
        assert_eq!(init_resp["result"]["agentInfo"]["name"], "tofu");
        assert_eq!(
            init_resp["result"]["agentCapabilities"]["loadSession"],
            true
        );

        // 2. session/new
        send(
            &c2s_tx,
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "session/new",
                "params": { "cwd": ws.to_string_lossy(), "mcpServers": [] }
            }),
        );
        let new_resp = recv(&s2c_rx);
        assert_eq!(new_resp["id"], 2);
        let session_id = new_resp["result"]["sessionId"]
            .as_str()
            .expect("sessionId")
            .to_owned();
        assert!(!session_id.is_empty());

        // 3. session/prompt -> expects `session/request_permission`, tool_call, tool_call_update(diff), agent_message_chunk, done!
        send(
            &c2s_tx,
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "session/prompt",
                "params": {
                    "sessionId": session_id,
                    "prompt": [{ "type": "text", "text": "Update hello.txt" }]
                }
            }),
        );

        let mut saw_permission = false;
        let mut saw_diff = false;
        let mut saw_message_chunk = false;
        let prompt_resp = loop {
            let frame = recv(&s2c_rx);
            if frame.get("method").and_then(Value::as_str) == Some("session/request_permission") {
                saw_permission = true;
                let perm_id = frame["id"].clone();
                send(
                    &c2s_tx,
                    json!({
                        "jsonrpc": "2.0",
                        "id": perm_id,
                        "result": {
                            "outcome": { "outcome": "selected", "optionId": "allow_once" }
                        }
                    }),
                );
                continue;
            }
            if frame.get("method").and_then(Value::as_str) == Some("session/update") {
                let upd = &frame["params"]["update"];
                if upd["sessionUpdate"] == "tool_call_update" {
                    if let Some(items) = upd["content"].as_array() {
                        if items.iter().any(|c| {
                            c["type"] == "diff"
                                && c["path"] == "hello.txt"
                                && c["oldText"] == "before\n"
                                && c["newText"] == "after\n"
                        }) {
                            saw_diff = true;
                        }
                    }
                }
                if upd["sessionUpdate"] == "agent_message_chunk"
                    && upd["content"]["text"]
                        .as_str()
                        .is_some_and(|t| t.contains("Updated hello.txt"))
                {
                    saw_message_chunk = true;
                }
                continue;
            }
            if frame.get("id") == Some(&json!(3)) {
                break frame;
            }
        };

        assert!(
            saw_permission,
            "must request IDE permission before write_file"
        );
        assert!(saw_diff, "must emit ACP diff content block on file edit");
        assert!(saw_message_chunk, "must stream agent_message_chunk deltas");
        assert_eq!(prompt_resp["result"]["stopReason"], "end_turn");
        assert!(
            prompt_resp["result"]["_meta"]["workspaceCheckpointId"]
                .as_str()
                .is_some(),
            "mutating ACP turn must capture shadow-git workspace checkpoint"
        );
        assert_eq!(
            std::fs::read_to_string(ws.join("hello.txt")).unwrap(),
            "after\n"
        );

        // 4. session/cancel while blocked in `session/request_permission`!
        send(
            &c2s_tx,
            json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "session/prompt",
                "params": {
                    "sessionId": session_id,
                    "prompt": [{ "type": "text", "text": "Write never.txt" }]
                }
            }),
        );
        let cancel_resp = loop {
            let frame = recv(&s2c_rx);
            if frame.get("method").and_then(Value::as_str) == Some("session/request_permission") {
                // Cancel instead of approving!
                send(
                    &c2s_tx,
                    json!({
                        "jsonrpc": "2.0",
                        "method": "session/cancel",
                        "params": { "sessionId": session_id }
                    }),
                );
                continue;
            }
            if frame.get("id") == Some(&json!(4)) {
                break frame;
            }
        };
        assert_eq!(cancel_resp["result"]["stopReason"], "cancelled");
        assert!(!ws.join("never.txt").exists());

        // Shut down first server cleanly via stdin EOF.
        drop(c2s_tx);
        assert_eq!(server_thread.join().unwrap(), 0);
        mock_srv.join().unwrap();

        // 5. Cold-start a brand-new ACP server instance and verify `session/load`
        //    hydrates the persisted JSONL session and replays prior history chunks!
        let (c2s_tx2, c2s_rx2) = mpsc::channel::<String>();
        let (s2c_tx2, s2c_rx2) = mpsc::channel::<String>();
        let server_thread2 = thread::spawn(move || {
            serve_acp_stdio(
                cfg,
                ChannelReader {
                    rx: c2s_rx2,
                    buf: Vec::new(),
                    pos: 0,
                },
                ChannelWriter {
                    tx: s2c_tx2,
                    acc: Vec::new(),
                },
            )
        });
        send(
            &c2s_tx2,
            json!({
                "jsonrpc": "2.0",
                "id": 10,
                "method": "session/load",
                "params": { "sessionId": session_id, "cwd": ws.to_string_lossy() }
            }),
        );
        let mut replayed_user = false;
        let mut replayed_assistant = false;
        let load_resp = loop {
            let frame = recv(&s2c_rx2);
            if frame.get("method").and_then(Value::as_str) == Some("session/update") {
                let upd = &frame["params"]["update"];
                if upd["sessionUpdate"] == "user_message_chunk"
                    && upd["content"]["text"] == "Update hello.txt"
                {
                    replayed_user = true;
                }
                if upd["sessionUpdate"] == "agent_message_chunk"
                    && upd["content"]["text"]
                        .as_str()
                        .is_some_and(|t| t.contains("Updated hello.txt"))
                {
                    replayed_assistant = true;
                }
                continue;
            }
            if frame.get("id") == Some(&json!(10)) {
                break frame;
            }
        };
        assert_eq!(load_resp["result"]["sessionId"], session_id);
        assert!(replayed_user && replayed_assistant);

        drop(c2s_tx2);
        assert_eq!(server_thread2.join().unwrap(), 0);
    }

    #[test]
    fn w28_serve_acp_stdio_rejects_oversize_json_rpc_line() {
        use std::sync::atomic::AtomicUsize;

        struct RepeatCountingReader {
            fill_len: usize,
            suffix: &'static [u8],
            pos: usize,
            consumed: Arc<AtomicUsize>,
            chunk: [u8; 8192],
        }

        impl Read for RepeatCountingReader {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                let avail = self.fill_buf()?;
                let n = avail.len().min(buf.len());
                buf[..n].copy_from_slice(&avail[..n]);
                self.consume(n);
                Ok(n)
            }
        }

        impl BufRead for RepeatCountingReader {
            fn fill_buf(&mut self) -> io::Result<&[u8]> {
                if self.pos < self.fill_len {
                    let rem = (self.fill_len - self.pos).min(self.chunk.len());
                    Ok(&self.chunk[..rem])
                } else {
                    let soff = self.pos - self.fill_len;
                    Ok(self.suffix.get(soff..).unwrap_or(&[]))
                }
            }

            fn consume(&mut self, amt: usize) {
                self.pos = self.pos.saturating_add(amt);
                self.consumed.fetch_add(amt, Ordering::Relaxed);
            }
        }

        struct SharedWriter(Arc<Mutex<Vec<u8>>>);
        impl Write for SharedWriter {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.0
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let cfg = AcpServerConfig {
            default_cwd: dir.path().to_path_buf(),
            model: "test-model".to_owned(),
            provider_url: "http://127.0.0.1:1".to_owned(),
            api_key_env: None,
            protocol_override: Some("openai".to_owned()),
            profile: ToolProfile::MinimalCoding,
            reasoning_effort: None,
            require_approval: true,
            sessions_dir: dir.path().join("sessions"),
            checkpoint_store_root: Some(dir.path().join("cp")),
            mcp_config_paths: Vec::new(),
            hooks_config_path: None,
            disable_auto_hooks: true,
        };
        let consumed = Arc::new(AtomicUsize::new(0));
        let reader = RepeatCountingReader {
            fill_len: MAX_FRAME_BODY_BYTES + 4096,
            suffix: b"\n{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":1}}\n",
            pos: 0,
            consumed: Arc::clone(&consumed),
            chunk: [b'x'; 8192],
        };
        let output = Arc::new(Mutex::new(Vec::new()));
        let code = serve_acp_stdio(cfg, reader, SharedWriter(Arc::clone(&output)));
        assert_eq!(code, 0);
        let read_bytes = consumed.load(Ordering::Relaxed);
        assert!(
            read_bytes <= MAX_FRAME_BODY_BYTES + 1,
            "consumed {read_bytes} bytes past MAX_FRAME_BODY_BYTES"
        );
        let written = output.lock().unwrap_or_else(|e| e.into_inner());
        assert!(
            written.is_empty(),
            "expected no JSON-RPC reply after oversized frame, got {}",
            String::from_utf8_lossy(&written)
        );
    }
}
