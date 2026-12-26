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
use crate::process::{
    ensure_executable_dir_in_path, resolve_cli_executable, CancelHandle, Incoming, JsonLineProcess,
    TERMINATE_GRACE, TOOLCHAIN_ENV_VARS,
};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Instant;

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
        let mut environment = self.child_environment();
        let executable =
            match resolve_cli_executable(&self.binding.executable, "codex", &environment) {
                Some(path) => {
                    ensure_executable_dir_in_path(&path, &mut environment);
                    path
                }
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
                .chain(TOOLCHAIN_ENV_VARS.iter())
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
        let previous = {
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
                    self.initialized.store(true, Ordering::SeqCst);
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
            self.initialized.store(true, Ordering::SeqCst);
            (process, previous)
        };
        if let Some(old) = previous.1 {
            old.shutdown();
        }
        Ok(previous.0)
    }

    fn ensure_process(&self) -> Result<Arc<JsonLineProcess>, RuntimeError> {
        if let Ok(process) = self.active_process() {
            if self.initialized.load(Ordering::SeqCst) {
                return Ok(process);
            }
        }
        let mut environment = self.child_environment();
        let executable = resolve_cli_executable(&self.binding.executable, "codex", &environment)
            .ok_or_else(|| RuntimeError::unavailable("codex_command_missing"))?;
        ensure_executable_dir_in_path(&executable, &mut environment);
        self.ensure_ready(&executable, &environment)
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
        let process = self.ensure_process()?;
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
        let mut input = vec![json!({"type": "text", "text": request.text})];
        for path in &request.local_images {
            let trimmed = path.trim();
            if !trimmed.is_empty() {
                input.push(json!({"type": "localImage", "path": trimmed}));
            }
        }
        let mut params = json!({
            "threadId": session.external_session_id,
            "input": input,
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
                    if let Some(deadline) = Instant::now().checked_add(TERMINATE_GRACE) {
                        let _ = process.request_until(
                            "turn/interrupt",
                            json!({"threadId": session.external_session_id, "turnId": turn_id}),
                            deadline,
                        );
                    }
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
        let deadline = Instant::now()
            .checked_add(TERMINATE_GRACE)
            .ok_or_else(|| RuntimeError::invalid("turn/interrupt deadline is out of range"))?;
        process
            .request_until(
                "turn/interrupt",
                json!({"threadId": session.external_session_id, "turnId": turn_id}),
                deadline,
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
        let process = self.ensure_process()?;
        // Prove the native thread still exists before claiming a resume. A
        // missing thread must flow back as a handoff-triggering failure, not a
        // blind `thread/resume` error later.
        process
            .request(
                "thread/read",
                json!({"threadId": session.external_session_id, "includeTurns": false}),
            )
            .map_err(|error| match error {
                RuntimeError::Rpc { .. } => RuntimeError::unavailable("codex_thread_missing"),
                other => other,
            })?;
        let mut params = json!({
            "threadId": session.external_session_id,
            "excludeTurns": true,
        });
        if let Some(mcp) = self.binding.option_value("mcp_servers") {
            params["config"] = json!({"mcp_servers": mcp});
        }
        let result = process.request("thread/resume", params)?;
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
        if let Some(deadline) = Instant::now().checked_add(TERMINATE_GRACE) {
            let _ = process.request_until(
                "thread/unsubscribe",
                json!({"threadId": session.external_session_id}),
                deadline,
            );
        }
        Ok(())
    }

    pub fn close(&self) {
        let process = {
            let _init_guard = self.init_lock.lock().unwrap_or_else(|e| e.into_inner());
            self.sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
            self.initialized.store(false, Ordering::SeqCst);
            self.process
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .take()
        };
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::approval::ApprovalDecision;
    use std::io::Write;
    use std::process::{Command, Stdio};

    #[cfg(unix)]
    fn write_mock_codex(dir: &Path, name: &str, body: &str) -> PathBuf {
        let script = dir.join(name);
        let content = format!("#!/bin/sh\n{body}\n");
        let mut child = Command::new("/bin/sh")
            .args([
                "-c",
                r#"tmp="$1.tmp.$$"; cat > "$tmp" && chmod 755 "$tmp" && mv -f "$tmp" "$1""#,
                "_",
                script.to_str().expect("utf8 script path"),
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn /bin/sh to write mock codex script");
        {
            let mut stdin = child.stdin.take().expect("script writer stdin");
            stdin
                .write_all(content.as_bytes())
                .expect("write mock codex script bytes");
        }
        let output = child.wait_with_output().expect("wait for script writer");
        assert!(
            output.status.success(),
            "failed to materialize mock codex script {}: {}",
            script.display(),
            String::from_utf8_lossy(&output.stderr)
        );
        script
    }

    fn make_binding(
        executable: &Path,
        cwd: &Path,
        options: BTreeMap<String, Value>,
    ) -> RuntimeBinding {
        RuntimeBinding {
            runtime_instance_id: "codex-test".to_string(),
            driver: DRIVER.to_string(),
            environment_id: "local".to_string(),
            executable: executable.to_string_lossy().into_owned(),
            cwd: cwd.to_string_lossy().into_owned(),
            model_provider: "openai".to_string(),
            options,
        }
    }

    #[test]
    fn constructor_capabilities_and_pure_helpers_enforce_contracts() {
        let bad_driver = CodexRuntime::new(RuntimeBinding {
            runtime_instance_id: "rt-1".into(),
            driver: "acp".into(),
            environment_id: "local".into(),
            executable: String::new(),
            cwd: String::new(),
            model_provider: String::new(),
            options: BTreeMap::new(),
        });
        assert_eq!(
            bad_driver.err(),
            Some(RuntimeError::invalid("expected codex_app_server driver"))
        );

        let caps_no_mcp = capabilities(false);
        assert_eq!(caps_no_mcp.context_authority, ContextAuthority::External);
        assert!(!caps_no_mcp.supports_model_round);
        assert!(caps_no_mcp.supports_native_resume);
        assert!(caps_no_mcp.supports_native_fork);
        assert!(caps_no_mcp.supports_native_compaction);
        assert!(caps_no_mcp.supports_steering);
        assert!(!caps_no_mcp.supports_mcp);
        assert!(capabilities(true).supports_mcp);

        assert_eq!(
            thread_id(&json!({"thread": {"id": "thr-9"}})),
            Ok("thr-9".to_string())
        );
        assert_eq!(
            thread_id(&json!({"thread": {"id": ""}})),
            Err(RuntimeError::protocol("Codex did not return a thread id"))
        );
        assert_eq!(
            thread_id(&json!({})),
            Err(RuntimeError::protocol("Codex did not return a thread id"))
        );

        assert_eq!(
            safe_error_code(
                &json!({"error": {"codexErrorInfo": {"RateLimitExceeded": {"retryAfter": 5}}}})
            ),
            "RateLimitExceeded"
        );
        assert_eq!(
            safe_error_code(&json!({"error": {"message": "secret"}})),
            ""
        );

        assert_eq!(parse_usage(&json!({"tokenUsage": {"last": {}}})), None);
        let usage = parse_usage(&json!({
            "tokenUsage": {
                "last": {
                    "inputTokens": 100,
                    "outputTokens": 25,
                    "totalTokens": 125,
                    "cachedInputTokens": 40,
                    "reasoningOutputTokens": 10
                }
            }
        }))
        .expect("known usage");
        assert_eq!(usage.input_tokens, Some(100));
        assert_eq!(usage.output_tokens, Some(25));
        assert_eq!(usage.total_tokens, Some(125));
        assert_eq!(usage.cached_input_tokens, Some(40));
        assert_eq!(usage.reasoning_output_tokens, Some(10));
        assert_eq!(usage.source, "codex:thread/tokenUsage/updated:last");

        // Verify item_event maps every known item type and falls back to Warning for unknown.
        assert_eq!(
            item_event(
                &json!({"type": "agentMessage", "id": "i1", "text": "hi"}),
                "t1",
                1
            )
            .kind,
            EventKind::AgentMessage
        );
        assert_eq!(
            item_event(&json!({"type": "reasoning"}), "t1", 2).kind,
            EventKind::Reasoning
        );
        let cmd_ev = item_event(
            &json!({"type": "commandExecution", "id": "c1", "status": "completed", "exitCode": 0, "durationMs": 12}),
            "t1",
            3,
        );
        assert_eq!(cmd_ev.kind, EventKind::Command);
        assert_eq!(cmd_ev.payload["exit_code"], json!(0));
        assert_eq!(
            item_event(
                &json!({"type": "fileChange", "id": "f1", "status": "ok"}),
                "t1",
                4
            )
            .kind,
            EventKind::FileChange
        );
        assert_eq!(
            item_event(
                &json!({"type": "mcpToolCall", "id": "m1", "status": "ok"}),
                "t1",
                5
            )
            .kind,
            EventKind::ToolCall
        );
        assert_eq!(
            item_event(
                &json!({"type": "dynamicToolCall", "id": "d1", "status": "ok"}),
                "t1",
                6
            )
            .kind,
            EventKind::ToolCall
        );
        assert_eq!(
            item_event(&json!({"type": "plan"}), "t1", 7).kind,
            EventKind::Plan
        );
        assert_eq!(
            item_event(&json!({"type": "mystery"}), "t1", 8).kind,
            EventKind::Warning
        );
    }

    #[test]
    fn probe_reports_missing_cli_and_invalid_cwd_and_sanitizes_child_env() {
        let dir = tempfile::tempdir().unwrap();
        let missing = CodexRuntime::new(make_binding(
            &dir.path().join("no-such-codex"),
            dir.path(),
            BTreeMap::from([
                ("home".into(), json!("/custom/home")),
                ("codex_home".into(), json!("/custom/codex")),
                ("env".into(), json!({"EXTRA_FLAG": "yes", "NUM": 5})),
            ]),
        ))
        .unwrap();
        let probe = missing.probe();
        assert_eq!(probe.state, "missing_cli");
        assert_eq!(probe.driver, DRIVER);
        assert_eq!(probe.issue, "codex_command_missing");
        assert!(probe.capabilities.is_none());

        let env = missing.child_environment();
        assert_eq!(env.get("HOME").map(String::as_str), Some("/custom/home"));
        assert_eq!(
            env.get("CODEX_HOME").map(String::as_str),
            Some("/custom/codex")
        );
        assert_eq!(env.get("EXTRA_FLAG").map(String::as_str), Some("yes"));
        assert!(!env.contains_key("NUM"));
        for secret in SECRET_ENV {
            assert!(
                !env.contains_key(*secret),
                "secret env {secret} must never leak to child"
            );
        }

        // Existing executable but nonexistent relative cwd fails with runtime_invalid_input.
        let dummy = dir.path().join("dummy");
        std::fs::write(&dummy, b"").unwrap();
        let bad_cwd = CodexRuntime::new(make_binding(
            &dummy,
            Path::new("relative/missing/dir"),
            BTreeMap::new(),
        ))
        .unwrap();
        let cwd_probe = bad_cwd.probe();
        assert_eq!(cwd_probe.state, "unavailable");
        assert_eq!(cwd_probe.issue, "runtime_invalid_input");
    }

    #[cfg(unix)]
    #[test]
    fn full_mock_app_server_lifecycle_streaming_resume_fork_steer_compact_and_close() {
        let dir = tempfile::tempdir().unwrap();
        let log_file = dir.path().join("requests.jsonl");
        let script = write_mock_codex(
            dir.path(),
            "fake-codex-full.sh",
            &format!(
                r#"while IFS= read -r line; do
    printf '%s\n' "$line" >> "{log}"
    id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
    case "$line" in
        *'"method":"initialize"'*)
            printf '{{"id":%s,"result":{{"userAgent":"mock-codex/2.0"}}}}\n' "$id"
            ;;
        *'"method":"initialized"'*)
            ;;
        *'"method":"model/list"'*)
            printf '{{"id":%s,"result":{{"data":[{{"model":"gpt-5.4","displayName":"GPT 5.4","isDefault":true,"hidden":false}},{{"id":"gpt-5-mini","hidden":true}}]}}}}\n' "$id"
            ;;
        *'"method":"thread/start"'*)
            printf '{{"id":%s,"result":{{"thread":{{"id":"thr-1"}},"model":"gpt-5.4","modelProvider":"openai"}}}}\n' "$id"
            ;;
        *'"method":"turn/start"'*)
            case "$line" in
                *'"text":"fail me"'*)
                    printf '{{"id":%s,"result":{{"turn":{{"id":"turn-fail"}}}}}}\n' "$id"
                    printf '{{"method":"error","params":{{"threadId":"thr-1","turnId":"turn-fail","willRetry":false,"error":{{"codexErrorInfo":{{"UpstreamError":{{}}}}}}}}}}\n'
                    printf '{{"method":"turn/completed","params":{{"threadId":"thr-1","turnId":"turn-fail","turn":{{"id":"turn-fail","status":"failed","error":{{"message":"upstream boom"}}}}}}}}\n'
                    ;;
                *'"text":"interrupt me"'*)
                    printf '{{"id":%s,"result":{{"turn":{{"id":"turn-int"}}}}}}\n' "$id"
                    printf '{{"method":"turn/completed","params":{{"threadId":"thr-1","turnId":"turn-int","turn":{{"id":"turn-int","status":"interrupted"}}}}}}\n'
                    ;;
                *)
                    printf '{{"id":%s,"result":{{"turn":{{"id":"turn-1"}}}}}}\n' "$id"
                    # Stray notifications for another thread/turn must be ignored.
                    printf '{{"method":"item/agentMessage/delta","params":{{"threadId":"thr-other","turnId":"turn-1","delta":"WRONG_THREAD"}}}}\n'
                    printf '{{"method":"item/agentMessage/delta","params":{{"threadId":"thr-1","turnId":"turn-other","delta":"WRONG_TURN"}}}}\n'
                    printf '{{"method":"turn/started","params":{{"threadId":"thr-1","turnId":"turn-1"}}}}\n'
                    printf '{{"method":"item/started","params":{{"threadId":"thr-1","turnId":"turn-1","item":{{"type":"reasoning","id":"r1"}}}}}}\n'
                    printf '{{"method":"item/completed","params":{{"threadId":"thr-1","turnId":"turn-1","item":{{"type":"commandExecution","id":"c1","status":"completed","exitCode":0,"durationMs":15}}}}}}\n'
                    printf '{{"method":"item/agentMessage/delta","params":{{"threadId":"thr-1","turnId":"turn-1","delta":"Hello "}}}}\n'
                    printf '{{"method":"item/agentMessage/delta","params":{{"threadId":"thr-1","turnId":"turn-1","delta":"Codex"}}}}\n'
                    printf '{{"method":"thread/tokenUsage/updated","params":{{"threadId":"thr-1","turnId":"turn-1","tokenUsage":{{"last":{{"inputTokens":50,"outputTokens":12,"totalTokens":62}}}}}}}}\n'
                    printf '{{"method":"thread/compacted","params":{{"threadId":"thr-1","turnId":"turn-1"}}}}\n'
                    printf '{{"method":"warning","params":{{"threadId":"thr-1","turnId":"turn-1"}}}}\n'
                    printf '{{"method":"item/completed","params":{{"threadId":"thr-1","turnId":"turn-1","item":{{"type":"agentMessage","id":"m1","text":"Hello Codex!"}}}}}}\n'
                    printf '{{"method":"turn/completed","params":{{"threadId":"thr-1","turnId":"turn-1","turn":{{"id":"turn-1","status":"completed"}}}}}}\n'
                    ;;
            esac
            ;;
        *'"method":"thread/read"'*)
            case "$line" in
                *'"threadId":"thr-missing"'*)
                    printf '{{"id":%s,"error":{{"code":-32004,"message":"not found"}}}}\n' "$id"
                    ;;
                *)
                    printf '{{"id":%s,"result":{{"thread":{{"id":"thr-1"}}}}}}\n' "$id"
                    ;;
            esac
            ;;
        *'"method":"thread/resume"'*)
            printf '{{"id":%s,"result":{{"thread":{{"id":"thr-1"}}}}}}\n' "$id"
            ;;
        *'"method":"thread/fork"'*)
            printf '{{"id":%s,"result":{{"thread":{{"id":"thr-2"}}}}}}\n' "$id"
            ;;
        *'"method":"thread/compact/start"'*)
            printf '{{"id":%s,"result":{{"started":true}}}}\n' "$id"
            ;;
        *'"method":"turn/steer"'*)
            printf '{{"id":%s,"result":{{"accepted":true}}}}\n' "$id"
            ;;
        *'"method":"thread/list"'*)
            printf '{{"id":%s,"result":{{"threads":[{{"id":"thr-1"}}]}}}}\n' "$id"
            ;;
        *'"method":"thread/unsubscribe"'*)
            printf '{{"id":%s,"result":{{}}}}\n' "$id"
            ;;
    esac
done"#,
                log = log_file.display()
            ),
        );

        let opts = BTreeMap::from([(
            "mcp_servers".to_string(),
            json!({"docs": {"command": "echo"}}),
        )]);
        let runtime = CodexRuntime::new(make_binding(&script, dir.path(), opts)).unwrap();
        assert!(!runtime.is_process_running());
        assert!(runtime.capabilities().supports_mcp);

        let probe = runtime.probe();
        assert_eq!(probe.state, "ready");
        assert_eq!(probe.models.len(), 2);
        assert_eq!(probe.models[0].id, "gpt-5.4");
        assert_eq!(probe.models[0].name, "GPT 5.4");
        assert!(probe.models[0].is_default);
        assert_eq!(probe.models[1].id, "gpt-5-mini");
        assert!(probe.models[1].hidden);
        assert!(runtime.is_process_running());

        let meta = BTreeMap::from([
            ("ephemeral".into(), json!(true)),
            ("model".into(), json!("gpt-5.4")),
            ("system_prompt".into(), json!("Follow strict tests.")),
        ]);
        let session = runtime
            .open_session("conv-1", dir.path().to_str().unwrap(), &meta)
            .unwrap();
        assert_eq!(session.external_session_id, "thr-1");
        assert_eq!(session.generation, 1);

        // Wrong runtime_instance_id session is refused before hitting transport.
        let foreign = RuntimeSession {
            runtime_instance_id: "other-rt".into(),
            ..session.clone()
        };
        let req = TurnRequest {
            text: "Say hello".into(),
            model: "gpt-5.4".into(),
            workspace: dir.path().to_string_lossy().into_owned(),
            approval_policy: "never".into(),
            local_images: Vec::new(),
            metadata: BTreeMap::new(),
        };
        assert_eq!(
            runtime.run_turn(&foreign, &req, &mut |_| {}),
            Err(RuntimeError::protocol(
                "session belongs to another runtime instance"
            ))
        );

        // Completed turn with rich event stream and cross-thread/turn filtering.
        let mut events = Vec::new();
        let res = runtime
            .run_turn(&session, &req, &mut |ev| events.push(ev.clone()))
            .unwrap();
        assert_eq!(res.status, TurnStatus::Completed);
        assert_eq!(res.turn_id, "turn-1");
        assert_eq!(res.text, "Hello Codex!");
        assert_eq!(res.usage.as_ref().and_then(|u| u.total_tokens), Some(62));
        let kinds: Vec<EventKind> = events.iter().map(|e| e.kind).collect();
        assert_eq!(
            kinds,
            vec![
                EventKind::TurnStarted,
                EventKind::Reasoning,
                EventKind::Command,
                EventKind::AgentMessageDelta,
                EventKind::AgentMessageDelta,
                EventKind::Usage,
                EventKind::Compaction,
                EventKind::Warning,
                EventKind::AgentMessage,
                EventKind::TurnCompleted,
            ]
        );

        // Failed turn surfaces error_code metadata and detail.
        let fail_req = TurnRequest {
            text: "fail me".into(),
            ..req.clone()
        };
        let fail_res = runtime.run_turn(&session, &fail_req, &mut |_| {}).unwrap();
        assert_eq!(fail_res.status, TurnStatus::Failed);
        assert_eq!(fail_res.error, "Codex turn failed: upstream boom");
        assert_eq!(
            fail_res.metadata.get("error_code"),
            Some(&json!("UpstreamError"))
        );

        // Interrupted turn maps to TurnStatus::Interrupted.
        let int_req = TurnRequest {
            text: "interrupt me".into(),
            ..req.clone()
        };
        let int_res = runtime.run_turn(&session, &int_req, &mut |_| {}).unwrap();
        assert_eq!(int_res.status, TurnStatus::Interrupted);

        // Resume existing thread vs missing thread.
        let resumed = runtime.resume(&session).unwrap();
        assert_eq!(resumed.external_session_id, "thr-1");
        let missing_session = RuntimeSession {
            external_session_id: "thr-missing".into(),
            ..session.clone()
        };
        assert_eq!(
            runtime.resume(&missing_session),
            Err(RuntimeError::unavailable("codex_thread_missing"))
        );

        // Fork increments generation; compact/steer/list/close_session work.
        let forked = runtime.fork(&session).unwrap();
        assert_eq!(forked.external_session_id, "thr-2");
        assert_eq!(forked.generation, 2);
        assert_eq!(runtime.compact(&session), Ok(true));
        assert_eq!(
            runtime.steer(&session, "turn-1", "   "),
            Err(RuntimeError::invalid("steer text must be non-empty"))
        );
        assert_eq!(
            runtime.steer(&session, "turn-1", "focus on tests"),
            Ok(json!({"accepted": true}))
        );
        assert_eq!(
            runtime.list_sessions(json!({})),
            Ok(json!({"threads": [{"id": "thr-1"}]}))
        );
        assert_eq!(runtime.close_session(&session), Ok(()));
        runtime.close();
        assert!(!runtime.is_process_running());

        // Verify wire requests carried developerInstructions and mcp_servers.
        let recorded = std::fs::read_to_string(&log_file).unwrap();
        assert!(recorded.contains("\"developerInstructions\":\"Follow strict tests.\""));
        assert!(recorded.contains("\"mcp_servers\""));
        assert!(recorded.contains("\"method\":\"thread/unsubscribe\""));
    }

    #[cfg(unix)]
    #[test]
    fn approval_forwarding_cancellation_malformed_refusal_and_crash_recovery() {
        let dir = tempfile::tempdir().unwrap();

        // 1. Approval forwarding: server sends item/commandExecution/requestApproval & applyPatchApproval.
        let approval_script = write_mock_codex(
            dir.path(),
            "fake-codex-approval.sh",
            r#"while IFS= read -r line; do
    id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
    case "$line" in
        *'"method":"initialize"'*)
            printf '{"id":%s,"result":{"userAgent":"mock"}}\n' "$id"
            ;;
        *'"method":"initialized"'*) ;;
        *'"method":"thread/start"'*)
            printf '{"id":%s,"result":{"thread":{"id":"thr-ap"}}}\n' "$id"
            ;;
        *'"method":"turn/start"'*)
            printf '{"id":%s,"result":{"turn":{"id":"turn-ap"}}}\n' "$id"
            printf '{"id":501,"method":"item/commandExecution/requestApproval","params":{"threadId":"thr-ap","turnId":"turn-ap","itemId":"cmd-1"}}\n'
            ;;
        *'"id":501'*)
            dec1=$(printf '%s' "$line" | sed -n 's/.*"decision":"\([^"]*\)".*/\1/p')
            printf '{"id":502,"method":"applyPatchApproval","params":{"threadId":"thr-ap","turnId":"turn-ap","itemId":"patch-1"}}\n'
            ;;
        *'"id":502'*)
            dec2=$(printf '%s' "$line" | sed -n 's/.*"decision":"\([^"]*\)".*/\1/p')
            printf '{"method":"item/agentMessage/delta","params":{"threadId":"thr-ap","turnId":"turn-ap","delta":"%s|%s"}}\n' "$dec1" "$dec2"
            printf '{"method":"turn/completed","params":{"threadId":"thr-ap","turnId":"turn-ap","turn":{"id":"turn-ap","status":"completed"}}}\n'
            ;;
    esac
done"#,
        );
        let rt = CodexRuntime::new(make_binding(
            &approval_script,
            dir.path(),
            BTreeMap::from([("approval_mode".into(), json!("forward"))]),
        ))
        .unwrap();
        let session = rt
            .open_session("conv-ap", dir.path().to_str().unwrap(), &BTreeMap::new())
            .unwrap();
        let cancel_handle = rt.cancel_handle().expect("cancel handle available");
        let req = TurnRequest {
            text: "run command".into(),
            model: String::new(),
            workspace: dir.path().to_string_lossy().into_owned(),
            approval_policy: "on-request".into(),
            local_images: Vec::new(),
            metadata: BTreeMap::new(),
        };
        let mut approval_methods = Vec::new();
        let res = rt
            .run_turn(&session, &req, &mut |ev| {
                if ev.kind == EventKind::ApprovalRequested {
                    let aid = ev.payload["approval_id"].as_u64().unwrap();
                    let method = ev.payload["method"].as_str().unwrap().to_string();
                    let decision = if method == "item/commandExecution/requestApproval" {
                        ApprovalDecision::AllowForSession
                    } else {
                        ApprovalDecision::Deny
                    };
                    approval_methods.push(method);
                    assert!(cancel_handle.resolve_approval(aid, decision));
                }
            })
            .unwrap();
        assert_eq!(res.status, TurnStatus::Completed);
        assert_eq!(res.text, "acceptForSession|denied");
        assert_eq!(
            approval_methods,
            vec![
                "item/commandExecution/requestApproval".to_string(),
                "applyPatchApproval".to_string()
            ]
        );
        rt.close();

        // 2. Cancellation sends turn/interrupt and returns TurnStatus::Cancelled.
        let interrupt_log = dir.path().join("interrupt.log");
        let cancel_script = write_mock_codex(
            dir.path(),
            "fake-codex-cancel.sh",
            &format!(
                r#"while IFS= read -r line; do
    id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
    case "$line" in
        *'"method":"initialize"'*)
            printf '{{"id":%s,"result":{{"userAgent":"mock"}}}}\n' "$id"
            ;;
        *'"method":"initialized"'*) ;;
        *'"method":"thread/start"'*)
            printf '{{"id":%s,"result":{{"thread":{{"id":"thr-c"}}}}}}\n' "$id"
            ;;
        *'"method":"turn/start"'*)
            printf '{{"id":%s,"result":{{"turn":{{"id":"turn-c"}}}}}}\n' "$id"
            printf '{{"method":"turn/started","params":{{"threadId":"thr-c","turnId":"turn-c"}}}}\n'
            ;;
        *'"method":"turn/interrupt"'*)
            printf '%s\n' "$line" > "{}"
            printf '{{"id":%s,"result":{{}}}}\n' "$id"
            ;;
    esac
done"#,
                interrupt_log.display()
            ),
        );
        let cancel_rt = Arc::new(
            CodexRuntime::new(make_binding(&cancel_script, dir.path(), BTreeMap::new())).unwrap(),
        );
        let cancel_sess = cancel_rt
            .open_session("conv-c", dir.path().to_str().unwrap(), &BTreeMap::new())
            .unwrap();
        let trigger = Arc::clone(&cancel_rt);
        let cancel_res = cancel_rt
            .run_turn(&cancel_sess, &req, &mut |ev| {
                if ev.kind == EventKind::TurnStarted {
                    trigger.request_cancel();
                }
            })
            .unwrap();
        assert_eq!(cancel_res.status, TurnStatus::Cancelled);
        let interrupt_frame = std::fs::read_to_string(&interrupt_log).unwrap();
        assert!(interrupt_frame.contains("\"turnId\":\"turn-c\""));
        cancel_rt.close();

        // 3. Malformed JSON-RPC during turn fails with Protocol error, and subsequent open_session recovers!
        let crash_marker = dir.path().join("crashed-once");
        let recovery_script = write_mock_codex(
            dir.path(),
            "fake-codex-recover.sh",
            &format!(
                r#"while IFS= read -r line; do
    id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
    case "$line" in
        *'"method":"initialize"'*)
            printf '{{"id":%s,"result":{{"userAgent":"mock"}}}}\n' "$id"
            ;;
        *'"method":"initialized"'*) ;;
        *'"method":"thread/start"'*)
            if [ ! -f "{marker}" ]; then
                printf '{{"id":%s,"result":{{"thread":{{"id":"thr-pre-crash"}}}}}}\n' "$id"
            else
                printf '{{"id":%s,"result":{{"thread":{{"id":"thr-recovered"}}}}}}\n' "$id"
            fi
            ;;
        *'"method":"turn/start"'*)
            if [ ! -f "{marker}" ]; then
                : > "{marker}"
                printf '{{"id":%s,"result":{{"turn":{{"id":"turn-bad"}}}}}}\n' "$id"
                printf 'CORRUPT_JSON_FRAME\n'
                exit 1
            else
                printf '{{"id":%s,"result":{{"turn":{{"id":"turn-ok"}}}}}}\n' "$id"
                printf '{{"method":"item/agentMessage/delta","params":{{"threadId":"thr-recovered","turnId":"turn-ok","delta":"back online"}}}}\n'
                printf '{{"method":"turn/completed","params":{{"threadId":"thr-recovered","turnId":"turn-ok","turn":{{"id":"turn-ok","status":"completed"}}}}}}\n'
            fi
            ;;
    esac
done"#,
                marker = crash_marker.display()
            ),
        );
        let rec_rt =
            CodexRuntime::new(make_binding(&recovery_script, dir.path(), BTreeMap::new())).unwrap();
        let s1 = rec_rt
            .open_session("conv-rec", dir.path().to_str().unwrap(), &BTreeMap::new())
            .unwrap();
        assert_eq!(s1.external_session_id, "thr-pre-crash");
        let err = rec_rt.run_turn(&s1, &req, &mut |_| {}).unwrap_err();
        assert!(
            matches!(
                err,
                RuntimeError::Protocol { .. } | RuntimeError::Unavailable { .. }
            ),
            "malformed frame / crash must fail with Protocol or Unavailable, got {err:?}"
        );
        assert!(!rec_rt.is_process_running());

        // Recovery: open_session respawns a fresh app-server cleanly.
        let s2 = rec_rt
            .open_session("conv-rec", dir.path().to_str().unwrap(), &BTreeMap::new())
            .unwrap();
        assert_eq!(s2.external_session_id, "thr-recovered");
        assert!(rec_rt.is_process_running());
        let ok_res = rec_rt.run_turn(&s2, &req, &mut |_| {}).unwrap();
        assert_eq!(ok_res.status, TurnStatus::Completed);
        assert_eq!(ok_res.text, "back online");
        rec_rt.close();
    }

    #[cfg(unix)]
    #[test]
    fn codex_run_turn_sends_local_image_inputs() {
        let dir = tempfile::tempdir().unwrap();
        let captured = dir.path().join("turn_start.jsonl");
        let img1 = dir.path().join("fig1.png");
        let img2 = dir.path().join("fig2.jpg");
        std::fs::write(&img1, b"png").unwrap();
        std::fs::write(&img2, b"jpg").unwrap();
        let script = write_mock_codex(
            dir.path(),
            "fake-codex-images.sh",
            &format!(
                r#"while IFS= read -r line; do
    id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
    case "$line" in
        *'"method":"initialize"'*)
            printf '{{"id":%s,"result":{{"userAgent":"mock-codex/2.0"}}}}\n' "$id" ;;
        *'"method":"initialized"'*) ;;
        *'"method":"thread/start"'*)
            printf '{{"id":%s,"result":{{"thread":{{"id":"thr-img"}}}}}}\n' "$id" ;;
        *'"method":"turn/start"'*)
            printf '%s\n' "$line" >> "{cap}"
            printf '{{"id":%s,"result":{{"turn":{{"id":"turn-img"}}}}}}\n' "$id"
            printf '{{"method":"turn/started","params":{{"threadId":"thr-img","turn":{{"id":"turn-img"}}}}}}\n'
            printf '{{"method":"item/agentMessage/delta","params":{{"threadId":"thr-img","turnId":"turn-img","delta":"saw 2 images"}}}}\n'
            printf '{{"method":"turn/completed","params":{{"threadId":"thr-img","turn":{{"id":"turn-img","status":"completed"}}}}}}\n' ;;
    esac
done"#,
                cap = captured.display(),
            ),
        );
        let rt = CodexRuntime::new(make_binding(&script, dir.path(), BTreeMap::new())).unwrap();
        let session = rt
            .open_session("conv-img", dir.path().to_str().unwrap(), &BTreeMap::new())
            .unwrap();
        let req = TurnRequest {
            text: "Compare these figures".into(),
            model: "gpt-6.3-astra".into(),
            workspace: dir.path().to_string_lossy().into_owned(),
            approval_policy: "never".into(),
            local_images: vec![
                img1.to_string_lossy().into_owned(),
                img2.to_string_lossy().into_owned(),
            ],
            metadata: BTreeMap::new(),
        };
        let res = rt.run_turn(&session, &req, &mut |_| {}).unwrap();
        assert_eq!(res.status, TurnStatus::Completed);
        assert_eq!(res.text, "saw 2 images");
        let raw = std::fs::read_to_string(&captured).unwrap();
        let sent: Value = serde_json::from_str(raw.trim()).unwrap();
        assert_eq!(
            sent["params"]["input"],
            json!([
                {"type": "text", "text": "Compare these figures"},
                {"type": "localImage", "path": img1.to_string_lossy()},
                {"type": "localImage", "path": img2.to_string_lossy()},
            ])
        );
        assert_eq!(sent["params"]["model"], json!("gpt-6.3-astra"));
        rt.close();
    }

    #[cfg(unix)]
    #[test]
    fn empty_or_invalid_model_catalog_and_failed_initialize_map_to_unavailable_probe() {
        let dir = tempfile::tempdir().unwrap();
        let bad_init = write_mock_codex(
            dir.path(),
            "bad-init.sh",
            r#"IFS= read -r line
id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
printf '{"id":%s,"error":{"code":-32603,"message":"init failed"}}\n' "$id""#,
        );
        let rt_init =
            CodexRuntime::new(make_binding(&bad_init, dir.path(), BTreeMap::new())).unwrap();
        let p_init = rt_init.probe();
        assert_eq!(p_init.state, "unavailable");
        assert_eq!(p_init.issue, "runtime_unavailable");

        let empty_models = write_mock_codex(
            dir.path(),
            "empty-models.sh",
            r#"while IFS= read -r line; do
    id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
    case "$line" in
        *'"method":"initialize"'*) printf '{"id":%s,"result":{}}\n' "$id" ;;
        *'"method":"initialized"'*) ;;
        *'"method":"model/list"'*) printf '{"id":%s,"result":{"data":[]}}\n' "$id" ;;
    esac
done"#,
        );
        let rt_models =
            CodexRuntime::new(make_binding(&empty_models, dir.path(), BTreeMap::new())).unwrap();
        let p_models = rt_models.probe();
        assert_eq!(p_models.state, "unavailable");
        assert_eq!(p_models.issue, "runtime_protocol_error");
        rt_models.close();
    }

    #[cfg(unix)]
    #[test]
    fn resume_on_fresh_runtime_boots_process_via_ensure_ready() {
        let dir = tempfile::tempdir().unwrap();
        let script = write_mock_codex(
            dir.path(),
            "fake-codex-fresh-resume.sh",
            r#"while IFS= read -r line; do
    id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
    case "$line" in
        *'"method":"initialize"'*) printf '{"id":%s,"result":{"userAgent":"mock"}}\n' "$id" ;;
        *'"method":"initialized"'*) ;;
        *'"method":"thread/read"'*) printf '{"id":%s,"result":{"thread":{"id":"thr-fresh"}}}\n' "$id" ;;
        *'"method":"thread/resume"'*) printf '{"id":%s,"result":{"thread":{"id":"thr-fresh"}}}\n' "$id" ;;
    esac
done"#,
        );
        let fresh = CodexRuntime::new(make_binding(&script, dir.path(), BTreeMap::new())).unwrap();
        assert!(!fresh.is_process_running());
        let prior = RuntimeSession {
            runtime_instance_id: "codex-test".into(),
            external_session_id: "thr-fresh".into(),
            conversation_id: "conv-fresh".into(),
            environment_id: "local".into(),
            workspace_id: dir.path().to_string_lossy().into_owned(),
            generation: 1,
            metadata: BTreeMap::new(),
        };
        let resumed = fresh.resume(&prior).unwrap();
        assert_eq!(resumed.external_session_id, "thr-fresh");
        assert!(fresh.is_process_running());
        fresh.close();
    }

    #[cfg(unix)]
    #[test]
    fn cancel_with_unresponsive_turn_interrupt_returns_bounded_within_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let script = write_mock_codex(
            dir.path(),
            "fake-codex-hang-interrupt.sh",
            r#"while IFS= read -r line; do
    id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
    case "$line" in
        *'"method":"initialize"'*) printf '{"id":%s,"result":{"userAgent":"mock"}}\n' "$id" ;;
        *'"method":"initialized"'*) ;;
        *'"method":"thread/start"'*) printf '{"id":%s,"result":{"thread":{"id":"thr-h"}}}\n' "$id" ;;
        *'"method":"turn/start"'*)
            printf '{"id":%s,"result":{"turn":{"id":"turn-h"}}}\n' "$id"
            printf '{"method":"turn/started","params":{"threadId":"thr-h","turnId":"turn-h"}}\n'
            ;;
        *'"method":"turn/interrupt"'*)
            # Intentionally never reply to verify deadline bounding.
            ;;
    esac
done"#,
        );
        let rt = Arc::new(
            CodexRuntime::new(make_binding(&script, dir.path(), BTreeMap::new())).unwrap(),
        );
        let sess = rt
            .open_session("conv-h", dir.path().to_str().unwrap(), &BTreeMap::new())
            .unwrap();
        let trigger = Arc::clone(&rt);
        let req = TurnRequest {
            text: "cancel hang".into(),
            model: String::new(),
            workspace: dir.path().to_string_lossy().into_owned(),
            approval_policy: "never".into(),
            local_images: Vec::new(),
            metadata: BTreeMap::new(),
        };
        let started = Instant::now();
        let res = rt
            .run_turn(&sess, &req, &mut |ev| {
                if ev.kind == EventKind::TurnStarted {
                    trigger.request_cancel();
                }
            })
            .unwrap();
        assert_eq!(res.status, TurnStatus::Cancelled);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "unresponsive turn/interrupt must time out within TERMINATE_GRACE"
        );
        rt.close();
    }

    #[cfg(unix)]
    #[test]
    fn close_serializes_with_ensure_ready_and_never_leaks_fresh_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let init_started = dir.path().join("init-started");
        let allow_init = dir.path().join("allow-init");
        let script = write_mock_codex(
            dir.path(),
            "fake-codex-slow-init.sh",
            &format!(
                r#"while IFS= read -r line; do
    id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
    case "$line" in
        *'"method":"initialize"'*)
            : > "{started}"
            while [ ! -f "{allow}" ]; do sleep 0.02; done
            printf '{{"id":%s,"result":{{"userAgent":"mock"}}}}\n' "$id"
            ;;
        *'"method":"initialized"'*) ;;
        *'"method":"thread/start"'*)
            printf '{{"id":%s,"result":{{"thread":{{"id":"thr-race"}}}}}}\n' "$id"
            ;;
    esac
done"#,
                started = init_started.display(),
                allow = allow_init.display(),
            ),
        );
        let rt = Arc::new(
            CodexRuntime::new(make_binding(&script, dir.path(), BTreeMap::new())).unwrap(),
        );
        let rt_open = Arc::clone(&rt);
        let cwd = dir.path().to_string_lossy().into_owned();
        let opener = std::thread::spawn(move || {
            let _ = rt_open.open_session("conv-race", &cwd, &BTreeMap::new());
        });

        let wait_deadline = Instant::now() + std::time::Duration::from_secs(3);
        while !init_started.is_file() {
            assert!(Instant::now() < wait_deadline, "init never started");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        let rt_close = Arc::clone(&rt);
        let closer = std::thread::spawn(move || {
            rt_close.close();
        });
        std::thread::sleep(std::time::Duration::from_millis(30));
        std::fs::write(&allow_init, b"go").unwrap();

        closer.join().unwrap();
        opener.join().unwrap();
        assert!(
            !rt.is_process_running(),
            "close() serialized on init_lock must shut down the freshly initialized daemon"
        );
    }
}
