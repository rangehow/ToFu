//! Native resident-execution hook for the task-start/abort routes.
//!
//! `tofu-front-host` must not depend on a concrete execution owner. A
//! composition that owns resident execution attaches this port; the task
//! routes then hand the already-authenticated owner and parsed body to it
//! instead of falling through to a proxy or an ambiguous `404`. A port that
//! refuses returns a typed problem document.

use std::sync::Arc;
use std::time::SystemTime;

use crate::auth::AuthContext;
use http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::Value;
pub use tofu_contracts::direct_model_pricing;
pub use tofu_contracts::live_guidance::{LiveGuidanceCommand, LiveGuidanceTarget};
pub use tofu_contracts::research_protocol_draft as research_draft_contract;
pub use tofu_contracts::timer_management as timer_contract;

/// A typed refusal from the composed execution owner.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TaskExecutionFailure {
    pub status: StatusCode,
    pub code: String,
    pub title: String,
    pub detail: String,
}

impl TaskExecutionFailure {
    pub fn new(
        status: StatusCode,
        code: impl Into<String>,
        title: impl Into<String>,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            status,
            code: code.into(),
            title: title.into(),
            detail: detail.into(),
        }
    }

    /// Build from the execution owner's numeric status without exposing an
    /// invalid status to the route.
    pub fn from_status(
        status: u16,
        code: impl Into<String>,
        title: impl Into<String>,
        detail: impl Into<String>,
    ) -> Self {
        let status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        Self::new(status, code, title, detail)
    }

    pub fn not_found(task_id: &str) -> Self {
        Self::new(
            StatusCode::NOT_FOUND,
            "task_not_found",
            "Task not found",
            format!("no live task `{task_id}` is owned by this caller"),
        )
    }
}

pub const MAX_HUMAN_GATE_REQUEST_ID_LENGTH: usize = 256;
pub const MAX_HUMAN_GATE_RESPONSE_LENGTH: usize = 8000;

/// Billing identity and current margin resolved by the authenticated HTTP owner.
pub struct CompactionBilling {
    pub wallet: String,
    pub margin: f64,
}

pub struct DirectChatAdmission {
    pub owner: u64,
    pub wallet: String,
    pub request_id: String,
    pub price: direct_model_pricing::DirectModelPriceWitness,
}

/// An acknowledged wallet hold for one native provider exchange.
pub trait DirectChatSettlement: Send {
    fn settle(self: Box<Self>, usage: Value) -> Result<(), TaskExecutionFailure>;
}

pub struct PaidTimerCheckRequest {
    pub owner: u64,
    pub tenant: String,
    pub timer: String,
    pub model: String,
    pub preferred_provider: Option<String>,
    pub offering: Option<String>,
    pub instruction: String,
    pub poll_count: i64,
    pub billing: CompactionBilling,
}

pub fn research_draft_prompt_digest(messages: &[Value]) -> String {
    tofu_research::json_util::canonical_digest(&Value::Array(messages.to_vec()))
}

pub struct ResearchDraftRequest {
    pub messages: Vec<Value>,
    pub scope: research_draft_contract::DraftScope,
    pub billing: Option<CompactionBilling>,
}

type CodexHeaderFuture =
    std::pin::Pin<Box<dyn std::future::Future<Output = Option<http::HeaderMap>> + Send>>;
pub type AuthorizeCodexHeaders = Arc<dyn Fn() -> CodexHeaderFuture + Send + Sync>;
pub const MAX_AUXILIARY_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
pub const AUXILIARY_TIMEOUT_SECS: u64 = 180;
pub use tofu_oauth::providers::{CODEX_CLIENT_ID, CODEX_TOKEN_URL};
pub type CodexRefreshFuture<'a> = std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<(StatusCode, Value), StatusCode>> + Send + 'a>,
>;

pub enum CodexDeviceRequest {
    Start,
    Poll {
        device_auth_id: String,
        user_code: String,
    },
    Exchange {
        form: Vec<u8>,
    },
}

pub enum OAuthTokenExchangeRequest {
    CodexForm { form: Vec<u8> },
    ClaudeJson { body: Vec<u8> },
}

pub struct CodexTextRequest {
    pub owner: i64,
    pub endpoint: String,
    pub payload: Vec<u8>,
    pub authorize: AuthorizeCodexHeaders,
}

pub type CodexTextFuture<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<Vec<u8>, StatusCode>> + Send + 'a>>;

/// Pre-verified provider route target for single-turn headless text execution.
#[derive(Clone, Debug)]
pub struct HeadlessTextTarget {
    pub model_id: String,
    pub wire_model: String,
    pub provider_id: String,
    pub base_url: String,
    pub protocol: String,
    pub api_key: String,
    pub extra_headers: Vec<(String, String)>,
}

impl HeadlessTextTarget {
    /// Build a headless text target from a resolved provider target, sealing
    /// required session-affinity headers (e.g. `x-opencode-session` for
    /// OpenCode Go) through the single shared header-building boundary.
    pub(crate) fn from_resolved(
        target: &crate::routes::http_client::ResolvedProviderTarget,
        protocol_override: Option<&str>,
        session_seed: &str,
    ) -> Self {
        let mut extra_headers = target.extra_headers.clone();
        crate::routes::llm_live::apply_session_affinity_headers(
            &mut extra_headers,
            target,
            None,
            None,
            Some(session_seed),
        );
        Self {
            model_id: target.model_id.clone(),
            wire_model: target.wire_model.clone(),
            provider_id: target.provider_id.clone(),
            base_url: target.base_url.clone(),
            protocol: protocol_override
                .unwrap_or(target.protocol.as_str())
                .to_owned(),
            api_key: target.api_key.clone(),
            extra_headers,
        }
    }
}

/// Request for a unified single-turn headless text completion executed through
/// [`TaskExecutionPort`] (replacing direct upstream HTTP bypasses in routes).
pub struct HeadlessTextRequest {
    pub tenant_id: String,
    pub lineage: String,
    pub target: HeadlessTextTarget,
    pub system_prompt: Option<String>,
    pub messages: Vec<Value>,
    pub temperature: Option<f64>,
    pub max_output_tokens: Option<u64>,
    pub cancel: Option<tokio::sync::watch::Receiver<bool>>,
}

/// Result of a completed headless text execution.
#[derive(Clone, Debug)]
pub struct HeadlessTextResponse {
    pub text: String,
    pub model: String,
    pub input_tokens: i64,
    pub output_tokens: i64,
}

pub type HeadlessTextFuture<'a> = std::pin::Pin<
    Box<
        dyn std::future::Future<Output = Result<Option<HeadlessTextResponse>, TaskExecutionFailure>>
            + Send
            + 'a,
    >,
>;

/// The result of checking a resident owner's durable job capability.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DurableJobAvailability {
    Available,
    Unsupported,
    ProbeUnavailable,
}

/// The admitted native graph subset whose Worker availability is required.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DurableOrchestrationRole {
    Single,
    LinearChain,
    FirstEdgeBranch,
    Checklist,
    FirstEdgeChecklist,
}

impl DurableOrchestrationRole {
    pub fn worker_kind(self) -> &'static str {
        use tofu_contracts::orchestration_role_chain as chain;

        match self {
            Self::Single => "orchestration-text-role",
            Self::LinearChain => chain::JOB_KIND,
            Self::FirstEdgeBranch => chain::FIRST_EDGE_JOB_KIND,
            Self::Checklist => chain::CHECKLIST_JOB_KIND,
            Self::FirstEdgeChecklist => chain::FIRST_EDGE_CHECKLIST_JOB_KIND,
        }
    }
}

#[derive(Default, Deserialize)]
pub struct McpToolInventory {
    pub servers_connected: usize,
    pub tools: Vec<McpManagementTool>,
}

#[derive(Deserialize, Serialize)]
pub struct McpManagementTool {
    pub server: String,
    pub name: String,
    pub namespaced_name: String,
    pub description: String,
    pub input_schema: serde_json::Map<String, Value>,
    pub enabled: bool,
}

#[derive(Default, Deserialize)]
pub struct McpSettingsSnapshot {
    pub servers: std::collections::BTreeMap<String, McpSettingsServer>,
    #[serde(default)]
    pub breaker: serde_json::Map<String, Value>,
    #[serde(default)]
    pub cred_health: serde_json::Map<String, Value>,
    #[serde(default)]
    pub tool_summary: McpSettingsSummary,
}

#[derive(Deserialize)]
pub struct McpSettingsServer {
    pub parked: bool,
    pub tool_names: Vec<String>,
    pub server_version: String,
    pub server_impl_name: String,
    pub protocol_version: String,
    pub compatibility_notice: Option<Value>,
}

#[derive(Default, Deserialize, Serialize)]
pub struct McpSettingsSummary {
    pub servers: Vec<McpSettingsToolCount>,
    pub total: u64,
}

#[derive(Deserialize, Serialize)]
pub struct McpSettingsToolCount {
    pub name: String,
    pub count: u64,
}

/// Request payload for unified built-in / workspace headless agent execution
/// via `tofu-core-rs::engine::agent_runner::AgentRunner` (`POST /api/v4/agent/run`
/// and agentic `POST /api/v4/chat/completions`).
#[derive(Clone, Debug)]
pub struct HeadlessAgentRunRequest {
    pub task_id: String,
    pub conversation_id: String,
    pub workspace: String,
    pub profile: String,
    pub model_id: String,
    pub wire_model: String,
    pub provider_id: String,
    pub base_url: String,
    pub api_key: String,
    pub protocol: String,
    pub extra_headers: Vec<(String, String)>,
    pub messages: Vec<Value>,
    pub system_prompt: Option<String>,
    pub reasoning_effort: Option<String>,
    pub temperature: Option<f64>,
    pub max_tokens: Option<u64>,
    pub allowed_tool_names: Option<Vec<String>>,
    pub trajectory_mode: String,
}

/// The resident execution owner's route-facing operations.
/// Owner-scoped local host build delegated to the server's paper compiler.
#[derive(Clone, Debug)]
pub struct LocalPaperBuildExecutionRequest {
    pub owner_user_id: i64,
    pub conversation_id: String,
    pub project_root: String,
    pub main_file: String,
    pub engine: String,
    pub label: String,
}

/// The browser build's viewer lifetime and local publication fence.
pub struct PaperBuildControl {
    pub task_id: String,
    pub(crate) state: std::sync::Mutex<PaperBuildLease>,
    pub(crate) changed: std::sync::Condvar,
}

pub(crate) struct PaperBuildLease {
    pub expires_at_ms: i64,
    pub detached: bool,
    finished: bool,
}

impl PaperBuildControl {
    pub(crate) fn new(task_id: String, expires_at_ms: i64) -> Self {
        Self {
            task_id,
            state: std::sync::Mutex::new(PaperBuildLease {
                expires_at_ms,
                detached: false,
                finished: false,
            }),
            changed: std::sync::Condvar::new(),
        }
    }

    pub fn cancelled(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cancelled()
    }

    /// Wait for detachment or the current expiry, waking when the lease renews.
    pub fn wait_for_cancellation(&self) -> bool {
        let mut lease = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while !lease.finished && !lease.cancelled() {
            let remaining = lease
                .expires_at_ms
                .saturating_sub(super::now_millis())
                .max(0);
            let wait = std::time::Duration::from_millis(remaining as u64);
            (lease, _) = self
                .changed
                .wait_timeout(lease, wait)
                .unwrap_or_else(|e| e.into_inner());
        }
        lease.cancelled()
    }

    /// Wake the waiter after the resident replies, including on transport error.
    pub fn close_wait(&self) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .finished = true;
        self.changed.notify_all();
    }

    /// Serialize only final publication with an accepted detach or renewal.
    pub fn finish<T, E>(
        &self,
        publish: impl FnOnce() -> Result<Option<T>, E>,
    ) -> Result<Option<T>, E> {
        let mut lease = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if lease.cancelled() || lease.finished {
            return Ok(None);
        }
        let result = publish()?;
        lease.finished = result.is_some();
        lease.detached |= result.is_none();
        Ok(result)
    }
}

impl PaperBuildLease {
    fn cancelled(&self) -> bool {
        !self.finished && (self.detached || self.expires_at_ms <= super::now_millis())
    }
}

/// Owner-scoped Overleaf build delegated to the resident execution host.
#[derive(Clone, Debug)]
pub struct PaperBuildExecutionRequest {
    pub owner_user_id: i64,
    pub conversation_id: String,
    pub project_id: String,
    pub mcp_server: String,
    pub main_file: String,
}

pub trait TaskExecutionPort: Send + Sync {
    fn antigravity_turn_ready(&self) -> bool {
        false
    }

    fn opencode_turn_ready(&self) -> bool {
        false
    }

    fn admit_direct_chat(
        &self,
        _request: DirectChatAdmission,
    ) -> Result<Box<dyn DirectChatSettlement>, TaskExecutionFailure> {
        Err(TaskExecutionFailure::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "direct_chat_billing_unavailable",
            "Direct chat billing unavailable",
            "The native wallet owner cannot admit this request.",
        ))
    }

    fn check_paid_timer(
        &self,
        _request: PaidTimerCheckRequest,
    ) -> Result<Value, TaskExecutionFailure> {
        Err(TaskExecutionFailure::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "timer_readiness_unavailable",
            "Timer readiness unavailable",
            "The native model executor is unavailable.",
        ))
    }

    fn mcp_catalog_snapshot(&self, _principal: &AuthContext) -> Option<Vec<Value>> {
        None
    }

    fn mcp_tool_inventory(&self, _principal: &AuthContext) -> Option<McpToolInventory> {
        None
    }

    fn mcp_settings_snapshot(
        &self,
        _principal: &AuthContext,
    ) -> Result<Option<McpSettingsSnapshot>, TaskExecutionFailure> {
        Ok(None)
    }

    fn run_local_paper_build(
        &self,
        _request: &LocalPaperBuildExecutionRequest,
        _control: &PaperBuildControl,
    ) -> Result<Value, TaskExecutionFailure> {
        Err(TaskExecutionFailure::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "paper_runtime_unavailable",
            "Paper build runtime unavailable",
            "The local paper compiler is unavailable.",
        ))
    }

    fn run_paper_build(
        &self,
        _request: &PaperBuildExecutionRequest,
        _control: &PaperBuildControl,
    ) -> Result<Value, TaskExecutionFailure> {
        Err(TaskExecutionFailure::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "paper_runtime_unavailable",
            "Paper build runtime unavailable",
            "The resident paper build owner is unavailable.",
        ))
    }

    fn connect_configured_mcp(
        &self,
        _principal: &AuthContext,
        _server: Option<&str>,
    ) -> Result<Value, TaskExecutionFailure> {
        Err(TaskExecutionFailure::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "mcp_runtime_unavailable",
            "MCP runtime unavailable",
            "The resident MCP owner could not confirm a connection.",
        ))
    }

    fn disconnect_configured_mcp(
        &self,
        _principal: &AuthContext,
        _server: Option<&str>,
    ) -> Result<Value, TaskExecutionFailure> {
        Err(TaskExecutionFailure::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "mcp_runtime_unavailable",
            "MCP runtime unavailable",
            "The resident MCP owner could not confirm disconnection.",
        ))
    }

    fn replace_mcp_tool_filter(
        &self,
        _principal: &AuthContext,
        _server: &str,
        _disabled_tools: &[String],
    ) -> Result<Value, TaskExecutionFailure> {
        Err(TaskExecutionFailure::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "mcp_runtime_unavailable",
            "MCP runtime unavailable",
            "The resident MCP owner could not confirm the tool filter.",
        ))
    }

    fn remove_mcp_server(
        &self,
        _principal: &AuthContext,
        _server: &str,
    ) -> Result<Value, TaskExecutionFailure> {
        Err(TaskExecutionFailure::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "mcp_runtime_unavailable",
            "MCP runtime unavailable",
            "The resident MCP owner could not confirm server removal.",
        ))
    }

    fn refresh_codex_token(&self, _owner: i64, _form: Vec<u8>) -> CodexRefreshFuture<'_> {
        Box::pin(async { Err(StatusCode::SERVICE_UNAVAILABLE) })
    }

    fn codex_device_request(
        &self,
        _owner: i64,
        _request: CodexDeviceRequest,
    ) -> CodexRefreshFuture<'_> {
        Box::pin(async { Err(StatusCode::SERVICE_UNAVAILABLE) })
    }

    fn oauth_token_exchange(
        &self,
        owner: i64,
        request: OAuthTokenExchangeRequest,
    ) -> CodexRefreshFuture<'_> {
        match request {
            OAuthTokenExchangeRequest::CodexForm { form } => {
                self.codex_device_request(owner, CodexDeviceRequest::Exchange { form })
            }
            OAuthTokenExchangeRequest::ClaudeJson { .. } => {
                Box::pin(async { Err(StatusCode::SERVICE_UNAVAILABLE) })
            }
        }
    }

    fn send_codex_text(&self, _request: CodexTextRequest) -> CodexTextFuture<'_> {
        Box::pin(async { Err(StatusCode::SERVICE_UNAVAILABLE) })
    }

    /// Execute one owner-scoped headless text completion through the native
    /// provider wire and shared network authority.
    ///
    /// Returns `Ok(None)` when cancelled cleanly via `request.cancel`.
    fn execute_headless_text(
        &self,
        _owner_user_id: i64,
        _request: HeadlessTextRequest,
    ) -> HeadlessTextFuture<'_> {
        Box::pin(async {
            Err(TaskExecutionFailure::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "headless_text_unavailable",
                "Headless text execution unavailable",
                "The native execution host is unavailable.",
            ))
        })
    }

    fn orchestration_worker_availability(
        &self,
        _owner: i64,
        _role: DurableOrchestrationRole,
    ) -> DurableJobAvailability {
        DurableJobAvailability::Unsupported
    }

    fn draft_research_protocol(
        &self,
        _owner: i64,
        _request: ResearchDraftRequest,
    ) -> Result<String, TaskExecutionFailure> {
        Err(TaskExecutionFailure::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "research_draft_worker_unavailable",
            "Research protocol draft",
            "The native Research protocol model owner is unavailable",
        ))
    }

    fn trading_replay_worker_availability(&self, _owner: i64) -> DurableJobAvailability {
        DurableJobAvailability::Unsupported
    }

    fn research_review_worker_availability(&self, _owner: i64) -> DurableJobAvailability {
        DurableJobAvailability::Unsupported
    }

    fn research_ideate_worker_availability(&self, _owner: i64) -> DurableJobAvailability {
        DurableJobAvailability::Unsupported
    }

    fn survey_worker_availability(&self, _owner: i64, _job_kind: &str) -> DurableJobAvailability {
        DurableJobAvailability::Unsupported
    }

    fn run_project_checker(
        &self,
        _owner: i64,
        _project: &std::path::Path,
        _definition: &Value,
    ) -> Result<Value, TaskExecutionFailure> {
        Err(TaskExecutionFailure::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "project_checker_unavailable",
            "Project checker unavailable",
            "The native project checker service is unavailable.",
        ))
    }

    fn integration_worker_available(&self, _owner: i64) -> bool {
        false
    }

    fn update_project_integration_refs(
        &self,
        _owner: i64,
        _project: &std::path::Path,
        _action: tofu_project::git_lanes_engine::IntegrationRefAction,
    ) -> Result<Value, TaskExecutionFailure> {
        Err(TaskExecutionFailure::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "integration_execution_unavailable",
            "Integration unavailable",
            "The native Git verification service is unavailable.",
        ))
    }

    fn compact_idle_conversation(
        &self,
        _owner: i64,
        _tenant: &str,
        _conversation: &str,
        _document: &Value,
        _billing: Option<&CompactionBilling>,
    ) -> Result<Value, TaskExecutionFailure> {
        Err(TaskExecutionFailure::new(
            StatusCode::CONFLICT,
            "compaction_requires_execution_host",
            "Compaction unavailable",
            "This execution owner cannot run manual conversation compaction.",
        ))
    }

    fn hint_scheduled_compaction(
        &self,
        _owner: i64,
        _tenant: &str,
        _conversation: &str,
        _request: &str,
    ) -> bool {
        false
    }

    fn start_headless_client_task(
        &self,
        _owner: i64,
        _request: &Value,
    ) -> Result<(), TaskExecutionFailure> {
        Err(TaskExecutionFailure::new(
            StatusCode::NOT_IMPLEMENTED,
            "execution_operation_unsupported",
            "Execution operation unsupported",
            "The execution owner cannot start a headless client-tool task.",
        ))
    }

    /// Run a built-in / workspace headless agent turn through the unified
    /// `AgentRunner` (zero duplicate loop, real tool execution, real ATIF/full/summary trajectory).
    fn run_headless_agent(
        &self,
        _owner: i64,
        _request: &HeadlessAgentRunRequest,
    ) -> Result<Value, TaskExecutionFailure> {
        Err(TaskExecutionFailure::new(
            StatusCode::NOT_IMPLEMENTED,
            "execution_operation_unsupported",
            "Execution operation unsupported",
            "The execution owner cannot run a headless built-in agent session.",
        ))
    }

    /// Read the currently held session through the resident execution owner.
    fn swarm_status(
        &self,
        _principal: &AuthContext,
        _task_id: &str,
    ) -> Result<Option<Value>, TaskExecutionFailure> {
        Ok(None)
    }

    /// Confirm the resident owner's signal against a swarm or an exact live agent.
    fn control_swarm(
        &self,
        _principal: &AuthContext,
        _swarm: &str,
        _agent: Option<&str>,
    ) -> Result<Value, TaskExecutionFailure> {
        Err(TaskExecutionFailure::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "execution_host_unavailable",
            "Execution host unavailable",
            "The resident execution owner did not confirm the swarm control.",
        ))
    }

    fn answer_client_tool(
        &self,
        _owner: i64,
        _task: &str,
        _body: &Value,
    ) -> Result<Value, TaskExecutionFailure> {
        Err(TaskExecutionFailure::new(
            StatusCode::NOT_IMPLEMENTED,
            "execution_operation_unsupported",
            "Execution operation unsupported",
            "The execution owner cannot accept client tool results.",
        ))
    }

    fn answer_command_stdin(
        &self,
        _owner: i64,
        _stdin_id: &str,
        _line: Option<&str>,
    ) -> Result<Value, TaskExecutionFailure> {
        Err(TaskExecutionFailure::new(
            StatusCode::NOT_IMPLEMENTED,
            "execution_operation_unsupported",
            "Execution operation unsupported",
            "The execution owner cannot accept command input.",
        ))
    }

    fn answer_human_guidance(
        &self,
        _owner: i64,
        _guidance_id: &str,
        _response: &str,
    ) -> Result<Value, TaskExecutionFailure> {
        Err(TaskExecutionFailure::new(
            StatusCode::NOT_IMPLEMENTED,
            "execution_operation_unsupported",
            "Execution operation unsupported",
            "The execution owner cannot accept human guidance.",
        ))
    }

    fn answer_attended_guidance(
        &self,
        _owner: i64,
        _guidance_id: &str,
        _response: &str,
        _command: &LiveGuidanceCommand,
    ) -> Result<Value, TaskExecutionFailure> {
        Err(TaskExecutionFailure::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "execution_host_unavailable",
            "Execution host unavailable",
            "The execution owner cannot confirm a scoped guidance answer.",
        ))
    }

    /// Stop the current command while keeping the Turn active.
    fn interrupt_task_command(
        &self,
        _owner: i64,
        _task_id: &str,
    ) -> Result<Value, TaskExecutionFailure> {
        Err(TaskExecutionFailure::new(
            StatusCode::NOT_IMPLEMENTED,
            "execution_operation_unsupported",
            "Execution operation unsupported",
            "the execution owner has no native foreground command control",
        ))
    }

    /// Request an exact foreground command handoff and wait for its receipt.
    fn background_task_command(
        &self,
        _owner: i64,
        _task_id: &str,
        _round: u32,
        _call: &str,
    ) -> Result<Value, TaskExecutionFailure> {
        Err(TaskExecutionFailure::new(
            StatusCode::NOT_IMPLEMENTED,
            "execution_operation_unsupported",
            "Execution operation unsupported",
            "the execution owner has no native command handoff",
        ))
    }

    fn background_activity(&self, _owner: i64) -> Result<Value, TaskExecutionFailure> {
        Ok(serde_json::json!({"swarms": [], "backgroundCommands": []}))
    }

    /// Start one task from the parsed `/api/v4/tasks/start` body. The port
    /// returns the v4 `data` payload.
    fn start_task(&self, owner_user_id: i64, body: &Value) -> Result<Value, TaskExecutionFailure>;

    /// Verify an owner's proposed GitHub credential through the resident outbound authority.
    fn prepare_github_account(
        &self,
        _owner: i64,
        _token: &str,
        _plan: &Value,
    ) -> Result<Value, TaskExecutionFailure> {
        Err(TaskExecutionFailure::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "github_unavailable",
            "GitHub unavailable",
            "The resident GitHub account probe is unavailable.",
        ))
    }

    /// Wake the owner's registered outbox executors. The durable queue owns delivery.
    fn wake_channel_outbox(&self, _owner: i64) -> bool {
        false
    }

    /// Push a serialized [`tofu_model_routing::resilience::SupplyObservation`]
    /// into the resident execution engine's live [`SupplyHealthAuthority`].
    fn ingest_supply_health(&self, _owner: i64, _tenant: &str, _observation: &Value) -> bool {
        false
    }

    /// Read the owner's live [`ScopeHealthRecord`] snapshot from the resident
    /// execution engine's [`SupplyHealthAuthority`].
    fn snapshot_supply_health(
        &self,
        _owner: i64,
        _tenant: &str,
        _routing_revision: u64,
    ) -> Option<Vec<Value>> {
        None
    }

    /// Ask the resident execution engine to fail-closed reload
    /// `<config_dir>/model_catalog_overlay.json` into its in-memory routing and
    /// pricing tables so both processes stay synchronized with zero restart.
    fn reload_catalog_overlay(&self, _owner: i64) -> bool {
        false
    }

    /// Abort one task. A `404` lets the route fall back to the durable task
    /// row path; any other error is rendered directly.
    fn abort_task(&self, owner_user_id: i64, task_id: &str) -> Result<Value, TaskExecutionFailure>;

    /// Stop locally registered tasks covered by an acknowledged durable Stop.
    fn abort_conversation_before(
        &self,
        _owner_user_id: i64,
        _conversation_id: &str,
        _stop_at: SystemTime,
    ) -> usize {
        0
    }

    /// Owner-scoped task rows for the list route. An attached registry that
    /// cannot confirm its rows returns a typed failure.
    fn snapshot_tasks(&self, _owner_user_id: i64) -> Result<Vec<Value>, TaskExecutionFailure> {
        Ok(Vec::new())
    }

    /// Drop an owned task from the execution registry after it settles.
    fn remove_task(
        &self,
        _owner_user_id: i64,
        task_id: &str,
    ) -> Result<Value, TaskExecutionFailure> {
        Err(TaskExecutionFailure::not_found(task_id))
    }
}

/// Shared handle stored in `NativeRoutes`.
pub type SharedTaskExecutionPort = Arc<dyn TaskExecutionPort>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::http_client::ResolvedProviderTarget;

    fn sample_target(provider_id: &str, base_url: &str) -> ResolvedProviderTarget {
        ResolvedProviderTarget {
            model_id: "deepseek-v4.1-flash".to_owned(),
            wire_model: "deepseek-v4.1-flash".to_owned(),
            provider_id: provider_id.to_owned(),
            base_url: base_url.to_owned(),
            protocol: "openai".to_owned(),
            api_key: "sk-test".to_owned(),
            extra_headers: Vec::new(),
            paid_chat: None,
        }
    }

    #[test]
    fn headless_text_target_from_resolved_seals_opencode_go_session_header() {
        let go = sample_target("opencode_go", "https://opencode.ai/inference/go/openai/v1");
        let built = HeadlessTextTarget::from_resolved(&go, None, "translate:1:default");
        let session = built
            .extra_headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("x-opencode-session"))
            .map(|(_, v)| v.as_str())
            .expect("opencode_go headless target must carry x-opencode-session");
        assert!(!session.is_empty());

        let legacy_url = sample_target("custom_provider", "https://opencode.ai/zen/go/v1");
        let built_legacy =
            HeadlessTextTarget::from_resolved(&legacy_url, Some("responses"), "paper:report:1:t");
        assert_eq!(built_legacy.protocol, "responses");
        assert!(built_legacy
            .extra_headers
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("x-opencode-session") && !v.trim().is_empty()));

        let non_go = sample_target("openai", "https://api.openai.com/v1");
        let built_non_go = HeadlessTextTarget::from_resolved(&non_go, None, "translate:1:default");
        assert!(built_non_go.extra_headers.is_empty());
    }
}
