use std::io::{self, Read};
use std::net::{Shutdown, TcpStream};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Map, Value};
use tofu_contracts::live_guidance::{SQLITE_COORDINATOR_CAPABILITY, SQLITE_MANAGED_CAPABILITY};
use tofu_contracts::pending_guidance::SQLITE_MANAGED_LATE_CAPABILITY;
use tofu_contracts::{
    coordinator_board, coordinator_deadline, coordinator_report, router_report_notice,
};

use crate::client::{unix_ms_after, ClientConfig, SessionConnector};
use crate::session::{
    connect, idle_socket, SessionTransport, TransportError, TransportResult, WireResponse,
};
use crate::{Cancellation, StorageError, StorageResult};

use super::automation;
use super::{protocol, wire_contract};

pub(crate) struct SqlConnector {
    pub(super) host: String,
    pub(super) port: u16,
    pub(super) token: Arc<str>,
    pub(super) owner: u64,
    pub(super) backend: &'static str,
    pub(super) capabilities: crate::semantics::StorageCapabilities,
}

impl SqlConnector {
    pub(crate) fn token_for_config(config: &ClientConfig) -> StorageResult<&str> {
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
        Ok(token)
    }

    pub(crate) fn new(config: &ClientConfig) -> StorageResult<Self> {
        let token = Self::token_for_config(config)?;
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
            worker_assignments: false,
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
            turn_recovery_owner_scope: false,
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
        session.worker_assignments = native_exec
            && health[tofu_contracts::worker_assignment::SQL_OWNER_SCOPED_CAPABILITY] == 1;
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
        session.turn_recovery_owner_scope = native_exec
            && health[tofu_contracts::conversation_dispatch::OWNER_SCOPED_TURN_RECOVERY_CAPABILITY]
                == 1;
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

pub(super) struct SqlSession {
    pub(super) stream: TcpStream,
    pub(super) reader: std::io::BufReader<TcpStream>,
    pub(super) last_timeout_nanos: u64,
    pub(super) token: Arc<str>,
    pub(super) owner: u64,
    pub(super) capabilities: crate::semantics::StorageCapabilities,
    pub(super) reusable: bool,
    pub(super) worker_owner_scope: bool,
    pub(super) native_swarm: bool,
    pub(super) swarm_status_reads: bool,
    pub(super) project_integration: bool,
    pub(super) assignment_publication: bool,
    pub(super) worker_assignments: bool,
    pub(super) coordinator_report_publication: bool,
    pub(super) coordinator_board_write: bool,
    pub(super) coordinator_deadline_delivery: bool,
    pub(super) coordinator_deadline_recovery: bool,
    pub(super) coordinator_live_guidance: bool,
    pub(super) managed_live_guidance: bool,
    pub(super) managed_late_guidance: bool,
    pub(super) router_report_notice: bool,
    pub(super) automation_execution: bool,
    pub(super) turn_event_owner_scope: bool,
    pub(super) turn_recovery_owner_scope: bool,
    pub(super) settled_turn_edit: bool,
    pub(super) conversation_attempt_bounds: bool,
    pub(super) conversation_attempt_events: bool,
    pub(super) conversation_attempt_round_receipts: bool,
    pub(super) conversation_attempt_timing_list: bool,
    pub(super) consultation_dispatch: bool,
    pub(super) manual_compaction: bool,
    pub(super) billing_read: bool,
    pub(super) wallet_ledger_read: bool,
    pub(super) admin_user_read: bool,
    pub(super) admin_user_directory: bool,
    pub(super) admin_user_patch: bool,
    pub(super) admin_user_key_mint: bool,
    pub(super) operator_keys: bool,
    pub(super) admin_user_create: bool,
    pub(super) password_session: bool,
    pub(super) desktop_pairing: bool,
    pub(super) desktop_device_waits: bool,
    pub(super) desktop_device_wait_registration: bool,
    pub(super) desktop_device_wait_delivery: bool,
    pub(super) desktop_connection_observation: bool,
    pub(super) desktop_confirmation: bool,
    pub(super) desktop_defaults: bool,
    pub(super) desktop_replacement: bool,
    pub(super) orchestration_role_admission: bool,
    pub(super) orchestration_role_execution: bool,
    pub(super) blocking_chat_completion: bool,
    pub(super) blocking_chat_events: bool,
    pub(super) chat_stream_checkpoint: bool,
    pub(super) chat_stream_stop: bool,
    pub(super) free_agent_checkpoint: bool,
    pub(super) headless_client_tools: bool,
    pub(super) orchestration_role_chain: bool,
    pub(super) orchestration_first_edge_branch: bool,
    pub(super) orchestration_checklist_role: bool,
    pub(super) orchestration_first_edge_checklist: bool,
    pub(super) orchestration_control_recovery: bool,
    pub(super) orchestration_human_gate: bool,
    pub(super) orchestration_human_gate_open: bool,
}

pub(super) fn read_frame<R: Read>(reader: &mut R) -> TransportResult<Value> {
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
        self.execute_request(operation, payload, command_id, deadline_unix_ms)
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
