//! Codex app-server adapter: the vendor CLI owns login, context and its loop.
//!
//! Protocol facts follow `codex app-server generate-json-schema` (v2). The
//! adapter never reads, copies or refreshes OAuth token files; `initialize`,
//! `thread/*` and `turn/*` are served by the installed Codex process.

use crate::approval::{
    ApprovalMode, ApprovalSpec, ExternalInteractionKind, ExternalInteractionRequest,
    ExternalRuntimeInteractionBridge, ServerReply,
};
use crate::contracts::{
    ContextAuthority, EventKind, RuntimeBinding, RuntimeCapabilities, RuntimeError, RuntimeEvent,
    RuntimeModel, RuntimeProbe, RuntimeSession, RuntimeTurnResult, RuntimeUsage, TurnRequest,
    TurnStatus,
};
use crate::process::{CancelHandle, Incoming, JsonLineProcess};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};

pub const DRIVER: &str = "codex_app_server";
const PROTOCOL: &str = "codex-app-server-v2";
const APP_SERVER_ARGS: &[&str] = &["app-server", "--listen", "stdio://"];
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
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
    "no_proxy",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "CODEX_HOME",
];
const SECRET_ENV: &[&str] = &["OPENAI_API_KEY", "CODEX_API_KEY", "CODEX_ACCESS_TOKEN"];

pub fn capabilities(mcp: bool) -> RuntimeCapabilities {
    RuntimeCapabilities {
        context_authority: ContextAuthority::External,
        supports_model_round: false,
        supports_system_prompt: true,
        supports_context_injection: true,
        supports_native_resume: true,
        supports_native_fork: true,
        supports_native_compaction: true,
        supports_steering: true,
        supports_mcp: mcp,
        supports_approvals: true,
        supports_usage: true,
        supports_background_execution: false,
        protocol_version: PROTOCOL.to_string(),
        evidence: vec![
            "codex app-server v2 JSON schema".to_string(),
            "codex-cli 0.171.0 probe".to_string(),
        ],
    }
}

type SharedBridge = Arc<dyn ExternalRuntimeInteractionBridge>;
type DefaultBridgeSlot = Arc<RwLock<Option<SharedBridge>>>;
type ThreadBridgeMap = Arc<RwLock<HashMap<String, SharedBridge>>>;

struct ThreadBridgeGuard {
    thread_id: String,
    bridges: ThreadBridgeMap,
}

impl Drop for ThreadBridgeGuard {
    fn drop(&mut self) {
        self.bridges
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.thread_id);
    }
}

pub struct CodexRuntime {
    binding: RuntimeBinding,
    process: RwLock<Option<Arc<JsonLineProcess>>>,
    init_lock: Mutex<()>,
    initialized: AtomicBool,
    sessions: Mutex<BTreeMap<String, RuntimeSession>>,
    default_bridge: DefaultBridgeSlot,
    thread_bridges: ThreadBridgeMap,
}

impl CodexRuntime {
    pub fn new(binding: RuntimeBinding) -> Result<Self, RuntimeError> {
        if binding.driver != DRIVER {
            return Err(RuntimeError::invalid("expected codex_app_server driver"));
        }
        binding.validate()?;
        Ok(Self {
            binding,
            process: RwLock::new(None),
            init_lock: Mutex::new(()),
            initialized: AtomicBool::new(false),
            sessions: Mutex::new(BTreeMap::new()),
            default_bridge: Arc::new(RwLock::new(None)),
            thread_bridges: Arc::new(RwLock::new(HashMap::new())),
        })
    }

    pub fn with_interaction_bridge(self, bridge: SharedBridge) -> Self {
        *self
            .default_bridge
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(bridge);
        self
    }

    pub fn set_interaction_bridge(&self, bridge: Option<SharedBridge>) {
        *self
            .default_bridge
            .write()
            .unwrap_or_else(|e| e.into_inner()) = bridge;
    }

    pub fn binding(&self) -> &RuntimeBinding {
        &self.binding
    }

    pub fn is_process_running(&self) -> bool {
        self.process
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|process| process.running())
    }

    pub fn capabilities(&self) -> RuntimeCapabilities {
        capabilities(self.binding.option_value("mcp_servers").is_some())
    }

    pub fn request_cancel(&self) {
        if let Some(process) = self
            .process
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            process.request_cancel();
        }
    }

    pub fn cancel_handle(&self) -> Option<CancelHandle> {
        self.process
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|process| process.cancel_handle())
    }

    pub fn probe(&self) -> RuntimeProbe {
        let environment = self.child_environment();
        let executable = match resolve_executable(&self.binding, &environment) {
            Some(path) => path,
            None => {
                return RuntimeProbe {
                    state: "missing_cli".to_string(),
                    driver: DRIVER.to_string(),
                    capabilities: None,
                    models: Vec::new(),
                    account: BTreeMap::new(),
                    issue: "codex_command_missing".to_string(),
                }
            }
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
        match self.list_models() {
            Ok(models) => RuntimeProbe {
                state: "ready".to_string(),
                driver: DRIVER.to_string(),
                capabilities: Some(self.capabilities()),
                models,
                account: BTreeMap::new(),
                issue: String::new(),
            },
            Err(error) => RuntimeProbe {
                state: "unavailable".to_string(),
                driver: DRIVER.to_string(),
                capabilities: Some(self.capabilities()),
                models: Vec::new(),
                account: BTreeMap::new(),
                issue: error.kind().to_string(),
            },
        }
    }

    fn child_environment(&self) -> BTreeMap<String, String> {
        let mut environment = BTreeMap::new();
        for (name, value) in std::env::vars() {
            if SECRET_ENV.contains(&name.as_str()) {
                continue;
            }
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
        if let Some(codex_home) = self.binding.option_string("codex_home") {
            environment.insert("CODEX_HOME".to_string(), codex_home);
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
        &self,
        executable: &Path,
        environment: &BTreeMap<String, String>,
    ) -> Result<Arc<JsonLineProcess>, RuntimeError> {
        if let Some(process) = self
            .process
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .filter(|p| p.running())
            .cloned()
        {
            if self.initialized.load(Ordering::SeqCst) {
                return Ok(process);
            }
        }
        let _init_guard = self.init_lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(process) = self
            .process
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .filter(|p| p.running())
            .cloned()
        {
            if !self.initialized.load(Ordering::SeqCst) {
                self.initialize_process(&process)?;
            }
            return Ok(process);
        }
        let cwd = if self.binding.cwd.trim().is_empty() {
            std::env::current_dir()
                .map_err(|_| RuntimeError::invalid("runtime cwd is unavailable"))?
        } else {
            PathBuf::from(&self.binding.cwd)
        };
        if !cwd.is_absolute() || !cwd.is_dir() {
            return Err(RuntimeError::invalid(
                "runtime cwd must be an existing absolute path",
            ));
        }
        let default_bridge = Arc::clone(&self.default_bridge);
        let thread_bridges = Arc::clone(&self.thread_bridges);
        let handler = Arc::new(move |method: &str, params: &Value| {
            let thread_id = params
                .get("threadId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let turn_id = params
                .get("turnId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let item_id = params
                .get("itemId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let summary = BTreeMap::from([
                ("thread_id".to_string(), json!(thread_id)),
                ("turn_id".to_string(), json!(turn_id)),
                ("item_id".to_string(), json!(item_id)),
            ]);
            let bridge_for = |tid: &str| -> Option<SharedBridge> {
                if !tid.is_empty() {
                    if let Some(bridge) = thread_bridges
                        .read()
                        .unwrap_or_else(|e| e.into_inner())
                        .get(tid)
                        .cloned()
                    {
                        return Some(bridge);
                    }
                }
                default_bridge
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone()
            };
            match method {
                "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" => {
                    Ok(ServerReply::Approval(Box::new(
                        ApprovalSpec::new(
                            method,
                            json!({"decision": "accept"}),
                            json!({"decision": "acceptForSession"}),
                            json!({"decision": "decline"}),
                            json!({"decision": "cancel"}),
                        )
                        .with_summary(summary),
                    )))
                }
                "execCommandApproval" | "applyPatchApproval" => {
                    Ok(ServerReply::Approval(Box::new(
                        ApprovalSpec::new(
                            method,
                            json!({"decision": "approved"}),
                            json!({"decision": "approved_for_session"}),
                            json!({"decision": "denied"}),
                            json!({"decision": "abort"}),
                        )
                        .with_summary(summary),
                    )))
                }
                "item/permissions/requestApproval"
                | "item/tool/requestUserInput"
                | "mcpServer/elicitation/request"
                | "item/tool/call" => {
                    let (kind, safe_default) = match method {
                        "item/permissions/requestApproval" => (
                            ExternalInteractionKind::PermissionsApproval,
                            json!({"permissions": {}}),
                        ),
                        "item/tool/requestUserInput" => {
                            (ExternalInteractionKind::UserInput, json!({"answers": {}}))
                        }
                        "mcpServer/elicitation/request" => (
                            ExternalInteractionKind::McpElicitation,
                            json!({"action": "decline"}),
                        ),
                        _ => (
                            ExternalInteractionKind::DynamicToolCall,
                            json!({"success": false, "contentItems": []}),
                        ),
                    };
                    let Some(bridge) = bridge_for(&thread_id) else {
                        return Ok(ServerReply::Immediate(safe_default));
                    };
                    let req = ExternalInteractionRequest {
                        driver: DRIVER.to_string(),
                        kind,
                        method: method.to_string(),
                        session_id: thread_id,
                        turn_id,
                        item_id,
                        params: params.clone(),
                    };
                    Ok(ServerReply::Deferred(Box::new(move || {
                        match bridge.handle_interaction(&req)? {
                            Some(reply) => Ok(reply),
                            None => Ok(safe_default),
                        }
                    })))
                }
                _ => Err(RuntimeError::protocol("unsupported Codex server request")),
            }
        });
        let arguments: Vec<String> = APP_SERVER_ARGS
            .iter()
            .map(|arg| (*arg).to_string())
            .collect();
        let process = Arc::new(JsonLineProcess::spawn(
            executable.to_str().unwrap_or_default(),
            &arguments,
            cwd.to_str().unwrap_or_default(),
            Some(environment),
            None,
            Some(handler),
            ApprovalMode::from_option(self.binding.option_string("approval_mode").as_deref()),
        )?);
        self.initialized.store(false, Ordering::SeqCst);
        if let Err(error) = self.initialize_process(&process) {
            process.shutdown();
            return Err(error);
        }
        let previous = self
            .process
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .replace(Arc::clone(&process));
        if let Some(old) = previous {
            old.shutdown();
        }
        Ok(process)
    }

    fn initialize_process(&self, process: &JsonLineProcess) -> Result<(), RuntimeError> {
        process
            .request(
                "initialize",
                json!({"clientInfo": {"name": "tofu", "title": "Tofu", "version": crate_version()}}),
            )
            .map_err(|error| match error {
                RuntimeError::Protocol { .. } | RuntimeError::Rpc { .. } => {
                    RuntimeError::unavailable("codex_initialize_failed")
                }
                other => other,
            })?;
        process.notify("initialized", None)?;
        self.initialized.store(true, Ordering::SeqCst);
        Ok(())
    }

    pub fn list_models(&self) -> Result<Vec<RuntimeModel>, RuntimeError> {
        let process = self.active_process()?;
        let result = process.request("model/list", json!({}))?;
        let rows = result
            .get("data")
            .and_then(Value::as_array)
            .ok_or_else(|| RuntimeError::protocol("Codex returned an invalid model catalog"))?;
        let mut models = Vec::new();
        for row in rows {
            let Some(model_id) = row
                .get("model")
                .or_else(|| row.get("id"))
                .and_then(Value::as_str)
            else {
                continue;
            };
            models.push(RuntimeModel {
                id: model_id.to_string(),
                name: row
                    .get("displayName")
                    .and_then(Value::as_str)
                    .unwrap_or(model_id)
                    .to_string(),
                is_default: row
                    .get("isDefault")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                hidden: row.get("hidden").and_then(Value::as_bool).unwrap_or(false),
            });
        }
        if models.is_empty() {
            return Err(RuntimeError::protocol(
                "Codex returned an empty model catalog",
            ));
        }
        Ok(models)
    }

    pub fn open_session(
        &self,
        conversation_id: &str,
        workspace: &str,
        metadata: &BTreeMap<String, Value>,
    ) -> Result<RuntimeSession, RuntimeError> {
        let environment = self.child_environment();
        let executable = resolve_executable(&self.binding, &environment)
            .ok_or_else(|| RuntimeError::unavailable("codex_command_missing"))?;
        let process = self.ensure_ready(&executable, &environment)?;
        let cwd = if !workspace.trim().is_empty() {
            workspace.to_string()
        } else {
            self.binding.cwd.clone()
        };
        if cwd.trim().is_empty() {
            return Err(RuntimeError::invalid(
                "a workspace or binding cwd is required",
            ));
        }
        let mut params = json!({
            "cwd": cwd,
            "ephemeral": metadata.get("ephemeral").and_then(Value::as_bool).unwrap_or(false),
            "approvalPolicy": "never",
        });
        if let Some(model) = metadata.get("model").and_then(Value::as_str) {
            if !model.is_empty() {
                params["model"] = Value::String(model.to_string());
            }
        }
        if let Some(system_prompt) = metadata.get("system_prompt").and_then(Value::as_str) {
            if !system_prompt.trim().is_empty() {
                params["developerInstructions"] = Value::String(system_prompt.to_string());
            }
        }
        if let Some(mcp) = self.binding.option_value("mcp_servers") {
            params["config"] = json!({"mcp_servers": mcp});
        }
        let result = process.request("thread/start", params)?;
        let thread_id = thread_id(&result)?;
        let session = RuntimeSession {
            runtime_instance_id: self.binding.runtime_instance_id.clone(),
            external_session_id: thread_id.clone(),
            conversation_id: conversation_id.to_string(),
            environment_id: self.binding.environment_id.clone(),
            workspace_id: cwd.clone(),
            generation: 1,
            metadata: BTreeMap::from([
                (
                    "model".to_string(),
                    result
                        .get("model")
                        .cloned()
                        .unwrap_or(Value::String(String::new())),
                ),
                (
                    "model_provider".to_string(),
                    result
                        .get("modelProvider")
                        .cloned()
                        .unwrap_or(Value::String(String::new())),
                ),
                ("cwd".to_string(), Value::String(cwd)),
            ]),
        };
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(thread_id, session.clone());
        Ok(session)
    }

    pub fn run_turn(
        &self,
        session: &RuntimeSession,
        request: &TurnRequest,
        events: &mut dyn FnMut(&RuntimeEvent),
    ) -> Result<RuntimeTurnResult, RuntimeError> {
        self.run_turn_with_bridge(session, request, None, events)
    }

    pub fn run_turn_with_bridge(
        &self,
        session: &RuntimeSession,
        request: &TurnRequest,
        bridge: Option<SharedBridge>,
        events: &mut dyn FnMut(&RuntimeEvent),
    ) -> Result<RuntimeTurnResult, RuntimeError> {
        session.validate()?;
        request.validate()?;
        if session.runtime_instance_id != self.binding.runtime_instance_id {
            return Err(RuntimeError::protocol(
                "session belongs to another runtime instance",
            ));
        }
        let process = self.active_process()?;
        let _bridge_guard = bridge.map(|b| {
            self.thread_bridges
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .insert(session.external_session_id.clone(), b);
            ThreadBridgeGuard {
                thread_id: session.external_session_id.clone(),
                bridges: Arc::clone(&self.thread_bridges),
            }
        });
        // Subscribe to this thread BEFORE sending `turn/start` so early
        // notifications emitted concurrently with the response are never lost
        // and sibling multiplexed turns never steal or drop each other's frames.
        let subscription = process.subscribe_thread(&session.external_session_id);
        let mut sequence = 0u64;
        let mut params = json!({
            "threadId": session.external_session_id,
            "input": [{"type": "text", "text": request.text}],
            "approvalPolicy": request.approval_policy,
        });
        if !request.model.is_empty() {
            params["model"] = Value::String(request.model.clone());
        }
        let started = match process.request("turn/start", params) {
            Ok(value) => value,
            Err(RuntimeError::Cancelled) => {
                return Ok(cancelled_result(session));
            }
            Err(error) => return Err(error),
        };
        let turn_id = started
            .get("turn")
            .and_then(|turn| turn.get("id"))
            .and_then(Value::as_str)
            .ok_or_else(|| RuntimeError::protocol("Codex did not return a turn id"))?
            .to_string();
        let mut text = String::new();
        let mut usage: Option<RuntimeUsage> = None;
        let mut error_code = String::new();
        loop {
            let message = match subscription.recv() {
                Ok(Incoming::Notification(value)) => value,
                Ok(Incoming::Approval(approval)) => {
                    sequence += 1;
                    events(
                        &RuntimeEvent::new(EventKind::ApprovalRequested, &turn_id, sequence)
                            .with_payload(approval.payload()),
                    );
                    continue;
                }
                Ok(Incoming::Cancelled) => {
                    let _ = process.request(
                        "turn/interrupt",
                        json!({"threadId": session.external_session_id, "turnId": turn_id}),
                    );
                    return Ok(cancelled_result(session));
                }
                Ok(Incoming::Response { .. }) => continue,
                Ok(Incoming::Closed) => return Err(RuntimeError::unavailable("agent_cli_closed")),
                Err(error) => return Err(error),
            };
            let Some(method) = message.get("method").and_then(Value::as_str) else {
                continue;
            };
            let params = message.get("params").cloned().unwrap_or(Value::Null);
            if let Some(thread) = params.get("threadId").and_then(Value::as_str) {
                if thread != session.external_session_id {
                    continue;
                }
            }
            if let Some(turn) = params
                .get("turnId")
                .and_then(Value::as_str)
                .or_else(|| params.pointer("/turn/id").and_then(Value::as_str))
            {
                if turn != turn_id {
                    continue;
                }
            }
            sequence += 1;
            match method {
                "turn/started" => {
                    events(&RuntimeEvent::new(
                        EventKind::TurnStarted,
                        &turn_id,
                        sequence,
                    ));
                }
                "item/agentMessage/delta" => {
                    let delta = params
                        .get("delta")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if !delta.is_empty() {
                        text.push_str(delta);
                        events(
                            &RuntimeEvent::new(EventKind::AgentMessageDelta, &turn_id, sequence)
                                .with_payload(json!({"text": delta})),
                        );
                    }
                }
                "item/completed" => {
                    if let Some(item) = params.get("item") {
                        if item.get("type").and_then(Value::as_str) == Some("agentMessage") {
                            if let Some(value) = item.get("text").and_then(Value::as_str) {
                                text = value.to_string();
                            }
                        }
                        events(&item_event(item, &turn_id, sequence));
                    }
                }
                "item/started" => {
                    if let Some(item) = params.get("item") {
                        events(&item_event(item, &turn_id, sequence));
                    }
                }
                "thread/tokenUsage/updated" => {
                    usage = parse_usage(&params).or(usage);
                    if let Some(usage) = &usage {
                        events(
                            &RuntimeEvent::new(EventKind::Usage, &turn_id, sequence)
                                .with_payload(json!(usage)),
                        );
                    }
                }
                "thread/compacted" => {
                    events(&RuntimeEvent::new(
                        EventKind::Compaction,
                        &turn_id,
                        sequence,
                    ));
                }
                "error" => {
                    error_code = safe_error_code(&params);
                    events(
                        &RuntimeEvent::new(EventKind::Error, &turn_id, sequence).with_payload(json!({
                            "code": error_code,
                            "will_retry": params.get("willRetry").and_then(Value::as_bool).unwrap_or(false),
                        })),
                    );
                }
                "warning" => {
                    events(
                        &RuntimeEvent::new(EventKind::Warning, &turn_id, sequence)
                            .with_payload(json!({"message": "Codex reported a warning"})),
                    );
                }
                "turn/completed" => {
                    let turn = params.get("turn").cloned().unwrap_or(Value::Null);
                    let status = turn
                        .get("status")
                        .and_then(Value::as_str)
                        .unwrap_or("failed");
                    return match status {
                        "completed" => {
                            events(&RuntimeEvent::new(
                                EventKind::TurnCompleted,
                                &turn_id,
                                sequence,
                            ));
                            let mut metadata = BTreeMap::new();
                            if !error_code.is_empty() {
                                metadata.insert(
                                    "error_code".to_string(),
                                    Value::String(error_code.clone()),
                                );
                            }
                            Ok(RuntimeTurnResult {
                                session: session.clone(),
                                turn_id,
                                status: TurnStatus::Completed,
                                text,
                                usage,
                                error: String::new(),
                                metadata,
                            })
                        }
                        "interrupted" => Ok(RuntimeTurnResult {
                            session: session.clone(),
                            turn_id,
                            status: TurnStatus::Interrupted,
                            text,
                            usage,
                            error: String::new(),
                            metadata: BTreeMap::new(),
                        }),
                        _ => {
                            let detail = turn
                                .get("error")
                                .and_then(|error| error.get("message"))
                                .and_then(Value::as_str)
                                .unwrap_or_default();
                            events(
                                &RuntimeEvent::new(EventKind::Error, &turn_id, sequence)
                                    .with_payload(json!({"code": error_code, "will_retry": false})),
                            );
                            let mut metadata = BTreeMap::new();
                            if !error_code.is_empty() {
                                metadata.insert(
                                    "error_code".to_string(),
                                    Value::String(error_code.clone()),
                                );
                            }
                            Ok(RuntimeTurnResult {
                                session: session.clone(),
                                turn_id,
                                status: TurnStatus::Failed,
                                text,
                                usage,
                                error: format!("Codex turn failed: {detail}"),
                                metadata,
                            })
                        }
                    };
                }
                _ => {}
            }
        }
    }

    fn active_process(&self) -> Result<Arc<JsonLineProcess>, RuntimeError> {
        self.process
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .filter(|process| process.running())
            .cloned()
            .ok_or_else(|| RuntimeError::unavailable("agent_cli_closed"))
    }

    fn request(&self, method: &str, params: Value) -> Result<Value, RuntimeError> {
        self.active_process()?.request(method, params)
    }

    pub fn steer(
        &self,
        session: &RuntimeSession,
        turn_id: &str,
        text: &str,
    ) -> Result<Value, RuntimeError> {
        session.validate()?;
        if text.trim().is_empty() {
            return Err(RuntimeError::invalid("steer text must be non-empty"));
        }
        self.request(
            "turn/steer",
            json!({
                "threadId": session.external_session_id,
                "turnId": turn_id,
                "input": [{"type": "text", "text": text}],
            }),
        )
    }

    pub fn cancel(&self, session: &RuntimeSession, turn_id: &str) -> Result<(), RuntimeError> {
        let process = self.active_process()?;
        let _ = process.cancel_thread(&session.external_session_id);
        process
            .request(
                "turn/interrupt",
                json!({"threadId": session.external_session_id, "turnId": turn_id}),
            )
            .map(|_| ())
    }

    pub fn read_session(&self, thread_id: &str) -> Result<Value, RuntimeError> {
        self.request(
            "thread/read",
            json!({"threadId": thread_id, "includeTurns": false}),
        )
        .map_err(|error| match error {
            RuntimeError::Rpc { .. } => RuntimeError::unavailable("codex_thread_missing"),
            other => other,
        })
    }

    pub fn list_sessions(&self, params: Value) -> Result<Value, RuntimeError> {
        self.request("thread/list", params)
    }

    pub fn resume(&self, session: &RuntimeSession) -> Result<RuntimeSession, RuntimeError> {
        self.capabilities().require("supports_native_resume")?;
        // Prove the native thread still exists before claiming a resume. A
        // missing thread must flow back as a handoff-triggering failure, not a
        // blind `thread/resume` error later.
        self.read_session(&session.external_session_id)?;
        let mut params = json!({
            "threadId": session.external_session_id,
            "excludeTurns": true,
        });
        if let Some(mcp) = self.binding.option_value("mcp_servers") {
            params["config"] = json!({"mcp_servers": mcp});
        }
        let result = self.request("thread/resume", params)?;
        let thread_id = thread_id(&result)?;
        let resumed = RuntimeSession {
            runtime_instance_id: session.runtime_instance_id.clone(),
            external_session_id: thread_id.clone(),
            conversation_id: session.conversation_id.clone(),
            environment_id: session.environment_id.clone(),
            workspace_id: session.workspace_id.clone(),
            generation: session.generation,
            metadata: session.metadata.clone(),
        };
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(thread_id, resumed.clone());
        Ok(resumed)
    }

    pub fn fork(&self, session: &RuntimeSession) -> Result<RuntimeSession, RuntimeError> {
        self.capabilities().require("supports_native_fork")?;
        let result = self.request(
            "thread/fork",
            json!({"threadId": session.external_session_id, "excludeTurns": true}),
        )?;
        let thread_id = thread_id(&result)?;
        let forked = RuntimeSession {
            runtime_instance_id: session.runtime_instance_id.clone(),
            external_session_id: thread_id.clone(),
            conversation_id: session.conversation_id.clone(),
            environment_id: session.environment_id.clone(),
            workspace_id: session.workspace_id.clone(),
            generation: session.generation + 1,
            metadata: session.metadata.clone(),
        };
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(thread_id, forked.clone());
        Ok(forked)
    }

    pub fn compact(&self, session: &RuntimeSession) -> Result<bool, RuntimeError> {
        self.capabilities().require("supports_native_compaction")?;
        self.request(
            "thread/compact/start",
            json!({"threadId": session.external_session_id}),
        )
        .map(|_| true)
    }

    pub fn close_session(&self, session: &RuntimeSession) -> Result<(), RuntimeError> {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&session.external_session_id);
        let Ok(process) = self.active_process() else {
            return Ok(());
        };
        let _ = process.request(
            "thread/unsubscribe",
            json!({"threadId": session.external_session_id}),
        );
        Ok(())
    }

    pub fn close(&self) {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.initialized.store(false, Ordering::SeqCst);
        let process = self
            .process
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(process) = process {
            process.shutdown();
        }
    }
}

impl Drop for CodexRuntime {
    fn drop(&mut self) {
        self.close();
    }
}

fn crate_version() -> &'static str {
    "0.1.0"
}

fn resolve_executable(
    binding: &RuntimeBinding,
    environment: &BTreeMap<String, String>,
) -> Option<PathBuf> {
    if !binding.executable.trim().is_empty() {
        let path = PathBuf::from(&binding.executable);
        return if path.is_file() { Some(path) } else { None };
    }
    let path = environment.get("PATH")?;
    for directory in path.split(':') {
        if directory.is_empty() {
            continue;
        }
        let candidate = Path::new(directory).join("codex");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn thread_id(value: &Value) -> Result<String, RuntimeError> {
    value
        .get("thread")
        .and_then(|thread| thread.get("id"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .ok_or_else(|| RuntimeError::protocol("Codex did not return a thread id"))
}

fn item_event(item: &Value, turn_id: &str, sequence: u64) -> RuntimeEvent {
    let kind = item.get("type").and_then(Value::as_str).unwrap_or_default();
    match kind {
        "agentMessage" => RuntimeEvent::new(EventKind::AgentMessage, turn_id, sequence)
            .with_payload(json!({
                "item_id": item.get("id").and_then(Value::as_str).unwrap_or_default(),
                "text": item.get("text").and_then(Value::as_str).unwrap_or_default(),
            })),
        "reasoning" => RuntimeEvent::new(EventKind::Reasoning, turn_id, sequence),
        "commandExecution" => RuntimeEvent::new(EventKind::Command, turn_id, sequence)
            .with_payload(json!({
                "item_id": item.get("id").and_then(Value::as_str).unwrap_or_default(),
                "status": item.get("status").and_then(Value::as_str).unwrap_or_default(),
                "exit_code": item.get("exitCode"),
                "duration_ms": item.get("durationMs"),
            })),
        "fileChange" => {
            RuntimeEvent::new(EventKind::FileChange, turn_id, sequence).with_payload(json!({
                "item_id": item.get("id").and_then(Value::as_str).unwrap_or_default(),
                "status": item.get("status").and_then(Value::as_str).unwrap_or_default(),
            }))
        }
        "mcpToolCall" | "dynamicToolCall" => {
            RuntimeEvent::new(EventKind::ToolCall, turn_id, sequence).with_payload(json!({
                "item_id": item.get("id").and_then(Value::as_str).unwrap_or_default(),
                "status": item.get("status").and_then(Value::as_str).unwrap_or_default(),
            }))
        }
        "plan" => RuntimeEvent::new(EventKind::Plan, turn_id, sequence),
        _ => RuntimeEvent::new(EventKind::Warning, turn_id, sequence),
    }
}

fn parse_usage(params: &Value) -> Option<RuntimeUsage> {
    let last = params.get("tokenUsage")?.get("last")?;
    let number = |name: &str| last.get(name).and_then(Value::as_u64);
    let usage = RuntimeUsage {
        input_tokens: number("inputTokens"),
        output_tokens: number("outputTokens"),
        total_tokens: number("totalTokens"),
        cached_input_tokens: number("cachedInputTokens"),
        reasoning_output_tokens: number("reasoningOutputTokens"),
        cost_usd: None,
        source: "codex:thread/tokenUsage/updated:last".to_string(),
    };
    if usage.is_known() {
        Some(usage)
    } else {
        None
    }
}

fn safe_error_code(params: &Value) -> String {
    params
        .get("error")
        .and_then(|error| error.get("codexErrorInfo"))
        .and_then(Value::as_object)
        .and_then(|info| info.keys().next())
        .cloned()
        .unwrap_or_default()
}

fn cancelled_result(session: &RuntimeSession) -> RuntimeTurnResult {
    RuntimeTurnResult {
        session: session.clone(),
        turn_id: String::new(),
        status: TurnStatus::Cancelled,
        text: String::new(),
        usage: None,
        error: String::new(),
        metadata: BTreeMap::new(),
    }
}
