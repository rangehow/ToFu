use std::time::SystemTime;

use serde_json::Value;
use tofu_front_host::auth::AuthContext;
use tofu_front_host::routes::execution::McpToolInventory;
use tofu_front_host::routes::execution::{
    CompactionBilling, DurableJobAvailability, DurableOrchestrationRole, LiveGuidanceCommand,
    LocalPaperBuildExecutionRequest, PaperBuildControl, PaperBuildExecutionRequest,
    TaskExecutionFailure, TaskExecutionPort,
};

use super::*;

impl TaskExecutionPort for NativeExecution {
    fn antigravity_turn_ready(&self) -> bool {
        self.antigravity_turn_ready_impl()
    }
    fn opencode_turn_ready(&self) -> bool {
        self.opencode_turn_ready_impl()
    }
    fn run_local_paper_build(
        &self,
        request: &LocalPaperBuildExecutionRequest,
        control: &PaperBuildControl,
    ) -> Result<Value, TaskExecutionFailure> {
        self.run_local_paper_build_impl(request, control)
    }
    fn run_paper_build(
        &self,
        request: &PaperBuildExecutionRequest,
        control: &PaperBuildControl,
    ) -> Result<Value, TaskExecutionFailure> {
        self.run_paper_build_impl(request, control)
    }
    fn admit_direct_chat(
        &self,
        request: tofu_front_host::routes::execution::DirectChatAdmission,
    ) -> Result<
        Box<dyn tofu_front_host::routes::execution::DirectChatSettlement>,
        TaskExecutionFailure,
    > {
        self.admit_direct_chat_impl(request)
    }
    fn check_paid_timer(
        &self,
        request: tofu_front_host::routes::execution::PaidTimerCheckRequest,
    ) -> Result<Value, TaskExecutionFailure> {
        self.check_paid_timer_impl(request)
    }
    fn refresh_codex_token(
        &self,
        owner: i64,
        form: Vec<u8>,
    ) -> tofu_front_host::routes::execution::CodexRefreshFuture<'_> {
        self.refresh_codex_token_impl(owner, form)
    }
    fn codex_device_request(
        &self,
        owner: i64,
        request: tofu_front_host::routes::execution::CodexDeviceRequest,
    ) -> tofu_front_host::routes::execution::CodexRefreshFuture<'_> {
        self.codex_device_request_impl(owner, request)
    }
    fn oauth_token_exchange(
        &self,
        owner: i64,
        request: tofu_front_host::routes::execution::OAuthTokenExchangeRequest,
    ) -> tofu_front_host::routes::execution::CodexRefreshFuture<'_> {
        self.oauth_token_exchange_impl(owner, request)
    }
    fn send_codex_text(
        &self,
        request: tofu_front_host::routes::execution::CodexTextRequest,
    ) -> tofu_front_host::routes::execution::CodexTextFuture<'_> {
        self.send_codex_text_impl(request)
    }
    fn execute_headless_text(
        &self,
        owner_user_id: i64,
        request: tofu_front_host::routes::execution::HeadlessTextRequest,
    ) -> tofu_front_host::routes::execution::HeadlessTextFuture<'_> {
        self.execute_headless_text_impl(owner_user_id, request)
    }
    fn orchestration_worker_availability(
        &self,
        owner: i64,
        role: DurableOrchestrationRole,
    ) -> DurableJobAvailability {
        self.orchestration_worker_availability_impl(owner, role)
    }
    fn draft_research_protocol(
        &self,
        owner: i64,
        request: tofu_front_host::routes::execution::ResearchDraftRequest,
    ) -> Result<String, TaskExecutionFailure> {
        self.draft_research_protocol_impl(owner, request)
    }
    fn mcp_catalog_snapshot(&self, principal: &AuthContext) -> Option<Vec<Value>> {
        self.mcp_catalog_snapshot_impl(principal)
    }
    fn mcp_tool_inventory(&self, principal: &AuthContext) -> Option<McpToolInventory> {
        self.mcp_tool_inventory_impl(principal)
    }
    fn mcp_settings_snapshot(
        &self,
        principal: &AuthContext,
    ) -> Result<Option<tofu_front_host::routes::execution::McpSettingsSnapshot>, TaskExecutionFailure>
    {
        self.mcp_settings_snapshot_impl(principal)
    }
    fn connect_configured_mcp(
        &self,
        principal: &AuthContext,
        server: Option<&str>,
    ) -> Result<Value, TaskExecutionFailure> {
        self.connect_configured_mcp_impl(principal, server)
    }
    fn disconnect_configured_mcp(
        &self,
        principal: &AuthContext,
        server: Option<&str>,
    ) -> Result<Value, TaskExecutionFailure> {
        self.disconnect_configured_mcp_impl(principal, server)
    }
    fn replace_mcp_tool_filter(
        &self,
        principal: &AuthContext,
        server: &str,
        disabled_tools: &[String],
    ) -> Result<Value, TaskExecutionFailure> {
        self.replace_mcp_tool_filter_impl(principal, server, disabled_tools)
    }
    fn remove_mcp_server(
        &self,
        principal: &AuthContext,
        server: &str,
    ) -> Result<Value, TaskExecutionFailure> {
        self.remove_mcp_server_impl(principal, server)
    }
    fn trading_replay_worker_availability(&self, owner: i64) -> DurableJobAvailability {
        self.trading_replay_worker_availability_impl(owner)
    }
    fn research_review_worker_availability(&self, owner: i64) -> DurableJobAvailability {
        self.research_review_worker_availability_impl(owner)
    }
    fn research_ideate_worker_availability(&self, owner: i64) -> DurableJobAvailability {
        self.research_ideate_worker_availability_impl(owner)
    }
    fn survey_worker_availability(&self, owner: i64, job_kind: &str) -> DurableJobAvailability {
        self.survey_worker_availability_impl(owner, job_kind)
    }
    fn run_project_checker(
        &self,
        owner: i64,
        project: &std::path::Path,
        definition: &Value,
    ) -> Result<Value, TaskExecutionFailure> {
        self.run_project_checker_impl(owner, project, definition)
    }
    fn integration_worker_available(&self, owner: i64) -> bool {
        self.integration_worker_available_impl(owner)
    }
    fn update_project_integration_refs(
        &self,
        owner: i64,
        project: &std::path::Path,
        action: tofu_project::git_lanes_engine::IntegrationRefAction,
    ) -> Result<Value, TaskExecutionFailure> {
        self.update_project_integration_refs_impl(owner, project, action)
    }
    fn compact_idle_conversation(
        &self,
        owner: i64,
        tenant: &str,
        conversation: &str,
        document: &Value,
        billing: Option<&CompactionBilling>,
    ) -> Result<Value, TaskExecutionFailure> {
        self.compact_idle_conversation_impl(owner, tenant, conversation, document, billing)
    }
    fn hint_scheduled_compaction(
        &self,
        owner: i64,
        tenant: &str,
        conversation: &str,
        request: &str,
    ) -> bool {
        self.hint_scheduled_compaction_impl(owner, tenant, conversation, request)
    }
    fn swarm_status(
        &self,
        principal: &AuthContext,
        task_id: &str,
    ) -> Result<Option<Value>, TaskExecutionFailure> {
        self.swarm_status_impl(principal, task_id)
    }
    fn control_swarm(
        &self,
        principal: &AuthContext,
        swarm: &str,
        agent: Option<&str>,
    ) -> Result<Value, TaskExecutionFailure> {
        self.control_swarm_impl(principal, swarm, agent)
    }
    fn start_headless_client_task(
        &self,
        owner: i64,
        request: &Value,
    ) -> Result<(), TaskExecutionFailure> {
        self.start_headless_client_task_impl(owner, request)
    }
    fn run_headless_agent(
        &self,
        owner: i64,
        request: &tofu_front_host::routes::execution::HeadlessAgentRunRequest,
    ) -> Result<Value, TaskExecutionFailure> {
        self.run_headless_agent_impl(owner, request)
    }
    fn answer_client_tool(
        &self,
        owner: i64,
        task: &str,
        body: &Value,
    ) -> Result<Value, TaskExecutionFailure> {
        self.answer_client_tool_impl(owner, task, body)
    }
    fn answer_command_stdin(
        &self,
        owner: i64,
        stdin_id: &str,
        line: Option<&str>,
    ) -> Result<Value, TaskExecutionFailure> {
        self.answer_command_stdin_impl(owner, stdin_id, line)
    }
    fn answer_human_guidance(
        &self,
        owner: i64,
        guidance_id: &str,
        response: &str,
    ) -> Result<Value, TaskExecutionFailure> {
        self.answer_human_guidance_impl(owner, guidance_id, response)
    }
    fn answer_attended_guidance(
        &self,
        owner: i64,
        guidance_id: &str,
        response: &str,
        command: &LiveGuidanceCommand,
    ) -> Result<Value, TaskExecutionFailure> {
        self.answer_attended_guidance_impl(owner, guidance_id, response, command)
    }
    fn background_task_command(
        &self,
        owner: i64,
        task_id: &str,
        round: u32,
        call: &str,
    ) -> Result<Value, TaskExecutionFailure> {
        self.background_task_command_impl(owner, task_id, round, call)
    }
    fn background_activity(&self, owner: i64) -> Result<Value, TaskExecutionFailure> {
        self.background_activity_impl(owner)
    }
    fn interrupt_task_command(
        &self,
        owner_user_id: i64,
        task_id: &str,
    ) -> Result<Value, TaskExecutionFailure> {
        self.interrupt_task_command_impl(owner_user_id, task_id)
    }
    fn start_task(&self, owner_user_id: i64, body: &Value) -> Result<Value, TaskExecutionFailure> {
        self.start_task_impl(owner_user_id, body)
    }
    fn prepare_github_account(
        &self,
        owner: i64,
        token: &str,
        plan: &Value,
    ) -> Result<Value, TaskExecutionFailure> {
        self.prepare_github_account_impl(owner, token, plan)
    }
    fn wake_channel_outbox(&self, owner: i64) -> bool {
        self.wake_channel_outbox_impl(owner)
    }
    fn ingest_supply_health(&self, owner: i64, tenant: &str, observation: &Value) -> bool {
        self.ingest_supply_health_impl(owner, tenant, observation)
    }
    fn snapshot_supply_health(
        &self,
        owner: i64,
        tenant: &str,
        routing_revision: u64,
    ) -> Option<Vec<Value>> {
        self.snapshot_supply_health_impl(owner, tenant, routing_revision)
    }
    fn reload_catalog_overlay(&self, owner: i64) -> bool {
        self.reload_catalog_overlay_impl(owner)
    }
    fn abort_conversation_before(
        &self,
        owner_user_id: i64,
        conversation_id: &str,
        stop_at: SystemTime,
    ) -> usize {
        self.abort_conversation_before_impl(owner_user_id, conversation_id, stop_at)
    }
    fn abort_task(&self, owner_user_id: i64, task_id: &str) -> Result<Value, TaskExecutionFailure> {
        self.abort_task_impl(owner_user_id, task_id)
    }
    fn snapshot_tasks(&self, owner_user_id: i64) -> Result<Vec<Value>, TaskExecutionFailure> {
        self.snapshot_tasks_impl(owner_user_id)
    }
    fn remove_task(
        &self,
        owner_user_id: i64,
        task_id: &str,
    ) -> Result<Value, TaskExecutionFailure> {
        self.remove_task_impl(owner_user_id, task_id)
    }
}
