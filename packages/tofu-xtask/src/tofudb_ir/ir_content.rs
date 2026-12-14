use std::collections::HashMap;

use crate::json::Object;

use super::contracts::*;

pub(super) fn render_content(
    tables: &HashMap<&str, &Object>,
    lines: &mut Vec<String>,
) -> Result<(), String> {
    let providers = table_ref(tables, "byo_providers")?;
    let artifacts = table_ref(tables, "chat_artifacts")?;
    let tool_result_artifacts = table_ref(tables, "tool_result_artifacts")?;
    let log_aggregates = table_ref(tables, "log_aggregates")?;
    let paper_library = table_ref(tables, "paper_library")?;
    let paper_notes = table_ref(tables, "paper_notes")?;
    let plugin_manifests = table_ref(tables, "plugin_manifests")?;
    let knowledge_documents = table_ref(tables, "knowledge_documents")?;
    let paper_reports = table_ref(tables, "paper_reports")?;
    let paper_translations = table_ref(tables, "paper_translations")?;
    let paper_podcasts = table_ref(tables, "paper_podcasts")?;
    let raw_archives = table_ref(tables, "raw_archives")?;
    let research_artifacts = table_ref(tables, "research_artifacts")?;
    let research_workspaces = table_ref(tables, "research_workspaces")?;
    let model_routing = table_ref(tables, "model_routing")?;

    for (name, key) in [
        ("ARTIFACT_DOCUMENT_NAMESPACE", "physicalNamespace"),
        (
            "ARTIFACT_CONVERSATION_INDEX_NAMESPACE",
            "conversationIndexNamespace",
        ),
        ("ARTIFACT_LIBRARY_INDEX_NAMESPACE", "libraryIndexNamespace"),
        ("ARTIFACT_DEDUPE_NAMESPACE", "dedupeNamespace"),
        ("ARTIFACT_PATH_HEAD_NAMESPACE", "pathHeadNamespace"),
        ("ARTIFACT_PARENT_INDEX_NAMESPACE", "parentIndexNamespace"),
    ] {
        push_str(lines, name, artifacts, key)?;
    }
    for (name, key) in [
        ("TOOL_RESULT_ARTIFACT_NAMESPACE", "physicalNamespace"),
        ("TOOL_RESULT_EXPIRY_INDEX_NAMESPACE", "expiryIndexNamespace"),
        ("TOOL_RESULT_CURSOR_KEY_NAMESPACE", "cursorKeyNamespace"),
    ] {
        push_str(lines, name, tool_result_artifacts, key)?;
    }
    for (name, ty, key) in [
        (
            "MAX_TOOL_RESULT_ARTIFACT_BYTES",
            "usize",
            "maximumContentBytes",
        ),
        ("MAX_TOOL_RESULT_RANGE_BYTES", "usize", "maximumRangeBytes"),
        (
            "MAX_TOOL_RESULT_TTL_MILLISECONDS",
            "u64",
            "maximumTtlMilliseconds",
        ),
        ("MAX_TOOL_RESULT_PRUNE_ROWS", "usize", "maximumPruneRows"),
    ] {
        push_int(lines, name, ty, tool_result_artifacts, key)?;
    }
    for (name, key) in [
        ("LOG_AGGREGATE_DOCUMENT_NAMESPACE", "physicalNamespace"),
        ("LOG_AGGREGATE_SWEEP_INDEX_NAMESPACE", "sweepIndexNamespace"),
        ("LOG_AGGREGATE_SEQUENCE_NAMESPACE", "sequenceNamespace"),
    ] {
        push_str(lines, name, log_aggregates, key)?;
    }
    for (name, ty, key) in [
        (
            "MAX_LOG_AGGREGATE_DOCUMENT_BYTES",
            "usize",
            "maximumDocumentBytes",
        ),
        (
            "MAX_LOG_AGGREGATE_FINGERPRINT_CHARACTERS",
            "usize",
            "maximumFingerprintCharacters",
        ),
        (
            "MAX_LOG_AGGREGATE_LEVEL_CHARACTERS",
            "usize",
            "maximumLevelCharacters",
        ),
        (
            "MAX_LOG_AGGREGATE_LOGGER_CHARACTERS",
            "usize",
            "maximumLoggerCharacters",
        ),
        (
            "MAX_LOG_AGGREGATE_TEMPLATE_CHARACTERS",
            "usize",
            "maximumTemplateCharacters",
        ),
        (
            "MAX_LOG_AGGREGATE_SAMPLE_CHARACTERS",
            "usize",
            "maximumSampleCharacters",
        ),
        (
            "MAX_LOG_AGGREGATE_FLUSH_BATCH",
            "usize",
            "maximumFlushBatch",
        ),
        ("MAX_LOG_AGGREGATE_QUERY_ROWS", "usize", "maximumQueryRows"),
        ("MAX_LOG_AGGREGATE_SCAN_ROWS", "usize", "maximumScanRows"),
        (
            "MAX_LOG_AGGREGATE_SWEEP_BATCH",
            "usize",
            "maximumSweepBatch",
        ),
        ("MAX_LOG_AGGREGATE_ROW_COUNT", "u64", "maximumRowCount"),
    ] {
        push_int(lines, name, ty, log_aggregates, key)?;
    }
    for (name, key) in [
        ("PAPER_LIBRARY_CORE_NAMESPACE", "coreNamespace"),
        ("PAPER_LIBRARY_STATE_NAMESPACE", "stateNamespace"),
        (
            "PAPER_LIBRARY_UPDATED_INDEX_NAMESPACE",
            "updatedIndexNamespace",
        ),
        ("PAPER_LIBRARY_HASH_INDEX_NAMESPACE", "hashIndexNamespace"),
        ("PAPER_LIBRARY_ARXIV_INDEX_NAMESPACE", "arxivIndexNamespace"),
        (
            "PAPER_LIBRARY_REPORT_PRESENCE_NAMESPACE",
            "reportPresenceNamespace",
        ),
        ("PAPER_LIBRARY_COUNT_NAMESPACE", "countNamespace"),
    ] {
        push_str(lines, name, paper_library, key)?;
    }
    for (name, key) in [
        ("MAX_PAPER_LIBRARY_ROWS_PER_OWNER", "maximumRowsPerOwner"),
        (
            "MAX_PAPER_LIBRARY_CORE_DOCUMENT_BYTES",
            "maximumCoreDocumentBytes",
        ),
        (
            "MAX_PAPER_LIBRARY_STATE_DOCUMENT_BYTES",
            "maximumStateDocumentBytes",
        ),
        ("MAX_PAPER_LIBRARY_RESPONSE_BYTES", "maximumResponseBytes"),
        ("MAX_PAPER_LIBRARY_FANIN_PAPERS", "maximumFaninPapers"),
        (
            "MAX_PAPER_LIBRARY_FANIN_TEXT_CHARACTERS",
            "maximumFaninTextCharacters",
        ),
        (
            "MAX_PAPER_LIBRARY_QA_TEXT_CHARACTERS",
            "maximumQaTextCharacters",
        ),
    ] {
        push_int(lines, name, "usize", paper_library, key)?;
    }
    for (name, key) in [
        ("PAPER_NOTE_DOCUMENT_NAMESPACE", "physicalNamespace"),
        ("PAPER_NOTE_LIST_INDEX_NAMESPACE", "listIndexNamespace"),
        ("PAPER_NOTE_COUNT_NAMESPACE", "countNamespace"),
    ] {
        push_str(lines, name, paper_notes, key)?;
    }
    for (name, key) in [
        ("MAX_PAPER_NOTES_PER_OWNER", "maximumRowsPerOwner"),
        ("MAX_PAPER_NOTE_DOCUMENT_BYTES", "maximumDocumentBytes"),
        ("MAX_PAPER_NOTE_RESPONSE_BYTES", "maximumResponseBytes"),
    ] {
        push_int(lines, name, "usize", paper_notes, key)?;
    }
    push_str(
        lines,
        "PLUGIN_MANIFEST_DOCUMENT_NAMESPACE",
        plugin_manifests,
        "physicalNamespace",
    )?;
    push_int(
        lines,
        "MAX_PLUGIN_NAMESPACE_CHARACTERS",
        "usize",
        plugin_manifests,
        "maximumNamespaceCharacters",
    )?;
    push_int(
        lines,
        "MAX_PLUGIN_MANIFEST_BYTES",
        "usize",
        plugin_manifests,
        "maximumManifestBytes",
    )?;
    for (name, key) in [
        ("KNOWLEDGE_DOCUMENT_NAMESPACE", "documentNamespace"),
        ("KNOWLEDGE_CHUNK_DOCUMENT_NAMESPACE", "chunkNamespace"),
        ("KNOWLEDGE_ASSET_DOCUMENT_NAMESPACE", "assetNamespace"),
        (
            "KNOWLEDGE_ASSET_ORDINAL_INDEX_NAMESPACE",
            "assetOrdinalIndexNamespace",
        ),
        (
            "KNOWLEDGE_ASSET_CHUNK_REVERSE_NAMESPACE",
            "assetChunkReverseNamespace",
        ),
        ("KNOWLEDGE_TERM_NAMESPACE", "termNamespace"),
        ("KNOWLEDGE_DIGEST_INDEX_NAMESPACE", "digestIndexNamespace"),
        ("KNOWLEDGE_SETTINGS_NAMESPACE", "settingsNamespace"),
        (
            "KNOWLEDGE_CHUNK_ASSET_LINK_NAMESPACE",
            "chunkAssetLinkNamespace",
        ),
        (
            "KNOWLEDGE_ENRICHMENT_QUEUE_NAMESPACE",
            "enrichmentQueueNamespace",
        ),
        (
            "KNOWLEDGE_ENRICHMENT_OWNER_INDEX_NAMESPACE",
            "enrichmentOwnerIndexNamespace",
        ),
    ] {
        push_str(lines, name, knowledge_documents, key)?;
    }
    for (name, key) in [
        (
            "MAX_KNOWLEDGE_DOCUMENT_ID_CHARACTERS",
            "maximumDocumentIdCharacters",
        ),
        (
            "MAX_KNOWLEDGE_ASSET_ID_CHARACTERS",
            "maximumAssetIdCharacters",
        ),
        ("MAX_KNOWLEDGE_NAME_CHARACTERS", "maximumNameCharacters"),
        (
            "MAX_KNOWLEDGE_STORED_NAME_CHARACTERS",
            "maximumStoredNameCharacters",
        ),
        (
            "MAX_KNOWLEDGE_DOCUMENT_KIND_CHARACTERS",
            "maximumDocumentKindCharacters",
        ),
        (
            "MAX_KNOWLEDGE_ASSET_KIND_CHARACTERS",
            "maximumAssetKindCharacters",
        ),
        (
            "MAX_KNOWLEDGE_MIME_TYPE_CHARACTERS",
            "maximumMimeTypeCharacters",
        ),
        ("MAX_KNOWLEDGE_METHOD_CHARACTERS", "maximumMethodCharacters"),
        (
            "MAX_KNOWLEDGE_RELATION_CHARACTERS",
            "maximumRelationCharacters",
        ),
        ("MAX_KNOWLEDGE_STATUS_CHARACTERS", "maximumStatusCharacters"),
        ("MAX_KNOWLEDGE_SCOPE_CHARACTERS", "maximumScopeCharacters"),
        (
            "MAX_KNOWLEDGE_SECTION_CHARACTERS",
            "maximumSectionCharacters",
        ),
        (
            "MAX_KNOWLEDGE_LOCATION_CHARACTERS",
            "maximumLocationCharacters",
        ),
        (
            "MAX_KNOWLEDGE_CHUNK_CONTENT_CHARACTERS",
            "maximumChunkContentCharacters",
        ),
        (
            "MAX_KNOWLEDGE_SEARCH_TEXT_CHARACTERS",
            "maximumSearchTextCharacters",
        ),
        (
            "MAX_KNOWLEDGE_ASSET_TEXT_CHARACTERS",
            "maximumAssetTextCharacters",
        ),
        (
            "MAX_KNOWLEDGE_CAPTION_CHARACTERS",
            "maximumCaptionCharacters",
        ),
        (
            "MAX_KNOWLEDGE_ENRICHMENT_MODEL_CHARACTERS",
            "maximumEnrichmentModelCharacters",
        ),
        (
            "MAX_KNOWLEDGE_ENRICHMENT_ERROR_CHARACTERS",
            "maximumEnrichmentErrorCharacters",
        ),
        (
            "MAX_KNOWLEDGE_MEDIA_METADATA_CHARACTERS",
            "maximumMediaMetadataCharacters",
        ),
        (
            "MAX_KNOWLEDGE_ASSET_METADATA_CHARACTERS",
            "maximumAssetMetadataCharacters",
        ),
        (
            "MAX_KNOWLEDGE_JSON_ARRAY_CHARACTERS",
            "maximumJsonArrayCharacters",
        ),
        ("MAX_KNOWLEDGE_TERM_CHARACTERS", "maximumTermCharacters"),
        ("MAX_KNOWLEDGE_SEARCH_TOKENS", "maximumSearchTokens"),
        ("MAX_KNOWLEDGE_PAGE_ROWS", "maximumPageRows"),
        ("MAX_KNOWLEDGE_CATALOG_PAGE_SIZE", "maximumCatalogPageSize"),
        (
            "MAX_KNOWLEDGE_CATALOG_QUERY_CHARACTERS",
            "maximumCatalogQueryCharacters",
        ),
        (
            "MAX_KNOWLEDGE_CHUNKS_PER_DOCUMENT",
            "maximumChunksPerDocument",
        ),
        (
            "MAX_KNOWLEDGE_ASSETS_PER_DOCUMENT",
            "maximumAssetsPerDocument",
        ),
        ("MAX_KNOWLEDGE_OWNER_ASSET_ROWS", "maximumOwnerAssetRows"),
        (
            "MAX_KNOWLEDGE_ENRICHMENT_OWNER_ROWS",
            "maximumEnrichmentOwnerRows",
        ),
        ("MAX_KNOWLEDGE_DOCUMENT_BYTES", "maximumDocumentBytes"),
        (
            "MAX_KNOWLEDGE_CHUNK_DOCUMENT_BYTES",
            "maximumChunkDocumentBytes",
        ),
        (
            "MAX_KNOWLEDGE_ASSET_DOCUMENT_BYTES",
            "maximumAssetDocumentBytes",
        ),
        (
            "MAX_KNOWLEDGE_SEARCH_POSTINGS_SCAN",
            "maximumSearchPostingsScan",
        ),
        (
            "MAX_KNOWLEDGE_CATALOG_SCAN_DOCUMENTS",
            "maximumCatalogScanDocuments",
        ),
        ("MAX_KNOWLEDGE_CLAIM_SCAN_ROWS", "maximumClaimScanRows"),
    ] {
        push_int(lines, name, "usize", knowledge_documents, key)?;
    }
    for (name, key) in [
        ("PAPER_REPORT_CORE_NAMESPACE", "coreNamespace"),
        ("PAPER_REPORT_META_NAMESPACE", "metaNamespace"),
        (
            "PAPER_REPORT_LATEST_INDEX_NAMESPACE",
            "latestIndexNamespace",
        ),
        ("PAPER_REPORT_PRESENCE_NAMESPACE", "presenceNamespace"),
        ("PAPER_REPORT_COUNT_NAMESPACE", "countNamespace"),
    ] {
        push_str(lines, name, paper_reports, key)?;
    }
    for (name, key) in [
        ("MAX_PAPER_REPORT_ROWS_PER_OWNER", "maximumRowsPerOwner"),
        ("MAX_PAPER_REPORT_DOCUMENT_BYTES", "maximumDocumentBytes"),
        ("MAX_PAPER_REPORT_META_BYTES", "maximumMetaBytes"),
        ("MAX_PAPER_REPORT_RESPONSE_BYTES", "maximumResponseBytes"),
        ("MAX_PAPER_REPORT_REOPEN_SIBLINGS", "maximumReopenSiblings"),
        ("MAX_PAPER_REPORT_EXCERPT_HASHES", "maximumExcerptHashes"),
        (
            "MAX_PAPER_REPORT_EXCERPT_TEXT_CHARACTERS",
            "maximumExcerptTextCharacters",
        ),
    ] {
        push_int(lines, name, "usize", paper_reports, key)?;
    }
    push_str(
        lines,
        "PAPER_TRANSLATION_DOCUMENT_NAMESPACE",
        paper_translations,
        "documentNamespace",
    )?;
    push_str(
        lines,
        "PAPER_TRANSLATION_COUNT_NAMESPACE",
        paper_translations,
        "countNamespace",
    )?;
    for (name, key) in [
        (
            "MAX_PAPER_TRANSLATION_ROWS_PER_OWNER",
            "maximumRowsPerOwner",
        ),
        (
            "MAX_PAPER_TRANSLATION_DOCUMENT_BYTES",
            "maximumDocumentBytes",
        ),
        (
            "MAX_PAPER_TRANSLATION_RESPONSE_BYTES",
            "maximumResponseBytes",
        ),
    ] {
        push_int(lines, name, "usize", paper_translations, key)?;
    }
    for (name, key) in [
        ("PAPER_PODCAST_CORE_NAMESPACE", "coreNamespace"),
        ("PAPER_PODCAST_STATE_NAMESPACE", "stateNamespace"),
        ("PAPER_PODCAST_COUNT_NAMESPACE", "countNamespace"),
        (
            "PAPER_PODCAST_ACTIVE_INDEX_NAMESPACE",
            "activeIndexNamespace",
        ),
        (
            "PAPER_PODCAST_ACTIVE_COUNT_NAMESPACE",
            "activeCountNamespace",
        ),
    ] {
        push_str(lines, name, paper_podcasts, key)?;
    }
    for (name, key) in [
        ("MAX_PAPER_PODCAST_ROWS_PER_OWNER", "maximumRowsPerOwner"),
        (
            "MAX_PAPER_PODCAST_ACTIVE_PER_TENANT",
            "maximumActivePerTenant",
        ),
        ("MAX_PAPER_PODCAST_SCRIPT_BYTES", "maximumScriptBytes"),
        ("MAX_PAPER_PODCAST_META_BYTES", "maximumMetaBytes"),
        (
            "MAX_PAPER_PODCAST_CORE_DOCUMENT_BYTES",
            "maximumCoreDocumentBytes",
        ),
        (
            "MAX_PAPER_PODCAST_STATE_DOCUMENT_BYTES",
            "maximumStateDocumentBytes",
        ),
        ("MAX_PAPER_PODCAST_RESPONSE_BYTES", "maximumResponseBytes"),
    ] {
        push_int(lines, name, "usize", paper_podcasts, key)?;
    }
    for (name, key) in [
        ("RAW_ARCHIVE_DOCUMENT_NAMESPACE", "physicalNamespace"),
        ("RAW_ARCHIVE_ID_CLAIM_NAMESPACE", "idClaimNamespace"),
        ("RAW_ARCHIVE_TENANT_USAGE_NAMESPACE", "tenantUsageNamespace"),
        (
            "RAW_ARCHIVE_ATTEMPT_USAGE_NAMESPACE",
            "attemptUsageNamespace",
        ),
        ("RAW_ARCHIVE_OWNER_COUNT_NAMESPACE", "ownerCountNamespace"),
        ("RAW_ARCHIVE_TASK_INDEX_NAMESPACE", "taskIndexNamespace"),
        (
            "RAW_ARCHIVE_TASK_ROUND_INDEX_NAMESPACE",
            "taskRoundIndexNamespace",
        ),
        (
            "RAW_ARCHIVE_ATTEMPT_INDEX_NAMESPACE",
            "attemptIndexNamespace",
        ),
        (
            "RAW_ARCHIVE_CONVERSATION_INDEX_NAMESPACE",
            "conversationIndexNamespace",
        ),
        (
            "RAW_ARCHIVE_CONVERSATION_STATS_NAMESPACE",
            "conversationStatsNamespace",
        ),
        (
            "RAW_ARCHIVE_OWNER_AGE_INDEX_NAMESPACE",
            "ownerAgeIndexNamespace",
        ),
        (
            "RAW_ARCHIVE_OWNER_BODY_AGE_INDEX_NAMESPACE",
            "ownerBodyAgeIndexNamespace",
        ),
        (
            "RAW_ARCHIVE_OWNER_AGE_BACKFILL_NAMESPACE",
            "ownerAgeBackfillNamespace",
        ),
    ] {
        push_str(lines, name, raw_archives, key)?;
    }
    for (name, ty, key) in [
        (
            "MAX_RAW_ARCHIVE_STORED_BYTES",
            "usize",
            "maximumStoredBytes",
        ),
        (
            "MAX_RAW_ARCHIVE_DOCUMENT_BYTES",
            "usize",
            "maximumDocumentBytes",
        ),
        (
            "MAX_RAW_ARCHIVE_DECODED_PART_BYTES",
            "usize",
            "maximumDecodedPartBytes",
        ),
        (
            "MAX_RAW_ARCHIVE_TENANT_BUDGET_BYTES",
            "u64",
            "maximumTenantBudgetBytes",
        ),
        (
            "MAX_RAW_ARCHIVE_READ_CHUNK_BYTES",
            "usize",
            "maximumReadChunkBytes",
        ),
        (
            "MAX_RAW_ARCHIVES_PER_OWNER",
            "u64",
            "maximumArchivesPerOwner",
        ),
        (
            "MAX_RAW_ARCHIVES_PER_CONVERSATION",
            "usize",
            "maximumArchivesPerConversation",
        ),
        (
            "MAX_RAW_ARCHIVE_SUMMARY_BYTES",
            "usize",
            "maximumSummaryBytes",
        ),
        (
            "MAX_RAW_ARCHIVE_SUMMARY_KEYS",
            "usize",
            "maximumSummaryKeys",
        ),
        ("MAX_RAW_ARCHIVE_LIST_ROWS", "usize", "maximumListRows"),
        (
            "MAX_RAW_ARCHIVES_RECLAIMED_PER_PUT",
            "usize",
            "maximumReclaimedArchivesPerPut",
        ),
        (
            "MAX_RAW_ARCHIVE_AGE_BACKFILL_ROWS_PER_PUT",
            "usize",
            "maximumAgeBackfillRowsPerPut",
        ),
        (
            "RAW_ARCHIVE_FREE_SPACE_WIRE_MAX_BYTES",
            "u64",
            "freeSpaceWireMaximumBytes",
        ),
    ] {
        push_int(lines, name, ty, raw_archives, key)?;
    }
    for (name, key) in [
        ("RESEARCH_ARTIFACT_DOCUMENT_NAMESPACE", "physicalNamespace"),
        ("RESEARCH_ARTIFACT_STATE_NAMESPACE", "stateNamespace"),
        (
            "RESEARCH_ARTIFACT_CREATED_INDEX_NAMESPACE",
            "createdIndexNamespace",
        ),
        ("RESEARCH_ARTIFACT_COUNT_NAMESPACE", "countNamespace"),
    ] {
        push_str(lines, name, research_artifacts, key)?;
    }
    for (name, key) in [
        ("MAX_RESEARCH_ARTIFACTS_PER_OWNER", "maximumRowsPerOwner"),
        ("MAX_RESEARCH_DIRECTION_ROWS", "maximumDirectionRows"),
        (
            "MAX_RESEARCH_DIRECTION_SCAN_ROWS",
            "maximumDirectionScanRows",
        ),
        (
            "MAX_RESEARCH_ARTIFACT_DOCUMENT_BYTES",
            "maximumDocumentBytes",
        ),
        ("MAX_RESEARCH_RESPONSE_BYTES", "maximumResponseBytes"),
    ] {
        push_int(lines, name, "usize", research_artifacts, key)?;
    }
    push_str(
        lines,
        "RESEARCH_WORKSPACE_DOCUMENT_NAMESPACE",
        research_workspaces,
        "physicalNamespace",
    )?;
    push_int(
        lines,
        "MAX_PROVIDER_TENANT_LABEL_CHARACTERS",
        "usize",
        providers,
        "maximumTenantLabelCharacters",
    )?;
    for (name, key) in [
        ("MODEL_ROUTING_AUTHORITY_NAMESPACE", "authorityNamespace"),
        (
            "MODEL_ROUTING_AUTHORITY_METADATA_NAMESPACE",
            "authorityMetadataNamespace",
        ),
        ("MODEL_ROUTING_BACKUP_NAMESPACE", "backupNamespace"),
        (
            "MODEL_ROUTING_MIGRATION_RECEIPT_NAMESPACE",
            "migrationReceiptNamespace",
        ),
        ("MODEL_ROUTING_SECRET_NAMESPACE", "secretNamespace"),
        (
            "MODEL_ROUTING_SECRET_COUNT_NAMESPACE",
            "secretCountNamespace",
        ),
        (
            "MODEL_ROUTING_SECRET_REFERENCE_INDEX_NAMESPACE",
            "secretReferenceIndexNamespace",
        ),
        (
            "MODEL_ROUTING_SECRET_UPDATED_INDEX_NAMESPACE",
            "secretUpdatedIndexNamespace",
        ),
    ] {
        push_str(lines, name, model_routing, key)?;
    }
    for (name, key) in [
        (
            "MAX_MODEL_ROUTING_MIGRATION_CIPHERTEXT_BYTES",
            "maximumMigrationCiphertextBytes",
        ),
        (
            "MAX_MODEL_ROUTING_SECRET_REFERENCE_CHARACTERS",
            "maximumSecretReferenceCharacters",
        ),
        (
            "MAX_MODEL_ROUTING_CIPHERTEXT_CHARACTERS",
            "maximumCiphertextCharacters",
        ),
        (
            "MAX_MODEL_ROUTING_KEY_HINT_CHARACTERS",
            "maximumKeyHintCharacters",
        ),
        (
            "MAX_MODEL_ROUTING_PRUNED_PER_COMMAND",
            "maximumPrunedPerCommand",
        ),
    ] {
        push_int(lines, name, "usize", model_routing, key)?;
    }
    push_f64_int(
        lines,
        "MAX_MODEL_ROUTING_TIMESTAMP_SECONDS",
        model_routing,
        "maximumTimestampSeconds",
    )?;
    Ok(())
}
