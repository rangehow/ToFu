//! Bounded validation for Transaction IR envelopes, steps, slots, and command effects.

mod billing_accounts;
mod conversations;
mod entities_streams;
mod knowledge_paper;
mod orchestration_workers;
mod platform_runtime;
mod turn_runtime;
mod turns;
mod workspace_project;

use std::io;

use crate::entity::EntityKey;

use super::helpers::{invalid_input, literal_bytes, step_domain, StepDomain};
use super::slots::SparseSlotValues;
use super::types::{TransactionIr, TransactionIrResult, TransactionIrStep};

pub(super) struct ValidationState<'a> {
    pub(super) ir: &'a TransactionIr,
    pub(super) initialized_slots: SparseSlotValues<bool>,
    pub(super) literal_bytes: usize,
    pub(super) task_result_bytes: usize,
    pub(super) swarm_document_bytes: usize,
    pub(super) archive_document_bytes: usize,
}

fn validate_explicit_entity_keys(ir: &TransactionIr, step: &TransactionIrStep) -> io::Result<()> {
    let explicit_entity_keys: &[&EntityKey] = match step {
        TransactionIrStep::EntityRead { key, .. }
        | TransactionIrStep::EntityRequireAbsent { key }
        | TransactionIrStep::EntityPut { key, .. }
        | TransactionIrStep::EntityDelete { key, .. }
        | TransactionIrStep::DeviceNodeWitness { key, .. }
        | TransactionIrStep::ScheduledCompactionAdmission { key, .. }
        | TransactionIrStep::VersionedDocumentGet { key, .. }
        | TransactionIrStep::VersionedDocumentRequireVersion { key, .. }
        | TransactionIrStep::VersionedDocumentPut { key, .. }
        | TransactionIrStep::VersionedDocumentDelete { key, .. } => &[key],
        TransactionIrStep::VersionedDocumentList { start, end, .. } => &[start, end],
        _ => &[],
    };
    if explicit_entity_keys
        .iter()
        .any(|key| key.tenant_id() != ir.tenant_id || key.owner_user_id() != ir.owner_user_id)
    {
        return Err(invalid_input(
            "Transaction IR explicit entity key exceeds its owner scope",
        ));
    }
    Ok(())
}

pub(super) fn validate(ir: &TransactionIr) -> io::Result<()> {
    if ir.tenant_id == 0 || ir.owner_user_id == 0 || ir.operation.is_empty() {
        return Err(invalid_input("invalid Transaction IR envelope"));
    }
    let mut ctx = ValidationState {
        ir,
        initialized_slots: SparseSlotValues::<bool>::new(),
        literal_bytes: literal_bytes(&ir.result),
        task_result_bytes: 0,
        swarm_document_bytes: 0,
        archive_document_bytes: 0,
    };
    for step in &ir.steps {
        validate_explicit_entity_keys(ir, step)?;
        match step_domain(step) {
            StepDomain::BillingAccounts => billing_accounts::validate_step(&mut ctx, step)?,
            StepDomain::Conversations => conversations::validate_step(&mut ctx, step)?,
            StepDomain::EntitiesStreams => entities_streams::validate_step(&mut ctx, step)?,
            StepDomain::KnowledgePaper => knowledge_paper::validate_step(&mut ctx, step)?,
            StepDomain::OrchestrationWorkers => {
                orchestration_workers::validate_step(&mut ctx, step)?
            }
            StepDomain::PlatformRuntime => platform_runtime::validate_step(&mut ctx, step)?,
            StepDomain::Turns => turns::validate_step(&mut ctx, step)?,
            StepDomain::TurnRuntime => turn_runtime::validate_step(&mut ctx, step)?,
            StepDomain::WorkspaceProject => workspace_project::validate_step(&mut ctx, step)?,
        }
    }
    let result_slots: &[usize] = match &ir.result {
        TransactionIrResult::Literal(_) => &[],
        TransactionIrResult::SlotOrLiteral { slot, .. } => std::slice::from_ref(slot),
        TransactionIrResult::SlotArray { slots } => slots,
    };
    if result_slots
        .iter()
        .any(|slot| !ctx.initialized_slots.get(*slot).copied().unwrap_or(false))
    {
        return Err(invalid_input(
            "Transaction IR result references an unread slot",
        ));
    }
    if result_slots.len() > 1
        && result_slots
            .iter()
            .collect::<std::collections::BTreeSet<_>>()
            .len()
            != result_slots.len()
    {
        return Err(invalid_input("Transaction IR result array repeats a slot"));
    }
    match (ir.operation_kind.mutates_state(), &ir.command_effects) {
        (false, None) => {
            if ir.steps.iter().any(step_mutates_state) {
                return Err(invalid_input("Transaction IR query contains writes"));
            }
        }
        (true, Some(effects)) => {
            if effects.command_id.is_empty()
                || effects.request_id.is_empty()
                || effects.schema_version == 0
                || effects.registry_version == 0
                || effects.committed_at_ms == 0
            {
                return Err(invalid_input("invalid Transaction IR command effects"));
            }
        }
        (true, None)
            if ir.operation == "turn.perception.record"
                && matches!(
                    ir.steps.as_slice(),
                    [TransactionIrStep::TurnPerceptionRecord { .. }]
                ) => {}
        _ => {
            return Err(invalid_input(
                "Transaction IR command effects differ from operation kind",
            ));
        }
    }
    Ok(())
}

fn step_mutates_state(step: &TransactionIrStep) -> bool {
    matches!(step, TransactionIrStep::Queue { request, .. } if request.mutates_state())
        || matches!(step, TransactionIrStep::Orchestration { request, .. } if request.mutates_state())
        || matches!(step, TransactionIrStep::IntegrationWorkspace { request, .. } if request.mutates_state())
        || matches!(step, TransactionIrStep::Swarm { request, .. } if request.mutates_state())
        || matches!(step, TransactionIrStep::Scheduler { request, .. } if request.mutates_state())
        || matches!(step, TransactionIrStep::Timer { request, .. } if request.mutates_state())
        || matches!(
            step,
            TransactionIrStep::CoordinatorReport { .. }
                | TransactionIrStep::CoordinatorBoard { .. }
                | TransactionIrStep::CoordinatorDeadline { .. }
                | TransactionIrStep::RecoverCoordinatorDeadline { .. }
        )
        || matches!(step, TransactionIrStep::RouterReportNotice { .. })
        || matches!(step, TransactionIrStep::Paper { request, .. } if request.mutates_state())
        || matches!(step, TransactionIrStep::PaperLibrary { request, .. } if request.mutates_state())
        || matches!(step, TransactionIrStep::PaperArtifact { request, .. } if request.mutates_state())
        || matches!(step, TransactionIrStep::PaperBuildArtifact { request, .. } if request.mutates_state())
        || matches!(step, TransactionIrStep::PaperDocument { request, .. } if request.mutates_state())
        || matches!(step, TransactionIrStep::PaperPodcast { request, .. } if request.mutates_state())
        || matches!(step, TransactionIrStep::RawArchive { request, .. } if request.mutates_state())
        || matches!(step, TransactionIrStep::Research { request, .. } if request.mutates_state())
        || matches!(step, TransactionIrStep::Optimizer { request, .. } if request.mutates_state())
        || matches!(step, TransactionIrStep::Knowledge { request, .. } if request.mutates_state())
        || matches!(
            step,
            TransactionIrStep::ArtifactCreate { .. }
                | TransactionIrStep::ArtifactDelete { .. }
                | TransactionIrStep::ArtifactPin { .. }
                | TransactionIrStep::ToolResultArtifactPut { .. }
                | TransactionIrStep::ToolResultArtifactPrune { .. }
                | TransactionIrStep::RateLimitRecordAndCheck { .. }
                | TransactionIrStep::CompactionArchiveCreate { .. }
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
                | TransactionIrStep::ConversationSettingsUpdate { .. }
                | TransactionIrStep::ConversationMetadataUpdate { .. }
                | TransactionIrStep::TurnAppendSettled { .. }
                | TransactionIrStep::TurnCreatePair { .. }
                | TransactionIrStep::TurnQueueActivate { .. }
                | TransactionIrStep::TurnQueueCancel { .. }
                | TransactionIrStep::TurnSteerCommit { .. }
                | TransactionIrStep::TurnRelatedAnnounce { .. }
                | TransactionIrStep::TurnVisibleSync { .. }
                | TransactionIrStep::TurnAttemptCreate { .. }
                | TransactionIrStep::TurnAttemptDispatchWorker { .. }
                | TransactionIrStep::TurnAttemptClaim { .. }
                | TransactionIrStep::TurnAttemptBind { .. }
                | TransactionIrStep::TurnAttemptStart { .. }
                | TransactionIrStep::TurnPerceptionRecord { .. }
                | TransactionIrStep::TurnRecover { .. }
                | TransactionIrStep::TurnEventRecord { .. }
                | TransactionIrStep::TurnEventsPrune { .. }
                | TransactionIrStep::TurnSyncPrune { .. }
                | TransactionIrStep::CommandReceiptPrune { .. }
                | TransactionIrStep::TurnCleanup { .. }
                | TransactionIrStep::TurnDelete { .. }
                | TransactionIrStep::TurnSearchBackfillGlobal { .. }
                | TransactionIrStep::TurnCompact { .. }
                | TransactionIrStep::TurnBranchCreate { .. }
                | TransactionIrStep::TurnBranchDelete { .. }
                | TransactionIrStep::TurnProjectionUpdate { .. }
                | TransactionIrStep::EntityPut { .. }
                | TransactionIrStep::EntityDelete { .. }
                | TransactionIrStep::VersionedDocumentPut { .. }
                | TransactionIrStep::ProjectDispatchCutover { .. }
                | TransactionIrStep::ProjectModelSettlement { .. }
                | TransactionIrStep::ProjectFileGrantEffect { .. }
                | TransactionIrStep::VersionedDocumentDelete { .. }
                | TransactionIrStep::RecentProjectTouch { .. }
                | TransactionIrStep::RecentProjectTouchMany { .. }
                | TransactionIrStep::RecentProjectClear { .. }
                | TransactionIrStep::ProjectRelink { .. }
                | TransactionIrStep::DailyCostUpsert { .. }
                | TransactionIrStep::DailyCostDelete { .. }
                | TransactionIrStep::ProjectBrainCommand { .. }
                | TransactionIrStep::ProjectBrainRebuild { .. }
                | TransactionIrStep::BrowserSiteObservationRecord { .. }
                | TransactionIrStep::StreamAppend { .. }
                | TransactionIrStep::IndexedStreamAppend { .. }
                | TransactionIrStep::IndexedStreamAppendBatch { .. }
                | TransactionIrStep::IndexedStreamPrune { .. }
                | TransactionIrStep::TaskResultCheckpoint { .. }
                | TransactionIrStep::TaskResultAbort { .. }
                | TransactionIrStep::TaskResultRecoverRunning { .. }
                | TransactionIrStep::TenantUserCreate { .. }
                | TransactionIrStep::TenantUserPatch { .. }
                | TransactionIrStep::TenantUserSetStatus { .. }
                | TransactionIrStep::TenantUserSetRole { .. }
                | TransactionIrStep::TenantUserRecordLogin { .. }
                | TransactionIrStep::DesktopPairingReplacement { .. }
                | TransactionIrStep::DesktopConnectionObservation { .. }
                | TransactionIrStep::DesktopWaitDelivery { .. }
                | TransactionIrStep::DesktopWaitRegistration { .. }
                | TransactionIrStep::DesktopTokenDetach { .. }
                | TransactionIrStep::DesktopPairingRedemption { .. }
                | TransactionIrStep::CredentialCreate { .. }
                | TransactionIrStep::CredentialCreateIfOwnerEmpty { .. }
                | TransactionIrStep::CredentialAuthenticate { .. }
                | TransactionIrStep::CredentialTouch { .. }
                | TransactionIrStep::CredentialUpdate { .. }
                | TransactionIrStep::CredentialRevoke { .. }
                | TransactionIrStep::BillingLedgerAppend { .. }
                | TransactionIrStep::BillingPaymentRecord { .. }
                | TransactionIrStep::BillingPaymentBind { .. }
                | TransactionIrStep::BillingPaymentSettle { .. }
                | TransactionIrStep::BillingRedeemCodeApply { .. }
                | TransactionIrStep::BillingRedeemCodesMint { .. }
                | TransactionIrStep::BillingWalletApply { .. }
                | TransactionIrStep::BillingWalletSettle { .. }
        )
}
