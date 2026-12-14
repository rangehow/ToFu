use crate::json::{array, field, object, string, Object};

use super::contracts::*;

pub(super) fn render_migration_suffix(
    document: &Object,
    lines: &mut Vec<String>,
) -> Result<(), String> {
    let operations = array(
        field(document, "executableOperations", CONTRACT)?,
        "executableOperations",
    )?;
    for op in operations {
        let name = string(field(object(op, "op")?, "name", "op")?, "op.name")?;
        lines.push(format!("    {},", json_str(name)?));
    }
    lines.push("];".to_string());

    let trash = object(
        field(document, "conversationTrashMigration", CONTRACT)?,
        "conversationTrashMigration",
    )?;
    push_str(
        lines,
        "MIGRATION_TRASH_STAGE_NAMESPACE",
        trash,
        "stageNamespace",
    )?;
    push_int(
        lines,
        "MAX_MIGRATION_TRASH_TURNS",
        "usize",
        trash,
        "maximumTurnsPerCapsule",
    )?;
    push_int(
        lines,
        "MAX_MIGRATION_TRASH_STAGE_BYTES",
        "usize",
        trash,
        "maximumStageBytes",
    )?;

    let stores = object(
        field(document, "migrationStores", CONTRACT)?,
        "migrationStores",
    )?;
    push_str(
        lines,
        "BROWSER_OBSERVATION_OWNER_TOUCH_NAMESPACE",
        stores,
        "browserObservationOwnerTouchNamespace",
    )?;
    push_str(
        lines,
        "PLUGIN_ROW_DOCUMENT_NAMESPACE",
        stores,
        "pluginRowDocumentNamespace",
    )?;
    push_str(
        lines,
        "PLUGIN_ROW_UNIQUE_NAMESPACE",
        stores,
        "pluginRowUniqueNamespace",
    )?;
    for (name, key) in [
        (
            "MAX_PLUGIN_ROW_DOCUMENT_BYTES",
            "maximumPluginRowDocumentBytes",
        ),
        ("MAX_PLUGIN_ROW_FIELDS", "maximumPluginRowFields"),
        (
            "MAX_PLUGIN_UNIQUE_VALUES_PER_ROW",
            "maximumPluginUniqueValuesPerRow",
        ),
    ] {
        push_int(lines, name, "usize", stores, key)?;
    }

    let offline = object(
        field(document, "offlineMigration", CONTRACT)?,
        "offlineMigration",
    )?;
    let doc_import = object(
        field(offline, "documentImport", "offlineMigration")?,
        "documentImport",
    )?;
    push_int(
        lines,
        "MAX_MIGRATION_DOCUMENT_BYTES",
        "usize",
        doc_import,
        "maximumJSONBytes",
    )?;
    push_int(
        lines,
        "MAX_MIGRATION_TASK_RESULT_DOCUMENT_BYTES",
        "usize",
        doc_import,
        "taskResultMaximumJSONBytes",
    )?;
    let operator = object(
        field(offline, "operatorSession", "offlineMigration")?,
        "operatorSession",
    )?;
    push_str(lines, "MIGRATION_SESSION_FORMAT", operator, "format")?;
    push_int(
        lines,
        "MIGRATION_SESSION_MAX_FRAME_BYTES",
        "usize",
        operator,
        "maximumFrameBytes",
    )?;
    push_int(
        lines,
        "MIGRATION_SESSION_MAX_PAGE_ROWS",
        "usize",
        operator,
        "maximumCatalogPageRows",
    )?;
    push_int(
        lines,
        "MAX_FROZEN_TRANSCRIPT_SOURCE_BYTES",
        "usize",
        offline,
        "maximumFrozenTranscriptSourceBytes",
    )?;

    let turn_snapshots = object(field(document, "turnSnapshots", CONTRACT)?, "turnSnapshots")?;
    for (name, key) in [
        ("MAX_TURN_SNAPSHOT_SOURCE_BYTES", "maximumSourceBytes"),
        ("MAX_TURN_SNAPSHOT_BYTES", "maximumSnapshotBytes"),
        ("MAX_TURN_RESPONSE_BYTES", "maximumResponseBytes"),
    ] {
        push_int(lines, name, "usize", turn_snapshots, key)?;
    }
    let frozen = object(
        field(document, "frozenTranscripts", CONTRACT)?,
        "frozenTranscripts",
    )?;
    for (name, key) in [
        ("FROZEN_TRANSCRIPT_MANIFEST_NAMESPACE", "manifestNamespace"),
        ("FROZEN_TRANSCRIPT_PAGE_NAMESPACE", "pageNamespace"),
    ] {
        push_str(lines, name, frozen, key)?;
    }
    let archive = object(
        field(document, "transcriptArchives", CONTRACT)?,
        "transcriptArchives",
    )?;
    for (name, key) in [
        ("TRANSCRIPT_ARCHIVE_FORMAT", "format"),
        ("TRANSCRIPT_ARCHIVE_RETIRED_FORMAT", "retiredFormat"),
        ("TRANSCRIPT_ARCHIVE_MANIFEST_NAMESPACE", "manifestNamespace"),
        ("TRANSCRIPT_ARCHIVE_PAGE_NAMESPACE", "pageNamespace"),
    ] {
        push_str(lines, name, archive, key)?;
    }
    for (name, key) in [
        ("MAX_TRANSCRIPT_ARCHIVE_PAGES", "maximumPages"),
        ("MAX_TRANSCRIPT_ARCHIVE_MESSAGES", "maximumMessages"),
        ("TRANSCRIPT_ARCHIVE_TAIL_TARGET_BYTES", "tailTargetBytes"),
        (
            "MAX_TRANSCRIPT_ARCHIVE_DECODED_BYTES",
            "maximumDecodedBytes",
        ),
    ] {
        push_int(lines, name, "usize", archive, key)?;
    }
    for (name, key) in [
        ("MAX_FROZEN_TRANSCRIPT_PAGES", "maximumPages"),
        ("MAX_FROZEN_TRANSCRIPT_MESSAGES", "maximumMessages"),
        ("MAX_FROZEN_TRANSCRIPT_PAGE_BYTES", "maximumPageBytes"),
        ("MAX_FROZEN_TRANSCRIPT_DECODED_BYTES", "maximumDecodedBytes"),
    ] {
        push_int(lines, name, "usize", frozen, key)?;
    }
    push_int(
        lines,
        "MIGRATION_SESSION_MAX_SOURCE_CHUNK_BYTES",
        "usize",
        offline,
        "maximumSourceChunkBytes",
    )?;
    push_int(
        lines,
        "MIGRATION_SESSION_MAX_PAGE_BYTES",
        "usize",
        operator,
        "maximumCatalogPageBytes",
    )?;
    let legacy_receipts = object(
        field(offline, "legacyReceiptImport", "offlineMigration")?,
        "legacyReceiptImport",
    )?;
    push_int(
        lines,
        "LEGACY_RECEIPT_OWNER_ID",
        "u64",
        legacy_receipts,
        "reservedOwnerId",
    )?;
    push_int(
        lines,
        "MAX_LEGACY_RECEIPT_ROWS",
        "u64",
        legacy_receipts,
        "maximumRows",
    )?;
    push_int(
        lines,
        "MAX_LEGACY_RECEIPT_STORED_BYTES",
        "u64",
        legacy_receipts,
        "maximumStoredBytes",
    )?;

    let session_slices = [
        (
            "MIGRATION_SESSION_SEMANTIC_OPERATIONS",
            "semanticOperations",
        ),
        (
            "MIGRATION_SESSION_EXCLUDED_NAMESPACES",
            "excludedRecordNamespaces",
        ),
        ("MIGRATION_SESSION_BILLING_OPERATIONS", "billingOperations"),
        (
            "MIGRATION_SESSION_COMMAND_RECEIPT_OPERATIONS",
            "commandReceiptOperations",
        ),
        (
            "MIGRATION_SESSION_TENANT_USER_OPERATIONS",
            "tenantUserOperations",
        ),
        (
            "MIGRATION_SESSION_TASK_RESULT_OPERATIONS",
            "taskResultOperations",
        ),
        ("MIGRATION_SESSION_TURN_OPERATIONS", "turnOperations"),
        (
            "MIGRATION_SESSION_CONVERSATION_OPERATIONS",
            "conversationOperations",
        ),
        ("MIGRATION_SESSION_TRASH_OPERATIONS", "trashOperations"),
        ("MIGRATION_SESSION_ATTEMPT_OPERATIONS", "attemptOperations"),
        (
            "MIGRATION_SESSION_ATTEMPT_EVENT_OPERATIONS",
            "attemptEventOperations",
        ),
        (
            "MIGRATION_SESSION_ATTEMPT_EVENT_UPLOAD_OPERATIONS",
            "attemptEventUploadOperations",
        ),
        (
            "MIGRATION_SESSION_STORAGE_EVENT_OPERATIONS",
            "storageEventOperations",
        ),
        (
            "MIGRATION_SESSION_CONVERSATION_SYNC_EVENT_OPERATIONS",
            "conversationSyncEventOperations",
        ),
        (
            "MIGRATION_SESSION_CONVERSATION_SYNC_HEAD_OPERATIONS",
            "conversationSyncHeadOperations",
        ),
        (
            "MIGRATION_SESSION_CONTINUATION_OPERATIONS",
            "continuationOperations",
        ),
        (
            "MIGRATION_SESSION_PAPER_BUILD_BUDGET_OPERATIONS",
            "paperBuildBudgetOperations",
        ),
        (
            "MIGRATION_SESSION_PAPER_DOCUMENT_BUDGET_OPERATIONS",
            "paperDocumentBudgetOperations",
        ),
        (
            "MIGRATION_SESSION_DESKTOP_EGRESS_OPERATIONS",
            "desktopEgressOperations",
        ),
        (
            "MIGRATION_SESSION_DAILY_COST_OPERATIONS",
            "dailyCostOperations",
        ),
        (
            "MIGRATION_SESSION_PAPER_LIBRARY_OPERATIONS",
            "paperLibraryOperations",
        ),
        (
            "MIGRATION_SESSION_PAPER_REPORT_OPERATIONS",
            "paperReportOperations",
        ),
        (
            "MIGRATION_SESSION_PAPER_TRANSLATION_OPERATIONS",
            "paperTranslationOperations",
        ),
        (
            "MIGRATION_SESSION_PAPER_NOTE_OPERATIONS",
            "paperNoteOperations",
        ),
        (
            "MIGRATION_SESSION_PAPER_PODCAST_OPERATIONS",
            "paperPodcastOperations",
        ),
        (
            "MIGRATION_SESSION_KNOWLEDGE_OPERATIONS",
            "knowledgeOperations",
        ),
        (
            "MIGRATION_SESSION_CHAT_ARTIFACT_OPERATIONS",
            "chatArtifactOperations",
        ),
        (
            "MIGRATION_SESSION_TOOL_RESULT_OPERATIONS",
            "toolResultOperations",
        ),
        (
            "MIGRATION_SESSION_BROWSER_OBSERVATION_OPERATIONS",
            "browserObservationOperations",
        ),
        (
            "MIGRATION_SESSION_MODEL_ROUTING_AUTHORITY_OPERATIONS",
            "modelRoutingAuthorityOperations",
        ),
        (
            "MIGRATION_SESSION_MODEL_ROUTING_SECRET_OPERATIONS",
            "modelRoutingSecretOperations",
        ),
        (
            "MIGRATION_SESSION_PLUGIN_MANIFEST_OPERATIONS",
            "pluginManifestOperations",
        ),
        (
            "MIGRATION_SESSION_PLUGIN_ROWS_OPERATIONS",
            "pluginRowsOperations",
        ),
        (
            "MIGRATION_SESSION_PLUGIN_UNIQUE_OPERATIONS",
            "pluginUniqueOperations",
        ),
        (
            "MIGRATION_SESSION_PROJECT_BRAIN_OPERATIONS",
            "projectBrainOperations",
        ),
        (
            "MIGRATION_SESSION_LOG_AGGREGATE_OPERATIONS",
            "logAggregateOperations",
        ),
        (
            "MIGRATION_SESSION_BILLING_PAYMENT_OPERATIONS",
            "billingPaymentOperations",
        ),
        (
            "MIGRATION_SESSION_BILLING_REDEEM_OPERATIONS",
            "billingRedeemOperations",
        ),
        (
            "MIGRATION_SESSION_RATE_LIMIT_OPERATIONS",
            "rateLimitEventOperations",
        ),
        (
            "MIGRATION_SESSION_ORCHESTRATION_DEFINITION_OPERATIONS",
            "orchestrationDefinitionOperations",
        ),
        (
            "MIGRATION_SESSION_ORCHESTRATION_RUN_OPERATIONS",
            "orchestrationRunOperations",
        ),
        (
            "MIGRATION_SESSION_ORCHESTRATION_EVENT_OPERATIONS",
            "orchestrationEventOperations",
        ),
        (
            "MIGRATION_SESSION_SWARM_SESSION_OPERATIONS",
            "swarmSessionOperations",
        ),
        (
            "MIGRATION_SESSION_SWARM_AGENT_OPERATIONS",
            "swarmAgentOperations",
        ),
        (
            "MIGRATION_SESSION_SWARM_RUN_LIFECYCLE_OPERATIONS",
            "swarmRunLifecycleOperations",
        ),
        (
            "MIGRATION_SESSION_INTEGRATION_WORKSPACE_OPERATIONS",
            "integrationWorkspaceOperations",
        ),
        (
            "MIGRATION_SESSION_INTEGRATION_EVENT_OPERATIONS",
            "integrationEventOperations",
        ),
        (
            "MIGRATION_SESSION_INTEGRATION_META_OPERATIONS",
            "integrationMetaOperations",
        ),
        (
            "MIGRATION_SESSION_QUEUE_ITEM_OPERATIONS",
            "queueItemOperations",
        ),
        (
            "MIGRATION_SESSION_QUEUE_AUTOPILOT_MARKER_OPERATIONS",
            "queueAutopilotMarkerOperations",
        ),
        ("MIGRATION_SESSION_TIMER_OPERATIONS", "timerOperations"),
        (
            "MIGRATION_SESSION_TIMER_POLL_OPERATIONS",
            "timerPollOperations",
        ),
        (
            "MIGRATION_SESSION_SCHEDULER_TASK_OPERATIONS",
            "schedulerTaskOperations",
        ),
        (
            "MIGRATION_SESSION_SCHEDULER_POLL_OPERATIONS",
            "schedulerPollOperations",
        ),
        (
            "MIGRATION_SESSION_WORKER_JOB_OPERATIONS",
            "workerJobOperations",
        ),
        (
            "MIGRATION_SESSION_FROZEN_TRANSCRIPT_OPERATIONS",
            "frozenTranscriptOperations",
        ),
        (
            "MIGRATION_SESSION_FROZEN_TRANSCRIPT_UPLOAD_OPERATIONS",
            "frozenTranscriptUploadOperations",
        ),
        (
            "MIGRATION_SESSION_RAW_ARCHIVE_OPERATIONS",
            "rawArchiveOperations",
        ),
        (
            "MIGRATION_SESSION_COMPACTION_ARCHIVE_OPERATIONS",
            "compactionArchiveOperations",
        ),
        (
            "MIGRATION_SESSION_EXCLUDED_PREFIXES",
            "excludedRecordPrefixes",
        ),
    ];
    for (name, key) in session_slices {
        push_str_slice(
            lines,
            name,
            array(field(operator, key, "operatorSession")?, key)?,
        )?;
    }
    Ok(())
}
