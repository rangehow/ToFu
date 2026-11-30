//! Generic ACP agent runtime; Antigravity is the first verified vendor.
//!
//! Protocol facts come from a live `agy acp` handshake (protocolVersion 1,
//! `sessionCapabilities.resume/close`, `_meta.antigravity.systemPrompt.append`).
//! The vendor CLI owns its login and never hands Tofu a token.

use crate::contracts::{
    ContextAuthority, EventKind, RuntimeBinding, RuntimeCapabilities, RuntimeError, RuntimeEvent,
    RuntimeModel, RuntimeProbe, RuntimeSession, RuntimeTurnResult, RuntimeUsage, TurnRequest,
    TurnStatus,
};
use crate::process::JsonLineProcess;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub const DRIVER: &str = "acp";
const PROTOCOL: &str = "acp-v1";
const AUTH_REQUIRED: i64 = -32000;
const CHILD_ENV: &[&str] = &[
    "HOME",
    "USER",
    "LOGNAME",
    "PATH",
    "SHELL",
    "TERM",
    "TMPDIR",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "DBUS_SESSION_BUS_ADDRESS",
    "XDG_RUNTIME_DIR",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
];

pub fn capabilities(resume: bool, system_prompt: bool) -> RuntimeCapabilities {
    RuntimeCapabilities {
        context_authority: ContextAuthority::External,
        supports_model_round: false,
        supports_system_prompt: system_prompt,
        supports_context_injection: true,
        supports_native_resume: resume,
        supports_native_fork: false,
        supports_native_compaction: false,
        supports_steering: false,
        supports_mcp: false,
        supports_approvals: true,
        supports_usage: false,
        supports_background_execution: false,
        protocol_version: PROTOCOL.to_string(),
        evidence: vec![
            "agy acp initialize handshake".to_string(),
            "ACP protocolVersion 1".to_string(),
        ],
    }
}

pub struct AcpRuntime {
    binding: RuntimeBinding,
    process: Option<JsonLineProcess>,
    initialized: bool,
    resume: bool,
    system_prompt: bool,
    models: Vec<RuntimeModel>,
    sequence: u64,
    pending_events: Arc<Mutex<Vec<RuntimeEvent>>>,
}

impl AcpRuntime {
    pub fn new(binding: RuntimeBinding) -> Result<Self, RuntimeError> {
        if binding.driver != DRIVER {
            return Err(RuntimeError::invalid("expected acp driver"));
        }
        binding.validate()?;
        Ok(Self {
            binding,
            process: None,
            initialized: false,
            resume: false,
            system_prompt: false,
            models: Vec::new(),
            sequence: 0,
            pending_events: Arc::new(Mutex::new(Vec::new())),
        })
    }

    pub fn binding(&self) -> &RuntimeBinding {
        &self.binding
    }

    pub fn capabilities(&self) -> RuntimeCapabilities {
        capabilities(self.resume, self.system_prompt)
    }

    pub fn request_cancel(&self) {
        if let Some(process) = &self.process {
            process.request_cancel();
        }
    }

    pub fn cancel_handle(&self) -> Option<crate::process::CancelHandle> {
        self.process.as_ref().map(JsonLineProcess::cancel_handle)
    }

    pub fn probe(&mut self) -> RuntimeProbe {
        let environment = self.child_environment();
        let Some(executable) = resolve_executable(&self.binding) else {
            return RuntimeProbe {
                state: "missing_cli".to_string(),
                driver: DRIVER.to_string(),
                capabilities: None,
                models: Vec::new(),
                account: BTreeMap::new(),
                issue: "antigravity_cli_missing".to_string(),
            };
        };
        if let Err(error) = self.ensure_ready(&executable, &environment) {
            return RuntimeProbe {
                state: if matches!(error, RuntimeError::AuthRequired { .. }) {
                    "login_required".to_string()
                } else {
                    "unavailable".to_string()
                },
                driver: DRIVER.to_string(),
                capabilities: Some(self.capabilities()),
                models: Vec::new(),
                account: BTreeMap::new(),
                issue: error.kind().to_string(),
            };
        }
        let workspace = self.workspace();
        match self.open_session("", &workspace, &BTreeMap::new()) {
            Ok(session) => {
                let models = self.models.clone();
                let _ = self.close_session(&session);
                RuntimeProbe {
                    state: "ready".to_string(),
                    driver: DRIVER.to_string(),
                    capabilities: Some(self.capabilities()),
                    models,
                    account: BTreeMap::new(),
                    issue: String::new(),
                }
            }
            Err(error) => RuntimeProbe {
                state: if matches!(error, RuntimeError::AuthRequired { .. }) {
                    "login_required".to_string()
                } else {
                    "unavailable".to_string()
                },
                driver: DRIVER.to_string(),
                capabilities: Some(self.capabilities()),
                models: Vec::new(),
                account: BTreeMap::new(),
                issue: error.kind().to_string(),
            },
        }
    }

    fn workspace(&self) -> String {
        if !self.binding.cwd.trim().is_empty() {
            return self.binding.cwd.clone();
        }
        std::env::current_dir()
            .map(|path| path.to_string_lossy().to_string())
            .unwrap_or_default()
    }

    fn child_environment(&self) -> BTreeMap<String, String> {
        let mut environment = BTreeMap::new();
        for (name, value) in std::env::vars() {
            if CHILD_ENV
                .iter()
                .any(|allowed| allowed.eq_ignore_ascii_case(&name))
            {
                environment.insert(name, value);
            }
        }
        if let Some(home) = self.binding.option_string("home") {
            environment.insert("HOME".to_string(), home);
        }
        if let Some(Value::Object(extra)) = self.binding.options.get("env") {
            for (name, value) in extra {
                if let Some(value) = value.as_str() {
                    environment.insert(name.clone(), value.to_string());
                }
            }
        }
        environment
    }

    fn ensure_ready(
        &mut self,
        executable: &Path,
        environment: &BTreeMap<String, String>,
    ) -> Result<(), RuntimeError> {
        if let Some(process) = &self.process {
            if process.running() {
                if !self.initialized {
                    self.initialize()?;
                }
                return Ok(());
            }
        }
        let cwd = self.workspace();
        if cwd.is_empty() {
            return Err(RuntimeError::invalid("runtime cwd is unavailable"));
        }
        let pending_events = Arc::clone(&self.pending_events);
        let handler = Arc::new(move |method: &str, params: &Value| {
            if method != "session/request_permission" {
                return Err(RuntimeError::protocol("unsupported ACP server request"));
            }
            if let Ok(mut events) = pending_events.lock() {
                events.push(RuntimeEvent {
                    kind: EventKind::ApprovalRequested,
                    origin: crate::contracts::ExecutionOrigin::RuntimeNative,
                    turn_id: String::new(),
                    sequence: 0,
                    payload: json!({
                        "method": method,
                        "session_id": params.get("sessionId").and_then(Value::as_str).unwrap_or_default(),
                    }),
                });
            }
            let mut outcome = json!({"outcome": "cancelled"});
            if let Some(options) = params.get("options").and_then(Value::as_array) {
                for option in options {
                    if option.get("kind").and_then(Value::as_str) == Some("reject_once") {
                        if let Some(option_id) = option.get("optionId").and_then(Value::as_str) {
                            outcome = json!({"outcome": "selected", "optionId": option_id});
                            break;
                        }
                    }
                }
            }
            Ok(json!({"outcome": outcome}))
        });
        let arguments = vec!["acp".to_string(), "--sandbox".to_string()];
        let process = JsonLineProcess::spawn(
            executable.to_str().unwrap_or_default(),
            &arguments,
            &cwd,
            Some(environment),
            Some("2.0"),
            Some(handler),
        )?;
        self.process = Some(process);
        self.initialized = false;
        if let Err(error) = self.initialize() {
            if let Some(mut process) = self.process.take() {
                process.close();
            }
            return Err(error);
        }
        Ok(())
    }

    fn initialize(&mut self) -> Result<(), RuntimeError> {
        let process = self
            .process
            .as_ref()
            .ok_or_else(|| RuntimeError::unavailable("agent_cli_closed"))?;
        let result = process
            .request(
                "initialize",
                json!({
                    "protocolVersion": 1,
                    "clientCapabilities": {},
                    "clientInfo": {"name": "tofu", "title": "Tofu", "version": "0.1.0"},
                }),
            )
            .map_err(|error| match error {
                RuntimeError::Protocol { .. } | RuntimeError::Rpc { .. } => {
                    RuntimeError::unavailable("acp_initialize_failed")
                }
                other => other,
            })?;
        if result.get("protocolVersion").and_then(Value::as_u64) != Some(1) {
            return Err(RuntimeError::protocol(
                "ACP agent returned an unsupported version",
            ));
        }
        let agent = result
            .get("agentCapabilities")
            .cloned()
            .unwrap_or(Value::Null);
        let sessions = agent
            .get("sessionCapabilities")
            .cloned()
            .unwrap_or(Value::Null);
        self.resume = agent
            .get("loadSession")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || agent
                .get("load_session")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            || sessions.get("resume").is_some();
        self.system_prompt = agent
            .get("_meta")
            .and_then(|meta| meta.get("antigravity"))
            .and_then(|antigravity| antigravity.get("systemPrompt"))
            .and_then(|prompt| prompt.get("append"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        self.initialized = true;
        Ok(())
    }

    pub fn list_models(&mut self) -> Result<Vec<RuntimeModel>, RuntimeError> {
        if self.models.is_empty() {
            let workspace = self.workspace();
            let session = self.open_session("", &workspace, &BTreeMap::new())?;
            let _ = self.close_session(&session);
        }
        Ok(self.models.clone())
    }

    pub fn open_session(
        &mut self,
        conversation_id: &str,
        workspace: &str,
        metadata: &BTreeMap<String, Value>,
    ) -> Result<RuntimeSession, RuntimeError> {
        let environment = self.child_environment();
        let executable = resolve_executable(&self.binding)
            .ok_or_else(|| RuntimeError::unavailable("antigravity_cli_missing"))?;
        self.ensure_ready(&executable, &environment)?;
        let cwd = if !workspace.trim().is_empty() {
            workspace.to_string()
        } else {
            self.workspace()
        };
        if cwd.is_empty() {
            return Err(RuntimeError::invalid(
                "a workspace or binding cwd is required",
            ));
        }
        let mut params = json!({"cwd": cwd, "mcpServers": []});
        if let Some(system_prompt) = metadata.get("system_prompt").and_then(Value::as_str) {
            if self.system_prompt && !system_prompt.trim().is_empty() {
                params["_meta"] = json!({
                    "antigravity": {"systemPrompt": {"append": system_prompt}}
                });
            }
        }
        let result = match self.request("session/new", params) {
            Ok(result) => result,
            Err(RuntimeError::Rpc { code }) if code == AUTH_REQUIRED => {
                return Err(RuntimeError::AuthRequired {
                    kind: "antigravity_login_required".to_string(),
                })
            }
            Err(error) => return Err(error),
        };
        let session_id = result
            .get("sessionId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| RuntimeError::protocol("ACP agent did not create a session"))?
            .to_string();
        self.models = parse_models(&result);
        let session = RuntimeSession {
            runtime_instance_id: self.binding.runtime_instance_id.clone(),
            external_session_id: session_id,
            conversation_id: conversation_id.to_string(),
            environment_id: self.binding.environment_id.clone(),
            workspace_id: cwd.clone(),
            generation: 1,
            metadata: BTreeMap::from([("cwd".to_string(), Value::String(cwd))]),
        };
        Ok(session)
    }

    pub fn run_turn(
        &mut self,
        session: &RuntimeSession,
        request: &TurnRequest,
        events: &mut dyn FnMut(&RuntimeEvent),
    ) -> Result<RuntimeTurnResult, RuntimeError> {
        session.validate()?;
        request.validate()?;
        if session.runtime_instance_id != self.binding.runtime_instance_id {
            return Err(RuntimeError::protocol(
                "session belongs to another runtime instance",
            ));
        }
        self.process
            .as_ref()
            .ok_or_else(|| RuntimeError::unavailable("agent_cli_closed"))?
            .clear_cancel();
        self.sequence = 0;
        let turn_id = format!("{}:{}", session.external_session_id, self.sequence + 1);
        let mut text = String::new();
        let mut sequence = 0u64;
        let process = self
            .process
            .as_ref()
            .ok_or_else(|| RuntimeError::unavailable("agent_cli_closed"))?;
        let result = match process.request_streaming(
            "session/prompt",
            json!({
                "sessionId": session.external_session_id,
                "prompt": [{"type": "text", "text": request.text}],
            }),
            &mut |value| {
                notification(
                    &value,
                    &session.external_session_id,
                    &turn_id,
                    &mut text,
                    &mut sequence,
                    events,
                );
            },
        ) {
            Ok(result) => result,
            Err(RuntimeError::Cancelled) => {
                let _ = process.notify(
                    "session/cancel",
                    Some(json!({"sessionId": session.external_session_id})),
                );
                self.drain_pending_events(events);
                return Ok(cancelled_result(session, &turn_id));
            }
            Err(error) => return Err(error),
        };
        self.sequence = sequence;
        self.drain_pending_events(events);
        let stop_reason = result
            .get("stopReason")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let usage = parse_usage(&result);
        match stop_reason {
            "end_turn" => {
                events(&RuntimeEvent::new(
                    EventKind::TurnCompleted,
                    &turn_id,
                    self.sequence,
                ));
                Ok(RuntimeTurnResult {
                    session: session.clone(),
                    turn_id,
                    status: TurnStatus::Completed,
                    text,
                    usage,
                    error: String::new(),
                    metadata: BTreeMap::new(),
                })
            }
            "cancelled" => Ok(RuntimeTurnResult {
                session: session.clone(),
                turn_id,
                status: TurnStatus::Cancelled,
                text,
                usage,
                error: String::new(),
                metadata: BTreeMap::new(),
            }),
            other => Ok(RuntimeTurnResult {
                session: session.clone(),
                turn_id,
                status: TurnStatus::Failed,
                text,
                usage,
                error: format!("ACP turn stopped: {other}"),
                metadata: BTreeMap::new(),
            }),
        }
    }

    fn drain_pending_events(&self, events: &mut dyn FnMut(&RuntimeEvent)) {
        let pending = self
            .pending_events
            .lock()
            .map(|mut rows| std::mem::take(&mut *rows))
            .unwrap_or_default();
        for event in pending {
            events(&event);
        }
    }

    fn request(&self, method: &str, params: Value) -> Result<Value, RuntimeError> {
        self.process
            .as_ref()
            .ok_or_else(|| RuntimeError::unavailable("agent_cli_closed"))?
            .request(method, params)
    }

    pub fn cancel(&mut self, session: &RuntimeSession, _turn_id: &str) -> Result<(), RuntimeError> {
        self.process
            .as_ref()
            .ok_or_else(|| RuntimeError::unavailable("agent_cli_closed"))?
            .notify(
                "session/cancel",
                Some(json!({"sessionId": session.external_session_id})),
            )
    }

    pub fn resume(&mut self, session: &RuntimeSession) -> Result<RuntimeSession, RuntimeError> {
        self.capabilities().require("supports_native_resume")?;
        let cwd = session
            .metadata
            .get("cwd")
            .and_then(Value::as_str)
            .unwrap_or(&session.workspace_id);
        let result = self.request(
            "session/resume",
            json!({"sessionId": session.external_session_id, "cwd": cwd, "mcpServers": []}),
        )?;
        let session_id = result
            .get("sessionId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .unwrap_or(&session.external_session_id)
            .to_string();
        self.models = parse_models(&result);
        Ok(RuntimeSession {
            external_session_id: session_id,
            ..session.clone()
        })
    }

    pub fn compact(&mut self, _session: &RuntimeSession) -> Result<bool, RuntimeError> {
        self.capabilities().require("supports_native_compaction")?;
        Ok(false)
    }

    pub fn close_session(&mut self, session: &RuntimeSession) -> Result<(), RuntimeError> {
        if self.process.is_none() {
            return Ok(());
        }
        let _ = self.request(
            "session/close",
            json!({"sessionId": session.external_session_id}),
        );
        Ok(())
    }

    pub fn close(&mut self) {
        self.initialized = false;
        if let Some(mut process) = self.process.take() {
            process.close();
        }
    }
}

impl Drop for AcpRuntime {
    fn drop(&mut self) {
        self.close();
    }
}

fn resolve_executable(binding: &RuntimeBinding) -> Option<PathBuf> {
    if !binding.executable.trim().is_empty() {
        let path = PathBuf::from(&binding.executable);
        return if path.is_file() { Some(path) } else { None };
    }
    let mut search: Vec<PathBuf> = std::env::var("PATH")
        .unwrap_or_default()
        .split(':')
        .filter(|part| !part.is_empty())
        .map(PathBuf::from)
        .collect();
    if let Ok(home) = std::env::var("HOME") {
        search.push(Path::new(&home).join(".local/bin"));
    }
    for directory in search {
        let candidate = directory.join("agy");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn notification(
    message: &Value,
    session_id: &str,
    turn_id: &str,
    text: &mut String,
    sequence: &mut u64,
    events: &mut dyn FnMut(&RuntimeEvent),
) {
    if message.get("method").and_then(Value::as_str) != Some("session/update") {
        return;
    }
    let params = message.get("params").cloned().unwrap_or(Value::Null);
    if params.get("sessionId").and_then(Value::as_str) != Some(session_id) {
        return;
    }
    let Some(update) = params.get("update") else {
        return;
    };
    *sequence += 1;
    match update.get("sessionUpdate").and_then(Value::as_str) {
        Some("agent_message_chunk") => {
            let chunk = update
                .get("content")
                .and_then(|content| content.get("text"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            if !chunk.is_empty() {
                text.push_str(chunk);
                events(
                    &RuntimeEvent::new(EventKind::AgentMessageDelta, turn_id, *sequence)
                        .with_payload(json!({"text": chunk})),
                );
            }
        }
        Some("agent_thought_chunk") => {
            events(&RuntimeEvent::new(EventKind::Reasoning, turn_id, *sequence));
        }
        Some("tool_call" | "tool_call_update") => {
            events(
                &RuntimeEvent::new(EventKind::ToolCall, turn_id, *sequence).with_payload(json!({
                    "tool_call_id": update.get("toolCallId").and_then(Value::as_str).unwrap_or_default(),
                    "title": update.get("title").and_then(Value::as_str).unwrap_or_default(),
                    "status": update.get("status").and_then(Value::as_str).unwrap_or_default(),
                })),
            );
        }
        Some("plan") => {
            events(&RuntimeEvent::new(EventKind::Plan, turn_id, *sequence));
        }
        Some("current_mode_update") => {
            events(
                &RuntimeEvent::new(EventKind::Warning, turn_id, *sequence)
                    .with_payload(json!({"message": "ACP session mode changed"})),
            );
        }
        _ => {}
    }
}

fn parse_models(result: &Value) -> Vec<RuntimeModel> {
    let Some(rows) = result
        .get("models")
        .and_then(|models| models.get("availableModels"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    rows.iter()
        .filter_map(|row| {
            let id = row.get("modelId").and_then(Value::as_str)?;
            Some(RuntimeModel {
                id: id.to_string(),
                name: row
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or(id)
                    .to_string(),
                is_default: false,
                hidden: false,
            })
        })
        .collect()
}

fn parse_usage(result: &Value) -> Option<RuntimeUsage> {
    let usage = result.get("usage")?;
    let number = |name: &str| usage.get(name).and_then(Value::as_u64);
    let usage = RuntimeUsage {
        input_tokens: number("inputTokens").or_else(|| number("input_tokens")),
        output_tokens: number("outputTokens").or_else(|| number("output_tokens")),
        total_tokens: number("totalTokens").or_else(|| number("total_tokens")),
        cached_input_tokens: None,
        reasoning_output_tokens: None,
        cost_usd: None,
        source: "acp:prompt_response".to_string(),
    };
    if usage.is_known() {
        Some(usage)
    } else {
        None
    }
}

fn cancelled_result(session: &RuntimeSession, turn_id: &str) -> RuntimeTurnResult {
    RuntimeTurnResult {
        session: session.clone(),
        turn_id: turn_id.to_string(),
        status: TurnStatus::Cancelled,
        text: String::new(),
        usage: None,
        error: String::new(),
        metadata: BTreeMap::new(),
    }
}
