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
#[cfg(unix)]
pub(in crate::engine) mod managed_file_write;
pub(in crate::engine) mod file_effect_inspection;
pub(super) mod command_background;
#[cfg(target_os = "linux")]
pub(super) mod command_background_records;
#[cfg(target_os = "linux")]
pub(super) mod command_background_wake;
#[cfg(target_os = "linux")]
pub(super) mod command_background_wait;
pub(super) mod command_services;
pub mod project_checkers;
pub use super::client_tool_handoff::ClientOnlyToolPort;
pub(crate) mod command_stdin;
pub mod domain_cli;
pub mod fs_ops;
#[cfg(unix)]
pub(crate) mod project_files;
mod human_guidance;
pub mod mcp;
pub mod registry;
pub mod search;
pub mod storage_tools;
pub(in crate::engine) mod swarm_archive;
#[cfg(target_os = "linux")]
mod swarm_current;
pub(crate) mod paper_build;
pub mod tool_role_policy;
mod resource_tools;
pub(crate) mod resource_download;
pub(super) mod research_discovery;
pub(super) mod response_documents;
pub(super) mod coordinator_report;
pub(in crate::engine) mod coordinator_board;
mod coordinator_report_tasks;
pub(super) mod device_wait;
pub(super) mod timer_create;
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
    SearchCliClient, SearchProviderKind, WebToolConfig, WEB_SEARCH_MAX_QUERY_CHARS,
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
    colab_execution: Option<(PathBuf, Arc<McpHostClient>, resource_tools::colab::HomeWorkspace)>,
    pub web_config: WebToolConfig,
    managed_search_host: Option<Arc<McpHostClient>>,
    pub search_cli: Option<Arc<SearchCliClient>>,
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
            search_cli: None,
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

    pub fn with_web(
        mut self,
        web_config: WebToolConfig,
        search_cli: Option<Arc<SearchCliClient>>,
    ) -> Self {
        self.web_config = web_config;
        self.search_cli = search_cli;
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

    pub(super) fn with_response_publication(mut self, root: response_documents::PublicationRoot) -> Self {
        self.tool_schemas.insert(
            response_documents::NAME.into(),
            response_documents::specification()["function"]["parameters"].clone(),
        );
        self.response_publication = Some(root);
        self
    }

    pub(super) fn with_research_discovery(mut self, model: &str) -> Self {
        self.research_discovery_model = Some(model.to_owned());
        self.tool_schemas.insert("produce_research".into(), research_discovery::specification()["function"]["parameters"].clone());
        self
    }

    pub fn permits_timer_management(context: Option<&Map<String, Value>>) -> bool {
        context.is_some_and(|config| {
            config.get("schedulerEnabled").and_then(Value::as_bool) == Some(true)
                && config.get("plan_mode").or_else(|| config.get("planMode"))
                    .and_then(Value::as_bool) != Some(true)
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
            coordinator_report::specification(binding.accepts_files)["function"]["parameters"].clone(),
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
            CREATE_NAME.into(), create_specification()["function"]["parameters"].clone(),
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
    fn select_working_fact_input(&self, tokens: u64, cancel: &CancelToken) -> Option<super::ports::WorkingFactInput> {
        working_fact_context::select(&self.working_fact_context()?, self.working_files.as_ref()?, tokens, cancel)
    }

    #[cfg(unix)]
    fn prepare_working_fact_input(&self, input: &super::ports::WorkingFactInput, cancel: &CancelToken) -> bool {
        let (Some(ctx), Some(task)) = (self.working_fact_context(), &self.working_files) else {
            return false;
        };
        working_fact_context::prepare(&ctx, task, input, cancel)
    }

    #[cfg(unix)]
    fn confirm_working_fact_input(&self, input: &super::ports::WorkingFactInput, cancel: &CancelToken) {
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
        &self, call: &ToolCall, round: u32, operation_id: &str,
        publish: super::ports::ToolEventPublisher, cancel: &CancelToken,
    ) -> ToolRun {
        if let Some(tool) = self.client_tools.get(&call.name) {
            let Some(registry) = &self.registry else {
                return ToolRun::RefusedBeforeEntry { reason: "Client tool execution has no active Turn owner.".into() };
            };
            return tool.invoke(registry, self.owner_user_id, &self.task_id, call, publish);
        }
        #[cfg(unix)]
        if let Some(run) = self.managed_file_write.as_ref().and_then(|binding| {
            binding.run(self, call, operation_id, &publish, cancel)
        }) {
            return run;
        }
        let _events = self.registry.as_ref().and_then(|registry| {
            (self.command_stdin && call.name == "run_command").then(|| {
                registry.attach_command_events(&self.task_id, &call.id, operation_id, publish)
            }).flatten()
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
        if tofu_contracts::project_file_write::supports_managed_replacement(name) && self.managed_file_write.is_some() {
            return true;
        }
        self.client_tools.contains_key(name)
    }

    fn permits_speculation(&self, call: &ToolCall) -> bool {
        call.name != "read_files"
            || serde_json::from_str::<Value>(&call.arguments)
                .is_ok_and(|args| args["bind_sources"] != true)
    }

    fn stage_offloaded_result(&self, round: u32, call: &ToolCall, artifact: &str, body: &str, preview: &str) {
        #[cfg(unix)]
        if let Some(scope) = &self.working_files {
            scope.tools.attach_archive(round, call, artifact, body, preview);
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
            return if tool.write { EffectClass::Mutating } else { EffectClass::ReadOnly };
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
            && !config.get("plan_mode").or_else(|| config.get("planMode"))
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
            tenant, turn.to_owned(), attempt.to_owned(), claim,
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
            return ToolRun::RefusedBeforeEntry { reason: "Read-only project worker tool scope".into() };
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
                return ToolRun::RefusedBeforeEntry { reason: "Project lifecycle requires the main coordinator".into() };
            };
            return match tool(&args) {
                Ok(value) => ToolRun::Finished { output: value.to_string(), is_error: false },
                Err(output) => ToolRun::Finished { output, is_error: true },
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
                        self.search_cli.as_ref(),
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
    matches!(
        name,
        "ask_human" | "ask_user_question" | "request_approval"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::Barrier;
    use std::thread;

    pub(super) fn temp_workspace(label: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let dir = std::env::temp_dir().join(format!(
            "tofu-tools-{label}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn effect_classes_separate_readonly_from_mutating() {
        let ws = temp_workspace("effects");
        let port = ProductionToolPort::new(ws.clone(), 7, "task-1", None, None);
        for ro in [
            "read_file",
            "read_files",
            "list_dir",
            "list_files",
            "glob",
            "grep_search",
            "search_files",
            "recall_span",
        ] {
            assert_eq!(port.effect_class(ro), EffectClass::ReadOnly, "{ro}");
        }
        for mutating in [
            "write_file",
            "edit_file",
            "run_command",
            "mcp_call",
            "mcp__git__push",
        ] {
            assert_eq!(
                port.effect_class(mutating),
                EffectClass::Mutating,
                "{mutating}"
            );
        }

        assert_eq!(route_for_tool("read_tool_artifact"), None);
        assert_eq!(route_for_tool("read_artifact"), Some(ToolRoute::Storage));

        let hidden = port.run(
            &ToolCall {
                id: "hidden-1".into(),
                name: "read_tool_artifact".into(),
                arguments: json!({"artifact_id": "old"}).to_string(),
            },
            &CancelToken::new(),
        );
        assert!(
            matches!(hidden, ToolRun::RefusedBeforeEntry { .. }),
            "the hidden shim must reach the storage boundary, not the unknown-tool path: {hidden:?}"
        );

        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn ledger_tools_bind_the_execution_frame_and_hide_the_retired_tool() {
        use tofu_storage_client::{ClientConfig, StorageV2Client};

        let client = Arc::new(
            StorageV2Client::new(ClientConfig::new(
                "127.0.0.1",
                1,
                b"0123456789abcdef0123456789abcdef",
                7,
                Some(1),
            ))
            .unwrap(),
        );
        let ctx = StorageToolContext {
            client: &client,
            owner_user_id: 7,
            conversation_id: "conv",
            task_id: "task",
            call_id: "call",
            frame_id: 3,
            pending_subframe_folds: None,
        };
        let recall =
            storage_tools::recall_span_request(&ctx, 1, 2, ctx.frame_id, ctx.frame_id, 0, None);
        assert_eq!(recall["frame_id"], 3);
        assert_eq!(recall["owner_user_id"], 7);
        let (command_id, rules) =
            storage_tools::rule_board_request(&ctx, "set", "style", Some("compact".into()));
        assert_eq!(rules["frame_id"], 3);
        assert_eq!(rules["command_id"], command_id);
        assert!(!command_id.is_empty());

        assert_eq!(route_for_tool("read_tool_artifact"), None);
        assert_eq!(route_for_tool("recall_span"), Some(ToolRoute::Storage));
        assert_eq!(route_for_tool("rule_board"), Some(ToolRoute::Storage));
        assert_eq!(effect_class_for_tool("recall_span"), EffectClass::ReadOnly);
        assert_eq!(effect_class_for_tool("rule_board"), EffectClass::Mutating);
    }

    #[test]
    fn path_escape_and_symlink_escape_are_refused_fail_closed() {
        let ws = temp_workspace("confinement");
        let outside = temp_workspace("outside");
        fs::write(outside.join("secret.txt"), "top-secret").unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside.join("secret.txt"), ws.join("escape_file")).unwrap();
            std::os::unix::fs::symlink(&outside, ws.join("escape_dir")).unwrap();
            std::os::unix::fs::symlink(outside.join("new_dangling.txt"), ws.join("dangling"))
                .unwrap();
        }

        let port = ProductionToolPort::new(ws.clone(), 7, "t1", None, None);
        let cancel = CancelToken::new();

        for bad in [
            "../outside/secret.txt",
            "/etc/passwd",
            "escape_file",
            "escape_dir/secret.txt",
            "escape_dir/new.txt",
            "dangling",
        ] {
            let read_res = port.run(
                &ToolCall {
                    id: "c1".into(),
                    name: "read_file".into(),
                    arguments: json!({"path": bad}).to_string(),
                },
                &cancel,
            );
            assert!(
                matches!(read_res, ToolRun::Finished { is_error: true, .. }),
                "read_file must refuse escape {bad}: {read_res:?}"
            );

            let write_res = port.run(
                &ToolCall {
                    id: "c2".into(),
                    name: "write_file".into(),
                    arguments: json!({"path": bad, "content": "pwn"}).to_string(),
                },
                &cancel,
            );
            assert!(
                matches!(write_res, ToolRun::Finished { is_error: true, .. }),
                "write_file must refuse escape {bad}: {write_res:?}"
            );
        }
        assert!(!outside.join("new.txt").exists());
        assert!(!outside.join("new_dangling.txt").exists());

        let _ = fs::remove_dir_all(&ws);
        let _ = fs::remove_dir_all(&outside);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn read_files_accepts_local_and_registered_ranges_in_one_call() {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixListener;
        use tofu_resource_fabric::{
            network::relay_socket::socket_address,
            workspace_file::{FilePrefix, WorkspaceFileRequest, HARD_READ_MAX_BYTES},
        };

        let root = temp_workspace("registered-file");
        fs::write(root.join("local.txt"), "local").unwrap();
        let relay = UnixListener::bind_addr(&socket_address(&root).unwrap()).unwrap();
        let uri = "tofu://workspace/project/docs/notes.txt";
        let arguments = json!({"reads": [
            {"path": "local.txt"},
            {"path": uri, "start_line": 2, "end_line": 2},
        ]}).to_string();
        let call = ToolCall { id: "read".into(), name: "read_files".into(), arguments };
        let mut port = ProductionToolPort::new(root.clone(), 7, "turn", None, None);
        let cancel = CancelToken::new();
        assert!(matches!(
            port.run(&call, &cancel),
            ToolRun::Finished { is_error: true, output }
                if output.contains("This conversation cannot read registered workspaces.")
        ));
        port.web_config.home_resources = Some(web::HomeResourceEndpoint { data_dir: root.clone(), owner: 7 });
        let peer = thread::spawn(move || {
            let (mut connection, _) = relay.accept().unwrap();
            connection.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut header = [0; 10];
            connection.read_exact(&mut header).unwrap();
            assert_eq!(u64::from_be_bytes(header[..8].try_into().unwrap()), 7);
            let mut payload = vec![0; u16::from_be_bytes(header[8..].try_into().unwrap()) as usize];
            connection.read_exact(&mut payload).unwrap();
            let request: WorkspaceFileRequest = serde_json::from_slice(&payload).unwrap();
            assert_eq!(request.uri, uri);
            assert_eq!(request.max_bytes, HARD_READ_MAX_BYTES);
            let bytes = b"first\nsecond\nthird\n".to_vec();
            let prefix = FilePrefix { total_bytes: bytes.len() as u64, bytes };
            connection.write_all(&[0]).unwrap();
            std::io::copy(&mut prefix.into_reader(), &mut connection).unwrap();
        });
        let output = port.run(&call, &cancel);
        peer.join().unwrap();
        assert_eq!(
            output,
            ToolRun::Finished {
                output: format!("=== local.txt ===\nlocal\n=== {uri} ===\n   2\tsecond\n"),
                is_error: false,
            },
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn download_publishes_only_a_complete_shared_file() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::os::unix::net::UnixListener;
        use tofu_storage_client::ClientConfig;
        use tofu_resource_fabric::{
            changes::{PublicWebReview, PublicWebReviewReason},
            network::{
                public_page::{PublicPage, PublicPageHead},
                relay_socket::{socket_address, PUBLIC_STREAM_FRAME, PUBLIC_STREAM_REVIEW_STATUS, WORKSPACE_UPLOAD_FRAME},
            },
            workspace_mutation::WorkspaceUploadRequest,
            NodeId,
        };

        let root = temp_workspace("shared-download");
        let relay = UnixListener::bind_addr(&socket_address(&root).unwrap()).unwrap();
        let unavailable = TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy = format!("http://{}", unavailable.local_addr().unwrap());
        drop(unavailable);
        let url = "http://assets.example/data.bin";
        let named = "tofu://service/artifact";
        let payload: Vec<u8> = (0..2_500_000).map(|position| (position % 251) as u8).collect();
        let shared = payload.clone();
        let uri = "tofu://workspace/project/files/data.bin";
        let pending = "http://assets.example/pending.bin";
        let home = NodeId::parse("home").unwrap();
        let review = PublicWebReview::new(&PublicPage::parse(pending).unwrap(), &home, &home, PublicWebReviewReason::ShareMissing);
        let expected = review.advice();

        let peer = thread::spawn(move || {
            for (address, bytes, complete, content_type) in [
                (url, shared.as_slice(), true, "application/octet-stream"),
                (url, b"incomplete".as_slice(), false, "application/octet-stream"),
                (named, b"published artifacts today".as_slice(), true, "text/plain"),
                (named, shared.as_slice(), true, "application/octet-stream"),
            ] {
                let (mut socket, _) = relay.accept().unwrap();
                socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut prefix = [0; 10];
                socket.read_exact(&mut prefix).unwrap();
                assert_eq!(u64::from_be_bytes(prefix[..8].try_into().unwrap()), 7);
                let mut request = vec![0; u16::from_be_bytes(prefix[8..].try_into().unwrap()) as usize];
                socket.read_exact(&mut request).unwrap();
                assert_eq!(request[0], PUBLIC_STREAM_FRAME);
                assert_eq!(&request[1..], address.as_bytes());
                let head = PublicPageHead {
                    status: 200, content_type: content_type.into(),
                    location: None, content_length: Some(bytes.len() as u64),
                }.encode().unwrap();
                socket.write_all(&[1]).unwrap();
                for chunk in [head.as_slice(), bytes] {
                    socket.write_all(&(chunk.len() as u32).to_be_bytes()).unwrap();
                    socket.write_all(chunk).unwrap();
                }
                if complete {
                    socket.write_all(&0_u32.to_be_bytes()).unwrap();
                }
            }
            let (mut socket, _) = relay.accept().unwrap();
            socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut prefix = [0; 10];
            socket.read_exact(&mut prefix).unwrap();
            assert_eq!(u64::from_be_bytes(prefix[..8].try_into().unwrap()), 7);
            let mut head = vec![0; u16::from_be_bytes(prefix[8..].try_into().unwrap()) as usize];
            socket.read_exact(&mut head).unwrap();
            assert_eq!(head[0], WORKSPACE_UPLOAD_FRAME);
            let request: WorkspaceUploadRequest = serde_json::from_slice(&head[1..]).unwrap();
            assert_eq!(request.uri, uri);
            assert_eq!(request.file.bytes, shared.len() as u64);
            assert!(!request.file.overwrite);
            let mut body = Vec::new();
            socket.read_to_end(&mut body).unwrap();
            assert!(body == shared);
            socket.write_all(&[0]).unwrap();
            write!(socket, "wrote {} bytes to {uri}", body.len()).unwrap();
            drop(socket);
            let (mut socket, _) = relay.accept().unwrap();
            socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            socket.read_exact(&mut prefix).unwrap();
            let mut frame = vec![0; u16::from_be_bytes(prefix[8..].try_into().unwrap()) as usize];
            socket.read_exact(&mut frame).unwrap();
            assert_eq!(frame[0], PUBLIC_STREAM_FRAME);
            assert_eq!(&frame[1..], pending.as_bytes());
            socket.write_all(&[PUBLIC_STREAM_REVIEW_STATUS]).unwrap();
            serde_json::to_writer(socket, &review).unwrap();
        });
        let client = StorageV2Client::new(ClientConfig::new("127.0.0.1", 1, &[7; 32], 7, None)).unwrap();
        let mut port = ProductionToolPort::new(root.clone(), 7, "turn", None, None)
            .with_storage(Arc::new(client), "conv").with_resource_tools();
        port.web_config.proxy_url = Some(proxy);
        port.web_config.home_resources = Some(web::HomeResourceEndpoint { data_dir: root.clone(), owner: 7 });
        assert_eq!(port.effect_class("download_file"), EffectClass::Mutating);
        let call = |overwrite| ToolCall {
            id: "download".into(), name: "download_file".into(),
            arguments: json!({"url":url,"path":"data.bin","overwrite":overwrite}).to_string(),
        };
        let cancel = CancelToken::new();
        assert!(matches!(port.run(&call(false), &cancel), ToolRun::Finished { is_error: false, .. }));
        assert!(fs::read(root.join("data.bin")).unwrap() == payload);
        assert!(matches!(port.run(&call(true), &cancel), ToolRun::Finished { is_error: true, .. }));
        assert!(fs::read(root.join("data.bin")).unwrap() == payload);
        let read = ToolCall {
            id: "named-read".into(), name: "web_fetch".into(),
            arguments: json!({"url":named}).to_string(),
        };
        assert!(matches!(port.run(&read, &cancel), ToolRun::Finished { output, is_error: false }
            if output.contains("published artifacts today")));
        let registered = ToolCall {
            id: "registered-download".into(), name: "download_file".into(),
            arguments: json!({"url":named,"path":uri}).to_string(),
        };
        assert!(matches!(port.run(&registered, &cancel), ToolRun::Finished { output, is_error: false }
            if output == format!("wrote {} bytes to {uri}", payload.len())));
        let missing = ToolCall {
            id: "download-pending".into(), name: "download_file".into(),
            arguments: json!({"url":pending,"path":"pending.bin"}).to_string(),
        };
        let ToolRun::Finished { output, is_error: true } = port.run(&missing, &cancel)
        else { panic!("expected a download awaiting approval"); };
        assert_eq!(serde_json::from_str::<Value>(&output).unwrap()["service_reviews"], json!([expected]));
        assert!(!root.join("pending.bin").exists());
        peer.join().unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn home_command_binds_named_services_once_and_releases_at_exit() {
        use std::collections::BTreeMap;
        use std::io::{Read, Write};
        use std::os::unix::net::UnixListener;
        use tofu_resource_fabric::{
            network::relay_socket::{socket_address, CommandNetworkPorts, COMMAND_NETWORK_FRAME},
            ServiceId,
        };

        let root = temp_workspace("home-command-tcp");
        let listener = UnixListener::bind_addr(&socket_address(&root).unwrap()).unwrap();
        let call = ToolCall {
            id: "service-command".into(), name: "run_command".into(),
            arguments: json!({
                "command": "printf '%s %s' \"$DB\" \"$OTHER_DB\"",
                "services": {"DB":"tofu://service/db", "OTHER_DB":"tofu://service/db"}
            }).to_string(),
        };
        let cancel = CancelToken::new();
        let mut port = ProductionToolPort::new(root.clone(), 7, "turn", None, None);
        assert!(matches!(port.run(&call, &cancel),
            ToolRun::RefusedBeforeEntry {reason} if reason.contains("cannot use Home TCP")));
        port.web_config.home_resources = Some(web::HomeResourceEndpoint { data_dir: root.clone(), owner: 7 });
        let server = thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut prefix = [0; 10];
            socket.read_exact(&mut prefix).unwrap();
            assert_eq!(u64::from_be_bytes(prefix[..8].try_into().unwrap()), 7);
            let mut payload = vec![0; usize::from(u16::from_be_bytes(prefix[8..].try_into().unwrap()))];
            socket.read_exact(&mut payload).unwrap();
            assert_eq!(payload[0], COMMAND_NETWORK_FRAME);
            assert_eq!(serde_json::from_slice::<Value>(&payload[1..]).unwrap(), json!({"ids":["db"],"pages":[]}));
            let reply = CommandNetworkPorts {
                http: Default::default(),
                tcp: BTreeMap::from([(ServiceId::parse("db").unwrap(), 12345)]),
            };
            socket.write_all(&reply.encode().unwrap()).unwrap();
            assert_eq!(socket.read(&mut [0]).unwrap(), 0);
        });
        assert!(matches!(port.run(&call, &cancel), ToolRun::Finished {output, is_error: false}
            if output.contains("127.0.0.1:12345 127.0.0.1:12345")));
        server.join().unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn run_command_routes_a_registered_directory_through_home() {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixListener;
        use tofu_resource_fabric::{
            network::relay_socket::{socket_address, WORKSPACE_EXEC_FRAME},
            workspace_execution::WorkspaceExecRequest,
        };

        let root = temp_workspace("registered-command");
        let relay = UnixListener::bind_addr(&socket_address(&root).unwrap()).unwrap();
        let cwd = "tofu://workspace/project/files/subdir";
        let call = ToolCall {
            id: "work".into(), name: "run_command".into(),
            arguments: json!({"cwd":cwd,"command":"pwd","timeout_seconds":15,"services":{"DB_ADDR":"tofu://service/db"}}).to_string(),
        };
        let named = ToolCall {
            id: "named".into(), name: "run_command".into(),
            arguments: json!({
                "workspace":"Shared Reports","cwd":"files/subdir","runtimes":["git"],
                "command":"pwd","timeout_seconds":15,
                "services":{"DB_ADDR":"tofu://service/db", "SOURCE_URL":"https://docs.example/manual"}
            }).to_string(),
        };
        let mut port = ProductionToolPort::new(root.clone(), 7, "turn", None, None);
        let cancel = CancelToken::new();
        assert!(matches!(port.run(&call, &cancel), ToolRun::RefusedBeforeEntry { .. }));
        port.web_config.home_resources = Some(web::HomeResourceEndpoint { data_dir: root.clone(), owner: 7 });

        let peer = thread::spawn(move || {
            for address in [Some(cwd), None] {
                let (mut stream, _) = relay.accept().unwrap();
                stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut header = [0; 10];
                stream.read_exact(&mut header).unwrap();
                assert_eq!(u64::from_be_bytes(header[..8].try_into().unwrap()), 7);
                let mut data = vec![0; u16::from_be_bytes(header[8..].try_into().unwrap()) as usize];
                stream.read_exact(&mut data).unwrap();
                assert_eq!(data[0], WORKSPACE_EXEC_FRAME);
                let request: WorkspaceExecRequest = serde_json::from_slice(&data[1..]).unwrap();
                if let Some(address) = address {
                    assert_eq!(request.uri, address);
                    assert!(request.selection.is_none() && request.runtimes.is_empty());
                } else {
                    assert!(request.uri.is_empty());
                    let selection = request.selection.unwrap();
                    assert_eq!(selection.workspace, "Shared Reports");
                    assert_eq!(selection.path.as_deref(), Some("files/subdir"));
                    assert!(request.runtimes.contains("git"));
                }
                assert_eq!(request.command, "pwd");
                assert_eq!(request.timeout_seconds, Some(15.0));
                let services = if address.is_some() {
                    json!({"DB_ADDR":"db"})
                } else {
                    json!({"DB_ADDR":"db", "SOURCE_URL":"https://docs.example/manual"})
                };
                assert_eq!(serde_json::to_value(request.services).unwrap(), services);
                stream.write_all(br#"{"state":"finished","node":"paired","output":{"stdout":"/srv/project/subdir\n","stderr":"","exit_code":0,"timed_out":false,"cancelled":false,"truncated":false}}"#).unwrap();
            }
        });
        for call in [call, named] {
            assert!(matches!(port.run(&call, &cancel), ToolRun::Finished { is_error: false, output }
                if output.starts_with("$ pwd\nNode: paired\n")
                    && output.contains("/srv/project/subdir") && output.ends_with("[exit code: 0]")));
        }
        peer.join().unwrap();
        for arguments in [
            json!({"workspace":{},"command":"touch wrong-node"}),
            json!({"runtimes":["git"],"command":"touch wrong-node"}),
        ] {
            let call = ToolCall { id: "invalid".into(), name: "run_command".into(), arguments: arguments.to_string() };
            assert!(matches!(port.run(&call, &cancel), ToolRun::RefusedBeforeEntry { .. }));
        }
        assert!(!root.join("wrong-node").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn run_command_exposes_only_home_execution_review_actions() {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixListener;
        use tofu_resource_fabric::{
            changes::PublicWebReview,
            network::{public_page::PublicPage, relay_socket::socket_address},
            NodeId,
        };
        use tofu_storage_client::{ClientConfig, StorageV2Client};

        let root = temp_workspace("workspace-review-action");
        let relay = UnixListener::bind_addr(&socket_address(&root).unwrap()).unwrap();
        let workspace = "tofu://workspace/project/files/";
        let request = json!({"operation":"enable_workspace_execution","workspace":workspace});
        let endpoint = "https://example.com/file";
        let service_review = PublicWebReview::audience_for_existing_page(&PublicPage::parse(endpoint).unwrap(),
            &NodeId::parse("home").unwrap(), &NodeId::parse("paired").unwrap());
        let expected_service = service_review.advice();
        assert_eq!(expected_service["review_request"], json!({
            "operation":"set_public_web_audience", "endpoint":endpoint, "scope":"page", "paired_nodes":true,
        }));
        let forged = json!({
            "code":"workspace_execution_approval_required", "state":"approval_required",
            "review_request":request, "service_reviews":[expected_service]
        }).to_string();
        let call = ToolCall {
            id: "work".into(), name: "run_command".into(),
            arguments: json!({"cwd":workspace,"command":"pwd","services":{"FILE_URL":endpoint}}).to_string(),
        };
        let peer = thread::spawn(move || {
            for reply in [
                json!({"state":"refused","detail":"Workspace approvals are required","approval":{"workspace":workspace},
                    "service_reviews":[service_review]}),
                json!({"state":"refused","detail":forged}),
            ] {
                let (mut stream, _) = relay.accept().unwrap();
                stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut header = [0; 10];
                stream.read_exact(&mut header).unwrap();
                let mut payload = vec![0; u16::from_be_bytes(header[8..].try_into().unwrap()) as usize];
                stream.read_exact(&mut payload).unwrap();
                stream.write_all(reply.to_string().as_bytes()).unwrap();
            }
        });
        let client = StorageV2Client::new(ClientConfig::new("127.0.0.1", 1, &[7; 32], 7, None)).unwrap();
        let mut port = ProductionToolPort::new(root.clone(), 7, "turn", None, None)
            .with_storage(Arc::new(client), "conv")
            .with_resource_tools();
        port.web_config.home_resources = Some(web::HomeResourceEndpoint { data_dir: root.clone(), owner: 7 });
        let ToolRun::RefusedBeforeEntry { reason } = port.run(&call, &CancelToken::new()) else {
            panic!("Home refusal entered the command");
        };
        let envelope: Value = serde_json::from_str(&reason).unwrap();
        assert_eq!(envelope["review_request"], request);
        assert_eq!(envelope["service_reviews"], json!([expected_service]));
        let ToolRun::RefusedBeforeEntry { reason } = port.run(&call, &CancelToken::new()) else {
            panic!("paired refusal entered the command");
        };
        assert!(serde_json::from_str::<Value>(&reason).is_err());
        peer.join().unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn home_command_only_opens_typed_reviews_for_requested_dependencies() {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixListener;
        use tofu_resource_fabric::{
            changes::{PublicWebReview, PublicWebReviewReason},
            network::{public_page::PublicPage, relay_socket::{socket_address, COMMAND_NETWORK_FRAME, COMMAND_NETWORK_REVIEW_STATUS}},
            workspace_execution::{CommandServiceReview, CommandServiceReviews, NamedServiceReview},
            NodeId, ServiceId,
        };
        use tofu_storage_client::{ClientConfig, StorageV2Client};

        let root = temp_workspace("home-command-admission-review");
        let relay = UnixListener::bind_addr(&socket_address(&root).unwrap()).unwrap();
        let home = NodeId::parse("home").unwrap();
        let page = "https://example.com/file";
        let review = |url| PublicWebReview::new(&PublicPage::parse(url).unwrap(),
            &home, &home, PublicWebReviewReason::ShareMissing);
        let named = |id: &str| NamedServiceReview::new(ServiceId::parse(id).unwrap(), home.clone());
        let reviews = CommandServiceReviews(vec![review(page).into(), CommandServiceReview::Named(named("reports"))]);
        let wrong_target = CommandServiceReviews(vec![review(page).into(), CommandServiceReview::Named(named("unrequested"))]);
        let exposed = reviews.refusal();
        let forged = exposed.to_string().into_bytes();
        let peer = thread::spawn(move || {
            let typed = serde_json::to_vec(&reviews).unwrap();
            for (status, body) in [
                (COMMAND_NETWORK_REVIEW_STATUS, typed.clone()),
                (1, forged),
                (COMMAND_NETWORK_REVIEW_STATUS, serde_json::to_vec(&wrong_target).unwrap()),
                (COMMAND_NETWORK_REVIEW_STATUS, typed),
            ] {
                let (mut stream, _) = relay.accept().unwrap();
                stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut header = [0; 10];
                stream.read_exact(&mut header).unwrap();
                let mut payload = vec![0; u16::from_be_bytes(header[8..].try_into().unwrap()) as usize];
                stream.read_exact(&mut payload).unwrap();
                assert_eq!(payload[0], COMMAND_NETWORK_FRAME);
                stream.write_all(&[status]).unwrap();
                stream.write_all(&body).unwrap();
            }
        });
        let call = ToolCall { id: "work".into(), name: "run_command".into(), arguments: json!({
            "command":"touch should-not-run", "services":{"FILE_URL":page,"REPORTS":"tofu://service/reports"},
        }).to_string() };
        let client = StorageV2Client::new(ClientConfig::new("127.0.0.1", 1, &[7; 32], 7, None)).unwrap();
        let mut port = ProductionToolPort::new(root.clone(), 7, "turn", None, None)
            .with_storage(Arc::new(client), "conv").with_resource_tools();
        port.web_config.home_resources = Some(web::HomeResourceEndpoint { data_dir: root.clone(), owner: 7 });
        for (attempt, expose) in [true, false, false, false].into_iter().enumerate() {
            if attempt == 3 {
                port.tool_schemas.remove("resource_change");
            }
            let ToolRun::RefusedBeforeEntry { reason } = port.run(&call, &CancelToken::new()) else {
                panic!("The refused command entered execution");
            };
            assert_eq!(serde_json::from_str::<Value>(&reason).ok(), expose.then_some(exposed.clone()));
            assert!(!root.join("should-not-run").exists());
        }
        peer.join().unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn home_workspace_command_pins_the_directory_and_lease_until_cancelled() {
        use std::io::Read;
        use std::os::unix::{fs::symlink, net::UnixListener};
        use tofu_resource_fabric::{
            migration::open_workspace_directory,
            network::relay_socket::{socket_address, HomeWorkspaceCommand, WORKSPACE_EXEC_FRAME},
            workspace_execution::WorkspaceExecRequest,
        };

        let home = temp_workspace("home-workspace-command");
        let root = home.join("approved");
        let held = home.join("opened");
        let outside = home.join("outside");
        let default = home.join("default");
        for directory in [&root, &outside, &default] {
            fs::create_dir(directory).unwrap();
        }
        let lock_path = home.join("binding.lock");
        fs::File::create(&lock_path).unwrap();
        let relay = UnixListener::bind_addr(&socket_address(&home).unwrap()).unwrap();
        let mut port = ProductionToolPort::new(default.clone(), 7, "turn", None, None);
        port.web_config.home_resources = Some(web::HomeResourceEndpoint { data_dir: home.clone(), owner: 7 });
        let cancel = CancelToken::new();
        let peer_root = root.clone();
        let peer_held = held.clone();
        let peer_lock = lock_path.clone();
        let peer_outside = outside.clone();
        let peer = thread::spawn(move || {
            for (runtime, move_directory) in [("absent-fixture-toolchain", false), ("git", true)] {
                let (stream, _) = relay.accept().unwrap();
                stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut stream_ref = &stream;
                let mut prefix = [0; 10];
                stream_ref.read_exact(&mut prefix).unwrap();
                assert_eq!(u64::from_be_bytes(prefix[..8].try_into().unwrap()), 7);
                let mut frame = vec![0; usize::from(u16::from_be_bytes(prefix[8..].try_into().unwrap()))];
                stream_ref.read_exact(&mut frame).unwrap();
                assert_eq!(frame[0], WORKSPACE_EXEC_FRAME);
                let request: WorkspaceExecRequest = serde_json::from_slice(&frame[1..]).unwrap();
                assert!(request.home_only);
                assert!(request.runtimes.contains(runtime));
                assert_eq!(request.selection.unwrap().workspace, "Home project");
                let directory = open_workspace_directory(&peer_root, "").unwrap();
                let lease = fs::File::options().read(true).write(true).open(&peer_lock).unwrap();
                lease.try_lock_shared().unwrap();
                if move_directory {
                    fs::rename(&peer_root, &peer_held).unwrap();
                    symlink(&peer_outside, &peer_root).unwrap();
                }
                HomeWorkspaceCommand::new(directory, lease.into()).send(stream).unwrap();
            }
        });

        let call = |runtime: &str, command: &str| ToolCall {
            id: "home-workspace".into(), name: "run_command".into(),
            arguments: json!({"workspace":"Home project","runtimes":[runtime],"command":command,
                "env":{"RESOURCE_TEST_VALUE":"bound"},"timeout_seconds":15}).to_string(),
        };
        let result = port.run(&call("absent-fixture-toolchain", "touch should-not-run"), &cancel);
        assert!(matches!(result, ToolRun::RefusedBeforeEntry { reason } if reason.contains("absent-fixture-toolchain")));
        assert!(!root.join("should-not-run").exists());
        let runner_cancel = cancel.clone();
        let runner = thread::spawn(move || port.run(&call("git",
            "printf '%s' \"$RESOURCE_TEST_VALUE\" > value; ls -l /proc/$$/fd > descriptors; touch ready; while test ! -e release; do sleep 0.02; done; touch expected-stop",
        ), &runner_cancel));
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !held.join("ready").exists() && !runner.is_finished() && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(fs::read(held.join("value")).unwrap(), b"bound");
        assert!(fs::read_to_string(held.join("descriptors")).unwrap().contains("binding.lock"));
        assert!(!outside.join("value").exists());
        assert!(!default.join("value").exists());
        // Release the fixture relay’s copy before checking the command-owned lease.
        peer.join().unwrap();
        let lock = fs::File::options().read(true).write(true).open(lock_path).unwrap();
        assert!(lock.try_lock().is_err(), "The running command lost its migration lease.");
        cancel.cancel("user_stop");
        assert!(matches!(runner.join().unwrap(), ToolRun::Cancelled { entered: true }));
        // The command reaps its shell and signals its process group. An
        // inherited lease remains pinned until the kernel exits a descendant.
        let release_deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            match lock.try_lock() {
                Ok(()) => break,
                Err(std::fs::TryLockError::WouldBlock) if std::time::Instant::now() < release_deadline => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("Cancelled command still holds its workspace lease: {error}"),
            }
        }
        assert!(!held.join("expected-stop").exists());
        fs::remove_dir_all(home).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn run_command_uses_the_selected_workspace_directory_and_reports_its_address() {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixListener;
        use tofu_resource_fabric::{
            network::relay_socket::{socket_address, HomeWorkspaceCommand, COMMAND_NETWORK_FRAME, WORKSPACE_EXEC_FRAME},
            workspace::WorkspaceRequirements,
            workspace_execution::WorkspaceExecRequest,
        };

        let root = temp_workspace("candidate-command");
        let selected = root.join("selected");
        fs::create_dir(&selected).unwrap();
        let directory = fs::File::open(&selected).unwrap();
        let lease = fs::File::create(root.join("migration.lock")).unwrap();
        lease.try_lock_shared().unwrap();
        let relay = UnixListener::bind_addr(&socket_address(&root).unwrap()).unwrap();
        let address = "tofu://workspace/chosen/files/";
        let peer = thread::spawn(move || {
            let (mut stream, _) = relay.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut header = [0; 10];
            stream.read_exact(&mut header).unwrap();
            let mut payload = vec![0; u16::from_be_bytes(header[8..].try_into().unwrap()) as usize];
            stream.read_exact(&mut payload).unwrap();
            assert_eq!(payload[0], WORKSPACE_EXEC_FRAME);
            let request: WorkspaceExecRequest = serde_json::from_slice(&payload[1..]).unwrap();
            assert!(request.uri.is_empty() && request.selection.is_none());
            assert_eq!(serde_json::to_value(&request.workspace_candidates).unwrap(), json!("registered"));
            assert_eq!(request.home_runtime_path.as_deref(), Some("/usr/bin:/bin"));
            assert!(request.inherit.runtimes && request.inherit.services);
            let requirements = WorkspaceRequirements {
                runtimes: ["git".into()].into(),
                services: [("DATABASE_ADDR".into(), "tofu://service/db".into())].into(),
            };
            let command = HomeWorkspaceCommand::new(directory.into(), lease.into())
                .with_workspace_address(address.into()).with_inherited_requirements(requirements);
            command.send(&stream).unwrap();
            stream.write_all(&command.reply_payload().unwrap()).unwrap();
            drop(stream);

            let (mut stream, _) = relay.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            stream.read_exact(&mut header).unwrap();
            let mut payload = vec![0; u16::from_be_bytes(header[8..].try_into().unwrap()) as usize];
            stream.read_exact(&mut payload).unwrap();
            assert_eq!(payload[0], COMMAND_NETWORK_FRAME);
            assert_eq!(serde_json::from_slice::<Value>(&payload[1..]).unwrap(),
                json!({"ids":["db"],"pages":[]}));
            let reply = br#"{"http":[],"tcp":{"db":4321}}"#;
            stream.write_all(&[0]).unwrap();
            stream.write_all(&(reply.len() as u16).to_be_bytes()).unwrap();
            stream.write_all(reply).unwrap();
        });
        let mut port = ProductionToolPort::new(root.clone(), 7, "turn", None, None);
        port.web_config.home_resources = Some(web::HomeResourceEndpoint { data_dir: root.clone(), owner: 7 });
        let call = ToolCall {
            id: "choose".into(), name: "run_command".into(),
            arguments: json!({
                "workspace_candidates":"registered", "env":{"PATH":"/usr/bin:/bin"},
                "command":"test \"$DATABASE_ADDR\" = 127.0.0.1:4321 && printf selected > output",
            }).to_string(),
        };
        let result = port.run(&call, &CancelToken::new());
        assert!(matches!(result, ToolRun::Finished { output, is_error: false }
            if output.starts_with(&format!("Node: home\nWorkspace: {address}\n"))));
        assert_eq!(fs::read_to_string(selected.join("output")).unwrap(), "selected");
        assert!(!root.join("output").exists());
        peer.join().unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn stopping_a_registered_command_waits_for_the_nodes_receipt() {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixListener;
        use tofu_resource_fabric::network::relay_socket::{socket_address, WORKSPACE_EXEC_STOP};

        let root = temp_workspace("stop-registered-command");
        let relay = UnixListener::bind_addr(&socket_address(&root).unwrap()).unwrap();
        let mut port = ProductionToolPort::new(root.clone(), 7, "turn", None, None);
        port.web_config.home_resources = Some(web::HomeResourceEndpoint { data_dir: root.clone(), owner: 7 });
        let call = ToolCall {
            id: "work".into(), name: "run_command".into(),
            arguments: json!({"cwd":"tofu://workspace/project/files","command":"pwd"}).to_string(),
        };
        let stop = CancelToken::new();
        let peer_stop = stop.clone();
        let peer = thread::spawn(move || {
            let (mut stream, _) = relay.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut header = [0; 10];
            stream.read_exact(&mut header).unwrap();
            let mut payload = vec![0; u16::from_be_bytes(header[8..].try_into().unwrap()) as usize];
            stream.read_exact(&mut payload).unwrap();
            peer_stop.cancel("user_stop");
            let mut signal = [0];
            stream.read_exact(&mut signal).unwrap();
            assert_eq!(signal, [WORKSPACE_EXEC_STOP]);
            stream.write_all(br#"{"state":"stopped","entered":true}"#).unwrap();
        });
        assert!(matches!(port.run(&call, &stop), ToolRun::Cancelled { entered: true }));
        peer.join().unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn ordinary_mutations_use_registered_addresses_and_preserve_unknown_effects() {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixListener;
        use tofu_resource_fabric::{
            network::relay_socket::socket_address,
            workspace_mutation::{FileMutation, WorkspaceMutationRequest},
        };

        let root = temp_workspace("registered-mutation");
        let uri = "tofu://workspace/project/docs/notes.txt";
        let relay = UnixListener::bind_addr(&socket_address(&root).unwrap()).unwrap();
        let mut port = ProductionToolPort::new(root.clone(), 7, "turn", None, None);
        let cancel = CancelToken::new();
        let run = |port: &ProductionToolPort, name: &str, args: Value| port.run(
            &ToolCall { id: name.into(), name: name.into(), arguments: args.to_string() },
            &cancel,
        );
        let write = json!({"path": uri, "content": "hello", "overwrite": false});
        assert!(matches!(run(&port, "write_file", write.clone()), ToolRun::RefusedBeforeEntry { .. }));
        port.web_config.home_resources = Some(web::HomeResourceEndpoint { data_dir: root.clone(), owner: 7 });
        assert!(matches!(run(&port, "multi_edit", json!({
            "path": uri,
            "edits": [
                {"target": "hello", "replacement": "first"},
                {"path": "local.txt", "target": "hello", "replacement": "second"}
            ],
        })), ToolRun::RefusedBeforeEntry { .. }));

        let peer = thread::spawn(move || {
            let receive = || {
                let (mut connection, _) = relay.accept().unwrap();
                connection.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut header = [0; 10];
                connection.read_exact(&mut header).unwrap();
                assert_eq!(u64::from_be_bytes(header[..8].try_into().unwrap()), 7);
                assert_eq!(&header[8..], &[0, 0]);
                let mut bytes = Vec::new();
                connection.read_to_end(&mut bytes).unwrap();
                let request: WorkspaceMutationRequest = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(request.uri, uri);
                (connection, request.operation)
            };
            let (mut connection, write) = receive();
            assert!(matches!(write, FileMutation::Write { content, append: false, overwrite: false } if content == "hello"));
            connection.write_all(b"\x00wrote 5 bytes").unwrap();
            drop(connection);
            let (_connection, edit) = receive();
            assert!(matches!(edit, FileMutation::Edit { edits }
                if edits.len() == 1 && edits[0].target == "hello" && edits[0].replacement == "world"));
            // Lose the receipt after the peer has read the entire mutation.
        });
        assert_eq!(run(&port, "write_file", write), ToolRun::Finished {
            output: "wrote 5 bytes".into(), is_error: false,
        });
        assert!(matches!(run(&port, "edit_file", json!({
            "path": uri, "anchor": "hello", "content": "world",
        })), ToolRun::LostAfterEntry { detail } if detail.contains("Read the file before retrying")));
        peer.join().unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn list_files_returns_workspace_addresses_ready_for_read_files() {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixListener;
        use tofu_resource_fabric::{
            network::relay_socket::socket_address,
            workspace_file::{FilePrefix, WorkspaceReadRequest},
        };

        let root = temp_workspace("registered-directory");
        let relay = UnixListener::bind_addr(&socket_address(&root).unwrap()).unwrap();
        let mut specs = Vec::new();
        ProductionToolPort::advertise_resources(&mut specs, false);
        let list_spec = specs.iter().find(|spec| spec["function"]["name"] == "list_files").unwrap();
        assert_eq!(list_spec["function"]["parameters"], builtin_tool_schemas()["list_files"]);
        let uri = "tofu://workspace/project/docs/";
        let call = ToolCall {
            id: "list".into(),
            name: "list_files".into(),
            arguments: json!({"path": uri, "recursive": true, "max_entries": 4}).to_string(),
        };
        let mut port = ProductionToolPort::new(root.clone(), 7, "turn", None, None);
        let cancel = CancelToken::new();
        assert!(matches!(
            port.run(&call, &cancel),
            ToolRun::Finished { is_error: true, output }
                if output.contains("This conversation cannot read registered workspaces.")
        ));
        port.web_config.home_resources = Some(web::HomeResourceEndpoint { data_dir: root.clone(), owner: 7 });
        let peer = thread::spawn(move || {
            let (mut connection, _) = relay.accept().unwrap();
            connection.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut header = [0; 10];
            connection.read_exact(&mut header).unwrap();
            assert_eq!(u64::from_be_bytes(header[..8].try_into().unwrap()), 7);
            let mut payload = vec![0; u16::from_be_bytes(header[8..].try_into().unwrap()) as usize];
            connection.read_exact(&mut payload).unwrap();
            let WorkspaceReadRequest::Directory(request) = serde_json::from_slice(&payload).unwrap() else {
                panic!("expected a directory request");
            };
            assert_eq!(request.uri, uri);
            assert!(request.directory.recursive);
            assert_eq!(request.directory.max_entries, 4);
            let bytes = json!({
                "entries": [{"path": "sub dir","size": null},{"path": "sub dir/Field notes 例.txt","size": 5}],
                "truncated": false,
            }).to_string().into_bytes();
            let prefix = FilePrefix { total_bytes: bytes.len() as u64, bytes };
            connection.write_all(&[0]).unwrap();
            std::io::copy(&mut prefix.into_reader(), &mut connection).unwrap();
        });
        let output = port.run(&call, &cancel);
        peer.join().unwrap();
        assert_eq!(
            output,
            ToolRun::Finished {
                output: format!("{uri}sub%20dir/\n{uri}sub%20dir/Field%20notes%20%E4%BE%8B.txt\t(5 bytes)"),
                is_error: false,
            },
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn read_file_handles_bounded_ranges_and_refuses_binary() {
        let ws = temp_workspace("read");
        fs::write(ws.join("lines.txt"), "L1\nL2\nL3\nL4\nL5\n").unwrap();
        fs::write(ws.join("bin.dat"), b"\x7fELF\x00\x01\x02\x03").unwrap();

        let port = ProductionToolPort::new(ws.clone(), 7, "t1", None, None);
        let cancel = CancelToken::new();

        let range = port.run(
            &ToolCall {
                id: "r1".into(),
                name: "read_file".into(),
                arguments: json!({"path": "lines.txt", "start_line": 2, "end_line": 4}).to_string(),
            },
            &cancel,
        );
        match range {
            ToolRun::Finished { output, is_error } => {
                assert!(!is_error);
                assert!(output.contains("2\tL2"));
                assert!(output.contains("3\tL3"));
                assert!(output.contains("4\tL4"));
                assert!(!output.contains("L1"));
                assert!(!output.contains("L5"));
            }
            other => panic!("unexpected {other:?}"),
        }

        let bin = port.run(
            &ToolCall {
                id: "r2".into(),
                name: "read_file".into(),
                arguments: json!({"path": "bin.dat"}).to_string(),
            },
            &cancel,
        );
        match bin {
            ToolRun::Finished { output, is_error } => {
                assert!(is_error);
                assert!(output.contains("binary"), "{output}");
            }
            other => panic!("unexpected {other:?}"),
        }

        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn per_path_mutex_serializes_concurrent_edits_reentrantly_without_workspace_lease() {
        let ws = temp_workspace("edit-mutex");
        let shared_file = ws.join("counter.txt");
        fs::write(&shared_file, "a:0\nb:0\nc:0\nd:0\n").unwrap();
        fs::write(ws.join("other.txt"), "hello\n").unwrap();

        let mutex = Arc::new(FileEditMutex::new());

        // 1. Reentrant lock on the same thread succeeds without deadlock and cleans table on drop.
        {
            let _g1 = mutex.lock_paths(&[shared_file.clone(), ws.join("other.txt")]);
            let _g2 = mutex.lock_paths(&[ws.join("other.txt"), shared_file.clone()]);
            assert_eq!(mutex.active_entry_count(), 2);
        }
        assert_eq!(mutex.active_entry_count(), 0);

        // 2. Concurrent edits to the SAME file lose zero updates!
        let barrier = Arc::new(Barrier::new(4));
        let keys = ["a", "b", "c", "d"];
        let handles: Vec<_> = keys
            .into_iter()
            .map(|k| {
                let ws_c = ws.clone();
                let m_c = Arc::clone(&mutex);
                let b_c = Arc::clone(&barrier);
                thread::spawn(move || {
                    b_c.wait();
                    let args = json!({
                        "path": "counter.txt",
                        "target": format!("{k}:0"),
                        "replacement": format!("{k}:1"),
                    });
                    let result = fs_ops::tool_edit_file(&ws_c, &m_c, &args, |_| unreachable!());
                    assert!(matches!(result, ToolRun::Finished { is_error: false, .. }), "edit {k} failed: {result:?}");
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let final_text = fs::read_to_string(&shared_file).unwrap();
        assert_eq!(final_text, "a:1\nb:1\nc:1\nd:1\n");
        assert_eq!(mutex.active_entry_count(), 0);

        // 3. Disjoint files run concurrently (NO workspace lease blocking other paths!).
        let p1 = ws.join("file1.txt");
        let p2 = ws.join("file2.txt");
        let disjoint_barrier = Arc::new(Barrier::new(2));
        let m1 = Arc::clone(&mutex);
        let m2 = Arc::clone(&mutex);
        let b1 = Arc::clone(&disjoint_barrier);
        let b2 = Arc::clone(&disjoint_barrier);
        let t1 = thread::spawn(move || {
            let _g = m1.lock_paths(std::slice::from_ref(&p1));
            b1.wait();
        });
        let t2 = thread::spawn(move || {
            let _g = m2.lock_paths(std::slice::from_ref(&p2));
            b2.wait();
        });
        t1.join().unwrap();
        t2.join().unwrap();
        assert_eq!(mutex.active_entry_count(), 0);

        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn list_dir_glob_and_grep_search_ignore_vcs_and_build_dirs() {
        let ws = temp_workspace("search");
        fs::create_dir_all(ws.join("src")).unwrap();
        fs::create_dir_all(ws.join(".git")).unwrap();
        fs::create_dir_all(ws.join("target")).unwrap();
        fs::create_dir_all(ws.join("node_modules/pkg")).unwrap();

        fs::write(
            ws.join("src/main.rs"),
            "fn main() { println!(\"NEEDLE\"); }\n",
        )
        .unwrap();
        fs::write(
            ws.join("src/lib.rs"),
            "pub fn helper() -> &'static str { \"needle\" }\n",
        )
        .unwrap();
        fs::write(ws.join(".git/config"), "NEEDLE in git\n").unwrap();
        fs::write(ws.join("target/out.rs"), "NEEDLE in target\n").unwrap();
        fs::write(ws.join("node_modules/pkg/index.js"), "NEEDLE in nm\n").unwrap();

        let port = ProductionToolPort::new(ws.clone(), 7, "t1", None, None);
        let cancel = CancelToken::new();

        let glob_res = port.run(
            &ToolCall {
                id: "g1".into(),
                name: "glob".into(),
                arguments: json!({"pattern": "**/*.rs"}).to_string(),
            },
            &cancel,
        );
        match glob_res {
            ToolRun::Finished { output, is_error } => {
                assert!(!is_error);
                assert!(output.contains("src/main.rs"), "{output}");
                assert!(output.contains("src/lib.rs"), "{output}");
                assert!(!output.contains("target/out.rs"), "{output}");
            }
            other => panic!("unexpected {other:?}"),
        }

        let grep_res = port.run(
            &ToolCall {
                id: "s1".into(),
                name: "grep_search".into(),
                arguments: json!({"query": "NEEDLE", "case_insensitive": true}).to_string(),
            },
            &cancel,
        );
        match grep_res {
            ToolRun::Finished { output, is_error } => {
                assert!(!is_error);
                assert!(output.contains("src/main.rs:1:"), "{output}");
                assert!(output.contains("src/lib.rs:1:"), "{output}");
                assert!(!output.contains(".git"), "{output}");
                assert!(!output.contains("target"), "{output}");
                assert!(!output.contains("node_modules"), "{output}");
            }
            other => panic!("unexpected {other:?}"),
        }

        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn run_command_uses_the_managed_scratch_and_refuses_when_it_is_unavailable() {
        let ws = temp_workspace("cmd-scratch");
        let root_dir = std::env::temp_dir().join(format!(
            "tofu-scratch-port-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let root = crate::engine::scratch::ScratchRoot::open_at(root_dir.clone()).unwrap();
        let port = ProductionToolPort::new(ws.clone(), 7, "task-scratch", None, None)
            .with_scratch(ScratchBinding::Ready(Arc::new(root)));
        let result = port.run(
            &ToolCall {
                id: "call-scratch".into(),
                name: "run_command".into(),
                arguments: json!({"command": "printf '%s' \"$TMPDIR\""}).to_string(),
            },
            &CancelToken::new(),
        );
        match result {
            ToolRun::Finished { output, is_error } => {
                assert!(!is_error, "{output}");
                assert!(output.contains(&root_dir.to_string_lossy().to_string()), "{output}");
                assert!(output.contains("/engine-"), "{output}");
            }
            other => panic!("expected a finished command, got {other:?}"),
        }
        drop(port);

        let refused = ProductionToolPort::new(ws.clone(), 7, "task-no-scratch", None, None)
            .with_scratch(ScratchBinding::Unavailable("scratch disk missing".into()))
            .run(
                &ToolCall {
                    id: "call-no-scratch".into(),
                    name: "run_command".into(),
                    arguments: json!({"command": "true"}).to_string(),
                },
                &CancelToken::new(),
            );
        assert!(matches!(
            refused,
            ToolRun::RefusedBeforeEntry { ref reason } if reason.contains("scratch disk missing")
        ));

        let _ = fs::remove_dir_all(&ws);
        let _ = fs::remove_dir_all(root_dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn run_command_sets_child_oom_score_adj_1000_scrubs_env_and_preserves_parent() {
        let ws = temp_workspace("cmd-oom");
        let parent_oom = fs::read_to_string("/proc/self/oom_score_adj")
            .unwrap()
            .trim()
            .to_owned();

        let outcome = execute_command(
            &CommandSpec {
                command: "cat /proc/self/oom_score_adj".into(),
                cwd: ws.clone(),
                timeout: Some(Duration::from_secs(5)),
                extra_env: Default::default(),
                owner_user_id: 7,
                task_id: "t-oom".into(),
                tool_call_id: "call-oom".into(),
                registry: None,
            },
            &CancelToken::new(),
        );
        assert_eq!(outcome.exit_code, Some(0), "stderr: {}", outcome.stderr);
        assert!(!outcome.timed_out);
        assert!(!outcome.cancelled);
        assert_eq!(outcome.error_kind, None);
        // If kernel permits unprivileged writes to oom_score_adj, child MUST be 1000.
        if fs::OpenOptions::new()
            .write(true)
            .open("/proc/self/oom_score_adj")
            .is_ok()
        {
            assert_eq!(outcome.stdout.trim(), "1000");
        }
        // Parent's own OOM score MUST remain completely untouched!
        let parent_oom_after = fs::read_to_string("/proc/self/oom_score_adj")
            .unwrap()
            .trim()
            .to_owned();
        assert_eq!(parent_oom_after, parent_oom);

        // Verify sensitive environment scrubbing catches credentials and storage handles.
        let scrubbed = scrub_environment([
            ("PATH".into(), "/usr/bin".into()),
            ("HOME".into(), "/home/test".into()),
            ("OPENAI_API_KEY".into(), "sk-secret".into()),
            ("GITHUB_TOKEN".into(), "ghp_secret".into()),
            ("MY_SECRET".into(), "xyz".into()),
            ("TOFU_STORAGE_TOKEN".into(), "priv".into()),
            (
                "TOFU_STORAGE_CONNECTION_FILE".into(),
                "/data/conn.json".into(),
            ),
            ("AWS_ACCESS_KEY_ID".into(), "AKIA".into()),
        ]);
        assert!(scrubbed.contains_key("PATH"));
        assert!(scrubbed.contains_key("HOME"));
        assert!(!scrubbed.contains_key("OPENAI_API_KEY"));
        assert!(!scrubbed.contains_key("GITHUB_TOKEN"));
        assert!(!scrubbed.contains_key("MY_SECRET"));
        assert!(!scrubbed.contains_key("TOFU_STORAGE_TOKEN"));
        assert!(!scrubbed.contains_key("TOFU_STORAGE_CONNECTION_FILE"));
        assert!(!scrubbed.contains_key("AWS_ACCESS_KEY_ID"));

        let _ = fs::remove_dir_all(&ws);
    }

    #[cfg(unix)]
    #[test]
    fn run_command_timeout_and_cancel_reap_entire_process_group_independently() {
        let ws = temp_workspace("cmd-reap");
        let pid_file = ws.join("grandchild.pid");

        // 1. Timeout spawns grandchild in same process group, verifies orthogonal
        //    timed_out=true, cancelled=false, error_kind="timeout", AND grandchild reaped!
        let cmd = format!("sleep 30 & echo $! > {} ; wait", pid_file.display());
        let outcome = execute_command(
            &CommandSpec {
                command: cmd,
                cwd: ws.clone(),
                timeout: Some(Duration::from_millis(250)),
                extra_env: Default::default(),
                owner_user_id: 7,
                task_id: "t-to".into(),
                tool_call_id: "c-to".into(),
                registry: None,
            },
            &CancelToken::new(),
        );
        assert!(outcome.timed_out);
        assert!(!outcome.cancelled);
        assert_eq!(outcome.error_kind.as_deref(), Some("timeout"));

        if let Ok(raw_pid) = fs::read_to_string(&pid_file) {
            if let Ok(grandchild_pid) = raw_pid.trim().parse::<libc::pid_t>() {
                // Allow kernel brief scheduling moment to clear process table entry.
                thread::sleep(Duration::from_millis(50));
                let alive = unsafe { libc::kill(grandchild_pid, 0) } == 0;
                assert!(
                    !alive,
                    "grandchild pid {grandchild_pid} must be reaped with process group on timeout"
                );
            }
        }

        // 2. Cancel reaps process group and reports cancelled=true, timed_out=false!
        let pid_file2 = ws.join("grandchild2.pid");
        let cancel = CancelToken::new();
        let cancel_trigger = cancel.clone();
        let trigger_thread = thread::spawn(move || {
            thread::sleep(Duration::from_millis(150));
            cancel_trigger.cancel("user_abort");
        });
        let outcome2 = execute_command(
            &CommandSpec {
                command: format!("sleep 30 & echo $! > {} ; wait", pid_file2.display()),
                cwd: ws.clone(),
                timeout: Some(Duration::from_secs(10)),
                extra_env: Default::default(),
                owner_user_id: 7,
                task_id: "t-cancel".into(),
                tool_call_id: "c-cancel".into(),
                registry: None,
            },
            &cancel,
        );
        trigger_thread.join().unwrap();
        assert!(outcome2.cancelled);
        assert!(!outcome2.timed_out);
        assert_eq!(outcome2.error_kind.as_deref(), Some("cancelled"));

        if let Ok(raw_pid) = fs::read_to_string(&pid_file2) {
            if let Ok(grandchild_pid) = raw_pid.trim().parse::<libc::pid_t>() {
                thread::sleep(Duration::from_millis(50));
                let alive = unsafe { libc::kill(grandchild_pid, 0) } == 0;
                assert!(
                    !alive,
                    "grandchild pid {grandchild_pid} must be reaped with process group on cancel"
                );
            }
        }

        let _ = fs::remove_dir_all(&ws);
    }

    #[cfg(unix)]
    #[test]
    fn managed_search_batches_keep_owner_and_follow_the_turn_policy() {
        use std::os::unix::fs::PermissionsExt;

        let workspace = temp_workspace("managed-search");
        let binary = workspace.join("tofu-mcp-host");
        fs::write(&binary, r#"#!/bin/sh
test "$1" = --native-network-owner && test "$2" = 7 || exit 1
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed 's/.*"id":\([0-9][0-9]*\).*/\1/')
  case "$line" in
    *'"method":"native_web_search"'*'"owner_user_id":7'*'"query":"grid capacity"'*'"freshness":"week"'*'"max_results":3'*)
      printf '{"id":%s,"result":{"output":"grid capacity source","is_error":false}}\n' "$id";;
    *'"method":"native_web_search"'*'"owner_user_id":7'*'"query":"shipping standard"'*)
      printf '{"id":%s,"result":{"output":"shipping standard source","is_error":false}}\n' "$id";;
    *) printf '{"id":%s,"error":{"kind":"invalid","message":"wrong request"}}\n' "$id";;
  esac
done
"#).unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
        let client = McpHostClient::with_native_network(binary, 7, workspace.clone());
        let port =
            ProductionToolPort::new(workspace.clone(), 7, "search", None, Some(client.clone()));
        let call = ToolCall { id: "search-1".into(), name: "web_search".into(), arguments: json!({
            "queries":[{"query":"grid capacity","freshness":"week","max_results":3}, "shipping standard"]
        }).to_string() };
        let run = port.run(&call, &CancelToken::new());
        let ToolRun::Finished {
            output,
            is_error: false,
        } = run
        else {
            panic!("{run:?}")
        };
        assert!(output.contains("grid capacity source"), "{output}");
        assert!(output.contains("shipping standard source"), "{output}");
        assert!(output.find("grid capacity source") < output.find("shipping standard source"));

        let disabled = ProductionToolPort::new(
            workspace.clone(),
            7,
            "no-search",
            None,
            Some(client.clone()),
        )
        .with_web(
            WebToolConfig {
                search_enabled: false,
                ..WebToolConfig::default()
            },
            None,
        );
        assert!(matches!(
            disabled.run(&call, &CancelToken::new()),
            ToolRun::RefusedBeforeEntry { .. }
        ));
        let foreign =
            ProductionToolPort::new(workspace.clone(), 8, "foreign", None, Some(client.clone()));
        assert!(matches!(
            foreign.run(&call, &CancelToken::new()),
            ToolRun::Finished { is_error: true, .. }
        ));
        client.close();
        fs::remove_dir_all(workspace).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn managed_search_evidence_depth_reads_structured_results() {
        use std::io::{Read, Write};
        use std::os::unix::fs::PermissionsExt;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let page = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut socket, _) = listener.accept().unwrap();
                let mut buffer = [0u8; 4096];
                let read = socket.read(&mut buffer).unwrap_or(0);
                let request = String::from_utf8_lossy(&buffer[..read]);
                let html = if request.starts_with("GET /candidate ") {
                    "<html><body><article><h1>Candidate fact</h1><p>The candidate value is 7 units.</p></article></body></html>"
                } else {
                    "<html><body><article><h1>Official fact</h1><p>The controlling value is 42 units.</p></article></body></html>"
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    html.len(),
                    html
                );
                socket.write_all(response.as_bytes()).unwrap();
            }
        });

        let workspace = temp_workspace("managed-evidence");
        let binary = workspace.join("tofu-mcp-host");
        fs::write(
            &binary,
            format!(
                r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed 's/.*"id":\([0-9][0-9]*\).*/\1/')
  case "$line" in
    *'"method":"native_web_search"'*)
      printf '{{"id":%s,"result":{{"output":"search receipt","is_error":false,"results":[{{"title":"Official fact","url":"{address}/doc","published":"2026-01-02"}}],"unverified":[{{"title":"Candidate fact","url":"{address}/candidate"}}]}}}}\n' "$id";;
    *) printf '{{"id":%s,"error":{{"kind":"invalid","message":"wrong request"}}}}\n' "$id";;
  esac
done
"#
            ),
        )
        .unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
        let client = McpHostClient::with_native_network(binary, 7, workspace.clone());
        let mut port = ProductionToolPort::new(
            workspace.clone(),
            7,
            "managed-evidence",
            None,
            Some(client.clone()),
        );
        port.web_config.allow_private_ips = true;
        let call = ToolCall {
            id: "search-evidence".into(),
            name: "web_search".into(),
            arguments: json!({
                "query": "controlling value",
                "depth": "standard",
                "max_chars": 8000
            })
            .to_string(),
        };
        let run = port.run(&call, &CancelToken::new());
        page.join().unwrap();
        let ToolRun::Finished {
            output,
            is_error: false,
        } = run
        else {
            panic!("{run:?}")
        };
        assert!(output.contains("## Evidence dossier"), "{output}");
        assert!(
            output.contains("The controlling value is 42 units."),
            "{output}"
        );
        assert!(output.contains(&format!("{address}/doc")), "{output}");
        assert!(output.contains("Source: search"), "{output}");
        assert!(output.contains("Read 2 source page(s)"), "{output}");
        client.close();
        fs::remove_dir_all(workspace).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn mcp_host_client_speaks_json_lines_protocol_with_cancel_and_tool_safety() {
        use std::os::unix::fs::PermissionsExt;

        let ws = temp_workspace("mcp");
        let fake_host = ws.join("fake-tofu-mcp-host.sh");
        let script = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"tool_safety"'*)
      printf '{"method":"log","params":{"level":"info","message":"safety"}}\n'
      printf '{"id":%s,"result":{"mcp__docs__read":{"readOnly":true},"mcp__git__push":{"readOnly":false}}}\n' "$id"
      ;;
    *'"method":"call_tool"'*)
      printf '{"id":%s,"result":{"text":"mcp-ok","is_error":false}}\n' "$id"
      ;;
    *'"method":"reconnect_server"'*)
      printf '{"id":%s,"result":null}\n' "$id"
      ;;
    *)
      printf '{"id":%s,"error":{"kind":"invalid","message":"unknown"}}\n' "$id"
      ;;
  esac
done
"#;
        fs::write(&fake_host, script).unwrap();
        fs::set_permissions(&fake_host, fs::Permissions::from_mode(0o755)).unwrap();

        let client = McpHostClient::new(fake_host);
        client.refresh_tool_safety(7).unwrap();
        assert!(client.is_tool_read_only(7, "mcp__docs__read"));
        assert!(!client.is_tool_read_only(7, "mcp__git__push"));
        assert!(!client.is_tool_read_only(7, "mcp__unknown__op"));

        let port = ProductionToolPort::new(ws.clone(), 7, "t-mcp", None, Some(Arc::clone(&client)));
        assert_eq!(port.effect_class("mcp__docs__read"), EffectClass::ReadOnly);
        assert_eq!(port.effect_class("mcp__git__push"), EffectClass::Mutating);
        assert_eq!(port.effect_class("mcp_call"), EffectClass::Mutating);

        let res = port.run(
            &ToolCall {
                id: "mc1".into(),
                name: "mcp_call".into(),
                arguments: json!({"name": "mcp__docs__read", "arguments": {"q": "hi"}}).to_string(),
            },
            &CancelToken::new(),
        );
        assert_eq!(
            res,
            ToolRun::Finished {
                output: "mcp-ok".into(),
                is_error: false
            }
        );

        let rec = client.reconcile_server(7, "docs", "connect").unwrap();
        assert_eq!(rec, Value::Null);
        client.close();
        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn atomic_write_replaces_cleanly_with_no_leftover_temp_files() {
        let ws = temp_workspace("atomic");
        let target = ws.join("state.json");
        let seen_partial = Arc::new(AtomicUsize::new(0));
        atomic_write_file(&target, b"{\"v\":0}").unwrap();

        for i in 1..=20 {
            let payload = format!("{{\"v\":{i}}}");
            atomic_write_file(&target, payload.as_bytes()).unwrap();
            let read_back = fs::read_to_string(&target).unwrap();
            if read_back != payload {
                seen_partial.fetch_add(1, Ordering::SeqCst);
            }
        }
        assert_eq!(seen_partial.load(Ordering::SeqCst), 0);
        let entries: Vec<String> = fs::read_dir(&ws)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["state.json".to_owned()]);
        let _ = fs::remove_dir_all(&ws);
    }

    /// The L2 worker cannot reach a human gate: the schema is gone and a call
    /// that names it anyway is refused before entry.
    #[test]
    fn l2_workers_cannot_open_a_human_question() {
        let ws = temp_workspace("l2-gate");
        for role in [SessionRole::TaskWorkerL2] {
            let port = ProductionToolPort::new(ws.clone(), 7, "task-l2", None, None)
                .with_session_role(role);
            assert!(!port.tool_schemas.contains_key("ask_human"));
            assert!(!port.tool_schemas.contains_key("ask_user_question"));
            assert!(!port.tool_schemas.contains_key("request_approval"));
            let call = ToolCall {
                id: "call-1".into(),
                name: "ask_human".into(),
                arguments: json!({"question": "which colour?"}).to_string(),
            };
            match port.run(&call, &CancelToken::new()) {
                ToolRun::RefusedBeforeEntry { reason } => {
                    assert!(reason.contains("TaskWorkerL2 is forbidden"), "{reason}");
                    assert!(reason.contains("ProjectCoordinatorL1"), "{reason}");
                }
                other => panic!("L2 human gate must be refused, got {other:?}"),
            }
        }
        // An L1 coordinator loses the legacy blocking gate too: its questions
        // must go through the decision gate so none becomes a zombie card.
        let l1 = ProductionToolPort::new(ws.clone(), 7, "task-l1", None, None)
            .with_session_role(SessionRole::ProjectCoordinatorL1);
        assert!(!l1.tool_schemas.contains_key("ask_human"));
        match l1.run(
            &ToolCall {
                id: "call-2".into(),
                name: "ask_user_question".into(),
                arguments: json!({"question": "ship it?"}).to_string(),
            },
            &CancelToken::new(),
        ) {
            ToolRun::RefusedBeforeEntry { reason } => {
                assert!(reason.contains("router.decision.evaluate"), "{reason}");
            }
            other => panic!("L1 blocking gate must be refused, got {other:?}"),
        }
        let _ = fs::remove_dir_all(&ws);
    }

    /// A tool completion (success or failure) pulses the DAG lease exactly once
    /// for an L2 worker, never for another role, and the harness never blocks.
    #[test]
    fn tool_completion_pulses_the_dag_lease_only_for_l2() {
        struct Counting {
            count: AtomicUsize,
            last_tool: Mutex<String>,
        }
        impl DagPulseSink for Counting {
            fn record_tool_step(&self, pulse: &ToolStepPulse) {
                self.count.fetch_add(1, Ordering::SeqCst);
                *self.last_tool.lock().unwrap() = pulse.tool_name.clone();
            }
        }
        let ws = temp_workspace("pulse");
        fs::write(ws.join("a.txt"), "hello").unwrap();
        let sink = Arc::new(Counting {
            count: AtomicUsize::new(0),
            last_tool: Mutex::new(String::new()),
        });
        let port = ProductionToolPort::new(ws.clone(), 7, "task-l2", None, None)
            .with_session_role(SessionRole::TaskWorkerL2)
            .with_dag_pulse(Arc::clone(&sink) as Arc<dyn DagPulseSink>);
        let read = ToolCall {
            id: "c1".into(),
            name: "read_file".into(),
            arguments: json!({"path": "a.txt"}).to_string(),
        };
        let _ = port.run(&read, &CancelToken::new());
        assert_eq!(sink.count.load(Ordering::SeqCst), 1);
        assert_eq!(*sink.last_tool.lock().unwrap(), "read_file");

        let l1_sink = Arc::new(Counting {
            count: AtomicUsize::new(0),
            last_tool: Mutex::new(String::new()),
        });
        let l1 = ProductionToolPort::new(ws.clone(), 7, "task-l1", None, None)
            .with_session_role(SessionRole::ProjectCoordinatorL1)
            .with_dag_pulse(Arc::clone(&l1_sink) as Arc<dyn DagPulseSink>);
        let _ = l1.run(&read, &CancelToken::new());
        assert_eq!(l1_sink.count.load(Ordering::SeqCst), 0);
        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn production_tool_port_dispatches_linked_domains_in_process_and_refuses_retired_pyhost() {
        let ws = temp_workspace("in-process-and-retired");
        let pool = DomainCliPool::new(HashMap::new(), Vec::new());
        let port = ProductionToolPort::new(ws.clone(), 7, "task-domain", None, None)
            .with_domain_cli(Arc::clone(&pool));
        let cancel = CancelToken::new();

        // Linked domain tools execute in-process with zero external binaries.
        for (name, expected_fragment) in [
            ("project__version", "tofu-project"),
            ("paper__version", "tofu-paper"),
            ("knowledge__ping", "tofu-knowledge-studio"),
        ] {
            let res = port.run(
                &ToolCall {
                    id: format!("call-{name}"),
                    name: name.into(),
                    arguments: "{}".into(),
                },
                &cancel,
            );
            match res {
                ToolRun::Finished { output, is_error } => {
                    assert!(!is_error, "{name} errored: {output}");
                    assert!(
                        output.contains(expected_fragment),
                        "{name} output missing {expected_fragment:?}: {output}"
                    );
                }
                other => panic!("expected in-process Finished for {name}, got {other:?}"),
            }
        }

        // Retired tofu-pyhost tools refuse cleanly before entry without spawning anything.
        for retired in [
            "pdf_extract",
            "pdf_to_markdown",
            "pptx_create",
            "docx_read",
            "doc_extract",
            "plugin_list",
            "plugin__trading_quote",
            "trading_order",
        ] {
            let res = port.run(
                &ToolCall {
                    id: format!("ret-{retired}"),
                    name: retired.into(),
                    arguments: "{}".into(),
                },
                &cancel,
            );
            assert!(
                matches!(
                    res,
                    ToolRun::RefusedBeforeEntry { ref reason }
                        if reason.contains("retired")
                ),
                "expected clean retired refusal for {retired}, got {res:?}"
            );
        }

        pool.close();
        let _ = fs::remove_dir_all(&ws);
    }
}
