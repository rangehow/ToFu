//! Transaction IR preparation, execution, receipt replay, and logical outbox capture.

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
use std::time::{Duration, Instant};

use crate::authority::{AuthorityDatabase, AuthorityTransaction};
use crate::logical_outbox::LogicalOutboxCapture;

#[cfg(test)]
use super::helpers::invalid_input;
use super::helpers::{lookup_receipt, step_domain, StepDomain};
use super::response::{result_bytes, IrResponse, IrSlots};
use super::types::{TransactionIr, TransactionIrStep};

pub(super) struct TurnEventBatchState {
    pub(super) batched_turn_events: bool,
    pub(super) turn_event_applied: Option<bool>,
    pub(super) adjacent_turn_projection: Option<crate::turn::AdjacentEventProjection>,
    pub(super) carried_after_turn_event: Option<usize>,
    pub(super) carried_after_previous_step: Option<usize>,
    pub(super) largest_turn_event_carried: usize,
}

pub(super) struct PrepareContext<'a, F: Fn() -> bool> {
    pub(super) database: &'a mut AuthorityDatabase,
    pub(super) transaction: &'a mut AuthorityTransaction,
    pub(super) ir: &'a TransactionIr,
    pub(super) slots: &'a mut IrSlots,
    pub(super) deadline_elapsed: &'a mut F,
    pub(super) snapshot_read_complete: &'a mut bool,
    pub(super) turn_events: &'a mut TurnEventBatchState,
}

/// Logical result and uncommitted effects. The transaction owns its snapshot
/// and private blob buffers until validation/publication or cancellation.
pub(crate) struct PreparedTransactionIr {
    pub response: IrResponse,
    pub transaction: Option<AuthorityTransaction>,
}

pub(crate) fn prepare_transaction_ir_with_deadline(
    database: &mut AuthorityDatabase,
    ir: &TransactionIr,
    deadline_budget: Duration,
) -> io::Result<PreparedTransactionIr> {
    prepare_transaction_ir_mode(database, ir, deadline_budget, IrStepExecution::Sequential)
}

/// Experimental explicit frame preparation. No production compiler or public
/// transport calls this port. The caller supplies one already-atomic IR; this
/// never joins requests, waits for future events or acknowledges before commit.
#[cfg(test)]
pub(crate) fn prepare_execution_frame_ir_with_deadline(
    database: &mut AuthorityDatabase,
    ir: &TransactionIr,
    deadline_budget: Duration,
) -> io::Result<PreparedTransactionIr> {
    if !ir.operation_kind.mutates_state() {
        return Err(invalid_input(
            "execution frame requires a command transaction",
        ));
    }
    prepare_transaction_ir_mode(
        database,
        ir,
        deadline_budget,
        IrStepExecution::ExperimentalTurnFrame,
    )
}

enum IrStepExecution {
    Sequential,
    #[cfg(test)]
    ExperimentalTurnFrame,
}

fn needs_identity_claim_scopes(ir: &TransactionIr) -> bool {
    ir.steps.iter().any(|step| {
        matches!(
            step,
            TransactionIrStep::PaperDocument { .. }
                | TransactionIrStep::PaperBuildArtifact { .. }
                | TransactionIrStep::RawArchive { .. }
                | TransactionIrStep::CompactionArchiveCreate { .. }
                | TransactionIrStep::Knowledge { .. }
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
                | TransactionIrStep::TurnAppendSettled { .. }
                | TransactionIrStep::TurnCreatePair { .. }
                | TransactionIrStep::TurnQueueActivate { .. }
                | TransactionIrStep::TurnQueueCancel { .. }
                | TransactionIrStep::TurnSteerCommit { .. }
                // Unified ledger commands mirror sealed episodes into
                // `compaction_archive` (which writes the tenant-global
                // `COMPACTION_ARCHIVE_ID_CLAIM_NAMESPACE` claim key).
                | TransactionIrStep::TurnLedger { .. }
                | TransactionIrStep::TurnRelatedAnnounce { .. }
                | TransactionIrStep::TurnVisibleSync { .. }
                | TransactionIrStep::TurnAttemptCreate { .. }
                | TransactionIrStep::TurnAttemptDispatchableList { .. }
                | TransactionIrStep::TurnAttemptDispatchWorker { .. }
                | TransactionIrStep::TurnAttemptGet { .. }
                | TransactionIrStep::TurnResumePlanRead { .. }
                | TransactionIrStep::TurnContextRead {
                    continue_plan: Some(_),
                    ..
                }
                | TransactionIrStep::TurnTimingTraceGet { .. }
                | TransactionIrStep::TurnTimingTraceList { .. }
                | TransactionIrStep::TurnPerceptionRecord { .. }
                | TransactionIrStep::TurnRecover { .. }
                | TransactionIrStep::Invocation { .. }
                // Scoped archive list/get resolve the child birth record in
                // the tenant-global task-result namespace.
                | TransactionIrStep::CompactionArchiveList { .. }
                | TransactionIrStep::CompactionArchiveGet { .. }
                | TransactionIrStep::TurnEventRecord { .. }
                | TransactionIrStep::TurnAttemptClaim { .. }
                | TransactionIrStep::TurnAttemptBind { .. }
                | TransactionIrStep::TurnAttemptStart { .. }
                | TransactionIrStep::WorkingFactWorkerGuard { .. }
                | TransactionIrStep::ProjectModelSettlement { .. }
                | TransactionIrStep::ProjectFileGrantEffect { .. }
                | TransactionIrStep::TurnEventsList { .. }
                | TransactionIrStep::TurnEventsPrune { .. }
                | TransactionIrStep::TurnSyncSnapshot { .. }
                | TransactionIrStep::TurnSyncRoundDirectory { .. }
                | TransactionIrStep::TurnSyncPage { .. }
                | TransactionIrStep::TurnSearchBackfillGlobal { .. }
                | TransactionIrStep::TurnCleanup { .. }
                | TransactionIrStep::TurnDelete { .. }
                | TransactionIrStep::TurnCompact { .. }
                | TransactionIrStep::TurnBranchDelete { .. }
                | TransactionIrStep::ProviderCreate { .. }
                | TransactionIrStep::ProviderDelete { .. }
                | TransactionIrStep::Queue { .. }
                | TransactionIrStep::Orchestration { .. }
                | TransactionIrStep::IntegrationWorkspace { .. }
                | TransactionIrStep::Swarm { .. }
                | TransactionIrStep::Scheduler { .. }
                | TransactionIrStep::Timer { .. }
                | TransactionIrStep::CoordinatorReport { .. }
                | TransactionIrStep::CoordinatorBoard { .. }
                | TransactionIrStep::CoordinatorDeadline { .. }
                | TransactionIrStep::RecoverCoordinatorDeadline { .. }
                | TransactionIrStep::RouterReportNotice { .. }
                | TransactionIrStep::PaperPodcast { .. }
                | TransactionIrStep::AutomationEventSettle { .. }
                | TransactionIrStep::AutomationProjectUpdate { .. }
                | TransactionIrStep::AutomationSkillSourceUpdate { .. }
                | TransactionIrStep::AutomationDefinitionUpdate { .. }
                | TransactionIrStep::AutomationDefinitionDraftGuard { .. }
                | TransactionIrStep::AutomationRunMutation { .. }
                | TransactionIrStep::AutomationRunCancel { .. }
                | TransactionIrStep::AutomationRunApprove { .. }
                | TransactionIrStep::WorkerJobEnqueue { .. }
                | TransactionIrStep::ResearchDiscoveryBirth { .. }
                | TransactionIrStep::ResearchDiscoveryHarvest { .. }
                | TransactionIrStep::ResearchSurveyMap { .. }
                | TransactionIrStep::ResearchIdeateTransition { .. }
                | TransactionIrStep::ResearchDiscoverySeeds { .. }
                | TransactionIrStep::WorkerJobGet { .. }
                | TransactionIrStep::WorkerJobClaimNext { .. }
                | TransactionIrStep::WorkerJobClaimHorizon { .. }
                | TransactionIrStep::WorkerJobActiveList { .. }
                | TransactionIrStep::WorkerJobDefer { .. }
                | TransactionIrStep::WorkerJobHeartbeat { .. }
                | TransactionIrStep::WorkerJobClaimState { .. }
                | TransactionIrStep::WorkerJobRequestCancel { .. }
                | TransactionIrStep::WorkerJobComplete { .. }
                | TransactionIrStep::ScheduledCompactionAdmission { .. }
                | TransactionIrStep::TaskResultCheckpoint { .. }
                | TransactionIrStep::TaskResultRecordGet { .. }
                | TransactionIrStep::TaskResultReplayGet { .. }
                | TransactionIrStep::HeadlessTaskReplayPage { .. }
                | TransactionIrStep::TaskResultAbort { .. }
                | TransactionIrStep::TaskResultAbortRequested { .. }
                | TransactionIrStep::TaskResultRecoverRunning { .. }
                | TransactionIrStep::TaskResultRecoveryPending { .. }
                | TransactionIrStep::TaskResultCostExperimentScan { .. }
                | TransactionIrStep::TenantUserCreate { .. }
                | TransactionIrStep::TenantUserGet { .. }
                | TransactionIrStep::TenantUserList { .. }
                | TransactionIrStep::TenantUserPatch { .. }
                | TransactionIrStep::TenantUserSetStatus { .. }
                | TransactionIrStep::TenantUserSetRole { .. }
                | TransactionIrStep::TenantUserAuthentication { .. }
                | TransactionIrStep::TenantUserRecordLogin { .. }
                | TransactionIrStep::DesktopPairingReplacement { .. }
                | TransactionIrStep::DesktopConnectionObservation { .. }
                | TransactionIrStep::DesktopWaitDelivery { .. }
                | TransactionIrStep::DesktopWaitRegistration { .. }
                | TransactionIrStep::DesktopTokenDetach { .. }
                | TransactionIrStep::DesktopPairingRedemption { .. }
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
                | TransactionIrStep::BillingLedgerAppend { .. }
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
        )
    }) || ir.steps.iter().any(|step| match step {
        // Scoped live answers resolve the owned attempt and update its existing
        // recovery sizing. A receipt retirement removes queue rows, whose claims
        // and summaries are tenant-global, as an ACK does. Ordinary settled
        // projection edits retain their scope.
        TransactionIrStep::TurnProjectionUpdate {
            human_guidance_answer_json,
            background_command_retirement_json,
            ..
        } => human_guidance_answer_json.is_some() || background_command_retirement_json.is_some(),
        TransactionIrStep::VersionedDocumentDelete {
            namespace,
            expected_value_json,
            ..
        } => {
            namespace == tofu_contracts::scheduled_compaction::NAMESPACE
                && expected_value_json.is_some()
        }
        // Every stream resolves immutable task ancestry before deciding whether
        // it is fenced. Omitting a caller claim cannot select a weaker scope.
        TransactionIrStep::IndexedStreamAppend { .. }
        | TransactionIrStep::IndexedStreamAppendBatch { .. } => true,
        TransactionIrStep::TaskResultCheckpoint { headless_event, .. } => headless_event.is_some(),
        _ => false,
    })
}

fn prepare_transaction_ir_mode(
    database: &mut AuthorityDatabase,
    ir: &TransactionIr,
    deadline_budget: Duration,
    execution: IrStepExecution,
) -> io::Result<PreparedTransactionIr> {
    // One wall-clock budget for the whole IR execution, shared by the long
    // read loops that materialize per-row payload documents (sync replay,
    // attempt event replay). They truncate to a resumable prefix instead of
    // holding the authority mutex past the caller's deadline.
    let started_at = Instant::now();
    let mut deadline_elapsed = || started_at.elapsed() >= deadline_budget;
    let mut snapshot_read_complete = false;
    ir.validate()?;
    let needs_identity_claim_scopes = needs_identity_claim_scopes(ir);
    // Only document IR admits its shared capacity namespace. Unrelated semantic
    // requests retain their existing scope set and allocation cost.
    let mut transaction = if ir
        .steps
        .iter()
        .any(|step| matches!(step, TransactionIrStep::PaperDocument { .. }))
    {
        database.begin_with_paper_document_scope(ir.tenant_id, ir.owner_user_id)?
    } else if needs_identity_claim_scopes {
        database.begin_with_identity_claim_scopes(ir.tenant_id, ir.owner_user_id)?
    } else {
        database.begin(ir.tenant_id, ir.owner_user_id)?
    };

    if let Some(response) = lookup_receipt(database, &mut transaction, ir)? {
        return Ok(PreparedTransactionIr {
            response: IrResponse::unverified(response),
            transaction: None,
        });
    }
    // A finite rotation install can fence writes for many request arrivals.
    // Do not repeatedly materialize projections and stage blobs only to fail
    // at commit. Replay identity is checked first; strict durability and the
    // commit-time fence remain authoritative after this early admission.
    if ir.operation_kind.mutates_state() {
        database.require_write_admission()?;
    }
    if ir.operation == "turn.perception.record" {
        database.exempt_content_free_diagnostic_from_logical_outbox(&mut transaction)?;
    }
    let mut slots = IrSlots::new();
    // Several Turn event records share one all-or-nothing outcome: a stale
    // attempt rejects every entry, so a mixed result may never commit.
    let mut turn_events = TurnEventBatchState {
        batched_turn_events: ir
            .steps
            .iter()
            .filter(|step| matches!(step, TransactionIrStep::TurnEventRecord { .. }))
            .nth(1)
            .is_some(),
        turn_event_applied: None,
        adjacent_turn_projection: None,
        carried_after_turn_event: None,
        carried_after_previous_step: None,
        largest_turn_event_carried: 0,
    };
    let _steps_timer = crate::fsync_stats::StageTimer::new(crate::fsync_stats::STAGE_IR_STEPS);
    let steps = match execution {
        IrStepExecution::Sequential => ir.steps.as_slice(),
        #[cfg(test)]
        IrStepExecution::ExperimentalTurnFrame => {
            for (slot, response) in crate::turn::execution_frame::record(
                database,
                &mut transaction,
                &ir.steps,
                &mut deadline_elapsed,
            )? {
                slots[slot] = Some(Some(response));
            }
            &[]
        }
    };
    for step in steps {
        if !matches!(step, TransactionIrStep::TurnEventRecord { .. }) {
            // Any other step may change head state a reconstruction depends on.
            turn_events.adjacent_turn_projection = None;
            transaction.clear_resident_projection_publications();
        }
        turn_events.carried_after_previous_step = turn_events.carried_after_turn_event.take();
        let mut ctx = PrepareContext {
            database,
            transaction: &mut transaction,
            ir,
            slots: &mut slots,
            deadline_elapsed: &mut deadline_elapsed,
            snapshot_read_complete: &mut snapshot_read_complete,
            turn_events: &mut turn_events,
        };
        match step_domain(step) {
            StepDomain::BillingAccounts => billing_accounts::execute_step(&mut ctx, step)?,
            StepDomain::Conversations => conversations::execute_step(&mut ctx, step)?,
            StepDomain::EntitiesStreams => entities_streams::execute_step(&mut ctx, step)?,
            StepDomain::KnowledgePaper => knowledge_paper::execute_step(&mut ctx, step)?,
            StepDomain::OrchestrationWorkers => {
                orchestration_workers::execute_step(&mut ctx, step)?
            }
            StepDomain::PlatformRuntime => platform_runtime::execute_step(&mut ctx, step)?,
            StepDomain::Turns => turns::execute_step(&mut ctx, step)?,
            StepDomain::TurnRuntime => turn_runtime::execute_step(&mut ctx, step)?,
            StepDomain::WorkspaceProject => workspace_project::execute_step(&mut ctx, step)?,
        }
    }
    if let Some(last) = turn_events.adjacent_turn_projection.take() {
        last.publish_with(&mut transaction);
    }
    drop(_steps_timer);
    let mut response = result_bytes(&ir.result, &mut slots)?;
    // This completion witness alone grants no cache eligibility. The semantic
    // boundary still checks the exact single-step IR and selected result slot.
    response.snapshot_read_complete = snapshot_read_complete;
    let Some(effects) = &ir.command_effects else {
        return Ok(PreparedTransactionIr {
            response,
            transaction: transaction.has_business_mutation().then_some(transaction),
        });
    };
    let receipt_cacheable = {
        let _policy = crate::fsync_stats::StageTimer::diagnostic(
            crate::fsync_stats::STAGE_IR_RECEIPT_RESPONSE_POLICY,
        );
        effects.store_receipt
            && if response.receipt_cacheable_proven {
                crate::request_profile::work(
                    crate::request_profile::Work::ReceiptPolicyProofReuse,
                    1,
                );
                true
            } else {
                serde_json::from_slice::<serde_json::Value>(&response).map_or(true, |value| {
                    !value.is_null()
                        && !value.as_object().is_some_and(|object| {
                            object.get("ok") == Some(&serde_json::Value::Bool(false))
                        })
                })
            }
    };
    if !receipt_cacheable && !transaction.has_business_mutation() {
        return Ok(PreparedTransactionIr {
            response,
            transaction: None,
        });
    }
    if receipt_cacheable {
        let _ta_receipt = crate::fsync_stats::StageTimer::new(crate::fsync_stats::STAGE_TA_RECEIPT);
        database.receipt_insert(
            &mut transaction,
            &effects.command_id,
            &ir.operation,
            effects.request_digest,
            &response,
            effects.committed_at_ms,
        )?;
    }
    if database.logical_outbox_is_configured() {
        let _ta_outbox = crate::fsync_stats::StageTimer::new(crate::fsync_stats::STAGE_TA_OUTBOX);
        database.capture_outbox_for_ir(
            &mut transaction,
            LogicalOutboxCapture {
                schema_version: effects.schema_version,
                registry_version: effects.registry_version,
                operation: ir.operation.to_owned(),
                request_id: effects.request_id.clone(),
                request_digest: effects.request_digest,
                command_id: Some(effects.command_id.clone()),
                committed_at_ms: effects.committed_at_ms,
                clear_payload: effects.outbox_payload.clone(),
            },
        )?;
    }
    Ok(PreparedTransactionIr {
        response,
        transaction: Some(transaction),
    })
}
