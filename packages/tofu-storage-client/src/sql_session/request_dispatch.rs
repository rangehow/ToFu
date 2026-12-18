use std::io::Write;

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tofu_contracts::headless_completion_sqlite as blocking_chat;
use tofu_contracts::password_session;
use tofu_contracts::pending_guidance::SQLITE_MANAGED_LATE_SCOPE;

use crate::session::{TransportError, TransportResult, WireResponse};

use super::automation;
use super::connector::{read_frame, SqlSession};
use super::coordination_scope::owner_keyed_record;
use super::desktop_and_knowledge::is_knowledge_command;
use super::environments;
use super::operation_catalog::{
    conversation_lifecycle_write, paper_cache_read, paper_library_or_document_write,
    paper_library_read, paper_podcast_write, supported_kind,
};
use super::research_scope::{
    exact_lower_hex, research_action_resume_record, research_keyed_record,
};
use super::trading;
use super::{protocol, refusal, wire_contract};

macro_rules! try_scope {
    ($expr:expr) => {
        match $expr {
            Ok(value) => value,
            Err(response) => return Ok(response),
        }
    };
}

impl SqlSession {
    pub(super) fn execute_request(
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
        let assignment_kind =
            if operation == "turn.attempt.dispatchable.list"
                || payload.get("namespace").and_then(Value::as_str)
                    == Some(tofu_contracts::worker_assignment::NAMESPACE)
            {
                let kind = match operation {
                "record.get" | "record.list" | "turn.attempt.dispatchable.list"
                    if self.worker_assignments => "query",
                "record.put" | "record.delete" if self.worker_assignments => "command",
                _ => return Ok(refusal(
                    "database_unsupported",
                    "SQL Sidecar has no verified Worker assignment transport for this operation",
                )),
            };
                if payload.get("user_id").and_then(Value::as_u64) != Some(self.owner)
                    || payload.get("tenant_id").is_some_and(|tenant| tenant != "")
                {
                    return Ok(refusal(
                        "database_forbidden",
                        "Worker assignment request escaped the configured owner",
                    ));
                }
                Some(kind)
            } else {
                None
            };
        let auth = try_scope!(self.evaluate_account_auth(operation, payload, command_id));
        let watches = try_scope!(self.evaluate_watch_scope(operation, payload, command_id));
        let orch = try_scope!(self.evaluate_orchestration_chat(operation, payload));
        let ui_myday = try_scope!(self.evaluate_ui_and_myday(operation, payload));
        let coord_lead =
            try_scope!(self.evaluate_coordination_lead(operation, payload, command_id));
        let dr_reads = try_scope!(self.evaluate_desktop_router_reads(operation, payload));
        let owned_credential_operation =
            try_scope!(self.evaluate_owned_credential(operation, payload, &auth));
        let timer_kind = try_scope!(self.evaluate_timer_kind(operation, payload));
        let paper_build_task = try_scope!(self.evaluate_paper_build_task(operation, payload));
        let front_task_record = try_scope!(self.evaluate_front_task_record(operation, payload));
        let resource_kind = try_scope!(self.evaluate_resource_record_kind(operation, payload));
        let scheduler_kind = try_scope!(self.evaluate_scheduler_kind(operation, payload));
        try_scope!(self.validate_research_direction_and_workspace(operation, payload));
        let sync_reads = try_scope!(self.evaluate_conversation_sync_reads(operation, payload));
        let research = try_scope!(self.evaluate_research_discovery(operation, payload));
        let desktop =
            try_scope!(self.evaluate_desktop_writes(operation, payload, dr_reads.desktop_read));
        let task_reads = try_scope!(self.evaluate_conversation_task_reads(operation, payload));
        let coord_tail =
            try_scope!(self.evaluate_coordination_tail(operation, payload, command_id));
        let guidance = self.evaluate_conversation_guidance(operation, payload);
        let reports = try_scope!(self.evaluate_coordinator_reports(operation, payload));
        let compaction =
            try_scope!(self.evaluate_compaction_and_receipts(operation, payload, command_id));

        let kind = if assignment_kind.is_some() {
            assignment_kind
        } else if compaction.conversation_queue_kind.is_some() {
            compaction.conversation_queue_kind
        } else if coord_tail.automation_kind.is_some() {
            coord_tail.automation_kind
        } else if compaction.scheduled_compaction.is_some() {
            compaction.scheduled_compaction
        } else if coord_tail.working_facts_kind.is_some() {
            coord_tail.working_facts_kind
        } else if coord_tail.tool_archive {
            coord_tail.tool_archive_kind
        } else if coord_tail.acceptance_kind.is_some() {
            coord_tail.acceptance_kind
        } else if coord_tail.mailbox_transport.is_some() {
            coord_tail.mailbox_transport
        } else if coord_tail.integration_command
            || coord_tail.assignment_publication
            || reports.coordinator_report_publication
            || reports.router_report_delivery
            || auth.account_command
            || coord_lead.board_write
            || coord_lead.deadline_delivery
            || coord_lead.deadline_recovery
            || coord_lead.report_read_update
            || coord_lead.report_link_create
            || guidance.settled_edit
            || guidance.live_guidance.is_some()
            || coord_lead.coordination_provision
        {
            Some("command")
        } else if auth.scoped_read
            || auth.password_authentication
            || watches.timer_watch
            || watches.conversation_watch
            || watches.worker_watch
            || watches.swarm_watch
            || task_reads.conversation_attempt_scope.is_some()
            || task_reads.conversation_attempt_timing_list
            || task_reads.conversation_wire_read
            || task_reads.conversation_result_list
            || task_reads.owned_task_replay
            || task_reads.cost_experiment_report
            || guidance.resume_plan_read
            || sync_reads.conversation_diagnostic
            || sync_reads.daily_cost_read
        {
            Some("query")
        } else if desktop.device_wait_kind.is_some() {
            desktop.device_wait_kind
        } else if paper_build_task.is_some() {
            paper_build_task
        } else if front_task_record.is_some() {
            front_task_record
        } else if resource_kind.is_some() {
            resource_kind
        } else if desktop.desktop_policy || desktop.desktop_replacement || desktop.desktop_defaults
        {
            Some("command")
        } else if desktop.desktop_record {
            Some(if matches!(operation, "record.get" | "record.list") {
                "query"
            } else {
                "command"
            })
        } else if ui_myday.myday_record || ui_myday.ui_language_record {
            Some(if operation == "record.put" {
                "command"
            } else {
                "query"
            })
        } else if scheduler_kind.is_some() {
            scheduler_kind
        } else if research.research_index
            || coord_lead.coordination_bindings
            || dr_reads.desktop_read == Some(true)
            || coord_lead.channel_outbox_read == Some(true)
            || dr_reads.router_read == Some(true)
            || coord_lead.project_coordination_read == Some(true)
        {
            Some("query")
        } else if timer_kind.is_some() {
            timer_kind
        } else if owned_credential_operation.is_some() {
            owned_credential_operation
        } else if orch.role_admission
            || research.discovery_publication
            || research.discovery_review
            || research.cached_discovery
            || research.survey_map
            || research.discovery_ideate
            || research.discovery_seeds
            || self.is_turn_attempt_command(operation, payload, guidance.managed_late_guidance)
            || (self.turn_recovery_owner_scope && operation == "turn.recover")
            || is_knowledge_command(operation, payload)
        {
            Some("command")
        } else if orch.chat_stop_kind.is_some() {
            orch.chat_stop_kind
        } else if ((orch.streaming_chat_checkpoint || orch.streaming_chat_delta)
            && self.chat_stream_checkpoint)
            || (orch.free_agent_checkpoint && self.free_agent_checkpoint)
            || orch.client_tool_checkpoint
            || orch.client_tool_events
            || (orch.blocking_chat_checkpoint
                && !orch.streaming_chat_checkpoint
                && !orch.free_agent_checkpoint
                && self.blocking_chat_completion)
        {
            Some("command")
        } else if orch.blocking_chat_replay
            || orch.blocking_chat_event_read
            || orch.client_tool_replay_page
        {
            Some("query")
        } else if orch.role_operation.is_some() {
            orch.role_operation
        } else if orch.definition_kind.is_some() {
            orch.definition_kind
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
        let swarm = try_scope!(self.evaluate_swarm_scope(operation, payload, kind));
        let kind = swarm.kind;
        let swarm_archive_read = swarm.swarm_archive_read;
        let role_operation = orch.role_operation;
        let role_admission = orch.role_admission;
        let role_record = orch.role_record;
        let scoped_read = auth.scoped_read;
        let account_command = auth.account_command;
        let account_selector_read = auth.account_selector_read;
        let password_authentication = auth.password_authentication;
        let timer_watch = watches.timer_watch;
        let conversation_watch = watches.conversation_watch;
        let swarm_watch = watches.swarm_watch;
        let scheduled_compaction = compaction.scheduled_compaction;
        let mailbox_transport = coord_tail.mailbox_transport;
        let working_facts_kind = coord_tail.working_facts_kind;
        let acceptance_kind = coord_tail.acceptance_kind;
        let automation_kind = coord_tail.automation_kind;
        let tool_archive = coord_tail.tool_archive;
        let device_wait_kind = desktop.device_wait_kind;
        let desktop_record = desktop.desktop_record;
        let desktop_replacement = desktop.desktop_replacement;
        let desktop_defaults = desktop.desktop_defaults;
        let desktop_policy = desktop.desktop_policy;
        let desktop_observation = desktop.desktop_observation;
        let desktop_read = dr_reads.desktop_read;
        let router_read = dr_reads.router_read;
        let myday_record = ui_myday.myday_record;
        let ui_language_record = ui_myday.ui_language_record;
        let discovery_publication = research.discovery_publication;
        let discovery_review = research.discovery_review;
        let cached_discovery = research.cached_discovery;
        let survey_map = research.survey_map;
        let discovery_ideate = research.discovery_ideate;
        let discovery_seeds = research.discovery_seeds;
        let board_write = coord_lead.board_write;
        let deadline_delivery = coord_lead.deadline_delivery;
        let deadline_recovery = coord_lead.deadline_recovery;
        let report_read_update = coord_lead.report_read_update;
        let report_link_create = coord_lead.report_link_create;
        let coordination_provision = coord_lead.coordination_provision;
        let project_coordination_read = coord_lead.project_coordination_read;
        let channel_outbox_read = coord_lead.channel_outbox_read;
        let live_guidance = guidance.live_guidance;
        let managed_late_guidance = guidance.managed_late_guidance;
        let coordinator_report_publication = reports.coordinator_report_publication;
        let chat_stop_kind = orch.chat_stop_kind;
        let blocking_chat_event_read = orch.blocking_chat_event_read;
        let blocking_chat_replay = orch.blocking_chat_replay;
        let conversation_attempt_scope = task_reads.conversation_attempt_scope;
        let conversation_wire_read = task_reads.conversation_wire_read;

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
        let draft_record = try_scope!(self.evaluate_research_protocol_draft(operation, payload));
        let (manual_record, record_digest) =
            self.evaluate_manual_compaction_record(operation, payload);
        if (manual_record && !self.manual_compaction)
            || (operation == "record.put"
                && assignment_kind.is_none()
                && scheduled_compaction.is_none()
                && mailbox_transport.is_none()
                && device_wait_kind.is_none()
                && resource_kind.is_none()
                && paper_build_task.is_none()
                && front_task_record.is_none()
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
                && assignment_kind.is_none()
                && scheduled_compaction.is_none()
                && automation_kind.is_none()
                && mailbox_transport.is_none()
                && device_wait_kind.is_none()
                && resource_kind.is_none()
                && paper_build_task.is_none()
                && front_task_record.is_none()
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
        self.sign_account_proof(operation, receipt.as_deref(), &auth, &mut body)?;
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
}
