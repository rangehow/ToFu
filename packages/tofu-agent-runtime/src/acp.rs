//! Generic ACP agent runtime; Antigravity and OpenCode are verified vendors.
//!
//! Protocol facts come from live `agy acp` and `opencode acp` handshakes
//! (protocolVersion 1). Both advertise session resume/close; OpenCode also
//! advertises fork/list/delete and returns its model catalog as
//! `configOptions` instead of `models.availableModels`. The vendor CLI owns its
//! login and never hands Tofu a token.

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
    ensure_executable_dir_in_path, CancelHandle, Incoming, JsonLineProcess, TOOLCHAIN_ENV_VARS,
};
use crate::registry::{
    find_cli_executable_in_env, find_spec_by_driver, AcpModelSelectMethod, ExternalProtocol,
    ExternalRuntimeSpec,
};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
#[cfg(test)]
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

pub const DRIVER: &str = "acp";
pub const OPENCODE_DRIVER: &str = "opencode_acp";
/// Single source of truth for the ACP protocol handshake liveness deadline
/// (process boot + `initialize` + `session/new`, documented in
/// `docs/modules/auth_providers_billing.md`).
pub const ACP_CONNECT_LIVENESS_DEADLINE: Duration = Duration::from_secs(30);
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
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_CACHE_HOME",
    "XDG_STATE_HOME",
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
];

pub fn capabilities(
    resume: bool,
    system_prompt: bool,
    fork: bool,
    mcp: bool,
) -> RuntimeCapabilities {
    RuntimeCapabilities {
        context_authority: ContextAuthority::External,
        supports_model_round: false,
        supports_system_prompt: system_prompt,
        supports_context_injection: true,
        supports_native_resume: resume,
        supports_native_fork: fork,
        supports_native_compaction: false,
        // ACP vendors may accept a second prompt as steering, but this adapter
        // does not yet own concurrent turn control; do not claim the ability.
        supports_steering: false,
        supports_mcp: mcp,
        supports_approvals: true,
        supports_usage: false,
        supports_background_execution: false,
        protocol_version: PROTOCOL.to_string(),
        evidence: vec![
            "ACP protocolVersion 1 handshake".to_string(),
            "vendor sessionCapabilities".to_string(),
        ],
    }
}

#[derive(Debug, Default)]
struct Handshake {
    resume: bool,
    fork: bool,
    list: bool,
    delete: bool,
    logout: bool,
    agent_auth_methods: BTreeSet<String>,
    system_prompt: bool,
}

type CancelObserver = dyn Fn(CancelHandle) -> Box<dyn Send> + Send;
type SharedBridge = Arc<dyn ExternalRuntimeInteractionBridge>;

pub struct AcpRuntime {
    binding: RuntimeBinding,
    spec: &'static ExternalRuntimeSpec,
    process: Option<JsonLineProcess>,
    initialized: bool,
    handshake: Handshake,
    request_deadline: Option<Instant>,
    models: Vec<RuntimeModel>,
    model_select_via_config_option: bool,
    current_model: BTreeMap<String, String>,
    sequence: u64,
    cancel_observer: Option<Box<CancelObserver>>,
    cancel_registration: Option<Box<dyn Send>>,
    interaction_bridge: Arc<RwLock<Option<SharedBridge>>>,
}

impl AcpRuntime {
    pub fn new(binding: RuntimeBinding) -> Result<Self, RuntimeError> {
        let Some(spec) = find_spec_by_driver(&binding.driver)
            .filter(|spec| spec.protocol == ExternalProtocol::Acp)
        else {
            return Err(RuntimeError::invalid(
                "expected an ACP external runtime driver",
            ));
        };
        binding.validate()?;
        Ok(Self {
            binding,
            spec,
            process: None,
            initialized: false,
            handshake: Handshake::default(),
            request_deadline: None,
            models: Vec::new(),
            model_select_via_config_option: matches!(
                spec.acp_model_select,
                AcpModelSelectMethod::SetConfigOption
            ),
            current_model: BTreeMap::new(),
            sequence: 0,
            cancel_observer: None,
            cancel_registration: None,
            interaction_bridge: Arc::new(RwLock::new(None)),
        })
    }

    pub fn with_interaction_bridge(self, bridge: SharedBridge) -> Self {
        *self
            .interaction_bridge
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(bridge);
        self
    }

    pub fn set_interaction_bridge(&self, bridge: Option<SharedBridge>) {
        *self
            .interaction_bridge
            .write()
            .unwrap_or_else(|e| e.into_inner()) = bridge;
    }

    pub fn binding(&self) -> &RuntimeBinding {
        &self.binding
    }

    /// Models from the most recent session-open response (vendor catalog).
    pub fn models(&self) -> &[RuntimeModel] {
        &self.models
    }

    /// Observe a fresh child's whole lifetime, before the initialize request.
    pub fn observe_cancellation(
        mut self,
        register: impl Fn(CancelHandle) -> Box<dyn Send> + Send + 'static,
    ) -> Self {
        self.cancel_observer = Some(Box::new(register));
        self
    }

    pub fn capabilities(&self) -> RuntimeCapabilities {
        capabilities(
            self.handshake.resume,
            self.handshake.system_prompt,
            self.handshake.fork,
            self.binding.option_value("mcp_servers").is_some(),
        )
    }

    pub fn request_cancel(&self) {
        if let Some(process) = &self.process {
            process.request_cancel();
        }
    }

    pub fn cancel_handle(&self) -> Option<CancelHandle> {
        self.process.as_ref().map(JsonLineProcess::cancel_handle)
    }

    pub fn probe_until(&mut self, deadline: Instant) -> RuntimeProbe {
        self.with_request_deadline(deadline, Self::probe)
    }

    /// Open a session bounded by the ACP handshake liveness deadline so a
    /// wedged vendor CLI cannot hang an agent turn indefinitely before
    /// `SupplyHealthLedger` / `FallbackToNative` can take over.
    pub fn open_session_until(
        &mut self,
        deadline: Instant,
        conversation_id: &str,
        workspace: &str,
        metadata: &BTreeMap<String, Value>,
    ) -> Result<RuntimeSession, RuntimeError> {
        self.with_request_deadline(deadline, |runtime| {
            runtime.open_session(conversation_id, workspace, metadata)
        })
    }

    /// Boot the ACP process if needed and resume an existing native session,
    /// bounded by `deadline`. Returns `RuntimeError::Unsupported` if the vendor
    /// CLI did not advertise `session/resume` / `loadSession`, allowing callers
    /// to fall back cleanly to `open_session_until` with a bounded handoff.
    pub fn resume_session_until(
        &mut self,
        deadline: Instant,
        session: &RuntimeSession,
    ) -> Result<RuntimeSession, RuntimeError> {
        self.with_request_deadline(deadline, |runtime| {
            let mut environment = runtime.child_environment();
            let executable =
                find_cli_executable_in_env(runtime.spec, &runtime.binding.executable, &environment)
                    .ok_or_else(|| RuntimeError::unavailable(runtime.missing_issue()))?;
            ensure_executable_dir_in_path(&executable, &mut environment);
            runtime.ensure_ready(&executable, &environment)?;
            runtime.resume(session)
        })
    }

    pub fn offers_agent_authentication(&self, method: &str) -> bool {
        self.handshake.agent_auth_methods.contains(method)
    }

    /// Authenticate only when the CLI advertises the method and requires login.
    /// The protocol acknowledgement must be followed by a usable session.
    pub fn authenticate_and_probe(
        &mut self,
        method: &str,
        connect_timeout: Duration,
        deadline: Instant,
    ) -> RuntimeProbe {
        let connect_deadline = || {
            Instant::now()
                .checked_add(connect_timeout)
                .map_or(deadline, |connect| connect.min(deadline))
        };
        let mut probe = self.probe_until(connect_deadline());
        if probe.state != "login_required" || !self.offers_agent_authentication(method) {
            return probe;
        }
        match self.with_request_deadline(deadline, |runtime| {
            runtime.request("authenticate", json!({"methodId": method}))
        }) {
            Ok(_) => self.probe_until(connect_deadline()),
            Err(RuntimeError::Rpc {
                code: AUTH_REQUIRED,
            }) => probe,
            Err(error) => {
                probe.state = "unavailable".into();
                probe.issue = error.kind().into();
                probe
            }
        }
    }

    /// Send a single attended text prompt in a fresh session using the CLI's
    /// current model, with separate bounds for setup and the entire operation.
    pub fn prompt_once(
        &mut self,
        text: String,
        connect_deadline: Instant,
        deadline: Instant,
    ) -> Result<(RuntimeTurnResult, Vec<RuntimeModel>), RuntimeError> {
        let workspace = self.workspace();
        let request = TurnRequest {
            text,
            model: String::new(),
            workspace: workspace.clone(),
            approval_policy: "never".into(),
            local_images: Vec::new(),
            metadata: BTreeMap::new(),
        };
        request.validate()?;
        let session = self.with_request_deadline(connect_deadline.min(deadline), |runtime| {
            runtime.open_session("", &workspace, &BTreeMap::new())
        })?;
        let result = self.with_request_deadline(deadline, |runtime| {
            runtime.run_turn(&session, &request, &mut |_| {})
        })?;
        Ok((result, self.models.clone()))
    }

    fn with_request_deadline<T>(
        &mut self,
        deadline: Instant,
        operation: impl FnOnce(&mut Self) -> T,
    ) -> T {
        let previous = self.request_deadline.replace(deadline);
        let result = operation(self);
        self.request_deadline = previous;
        result
    }

    pub fn probe(&mut self) -> RuntimeProbe {
        let mut environment = self.child_environment();
        let Some(executable) =
            find_cli_executable_in_env(self.spec, &self.binding.executable, &environment)
        else {
            return RuntimeProbe {
                state: "missing_cli".to_string(),
                driver: self.binding.driver.clone(),
                capabilities: None,
                models: Vec::new(),
                account: BTreeMap::new(),
                issue: self.missing_issue().to_string(),
            };
        };
        ensure_executable_dir_in_path(&executable, &mut environment);
        if let Err(error) = self.ensure_ready(&executable, &environment) {
            return RuntimeProbe {
                state: if matches!(error, RuntimeError::AuthRequired { .. }) {
                    "login_required".to_string()
                } else {
                    "unavailable".to_string()
                },
                driver: self.binding.driver.clone(),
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
                    driver: self.binding.driver.clone(),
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
                driver: self.binding.driver.clone(),
                capabilities: Some(self.capabilities()),
                models: Vec::new(),
                account: BTreeMap::new(),
                issue: error.kind().to_string(),
            },
        }
    }

    fn missing_issue(&self) -> &'static str {
        self.spec.missing_cli_issue
    }

    fn launch_arguments(&self) -> Vec<String> {
        if let Some(Value::Array(custom)) = self.binding.option_value("acp_args") {
            let parsed: Vec<String> = custom
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
            if !parsed.is_empty() {
                return parsed;
            }
        }
        self.spec
            .acp_args
            .iter()
            .map(|arg| (*arg).to_string())
            .collect()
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
                .chain(TOOLCHAIN_ENV_VARS.iter())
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
        let bridge_slot = Arc::clone(&self.interaction_bridge);
        let driver_name = self.binding.driver.clone();
        let handler = Arc::new(move |method: &str, params: &Value| {
            if method != "session/request_permission" {
                let bridge = bridge_slot
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                let Some(bridge) = bridge else {
                    return Err(RuntimeError::protocol("unsupported ACP server request"));
                };
                let req = ExternalInteractionRequest {
                    driver: driver_name.clone(),
                    kind: ExternalInteractionKind::Custom,
                    method: method.to_string(),
                    session_id: params
                        .get("sessionId")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    turn_id: params
                        .get("turnId")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    item_id: params
                        .get("toolCallId")
                        .or_else(|| params.get("itemId"))
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    params: params.clone(),
                };
                return Ok(ServerReply::Deferred(Box::new(move || {
                    match bridge.handle_interaction(&req)? {
                        Some(reply) => Ok(reply),
                        None => Err(RuntimeError::protocol("unsupported ACP server request")),
                    }
                })));
            }
            let summary = BTreeMap::from([
                (
                    "session_id".to_string(),
                    json!(params
                        .get("sessionId")
                        .and_then(Value::as_str)
                        .unwrap_or_default()),
                ),
                (
                    "tool_call_id".to_string(),
                    json!(params
                        .get("toolCall")
                        .and_then(|tool| tool.get("toolCallId"))
                        .and_then(Value::as_str)
                        .unwrap_or_default()),
                ),
                (
                    "title".to_string(),
                    json!(params
                        .get("toolCall")
                        .and_then(|tool| tool.get("title"))
                        .and_then(Value::as_str)
                        .unwrap_or_default()),
                ),
            ]);
            let mut descriptors = Vec::new();
            let mut responses = BTreeMap::new();
            let cancelled_response = json!({"outcome": {"outcome": "cancelled"}});
            let mut allow = cancelled_response.clone();
            let mut allow_for_session = cancelled_response.clone();
            let mut deny = cancelled_response.clone();
            if let Some(options) = params.get("options").and_then(Value::as_array) {
                for option in options {
                    let Some(option_id) = option.get("optionId").and_then(Value::as_str) else {
                        continue;
                    };
                    let kind = option
                        .get("kind")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let response = json!({
                        "outcome": {"outcome": "selected", "optionId": option_id}
                    });
                    descriptors.push(json!({
                        "option_id": option_id,
                        "kind": kind,
                        "name": option.get("name").and_then(Value::as_str).unwrap_or_default(),
                    }));
                    responses.insert(option_id.to_string(), response.clone());
                    match kind {
                        "allow_once" => allow = response,
                        "allow_always" => allow_for_session = response,
                        "reject_once" => deny = response,
                        "reject_always" if deny == cancelled_response => deny = response,
                        _ => {}
                    }
                }
            }
            Ok(ServerReply::Approval(Box::new(
                ApprovalSpec::new(method, allow, allow_for_session, deny, cancelled_response)
                    .with_summary(summary)
                    .with_options(descriptors, responses),
            )))
        });
        let arguments = self.launch_arguments();
        let process = JsonLineProcess::spawn(
            executable.to_str().unwrap_or_default(),
            &arguments,
            &cwd,
            Some(environment),
            Some("2.0"),
            Some(handler),
            ApprovalMode::from_option(self.binding.option_string("approval_mode").as_deref()),
        )?;
        if let Some(register) = &self.cancel_observer {
            self.cancel_registration = Some(register(process.lifetime_cancel_handle()));
        }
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
        let result = self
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
        self.handshake = Handshake {
            resume: agent
                .get("loadSession")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                || agent
                    .get("load_session")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                || sessions.get("resume").is_some(),
            fork: sessions.get("fork").is_some(),
            list: sessions.get("list").is_some(),
            delete: sessions.get("delete").is_some(),
            logout: agent
                .get("auth")
                .and_then(|auth| auth.get("logout"))
                .is_some(),
            agent_auth_methods: result
                .get("authMethods")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter(|method| {
                    method
                        .get("type")
                        .and_then(Value::as_str)
                        .unwrap_or("agent")
                        == "agent"
                })
                .filter_map(|method| method.get("id").and_then(Value::as_str))
                .map(str::to_owned)
                .collect(),
            system_prompt: agent
                .get("_meta")
                .and_then(|meta| meta.get("antigravity"))
                .and_then(|antigravity| antigravity.get("systemPrompt"))
                .and_then(|prompt| prompt.get("append"))
                .and_then(Value::as_bool)
                .unwrap_or(false),
        };
        self.initialized = true;
        Ok(())
    }

    /// End the CLI-owned account session through its advertised ACP capability.
    pub fn logout(&mut self, timeout: Duration) -> Result<(), RuntimeError> {
        let mut environment = self.child_environment();
        let executable =
            find_cli_executable_in_env(self.spec, &self.binding.executable, &environment)
                .ok_or_else(|| RuntimeError::unavailable(self.missing_issue()))?;
        ensure_executable_dir_in_path(&executable, &mut environment);
        let deadline = || {
            Instant::now()
                .checked_add(timeout)
                .ok_or_else(|| RuntimeError::invalid("ACP request deadline is out of range"))
        };
        self.with_request_deadline(deadline()?, |runtime| {
            runtime.ensure_ready(&executable, &environment)
        })?;
        if !self.handshake.logout {
            return Err(RuntimeError::unsupported("acp_logout"));
        }
        let result =
            self.with_request_deadline(deadline()?, |runtime| runtime.request("logout", json!({})));
        match result {
            Ok(_)
            | Err(RuntimeError::Rpc {
                code: AUTH_REQUIRED,
            }) => Ok(()),
            Err(error) => Err(error),
        }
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
        let mut environment = self.child_environment();
        let executable =
            find_cli_executable_in_env(self.spec, &self.binding.executable, &environment)
                .ok_or_else(|| RuntimeError::unavailable(self.missing_issue()))?;
        ensure_executable_dir_in_path(&executable, &mut environment);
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
        let mut params = json!({"cwd": cwd});
        match self.binding.option_value("mcp_servers") {
            Some(Value::Array(rows)) => params["mcpServers"] = Value::Array(rows.clone()),
            Some(_) => return Err(RuntimeError::invalid("mcp_servers must be an array")),
            None => params["mcpServers"] = json!([]),
        }
        if let Some(system_prompt) = metadata.get("system_prompt").and_then(Value::as_str) {
            if self.handshake.system_prompt && !system_prompt.trim().is_empty() {
                params["_meta"] = json!({
                    "antigravity": {"systemPrompt": {"append": system_prompt}}
                });
            }
        }
        let result = match self.request("session/new", params) {
            Ok(result) => result,
            Err(RuntimeError::Rpc { code }) if code == AUTH_REQUIRED => {
                return Err(RuntimeError::AuthRequired {
                    kind: self
                        .missing_issue()
                        .replace("_cli_missing", "_login_required"),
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
        let (models, via_config_option) = parse_models_with_source(&result);
        self.models = models;
        self.update_model_select_mode(via_config_option);
        if let Some(current) = parse_current_model(&result) {
            self.current_model.insert(session_id.clone(), current);
        }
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

    fn update_model_select_mode(&mut self, catalog_used_config_option: bool) {
        self.model_select_via_config_option = match self.spec.acp_model_select {
            AcpModelSelectMethod::SetConfigOption => true,
            AcpModelSelectMethod::SetModel => false,
            AcpModelSelectMethod::Auto => catalog_used_config_option,
        };
    }

    fn select_model_if_needed(
        &mut self,
        session_id: &str,
        requested_model: &str,
    ) -> Result<(), RuntimeError> {
        let model_id = requested_model.trim();
        if model_id.is_empty() {
            return Ok(());
        }
        if self.current_model.get(session_id).map(String::as_str) == Some(model_id) {
            return Ok(());
        }
        if self.model_select_via_config_option {
            self.request(
                "session/set_config_option",
                json!({
                    "sessionId": session_id,
                    "configId": "model",
                    "value": model_id,
                }),
            )?;
        } else {
            self.request(
                "session/set_model",
                json!({
                    "sessionId": session_id,
                    "modelId": model_id,
                }),
            )?;
        }
        self.current_model
            .insert(session_id.to_string(), model_id.to_string());
        Ok(())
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
        let auth_kind = self
            .missing_issue()
            .replace("_cli_missing", "_login_required");
        if let Err(error) =
            self.select_model_if_needed(&session.external_session_id, &request.model)
        {
            return Err(match error {
                RuntimeError::Rpc { code } if code == AUTH_REQUIRED => {
                    RuntimeError::AuthRequired { kind: auth_kind }
                }
                other => other,
            });
        }
        self.sequence = 0;
        let turn_id = format!("{}:{}", session.external_session_id, self.sequence + 1);
        let mut text = String::new();
        let mut sequence = 0u64;
        let mut latest_usage: Option<RuntimeUsage> = None;
        let process = self
            .process
            .as_ref()
            .ok_or_else(|| RuntimeError::unavailable("agent_cli_closed"))?;
        let result = match process.request_streaming_with_deadline(
            "session/prompt",
            json!({
                "sessionId": session.external_session_id,
                "prompt": [{"type": "text", "text": request.text}],
            }),
            self.request_deadline,
            &mut |message| match message {
                Incoming::Notification(value) => notification(
                    &value,
                    &session.external_session_id,
                    &turn_id,
                    &mut text,
                    &mut sequence,
                    &mut latest_usage,
                    events,
                ),
                Incoming::Approval(approval) => {
                    sequence += 1;
                    events(
                        &RuntimeEvent::new(EventKind::ApprovalRequested, &turn_id, sequence)
                            .with_payload(approval.payload()),
                    );
                }
                _ => {}
            },
        ) {
            Ok(result) => result,
            Err(RuntimeError::Cancelled) => {
                if self.request_deadline.is_none() {
                    let _ = process.notify(
                        "session/cancel",
                        Some(json!({"sessionId": session.external_session_id})),
                    );
                }
                return Ok(cancelled_result(session, &turn_id));
            }
            Err(RuntimeError::Rpc { code }) if code == AUTH_REQUIRED => {
                return Err(RuntimeError::AuthRequired { kind: auth_kind });
            }
            Err(error) => return Err(error),
        };
        self.sequence = sequence;
        let stop_reason = result
            .get("stopReason")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let usage = parse_usage(&result).or(latest_usage);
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
            "max_tokens" | "max_turn_requests" if !text.is_empty() => {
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
                    metadata: BTreeMap::from([("stop_reason".into(), json!(stop_reason))]),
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
            "refusal" if text.is_empty() => Err(RuntimeError::unavailable("content_filter")),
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

    fn request(&self, method: &str, params: Value) -> Result<Value, RuntimeError> {
        let process = self
            .process
            .as_ref()
            .ok_or_else(|| RuntimeError::unavailable("agent_cli_closed"))?;
        match self.request_deadline {
            Some(deadline) => process.request_until(method, params, deadline),
            None => process.request(method, params),
        }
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
        let mut params = json!({
            "sessionId": session.external_session_id,
            "cwd": cwd,
        });
        match self.binding.option_value("mcp_servers") {
            Some(Value::Array(rows)) => params["mcpServers"] = Value::Array(rows.clone()),
            Some(_) => return Err(RuntimeError::invalid("mcp_servers must be an array")),
            None => params["mcpServers"] = json!([]),
        }
        let result = self.request("session/resume", params)?;
        let session_id = result
            .get("sessionId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .unwrap_or(&session.external_session_id)
            .to_string();
        let (models, via_config_option) = parse_models_with_source(&result);
        self.models = models;
        self.update_model_select_mode(via_config_option);
        if let Some(current) = parse_current_model(&result) {
            self.current_model.insert(session_id.clone(), current);
        }
        Ok(RuntimeSession {
            external_session_id: session_id,
            ..session.clone()
        })
    }

    pub fn fork(&mut self, session: &RuntimeSession) -> Result<RuntimeSession, RuntimeError> {
        self.capabilities().require("supports_native_fork")?;
        let cwd = session
            .metadata
            .get("cwd")
            .and_then(Value::as_str)
            .unwrap_or(&session.workspace_id);
        let result = self.request(
            "session/fork",
            json!({"sessionId": session.external_session_id, "cwd": cwd}),
        )?;
        let session_id = result
            .get("sessionId")
            .or_else(|| {
                result
                    .get("session")
                    .and_then(|session| session.get("sessionId"))
            })
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| RuntimeError::protocol("ACP agent did not return a forked session"))?;
        Ok(RuntimeSession {
            external_session_id: session_id.to_string(),
            generation: session.generation + 1,
            ..session.clone()
        })
    }

    pub fn list_sessions(&mut self) -> Result<Value, RuntimeError> {
        if !self.handshake.list {
            return Err(RuntimeError::unsupported("session/list"));
        }
        self.request("session/list", json!({}))
    }

    pub fn delete_session(&mut self, session: &RuntimeSession) -> Result<(), RuntimeError> {
        if !self.handshake.delete {
            return Err(RuntimeError::unsupported("session/delete"));
        }
        self.request(
            "session/delete",
            json!({"sessionId": session.external_session_id}),
        )
        .map(|_| ())
    }

    pub fn compact(&mut self, _session: &RuntimeSession) -> Result<bool, RuntimeError> {
        self.capabilities().require("supports_native_compaction")?;
        Ok(false)
    }

    pub fn close_session(&mut self, session: &RuntimeSession) -> Result<(), RuntimeError> {
        self.current_model.remove(&session.external_session_id);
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
        self.current_model.clear();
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

fn notification(
    message: &Value,
    session_id: &str,
    turn_id: &str,
    text: &mut String,
    sequence: &mut u64,
    latest_usage: &mut Option<RuntimeUsage>,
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
            let chunk = update
                .get("content")
                .and_then(|content| content.get("text"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            let event = RuntimeEvent::new(EventKind::Reasoning, turn_id, *sequence);
            if chunk.is_empty() {
                events(&event);
            } else {
                events(&event.with_payload(json!({"text": chunk})));
            }
        }
        Some(kind @ ("tool_call" | "tool_call_update")) => {
            let mut payload = Map::new();
            payload.insert("session_update".into(), json!(kind));
            payload.insert(
                "tool_call_id".into(),
                json!(update
                    .get("toolCallId")
                    .and_then(Value::as_str)
                    .unwrap_or_default()),
            );
            payload.insert(
                "title".into(),
                json!(update
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or_default()),
            );
            payload.insert(
                "status".into(),
                json!(update
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or_default()),
            );
            for (field, key) in [
                ("tool_name", "name"),
                ("tool_name", "tool_name"),
                ("kind", "kind"),
            ] {
                if let Some(value) = update.get(key).and_then(Value::as_str) {
                    if !value.trim().is_empty() {
                        payload
                            .entry(field.to_owned())
                            .or_insert_with(|| json!(value));
                    }
                }
            }
            for (field, key) in [
                ("raw_input", "rawInput"),
                ("raw_output", "rawOutput"),
                ("content", "content"),
            ] {
                if let Some(value) = update.get(key).filter(|value| !value.is_null()) {
                    payload.insert(field.to_owned(), value.clone());
                }
            }
            events(
                &RuntimeEvent::new(EventKind::ToolCall, turn_id, *sequence)
                    .with_payload(Value::Object(payload)),
            );
        }
        Some("plan") => {
            events(&RuntimeEvent::new(EventKind::Plan, turn_id, *sequence));
        }
        Some("usage_update") => {
            if let Some(parsed) = parse_usage(update) {
                *latest_usage = Some(parsed);
            }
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

fn parse_current_model(result: &Value) -> Option<String> {
    if let Some(current) = result
        .get("models")
        .and_then(|models| models.get("currentModelId"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
    {
        return Some(current.to_string());
    }
    if let Some(options) = result.get("configOptions").and_then(Value::as_array) {
        for option in options {
            let is_model = option.get("id").and_then(Value::as_str) == Some("model")
                || option.get("category").and_then(Value::as_str) == Some("model");
            if !is_model {
                continue;
            }
            if let Some(current) = option
                .get("currentValue")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
            {
                return Some(current.to_string());
            }
        }
    }
    None
}

#[cfg(test)]
fn parse_models(result: &Value) -> Vec<RuntimeModel> {
    parse_models_with_source(result).0
}

/// Returns `(models, came_from_config_options)` so generic ACP drivers using
/// [`AcpModelSelectMethod::Auto`] pick `session/set_config_option` vs
/// `session/set_model` strictly from protocol evidence.
fn parse_models_with_source(result: &Value) -> (Vec<RuntimeModel>, bool) {
    if let Some(rows) = result
        .get("models")
        .and_then(|models| models.get("availableModels"))
        .and_then(Value::as_array)
    {
        let models: Vec<RuntimeModel> = rows
            .iter()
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
            .collect();
        if !models.is_empty() {
            return (models, false);
        }
    }
    // OpenCode and generic ACP v1 agents may expose models via `configOptions`;
    // the model selector is the authoritative catalog for this session.
    let Some(options) = result.get("configOptions").and_then(Value::as_array) else {
        return (Vec::new(), false);
    };
    let Some(selector) = options.iter().find(|option| {
        option.get("id").and_then(Value::as_str) == Some("model")
            || option.get("category").and_then(Value::as_str) == Some("model")
    }) else {
        return (Vec::new(), false);
    };
    let current = selector
        .get("currentValue")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let mut flattened = Vec::new();
    let Some(choices) = selector.get("options").and_then(Value::as_array) else {
        return (flattened, true);
    };
    let push_choice = |choice: &Value, out: &mut Vec<RuntimeModel>| {
        if let Some(id) = choice.get("value").and_then(Value::as_str) {
            out.push(RuntimeModel {
                id: id.to_string(),
                name: choice
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or(id)
                    .to_string(),
                is_default: id == current,
                hidden: false,
            });
        }
    };
    for choice in choices {
        if let Some(grouped) = choice.get("options").and_then(Value::as_array) {
            for item in grouped {
                push_choice(item, &mut flattened);
            }
        } else {
            push_choice(choice, &mut flattened);
        }
    }
    (flattened, true)
}

fn parse_usage(result: &Value) -> Option<RuntimeUsage> {
    let usage = result.get("usage").unwrap_or(result);
    let number = |name: &str| usage.get(name).and_then(Value::as_u64);
    let cost_usd = usage
        .get("cost")
        .and_then(|c| {
            c.get("amount")
                .and_then(Value::as_f64)
                .or_else(|| c.as_f64())
        })
        .or_else(|| usage.get("costUsd").and_then(Value::as_f64));
    let usage = RuntimeUsage {
        input_tokens: number("inputTokens").or_else(|| number("input_tokens")),
        output_tokens: number("outputTokens").or_else(|| number("output_tokens")),
        total_tokens: number("totalTokens")
            .or_else(|| number("total_tokens"))
            .or_else(|| number("used")),
        cached_input_tokens: number("cachedReadTokens").or_else(|| number("cached_input_tokens")),
        reasoning_output_tokens: number("thoughtTokens")
            .or_else(|| number("reasoning_output_tokens")),
        cost_usd,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::approval::ApprovalDecision;
    use std::io::Write;
    use std::process::{Command, Stdio};

    #[cfg(unix)]
    fn write_mock_acp(dir: &Path, name: &str, body: &str) -> PathBuf {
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
            .expect("spawn /bin/sh to write mock acp script");
        {
            let mut stdin = child.stdin.take().expect("script writer stdin");
            stdin
                .write_all(content.as_bytes())
                .expect("write mock acp script bytes");
        }
        let output = child.wait_with_output().expect("wait for script writer");
        assert!(
            output.status.success(),
            "failed to materialize mock acp script {}: {}",
            script.display(),
            String::from_utf8_lossy(&output.stderr)
        );
        script
    }

    fn make_binding(
        driver: &str,
        executable: &Path,
        cwd: &Path,
        options: BTreeMap<String, Value>,
    ) -> RuntimeBinding {
        RuntimeBinding {
            runtime_instance_id: "acp-test".into(),
            driver: driver.into(),
            environment_id: "local".into(),
            executable: executable.to_string_lossy().into_owned(),
            cwd: cwd.to_string_lossy().into_owned(),
            model_provider: String::new(),
            options,
        }
    }

    #[test]
    fn constructor_and_pure_parsers_cover_available_models_config_options_and_usage() {
        let bad = AcpRuntime::new(RuntimeBinding {
            runtime_instance_id: "acp-1".into(),
            driver: "codex_app_server".into(),
            environment_id: "local".into(),
            executable: String::new(),
            cwd: String::new(),
            model_provider: String::new(),
            options: BTreeMap::new(),
        });
        assert_eq!(
            bad.err(),
            Some(RuntimeError::invalid(
                "expected an ACP external runtime driver"
            ))
        );

        let avail = json!({
            "models": {
                "currentModelId": "m-2",
                "availableModels": [
                    {"modelId": "m-1", "name": "Model One"},
                    {"modelId": "m-2"}
                ]
            }
        });
        assert_eq!(parse_current_model(&avail).as_deref(), Some("m-2"));
        let models = parse_models(&avail);
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].id, "m-1");
        assert_eq!(models[0].name, "Model One");
        assert_eq!(models[1].id, "m-2");
        assert_eq!(models[1].name, "m-2");

        // Grouped configOptions catalog marks currentValue as default.
        let grouped = json!({
            "configOptions": [{
                "id": "model",
                "category": "model",
                "currentValue": "grp/b",
                "options": [
                    {"label": "Group 1", "options": [{"value": "grp/a", "name": "A"}, {"value": "grp/b", "name": "B"}]},
                    {"value": "flat/c", "name": "C"}
                ]
            }]
        });
        assert_eq!(parse_current_model(&grouped).as_deref(), Some("grp/b"));
        let g_models = parse_models(&grouped);
        assert_eq!(g_models.len(), 3);
        assert!(!g_models[0].is_default);
        assert!(g_models[1].is_default);
        assert_eq!(g_models[2].id, "flat/c");

        // parse_usage supports camelCase, snake_case, nested cost.amount, and rejects empty.
        assert_eq!(parse_usage(&json!({"usage": {}})), None);
        let u1 = parse_usage(&json!({
            "usage": {
                "inputTokens": 11,
                "outputTokens": 7,
                "totalTokens": 18,
                "cachedReadTokens": 4,
                "thoughtTokens": 3,
                "cost": {"amount": 0.002}
            }
        }))
        .unwrap();
        assert_eq!(u1.input_tokens, Some(11));
        assert_eq!(u1.output_tokens, Some(7));
        assert_eq!(u1.total_tokens, Some(18));
        assert_eq!(u1.cached_input_tokens, Some(4));
        assert_eq!(u1.reasoning_output_tokens, Some(3));
        assert_eq!(u1.cost_usd, Some(0.002));

        let u2 = parse_usage(&json!({
            "used": 99,
            "costUsd": 0.05
        }))
        .unwrap();
        assert_eq!(u2.total_tokens, Some(99));
        assert_eq!(u2.cost_usd, Some(0.05));
    }

    #[test]
    fn probe_reports_driver_specific_missing_cli_issue() {
        let dir = tempfile::tempdir().unwrap();
        let mut agy = AcpRuntime::new(make_binding(
            DRIVER,
            &dir.path().join("missing-agy"),
            dir.path(),
            BTreeMap::new(),
        ))
        .unwrap();
        let p_agy = agy.probe();
        assert_eq!(p_agy.state, "missing_cli");
        assert_eq!(p_agy.issue, "antigravity_cli_missing");

        let mut oc = AcpRuntime::new(make_binding(
            OPENCODE_DRIVER,
            &dir.path().join("missing-opencode"),
            dir.path(),
            BTreeMap::new(),
        ))
        .unwrap();
        let p_oc = oc.probe();
        assert_eq!(p_oc.state, "missing_cli");
        assert_eq!(p_oc.issue, "opencode_cli_missing");
    }

    #[cfg(unix)]
    #[test]
    fn full_acp_lifecycle_probe_open_resume_fork_model_select_streaming_delete_logout_and_close() {
        let dir = tempfile::tempdir().unwrap();
        let log_file = dir.path().join("acp-requests.jsonl");
        let script = write_mock_acp(
            dir.path(),
            "fake-acp-full.sh",
            &format!(
                r#"while IFS= read -r line; do
    printf '%s\n' "$line" >> "{log}"
    id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
    case "$line" in
        *'"method":"initialize"'*)
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{"protocolVersion":1,"agentCapabilities":{{"loadSession":true,"sessionCapabilities":{{"resume":{{}},"fork":{{}},"list":{{}},"delete":{{}}}},"auth":{{"logout":{{}}}},"_meta":{{"antigravity":{{"systemPrompt":{{"append":true}}}}}}}},"authMethods":[{{"id":"google-oauth","type":"agent"}}]}}}}\n' "$id"
            ;;
        *'"method":"session/new"'*)
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{"sessionId":"s-1","models":{{"currentModelId":"m-1","availableModels":[{{"modelId":"m-1","name":"M1"}},{{"modelId":"m-2","name":"M2"}}]}} }}}}\n' "$id"
            ;;
        *'"method":"session/set_model"'*)
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{}}}}\n' "$id"
            ;;
        *'"method":"session/resume"'*)
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{"sessionId":"s-1","models":{{"currentModelId":"m-2","availableModels":[{{"modelId":"m-1","name":"M1"}},{{"modelId":"m-2","name":"M2"}}]}} }}}}\n' "$id"
            ;;
        *'"method":"session/fork"'*)
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{"session":{{"sessionId":"s-fork-2"}}}}}}\n' "$id"
            ;;
        *'"method":"session/list"'*)
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{"sessions":[{{"sessionId":"s-1"}}]}}}}\n' "$id"
            ;;
        *'"method":"session/delete"'*)
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{}}}}\n' "$id"
            ;;
        *'"method":"session/close"'*)
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{}}}}\n' "$id"
            ;;
        *'"method":"logout"'*)
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{}}}}\n' "$id"
            ;;
        *'"method":"session/prompt"'*)
            case "$line" in
                *'"text":"max-with-text"'*)
                    printf '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"s-1","update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":"partial"}}}}}}}}\n'
                    printf '{{"jsonrpc":"2.0","id":%s,"result":{{"stopReason":"max_tokens"}}}}\n' "$id"
                    ;;
                *'"text":"max-empty"'*)
                    printf '{{"jsonrpc":"2.0","id":%s,"result":{{"stopReason":"max_tokens"}}}}\n' "$id"
                    ;;
                *'"text":"server-cancel"'*)
                    printf '{{"jsonrpc":"2.0","id":%s,"result":{{"stopReason":"cancelled"}}}}\n' "$id"
                    ;;
                *)
                    # Cross-session update must be ignored.
                    printf '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"s-other","update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":"LEAK"}}}}}}}}\n'
                    printf '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"s-1","update":{{"sessionUpdate":"agent_thought_chunk","content":{{"type":"text","text":"thinking"}}}}}}}}\n'
                    printf '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"s-1","update":{{"sessionUpdate":"plan"}}}}}}\n'
                    printf '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"s-1","update":{{"sessionUpdate":"tool_call","toolCallId":"tc-1","title":"read","status":"running"}}}}}}\n'
                    printf '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"s-1","update":{{"sessionUpdate":"tool_call_update","toolCallId":"tc-1","title":"read","status":"completed"}}}}}}\n'
                    printf '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"s-1","update":{{"sessionUpdate":"current_mode_update"}}}}}}\n'
                    printf '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"s-1","update":{{"sessionUpdate":"usage_update","inputTokens":20,"outputTokens":5,"totalTokens":25}}}}}}\n'
                    printf '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"s-1","update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":"hello acp"}}}}}}}}\n'
                    printf '{{"jsonrpc":"2.0","id":%s,"result":{{"stopReason":"end_turn"}}}}\n' "$id"
                    ;;
            esac
            ;;
    esac
done"#,
                log = log_file.display()
            ),
        );

        let mut rt = AcpRuntime::new(make_binding(
            DRIVER,
            &script,
            dir.path(),
            BTreeMap::from([("mcp_servers".into(), json!([]))]),
        ))
        .unwrap();

        let probe = rt.probe();
        assert_eq!(probe.state, "ready");
        assert_eq!(probe.models.len(), 2);
        let caps = probe.capabilities.unwrap();
        assert!(caps.supports_native_resume);
        assert!(caps.supports_native_fork);
        assert!(caps.supports_system_prompt);
        assert!(caps.supports_mcp);
        assert!(!caps.supports_native_compaction);
        assert!(rt.offers_agent_authentication("google-oauth"));
        assert!(!rt.offers_agent_authentication("other"));

        let session = rt
            .open_session(
                "conv-1",
                dir.path().to_str().unwrap(),
                &BTreeMap::from([("system_prompt".into(), json!("Keep replies short."))]),
            )
            .unwrap();
        assert_eq!(session.external_session_id, "s-1");

        // Switching to m-2 calls session/set_model; streaming captures all update kinds + usage_update fallback.
        let mut events = Vec::new();
        let req = TurnRequest {
            text: "hi".into(),
            model: "m-2".into(),
            workspace: dir.path().to_string_lossy().into_owned(),
            approval_policy: "never".into(),
            local_images: Vec::new(),
            metadata: BTreeMap::new(),
        };
        let res = rt
            .run_turn(&session, &req, &mut |ev| events.push(ev.clone()))
            .unwrap();
        assert_eq!(res.status, TurnStatus::Completed);
        assert_eq!(res.text, "hello acp");
        assert_eq!(res.usage.as_ref().and_then(|u| u.total_tokens), Some(25));
        let kinds: Vec<EventKind> = events.iter().map(|e| e.kind).collect();
        assert_eq!(
            kinds,
            vec![
                EventKind::Reasoning,
                EventKind::Plan,
                EventKind::ToolCall,
                EventKind::ToolCall,
                EventKind::Warning,
                EventKind::AgentMessageDelta,
                EventKind::TurnCompleted,
            ]
        );

        // max_tokens with text -> Completed with stop_reason metadata; empty -> Failed; cancelled -> Cancelled.
        let max_ok = rt
            .run_turn(
                &session,
                &TurnRequest {
                    text: "max-with-text".into(),
                    ..req.clone()
                },
                &mut |_| {},
            )
            .unwrap();
        assert_eq!(max_ok.status, TurnStatus::Completed);
        assert_eq!(max_ok.text, "partial");
        assert_eq!(
            max_ok.metadata.get("stop_reason"),
            Some(&json!("max_tokens"))
        );

        let max_fail = rt
            .run_turn(
                &session,
                &TurnRequest {
                    text: "max-empty".into(),
                    ..req.clone()
                },
                &mut |_| {},
            )
            .unwrap();
        assert_eq!(max_fail.status, TurnStatus::Failed);
        assert_eq!(max_fail.error, "ACP turn stopped: max_tokens");

        let srv_cancel = rt
            .run_turn(
                &session,
                &TurnRequest {
                    text: "server-cancel".into(),
                    ..req.clone()
                },
                &mut |_| {},
            )
            .unwrap();
        assert_eq!(srv_cancel.status, TurnStatus::Cancelled);

        // Resume, fork (nested session.sessionId + generation increment), list, delete, compact refusal, logout, close.
        let resumed = rt.resume(&session).unwrap();
        assert_eq!(resumed.external_session_id, "s-1");
        let forked = rt.fork(&session).unwrap();
        assert_eq!(forked.external_session_id, "s-fork-2");
        assert_eq!(forked.generation, 2);
        assert_eq!(
            rt.list_sessions(),
            Ok(json!({"sessions": [{"sessionId": "s-1"}]}))
        );
        assert_eq!(rt.delete_session(&session), Ok(()));
        assert_eq!(
            rt.compact(&session),
            Err(RuntimeError::unsupported("supports_native_compaction"))
        );
        assert_eq!(rt.logout(Duration::from_secs(5)), Ok(()));
        assert_eq!(rt.close_session(&session), Ok(()));
        rt.close();

        let recorded = std::fs::read_to_string(&log_file).unwrap();
        assert!(recorded.contains("\"systemPrompt\":{\"append\":\"Keep replies short.\"}"));
        assert!(recorded.contains("\"method\":\"session/set_model\""));
        assert!(recorded.contains("\"modelId\":\"m-2\""));
        assert!(recorded.contains("\"method\":\"logout\""));
    }

    #[cfg(unix)]
    #[test]
    fn auth_required_authenticate_and_probe_and_missing_capabilities_behave_per_contract() {
        let dir = tempfile::tempdir().unwrap();
        let auth_flag = dir.path().join("authed");
        let auth_script = write_mock_acp(
            dir.path(),
            "fake-acp-auth.sh",
            &format!(
                r#"while IFS= read -r line; do
    id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
    case "$line" in
        *'"method":"initialize"'*)
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{"protocolVersion":1,"agentCapabilities":{{}},"authMethods":[{{"id":"google-agent","type":"agent"}},{{"id":"browser-only","type":"browser"}}]}}}}\n' "$id"
            ;;
        *'"method":"session/new"'*)
            if [ -f "{flag}" ]; then
                printf '{{"jsonrpc":"2.0","id":%s,"result":{{"sessionId":"s-authed","models":{{"availableModels":[{{"modelId":"m-auth","name":"AuthModel"}}]}} }}}}\n' "$id"
            else
                printf '{{"jsonrpc":"2.0","id":%s,"error":{{"code":-32000,"message":"login required"}}}}\n' "$id"
            fi
            ;;
        *'"method":"authenticate"'*)
            : > "{flag}"
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{}}}}\n' "$id"
            ;;
        *'"method":"session/close"'*)
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{}}}}\n' "$id"
            ;;
    esac
done"#,
                flag = auth_flag.display()
            ),
        );

        let mut rt = AcpRuntime::new(make_binding(
            DRIVER,
            &auth_script,
            dir.path(),
            BTreeMap::new(),
        ))
        .unwrap();
        let p0 = rt.probe();
        assert_eq!(p0.state, "login_required");
        assert_eq!(p0.issue, "runtime_auth_required");
        assert!(rt.offers_agent_authentication("google-agent"));
        assert!(!rt.offers_agent_authentication("browser-only"));

        // Unadvertised method returns login_required without calling authenticate.
        let p_skip = rt.authenticate_and_probe(
            "browser-only",
            Duration::from_secs(5),
            Instant::now() + Duration::from_secs(5),
        );
        assert_eq!(p_skip.state, "login_required");
        assert!(!auth_flag.exists());

        // Advertised method authenticates and re-probes into ready.
        let p_ready = rt.authenticate_and_probe(
            "google-agent",
            Duration::from_secs(5),
            Instant::now() + Duration::from_secs(5),
        );
        assert_eq!(p_ready.state, "ready");
        assert_eq!(p_ready.models.len(), 1);
        assert_eq!(p_ready.models[0].id, "m-auth");

        // Capabilities omitted from handshake refuse resume/fork/list/delete/logout cleanly.
        let session = rt
            .open_session("conv-a", dir.path().to_str().unwrap(), &BTreeMap::new())
            .unwrap();
        assert_eq!(
            rt.resume(&session),
            Err(RuntimeError::unsupported("supports_native_resume"))
        );
        assert_eq!(
            rt.fork(&session),
            Err(RuntimeError::unsupported("supports_native_fork"))
        );
        assert_eq!(
            rt.list_sessions(),
            Err(RuntimeError::unsupported("session/list"))
        );
        assert_eq!(
            rt.delete_session(&session),
            Err(RuntimeError::unsupported("session/delete"))
        );
        assert_eq!(
            rt.logout(Duration::from_secs(5)),
            Err(RuntimeError::unsupported("acp_logout"))
        );
        rt.close();

        // Unsupported protocolVersion fails initialize cleanly.
        let bad_proto = write_mock_acp(
            dir.path(),
            "bad-proto.sh",
            r#"IFS= read -r line
id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":99,"agentCapabilities":{}}}\n' "$id""#,
        );
        let mut rt_bad = AcpRuntime::new(make_binding(
            DRIVER,
            &bad_proto,
            dir.path(),
            BTreeMap::new(),
        ))
        .unwrap();
        let p_bad = rt_bad.probe();
        assert_eq!(p_bad.state, "unavailable");
        assert_eq!(p_bad.issue, "runtime_protocol_error");
        rt_bad.close();

        // Invalid mcp_servers (non-array) fails open_session with RuntimeError::InvalidInput.
        let mut rt_mcp = AcpRuntime::new(make_binding(
            DRIVER,
            &auth_script,
            dir.path(),
            BTreeMap::from([("mcp_servers".into(), json!({"not": "an array"}))]),
        ))
        .unwrap();
        assert_eq!(
            rt_mcp.open_session("c", dir.path().to_str().unwrap(), &BTreeMap::new()),
            Err(RuntimeError::invalid("mcp_servers must be an array"))
        );
        rt_mcp.close();
    }

    #[cfg(unix)]
    #[test]
    fn permission_forwarding_and_client_cancellation_send_expected_acp_frames() {
        let dir = tempfile::tempdir().unwrap();
        let cancel_log = dir.path().join("cancel.log");
        let perm_script = write_mock_acp(
            dir.path(),
            "fake-acp-perm.sh",
            &format!(
                r#"prompt_id=""
while IFS= read -r line; do
    id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
    case "$line" in
        *'"method":"initialize"'*)
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{"protocolVersion":1,"agentCapabilities":{{}}}}}}\n' "$id"
            ;;
        *'"method":"session/new"'*)
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{"sessionId":"s-p"}}}}\n' "$id"
            ;;
        *'"method":"session/prompt"'*)
            prompt_id="$id"
            case "$line" in
                *'"text":"cancel-me"'*)
                    printf '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"s-p","update":{{"sessionUpdate":"plan"}}}}}}\n'
                    ;;
                *)
                    printf '{{"jsonrpc":"2.0","id":801,"method":"session/request_permission","params":{{"sessionId":"s-p","toolCall":{{"toolCallId":"tc-9","title":"bash"}},"options":[{{"optionId":"opt-allow","kind":"allow_once","name":"Allow once"}},{{"optionId":"opt-always","kind":"allow_always","name":"Always"}},{{"optionId":"opt-deny","kind":"reject_once","name":"Deny"}}]}}}}\n'
                    ;;
            esac
            ;;
        *'"id":801'*)
            opt=$(printf '%s' "$line" | sed -n 's/.*"optionId":"\([^"]*\)".*/\1/p')
            printf '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"s-p","update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":"chosen=%s"}}}}}}}}\n' "$opt"
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{"stopReason":"end_turn"}}}}\n' "$prompt_id"
            ;;
        *'"method":"session/cancel"'*)
            printf '%s\n' "$line" > "{}"
            ;;
    esac
done"#,
                cancel_log.display()
            ),
        );

        let mut rt = AcpRuntime::new(make_binding(
            OPENCODE_DRIVER,
            &perm_script,
            dir.path(),
            BTreeMap::from([("approval_mode".into(), json!("forward"))]),
        ))
        .unwrap();
        let session = rt
            .open_session("conv-p", dir.path().to_str().unwrap(), &BTreeMap::new())
            .unwrap();
        let handle = rt.cancel_handle().expect("cancel handle");
        let req = TurnRequest {
            text: "need approval".into(),
            model: String::new(),
            workspace: dir.path().to_string_lossy().into_owned(),
            approval_policy: "on-request".into(),
            local_images: Vec::new(),
            metadata: BTreeMap::new(),
        };
        let res = rt
            .run_turn(&session, &req, &mut |ev| {
                if ev.kind == EventKind::ApprovalRequested {
                    assert_eq!(ev.payload["method"], json!("session/request_permission"));
                    assert_eq!(ev.payload["summary"]["tool_call_id"], json!("tc-9"));
                    let aid = ev.payload["approval_id"].as_u64().unwrap();
                    assert!(handle
                        .resolve_approval(aid, ApprovalDecision::Select("opt-always".to_string())));
                }
            })
            .unwrap();
        assert_eq!(res.status, TurnStatus::Completed);
        assert_eq!(res.text, "chosen=opt-always");

        // Trigger cancellation upon receiving the first streaming update.
        let cancel_req = TurnRequest {
            text: "cancel-me".into(),
            ..req
        };
        let cancel_res = rt
            .run_turn(&session, &cancel_req, &mut |ev| {
                if ev.kind == EventKind::Plan {
                    handle.request_cancel();
                }
            })
            .unwrap();
        assert_eq!(cancel_res.status, TurnStatus::Cancelled);
        rt.close();
    }

    #[cfg(unix)]
    #[test]
    fn generic_acp_drivers_auto_select_model_method_accept_custom_args_and_resume_across_processes()
    {
        let dir = tempfile::tempdir().unwrap();
        let args_log = dir.path().join("args.txt");
        let rpc_log = dir.path().join("rpc.jsonl");
        let script = write_mock_acp(
            dir.path(),
            "fake-generic-acp.sh",
            &format!(
                r#"printf '%s\n' "$*" > "{args}"
while IFS= read -r line; do
    printf '%s\n' "$line" >> "{rpc}"
    id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
    case "$line" in
        *'"method":"initialize"'*)
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{"protocolVersion":1,"agentCapabilities":{{"loadSession":true,"sessionCapabilities":{{"resume":{{}}}}}}}}}}\n' "$id"
            ;;
        *'"method":"session/new"'*)
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{"sessionId":"cmd-s1","configOptions":[{{"id":"model","category":"model","currentValue":"m-default","options":[{{"value":"m-default","name":"Default"}},{{"value":"m-fast","name":"Fast"}}]}}]}}}}\n' "$id"
            ;;
        *'"method":"session/resume"'*)
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{"sessionId":"cmd-s1","configOptions":[{{"id":"model","category":"model","currentValue":"m-fast","options":[{{"value":"m-default","name":"Default"}},{{"value":"m-fast","name":"Fast"}}]}}]}}}}\n' "$id"
            ;;
        *'"method":"session/set_config_option"'*)
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{}}}}\n' "$id"
            ;;
        *'"method":"session/prompt"'*)
            printf '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"cmd-s1","update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":"ok-acp"}}}}}}}}\n'
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{"stopReason":"end_turn"}}}}\n' "$id"
            ;;
        *'"method":"session/close"'*)
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{}}}}\n' "$id"
            ;;
    esac
done"#,
                args = args_log.display(),
                rpc = rpc_log.display(),
            ),
        );

        // 1. Command Code ACP (`command_code_acp`) launches with `acp`, auto-detects
        //    `configOptions` and selects model via `session/set_config_option`.
        let mut rt1 = AcpRuntime::new(make_binding(
            "command_code_acp",
            &script,
            dir.path(),
            BTreeMap::new(),
        ))
        .unwrap();
        let sess = rt1
            .open_session_until(
                Instant::now() + Duration::from_secs(5),
                "conv-cmd",
                dir.path().to_str().unwrap(),
                &BTreeMap::new(),
            )
            .unwrap();
        assert_eq!(sess.external_session_id, "cmd-s1");
        assert_eq!(std::fs::read_to_string(&args_log).unwrap().trim(), "acp");
        let res1 = rt1
            .run_turn(
                &sess,
                &TurnRequest {
                    text: "first".into(),
                    model: "m-fast".into(),
                    workspace: dir.path().to_string_lossy().into_owned(),
                    approval_policy: "never".into(),
                    local_images: Vec::new(),
                    metadata: BTreeMap::new(),
                },
                &mut |_| {},
            )
            .unwrap();
        assert_eq!(res1.status, TurnStatus::Completed);
        assert_eq!(res1.text, "ok-acp");
        rt1.close();

        // 2. A fresh `acp_custom` process with custom `acp_args` resumes `cmd-s1`
        //    via `resume_session_until` without calling `session/new`.
        let mut rt2 = AcpRuntime::new(make_binding(
            crate::registry::CUSTOM_ACP_DRIVER,
            &script,
            dir.path(),
            BTreeMap::from([("acp_args".into(), json!(["--acp", "--stdio"]))]),
        ))
        .unwrap();
        let resumed = rt2
            .resume_session_until(Instant::now() + Duration::from_secs(5), &sess)
            .unwrap();
        assert_eq!(resumed.external_session_id, "cmd-s1");
        assert_eq!(
            std::fs::read_to_string(&args_log).unwrap().trim(),
            "--acp --stdio"
        );
        rt2.close();

        let rpc_lines = std::fs::read_to_string(&rpc_log).unwrap();
        assert!(rpc_lines.contains("\"method\":\"session/set_config_option\""));
        assert!(rpc_lines.contains("\"method\":\"session/resume\""));
    }
    #[test]
    fn acp_tool_updates_forward_raw_input_output_and_content() {
        let mut text = String::new();
        let mut seq = 0u64;
        let mut usage = None;
        let mut events = Vec::new();
        let mut push = |event: &RuntimeEvent| events.push(event.clone());
        let call = json!({"method":"session/update","params":{"sessionId":"s-1","update":{
            "sessionUpdate":"tool_call","toolCallId":"tc-1","title":"$","kind":"execute",
            "status":"in_progress","rawInput":{"command":"echo hi"}
        }}});
        notification(
            &call, "s-1", "turn-1", &mut text, &mut seq, &mut usage, &mut push,
        );
        let done = json!({"method":"session/update","params":{"sessionId":"s-1","update":{
            "sessionUpdate":"tool_call_update","toolCallId":"tc-1","title":"$",
            "status":"completed",
            "content":[{"type":"content","content":{"type":"text","text":"hi\n"}}],
            "rawOutput":{"output":"hi\n","isError":false}
        }}});
        notification(
            &done, "s-1", "turn-1", &mut text, &mut seq, &mut usage, &mut push,
        );
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].payload["session_update"], json!("tool_call"));
        assert_eq!(events[0].payload["raw_input"]["command"], json!("echo hi"));
        assert_eq!(events[0].payload["kind"], json!("execute"));
        assert_eq!(
            events[1].payload["session_update"],
            json!("tool_call_update")
        );
        assert_eq!(events[1].payload["raw_output"]["output"], json!("hi\n"));
        assert_eq!(
            events[1].payload["content"][0]["content"]["text"],
            json!("hi\n")
        );
    }
}
