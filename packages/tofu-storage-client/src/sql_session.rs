//! Authenticated SQL Sidecar transport for the shared typed storage client.
//! Only operations with verified owner scope and replay semantics are sent.

mod automation;
mod environments;
mod trading;

use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tofu_contracts::coordinator_board;
use tofu_contracts::coordinator_deadline;
use tofu_contracts::coordinator_report;
use tofu_contracts::live_guidance::{
    SQLITE_COORDINATOR_CAPABILITY, SQLITE_COORDINATOR_SCOPE, SQLITE_MANAGED_CAPABILITY,
    SQLITE_MANAGED_SCOPE,
};
use tofu_contracts::pending_guidance::{SQLITE_MANAGED_LATE_CAPABILITY, SQLITE_MANAGED_LATE_SCOPE};
use tofu_contracts::router_report_notice;

use crate::client::{unix_ms_after, ClientConfig, SessionConnector};

use crate::session::{
    connect, idle_socket, SessionTransport, TransportError, TransportResult, WireResponse,
};
use crate::{Cancellation, StorageError, StorageResult};

const COMPACTION_RESPONSE_NAMESPACE: &str = "conversation.manual_compaction.response.v1";
const COMPACTION_REQUEST_PREFIX: &str = "manual-compact-";
const SCHEDULED_COMPACTION_NAMESPACE: &str = "conversation.working_view_compaction.v1";

fn wire_contract() -> &'static (String, usize) {
    static CONTRACT: OnceLock<(String, usize)> = OnceLock::new();
    CONTRACT.get_or_init(|| {
        let document: Value =
            serde_json::from_str(include_str!("../../../contracts/storage_v1_rpc.json"))
                .expect("SQL Sidecar contract is valid JSON");
        let protocol = document["protocol"]
            .as_str()
            .expect("Sidecar protocol")
            .into();
        let maximum = document["maximumFrameBytes"]
            .as_u64()
            .expect("Sidecar frame bound") as usize;
        (protocol, maximum)
    })
}

pub(crate) fn protocol() -> &'static str {
    &wire_contract().0
}

pub(crate) struct SqlConnector {
    host: String,
    port: u16,
    token: Arc<str>,
    owner: u64,
    backend: &'static str,
    capabilities: crate::semantics::StorageCapabilities,
}

impl SqlConnector {
    pub(crate) fn new(config: &ClientConfig) -> StorageResult<Self> {
        let token = std::str::from_utf8(&config.secret).map_err(|_| {
            StorageError::new("database_protocol_error", "SQL Sidecar token must be UTF-8")
        })?;
        // storage.v1 authenticates the selected authority, not a tenant
        // session. Its current scoped operation set cannot enforce v2 tenant
        // claims, so a tenant-bound connection cannot use this bridge.
        if config.tenant_id.is_some() {
            return Err(StorageError::new(
                "database_unsupported",
                "Tenant-scoped SQL Sidecar sessions are unavailable",
            ));
        }
        Ok(Self {
            host: config.host.clone(),
            port: config.port,
            token: Arc::from(token),
            owner: config.owner_id,
            backend: config.backend.name(),
            capabilities: config.capabilities(),
        })
    }
}

impl SessionConnector for SqlConnector {
    fn open(
        &self,
        timeout: Duration,
        cancellation: Option<&Cancellation>,
    ) -> TransportResult<Box<dyn SessionTransport>> {
        let stream = connect(&self.host, self.port, timeout)?;
        stream.set_nodelay(true)?;
        let reader = std::io::BufReader::new(stream.try_clone()?);
        let mut session = SqlSession {
            stream,
            reader,
            last_timeout_nanos: 0,
            token: self.token.clone(),
            owner: self.owner,
            capabilities: self.capabilities,
            reusable: false,
            worker_owner_scope: false,
            native_swarm: false,
            swarm_status_reads: false,
            project_integration: false,
            assignment_publication: false,
            coordinator_report_publication: false,
            coordinator_board_write: false,
            coordinator_deadline_delivery: false,
            coordinator_deadline_recovery: false,
            coordinator_live_guidance: false,
            managed_live_guidance: false,
            managed_late_guidance: false,
            router_report_notice: false,
            automation_execution: false,
            turn_event_owner_scope: false,
            settled_turn_edit: false,
            conversation_attempt_bounds: false,
            conversation_attempt_events: false,
            conversation_attempt_round_receipts: false,
            conversation_attempt_timing_list: false,
            consultation_dispatch: false,
            manual_compaction: false,
            billing_read: false,
            wallet_ledger_read: false,
            admin_user_read: false,
            admin_user_directory: false,
            admin_user_patch: false,
            admin_user_key_mint: false,
            operator_keys: false,
            admin_user_create: false,
            password_session: false,
            desktop_pairing: false,
            desktop_device_waits: false,
            desktop_device_wait_registration: false,
            desktop_device_wait_delivery: false,
            desktop_connection_observation: false,
            desktop_confirmation: false,
            desktop_defaults: false,
            desktop_replacement: false,
            orchestration_role_admission: false,
            orchestration_role_execution: false,
            blocking_chat_completion: false,
            blocking_chat_events: false,
            chat_stream_checkpoint: false,
            chat_stream_stop: false,
            free_agent_checkpoint: false,
            headless_client_tools: false,
            orchestration_role_chain: false,
            orchestration_first_edge_branch: false,
            orchestration_checklist_role: false,
            orchestration_first_edge_checklist: false,
            orchestration_control_recovery: false,
            orchestration_human_gate: false,
            orchestration_human_gate_open: false,
        };
        session.set_timeout(timeout)?;
        let _binding = cancellation
            .map(|cancel| session.stream.try_clone().map(|stream| cancel.bind(stream)))
            .transpose()?;
        let response =
            session.request("system.health", &Map::new(), None, unix_ms_after(timeout))?;
        if response.status != 0 {
            return Err(TransportError::Wire {
                code: response
                    .error_code
                    .unwrap_or_else(|| "database_protocol_error".into()),
                message: response
                    .error_message
                    .unwrap_or_else(|| "SQL Sidecar authentication failed".into()),
                retryable: response.retryable,
            });
        }
        let health = response
            .payload_value
            .as_ref()
            .ok_or_else(|| TransportError::Protocol("Missing SQL Sidecar health reply".into()))?;
        if health["backend"] != self.backend || health["protocol"] != protocol() {
            return Err(TransportError::Protocol(
                "SQL Sidecar backend does not match connection document".into(),
            ));
        }
        let native_exec = self.capabilities.supports_native_execution;
        session.worker_owner_scope = health["ownerScopedWorkerClaims"] == 1;
        session.native_swarm = native_exec
            && session.worker_owner_scope
            && health[tofu_contracts::swarm_native_dispatch::SQLITE_CAPABILITY] == 1;
        session.swarm_status_reads = native_exec && health["ownerScopedSwarmStatus"] == 1;
        session.project_integration =
            session.worker_owner_scope && health["ownerScopedProjectIntegration"] == 1;
        session.assignment_publication =
            session.worker_owner_scope && health["ownerScopedAssignmentPublication"] == 1;
        session.coordinator_report_publication = native_exec
            && session.worker_owner_scope
            && health[coordinator_report::PUBLICATION_CAPABILITY] == 1;
        session.coordinator_board_write =
            native_exec && session.worker_owner_scope && health[coordinator_board::CAPABILITY] == 1;
        session.coordinator_deadline_delivery = native_exec
            && session.worker_owner_scope
            && health[coordinator_deadline::CAPABILITY] == 1;
        session.coordinator_deadline_recovery = native_exec
            && session.worker_owner_scope
            && health[coordinator_deadline::RECOVERY_CAPABILITY] == 1;
        session.coordinator_live_guidance =
            native_exec && session.worker_owner_scope && health[SQLITE_COORDINATOR_CAPABILITY] == 1;
        session.managed_live_guidance =
            native_exec && session.worker_owner_scope && health[SQLITE_MANAGED_CAPABILITY] == 1;
        session.managed_late_guidance = native_exec
            && session.worker_owner_scope
            && health[SQLITE_MANAGED_LATE_CAPABILITY] == 1;
        session.router_report_notice = native_exec
            && session.worker_owner_scope
            && health[router_report_notice::CAPABILITY] == 1;
        session.turn_event_owner_scope =
            session.worker_owner_scope && health["ownerScopedTurnEvents"] == 1;
        session.settled_turn_edit = native_exec
            && session.worker_owner_scope
            && health[tofu_contracts::conversation_dispatch::OWNER_SCOPED_SETTLED_EDIT_CAPABILITY]
                == 1;
        session.automation_execution =
            native_exec && session.turn_event_owner_scope && health[automation::CAPABILITY] == 1;
        session.conversation_attempt_bounds =
            native_exec && health["ownerScopedConversationAttemptBounds"] == 1;
        session.conversation_attempt_events =
            native_exec && health["ownerScopedConversationAttemptEvents"] == 1;
        session.conversation_attempt_round_receipts =
            native_exec && health["ownerScopedConversationAttemptRoundReceipts"] == 1;
        session.conversation_attempt_timing_list =
            native_exec && health["ownerScopedConversationAttemptTimingList"] == 1;
        session.consultation_dispatch = native_exec
            && session.turn_event_owner_scope
            && health["ownerScopedProjectConsultationDispatch"] == 1;
        session.billing_read =
            native_exec && health[tofu_contracts::account_read::BILLING_HEALTH_FIELD] == 1;
        session.wallet_ledger_read =
            native_exec && health[tofu_contracts::account_read::WALLET_LEDGER_HEALTH_FIELD] == 1;
        session.admin_user_read =
            native_exec && health[tofu_contracts::account_read::ADMIN_USER_HEALTH_FIELD] == 1;
        session.admin_user_directory =
            native_exec && health[tofu_contracts::account_read::ADMIN_DIRECTORY_HEALTH_FIELD] == 1;
        session.admin_user_patch = native_exec
            && health[tofu_contracts::account_patch::ADMIN_USER_PATCH_HEALTH_FIELD] == 1;
        session.admin_user_key_mint = native_exec
            && health[tofu_contracts::account_patch::ADMIN_USER_KEY_MINT_HEALTH_FIELD] == 1;
        session.operator_keys =
            native_exec && health[tofu_contracts::account_patch::OPERATOR_KEY_HEALTH_FIELD] == 1;
        session.admin_user_create = native_exec
            && health[tofu_contracts::account_patch::ADMIN_USER_CREATE_HEALTH_FIELD] == 1;
        session.password_session =
            native_exec && health[tofu_contracts::password_session::HEALTH_FIELD] == 1;
        session.manual_compaction = native_exec && health["ownerScopedManualCompaction"] == 1;
        session.desktop_pairing = native_exec && health["ownerScopedDesktopPairing"] == 1;
        session.desktop_device_waits = native_exec && health["ownerScopedDesktopDeviceWaits"] == 1;
        session.desktop_device_wait_registration =
            native_exec && health["ownerScopedDesktopDeviceWaitRegistration"] == 1;
        session.desktop_device_wait_delivery =
            native_exec && health["ownerScopedDesktopDeviceWaitDelivery"] == 1;
        session.desktop_connection_observation =
            native_exec && health["ownerScopedDesktopConnectionObservation"] == 1;
        session.desktop_confirmation =
            session.desktop_pairing && health["ownerScopedDesktopConfirmation"] == 1;
        session.desktop_defaults =
            session.desktop_confirmation && health["ownerScopedDesktopDefaults"] == 1;
        session.desktop_replacement =
            session.desktop_confirmation && health["ownerScopedDesktopReplacement"] == 1;
        session.orchestration_role_admission = native_exec
            && session.worker_owner_scope
            && health["ownerScopedOrchestrationRoleAdmission"] == 1;
        session.blocking_chat_completion =
            native_exec && health[tofu_contracts::headless_completion_sqlite::CAPABILITY] == 1;
        session.blocking_chat_events = session.blocking_chat_completion
            && health[tofu_contracts::headless_completion_sqlite::EVENTS_CAPABILITY] == 1;
        session.chat_stream_checkpoint = session.blocking_chat_events
            && health[tofu_contracts::headless_completion_sqlite::STREAM_CAPABILITY] == 1;
        session.chat_stream_stop = session.chat_stream_checkpoint
            && health[tofu_contracts::headless_completion_sqlite::STOP_CAPABILITY] == 1;
        session.free_agent_checkpoint = session.blocking_chat_events
            && health[tofu_contracts::headless_completion_sqlite::FREE_AGENT_CAPABILITY] == 1;
        session.headless_client_tools = session.blocking_chat_events
            && health[tofu_contracts::headless_client_sqlite::CAPABILITY] == 1;
        session.orchestration_role_execution = session.orchestration_role_admission
            && health["ownerScopedOrchestrationRoleExecution"] == 1;
        session.orchestration_role_chain = session.orchestration_role_execution
            && health["ownerScopedOrchestrationRoleChain"] == 1;
        session.orchestration_first_edge_branch = session.orchestration_role_chain
            && health["ownerScopedOrchestrationFirstEdgeBranch"] == 1;
        session.orchestration_checklist_role = session.orchestration_role_chain
            && health["ownerScopedOrchestrationChecklistRole"] == 1;
        session.orchestration_first_edge_checklist = session.orchestration_first_edge_branch
            && session.orchestration_checklist_role
            && health["ownerScopedOrchestrationFirstEdgeChecklist"] == 1;
        session.orchestration_control_recovery = session.orchestration_role_execution
            && health["ownerScopedOrchestrationControlRecovery"] == 1;
        session.orchestration_human_gate = session.orchestration_role_execution
            && health["ownerScopedOrchestrationHumanGate"] == 1;
        session.orchestration_human_gate_open = session.orchestration_human_gate
            && health["ownerScopedOrchestrationHumanGateOpen"] == 1;
        Ok(Box::new(session))
    }
}

struct SqlSession {
    stream: TcpStream,
    reader: std::io::BufReader<TcpStream>,
    last_timeout_nanos: u64,
    token: Arc<str>,
    owner: u64,
    capabilities: crate::semantics::StorageCapabilities,
    reusable: bool,
    worker_owner_scope: bool,
    native_swarm: bool,
    swarm_status_reads: bool,
    project_integration: bool,
    assignment_publication: bool,
    coordinator_report_publication: bool,
    coordinator_board_write: bool,
    coordinator_deadline_delivery: bool,
    coordinator_deadline_recovery: bool,
    coordinator_live_guidance: bool,
    managed_live_guidance: bool,
    managed_late_guidance: bool,
    router_report_notice: bool,
    automation_execution: bool,
    turn_event_owner_scope: bool,
    settled_turn_edit: bool,
    conversation_attempt_bounds: bool,
    conversation_attempt_events: bool,
    conversation_attempt_round_receipts: bool,
    conversation_attempt_timing_list: bool,
    consultation_dispatch: bool,
    manual_compaction: bool,
    billing_read: bool,
    wallet_ledger_read: bool,
    admin_user_read: bool,
    admin_user_directory: bool,
    admin_user_patch: bool,
    admin_user_key_mint: bool,
    operator_keys: bool,
    admin_user_create: bool,
    password_session: bool,
    desktop_pairing: bool,
    desktop_device_waits: bool,
    desktop_device_wait_registration: bool,
    desktop_device_wait_delivery: bool,
    desktop_connection_observation: bool,
    desktop_confirmation: bool,
    desktop_defaults: bool,
    desktop_replacement: bool,
    orchestration_role_admission: bool,
    orchestration_role_execution: bool,
    blocking_chat_completion: bool,
    blocking_chat_events: bool,
    chat_stream_checkpoint: bool,
    chat_stream_stop: bool,
    free_agent_checkpoint: bool,
    headless_client_tools: bool,
    orchestration_role_chain: bool,
    orchestration_first_edge_branch: bool,
    orchestration_checklist_role: bool,
    orchestration_first_edge_checklist: bool,
    orchestration_control_recovery: bool,
    orchestration_human_gate: bool,
    orchestration_human_gate_open: bool,
}

fn refusal(code: &str, message: &'static str) -> WireResponse {
    WireResponse {
        status: 1,
        payload: Vec::new(),
        payload_value: None,
        error_code: Some(code.into()),
        error_message: Some(message.into()),
        retryable: false,
    }
}

fn paper_library_read(operation: &str) -> bool {
    matches!(
        operation,
        "paper.library.list"
            | "paper.library.summaries"
            | "paper.library.get"
            | "paper.library.reader"
            | "paper.library.inputs"
    )
}

fn paper_cache_read(operation: &str) -> bool {
    matches!(
        operation,
        "paper.report.reopen"
            | "paper.library.identity"
            | "paper.podcast.get"
            | "paper.document.resolve"
            | "paper.document.get"
    )
}

fn paper_library_or_document_write(operation: &str) -> bool {
    matches!(
        operation,
        "paper.library.put"
            | "paper.library.delete"
            | "paper.document.register"
            | "paper.document.reading"
    )
}

fn paper_podcast_write(operation: &str) -> bool {
    operation == "paper.podcast.upsert"
}

fn conversation_lifecycle_write(operation: &str) -> bool {
    matches!(
        operation,
        "conversation.delete"
            | "conversation.restore"
            | "conversation.clone"
            | "conversation.metadata.update"
            | "conversation.settings.update"
    )
}

fn requires_specialized_or_unscoped_transport(operation: &str) -> bool {
    operation.starts_with("automation.")
        || matches!(
            operation,
            // Capability-gated operations handled above; must not bypass version gates.
            "tenant.user.get"
                | "billing.wallet.get"
                | "billing.ledger.find"
                | "billing.wallet.apply"
                | "billing.wallet.settle"
                | "turn.compact"
                | "turn.event.record"
                | "turn.event.record_batch"
                | "model_continuation.get"
                | "turn.context.read"
                | "worker_job.active.list"
                | "worker_job.claim_horizon"
                | "worker_job.claim_state"
                | "worker_job.enqueue"
                | "worker_job.claim_next"
                | "worker_job.defer"
                | "worker_job.heartbeat"
                | "worker_job.request_cancel"
                | "worker_job.complete"
                | "turn.attempt.start"
                // Shared KV / plugin tables require namespace/manifest proofs above.
                | "record.list"
                | "record.put"
                | "record.delete"
                | "record.device_policy_commit"
                | "plugin.register"
                | "plugin.manifest.get"
                // Account, credential, and billing operations require explicit scopes/proofs.
                | "credential.update"
                | "credential.authenticate"
                | "credential.identify"
                | "credential.create_if_owner_empty"
                | "tenant.user.create"
                | "tenant.user.list"
                | "tenant.user.patch"
                | "tenant.user.authentication"
                | "tenant.user.record_login"
                | "tenant.user.set_role"
                | "tenant.user.set_status"
                | "billing.ledger.append"
                | "billing.ledger.list"
                | "billing.ledger.recompute"
                | "billing.payment.bind"
                | "billing.payment.find"
                | "billing.payment.list"
                | "billing.payment.record"
                | "billing.payment.settle"
                | "billing.redeem_code.apply"
                | "billing.redeem_codes.list"
                | "billing.redeem_codes.mint"
                | "billing.reserve.stale"
                // Operations with explicit field/CAS/owner-control gates above.
                | "scheduler.task.delete"
                | "scheduler.task.update"
                | "timer.create"
                | "timer.poll.commit"
                | "timer.update"
                | "turn.attempt.create"
                | "turn.projection.update"
                | "turn.resume.plan.read"
                | "turn.timing_trace.list"
                | "event.append"
                | "event.append_batch"
                | "event.bounds"
                | "event.inspector_summary"
                | "event.list"
                | "event.latest"
                | "event.prune"
                | "task_results.checkpoint"
                | "task_results.abort"
                | "task_results.abort_requested"
                | "task_results.replay_get"
                | "task_results.summary_list"
                | "task_results.headless_replay_page"
                | "task_results.recover_running"
                | "task_results.recovery_pending"
                | "orchestration.run.create"
                | "orchestration.run.get"
                | "orchestration.run.list"
                | "orchestration.run.update_status"
                | "orchestration.event.page"
                | "orchestration.event.project"
                | "swarm.session.save"
                | "swarm.session.get"
                | "swarm.agents.page"
                | "integration.workspace.submit"
                | "integration.workspace.retry"
                | "integration.workspace.claim_next"
                | "knowledge.settings.patch"
                | "knowledge.asset.claim"
                | "knowledge.asset.update"
                | "knowledge.document.replace"
                | "knowledge.document.patch"
                | "queue.list"
                | "queue.enqueue"
                | "daily_cost.latest"
                | "conversation.diagnostic"
                // Global or cross-owner SQL handlers without a per-owner predicate in SQL.
                | "artifact.delete"
                | "artifact.pin"
                | "artifact.versions"
                | "command.receipt.prune"
                | "conversation.trash.prune"
                | "integration.workspace.delivery_action_page"
                | "integration.workspace.delivery_page"
                | "integration.workspace.get_integrating"
                | "integration.workspace.peek_ready"
                | "integration.workspace.mark_failed"
                | "integration.workspace.mark_merged"
                | "integration.workspace.quarantine"
                | "integration.workspace.requeue"
                | "knowledge.enrichment.owners"
                | "log_aggregate.flush"
                | "log_aggregate.query"
                | "orchestration.run.retire_interrupted_all"
                | "paper.podcast.mark_interrupted"
                | "project_brain.cutover"
                | "project_brain.cutover.status"
                | "project_brain.recovery.snapshot"
                | "queue.autopilot.list_all"
                | "queue.conversations.list_all"
                | "queue.reap"
                | "rate_limit.record_and_check"
                | "scheduler.task.list_all"
                | "swarm.agent.append"
                | "swarm.agent.checkpoint.mark"
                | "swarm.agent.save"
                | "swarm.agent.state.get"
                | "swarm.agents.acknowledge_results"
                | "swarm.agents.mark_delivered"
                | "swarm.resumable.list"
                | "swarm.session.delete"
                | "swarm.session.delete_exact"
                | "swarm.session.lifecycle.get"
                | "swarm.session.quarantine_ownerless"
                | "swarm.session.terminate"
                | "timer.active.list_all"
                | "tool_result_artifact.prune"
                | "turn.attempt.dispatchable.list"
                | "turn.cleanup"
                | "turn.events.prune"
                | "turn.recover"
                | "turn.search.backfill"
                | "turn.sync.prune"
        )
}

fn supported_kind(
    operation: &str,
    worker_owner_scope: bool,
    turn_event_owner_scope: bool,
    manual_compaction: bool,
) -> Option<&'static str> {
    use tofu_contracts::generated_storage_operations::{storage_operation, StorageOperationKind};

    match operation {
        "tenant.user.get" | "billing.wallet.get" | "billing.ledger.find" if manual_compaction => {
            Some("query")
        }
        "billing.wallet.apply" | "billing.wallet.settle" | "record.put" | "turn.compact"
            if manual_compaction =>
        {
            Some("command")
        }
        "turn.event.record" | "turn.event.record_batch" if turn_event_owner_scope => {
            Some("command")
        }
        "model_continuation.get" | "turn.context.read" if turn_event_owner_scope => Some("query"),
        "worker_job.active.list" | "worker_job.claim_horizon" | "worker_job.claim_state"
            if worker_owner_scope =>
        {
            Some("query")
        }
        "worker_job.enqueue"
        | "worker_job.claim_next"
        | "worker_job.defer"
        | "worker_job.heartbeat"
        | "worker_job.request_cancel"
        | "worker_job.complete"
        | "turn.attempt.start"
            if worker_owner_scope =>
        {
            Some("command")
        }
        "system.health" => Some("health"),
        "system.metrics" => Some("metrics"),
        "system.backup" => Some("command"),
        "system.integrity_check" | "system.preflight" | "system.baseline" => Some("maintenance"),
        "record.get" => Some("query"),
        _ => {
            if tofu_contracts::storage_protocol::native_only_storage_operation(operation).is_some()
                || requires_specialized_or_unscoped_transport(operation)
            {
                return None;
            }
            storage_operation(operation).map(|meta| match meta.kind {
                StorageOperationKind::Query => "query",
                StorageOperationKind::Command => "command",
                StorageOperationKind::Maintenance => "maintenance",
            })
        }
    }
}

fn ordinary_checkpoint_attempt(owner: u64, payload: &Map<String, Value>) -> bool {
    let (Some(config), Some(principal)) =
        (payload.get("config"), payload.get("dispatch_principal"))
    else {
        return false;
    };
    let identity = &config["_conversationExecutionIdentity"];
    let workspace = &config["_conversationWorkspace"];
    let Some(path) = workspace["path"].as_str().filter(|path| !path.is_empty()) else {
        return false;
    };
    let Some(conversation) = payload
        .get("conversation_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
    else {
        return false;
    };
    payload.get("user_id").and_then(Value::as_u64) == Some(owner)
        && payload.get("dispatch_mode").and_then(Value::as_str) == Some("conversation_executor")
        && payload.get("resume_anchor").is_some_and(Value::is_object)
        && identity["version"] == 1
        && identity["attended"] == true
        && identity["principal"] == *principal
        && principal["kind"] == "user"
        && principal["owner_user_id"].as_u64() == Some(owner)
        && principal["tenant_id"].is_null()
        && *workspace
            == json!({
                "version":1, "kind":"managed", "ownerUserId":owner, "conversationId":conversation, "path":path,
            })
        && config["projectPath"] == path
        && config["projectPaths"] == json!([path])
        && config["readOnlyPaths"] == json!([])
        && [
            coordinator_report::ATTEMPT_SCOPE,
            "_projectDispatchAdmission",
            "tools",
            "_explicitToolSchemas",
            "providerRoute",
            "externalRuntime",
            "workspace",
            "workingDir",
            "working_dir",
        ]
        .iter()
        .all(|key| config.get(*key).is_none())
}

fn coordinator_checkpoint_attempt(owner: u64, payload: &Map<String, Value>) -> bool {
    payload
        .get("config")
        .and_then(|config| config.get(coordinator_report::ATTEMPT_SCOPE))
        .and_then(|scope| {
            serde_json::from_value::<coordinator_report::ReportScope>(scope.clone()).ok()
        })
        .is_some_and(|scope| {
            scope.owner == owner
                && scope.binding_revision > 0
                && payload.get("conversation_id").and_then(Value::as_str)
                    == Some(scope.coordinator_id.as_str())
        })
}

fn owned_settled_projection_edit(owner: u64, payload: &Map<String, Value>) -> bool {
    payload.len() == 6
        && payload.get("user_id").and_then(Value::as_u64) == Some(owner)
        && [("conversation_id", 256), ("turn_id", 128)]
            .into_iter()
            .all(|(key, max_chars)| {
                payload
                    .get(key)
                    .and_then(Value::as_str)
                    .is_some_and(|id| !id.trim().is_empty() && id.chars().count() <= max_chars)
            })
        && payload
            .get("expected_projection_revision")
            .and_then(Value::as_i64)
            .is_some_and(|revision| revision >= 0)
        && payload.get("projection").is_some_and(Value::is_object)
        && payload.get("preserve_activity") == Some(&Value::Bool(false))
}

fn attended_live_guidance(owner: u64, payload: &Map<String, Value>) -> bool {
    let Some(answer) = payload
        .get("human_guidance_answer")
        .and_then(Value::as_object)
    else {
        return false;
    };
    payload.len() == 5
        && payload.get("user_id").and_then(Value::as_u64) == Some(owner)
        && ["conversation_id", "turn_id"].into_iter().all(|key| {
            payload
                .get(key)
                .and_then(Value::as_str)
                .is_some_and(|id| !id.is_empty())
        })
        && answer.len() == 5
        && ["guidanceId", "response", "commandId", "expectedAttemptId"]
            .into_iter()
            .all(|key| {
                answer
                    .get(key)
                    .and_then(Value::as_str)
                    .is_some_and(|value| !value.is_empty())
            })
        && payload
            .get("expected_projection_revision")
            .and_then(Value::as_u64)
            .is_some_and(|revision| {
                answer
                    .get("expectedProjectionRevision")
                    .and_then(Value::as_u64)
                    == Some(revision)
            })
}

fn background_receipt_kind(
    owner: u64,
    operation: &str,
    payload: &Map<String, Value>,
    command_id: Option<&str>,
) -> Option<&'static str> {
    if payload.get("user_id").and_then(Value::as_u64) != Some(owner)
        || payload.get("tenant_id").is_some_and(|tenant| tenant != "")
        || !payload
            .get("conv_id")
            .and_then(Value::as_str)
            .is_some_and(|conversation| !conversation.trim().is_empty())
    {
        return None;
    }
    match operation {
        "queue.list" if payload.get("mode").and_then(Value::as_str) == Some("background_page") => {
            Some("query")
        }
        "queue.enqueue" => {
            let queue_id = payload.get("queue_id")?.as_str()?;
            let background_id = queue_id.strip_prefix("background:")?;
            let suffix = background_id.strip_prefix("bg_")?;
            let message = payload.get("message")?.as_object()?;
            let completion = message.get("_backgroundCommandCompletion")?.as_object()?;
            (command_id == Some(queue_id)
                && suffix.len() == 12
                && suffix
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
                && payload.get("kind").and_then(Value::as_str) == Some("background_receipt")
                && message.get("_backgroundCommand").and_then(Value::as_str) == Some(background_id)
                && completion.get("commandId").and_then(Value::as_str) == Some(background_id)
                && completion.get("status").and_then(Value::as_str) == Some("completed"))
            .then_some("command")
        }
        _ => None,
    }
}

const PROJECT_MAILBOX_NAMESPACE: &str = "project.conversation_messages.v1";

fn project_mailbox_transport(
    owner: u64,
    operation: &str,
    payload: &Map<String, Value>,
) -> Option<&'static str> {
    let raw = payload.get("project_mailbox_binding")?.as_str()?;
    let binding: Value = serde_json::from_str(raw).ok()?;
    if !binding.as_object().is_some_and(|fields| fields.len() == 3)
        || binding["owner"].as_u64() != Some(owner)
        || payload.get("user_id").and_then(Value::as_u64) != Some(owner)
        || payload.get("tenant_id").is_some_and(|tenant| tenant != "")
        || payload.get("namespace").and_then(Value::as_str) != Some(PROJECT_MAILBOX_NAMESPACE)
        || !binding["project"]
            .as_str()
            .is_some_and(|project| !project.is_empty() && project.chars().count() <= 4096)
        || !binding["recipient"]
            .as_str()
            .is_some_and(|recipient| !recipient.is_empty() && recipient.chars().count() <= 256)
    {
        return None;
    }
    let digest = format!("{:x}", Sha256::digest(raw.as_bytes()));
    let key = payload.get("key")?.as_str()?;
    let suffix = key.strip_prefix(&digest)?;
    let message_id = |id: &str| {
        id.len() == 36
            && id.bytes().enumerate().all(|(index, byte)| {
                if matches!(index, 8 | 13 | 18 | 23) {
                    byte == b'-'
                } else {
                    byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)
                }
            })
    };
    let number = |raw: &str| {
        raw.parse::<u64>()
            .ok()
            .filter(|number| number.to_string() == raw)
    };
    let message_slot = suffix.strip_prefix(":message:").is_some_and(message_id);
    let arrival_slot = suffix
        .strip_prefix(":arrival:")
        .and_then(number)
        .is_some_and(|ticket| ticket > 0);
    let segment_slot = suffix.strip_prefix(":segment:").and_then(number).is_some();
    let ticket_counter = suffix == ":tickets";
    match operation {
        "record.get"
            if suffix.is_empty()
                || message_slot
                || arrival_slot
                || segment_slot
                || ticket_counter =>
        {
            Some("query")
        }
        "record.put" => {
            let value = payload.get("value")?.as_object()?;
            let expected = payload.get("expected_version").and_then(Value::as_u64);
            let valid = (ticket_counter
                && !payload.contains_key("expected_version")
                && value.len() == 1
                && value
                    .get("messageId")
                    .and_then(Value::as_str)
                    .is_some_and(message_id))
                || (message_slot
                    && expected.is_some()
                    && value.len() == 1
                    && value
                        .get("ticket")
                        .and_then(Value::as_u64)
                        .is_some_and(|ticket| ticket > 0))
                || (arrival_slot
                    && expected == Some(0)
                    && ((value.len() == 1 && value.get("void") == Some(&Value::Bool(true)))
                        || (value
                            .get("id")
                            .and_then(Value::as_str)
                            .is_some_and(message_id)
                            && value.get("state").and_then(Value::as_str) == Some("submitted"))));
            valid.then_some("command")
        }
        _ => None,
    }
}

fn scheduled_compaction_kind(
    owner: u64,
    operation: &str,
    payload: &Map<String, Value>,
) -> Option<&'static str> {
    let conversation = payload.get("conversation_id")?.as_str()?;
    if conversation.is_empty()
        || conversation.chars().count() > 256
        || payload.get("user_id").and_then(Value::as_u64) != Some(owner)
        || payload.get("key")?.as_str()?
            != format!("{owner}:{:x}", Sha256::digest(conversation.as_bytes()))
    {
        return None;
    }
    if operation == "record.get" {
        return Some("query");
    }
    if payload.contains_key(tofu_contracts::scheduled_compaction::CLAIM) {
        return (operation == "record.put"
            && tofu_contracts::scheduled_compaction::MarkerClaim::parse(payload).is_some())
        .then_some("command");
    }
    let version = payload.get("expected_version")?.as_u64()?;
    let marker = match operation {
        "record.put" if version == 0 => {
            let value = payload.get("value")?.as_object()?;
            if value.contains_key("claim") {
                return None;
            }
            value
        }
        "record.delete" if version > 0 => payload.get("expected_value")?.as_object()?,
        _ => return None,
    };
    let request = marker.get("requestId")?.as_str()?;
    if marker.get("owner").and_then(Value::as_u64) == Some(owner)
        && marker.get("conversationId").and_then(Value::as_str) == Some(conversation)
        && (1..=128).contains(&request.len())
        && request
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        Some("command")
    } else {
        None
    }
}

fn owned_swarm_run_result(owner: u64, payload: &Map<String, Value>) -> bool {
    if payload.get("namespace").and_then(Value::as_str) != Some("swarm.run_results.v1") {
        return false;
    }
    let prefix = format!("{owner}:");
    let Some((run, agent)) = payload
        .get("key")
        .and_then(Value::as_str)
        .and_then(|key| key.strip_prefix(&prefix))
        .and_then(|suffix| suffix.split_once(':'))
    else {
        return false;
    };
    [run, agent].into_iter().all(|digest| {
        digest.len() == 64
            && digest
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    })
}

fn paper_build_task_kind(
    owner: u64,
    operation: &str,
    payload: &Map<String, Value>,
) -> Option<&'static str> {
    if payload.get("user_id").and_then(Value::as_u64) != Some(owner)
        || payload.get("tenant_id").is_some_and(|tenant| tenant != "")
    {
        return None;
    }
    let prefix = format!("{owner}:");
    let task_id = payload.get("key")?.as_str()?.strip_prefix(&prefix)?;
    if task_id.is_empty() {
        return None;
    }
    match operation {
        "record.get" => Some("query"),
        "record.put" => {
            let value = payload.get("value")?;
            (value["task_id"].as_str() == Some(task_id)
                && value["owner_user_id"].as_u64() == Some(owner)
                && payload
                    .get("expected_version")
                    .and_then(Value::as_u64)
                    .is_some())
            .then_some("command")
        }
        _ => None,
    }
}

const COORDINATION_BINDINGS_NAMESPACE: &str = "project.coordination.binding.v1";

fn owner_keyed_record(owner: u64, payload: &Map<String, Value>) -> bool {
    let text = |field| payload.get(field).and_then(Value::as_str);
    let Some(suffix) = text("key").and_then(|key| key.strip_prefix(&format!("{owner}:"))) else {
        return false;
    };
    matches!(
        text("namespace"),
        Some(
            COORDINATION_BINDINGS_NAMESPACE
                | "project.dispatch.v1"
                | "project.dispatch.stop.v1"
                | "conversation.pending_abort.v1"
                | tofu_contracts::project_dispatch::RESPONSIBILITIES_NAMESPACE
        )
    ) && suffix.len() == 64
        && suffix
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn initial_coordination_binding(
    owner: u64,
    operation: &str,
    payload: &Map<String, Value>,
    command_id: Option<&str>,
) -> Option<()> {
    if operation != "record.put"
        || !matches!(payload.len(), 4 | 5)
        || payload
            .get("user_id")
            .is_some_and(|user_id| user_id.as_u64() != Some(owner))
        || payload.get("namespace")?.as_str()? != COORDINATION_BINDINGS_NAMESPACE
        || payload.get("expected_version")?.as_u64()? != 0
    {
        return None;
    }
    let value = payload.get("value")?.as_object()?;
    let path = value.get("projectPath")?.as_str()?;
    if value.len() != 3
        || value.get("user_id")?.as_u64()? != owner
        || path.is_empty()
        || path != path.trim()
        || path.chars().count() > 4096
        || path.contains('\0')
    {
        return None;
    }
    let key = format!("{owner}:{:x}", Sha256::digest(path.as_bytes()));
    // Match the Project Router's initial provision identity and receipt. A
    // replacement or clear uses a different identity and its own authority.
    let digest = format!(
        "{:x}",
        Sha256::digest(format!("{key}\0{}\0route-to-project", 0).as_bytes())
    );
    let identity = &digest[..32];
    let receipt = format!(
        "project-coordination:{:x}",
        Sha256::digest(format!("{key}\0provision:{identity}").as_bytes())
    );
    (payload.get("key")?.as_str()? == key
        && value.get("conversationId")?.as_str()? == format!("coordinator-{identity}")
        && command_id == Some(receipt.as_str()))
    .then_some(())
}

fn replacement_coordination_binding(
    owner: u64,
    operation: &str,
    payload: &Map<String, Value>,
    command_id: Option<&str>,
) -> Option<()> {
    if operation != "record.put"
        || !matches!(payload.len(), 4 | 5)
        || payload
            .get("user_id")
            .is_some_and(|user_id| user_id.as_u64() != Some(owner))
        || payload.get("namespace")?.as_str()? != COORDINATION_BINDINGS_NAMESPACE
        || payload.get("expected_version")?.as_u64()? == 0
    {
        return None;
    }
    let value = payload.get("value")?.as_object()?;
    let path = value.get("projectPath")?.as_str()?;
    if value.len() != 3
        || value.get("user_id")?.as_u64()? != owner
        || path.is_empty()
        || path != path.trim()
        || path.chars().count() > 4096
        || path.contains('\0')
    {
        return None;
    }
    let identity = value
        .get("conversationId")?
        .as_str()?
        .strip_prefix("coordinator-")?;
    if identity.len() != 32
        || !identity
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return None;
    }
    let key = format!("{owner}:{:x}", Sha256::digest(path.as_bytes()));
    // Match the Project Router's replacement identity and receipt; the route
    // pre-validates the observed revision before issuing this command.
    let receipt = format!(
        "project-coordination:{:x}",
        Sha256::digest(format!("{key}\0create:{identity}").as_bytes())
    );
    (payload.get("key")?.as_str()? == key && command_id == Some(receipt.as_str())).then_some(())
}

fn channel_outbox_read_scope(
    owner: u64,
    operation: &str,
    payload: &Map<String, Value>,
) -> Option<bool> {
    if !matches!(operation, "record.get" | "record.list")
        || payload.get("namespace").and_then(Value::as_str) != Some("channels.v1")
    {
        return None;
    }
    if payload.get("user_id").and_then(Value::as_u64) != Some(owner) {
        return Some(false);
    }
    let owner_prefix = format!("u{owner}/");
    let text = |field| payload.get(field).and_then(Value::as_str);
    let channel = |name| matches!(name, "dx" | "github" | "wecom" | "qq" | "wechat");
    if operation == "record.get" {
        let Some(key) = text("key").and_then(|key| key.strip_prefix(&owner_prefix)) else {
            return Some(false);
        };
        let thread = key
            .strip_prefix("thread/")
            .and_then(|thread| thread.split_once(':'))
            .is_some_and(|(name, subject)| channel(name) && !subject.is_empty());
        return Some(
            payload.len() == 3 && (thread || exact_lower_hex(key.strip_prefix("outbox/ob"), 32)),
        );
    }
    let Some((prefix, range)) = text("prefix").and_then(|prefix| {
        prefix
            .strip_prefix(&owner_prefix)
            .map(|range| (prefix, range))
    }) else {
        return Some(false);
    };
    let cursor_scope = |allowed: &str, disallowed: &str| {
        !payload.contains_key(disallowed)
            && payload.get(allowed).is_none_or(|cursor| {
                cursor
                    .as_str()
                    .is_some_and(|cursor| cursor.is_empty() || cursor.starts_with(prefix))
            })
    };
    let is_index = range
        .strip_prefix("outbox-active/")
        .is_some_and(|suffix| suffix.is_empty() || suffix.strip_suffix(':').is_some_and(channel))
        && cursor_scope("after_key", "before_key");
    let is_audit = range
        .strip_prefix("audit/")
        .is_some_and(|suffix| suffix.strip_suffix('/').is_some_and(channel))
        && cursor_scope("before_key", "after_key");
    Some(
        (is_index || is_audit)
            && payload.get("include_value").and_then(Value::as_bool) == Some(true)
            && payload
                .get("limit")
                .and_then(Value::as_u64)
                .is_some_and(|limit| (1..=1000).contains(&limit))
            && payload.keys().all(|field| {
                matches!(
                    field.as_str(),
                    "namespace"
                        | "user_id"
                        | "prefix"
                        | "limit"
                        | "include_value"
                        | "after_key"
                        | "before_key"
                )
            }),
    )
}

fn coordination_binding_list(owner: u64, payload: &Map<String, Value>) -> bool {
    let prefix = format!("{owner}:");
    payload.get("user_id").and_then(Value::as_u64) == Some(owner)
        && payload.get("tenant_id").is_none_or(|tenant| tenant == "")
        && payload.get("prefix").and_then(Value::as_str) == Some(prefix.as_str())
        && ["after_key", "before_key"].into_iter().all(|cursor| {
            payload.get(cursor).is_none_or(|value| {
                value.as_str().is_some_and(|key| {
                    key.is_empty()
                        || key.strip_prefix(&prefix).is_some_and(|suffix| {
                            suffix.len() == 64
                                && suffix.bytes().all(|byte| {
                                    byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)
                                })
                        })
                })
            })
        })
}

fn project_coordination_read_scope(
    owner: u64,
    operation: &str,
    payload: &Map<String, Value>,
) -> Option<bool> {
    let namespace = payload.get("namespace")?;
    let contract = crate::contract::project_coordination();
    let progress = &contract["taskProgress"];
    let reporting = &contract["reporting"];
    let report_links = tofu_contracts::coordinator_report::link_namespace();
    if namespace == report_links && operation == "record.get" {
        return Some(
            payload
                .get("key")
                .and_then(Value::as_str)
                .is_some_and(|key| tofu_contracts::coordinator_report::owned_link_key(owner, key))
                && payload.get("user_id").and_then(Value::as_u64) == Some(owner)
                && payload.get("tenant_id").is_none_or(|tenant| tenant == ""),
        );
    }
    let head = namespace == &progress["namespace"]
        || namespace == &reporting["headNamespace"]
        || namespace == crate::contract::project_shared_files_namespace();
    let history = namespace == &progress["historyNamespace"];
    if !head && !history && namespace != report_links {
        return None;
    }
    if !matches!(
        (head, operation),
        (true, "record.get") | (false, "record.list") | (false, "record.get")
    ) {
        return None;
    }
    let owner_prefix = format!("{owner}:");
    let text = |field| payload.get(field).and_then(Value::as_str);
    let digest = |text: &str| {
        text.len() == 64
            && text
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    };
    let scoped = if head {
        text("key")
            .and_then(|key| key.strip_prefix(&owner_prefix))
            .is_some_and(digest)
    } else if history && operation == "record.get" {
        payload.len() == 3
            && text("key")
                .and_then(|key| key.strip_prefix(&owner_prefix))
                .and_then(|suffix| suffix.split_once(':'))
                .is_some_and(|(history, task)| {
                    digest(history)
                        && task.len() == 32
                        && task
                            .bytes()
                            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
                })
    } else {
        text("prefix").is_some_and(|prefix| {
            prefix
                .strip_prefix(&owner_prefix)
                .and_then(|suffix| suffix.strip_suffix(':'))
                .is_some_and(digest)
                && ["after_key", "before_key"].into_iter().all(|field| {
                    payload.get(field).is_none_or(|value| {
                        value.as_str().is_some_and(|key| {
                            key.is_empty()
                                || key
                                    .strip_prefix(prefix)
                                    .is_some_and(|tail| !tail.is_empty())
                        })
                    })
                })
        })
    };
    Some(
        scoped
            && payload.get("user_id").and_then(Value::as_u64) == Some(owner)
            && payload.get("tenant_id").is_none_or(|tenant| tenant == ""),
    )
}

const MYDAY_GOAL_NAMESPACE: &str = "myday.goal.v1";

fn myday_goal_record(owner: u64, operation: &str, payload: &Map<String, Value>) -> bool {
    if payload.get("user_id").and_then(Value::as_u64) != Some(owner)
        || payload.get("tenant_id").is_some_and(|id| id != "")
    {
        return false;
    }
    let prefix = format!("{owner}:");
    let is_goal_key = |key: &str| {
        key.strip_prefix(&prefix)
            .and_then(|value| value.strip_prefix("g-"))
            .is_some_and(|suffix| {
                suffix.len() == 16
                    && suffix
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            })
    };
    if operation == "record.list" {
        return payload.get("prefix").and_then(Value::as_str) == Some(prefix.as_str())
            && ["after_key", "before_key"].into_iter().all(|cursor| {
                payload.get(cursor).is_none_or(|value| {
                    value
                        .as_str()
                        .is_some_and(|key| key.is_empty() || is_goal_key(key))
                })
            });
    }
    let Some(key) = payload
        .get("key")
        .and_then(Value::as_str)
        .filter(|key| is_goal_key(key))
    else {
        return false;
    };
    operation == "record.get"
        || (operation == "record.put"
            && payload
                .get("expected_version")
                .and_then(Value::as_u64)
                .is_some()
            && payload.get("value").is_some_and(|value| {
                value["owner"].as_u64() == Some(owner)
                    && value["id"].as_str() == key.strip_prefix(&prefix)
            }))
}

fn desktop_read_scope(owner: u64, operation: &str, payload: &Map<String, Value>) -> Option<bool> {
    if !matches!(operation, "record.get" | "record.list") {
        return None;
    }
    let namespace = payload.get("namespace");
    let registry =
        namespace.and_then(Value::as_str) == Some(tofu_contracts::desktop_pairing::NODES);
    let policy = namespace == Some(crate::contract::desktop_device_policy_namespace());
    let in_partition = match operation {
        "record.get" if policy => {
            payload.get("key").and_then(Value::as_str) == Some(owner.to_string().as_str())
        }
        "record.get" | "record.list" if registry => {
            tofu_contracts::desktop_pairing::sqlite_record(owner, operation, payload)
        }
        _ => return None,
    };
    Some(in_partition && payload.get("tenant_id").is_none_or(|tenant| tenant == ""))
}

fn router_read_scope(owner: u64, operation: &str, payload: &Map<String, Value>) -> Option<bool> {
    if !matches!(operation, "record.get" | "record.list") {
        return None;
    }
    let namespace = payload.get("namespace")?;
    let namespaces = crate::contract::router_namespaces();
    let instructions = namespace == &namespaces["instructions"];
    let applications = namespace == &namespaces["applications"];
    if !instructions && !applications && namespace != &namespaces["portfolio"] {
        return None;
    }
    let text = |field| payload.get(field).and_then(Value::as_str);
    let owner_prefix = format!("{owner}:");
    let in_partition = if operation == "record.get" {
        instructions
            && text("key")
                .and_then(|key| key.strip_prefix(&owner_prefix))
                .is_some_and(|key| !key.trim().is_empty())
    } else {
        text("prefix").is_some_and(|prefix| {
            let valid_prefix = if applications {
                prefix
                    .strip_prefix(&owner_prefix)
                    .and_then(|suffix| suffix.strip_suffix(':'))
                    .is_some_and(|id| !id.trim().is_empty())
            } else {
                prefix == owner_prefix
            };
            valid_prefix
                && payload.get("after_key").is_none_or(|value| {
                    value.as_str().is_some_and(|key| {
                        key.is_empty()
                            || key
                                .strip_prefix(prefix)
                                .is_some_and(|suffix| !suffix.is_empty())
                    })
                })
                && !payload.contains_key("before_key")
        })
    };
    Some(in_partition && payload.get("tenant_id").is_none_or(|tenant| tenant == ""))
}

fn resource_record_kind(
    owner: u64,
    operation: &str,
    payload: &Map<String, Value>,
) -> Option<&'static str> {
    use tofu_contracts::desktop_pairing::node_id;

    if payload.get("user_id").and_then(Value::as_u64) != Some(owner)
        || payload.get("tenant_id").is_some_and(|tenant| tenant != "")
    {
        return None;
    }

    let storage = crate::contract::resource_fabric_records();
    let namespace = payload.get("namespace")?;
    let owner_key = owner.to_string();
    let prefix = format!("{owner_key}:");
    let owned_node = |key: &str| key.strip_prefix(&prefix).is_some_and(node_id);
    let key = payload.get("key").and_then(Value::as_str);
    if namespace == &storage["config"] {
        return (operation == "record.get" && key == Some(owner_key.as_str())).then_some("query");
    }
    if namespace == &storage["workspace_write"] {
        let (workspace, alias) = key?.strip_prefix(&prefix)?.split_once(':')?;
        if !node_id(workspace) || !node_id(alias) || matches!(alias, "." | "..") {
            return None;
        }
        if operation == "record.get" {
            return Some("query");
        }
        let value = payload.get("value")?.as_object()?;
        let stream = value.get("stream")?.as_str()?;
        return (operation == "record.put"
            && tofu_contracts::desktop_pairing::lower_hex(stream, 32)
            && value
                .get("sequence")
                .and_then(Value::as_u64)
                .is_some_and(|n| n > 0)
            && value
                .get("pending")
                .is_some_and(|pending| pending.is_null() || pending.is_object())
            && payload
                .get("expected_version")
                .and_then(Value::as_u64)
                .is_some())
        .then_some("command");
    }
    if namespace == &storage["ssh_observation"] {
        return (operation == "record.list"
            && payload.get("prefix").and_then(Value::as_str) == Some(prefix.as_str())
            && ["after_key", "before_key"].iter().all(|field| {
                payload.get(*field).is_none_or(|value| {
                    value
                        .as_str()
                        .is_some_and(|cursor| cursor.is_empty() || owned_node(cursor))
                })
            }))
        .then_some("query");
    }
    if namespace != &storage["native_manifest"] {
        return None;
    }
    let node = key?.strip_prefix(&prefix).filter(|id| node_id(id))?;
    match operation {
        "record.get" => Some("query"),
        "record.put" => {
            let observation = payload.get("value")?.as_object()?;
            let credential = observation.get("credential_id")?.as_str()?;
            (!credential.is_empty()
                && credential.chars().count() <= 128
                && observation
                    .get("received_at_ms")
                    .and_then(Value::as_u64)
                    .is_some()
                && observation.get("manifest")?["node"]["id"] == node
                && payload
                    .get("expected_version")
                    .and_then(Value::as_i64)
                    .is_some_and(|version| version >= 0))
            .then_some("command")
        }
        _ => None,
    }
}

fn research_task_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 160
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
}

fn research_index_suffix(suffix: &str) -> bool {
    suffix.split_once(':').is_some_and(|(timestamp, id)| {
        timestamp.len() == 13
            && timestamp.bytes().all(|byte| byte.is_ascii_digit())
            && research_task_id(id)
    })
}

fn research_index_list(owner: u64, payload: &Map<String, Value>) -> bool {
    let prefix = format!("{owner}:");
    payload.get("prefix").and_then(Value::as_str) == Some(prefix.as_str())
        && payload.get("tenant_id").is_none_or(|tenant| tenant == "")
        && ["after_key", "before_key"].into_iter().all(|cursor| {
            payload.get(cursor).is_none_or(|value| {
                value.as_str().is_some_and(|key| {
                    key.is_empty() || key.strip_prefix(&prefix).is_some_and(research_index_suffix)
                })
            })
        })
}

fn exact_lower_hex(value: Option<&str>, length: usize) -> bool {
    value.is_some_and(|value| {
        value.len() == length
            && value
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

fn research_archive_key(suffix: &str, run_scoped: bool) -> bool {
    let mut parts = suffix.split(':');
    exact_lower_hex(parts.next(), 32)
        && matches!(parts.next(), Some("en" | "zh"))
        && (!run_scoped || exact_lower_hex(parts.next(), 64))
        && exact_lower_hex(parts.next(), 64)
        && parts.next().is_none()
}

fn research_keyed_record(owner: u64, payload: &Map<String, Value>) -> bool {
    let Some(key) = payload.get("key").and_then(Value::as_str) else {
        return false;
    };
    let Some(suffix) = key.strip_prefix(&format!("{owner}:")) else {
        return false;
    };
    let publication = crate::contract::research_publication();
    match payload.get("namespace") {
        Some(namespace) if namespace == &publication["runs"] => research_task_id(suffix),
        Some(namespace) if namespace == &publication["index"] => research_index_suffix(suffix),
        Some(namespace) if namespace == &publication["budgets"] => {
            suffix.len() == 64
                && suffix
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        }
        Some(namespace)
            if matches!(
                namespace.as_str(),
                Some(
                    "research.observations.v1"
                        | "research.receipt_pages.v1"
                        | "research.receipt_progress.v1"
                        | "research.pending_source_nodes.v1"
                        | "research.pending_job_nodes.v1"
                )
            ) =>
        {
            payload.get("tenant_id").is_none_or(|tenant| tenant == "")
                && research_archive_key(suffix, namespace != "research.observations.v1")
        }
        _ => false,
    }
}

fn research_action_resume_record(owner: u64, payload: &Map<String, Value>) -> bool {
    let Some(key) = payload.get("key").and_then(Value::as_str) else {
        return false;
    };
    let Some((task, detail)) = key
        .strip_prefix(&format!("{owner}:"))
        .and_then(|suffix| suffix.split_once(':'))
    else {
        return false;
    };
    if !exact_lower_hex(Some(task), 64)
        || payload.get("tenant_id").is_some_and(|tenant| tenant != "")
    {
        return false;
    }
    match payload.get("namespace").and_then(Value::as_str) {
        Some(
            "research.action_terminal.v1"
            | "research.action_observation_bindings.v1"
            | "research.action_observation_basis.v1",
        ) => detail.is_empty(),
        Some(
            "research.model_call_intents.v1"
            | "research.model_call_usage.v1"
            | "research.model_responses.v1",
        ) => detail == "1",
        Some("research.request_contexts.v1" | "research.request_context_parts.v1") => {
            exact_lower_hex(Some(detail), 64)
        }
        _ => false,
    }
}

fn read_frame<R: Read>(reader: &mut R) -> TransportResult<Value> {
    let mut length = [0u8; 4];
    loop {
        match reader.read(&mut length[..1]) {
            Ok(0) => return Err(TransportError::ConnectionClosed),
            Ok(_) => break,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        }
    }
    reader.read_exact(&mut length[1..]).map_err(|error| {
        if error.kind() == io::ErrorKind::UnexpectedEof {
            TransportError::Protocol("Incomplete SQL Sidecar frame length".into())
        } else {
            error.into()
        }
    })?;
    let length = u32::from_be_bytes(length) as usize;
    if length == 0 || length > wire_contract().1 {
        return Err(TransportError::Protocol(
            "Invalid SQL Sidecar frame length".into(),
        ));
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    serde_json::from_slice(&body)
        .map_err(|_| TransportError::Protocol("Invalid SQL Sidecar frame JSON".into()))
}

impl SessionTransport for SqlSession {
    fn set_timeout(&mut self, timeout: Duration) -> TransportResult<()> {
        let timeout = timeout.max(Duration::from_millis(1));
        let nanos = u64::try_from(timeout.as_nanos()).unwrap_or(0);
        if nanos != 0 && self.last_timeout_nanos == nanos {
            return Ok(());
        }
        self.stream.set_read_timeout(Some(timeout))?;
        self.stream.set_write_timeout(Some(timeout))?;
        self.last_timeout_nanos = nanos;
        Ok(())
    }

    fn request(
        &mut self,
        operation: &str,
        payload: &Map<String, Value>,
        command_id: Option<&str>,
        deadline_unix_ms: u64,
    ) -> TransportResult<WireResponse> {
        if operation == "paper.document.register"
            && payload
                .get("source")
                .and_then(Value::as_object)
                .and_then(|source| source.get("source"))
                .and_then(Value::as_str)
                != Some("local")
        {
            return Ok(refusal(
                "database_unsupported",
                "SQL Sidecar can register an owned local paper source only",
            ));
        }
        use tofu_contracts::account_patch::{
            AccountPatch, AdminUserCreate, AdminUserKeyMint, OperatorKeyMutation,
            ADMIN_USER_CREATE, ADMIN_USER_CREATE_PROOF_FIELD, ADMIN_USER_KEY_MINT,
            ADMIN_USER_KEY_MINT_PROOF_FIELD, ADMIN_USER_PATCH, ADMIN_USER_PATCH_PROOF_FIELD,
            OPERATOR_KEY_FIELD, OPERATOR_KEY_PROOF_FIELD,
        };
        let account_patch = if operation == ADMIN_USER_PATCH {
            if !self.admin_user_patch {
                return Ok(refusal(
                    "database_unsupported",
                    "SQL Sidecar administrator account patch is unavailable",
                ));
            }
            if command_id.is_none() {
                return Ok(refusal(
                    "database_protocol_error",
                    "Administrator account patch requires a command receipt",
                ));
            }
            let patch: AccountPatch = match serde_json::from_value(Value::Object(payload.clone())) {
                Ok(patch) => patch,
                Err(_) => {
                    return Ok(refusal(
                        "database_protocol_error",
                        "Invalid administrator account patch",
                    ))
                }
            };
            if !patch.valid() || patch.sqlite_actor_owner() != Some(self.owner) {
                return Ok(refusal(
                    "database_forbidden",
                    "Administrator account patch escaped the configured SQLite scope",
                ));
            }
            Some(patch)
        } else {
            None
        };
        let operator_key = if payload.contains_key(OPERATOR_KEY_FIELD) {
            if !self.operator_keys {
                return Ok(refusal(
                    "database_unsupported",
                    "SQL Sidecar administrator key management is unavailable",
                ));
            }
            let key: OperatorKeyMutation =
                match serde_json::from_value(Value::Object(payload.clone())) {
                    Ok(key) => key,
                    Err(_) => {
                        return Ok(refusal(
                            "database_protocol_error",
                            "Invalid administrator key request",
                        ))
                    }
                };
            if key.sqlite_actor_owner(operation) != Some(self.owner) || command_id.is_none() {
                return Ok(refusal(
                    "database_forbidden",
                    "Administrator key request escaped the configured SQLite scope",
                ));
            }
            Some(key)
        } else {
            None
        };
        let admin_user_key_mint = if operation == ADMIN_USER_KEY_MINT
            && payload.contains_key("actor")
            && operator_key.is_none()
        {
            if !self.admin_user_key_mint {
                return Ok(refusal(
                    "database_unsupported",
                    "SQL Sidecar administrator user key issuance is unavailable",
                ));
            }
            if command_id.is_none() {
                return Ok(refusal(
                    "database_protocol_error",
                    "Administrator user key issuance requires a command receipt",
                ));
            }
            let mint: AdminUserKeyMint =
                match serde_json::from_value(Value::Object(payload.clone())) {
                    Ok(mint) => mint,
                    Err(_) => {
                        return Ok(refusal(
                            "database_protocol_error",
                            "Invalid administrator user key request",
                        ))
                    }
                };
            if mint.sqlite_actor_owner() != Some(self.owner) {
                return Ok(refusal(
                    "database_forbidden",
                    "Administrator user key issuance escaped the configured SQLite scope",
                ));
            }
            Some(mint)
        } else {
            None
        };
        let admin_user_create = if operation == ADMIN_USER_CREATE && payload.contains_key("actor") {
            if !self.admin_user_create {
                return Ok(refusal(
                    "database_unsupported",
                    "SQL Sidecar administrator account creation is unavailable",
                ));
            }
            let create: AdminUserCreate =
                match serde_json::from_value(Value::Object(payload.clone())) {
                    Ok(value) => value,
                    Err(_) => {
                        return Ok(refusal(
                            "database_protocol_error",
                            "Invalid administrator account creation request",
                        ))
                    }
                };
            if create.sqlite_actor_owner() != Some(self.owner) || command_id.is_none() {
                return Ok(refusal(
                    "database_forbidden",
                    "Administrator account creation escaped the configured owner",
                ));
            }
            Some(create)
        } else {
            None
        };
        use tofu_contracts::password_session::{self, PasswordSessionMint};
        let password_authentication = operation == password_session::AUTHENTICATION;
        let password_session_mint =
            if operation == "credential.create" && payload.contains_key("password_record_digest") {
                if !self.password_session {
                    return Ok(refusal(
                        "database_unsupported",
                        "SQL Sidecar password sessions are unavailable",
                    ));
                }
                let mint: PasswordSessionMint =
                    match serde_json::from_value(Value::Object(payload.clone())) {
                        Ok(value) => value,
                        Err(_) => {
                            return Ok(refusal(
                                "database_protocol_error",
                                "Invalid password session request",
                            ))
                        }
                    };
                if !mint.valid() || mint.owner_user_id != self.owner || command_id.is_none() {
                    return Ok(refusal(
                        "database_forbidden",
                        "Password session escaped the configured owner",
                    ));
                }
                Some(mint)
            } else {
                None
            };
        if password_authentication {
            if !self.password_session {
                return Ok(refusal(
                    "database_unsupported",
                    "SQL Sidecar password sessions are unavailable",
                ));
            }
            if command_id.is_some()
                || payload.len() != 2
                || payload.get("user_id").and_then(Value::as_u64) != Some(self.owner)
                || !payload
                    .get("email")
                    .and_then(Value::as_str)
                    .is_some_and(|email| !email.trim().is_empty())
            {
                return Ok(refusal(
                    "database_forbidden",
                    "Password lookup escaped the configured owner",
                ));
            }
        }
        let account_command = account_patch.is_some()
            || admin_user_key_mint.is_some()
            || password_session_mint.is_some()
            || admin_user_create.is_some()
            || operator_key.is_some();
        use tofu_contracts::account_read::{
            AccountReadScope, ADMIN_USER_GET, ADMIN_USER_LIST, ADMIN_USER_SCOPE_FIELD,
            BILLING_SCOPE_FIELD, LEDGER_LIST, PAYMENT_LIST, REDEEM_CODE_LIST, WALLET_GET,
        };
        let billing_read = matches!(operation, PAYMENT_LIST | REDEEM_CODE_LIST);
        let admin_user_directory = operation == ADMIN_USER_LIST;
        let admin_user_detail =
            operation == ADMIN_USER_GET && payload.contains_key(ADMIN_USER_SCOPE_FIELD);
        let admin_user_read = admin_user_detail || admin_user_directory;
        let wallet_ledger_read = matches!(operation, WALLET_GET | LEDGER_LIST)
            && payload.contains_key(BILLING_SCOPE_FIELD);
        let scoped_read = billing_read || wallet_ledger_read || admin_user_read;
        let account_selector_read =
            operation == PAYMENT_LIST || wallet_ledger_read || admin_user_detail;
        if scoped_read {
            let (available, scope_field) = if admin_user_read {
                let available = if admin_user_directory {
                    self.admin_user_directory
                } else {
                    self.admin_user_read
                };
                (available, ADMIN_USER_SCOPE_FIELD)
            } else {
                let available = if wallet_ledger_read {
                    self.wallet_ledger_read
                } else {
                    self.billing_read
                };
                (available, BILLING_SCOPE_FIELD)
            };
            if !available {
                return Ok(refusal(
                    "database_unsupported",
                    "SQL Sidecar account read is unavailable",
                ));
            }
            let scope = payload
                .get(scope_field)
                .and_then(|value| serde_json::from_value::<AccountReadScope>(value.clone()).ok());
            let valid_scope = scope
                .is_some_and(|scope| scope.owner_user_id == self.owner && scope.permits(operation));
            let allowed_fields: &[&str] = match operation {
                WALLET_GET => &["user_id", BILLING_SCOPE_FIELD],
                LEDGER_LIST => &["user_id", "limit", "offset", "kinds", BILLING_SCOPE_FIELD],
                PAYMENT_LIST => &[
                    "user_id",
                    "provider",
                    "status",
                    "limit",
                    "offset",
                    BILLING_SCOPE_FIELD,
                ],
                REDEEM_CODE_LIST => &[
                    "user_id",
                    "batch",
                    "status",
                    "limit",
                    "offset",
                    BILLING_SCOPE_FIELD,
                ],
                ADMIN_USER_LIST => &[
                    "user_id",
                    "limit",
                    "offset",
                    "status",
                    ADMIN_USER_SCOPE_FIELD,
                ],
                _ => &["user_id", ADMIN_USER_SCOPE_FIELD],
            };
            let valid_selector = if account_selector_read {
                payload
                    .get("user_id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| !id.trim().is_empty())
            } else {
                // Directory and redemption reads carry the configured numeric requester.
                payload.get("user_id").and_then(Value::as_u64) == Some(self.owner)
            };
            if !valid_scope
                || !valid_selector
                || !payload
                    .keys()
                    .all(|key| allowed_fields.contains(&key.as_str()))
            {
                return Ok(refusal(
                    "database_forbidden",
                    "Account read escaped the configured SQLite scope",
                ));
            }
        }
        let timer_watch = self.worker_owner_scope
            && operation == crate::contract::contract().worker_watch_operation
            && command_id.is_none()
            && payload.len() == 2
            && payload.contains_key("cursor")
            && payload.get("timer_schedule") == Some(&Value::Bool(true));
        let conversation_watch = operation
            == crate::contract::contract().conversation_watch_operation
            && command_id.is_none()
            && payload.len() == 1
            && payload.contains_key("cursor");
        let worker_watch = self.worker_owner_scope
            && operation == crate::contract::contract().worker_watch_operation
            && command_id.is_none()
            && payload.len() == 1
            && payload.contains_key("cursor");
        let swarm_watch = operation == tofu_contracts::swarm_result_watch::OPERATION;
        if swarm_watch
            && (!self.worker_owner_scope
                || command_id.is_some()
                || payload.len() != 2
                || !payload.contains_key("cursor")
                || payload
                    .get("scope")
                    .and_then(|scope| scope["user_id"].as_u64())
                    != Some(self.owner))
        {
            return Ok(refusal(
                "database_forbidden",
                "Swarm watch escaped the configured SQLite scope",
            ));
        }
        let is_chain_id = |id: &Value| {
            id.as_str()
                .is_some_and(|id| id.starts_with("orchestration-role-step:"))
        };
        let prepared_version = payload
            .get("native_text_role")
            .and_then(|role| role["version"].as_u64());
        if prepared_version == Some(3) && !self.orchestration_first_edge_branch {
            return Ok(refusal(
                "database_unsupported",
                "SQL Sidecar first-edge orchestration branches are unavailable",
            ));
        }
        if prepared_version == Some(4) && !self.orchestration_checklist_role {
            return Ok(refusal(
                "database_unsupported",
                "SQL Sidecar checklist orchestration roles are unavailable",
            ));
        }
        if prepared_version == Some(5) && !self.orchestration_first_edge_checklist {
            return Ok(refusal(
                "database_unsupported",
                "SQL Sidecar first-edge checklist roles are unavailable",
            ));
        }
        let chain_request = matches!(prepared_version, Some(2..=5))
            || payload.contains_key("native_text_role_stop")
            || ["task_id", "key"]
                .iter()
                .any(|field| payload.get(*field).is_some_and(is_chain_id))
            || [
                "native_text_role_entry",
                "native_text_role_finish",
                "native_text_role_progress",
            ]
            .iter()
            .any(|field| {
                payload
                    .get(*field)
                    .is_some_and(|body| is_chain_id(&body["task_id"]))
            });
        if chain_request && !self.orchestration_role_chain {
            return Ok(refusal(
                "database_unsupported",
                "SQL Sidecar orchestration role chains are unavailable",
            ));
        }
        let control_recovery = operation == "orchestration.run.update_status"
            && payload.contains_key("native_control_recovery");
        if control_recovery && !self.orchestration_control_recovery {
            return Ok(refusal(
                "database_unsupported",
                "SQL Sidecar deterministic orchestration recovery is unavailable",
            ));
        }
        let human_decision = operation == "orchestration.run.update_status"
            && payload.contains_key("native_human_gate_decision");
        if human_decision && !self.orchestration_human_gate {
            return Ok(refusal(
                "database_unsupported",
                "SQL Sidecar durable human decisions are unavailable",
            ));
        }
        let human_opening = operation == "orchestration.run.create"
            && payload.contains_key("native_human_gate_open");
        if human_opening && !self.orchestration_human_gate_open {
            return Ok(refusal(
                "database_unsupported",
                "SQL Sidecar durable human gate admission is unavailable",
            ));
        }
        let role_admission = self.orchestration_role_admission
            && operation == "orchestration.run.create"
            && payload.contains_key("native_text_role");
        let role_key = |field: &str| {
            payload.get(field).is_some_and(|value| {
                is_chain_id(value)
                    || value
                        .as_str()
                        .is_some_and(|id| id.starts_with("orchestration-role:"))
            })
        };
        let role_record = operation == "record.get"
            && payload.get("namespace").and_then(Value::as_str) == Some("task_results")
            && role_key("key");
        use tofu_contracts::{
            headless_client_sqlite as client_tools, headless_completion_sqlite as blocking_chat,
        };
        let client_tool_replay_page = operation == client_tools::REPLAY_PAGE_OPERATION;
        if client_tool_replay_page {
            if !self.headless_client_tools {
                return Ok(refusal(
                    "database_unsupported",
                    "SQL Sidecar headless client-tool scope is unavailable",
                ));
            }
            let valid =
                serde_json::from_value::<client_tools::ReplayPage>(Value::Object(payload.clone()))
                    .is_ok_and(|request| request.valid_for(self.owner));
            if !valid {
                return Ok(refusal(
                    "database_forbidden",
                    "Invalid owner-scoped headless replay page",
                ));
            }
        }
        let client_tool_checkpoint = operation == "task_results.checkpoint"
            && payload.contains_key(client_tools::CHECKPOINT_SCOPE);
        let client_tool_events = operation == "event.append_batch"
            && payload.contains_key(client_tools::EVENT_BATCH_SCOPE);
        if (client_tool_checkpoint && !client_tools::checkpoint(payload, self.owner))
            || (client_tool_events && client_tools::event_batch(payload, self.owner).is_none())
        {
            return Ok(refusal(
                "database_forbidden",
                "Invalid owner-scoped headless client-tool write",
            ));
        }
        if (client_tool_checkpoint || client_tool_events) && !self.headless_client_tools {
            return Ok(refusal(
                "database_unsupported",
                "SQL Sidecar headless client-tool scope is unavailable",
            ));
        }
        let blocking_chat_checkpoint = operation == "task_results.checkpoint"
            && payload.contains_key(blocking_chat::CHECKPOINT_SCOPE);
        if blocking_chat_checkpoint && !blocking_chat::checkpoint(payload, self.owner) {
            return Ok(refusal(
                "database_forbidden",
                "Invalid owner-scoped blocking completion checkpoint",
            ));
        }
        let streaming_chat_checkpoint = blocking_chat_checkpoint
            && payload
                .get("value")
                .is_some_and(|record| record[blocking_chat::STREAM_RECORD_SCOPE] == true);
        let free_agent_checkpoint = blocking_chat_checkpoint
            && payload
                .get("value")
                .is_some_and(|record| record[blocking_chat::FREE_AGENT_RECORD_SCOPE] == true);
        let streaming_chat_delta =
            operation == "event.append" && payload.contains_key(blocking_chat::DELTA_SCOPE);
        if streaming_chat_delta && !blocking_chat::delta(payload, self.owner) {
            return Ok(refusal(
                "database_forbidden",
                "Invalid owner-scoped streaming completion delta",
            ));
        }
        let chat_stop_kind = self
            .chat_stream_stop
            .then(|| match operation {
                "task_results.abort" if blocking_chat::stop(payload, self.owner, true) => {
                    Some("command")
                }
                "task_results.abort_requested"
                    if blocking_chat::stop(payload, self.owner, false) =>
                {
                    Some("query")
                }
                _ => None,
            })
            .flatten();
        let blocking_chat_replay = self.blocking_chat_completion
            && operation == "task_results.replay_get"
            && blocking_chat::replay(payload);
        let blocking_chat_event_read = self.blocking_chat_events
            && matches!(operation, "event.bounds" | "event.list")
            && blocking_chat::event_read(payload, operation == "event.list");
        let definition_kind = match operation {
            "orchestration.definition.get" | "orchestration.definition.list" => Some("query"),
            "orchestration.definition.create"
            | "orchestration.definition.update"
            | "orchestration.definition.delete" => Some("command"),
            _ => None,
        };
        if definition_kind.is_some()
            && (payload
                .get("user_id")
                .or_else(|| payload.get("owner_user_id"))
                .and_then(Value::as_u64)
                != Some(self.owner)
                || payload.get("tenant_id").is_some_and(|tenant| tenant != ""))
        {
            return Ok(refusal(
                "database_forbidden",
                "Orchestration definition escaped the configured owner",
            ));
        }
        let role_operation = self
            .orchestration_role_execution
            .then(|| match operation {
                "orchestration.run.get" | "orchestration.run.list" | "orchestration.event.page" => {
                    Some("query")
                }
                "orchestration.run.create" if human_opening => Some("command"),
                "orchestration.run.create"
                    if self.automation_execution
                        && payload.len() == 9
                        && payload
                            .get(tofu_contracts::automation_flow::ADMISSION)
                            .is_some_and(Value::is_object)
                        && payload
                            .get("completed_control_flow")
                            .is_some_and(Value::is_object)
                        && payload.get("user_id").and_then(Value::as_u64) == Some(self.owner)
                        && payload.get("tenant_id").is_some_and(|tenant| tenant == "")
                        && ["run_id", "orch_id", "name", "input", "created_by"]
                            .iter()
                            .all(|field| payload.get(*field).is_some_and(Value::is_string)) =>
                {
                    Some("command")
                }
                "orchestration.run.create"
                    if payload.len() == 8
                        && payload
                            .get("completed_control_flow")
                            .is_some_and(Value::is_object)
                        && payload.get("user_id").and_then(Value::as_u64) == Some(self.owner)
                        && payload.get("tenant_id").is_some_and(|tenant| tenant == "")
                        && ["run_id", "orch_id", "name", "input", "created_by"]
                            .iter()
                            .all(|field| payload.get(*field).is_some_and(Value::is_string)) =>
                {
                    Some("command")
                }
                "record.get" if role_record => Some("query"),
                "task_results.replay_get" if role_key("key") => Some("query"),
                "event.bounds" | "event.list" if role_key("task_id") => Some("query"),
                "orchestration.run.update_status"
                    if payload.contains_key("native_text_role_entry")
                        || payload.contains_key("native_text_role_finish")
                        || payload.contains_key("native_text_role_stop")
                        || control_recovery
                        || human_decision =>
                {
                    Some("command")
                }
                "orchestration.event.project"
                    if payload.contains_key("native_text_role_progress") =>
                {
                    Some("command")
                }
                "task_results.checkpoint" if role_key("key") => Some("command"),
                _ => None,
            })
            .flatten();
        use tofu_contracts::ui_language::{owned_mirror_request, UI_LANGUAGE_NAMESPACE};
        let ui_language_record = matches!(operation, "record.get" | "record.put")
            && payload.get("namespace").and_then(Value::as_str) == Some(UI_LANGUAGE_NAMESPACE);
        if ui_language_record && !owned_mirror_request(self.owner, operation, payload) {
            return Ok(refusal(
                "database_forbidden",
                "UI language preference failed owner, language or revision verification",
            ));
        }
        let myday_record = matches!(operation, "record.get" | "record.list" | "record.put")
            && payload.get("namespace").and_then(Value::as_str) == Some(MYDAY_GOAL_NAMESPACE);
        if myday_record && !myday_goal_record(self.owner, operation, payload) {
            return Ok(refusal(
                "database_forbidden",
                "My Day goal record escaped the configured owner",
            ));
        }
        let coordination_bindings = operation == "record.list"
            && payload.get("namespace").and_then(Value::as_str)
                == Some(COORDINATION_BINDINGS_NAMESPACE);
        if coordination_bindings && !coordination_binding_list(self.owner, payload) {
            return Ok(refusal(
                "database_forbidden",
                "Coordination binding list escaped the configured owner",
            ));
        }
        let project_coordination_read =
            project_coordination_read_scope(self.owner, operation, payload);
        if project_coordination_read == Some(false) {
            return Ok(refusal(
                "database_forbidden",
                "Project coordination read escaped the configured owner",
            ));
        }
        let coordination_provision =
            initial_coordination_binding(self.owner, operation, payload, command_id).is_some()
                || replacement_coordination_binding(self.owner, operation, payload, command_id)
                    .is_some();
        let channel_outbox_read = if self.capabilities.supports_native_execution {
            channel_outbox_read_scope(self.owner, operation, payload)
        } else {
            None
        };
        if channel_outbox_read == Some(false) {
            return Ok(refusal(
                "database_forbidden",
                "Channel outbox read escaped the configured owner",
            ));
        }
        let board_write = payload.contains_key(coordinator_board::WRITE);
        let deadline_delivery = payload.contains_key(coordinator_deadline::DELIVERY);
        let deadline_recovery = payload.contains_key(coordinator_deadline::RECOVERY);
        if deadline_recovery
            && (operation != "record.put"
                || !self.coordinator_deadline_recovery
                || !coordinator_deadline::Recovery::from_payload(payload)
                    .is_some_and(|request| request.user_id == self.owner))
        {
            return Ok(refusal(
                "database_forbidden",
                "Deadline recovery requires its owner execution scope",
            ));
        }
        if deadline_delivery
            && (operation != "record.put"
                || !self.coordinator_deadline_delivery
                || !coordinator_deadline::Delivery::from_payload(payload)
                    .is_some_and(|delivery| delivery.user_id == self.owner))
        {
            return Ok(refusal(
                "database_forbidden",
                "Deadline delivery requires its owner execution scope",
            ));
        }
        if board_write
            && (operation != "record.put"
                || !self.coordinator_board_write
                || !coordinator_board::from_payload(payload, |input| {
                    format!("{:x}", Sha256::digest(input.as_bytes()))
                })
                .is_some_and(|write| write.scope.owner == self.owner))
        {
            return Ok(refusal(
                "database_forbidden",
                "Coordinator board write requires the current owner execution scope",
            ));
        }
        let report_read_update = operation == "record.put"
            && payload.get("namespace").and_then(Value::as_str)
                == Some(tofu_contracts::coordinator_report::head_namespace());
        if report_read_update
            && !tofu_contracts::coordinator_report::owned_read_update(self.owner, payload, |path| {
                format!("{:x}", Sha256::digest(path.as_bytes()))
            })
        {
            return Ok(refusal(
                "database_forbidden",
                "Coordinator report acknowledgement escaped the configured owner",
            ));
        }
        let report_link_create = operation == "record.put"
            && payload.get("namespace").and_then(Value::as_str)
                == Some(tofu_contracts::coordinator_report::link_namespace());
        if report_link_create
            && !tofu_contracts::coordinator_report::owned_link_create(
                self.owner,
                payload,
                |scope| format!("{:x}", Sha256::digest(scope.as_bytes())),
            )
        {
            return Ok(refusal(
                "database_forbidden",
                "Coordinator report link escaped the configured owner",
            ));
        }
        let desktop_read = desktop_read_scope(self.owner, operation, payload);
        if desktop_read == Some(false) {
            return Ok(refusal(
                "database_forbidden",
                "Desktop query escaped the configured owner",
            ));
        }
        let router_read = router_read_scope(self.owner, operation, payload);
        if router_read == Some(false) {
            return Ok(refusal(
                "database_forbidden",
                "Router read escaped the configured owner",
            ));
        }
        let owned_credential_operation = match operation {
            "credential.get" | "credential.list" => Some("query"),
            "credential.create" | "credential.revoke" => Some("command"),
            _ => None,
        };
        if owned_credential_operation.is_some()
            && admin_user_key_mint.is_none()
            && password_session_mint.is_none()
            && operator_key.is_none()
            && (payload.get("owner_user_id").and_then(Value::as_u64) != Some(self.owner)
                || payload.get("tenant_id").is_some_and(|tenant| tenant != ""))
        {
            return Ok(refusal(
                "database_forbidden",
                "Credential request escaped the configured owner",
            ));
        }
        if operation == "credential.create"
            && admin_user_key_mint.is_none()
            && password_session_mint.is_none()
            && operator_key.is_none()
            && (payload.get("scopes") != Some(&json!(["agents:bridge"]))
                || !payload
                    .get("metadata")
                    .and_then(Value::as_object)
                    .is_some_and(Map::is_empty))
        {
            return Ok(refusal(
                "database_forbidden",
                "SQLite credential creation requires a bridge token",
            ));
        }
        let timer_kind = match operation {
            "timer.get" if payload.contains_key("model_transport") && !self.worker_owner_scope => {
                return Ok(refusal(
                    "database_forbidden",
                    "Timer model observations require the Worker owner",
                ));
            }
            "timer.active.count" | "timer.history" | "timer.list" | "timer.get"
            | "timer.poll.log" => Some("query"),
            "timer.cancel" => Some("command"),
            "timer.create"
                if self.worker_owner_scope
                    && payload
                        .get("literal_creation")
                        .is_some_and(Value::is_object) =>
            {
                Some("command")
            }
            "timer.poll.commit"
                if self.worker_owner_scope
                    && payload.get("evaluation").is_some_and(Value::is_object) =>
            {
                Some("command")
            }
            "timer.update"
                if self.worker_owner_scope
                    && [
                        "evaluation",
                        "literal_check",
                        "workspace_check",
                        "model_transport",
                        "paid_check",
                        "paid_recover",
                    ]
                    .iter()
                    .any(|key| payload.get(*key).is_some_and(Value::is_object)) =>
            {
                Some("command")
            }
            "timer.update" if payload.get("delivery").is_some_and(Value::is_object) => {
                Some("command")
            }
            "timer.update" => {
                return Ok(refusal(
                    "database_forbidden",
                    "SQLite timer updates require owned delivery",
                ));
            }
            _ => None,
        };
        if timer_kind.is_some()
            && (payload.get("user_id").and_then(Value::as_u64) != Some(self.owner)
                || payload.get("tenant_id").is_some_and(|tenant| tenant != ""))
        {
            return Ok(refusal(
                "database_forbidden",
                "Timer request escaped the configured owner",
            ));
        }
        let paper_build_task = if matches!(
            operation,
            "record.get" | "record.put" | "record.list" | "record.delete"
        ) && payload.get("namespace").and_then(Value::as_str)
            == Some(crate::contract::PAPER_BUILD_TASK_NAMESPACE)
        {
            let Some(kind) = paper_build_task_kind(self.owner, operation, payload) else {
                return Ok(refusal(
                    "database_forbidden",
                    "Paper build task escaped the configured owner or record operation",
                ));
            };
            Some(kind)
        } else {
            None
        };
        let resource_storage = crate::contract::resource_fabric_records();
        let resource_kind = if matches!(
            operation,
            "record.get" | "record.list" | "record.put" | "record.delete"
        ) && [
            "config",
            "native_manifest",
            "ssh_observation",
            "workspace_write",
        ]
        .iter()
        .any(|field| payload.get("namespace") == Some(&resource_storage[*field]))
        {
            let Some(kind) = resource_record_kind(self.owner, operation, payload) else {
                return Ok(refusal(
                    "database_forbidden",
                    "Resource record escaped the configured owner or record operation",
                ));
            };
            Some(kind)
        } else {
            None
        };
        let scheduler_kind = match operation {
            "scheduler.task.get" | "scheduler.task.list" | "scheduler.poll.log" => Some("query"),
            "scheduler.task.delete"
                if payload.get("owner_delete").and_then(Value::as_bool) == Some(true) =>
            {
                Some("command")
            }
            "scheduler.task.update"
                if payload.get("manual_delivery").is_some_and(Value::is_object) =>
            {
                Some("command")
            }
            "scheduler.task.update"
                if payload.get("owner_control").is_some_and(Value::is_object) =>
            {
                Some("command")
            }
            _ => None,
        };
        if scheduler_kind.is_some()
            && (payload.get("user_id").and_then(Value::as_u64) != Some(self.owner)
                || payload.get("tenant_id").is_some_and(|tenant| tenant != ""))
        {
            return Ok(refusal(
                "database_forbidden",
                "Scheduled task request escaped the configured owner",
            ));
        }
        if matches!(
            operation,
            "research.artifacts.get" | "research.directions.list"
        ) {
            let scope_matches = payload.get("user_id").and_then(Value::as_u64) == Some(self.owner)
                && payload.get("tenant_id").is_none_or(|tenant| tenant == "");
            let request_matches = if operation == "research.artifacts.get" {
                exact_lower_hex(payload.get("paper_hash").and_then(Value::as_str), 32)
                    && payload
                        .get("lang")
                        .and_then(Value::as_str)
                        .is_some_and(|lang| {
                            !lang.trim().is_empty()
                                && lang.chars().count() <= 32
                                && !lang.contains(':')
                        })
            } else {
                payload.get("limit").is_none_or(|limit| {
                    limit
                        .as_u64()
                        .is_some_and(|value| (1..=1000).contains(&value))
                })
            };
            if !scope_matches || !request_matches {
                return Ok(refusal(
                    "database_forbidden",
                    "Research direction read escaped the configured scope",
                ));
            }
        }
        if matches!(
            operation,
            "research.workspace.get" | "research.workspace.put"
        ) && (payload.get("user_id").and_then(Value::as_u64) != Some(self.owner)
            || payload.get("tenant_id").is_some_and(|tenant| tenant != "")
            || !exact_lower_hex(payload.get("paper_hash").and_then(Value::as_str), 32)
            || !matches!(
                payload.get("lang").and_then(Value::as_str),
                Some("en" | "zh")
            ))
        {
            return Ok(refusal(
                "database_forbidden",
                "Research workspace request escaped the configured scope",
            ));
        }
        if operation == "research.workspace.put" {
            let settlement = match payload.get("expected_revision").and_then(Value::as_str) {
                Some("research-analysis-resume/v1") => Some((
                    "analysis_expected_revision",
                    "analysis_settlement",
                    "analyze",
                )),
                Some("research-manuscript-resume/v1") => Some((
                    "manuscript_expected_revision",
                    "manuscript_settlement",
                    "manuscript",
                )),
                _ => None,
            };
            let revision_field = settlement.map_or("expected_revision", |(field, _, _)| field);
            let revision = payload.get(revision_field).and_then(Value::as_u64);
            let updated_at = payload.get("updated_at").and_then(Value::as_u64);
            let ordinary_workspace = payload.get("workspace").is_some_and(|workspace| {
                workspace.is_object()
                    && workspace["revision"].as_u64()
                        == revision.and_then(|value| value.checked_add(1))
                    && workspace["updated_at"].as_u64() == updated_at
                    && workspace.get("lang") == payload.get("lang")
            });
            let exact_payload = if let Some((_, field, action)) = settlement {
                payload.len() == 8
                    && payload.get(field).is_some_and(|settlement| {
                        settlement["terminal"]["action"] == action
                            && settlement["terminal"]["user_id"].as_u64() == Some(self.owner)
                            && settlement["terminal"]["status"] == "done"
                            && payload.get("workspace")
                                == settlement["terminal"]["result"].get("workspace")
                            && (action != "analyze" || settlement["evidence"].is_object())
                    })
            } else {
                payload.len() == 6
            };
            if !exact_payload || revision.is_none() || updated_at.is_none() || !ordinary_workspace {
                return Ok(refusal(
                    "database_forbidden",
                    "Research workspace commit is outside the ordinary owner CAS transport",
                ));
            }
        }
        if matches!(
            operation,
            "turn.sync.changes"
                | "turn.sync.page"
                | "turn.sync.round_directory"
                | "turn.sync.snapshot"
        ) && (payload.get("user_id").and_then(Value::as_u64) != Some(self.owner)
            || payload.get("tenant_id").is_some_and(|tenant| tenant != ""))
        {
            return Ok(refusal(
                "database_forbidden",
                "Conversation sync read escaped the configured owner",
            ));
        }
        let conversation_diagnostic =
            self.capabilities.supports_native_execution && operation == "conversation.diagnostic";
        if conversation_diagnostic
            && (payload.get("user_id").and_then(Value::as_u64) != Some(self.owner)
                || payload.contains_key("tenant_id"))
        {
            return Ok(refusal(
                "database_forbidden",
                "Conversation diagnostic escaped the configured owner",
            ));
        }
        let daily_cost_read =
            self.capabilities.supports_native_execution && operation == "daily_cost.latest";
        if daily_cost_read
            && (payload.get("user_id").and_then(Value::as_u64) != Some(self.owner)
                || payload.len() != 1)
        {
            return Ok(refusal(
                "database_forbidden",
                "Daily cost read escaped the configured owner",
            ));
        }
        let research_index = operation == "record.list"
            && payload.get("namespace") == Some(&crate::contract::research_publication()["index"]);
        if research_index && !research_index_list(self.owner, payload) {
            return Ok(refusal(
                "database_forbidden",
                "Research index request escaped the configured owner",
            ));
        }
        let publication_contract = crate::contract::research_publication();
        let publication_pair = payload.get("publication_pair");
        let discovery_publication = operation == "record.put"
            && payload.get("namespace") == Some(&publication_contract["runs"])
            && match payload.get("expected_version") {
                Some(protocol) if protocol == &publication_contract["acknowledged_protocol"] => {
                    publication_pair.is_none()
                }
                Some(protocol)
                    if protocol == &publication_contract["legacy_protocol"]
                        || protocol == &publication_contract["protocol"] =>
                {
                    publication_pair.is_some_and(Value::is_array)
                }
                _ => false,
            }
            && payload.get("user_id").and_then(Value::as_u64) == Some(self.owner)
            && payload
                .get("research_resume_record_version")
                .is_some_and(Value::is_u64)
            && payload
                .get("research_resume_index_version")
                .is_some_and(Value::is_u64)
            && research_keyed_record(self.owner, payload);
        let discovery_review = operation == "record.put"
            && payload.get("namespace") == Some(&crate::contract::research_publication()["runs"])
            && payload.get("expected_version").and_then(Value::as_str)
                == crate::contract::research_budget()["x-tofu-review-dispatch"].as_str()
            && payload.get("research_review").is_some_and(Value::is_object)
            && research_keyed_record(self.owner, payload);
        let cached_discovery_protocol =
            &crate::contract::research_budget()["x-tofu-cached-discovery"];
        let cached_discovery = operation == "record.put"
            && self.worker_owner_scope
            && payload.get("namespace") == Some(&crate::contract::research_publication()["runs"])
            && ((payload.get("expected_version") == Some(&cached_discovery_protocol["birth"])
                && payload.get("research_birth").is_some_and(Value::is_object))
                || (payload.get("expected_version")
                    == Some(&cached_discovery_protocol["harvest"])
                    && payload.get("worker_claim").is_some_and(Value::is_object)))
            && payload.get("tenant_id").is_none_or(|value| value == "")
            && research_keyed_record(self.owner, payload);
        let survey_map = operation == "record.put"
            && self.worker_owner_scope
            && payload.get("namespace") == Some(&crate::contract::research_publication()["runs"])
            && payload.get("expected_version")
                == Some(&crate::contract::research_budget()["x-tofu-survey-map"])
            && payload
                .get("research_survey_map")
                .is_some_and(Value::is_object)
            && payload.get("worker_claim").is_some_and(Value::is_object)
            && payload.get("tenant_id").is_none_or(|value| value == "")
            && research_keyed_record(self.owner, payload);
        let discovery_ideate = operation == "record.put"
            && self.worker_owner_scope
            && payload.get("namespace") == Some(&crate::contract::research_publication()["runs"])
            && payload.get("expected_version")
                == Some(&crate::contract::research_budget()["x-tofu-ideate-dispatch"])
            && payload.get("research_ideate").is_some_and(Value::is_object)
            && payload.get("worker_claim").is_some_and(Value::is_object)
            && payload.get("tenant_id").is_none_or(|value| value == "")
            && research_keyed_record(self.owner, payload);
        let discovery_seeds = operation == "record.put"
            && self.worker_owner_scope
            && payload.get("namespace") == Some(&crate::contract::research_publication()["runs"])
            && payload.get("expected_version") == Some(&cached_discovery_protocol["seeds"])
            && payload
                .get("research_discovery_seeds")
                .is_some_and(Value::is_object)
            && payload.get("worker_claim").is_some_and(Value::is_object)
            && payload.get("tenant_id").is_none_or(|value| value == "")
            && research_keyed_record(self.owner, payload);
        use tofu_contracts::desktop_pairing as desktop;
        let desktop_record = desktop_read.is_none()
            && self.desktop_pairing
            && desktop::sqlite_record(self.owner, operation, payload);
        let desktop_policy = operation == "record.device_policy_commit"
            && self.desktop_confirmation
            && (desktop::sqlite_confirmation(self.owner, payload).is_some()
                || desktop::sqlite_rename(self.owner, payload).is_some()
                || desktop::sqlite_ceiling(self.owner, payload).is_some()
                || (self.desktop_defaults
                    && desktop::sqlite_defaults(self.owner, operation, payload)));
        let desktop_defaults = operation == "record.put"
            && self.desktop_defaults
            && desktop::sqlite_defaults(self.owner, operation, payload);
        let desktop_replacement = self.desktop_replacement
            && operation == "record.put"
            && desktop::sqlite_replacement(payload, self.owner);
        let desktop_observation = operation == "credential.touch"
            && payload.contains_key(tofu_contracts::desktop_device_waits::OBSERVE);
        if desktop_observation {
            if !self.desktop_connection_observation {
                return Ok(refusal(
                    "database_unsupported",
                    "SQL Sidecar desktop observation is unavailable",
                ));
            }
            if tofu_contracts::desktop_device_waits::observed_sqlite(self.owner, payload).is_none()
            {
                return Ok(refusal(
                    "database_forbidden",
                    "Desktop observation escaped the configured owner",
                ));
            }
        }
        let device_wait_kind = if operation.starts_with("record.")
            && tofu_contracts::desktop_device_waits::namespace(payload).is_some()
        {
            if !self.desktop_device_waits {
                return Ok(refusal(
                    "database_unsupported",
                    "SQL Sidecar desktop waits are unavailable",
                ));
            }
            if payload.contains_key(tofu_contracts::desktop_device_waits::REGISTER)
                && !self.desktop_device_wait_registration
            {
                return Ok(refusal(
                    "database_unsupported",
                    "SQL Sidecar desktop wait registration is unavailable",
                ));
            }
            if payload.contains_key(tofu_contracts::desktop_device_waits::DELIVER)
                && !self.desktop_device_wait_delivery
            {
                return Ok(refusal(
                    "database_unsupported",
                    "SQL Sidecar desktop wait delivery is unavailable",
                ));
            }
            let scope =
                tofu_contracts::desktop_device_waits::sqlite_kind(self.owner, operation, payload);
            if scope.is_none() {
                return Ok(refusal(
                    "database_forbidden",
                    "Desktop wait request escaped the configured owner",
                ));
            }
            scope
        } else {
            None
        };
        use tofu_contracts::conversation_task_read::{
            attempt_id, NATIVE_BOUNDS_SCOPE, NATIVE_EVENTS_SCOPE, NATIVE_ROUND_RECEIPTS_SCOPE,
            ROUND_RECEIPT_TYPES,
        };
        let conversation_attempt_scope = match operation {
            "event.bounds"
                if self.conversation_attempt_bounds
                    && payload
                        .keys()
                        .all(|key| matches!(key.as_str(), "task_id" | "user_id")) =>
            {
                Some(NATIVE_BOUNDS_SCOPE)
            }
            "event.list"
                if self.conversation_attempt_round_receipts
                    && payload.get("types") == Some(&json!(ROUND_RECEIPT_TYPES))
                    && payload.keys().all(|key| {
                        matches!(
                            key.as_str(),
                            "task_id" | "user_id" | "after_sequence" | "limit" | "types"
                        )
                    }) =>
            {
                Some(NATIVE_ROUND_RECEIPTS_SCOPE)
            }
            "event.list"
                if self.conversation_attempt_events
                    && payload.keys().all(|key| {
                        matches!(
                            key.as_str(),
                            "task_id" | "user_id" | "after_sequence" | "limit"
                        )
                    }) =>
            {
                Some(NATIVE_EVENTS_SCOPE)
            }
            _ => None,
        }
        .filter(|_| {
            payload
                .get("task_id")
                .and_then(Value::as_str)
                .and_then(attempt_id)
                .is_some()
        });
        let conversation_attempt_timing_list = self.conversation_attempt_timing_list
            && operation == "turn.timing_trace.list"
            && payload.get("user_id").and_then(Value::as_u64) == Some(self.owner)
            && payload
                .get("include_request_counts")
                .is_none_or(Value::is_boolean)
            && payload.keys().all(|key| {
                matches!(
                    key.as_str(),
                    "conversation_id"
                        | "user_id"
                        | "limit"
                        | "before_created_at"
                        | "include_request_counts"
                )
            });
        let conversation_wire_read = match operation {
            "event.inspector_summary" => payload
                .keys()
                .all(|field| matches!(field.as_str(), "conversation_id" | "user_id" | "task_ids")),
            "event.list" => {
                payload.get("types")
                    == Some(&json!(
                        tofu_contracts::conversation_task_read::WIRE_SNAPSHOT_TYPES
                    ))
                    && payload.keys().all(|field| {
                        matches!(
                            field.as_str(),
                            "conversation_id"
                                | "user_id"
                                | "task_id"
                                | "types"
                                | "after_sequence"
                                | "limit"
                        )
                    })
            }
            _ => false,
        } && payload.get("user_id").and_then(Value::as_u64)
            == Some(self.owner)
            && payload
                .get("conversation_id")
                .and_then(Value::as_str)
                .is_some();
        let owned_task_replay = operation == "task_results.replay_get"
            && payload.get("user_id").and_then(Value::as_u64) == Some(self.owner)
            && payload.keys().all(|field| {
                matches!(
                    field.as_str(),
                    "key" | "user_id" | "include_terminal_payload" | "include_metadata"
                )
            });
        let conversation_result_list = operation == "task_results.summary_list"
            && payload.get("user_id").and_then(Value::as_u64) == Some(self.owner)
            && payload
                .get("conv_id")
                .and_then(Value::as_str)
                .is_some_and(|id| !id.is_empty())
            && payload.keys().all(|field| {
                matches!(
                    field.as_str(),
                    "conv_id" | "user_id" | "limit" | "scan_limit" | "order_by"
                )
            });
        let cost_experiment_report = operation == "task_results.cost_experiment_scan";
        if cost_experiment_report
            && (payload.get("user_id").and_then(Value::as_u64) != Some(self.owner)
                || !payload.keys().all(|field| {
                    matches!(
                        field.as_str(),
                        "user_id"
                            | "completed_at_gte"
                            | "experiment_id"
                            | "limit"
                            | "scan_limit"
                            | "after_key"
                    )
                }))
        {
            return Ok(refusal(
                "database_forbidden",
                "Cost experiment scan escaped its configured owner",
            ));
        }
        let mailbox_transport = project_mailbox_transport(self.owner, operation, payload);
        if payload.contains_key("project_mailbox_binding") && mailbox_transport.is_none() {
            return Ok(refusal(
                "database_forbidden",
                "Project mailbox request escaped its scoped binding",
            ));
        }
        let tool_archive_kind =
            if payload.contains_key(tofu_contracts::tool_archive_records::CONVERSATION) {
                let Some(scope) = tofu_contracts::tool_archive_records::scope(
                    self.owner,
                    operation,
                    payload,
                    |bytes| format!("{:x}", Sha256::digest(bytes)),
                ) else {
                    return Ok(refusal(
                        "database_forbidden",
                        "Tool archive escaped its configured scope",
                    ));
                };
                Some(scope.kind)
            } else {
                None
            };
        let tool_archive = tool_archive_kind.is_some();
        let working_facts_kind = if tofu_contracts::working_facts_records::owns(payload) {
            let Some((kind, _)) = tofu_contracts::working_facts_records::sqlite_scope(
                self.owner,
                operation,
                payload,
                |bytes| format!("{:x}", Sha256::digest(bytes)),
            ) else {
                return Ok(refusal(
                    "database_forbidden",
                    "Working facts record escaped its owner or conversation",
                ));
            };
            Some(kind)
        } else {
            None
        };
        let acceptance_kind = if tofu_contracts::acceptance_records::owns(payload) {
            let Some((kind, _)) = tofu_contracts::acceptance_records::sqlite_scope(
                self.owner,
                operation,
                payload,
                |bytes| format!("{:x}", Sha256::digest(bytes)),
            ) else {
                return Ok(refusal(
                    "database_forbidden",
                    "Review record escaped its owner or target",
                ));
            };
            Some(kind)
        } else {
            None
        };
        let automation_kind = if automation::owns_operation(operation, payload) {
            if !self.automation_execution {
                return Ok(refusal(
                    "database_unsupported",
                    "SQL Sidecar automation authority is unavailable",
                ));
            }
            let Some(kind) = automation::operation_kind(self.owner, operation, payload) else {
                return Ok(refusal(
                    "database_forbidden",
                    "Automation operation escaped its owner or tenant",
                ));
            };
            Some(kind)
        } else {
            None
        };
        let integration_command = match operation {
            "integration.workspace.submit" | "integration.workspace.retry" => {
                payload
                    .get("workspace_witness")
                    .is_some_and(Value::is_object)
                    && payload
                        .get("queue_request_id")
                        .and_then(Value::as_str)
                        .is_some_and(|id| Some(id) == command_id)
            }
            "integration.workspace.claim_next" => {
                payload.get("native_advance").is_some_and(Value::is_object)
            }
            _ => false,
        } && self.project_integration
            && payload.get("user_id").and_then(Value::as_u64) == Some(self.owner);
        let assignment_publication = self.assignment_publication
            && payload.get("user_id").and_then(Value::as_u64) == Some(self.owner)
            && match operation {
                "integration.workspace.submit" => payload
                    .get("assignment_publication")
                    .is_some_and(Value::is_object),
                "integration.workspace.claim_next" => payload
                    .get("assignment_progress")
                    .is_some_and(Value::is_object),
                _ => false,
            };
        let settled_edit = self.settled_turn_edit
            && operation == "turn.projection.update"
            && owned_settled_projection_edit(self.owner, payload);
        let live_guidance = (operation == "turn.projection.update"
            && attended_live_guidance(self.owner, payload))
        .then_some(
            match (self.managed_live_guidance, self.coordinator_live_guidance) {
                (true, _) => Some(SQLITE_MANAGED_SCOPE),
                (false, true) => Some(SQLITE_COORDINATOR_SCOPE),
                _ => None,
            },
        )
        .flatten();
        let managed_late_guidance = self.managed_late_guidance
            && operation == "turn.attempt.create"
            && payload.get("operation").and_then(Value::as_str) == Some("answer_guidance")
            && payload
                .get("conversation_id")
                .and_then(Value::as_str)
                .is_some_and(|conversation| {
                    payload
                        .get("config")
                        .and_then(Value::as_object)
                        .is_some_and(|config| {
                            tofu_contracts::live_guidance::managed_source(
                                config,
                                self.owner,
                                conversation,
                            )
                        })
                });
        let resume_plan_read = self.turn_event_owner_scope
            && operation == "turn.resume.plan.read"
            && payload.len() == 5
            && payload.get("user_id").and_then(Value::as_u64).is_some()
            && payload
                .get("projection_revision")
                .and_then(Value::as_i64)
                .is_some_and(|revision| revision >= 0)
            && ["conversation_id", "turn_id", "attempt_id"]
                .into_iter()
                .all(|field| {
                    payload
                        .get(field)
                        .and_then(Value::as_str)
                        .is_some_and(|value| !value.is_empty())
                });
        let coordinator_report_publication = operation == coordinator_report::PUBLISH_OPERATION;
        if coordinator_report_publication {
            if !self.coordinator_report_publication {
                return Ok(refusal(
                    "database_unsupported",
                    "Coordinator report publication requires the scoped Worker authority",
                ));
            }
            let report = serde_json::from_value::<coordinator_report::Publication>(Value::Object(
                payload.clone(),
            ));
            if !report.is_ok_and(|report| report.scope.owner == self.owner && report.valid()) {
                return Ok(refusal(
                    "database_forbidden",
                    "Coordinator report request escaped the configured owner",
                ));
            }
        }
        let router_report_delivery = operation == router_report_notice::DELIVER_OPERATION;
        if router_report_delivery {
            if !self.router_report_notice {
                return Ok(refusal(
                    "database_unsupported",
                    "Router report delivery requires the scoped Worker authority",
                ));
            }
            let delivery = serde_json::from_value::<router_report_notice::Delivery>(Value::Object(
                payload.clone(),
            ));
            if !delivery.is_ok_and(|delivery| delivery.user_id == self.owner && delivery.valid()) {
                return Ok(refusal(
                    "database_forbidden",
                    "Router report delivery escaped the configured owner",
                ));
            }
        }
        let scheduled_compaction =
            if matches!(operation, "record.get" | "record.put" | "record.delete")
                && payload.get("namespace").and_then(Value::as_str)
                    == Some(SCHEDULED_COMPACTION_NAMESPACE)
            {
                if payload.contains_key(tofu_contracts::scheduled_compaction::CLAIM)
                    && !self.turn_event_owner_scope
                {
                    return Ok(refusal(
                        "database_unsupported",
                        "Scheduled compaction requires the scoped Worker authority",
                    ));
                }
                let Some(kind) = scheduled_compaction_kind(self.owner, operation, payload) else {
                    return Ok(refusal(
                        "database_forbidden",
                        "Scheduled compaction record escaped the configured owner",
                    ));
                };
                Some(kind)
            } else {
                None
            };
        let background_receipt = if matches!(operation, "queue.list" | "queue.enqueue") {
            let Some(kind) = background_receipt_kind(self.owner, operation, payload, command_id)
            else {
                return Ok(refusal(
                    "database_forbidden",
                    "Background command receipt escaped the configured owner or queue scope",
                ));
            };
            Some(kind)
        } else {
            None
        };
        let kind = if background_receipt.is_some() {
            background_receipt
        } else if automation_kind.is_some() {
            automation_kind
        } else if scheduled_compaction.is_some() {
            scheduled_compaction
        } else if working_facts_kind.is_some() {
            working_facts_kind
        } else if tool_archive {
            tool_archive_kind
        } else if acceptance_kind.is_some() {
            acceptance_kind
        } else if mailbox_transport.is_some() {
            mailbox_transport
        } else if integration_command
            || assignment_publication
            || coordinator_report_publication
            || router_report_delivery
            || account_command
            || board_write
            || deadline_delivery
            || deadline_recovery
            || report_read_update
            || report_link_create
            || settled_edit
            || live_guidance.is_some()
            || coordination_provision
        {
            Some("command")
        } else if scoped_read
            || password_authentication
            || timer_watch
            || conversation_watch
            || worker_watch
            || swarm_watch
            || conversation_attempt_scope.is_some()
            || conversation_attempt_timing_list
            || conversation_wire_read
            || conversation_result_list
            || owned_task_replay
            || cost_experiment_report
            || resume_plan_read
            || conversation_diagnostic
            || daily_cost_read
        {
            Some("query")
        } else if device_wait_kind.is_some() {
            device_wait_kind
        } else if paper_build_task.is_some() {
            paper_build_task
        } else if resource_kind.is_some() {
            resource_kind
        } else if desktop_policy || desktop_replacement || desktop_defaults {
            Some("command")
        } else if desktop_record {
            Some(if matches!(operation, "record.get" | "record.list") {
                "query"
            } else {
                "command"
            })
        } else if myday_record || ui_language_record {
            Some(if operation == "record.put" {
                "command"
            } else {
                "query"
            })
        } else if scheduler_kind.is_some() {
            scheduler_kind
        } else if research_index
            || coordination_bindings
            || desktop_read == Some(true)
            || channel_outbox_read == Some(true)
            || router_read == Some(true)
            || project_coordination_read == Some(true)
        {
            Some("query")
        } else if timer_kind.is_some() {
            timer_kind
        } else if owned_credential_operation.is_some() {
            owned_credential_operation
        } else if role_admission
            || discovery_publication
            || discovery_review
            || cached_discovery
            || survey_map
            || discovery_ideate
            || discovery_seeds
            || (self.turn_event_owner_scope
                && operation == "turn.attempt.create"
                && payload
                    .get("dispatch_principal")
                    .is_some_and(Value::is_object)
                && match payload.get("operation").and_then(Value::as_str) {
                    Some("regenerate") => true,
                    Some("continue" | "checkpoint_resume") => {
                        ordinary_checkpoint_attempt(self.owner, payload)
                            || coordinator_checkpoint_attempt(self.owner, payload)
                    }
                    Some("answer_guidance") => {
                        (managed_late_guidance
                            || coordinator_checkpoint_attempt(self.owner, payload))
                            && payload
                                .get("resume_anchor")
                                .is_none_or(|anchor| anchor.is_null() || anchor.is_object())
                            && payload
                                .get("config")
                                .and_then(|config| config.get("_humanGuidanceAnswer"))
                                .is_some_and(Value::is_object)
                    }
                    _ => false,
                })
            || (operation == "knowledge.settings.patch"
                && match payload.get("visual_enrichment") {
                    None => payload.get("enabled").is_some_and(Value::is_boolean),
                    Some(Value::Bool(_)) => payload.get("enabled").is_none_or(Value::is_boolean),
                    _ => false,
                })
            || (operation == "knowledge.asset.claim" && payload.len() == 1)
            || (operation == "knowledge.asset.update"
                && payload
                    .get("expected_claim_updated_at")
                    .and_then(Value::as_f64)
                    .is_some_and(|timestamp| timestamp.is_finite() && timestamp > 0.0))
            || (operation == "knowledge.document.replace"
                && payload
                    .get("expected_updated_at")
                    .is_some_and(Value::is_number))
            || (operation == "knowledge.document.patch"
                && payload.get("expected_sha256").is_some_and(Value::is_string)
                && matches!(
                    (
                        payload.get("expected_scope").and_then(Value::as_str),
                        payload
                            .get("updates")
                            .and_then(|updates| updates.get("scope"))
                            .and_then(Value::as_str),
                    ),
                    (Some(_), Some("library" | "shared")) | (Some("shared"), Some("attachment"))
                ))
        {
            Some("command")
        } else if chat_stop_kind.is_some() {
            chat_stop_kind
        } else if ((streaming_chat_checkpoint || streaming_chat_delta)
            && self.chat_stream_checkpoint)
            || (free_agent_checkpoint && self.free_agent_checkpoint)
            || client_tool_checkpoint
            || client_tool_events
            || (blocking_chat_checkpoint
                && !streaming_chat_checkpoint
                && !free_agent_checkpoint
                && self.blocking_chat_completion)
        {
            Some("command")
        } else if blocking_chat_replay || blocking_chat_event_read || client_tool_replay_page {
            Some("query")
        } else if role_operation.is_some() {
            role_operation
        } else if definition_kind.is_some() {
            definition_kind
        } else {
            supported_kind(
                operation,
                self.worker_owner_scope,
                self.turn_event_owner_scope,
                self.manual_compaction,
            )
        };
        let kind = match environments::operation_kind(self.owner, operation, payload) {
            Ok(environment) => environment.or(kind),
            Err(()) => {
                return Ok(refusal(
                    "database_forbidden",
                    "Environment storage request escaped its configured scope",
                ));
            }
        };
        let kind = match trading::operation_kind(self.owner, operation, payload) {
            Ok(trading) => trading.or(kind),
            Err(()) => {
                return Ok(refusal(
                    "database_forbidden",
                    "Trading storage request escaped its configured owner",
                ));
            }
        };
        let swarm_session_read = matches!(operation, "swarm.session.get" | "swarm.agents.page");
        let swarm_archive_read =
            operation == "record.get" && owned_swarm_run_result(self.owner, payload);
        if (swarm_session_read || swarm_archive_read)
            && (payload.get("user_id").and_then(Value::as_u64) != Some(self.owner)
                || payload.get("tenant_id").is_some_and(|tenant| tenant != ""))
        {
            return Ok(refusal(
                "database_forbidden",
                "Swarm read escaped the configured owner",
            ));
        }
        let swarm_archive_read = self.swarm_status_reads && swarm_archive_read;
        let swarm_dispatch = operation == "swarm.session.save"
            && matches!(
                payload.get("save_mode").and_then(Value::as_str),
                Some(
                    tofu_contracts::swarm_native_dispatch::LAUNCH_MODE
                        | "native_worker_start"
                        | "native_worker_complete"
                )
            );
        if swarm_dispatch
            && (payload
                .get("user_id")
                .is_some_and(|owner| owner.as_u64() != Some(self.owner))
                || payload.get("tenant_id").is_some_and(|tenant| tenant != ""))
        {
            return Ok(refusal(
                "database_forbidden",
                "Swarm dispatch escaped the configured owner",
            ));
        }
        let kind = if self.native_swarm && swarm_dispatch {
            Some("command")
        } else if self.swarm_status_reads && swarm_session_read {
            Some("query")
        } else {
            kind
        };
        if tofu_contracts::storage_protocol::native_only_storage_operation(operation).is_some() {
            return Ok(refusal(
                "database_unsupported",
                "Storage operation requires the native TofuDB authority",
            ));
        }
        let Some(kind) = kind else {
            return Ok(refusal(
                "database_unsupported",
                "SQL Sidecar operation has no verified owner-scoped transport",
            ));
        };
        let role_progress = role_operation.is_some() && operation == "orchestration.event.project";
        if !role_progress
            && ((matches!(kind, "query" | "command")
                && (kind == "command") != command_id.is_some())
                || (kind == "maintenance" && command_id.is_none()))
        {
            return Ok(refusal(
                "database_protocol_error",
                "SQL Sidecar operation kind mismatch",
            ));
        }
        let wallet = !scoped_read
            && matches!(
                operation,
                "tenant.user.get"
                    | "billing.wallet.get"
                    | "billing.ledger.find"
                    | "billing.wallet.apply"
                    | "billing.wallet.settle"
            );
        let draft_record = matches!(operation, "record.get" | "record.put")
            && payload.get("namespace").and_then(Value::as_str)
                == Some(tofu_contracts::research_protocol_draft::NAMESPACE);
        if draft_record
            && (!payload
                .get("key")
                .and_then(Value::as_str)
                .is_some_and(|key| {
                    tofu_contracts::research_protocol_draft::owned_key(self.owner, key)
                })
                || (operation == "record.put"
                    && payload
                        .get("value")
                        .and_then(|value| value["owner"].as_u64())
                        != Some(self.owner)))
        {
            return Ok(refusal(
                "database_forbidden",
                "Research protocol draft escaped the configured owner",
            ));
        }
        let manual_record = matches!(operation, "record.get" | "record.put")
            && payload.get("namespace").and_then(Value::as_str)
                == Some(COMPACTION_RESPONSE_NAMESPACE);
        let record_digest = if manual_record {
            payload
                .get("key")
                .and_then(Value::as_str)
                .and_then(|key| key.strip_prefix(COMPACTION_REQUEST_PREFIX))
                .filter(|digest| {
                    digest.len() == 64
                        && digest
                            .bytes()
                            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
                })
        } else {
            None
        };
        if (manual_record && !self.manual_compaction)
            || (operation == "record.put"
                && scheduled_compaction.is_none()
                && mailbox_transport.is_none()
                && device_wait_kind.is_none()
                && resource_kind.is_none()
                && paper_build_task.is_none()
                && !manual_record
                && !draft_record
                && !desktop_record
                && !desktop_replacement
                && !desktop_defaults
                && !myday_record
                && !ui_language_record
                && working_facts_kind.is_none()
                && acceptance_kind.is_none()
                && !discovery_publication
                && !discovery_review
                && !cached_discovery
                && !survey_map
                && !discovery_ideate
                && !discovery_seeds
                && !tool_archive
                && !board_write
                && !deadline_delivery
                && !deadline_recovery
                && !report_read_update
                && !report_link_create
                && !coordination_provision)
            || (operation == "turn.compact"
                && !payload.get("manual_archive").is_some_and(Value::is_object))
        {
            return Ok(refusal(
                "database_unsupported",
                "SQL Sidecar operation has no verified owner-scoped transport",
            ));
        }
        // This command already bound the credential owner to this connection.
        // Its separately signed account selectors belong to the target.
        let unscoped_owner = !account_command
            && (payload
                .get("owner_user_id")
                .is_some_and(|id| id.as_u64() != Some(self.owner))
                || (!wallet
                    && !account_selector_read
                    && payload
                        .get("user_id")
                        .is_some_and(|id| id.as_u64() != Some(self.owner))));
        let continuation_read_escaped =
            matches!(operation, "model_continuation.get" | "turn.context.read")
                && (payload.get("user_id").and_then(Value::as_u64) != Some(self.owner)
                    || payload.get("tenant_id").is_some_and(|tenant| tenant != "")
                    || payload.contains_key("continue_plan"));
        if unscoped_owner
            || continuation_read_escaped
            || (operation == "conversation.turn_usage"
                && (payload.get("user_id").and_then(Value::as_u64) != Some(self.owner)
                    || payload.get("tenant_id").is_some_and(|tenant| tenant != "")))
            || (operation.starts_with("project_brain.")
                && payload.get("owner_user_id").and_then(Value::as_u64) != Some(self.owner))
            || (wallet
                && !payload
                    .get("user_id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| !id.is_empty()))
            || (manual_record && record_digest.is_none())
            || ((paper_library_or_document_write(operation)
                || paper_podcast_write(operation)
                || paper_cache_read(operation))
                && payload.get("user_id").and_then(Value::as_u64) != Some(self.owner))
            || (conversation_lifecycle_write(operation)
                && (payload.get("user_id").and_then(Value::as_u64) != Some(self.owner)
                    || payload.get("tenant_id").is_some_and(|tenant| tenant != "")))
            || ((paper_library_read(operation)
                || paper_library_or_document_write(operation)
                || paper_podcast_write(operation)
                || paper_cache_read(operation)
                || operation == "turn.image.get")
                && payload.get("tenant_id").is_some_and(|tenant| tenant != ""))
            || (operation == "record.get"
                && scheduled_compaction.is_none()
                && automation_kind.is_none()
                && mailbox_transport.is_none()
                && device_wait_kind.is_none()
                && resource_kind.is_none()
                && paper_build_task.is_none()
                && !myday_record
                && desktop_read != Some(true)
                && !desktop_record
                && !manual_record
                && !draft_record
                && !ui_language_record
                && working_facts_kind.is_none()
                && !tool_archive
                && acceptance_kind.is_none()
                && !(role_record && role_operation.is_some())
                && router_read != Some(true)
                && project_coordination_read != Some(true)
                && !swarm_archive_read
                && channel_outbox_read != Some(true)
                && !owner_keyed_record(self.owner, payload)
                && !research_keyed_record(self.owner, payload)
                && !research_action_resume_record(self.owner, payload))
        {
            return Ok(refusal(
                "database_forbidden",
                "SQL Sidecar request escaped the configured owner",
            ));
        }
        let model_routing = matches!(
            operation,
            "model_routing.get"
                | "model_routing.commit"
                | "model_routing.migration_receipt"
                | "model_routing.migration_receipt.put"
                | "model_routing.secret.get"
                | "model_routing.secret.list"
                | "model_routing.secret.put"
                | "model_routing.secret.delete"
                | "model_routing.secret.prune"
        );
        let owner_user_id_operation = model_routing
            || operation.starts_with("provider.")
            || operation.starts_with("desktop.egress_agent.")
            || operation.starts_with("browser.site_observation.")
            || operation.starts_with("turn.ledger.")
            || operation.starts_with("turn.compaction.")
            || matches!(operation, "turn.frame.fold" | "turn.rule_board.mutate");
        let tenant_escaped = automation_kind.is_none()
            && !account_command
            && !scoped_read
            && payload.get("tenant_id").is_some_and(|tenant| tenant != "");
        if (model_routing
            || owner_user_id_operation
            || role_admission
            || role_operation.is_some()
            || discovery_review
            || tenant_escaped)
            && payload.get("tenant_id").is_some_and(|tenant| tenant != "")
        {
            return Ok(refusal(
                "database_forbidden",
                if model_routing {
                    "SQL Sidecar model routing escaped the owner-only session"
                } else if discovery_review {
                    "SQL Sidecar Research review escaped the owner-only session"
                } else if role_admission || role_operation.is_some() {
                    "SQL Sidecar orchestration request escaped the owner-only session"
                } else {
                    "SQL Sidecar request escaped the owner-only session"
                },
            ));
        }
        if operation == "model_routing.secret.put" {
            // Match the rotation receipt to this generation after checking the
            // session's owner and tenant. Other producers keep their existing gate.
            let receipt_nonce =
                command_id.and_then(|id| id.strip_prefix(crate::CREDIT_ROTATION_STAGE_PREFIX));
            let nonce = payload
                .get("secret_reference")
                .and_then(Value::as_str)
                .and_then(|reference| reference.strip_prefix("mrs_"));
            if payload.get("owner_user_id").and_then(Value::as_u64) != Some(self.owner)
                || payload.get("tenant_id").and_then(Value::as_str) != Some("")
                || !exact_lower_hex(nonce, 32)
                || receipt_nonce != nonce
            {
                return Ok(refusal(
                    "database_forbidden",
                    "SQL Sidecar credit rotation stage escaped the configured scope",
                ));
            }
        }
        let mut body = payload.clone();
        if let Some(scope) = live_guidance {
            body.insert(scope.into(), Value::Bool(true));
        }
        if managed_late_guidance {
            body.insert(SQLITE_MANAGED_LATE_SCOPE.into(), Value::Bool(true));
        }
        if automation_kind.is_some() {
            body.remove(automation::TENANT_PROOF);
        }
        if mailbox_transport.is_some() {
            body.remove("project_mailbox_binding");
        }
        if timer_watch {
            body.remove("timer_schedule");
        }
        if chat_stop_kind.is_some() {
            body.insert(blocking_chat::STOP_SCOPE.into(), Value::Bool(true));
        }
        if blocking_chat_event_read {
            body.insert(blocking_chat::EVENTS_SCOPE.into(), Value::Bool(true));
        }
        if blocking_chat_replay {
            body.insert(blocking_chat::REPLAY_SCOPE.into(), Value::Bool(true));
        }
        if let Some(scope) = conversation_attempt_scope {
            body.insert(scope.into(), Value::Bool(true));
        }
        if report_read_update {
            body.insert(
                tofu_contracts::coordinator_report::mark_read_flag().into(),
                Value::Bool(true),
            );
        }
        if report_link_create {
            body.insert(
                tofu_contracts::coordinator_report::create_link_flag().into(),
                Value::Bool(true),
            );
        }
        if conversation_wire_read {
            body.insert(
                tofu_contracts::conversation_task_read::NATIVE_WIRE_SCOPE.into(),
                Value::Bool(true),
            );
        }
        if device_wait_kind.is_some() || desktop_observation {
            body.insert(
                tofu_contracts::desktop_device_waits::NATIVE_SCOPE.into(),
                Value::Bool(true),
            );
            body.insert("owner_user_id".into(), json!(self.owner));
        }
        if desktop_policy
            || desktop_replacement
            || desktop_defaults
            || desktop_record
            || desktop_read == Some(true)
        {
            body.insert("owner_user_id".into(), json!(self.owner));
        }
        if role_operation.is_some() && operation == "task_results.checkpoint" {
            body.insert("_nativeRoleCheckpoint".into(), Value::Bool(true));
        }
        if draft_record {
            body.insert("_nativeManualCompaction".into(), Value::Bool(true));
            body.insert("owner_user_id".into(), json!(self.owner));
        }
        if wallet || manual_record || operation == "turn.compact" {
            body.insert("_nativeManualCompaction".into(), Value::Bool(true));
            body.insert("owner_user_id".into(), json!(self.owner));
        }
        if let Some(digest) = record_digest {
            body.insert("key".into(), json!(format!("{}:{digest}", self.owner)));
        }
        if matches!(operation, "turn.event.record" | "turn.event.record_batch") {
            body.insert("_nativeOwnerScope".into(), Value::Bool(true));
        }
        if operation == "worker_job.claim_next" {
            // A lost response must replay this claim, never consume another job.
            body.insert("retain_claim".into(), Value::Bool(true));
        }
        if owner_user_id_operation || matches!(operation, "credential.exists" | "credential.touch")
        {
            body.insert("owner_user_id".into(), json!(self.owner));
        }
        if password_authentication {
            body.insert(
                password_session::LOOKUP_SCOPE_FIELD.into(),
                Value::Bool(true),
            );
        }
        if !timer_watch
            && !conversation_watch
            && !swarm_watch
            && !wallet
            && !scoped_read
            && !account_command
            && !coordinator_report_publication
            && !matches!(
                operation,
                "system.health"
                    | "system.metrics"
                    | "system.schema_version"
                    | "system.backup"
                    | "system.integrity_check"
                    | "system.preflight"
                    | "system.baseline"
                    | "system.reclaim"
            )
        {
            body.insert("user_id".into(), json!(self.owner));
        }
        // The legacy receipt table is shared across owners. Scope new receipt
        // identities to this vetted owner while preserving exact retry bytes.
        let receipt = command_id.filter(|_| kind == "command").map(|id| {
            format!(
                "native-sql:{}:{:x}",
                self.owner,
                Sha256::digest(id.as_bytes())
            )
        });
        let account_proof = receipt.as_deref().and_then(|receipt| {
            if let Some(patch) = account_patch {
                Some((
                    ADMIN_USER_PATCH_PROOF_FIELD,
                    patch.sqlite_proof_message(receipt),
                ))
            } else if let Some(key) = operator_key {
                Some((
                    OPERATOR_KEY_PROOF_FIELD,
                    key.sqlite_proof_message(operation, receipt),
                ))
            } else if let Some(mint) = admin_user_key_mint {
                Some((
                    ADMIN_USER_KEY_MINT_PROOF_FIELD,
                    mint.sqlite_proof_message(receipt),
                ))
            } else if let Some(create) = admin_user_create {
                Some((
                    ADMIN_USER_CREATE_PROOF_FIELD,
                    create.sqlite_proof_message(receipt),
                ))
            } else {
                password_session_mint.map(|mint| {
                    (
                        password_session::PROOF_FIELD,
                        mint.sqlite_proof_message(receipt),
                    )
                })
            }
        });
        if let Some((field, message)) = account_proof {
            use hmac::{Hmac, Mac};

            let message = message.map_err(|error| TransportError::Protocol(error.to_string()))?;
            let mut mac = Hmac::<Sha256>::new_from_slice(self.token.as_bytes())
                .map_err(|error| TransportError::Protocol(error.to_string()))?;
            mac.update(&message);
            body.insert(
                field.into(),
                Value::String(format!("{:x}", mac.finalize().into_bytes())),
            );
        }
        let request_id = uuid::Uuid::new_v4().to_string();
        // One contiguous write carries the length prefix and body together.
        let mut framed = vec![0; 4];
        serde_json::to_writer(
            &mut framed,
            &json!({
                "protocol":protocol(),"auth":self.token.as_ref(),"request_id":request_id,
                "deadline_unix_ms":deadline_unix_ms,"kind":kind,"operation":operation,
                "payload":body,"command_id":receipt,"keep_alive":true,
            }),
        )
        .map_err(|_| TransportError::Codec("SQL Sidecar request JSON cannot be encoded".into()))?;
        let length = framed.len() - 4;
        if length > wire_contract().1 {
            return Ok(refusal(
                "storage_payload_too_large",
                "SQL Sidecar frame exceeds the protocol limit",
            ));
        }
        framed[..4].copy_from_slice(&(length as u32).to_be_bytes());
        self.reusable = false;
        self.stream.write_all(&framed)?;
        let response = read_frame(&mut self.reader)?;
        if response["protocol"] != protocol() || response["request_id"] != request_id {
            return Err(TransportError::Protocol(
                "SQL Sidecar response identity mismatch".into(),
            ));
        }
        self.reusable = response["keep_alive"].is_object();
        match response["ok"].as_bool() {
            Some(true) if response.get("result").is_some() => Ok(WireResponse {
                status: 0,
                payload: Vec::new(),
                payload_value: Some({
                    let mut value = response["result"].clone();
                    if timer_watch {
                        value = json!({"cursor":value["cursor"]});
                    }
                    if conversation_watch {
                        if let Some(scopes) =
                            value.get_mut("conversations").and_then(Value::as_array_mut)
                        {
                            scopes.retain(|scope| scope["userId"].as_u64() == Some(self.owner));
                        }
                    }
                    // The existing schema marker only describes durable
                    // staging. Advertise dispatch after the authenticated
                    // SQLite handshake also verifies the resident path.
                    if operation == "system.schema_version" {
                        if let Some(schema) = value.as_object_mut() {
                            schema.remove("projectConsultationOwnerOnly");
                            if self.consultation_dispatch
                                && schema.get("projectConsultationDispatch") == Some(&json!(1))
                            {
                                schema.insert(
                                    "projectConsultationOwnerOnly".into(),
                                    Value::Bool(true),
                                );
                            } else {
                                schema.remove("projectConsultationDispatch");
                                schema.remove("projectFileGrantDispatch");
                                schema.remove("projectFileGrantDependencies");
                                schema.remove("projectConsultationTextDependencies");
                                schema.remove("projectConsultationLinkedRework");
                                schema.remove("projectConsultationSegmentedGrants");
                                schema.remove("projectScopeChangesWrite");
                                schema.remove("projectDispatchLegacyCutover");
                            }
                        }
                    }
                    if (operation == "credential.validate"
                        && value["owner_user_id"].as_u64() != Some(self.owner))
                        || (password_authentication
                            && value["user"]["owner_user_id"].as_u64() != Some(self.owner))
                    {
                        Value::Null
                    } else {
                        value
                    }
                }),
                error_code: None,
                error_message: None,
                retryable: false,
            }),
            Some(false) => {
                let error = &response["error"];
                let (Some(code), Some(message), Some(retryable)) = (
                    error["code"].as_str(),
                    error["message"].as_str(),
                    error["retryable"].as_bool(),
                ) else {
                    return Err(TransportError::Protocol(
                        "SQL Sidecar error frame is malformed".into(),
                    ));
                };
                Ok(WireResponse {
                    status: 1,
                    payload: Vec::new(),
                    payload_value: None,
                    error_code: Some(code.into()),
                    error_message: Some(message.into()),
                    retryable,
                })
            }
            _ => Err(TransportError::Protocol(
                "SQL Sidecar result frame is malformed".into(),
            )),
        }
    }

    fn request_many(
        &mut self,
        requests: &[(String, Map<String, Value>)],
        deadline: u64,
    ) -> TransportResult<Vec<Option<WireResponse>>> {
        requests
            .iter()
            .map(|(operation, payload)| self.request(operation, payload, None, deadline).map(Some))
            .collect()
    }

    fn interrupt_handle(&mut self) -> Option<crate::cancel::InterruptSocket> {
        self.stream
            .try_clone()
            .ok()
            .map(crate::cancel::InterruptSocket::Tcp)
    }

    fn probe_liveness(&mut self) -> bool {
        self.reusable && self.reader.buffer().is_empty() && idle_socket(&self.stream)
    }

    fn close(&mut self) {
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_outbox_reads_stay_in_the_configured_owner_and_index() {
        let scope = |operation, payload: Value| {
            channel_outbox_read_scope(7, operation, payload.as_object().unwrap())
        };
        let list = |prefix, field: &str, cursor| {
            json!({
                "namespace": "channels.v1", "user_id": 7, "prefix": prefix,
                "include_value": true, "limit": 32, (field): cursor,
            })
        };
        assert_eq!(
            scope(
                "record.get",
                json!({
                    "namespace": "channels.v1", "user_id": 7, "key": "u7/thread/github:fixture/repo#12",
                })
            ),
            Some(true)
        );
        assert_eq!(
            scope(
                "record.list",
                list("u7/audit/github/", "before_key", "u7/audit/github/~")
            ),
            Some(true)
        );
        assert_eq!(
            scope(
                "record.list",
                list("u7/audit/github/", "before_key", "u7/audit/wecom/~")
            ),
            Some(false)
        );
        assert_eq!(
            scope(
                "record.list",
                list("u8/audit/github/", "before_key", "u8/audit/github/~")
            ),
            Some(false)
        );
        assert_eq!(
            scope(
                "record.list",
                list(
                    "u7/outbox-active/",
                    "after_key",
                    "u7/outbox-active/github:fixture/repo#12/draft"
                )
            ),
            Some(true)
        );
        assert_eq!(
            scope(
                "record.list",
                list("u7/outbox-active/", "before_key", "u7/outbox-active/~")
            ),
            Some(false)
        );
    }

    #[test]
    fn initial_project_router_binding_requires_the_exact_owner_path_identity_and_receipt() {
        let mut request = json!({
            "namespace": "project.coordination.binding.v1",
            "key": "7:4c92ce3babb53d978d3b98d59b1368c1724e365237465ff9cda3b5526d80d05d",
            "value": {
                "user_id": 7,
                "projectPath": "/fixture/project",
                "conversationId": "coordinator-1285b3f292e1afff76b61d8712ad19f1"
            },
            "expected_version": 0
        });
        let receipt =
            "project-coordination:9b7d1ed82e5d2cd354095f017c37bb246d662649c3822695df27cc97cf6a8702";
        let accepts = |owner, operation, value: &Value, command_id| {
            initial_coordination_binding(owner, operation, value.as_object().unwrap(), command_id)
                .is_some()
        };
        assert!(accepts(7, "record.put", &request, Some(receipt)));
        assert!(!accepts(8, "record.put", &request, Some(receipt)));
        assert!(!accepts(7, "record.delete", &request, Some(receipt)));
        assert!(!accepts(7, "record.put", &request, None));
        assert!(!accepts(
            7,
            "record.put",
            &request,
            Some("unrelated-receipt")
        ));
        let mut injected = request.clone();
        injected["user_id"] = json!(7);
        assert!(accepts(7, "record.put", &injected, Some(receipt)));
        injected["user_id"] = json!(8);
        assert!(!accepts(7, "record.put", &injected, Some(receipt)));
        for (key, alternate) in [
            ("user_id", json!(8)),
            ("projectPath", json!("/fixture/unrelated")),
            ("conversationId", json!("coordinator-unrelated")),
        ] {
            let mut invalid = request.clone();
            invalid["value"][key] = alternate;
            assert!(!accepts(7, "record.put", &invalid, Some(receipt)));
        }
        request["expected_version"] = json!(1);
        assert!(!accepts(7, "record.put", &request, Some(receipt)));
    }

    #[test]
    fn replacement_project_router_binding_requires_the_create_identity_and_receipt() {
        let path = "/fixture/replaced-project";
        let key = format!("7:{:x}", Sha256::digest(path.as_bytes()));
        let identity = "1285b3f292e1afff76b61d8712ad19f1";
        let receipt = format!(
            "project-coordination:{:x}",
            Sha256::digest(format!("{key}\0create:{identity}").as_bytes())
        );
        let mut request = json!({
            "namespace": "project.coordination.binding.v1",
            "key": key,
            "value": {
                "user_id": 7,
                "projectPath": path,
                "conversationId": format!("coordinator-{identity}"),
            },
            "expected_version": 1,
        });
        let accepts = |owner, value: &Value, receipt: Option<&str>| {
            replacement_coordination_binding(
                owner,
                "record.put",
                value.as_object().unwrap(),
                receipt,
            )
            .is_some()
        };
        assert!(accepts(7, &request, Some(&receipt)));
        assert!(!accepts(8, &request, Some(&receipt)));
        assert!(!accepts(
            7,
            &request,
            Some("project-coordination:unrelated")
        ));
        let mut injected = request.clone();
        injected["user_id"] = json!(7);
        assert!(accepts(7, &injected, Some(&receipt)));
        injected["user_id"] = json!(8);
        assert!(!accepts(7, &injected, Some(&receipt)));
        request["expected_version"] = json!(0);
        assert!(!accepts(7, &request, Some(&receipt)));
        request["expected_version"] = json!(1);
        request["value"]["conversationId"] = json!("coordinator-not-hex");
        assert!(!accepts(7, &request, Some(&receipt)));
        request["value"]["conversationId"] = json!(format!("coordinator-{identity}"));
        request["key"] = json!("7:unrelated");
        assert!(!accepts(7, &request, Some(&receipt)));
    }

    #[test]
    fn project_coordination_reads_require_a_single_owned_record_partition() {
        let digest = "a".repeat(64);
        for namespace in [
            &crate::contract::project_coordination()["taskProgress"]["namespace"],
            crate::contract::project_shared_files_namespace(),
        ] {
            let request = |owner: u64, key: String| {
                json!({
                    "namespace": namespace, "user_id": owner, "key": key
                })
            };
            for (user, key, expected) in [
                (7, format!("7:{digest}"), true),
                (8, format!("7:{digest}"), false),
                (7, format!("8:{digest}"), false),
                (7, "7:".to_owned(), false),
            ] {
                let request = request(user, key);
                assert_eq!(
                    project_coordination_read_scope(7, "record.get", request.as_object().unwrap()),
                    Some(expected)
                );
                assert_eq!(
                    project_coordination_read_scope(7, "record.put", request.as_object().unwrap()),
                    None
                );
            }
        }
        for namespace in [
            &crate::contract::project_coordination()["taskProgress"]["historyNamespace"],
            &crate::contract::project_coordination()["reporting"]["linkNamespace"],
        ] {
            let owned = format!("7:{digest}:");
            for (prefix, cursor, tenant, expected) in [
                (owned.clone(), format!("{owned}item"), "", true),
                (owned.clone(), format!("8:{digest}:item"), "", false),
                ("7:".into(), format!("{owned}item"), "", false),
                (owned.clone(), format!("{owned}item"), "foreign", false),
            ] {
                let request = json!({
                    "namespace": namespace, "user_id": 7, "prefix": prefix,
                    "after_key": cursor, "tenant_id": tenant
                });
                assert_eq!(
                    project_coordination_read_scope(7, "record.list", request.as_object().unwrap()),
                    Some(expected)
                );
            }
            if namespace
                != &crate::contract::project_coordination()["taskProgress"]["historyNamespace"]
            {
                continue;
            }
            // The board fast path point-reads one exact owned history row
            // instead of paging the whole archive. That single-record read is
            // the same partition as the admitted list above.
            let task = "b".repeat(32);
            for (user, key, expected) in [
                (7, format!("7:{digest}:{task}"), true),
                (8, format!("7:{digest}:{task}"), false),
                (7, format!("8:{digest}:{task}"), false),
                (7, format!("7:{digest}:"), false),
                (7, format!("7:{digest}:short"), false),
                (7, format!("7:{digest}:{task}:extra"), false),
                (7, format!("7:{digest}:{}", "B".repeat(32)), false),
            ] {
                let request = json!({"namespace": namespace, "user_id": user, "key": key});
                assert_eq!(
                    project_coordination_read_scope(7, "record.get", request.as_object().unwrap()),
                    Some(expected),
                    "{request}"
                );
            }
        }
    }

    #[test]
    fn project_mailbox_transport_admits_only_the_bound_owner_and_append_slots() {
        let binding = r#"{"owner": 7, "project": "/owned", "recipient": "worker"}"#;
        let mailbox = format!("{:x}", Sha256::digest(binding.as_bytes()));
        let id = "ee7c35cf-31de-4ebc-8657-a52f61195072";
        let payload = json!({
            "user_id":7,"namespace":PROJECT_MAILBOX_NAMESPACE,"project_mailbox_binding":binding,
            "key":format!("{mailbox}:arrival:1"),"value":{"id":id,"state":"submitted"},"expected_version":0,
        });
        let transport = |owner, operation, payload: &Value| {
            project_mailbox_transport(owner, operation, payload.as_object().unwrap())
        };
        assert_eq!(transport(7, "record.put", &payload), Some("command"));
        assert_eq!(transport(8, "record.put", &payload), None);
        let mut altered = payload.clone();
        altered["key"] = json!(format!("{}:arrival:1", "0".repeat(64)));
        assert_eq!(transport(7, "record.get", &altered), None);
        altered["key"] = json!(mailbox);
        assert_eq!(transport(7, "record.get", &altered), Some("query"));
        assert_eq!(transport(7, "record.put", &altered), None);
        altered = payload.clone();
        altered["expected_version"] = json!(1);
        assert_eq!(transport(7, "record.put", &altered), None);
        altered["key"] = json!(format!("{mailbox}:message:{id}"));
        altered["value"] = json!({"segment":0});
        assert_eq!(transport(7, "record.put", &altered), None);
        altered["value"] = json!({"ticket":2});
        assert_eq!(transport(7, "record.put", &altered), Some("command"));
    }

    #[test]
    fn staging_marker_alone_does_not_enable_sql_consultation_dispatch() {
        use std::{net::TcpListener, thread};

        for (backend, advertise, events, expect_enabled) in [
            ("sqlite", false, 1, false),
            ("sqlite", true, 0, false),
            ("postgres", false, 1, false),
            ("postgres", true, 0, false),
            ("sqlite", true, 1, true),
            ("postgres", true, 1, true),
        ] {
            let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let port = listener.local_addr().unwrap().port();
            let responder = thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                let mut health = json!({
                    "backend":backend,"protocol":protocol(),"ownerScopedWorkerClaims":1,
                    "ownerScopedTurnEvents":events,
                });
                if advertise {
                    health["ownerScopedProjectConsultationDispatch"] = json!(1);
                }
                for (operation, result) in [
                    ("system.health", health),
                    (
                        "system.schema_version",
                        json!({"version":43,"projectConsultationDispatch":1}),
                    ),
                ] {
                    let request = read_frame(&mut stream).unwrap();
                    assert_eq!(request["auth"], "test-sidecar-token");
                    assert_eq!(request["operation"], operation);
                    let response = json!({
                        "protocol":protocol(),"request_id":request["request_id"],"ok":true,"result":result,
                        "keep_alive":{},
                    }).to_string();
                    stream
                        .write_all(&(response.len() as u32).to_be_bytes())
                        .unwrap();
                    stream.write_all(response.as_bytes()).unwrap();
                }
            });
            let connector = SqlConnector {
                host: "127.0.0.1".to_owned(),
                port,
                token: Arc::from("test-sidecar-token"),
                owner: 7,
                backend,
                capabilities: if backend == "postgres" {
                    crate::StorageBackend::Postgres.capabilities()
                } else {
                    crate::StorageBackend::Sqlite.capabilities()
                },
            };
            let mut session = connector.open(Duration::from_secs(10), None).unwrap();
            let response = session
                .request(
                    "system.schema_version",
                    &Map::new(),
                    None,
                    unix_ms_after(Duration::from_secs(10)),
                )
                .unwrap();
            let expected = if expect_enabled {
                json!({
                    "version": 43,
                    "projectConsultationDispatch": 1,
                    "projectConsultationOwnerOnly": true,
                })
            } else {
                json!({"version": 43})
            };
            assert_eq!(
                response.payload_value,
                Some(expected),
                "{backend} {advertise} {events}"
            );
            responder.join().unwrap();
        }
    }

    #[test]
    fn older_sql_sidecars_do_not_receive_owner_dependent_claims() {
        assert_eq!(
            supported_kind("billing.wallet.settle", true, true, false),
            None
        );
        assert_eq!(
            supported_kind("billing.wallet.settle", true, true, true),
            Some("command")
        );
        assert_eq!(
            supported_kind("worker_job.claim_next", false, false, false),
            None
        );
        assert_eq!(
            supported_kind("worker_job.claim_horizon", false, false, false),
            None
        );
        assert_eq!(
            supported_kind("worker_job.complete", false, false, false),
            None
        );
        assert_eq!(
            supported_kind("turn.attempt.start", false, false, false),
            None
        );
        assert_eq!(
            supported_kind("turn.event.record", true, false, false),
            None
        );
        assert_eq!(
            supported_kind("turn.event.record_batch", true, true, false),
            Some("command")
        );
        assert_eq!(
            supported_kind("worker_job.claim_next", true, false, false),
            Some("command")
        );
        assert_eq!(
            supported_kind("worker_job.get", false, false, false),
            Some("query")
        );
    }
}
