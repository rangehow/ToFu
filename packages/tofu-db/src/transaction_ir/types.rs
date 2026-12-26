//! Public Transaction IR schema types.

use serde_json::Value;

use crate::entity::EntityKey;
use crate::generated_storage_operations::StorageOperationKind;
use crate::stream::{StreamEvent, StreamKey};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EntityWriteCondition {
    Always,
    SlotMissing(usize),
    SlotPresent(usize),
}

#[derive(Clone, Debug)]
pub struct IndexedStreamAppendItem {
    pub task_id: String,
    pub application_sequence: u64,
    pub event_type: String,
    pub payload_json: Vec<u8>,
    pub created_at_ms: i64,
    /// Conversation-attempt fence: when non-empty, the append is rejected
    /// with `attempt_not_live` unless every listed attempt still exists with
    /// a live status. Enforced inside the append transaction so a streaming
    /// producer needs no separate authoritative pre-read per visible frame
    /// (2026-09-18 stream-churn fix; mirrors the SQL sidecar's
    /// `require_attempts_live` in `_records._append_event_row`).
    pub require_attempts_live: Vec<String>,
    pub worker_claim: Option<crate::worker_job::PublicationClaim>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IndexedStreamRetentionClass {
    Streaming,
    Structural,
}

#[derive(Clone, Debug)]
#[allow(clippy::large_enum_variant)]
pub enum TransactionIrStep {
    BillingLedgerAppend {
        entry: crate::billing::LedgerEntry,
        slot: usize,
    },
    BillingLedgerFind {
        user_id: String,
        kind: String,
        ref_type: String,
        ref_id: String,
        slot: usize,
    },
    BillingLedgerList {
        request: crate::billing::LedgerListRequest,
        slot: usize,
    },
    BillingLedgerRecompute {
        user_id: String,
        slot: usize,
    },
    BillingPaymentFind {
        provider: String,
        provider_id: String,
        slot: usize,
    },
    BillingPaymentList {
        request: crate::billing::PaymentListRequest,
        slot: usize,
    },
    BillingPaymentRecord {
        provider: String,
        provider_id: String,
        payload_json: Vec<u8>,
        created_at: u64,
        physical_updated_at_ms: u64,
        slot: usize,
    },
    BillingPaymentBind {
        payment_id: String,
        payload_json: Vec<u8>,
        physical_updated_at_ms: u64,
        slot: usize,
    },
    BillingPaymentSettle {
        payment_id: String,
        payload_json: Vec<u8>,
        settled_at: u64,
        physical_updated_at_ms: u64,
        slot: usize,
    },
    BillingRedeemCodeApply {
        request: crate::billing::RedeemApplyRequest,
        slot: usize,
    },
    BillingRedeemCodesList {
        request: crate::billing::RedeemListRequest,
        slot: usize,
    },
    BillingRedeemCodesMint {
        request: crate::billing::RedeemMintRequest,
        slot: usize,
    },
    BillingReserveStale {
        cutoff_ts: u64,
        limit: usize,
        slot: usize,
    },
    BillingWalletApply {
        request: crate::billing::WalletApplyRequest,
        slot: usize,
    },
    BillingWalletGet {
        user_id: String,
        slot: usize,
    },
    BillingWalletSettle {
        request: crate::billing::WalletSettleRequest,
        slot: usize,
    },
    ArtifactCreate {
        request: crate::artifact::CreateRequest,
        slot: usize,
    },
    ArtifactGet {
        artifact_id: String,
        include_content: bool,
        slot: usize,
    },
    ArtifactList {
        conversation_id: String,
        include_deleted: bool,
        slot: usize,
    },
    ArtifactDelete {
        artifact_id: String,
        deleted_at_ms: u64,
        slot: usize,
    },
    ArtifactVersions {
        artifact_id: String,
        slot: usize,
    },
    ArtifactLibrary {
        limit: usize,
        slot: usize,
    },
    ArtifactPin {
        artifact_id: String,
        pinned: bool,
        slot: usize,
    },
    ToolResultArtifactPut {
        content: String,
        media_type: String,
        created_at_ms: u64,
        expires_at_ms: u64,
        slot: usize,
    },
    ToolResultArtifactRead {
        artifact_ref: String,
        now_ms: u64,
        offset: serde_json::Value,
        selector: String,
        limit: usize,
        slot: usize,
    },
    ToolResultArtifactSearch {
        artifact_ref: String,
        query: String,
        now_ms: u64,
        cursor: serde_json::Value,
        selector: String,
        limit: usize,
        slot: usize,
    },
    ToolResultArtifactPrune {
        now_ms: u64,
        limit: usize,
        slot: usize,
    },
    SystemSchemaVersion {
        slot: usize,
    },
    RateLimitRecordAndCheck {
        request: crate::rate_limit::RecordAndCheckRequest,
        slot: usize,
    },
    CompactionArchiveCreate {
        archive_id: String,
        conversation_id: String,
        archive_scope: String,
        messages_json: Vec<u8>,
        summary: String,
        receipt_json: Vec<u8>,
        trigger: String,
        task_id: String,
        round_num: u64,
        model: String,
        tokens_before: u64,
        tokens_after: u64,
        msgs_before: u64,
        msgs_after: u64,
        reason: String,
        created_at_ms: u64,
        committed_at_ms: u64,
        slot: usize,
    },
    CompactionArchiveList {
        conversation_id: String,
        archive_scope: String,
        limit: usize,
        slot: usize,
    },
    CompactionArchiveGet {
        conversation_id: String,
        archive_id: String,
        archive_scope: String,
        include_messages: bool,
        include_post_messages: bool,
        slot: usize,
    },
    CompactionArchiveUpdateSummary {
        archive_id: String,
        archive_scope: String,
        summary: String,
        tokens_after: u64,
        msgs_after: u64,
        receipt_json: Option<Vec<u8>>,
        post_messages_json: Option<Vec<u8>>,
        committed_at_ms: u64,
        slot: usize,
    },
    CompactionArchiveDeleteConversation {
        conversation_id: String,
        archive_scope: String,
        slot: usize,
    },
    CompactionArchivePrune {
        conversation_id: String,
        archive_scope: String,
        keep: usize,
        slot: usize,
    },
    ConversationPortableImport {
        payload: Vec<u8>,
        committed_at_ms: u64,
        slot: usize,
    },
    ConversationCreate {
        conversation_id: String,
        title: String,
        settings_json: Vec<u8>,
        created_at_ms: u64,
        updated_at_ms: u64,
        committed_at_ms: u64,
    },
    ConversationClone {
        source_conversation_id: String,
        destination_conversation_id: String,
        title: Option<String>,
        identity_seed: [u8; 32],
        committed_at_ms: u64,
        slot: usize,
    },
    ConversationDelete {
        conversation_id: String,
        deleted_at_ms: u64,
        slot: usize,
    },
    ConversationRestore {
        conversation_id: String,
        committed_at_ms: u64,
        slot: usize,
    },
    ConversationPurge {
        conversation_id: String,
        purged_at_ms: u64,
        slot: usize,
    },
    ConversationTrashPrune {
        deleted_before_ms: u64,
        maximum_conversations: usize,
        slot: usize,
    },
    ConversationCount {
        slot: usize,
    },
    ConversationActivityDates {
        updated_at_gte: i64,
        created_at_lt: Option<i64>,
        day_boundaries_ms: Vec<i64>,
        limit: usize,
        slot: usize,
    },
    ConversationTurnUsage {
        conversation_id: String,
        timestamp_gte: i64,
        timestamp_lt: i64,
        title_fallback_characters: usize,
        slot: usize,
    },
    ConversationDiagnostic {
        request: crate::turn::diagnostic::Request,
        slot: usize,
    },
    ConversationGet {
        conversation_id: String,
        include_messages: bool,
        message_window: usize,
        before_sequence: Option<i64>,
        anchor_turn_id: Option<String>,
        slot: usize,
    },
    ConversationSettingsUpdate {
        conversation_id: String,
        updates_json: Vec<u8>,
        replace: bool,
        expected_settings_json: Option<Vec<u8>>,
        expected_revision: Option<u64>,
        committed_at_ms: u64,
        slot: usize,
    },
    ConversationMetadataUpdate {
        conversation_id: String,
        title: Option<String>,
        expected_title: Option<String>,
        updated_at_ms: Option<u64>,
        committed_at_ms: u64,
        slot: usize,
    },
    ConversationCatalogPage {
        folder_id: Option<String>,
        before_updated_at_ms: Option<u64>,
        before_id: String,
        limit: usize,
        settings_keys: Option<Vec<String>>,
        exclude_workers: bool,
        slot: usize,
    },
    ConversationList {
        project_path: Option<String>,
        title_contains: Option<String>,
        ids: Option<std::collections::BTreeSet<String>>,
        updated_at_gte: Option<i64>,
        updated_at_gt: Option<i64>,
        created_at_lt: Option<i64>,
        updated_descending: bool,
        settings_keys: Option<Vec<String>>,
        include_messages: bool,
        limit: usize,
        slot: usize,
    },
    ModelRoutingGet {
        tenant_label: String,
        slot: usize,
    },
    ModelRoutingCommit {
        tenant_label: String,
        expected_revision: u64,
        document_json: Vec<u8>,
        migration_receipt_json: Option<Vec<u8>>,
        updated_at: f64,
        slot: usize,
    },
    ModelRoutingMigrationReceiptGet {
        tenant_label: String,
        slot: usize,
    },
    ModelRoutingMigrationReceiptPut {
        tenant_label: String,
        receipt_json: Vec<u8>,
        initial_document_json: Option<Vec<u8>>,
        updated_at: f64,
        slot: usize,
    },
    ModelRoutingSecretPut {
        tenant_label: String,
        secret_reference: String,
        ciphertext: String,
        key_hint: String,
        updated_at: f64,
        slot: usize,
    },
    ModelRoutingSecretGet {
        tenant_label: String,
        secret_reference: String,
        slot: usize,
    },
    ModelRoutingSecretList {
        tenant_label: String,
        slot: usize,
    },
    ModelRoutingSecretDelete {
        tenant_label: String,
        secret_reference: String,
        slot: usize,
    },
    ModelRoutingSecretPrune {
        tenant_label: String,
        active_secret_references: std::collections::BTreeSet<String>,
        updated_before: f64,
        slot: usize,
    },
    ProviderCreate {
        tenant_label: String,
        provider_id: String,
        document_json: Vec<u8>,
        physical_updated_at_ms: u64,
        slot: usize,
    },
    ProviderGet {
        tenant_label: String,
        provider_id: String,
        slot: usize,
    },
    ProviderList {
        tenant_label: String,
        slot: usize,
    },
    ProviderUpdate {
        tenant_label: String,
        provider_id: String,
        updates_json: Vec<u8>,
        updated_at: f64,
        physical_updated_at_ms: u64,
        slot: usize,
    },
    ProviderDelete {
        tenant_label: String,
        provider_id: String,
        slot: usize,
    },
    ProviderTouch {
        tenant_label: String,
        provider_id: String,
        used_at: f64,
        physical_updated_at_ms: u64,
        slot: usize,
    },
    TaskResultCheckpoint {
        worker_claim: Option<crate::worker_job::PublicationClaim>,
        tool_effect_intent: Option<String>,
        task_id: String,
        headless_event: Option<IndexedStreamAppendItem>,
        value_json: Vec<u8>,
        expected_version: u64,
        updated_at_ms: u64,
        guarded: bool,
        require_parent: bool,
        cache_prefix_hwm: Option<u64>,
        last_turn_cache_read: Option<u64>,
        cache_baseline: Option<Value>,
        slot: usize,
    },
    TaskResultRecordGet {
        task_id: String,
        requested_user_id: u64,
        slot: usize,
    },
    TaskResultReplayGet {
        task_id: String,
        requested_user_id: u64,
        include_terminal_payload: bool,
        include_metadata: bool,
        slot: usize,
    },
    HeadlessTaskReplayPage {
        request: tofu_contracts::headless_client_sqlite::ReplayPage,
        slot: usize,
    },
    TaskResultSummaryList {
        requested_user_id: Option<u64>,
        status: Option<String>,
        conversation_id: Option<String>,
        completed_before_ms: Option<i64>,
        limit: usize,
        scan_limit: usize,
        order_by: String,
        after_key: String,
        slot: usize,
    },
    TaskResultAbort {
        task_id: String,
        requested_user_id: u64,
        source: String,
        requested_at_ms: u64,
        slot: usize,
    },
    TaskResultAbortRequested {
        task_id: String,
        requested_user_id: u64,
        slot: usize,
    },
    TaskResultRecoverRunning {
        interrupted_reason: String,
        maximum_rows: usize,
        scan_limit: usize,
        updated_at_ms: u64,
        slot: usize,
    },
    TaskResultRecoveryPending {
        slot: usize,
    },
    TaskResultCostExperimentScan {
        requested_user_id: u64,
        experiment_id: String,
        completed_at_gte: i64,
        limit: usize,
        scan_limit: usize,
        after_key: String,
        slot: usize,
    },
    TenantUserCreate {
        request: crate::tenant_user::CreateRequest,
        slot: usize,
    },
    TenantUserGet {
        selector: crate::tenant_user::Selector,
        slot: usize,
    },
    TenantUserList {
        request: crate::tenant_user::ListRequest,
        slot: usize,
    },
    TenantUserPatch {
        request: tofu_contracts::account_patch::AccountPatch,
        authority_now_ms: u64,
        slot: usize,
    },
    TenantUserSetStatus {
        user_id: String,
        status: String,
        slot: usize,
    },
    TenantUserSetRole {
        user_id: String,
        role: String,
        slot: usize,
    },
    TenantUserAuthentication {
        email: String,
        slot: usize,
    },
    TenantUserRecordLogin {
        user_id: String,
        last_login_at: u64,
        slot: usize,
    },
    CredentialCreate {
        request: crate::credential::CreateRequest,
        slot: usize,
    },
    CredentialAdminMint {
        request: tofu_contracts::account_patch::AdminUserKeyMint,
        authority_now_ms: u64,
        slot: usize,
    },
    CredentialCreateIfOwnerEmpty {
        request: crate::credential::CreateRequest,
        slot: usize,
    },
    CredentialGet {
        boundary: crate::credential::Boundary,
        credential_id: String,
        slot: usize,
    },
    CredentialList {
        boundary: crate::credential::Boundary,
        slot: usize,
    },
    CredentialExists {
        boundary: crate::credential::Boundary,
        slot: usize,
    },
    CredentialAuthenticate {
        secret_hash: String,
        now: f64,
        slot: usize,
    },
    CredentialValidate {
        secret_hash: String,
        now: f64,
        slot: usize,
    },
    CredentialIdentify {
        secret_hash: String,
        slot: usize,
    },
    CredentialTouch {
        boundary: crate::credential::Boundary,
        credential_id: String,
        used_at: f64,
        touch_if_before: f64,
        slot: usize,
    },
    CredentialUpdate {
        boundary: crate::credential::Boundary,
        credential_id: String,
        request: crate::credential::UpdateRequest,
        slot: usize,
    },
    CredentialRevoke {
        boundary: crate::credential::Boundary,
        credential_id: String,
        revoked_at: f64,
        slot: usize,
    },
    AutomationSkillSourceUpdate {
        request: crate::automation_skill_source::Request,
        slot: usize,
    },
    AutomationProjectUpdate {
        request: crate::automation_project::Request,
        slot: usize,
    },
    AutomationDefinitionUpdate {
        request: crate::automation_definition::Request,
        slot: usize,
    },
    AutomationEventSettle {
        request: crate::automation_events::Request,
        slot: usize,
    },
    AutomationDefinitionDraftGuard {
        key: String,
    },
    AutomationRunMutation {
        request: crate::automation_run::Request,
        advance: bool,
        slot: usize,
    },
    AutomationRunCancel {
        request: crate::automation_run::CancelRequest,
        slot: usize,
    },
    AutomationRunApprove {
        request: crate::automation_approval::ApproveRequest,
        slot: usize,
    },
    WorkerJobEnqueue {
        task_id: String,
        user_id: u64,
        tenant_label: String,
        task_kind: String,
        payload_json: Vec<u8>,
        idempotency_key: String,
        request_digest: String,
        priority: u16,
        available_at_ms: u64,
        now_ms: u64,
        slot: usize,
    },
    WorkerJobGet {
        task_id: String,
        user_id: u64,
        slot: usize,
    },
    WorkerJobClaimNext {
        worker_id: String,
        now_ms: u64,
        lease_ms: u64,
        task_kinds: Vec<String>,
        user_id: Option<u64>,
        slot: usize,
    },
    WorkerJobClaimHorizon {
        task_kinds: Vec<String>,
        user_id: Option<u64>,
        slot: usize,
    },
    WorkerJobActiveList {
        task_kinds: Vec<String>,
        user_id: Option<u64>,
        slot: usize,
    },
    WorkerJobDefer {
        task_id: String,
        worker_id: String,
        fencing_token: u64,
        now_ms: u64,
        available_at_ms: u64,
        automation_clock: bool,
        replay_cursor: u64,
        observed_cancel_sequence: u64,
        observed_wake_sequence: u64,
        user_id: Option<u64>,
        slot: usize,
    },
    WorkerJobHeartbeat {
        task_id: String,
        worker_id: String,
        fencing_token: u64,
        now_ms: u64,
        lease_ms: u64,
        replay_cursor: u64,
        user_id: Option<u64>,
        slot: usize,
    },
    WorkerJobClaimState {
        task_id: String,
        worker_id: String,
        fencing_token: u64,
        now_ms: u64,
        user_id: Option<u64>,
        slot: usize,
    },
    WorkerJobRequestCancel {
        task_id: String,
        user_id: u64,
        now_ms: u64,
        reason: String,
        slot: usize,
    },
    WorkerJobComplete {
        task_id: String,
        worker_id: String,
        fencing_token: u64,
        now_ms: u64,
        terminal_status: String,
        result_ref: String,
        replay_cursor: u64,
        error_json: Vec<u8>,
        user_id: Option<u64>,
        slot: usize,
    },
    TurnAppendSettled {
        conversation_id: String,
        actor: String,
        status: String,
        projection_json: Vec<u8>,
        projection_timestamp: Option<serde_json::Value>,
        settlement_json: Vec<u8>,
        lane_id: String,
        command_id: String,
        kind: String,
        run_id: String,
        turn_id: String,
        attempt_id: Option<String>,
        created_at_ms: u64,
        committed_at_ms: u64,
        allow_create: bool,
        default_title: String,
        default_settings_json: Vec<u8>,
        default_created_at_ms: u64,
        slot: usize,
    },
    TurnCreatePair {
        request: Box<crate::turn::CreatePairRequest>,
        slot: usize,
    },
    TurnQueueActivate {
        request: crate::turn::QueueTransitionRequest,
        slot: usize,
    },
    TurnQueueCancel {
        request: crate::turn::QueueTransitionRequest,
        slot: usize,
    },
    TurnSteerCommit {
        request: crate::turn::SteerCommitRequest,
        slot: usize,
    },
    TurnRelatedAnnounce {
        request: crate::turn::RelatedAnnounceRequest,
        slot: usize,
    },
    TurnVisibleSync {
        request: Box<crate::turn::VisibleSyncRequest>,
        slot: usize,
    },
    TurnExists {
        conversation_id: String,
        slot: usize,
    },
    TurnGet {
        conversation_id: String,
        turn_id: String,
        include_projection: bool,
        content_preview_chars: Option<usize>,
        expected: Option<(u64, String, String)>,
        slot: usize,
    },
    TurnResumePlanRead {
        conversation_id: String,
        turn_id: String,
        attempt_id: String,
        projection_revision: u64,
        slot: usize,
    },
    TurnImageGet {
        conversation_id: String,
        turn_id: String,
        projection_revision: u64,
        image_index: usize,
        slot: usize,
    },
    TurnProjectionPage {
        conversation_id: String,
        turn_id: String,
        projection_revision: Option<u64>,
        page: u64,
        slot: usize,
    },
    TurnContextRead {
        conversation_id: String,
        turn_id: String,
        replay: bool,
        after_turn_id: Option<String>,
        continue_plan: Option<crate::turn::model_context::ContinuePlanRequest>,
        slot: usize,
    },
    /// The eight unified-context-ledger operations. Their payload validation
    /// happened in `semantic_executor`; execution stays inside the one
    /// authority transaction so the append and its archive effects (or the
    /// seal and its projection) commit atomically.
    TurnLedger {
        operation: String,
        payload: serde_json::Map<String, serde_json::Value>,
        slot: usize,
    },
    TurnList {
        conversation_id: String,
        lane_id: Option<String>,
        slot: usize,
    },
    TurnListDelta {
        conversation_id: String,
        since_ms: u64,
        known_revisions: std::collections::BTreeMap<String, u64>,
        server_now_ms: u64,
        slot: usize,
    },
    TurnRevision {
        conversation_id: String,
        slot: usize,
    },
    TurnTimingTraceGet {
        task_id: String,
        slot: usize,
    },
    TurnTimingTraceList {
        conversation_id: String,
        before_created_at: Option<u64>,
        limit: usize,
        include_request_counts: bool,
        slot: usize,
    },
    TurnPerceptionRecord {
        request: crate::turn::PerceptionRecordRequest,
        slot: usize,
    },
    TurnRecover {
        request: crate::turn::RecoverRequest,
        slot: usize,
    },
    TurnEventRecord {
        request: crate::turn::EventRecordRequest,
        slot: usize,
    },
    TurnAttemptCreate {
        request: crate::turn::AttemptCreateRequest,
        slot: usize,
    },
    TurnAttemptDispatchableList {
        created_before_ms: u64,
        limit: usize,
        slot: usize,
    },
    TurnAttemptDispatchWorker {
        request: crate::turn::AttemptDispatchWorkerRequest,
        slot: usize,
    },
    TurnAttemptGet {
        attempt_id: String,
        command_lookup: Option<(String, String)>,
        include_execution_config: bool,
        slot: usize,
    },
    TurnAttemptClaim {
        attempt_id: String,
        dispatch_owner_id: String,
        committed_at_ms: u64,
        slot: usize,
    },
    TurnAttemptBind {
        attempt_id: String,
        task_id: String,
        dispatch_owner_id: String,
        committed_at_ms: u64,
        slot: usize,
    },
    TurnAttemptStart {
        attempt_id: String,
        task_id: String,
        automation_context: Option<crate::automation_events::TaskStartedContext>,
        native_automation_event: bool,
        worker_claim: Option<crate::worker_job::PublicationClaim>,
        worker_process: Option<Value>,
        project_segmented_grants: bool,
        committed_at_ms: u64,
        slot: usize,
    },
    TurnEventsList {
        attempt_id: String,
        after: u64,
        limit: usize,
        patch_mode: bool,
        slot: usize,
    },
    TurnEventsPrune {
        request: crate::turn::EventPruneRequest,
        slot: usize,
    },
    TurnDelete {
        conversation_id: String,
        turn_ids: Vec<String>,
        deleted_at_ms: u64,
        slot: usize,
    },
    TurnCompact {
        request: crate::turn::CompactRequest,
        slot: usize,
    },
    TurnBranchCreate {
        conversation_id: String,
        parent_turn_id: String,
        lane_id: String,
        title: String,
        kind: String,
        anchor_text: String,
        parent_selection: String,
        expected_projection_revision: u64,
        updated_at_ms: u64,
        committed_at_ms: u64,
        slot: usize,
    },
    TurnBranchDelete {
        conversation_id: String,
        parent_turn_id: String,
        lane_id: String,
        deleted_at_ms: u64,
        committed_at_ms: u64,
        slot: usize,
    },
    TurnProjectionUpdate {
        preserve_activity: bool,
        human_guidance_answer_json: Option<Vec<u8>>,
        /// Retires the queue rows of the round-0 receipt block the projection
        /// holds, in this transaction; never together with a guidance answer.
        background_command_retirement_json: Option<Vec<u8>>,
        conversation_id: String,
        turn_id: String,
        projection_json: Vec<u8>,
        expected_projection_revision: u64,
        updated_at_ms: u64,
        committed_at_ms: u64,
        slot: usize,
    },
    TurnSyncSnapshot {
        conversation_id: String,
        turn_limit: usize,
        max_projection_bytes: usize,
        include_artifact_hint: bool,
        slot: usize,
    },
    TurnSyncRoundDirectory {
        conversation_id: String,
        lane_id: String,
        offset: u64,
        limit: usize,
        sync_sequence: u64,
        anchor_turn_id: String,
        slot: usize,
    },
    TurnSyncPage {
        conversation_id: String,
        lane_id: String,
        before_ordinal: u64,
        limit: usize,
        sync_sequence: u64,
        anchor_sequence: u64,
        max_projection_bytes: usize,
        slot: usize,
    },
    TurnSyncChanges {
        conversation_id: String,
        after: u64,
        limit: usize,
        max_bytes: Option<usize>,
        slot: usize,
    },
    TurnSyncPrune {
        request: crate::turn::SyncPruneRequest,
        slot: usize,
    },
    CommandReceiptPrune {
        committed_before_ms: u64,
        max_rows: usize,
        slot: usize,
    },
    TurnCleanup {
        request: crate::turn::CleanupRequest,
        slot: usize,
    },
    TurnSearchBackfillGlobal {
        request: crate::semantic_executor::search_backfill_global::GlobalBackfillRequest,
        slot: usize,
    },
    EntityRead {
        key: EntityKey,
        slot: usize,
    },
    EntityRequireAbsent {
        key: EntityKey,
    },
    ResearchDiscoveryBirth {
        request: tofu_contracts::research_discovery_birth::BirthRequest,
        updated_at_ms: u64,
        slot: usize,
    },
    ResearchDiscoveryHarvest {
        task: String,
        claim: crate::worker_job::PublicationClaim,
        updated_at_ms: u64,
        slot: usize,
    },
    ResearchSurveyMap {
        task: String,
        claim: crate::worker_job::PublicationClaim,
        command: tofu_contracts::research_survey_map::Command,
        updated_at_ms: u64,
        slot: usize,
    },
    ResearchReviewTransition {
        task: String,
        command: tofu_contracts::research_review_dispatch::DispatchCommand,
        updated_at_ms: u64,
        slot: usize,
    },
    ResearchIdeateTransition {
        task: String,
        claim: crate::worker_job::PublicationClaim,
        command: tofu_contracts::research_ideate::DispatchCommand,
        updated_at_ms: u64,
        slot: usize,
    },
    ResearchDiscoverySeeds {
        task: String,
        claim: crate::worker_job::PublicationClaim,
        version: u64,
        seeds: Vec<String>,
        rounds: serde_json::Value,
        updated_at_ms: u64,
        slot: usize,
    },
    ResearchDiscoveryPublication {
        task: String,
        evidence: tofu_contracts::research_discovery::PublicationEvidence,
    },
    ScheduledCompactionAdmission {
        key: EntityKey,
        logical_key: String,
        conversation: String,
        turn: String,
        attempt: String,
        version: u64,
        expected: serde_json::Value,
        worker: crate::worker_job::PublicationClaim,
    },
    WorkingFactWorkerGuard {
        conversation: String,
        api_tenant: Option<String>,
        admission: tofu_contracts::working_facts_records::WorkerAdmission,
    },
    EntityPut {
        key: EntityKey,
        value: Vec<u8>,
        condition: EntityWriteCondition,
    },
    EntityDelete {
        key: EntityKey,
        condition: EntityWriteCondition,
    },
    DesktopConnectionObservation {
        observation: Box<tofu_contracts::desktop_device_waits::Observation>,
        now_unix_ms: u64,
        slot: usize,
    },
    DesktopWaitDelivery {
        request: Box<tofu_contracts::desktop_device_waits::Delivery>,
        now_unix_ms: u64,
        slot: usize,
    },
    DesktopWaitRegistration {
        request: Box<tofu_contracts::desktop_device_waits::Registration>,
        now_unix_ms: u64,
        slot: usize,
    },
    DesktopTokenDetach {
        request: Box<tofu_contracts::desktop_pairing::TokenDetach>,
        now_unix_ms: u64,
        slot: usize,
    },
    DesktopPairingReplacement {
        request: Box<tofu_contracts::desktop_pairing::Replacement>,
        now_unix_ms: u64,
        slot: usize,
    },
    DesktopPairingRedemption {
        request: Box<tofu_contracts::desktop_pairing::Redemption>,
        now_unix_ms: u64,
        slot: usize,
    },
    DeviceNodeWitness {
        key: EntityKey,
        logical_key: String,
        owner: u64,
        node_id: Option<String>,
        version: u64,
        credential: Option<String>,
        state: Option<&'static str>,
        slot: usize,
    },
    VersionedDocumentGet {
        key: EntityKey,
        namespace: String,
        logical_key: String,
        slot: usize,
    },
    HybridIndexSearch {
        request: crate::hybrid_index::HybridSearchRequest,
        slot: usize,
    },
    VersionedDocumentList {
        include_value: bool,
        start: EntityKey,
        end: EntityKey,
        namespace: String,
        limit: usize,
        reverse: bool,
        updated_at_gte: Option<u64>,
        updated_at_lt: Option<u64>,
        slot: usize,
    },
    VersionedDocumentPut {
        key: EntityKey,
        namespace: String,
        logical_key: String,
        value_json: Vec<u8>,
        expected_version: Option<u64>,
        updated_at_ms: u64,
        slot: usize,
    },
    VersionedDocumentRequireVersion {
        key: EntityKey,
        namespace: String,
        logical_key: String,
        version: u64,
    },
    VerifyProjectLinkedRework {
        project: String,
        assignment: Value,
    },
    VerifyCoordinatorDueWitness {
        proposal: tofu_contracts::coordinator_deadline::ProposedWake,
        observed_at_ms: u64,
    },
    ProjectDispatchCutover {
        project: String,
        committed_at_ms: u64,
        slot: usize,
    },
    ProjectModelSettlement {
        project: String,
        settlement: tofu_contracts::project_model_settlement::ModelSettlement,
        committed_at_ms: u64,
        slot: usize,
    },
    ProjectFileGrantEffect {
        project: String,
        effect: tofu_contracts::project_file_grant::FileGrantEffect,
        committed_at_ms: u64,
        slot: usize,
    },
    VersionedDocumentDelete {
        key: EntityKey,
        namespace: String,
        logical_key: String,
        expected_version: Option<u64>,
        expected_value_json: Option<Vec<u8>>,
        slot: usize,
    },
    RecentProjectList {
        slot: usize,
    },
    RecentProjectTouch {
        path: String,
        last_used: u64,
        updated_at_ms: u64,
        slot: usize,
    },
    RecentProjectTouchMany {
        paths: Vec<String>,
        last_used: u64,
        updated_at_ms: u64,
        slot: usize,
    },
    RecentProjectClear {
        slot: usize,
    },
    ProjectRelink {
        old_path: String,
        new_path: String,
        updated_at_ms: u64,
        slot: usize,
    },
    Queue {
        request: crate::queue::Request,
        slot: usize,
    },
    ModelContinuation {
        request: crate::model_continuation::Request,
        slot: usize,
    },
    Invocation {
        request: crate::invocation::Request,
        slot: usize,
    },
    Orchestration {
        request: crate::orchestration::Request,
        slot: usize,
    },
    IntegrationWorkspace {
        request: crate::integration_workspace::Request,
        slot: usize,
    },
    Swarm {
        request: crate::swarm::Request,
        slot: usize,
    },
    Scheduler {
        request: crate::scheduler::Request,
        slot: usize,
    },
    Timer {
        request: crate::timer::Request,
        slot: usize,
    },
    CoordinatorDeadline {
        delivery: tofu_contracts::coordinator_deadline::Delivery,
        updated_at_ms: u64,
        slot: usize,
    },
    RecoverCoordinatorDeadline {
        request: tofu_contracts::coordinator_deadline::Recovery,
        updated_at_ms: u64,
        slot: usize,
    },
    CoordinatorBoard {
        write: tofu_contracts::coordinator_board::Write,
        updated_at_ms: u64,
        slot: usize,
    },
    CoordinatorReport {
        report: tofu_contracts::coordinator_report::Publication,
        updated_at_ms: u64,
        slot: usize,
    },
    RouterReportNotice {
        delivery: tofu_contracts::router_report_notice::Delivery,
        updated_at_ms: u64,
        slot: usize,
    },
    DailyCostMonth {
        year: u64,
        month: u64,
        slot: usize,
    },
    DailyCostLatest {
        slot: usize,
    },
    DailyCostPersistedDates {
        dates: Vec<String>,
        slot: usize,
    },
    DailyCostUpsert {
        date: String,
        cost: f64,
        conversations_json: Vec<u8>,
        computed_at: u64,
        updated_at_ms: u64,
        slot: usize,
    },
    DailyCostDelete {
        date: Option<String>,
        slot: usize,
    },
    LogAggregateFlush {
        rows_json: Vec<u8>,
        cutoff_ms: Option<u64>,
        updated_at_ms: u64,
        slot: usize,
    },
    LogAggregateQuery {
        level: String,
        q: String,
        sort: crate::log_aggregate::QuerySort,
        limit: usize,
        slot: usize,
    },
    PluginRegister {
        manifest_json: Vec<u8>,
        updated_at_ms: u64,
        slot: usize,
    },
    PluginManifestGet {
        namespace: String,
        slot: usize,
    },
    PluginRowOperation {
        request: crate::plugin_rows::DynRequest,
        slot: usize,
    },
    Paper {
        request: crate::paper::Request,
        slot: usize,
    },
    PaperBuildArtifact {
        request: crate::paper_build_artifact::Request,
        slot: usize,
    },
    PaperDocument {
        request: crate::paper_document::Request,
        slot: usize,
    },
    PaperArtifact {
        request: crate::paper_artifact::Request,
        slot: usize,
    },
    PaperLibrary {
        request: crate::paper_library::Request,
        slot: usize,
    },
    PaperPodcast {
        request: crate::paper_podcast::Request,
        slot: usize,
    },
    RawArchive {
        request: crate::raw_archive::Request,
        slot: usize,
    },
    Research {
        request: crate::research::ResearchRequest,
        slot: usize,
    },
    Knowledge {
        request: crate::knowledge::KnowledgeRequest,
        slot: usize,
    },
    ProjectBrainActiveList {
        slot: usize,
    },
    ProjectBrainRecoverySnapshot {
        cursor: Option<crate::project_brain::RecoveryCursor>,
        include_cancelled: bool,
        slot: usize,
    },
    ProjectBrainGet {
        project_key: String,
        slot: usize,
    },
    ProjectBrainCommand {
        project_key: String,
        action: crate::project_brain::CommandAction,
        payload_json: Vec<u8>,
        timestamp: u64,
        slot: usize,
    },
    ProjectBrainRebuild {
        project_key: String,
        timestamp: u64,
        slot: usize,
    },
    BrowserSiteObservationGet {
        origin: String,
        route_family: String,
        operation: String,
        now_ms: u64,
        slot: usize,
    },
    BrowserSiteObservationRecord {
        origin: String,
        route_family: String,
        operation: String,
        outcome: String,
        observed_at_ms: u64,
        observation_json: Option<Vec<u8>>,
        committed_at_ms: u64,
        slot: usize,
    },
    StreamAppend {
        key: StreamKey,
        expected_next_sequence: u64,
        events: Vec<StreamEvent>,
    },
    IndexedStreamAppend {
        task_id: String,
        application_sequence: u64,
        event_type: String,
        payload_json: Vec<u8>,
        created_at_ms: i64,
        require_attempts_live: Vec<String>,
        worker_claim: Option<crate::worker_job::PublicationClaim>,
        slot: usize,
    },
    IndexedStreamAppendBatch {
        items: Vec<IndexedStreamAppendItem>,
        slot: usize,
    },
    IndexedStreamList {
        task_id: String,
        after_sequence: Option<u64>,
        limit: usize,
        types: Vec<String>,
        type_prefixes: Vec<String>,
        payload_types: Option<Vec<String>>,
        inspector_projection: bool,
        slot: usize,
    },
    IndexedStreamInspectorSummary {
        root_task_ids: Vec<String>,
        slot: usize,
    },
    IndexedStreamPrune {
        created_before_ms: i64,
        limit: usize,
        retention_class: IndexedStreamRetentionClass,
        slot: usize,
    },
    IndexedStreamBounds {
        task_id: String,
        include_read_guard: bool,
        types: Option<Vec<String>>,
        slot: usize,
    },
    IndexedStreamLatest {
        task_id: String,
        metadata_only: bool,
        slot: usize,
    },
}

#[derive(Clone, Debug)]
pub enum TransactionIrResult {
    Literal(Vec<u8>),
    SlotOrLiteral {
        slot: usize,
        missing: Vec<u8>,
    },
    /// A JSON array of distinct initialized slots in this order (a missing
    /// value encodes as `null`), e.g. one ordinary result per batched step.
    SlotArray {
        slots: Vec<usize>,
    },
}

#[derive(Clone, Debug)]
pub struct TransactionIrCommandEffects {
    /// The exact hashed request payload explicitly names the authenticated owner.
    pub legacy_receipt_owner_bound: bool,
    pub command_id: String,
    pub request_digest: [u8; 32],
    /// Digest of the same canonical request with the session-injected
    /// `user_id` removed. Set only when the received payload explicitly
    /// carried the authenticated owner. Receipts written by the legacy v1
    /// authority for callers that omitted `user_id` (its receipt digest
    /// covered the payload exactly as sent) must replay identically after
    /// migration instead of conflicting on the injected field; ownership is
    /// already proven by the (tenant, owner, command_id) receipt key.
    pub alternate_request_digest: Option<[u8; 32]>,
    pub request_id: String,
    pub schema_version: u32,
    pub registry_version: u32,
    pub committed_at_ms: u64,
    pub outbox_payload: Vec<u8>,
    pub store_receipt: bool,
}

#[derive(Clone, Debug)]
pub struct TransactionIr {
    pub tenant_id: u64,
    pub owner_user_id: u64,
    pub operation: String,
    pub operation_kind: StorageOperationKind,
    pub steps: Vec<TransactionIrStep>,
    pub result: TransactionIrResult,
    pub command_effects: Option<TransactionIrCommandEffects>,
}
