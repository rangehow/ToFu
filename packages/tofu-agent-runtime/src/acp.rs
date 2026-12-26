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
    session_resume: bool,
    load_session: bool,
    fork: bool,
    list: bool,
    delete: bool,
    logout: bool,
    agent_auth_methods: BTreeSet<String>,
    system_prompt: bool,
}

impl Handshake {
    fn supports_resume(&self) -> bool {
        self.session_resume || self.load_session
    }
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
    turn_counter: u64,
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
            turn_counter: 0,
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
            self.handshake.supports_resume(),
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
            session_resume: sessions.get("resume").is_some(),
            load_session: agent
                .get("loadSession")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                || agent
                    .get("load_session")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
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
        self.turn_counter = self.turn_counter.saturating_add(1);
        self.sequence = 0;
        let turn_id = format!("{}:{}", session.external_session_id, self.turn_counter);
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
                // Always emit `session/cancel` unless the stdin writer thread is
                // actively blocked on a full pipe (where acquiring stdin would
                // deadlock), then drain and close the transport so trailing frames
                // from the cancelled turn cannot contaminate a later turn.
                if !process.is_stream_writer_busy() {
                    let _ = process.notify(
                        "session/cancel",
                        Some(json!({"sessionId": session.external_session_id})),
                    );
                    process.close_stdin();
                    process.drain_until_closed(crate::process::TERMINATE_GRACE);
                }
                self.close();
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
        let method = if self.handshake.session_resume {
            "session/resume"
        } else {
            "session/load"
        };
        let result = self.request(method, params)?;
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
#[path = "acp_tests.rs"]
mod tests;
