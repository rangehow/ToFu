//! Mode C: Ephemeral, per-attempt authenticated loopback MCP tool bridge for
//! external coding CLIs (`antigravity`, `opencode`, `command_code`, `codex`,
//! `claude`, `qwen`, `kiro`, `copilot`, `gemini`).
//!
//! When an external CLI runs a ToFu Turn — especially as a Lead/Coordinator
//! (`GlobalRouterL0`, `ProjectCoordinatorL1`, or bound `coordinator_report`) or
//! as a resource/swarm-enabled chat or worker — this bridge exposes ONLY the
//! Turn's authorized ToFu domain tools (delegation, review, progress reporting,
//! multi-supply `resource_brief`/`resource_storage`/`resource_execute`,
//! `project_memory`, conversation supervision, and `spawn_agents`) over a
//! loopback Streamable HTTP MCP server (`http://127.0.0.1:<port>/mcp`).
//!
//! Security invariants:
//! - Strictly bound to `127.0.0.1:0` (OS-assigned ephemeral port).
//! - Fresh 256-bit random Bearer token per attempt, verified in constant time.
//! - Fail-closed HTTP 401 on missing/invalid auth, HTTP 405 on non-POST,
//!   HTTP 404 on unknown paths, HTTP 413 on oversized bodies.
//! - Tool allowlist is intersected with the Turn's actual `ProductionToolPort`
//!   authorizations; non-allowlisted tools are rejected with JSON-RPC `-32602`.
//! - Every tool execution is backed directly by the Turn's `ToolPort` and
//!   emits live `origin = "tofu_tool"` events into the Turn's durable stream.
//! - RAII `Drop` shuts down the listener and joins the accept thread cleanly.

use crate::engine::cancel::CancelToken;
use crate::engine::ports::ToolPort;
use crate::engine::serve::swarm_native;
use crate::engine::tools::{
    coordinator_board, coordinator_report, storage_tools, surface, swarm_archive,
    ProductionToolPort,
};
use crate::engine::types::{ToolCall, ToolRun};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// Protocol framing safety bound for one JSON-RPC request body (4 MiB).
const MAX_MCP_BRIDGE_BODY_BYTES: usize = 4 * 1024 * 1024;
/// Protocol framing safety bound for HTTP request header block (64 KiB).
const MAX_MCP_BRIDGE_HEADER_BYTES: usize = 64 * 1024;
/// Socket liveness timeout for reading/writing one loopback HTTP exchange.
const MCP_BRIDGE_IO_TIMEOUT: Duration = Duration::from_secs(30);
/// Default MCP protocol version advertised when the client omits one.
const DEFAULT_MCP_PROTOCOL_VERSION: &str = "2025-03-26";
/// Canonical MCP server name exposed to external CLIs.
pub(super) const TOFU_MCP_SERVER_NAME: &str = "tofu";

/// ToFu domain tools eligible for Mode C Coordinator / Lead external CLI turns.
/// Local filesystem/shell tools remain owned by the external CLI itself.
const COORDINATOR_BRIDGE_TOOL_ALLOWLIST: &[&str] = &[
    // Project coordination & delegation
    "delegate_project_work",
    "review_project_work",
    "cancel_project_work",
    "update_task_progress",
    "project_assignments",
    "list_projects",
    "report_to_user",
    "update_coordinator_board",
    "project_memory",
    "project_knowledge",
    // Multi-supply & resource fabric
    "resource_brief",
    "resource_query",
    "resource_storage",
    "resource_execute",
    // Conversation supervision
    "list_conversations",
    "inspect_conversation",
    "send_conversation_message",
    "start_conversation",
    "watch_conversation",
    // Agent swarms
    "spawn_agents",
    "manage_agents",
    "swarm_archive",
];

/// ToFu domain tools eligible for standard chat / worker external CLI turns.
const STANDARD_BRIDGE_TOOL_ALLOWLIST: &[&str] = &[
    "resource_brief",
    "resource_query",
    "resource_storage",
    "resource_execute",
    "project_memory",
    "project_knowledge",
    "spawn_agents",
    "manage_agents",
    "swarm_archive",
];

/// One MCP tool definition served via `tools/list`.
#[derive(Clone, Debug)]
pub(super) struct BridgeToolSpec {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

/// Live lifecycle event emitted when an external CLI calls a ToFu tool over
/// the Mode C loopback MCP bridge.
#[derive(Clone, Debug)]
pub(super) enum ExternalMcpToolEvent {
    Started {
        tool_call_id: String,
        tool_name: String,
        arguments: String,
        arguments_preview: String,
    },
    Completed {
        tool_call_id: String,
        tool_name: String,
        arguments: String,
        arguments_preview: String,
        output: String,
        is_error: bool,
    },
}

pub(super) type BridgeEventCallback = Arc<dyn Fn(ExternalMcpToolEvent) + Send + Sync>;

/// Collect the exact authorized ToFu MCP tool specifications permitted for the
/// given Turn's [`ProductionToolPort`]. Only tools explicitly registered on
/// `port.tool_schemas` (and not disabled) are exposed.
pub(super) fn collect_bridge_tools(
    port: &ProductionToolPort,
    is_coordinator: bool,
    coordinator_accepts_files: bool,
) -> BTreeMap<String, BridgeToolSpec> {
    let allowlist = if is_coordinator {
        COORDINATOR_BRIDGE_TOOL_ALLOWLIST
    } else {
        STANDARD_BRIDGE_TOOL_ALLOWLIST
    };
    let static_specs = surface::all_tool_specifications();
    let dynamic_specs = build_dynamic_bridge_specs(coordinator_accepts_files);
    let mut out = BTreeMap::new();
    for &name in allowlist {
        if !port.tool_schemas.contains_key(name) {
            continue;
        }
        let spec_val = dynamic_specs.get(name).or_else(|| static_specs.get(name));
        let description = spec_val
            .and_then(|v| v["function"]["description"].as_str())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("ToFu domain tool")
            .to_owned();
        let input_schema = port
            .tool_schemas
            .get(name)
            .cloned()
            .filter(|v| v.is_object())
            .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
        out.insert(
            name.to_owned(),
            BridgeToolSpec {
                name: name.to_owned(),
                description,
                input_schema,
            },
        );
    }
    out
}

fn build_dynamic_bridge_specs(coordinator_accepts_files: bool) -> BTreeMap<String, Value> {
    let mut map = BTreeMap::new();
    map.insert(
        coordinator_report::NAME.to_owned(),
        coordinator_report::specification(coordinator_accepts_files).clone(),
    );
    map.insert(
        coordinator_board::NAME.to_owned(),
        coordinator_board::specification().clone(),
    );
    map.insert(swarm_native::TOOL.to_owned(), swarm_native::specification());
    map.insert(
        swarm_archive::NAME.to_owned(),
        swarm_archive::specification(),
    );
    map.insert(
        "manage_agents".to_owned(),
        storage_tools::manage_agents_specification(),
    );
    map
}

struct BridgeState {
    bearer_token: String,
    tool_port: Arc<dyn ToolPort>,
    tools: BTreeMap<String, BridgeToolSpec>,
    cancel: CancelToken,
    on_event: Option<BridgeEventCallback>,
    call_seq: AtomicU32,
}

/// Live ephemeral loopback MCP HTTP server scoped to a single external CLI
/// Turn attempt. Shuts down automatically when dropped.
pub(super) struct ExternalMcpBridge {
    addr: SocketAddr,
    bearer_token: String,
    tool_names: Vec<String>,
    shutdown: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
}

impl ExternalMcpBridge {
    /// Start an ephemeral loopback MCP HTTP bridge serving `tools` backed by
    /// `tool_port`. Returns `Err` only if loopback TCP binding fails.
    pub(super) fn start(
        tool_port: Arc<dyn ToolPort>,
        tools: BTreeMap<String, BridgeToolSpec>,
        cancel: CancelToken,
        on_event: Option<BridgeEventCallback>,
    ) -> std::io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let bearer_token = crate::round::random_hex(32);
        let tool_names: Vec<String> = tools.keys().cloned().collect();
        let shutdown = Arc::new(AtomicBool::new(false));
        let state = Arc::new(BridgeState {
            bearer_token: bearer_token.clone(),
            tool_port,
            tools,
            cancel,
            on_event,
            call_seq: AtomicU32::new(0),
        });
        let shutdown_bg = Arc::clone(&shutdown);
        let accept_thread = thread::Builder::new()
            .name("tofu-ext-mcp-bridge".into())
            .spawn(move || {
                accept_loop(listener, shutdown_bg, state);
            })?;
        Ok(Self {
            addr,
            bearer_token,
            tool_names,
            shutdown,
            accept_thread: Some(accept_thread),
        })
    }

    pub(super) fn endpoint_url(&self) -> String {
        format!("http://127.0.0.1:{}/mcp", self.addr.port())
    }

    #[cfg(test)]
    pub(super) fn bearer_token(&self) -> &str {
        &self.bearer_token
    }

    /// Format the `mcp_servers` runtime binding option expected by `driver`
    /// and merge it cleanly with any caller-supplied `options["mcp_servers"]`.
    pub(super) fn inject_into_options(&self, driver: &str, options: &mut BTreeMap<String, Value>) {
        let auth_header = format!("Bearer {}", self.bearer_token);
        let url = self.endpoint_url();
        match driver {
            "codex_app_server" => {
                let mut map = options
                    .get("mcp_servers")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                map.insert(
                    TOFU_MCP_SERVER_NAME.to_owned(),
                    json!({
                        "url": url,
                        "http_headers": {
                            "Authorization": auth_header,
                        },
                    }),
                );
                options.insert("mcp_servers".to_owned(), Value::Object(map));
            }
            "claude_code" => {
                let mut map = options
                    .get("mcp_servers")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                map.insert(
                    TOFU_MCP_SERVER_NAME.to_owned(),
                    json!({
                        "type": "http",
                        "url": url,
                        "headers": {
                            "Authorization": auth_header,
                        },
                    }),
                );
                options.insert("mcp_servers".to_owned(), Value::Object(map));
            }
            _ => {
                // Unified ACP v1 (`mcpServers` array in `session/new` and `session/resume`).
                let mut arr = options
                    .get("mcp_servers")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                arr.retain(|entry| {
                    entry.get("name").and_then(Value::as_str) != Some(TOFU_MCP_SERVER_NAME)
                });
                arr.push(json!({
                    "name": TOFU_MCP_SERVER_NAME,
                    "type": "http",
                    "url": url,
                    "headers": [
                        {
                            "name": "Authorization",
                            "value": auth_header,
                        }
                    ],
                }));
                options.insert("mcp_servers".to_owned(), Value::Array(arr));
            }
        }
    }

    /// Concise system/handoff guidance informing the external CLI about the
    /// live authorized ToFu MCP tools available on this Turn.
    pub(super) fn prompt_guidance(&self, is_coordinator: bool) -> String {
        if self.tool_names.is_empty() {
            return String::new();
        }
        let listed = self.tool_names.join(", ");
        if is_coordinator {
            format!(
                "[ToFu Coordinator MCP Bridge (`{TOFU_MCP_SERVER_NAME}`)]\n\
                 You are running as an authorized ToFu Coordinator/Lead via an external CLI runtime. \
                 Call the mounted `{TOFU_MCP_SERVER_NAME}` MCP server tools to coordinate workers, inspect available supply/quotas, and report progress: {listed}."
            )
        } else {
            format!(
                "[ToFu MCP Bridge (`{TOFU_MCP_SERVER_NAME}`)]\n\
                 ToFu domain tools are mounted on the `{TOFU_MCP_SERVER_NAME}` MCP server for this Turn: {listed}."
            )
        }
    }
}

impl Drop for ExternalMcpBridge {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        // Unblock `listener.accept()` with one loopback poke.
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(200));
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
    }
}

fn accept_loop(listener: TcpListener, shutdown: Arc<AtomicBool>, state: Arc<BridgeState>) {
    for stream in listener.incoming() {
        if shutdown.load(Ordering::SeqCst) {
            break;
        }
        let Ok(stream) = stream else {
            if shutdown.load(Ordering::SeqCst) {
                break;
            }
            continue;
        };
        let state_conn = Arc::clone(&state);
        let shutdown_conn = Arc::clone(&shutdown);
        // Spawn one OS thread per connection so concurrent MCP tool calls never
        // serialize behind a fixed pool (Standing Principle #3).
        let _ = thread::Builder::new()
            .name("tofu-ext-mcp-conn".into())
            .spawn(move || {
                if !shutdown_conn.load(Ordering::SeqCst) {
                    handle_connection(stream, &state_conn);
                }
            });
    }
}

use tofu_bytes_util::constant_time_eq;

struct ParsedHttpRequest {
    method: String,
    path: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

enum HttpParseError {
    Empty,
    BadRequest(&'static str),
    PayloadTooLarge,
}

fn read_http_request(stream: &TcpStream) -> Result<ParsedHttpRequest, HttpParseError> {
    let mut reader = BufReader::new(stream);
    let mut request_line = String::new();
    let n = reader
        .read_line(&mut request_line)
        .map_err(|_| HttpParseError::Empty)?;
    if n == 0 {
        return Err(HttpParseError::Empty);
    }
    let mut parts = request_line
        .trim_end_matches(['\r', '\n'])
        .split_whitespace();
    let method = parts
        .next()
        .ok_or(HttpParseError::BadRequest("missing HTTP method"))?
        .to_ascii_uppercase();
    let raw_target = parts
        .next()
        .ok_or(HttpParseError::BadRequest("missing HTTP target"))?;
    let path = raw_target
        .split_once('?')
        .map_or(raw_target, |(p, _)| p)
        .to_owned();

    let mut headers = BTreeMap::new();
    let mut header_bytes = request_line.len();
    loop {
        let mut line = String::new();
        let read = reader
            .read_line(&mut line)
            .map_err(|_| HttpParseError::BadRequest("truncated headers"))?;
        if read == 0 {
            return Err(HttpParseError::BadRequest("unexpected EOF in headers"));
        }
        header_bytes += read;
        if header_bytes > MAX_MCP_BRIDGE_HEADER_BYTES {
            return Err(HttpParseError::PayloadTooLarge);
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }

    let is_chunked = headers
        .get("transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));
    let body = if is_chunked {
        read_chunked_body(&mut reader)?
    } else if let Some(len_str) = headers.get("content-length") {
        let len: usize = len_str
            .parse()
            .map_err(|_| HttpParseError::BadRequest("invalid Content-Length"))?;
        if len > MAX_MCP_BRIDGE_BODY_BYTES {
            return Err(HttpParseError::PayloadTooLarge);
        }
        let mut buf = vec![0u8; len];
        reader
            .read_exact(&mut buf)
            .map_err(|_| HttpParseError::BadRequest("truncated HTTP body"))?;
        buf
    } else {
        Vec::new()
    };

    Ok(ParsedHttpRequest {
        method,
        path,
        headers,
        body,
    })
}

fn read_chunked_body<R: BufRead>(reader: &mut R) -> Result<Vec<u8>, HttpParseError> {
    let mut out = Vec::new();
    loop {
        let mut size_line = String::new();
        let read = reader
            .read_line(&mut size_line)
            .map_err(|_| HttpParseError::BadRequest("truncated chunk size"))?;
        if read == 0 {
            return Err(HttpParseError::BadRequest("unexpected EOF in chunked body"));
        }
        let size_hex = size_line
            .trim()
            .split_once(';')
            .map_or(size_line.trim(), |(sz, _)| sz.trim());
        let chunk_len = usize::from_str_radix(size_hex, 16)
            .map_err(|_| HttpParseError::BadRequest("invalid chunk size"))?;
        if chunk_len == 0 {
            // Drain optional trailers until empty CRLF line.
            loop {
                let mut trailer = String::new();
                let n = reader
                    .read_line(&mut trailer)
                    .map_err(|_| HttpParseError::BadRequest("truncated chunk trailer"))?;
                if n == 0 || trailer.trim_end_matches(['\r', '\n']).is_empty() {
                    break;
                }
            }
            break;
        }
        if out.len().saturating_add(chunk_len) > MAX_MCP_BRIDGE_BODY_BYTES {
            return Err(HttpParseError::PayloadTooLarge);
        }
        let start = out.len();
        out.resize(start + chunk_len, 0);
        reader
            .read_exact(&mut out[start..])
            .map_err(|_| HttpParseError::BadRequest("truncated chunk payload"))?;
        let mut crlf = [0u8; 2];
        reader
            .read_exact(&mut crlf)
            .map_err(|_| HttpParseError::BadRequest("missing chunk CRLF"))?;
    }
    Ok(out)
}

fn write_http_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    extra_headers: &[(&str, &str)],
    body: &[u8],
) {
    let mut resp = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in extra_headers {
        resp.push_str(&format!("{k}: {v}\r\n"));
    }
    resp.push_str("\r\n");
    let _ = stream.write_all(resp.as_bytes());
    if !body.is_empty() {
        let _ = stream.write_all(body);
    }
    let _ = stream.flush();
}

fn handle_connection(mut stream: TcpStream, state: &BridgeState) {
    let _ = stream.set_read_timeout(Some(MCP_BRIDGE_IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(MCP_BRIDGE_IO_TIMEOUT));

    let req = match read_http_request(&stream) {
        Ok(req) => req,
        Err(HttpParseError::Empty) => return,
        Err(HttpParseError::PayloadTooLarge) => {
            write_http_response(
                &mut stream,
                413,
                "Payload Too Large",
                &[],
                br#"{"error":"payload_too_large"}"#,
            );
            return;
        }
        Err(HttpParseError::BadRequest(detail)) => {
            let body = serde_json::to_vec(&json!({"error": detail})).unwrap_or_default();
            write_http_response(&mut stream, 400, "Bad Request", &[], &body);
            return;
        }
    };

    if req.path != "/mcp" {
        write_http_response(
            &mut stream,
            404,
            "Not Found",
            &[],
            br#"{"error":"not_found"}"#,
        );
        return;
    }

    // Fail-closed Bearer token authentication checked BEFORE method or body dispatch.
    let expected = format!("Bearer {}", state.bearer_token);
    let authed = req
        .headers
        .get("authorization")
        .is_some_and(|got| constant_time_eq(got.as_bytes(), expected.as_bytes()));
    if !authed {
        write_http_response(
            &mut stream,
            401,
            "Unauthorized",
            &[("WWW-Authenticate", "Bearer")],
            br#"{"error":"unauthorized"}"#,
        );
        return;
    }

    if req.method != "POST" {
        write_http_response(
            &mut stream,
            405,
            "Method Not Allowed",
            &[("Allow", "POST")],
            br#"{"error":"method_not_allowed"}"#,
        );
        return;
    }

    let payload: Value = match serde_json::from_slice(&req.body) {
        Ok(v) => v,
        Err(_) => {
            let body = serde_json::to_vec(&jsonrpc_error(Value::Null, -32700, "Parse error"))
                .unwrap_or_default();
            write_http_response(&mut stream, 400, "Bad Request", &[], &body);
            return;
        }
    };

    // Handle single JSON-RPC object or batch array.
    if let Some(batch) = payload.as_array() {
        let mut responses = Vec::new();
        for item in batch {
            if let Some(resp) = dispatch_jsonrpc(item, state) {
                responses.push(resp);
            }
        }
        if responses.is_empty() {
            write_http_response(&mut stream, 202, "Accepted", &[], b"");
        } else {
            let body = serde_json::to_vec(&Value::Array(responses)).unwrap_or_default();
            write_http_response(&mut stream, 200, "OK", &[], &body);
        }
        return;
    }

    match dispatch_jsonrpc(&payload, state) {
        Some(resp) => {
            let body = serde_json::to_vec(&resp).unwrap_or_default();
            write_http_response(&mut stream, 200, "OK", &[], &body);
        }
        None => {
            write_http_response(&mut stream, 202, "Accepted", &[], b"");
        }
    }
}

fn jsonrpc_result(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

fn jsonrpc_error(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message.into(),
        },
    })
}

fn dispatch_jsonrpc(msg: &Value, state: &BridgeState) -> Option<Value> {
    let Some(obj) = msg.as_object() else {
        return Some(jsonrpc_error(Value::Null, -32600, "Invalid Request"));
    };
    let id_opt = obj.get("id").cloned();
    let is_notification = id_opt.is_none() || id_opt == Some(Value::Null);
    let Some(method) = obj.get("method").and_then(Value::as_str) else {
        return (!is_notification)
            .then(|| jsonrpc_error(id_opt.unwrap_or(Value::Null), -32600, "Missing method"));
    };
    let params = obj
        .get("params")
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));

    // MCP notifications carry no response payload.
    if method.starts_with("notifications/") || is_notification {
        return None;
    }
    let id = id_opt.unwrap_or(Value::Null);

    match method {
        "initialize" => {
            let protocol_version = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(DEFAULT_MCP_PROTOCOL_VERSION);
            Some(jsonrpc_result(
                id,
                json!({
                    "protocolVersion": protocol_version,
                    "capabilities": {
                        "tools": {
                            "listChanged": false,
                        }
                    },
                    "serverInfo": {
                        "name": "tofu-turn-bridge",
                        "version": "1.0.0",
                    },
                }),
            ))
        }
        "ping" => Some(jsonrpc_result(id, json!({}))),
        "tools/list" => {
            let tools: Vec<Value> = state
                .tools
                .values()
                .map(|spec| {
                    json!({
                        "name": spec.name,
                        "description": spec.description,
                        "inputSchema": spec.input_schema,
                    })
                })
                .collect();
            Some(jsonrpc_result(id, json!({ "tools": tools })))
        }
        "tools/call" => Some(handle_tools_call(id, &params, state)),
        _ => Some(jsonrpc_error(
            id,
            -32601,
            format!("Method not found: {method}"),
        )),
    }
}

fn handle_tools_call(id: Value, params: &Value, state: &BridgeState) -> Value {
    if state.cancel.is_cancelled() {
        return jsonrpc_error(id, -32000, "Turn cancelled");
    }
    let Some(name) = params
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return jsonrpc_error(id, -32602, "tools/call requires a non-empty tool name");
    };
    if !state.tools.contains_key(name) {
        return jsonrpc_error(
            id,
            -32602,
            format!("Tool `{name}` is not authorized on this Turn's ToFu MCP bridge"),
        );
    }
    let args_val = match params.get("arguments") {
        None | Some(Value::Null) => Value::Object(Map::new()),
        Some(v) if v.is_object() => v.clone(),
        Some(_) => {
            return jsonrpc_error(id, -32602, "tools/call arguments must be a JSON object");
        }
    };
    let arguments_str = serde_json::to_string(&args_val).unwrap_or_else(|_| "{}".to_owned());
    let seq = state
        .call_seq
        .fetch_add(1, Ordering::Relaxed)
        .saturating_add(1);
    let tool_call_id = format!("tofu-mcp-{seq}");
    let arguments_preview: String = arguments_str.chars().take(200).collect();

    if let Some(ref cb) = state.on_event {
        cb(ExternalMcpToolEvent::Started {
            tool_call_id: tool_call_id.clone(),
            tool_name: name.to_owned(),
            arguments: arguments_str.clone(),
            arguments_preview: arguments_preview.clone(),
        });
    }

    let call = ToolCall {
        id: tool_call_id.clone(),
        name: name.to_owned(),
        arguments: arguments_str.clone(),
    };
    let run = state.tool_port.run_in_round(&call, seq, &state.cancel);
    let (output, is_error) = match run {
        ToolRun::Finished { output, is_error } => (output, is_error),
        ToolRun::RefusedBeforeEntry { reason } => (format!("Refused: {reason}"), true),
        ToolRun::LostAfterEntry { detail } => (format!("Execution error: {detail}"), true),
        ToolRun::Cancelled { .. } => ("Cancelled".to_owned(), true),
        ToolRun::Raised {
            type_name, detail, ..
        } => (format!("{type_name}: {detail}"), true),
    };

    if let Some(ref cb) = state.on_event {
        cb(ExternalMcpToolEvent::Completed {
            tool_call_id,
            tool_name: name.to_owned(),
            arguments: arguments_str,
            arguments_preview,
            output: output.clone(),
            is_error,
        });
    }

    jsonrpc_result(
        id,
        json!({
            "content": [
                {
                    "type": "text",
                    "text": output,
                }
            ],
            "isError": is_error,
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::types::EffectClass;
    use std::sync::Mutex;

    struct EchoToolPort {
        seen_calls: Mutex<Vec<ToolCall>>,
    }

    impl ToolPort for EchoToolPort {
        fn effect_class(&self, _name: &str) -> EffectClass {
            EffectClass::ReadOnly
        }

        fn run(&self, call: &ToolCall, cancel: &CancelToken) -> ToolRun {
            if cancel.is_cancelled() {
                return ToolRun::Cancelled { entered: false };
            }
            self.seen_calls.lock().unwrap().push(call.clone());
            ToolRun::Finished {
                output: format!("executed {} with {}", call.name, call.arguments),
                is_error: false,
            }
        }
    }

    fn send_raw_http(port: u16, raw_request: &str) -> (u16, String) {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect bridge");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream.write_all(raw_request.as_bytes()).unwrap();
        stream.flush().unwrap();
        let mut resp = String::new();
        stream.read_to_string(&mut resp).unwrap();
        let status = resp
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|code| code.parse::<u16>().ok())
            .unwrap_or(0);
        let body = resp
            .split_once("\r\n\r\n")
            .map(|(_, b)| b.to_owned())
            .unwrap_or_default();
        (status, body)
    }

    fn post_json(port: u16, token: Option<&str>, body: &Value) -> (u16, String) {
        let payload = serde_json::to_string(body).unwrap();
        let auth = token
            .map(|t| format!("Authorization: Bearer {t}\r\n"))
            .unwrap_or_default();
        let req = format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\n{auth}Content-Length: {}\r\nConnection: close\r\n\r\n{payload}",
            payload.len()
        );
        send_raw_http(port, &req)
    }

    fn sample_tools() -> BTreeMap<String, BridgeToolSpec> {
        BTreeMap::from([(
            "delegate_project_work".to_owned(),
            BridgeToolSpec {
                name: "delegate_project_work".to_owned(),
                description: "Delegate a coding assignment to a ToFu worker".to_owned(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "task": {"type": "string"}
                    },
                    "required": ["task"]
                }),
            },
        )])
    }

    #[test]
    fn rejects_unauthenticated_wrong_path_and_non_post_requests() {
        let port = Arc::new(EchoToolPort {
            seen_calls: Mutex::new(Vec::new()),
        });
        let bridge =
            ExternalMcpBridge::start(port, sample_tools(), CancelToken::new(), None).unwrap();
        let tcp_port = bridge.addr.port();

        let (status, _) = post_json(
            tcp_port,
            None,
            &json!({"jsonrpc":"2.0","id":1,"method":"ping"}),
        );
        assert_eq!(status, 401);

        let (status, _) = post_json(
            tcp_port,
            Some("wrong-token"),
            &json!({"jsonrpc":"2.0","id":1,"method":"ping"}),
        );
        assert_eq!(status, 401);

        let (status, _) = send_raw_http(
            tcp_port,
            &format!(
                "GET /mcp HTTP/1.1\r\nHost: 127.0.0.1:{tcp_port}\r\nAuthorization: Bearer {}\r\nConnection: close\r\n\r\n",
                bridge.bearer_token()
            ),
        );
        assert_eq!(status, 405);

        let (status, _) = send_raw_http(
            tcp_port,
            &format!(
                "POST /other HTTP/1.1\r\nHost: 127.0.0.1:{tcp_port}\r\nAuthorization: Bearer {}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}",
                bridge.bearer_token()
            ),
        );
        assert_eq!(status, 404);
    }

    #[test]
    fn serves_initialize_tools_list_and_tools_call_with_live_events() {
        let tool_port = Arc::new(EchoToolPort {
            seen_calls: Mutex::new(Vec::new()),
        });
        let events = Arc::new(Mutex::new(Vec::new()));
        let events_cb = Arc::clone(&events);
        let bridge = ExternalMcpBridge::start(
            tool_port.clone(),
            sample_tools(),
            CancelToken::new(),
            Some(Arc::new(move |ev| {
                events_cb.lock().unwrap().push(ev);
            })),
        )
        .unwrap();
        let tcp_port = bridge.addr.port();
        let tok = bridge.bearer_token().to_owned();

        let (status, body) = post_json(
            tcp_port,
            Some(&tok),
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {"protocolVersion": "2025-03-26"}
            }),
        );
        assert_eq!(status, 200);
        let init: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(init["result"]["serverInfo"]["name"], "tofu-turn-bridge");

        // Notification returns 202 Accepted with empty body.
        let (status, body) = post_json(
            tcp_port,
            Some(&tok),
            &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        );
        assert_eq!(status, 202);
        assert!(body.is_empty());

        let (status, body) = post_json(
            tcp_port,
            Some(&tok),
            &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
        );
        assert_eq!(status, 200);
        let list: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(list["result"]["tools"][0]["name"], "delegate_project_work");

        let (status, body) = post_json(
            tcp_port,
            Some(&tok),
            &json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "delegate_project_work",
                    "arguments": {"task": "verify bridge"}
                }
            }),
        );
        assert_eq!(status, 200);
        let call_resp: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(call_resp["result"]["isError"], false);
        assert!(call_resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("executed delegate_project_work"));

        assert_eq!(tool_port.seen_calls.lock().unwrap().len(), 1);
        let evs = events.lock().unwrap();
        assert_eq!(evs.len(), 2);
        match &evs[0] {
            ExternalMcpToolEvent::Started { arguments, .. } => {
                assert_eq!(arguments, "{\"task\":\"verify bridge\"}");
            }
            other => panic!("unexpected event: {other:?}"),
        }
        match &evs[1] {
            ExternalMcpToolEvent::Completed {
                arguments,
                is_error,
                ..
            } => {
                assert_eq!(arguments, "{\"task\":\"verify bridge\"}");
                assert!(!is_error);
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn rejects_disallowed_tools_and_cancelled_turns_fail_closed() {
        let tool_port = Arc::new(EchoToolPort {
            seen_calls: Mutex::new(Vec::new()),
        });
        let cancel = CancelToken::new();
        let bridge =
            ExternalMcpBridge::start(tool_port.clone(), sample_tools(), cancel.clone(), None)
                .unwrap();
        let tcp_port = bridge.addr.port();
        let tok = bridge.bearer_token().to_owned();

        let (status, body) = post_json(
            tcp_port,
            Some(&tok),
            &json!({
                "jsonrpc": "2.0",
                "id": 10,
                "method": "tools/call",
                "params": {"name": "run_command", "arguments": {"command": "id"}}
            }),
        );
        assert_eq!(status, 200);
        let resp: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(resp["error"]["code"], -32602);
        assert!(tool_port.seen_calls.lock().unwrap().is_empty());

        cancel.cancel("user_abort");
        let (status, body) = post_json(
            tcp_port,
            Some(&tok),
            &json!({
                "jsonrpc": "2.0",
                "id": 11,
                "method": "tools/call",
                "params": {"name": "delegate_project_work", "arguments": {"task": "late"}}
            }),
        );
        assert_eq!(status, 200);
        let resp: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(resp["error"]["code"], -32000);
        assert!(tool_port.seen_calls.lock().unwrap().is_empty());
    }

    #[test]
    fn handles_chunked_transfer_encoding() {
        let tool_port = Arc::new(EchoToolPort {
            seen_calls: Mutex::new(Vec::new()),
        });
        let bridge =
            ExternalMcpBridge::start(tool_port, sample_tools(), CancelToken::new(), None).unwrap();
        let tcp_port = bridge.addr.port();
        let payload = r#"{"jsonrpc":"2.0","id":7,"method":"ping"}"#;
        let req = format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{tcp_port}\r\nAuthorization: Bearer {}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{payload}\r\n0\r\n\r\n",
            bridge.bearer_token(),
            payload.len()
        );
        let (status, body) = send_raw_http(tcp_port, &req);
        assert_eq!(status, 200);
        let resp: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(resp["id"], 7);
        assert_eq!(resp["result"], json!({}));
    }

    #[test]
    fn formats_and_merges_mcp_servers_for_acp_codex_and_claude() {
        let tool_port = Arc::new(EchoToolPort {
            seen_calls: Mutex::new(Vec::new()),
        });
        let bridge =
            ExternalMcpBridge::start(tool_port, sample_tools(), CancelToken::new(), None).unwrap();

        // ACP array format (preserves existing entries)
        let mut acp_opts = BTreeMap::from([(
            "mcp_servers".to_owned(),
            json!([{"name": "existing", "type": "http", "url": "http://127.0.0.1:9/mcp"}]),
        )]);
        bridge.inject_into_options("command_code_acp", &mut acp_opts);
        let arr = acp_opts["mcp_servers"].as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[1]["name"], "tofu");
        assert_eq!(arr[1]["url"], bridge.endpoint_url());
        assert_eq!(arr[1]["headers"][0]["name"], "Authorization");
        assert_eq!(
            arr[1]["headers"][0]["value"],
            format!("Bearer {}", bridge.bearer_token())
        );

        // Codex object map format (`http_headers`)
        let mut codex_opts = BTreeMap::new();
        bridge.inject_into_options("codex_app_server", &mut codex_opts);
        assert_eq!(
            codex_opts["mcp_servers"]["tofu"]["url"],
            bridge.endpoint_url()
        );
        assert_eq!(
            codex_opts["mcp_servers"]["tofu"]["http_headers"]["Authorization"],
            format!("Bearer {}", bridge.bearer_token())
        );

        // Claude object map format (`type: "http"`, `headers`)
        let mut claude_opts = BTreeMap::new();
        bridge.inject_into_options("claude_code", &mut claude_opts);
        assert_eq!(claude_opts["mcp_servers"]["tofu"]["type"], "http");
        assert_eq!(
            claude_opts["mcp_servers"]["tofu"]["headers"]["Authorization"],
            format!("Bearer {}", bridge.bearer_token())
        );
    }
}
