use std::collections::HashMap;

use crate::json::{array, field, Object};

use super::contracts::*;

pub(super) fn render_services(
    tables: &HashMap<&str, &Object>,
    lines: &mut Vec<String>,
) -> Result<(), String> {
    let browser_obs = table_ref(tables, "browser_site_observations")?;
    let records = table_ref(tables, "storage_records")?;
    let rate_limits = table_ref(tables, "rate_limit_events")?;
    let daily_costs = table_ref(tables, "daily_cost_cache")?;
    let orch_defs = table_ref(tables, "orchestration_definitions")?;
    let orch_runs = table_ref(tables, "orchestration_runs")?;
    let swarm = table_ref(tables, "swarm_sessions")?;
    let integration = table_ref(tables, "integration_workspaces")?;
    let project_brain = table_ref(tables, "project_brain_projects")?;
    let scheduler = table_ref(tables, "scheduled_tasks")?;
    let queue = table_ref(tables, "conversation_queue")?;
    let timers = table_ref(tables, "timers")?;
    let recent_projects = table_ref(tables, "recent_projects")?;
    let providers = table_ref(tables, "byo_providers")?;

    push_str(
        lines,
        "BROWSER_SITE_OBSERVATION_DOCUMENT_NAMESPACE",
        browser_obs,
        "physicalNamespace",
    )?;
    push_str(
        lines,
        "BROWSER_SITE_OBSERVATION_LRU_NAMESPACE",
        browser_obs,
        "lruNamespace",
    )?;
    for (name, key) in [
        (
            "MAX_BROWSER_SITE_OBSERVATIONS_PER_OWNER",
            "maximumDocumentsPerOwner",
        ),
        (
            "MAX_BROWSER_SITE_OBSERVATION_BYTES",
            "maximumObservationPayloadBytes",
        ),
        (
            "MAX_BROWSER_SITE_OBSERVATION_STORED_BYTES",
            "maximumStoredDocumentBytes",
        ),
    ] {
        push_int(lines, name, "usize", browser_obs, key)?;
    }
    push_str(
        lines,
        "RECORD_DOCUMENT_NAMESPACE",
        records,
        "physicalNamespace",
    )?;
    for (name, key) in [
        ("RATE_LIMIT_BUCKET_NAMESPACE", "bucketNamespace"),
        ("RATE_LIMIT_EVENT_NAMESPACE", "eventNamespace"),
        ("RATE_LIMIT_EXPIRY_NAMESPACE", "expiryIndexNamespace"),
        ("RATE_LIMIT_COUNT_NAMESPACE", "countNamespace"),
    ] {
        push_str(lines, name, rate_limits, key)?;
    }
    push_str(
        lines,
        "DAILY_COST_DOCUMENT_NAMESPACE",
        daily_costs,
        "physicalNamespace",
    )?;
    push_str(
        lines,
        "DAILY_COST_COUNT_NAMESPACE",
        daily_costs,
        "countNamespace",
    )?;
    for (name, key) in [
        (
            "ORCHESTRATION_DEFINITION_DOCUMENT_NAMESPACE",
            "documentNamespace",
        ),
        (
            "ORCHESTRATION_DEFINITION_ID_CLAIM_NAMESPACE",
            "tenantGlobalIdClaimNamespace",
        ),
        (
            "ORCHESTRATION_DEFINITION_UPDATED_INDEX_NAMESPACE",
            "ownerUpdatedIndexNamespace",
        ),
        (
            "ORCHESTRATION_DEFINITION_COUNT_NAMESPACE",
            "ownerCountNamespace",
        ),
    ] {
        push_str(lines, name, orch_defs, key)?;
    }
    for (name, key) in [
        (
            "MAX_ORCHESTRATION_DEFINITIONS_PER_OWNER",
            "maximumDefinitionsPerOwner",
        ),
        (
            "MAX_ORCHESTRATION_DEFINITION_DOCUMENT_BYTES",
            "maximumDefinitionDocumentBytes",
        ),
        (
            "MAX_ORCHESTRATION_DEFINITION_ID_CHARACTERS",
            "maximumDefinitionIdCharacters",
        ),
        ("MAX_ORCHESTRATION_RESPONSE_BYTES", "maximumResponseBytes"),
    ] {
        push_int(lines, name, "usize", orch_defs, key)?;
    }
    for (name, key) in [
        ("ORCHESTRATION_RUN_CORE_NAMESPACE", "coreNamespace"),
        ("ORCHESTRATION_RUN_STATE_NAMESPACE", "stateNamespace"),
        (
            "ORCHESTRATION_RUN_ID_CLAIM_NAMESPACE",
            "tenantGlobalIdClaimNamespace",
        ),
        (
            "ORCHESTRATION_RUN_CREATED_INDEX_NAMESPACE",
            "ownerCreatedIndexNamespace",
        ),
        (
            "ORCHESTRATION_RUN_STATUS_CREATED_INDEX_NAMESPACE",
            "ownerStatusCreatedIndexNamespace",
        ),
        (
            "ORCHESTRATION_RUN_ORCHESTRATION_CREATED_INDEX_NAMESPACE",
            "ownerOrchestrationCreatedIndexNamespace",
        ),
        (
            "ORCHESTRATION_RUN_GLOBAL_ACTIVE_INDEX_NAMESPACE",
            "tenantGlobalActiveIndexNamespace",
        ),
        (
            "ORCHESTRATION_RUN_PENDING_CONTINUITY_INDEX_NAMESPACE",
            "tenantGlobalPendingContinuityIndexNamespace",
        ),
        (
            "ORCHESTRATION_GOAL_ACTIVE_CLAIM_NAMESPACE",
            "goalActiveClaimNamespace",
        ),
        (
            "ORCHESTRATION_GOAL_CREATED_INDEX_NAMESPACE",
            "ownerGoalCreatedIndexNamespace",
        ),
        (
            "ORCHESTRATION_RUN_EVENT_DOCUMENT_NAMESPACE",
            "eventDocumentNamespace",
        ),
        ("ORCHESTRATION_RUN_COUNT_NAMESPACE", "ownerCountNamespace"),
    ] {
        push_str(lines, name, orch_runs, key)?;
    }
    for (name, key) in [
        ("MAX_ORCHESTRATION_RUNS_PER_OWNER", "maximumRunsPerOwner"),
        ("MAX_ORCHESTRATION_RUN_CORE_BYTES", "maximumRunCoreBytes"),
        ("MAX_ORCHESTRATION_RUN_STATE_BYTES", "maximumRunStateBytes"),
        ("MAX_ORCHESTRATION_EVENTS_PER_RUN", "maximumEventsPerRun"),
        (
            "MAX_ORCHESTRATION_EVENT_DOCUMENT_BYTES",
            "maximumEventDocumentBytes",
        ),
        ("MAX_ORCHESTRATION_EVENT_PAGE_ROWS", "maximumEventPageRows"),
        ("MAX_ORCHESTRATION_RUN_LIST_ROWS", "maximumListRows"),
        (
            "MAX_ORCHESTRATION_MAINTENANCE_ROWS",
            "maximumMaintenanceRows",
        ),
        (
            "MAX_ORCHESTRATION_RUN_ID_CHARACTERS",
            "maximumRunIdCharacters",
        ),
        (
            "MAX_ORCHESTRATION_TENANT_LABEL_CHARACTERS",
            "maximumTenantLabelCharacters",
        ),
    ] {
        push_int(lines, name, "usize", orch_runs, key)?;
    }
    // swarm_constants
    for (name, key) in [
        (
            "SWARM_SESSION_DOCUMENT_NAMESPACE",
            "sessionDocumentNamespace",
        ),
        ("SWARM_SESSION_STATE_NAMESPACE", "sessionStateNamespace"),
        (
            "SWARM_SESSION_KEY_CLAIM_NAMESPACE",
            "tenantGlobalKeyClaimNamespace",
        ),
        (
            "SWARM_RESUMABLE_INDEX_NAMESPACE",
            "ownerResumableIndexNamespace",
        ),
        (
            "SWARM_SESSION_COUNT_NAMESPACE",
            "ownerSessionCountNamespace",
        ),
        ("SWARM_AGENT_CORE_NAMESPACE", "agentCoreNamespace"),
        ("SWARM_AGENT_STATE_NAMESPACE", "agentStateNamespace"),
        ("SWARM_AGENT_COUNT_NAMESPACE", "agentCountNamespace"),
        ("SWARM_RUN_LIFECYCLE_NAMESPACE", "runLifecycleNamespace"),
        (
            "SWARM_RUN_LIFECYCLE_RECEIPT_NAMESPACE",
            "runLifecycleReceiptNamespace",
        ),
        (
            "SWARM_RUN_LIFECYCLE_KEY_INDEX_NAMESPACE",
            "runLifecycleKeyIndexNamespace",
        ),
    ] {
        push_str(lines, name, swarm, key)?;
    }
    for (name, ty, key) in [
        (
            "MAX_SWARM_SESSIONS_PER_OWNER",
            "usize",
            "maximumSessionsPerOwner",
        ),
        (
            "MAX_SWARM_AGENTS_PER_SESSION",
            "usize",
            "maximumAgentsPerSession",
        ),
        (
            "MAX_SWARM_SESSION_DOCUMENT_BYTES",
            "usize",
            "maximumSessionDocumentBytes",
        ),
        (
            "MAX_SWARM_AGENT_CORE_BYTES",
            "usize",
            "maximumAgentCoreBytes",
        ),
        ("MAX_SWARM_RESPONSE_BYTES", "usize", "maximumResponseBytes"),
        (
            "MAX_SWARM_KEY_CHARACTERS",
            "usize",
            "maximumSwarmKeyCharacters",
        ),
        (
            "MAX_SWARM_AGENT_ID_CHARACTERS",
            "usize",
            "maximumAgentIdCharacters",
        ),
        (
            "MAX_SWARM_OBJECTIVE_CHARACTERS",
            "usize",
            "maximumObjectiveCharacters",
        ),
        (
            "MAX_SWARM_AGENT_IDS_PER_DELIVERY",
            "usize",
            "maximumAgentIdsPerDelivery",
        ),
        ("MAX_SWARM_ROUNDS_USED", "u64", "maximumRoundsUsed"),
    ] {
        push_int(lines, name, ty, swarm, key)?;
    }
    push_str_slice(
        lines,
        "SWARM_CHECKPOINT_MARKER_RESULT_FIELDS",
        array(
            field(swarm, "checkpointMarkerResultFields", "swarm_sessions")?,
            "checkpointMarkerResultFields",
        )?,
    )?;
    push_int(
        lines,
        "MAX_SWARM_CHECKPOINT_MARKER_TEXT_CHARACTERS",
        "usize",
        swarm,
        "maximumCheckpointMarkerTextCharacters",
    )?;
    for (name, key) in [
        ("INTEGRATION_WORKSPACE_NAMESPACE", "workspaceNamespace"),
        (
            "INTEGRATION_NATURAL_CLAIM_NAMESPACE",
            "naturalKeyClaimNamespace",
        ),
        ("INTEGRATION_ROW_LOCATOR_NAMESPACE", "rowLocatorNamespace"),
        ("INTEGRATION_ROW_SEQUENCE_NAMESPACE", "rowSequenceNamespace"),
        (
            "INTEGRATION_READY_INDEX_NAMESPACE",
            "globalReadyIndexNamespace",
        ),
        (
            "INTEGRATION_INTEGRATING_INDEX_NAMESPACE",
            "globalIntegratingIndexNamespace",
        ),
        (
            "INTEGRATION_PROJECT_ACTIVE_CLAIM_NAMESPACE",
            "globalProjectActiveClaimNamespace",
        ),
        (
            "INTEGRATION_ACTIVE_COUNT_NAMESPACE",
            "globalActiveCountNamespace",
        ),
        (
            "INTEGRATION_PROJECT_UPDATED_INDEX_NAMESPACE",
            "ownerProjectUpdatedIndexNamespace",
        ),
        (
            "INTEGRATION_WORKSPACE_COUNT_NAMESPACE",
            "ownerWorkspaceCountNamespace",
        ),
        ("INTEGRATION_EVENT_NAMESPACE", "eventNamespace"),
        (
            "INTEGRATION_EVENT_SEQUENCE_NAMESPACE",
            "eventSequenceNamespace",
        ),
        ("INTEGRATION_EVENT_COUNT_NAMESPACE", "eventCountNamespace"),
    ] {
        push_str(lines, name, integration, key)?;
    }
    for (name, key) in [
        (
            "MAX_INTEGRATION_EVENTS_PER_PROJECT",
            "maximumEventsPerProject",
        ),
        ("MAX_INTEGRATION_STATUS_EVENTS", "maximumStatusEvents"),
        (
            "MAX_INTEGRATION_PROJECT_ROOT_CHARACTERS",
            "maximumProjectRootCharacters",
        ),
        (
            "MAX_INTEGRATION_TASK_ID_CHARACTERS",
            "maximumTaskIdCharacters",
        ),
        (
            "MAX_INTEGRATION_WORKSPACE_DOCUMENT_BYTES",
            "maximumWorkspaceDocumentBytes",
        ),
        ("MAX_INTEGRATION_RESPONSE_BYTES", "maximumResponseBytes"),
    ] {
        push_int(lines, name, "usize", integration, key)?;
    }
    push_f64_int(
        lines,
        "INTEGRATION_STALE_SECONDS",
        integration,
        "staleIntegratingSeconds",
    )?;
    for (name, key) in [
        ("PROJECT_BRAIN_DOCUMENT_NAMESPACE", "physicalNamespace"),
        ("PROJECT_BRAIN_CHECKPOINT_NAMESPACE", "checkpointNamespace"),
        ("PROJECT_BRAIN_EVENT_INDEX_NAMESPACE", "eventIndexNamespace"),
        (
            "PROJECT_BRAIN_UPDATED_INDEX_NAMESPACE",
            "updatedIndexNamespace",
        ),
        (
            "PROJECT_BRAIN_RECOVERY_NAMESPACE",
            "recoverySummaryNamespace",
        ),
    ] {
        push_str(lines, name, project_brain, key)?;
    }
    for (name, ty, key) in [
        (
            "MAX_PROJECT_BRAIN_PROJECT_KEY_CHARACTERS",
            "usize",
            "maximumProjectKeyCharacters",
        ),
        (
            "MAX_PROJECT_BRAIN_NARRATIVE_TEXT_BYTES",
            "usize",
            "maximumNarrativeTextBytes",
        ),
        (
            "PROJECT_BRAIN_EVENT_CHECKPOINT_THRESHOLD",
            "u64",
            "eventCheckpointThreshold",
        ),
        (
            "PROJECT_BRAIN_EVENT_CHECKPOINT_TAIL",
            "u64",
            "eventCheckpointTail",
        ),
    ] {
        push_int(lines, name, ty, project_brain, key)?;
    }
    for (name, key) in [
        ("SCHEDULER_TASK_DOCUMENT_NAMESPACE", "physicalNamespace"),
        (
            "SCHEDULER_TASK_ID_CLAIM_NAMESPACE",
            "tenantGlobalIdClaimNamespace",
        ),
        (
            "SCHEDULER_TASK_SYSTEM_KEY_CLAIM_NAMESPACE",
            "systemKeyClaimNamespace",
        ),
        (
            "SCHEDULER_TASK_EXECUTION_INDEX_NAMESPACE",
            "executionIndexNamespace",
        ),
        (
            "SCHEDULER_TASK_CREATED_INDEX_NAMESPACE",
            "createdIndexNamespace",
        ),
        (
            "SCHEDULER_TASK_ENABLED_CREATED_INDEX_NAMESPACE",
            "enabledCreatedIndexNamespace",
        ),
        (
            "SCHEDULER_TASK_GLOBAL_CREATED_INDEX_NAMESPACE",
            "tenantGlobalCreatedIndexNamespace",
        ),
        (
            "SCHEDULER_TASK_GLOBAL_ENABLED_CREATED_INDEX_NAMESPACE",
            "tenantGlobalEnabledCreatedIndexNamespace",
        ),
        ("SCHEDULER_TASK_COUNT_NAMESPACE", "ownerCountNamespace"),
        ("SCHEDULER_POLL_DOCUMENT_NAMESPACE", "pollDocumentNamespace"),
        (
            "SCHEDULER_POLL_TIME_INDEX_NAMESPACE",
            "pollTimeIndexNamespace",
        ),
        ("SCHEDULER_POLL_SEQUENCE_NAMESPACE", "pollSequenceNamespace"),
    ] {
        push_str(lines, name, scheduler, key)?;
    }
    for (name, key) in [
        (
            "MAX_SCHEDULER_TASK_DOCUMENT_BYTES",
            "maximumTaskDocumentBytes",
        ),
        (
            "MAX_SCHEDULER_TASK_ID_CHARACTERS",
            "maximumTaskIdCharacters",
        ),
        (
            "MAX_SCHEDULER_SYSTEM_KEY_CHARACTERS",
            "maximumSystemKeyCharacters",
        ),
        ("MAX_SCHEDULER_POLL_ROWS", "maximumPollRows"),
        (
            "MAX_SCHEDULER_POLL_DOCUMENT_BYTES",
            "maximumPollDocumentBytes",
        ),
    ] {
        push_int(lines, name, "usize", scheduler, key)?;
    }
    for (name, key) in [
        ("QUEUE_ITEM_CORE_NAMESPACE", "coreNamespace"),
        ("QUEUE_ITEM_STATE_NAMESPACE", "stateNamespace"),
        (
            "QUEUE_ITEM_ID_CLAIM_NAMESPACE",
            "tenantGlobalIdClaimNamespace",
        ),
        (
            "QUEUE_CONVERSATION_ORDER_INDEX_NAMESPACE",
            "ownerConversationOrderIndexNamespace",
        ),
        (
            "QUEUE_GLOBAL_CONVERSATION_INDEX_NAMESPACE",
            "tenantGlobalConversationIndexNamespace",
        ),
        (
            "QUEUE_GLOBAL_LEASE_INDEX_NAMESPACE",
            "tenantGlobalLeaseIndexNamespace",
        ),
        (
            "QUEUE_AUTOPILOT_MARKER_NAMESPACE",
            "autopilotMarkerNamespace",
        ),
        (
            "QUEUE_GLOBAL_AUTOPILOT_INDEX_NAMESPACE",
            "tenantGlobalAutopilotIndexNamespace",
        ),
    ] {
        push_str(lines, name, queue, key)?;
    }
    for (name, key) in [
        ("MAX_QUEUE_REAP_ITEMS", "maximumReapItems"),
        ("DEFAULT_QUEUE_PAGE_BYTES", "defaultPageBytes"),
        ("MAX_QUEUE_ID_CHARACTERS", "maximumIdCharacters"),
        (
            "MAX_QUEUE_CONVERSATION_ID_CHARACTERS",
            "maximumConversationIdCharacters",
        ),
    ] {
        push_int(lines, name, "usize", queue, key)?;
    }
    for (name, key) in [
        ("TIMER_DOCUMENT_NAMESPACE", "physicalNamespace"),
        ("TIMER_ID_CLAIM_NAMESPACE", "tenantGlobalIdClaimNamespace"),
        (
            "TIMER_STATUS_CREATED_INDEX_NAMESPACE",
            "ownerStatusCreatedIndexNamespace",
        ),
        (
            "TIMER_CONVERSATION_INDEX_NAMESPACE",
            "ownerConversationIndexNamespace",
        ),
        (
            "TIMER_GLOBAL_ACTIVE_CREATED_INDEX_NAMESPACE",
            "tenantGlobalActiveCreatedIndexNamespace",
        ),
        ("TIMER_TOTAL_COUNT_NAMESPACE", "ownerTotalCountNamespace"),
        ("TIMER_ACTIVE_COUNT_NAMESPACE", "ownerActiveCountNamespace"),
        ("TIMER_POLL_DOCUMENT_NAMESPACE", "pollDocumentNamespace"),
        ("TIMER_POLL_TIME_INDEX_NAMESPACE", "pollTimeIndexNamespace"),
        ("TIMER_POLL_ID_CLAIM_NAMESPACE", "pollIdClaimNamespace"),
        ("TIMER_POLL_SEQUENCE_NAMESPACE", "pollSequenceNamespace"),
    ] {
        push_str(lines, name, timers, key)?;
    }
    for (name, key) in [
        ("MAX_TIMER_DOCUMENT_BYTES", "maximumTimerDocumentBytes"),
        ("MAX_TIMER_ID_CHARACTERS", "maximumTimerIdCharacters"),
        ("MAX_TIMER_LIST_ROWS", "maximumTimerListRows"),
        ("MAX_TIMER_GLOBAL_ACTIVE_ROWS", "maximumGlobalActiveRows"),
        ("MAX_TIMER_POLL_ROWS", "maximumPollRows"),
        ("MAX_TIMER_POLL_DOCUMENT_BYTES", "maximumPollDocumentBytes"),
    ] {
        push_int(lines, name, "usize", timers, key)?;
    }
    for (name, ty, key) in [
        (
            "MAX_RATE_LIMIT_ENDPOINT_CHARACTERS",
            "usize",
            "maximumEndpointCharacters",
        ),
        (
            "MAX_RATE_LIMIT_CLIENT_KEY_CHARACTERS",
            "usize",
            "maximumClientKeyCharacters",
        ),
        (
            "MAX_RATE_LIMIT_EVENT_ID_CHARACTERS",
            "usize",
            "maximumEventIdCharacters",
        ),
        (
            "MAX_RATE_LIMIT_EVENTS_PER_WINDOW",
            "u64",
            "maximumEventsPerWindow",
        ),
        (
            "MAX_RATE_LIMIT_WINDOW_SECONDS",
            "u64",
            "maximumWindowSeconds",
        ),
        ("MAX_RATE_LIMIT_PRUNE_ROWS", "usize", "maximumPruneRows"),
        ("RATE_LIMIT_COUNTER_RADIX", "usize", "counterRadix"),
        ("RATE_LIMIT_COUNTER_DEPTH", "usize", "counterDepth"),
        (
            "MAX_RATE_LIMIT_WINDOW_COUNTER_READS",
            "usize",
            "maximumWindowCounterReads",
        ),
    ] {
        push_int(lines, name, ty, rate_limits, key)?;
    }
    push_str(
        lines,
        "RECENT_PROJECT_DOCUMENT_NAMESPACE",
        recent_projects,
        "physicalNamespace",
    )?;
    push_str(
        lines,
        "RECENT_PROJECT_COUNT_NAMESPACE",
        recent_projects,
        "countNamespace",
    )?;
    push_int(
        lines,
        "MAX_RECENT_PROJECT_PATH_CHARACTERS",
        "usize",
        recent_projects,
        "maximumPathCharacters",
    )?;
    for (name, key) in [
        ("PROVIDER_DOCUMENT_NAMESPACE", "physicalNamespace"),
        ("PROVIDER_CREATED_INDEX_NAMESPACE", "createdIndexNamespace"),
        ("PROVIDER_COUNT_NAMESPACE", "ownerCountNamespace"),
        ("PROVIDER_ID_CLAIM_NAMESPACE", "tenantGlobalClaimNamespace"),
    ] {
        push_str(lines, name, providers, key)?;
    }
    Ok(())
}
