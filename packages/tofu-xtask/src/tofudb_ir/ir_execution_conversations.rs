use std::collections::HashMap;

use serde_json::Value;

use crate::json::{array, field, object, Object};

use super::contracts::*;

pub(super) fn render_execution_conversations(
    _loaded: &LoadedContracts,
    tables: &HashMap<&str, &Object>,
    lines: &mut Vec<String>,
) -> Result<(), String> {
    let desktop = table_ref(tables, "desktop_egress_preferences")?;
    let conversations = table_ref(tables, "conversations")?;
    let turns = table_ref(tables, "conversation_turns")?;
    let agent_field = array(
        field(desktop, "fields", "desktop_egress_preferences")?,
        "fields",
    )?
    .iter()
    .filter_map(Value::as_object)
    .find(|f| f.get("name").and_then(Value::as_str) == Some("agent_id"))
    .ok_or_else(|| "desktop_egress_preferences.fields missing agent_id".to_string())?;

    for (name, key) in [
        ("CONVERSATION_DOCUMENT_NAMESPACE", "physicalNamespace"),
        (
            "CONVERSATION_ID_CLAIM_NAMESPACE",
            "tenantGlobalClaimNamespace",
        ),
        ("CONVERSATION_COUNT_NAMESPACE", "ownerCountNamespace"),
        (
            "CONVERSATION_SEARCH_DIRTY_NAMESPACE",
            "searchDirtyNamespace",
        ),
        (
            "CONVERSATION_UPDATED_INDEX_NAMESPACE",
            "updatedIndexNamespace",
        ),
        (
            "CONVERSATION_ACTIVITY_CANDIDATE_INDEX_NAMESPACE",
            "activityCandidateIndexNamespace",
        ),
        (
            "CONVERSATION_ACTIVITY_CANDIDATE_STATE_NAMESPACE",
            "activityCandidateStateNamespace",
        ),
        (
            "CONVERSATION_FOLDER_INDEX_NAMESPACE",
            "folderIndexNamespace",
        ),
        (
            "CONVERSATION_FOLDER_INDEX_STATE_NAMESPACE",
            "folderIndexStateNamespace",
        ),
    ] {
        push_str(lines, name, conversations, key)?;
    }
    push_int(
        lines,
        "MAX_ACTIVITY_CANDIDATE_BACKFILL_ROWS_PER_TRANSACTION",
        "usize",
        conversations,
        "maximumActivityCandidateBackfillRowsPerTransaction",
    )?;
    push_int(
        lines,
        "MAX_ACTIVITY_CANDIDATE_BACKFILL_SOURCE_BYTES_PER_TRANSACTION",
        "usize",
        conversations,
        "maximumActivityCandidateBackfillSourceBytesPerTransaction",
    )?;
    push_int(
        lines,
        "MAX_FOLDER_INDEX_BACKFILL_ROWS_PER_TRANSACTION",
        "usize",
        conversations,
        "maximumFolderIndexBackfillRowsPerTransaction",
    )?;
    for (name, key) in [
        (
            "CONVERSATION_EXECUTION_EPOCH_NAMESPACE",
            "executionEpochNamespace",
        ),
        (
            "CONVERSATION_TRASH_METADATA_NAMESPACE",
            "trashMetadataNamespace",
        ),
        (
            "CONVERSATION_TRASH_AGE_INDEX_NAMESPACE",
            "trashAgeIndexNamespace",
        ),
        (
            "CONVERSATION_TRASH_SETTINGS_OVERLAY_NAMESPACE",
            "trashSettingsOverlayNamespace",
        ),
        (
            "CONVERSATION_RECENCY_DIRECTORY_NAMESPACE",
            "recencyDirectoryNamespace",
        ),
        (
            "CONVERSATION_RECENCY_DIRECTORY_STATE_NAMESPACE",
            "recencyDirectoryStateNamespace",
        ),
    ] {
        push_str(lines, name, conversations, key)?;
    }
    push_int(
        lines,
        "MAX_RECENCY_DIRECTORY_ENTRIES",
        "usize",
        conversations,
        "maximumRecencyDirectoryEntries",
    )?;
    push_int(
        lines,
        "MAX_RECENCY_DIRECTORY_BACKFILL_ROWS_PER_TRANSACTION",
        "usize",
        conversations,
        "maximumRecencyDirectoryBackfillRowsPerTransaction",
    )?;

    push_str(lines, "TURN_DOCUMENT_NAMESPACE", turns, "physicalNamespace")?;
    push_str(
        lines,
        "TURN_LANE_INDEX_NAMESPACE",
        turns,
        "laneIndexNamespace",
    )?;
    push_str(
        lines,
        "TURN_ACTIVITY_INDEX_NAMESPACE",
        turns,
        "activityIndexNamespace",
    )?;
    push_int(
        lines,
        "MAX_ACTIVITY_TURN_ROWS_PER_QUERY",
        "usize",
        turns,
        "maximumActivityTurnRowsPerQuery",
    )?;
    push_int(
        lines,
        "MAX_TURN_PRESENTATION_ID_CHARACTERS",
        "usize",
        turns,
        "maximumPresentationIdCharacters",
    )?;
    for (name, key) in [
        ("TURN_LANE_HEAD_NAMESPACE", "laneHeadNamespace"),
        (
            "TURN_LANE_LIVE_ATTEMPT_NAMESPACE",
            "laneLiveAttemptNamespace",
        ),
        ("TURN_LANE_COUNT_NAMESPACE", "laneCountNamespace"),
        ("TURN_SEARCH_DIRTY_NAMESPACE", "searchDirtyNamespace"),
        ("CONVERSATION_SYNC_HEAD_NAMESPACE", "syncHeadNamespace"),
        ("CONVERSATION_SYNC_EVENT_NAMESPACE", "syncEventNamespace"),
        (
            "CONVERSATION_SYNC_AGE_INDEX_NAMESPACE",
            "syncAgeIndexNamespace",
        ),
        (
            "ATTEMPT_EVENT_SYNC_REFERENCE_NAMESPACE",
            "attemptEventSyncReferenceNamespace",
        ),
    ] {
        push_str(lines, name, turns, key)?;
    }
    push_int(
        lines,
        "MAX_SYNC_PRUNE_ROWS_PER_TRANSACTION",
        "usize",
        turns,
        "maximumSyncPruneRowsPerTransaction",
    )?;
    push_str(
        lines,
        "GENERATION_ATTEMPT_NAMESPACE",
        turns,
        "attemptNamespace",
    )?;
    push_str(
        lines,
        "ATTEMPT_DISPATCHABLE_INDEX_NAMESPACE",
        turns,
        "attemptDispatchableIndexNamespace",
    )?;
    push_int(
        lines,
        "MAX_DISPATCHABLE_ATTEMPTS_PER_QUERY",
        "usize",
        turns,
        "maximumDispatchableAttemptsPerQuery",
    )?;
    push_str(
        lines,
        "TURN_LANE_COMPACTION_INDEX_NAMESPACE",
        turns,
        "laneCompactionIndexNamespace",
    )?;
    let human_guidance = object(
        field(turns, "humanGuidanceAnswer", "conversation_turns")?,
        "humanGuidanceAnswer",
    )?;
    push_int(
        lines,
        "MAX_HUMAN_GUIDANCE_RESPONSE_CHARACTERS",
        "usize",
        human_guidance,
        "maximumResponseCharacters",
    )?;
    push_int(
        lines,
        "MAX_HUMAN_GUIDANCE_IDENTITY_CHARACTERS",
        "usize",
        human_guidance,
        "maximumIdentityCharacters",
    )?;
    push_int(
        lines,
        "MAX_HUMAN_GUIDANCE_PAYLOAD_BYTES",
        "usize",
        human_guidance,
        "maximumPayloadBytes",
    )?;
    for (name, key) in [
        (
            "MAX_TURN_COMPACTION_METADATA_ROWS",
            "maximumCompactionMetadataRows",
        ),
        (
            "MAX_TURN_COMPACTION_PROJECTION_UPDATES",
            "maximumCompactionProjectionUpdates",
        ),
        (
            "MAX_TURN_COMPACTION_REPARENTED_TURNS",
            "maximumCompactionReparentedTurns",
        ),
        (
            "MAX_TURN_COMPACTION_MATERIALIZED_BYTES",
            "maximumCompactionMaterializedBytes",
        ),
    ] {
        push_int(lines, name, "usize", turns, key)?;
    }
    push_str(
        lines,
        "ATTEMPT_RECOVERY_INDEX_NAMESPACE",
        turns,
        "attemptRecoveryIndexNamespace",
    )?;
    for (name, key) in [
        (
            "MAX_RECOVERY_ROWS_PER_TRANSACTION",
            "maximumRecoveryRowsPerTransaction",
        ),
        (
            "MAX_RECOVERY_INDEX_ROWS_PER_OWNER",
            "maximumRecoveryIndexRowsPerOwner",
        ),
        (
            "MAX_RECOVERY_PROJECTION_BYTES_PER_TRANSACTION",
            "maximumRecoveryProjectionBytesPerTransaction",
        ),
    ] {
        push_int(lines, name, "usize", turns, key)?;
    }
    push_str(
        lines,
        "ATTEMPT_TIMING_TASK_INDEX_NAMESPACE",
        turns,
        "attemptTimingTaskIndexNamespace",
    )?;
    push_str(
        lines,
        "ATTEMPT_TIMING_CONVERSATION_INDEX_NAMESPACE",
        turns,
        "attemptTimingConversationIndexNamespace",
    )?;
    for (name, ty, key) in [
        (
            "MAX_TIMING_TRACE_ROWS_PER_QUERY",
            "usize",
            "maximumTimingTraceRowsPerQuery",
        ),
        (
            "MAX_TIMING_TRACE_TASK_CANDIDATES",
            "usize",
            "maximumTimingTraceTaskCandidates",
        ),
        (
            "MAX_TIMING_TRACE_CLIENT_OBSERVATIONS",
            "usize",
            "maximumTimingTraceClientObservations",
        ),
        (
            "MAX_TIMING_TRACE_PERSISTED_BYTES",
            "usize",
            "maximumTimingTracePersistedBytes",
        ),
        (
            "MAX_TIMING_TRACE_COUNTER",
            "u64",
            "maximumTimingTraceCounter",
        ),
    ] {
        push_int(lines, name, ty, turns, key)?;
    }
    push_str(
        lines,
        "TURN_PROJECTION_HEAD_NAMESPACE",
        turns,
        "projectionHeadNamespace",
    )?;
    push_str(
        lines,
        "TURN_METADATA_SUMMARY_NAMESPACE",
        turns,
        "metadataSummaryNamespace",
    )?;
    for (name, key) in [
        (
            "MAX_TURN_PROJECTION_INLINE_LIVE_BYTES",
            "maximumTurnProjectionInlineLiveBytes",
        ),
        (
            "MAX_TURN_PROJECTION_HEAD_PATCHES",
            "maximumTurnProjectionHeadPatches",
        ),
        (
            "MAX_TURN_PROJECTION_TEXT_PAGE_BYTES",
            "maximumTurnProjectionTextPageBytes",
        ),
        (
            "MAX_TURN_PROJECTION_TEXT_APPEND_BYTES",
            "maximumTurnProjectionTextAppendBytes",
        ),
        (
            "MAX_TURN_PROJECTION_PATCH_BYTES",
            "maximumTurnProjectionPatchBytes",
        ),
        (
            "MAX_TURN_PROJECTION_PATCH_DEPTH",
            "maximumTurnProjectionPatchDepth",
        ),
        (
            "MAX_TURN_PROJECTION_PATCH_OPERATIONS",
            "maximumTurnProjectionPatchOperations",
        ),
        ("MAX_LEGACY_TURN_IMAGES", "maximumLegacyTurnImages"),
        ("MAX_LEGACY_TURN_IMAGE_BYTES", "maximumLegacyTurnImageBytes"),
    ] {
        push_int(lines, name, "usize", turns, key)?;
    }
    for (name, key) in [
        ("ATTEMPT_COMMAND_NAMESPACE", "attemptCommandNamespace"),
        ("ATTEMPT_TURN_COUNT_NAMESPACE", "attemptTurnCountNamespace"),
        (
            "ATTEMPT_TURN_DIRECTORY_NAMESPACE",
            "attemptTurnDirectoryNamespace",
        ),
    ] {
        push_str(lines, name, turns, key)?;
    }
    for (name, key) in [
        ("MAX_ATTEMPTS_PER_TURN", "maximumAttemptsPerTurn"),
        (
            "MAX_ATTEMPT_TURN_DIRECTORY_BYTES",
            "maximumAttemptTurnDirectoryBytes",
        ),
        (
            "MAX_ATTEMPT_TOMBSTONE_BYTES",
            "maximumAttemptTombstoneBytes",
        ),
    ] {
        push_int(lines, name, "usize", turns, key)?;
    }
    push_str(
        lines,
        "ATTEMPT_EVENT_HEAD_NAMESPACE",
        turns,
        "attemptEventHeadNamespace",
    )?;
    push_str(
        lines,
        "ATTEMPT_EVENT_NAMESPACE",
        turns,
        "attemptEventNamespace",
    )?;
    push_int(
        lines,
        "MAX_ATTEMPT_EVENT_DOCUMENT_BYTES",
        "usize",
        turns,
        "maximumAttemptEventDocumentBytes",
    )?;
    push_int(
        lines,
        "MAX_ATTEMPT_EVENT_PAGE_BYTES",
        "usize",
        turns,
        "maximumAttemptEventPageBytes",
    )?;
    push_str(
        lines,
        "ATTEMPT_EVENT_RETENTION_INDEX_NAMESPACE",
        turns,
        "attemptEventRetentionIndexNamespace",
    )?;
    push_str(
        lines,
        "CONVERSATION_EVENT_RETIREMENT_NAMESPACE",
        turns,
        "conversationEventRetirementNamespace",
    )?;
    for (name, key) in [
        (
            "MAX_ATTEMPT_EVENT_PRUNE_ATTEMPTS_PER_TRANSACTION",
            "maximumAttemptEventPruneAttemptsPerTransaction",
        ),
        (
            "MAX_ATTEMPT_EVENT_PRUNE_ROWS_PER_TRANSACTION",
            "maximumAttemptEventPruneRowsPerTransaction",
        ),
        (
            "MAX_ATTEMPT_EVENT_PRUNE_MATERIALIZED_BYTES",
            "maximumAttemptEventPruneMaterializedBytes",
        ),
    ] {
        push_int(lines, name, "usize", turns, key)?;
    }
    push_str(
        lines,
        "TURN_ID_CLAIM_NAMESPACE",
        turns,
        "turnIdClaimNamespace",
    )?;
    push_str(
        lines,
        "ATTEMPT_ID_CLAIM_NAMESPACE",
        turns,
        "attemptIdClaimNamespace",
    )?;
    push_int(
        lines,
        "ATTEMPT_CLAIM_LOCATOR_VERSION",
        "u32",
        turns,
        "attemptClaimLocatorVersion",
    )?;
    push_str(
        lines,
        "TURN_UPDATED_INDEX_NAMESPACE",
        turns,
        "updatedIndexNamespace",
    )?;
    push_str(
        lines,
        "TURN_TOMBSTONE_NAMESPACE",
        turns,
        "tombstoneNamespace",
    )?;
    push_str(
        lines,
        "TURN_TOMBSTONE_AGE_INDEX_NAMESPACE",
        turns,
        "tombstoneAgeIndexNamespace",
    )?;
    push_str(
        lines,
        "ATTEMPT_SUPERSEDED_INDEX_NAMESPACE",
        turns,
        "supersededAttemptIndexNamespace",
    )?;
    push_int(
        lines,
        "MAX_CLEANUP_ATTEMPTS_PER_TRANSACTION",
        "usize",
        turns,
        "maximumCleanupAttemptsPerTransaction",
    )?;
    push_int(
        lines,
        "MAX_CLEANUP_INDEX_SCAN_ROWS_PER_TRANSACTION",
        "usize",
        turns,
        "maximumCleanupIndexScanRowsPerTransaction",
    )?;
    push_int(
        lines,
        "MAX_DESKTOP_AGENT_ID_CHARACTERS",
        "usize",
        agent_field,
        "maximumCharacters",
    )?;
    lines.push("pub static EXECUTABLE_STORAGE_OPERATIONS: &[&str] = &[".to_string());
    Ok(())
}
