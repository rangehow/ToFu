//! Core production built-in Rust tool adapters implementing [`ToolPort`].
//!
//! Surface:
//! - Read-only (`EffectClass::ReadOnly`, zero `tool_effect` intent overhead):
//!   `read_file` / `read_files`, `list_dir` / `list_files`, `glob`,
//!   `grep_search` / `search_files`, `web_search`, `web_fetch` / `fetch_url`,
//!   `search_memories` / `recall_memory`, `schedule_list`,
//!   `get_agent_result` / `list_agents` / `subagent_status`,
//!   `read_artifact` / `list_artifacts`, plus explicitly verified read-only MCP tools.
//! - Mutating (`EffectClass::Mutating`, durable `tool_effect` intent barrier
//!   committed before entry):
//!   `write_file`, `edit_file`, `run_command`, `mcp_call` (and namespaced
//!   `mcp__*` calls unless explicitly verified read-only),
//!   `create_memory` / `save_memory`, `update_memory`, `delete_memory`,
//!   `merge_memories`, `schedule_create`, `schedule_manage`,
//!   `spawn_agents` / `spawn_subagent`, `manage_agents` / `terminate_subagent`,
//!   and `store_artifact`.

pub mod browser;
pub mod command;
pub(super) mod command_background;
#[cfg(target_os = "linux")]
pub(super) mod command_background_records;
#[cfg(target_os = "linux")]
pub(super) mod command_background_wait;
#[cfg(target_os = "linux")]
pub(super) mod command_background_wake;
pub(super) mod command_services;
pub(in crate::engine) mod file_effect_inspection;
#[cfg(unix)]
pub(in crate::engine) mod managed_file_write;
pub mod project_checkers;
pub use super::client_tool_handoff::ClientOnlyToolPort;
pub(crate) mod command_stdin;
pub(in crate::engine) mod coordinator_board;
pub(super) mod coordinator_report;
mod coordinator_report_tasks;
pub(super) mod device_wait;
pub mod domain_cli;
pub mod fs_ops;
mod human_guidance;
pub mod mcp;
pub(crate) mod paper_build;
#[cfg(unix)]
pub(crate) mod project_files;
pub mod registry;
pub(super) mod research_discovery;
pub(crate) mod resource_download;
mod resource_tools;
pub(super) mod response_documents;
pub mod search;
pub mod storage_tools;
pub(in crate::engine) mod swarm_archive;
#[cfg(target_os = "linux")]
mod swarm_current;
pub(super) mod timer_create;
pub mod tool_role_policy;
pub mod web;
mod web_archive;
mod web_evidence;
mod web_records;
#[cfg(unix)]
mod working_fact_context;
#[cfg(unix)]
mod working_fact_files;
#[cfg(unix)]
mod working_fact_tool_sources;
#[cfg(unix)]
pub(super) mod working_facts;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde_json::{json, Map, Value};
use tofu_storage_client::StorageV2Client;

use super::cancel::CancelToken;
use super::client_tool_handoff::ClientTool;
use super::ports::ToolPort;
use super::resident::{ActiveTurnRegistry, PendingHumanGateRegistry};
use super::scratch::{ScratchBinding, ScratchLease};
use super::tool_repair::parse_and_repair_tool_arguments;
use super::types::{EffectClass, ToolCall, ToolRun};

pub use command::{
    execute_command, is_sensitive_env_name, scrub_environment, scrubbed_child_environment,
    CommandOutcome, CommandSpec,
};
pub use domain_cli::{DomainCliError, DomainCliPool, DomainKind};
pub use fs_ops::{
    atomic_write_file, looks_binary, resolve_confined_path, FileEditGuard, FileEditMutex,
};
pub use mcp::{McpCallError, McpHostClient};
pub use registry::{
    builtin_tool_schemas, effect_class_for_tool, route_for_tool, ToolDescriptor, ToolRoute,
};
pub use search::glob_matches;
pub use storage_tools::{
    format_utc_iso8601, StorageToolContext, ARTIFACT_NAMESPACE, MEMORY_NAMESPACE,
};
pub use tool_role_policy::{
    human_gate_refusal, prune_human_gate_schemas, DagPulseSink, SessionRole, ToolStepPulse,
};
pub use web::{
    extract_html_fallback, http_fetch, is_forbidden_ip, HttpFetchError, HttpResponse,
    SearchProviderKind, WebToolConfig, WEB_SEARCH_MAX_QUERY_CHARS,
};

/// Production `ToolPort` wired into `tofu-engine serve`.
pub type RouterProjectTool = dyn Fn(&Value) -> Result<Value, String> + Send + Sync;

pub struct ProductionToolPort {
    pub workspace: PathBuf,
    pub owner_user_id: u64,
    pub task_id: String,
    pub conversation_id: String,
    /// Context-ledger execution frame of this tool host.
    pub frame_id: u64,
    pending_subframe_folds: Mutex<Vec<(u64, String)>>,
    pub registry: Option<Arc<ActiveTurnRegistry>>,
    pub human_gates: Option<Arc<PendingHumanGateRegistry>>,
    pub(super) native_swarm: Option<super::serve::swarm_native::LaunchPort>,
    #[cfg(target_os = "linux")]
    pub(super) swarm_sessions: Option<Arc<super::resident::SwarmSessionRegistry>>,
    guidance_turn_id: Option<String>,
    managed_owner_guidance: bool,
    #[cfg(unix)]
    pub(super) managed_file_write: Option<managed_file_write::Binding>,
    pub(super) attended_tool_limit: Option<u64>,
    coordinator_report: Option<coordinator_report::Binding>,
    device_wait: Option<device_wait::Binding>,
    timer_creation: Option<timer_create::Binding>,
    pub(super) client_tools: HashMap<String, ClientTool>,
    command_stdin: bool,
    command_background_root: Option<PathBuf>,
    command_stop_allowed: bool,
    command_poll_allowed: bool,
    #[cfg(target_os = "linux")]
    command_background_wake: Option<(String, Arc<std::sync::atomic::AtomicBool>)>,
    pub file_mutex: Arc<FileEditMutex>,
    pub mcp_client: Option<Arc<McpHostClient>>,
    pub storage_client: Option<Arc<StorageV2Client>>,
    response_publication: Option<response_documents::PublicationRoot>,
    research_discovery_model: Option<String>,
    colab_execution: Option<(
        PathBuf,
        Arc<McpHostClient>,
        resource_tools::colab::HomeWorkspace,
    )>,
    pub web_config: WebToolConfig,
    managed_search_host: Option<Arc<McpHostClient>>,
    pub domain_cli: Option<Arc<DomainCliPool>>,
    pub browser: Option<browser::BrowserTools>,
    pub checklist: Arc<Mutex<Vec<Value>>>,
    coordinator_board_observed: Mutex<Option<Value>>,
    pub tool_schemas: HashMap<String, Value>,
    pub default_command_timeout: Option<Duration>,
    /// Actor role in the multi-level autonomy model. `Unspecified` keeps the
    /// historical interactive behavior for legacy sessions.
    pub session_role: SessionRole,
    /// Non-blocking DAG step-lease pulse sink, bound only for `L2` workers by
    /// the composition root that owns both the harness and dispatch storage.
    pub dag_pulse: Option<Arc<dyn DagPulseSink>>,
    router_project: Option<Arc<RouterProjectTool>>,
    dag_read_only: bool,
    scratch: Option<ScratchBinding>,
    scratch_lease: OnceLock<Result<ScratchLease, String>>,
    #[cfg(unix)]
    working_files: Option<working_fact_files::TaskSources>,
}

impl ProductionToolPort {
    pub fn new(
        workspace: PathBuf,
        owner_user_id: u64,
        task_id: impl Into<String>,
        registry: Option<Arc<ActiveTurnRegistry>>,
        mcp_client: Option<Arc<McpHostClient>>,
    ) -> Self {
        Self {
            workspace,
            owner_user_id,
            task_id: task_id.into(),
            conversation_id: String::new(),
            frame_id: 0,
            pending_subframe_folds: Mutex::new(Vec::new()),
            registry,
            human_gates: None,
            native_swarm: None,
            #[cfg(target_os = "linux")]
            swarm_sessions: None,
            guidance_turn_id: None,
            managed_owner_guidance: false,
            #[cfg(unix)]
            managed_file_write: None,
            attended_tool_limit: None,
            coordinator_report: None,
            device_wait: None,
            timer_creation: None,
            client_tools: HashMap::new(),
            command_stdin: false,
            command_background_root: None,
            command_stop_allowed: false,
            command_poll_allowed: false,
            #[cfg(target_os = "linux")]
            command_background_wake: None,
            file_mutex: Arc::clone(FileEditMutex::global()),
            mcp_client,
            storage_client: None,
            response_publication: None,
            research_discovery_model: None,
            colab_execution: None,
            web_config: WebToolConfig::default(),
            managed_search_host: None,
            domain_cli: None,
            browser: None,
            checklist: Arc::new(Mutex::new(Vec::new())),
            coordinator_board_observed: Mutex::new(None),
            tool_schemas: builtin_tool_schemas(),
            default_command_timeout: None,
            session_role: SessionRole::Unspecified,
            dag_pulse: None,
            router_project: None,
            dag_read_only: false,
            scratch: None,
            scratch_lease: OnceLock::new(),
            #[cfg(unix)]
            working_files: None,
        }
    }

    /// Bind the session's autonomy role. `TaskWorkerL2` also loses the
    /// human-gate tool schemas, so the model never sees a tool it cannot use.
    pub fn with_session_role(mut self, role: SessionRole) -> Self {
        self.session_role = role;
        prune_human_gate_schemas(role, &mut self.tool_schemas);
        self
    }

    /// Bind the non-blocking DAG worker-lease pulse sink. Pulses are emitted
    /// only for `TaskWorkerL2` sessions.
    pub fn with_dag_pulse(mut self, sink: Arc<dyn DagPulseSink>) -> Self {
        self.dag_pulse = Some(sink);
        self
    }

    pub fn with_router_project(mut self, tool: Arc<RouterProjectTool>) -> Self {
        self.router_project = Some(tool);
        self
    }

    pub fn with_dag_read_only(mut self) -> Self {
        self.dag_read_only = true;
        self
    }

    /// Bind the resident engine's managed scratch. A failure is carried to
    /// every `run_command` as a typed refusal, never silently replaced by the
    /// caller's `/tmp`.
    pub fn with_scratch(mut self, binding: ScratchBinding) -> Self {
        self.scratch = Some(binding);
        self
    }

    fn scratch_environment(&self) -> Result<Option<[(&'static str, String); 3]>, String> {
        let binding = match &self.scratch {
            None => return Ok(None),
            Some(binding) => binding,
        };
        match binding {
            ScratchBinding::Unavailable(reason) => Err(reason.clone()),
            ScratchBinding::Ready(root) => {
                let lease = self.scratch_lease.get_or_init(|| {
                    root.acquire(self.owner_user_id, &self.task_id, &self.workspace)
                        .map_err(|error| format!("managed scratch unavailable: {error}"))
                });
                match lease {
                    Ok(lease) => Ok(Some(lease.environment())),
                    Err(reason) => Err(reason.clone()),
                }
            }
        }
    }

    pub fn with_storage(
        mut self,
        client: Arc<StorageV2Client>,
        conversation_id: impl Into<String>,
    ) -> Self {
        self.storage_client = Some(client);
        self.conversation_id = conversation_id.into();
        self
    }

    /// Bind the ledger frame of a sub-agent (`FrameId(k)`); a root
    /// conversation keeps the default 0.
    pub fn with_frame_id(mut self, frame_id: u64) -> Self {
        self.frame_id = frame_id;
        self
    }

    pub fn with_web(mut self, web_config: WebToolConfig) -> Self {
        self.web_config = web_config;
        self
    }

    pub fn with_managed_web_search(
        mut self,
        enabled: bool,
        host: Option<Arc<McpHostClient>>,
    ) -> Self {
        self.web_config.search_enabled = enabled;
        self.managed_search_host = host;
        self
    }

    pub fn with_domain_cli(mut self, pool: Arc<DomainCliPool>) -> Self {
        self.domain_cli = Some(pool);
        self
    }

    pub fn with_human_gates(mut self, gates: Arc<PendingHumanGateRegistry>) -> Self {
        self.human_gates = Some(gates);
        self
    }

    pub(super) fn with_response_publication(
        mut self,
        root: response_documents::PublicationRoot,
    ) -> Self {
        self.tool_schemas.insert(
            response_documents::NAME.into(),
            response_documents::specification()["function"]["parameters"].clone(),
        );
        self.response_publication = Some(root);
        self
    }

    pub(super) fn with_research_discovery(mut self, model: &str) -> Self {
        self.research_discovery_model = Some(model.to_owned());
        self.tool_schemas.insert(
            "produce_research".into(),
            research_discovery::specification()["function"]["parameters"].clone(),
        );
        self
    }

    pub fn permits_timer_management(context: Option<&Map<String, Value>>) -> bool {
        context.is_some_and(|config| {
            config.get("schedulerEnabled").and_then(Value::as_bool) == Some(true)
                && config
                    .get("plan_mode")
                    .or_else(|| config.get("planMode"))
                    .and_then(Value::as_bool)
                    != Some(true)
                && Self::permits_owner_conversation_tools(config)
        })
    }

    pub fn project_timer_management(specs: &mut Vec<Value>, allowed: bool) {
        specs.retain(|spec| spec["function"]["name"] != "timer_manage");
        if allowed {
            specs.push(tofu_contracts::timer_management::specification());
        }
    }

    pub fn with_timer_management(mut self, context: Option<&Map<String, Value>>) -> Self {
        if Self::permits_timer_management(context) {
            self.tool_schemas.insert(
                "timer_manage".into(),
                tofu_contracts::timer_management::specification()["function"]["parameters"].clone(),
            );
        }
        self
    }

    pub(super) fn with_coordinator_report(mut self, binding: coordinator_report::Binding) -> Self {
        if binding.accepts_board_updates {
            self.tool_schemas.insert(
                coordinator_board::NAME.into(),
                coordinator_board::specification()["function"]["parameters"].clone(),
            );
        }
        self.tool_schemas.insert(
            coordinator_report::NAME.into(),
            coordinator_report::specification(binding.accepts_files)["function"]["parameters"]
                .clone(),
        );
        self.coordinator_report = Some(binding);
        self
    }

    pub(super) fn with_device_wait(mut self, binding: device_wait::Binding) -> Self {
        self.tool_schemas.insert(
            device_wait::NAME.into(),
            device_wait::specification()["function"]["parameters"].clone(),
        );
        self.device_wait = Some(binding);
        self
    }

    pub(super) fn with_timer_creation(mut self, binding: timer_create::Binding) -> Self {
        use tofu_contracts::timer_management::{create_specification, CREATE_NAME};
        self.tool_schemas.insert(
            CREATE_NAME.into(),
            create_specification()["function"]["parameters"].clone(),
        );
        self.timer_creation = Some(binding);
        self
    }

    #[cfg(unix)]
    fn working_fact_context(&self) -> Option<StorageToolContext<'_>> {
        let client = self.storage_client.as_ref()?;
        Some(StorageToolContext {
            client,
            owner_user_id: self.owner_user_id,
            conversation_id: &self.conversation_id,
            task_id: &self.task_id,
            call_id: "",
            frame_id: 0,
            pending_subframe_folds: None,
        })
    }

    fn run_storage_tool(
        &self,
        call: &ToolCall,
        f: impl FnOnce(&StorageToolContext<'_>) -> ToolRun,
    ) -> ToolRun {
        let Some(ref client) = self.storage_client else {
            return ToolRun::RefusedBeforeEntry {
                reason: format!("tool {:?} requires a configured storage client", call.name),
            };
        };
        let ctx = StorageToolContext {
            client,
            owner_user_id: self.owner_user_id,
            conversation_id: &self.conversation_id,
            task_id: &self.task_id,
            call_id: &call.id,
            frame_id: self.frame_id,
            pending_subframe_folds: Some(&self.pending_subframe_folds),
        };
        f(&ctx)
    }

    fn run_git_readonly(&self, call: &ToolCall, git_args: &str, cancel: &CancelToken) -> ToolRun {
        let outcome = execute_command(
            &CommandSpec {
                command: format!("git {git_args}"),
                cwd: self.workspace.clone(),
                timeout: self
                    .default_command_timeout
                    .or(Some(Duration::from_secs(30))),
                extra_env: Default::default(),
                owner_user_id: self.owner_user_id,
                task_id: self.task_id.clone(),
                tool_call_id: call.id.clone(),
                registry: self.registry.clone(),
            },
            cancel,
        );
        if outcome.cancelled {
            return ToolRun::Cancelled { entered: true };
        }
        if outcome.exit_code == Some(0) {
            ToolRun::Finished {
                output: outcome.stdout,
                is_error: false,
            }
        } else {
            ToolRun::Finished {
                output: if outcome.stderr.trim().is_empty() {
                    outcome.stdout
                } else {
                    format!("{}{}", outcome.stdout, outcome.stderr)
                },
                is_error: true,
            }
        }
    }

    fn run_interactive(&self, call: &ToolCall, args: &Value, cancel: &CancelToken) -> ToolRun {
        // Kernel-level gate: an L2 worker can never open a human question, even
        // if a stale transcript or a hand-written call names the tool.
        if is_human_gate_tool(&call.name) {
            if let Some(refusal) = human_gate_refusal(self.session_role) {
                return ToolRun::RefusedBeforeEntry {
                    reason: format!("{refusal} (tool {:?} refused)", call.name),
                };
            }
        }
        match call.name.as_str() {
            "todo_write" => {
                let Some(items) = args.get("items").and_then(Value::as_array) else {
                    return ToolRun::Finished {
                        output: "Error: todo_write requires `items` array".into(),
                        is_error: true,
                    };
                };
                let mut guard = self.checklist.lock().unwrap_or_else(|e| e.into_inner());
                *guard = items.clone();
                let count = guard.len();
                ToolRun::Finished {
                    output: json!({"ok": true, "count": count, "items": *guard}).to_string(),
                    is_error: false,
                }
            }
            "todo_list" => {
                let guard = self.checklist.lock().unwrap_or_else(|e| e.into_inner());
                ToolRun::Finished {
                    output: json!({"items": *guard}).to_string(),
                    is_error: false,
                }
            }
            "ask_human" | "ask_user_question" | "request_approval" => {
                let guidance_id = args
                    .get("guidance_id")
                    .or_else(|| args.get("guidanceId"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("gate:{}:{}", self.task_id, call.id));
                let question = args
                    .get("question")
                    .or_else(|| args.get("prompt"))
                    .or_else(|| args.get("detail"))
                    .and_then(Value::as_str)
                    .unwrap_or("Human guidance required");
                let Some(ref gates) = self.human_gates else {
                    return ToolRun::RefusedBeforeEntry {
                        reason: format!(
                            "interactive human gate {:?} is unavailable without a human gate registry",
                            call.name
                        ),
                    };
                };
                let Some(waiter) = gates.open_gate(self.owner_user_id, &guidance_id, cancel) else {
                    return ToolRun::RefusedBeforeEntry {
                        reason: "human guidance ID is already pending".into(),
                    };
                };
                if let Some(ref reg) = self.registry {
                    reg.set_status(&self.task_id, "waiting_human");
                }
                let answer = loop {
                    if cancel.is_cancelled() {
                        break None;
                    }
                    if let Some(ref reg) = self.registry {
                        if let Some(direct) =
                            reg.drain_guidance_answers(&self.task_id).into_iter().next()
                        {
                            break Some(direct);
                        }
                    }
                    if let Some(ans) = waiter.wait_timeout(Duration::from_millis(50)) {
                        break Some(ans);
                    }
                };
                if let Some(ref reg) = self.registry {
                    reg.set_status(&self.task_id, "running");
                }
                match answer {
                    Some(response) => ToolRun::Finished {
                        output: json!({
                            "guidance_id": guidance_id,
                            "question": question,
                            "response": response,
                        })
                        .to_string(),
                        is_error: false,
                    },
                    None => ToolRun::Cancelled { entered: true },
                }
            }
            other => ToolRun::RefusedBeforeEntry {
                reason: format!("unknown interactive tool {other:?}"),
            },
        }
    }
}

impl Drop for ProductionToolPort {
    fn drop(&mut self) {
        let Some(binding) = self.scratch_lease.get_mut() else {
            return;
        };
        let Ok(lease) = binding else {
            return;
        };
        let live = self
            .registry
            .as_ref()
            .is_some_and(|registry| registry.task_has_live_commands(&self.task_id));
        lease.release_if_idle(live);
    }
}

impl ToolPort for ProductionToolPort {
    fn attended_tool_limit(&self) -> Option<u64> {
        self.attended_tool_limit
    }

    #[cfg(unix)]
    fn select_working_fact_input(
        &self,
        tokens: u64,
        cancel: &CancelToken,
    ) -> Option<super::ports::WorkingFactInput> {
        working_fact_context::select(
            &self.working_fact_context()?,
            self.working_files.as_ref()?,
            tokens,
            cancel,
        )
    }

    #[cfg(unix)]
    fn prepare_working_fact_input(
        &self,
        input: &super::ports::WorkingFactInput,
        cancel: &CancelToken,
    ) -> bool {
        let (Some(ctx), Some(task)) = (self.working_fact_context(), &self.working_files) else {
            return false;
        };
        working_fact_context::prepare(&ctx, task, input, cancel)
    }

    #[cfg(unix)]
    fn confirm_working_fact_input(
        &self,
        input: &super::ports::WorkingFactInput,
        cancel: &CancelToken,
    ) {
        if let (Some(ctx), Some(task)) = (self.working_fact_context(), &self.working_files) {
            working_fact_context::confirm(&ctx, task, input, cancel);
        }
    }

    fn prepare_human_guidance<'a>(
        &'a self,
        call: &ToolCall,
        guidance_id: &str,
        cancel: &'a CancelToken,
    ) -> Result<Option<super::ports::PreparedHumanGuidance<'a>>, String> {
        if is_human_gate_tool(&call.name) {
            if let Some(refusal) = human_gate_refusal(self.session_role) {
                return Err(refusal.to_owned());
            }
        }
        self.prepare_conversation_question(call, guidance_id, cancel)
    }

    fn run_with_live_events(
        &self,
        call: &ToolCall,
        round: u32,
        operation_id: &str,
        publish: super::ports::ToolEventPublisher,
        cancel: &CancelToken,
    ) -> ToolRun {
        if let Some(tool) = self.client_tools.get(&call.name) {
            let Some(registry) = &self.registry else {
                return ToolRun::RefusedBeforeEntry {
                    reason: "Client tool execution has no active Turn owner.".into(),
                };
            };
            return tool.invoke(registry, self.owner_user_id, &self.task_id, call, publish);
        }
        #[cfg(unix)]
        if let Some(run) = self
            .managed_file_write
            .as_ref()
            .and_then(|binding| binding.run(self, call, operation_id, &publish, cancel))
        {
            return run;
        }
        let _events = self.registry.as_ref().and_then(|registry| {
            (self.command_stdin && call.name == "run_command")
                .then(|| {
                    registry.attach_command_events(&self.task_id, &call.id, operation_id, publish)
                })
                .flatten()
        });
        self.run_in_round(call, round, cancel)
    }

    fn run_in_round(&self, call: &ToolCall, round: u32, cancel: &CancelToken) -> ToolRun {
        #[cfg(unix)]
        if call.name == "read_files" {
            if let Ok(args) = serde_json::from_str::<Value>(&call.arguments) {
                if args["bind_sources"] == true {
                    let run = self.run_bound_file_read(round, call, &args, cancel);
                    if let Some(scope) = &self.working_files {
                        scope.tools.stage(round, call, &run);
                    }
                    return run;
                }
            }
        }
        let _round = self.registry.as_ref().and_then(|registry| {
            (call.name == "run_command")
                .then(|| registry.bind_command_round(&self.task_id, &call.id, round))
                .flatten()
        });
        let run = self.run(call, cancel);
        #[cfg(unix)]
        if let Some(scope) = &self.working_files {
            scope.tools.stage(round, call, &run);
        }
        run
    }

    fn requires_live_events(&self, name: &str) -> bool {
        #[cfg(unix)]
        if tofu_contracts::project_file_write::supports_managed_replacement(name)
            && self.managed_file_write.is_some()
        {
            return true;
        }
        self.client_tools.contains_key(name)
    }

    fn permits_speculation(&self, call: &ToolCall) -> bool {
        call.name != "read_files"
            || serde_json::from_str::<Value>(&call.arguments)
                .is_ok_and(|args| args["bind_sources"] != true)
    }

    fn stage_offloaded_result(
        &self,
        round: u32,
        call: &ToolCall,
        artifact: &str,
        body: &str,
        preview: &str,
    ) {
        #[cfg(unix)]
        if let Some(scope) = &self.working_files {
            scope
                .tools
                .attach_archive(round, call, artifact, body, preview);
        }
    }

    fn committed_result(&self, event: &Value, sequence: Option<u64>, cancel: &CancelToken) {
        #[cfg(unix)]
        if let Some(scope) = &self.working_files {
            scope.files.publish(event, cancel);
            if let Some(sequence) = sequence.filter(|_| !cancel.is_cancelled()) {
                scope.tools.publish(event, sequence);
            }
        }
    }

    fn effect_class(&self, name: &str) -> EffectClass {
        if let Some(tool) = self.client_tools.get(name) {
            return if tool.write {
                EffectClass::Mutating
            } else {
                EffectClass::ReadOnly
            };
        }
        if name.starts_with("mcp__") {
            return if self
                .mcp_client
                .as_ref()
                .is_some_and(|c| c.is_tool_read_only(self.owner_user_id, name))
            {
                EffectClass::ReadOnly
            } else {
                EffectClass::Mutating
            };
        }
        effect_class_for_tool(name)
    }

    fn run(&self, call: &ToolCall, cancel: &CancelToken) -> ToolRun {
        let run = self.run_inner(call, cancel);
        self.pulse_tool_completion(call, &run);
        run
    }

    fn drain_pending_subframe_folds(&self) -> Vec<(u64, String)> {
        let mut guard = self
            .pending_subframe_folds
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        std::mem::take(&mut *guard)
    }
}

impl ProductionToolPort {
    #[cfg(unix)]
    pub(super) fn permits_working_facts(config: &Map<String, Value>) -> bool {
        Self::permits_owner_conversation_tools(config)
            && !config
                .get("plan_mode")
                .or_else(|| config.get("planMode"))
                .is_some_and(|value| value == true)
    }

    #[cfg(unix)]
    pub(super) fn with_working_file_sources(
        mut self,
        tenant: Option<String>,
        turn: &str,
        attempt: &str,
        claim: super::storage_v2::WorkerClaim,
    ) -> Self {
        self.working_files = Some(working_fact_files::TaskSources::new(
            tenant,
            turn.to_owned(),
            attempt.to_owned(),
            claim,
        ));
        self
    }

    #[cfg(unix)]
    fn run_bound_file_read(
        &self,
        round: u32,
        call: &ToolCall,
        args: &Value,
        cancel: &CancelToken,
    ) -> ToolRun {
        let (Some(scope), Some(client)) = (&self.working_files, &self.storage_client) else {
            return ToolRun::RefusedBeforeEntry {
                reason: "The current task has no live working-file source scope".into(),
            };
        };
        if !scope.is_live(client, &self.task_id, cancel) {
            return ToolRun::RefusedBeforeEntry {
                reason: "The issuing task is no longer authorized to capture working files".into(),
            };
        }
        scope.files.capture(
            &self.workspace,
            self.owner_user_id,
            scope.tenant.as_deref(),
            &self.conversation_id,
            &self.task_id,
            round,
            call,
            args,
            cancel,
        )
    }

    /// Emit one non-blocking DAG step pulse for an `L2` worker. The sink owns
    /// all I/O; the harness never waits and a missing sink is a no-op.
    fn pulse_tool_completion(&self, call: &ToolCall, run: &ToolRun) {
        if self.session_role != SessionRole::TaskWorkerL2 {
            return;
        }
        let Some(ref sink) = self.dag_pulse else {
            return;
        };
        let is_error = matches!(
            run,
            ToolRun::Finished { is_error: true, .. }
                | ToolRun::RefusedBeforeEntry { .. }
                | ToolRun::Cancelled { .. }
        );
        sink.record_tool_step(&ToolStepPulse {
            owner_user_id: self.owner_user_id,
            conversation_id: self.conversation_id.clone(),
            task_id: self.task_id.clone(),
            tool_name: call.name.clone(),
            is_error,
        });
    }

    fn run_inner(&self, call: &ToolCall, cancel: &CancelToken) -> ToolRun {
        if cancel.is_cancelled() {
            return ToolRun::Cancelled { entered: false };
        }
        if self.dag_read_only && !self::tool_role_policy::dag_worker_tool(&call.name, false) {
            return ToolRun::RefusedBeforeEntry {
                reason: "Read-only project worker tool scope".into(),
            };
        }
        let schema = self.tool_schemas.get(&call.name);
        let args: Value = match serde_json::from_str::<Value>(&call.arguments) {
            Ok(v) if v.is_object() => v,
            _ => match parse_and_repair_tool_arguments(&call.name, &call.arguments, schema) {
                Ok(repaired) => repaired.args,
                Err(failure) => {
                    return ToolRun::Finished {
                        output: format!("Error: invalid tool arguments JSON: {}", failure.message),
                        is_error: true,
                    };
                }
            },
        };

        // Retired `read_tool_artifact` is deliberately absent from the public
        // route and schema maps, but old transcripts may still call it.
        if call.name == "router_project" {
            let Some(tool) = &self.router_project else {
                return ToolRun::RefusedBeforeEntry {
                    reason: "Project lifecycle requires the main coordinator".into(),
                };
            };
            return match tool(&args) {
                Ok(value) => ToolRun::Finished {
                    output: value.to_string(),
                    is_error: false,
                },
                Err(output) => ToolRun::Finished {
                    output,
                    is_error: true,
                },
            };
        }

        if call.name == "read_tool_artifact" {
            return self.run_storage_tool(call, |ctx| {
                storage_tools::tool_read_tool_artifact_shim(ctx, &args, cancel)
            });
        }

        let Some(route) = route_for_tool(&call.name) else {
            return ToolRun::RefusedBeforeEntry {
                reason: format!("unknown tool {:?}", call.name),
            };
        };

        match route {
            ToolRoute::Native => match call.name.as_str() {
                "paper_build" => self.run_paper_build(call, &args, cancel),
                "read_file" | "read_files" => {
                    if args["bind_sources"] == true {
                        return ToolRun::RefusedBeforeEntry {
                            reason: "A working-file witness requires a committed read_files call".into(),
                        };
                    }
                    let (output, is_error) =
                        fs_ops::tool_read_file_with(&self.workspace, &args, |uri, max_bytes| {
                            self.read_workspace_file(uri, max_bytes, cancel)
                        });
                    ToolRun::Finished { output, is_error }
                }
                "write_file" => fs_ops::tool_write_file(&self.workspace, &self.file_mutex, &args, |request| {
                    self.mutate_workspace_file(request, cancel)
                }),
                "edit_file" | "multi_edit" => fs_ops::tool_edit_file(&self.workspace, &self.file_mutex, &args, |request| {
                    self.mutate_workspace_file(request, cancel)
                }),
                "delete_file" => {
                    let (output, is_error) =
                        fs_ops::tool_delete_file(&self.workspace, &self.file_mutex, &args);
                    ToolRun::Finished { output, is_error }
                }
                "move_file" => {
                    let (output, is_error) =
                        fs_ops::tool_move_file(&self.workspace, &self.file_mutex, &args);
                    ToolRun::Finished { output, is_error }
                }
                "apply_patch" => {
                    let (output, is_error) =
                        fs_ops::tool_apply_patch(&self.workspace, &self.file_mutex, &args);
                    ToolRun::Finished { output, is_error }
                }
                "integration_checkpoint" => {
                    if !args.as_object().is_some_and(|args| args.iter().all(|(key, value)| key == "note" && value.is_string())) {
                        return ToolRun::RefusedBeforeEntry {
                            reason: "integration_checkpoint accepts an optional note".into(),
                        };
                    }
                    let Some(owner) = i64::try_from(self.owner_user_id).ok()
                        .filter(|owner| *owner > 0 && self.storage_client.is_some())
                    else {
                        return ToolRun::RefusedBeforeEntry {
                            reason: "integration_checkpoint requires an owned conversation".into(),
                        };
                    };
                    match tofu_project::git_landing_engine::queue::LandingQueue::checkpoint(
                        &self.workspace, &self.conversation_id, owner, std::env::vars().collect(),
                    ) {
                        Ok(mut receipt) => {
                            if let Some(note) = args.get("note") {
                                receipt["note"] = note.clone();
                            }
                            ToolRun::Finished { output: receipt.to_string(), is_error: false }
                        }
                        Err(error) => ToolRun::Finished { output: error.to_string(), is_error: true },
                    }
                }
                "list_dir" | "list_files" => {
                    use tofu_resource_fabric::{
                        workspace_directory::DirectoryListing,
                        workspace_file::{WorkspaceDirectoryRequest, WorkspaceReadRequest},
                    };
                    let (output, is_error) = search::tool_list_dir_with(
                        &self.workspace,
                        &args,
                        |uri, options| {
                            let request = WorkspaceDirectoryRequest { uri: uri.into(), directory: options };
                            let prefix = self.read_workspace(WorkspaceReadRequest::Directory(request), cancel)?;
                            DirectoryListing::decode(prefix, options).map_err(|error| error.to_string())
                        },
                    );
                    ToolRun::Finished { output, is_error }
                }
                "glob" => {
                    let (output, is_error) = search::tool_glob(&self.workspace, &args);
                    ToolRun::Finished { output, is_error }
                }
                "grep_search" | "search_files" => {
                    let (output, is_error) = search::tool_grep_search(&self.workspace, &args);
                    ToolRun::Finished { output, is_error }
                }
                "run_command" if args.get("workspace").is_some() || args.get("workspace_candidates").is_some() || args.get("runtimes").is_some() || args["cwd"].as_str().is_some_and(|path| {
                    path.starts_with(tofu_resource_fabric::workspace::WORKSPACE_URI_PREFIX)
                }) => {
                    self.run_registered_workspace_command(&call.id, &args, cancel)
                }
                "run_command" => {
                    let background = if args["background"] == true {
                        match command_background::Delivery::admit(self, cancel) {
                            Ok(delivery) => Some(delivery),
                            Err(refusal) => return refusal,
                        }
                    } else {
                        None
                    };
                    let scratch_env = match self.scratch_environment() {
                        Ok(env) => env,
                        Err(reason) => return ToolRun::RefusedBeforeEntry { reason },
                    };
                    command::tool_run_command_with_background(
                        command::CommandDirectory::Project(&self.workspace),
                        self.owner_user_id,
                        &self.task_id,
                        &call.id,
                        self.registry.clone(),
                        self.default_command_timeout,
                        scratch_env,
                        self.web_config.home_resources.as_ref(),
                        self.web_config.timeout,
                        &args,
                        cancel,
                        background,
                        self.exposes_resource_reviews(),
                    )
                }
                "kill" | "kill_background_command" => command_background::kill(self, &args, cancel),
                "poll" | "check_background_command" => {
                    command_background::poll(self, &call.name, &args, cancel)
                }
                "git_status" => self.run_git_readonly(call, "status --short --branch", cancel),
                "git_diff" => {
                    let staged = args.get("staged").and_then(Value::as_bool).unwrap_or(false);
                    if staged {
                        self.run_git_readonly(call, "diff --cached", cancel)
                    } else {
                        self.run_git_readonly(call, "diff", cancel)
                    }
                }
                "git_log" => {
                    let limit = args
                        .get("limit")
                        .or_else(|| args.get("max_count"))
                        .and_then(Value::as_u64)
                        .unwrap_or(20)
                        .clamp(1, 200);
                    self.run_git_readonly(call, &format!("log --oneline -n {limit}"), cancel)
                }
                other => ToolRun::RefusedBeforeEntry {
                    reason: format!("unhandled native tool {other:?}"),
                },
            },
            ToolRoute::Web => match call.name.as_str() {
                "web_fetch" | "fetch_url" => web::tool_web_fetch(
                    &self.web_config, &args, cancel, self.exposes_resource_reviews(),
                ),
                resource_download::NAME => self.download_file(&args, cancel),
                "web_search" => {
                    let managed_search = self
                        .managed_search_host
                        .as_deref()
                        .or(self.mcp_client.as_deref())
                        .filter(|host| host.has_native_network(self.owner_user_id))
                        .map(|host| (host, self.owner_user_id));
                    web::tool_web_search(
                        &self.web_config,
                        managed_search,
                        &args,
                        cancel,
                    )
                }
                other => ToolRun::RefusedBeforeEntry {
                    reason: format!("unhandled web tool {other:?}"),
                },
            },
            ToolRoute::Storage => match call.name.as_str() {
                #[cfg(unix)]
                file_effect_inspection::NAME => match &self.managed_file_write {
                    Some(binding) => self.run_storage_tool(call, |context| {
                        file_effect_inspection::run(context, binding, &args, cancel)
                    }),
                    None => ToolRun::RefusedBeforeEntry {
                        reason: "File publication inspection requires an owned managed conversation Turn".into(),
                    },
                },
                "produce_research" => match self.research_discovery_model.as_deref() {
                    Some(model) => self.run_storage_tool(call, |ctx| research_discovery::produce(ctx, model, &args)),
                    None => ToolRun::RefusedBeforeEntry { reason: "Research discovery requires a resident owner-scoped Turn".into() },
                },
                "resource_execute" => match &self.colab_execution {
                    Some((config, host, workspace)) => self.run_storage_tool(call, |ctx| {
                        resource_tools::colab::execute(ctx, host, config, workspace, &args, cancel)
                    }),
                    None => ToolRun::RefusedBeforeEntry { reason: "Colab execution is unavailable for this Turn.".into() },
                },
                "resource_query" if self.tool_schemas.contains_key("resource_query") => {
                    self.run_storage_tool(call, |ctx| resource_tools::query(ctx, &args, &self.web_config, cancel))
                }
                "resource_storage" if self.tool_schemas.contains_key("resource_storage") => {
                    let config_dir = self.colab_execution.as_ref().map(|(cfg, _, _)| cfg.as_path());
                    self.run_storage_tool(call, |ctx| resource_tools::storage::execute(ctx, &args, config_dir))
                }
                "resource_change" if self.tool_schemas.contains_key("resource_change") => {
                    self.run_storage_tool(call, |ctx| resource_tools::draft(ctx, &args))
                }
                "search_memories" | "recall_memory" => self.run_storage_tool(call, |ctx| {
                    storage_tools::tool_search_memories(ctx, &args, cancel)
                }),
                #[cfg(unix)]
                "read_working_facts" | "record_working_fact" => {
                    let Some(scope) = &self.working_files else {
                        return ToolRun::RefusedBeforeEntry {
                            reason: "Working facts require a live owned conversation attempt".into(),
                        };
                    };
                    self.run_storage_tool(call, |ctx| {
                        working_facts::execute(ctx, scope, &call.name, &args, cancel)
                    })
                }
                "create_memory" | "save_memory" => self.run_storage_tool(call, |ctx| {
                    storage_tools::tool_create_memory(ctx, &args, cancel)
                }),
                "update_memory" => self.run_storage_tool(call, |ctx| {
                    storage_tools::tool_update_memory(ctx, &args, cancel)
                }),
                "delete_memory" => self.run_storage_tool(call, |ctx| {
                    storage_tools::tool_delete_memory(ctx, &args, cancel)
                }),
                "merge_memories" => self.run_storage_tool(call, |ctx| {
                    storage_tools::tool_merge_memories(ctx, &args, cancel)
                }),
                "schedule_create" => self.run_storage_tool(call, |ctx| {
                    storage_tools::tool_schedule_create(ctx, &args, cancel)
                }),
                "schedule_list" => self.run_storage_tool(call, |ctx| {
                    storage_tools::tool_schedule_list(ctx, &args, cancel)
                }),
                "schedule_manage" => self.run_storage_tool(call, |ctx| {
                    storage_tools::tool_schedule_manage(ctx, &args, cancel)
                }),
                coordinator_board::NAME => {
                    let Some(binding) = self.coordinator_report.as_ref().filter(|binding| binding.accepts_board_updates) else {
                        return ToolRun::RefusedBeforeEntry {
                            reason: "Task progress requires the current bound Coordinator Attempt".into(),
                        };
                    };
                    self.run_storage_tool(call, |ctx| {
                        coordinator_board::execute(
                            ctx, binding, &self.coordinator_board_observed, &self.checklist, &args, cancel,
                        )
                    })
                }
                coordinator_report::NAME => {
                    let Some(binding) = &self.coordinator_report else {
                        return ToolRun::RefusedBeforeEntry {
                            reason: "report_to_user requires the current bound Coordinator Attempt".into(),
                        };
                    };
                    self.run_storage_tool(call, |ctx| {
                        coordinator_report::execute(ctx, binding, self.response_publication.as_ref(), &args, cancel)
                    })
                }
                device_wait::NAME => {
                    let Some(binding) = &self.device_wait else {
                        return ToolRun::RefusedBeforeEntry {
                            reason:"await_device requires the current owned conversation and its saved desktop capability".into(),
                        };
                    };
                    self.run_storage_tool(call, |ctx| device_wait::execute(ctx, binding, &args, cancel))
                }
                "timer_manage" => {
                    if !self.tool_schemas.contains_key("timer_manage") {
                        return ToolRun::RefusedBeforeEntry {
                            reason: "Timer management is unavailable for this Turn.".into(),
                        };
                    }
                    self.run_storage_tool(call, |ctx| storage_tools::tool_timer_manage(ctx, &args, cancel))
                }
                tofu_contracts::timer_management::CREATE_NAME => {
                    let Some(binding) = &self.timer_creation else {
                        return ToolRun::RefusedBeforeEntry {
                            reason: "Timer creation is unavailable for this Turn.".into(),
                        };
                    };
                    self.run_storage_tool(call, |ctx| timer_create::execute(ctx, binding, &args, cancel))
                }
                "spawn_agents" | "spawn_subagent" => self.run_storage_tool(call, |ctx| {
                    if let Err(refused) = ctx.verify_owner() {
                        return refused;
                    }
                    match &self.native_swarm {
                        Some(launch) => launch.spawn(call, &args, cancel),
                        None => ToolRun::RefusedBeforeEntry {
                            reason: "Native Swarm requires an admitted zero-price local model for this Turn".into(),
                        },
                    }
                }),
                swarm_archive::NAME if args.get("swarm_run_id").is_some() => self
                    .run_storage_tool(call, |ctx| swarm_archive::run(ctx, &args, cancel)),
                "get_agent_result" | "list_agents" | "subagent_status" => self
                    .run_storage_tool(call, |ctx| {
                        storage_tools::tool_get_agent_result(ctx, &args, cancel)
                    }),
                "manage_agents" => self.run_storage_tool(call, |ctx| {
                    storage_tools::tool_manage_agents(ctx, &args, cancel)
                }),
                "terminate_subagent" => {
                    let mut normalized = args.clone();
                    if let Some(obj) = normalized.as_object_mut() {
                        obj.entry("action".to_owned())
                            .or_insert_with(|| Value::String("terminate".into()));
                    }
                    self.run_storage_tool(call, |ctx| {
                        storage_tools::tool_manage_agents(ctx, &normalized, cancel)
                    })
                }
                response_documents::NAME => {
                    let Some(root) = &self.response_publication else {
                        return ToolRun::RefusedBeforeEntry {
                            reason: "No verified workspace for response file publication".into(),
                        };
                    };
                    self.run_storage_tool(call, |ctx| response_documents::publish(root, ctx, &args, cancel))
                }
                "store_artifact" => self.run_storage_tool(call, |ctx| {
                    storage_tools::tool_store_artifact(ctx, &args, cancel)
                }),
                "read_artifact" => self.run_storage_tool(call, |ctx| {
                    storage_tools::tool_read_artifact(ctx, &args, cancel)
                }),
                "list_artifacts" => self.run_storage_tool(call, |ctx| {
                    storage_tools::tool_list_artifacts(ctx, &args, cancel)
                }),
                "recall_span" => self.run_storage_tool(call, |ctx| {
                    storage_tools::tool_recall_span(ctx, &args, cancel)
                }),
                "rule_board" => self.run_storage_tool(call, |ctx| {
                    storage_tools::tool_rule_board(ctx, &args, cancel)
                }),
                other => ToolRun::RefusedBeforeEntry {
                    reason: format!("unhandled storage tool {other:?}"),
                },
            },
            ToolRoute::Mcp => mcp::tool_mcp_call(
                self.mcp_client.as_ref(),
                self.owner_user_id,
                &call.name,
                &args,
                cancel,
            ),
            ToolRoute::Browser => match &self.browser {
                Some(browser) => browser.run(self.owner_user_id, &call.name, &args, cancel),
                None => ToolRun::RefusedBeforeEntry { reason: "Browser tools are unavailable for this Turn.".into() },
            },
            ToolRoute::Interactive => self.run_interactive(call, &args, cancel),
            ToolRoute::DomainCli { domain, op } => {
                let Some(ref pool) = self.domain_cli else {
                    return ToolRun::RefusedBeforeEntry {
                        reason: format!(
                            "tool {:?} requires a configured domain CLI pool ({})",
                            call.name,
                            domain.binary_name()
                        ),
                    };
                };
                let resolved_op = if op == "dispatch" {
                    call.name
                        .split_once("__")
                        .map(|(_, suffix)| suffix)
                        .unwrap_or(&call.name)
                } else {
                    op
                };
                let mut payload = args.as_object().cloned().unwrap_or_default();
                payload
                    .entry("workspace".to_owned())
                    .or_insert_with(|| json!(self.workspace.to_string_lossy()));
                payload
                    .entry("owner_user_id".to_owned())
                    .or_insert_with(|| json!(self.owner_user_id));
                payload
                    .entry("conversation_id".to_owned())
                    .or_insert_with(|| json!(self.conversation_id));
                payload
                    .entry("task_id".to_owned())
                    .or_insert_with(|| json!(self.task_id));
                payload
                    .entry("tool_name".to_owned())
                    .or_insert_with(|| json!(call.name));
                pool.run_tool(domain, resolved_op, &Value::Object(payload), cancel)
            }
            ToolRoute::Retired { reason } => ToolRun::RefusedBeforeEntry {
                reason: format!("tool {:?} is unavailable: {reason}", call.name),
            },
        }
    }
}

fn is_human_gate_tool(name: &str) -> bool {
    matches!(name, "ask_human" | "ask_user_question" | "request_approval")
}

#[cfg(test)]
mod tests;
