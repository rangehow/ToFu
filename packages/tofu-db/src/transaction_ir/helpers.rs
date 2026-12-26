//! Shared Transaction IR domain routing, validation, and execution helpers.

use std::io;

use serde_json::json;

use crate::authority::{AuthorityDatabase, AuthorityTransaction};
use crate::generated_tofudb_ir::MAX_PROVIDER_TENANT_LABEL_CHARACTERS;

use super::slots::SparseSlotValues;
use super::types::{EntityWriteCondition, TransactionIr, TransactionIrResult, TransactionIrStep};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum StepDomain {
    BillingAccounts,
    Conversations,
    EntitiesStreams,
    KnowledgePaper,
    OrchestrationWorkers,
    PlatformRuntime,
    Turns,
    TurnRuntime,
    WorkspaceProject,
}

/// Exhaustive mapping from every `TransactionIrStep` variant to its cohesive
/// validation and execution domain module.
pub(super) fn step_domain(step: &TransactionIrStep) -> StepDomain {
    match step {
        TransactionIrStep::BillingLedgerAppend { .. }
        | TransactionIrStep::BillingLedgerFind { .. }
        | TransactionIrStep::BillingLedgerList { .. }
        | TransactionIrStep::BillingLedgerRecompute { .. }
        | TransactionIrStep::BillingPaymentFind { .. }
        | TransactionIrStep::BillingPaymentList { .. }
        | TransactionIrStep::BillingPaymentRecord { .. }
        | TransactionIrStep::BillingPaymentBind { .. }
        | TransactionIrStep::BillingPaymentSettle { .. }
        | TransactionIrStep::BillingRedeemCodeApply { .. }
        | TransactionIrStep::BillingRedeemCodesList { .. }
        | TransactionIrStep::BillingRedeemCodesMint { .. }
        | TransactionIrStep::BillingReserveStale { .. }
        | TransactionIrStep::BillingWalletApply { .. }
        | TransactionIrStep::BillingWalletGet { .. }
        | TransactionIrStep::BillingWalletSettle { .. }
        | TransactionIrStep::TenantUserCreate { .. }
        | TransactionIrStep::TenantUserGet { .. }
        | TransactionIrStep::TenantUserList { .. }
        | TransactionIrStep::TenantUserPatch { .. }
        | TransactionIrStep::TenantUserSetStatus { .. }
        | TransactionIrStep::TenantUserSetRole { .. }
        | TransactionIrStep::TenantUserAuthentication { .. }
        | TransactionIrStep::TenantUserRecordLogin { .. }
        | TransactionIrStep::CredentialCreate { .. }
        | TransactionIrStep::CredentialAdminMint { .. }
        | TransactionIrStep::CredentialCreateIfOwnerEmpty { .. }
        | TransactionIrStep::CredentialGet { .. }
        | TransactionIrStep::CredentialList { .. }
        | TransactionIrStep::CredentialExists { .. }
        | TransactionIrStep::CredentialAuthenticate { .. }
        | TransactionIrStep::CredentialValidate { .. }
        | TransactionIrStep::CredentialIdentify { .. }
        | TransactionIrStep::CredentialTouch { .. }
        | TransactionIrStep::CredentialUpdate { .. }
        | TransactionIrStep::CredentialRevoke { .. }
        | TransactionIrStep::DailyCostMonth { .. }
        | TransactionIrStep::DailyCostLatest { .. }
        | TransactionIrStep::DailyCostPersistedDates { .. }
        | TransactionIrStep::DailyCostUpsert { .. }
        | TransactionIrStep::DailyCostDelete { .. } => StepDomain::BillingAccounts,
        TransactionIrStep::CompactionArchiveCreate { .. }
        | TransactionIrStep::CompactionArchiveList { .. }
        | TransactionIrStep::CompactionArchiveGet { .. }
        | TransactionIrStep::CompactionArchiveUpdateSummary { .. }
        | TransactionIrStep::CompactionArchiveDeleteConversation { .. }
        | TransactionIrStep::CompactionArchivePrune { .. }
        | TransactionIrStep::ConversationPortableImport { .. }
        | TransactionIrStep::ConversationCreate { .. }
        | TransactionIrStep::ConversationClone { .. }
        | TransactionIrStep::ConversationDelete { .. }
        | TransactionIrStep::ConversationRestore { .. }
        | TransactionIrStep::ConversationPurge { .. }
        | TransactionIrStep::ConversationTrashPrune { .. }
        | TransactionIrStep::ConversationCount { .. }
        | TransactionIrStep::ConversationActivityDates { .. }
        | TransactionIrStep::ConversationTurnUsage { .. }
        | TransactionIrStep::ConversationDiagnostic { .. }
        | TransactionIrStep::ConversationGet { .. }
        | TransactionIrStep::ConversationSettingsUpdate { .. }
        | TransactionIrStep::ConversationMetadataUpdate { .. }
        | TransactionIrStep::ConversationCatalogPage { .. }
        | TransactionIrStep::ConversationList { .. }
        | TransactionIrStep::ScheduledCompactionAdmission { .. }
        | TransactionIrStep::WorkingFactWorkerGuard { .. } => StepDomain::Conversations,
        TransactionIrStep::ArtifactCreate { .. }
        | TransactionIrStep::ArtifactGet { .. }
        | TransactionIrStep::ArtifactList { .. }
        | TransactionIrStep::ArtifactDelete { .. }
        | TransactionIrStep::ArtifactVersions { .. }
        | TransactionIrStep::ArtifactLibrary { .. }
        | TransactionIrStep::ArtifactPin { .. }
        | TransactionIrStep::ToolResultArtifactPut { .. }
        | TransactionIrStep::ToolResultArtifactRead { .. }
        | TransactionIrStep::ToolResultArtifactSearch { .. }
        | TransactionIrStep::ToolResultArtifactPrune { .. }
        | TransactionIrStep::EntityRead { .. }
        | TransactionIrStep::EntityRequireAbsent { .. }
        | TransactionIrStep::EntityPut { .. }
        | TransactionIrStep::EntityDelete { .. }
        | TransactionIrStep::VersionedDocumentGet { .. }
        | TransactionIrStep::HybridIndexSearch { .. }
        | TransactionIrStep::VersionedDocumentList { .. }
        | TransactionIrStep::VersionedDocumentPut { .. }
        | TransactionIrStep::VersionedDocumentRequireVersion { .. }
        | TransactionIrStep::VersionedDocumentDelete { .. }
        | TransactionIrStep::StreamAppend { .. }
        | TransactionIrStep::IndexedStreamAppend { .. }
        | TransactionIrStep::IndexedStreamAppendBatch { .. }
        | TransactionIrStep::IndexedStreamList { .. }
        | TransactionIrStep::IndexedStreamInspectorSummary { .. }
        | TransactionIrStep::IndexedStreamPrune { .. }
        | TransactionIrStep::IndexedStreamBounds { .. }
        | TransactionIrStep::IndexedStreamLatest { .. } => StepDomain::EntitiesStreams,
        TransactionIrStep::ResearchDiscoveryBirth { .. }
        | TransactionIrStep::ResearchDiscoveryHarvest { .. }
        | TransactionIrStep::ResearchSurveyMap { .. }
        | TransactionIrStep::ResearchReviewTransition { .. }
        | TransactionIrStep::ResearchIdeateTransition { .. }
        | TransactionIrStep::ResearchDiscoverySeeds { .. }
        | TransactionIrStep::ResearchDiscoveryPublication { .. }
        | TransactionIrStep::Paper { .. }
        | TransactionIrStep::PaperBuildArtifact { .. }
        | TransactionIrStep::PaperDocument { .. }
        | TransactionIrStep::PaperArtifact { .. }
        | TransactionIrStep::PaperLibrary { .. }
        | TransactionIrStep::PaperPodcast { .. }
        | TransactionIrStep::RawArchive { .. }
        | TransactionIrStep::Research { .. }
        | TransactionIrStep::Knowledge { .. } => StepDomain::KnowledgePaper,
        TransactionIrStep::TaskResultCheckpoint { .. }
        | TransactionIrStep::TaskResultRecordGet { .. }
        | TransactionIrStep::TaskResultReplayGet { .. }
        | TransactionIrStep::HeadlessTaskReplayPage { .. }
        | TransactionIrStep::TaskResultSummaryList { .. }
        | TransactionIrStep::TaskResultAbort { .. }
        | TransactionIrStep::TaskResultAbortRequested { .. }
        | TransactionIrStep::TaskResultRecoverRunning { .. }
        | TransactionIrStep::TaskResultRecoveryPending { .. }
        | TransactionIrStep::TaskResultCostExperimentScan { .. }
        | TransactionIrStep::WorkerJobEnqueue { .. }
        | TransactionIrStep::WorkerJobGet { .. }
        | TransactionIrStep::WorkerJobClaimNext { .. }
        | TransactionIrStep::WorkerJobClaimHorizon { .. }
        | TransactionIrStep::WorkerJobActiveList { .. }
        | TransactionIrStep::WorkerJobDefer { .. }
        | TransactionIrStep::WorkerJobHeartbeat { .. }
        | TransactionIrStep::WorkerJobClaimState { .. }
        | TransactionIrStep::WorkerJobRequestCancel { .. }
        | TransactionIrStep::WorkerJobComplete { .. }
        | TransactionIrStep::VerifyCoordinatorDueWitness { .. }
        | TransactionIrStep::Queue { .. }
        | TransactionIrStep::ModelContinuation { .. }
        | TransactionIrStep::Invocation { .. }
        | TransactionIrStep::Orchestration { .. }
        | TransactionIrStep::Swarm { .. }
        | TransactionIrStep::Scheduler { .. }
        | TransactionIrStep::Timer { .. }
        | TransactionIrStep::CoordinatorDeadline { .. }
        | TransactionIrStep::RecoverCoordinatorDeadline { .. }
        | TransactionIrStep::CoordinatorBoard { .. }
        | TransactionIrStep::CoordinatorReport { .. }
        | TransactionIrStep::RouterReportNotice { .. } => StepDomain::OrchestrationWorkers,
        TransactionIrStep::SystemSchemaVersion { .. }
        | TransactionIrStep::RateLimitRecordAndCheck { .. }
        | TransactionIrStep::ModelRoutingGet { .. }
        | TransactionIrStep::ModelRoutingCommit { .. }
        | TransactionIrStep::ModelRoutingMigrationReceiptGet { .. }
        | TransactionIrStep::ModelRoutingMigrationReceiptPut { .. }
        | TransactionIrStep::ModelRoutingSecretPut { .. }
        | TransactionIrStep::ModelRoutingSecretGet { .. }
        | TransactionIrStep::ModelRoutingSecretList { .. }
        | TransactionIrStep::ModelRoutingSecretDelete { .. }
        | TransactionIrStep::ModelRoutingSecretPrune { .. }
        | TransactionIrStep::ProviderCreate { .. }
        | TransactionIrStep::ProviderGet { .. }
        | TransactionIrStep::ProviderList { .. }
        | TransactionIrStep::ProviderUpdate { .. }
        | TransactionIrStep::ProviderDelete { .. }
        | TransactionIrStep::ProviderTouch { .. }
        | TransactionIrStep::DesktopConnectionObservation { .. }
        | TransactionIrStep::DesktopWaitDelivery { .. }
        | TransactionIrStep::DesktopWaitRegistration { .. }
        | TransactionIrStep::DesktopTokenDetach { .. }
        | TransactionIrStep::DesktopPairingReplacement { .. }
        | TransactionIrStep::DesktopPairingRedemption { .. }
        | TransactionIrStep::DeviceNodeWitness { .. }
        | TransactionIrStep::LogAggregateFlush { .. }
        | TransactionIrStep::LogAggregateQuery { .. }
        | TransactionIrStep::PluginRegister { .. }
        | TransactionIrStep::PluginManifestGet { .. }
        | TransactionIrStep::PluginRowOperation { .. }
        | TransactionIrStep::BrowserSiteObservationGet { .. }
        | TransactionIrStep::BrowserSiteObservationRecord { .. } => StepDomain::PlatformRuntime,
        TransactionIrStep::TurnAppendSettled { .. }
        | TransactionIrStep::TurnCreatePair { .. }
        | TransactionIrStep::TurnQueueActivate { .. }
        | TransactionIrStep::TurnQueueCancel { .. }
        | TransactionIrStep::TurnSteerCommit { .. }
        | TransactionIrStep::TurnRelatedAnnounce { .. }
        | TransactionIrStep::TurnVisibleSync { .. }
        | TransactionIrStep::TurnExists { .. }
        | TransactionIrStep::TurnGet { .. }
        | TransactionIrStep::TurnResumePlanRead { .. }
        | TransactionIrStep::TurnImageGet { .. }
        | TransactionIrStep::TurnProjectionPage { .. }
        | TransactionIrStep::TurnContextRead { .. }
        | TransactionIrStep::TurnLedger { .. }
        | TransactionIrStep::TurnList { .. }
        | TransactionIrStep::TurnListDelta { .. }
        | TransactionIrStep::TurnRevision { .. }
        | TransactionIrStep::TurnDelete { .. }
        | TransactionIrStep::TurnCompact { .. }
        | TransactionIrStep::TurnBranchCreate { .. }
        | TransactionIrStep::TurnBranchDelete { .. }
        | TransactionIrStep::TurnProjectionUpdate { .. } => StepDomain::Turns,
        TransactionIrStep::TurnTimingTraceGet { .. }
        | TransactionIrStep::TurnTimingTraceList { .. }
        | TransactionIrStep::TurnPerceptionRecord { .. }
        | TransactionIrStep::TurnRecover { .. }
        | TransactionIrStep::TurnEventRecord { .. }
        | TransactionIrStep::TurnAttemptCreate { .. }
        | TransactionIrStep::TurnAttemptDispatchableList { .. }
        | TransactionIrStep::TurnAttemptDispatchWorker { .. }
        | TransactionIrStep::TurnAttemptGet { .. }
        | TransactionIrStep::TurnAttemptClaim { .. }
        | TransactionIrStep::TurnAttemptBind { .. }
        | TransactionIrStep::TurnAttemptStart { .. }
        | TransactionIrStep::TurnEventsList { .. }
        | TransactionIrStep::TurnEventsPrune { .. }
        | TransactionIrStep::TurnSyncSnapshot { .. }
        | TransactionIrStep::TurnSyncRoundDirectory { .. }
        | TransactionIrStep::TurnSyncPage { .. }
        | TransactionIrStep::TurnSyncChanges { .. }
        | TransactionIrStep::TurnSyncPrune { .. }
        | TransactionIrStep::CommandReceiptPrune { .. }
        | TransactionIrStep::TurnCleanup { .. }
        | TransactionIrStep::TurnSearchBackfillGlobal { .. } => StepDomain::TurnRuntime,
        TransactionIrStep::AutomationSkillSourceUpdate { .. }
        | TransactionIrStep::AutomationProjectUpdate { .. }
        | TransactionIrStep::AutomationDefinitionUpdate { .. }
        | TransactionIrStep::AutomationEventSettle { .. }
        | TransactionIrStep::AutomationDefinitionDraftGuard { .. }
        | TransactionIrStep::AutomationRunMutation { .. }
        | TransactionIrStep::AutomationRunCancel { .. }
        | TransactionIrStep::AutomationRunApprove { .. }
        | TransactionIrStep::VerifyProjectLinkedRework { .. }
        | TransactionIrStep::ProjectDispatchCutover { .. }
        | TransactionIrStep::ProjectModelSettlement { .. }
        | TransactionIrStep::ProjectFileGrantEffect { .. }
        | TransactionIrStep::RecentProjectList { .. }
        | TransactionIrStep::RecentProjectTouch { .. }
        | TransactionIrStep::RecentProjectTouchMany { .. }
        | TransactionIrStep::RecentProjectClear { .. }
        | TransactionIrStep::ProjectRelink { .. }
        | TransactionIrStep::IntegrationWorkspace { .. }
        | TransactionIrStep::ProjectBrainActiveList { .. }
        | TransactionIrStep::ProjectBrainRecoverySnapshot { .. }
        | TransactionIrStep::ProjectBrainGet { .. }
        | TransactionIrStep::ProjectBrainCommand { .. }
        | TransactionIrStep::ProjectBrainRebuild { .. } => StepDomain::WorkspaceProject,
    }
}

/// The attempt fence travels with high-rate streamed frames, so its bounds
/// must stay cheap to validate: at most one attempt plus one flow root,
/// each an ordinary attempt-id string. Mirrors
/// `packages/tofu-tasks/src/event_log._normalize_require_attempts_live`.
pub(super) fn validate_attempt_fence(require_attempts_live: &[String]) -> io::Result<()> {
    if require_attempts_live.len() > 2
        || require_attempts_live
            .iter()
            .any(|attempt_id| attempt_id.is_empty() || attempt_id.chars().count() > 128)
    {
        return Err(invalid_input("invalid indexed stream attempt fence"));
    }
    Ok(())
}

/// One standalone stream append with its conversation-attempt fence applied
/// inside the same transaction. A fenced-stale row is skipped, not an error:
/// the batch sibling rows and the aggregate response must survive so one
/// settled attempt cannot poison unrelated streams sharing a batch.
pub(super) fn execute_fenced_indexed_append(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &crate::indexed_stream::AppendRequest,
    require_attempts_live: &[String],
    worker_claim: Option<&crate::worker_job::PublicationClaim>,
) -> io::Result<Vec<u8>> {
    if crate::orchestration::text_role::is_task_id(&request.task_id) {
        let reserved_type = matches!(
            request.event_type.as_str(),
            "start" | "done" | "error" | "aborted"
        );
        let denied = if reserved_type {
            Some("orchestration_role_checkpoint_required")
        } else {
            match crate::worker_job::require_orchestration_role_claim(
                database,
                transaction,
                &request.task_id,
                worker_claim,
                crate::worker_job::RolePublication::Replay,
            ) {
                Ok(_) => None,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    Some("worker_claim_stale")
                }
                Err(error) => return Err(error),
            }
        };
        if let Some(reason) = denied {
            return serde_json::to_vec(&json!({"inserted": false, "rejected": reason,
                "task_id": request.task_id, "sequence": request.application_sequence}))
            .map_err(|_| invalid_input("role event rejection cannot be encoded"));
        }
    }
    let worker_root =
        crate::task_result::worker_root_for_event_stream(database, transaction, &request.task_id)?;
    if !crate::orchestration::text_role::is_task_id(&request.task_id)
        && (worker_root.is_some() || worker_claim.is_some())
    {
        let root = worker_root.as_deref().unwrap_or(&request.task_id);
        let attempt_id = root.strip_prefix("conversation-attempt:").unwrap_or("");
        let starts_effect =
            crate::worker_job::starts_tool_effect(&request.event_type, &request.payload_json)?;
        if let Err(error) = crate::worker_job::require_conversation_publication_claim(
            database,
            transaction,
            attempt_id,
            root,
            worker_claim,
            matches!(request.event_type.as_str(), "done" | "error" | "aborted"),
            !starts_effect,
        ) {
            if error.kind() != io::ErrorKind::AlreadyExists {
                return Err(error);
            }
            return serde_json::to_vec(&json!({"inserted": false,
                "rejected": "worker_claim_stale", "task_id": request.task_id,
                "sequence": request.application_sequence}))
            .map_err(|_| invalid_input("worker event rejection cannot be encoded"));
        }
    }
    if !require_attempts_live.is_empty()
        && !crate::turn::attempts_all_live(database, transaction, require_attempts_live)?
    {
        return serde_json::to_vec(&json!({
            "inserted": false,
            "rejected": "attempt_not_live",
            "task_id": request.task_id,
            "sequence": request.application_sequence,
        }))
        .map_err(|_| invalid_input("indexed event fence rejection cannot be encoded"));
    }
    crate::indexed_stream::append(database, transaction, request)
}

pub(super) fn invalid_input(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

pub(super) fn invalid_data(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

pub(super) fn validate_provider_step_slot(
    initialized_slots: &mut SparseSlotValues<bool>,
    slot: usize,
    tenant_label: &str,
    provider_id: Option<&str>,
) -> io::Result<()> {
    let initialized = initialized_slots.get_or_insert(slot);
    if *initialized {
        return Err(invalid_input("Transaction IR initializes a slot twice"));
    }
    *initialized = true;
    if tenant_label.chars().count() > MAX_PROVIDER_TENANT_LABEL_CHARACTERS
        || provider_id.is_some_and(|value| value.is_empty() || value.chars().count() > 128)
    {
        return Err(invalid_input("invalid provider identity step"));
    }
    Ok(())
}

pub(super) fn validate_model_routing_slot(
    initialized_slots: &mut SparseSlotValues<bool>,
    slot: usize,
    tenant_label: &str,
) -> io::Result<()> {
    let initialized = initialized_slots.get_or_insert(slot);
    if *initialized {
        return Err(invalid_input("Transaction IR initializes a slot twice"));
    }
    *initialized = true;
    if tenant_label.chars().count() > MAX_PROVIDER_TENANT_LABEL_CHARACTERS {
        return Err(invalid_input("invalid model-routing tenant label"));
    }
    Ok(())
}

pub(super) fn valid_model_routing_json_object(bytes: &[u8]) -> bool {
    serde_json::from_slice::<serde_json::Value>(bytes)
        .ok()
        .is_some_and(|value| value.is_object())
}

pub(super) fn validate_worker_job_slot(
    initialized_slots: &mut SparseSlotValues<bool>,
    slot: usize,
) -> io::Result<()> {
    let initialized = initialized_slots.get_or_insert(slot);
    if *initialized {
        return Err(invalid_input("Transaction IR initializes a slot twice"));
    }
    *initialized = true;
    Ok(())
}

pub(super) fn valid_worker_job_text(value: &str, maximum: usize, allow_empty: bool) -> bool {
    (allow_empty || !value.is_empty()) && value.chars().count() <= maximum
}

pub(super) fn valid_credential_boundary(boundary: &crate::credential::Boundary) -> bool {
    boundary.owner_user_id > 0 && boundary.tenant_label.chars().count() <= 256
}

pub(super) fn valid_credential_id(value: &str) -> bool {
    !value.is_empty() && value.chars().count() <= 128
}

pub(super) fn valid_credential_secret(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

pub(super) fn valid_credential_timestamp(value: f64) -> bool {
    value.is_finite()
        && (0.0..=crate::generated_tofudb_ir::MAX_CREDENTIAL_TIMESTAMP_SECONDS).contains(&value)
}

pub(super) fn valid_billing_text(value: &str, maximum: usize, required: bool) -> bool {
    (!required || !value.is_empty()) && value.chars().count() <= maximum
}

pub(super) fn valid_billing_kind(value: &str) -> bool {
    crate::generated_tofudb_ir::BILLING_LEDGER_KINDS.contains(&value)
}

pub(super) fn literal_bytes(result: &TransactionIrResult) -> usize {
    match result {
        TransactionIrResult::Literal(value) => value.len(),
        TransactionIrResult::SlotOrLiteral { missing, .. } => missing.len(),
        // Brackets and separators.
        TransactionIrResult::SlotArray { slots } => slots.len() + 1,
    }
}

pub(super) fn referenced_slot(condition: EntityWriteCondition) -> Option<usize> {
    match condition {
        EntityWriteCondition::Always => None,
        EntityWriteCondition::SlotMissing(slot) | EntityWriteCondition::SlotPresent(slot) => {
            Some(slot)
        }
    }
}

pub(super) fn condition_matches(
    condition: EntityWriteCondition,
    slots: &SparseSlotValues<Option<Option<Vec<u8>>>>,
) -> io::Result<bool> {
    match condition {
        EntityWriteCondition::Always => Ok(true),
        EntityWriteCondition::SlotMissing(slot) => slots
            .get(slot)
            .and_then(Option::as_ref)
            .map(|value| value.is_none())
            .ok_or_else(|| invalid_input("Transaction IR condition slot is unavailable")),
        EntityWriteCondition::SlotPresent(slot) => slots
            .get(slot)
            .and_then(Option::as_ref)
            .map(Option::is_some)
            .ok_or_else(|| invalid_input("Transaction IR condition slot is unavailable")),
    }
}

pub(super) fn lookup_receipt(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    ir: &TransactionIr,
) -> io::Result<Option<Vec<u8>>> {
    let Some(effects) = &ir.command_effects else {
        return Ok(None);
    };
    if let Some(response) = crate::legacy_receipt::lookup(
        database,
        ir.tenant_id,
        ir.owner_user_id,
        &effects.command_id,
        &ir.operation,
        effects.request_digest,
        effects.legacy_receipt_owner_bound,
    )? {
        return Ok(Some(response));
    }
    if !effects.store_receipt {
        return Ok(None);
    }
    database.receipt_lookup_any(
        transaction,
        &effects.command_id,
        &ir.operation,
        effects.request_digest,
        effects.alternate_request_digest,
    )
}
