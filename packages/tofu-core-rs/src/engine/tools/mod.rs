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

pub mod ast_parser;
pub(crate) mod autonomy_dag_tools;
pub mod browser;
pub mod checkpoint_git;
pub mod command;
pub(super) mod command_background;
#[cfg(target_os = "linux")]
pub(super) mod command_background_records;
#[cfg(target_os = "linux")]
pub(super) mod command_background_wait;
pub(super) mod command_background_wake;
pub(super) mod command_services;
pub(super) mod computer_use;
pub(in crate::engine) mod file_effect_inspection;
#[cfg(unix)]
pub(in crate::engine) mod managed_file_write;
pub mod project_checkers;
pub use super::client_tool_handoff::ClientOnlyToolPort;
pub(crate) mod command_stdin;
pub mod conversation_supervision;
pub mod coordination_runtime;
pub(in crate::engine) mod coordinator_board;
pub(super) mod coordinator_report;
mod coordinator_report_tasks;
pub(super) mod device_wait;
pub mod domain_cli;
pub mod fs_ops;
mod human_guidance;
pub mod lead_inbox;
pub mod lsp;
pub mod mcp;
pub mod media_inspect;
pub mod media_provider_exec;
pub mod media_studio_tools;
pub mod os_sandbox;
pub(crate) mod paper_build;
mod paper_domain;
mod paper_figure_assets;
pub mod paper_figure_workshop;
pub mod paper_panel;
mod paper_reuse;
pub mod paper_studio;
pub(crate) mod project_files;
pub mod ptc_runtime;
pub mod pty_session;
pub mod registry;
mod relay;
pub mod repo_map;
pub(super) mod research_discovery;
pub(super) mod research_document;
pub(super) mod research_workspace;
pub(crate) mod resource_brief;
pub(crate) mod resource_download;
mod resource_tools;
pub(super) mod response_documents;
pub(crate) mod router_channel_watchdog;
pub mod search;
mod search_multi_root;
pub mod slides_workshop;
pub mod storage_tools;
pub(crate) mod submission_policy;
pub mod surface;
pub(in crate::engine) mod swarm_archive;
mod swarm_current;
pub(super) mod timer_create;
pub mod tool_role_policy;
#[cfg(test)]
mod track_a_behavioral_tests;
pub mod visual_runtime;
pub mod web;
mod web_archive;
mod web_evidence;
mod web_records;
mod workflow;
#[cfg(unix)]
mod working_fact_context;
#[cfg(unix)]
mod working_fact_files;
#[cfg(unix)]
mod working_fact_tool_sources;
#[cfg(unix)]
pub(super) mod working_facts;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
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
    CommandOutcome, CommandSpec, ProcessGroupReaperGuard,
};
pub use domain_cli::{DomainCliError, DomainCliPool, DomainKind};
pub use fs_ops::{
    atomic_write_file, looks_binary, resolve_confined_path, FileEditGuard, FileEditMutex,
};
pub use mcp::{McpCallError, McpHostClient};
pub use pty_session::{
    PtyCloseOutput, PtyExitInfo, PtyReadOutput, PtySession, PtySessionInfo, PtySessionManager,
    PtySpawnOptions,
};
pub use registry::{
    builtin_tool_schemas, effect_class_for_tool, route_for_tool, ToolDescriptor, ToolRoute,
};
pub use search::glob_matches;
pub use storage_tools::{
    format_utc_iso8601, StorageToolContext, ARTIFACT_NAMESPACE, MEMORY_NAMESPACE,
};
pub use surface::SurfaceProfile;
pub use tool_role_policy::{
    human_gate_refusal, prune_human_gate_schemas, DagPulseSink, SessionRole, ToolStepPulse,
};
pub use web::{
    extract_html_fallback, http_fetch, is_forbidden_ip, HttpFetchError, HttpResponse,
    SearchProviderKind, WebToolConfig, WEB_SEARCH_MAX_QUERY_CHARS,
};

fn receipt_capacity() -> usize {
    const ENV: &str = "TOFU_TOOL_RESULT_CACHE_CAPACITY";
    static DEFAULT: OnceLock<usize> = OnceLock::new();
    std::env::var(ENV)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or_else(|| {
            *DEFAULT.get_or_init(|| {
                let contract: Value = serde_json::from_str(include_str!(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/../../contracts/resource_policy_v1.json"
                )))
                .expect("resource policy contract");
                contract["launch_settings"][ENV]["defaults"]["personal"]
                    .as_u64()
                    .expect("tool receipt retention default") as usize
            })
        })
}

/// Common existing directory ancestor for a batch of absolute read paths.
/// The Global Router uses this as its confinement anchor when reading files
/// from several projects in one `read_file(paths=[...])` call.
fn owner_read_anchor_for_paths(paths: &[&str]) -> Option<PathBuf> {
    let first = Path::new(*paths.first()?);
    if !first.is_absolute() {
        return None;
    }
    let mut common: PathBuf = first.components().collect();
    for raw in &paths[1..] {
        let other: Vec<_> = Path::new(raw).components().collect();
        let current: Vec<_> = common.components().collect();
        let mut prefix = PathBuf::new();
        for (left, right) in current.iter().zip(other.iter()) {
            if left != right {
                break;
            }
            prefix.push(left.as_os_str());
        }
        common = prefix;
    }
    let mut anchor = if common.is_dir() {
        common
    } else {
        common.parent().map(Path::to_path_buf).unwrap_or(common)
    };
    while !anchor.is_dir() {
        match anchor.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => anchor = parent.to_path_buf(),
            _ => return None,
        }
    }
    Some(anchor)
}

/// Production `ToolPort` wired into `tofu-engine serve`.
pub type RouterProjectTool = dyn Fn(&Value) -> Result<Value, String> + Send + Sync;
/// Owner-scoped paid media generation hook (`tool_name`, `owner_user_id`, `args`) -> JSON receipt.
pub type MediaGenTool = dyn Fn(&str, u64, &Value) -> Result<Value, String> + Send + Sync;

pub struct ProductionToolPort {
    pub workspace: PathBuf,
    pub owner_user_id: u64,
    pub task_id: String,
    pub conversation_id: String,
    /// Context-ledger execution frame of this tool host.
    pub frame_id: u64,
    pending_subframe_folds: Mutex<Vec<(u64, String)>>,
    pending_tool_images: Mutex<Vec<(String, super::types::MessageImage)>>,
    pending_polled_background_receipts:
        Mutex<HashMap<String, Vec<command_background_wake::BackgroundReceipt>>>,
    pub registry: Option<Arc<ActiveTurnRegistry>>,
    pub human_gates: Option<Arc<PendingHumanGateRegistry>>,
    pub(super) native_swarm: Option<super::serve::swarm_native::LaunchPort>,
    pub(super) swarm_sessions: Option<Arc<super::resident::SwarmSessionRegistry>>,
    guidance_turn_id: Option<String>,
    managed_owner_guidance: bool,
    #[cfg(unix)]
    pub(super) managed_file_write: Option<managed_file_write::Binding>,
    pub(super) attended_tool_limit: Option<u64>,
    coordinator_report: Option<coordinator_report::Binding>,
    /// Why this Turn has no Coordinator binding, resolved when the port was built so a
    /// board/report refusal can name the conversation, attempt, state found, and fix.
    coordinator_binding_refusal: Option<String>,
    device_wait: Option<device_wait::Binding>,
    computer_use: Option<Mutex<computer_use::Session>>,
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
    channel_outbox_wake: Option<coordination_runtime::ChannelOutboxWake>,
    media_provider: Option<Arc<MediaGenTool>>,
    oauth_manager: Option<Arc<super::oauth::OAuthTokenManager>>,
    circuit_breaker: Option<Arc<super::provider_wire::ProviderCircuitBreaker>>,
    current_model: Option<String>,
    dag_read_only: bool,
    pub data_root: Option<PathBuf>,
    tenant_id: Option<String>,
    pub disabled_tools: std::collections::HashSet<String>,
    pub disabled_rules: Vec<String>,
    pub plan_mode_soft_revoked: std::collections::HashSet<String>,
    pub executable_catalog: Vec<Value>,
    pub wire_visible_names: std::collections::HashSet<String>,
    pub disclosed_tools: Arc<Mutex<std::collections::HashSet<String>>>,
    discovery_receipts: crate::tools_catalog::gateway_search::DiscoveryReceipts,
    pub ptc_enabled: bool,
    pub enforce_read_before_edit: bool,
    read_files_seen: Arc<Mutex<fs_ops::ReadFileTracker>>,
    pty_sessions: Arc<pty_session::PtySessionManager>,
    compaction_epoch: AtomicU64,
    seen_agents_md: Mutex<std::collections::HashSet<PathBuf>>,
    pub extra_workspace_roots: Vec<PathBuf>,
    pub read_only_roots: Vec<PathBuf>,
    tool_output_scratch_dir: Option<PathBuf>,
    scratch: Option<ScratchBinding>,
    scratch_lease: Arc<OnceLock<Result<ScratchLease, String>>>,
    #[cfg(unix)]
    working_files: Option<working_fact_files::TaskSources>,
    gateway_child_round_seq: AtomicU64,
    program_round_seq: AtomicU64,
    visual_memo: paper_reuse::VisualMemo,
    used_program_call_ids: Mutex<std::collections::HashSet<String>>,
    workflow: Mutex<workflow::Workflow>,
    pub surface_profile: SurfaceProfile,
    evidence_ledger: Mutex<super::evidence_ledger::TurnEvidenceLedger>,
    pending_tool_evidence: Mutex<HashMap<String, super::evidence_ledger::ToolEvidenceDelta>>,
}

impl ProductionToolPort {
    pub fn new(
        workspace: PathBuf,
        owner_user_id: u64,
        task_id: impl Into<String>,
        registry: Option<Arc<ActiveTurnRegistry>>,
        mcp_client: Option<Arc<McpHostClient>>,
    ) -> Self {
        let mut tool_schemas = builtin_tool_schemas();
        tool_schemas.insert(
            "workspace_checkpoint".into(),
            checkpoint_git::workspace_checkpoint_schema(),
        );
        tool_schemas.insert(
            "workspace_diff".into(),
            checkpoint_git::workspace_diff_schema(),
        );
        tool_schemas.insert(
            "workspace_rewind".into(),
            checkpoint_git::workspace_rewind_schema(),
        );
        Self::with_initial_schemas(
            workspace,
            owner_user_id,
            task_id,
            registry,
            mcp_client,
            tool_schemas,
        )
    }

    pub(super) fn with_initial_schemas(
        workspace: PathBuf,
        owner_user_id: u64,
        task_id: impl Into<String>,
        registry: Option<Arc<ActiveTurnRegistry>>,
        mcp_client: Option<Arc<McpHostClient>>,
        tool_schemas: HashMap<String, Value>,
    ) -> Self {
        Self {
            workspace,
            owner_user_id,
            task_id: task_id.into(),
            conversation_id: String::new(),
            frame_id: 0,
            pending_subframe_folds: Mutex::new(Vec::new()),
            pending_tool_images: Mutex::new(Vec::new()),
            pending_polled_background_receipts: Mutex::new(HashMap::new()),
            registry,
            human_gates: None,
            native_swarm: None,
            swarm_sessions: None,
            guidance_turn_id: None,
            managed_owner_guidance: false,
            #[cfg(unix)]
            managed_file_write: None,
            attended_tool_limit: None,
            coordinator_report: None,
            coordinator_binding_refusal: None,
            device_wait: None,
            computer_use: None,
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
            tool_schemas,
            default_command_timeout: None,
            session_role: SessionRole::Unspecified,
            dag_pulse: None,
            router_project: None,
            channel_outbox_wake: None,
            media_provider: None,
            oauth_manager: None,
            circuit_breaker: None,
            current_model: None,
            dag_read_only: false,
            data_root: None,
            tenant_id: None,
            disabled_tools: std::collections::HashSet::new(),
            disabled_rules: Vec::new(),
            plan_mode_soft_revoked: std::collections::HashSet::new(),
            executable_catalog: Vec::new(),
            wire_visible_names: std::collections::HashSet::new(),
            disclosed_tools: Arc::new(Mutex::new(std::collections::HashSet::new())),
            discovery_receipts: Default::default(),
            ptc_enabled: true,
            enforce_read_before_edit: false,
            read_files_seen: Arc::new(Mutex::new(fs_ops::ReadFileTracker::default())),
            pty_sessions: Arc::new(pty_session::PtySessionManager::new()),
            compaction_epoch: AtomicU64::new(0),
            seen_agents_md: Mutex::new(std::collections::HashSet::new()),
            extra_workspace_roots: Vec::new(),
            read_only_roots: Vec::new(),
            tool_output_scratch_dir: None,
            scratch: None,
            scratch_lease: Arc::new(OnceLock::new()),
            #[cfg(unix)]
            working_files: None,
            gateway_child_round_seq: AtomicU64::new(8_700_000),
            program_round_seq: AtomicU64::new(8_800_000),
            visual_memo: Default::default(),
            used_program_call_ids: Mutex::new(std::collections::HashSet::new()),
            workflow: Mutex::default(),
            surface_profile: SurfaceProfile::Headless,
            evidence_ledger: Mutex::new(super::evidence_ledger::TurnEvidenceLedger::default()),
            pending_tool_evidence: Mutex::new(HashMap::new()),
        }
    }

    /// Bind the Turn's delivery-surface policy (`Headless` / `InteractiveWeb` /
    /// `ChannelText`) so tools emit Turn evidence handles and side-channel metadata
    /// only when a presentation surface consumes them.
    pub fn with_surface_profile(mut self, profile: SurfaceProfile) -> Self {
        self.surface_profile = profile;
        self
    }

    /// Seed the Turn evidence ledger from a previously persisted `TurnProjection.evidenceLedger`
    /// when resuming or continuing a Turn so earlier `S#`/`M#` handles remain stable.
    pub fn with_initial_evidence_ledger(self, ledger: Option<&Value>) -> Self {
        self.seed_evidence_ledger(ledger);
        self
    }

    pub fn seed_evidence_ledger(&self, ledger: Option<&Value>) {
        if let Some(parsed) =
            ledger.and_then(super::evidence_ledger::TurnEvidenceLedger::from_projection_value)
        {
            let mut guard = self
                .evidence_ledger
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            *guard = parsed;
        }
    }

    fn record_tool_evidence_delta(
        &self,
        tool_call_id: &str,
        delta: super::evidence_ledger::ToolEvidenceDelta,
    ) {
        let mut guard = self
            .pending_tool_evidence
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        guard.insert(tool_call_id.to_owned(), delta);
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

    /// Register a wake hook invoked whenever `channel_send` or
    /// `channel_outbox_approve` commits a `queued` item to `channels.v1`.
    pub fn with_channel_outbox_wake(
        mut self,
        wake: coordination_runtime::ChannelOutboxWake,
    ) -> Self {
        self.channel_outbox_wake = Some(wake);
        self
    }

    /// Bind an owner-scoped media generation adapter (`generate_image`, `generate_video`,
    /// `generate_audio_stem`) backed by ToFu's shared network & provider routing authority.
    pub fn with_media_provider(mut self, provider: Arc<MediaGenTool>) -> Self {
        self.media_provider = Some(provider);
        self
    }

    pub fn with_oauth_manager(mut self, oauth: Arc<super::oauth::OAuthTokenManager>) -> Self {
        self.oauth_manager = Some(oauth);
        self
    }

    pub fn with_circuit_breaker(
        mut self,
        circuit_breaker: Arc<super::provider_wire::ProviderCircuitBreaker>,
    ) -> Self {
        self.circuit_breaker = Some(circuit_breaker);
        self
    }

    pub fn with_current_model(mut self, model: impl Into<String>) -> Self {
        let m = model.into();
        if !m.trim().is_empty() {
            self.current_model = Some(m);
        }
        self
    }

    pub fn stage_tool_image(&self, caption: String, image: super::types::MessageImage) {
        let mut guard = self
            .pending_tool_images
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        guard.push((caption, image));
    }

    pub fn with_dag_read_only(mut self) -> Self {
        self.dag_read_only = true;
        self
    }

    pub fn with_data_root(mut self, data_root: PathBuf) -> Self {
        self.data_root = Some(data_root);
        self
    }

    pub fn with_tenant_id(mut self, tenant_id: Option<String>) -> Self {
        self.tenant_id = tenant_id
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        self
    }

    pub fn tenant_id(&self) -> Option<&str> {
        self.tenant_id.as_deref()
    }

    pub fn with_disabled_tools(mut self, disabled: std::collections::HashSet<String>) -> Self {
        self.disabled_rules = disabled.iter().cloned().collect();
        self.disabled_tools = disabled;
        self
    }

    /// Bind prefix-preserving tool lifecycle projection (`executable_catalog`,
    /// `wire_visible_names`, `disabled_rules`, `plan_mode_soft_revoked`, PTC).
    pub fn with_lifecycle_projection(
        mut self,
        projection: &surface::LifecycleSurfaceProjection,
        initial_disclosed: &[String],
    ) -> Self {
        self.disabled_rules = projection.disabled_rules.clone();
        self.disabled_tools = projection.disabled_rules.iter().cloned().collect();
        self.plan_mode_soft_revoked = projection.plan_mode_soft_revoked.clone();
        self.executable_catalog = projection.executable_catalog.clone();
        self.discovery_receipts = Default::default();
        self.wire_visible_names = projection.wire_visible_names.clone();
        self.ptc_enabled = projection.ptc_enabled;
        if let Ok(mut guard) = self.disclosed_tools.lock() {
            for name in initial_disclosed {
                guard.insert(name.clone());
            }
        }
        self
    }

    /// Enable or disable read-before-edit enforcement for local workspace edits.
    pub fn with_read_before_edit(mut self, enforce: bool) -> Self {
        self.enforce_read_before_edit = enforce;
        self
    }

    /// Snapshot all tool names disclosed via `search_tools` during this task.
    pub fn disclosed_tool_names(&self) -> Vec<String> {
        self.disclosed_tools
            .lock()
            .map(|g| {
                let mut v: Vec<String> = g.iter().cloned().collect();
                v.sort();
                v
            })
            .unwrap_or_default()
    }

    pub fn with_workspace_roots(
        mut self,
        extra_roots: Vec<PathBuf>,
        read_only_roots: Vec<PathBuf>,
    ) -> Self {
        self.extra_workspace_roots = extra_roots;
        self.read_only_roots = read_only_roots;
        // A linked git worktree shares its canonical repository with the main
        // checkout. Grant that checkout read-only so a Worker can inspect
        // canonical docs/contracts without gaining write access outside its
        // worktree; writes remain confined to the worktree.
        if let Some(main_root) = fs_ops::linked_worktree_main_root(&self.workspace) {
            let main_canon = main_root.canonicalize().ok();
            let present = self
                .extra_workspace_roots
                .iter()
                .chain(self.read_only_roots.iter())
                .any(|root| {
                    root == &main_root
                        || main_canon
                            .as_ref()
                            .is_some_and(|main| root.canonicalize().ok().as_ref() == Some(main))
                });
            if !present {
                self.read_only_roots.push(main_root);
            }
        }
        self
    }

    /// Resolve the owner-isolated deliverable workspace for Cinema, Slides/PPTX,
    /// and Report tools. Attached projects and delegated Worker worktrees use
    /// `self.workspace` directly; unattached ordinary chats lazily isolate under
    /// `<data_root>/deliverables/<safe_conv_id>/` (reusing legacy `cinema_projects/`
    /// if already present) so deliverables never pollute `data_root`.
    pub fn deliverable_workspace(&self) -> PathBuf {
        if let Some(ref dr) = self.data_root {
            let ws_is_data_root = self.workspace == *dr
                || (self.workspace.canonicalize().ok() == dr.canonicalize().ok() && dr.exists());
            if ws_is_data_root && !self.conversation_id.is_empty() {
                let slug: String = self
                    .conversation_id
                    .trim()
                    .chars()
                    .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
                    .take(96)
                    .collect();
                if !slug.is_empty() {
                    let primary = dr.join("deliverables").join(&slug);
                    let legacy = dr.join("cinema_projects").join(&slug);
                    if !primary.is_dir() && legacy.is_dir() {
                        return legacy;
                    }
                    let _ = std::fs::create_dir_all(&primary);
                    return primary;
                }
            }
        }
        self.workspace.clone()
    }

    /// Collect candidate canonical project roots that may hold Lead-approved
    /// `.tofu_cinema/approvals.json` for delegated Workers running inside isolated
    /// git worktrees.
    fn approval_fallback_roots(&self) -> Vec<PathBuf> {
        let mut roots: Vec<PathBuf> = Vec::new();
        for root in self
            .extra_workspace_roots
            .iter()
            .chain(self.read_only_roots.iter())
        {
            if !roots.contains(root) {
                roots.push(root.clone());
            }
        }
        if let Some(parent_buf) = fs_ops::linked_worktree_main_root(&self.workspace) {
            if !roots.contains(&parent_buf) {
                roots.push(parent_buf);
            }
        }
        roots
    }

    fn make_panel_ctx<'a>(
        &'a self,
        workspace: &'a Path,
        tenant_id: &'a str,
        cancel: &'a CancelToken,
    ) -> paper_panel::PaperPanelContext<'a> {
        paper_panel::PaperPanelContext {
            visual_memo: Some(&self.visual_memo),
            workspace,
            owner_user_id: self.owner_user_id,
            tenant_id,
            conversation_id: &self.conversation_id,
            storage_client: self.storage_client.as_ref(),
            data_root: self.data_root.as_deref(),
            oauth_manager: self.oauth_manager.as_ref(),
            circuit_breaker: self.circuit_breaker.as_ref(),
            current_model: self.current_model.as_deref(),
            web_config: &self.web_config,
            cancel,
        }
    }

    /// Share a session-scoped [`fs_ops::ReadFileTracker`] across multiple turns
    /// (e.g. `tofu chat` REPL) so `read_before_edit` never forgets files read in
    /// earlier turns of the same session.
    pub fn with_shared_read_tracker(
        mut self,
        tracker: Arc<Mutex<fs_ops::ReadFileTracker>>,
    ) -> Self {
        self.read_files_seen = tracker;
        self
    }

    /// Control whether `read_file` decodes and stages verified image bytes
    /// (PNG/JPEG/WEBP/GIF) for multimodal vision injection. Call after
    /// [`Self::with_shared_read_tracker`] when sharing a tracker.
    pub fn with_read_vision_enabled(self, enabled: bool) -> Self {
        let mut tracker = self
            .read_files_seen
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        tracker.set_vision_enabled(enabled);
        if !enabled {
            tracker.clear_staged_images();
        }
        drop(tracker);
        self
    }

    /// Share a session-scoped [`pty_session::PtySessionManager`] across
    /// multiple turns (e.g. `tofu chat` REPL) so stateful interactive PTY
    /// shells and REPLs stay alive across turns and reap automatically when the
    /// session drops.
    pub fn with_shared_pty_sessions(
        mut self,
        sessions: Arc<pty_session::PtySessionManager>,
    ) -> Self {
        self.pty_sessions = sessions;
        self
    }

    /// Access the port's scoped PTY session manager.
    pub fn pty_sessions(&self) -> &Arc<pty_session::PtySessionManager> {
        &self.pty_sessions
    }

    /// Authorize an explicit session scratch directory for `run_command` spill
    /// files and L1 tool-output offloading so `read_file` can inspect them.
    pub fn with_tool_output_scratch_dir(mut self, dir: PathBuf) -> Self {
        self.tool_output_scratch_dir = Some(dir);
        self
    }

    /// Return the active session scratch directory if managed scratch or an
    /// explicit tool-output scratch directory is bound.
    pub fn session_scratch_dir(&self) -> Option<PathBuf> {
        if let Some(dir) = &self.tool_output_scratch_dir {
            return Some(dir.clone());
        }
        if let Some(Ok(lease)) = self.scratch_lease.get() {
            return Some(lease.path().to_path_buf());
        }
        if let Ok(Some(env)) = self.scratch_environment() {
            return env.first().map(|(_, p)| PathBuf::from(p));
        }
        None
    }

    /// Return a lazy scratch directory resolver sharing this port's single
    /// `ScratchLease` slot so callers like `StorageArtifactOffloader` do not
    /// touch FUSE disk or acquire a scratch directory before Round 1 unless
    /// an artifact is actually offloaded.
    pub fn lazy_scratch_dir_resolver(
        &self,
    ) -> Option<Arc<dyn Fn() -> Option<PathBuf> + Send + Sync>> {
        if let Some(dir) = &self.tool_output_scratch_dir {
            let dir = dir.clone();
            return Some(Arc::new(move || Some(dir.clone())));
        }
        match &self.scratch {
            Some(ScratchBinding::Ready(root)) => {
                let lease_slot = Arc::clone(&self.scratch_lease);
                let root = Arc::clone(root);
                let owner_user_id = self.owner_user_id;
                let task_id = self.task_id.clone();
                let workspace = self.workspace.clone();
                Some(Arc::new(move || {
                    let lease = lease_slot.get_or_init(|| {
                        root.acquire(owner_user_id, &task_id, &workspace)
                            .map_err(|error| format!("managed scratch unavailable: {error}"))
                    });
                    lease.as_ref().ok().map(|l| l.path().to_path_buf())
                }))
            }
            _ => None,
        }
    }

    /// Seed session-scoped `read_before_edit` state from prior conversation
    /// history so Turn 2+ remembers every file already read, written, or edited
    /// earlier in the session.
    pub fn seed_read_paths_from_messages(&self, messages: &[crate::engine::types::Message]) {
        use crate::engine::types::Role;

        let mut errored_ids: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for msg in messages {
            let trimmed = msg.content.trim_start();
            let looks_error = trimmed.starts_with("Error") || trimmed.starts_with("[Error");
            if msg.role == Role::Tool && looks_error {
                if let Some(id) = msg.tool_call_id.as_deref() {
                    errored_ids.insert(id);
                }
            }
        }
        let mut seen = self
            .read_files_seen
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for msg in messages {
            if msg.role != Role::Assistant {
                continue;
            }
            for call in &msg.tool_calls {
                if errored_ids.contains(call.id.as_str()) {
                    continue;
                }
                if !matches!(
                    call.name.as_str(),
                    "read_file" | "read_files" | "write_file" | "edit_file" | "multi_edit"
                ) {
                    continue;
                }
                let Ok(args) = serde_json::from_str::<Value>(&call.arguments) else {
                    continue;
                };
                match call.name.as_str() {
                    "read_file" | "read_files" => {
                        let root = self.read_root_for_args(&args);
                        for p in fs_ops::collect_read_paths(&root, &args) {
                            seen.mark_path_seen(p);
                        }
                    }
                    "write_file" => {
                        if let Some(rel) = args
                            .get("path")
                            .or_else(|| args.get("Path"))
                            .and_then(Value::as_str)
                        {
                            let root = self.write_root_for_path(Some(rel));
                            if let Ok(resolved) = fs_ops::resolve_confined_path(root, rel) {
                                seen.mark_path_seen(resolved);
                            }
                        }
                    }
                    "edit_file" | "multi_edit" => {
                        let root = self.write_root_for_path(
                            args.get("path")
                                .or_else(|| args.get("Path"))
                                .and_then(Value::as_str),
                        );
                        for (_, resolved) in fs_ops::collect_edit_paths(root, &args) {
                            seen.mark_path_seen(resolved);
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    /// Canonicalize a path as far as its deepest existing ancestor while
    /// preserving any non-existent suffix (with lexical `.`/`..` cleanup).
    /// Ensures newly created files inside symlinked or nested worktrees compare
    /// identically against canonicalized workspace and read-only roots.
    fn canonicalize_path_best_effort(path: &std::path::Path) -> PathBuf {
        if let Ok(canon) = std::fs::canonicalize(path) {
            return canon;
        }
        let mut suffix: Vec<std::ffi::OsString> = Vec::new();
        let mut cursor = path;
        while let Some(parent) = cursor.parent() {
            if let Some(name) = cursor.file_name() {
                suffix.push(name.to_os_string());
            }
            if let Ok(mut base) = std::fs::canonicalize(parent) {
                for comp in suffix.into_iter().rev() {
                    if comp == "." {
                        continue;
                    }
                    if comp == ".." {
                        base.pop();
                    } else {
                        base.push(comp);
                    }
                }
                return base;
            }
            cursor = parent;
        }
        path.to_path_buf()
    }

    fn path_component_depth(path: &std::path::Path) -> usize {
        path.components().count()
    }

    /// Return the matched component depth if `norm_candidate` lies inside `root`
    /// (comparing canonicalized paths with lexical fallback).
    fn matched_root_depth(
        norm_candidate: &std::path::Path,
        root: &std::path::Path,
    ) -> Option<usize> {
        let norm_root = Self::canonicalize_path_best_effort(root);
        if norm_candidate.starts_with(&norm_root) {
            return Some(Self::path_component_depth(&norm_root));
        }
        if norm_candidate.starts_with(root) {
            return Some(Self::path_component_depth(root));
        }
        None
    }

    /// Resolve which approved root owns a read path (primary workspace, extra
    /// `projectPaths`, `readOnlyPaths`, or the session's own scratch dir) using
    /// longest-prefix precedence so a nested worktree inside a read-only parent
    /// (or a managed worker worktree read by a Coordinator) always resolves to
    /// its most specific root.
    ///
    /// The Global Router is the owner's home Coordinator, not a project-bound
    /// Coordinator: its router-home workspace is only its home/mailbox location.
    /// When it reads an absolute path outside every registered root, anchor the
    /// existing confinement walk at that path's own containing directory instead
    /// of forcing it back into router-home.
    fn read_root_for_path(&self, raw_path: Option<&str>) -> PathBuf {
        if let Some(raw) = raw_path {
            let p = std::path::Path::new(raw);
            if p.is_absolute() {
                let norm_p = Self::canonicalize_path_best_effort(p);
                let mut best: Option<(usize, PathBuf)> = None;
                let mut consider = |root: &std::path::Path| {
                    if let Some(depth) = Self::matched_root_depth(&norm_p, root) {
                        if best
                            .as_ref()
                            .is_none_or(|(best_depth, _)| depth > *best_depth)
                        {
                            best = Some((depth, root.to_path_buf()));
                        }
                    }
                };
                // Tie-breaking order: primary workspace -> extra writable roots ->
                // read-only roots -> session scratch roots; strictly deeper prefix
                // always wins regardless of list order.
                consider(&self.workspace);
                for root in &self.extra_workspace_roots {
                    consider(root);
                }
                for root in &self.read_only_roots {
                    consider(root);
                }
                if let Some(sdir) = &self.tool_output_scratch_dir {
                    consider(sdir);
                }
                if let Some(Ok(lease)) = self.scratch_lease.get() {
                    consider(lease.path());
                }
                if let Some((_, root)) = best {
                    return root;
                }
                if self.session_role == SessionRole::GlobalRouterL0 {
                    let mut anchor = if p.is_dir() {
                        p.to_path_buf()
                    } else {
                        match p.parent() {
                            Some(parent) => parent.to_path_buf(),
                            None => return self.workspace.clone(),
                        }
                    };
                    loop {
                        if anchor.is_dir() {
                            return anchor;
                        }
                        match anchor.parent() {
                            Some(parent) => anchor = parent.to_path_buf(),
                            None => break,
                        }
                    }
                }
            } else if let Some(root) = self.resolve_relative_fallback_root(raw) {
                return root;
            }
        }
        self.workspace.clone()
    }

    /// Resolve the read root for a `read_file` / `read_files` call that may
    /// name one path or a `paths` / `reads` batch. A batch of absolute paths
    /// across multiple approved roots (or any owner-scoped paths for the Global
    /// Router) uses their common existing directory as the confinement anchor
    /// so cross-project batch reads succeed in one round.
    fn read_root_for_args(&self, args: &Value) -> PathBuf {
        let mut paths: Vec<&str> = Vec::new();
        if let Some(path) = args
            .get("path")
            .or_else(|| args.get("Path"))
            .and_then(Value::as_str)
        {
            paths.push(path);
        }
        if paths.is_empty() {
            if let Some(items) = args.get("paths").and_then(Value::as_array) {
                for item in items {
                    if let Some(path) = item.as_str() {
                        paths.push(path);
                    }
                }
            }
        }
        if paths.is_empty() {
            if let Some(items) = args.get("reads").and_then(Value::as_array) {
                for item in items {
                    if let Some(path) = item.get("path").and_then(Value::as_str) {
                        paths.push(path);
                    }
                }
            }
        }
        if paths.is_empty() {
            return self.workspace.clone();
        }
        if paths.len() == 1 {
            return self.read_root_for_path(Some(paths[0]));
        }
        let all_absolute = paths.iter().all(|path| Path::new(path).is_absolute());
        if all_absolute
            && (self.session_role == SessionRole::GlobalRouterL0
                || paths
                    .iter()
                    .all(|path| self.is_inside_approved_read_roots(Path::new(path))))
        {
            if let Some(anchor) = owner_read_anchor_for_paths(&paths) {
                return anchor;
            }
        }
        let first = self.read_root_for_path(Some(paths[0]));
        let all_under_first = paths.iter().all(|path| {
            let p = Path::new(path);
            p.is_absolute()
                && (p.starts_with(&first)
                    || std::fs::canonicalize(&first).is_ok_and(|root| p.starts_with(root)))
        });
        if all_under_first {
            return first;
        }
        self.workspace.clone()
    }

    /// Resolve which approved writable root owns a write/edit/delete path
    /// (primary workspace or explicitly approved `extra_workspace_roots`,
    /// never `read_only_roots`) using longest-prefix precedence.
    fn write_root_for_path(&self, raw_path: Option<&str>) -> &std::path::Path {
        if let Some(raw) = raw_path {
            let p = std::path::Path::new(raw);
            if p.is_absolute() {
                let norm_p = Self::canonicalize_path_best_effort(p);
                let mut best: Option<(usize, &std::path::Path)> = None;
                for root in std::iter::once(self.workspace.as_path())
                    .chain(self.extra_workspace_roots.iter().map(PathBuf::as_path))
                {
                    if let Some(depth) = Self::matched_root_depth(&norm_p, root) {
                        if best
                            .as_ref()
                            .is_none_or(|(best_depth, _)| depth > *best_depth)
                        {
                            best = Some((depth, root));
                        }
                    }
                }
                if let Some((_, root)) = best {
                    return root;
                }
            }
        }
        self.workspace.as_path()
    }

    /// Return `Some(refusal)` if `raw_path` falls under a configured
    /// `readOnlyPaths` root that is NOT overridden by a more-specific (or equal)
    /// writable root (`self.workspace` or `self.extra_workspace_roots`).
    ///
    /// Example: a delegated Worker whose writable worktree is
    /// `/repo/data/worktrees/asgn-1` with read-only parent `/repo` MUST be
    /// allowed to edit files inside `/repo/data/worktrees/asgn-1`, while writes
    /// to `/repo/src/main.rs` remain refused.
    fn read_only_write_refusal(&self, raw_path: Option<&str>) -> Option<String> {
        if self.read_only_roots.is_empty() {
            return None;
        }
        let raw = raw_path?.trim();
        if raw.is_empty() || raw.starts_with("tofu://") {
            return None;
        }
        let candidate = if std::path::Path::new(raw).is_absolute() {
            PathBuf::from(raw)
        } else {
            self.workspace.join(raw)
        };
        let norm_candidate = Self::canonicalize_path_best_effort(&candidate);
        let best_writable_depth = std::iter::once(self.workspace.as_path())
            .chain(self.extra_workspace_roots.iter().map(PathBuf::as_path))
            .filter_map(|root| Self::matched_root_depth(&norm_candidate, root))
            .max();
        let best_ro = self
            .read_only_roots
            .iter()
            .filter_map(|ro| Self::matched_root_depth(&norm_candidate, ro).map(|depth| (depth, ro)))
            .max_by_key(|(depth, _)| *depth);
        if let Some((ro_depth, ro)) = best_ro {
            if best_writable_depth.is_none_or(|w_depth| ro_depth > w_depth) {
                return Some(format!(
                    "Path {raw:?} is under read-only workspace root {:?}",
                    ro.display()
                ));
            }
        }
        None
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

    pub(super) fn live_swarm_sessions(
        &self,
    ) -> Option<&crate::engine::resident::SwarmSessionRegistry> {
        self.swarm_sessions.as_deref()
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

    #[cfg(unix)]
    pub fn with_managed_file_write(
        mut self,
        data_root: PathBuf,
        turn_id: impl Into<String>,
        claim: super::storage_v2::WorkerClaim,
    ) -> Self {
        self.managed_file_write = Some(managed_file_write::Binding {
            data_root,
            turn_id: turn_id.into(),
            claim,
        });
        self.tool_schemas.insert(
            file_effect_inspection::NAME.into(),
            file_effect_inspection::specification()["function"]["parameters"].clone(),
        );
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
        self.tool_schemas.insert(
            response_documents::ASSET_NAME.into(),
            response_documents::asset_specification()["function"]["parameters"].clone(),
        );
        self.tool_schemas.insert(
            response_documents::RICH_RESPONSE_NAME.into(),
            response_documents::rich_response_specification()["function"]["parameters"].clone(),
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
        self.tool_schemas.insert(
            "research_workspace".into(),
            research_workspace::specification()["function"]["parameters"].clone(),
        );
        self.tool_schemas.insert(
            "research_document".into(),
            research_document::specification()["function"]["parameters"].clone(),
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

    pub(super) fn with_coordinator_binding_refusal(mut self, reason: impl Into<String>) -> Self {
        self.coordinator_binding_refusal = Some(reason.into());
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
            turn_id: self.actor_turn_id(),
            call_id: "",
            frame_id: 0,
            pending_subframe_folds: None,
        })
    }

    /// The Turn executing this tool call: the bound working-file scope's turn
    /// when the serve loop bound one, else the job task id (a tool call always
    /// runs on exactly one Turn). It is the actor recorded for tool effects a
    /// caller never has to describe, e.g. `cancel_project_work`.
    fn actor_turn_id(&self) -> &str {
        #[cfg(unix)]
        {
            if let Some(sources) = self.working_files.as_ref() {
                return sources.turn_id();
            }
        }
        &self.task_id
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
            turn_id: self.actor_turn_id(),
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
                if args.get("blocking").and_then(Value::as_bool) == Some(false) {
                    return match self.record_nonblocking_question(call, args) {
                        Ok(value) => ToolRun::Finished {
                            output: value.to_string(),
                            is_error: false,
                        },
                        Err(reason) => ToolRun::Finished {
                            output: format!("Error showing question: {reason}"),
                            is_error: true,
                        },
                    };
                }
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
        let Some(Ok(lease)) = self.scratch_lease.get() else {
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
    fn workspace(&self) -> Option<&Path> {
        Some(&self.workspace)
    }

    fn on_context_compacted(&self) {
        self.compaction_epoch.fetch_add(1, Ordering::AcqRel);
    }

    fn attended_tool_limit(&self) -> Option<u64> {
        self.attended_tool_limit
    }

    fn has_working_facts(&self) -> bool {
        #[cfg(unix)]
        {
            self.working_files.is_some()
        }
        #[cfg(not(unix))]
        {
            false
        }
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
        self.run_with_live_events_in_llm_round(
            call,
            round,
            round.saturating_sub(1),
            operation_id,
            publish,
            cancel,
        )
    }

    fn run_with_live_events_in_llm_round(
        &self,
        call: &ToolCall,
        round: u32,
        llm_round: u32,
        operation_id: &str,
        publish: super::ports::ToolEventPublisher,
        cancel: &CancelToken,
    ) -> ToolRun {
        self.run_with_live_events_in_llm_round_parsed(
            call,
            None,
            round,
            llm_round,
            operation_id,
            publish,
            cancel,
        )
    }

    fn run_with_live_events_in_llm_round_parsed(
        &self,
        call: &ToolCall,
        parsed_args: Option<&Value>,
        round: u32,
        llm_round: u32,
        operation_id: &str,
        publish: super::ports::ToolEventPublisher,
        cancel: &CancelToken,
    ) -> ToolRun {
        if crate::tools_catalog::gateway_schema::is_execution_gateway_name(&call.name) {
            let run = self.run_execute_gateway_live(
                call,
                parsed_args,
                round,
                llm_round,
                operation_id,
                Some(publish),
                cancel,
            );
            self.pulse_tool_completion(call, &run);
            return run;
        }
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
        self.run_in_round_parsed(call, parsed_args, round, cancel)
    }

    fn run_in_round(&self, call: &ToolCall, round: u32, cancel: &CancelToken) -> ToolRun {
        self.run_in_round_parsed(call, None, round, cancel)
    }

    fn run_in_round_parsed(
        &self,
        call: &ToolCall,
        parsed_args: Option<&Value>,
        round: u32,
        cancel: &CancelToken,
    ) -> ToolRun {
        self.run_in_round_parsed_with_dedup(call, parsed_args, round, false, cancel)
    }

    fn requires_live_events(&self, name: &str) -> bool {
        if crate::tools_catalog::gateway_schema::is_execution_gateway_name(name) {
            return true;
        }
        #[cfg(unix)]
        if tofu_contracts::project_file_write::supports_managed_replacement(name)
            && self.managed_file_write.is_some()
        {
            return true;
        }
        self.client_tools.contains_key(name)
    }

    fn permits_speculation(&self, call: &ToolCall) -> bool {
        self.permits_speculation_parsed(call, None)
    }

    fn permits_speculation_parsed(&self, call: &ToolCall, parsed_args: Option<&Value>) -> bool {
        if crate::tools_catalog::gateway_schema::is_execution_gateway_name(&call.name)
            || matches!(call.name.as_str(), "poll" | "check_background_command")
        {
            return false;
        }
        if call.name != "read_files" {
            return true;
        }
        match parsed_args {
            Some(args) => args["bind_sources"] != true,
            None => serde_json::from_str::<Value>(&call.arguments)
                .is_ok_and(|args| args["bind_sources"] != true),
        }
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
        if name == "workspace_diff" {
            return EffectClass::ReadOnly;
        }
        if matches!(name, "workspace_checkpoint" | "workspace_rewind") {
            return EffectClass::Mutating;
        }
        effect_class_for_tool(name)
    }

    fn mutating_target_paths(&self, call: &ToolCall) -> Option<Vec<PathBuf>> {
        let args: Value = serde_json::from_str(&call.arguments).ok()?;
        let resolve = |raw: &str| -> Option<PathBuf> {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return None;
            }
            if trimmed.starts_with(tofu_resource_fabric::workspace::WORKSPACE_URI_PREFIX) {
                return Some(PathBuf::from(trimmed));
            }
            fs_ops::resolve_confined_path(&self.workspace, trimmed).ok()
        };
        let mut out = Vec::new();
        match call.name.as_str() {
            "write_file" | "delete_file" => {
                let raw = args
                    .get("path")
                    .or_else(|| args.get("Path"))
                    .and_then(Value::as_str)?;
                out.push(resolve(raw)?);
            }
            "edit_file" | "multi_edit" => {
                let default_path = args
                    .get("path")
                    .or_else(|| args.get("Path"))
                    .and_then(Value::as_str);
                if let Some(batch) = args.get("edits").and_then(Value::as_array) {
                    if batch.is_empty() {
                        return None;
                    }
                    for item in batch {
                        let raw = item
                            .get("path")
                            .or_else(|| item.get("Path"))
                            .and_then(Value::as_str)
                            .or(default_path)?;
                        out.push(resolve(raw)?);
                    }
                } else {
                    out.push(resolve(default_path?)?);
                }
            }
            "move_file" => {
                let src = args
                    .get("source")
                    .or_else(|| args.get("from"))
                    .or_else(|| args.get("src"))
                    .and_then(Value::as_str)?;
                let dst = args
                    .get("destination")
                    .or_else(|| args.get("to"))
                    .or_else(|| args.get("dst"))
                    .and_then(Value::as_str)?;
                out.push(resolve(src)?);
                out.push(resolve(dst)?);
            }
            // Parallelizable project coordination & Swarm tools: return disjoint
            // synthetic resource keys so independent delegations, cross-project
            // routes/messages/landings, and disjoint assignment controls execute
            // concurrently in one causal wave while conflicting operations serialize.
            "delegate_project_work" => {
                let idem = args
                    .get("idempotency_key")
                    .or_else(|| args.get("idempotencyKey"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let key = match idem {
                    Some(k) => format!("__delegate_idem__/{k}"),
                    None => format!("__delegate_call__/{}", call.id),
                };
                out.push(PathBuf::from(key));
            }
            "dispatch_project_assignment" | "cancel_project_work" => {
                let target = args
                    .get("assignment_id")
                    .or_else(|| args.get("worker_conversation_id"))
                    .or_else(|| args.get("id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())?;
                out.push(PathBuf::from(format!("__assignment__/{target}")));
            }
            "review_project_work" => {
                let target = args
                    .get("assignment_id")
                    .or_else(|| args.get("worker_conversation_id"))
                    .or_else(|| args.get("id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())?;
                out.push(PathBuf::from(format!("__assignment__/{target}")));
                let landing = args.get("land").and_then(Value::as_bool).unwrap_or(false)
                    || matches!(
                        args.get("action").and_then(Value::as_str),
                        Some("accept_and_land" | "land")
                    );
                if landing {
                    let proj = args
                        .get("project_path")
                        .or_else(|| args.get("projectPath"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(coordination_runtime::normalize_project_path)
                        .unwrap_or_else(|| {
                            coordination_runtime::normalize_project_path(
                                &self.workspace.to_string_lossy(),
                            )
                        });
                    out.push(PathBuf::from(format!("__project_land__/{proj}")));
                }
            }
            "spawn_agents" | "spawn_subagent" => {
                let scope = if self.conversation_id.is_empty() {
                    self.task_id.as_str()
                } else {
                    self.conversation_id.as_str()
                };
                out.push(PathBuf::from(format!("__swarm_conv__/{scope}")));
            }
            "manage_agents" => {
                let action = args.get("action").and_then(Value::as_str).unwrap_or("");
                let single_agent = args
                    .get("agent_id")
                    .or_else(|| args.get("id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if matches!(action, "stop" | "cleanup") && args.get("agent_ids").is_none() {
                    if let Some(aid) = single_agent {
                        out.push(PathBuf::from(format!("__swarm_agent__/{aid}")));
                    } else {
                        out.push(PathBuf::from(format!(
                            "__swarm_conv__/{}",
                            self.conversation_id
                        )));
                    }
                } else {
                    out.push(PathBuf::from(format!(
                        "__swarm_conv__/{}",
                        self.conversation_id
                    )));
                }
            }
            "send_project_message" => {
                let target = args
                    .get("project_path")
                    .or_else(|| args.get("projectPath"))
                    .or_else(|| args.get("recipient"))
                    .or_else(|| args.get("to"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())?;
                out.push(PathBuf::from(format!(
                    "__mailbox__/{}",
                    coordination_runtime::normalize_project_path(target)
                )));
            }
            "route_to_project" | "router_route" => {
                let target = args
                    .get("project_path")
                    .or_else(|| args.get("projectPath"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())?;
                out.push(PathBuf::from(format!(
                    "__route_project__/{}",
                    coordination_runtime::normalize_project_path(target)
                )));
            }
            _ => return None,
        }
        (!out.is_empty()).then_some(out)
    }

    fn run(&self, call: &ToolCall, cancel: &CancelToken) -> ToolRun {
        self.run_parsed(call, None, cancel)
    }

    fn run_parsed(
        &self,
        call: &ToolCall,
        parsed_args: Option<&Value>,
        cancel: &CancelToken,
    ) -> ToolRun {
        self.run_parsed_with_dedup(call, parsed_args, false, cancel)
    }

    fn drain_pending_subframe_folds(&self) -> Vec<(u64, String)> {
        let mut guard = self
            .pending_subframe_folds
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        std::mem::take(&mut *guard)
    }

    fn drain_pending_tool_images(&self) -> Vec<(String, super::types::MessageImage)> {
        let mut images = {
            let mut guard = self
                .pending_tool_images
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            std::mem::take(&mut *guard)
        };
        let mut tracker = self
            .read_files_seen
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        images.extend(tracker.drain_staged_images());
        images
    }

    fn discard_pending_tool_images(&self) {
        self.pending_tool_images
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clear();
        self.read_files_seen
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clear_staged_images();
    }

    #[allow(private_interfaces)]
    fn take_polled_background_receipts(
        &self,
        tool_call_id: &str,
    ) -> Vec<command_background_wake::BackgroundReceipt> {
        self.pending_polled_background_receipts
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .remove(tool_call_id)
            .unwrap_or_default()
    }

    fn discard_polled_background_receipts(&self) {
        self.pending_polled_background_receipts
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clear();
    }

    fn take_tool_evidence_delta(
        &self,
        tool_call_id: &str,
    ) -> Option<super::evidence_ledger::ToolEvidenceDelta> {
        let mut guard = self
            .pending_tool_evidence
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        guard.remove(tool_call_id)
    }
}

impl ProductionToolPort {
    pub(super) fn record_polled_background_receipts(
        &self,
        tool_call_id: &str,
        receipts: Vec<command_background_wake::BackgroundReceipt>,
    ) {
        if tool_call_id.is_empty() || receipts.is_empty() {
            return;
        }
        self.pending_polled_background_receipts
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .entry(tool_call_id.to_owned())
            .or_default()
            .extend(receipts);
    }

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

    /// Lazily discover unseen nested `AGENTS.md` files along ancestors of
    /// `touched_paths` strictly below `self.workspace` (root `AGENTS.md` is
    /// already injected in Layer 1 static session prefix). Each nested guide is
    /// emitted at most once per Turn via `seen_agents_md` so Layer 1 KV prefix
    /// caching stays completely unbroken.
    pub(super) fn discover_nested_agents_md(&self, touched_paths: &[PathBuf]) -> Option<String> {
        if touched_paths.is_empty() {
            return None;
        }
        let canon_root =
            std::fs::canonicalize(&self.workspace).unwrap_or_else(|_| self.workspace.clone());
        let mut blocks = Vec::new();
        for touched in touched_paths {
            let mut dirs = Vec::new();
            let mut cursor = touched.parent();
            while let Some(dir) = cursor {
                if dir == canon_root || !dir.starts_with(&canon_root) {
                    break;
                }
                dirs.push(dir.to_path_buf());
                cursor = dir.parent();
            }
            // Emit parent-most nested AGENTS.md before deeper child guides.
            for dir in dirs.into_iter().rev() {
                let candidate = dir.join("AGENTS.md");
                if !candidate.is_file() {
                    continue;
                }
                let canonical_agents = std::fs::canonicalize(&candidate).unwrap_or(candidate);
                if !canonical_agents.starts_with(&canon_root) {
                    continue;
                }
                let unseen = self
                    .seen_agents_md
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(canonical_agents.clone());
                if !unseen {
                    continue;
                }
                let Ok(raw) = std::fs::read_to_string(&canonical_agents) else {
                    continue;
                };
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let rel = fs_ops::workspace_relative_display(&canon_root, &canonical_agents);
                blocks.push(format!(
                    "<nested_agents_md path=\"{rel}\">\n{trimmed}\n</nested_agents_md>"
                ));
            }
        }
        (!blocks.is_empty()).then(|| blocks.join("\n\n"))
    }

    /// Unified post-edit hook invoked across `managed_file_write`, `write_file`,
    /// `edit_file`, `multi_edit`, and `apply_patch`: records seen files,
    /// collects live LSP diagnostics (or kicks off non-blocking LSP warm-up),
    /// records `IntegrationRadar` touches, and surfaces any unseen nested
    /// `AGENTS.md` guides.
    pub(super) fn after_file_mutation(&self, output: &mut String, touched: &[(String, PathBuf)]) {
        if touched.is_empty() {
            return;
        }
        let repo_key =
            tofu_project::green_spine::IntegrationRadar::canonical_repo_key(&self.workspace);
        let actor = if self.conversation_id.is_empty() {
            self.task_id.as_str()
        } else {
            self.conversation_id.as_str()
        };
        let mut resolved_paths = Vec::with_capacity(touched.len());
        for (rel, resolved) in touched {
            if let Ok(mut seen) = self.read_files_seen.lock() {
                seen.mark_seen_and_invalidate(resolved.clone());
            }
            if let Some(diag) = lsp::post_edit_instant_diagnostics(&self.workspace, resolved) {
                output.push('\n');
                output.push_str(&diag);
            }
            if let Some(alert) = tofu_project::green_spine::IntegrationRadar::global()
                .record_touch(&repo_key, actor, rel)
            {
                output.push('\n');
                output.push_str(&alert.format_advisory());
            }
            resolved_paths.push(resolved.clone());
        }
        if let Some(nested_guides) = self.discover_nested_agents_md(&resolved_paths) {
            output.push('\n');
            output.push_str(&nested_guides);
        }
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

    fn check_tool_admission(&self, call: &ToolCall, cancel: &CancelToken) -> Option<ToolRun> {
        if cancel.is_cancelled() {
            return Some(ToolRun::Cancelled { entered: false });
        }
        if self.plan_mode_soft_revoked.contains(&call.name) {
            return Some(ToolRun::RefusedBeforeEntry {
                reason: format!(
                    "Error (plan_mode_soft_revoked): Tool {:?} is revoked while Plan Mode is active; inspect read-only files and present a plan instead.",
                    call.name
                ),
            });
        }
        let tool_ns = if let Some(rest) = call.name.strip_prefix("mcp__") {
            rest.split_once("__").map(|(s, _)| s).unwrap_or("mcp")
        } else {
            ""
        };
        if let Some(rule) = crate::tools_catalog::tool_lifecycle::matching_disabled_rule(
            &call.name,
            tool_ns,
            &self.disabled_rules,
        ) {
            return Some(ToolRun::RefusedBeforeEntry {
                reason: format!(
                    "Error (disabled_by_user): Tool {:?} is disabled for this conversation (matched rule {:?}).",
                    call.name, rule
                ),
            });
        }
        if self.disabled_tools.contains(&call.name) {
            return Some(ToolRun::RefusedBeforeEntry {
                reason: format!(
                    "Error (disabled_by_user): Tool {:?} is disabled for this Turn.",
                    call.name
                ),
            });
        }
        if self.session_role.is_coordination_role() && surface::is_direct_execution_tool(&call.name)
        {
            return Some(ToolRun::RefusedBeforeEntry {
                reason: format!(
                    "Dispatch-only {:?} cannot run {:?} directly; delegate execution to a Worker via delegate_project_work.",
                    self.session_role, call.name
                ),
            });
        }
        if self.dag_read_only && !self::tool_role_policy::dag_worker_tool(&call.name, false) {
            return Some(ToolRun::RefusedBeforeEntry {
                reason: "Read-only project worker tool scope".into(),
            });
        }
        None
    }

    fn run_in_round_parsed_with_dedup(
        &self,
        call: &ToolCall,
        parsed_args: Option<&Value>,
        round: u32,
        mark_read_seen_only: bool,
        cancel: &CancelToken,
    ) -> ToolRun {
        #[cfg(unix)]
        if call.name == "read_files" {
            let owned;
            let args = match parsed_args {
                Some(v) => Some(v),
                None => {
                    owned = serde_json::from_str::<Value>(&call.arguments).ok();
                    owned.as_ref()
                }
            };
            if let Some(args) = args {
                if args["bind_sources"] == true {
                    let run = self.run_bound_file_read(round, call, args, cancel);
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
        let run = self.run_parsed_with_dedup(call, parsed_args, mark_read_seen_only, cancel);
        #[cfg(unix)]
        if let Some(scope) = &self.working_files {
            scope.tools.stage(round, call, &run);
        }
        run
    }

    fn run_parsed_with_dedup(
        &self,
        call: &ToolCall,
        parsed_args: Option<&Value>,
        mark_read_seen_only: bool,
        cancel: &CancelToken,
    ) -> ToolRun {
        let run = self.run_inner(call, parsed_args, mark_read_seen_only, cancel);
        self.pulse_tool_completion(call, &run);
        run
    }

    fn run_inner(
        &self,
        call: &ToolCall,
        parsed_args: Option<&Value>,
        mark_read_seen_only: bool,
        cancel: &CancelToken,
    ) -> ToolRun {
        if let Some(refused) = self.check_tool_admission(call, cancel) {
            return refused;
        }
        let owned_args: Value;
        let args: &Value = match parsed_args.filter(|v| v.is_object()) {
            Some(v) => v,
            None => {
                let schema = self.tool_schemas.get(&call.name);
                owned_args = match serde_json::from_str::<Value>(&call.arguments) {
                    Ok(v) if v.is_object() => v,
                    _ => match parse_and_repair_tool_arguments(&call.name, &call.arguments, schema)
                    {
                        Ok(repaired) => repaired.args,
                        Err(failure) => {
                            return ToolRun::Finished {
                                output: format!(
                                    "Error: invalid tool arguments JSON: {}",
                                    failure.message
                                ),
                                is_error: true,
                            };
                        }
                    },
                };
                &owned_args
            }
        };

        // `router_project`: unify snake_case/camelCase (`project_path` <-> `projectPath`),
        // handle `get|pause|resume|archive` cleanly without split-brain between
        // `project.dispatch` and `project.coordination.binding.v1`.
        if call.name == "router_project" {
            let action = args.get("action").and_then(Value::as_str).unwrap_or("");
            if matches!(action, "get" | "pause" | "resume" | "archive") {
                if let Some(tool) = &self.router_project {
                    let mut normalized = args.clone();
                    if let Some(obj) = normalized.as_object_mut() {
                        if let Some(p) = obj
                            .get("project_path")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                        {
                            obj.entry("projectPath".to_owned())
                                .or_insert_with(|| Value::String(p));
                        } else if let Some(p) = obj
                            .get("projectPath")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                        {
                            obj.entry("project_path".to_owned())
                                .or_insert_with(|| Value::String(p));
                        }
                        if let Some(rev) = obj.get("expected_revision").cloned() {
                            obj.entry("expectedRevision".to_owned()).or_insert(rev);
                        }
                        if let Some(idem) = obj.get("idempotency_key").cloned() {
                            obj.entry("idempotencyKey".to_owned()).or_insert(idem);
                        }
                    }
                    let use_hook = action == "get"
                        || normalized.get("expectedRevision").is_some()
                        || self.storage_client.is_none();
                    if use_hook {
                        return match tool(&normalized) {
                            Ok(value) => {
                                // Keep `project.coordination.binding.v1` in lockstep when the
                                // host follow-up hook mutated `project.dispatch` lifecycle.
                                if matches!(action, "pause" | "resume" | "archive") {
                                    if let (Some(client), Some(raw_path)) = (
                                        self.storage_client.as_ref(),
                                        normalized["projectPath"].as_str(),
                                    ) {
                                        let norm =
                                            coordination_runtime::normalize_project_path(raw_path);
                                        let bkey = coordination_runtime::binding_key(
                                            self.owner_user_id,
                                            &norm,
                                        );
                                        if let Ok(row) = coordination_runtime::record_get(
                                            client,
                                            self.owner_user_id,
                                            coordination_runtime::COORDINATION_BINDING_NAMESPACE,
                                            &bkey,
                                        ) {
                                            if row.get("value").is_some_and(Value::is_object) {
                                                let mut val = row["value"].clone();
                                                let next_state = match action {
                                                    "pause" => "paused",
                                                    "resume" => "active",
                                                    _ => "archived",
                                                };
                                                val["lifecycleState"] = json!(next_state);
                                                val["updatedAt"] =
                                                    json!(coordination_runtime::now_iso());
                                                let _ = coordination_runtime::record_put(
                                                    client,
                                                    self.owner_user_id,
                                                    coordination_runtime::COORDINATION_BINDING_NAMESPACE,
                                                    &bkey,
                                                    val,
                                                    row.get("version").and_then(Value::as_u64),
                                                    &format!(
                                                        "router-proj-sync:{next_state}:{}",
                                                        call.id
                                                    ),
                                                );
                                            }
                                        }
                                    }
                                }
                                ToolRun::Finished {
                                    output: value.to_string(),
                                    is_error: false,
                                }
                            }
                            Err(output) => ToolRun::Finished {
                                output,
                                is_error: true,
                            },
                        };
                    }
                }
            }
        }

        if call.name == "read_tool_artifact" {
            return self.run_storage_tool(call, |ctx| {
                storage_tools::tool_read_tool_artifact_shim(ctx, args, cancel)
            });
        }

        match call.name.as_str() {
            "workspace_checkpoint" => {
                let (output, is_error) = checkpoint_git::tool_workspace_checkpoint(
                    &self.workspace,
                    self.data_root.as_deref(),
                    Some(&self.task_id),
                    args,
                );
                return ToolRun::Finished { output, is_error };
            }
            "workspace_diff" => {
                let (output, is_error) = checkpoint_git::tool_workspace_diff(
                    &self.workspace,
                    self.data_root.as_deref(),
                    args,
                );
                return ToolRun::Finished { output, is_error };
            }
            "workspace_rewind" => {
                let (mut output, is_error, touched) =
                    checkpoint_git::tool_workspace_rewind_with_touched(
                        &self.workspace,
                        self.data_root.as_deref(),
                        &self.file_mutex,
                        args,
                    );
                if !is_error && !touched.is_empty() {
                    if let Ok(mut seen) = self.read_files_seen.lock() {
                        seen.invalidate_all();
                    }
                    self.after_file_mutation(&mut output, &touched);
                }
                return ToolRun::Finished { output, is_error };
            }
            _ => {}
        }

        let Some(route) = route_for_tool(&call.name) else {
            return ToolRun::RefusedBeforeEntry {
                reason: format!("unknown tool {:?}", call.name),
            };
        };

        match route {
            ToolRoute::Native => match call.name.as_str() {
                "inspect_image" => {
                    let deliverable_ws = self.deliverable_workspace();
                    match media_inspect::run_inspect_image(
                        &deliverable_ws,
                        &self.extra_workspace_roots,
                        &self.read_only_roots,
                        args,
                    ) {
                        Ok((output, image, caption)) => {
                            self.stage_tool_image(caption, image);
                            ToolRun::Finished {
                                output,
                                is_error: false,
                            }
                        }
                        Err(output) => ToolRun::Finished {
                            output,
                            is_error: true,
                        },
                    }
                }
                "inspect_video" => {
                    let deliverable_ws = self.deliverable_workspace();
                    match media_inspect::run_inspect_video(
                        &deliverable_ws,
                        &self.extra_workspace_roots,
                        &self.read_only_roots,
                        args,
                    ) {
                        Ok((output, image, caption)) => {
                            self.stage_tool_image(caption, image);
                            ToolRun::Finished {
                                output,
                                is_error: false,
                            }
                        }
                        Err(output) => ToolRun::Finished {
                            output,
                            is_error: true,
                        },
                    }
                }
                "cinema_analyze_reference"
                | "cinema_lock_anchor"
                | "cinema_prepare_first_frame"
                | "cinema_check_clip"
                | "cinema_retime_clip"
                | "cinema_render_cutlist"
                | "cinema_mux_av"
                | "cinema_compare_versions"
                | "cinema_compose_showcase"
                | "cinema_audio_analyze"
                | "cinema_score_render"
                | "cinema_cost_quote"
                | "cinema_taste_summary"
                | "cinema_blender_render" => {
                    let deliverable_ws = self.deliverable_workspace();
                    match media_studio_tools::run_cinema_tool_for_role(
                        &deliverable_ws,
                        self.session_role,
                        &call.name,
                        args,
                    ) {
                        Ok((output, staged)) => {
                            if let Some((caption, img)) = staged {
                                self.stage_tool_image(caption, img);
                            }
                            ToolRun::Finished {
                                output,
                                is_error: false,
                            }
                        }
                        Err(output) => ToolRun::Finished {
                            output,
                            is_error: true,
                        },
                    }
                }
                "motion_video_env_check"
                | "motion_video_storyboard_check"
                | "motion_video_check"
                | "motion_video_render"
                | "motion_video_probe"
                | "motion_video_concat"
                | "motion_video_narrate"
                | "motion_video_mux" => {
                    let deliverable_ws = self.deliverable_workspace();
                    match media_studio_tools::run_motion_video_tool_with_media(
                        &deliverable_ws,
                        self.owner_user_id,
                        &call.name,
                        args,
                        self.media_provider.as_deref(),
                    ) {
                        Ok(output) => ToolRun::Finished {
                            output,
                            is_error: false,
                        },
                        Err(output) => ToolRun::Finished {
                            output,
                            is_error: true,
                        },
                    }
                }
                "slides_to_video" => {
                    let deliverable_ws = self.deliverable_workspace();
                    let fallback_roots = self.approval_fallback_roots();
                    match media_studio_tools::run_slides_to_video_with_context(
                        &deliverable_ws,
                        self.owner_user_id,
                        self.session_role,
                        &fallback_roots,
                        args,
                        self.media_provider.as_deref(),
                    ) {
                        Ok((output, staged)) => {
                            if let Some((caption, img)) = staged {
                                self.stage_tool_image(caption, img);
                            }
                            ToolRun::Finished {
                                output,
                                is_error: false,
                            }
                        }
                        Err(output) => ToolRun::Finished {
                            output,
                            is_error: true,
                        },
                    }
                }
                "generate_image"
                | "generate_video"
                | "generate_music"
                | "generate_audio_stem"
                | "generate_speech" => {
                    let deliverable_ws = self.deliverable_workspace();
                    let fallback_roots = self.approval_fallback_roots();
                    match media_studio_tools::run_paid_media_generation_with_context(
                        &deliverable_ws,
                        self.owner_user_id,
                        self.session_role,
                        &fallback_roots,
                        &call.name,
                        args,
                        self.media_provider.as_deref(),
                    ) {
                        Ok((mut output, staged)) => {
                            if let Some((caption, img)) = staged {
                                self.stage_tool_image(caption, img);
                            }
                            if call.name == "generate_image"
                                && self.surface_profile.is_interactive_web()
                            {
                                if let (Some(root), Ok(mut receipt)) = (
                                    self.response_publication.as_ref(),
                                    serde_json::from_str::<Value>(&output),
                                ) {
                                    if let Some(rel_path) = receipt
                                        .get("output_path")
                                        .or_else(|| receipt.get("path"))
                                        .and_then(Value::as_str)
                                        .map(str::to_owned)
                                    {
                                        let alt = args
                                            .get("prompt")
                                            .and_then(Value::as_str)
                                            .filter(|s| !s.trim().is_empty())
                                            .unwrap_or("Generated image");
                                        let pub_args = json!({ "path": rel_path, "alt": alt });
                                        let mut published_draft = None;
                                        let _ = self.run_storage_tool(call, |ctx| {
                                            let (run, draft) = response_documents::publish_asset(
                                                root, ctx, &pub_args, cancel,
                                            );
                                            published_draft = draft;
                                            run
                                        });
                                        if let Some(draft) = published_draft {
                                            let asset_id = draft.asset_id.clone();
                                            let url = draft.url.clone();
                                            let (media_id, ledger_snapshot) = {
                                                let mut ledger = self
                                                    .evidence_ledger
                                                    .lock()
                                                    .unwrap_or_else(|p| p.into_inner());
                                                let mid = ledger.upsert_media(&call.id, draft);
                                                let snap = (!ledger.is_empty())
                                                    .then(|| ledger.to_value());
                                                (mid, snap)
                                            };
                                            if let (Some(mid), Some(obj)) =
                                                (media_id, receipt.as_object_mut())
                                            {
                                                obj.insert("mediaId".into(), json!(mid));
                                                if let Some(aid) = asset_id {
                                                    obj.insert("assetId".into(), json!(aid));
                                                }
                                                if let Some(u) = url {
                                                    obj.insert("assetUrl".into(), json!(u));
                                                }
                                                output = receipt.to_string();
                                            }
                                            if let Some(snap) = ledger_snapshot {
                                                self.record_tool_evidence_delta(
                                                    &call.id,
                                                    super::evidence_ledger::ToolEvidenceDelta {
                                                        results: None,
                                                        ledger_snapshot: Some(snap),
                                                    },
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                            ToolRun::Finished {
                                output,
                                is_error: false,
                            }
                        }
                        Err(output) => ToolRun::Finished {
                            output,
                            is_error: true,
                        },
                    }
                }
                "paper_build" => self.run_paper_build(call, args, cancel),
                "paper_frame"
                | "paper_switch_venue"
                | "paper_figure"
                | "paper_table"
                | "paper_algorithm"
                | "paper_compile"
                | "paper_audit"
                | "venue_submission_policy" => {
                    let deliverable_ws = self.deliverable_workspace();
                    let fallback_roots = self.approval_fallback_roots();
                    let tenant = self.tenant_id.as_deref().unwrap_or("");
                    let panel_ctx = self.make_panel_ctx(&deliverable_ws, tenant, cancel);
                    let studio_ctx = paper_studio::PaperStudioContext {
                        workspace: &deliverable_ws,
                        owner_user_id: self.owner_user_id,
                        session_role: self.session_role,
                        fallback_approval_roots: &fallback_roots,
                        media_provider: self.media_provider.as_deref(),
                        panel_ctx: Some(&panel_ctx),
                    };
                    match paper_studio::run_paper_studio_tool_with_context(
                        &studio_ctx,
                        &call.name,
                        args,
                    ) {
                        Ok((output, staged)) => {
                            if let Some((caption, img)) = staged {
                                self.stage_tool_image(caption, img);
                            }
                            ToolRun::Finished {
                                output,
                                is_error: false,
                            }
                        }
                        Err(output) => ToolRun::Finished {
                            output,
                            is_error: true,
                        },
                    }
                }
                "slides_workshop" => {
                    let deliverable_ws = self.deliverable_workspace();
                    let tenant = self.tenant_id.as_deref().unwrap_or("");
                    let panel_ctx = self.make_panel_ctx(&deliverable_ws, tenant, cancel);
                    match slides_workshop::run_slides_workshop(&panel_ctx, args) {
                        Ok((output, staged)) => {
                            if let Some((caption, img)) = staged {
                                self.stage_tool_image(caption, img);
                            }
                            ToolRun::Finished { output, is_error: false }
                        }
                        Err(output) => ToolRun::Finished { output, is_error: true },
                    }
                }
                "paper_panel_review" | "paper_novelty_audit" => {
                    let deliverable_ws = self.deliverable_workspace();
                    let tenant = self.tenant_id.as_deref().unwrap_or("");
                    let panel_ctx = self.make_panel_ctx(&deliverable_ws, tenant, cancel);
                    let res = if call.name == "paper_panel_review" {
                        paper_panel::run_paper_panel_review(&panel_ctx, args)
                    } else {
                        paper_panel::run_paper_novelty_audit(&panel_ctx, args)
                    };
                    match res {
                        Ok(output) => ToolRun::Finished { output, is_error: false },
                        Err(output) => ToolRun::Finished { output, is_error: true },
                    }
                }
                "read_file" | "read_files" => {
                    if args["bind_sources"] == true {
                        return ToolRun::RefusedBeforeEntry {
                            reason: "A working-file witness requires a committed read_files call".into(),
                        };
                    }
                    let root = self.read_root_for_args(args);
                    let dedup = fs_ops::ReadDedupContext {
                        tracker: &self.read_files_seen,
                        call_id: &call.id,
                        compaction_epoch: self.compaction_epoch.load(Ordering::Acquire),
                        mark_seen_only: mark_read_seen_only,
                    };
                    let (mut output, is_error, paths) = fs_ops::tool_read_file_with_dedup_and_paths(
                        &root,
                        args,
                        Some(&dedup),
                        |uri, max_bytes| self.read_workspace_file(uri, max_bytes, cancel),
                    );
                    if !is_error {
                        if let Some(nested_guides) = self.discover_nested_agents_md(&paths) {
                            output.push('\n');
                            output.push_str(&nested_guides);
                        }
                    }
                    ToolRun::Finished { output, is_error }
                }
                "write_file" => {
                    let raw_path = args
                        .get("path")
                        .or_else(|| args.get("Path"))
                        .and_then(Value::as_str);
                    if let Some(reason) = self.read_only_write_refusal(raw_path) {
                        return ToolRun::RefusedBeforeEntry { reason };
                    }
                    let write_root = self.write_root_for_path(raw_path);
                    let run = fs_ops::tool_write_file(write_root, &self.file_mutex, args, |request| {
                        self.mutate_workspace_file(request, cancel)
                    });
                    if let ToolRun::Finished { mut output, is_error: false } = run {
                        if let Some(rel) = raw_path
                            .filter(|s| !s.starts_with(tofu_resource_fabric::workspace::WORKSPACE_URI_PREFIX))
                        {
                            if let Ok(resolved) = fs_ops::resolve_confined_path(write_root, rel) {
                                self.after_file_mutation(
                                    &mut output,
                                    &[(rel.to_owned(), resolved)],
                                );
                            }
                        }
                        ToolRun::Finished { output, is_error: false }
                    } else {
                        run
                    }
                }
                "edit_file" | "multi_edit" => {
                    let raw_path = args
                        .get("path")
                        .or_else(|| args.get("Path"))
                        .and_then(Value::as_str);
                    if let Some(reason) = self.read_only_write_refusal(raw_path) {
                        return ToolRun::RefusedBeforeEntry { reason };
                    }
                    if let Some(edits) = args.get("edits").and_then(Value::as_array) {
                        for item in edits {
                            if let Some(reason) = self.read_only_write_refusal(item.get("path").and_then(Value::as_str)) {
                                return ToolRun::RefusedBeforeEntry { reason };
                            }
                        }
                    }
                    let write_root = self.write_root_for_path(raw_path.or_else(|| {
                        args.get("edits")
                            .and_then(Value::as_array)
                            .and_then(|arr| arr.first())
                            .and_then(|item| item.get("path").and_then(Value::as_str))
                    }));
                    let edit_paths = fs_ops::collect_edit_paths(write_root, args);
                    if self.enforce_read_before_edit && !edit_paths.is_empty() {
                        let seen = self
                            .read_files_seen
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        for (rel, resolved) in &edit_paths {
                            if !seen.contains_path(resolved) {
                                return ToolRun::Finished {
                                    output: format!(
                                        "Error editing {rel}: read {rel} with read_file before editing it so your target matches current file contents."
                                    ),
                                    is_error: true,
                                };
                            }
                        }
                    }
                    let run = fs_ops::tool_edit_file(write_root, &self.file_mutex, args, |request| {
                        self.mutate_workspace_file(request, cancel)
                    });
                    if let ToolRun::Finished { mut output, is_error: false } = run {
                        self.after_file_mutation(&mut output, &edit_paths);
                        ToolRun::Finished { output, is_error: false }
                    } else {
                        run
                    }
                }
                "delete_file" => {
                    let raw_path = args
                        .get("path")
                        .or_else(|| args.get("Path"))
                        .and_then(Value::as_str);
                    if let Some(reason) = self.read_only_write_refusal(raw_path) {
                        return ToolRun::RefusedBeforeEntry { reason };
                    }
                    let write_root = self.write_root_for_path(raw_path);
                    let (output, is_error) =
                        fs_ops::tool_delete_file(write_root, &self.file_mutex, args);
                    if !is_error {
                        if let Some(rel) = raw_path {
                            if let Ok(resolved) = fs_ops::resolve_confined_path(write_root, rel) {
                                if let Ok(mut seen) = self.read_files_seen.lock() {
                                    seen.invalidate_path(&resolved);
                                }
                            }
                        }
                    }
                    ToolRun::Finished { output, is_error }
                }
                "move_file" => {
                    if let Some(reason) = self
                        .read_only_write_refusal(args.get("source").and_then(Value::as_str))
                        .or_else(|| self.read_only_write_refusal(args.get("destination").and_then(Value::as_str)))
                    {
                        return ToolRun::RefusedBeforeEntry { reason };
                    }
                    let (output, is_error) =
                        fs_ops::tool_move_file(&self.workspace, &self.file_mutex, args);
                    if !is_error {
                        if let Ok(mut seen) = self.read_files_seen.lock() {
                            for key in ["source", "destination"] {
                                if let Some(rel) = args.get(key).and_then(Value::as_str) {
                                    if let Ok(resolved) = fs_ops::resolve_confined_path(&self.workspace, rel) {
                                        seen.invalidate_path(&resolved);
                                    }
                                }
                            }
                        }
                    }
                    ToolRun::Finished { output, is_error }
                }
                "apply_patch" => {
                    if !self.read_only_roots.is_empty() {
                        if let Some(patch) = args.get("patch").and_then(Value::as_str) {
                            for line in patch.lines() {
                                if let Some(rest) = line.strip_prefix("+++ ") {
                                    let p = rest.trim().strip_prefix("b/").unwrap_or(rest.trim());
                                    if let Some(reason) = self.read_only_write_refusal(Some(p)) {
                                        return ToolRun::RefusedBeforeEntry { reason };
                                    }
                                }
                            }
                        }
                    }
                    let (mut output, is_error, modified_paths) =
                        fs_ops::tool_apply_patch_with_paths(&self.workspace, &self.file_mutex, args);
                    if !is_error {
                        self.after_file_mutation(&mut output, &modified_paths);
                    }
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
                "integration_submit" => {
                    let Some(summary) = args
                        .get("summary")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    else {
                        return ToolRun::RefusedBeforeEntry {
                            reason: "integration_submit requires a non-empty 'summary'".into(),
                        };
                    };
                    let Some(owner) = i64::try_from(self.owner_user_id).ok()
                        .filter(|owner| *owner > 0 && self.storage_client.is_some())
                    else {
                        return ToolRun::RefusedBeforeEntry {
                            reason: "integration_submit requires an owned conversation".into(),
                        };
                    };
                    let env: HashMap<String, String> = std::env::vars().collect();
                    let outcome = if let Some(explicit_branch) = args
                        .get("branch")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        tofu_project::git_landing_engine::queue::LandingQueue::open(
                            &self.workspace,
                            env,
                        )
                        .and_then(|queue| {
                            let mut record =
                                queue.submit(explicit_branch, &self.conversation_id, owner)?;
                            // This path only enqueues: nothing here drives the
                            // queue, so the receipt names who would.
                            queue.annotate_submission(&mut record)?;
                            Ok(record)
                        })
                    } else {
                        tofu_project::git_landing_engine::queue::LandingQueue::checkpoint(
                            &self.workspace,
                            &self.conversation_id,
                            owner,
                            env,
                        )
                    };
                    match outcome {
                        Ok(mut receipt) => {
                            receipt["summary"] = json!(summary);
                            receipt["submitted"] = json!(true);
                            ToolRun::Finished {
                                output: receipt.to_string(),
                                is_error: false,
                            }
                        }
                        Err(error) => ToolRun::Finished {
                            output: error.to_string(),
                            is_error: true,
                        },
                    }
                }
                "list_dir" | "list_files" => {
                    use tofu_resource_fabric::{
                        workspace_directory::DirectoryListing,
                        workspace_file::{WorkspaceDirectoryRequest, WorkspaceReadRequest},
                    };
                    if self.should_search_all_roots(args) {
                        let roots = self.accessible_search_roots();
                        let (output, is_error) = search_multi_root::tool_list_dir_multi_root_with_cancel(&roots, args, cancel);
                        ToolRun::Finished { output, is_error }
                    } else {
                        let root = self.read_root_for_path(args.get("path").or_else(|| args.get("directory")).and_then(Value::as_str));
                        let (output, is_error) = search::tool_list_dir_with_cancel(&root, args, cancel, |uri, options| {
                            let request = WorkspaceDirectoryRequest { uri: uri.into(), directory: options };
                            let prefix = self.read_workspace(WorkspaceReadRequest::Directory(request), cancel)?;
                            DirectoryListing::decode(prefix, options).map_err(|error| error.to_string())
                        });
                        ToolRun::Finished { output, is_error }
                    }
                }
                "glob" | "find_files" => {
                    let (output, is_error) = if self.should_search_all_roots(args) {
                        let roots = self.accessible_search_roots();
                        search_multi_root::tool_glob_multi_root_with_cancel(&roots, args, cancel)
                    } else {
                        let root = self.read_root_for_path(args.get("path").and_then(Value::as_str));
                        search::tool_glob_with_cancel(&root, args, cancel)
                    };
                    ToolRun::Finished { output, is_error }
                }
                "grep_search" | "search_files" => {
                    let (output, is_error) = if self.should_search_all_roots(args) {
                        let roots = self.accessible_search_roots();
                        search_multi_root::tool_grep_search_multi_root_with_cancel(&roots, args, cancel)
                    } else {
                        let root = self.read_root_for_path(args.get("path").and_then(Value::as_str));
                        search::tool_grep_search_with_cancel(&root, args, cancel)
                    };
                    ToolRun::Finished { output, is_error }
                }
                "repo_map" => {
                    let root = self.read_root_for_path(args.get("path").and_then(Value::as_str));
                    let (output, is_error) = repo_map::tool_repo_map(&root, args);
                    ToolRun::Finished { output, is_error }
                }
                "code_symbols" => {
                    if lsp::is_mutating_code_symbols_args(args) {
                        if self.dag_read_only {
                            return ToolRun::RefusedBeforeEntry {
                                reason: "Read-only project worker cannot run mutating code_symbols refactoring".into(),
                            };
                        }
                        if self.plan_mode_soft_revoked.contains("edit_file") {
                            return ToolRun::RefusedBeforeEntry {
                                reason: "Plan Mode blocks mutating code_symbols refactoring; pass apply=false to preview".into(),
                            };
                        }
                        if let Some(refusal) =
                            self.read_only_write_refusal(args.get("path").and_then(Value::as_str))
                        {
                            return ToolRun::RefusedBeforeEntry { reason: refusal };
                        }
                    }
                    let root = self.read_root_for_path(args.get("path").and_then(Value::as_str));
                    let (mut output, is_error, touched) =
                        lsp::tool_code_symbols_with_edits(&root, &self.file_mutex, args);
                    if !is_error && !touched.is_empty() {
                        self.after_file_mutation(&mut output, &touched);
                    }
                    ToolRun::Finished { output, is_error }
                }
                "search_tools" => self.run_search_tools(args),
                "execute" | "execute_tools" | "execute_program" => {
                    self.run_execute_gateway_live(call, Some(args), 1, 0, "", None, cancel)
                }
                "run_command" if args.get("workspace").is_some() || args.get("workspace_candidates").is_some() || args.get("runtimes").is_some() || args["cwd"].as_str().is_some_and(|path| {
                    path.starts_with(tofu_resource_fabric::workspace::WORKSPACE_URI_PREFIX)
                }) => {
                    self.run_registered_workspace_command(&call.id, args, cancel)
                }
                "run_command" => {
                    let scratch_env = match self.scratch_environment() {
                        Ok(Some(env)) => Some(env),
                        Ok(None) => match self.tool_output_scratch_dir.as_ref() {
                            Some(dir) => {
                                if let Err(err) = std::fs::create_dir_all(dir) {
                                    return ToolRun::RefusedBeforeEntry {
                                        reason: format!(
                                            "failed to prepare scratch dir {}: {err}",
                                            dir.display()
                                        ),
                                    };
                                }
                                let s = dir.to_string_lossy().into_owned();
                                Some([("TMPDIR", s.clone()), ("TMP", s.clone()), ("TEMP", s)])
                            }
                            None => None,
                        },
                        Err(reason) => return ToolRun::RefusedBeforeEntry { reason },
                    };
                    if pty_session::is_pty_command_args(args) {
                        return pty_session::tool_run_pty_command(
                            &self.pty_sessions,
                            &self.workspace,
                            self.default_command_timeout,
                            scratch_env,
                            &self.extra_workspace_roots,
                            args,
                            cancel,
                        );
                    }
                    let background = if args["background"] == true {
                        match command_background::Delivery::admit(self, cancel) {
                            Ok(delivery) => Some(delivery),
                            Err(refusal) => return refusal,
                        }
                    } else {
                        None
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
                        args,
                        cancel,
                        background,
                        self.exposes_resource_reviews(),
                        &self.extra_workspace_roots,
                        self.data_root.as_deref(),
                    )
                }
                "kill" | "kill_background_command" => command_background::kill(self, args, cancel),
                "poll" | "check_background_command" => {
                    command_background::poll(self, &call.id, &call.name, args, cancel)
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
            ToolRoute::Web => {
                let run = match call.name.as_str() {
                    "web_fetch" | "fetch_url" => web::tool_web_fetch(
                        &self.web_config,
                        args,
                        cancel,
                        self.exposes_resource_reviews(),
                    ),
                    resource_download::NAME => self.download_file(args, cancel),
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
                            args,
                            cancel,
                        )
                    }
                    other => ToolRun::RefusedBeforeEntry {
                        reason: format!("unhandled web tool {other:?}"),
                    },
                };
                let sanitized = sanitize_external_tool_run(&call.name, run);
                match sanitized {
                    ToolRun::Finished {
                        output,
                        is_error: false,
                    } if matches!(call.name.as_str(), "web_search" | "web_fetch" | "fetch_url") => {
                        let annotate = self.surface_profile.emits_evidence_handles();
                        let requested_url = args.get("url").and_then(Value::as_str);
                        let (annotated, rows, ledger_snapshot) = {
                            let mut ledger = self
                                .evidence_ledger
                                .lock()
                                .unwrap_or_else(|p| p.into_inner());
                            let (out, rows) = if call.name == "web_search" {
                                ledger.ingest_web_search_text(&call.id, &output, annotate)
                            } else {
                                ledger.ingest_web_fetch_text(
                                    &call.id,
                                    requested_url,
                                    &output,
                                    annotate,
                                )
                            };
                            let snap = (annotate && !ledger.is_empty()).then(|| ledger.to_value());
                            (out, rows, snap)
                        };
                        if !rows.is_empty() || ledger_snapshot.is_some() {
                            self.record_tool_evidence_delta(
                                &call.id,
                                super::evidence_ledger::ToolEvidenceDelta {
                                    results: (!rows.is_empty()).then_some(rows),
                                    ledger_snapshot,
                                },
                            );
                        }
                        ToolRun::Finished {
                            output: annotated,
                            is_error: false,
                        }
                    }
                    other => other,
                }
            }
            ToolRoute::Storage => match call.name.as_str() {
                #[cfg(unix)]
                file_effect_inspection::NAME => match &self.managed_file_write {
                    Some(binding) => self.run_storage_tool(call, |context| {
                        file_effect_inspection::run(context, binding, args, cancel)
                    }),
                    None => ToolRun::RefusedBeforeEntry {
                        reason: "File publication inspection requires an owned managed conversation Turn".into(),
                    },
                },
                "produce_research" => match self.research_discovery_model.as_deref() {
                    Some(model) => self.run_storage_tool(call, |ctx| research_discovery::produce(ctx, model, args)),
                    None => ToolRun::RefusedBeforeEntry { reason: "Research discovery requires a resident owner-scoped Turn".into() },
                },
                "research_document" => match self.research_discovery_model.as_deref() {
                    Some(model) => self.run_storage_tool(call, |ctx| research_document::produce(ctx, model, args)),
                    None => ToolRun::RefusedBeforeEntry { reason: "research_document requires a resident owner-scoped Turn".into() },
                },
                "research_workspace" => match self.research_discovery_model.as_deref() {
                    Some(_) => self.run_storage_tool(call, |ctx| research_workspace::run(ctx, args)),
                    None => ToolRun::RefusedBeforeEntry { reason: "Research workspace requires a resident owner-scoped Turn".into() },
                },
                "resource_brief" => self.run_storage_tool(call, |ctx| {
                    let project = Some(self.workspace.to_string_lossy().into_owned());
                    resource_brief::execute(
                        ctx,
                        self.data_root.as_deref(),
                        project.as_deref(),
                        self.session_role,
                        args,
                    )
                }),
                "resource_execute" => match &self.colab_execution {
                    Some((config, host, workspace)) => self.run_storage_tool(call, |ctx| {
                        resource_tools::colab::execute(ctx, host, config, workspace, args, cancel)
                    }),
                    None => ToolRun::RefusedBeforeEntry { reason: "Colab execution is unavailable for this Turn.".into() },
                },
                "resource_query" if self.tool_schemas.contains_key("resource_query") => {
                    self.run_storage_tool(call, |ctx| resource_tools::query(ctx, args, &self.web_config, cancel))
                }
                "resource_storage" if self.tool_schemas.contains_key("resource_storage") => {
                    let config_dir = self.colab_execution.as_ref().map(|(cfg, _, _)| cfg.as_path());
                    let mcp_host = self.colab_execution.as_ref().map(|(_, host, _)| host.as_ref());
                    self.run_storage_tool(call, |ctx| {
                        resource_tools::storage::execute(
                            ctx,
                            args,
                            config_dir,
                            self.data_root.as_deref(),
                            self.tenant_id.as_deref(),
                            mcp_host,
                            cancel,
                        )
                    })
                }
                "resource_change" if self.tool_schemas.contains_key("resource_change") => {
                    self.run_storage_tool(call, |ctx| resource_tools::draft(ctx, args))
                }
                "search_memories" | "recall_memory" => self.run_storage_tool(call, |ctx| {
                    storage_tools::tool_search_memories_with_roots(
                        ctx,
                        self.data_root.as_deref(),
                        Some(self.workspace.as_path()),
                        args,
                        cancel,
                    )
                }),
                "knowledge_search" | "search_knowledge" => self.run_storage_tool(call, |ctx| {
                    storage_tools::tool_search_knowledge_with_roots(
                        ctx,
                        self.data_root.as_deref(),
                        args,
                        cancel,
                    )
                }),
                "knowledge_get" => self.run_storage_tool(call, |ctx| {
                    storage_tools::tool_knowledge_get(ctx, args, cancel)
                }),
                "knowledge_list" => self.run_storage_tool(call, |ctx| {
                    storage_tools::tool_knowledge_list(ctx, args, cancel)
                }),
                "orchestration_status" => self.run_storage_tool(call, |ctx| {
                    storage_tools::tool_orchestration_status(ctx, args, cancel)
                }),
                "orchestration_run" => self.run_storage_tool(call, |ctx| {
                    storage_tools::tool_orchestration_run(ctx, args, cancel)
                }),
                "update_search_settings" => self.run_storage_tool(call, |ctx| {
                    storage_tools::tool_update_search_settings(
                        ctx,
                        self.web_config.fetch_quality_settings.as_deref(),
                        args,
                        cancel,
                    )
                }),
                #[cfg(unix)]
                "read_working_facts" | "record_working_fact" => {
                    let Some(scope) = &self.working_files else {
                        return ToolRun::RefusedBeforeEntry {
                            reason: "Working facts require a live owned conversation attempt".into(),
                        };
                    };
                    self.run_storage_tool(call, |ctx| {
                        working_facts::execute(ctx, scope, &call.name, args, cancel)
                    })
                }
                "create_memory" | "save_memory" => self.run_storage_tool(call, |ctx| {
                    storage_tools::tool_create_memory_with_roots(
                        ctx,
                        self.data_root.as_deref(),
                        Some(self.workspace.as_path()),
                        args,
                        cancel,
                    )
                }),
                "update_memory" => self.run_storage_tool(call, |ctx| {
                    storage_tools::tool_update_memory(ctx, args, cancel)
                }),
                "delete_memory" => self.run_storage_tool(call, |ctx| {
                    storage_tools::tool_delete_memory(ctx, args, cancel)
                }),
                "merge_memories" => self.run_storage_tool(call, |ctx| {
                    storage_tools::tool_merge_memories(ctx, args, cancel)
                }),
                "project_memory" => {
                    let allow_write = !self.dag_read_only
                        && self.session_role != SessionRole::TaskWorkerL2
                        && self.session_role != SessionRole::Watchdog;
                    self.run_storage_tool(call, |ctx| {
                        storage_tools::tool_project_memory(
                            ctx,
                            Some(self.workspace.as_path()),
                            allow_write,
                            args,
                            cancel,
                        )
                    })
                }
                "schedule_create" => self.run_storage_tool(call, |ctx| {
                    storage_tools::tool_schedule_create(ctx, args, cancel)
                }),
                "schedule_list" => self.run_storage_tool(call, |ctx| {
                    storage_tools::tool_schedule_list(ctx, args, cancel)
                }),
                "schedule_manage" => self.run_storage_tool(call, |ctx| {
                    storage_tools::tool_schedule_manage(ctx, args, cancel)
                }),
                coordinator_board::NAME => {
                    let Some(binding) = self.coordinator_report.as_ref().filter(|binding| binding.accepts_board_updates) else {
                        // Name what was looked for and what was found, so the model can act.
                        let detail = match &self.coordinator_binding_refusal {
                            Some(reason) => reason.clone(),
                            None if self.coordinator_report.is_some() => {
                                "the storage authority does not report the owner-scoped Coordinator board capability".into()
                            }
                            None => "this Turn resolved no Coordinator attempt".into(),
                        };
                        return ToolRun::RefusedBeforeEntry {
                            reason: format!(
                                "Task progress requires the current bound Coordinator Attempt: {detail}"
                            ),
                        };
                    };
                    self.run_storage_tool(call, |ctx| {
                        coordinator_board::execute(
                            ctx, binding, self.data_root.as_deref(), &self.coordinator_board_observed, &self.checklist, args, cancel,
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
                        coordinator_report::execute(ctx, binding, self.response_publication.as_ref(), args, cancel)
                    })
                }
                #[cfg(target_os="linux")]
                computer_use::NAME => self.run_storage_tool(call, |ctx| self.desktop_step(ctx,args,cancel)),
                device_wait::NAME => {
                    let Some(binding) = &self.device_wait else {
                        return ToolRun::RefusedBeforeEntry {
                            reason:"await_device requires the current owned conversation and its saved desktop capability".into(),
                        };
                    };
                    self.run_storage_tool(call, |ctx| device_wait::execute(ctx, binding, args, cancel))
                }
                "timer_manage" => {
                    if !self.tool_schemas.contains_key("timer_manage") {
                        return ToolRun::RefusedBeforeEntry {
                            reason: "Timer management is unavailable for this Turn.".into(),
                        };
                    }
                    self.run_storage_tool(call, |ctx| storage_tools::tool_timer_manage(ctx, args, cancel))
                }
                tofu_contracts::timer_management::CREATE_NAME => {
                    let Some(binding) = &self.timer_creation else {
                        return ToolRun::RefusedBeforeEntry {
                            reason: "Timer creation is unavailable for this Turn.".into(),
                        };
                    };
                    self.run_storage_tool(call, |ctx| timer_create::execute(ctx, binding, args, cancel))
                }
                "spawn_agents" | "spawn_subagent" => self.run_storage_tool(call, |ctx| {
                    if let Err(refused) = ctx.verify_owner() {
                        return refused;
                    }
                    match &self.native_swarm {
                        Some(launch) => launch.spawn(call, args, cancel),
                        None => ToolRun::RefusedBeforeEntry {
                            reason: "Native Swarm requires an admitted model route for this Turn".into(),
                        },
                    }
                }),
                swarm_archive::NAME if args.get("swarm_run_id").is_some() => self.run_storage_tool(
                    call,
                    |ctx| swarm_archive::run_with_live(ctx, self.live_swarm_sessions(), args, cancel),
                ),
                "get_agent_result" | "list_agents" | "subagent_status" => {
                    self.run_storage_tool(call, |ctx| {
                        storage_tools::tool_get_agent_result_with_live(
                            ctx,
                            self.live_swarm_sessions(),
                            args,
                            cancel,
                        )
                    })
                }
                "manage_agents" => self.run_storage_tool(call, |ctx| {
                    storage_tools::tool_manage_agents_with_runtime(
                        ctx,
                        self.live_swarm_sessions(),
                        self.data_root.as_deref(),
                        args,
                        cancel,
                    )
                }),
                "terminate_subagent" => {
                    let mut normalized = args.clone();
                    if let Some(obj) = normalized.as_object_mut() {
                        obj.entry("action".to_owned())
                            .or_insert_with(|| Value::String("terminate".into()));
                    }
                    self.run_storage_tool(call, |ctx| {
                        storage_tools::tool_manage_agents_with_runtime(
                            ctx,
                            self.live_swarm_sessions(),
                            self.data_root.as_deref(),
                            &normalized,
                            cancel,
                        )
                    })
                }
                response_documents::NAME => {
                    let Some(root) = &self.response_publication else {
                        return ToolRun::RefusedBeforeEntry {
                            reason: "No verified workspace for response file publication".into(),
                        };
                    };
                    self.run_storage_tool(call, |ctx| response_documents::publish(root, ctx, args, cancel))
                }
                response_documents::ASSET_NAME => {
                    let Some(root) = &self.response_publication else {
                        return ToolRun::RefusedBeforeEntry {
                            reason: "No verified workspace for response asset publication".into(),
                        };
                    };
                    let mut published_draft = None;
                    let run = self.run_storage_tool(call, |ctx| {
                        let (run, draft) =
                            response_documents::publish_asset(root, ctx, args, cancel);
                        published_draft = draft;
                        run
                    });
                    match (run, published_draft) {
                        (ToolRun::Finished { mut output, is_error: false }, Some(draft)) => {
                            let (media_id, ledger_snapshot) = {
                                let mut ledger = self
                                    .evidence_ledger
                                    .lock()
                                    .unwrap_or_else(|p| p.into_inner());
                                let mid = ledger.upsert_media(&call.id, draft);
                                let snap = (!ledger.is_empty()).then(|| ledger.to_value());
                                (mid, snap)
                            };
                            if let (Some(mid), Ok(mut parsed)) =
                                (media_id, serde_json::from_str::<Value>(&output))
                            {
                                if let Some(obj) = parsed.as_object_mut() {
                                    obj.insert("mediaId".into(), json!(mid));
                                    output = parsed.to_string();
                                }
                            }
                            if let Some(snap) = ledger_snapshot {
                                self.record_tool_evidence_delta(
                                    &call.id,
                                    super::evidence_ledger::ToolEvidenceDelta {
                                        results: None,
                                        ledger_snapshot: Some(snap),
                                    },
                                );
                            }
                            ToolRun::Finished {
                                output,
                                is_error: false,
                            }
                        }
                        (other, _) => other,
                    }
                }
                response_documents::RICH_RESPONSE_NAME => {
                    let Some(root) = &self.response_publication else {
                        return ToolRun::RefusedBeforeEntry {
                            reason: "Rich response publication requires an owned interactive conversation Turn".into(),
                        };
                    };
                    let mut frontend_row = None;
                    let run = self.run_storage_tool(call, |ctx| {
                        let (run, row) =
                            response_documents::publish_rich_response(root, ctx, args, cancel);
                        frontend_row = row;
                        run
                    });
                    if let Some(row) = frontend_row {
                        self.record_tool_evidence_delta(
                            &call.id,
                            super::evidence_ledger::ToolEvidenceDelta {
                                results: Some(vec![row]),
                                ledger_snapshot: None,
                            },
                        );
                    }
                    run
                }
                "store_artifact" => self.run_storage_tool(call, |ctx| {
                    storage_tools::tool_store_artifact(ctx, args, cancel)
                }),
                "read_artifact" => self.run_storage_tool(call, |ctx| {
                    storage_tools::tool_read_artifact(ctx, args, cancel)
                }),
                "list_artifacts" => self.run_storage_tool(call, |ctx| {
                    storage_tools::tool_list_artifacts(ctx, args, cancel)
                }),
                "recall_span" => self.run_storage_tool(call, |ctx| {
                    storage_tools::tool_recall_span(ctx, args, cancel)
                }),
                "rule_board" => {
                    let mirror = self.session_role.is_coordination_role()
                        && self.session_role != SessionRole::Watchdog;
                    self.run_storage_tool(call, |ctx| {
                        storage_tools::tool_rule_board_with_workspace(
                            ctx,
                            Some(self.workspace.as_path()),
                            mirror,
                            args,
                            cancel,
                        )
                    })
                }
                // ── Coordinator, Global Router, Mailbox, Channel, Watchdog ───
                "delegate_project_work"
                | "get_project_workers"
                | "get_project_assignment"
                | "dispatch_project_assignment"
                | "cancel_project_work"
                | "review_project_work"
                | "finish_project_request"
                | "request_user_decision"
                | "list_project_leads"
                | "repair_project"
                | "restart_server"
                | "list_conversations"
                | "get_conversation"
                | "get_conversation_status"
                | "create_conversation"
                | "control_conversation"
                | "conversations_snapshot"
                | "conversation_tail"
                | "conversation_create"
                | "conversation_intervene"
                | "conversation_watch"
                | "send_project_message"
                | "get_project_messages"
                | "consider_project_message"
                | "get_router_projects"
                | "get_coordinator_task_boards"
                | "router_inspect"
                | "router_project"
                | "route_to_project"
                | "router_route"
                | "router_portfolio"
                | "router_instruction_create"
                | "router_instruction_list"
                | "router_instruction_cancel"
                | "owner_settings"
                | "channels_list"
                | "channel_threads"
                | "channel_read"
                | "channel_send"
                | "channels_send"
                | "channel_configure_thread"
                | "channel_subscribe"
                | "channel_unsubscribe"
                | "channel_outbox"
                | "channel_outbox_approve"
                | "watchdog_snapshot"
                | "watchdog_resolve_signals"
                | "watchdog_schedule_recheck"
                | "watchdog_message"
                | "watchdog_notify_router"
                | "watchdog_configure_review"
                | "resume_stalled_continuation"
                | "emit_scoped_directive"
                | "router_directive_emit"
                | "revoke_scoped_directive"
                | "router_directive_revoke"
                | "evaluate_decision_proposal"
                | "router_decision_evaluate"
                | "resolve_decision_proposal"
                | "router_decision_resolve"
                | "rework_decision_memo"
                | "router_memo_rework"
                | "admit_dag"
                | "pd_dag_compile_and_pump"
                | "verify_dag_node"
                | "pd_dag_on_verified"
                | "topology_board"
                | "pd_dag_board_snapshot"
                | "pd_dag_park_redline"
                | "pd_dag_resolve_redline"
                | "pd_dag_cancel_directive"
                | "pd_dag_watchdog_sweep" => {
                    // When invoked without a storage client (e.g., stateless in-process unit harnesses),
                    // allow explicit-payload Autonomy/DAG tools to run directly against `DomainCliPool`.
                    // Whenever `storage_client` is present (all real runtimes), ALWAYS execute via
                    // storage-backed CAS handlers in `autonomy_dag_tools`.
                    if self.storage_client.is_none() {
                        if let Some(ref pool) = self.domain_cli {
                            if let Some((domain, op)) = match call.name.as_str() {
                                "emit_scoped_directive" | "router_directive_emit" => {
                                    Some((DomainKind::ChannelsRouter, "router.directive.emit"))
                                }
                                "revoke_scoped_directive" | "router_directive_revoke" => {
                                    Some((DomainKind::ChannelsRouter, "router.directive.revoke"))
                                }
                                "evaluate_decision_proposal" | "router_decision_evaluate" => {
                                    Some((DomainKind::ChannelsRouter, "router.decision.evaluate"))
                                }
                                "resolve_decision_proposal" | "router_decision_resolve" => {
                                    Some((DomainKind::ChannelsRouter, "router.decision.resolve"))
                                }
                                "rework_decision_memo" | "router_memo_rework" => {
                                    Some((DomainKind::ChannelsRouter, "router.memo.rework"))
                                }
                                "admit_dag" | "pd_dag_compile_and_pump" => {
                                    Some((DomainKind::Project, "pd_dag_compile_and_pump"))
                                }
                                "verify_dag_node" | "pd_dag_on_verified" => {
                                    Some((DomainKind::Project, "pd_dag_on_verified"))
                                }
                                "topology_board" | "pd_dag_board_snapshot" => {
                                    Some((DomainKind::Project, "pd_dag_board_snapshot"))
                                }
                                "pd_dag_park_redline" => {
                                    Some((DomainKind::Project, "pd_dag_park_redline"))
                                }
                                "pd_dag_resolve_redline" => {
                                    Some((DomainKind::Project, "pd_dag_resolve_redline"))
                                }
                                "pd_dag_cancel_directive" => {
                                    Some((DomainKind::Project, "pd_dag_cancel_directive"))
                                }
                                "pd_dag_watchdog_sweep" => {
                                    Some((DomainKind::Project, "pd_dag_watchdog_sweep"))
                                }
                                _ => None,
                            } {
                                return pool.run_tool(domain, op, args, cancel);
                            }
                        }
                    }
                    self.run_storage_tool(call, |ctx| {
                    let cc = coordination_runtime::CoordinationContext {
                        storage: ctx,
                        workspace: &self.workspace,
                        data_root: self.data_root.as_deref(),
                        role: self.session_role,
                        registry: self.registry.as_deref(),
                        human_gates: self.human_gates.as_deref(),
                        bound_project_path: self
                            .coordinator_report
                            .as_ref()
                            .map(|b| b.scope.project_path.as_str()),
                        channel_outbox_wake: self.channel_outbox_wake.as_ref(),
                    };
                    match call.name.as_str() {
                        "delegate_project_work" => coordination_runtime::tool_delegate_project_work(&cc, args, cancel),
                        "get_project_workers" => coordination_runtime::tool_get_project_workers(&cc, args),
                        "get_project_assignment" => coordination_runtime::tool_get_project_assignment(&cc, args),
                        "dispatch_project_assignment" => coordination_runtime::tool_dispatch_project_assignment(&cc, args),
                        "cancel_project_work" => coordination_runtime::tool_cancel_project_work(&cc, args),
                        "review_project_work" => coordination_runtime::tool_review_project_work(&cc, args),
                        "finish_project_request" => coordination_runtime::tool_finish_project_request(&cc, args),
                        "request_user_decision" => coordination_runtime::tool_request_user_decision(&cc, args),
                        "list_project_leads" => coordination_runtime::tool_list_project_leads(&cc),
                        "repair_project" => coordination_runtime::tool_repair_project(&cc, args),
                        "restart_server" => coordination_runtime::tool_restart_server(&cc, args),
                        "list_conversations" => coordination_runtime::tool_list_conversations(&cc, args),
                        "get_conversation" => coordination_runtime::tool_get_conversation(&cc, args),
                        "get_conversation_status" => coordination_runtime::tool_get_conversation_status(&cc, args),
                        "create_conversation" => coordination_runtime::tool_create_conversation(&cc, args),
                        "control_conversation" => coordination_runtime::tool_control_conversation(&cc, args),
                        "conversations_snapshot" => conversation_supervision::tool_conversations_snapshot(&cc, args),
                        "conversation_tail" => conversation_supervision::tool_conversation_tail(&cc, args),
                        "conversation_create" => conversation_supervision::tool_conversation_create(&cc, args),
                        "conversation_intervene" => conversation_supervision::tool_conversation_intervene(&cc, args),
                        "conversation_watch" => conversation_supervision::tool_conversation_watch(&cc, args),
                        "send_project_message" => coordination_runtime::tool_send_project_message(&cc, args),
                        "get_project_messages" => coordination_runtime::tool_get_project_messages(&cc, args),
                        "consider_project_message" => coordination_runtime::tool_consider_project_message(&cc, args),
                        "get_router_projects" | "router_inspect" => router_channel_watchdog::tool_get_router_projects(&cc, args),
                        "get_coordinator_task_boards" => router_channel_watchdog::tool_get_coordinator_task_boards(&cc, args),
                        "router_project" => router_channel_watchdog::tool_router_project(&cc, args),
                        "route_to_project" | "router_route" => router_channel_watchdog::tool_route_to_project(&cc, args),
                        "router_portfolio" => router_channel_watchdog::tool_router_portfolio(&cc, args),
                        "router_instruction_create" => router_channel_watchdog::tool_router_instruction_create(&cc, args),
                        "router_instruction_list" => router_channel_watchdog::tool_router_instruction_list(&cc, args),
                        "router_instruction_cancel" => router_channel_watchdog::tool_router_instruction_cancel(&cc, args),
                        "owner_settings" => router_channel_watchdog::tool_owner_settings(&cc, args),
                        "channels_list" | "channel_threads" => router_channel_watchdog::tool_channel_threads(&cc, args),
                        "channel_read" => router_channel_watchdog::tool_channel_read(&cc, args),
                        "channel_send" | "channels_send" => router_channel_watchdog::tool_channel_send(&cc, args),
                        "channel_configure_thread" => router_channel_watchdog::tool_channel_configure_thread(&cc, args),
                        "channel_subscribe" => router_channel_watchdog::tool_channel_subscription(&cc, args, true),
                        "channel_unsubscribe" => router_channel_watchdog::tool_channel_subscription(&cc, args, false),
                        "channel_outbox" => router_channel_watchdog::tool_channel_outbox(&cc, args),
                        "channel_outbox_approve" => router_channel_watchdog::tool_channel_outbox_approve(&cc, args),
                        "watchdog_snapshot" => router_channel_watchdog::tool_watchdog_snapshot(&cc),
                        "watchdog_resolve_signals" => router_channel_watchdog::tool_watchdog_resolve_signals(&cc, args),
                        "watchdog_schedule_recheck" => router_channel_watchdog::tool_watchdog_schedule_recheck(&cc, args),
                        "watchdog_message" => router_channel_watchdog::tool_watchdog_message(&cc, args),
                        "watchdog_notify_router" => router_channel_watchdog::tool_watchdog_notify_router(&cc, args),
                        "watchdog_configure_review" => router_channel_watchdog::tool_watchdog_configure_review(&cc, args),
                        "resume_stalled_continuation" => router_channel_watchdog::tool_resume_stalled_continuation(&cc, args),
                        "emit_scoped_directive" | "router_directive_emit" => {
                            autonomy_dag_tools::tool_emit_scoped_directive(&cc, args)
                        }
                        "revoke_scoped_directive" | "router_directive_revoke" => {
                            autonomy_dag_tools::tool_revoke_scoped_directive(&cc, args)
                        }
                        "evaluate_decision_proposal" | "router_decision_evaluate" => {
                            autonomy_dag_tools::tool_evaluate_decision_proposal(&cc, args)
                        }
                        "resolve_decision_proposal" | "router_decision_resolve" => {
                            autonomy_dag_tools::tool_resolve_decision_proposal(&cc, args)
                        }
                        "rework_decision_memo" | "router_memo_rework" => {
                            autonomy_dag_tools::tool_rework_decision_memo(&cc, args)
                        }
                        "admit_dag" | "pd_dag_compile_and_pump" => {
                            autonomy_dag_tools::tool_admit_dag(&cc, args)
                        }
                        "verify_dag_node" | "pd_dag_on_verified" => {
                            autonomy_dag_tools::tool_verify_dag_node(&cc, args)
                        }
                        "topology_board" | "pd_dag_board_snapshot" => {
                            autonomy_dag_tools::tool_topology_board(&cc, args)
                        }
                        "pd_dag_park_redline"
                        | "pd_dag_resolve_redline"
                        | "pd_dag_cancel_directive"
                        | "pd_dag_watchdog_sweep" => {
                            autonomy_dag_tools::tool_pd_dag_mutation(&cc, call.name.as_str(), args)
                        }
                        other => ToolRun::RefusedBeforeEntry {
                            reason: format!("unhandled coordination tool {other:?}"),
                        },
                    }
                })
                }
                other => ToolRun::RefusedBeforeEntry {
                    reason: format!("unhandled storage tool {other:?}"),
                },
            },
            ToolRoute::Mcp => {
                let (run, staged_images) = mcp::tool_mcp_call_with_images(
                    self.mcp_client.as_ref(),
                    self.owner_user_id,
                    &call.name,
                    args,
                    cancel,
                );
                for (caption, img) in staged_images {
                    self.stage_tool_image(caption, img);
                }
                sanitize_external_tool_run(&call.name, run)
            }
            ToolRoute::Browser => match call.name.as_str() {
                "browser_preview_page" => {
                    let run = browser::run_browser_preview_page(
                        &self.workspace,
                        &self.web_config,
                        args,
                        cancel,
                        |caption, img| self.stage_tool_image(caption, img),
                    );
                    sanitize_external_tool_run(&call.name, run)
                }
                "browser_site" => {
                    let run = browser::run_browser_site(
                        self.owner_user_id,
                        self.browser.as_ref(),
                        self.storage_client.as_ref(),
                        args,
                        cancel,
                    );
                    sanitize_external_tool_run(&call.name, run)
                }
                "browser_download_url_to_server" => {
                    let run = browser::run_browser_download_url_to_server(
                        &self.workspace,
                        self.owner_user_id,
                        &self.web_config,
                        self.browser.as_ref(),
                        args,
                        cancel,
                    );
                    sanitize_external_tool_run(&call.name, run)
                }
                "browser_upload" => {
                    let run = browser::run_browser_upload(
                        &self.workspace,
                        self.owner_user_id,
                        self.browser.as_ref(),
                        args,
                        cancel,
                    );
                    sanitize_external_tool_run(&call.name, run)
                }
                _ => match &self.browser {
                    Some(browser) => {
                        let run = browser.run_with_image_sink(
                            self.owner_user_id,
                            &call.name,
                            args,
                            cancel,
                            |caption, img| self.stage_tool_image(caption, img),
                        );
                        sanitize_external_tool_run(&call.name, run)
                    }
                    None => ToolRun::RefusedBeforeEntry {
                        reason: "Browser tools are unavailable for this Turn.".into(),
                    },
                },
            },
            ToolRoute::Interactive => self.run_interactive(call, args, cancel),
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
                let effective_ws = match domain {
                    DomainKind::MediaStudio | DomainKind::Research => self.deliverable_workspace(),
                    _ => self.workspace.clone(),
                };
                if matches!(
                    domain,
                    DomainKind::MediaStudio
                        | DomainKind::Research
                        | DomainKind::Paper
                        | DomainKind::KnowledgeStudio
                ) {
                    let skip_path_confinement = resolved_op == "paper_scaffold";
                    for path_key in [
                        "out_path",
                        "path",
                        "pptx_path",
                        "source_path",
                        "output_path",
                        "cutlist_path",
                        "out_mp4",
                        "narration_path",
                        "bgm_path",
                        "subtitle_path",
                        "job_dir",
                        "cite_file",
                        "tex_file",
                        "archive_path",
                        "skill_root",
                        "dest_dir",
                        "target_dir",
                        "skills_dir",
                    ] {
                        if skip_path_confinement && path_key == "path" {
                            continue;
                        }
                        if let Some(raw) = payload
                            .get(path_key)
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                            .filter(|s| !s.trim().is_empty())
                        {
                            match fs_ops::resolve_confined_path(&effective_ws, &raw) {
                                Ok(resolved) => {
                                    if path_key == "out_path" || path_key == "output_path" {
                                        if let Some(parent) = resolved.parent() {
                                            let _ = std::fs::create_dir_all(parent);
                                        }
                                    }
                                    payload.insert(
                                        path_key.to_owned(),
                                        json!(resolved.to_string_lossy()),
                                    );
                                }
                                Err(err) => {
                                    return ToolRun::Finished {
                                        output: format!("path confinement error for {path_key}: {err}"),
                                        is_error: true,
                                    };
                                }
                            }
                        }
                    }
                }
                payload
                    .entry("workspace".to_owned())
                    .or_insert_with(|| json!(effective_ws.to_string_lossy()));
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
                if domain == DomainKind::MediaStudio
                    && resolved_op == "slides_qa"
                    && args.get("visual_audit").and_then(Value::as_bool) == Some(true)
                {
                    let deliverable_ws = self.deliverable_workspace();
                    let tenant = self.tenant_id.as_deref().unwrap_or("");
                    let panel_ctx = self.make_panel_ctx(&deliverable_ws, tenant, cancel);
                    return match slides_workshop::run_slides_visual_audit(&panel_ctx, args) {
                        Ok((output, staged)) => {
                            if let Some((caption, img)) = staged {
                                self.stage_tool_image(caption, img);
                            }
                            ToolRun::Finished { output, is_error: false }
                        }
                        Err(output) => ToolRun::Finished { output, is_error: true },
                    };
                }
                let run = pool.run_tool(domain, resolved_op, &Value::Object(payload), cancel);
                if domain == DomainKind::KnowledgeStudio && resolved_op == "knowledge_upsert" {
                    if let ToolRun::Finished {
                        output,
                        is_error: false,
                    } = run
                    {
                        if self.storage_client.is_some() {
                            if let Ok(mut prepared) = serde_json::from_str::<Value>(&output) {
                                let scope = args
                                    .get("scope")
                                    .and_then(Value::as_str)
                                    .unwrap_or("library");
                                let mut persisted = false;
                                let mut storage_receipt = Value::Null;
                                let mut persist_error = None;
                                let _ = self.run_storage_tool(call, |ctx| {
                                    if let Err(refused) = ctx.verify_owner() {
                                        persist_error = Some(format!("{refused:?}"));
                                        return refused;
                                    }
                                    match storage_tools::persist_knowledge_document_upsert(
                                        ctx, &prepared, scope,
                                    ) {
                                        Ok(receipt) => {
                                            persisted = true;
                                            storage_receipt = receipt;
                                            ToolRun::Finished {
                                                output: "ok".into(),
                                                is_error: false,
                                            }
                                        }
                                        Err(err) => {
                                            persist_error = Some(err.to_string());
                                            ToolRun::Finished {
                                                output: err.to_string(),
                                                is_error: true,
                                            }
                                        }
                                    }
                                });
                                if let Some(obj) = prepared.as_object_mut() {
                                    obj.insert("persisted".into(), json!(persisted));
                                    obj.insert("storage_receipt".into(), storage_receipt);
                                    if let Some(err) = persist_error {
                                        obj.insert("persist_error".into(), json!(err));
                                    }
                                }
                                return ToolRun::Finished {
                                    output: prepared.to_string(),
                                    is_error: false,
                                };
                            }
                        }
                        return ToolRun::Finished {
                            output,
                            is_error: false,
                        };
                    }
                    return run;
                }
                if domain == DomainKind::MediaStudio {
                    if let ToolRun::Finished {
                        output,
                        is_error: false,
                    } = run
                    {
                        if let Ok(mut parsed) = serde_json::from_str::<Value>(&output) {
                            if let Some((caption, img)) = slides_workshop::attach_slide_sheet_for_receipt(
                                &self.workspace,
                                resolved_op,
                                args,
                                &mut parsed,
                            ) {
                                self.stage_tool_image(caption, img);
                            }
                            let slimmed = media_studio_tools::slim_tool_receipt(parsed);
                            return ToolRun::Finished {
                                output: slimmed.to_string(),
                                is_error: false,
                            };
                        }
                        return ToolRun::Finished {
                            output,
                            is_error: false,
                        };
                    }
                    return run;
                }
                run
            }
            ToolRoute::Retired { reason } => ToolRun::RefusedBeforeEntry {
                reason: format!("tool {:?} is unavailable: {reason}", call.name),
            },
        }
    }

    fn effective_search_catalog(&self) -> std::borrow::Cow<'_, [Value]> {
        if !self.executable_catalog.is_empty() {
            return std::borrow::Cow::Borrowed(&self.executable_catalog);
        }
        let mut catalog: Vec<Value> = surface::all_tool_specifications().into_values().collect();
        if let Some(mcp) = &self.mcp_client {
            catalog.extend(mcp.openai_tool_defs(self.owner_user_id));
        }
        let deny_human = tool_role_policy::human_gate_refusal(self.session_role).is_some();
        let is_unspecified = self.session_role == SessionRole::Unspecified;
        let is_coord = self.session_role.is_coordination_role();
        let is_ro_worker = self.session_role == SessionRole::TaskWorkerL2 && self.dag_read_only;
        catalog.retain(|spec| {
            let name = spec["function"]["name"].as_str().unwrap_or("");
            if name.is_empty()
                || self.disabled_tools.contains(name)
                || self.plan_mode_soft_revoked.contains(name)
                || crate::tools_catalog::tool_lifecycle::matching_disabled_rule(
                    name,
                    "",
                    &self.disabled_rules,
                )
                .is_some()
            {
                return false;
            }
            if deny_human && tool_role_policy::HUMAN_GATE_TOOLS.contains(&name) {
                return false;
            }
            if is_coord && surface::is_direct_execution_tool(name) {
                return false;
            }
            if is_ro_worker && !tool_role_policy::dag_worker_tool(name, false) {
                return false;
            }
            // Never leak Coordinator/Router/Watchdog/Delegated-Worker-only tools
            // into ordinary `SessionRole::Unspecified` search results.
            if is_unspecified
                && (name.starts_with("watchdog_")
                    || name.starts_with("pd_dag_")
                    || name.starts_with("router_")
                    || matches!(
                        name,
                        "report_to_user"
                            | "update_task_progress"
                            | "delegate_project_work"
                            | "get_project_workers"
                            | "get_project_assignment"
                            | "dispatch_project_assignment"
                            | "cancel_project_work"
                            | "review_project_work"
                            | "finish_project_request"
                            | "admit_dag"
                            | "topology_board"
                            | "verify_dag_node"
                            | "evaluate_decision_proposal"
                            | "resolve_decision_proposal"
                            | "emit_scoped_directive"
                            | "revoke_scoped_directive"
                            | "rework_decision_memo"
                            | "get_router_projects"
                            | "get_coordinator_task_boards"
                            | "route_to_project"
                            | "list_project_leads"
                            | "repair_project"
                            | "send_project_message"
                            | "get_project_messages"
                            | "consider_project_message"
                            | "integration_checkpoint"
                            | "integration_submit"
                    ))
            {
                return false;
            }
            true
        });
        std::borrow::Cow::Owned(catalog)
    }

    pub(super) fn search_tools_value_with_catalog(&self, args: &Value, catalog: &[Value]) -> Value {
        self.search_tools_value_inner(args, catalog, true)
    }

    fn search_tools_value_inner(
        &self,
        args: &Value,
        catalog: &[Value],
        record_disclosed: bool,
    ) -> Value {
        use crate::tools_catalog::{gateway_schema, gateway_search, tool_lifecycle};

        let owned_describe: String;
        let (query, namespace, limit, cursor, detail, include_schema, describe) =
            if let Some(shorthand) = args.as_str() {
                (shorthand, "", None, "", "", false, "")
            } else if let Some(arr) = args.as_array() {
                owned_describe = arr
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join(",");
                ("", "", None, "", "", false, owned_describe.as_str())
            } else {
                let raw_desc = args.get("describe").and_then(Value::as_str).unwrap_or("");
                let names_joined = args
                    .get("names")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .collect::<Vec<_>>()
                            .join(",")
                    })
                    .unwrap_or_default();
                let desc_slice = if !raw_desc.trim().is_empty() {
                    raw_desc
                } else {
                    owned_describe = names_joined;
                    owned_describe.as_str()
                };
                (
                    args.get("query").and_then(Value::as_str).unwrap_or(""),
                    args.get("namespace").and_then(Value::as_str).unwrap_or(""),
                    args.get("limit").and_then(Value::as_i64),
                    args.get("cursor").and_then(Value::as_str).unwrap_or(""),
                    args.get("detail").and_then(Value::as_str).unwrap_or(""),
                    args.get("include_schema")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    desc_slice,
                )
            };

        let mut namespace_by_name = Map::new();
        for spec in catalog {
            if let Some(name) = spec["function"]["name"].as_str() {
                namespace_by_name.insert(
                    name.to_owned(),
                    Value::String(surface::tool_namespace_for_name(name)),
                );
            }
        }
        let empty_map = Map::new();

        // Hold `disclosed_tools` across the fast in-memory BM25 search + insert so
        // concurrent parallel `search_tools` calls in the same turn never emit
        // duplicate signatures for overlapping hits. In-script `catalog.search(...)`
        // uses an empty disclosed set because only the script's explicit `return`
        // enters the LLM conversation history.
        let mut disclosed_cinema = false;
        let mut disclosed_slides = false;
        let mut disclosed_paper = false;
        let mut res = {
            let mut disclosed = record_disclosed.then(|| {
                self.disclosed_tools
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
            });
            let empty_disclosed = std::collections::HashSet::new();
            let request = gateway_search::SearchRequest {
                catalog,
                query,
                namespace,
                limit,
                cursor,
                detail,
                include_schema,
                describe,
                namespace_by_name: &namespace_by_name,
                search_text_by_name: &empty_map,
                contract_documents_by_name: &empty_map,
                visible_names: &self.wire_visible_names,
                disclosed_names: disclosed.as_deref().unwrap_or(&empty_disclosed),
                execution_gateway: gateway_schema::EXECUTE_NAME,
                pre_resolved_alias: None,
            };
            let res = self.discovery_receipts.search(&request);
            if let Some(items) = res.get("items").and_then(Value::as_array) {
                for item in items {
                    if let Some(name) = item.get("name").and_then(Value::as_str) {
                        if let Some(names) = disclosed.as_deref_mut() {
                            names.insert(name.to_owned());
                        }
                        match surface::tool_namespace_for_name(name).as_str() {
                            "cinema" => disclosed_cinema = true,
                            "slides" => disclosed_slides = true,
                            "paper" => disclosed_paper = true,
                            _ => {}
                        }
                    }
                }
            }
            res
        };

        // Surface explicit availability note if user disabled the queried tool.
        if !self.disabled_rules.is_empty() {
            let ns_hashmap: HashMap<String, String> = namespace_by_name
                .iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())))
                .collect();
            let avail_query = if !describe.trim().is_empty() {
                describe
            } else {
                query
            };
            let avail = tool_lifecycle::disabled_tool_search_availability(
                avail_query,
                namespace,
                &self.disabled_rules,
                &self.disabled_rules,
                &ns_hashmap,
            );
            if !avail.is_empty() {
                if let Some(obj) = res.as_object_mut() {
                    obj.insert("capability_availability".into(), Value::Array(avail));
                }
            }
        }

        let program_inventory = record_disclosed
            && self.ptc_enabled
            && res["detail_level"] == "inventory"
            && res["prefix"]
                .as_str()
                .is_some_and(|p| p.starts_with("mcp__"));
        if program_inventory || disclosed_cinema || disclosed_slides || disclosed_paper {
            let mut guides = Vec::new();
            if program_inventory {
                guides.push(gateway_schema::MCP_PROGRAM_GUIDE);
            }
            if disclosed_paper {
                guides.push(surface::PAPER_WORKFLOW_GUIDE);
            }
            if disclosed_cinema {
                guides.push(surface::CINEMA_WORKFLOW_GUIDE);
            }
            if disclosed_slides {
                guides.push(surface::SLIDES_WORKFLOW_GUIDE);
            }
            if let Some(obj) = res.as_object_mut() {
                obj.insert("workflow_guide".into(), Value::String(guides.join("\n\n")));
            }
        }
        res
    }

    fn search_tools_value(&self, args: &Value) -> Value {
        let catalog = self.effective_search_catalog();
        self.search_tools_value_inner(args, &catalog, true)
    }

    fn search_tools_value_ptc(&self, args: &Value) -> Value {
        let catalog = self.effective_search_catalog();
        self.search_tools_value_inner(args, &catalog, false)
    }

    /// Resolve an unambiguous short MCP tail name (e.g. `gmail_find_email`) or
    /// server-qualified name (`automationbench.gmail_find_email`) to its canonical
    /// `mcp__<server>__<tool>` executable catalog name. Fail-closed on ambiguity.
    fn resolve_gateway_child_tool_name(&self, raw_name: &str) -> String {
        let trimmed = raw_name.trim();
        if trimmed.is_empty()
            || self.tool_schemas.contains_key(trimmed)
            || self.client_tools.contains_key(trimmed)
            || trimmed.starts_with("mcp__")
            || route_for_tool(trimmed).is_some()
        {
            return trimmed.to_owned();
        }
        let catalog = self.effective_search_catalog();
        let mut namespace_by_name = Map::new();
        for spec in catalog.iter() {
            if let Some(name) = spec["function"]["name"].as_str() {
                let ns = crate::tools_catalog::gateway_search::mcp_server_name(name);
                let val = if ns.is_empty() {
                    surface::tool_namespace_for_name(name)
                } else {
                    ns.to_lowercase()
                };
                namespace_by_name.insert(name.to_owned(), Value::String(val));
            }
        }
        let (resolved, _, _) = crate::tools_catalog::gateway_search::resolve_catalog_name_detail(
            trimmed,
            &catalog,
            &namespace_by_name,
            None,
            None,
            &[],
        );
        resolved.unwrap_or_else(|| trimmed.to_owned())
    }

    fn run_search_tools(&self, args: &Value) -> ToolRun {
        let res = self.search_tools_value(args);
        let is_error = res.get("status").and_then(Value::as_str) == Some("error");
        ToolRun::Finished {
            output: res.to_string(),
            is_error,
        }
    }

    fn emit_live(
        publish: Option<&super::ports::ToolEventPublisher>,
        kind: &'static str,
        fields: Value,
    ) -> bool {
        let Some(p) = publish else {
            return true;
        };
        let Some(rx) = p(kind, fields) else {
            return false;
        };
        rx.recv().unwrap_or(false)
    }

    /// Enqueue a non-fence live progress/completion event on the ordered FIFO
    /// session channel without blocking the child executor on an intermediate
    /// storage flush. Durable write-ahead `tool_effect` intents and terminal
    /// gateway completion (`program_output` / batch completion) still call
    /// blocking [`Self::emit_live`], guaranteeing both crash safety and FIFO
    /// drain ordering before `execute` returns.
    fn emit_live_async(
        publish: Option<&super::ports::ToolEventPublisher>,
        kind: &'static str,
        fields: Value,
    ) {
        if let Some(p) = publish {
            let _ = p(kind, fields);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn invoke_gateway_child_live(
        &self,
        outer_call_id: &str,
        outer_operation_id: &str,
        child_name: &str,
        child_args: &Value,
        supplied_call_id: Option<&str>,
        call_index: usize,
        llm_round: u32,
        source: &'static str,
        parent_program_call_id: Option<&str>,
        publish: Option<&super::ports::ToolEventPublisher>,
        cancel: &CancelToken,
    ) -> ptc_runtime::PtcChildOutcome {
        let generation = self.workflow_generation();
        let resolved_child_name = self.resolve_gateway_child_tool_name(child_name);
        let child_name = resolved_child_name.as_str();
        let child_round_num = self.gateway_child_round_seq.fetch_add(1, Ordering::SeqCst);
        let child_call_id = supplied_call_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                let prefix = if outer_call_id.trim().is_empty() {
                    format!("gw_{}", self.task_id)
                } else {
                    outer_call_id.trim().to_owned()
                };
                format!("{prefix}__gw_{child_round_num}_{call_index}")
            });
        let effect_class = self.effect_class(child_name);
        let read_only = effect_class == EffectClass::ReadOnly;
        if crate::tools_catalog::gateway_schema::is_gateway_tool_name(child_name) {
            return ptc_runtime::PtcChildOutcome {
                call_id: child_call_id,
                name: child_name.to_owned(),
                output: format!(
                    "Error: nested gateway call '{child_name}' is not permitted inside execute"
                ),
                is_error: true,
                read_only: true,
            };
        }
        if is_human_gate_tool(child_name) {
            let blocking = child_args
                .get("blocking")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            if let Some(role_refusal) = human_gate_refusal(self.session_role) {
                return ptc_runtime::PtcChildOutcome {
                    call_id: child_call_id,
                    name: child_name.to_owned(),
                    output: format!("{role_refusal} (tool {child_name:?} refused)"),
                    is_error: true,
                    read_only: false,
                };
            }
            if blocking {
                return ptc_runtime::PtcChildOutcome {
                    call_id: child_call_id,
                    name: child_name.to_owned(),
                    output: format!(
                        "Refused: blocking human gate tool '{child_name}' cannot run nested inside execute (no top-level human_guidance_request card is published). Call `{child_name}` directly as a top-level tool instead, or pass `blocking=false` / use non-blocking `request_user_decision(blocking=false)`."
                    ),
                    is_error: true,
                    read_only: false,
                };
            }
        }

        let args_str = serde_json::to_string(child_args).unwrap_or_else(|_| "{}".to_owned());
        let start_disp = tofu_tasks::tool_display::format_tool_start(child_name, child_args);
        let t_start = super::serve::now_unix_ms() as f64;
        let llm_round_i64 = i64::from(llm_round);

        let mut start_obj = Map::new();
        start_obj.insert("roundNum".into(), json!(child_round_num as i64));
        start_obj.insert("llmRound".into(), json!(llm_round_i64));
        start_obj.insert("toolCallId".into(), json!(child_call_id));
        start_obj.insert("toolName".into(), json!(child_name));
        start_obj.insert("query".into(), json!(start_disp.query));
        start_obj.insert("toolArgs".into(), json!(args_str));
        start_obj.insert("status".into(), json!("searching"));
        start_obj.insert("attentionKind".into(), json!(start_disp.attention_kind));
        start_obj.insert("source".into(), json!(source));
        start_obj.insert("tStart".into(), json!(t_start));
        for (k, v) in start_disp.extra_fields {
            start_obj.entry(k).or_insert(v);
        }
        // Every gateway child names its outer gateway call as parent; only
        // program-mode children additionally carry the program identity.
        start_obj.insert("parentToolCallId".into(), json!(outer_call_id));
        if let Some(pid) = parent_program_call_id {
            start_obj.insert("programCallId".into(), json!(pid));
        }
        Self::emit_live_async(publish, "tool_start", Value::Object(start_obj));

        let child_call = ToolCall {
            id: child_call_id.clone(),
            name: child_name.to_owned(),
            arguments: args_str.clone(),
        };
        let policy = super::tool_effect::RecoveryPolicy::from(effect_class);
        let child_op_id = {
            use sha2::{Digest, Sha256};
            let digest = Sha256::digest(
                format!(
                    "{}\0{}\0{child_round_num}\0{call_index}\0{child_call_id}",
                    self.task_id, outer_operation_id
                )
                .as_bytes(),
            );
            hex::encode(&digest[..16])
        };
        let planned = super::tool_effect::plan_effect(
            &child_call,
            child_round_num as i64,
            policy,
            super::tool_effect::EffectScope::Attempt,
            child_op_id.clone(),
        );
        let mut effect = planned.effect;
        let run = if let Some(mut intent) = planned.intent {
            if let Some(obj) = intent.as_object_mut() {
                obj.insert("llmRound".into(), json!(llm_round_i64));
                obj.insert("toolArgs".into(), json!(args_str));
                obj.insert("query".into(), json!(start_disp.query));
                obj.insert("parentToolCallId".into(), json!(outer_call_id));
                if let Some(pid) = parent_program_call_id {
                    obj.insert("programCallId".into(), json!(pid));
                }
            }
            if !Self::emit_live(publish, "tool_effect", intent) {
                effect.state = super::tool_effect::EffectState::NotStarted;
                ToolRun::RefusedBeforeEntry {
                    reason: super::tool_effect::INTENT_NOT_ACKNOWLEDGED.to_owned(),
                }
            } else if cancel.is_cancelled() {
                effect.state = super::tool_effect::EffectState::NotStarted;
                ToolRun::RefusedBeforeEntry {
                    reason: "cancelled before entry".to_owned(),
                }
            } else {
                self.dispatch_gateway_child(
                    &child_call,
                    child_round_num,
                    llm_round_i64,
                    &child_op_id,
                    source == "execute_program",
                    publish,
                    cancel,
                )
            }
        } else {
            self.dispatch_gateway_child(
                &child_call,
                child_round_num,
                llm_round_i64,
                &child_op_id,
                source == "execute_program",
                publish,
                cancel,
            )
        };

        let settled_effect = super::tool_effect::settle_effect(&effect, &run);
        let (output, is_error, status, is_refused) = match &run {
            ToolRun::Finished { output, is_error } => (
                output.clone(),
                *is_error,
                if *is_error { "error" } else { "done" },
                false,
            ),
            ToolRun::RefusedBeforeEntry { reason } => {
                (format!("Refused: {reason}"), true, "rejected", true)
            }
            ToolRun::Cancelled { .. } => ("Cancelled".into(), true, "aborted", false),
            ToolRun::LostAfterEntry { detail } => {
                (format!("Lost after entry: {detail}"), true, "error", false)
            }
            ToolRun::Raised {
                class,
                type_name,
                detail,
            } => (
                format!("Raised {class:?} ({type_name}): {detail}"),
                true,
                "error",
                false,
            ),
        };

        let res_disp =
            tofu_tasks::tool_display::format_tool_result(child_name, child_args, &output, is_error);
        let effective_query = res_disp.query_override.unwrap_or(start_disp.query);

        if !read_only {
            let mut settlement_obj = Map::new();
            settlement_obj.insert("type".into(), json!("tool_effect"));
            settlement_obj.insert("roundNum".into(), json!(child_round_num as i64));
            settlement_obj.insert("llmRound".into(), json!(llm_round_i64));
            settlement_obj.insert("toolName".into(), json!(child_name));
            settlement_obj.insert("toolCallId".into(), json!(child_call_id));
            settlement_obj.insert("toolArgs".into(), json!(args_str));
            settlement_obj.insert("query".into(), json!(effective_query));
            settlement_obj.insert("executionEffect".into(), settled_effect.to_json());
            settlement_obj.insert("toolContent".into(), json!(output));
            settlement_obj.insert("isError".into(), json!(is_error));
            settlement_obj.insert("parentToolCallId".into(), json!(outer_call_id));
            if let Some(pid) = parent_program_call_id {
                settlement_obj.insert("programCallId".into(), json!(pid));
            }
            Self::emit_live_async(publish, "tool_effect", Value::Object(settlement_obj));
        }

        let t_end = super::serve::now_unix_ms() as f64;
        let rejection_val = is_refused.then(|| {
            json!({
                "kind": "refused_before_entry",
                "tool": child_name,
                "attempted": args_str,
                "reason": output,
            })
        });

        let child_evidence = self.take_tool_evidence_delta(&child_call_id);
        let child_results = res_disp
            .results
            .filter(|rows| !rows.is_empty())
            .or_else(|| {
                child_evidence
                    .as_ref()
                    .and_then(|d| d.results.clone())
                    .filter(|rows| !rows.is_empty())
            });
        let child_ledger = child_evidence.and_then(|d| d.ledger_snapshot);
        let emitted_child_result =
            child_results.is_some() || !res_disp.extra_fields.is_empty() || is_refused;
        if emitted_child_result {
            let mut res_obj = Map::new();
            res_obj.insert("roundNum".into(), json!(child_round_num as i64));
            res_obj.insert("llmRound".into(), json!(llm_round_i64));
            res_obj.insert("toolCallId".into(), json!(child_call_id));
            res_obj.insert("toolName".into(), json!(child_name));
            res_obj.insert("toolArgs".into(), json!(args_str));
            res_obj.insert("query".into(), json!(effective_query));
            res_obj.insert(
                "results".into(),
                Value::Array(child_results.unwrap_or_default()),
            );
            res_obj.insert("status".into(), json!(status));
            res_obj.insert("parentToolCallId".into(), json!(outer_call_id));
            res_obj.insert("tStart".into(), json!(t_start));
            res_obj.insert("tEnd".into(), json!(t_end));
            for (k, v) in res_disp.extra_fields {
                res_obj.entry(k).or_insert(v);
            }
            if let Some(ref ledger) = child_ledger {
                res_obj.insert("evidenceLedger".into(), ledger.clone());
            }
            if let Some(ref rej) = rejection_val {
                res_obj.insert("rejection".into(), rej.clone());
                res_obj.insert("_rejected".into(), rej.clone());
            }
            Self::emit_live_async(publish, "tool_result", Value::Object(res_obj));
        }

        let mut comp_obj = Map::new();
        comp_obj.insert("roundNum".into(), json!(child_round_num as i64));
        comp_obj.insert("llmRound".into(), json!(llm_round_i64));
        comp_obj.insert("toolCallId".into(), json!(child_call_id));
        comp_obj.insert("toolName".into(), json!(child_name));
        comp_obj.insert("toolArgs".into(), json!(args_str));
        comp_obj.insert("query".into(), json!(effective_query));
        comp_obj.insert("toolContent".into(), json!(output));
        comp_obj.insert("isError".into(), json!(is_error));
        comp_obj.insert("status".into(), json!(status));
        comp_obj.insert("parentToolCallId".into(), json!(outer_call_id));
        if let Some(pid) = parent_program_call_id {
            comp_obj.insert("programCallId".into(), json!(pid));
        }
        comp_obj.insert("tStart".into(), json!(t_start));
        comp_obj.insert("tEnd".into(), json!(t_end));
        if !emitted_child_result {
            if let Some(ledger) = child_ledger {
                comp_obj.insert("evidenceLedger".into(), ledger);
            }
        }
        if let Some(ref rej) = rejection_val {
            comp_obj.insert("rejection".into(), rej.clone());
            comp_obj.insert("_rejected".into(), rej.clone());
        }
        if parent_program_call_id.is_some() {
            Self::emit_live_async(publish, "tool_complete", Value::Object(comp_obj));
        } else {
            let _ = Self::emit_live(publish, "tool_complete", Value::Object(comp_obj));
        }

        self.record_child(
            workflow::ChildObservation {
                call: &child_call,
                args: child_args,
                from_program: parent_program_call_id.is_some(),
                generation,
            },
            &run,
            settled_effect.state,
            cancel,
        );
        ptc_runtime::PtcChildOutcome {
            call_id: child_call_id,
            name: child_name.to_owned(),
            output,
            is_error,
            read_only,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn dispatch_gateway_child(
        &self,
        child_call: &ToolCall,
        child_round_num: u64,
        llm_round_i64: i64,
        child_op_id: &str,
        mark_read_seen_only: bool,
        publish: Option<&super::ports::ToolEventPublisher>,
        cancel: &CancelToken,
    ) -> ToolRun {
        if let Some(refused) = self.check_tool_admission(child_call, cancel) {
            return refused;
        }
        if is_human_gate_tool(&child_call.name) {
            if let Some(role_refusal) = human_gate_refusal(self.session_role) {
                return ToolRun::RefusedBeforeEntry {
                    reason: format!("{role_refusal} (tool {:?} refused)", child_call.name),
                };
            }
            let blocking = serde_json::from_str::<Value>(&child_call.arguments)
                .ok()
                .and_then(|args| args.get("blocking").and_then(Value::as_bool))
                .unwrap_or(true);
            if blocking {
                return ToolRun::RefusedBeforeEntry {
                    reason: format!(
                        "blocking human gate tool `{}` cannot run inside execute: invoke `{}` directly as a top-level tool so the owner sees the question and the turn can wait safely (or pass blocking=false).",
                        child_call.name, child_call.name
                    ),
                };
            }
        }
        let child_publish = publish.map(|outer| {
            let outer = Arc::clone(outer);
            let child_call_id = child_call.id.clone();
            Arc::new(move |kind: &'static str, mut fields: Value| {
                if let Some(obj) = fields.as_object_mut() {
                    obj.entry("roundNum".to_owned())
                        .or_insert_with(|| json!(child_round_num as i64));
                    obj.entry("toolCallId".to_owned())
                        .or_insert_with(|| json!(child_call_id));
                    obj.entry("llmRound".to_owned())
                        .or_insert_with(|| json!(llm_round_i64));
                }
                outer(kind, fields)
            }) as super::ports::ToolEventPublisher
        });

        if let Some(tool) = self.client_tools.get(&child_call.name) {
            let Some(registry) = &self.registry else {
                return ToolRun::RefusedBeforeEntry {
                    reason: "Client tool execution has no active Turn owner.".into(),
                };
            };
            let Some(child_pub) = child_publish else {
                return ToolRun::RefusedBeforeEntry {
                    reason: "Client tool execution requires a live event publisher.".into(),
                };
            };
            let run = tool.invoke(
                registry,
                self.owner_user_id,
                &self.task_id,
                child_call,
                child_pub,
            );
            self.pulse_tool_completion(child_call, &run);
            return run;
        }

        let _events =
            self.registry
                .as_ref()
                .zip(child_publish)
                .and_then(|(registry, child_pub)| {
                    (self.command_stdin && child_call.name == "run_command")
                        .then(|| {
                            registry.attach_command_events(
                                &self.task_id,
                                &child_call.id,
                                child_op_id,
                                child_pub,
                            )
                        })
                        .flatten()
                });
        self.run_in_round_parsed_with_dedup(
            child_call,
            None,
            child_round_num as u32,
            mark_read_seen_only,
            cancel,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn run_execute_gateway_live(
        &self,
        call: &ToolCall,
        parsed_args: Option<&Value>,
        _round: u32,
        llm_round: u32,
        operation_id: &str,
        publish: Option<super::ports::ToolEventPublisher>,
        cancel: &CancelToken,
    ) -> ToolRun {
        use crate::tools_catalog::{gateway_schema, gateway_search};

        if let Some(refused) = self.check_tool_admission(call, cancel) {
            drop(publish);
            return refused;
        }
        let owned_args: Value;
        let args: &Value = match parsed_args.filter(|v| v.is_object()) {
            Some(v) => v,
            None => {
                let schema = self.tool_schemas.get(&call.name);
                owned_args = match serde_json::from_str::<Value>(&call.arguments) {
                    Ok(v) if v.is_object() => v,
                    _ => match parse_and_repair_tool_arguments(&call.name, &call.arguments, schema)
                    {
                        Ok(repaired) => repaired.args,
                        Err(failure) => {
                            drop(publish);
                            return ToolRun::Finished {
                                output: format!(
                                    "Error: invalid tool arguments JSON: {}",
                                    failure.message
                                ),
                                is_error: true,
                            };
                        }
                    },
                };
                &owned_args
            }
        };

        let normalized = match call.name.as_str() {
            gateway_schema::EXECUTE_PROGRAM_NAME => {
                let Some(code) = args
                    .get("code")
                    .or_else(|| args.get("program"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                else {
                    drop(publish);
                    return ToolRun::Finished {
                        output: "Error: execute_program requires non-empty code".into(),
                        is_error: true,
                    };
                };
                json!({"program": code})
            }
            gateway_schema::EXECUTE_TOOLS_NAME => {
                if let Some(prog) = args
                    .get("program")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                {
                    json!({"program": prog})
                } else {
                    match gateway_search::normalize_unified_execute_payload(args) {
                        Ok(v) => v,
                        Err(err) => {
                            drop(publish);
                            return ToolRun::Finished {
                                output: format!("Error: {err}"),
                                is_error: true,
                            };
                        }
                    }
                }
            }
            _ => match gateway_search::normalize_unified_execute_payload(args) {
                Ok(v) => v,
                Err(err) => {
                    drop(publish);
                    return ToolRun::Finished {
                        output: format!("Error: {err}"),
                        is_error: true,
                    };
                }
            },
        };

        // Programmatic Tool Calling (async JS sandbox)
        if let Some(program) = normalized.get("program").and_then(Value::as_str) {
            if !self.ptc_enabled {
                drop(publish);
                return ToolRun::Finished {
                    output: "Error: programmatic JavaScript execution is disabled for this Turn; submit a JSON calls batch instead.".into(),
                    is_error: true,
                };
            }
            let program_call_id = {
                let mut used = self
                    .used_program_call_ids
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                tofu_tasks::tool_display::mint_program_call_id(&call.id, &mut used)
            };
            let program_round_num = self.program_round_seq.fetch_add(1, Ordering::SeqCst);
            let t_start = super::serve::now_unix_ms() as f64;
            let llm_round_i64 = i64::from(llm_round);
            let limits = json!({
                "maxChildCalls": ptc_runtime::PTC_MAX_CHILD_CALLS,
                "maxCatalogSearches": ptc_runtime::PTC_MAX_CATALOG_SEARCHES,
                "maxSteps": ptc_runtime::PTC_MAX_STEPS,
                "maxCallDepth": ptc_runtime::PTC_MAX_CALL_DEPTH,
                "maxResultBytes": ptc_runtime::PTC_MAX_RESULT_BYTES,
                "maxSourceBytes": ptc_runtime::PTC_MAX_SOURCE_BYTES,
            });
            Self::emit_live_async(
                publish.as_ref(),
                "program_start",
                json!({
                    "roundNum": program_round_num as i64,
                    "llmRound": llm_round_i64,
                    "programCallId": program_call_id,
                    "code": program,
                    "childCallIds": [],
                    "childToolNames": [],
                    "limits": limits,
                    "source": "execute_program",
                    "backend": "local_javascript",
                    "status": "running",
                    "tStart": t_start,
                }),
            );

            struct PortPtcBridge<'a> {
                port: &'a ProductionToolPort,
                outer_call_id: &'a str,
                outer_operation_id: &'a str,
                llm_round: u32,
                program_round_num: u64,
                program_call_id: &'a str,
                publish: Option<&'a super::ports::ToolEventPublisher>,
                cancel: &'a CancelToken,
                children: Mutex<(Vec<String>, Vec<String>)>,
            }
            impl ptc_runtime::PtcHostBridge for PortPtcBridge<'_> {
                fn preflight_child(&self, name: &str) -> Result<(), String> {
                    let call = ToolCall {
                        id: String::new(),
                        name: name.into(),
                        arguments: "{}".into(),
                    };
                    match self.port.check_tool_admission(&call, self.cancel) {
                        None => Ok(()),
                        Some(ToolRun::RefusedBeforeEntry { reason }) => Err(reason),
                        Some(_) => Err(format!("{name} cancelled before verification")),
                    }
                }

                fn workflow(
                    &self,
                    method: &str,
                    args: &[Value],
                ) -> Result<ptc_runtime::PtcLocalResult, String> {
                    self.port.query_workflow(method, args, self.cancel)
                }

                fn is_read_only(&self, tool_name: &str) -> bool {
                    let resolved = self.port.resolve_gateway_child_tool_name(tool_name);
                    self.port.effect_class(&resolved) == EffectClass::ReadOnly
                }
                fn invoke_tool(
                    &self,
                    tool_name: &str,
                    args: &Value,
                    call_index: usize,
                ) -> ptc_runtime::PtcChildOutcome {
                    let outcome = self.port.invoke_gateway_child_live(
                        self.outer_call_id,
                        self.outer_operation_id,
                        tool_name,
                        args,
                        None,
                        call_index,
                        self.llm_round,
                        "execute_program",
                        Some(self.program_call_id),
                        self.publish,
                        self.cancel,
                    );
                    let snapshot = {
                        let mut guard = self.children.lock().unwrap_or_else(|e| e.into_inner());
                        if !guard.0.contains(&outcome.call_id) {
                            guard.0.push(outcome.call_id.clone());
                            guard.1.push(outcome.name.clone());
                        }
                        (guard.0.clone(), guard.1.clone())
                    };
                    ProductionToolPort::emit_live_async(
                        self.publish,
                        "program_progress",
                        json!({
                            "roundNum": self.program_round_num as i64,
                            "llmRound": i64::from(self.llm_round),
                            "programCallId": self.program_call_id,
                            "childCallIds": snapshot.0,
                            "childToolNames": snapshot.1,
                            "source": "execute_program",
                            "backend": "local_javascript",
                            "status": "running",
                        }),
                    );
                    outcome
                }
                fn search_catalog(&self, args: &Value) -> Value {
                    self.port.search_tools_value_ptc(args)
                }
            }

            let bridge = PortPtcBridge {
                port: self,
                outer_call_id: &call.id,
                outer_operation_id: operation_id,
                llm_round,
                program_round_num,
                program_call_id: &program_call_id,
                publish: publish.as_ref(),
                cancel,
                children: Mutex::new((Vec::new(), Vec::new())),
            };
            let outcome = ptc_runtime::execute_ptc_program(program, &bridge);
            let (child_call_ids, child_tool_names) = {
                let guard = bridge.children.lock().unwrap_or_else(|e| e.into_inner());
                (guard.0.clone(), guard.1.clone())
            };
            drop(bridge);
            let (program_status, program_result, program_stats) =
                outcome.to_program_output_payload();
            let t_end = super::serve::now_unix_ms() as f64;
            let _ = Self::emit_live(
                publish.as_ref(),
                "program_output",
                json!({
                    "roundNum": program_round_num as i64,
                    "llmRound": llm_round_i64,
                    "programCallId": program_call_id,
                    "result": program_result,
                    "stats": program_stats,
                    "status": program_status,
                    "childCallIds": child_call_ids,
                    "childToolNames": child_tool_names,
                    "source": "execute_program",
                    "backend": "local_javascript",
                    "tStart": t_start,
                    "tEnd": t_end,
                }),
            );
            drop(publish);
            let is_error = outcome.status == "error";
            let mut payload = outcome.model_payload();
            self.add_workflow_progress(&mut payload, &outcome.child_calls, cancel);
            return ToolRun::Finished {
                output: payload.to_string(),
                is_error,
            };
        }

        // JSON `calls` batch execution (parallel scoped threads when all calls are ReadOnly)
        let Some(calls) = normalized.get("calls").and_then(Value::as_array) else {
            drop(publish);
            return ToolRun::Finished {
                output: "Error: execute requires calls array or program".into(),
                is_error: true,
            };
        };
        let execution = normalized
            .get("execution")
            .and_then(Value::as_str)
            .unwrap_or("auto");
        let parsed_calls: Vec<(String, Value, Option<String>)> = calls
            .iter()
            .map(|c| {
                (
                    c["name"].as_str().unwrap_or("").to_owned(),
                    c.get("arguments").cloned().unwrap_or_else(|| json!({})),
                    c.get("call_id").and_then(Value::as_str).map(str::to_owned),
                )
            })
            .collect();
        let all_readonly = parsed_calls.iter().all(|(name, _, _)| {
            let resolved = self.resolve_gateway_child_tool_name(name);
            self.effect_class(&resolved) == EffectClass::ReadOnly
        });
        let run_parallel = execution != "sequential" && all_readonly && parsed_calls.len() > 1;
        let pub_ref = publish.as_ref();

        let outcomes: Vec<ptc_runtime::PtcChildOutcome> = if run_parallel {
            std::thread::scope(|s| {
                let handles: Vec<_> = parsed_calls
                    .iter()
                    .enumerate()
                    .map(|(idx, (name, call_args, supplied_id))| {
                        s.spawn(move || {
                            self.invoke_gateway_child_live(
                                &call.id,
                                operation_id,
                                name,
                                call_args,
                                supplied_id.as_deref(),
                                idx,
                                llm_round,
                                "execute_calls",
                                None,
                                pub_ref,
                                cancel,
                            )
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| h.join().expect("gateway parallel call panicked"))
                    .collect()
            })
        } else {
            let mut out = Vec::with_capacity(parsed_calls.len());
            for (idx, (name, call_args, supplied_id)) in parsed_calls.iter().enumerate() {
                if cancel.is_cancelled() {
                    break;
                }
                out.push(self.invoke_gateway_child_live(
                    &call.id,
                    operation_id,
                    name,
                    call_args,
                    supplied_id.as_deref(),
                    idx,
                    llm_round,
                    "execute_calls",
                    None,
                    pub_ref,
                    cancel,
                ));
            }
            out
        };
        drop(publish);

        let mut any_error = false;
        let results: Vec<Value> = outcomes
            .into_iter()
            .map(|res| {
                if res.is_error {
                    any_error = true;
                }
                json!({
                    "call_id": res.call_id,
                    "name": res.name,
                    "status": if res.is_error { "error" } else { "ok" },
                    "is_error": res.is_error,
                    "output": res.output,
                })
            })
            .collect();
        let mut payload = json!({
            "status": if any_error { "partial_error" } else { "ok" },
            "execution": if run_parallel { "parallel" } else { "sequential" },
            "results": results,
        });
        self.add_workflow_progress(&mut payload, &results, cancel);
        ToolRun::Finished {
            output: payload.to_string(),
            is_error: false,
        }
    }
}

fn sanitize_external_tool_run(source: &str, run: ToolRun) -> ToolRun {
    match run {
        ToolRun::Finished { output, is_error } => {
            let (sanitized, _findings) =
                tofu_core_utils::untrusted_fence::sanitize_external_tool_output(source, &output);
            ToolRun::Finished {
                output: sanitized,
                is_error,
            }
        }
        other => other,
    }
}

fn is_human_gate_tool(name: &str) -> bool {
    matches!(name, "ask_human" | "ask_user_question" | "request_approval")
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod tenant_id_tests {
    use super::resource_tools::storage::tests::{seed_mount, EnvGuard, TestDb, MOUNT_ENV_LOCK};
    use super::*;
    use crate::engine::ports::ToolPort;
    use crate::engine::types::ToolCall;
    use tofu_resource_fabric::mount_confinement::{
        MOUNT_FORBIDDEN_MULTITENANT_MSG, MOUNT_MULTITENANT_DISABLED_MSG, TENANT_MOUNTS_ROOT_ENV,
    };

    #[test]
    fn production_tool_port_enforces_tenant_id_without_working_files() {
        let _lock = MOUNT_ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let _g_data = EnvGuard::remove("TOFU_DATA_DIR");
        let _g_cfg = EnvGuard::remove("TOFU_CONFIG_DIR");
        let _g_logs = EnvGuard::remove("TOFU_LOGS_DIR");
        let _g_uploads = EnvGuard::remove("TOFU_UPLOADS_DIR");

        let db = TestDb::start("port-tenant", 7);
        let client = db.client();
        let data_dir = db.root.join("srv").join("data");
        let tenants = db.root.join("tenants");
        let my_drive = tenants.join("acme").join("u7").join("drive");
        let outside = db.root.join("outside");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(&my_drive).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        seed_mount(&client, 7, "mine", &my_drive);
        seed_mount(&client, 7, "outside", &outside);

        let build_port = |tenant: Option<String>| {
            let mut port = ProductionToolPort::new(db.root.clone(), 7, "task-tenant", None, None)
                .with_storage(Arc::clone(&client), "conv-tenant")
                .with_data_root(data_dir.clone())
                .with_tenant_id(tenant);
            port.tool_schemas.insert(
                resource_tools::storage::NAME.into(),
                resource_tools::storage::schema(),
            );
            assert!(
                !port.has_working_facts(),
                "working_files must remain None in this test"
            );
            port
        };
        let call = |resource_id: &str| ToolCall {
            id: format!("call-{resource_id}"),
            name: resource_tools::storage::NAME.into(),
            arguments: json!({"resource_id": resource_id, "action": "list"}).to_string(),
        };
        let cancel = CancelToken::new();

        {
            let _unset = EnvGuard::remove(TENANT_MOUNTS_ROOT_ENV);
            let port = build_port(Some("  acme  ".into()));
            assert_eq!(port.tenant_id(), Some("acme"));
            let res = port.run(&call("mine"), &cancel);
            assert_eq!(
                res,
                ToolRun::RefusedBeforeEntry {
                    reason: MOUNT_MULTITENANT_DISABLED_MSG.into(),
                },
                "expected tenant confinement even when working_files is None, got {res:?}"
            );
        }

        let _set = EnvGuard::set(TENANT_MOUNTS_ROOT_ENV, &tenants);
        let scoped = build_port(Some("acme".into()));
        assert_eq!(
            scoped.run(&call("outside"), &cancel),
            ToolRun::RefusedBeforeEntry {
                reason: MOUNT_FORBIDDEN_MULTITENANT_MSG.into(),
            }
        );
        assert!(matches!(
            scoped.run(&call("mine"), &cancel),
            ToolRun::Finished {
                is_error: false,
                ..
            }
        ));

        let personal = build_port(Some("   ".into()));
        assert_eq!(personal.tenant_id(), None);
        assert!(matches!(
            personal.run(&call("outside"), &cancel),
            ToolRun::Finished {
                is_error: false,
                ..
            }
        ));
    }

    #[test]
    fn nested_writable_worktree_inside_read_only_parent_allows_writes_and_longest_prefix_reads() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let worktree = repo.join("data").join("worktrees").join("asgn-123");
        let ro_sub = worktree.join("vendor_locked");
        std::fs::create_dir_all(worktree.join("src")).unwrap();
        std::fs::create_dir_all(&ro_sub).unwrap();
        std::fs::create_dir_all(repo.join("docs")).unwrap();
        std::fs::write(worktree.join("src/existing.rs"), "fn old() {}\n").unwrap();
        std::fs::write(repo.join("docs/guide.md"), "# Guide\n").unwrap();

        let port = ProductionToolPort::new(worktree.clone(), 1, "task-wt", None, None)
            .with_workspace_roots(vec![], vec![repo.clone(), ro_sub.clone()]);
        let cancel = CancelToken::new();

        // Relative and absolute writes to existing and NEW files inside the nested
        // writable worktree MUST NOT be refused by ancestor read-only root `repo`.
        assert_eq!(port.read_only_write_refusal(Some("src/existing.rs")), None);
        assert_eq!(port.read_only_write_refusal(Some("src/brand_new.rs")), None);
        assert_eq!(
            port.read_only_write_refusal(Some(&worktree.join("src/new_abs.rs").to_string_lossy())),
            None
        );

        // Writes outside the worktree (under parent read-only `repo`) MUST be refused.
        assert!(port
            .read_only_write_refusal(Some(&repo.join("docs/guide.md").to_string_lossy()))
            .is_some());
        assert!(port
            .read_only_write_refusal(Some(&repo.join("docs/new_doc.md").to_string_lossy()))
            .is_some());

        // A read-only sub-root MORE SPECIFIC than the writable worktree MUST still be refused.
        assert!(port
            .read_only_write_refusal(Some("vendor_locked/secret.txt"))
            .is_some());
        assert!(port
            .read_only_write_refusal(Some(&ro_sub.join("secret.txt").to_string_lossy()))
            .is_some());

        // End-to-end `write_file` and `edit_file` inside the nested writable worktree succeed.
        let write_call = ToolCall {
            id: "w-1".into(),
            name: "write_file".into(),
            arguments: json!({
                "path": "src/created.rs",
                "content": "pub fn created() -> u32 { 1 }\n",
            })
            .to_string(),
        };
        assert!(matches!(
            port.run(&write_call, &cancel),
            ToolRun::Finished {
                is_error: false,
                ..
            }
        ));
        let edit_call = ToolCall {
            id: "e-1".into(),
            name: "edit_file".into(),
            arguments: json!({
                "path": "src/created.rs",
                "target": "{ 1 }",
                "replacement": "{ 2 }",
            })
            .to_string(),
        };
        assert!(matches!(
            port.run(&edit_call, &cancel),
            ToolRun::Finished {
                is_error: false,
                ..
            }
        ));
        assert!(std::fs::read_to_string(worktree.join("src/created.rs"))
            .unwrap()
            .contains("{ 2 }"));

        // End-to-end `write_file` targeting parent read-only repo is refused before entry.
        let ro_write = ToolCall {
            id: "w-ro".into(),
            name: "write_file".into(),
            arguments: json!({
                "path": repo.join("docs/mutated.md").to_string_lossy(),
                "content": "nope",
            })
            .to_string(),
        };
        assert!(matches!(
            port.run(&ro_write, &cancel),
            ToolRun::RefusedBeforeEntry { .. }
        ));

        // Longest-prefix read root resolution:
        // - Worker reading its own nested worktree resolves to `worktree`, not ancestor `repo`.
        assert_eq!(
            port.read_root_for_path(Some(&worktree.join("src/created.rs").to_string_lossy())),
            worktree
        );
        // - Worker reading ancestor `repo` resolves to `repo`.
        assert_eq!(
            port.read_root_for_path(Some(&repo.join("docs/guide.md").to_string_lossy())),
            repo
        );
        // - Coordinator anchored at `repo` with managed worker worktree in `read_only_roots`
        //   resolves reads inside the worker worktree to `worktree`.
        let coord_port = ProductionToolPort::new(repo.clone(), 1, "task-coord", None, None)
            .with_session_role(SessionRole::ProjectCoordinatorL1)
            .with_workspace_roots(vec![], vec![worktree.clone()]);
        assert_eq!(
            coord_port.read_root_for_path(Some(&worktree.join("src/created.rs").to_string_lossy())),
            worktree
        );
    }

    #[test]
    fn paper_verification_preflights_lead_before_figure_effects() {
        let dir = tempfile::tempdir().unwrap();
        let port = ProductionToolPort::new(dir.path().into(), 1, "paper", None, None)
            .with_session_role(SessionRole::ProjectCoordinatorL1);
        let call = ToolCall {
            id: "exec-paper".into(),
            name: "execute".into(),
            arguments: json!({"input": "return await tools.verifyPaper({project_dir: \"paper\", figures: [\"a.pdf\"], vision_models: [\"v\"], panel_models: [\"p\"], ac_model: \"a\"});"}).to_string(),
        };
        let ToolRun::Finished { output, .. } = port.run(&call, &CancelToken::new()) else {
            panic!("expected program result");
        };
        assert!(
            output.contains("Dispatch-only") && output.contains("paper_compile"),
            "{output}"
        );
        assert!(!output.contains("figure asset not found"));
    }

    #[test]
    fn nested_ask_human_inside_execute_is_refused_without_blocking() {
        let dir = tempfile::tempdir().unwrap();
        let gates = PendingHumanGateRegistry::new();
        let port =
            ProductionToolPort::new(dir.path().to_path_buf(), 1, "task-exec-gate", None, None)
                .with_session_role(SessionRole::AttendedCoordinator)
                .with_human_gates(gates);
        let cancel = CancelToken::new();

        let call = ToolCall {
            id: "exec-1".into(),
            name: "execute".into(),
            arguments: json!({
                "calls": [
                    {
                        "name": "ask_human",
                        "arguments": {
                            "question": "Should we proceed?",
                            "blocking": true
                        }
                    }
                ]
            })
            .to_string(),
        };
        let run = port.run(&call, &cancel);
        match run {
            ToolRun::Finished { output, .. } => {
                assert!(
                    output.contains("top-level `ask_human`")
                        || output.contains("blocking=false"),
                    "expected actionable refusal for nested ask_human inside execute, got: {output}"
                );
            }
            other => panic!("expected immediate refusal from nested ask_human, got {other:?}"),
        }
    }

    #[test]
    fn read_only_worker_wire_surface_and_admission_have_100_percent_parity() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = Map::new();
        cfg.insert("sessionRole".into(), json!("task_worker_l2"));
        cfg.insert("workerReadOnly".into(), json!(true));
        cfg.insert(
            "_delegatedWorkerScope".into(),
            json!({
                "assignmentId": "asgn-ro-1",
                "parentConversationId": "conv-lead",
                "owner": 1,
                "readOnly": true,
            }),
        );
        // Simulate injected capability tools (both safe read-only web tools and
        // forbidden mutating/browser/resource/MCP tools).
        let catalog = surface::all_tool_specifications_ref();
        let mut initial_specs = vec![
            catalog["write_file"].clone(),
            catalog["edit_file"].clone(),
            catalog["run_command"].clone(),
            json!({"type": "function", "function": {"name": "web_search", "description": "Search", "parameters": {"type": "object"}}}),
            json!({"type": "function", "function": {"name": "web_fetch", "description": "Fetch", "parameters": {"type": "object"}}}),
            json!({"type": "function", "function": {"name": "browser_navigate", "description": "Nav", "parameters": {"type": "object"}}}),
            json!({"type": "function", "function": {"name": "resource_execute", "description": "Exec", "parameters": {"type": "object"}}}),
            json!({"type": "function", "function": {"name": "mcp__demo__write", "description": "MCP", "parameters": {"type": "object"}}}),
        ];
        let proj = crate::engine::agent_runner::resolve_turn_tool_surface_filtered(
            std::mem::take(&mut initial_specs),
            &surface::ToolSurfaceOptions {
                role: SessionRole::TaskWorkerL2,
                config: &cfg,
                ledger_active: true,
                can_write_worker: false,
                has_git_workspace: true,
                conversation_input_allowed: false,
                has_project_workspace: true,
                mcp_tools: &[],
            },
            surface::ToolProfile::Full,
            surface::SurfaceProfile::Headless,
            false,
            1,
            "worker-ro-1",
            0,
            None,
            &[],
            &[],
        );

        let port = ProductionToolPort::new(dir.path().to_path_buf(), 1, "task-ro-1", None, None)
            .with_session_role(SessionRole::TaskWorkerL2)
            .with_dag_read_only();
        let cancel = CancelToken::new();

        assert!(
            !proj.wire_tools.is_empty(),
            "read-only worker must advertise read-only wire tools"
        );
        for spec in proj.wire_tools.iter().chain(proj.executable_catalog.iter()) {
            let name = spec["function"]["name"].as_str().expect("tool name");
            let call = ToolCall {
                id: format!("chk-{name}"),
                name: name.to_owned(),
                arguments: "{}".into(),
            };
            assert!(
                port.check_tool_admission(&call, &cancel).is_none(),
                "advertised/executable read-only worker tool {name:?} MUST pass check_tool_admission"
            );
        }

        let all_names: std::collections::HashSet<&str> = proj
            .wire_tools
            .iter()
            .chain(proj.executable_catalog.iter())
            .filter_map(|s| s["function"]["name"].as_str())
            .collect();
        for expected in [
            "read_file",
            "search_tools",
            "execute",
            "resource_brief",
            "repo_map",
            "code_symbols",
            "workspace_diff",
            "project_memory",
            "web_search",
            "web_fetch",
        ] {
            assert!(
                all_names.contains(expected),
                "read-only worker missing safe discovery/inspection tool {expected:?}"
            );
        }
        for forbidden in [
            "write_file",
            "edit_file",
            "run_command",
            "browser_navigate",
            "resource_execute",
            "mcp__demo__write",
        ] {
            assert!(
                !all_names.contains(forbidden),
                "read-only worker must NOT advertise {forbidden:?}"
            );
            let call = ToolCall {
                id: format!("deny-{forbidden}"),
                name: forbidden.to_owned(),
                arguments: "{}".into(),
            };
            assert!(
                port.check_tool_admission(&call, &cancel).is_some(),
                "read-only worker admission must refuse {forbidden:?}"
            );
        }

        // Nested mutating tool via `execute` MUST still be refused for read-only workers.
        let nested_write = ToolCall {
            id: "exec-write".into(),
            name: "execute".into(),
            arguments: json!({
                "calls": [{
                    "name": "write_file",
                    "arguments": {"path": "nope.txt", "content": "x"}
                }]
            })
            .to_string(),
        };
        let nested_out = port.run(&nested_write, &cancel);
        assert!(
            matches!(nested_out, ToolRun::Finished { ref output, .. } if output.contains("Read-only project worker tool scope")),
            "nested write_file inside execute must be refused for dag_read_only worker, got {nested_out:?}"
        );
        assert!(!dir.path().join("nope.txt").exists());
    }

    #[test]
    fn effective_search_catalog_fallback_excludes_coordinator_and_worker_tools_for_unspecified_role(
    ) {
        let dir = tempfile::tempdir().unwrap();
        let port =
            ProductionToolPort::new(dir.path().to_path_buf(), 1, "task-fallback-1", None, None)
                .with_session_role(SessionRole::Unspecified);
        assert!(port.executable_catalog.is_empty());
        let catalog = port.effective_search_catalog();
        let names: std::collections::HashSet<&str> = catalog
            .iter()
            .filter_map(|spec| spec["function"]["name"].as_str())
            .collect();
        for forbidden in [
            "report_to_user",
            "update_task_progress",
            "delegate_project_work",
            "admit_dag",
            "topology_board",
            "watchdog_snapshot",
            "integration_checkpoint",
            "integration_submit",
        ] {
            assert!(
                !names.contains(forbidden),
                "Unspecified fallback search catalog must never leak {forbidden}"
            );
        }
        assert!(names.contains("read_file"));
        assert!(names.contains("inspect_image"));
    }
}
