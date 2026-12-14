use std::collections::HashMap;

use serde_json::Value;

use crate::json::{array, field, object, string, Object};
use crate::yaml_json::python_json_compact_sorted;

use super::contracts::*;

pub(super) fn render_execution_automation(
    loaded: &LoadedContracts,
    tables: &HashMap<&str, &Object>,
    lines: &mut Vec<String>,
) -> Result<(), String> {
    let worker_jobs = table_ref(tables, "storage_worker_jobs")?;
    let archives = table_ref(tables, "compaction_archives")?;
    let worker = object(&loaded.worker, WORKER_CONTRACT)?;
    let lease = object(
        field(worker, "leaseAuthority", WORKER_CONTRACT)?,
        "leaseAuthority",
    )?;
    let process_bound = object(
        field(lease, "processBoundOwner", "leaseAuthority")?,
        "processBoundOwner",
    )?;
    let witness = object(
        field(worker, "conversationExecutionWitness", WORKER_CONTRACT)?,
        "conversationExecutionWitness",
    )?;

    let auto = object(&loaded.automation, AUTOMATION_CONTRACT)?;
    let auto_limits = object(field(auto, "x-limits", AUTOMATION_CONTRACT)?, "x-limits")?;
    let auto_runtime = object(field(auto, "x-runtime", AUTOMATION_CONTRACT)?, "x-runtime")?;
    let auto_steps_max = object(
        field(
            object(
                field(auto, "properties", AUTOMATION_CONTRACT)?,
                "properties",
            )?,
            "steps",
            "properties",
        )?,
        "steps",
    )?;

    let auto_storage = object(&loaded.automation_storage, AUTOMATION_STORAGE_CONTRACT)?;
    let auto_namespaces = object(
        field(auto_storage, "x-namespaces", AUTOMATION_STORAGE_CONTRACT)?,
        "x-namespaces",
    )?;
    let auto_storage_limits = object(
        field(auto_storage, "x-limits", AUTOMATION_STORAGE_CONTRACT)?,
        "x-limits",
    )?;
    let auto_storage_defs = object(
        field(auto_storage, "$defs", AUTOMATION_STORAGE_CONTRACT)?,
        "$defs",
    )?;
    let auto_clock_sup = object(
        field(
            object(
                field(auto_storage, "x-clock", AUTOMATION_STORAGE_CONTRACT)?,
                "x-clock",
            )?,
            "supersession",
            "x-clock",
        )?,
        "supersession",
    )?;
    let auto_event = object(
        field(auto_storage, "x-event", AUTOMATION_STORAGE_CONTRACT)?,
        "x-event",
    )?;
    let auto_project = object(
        field(auto_storage, "x-project", AUTOMATION_STORAGE_CONTRACT)?,
        "x-project",
    )?;
    let auto_skill_source = object(
        field(auto_storage, "x-skillSource", AUTOMATION_STORAGE_CONTRACT)?,
        "x-skillSource",
    )?;
    let auto_skill_sources = object(
        &loaded.automation_skill_sources,
        AUTOMATION_SKILL_SOURCES_CONTRACT,
    )?;

    push_str(
        lines,
        "WORKER_PROCESS_OWNER_PREFIX",
        process_bound,
        "prefix",
    )?;
    push_str_slice(
        lines,
        "WORKER_JOB_STATES",
        array(field(worker, "states", WORKER_CONTRACT)?, "states")?,
    )?;
    push_str(lines, "WORKER_EXECUTION_WITNESS_FORMAT", witness, "format")?;
    push_str(lines, "WORKER_EXECUTION_CONFIG_KEY", witness, "configKey")?;
    push_str_slice(
        lines,
        "WORKER_EXECUTION_PROCESS_FIELDS",
        array(field(witness, "processFields", "witness")?, "processFields")?,
    )?;

    let mut ns_entries: Vec<(&String, &Value)> = auto_namespaces.iter().collect();
    ns_entries.sort_by_key(|(k, _)| *k);
    for (name, val) in ns_entries {
        lines.push(format!(
            "pub const AUTOMATION_{}_NAMESPACE: &str = {};",
            name.to_ascii_uppercase(),
            json_str(string(val, name)?)?
        ));
    }
    for (name, ty, key) in [
        ("MAX_AUTOMATION_RECORD_DEPTH", "usize", "recordDepth"),
        ("MAX_AUTOMATION_RECORD_NODES", "usize", "recordNodes"),
        ("MAX_AUTOMATION_RECORD_BYTES", "usize", "recordBytes"),
        ("MAX_AUTOMATION_SAFE_INTEGER", "u64", "safeIntegerMax"),
    ] {
        push_int(lines, name, ty, auto_limits, key)?;
    }
    push_int(
        lines,
        "MAX_AUTOMATION_STEPS",
        "usize",
        auto_steps_max,
        "maxItems",
    )?;
    push_int(
        lines,
        "MAX_AUTOMATION_DEFINITION_BYTES",
        "usize",
        auto_limits,
        "definitionBytes",
    )?;
    push_int(
        lines,
        "MAX_AUTOMATION_PUBLICATION_REQUEST_BYTES",
        "usize",
        auto_storage_limits,
        "publicationRequestBytes",
    )?;
    push_int(
        lines,
        "AUTOMATION_PUBLICATION_METADATA_RESERVE_BYTES",
        "usize",
        auto_storage_limits,
        "publicationMetadataReserveBytes",
    )?;

    let mut reserved_kinds: Vec<String> = match field(
        auto_storage,
        "x-reservedTaskKinds",
        AUTOMATION_STORAGE_CONTRACT,
    )? {
        Value::Object(map) => map.keys().cloned().collect(),
        Value::Array(items) => items
            .iter()
            .map(|v| Ok(string(v, "x-reservedTaskKinds")?.to_string()))
            .collect::<Result<_, String>>()?,
        _ => return Err("x-reservedTaskKinds: expected an object or array".into()),
    };
    reserved_kinds.sort();
    let reserved_vals: Vec<Value> = reserved_kinds.into_iter().map(Value::String).collect();
    push_str_slice(
        lines,
        "AUTOMATION_RESERVED_WORKER_TASK_KINDS",
        &reserved_vals,
    )?;

    push_int(
        lines,
        "MAX_AUTOMATION_CLOCK_FAILURE_KIND_CHARACTERS",
        "usize",
        auto_clock_sup,
        "failureKindCharacters",
    )?;

    let def_contract_const = |def_name: &str| -> Result<&str, String> {
        let def = object(field(auto_storage_defs, def_name, "$defs")?, def_name)?;
        let props = object(field(def, "properties", def_name)?, "properties")?;
        let contract = object(field(props, "contract", def_name)?, "contract")?;
        string(field(contract, "const", def_name)?, "const")
    };
    lines.push(format!(
        "pub const AUTOMATION_CLOCK_JOB_CONTRACT: &str = {};",
        json_str(def_contract_const("clockJob")?)?
    ));
    lines.push(format!(
        "pub const AUTOMATION_EVENT_JOB_CONTRACT: &str = {};",
        json_str(def_contract_const("taskStartedJob")?)?
    ));
    push_int(
        lines,
        "MAX_WORKER_JOB_LEASE_AUTHORITY_EPOCH_CHARACTERS",
        "usize",
        lease,
        "epochCharacters",
    )?;
    push_int(
        lines,
        "WORKER_LEASE_INDEX_MARKER",
        "u8",
        lease,
        "leaseIndexMarker",
    )?;
    push_int(
        lines,
        "AUTOMATION_EVENT_JOB_PRIORITY",
        "u16",
        auto_event,
        "priority",
    )?;

    let ctx_props = object(
        field(
            object(
                field(auto_storage_defs, "taskStartedContext", "$defs")?,
                "taskStartedContext",
            )?,
            "properties",
            "taskStartedContext",
        )?,
        "properties",
    )?;
    for (name, prop, key) in [
        (
            "MAX_AUTOMATION_EVENT_TENANT_CHARACTERS",
            "tenantId",
            "maxLength",
        ),
        (
            "MAX_AUTOMATION_EVENT_PROJECT_CHARACTERS",
            "projectId",
            "maxLength",
        ),
        (
            "MAX_AUTOMATION_EVENT_ANCESTORS",
            "automationChain",
            "maxItems",
        ),
    ] {
        let p = object(field(ctx_props, prop, "taskStartedContext")?, prop)?;
        push_int(lines, name, "usize", p, key)?;
    }
    let chain_items = object(
        field(
            object(
                field(ctx_props, "automationChain", "taskStartedContext")?,
                "automationChain",
            )?,
            "items",
            "automationChain",
        )?,
        "items",
    )?;
    push_int(
        lines,
        "MAX_AUTOMATION_EVENT_ANCESTOR_CHARACTERS",
        "usize",
        chain_items,
        "maxLength",
    )?;
    for (name, key) in [
        ("MAX_AUTOMATION_EVENT_BATCH_ROWS", "batchRows"),
        (
            "MAX_AUTOMATION_EVENT_REQUEST_BYTES",
            "settlementRequestBytes",
        ),
    ] {
        push_int(lines, name, "usize", auto_event, key)?;
    }
    let event_settle_err = object(
        field(
            object(
                field(
                    object(
                        field(auto_storage_defs, "eventSettle", "$defs")?,
                        "eventSettle",
                    )?,
                    "properties",
                    "eventSettle",
                )?,
                "properties",
            )?,
            "error_kind",
            "eventSettle",
        )?,
        "error_kind",
    )?;
    push_int(
        lines,
        "MAX_AUTOMATION_EVENT_ERROR_CHARACTERS",
        "usize",
        event_settle_err,
        "maxLength",
    )?;
    push_str(
        lines,
        "AUTOMATION_PROJECT_CONTRACT",
        auto_project,
        "contract",
    )?;
    for (name, key) in [
        ("AUTOMATION_SKILL_SOURCE_CONTRACT", "contract"),
        ("AUTOMATION_SKILL_SOURCE_ID", "id"),
        (
            "AUTOMATION_SKILL_SOURCE_CREDENTIAL_SCOPE_DOMAIN",
            "credentialScopeDomain",
        ),
    ] {
        push_str(lines, name, auto_skill_source, key)?;
    }
    let env_vals: Vec<Value> = match field(
        auto_skill_sources,
        "environments",
        AUTOMATION_SKILL_SOURCES_CONTRACT,
    )? {
        Value::Object(map) => map.keys().cloned().map(Value::String).collect(),
        Value::Array(items) => items.clone(),
        _ => return Err("environments: expected an object or array".into()),
    };
    push_str_slice(lines, "AUTOMATION_SKILL_SOURCE_ENVIRONMENTS", &env_vals)?;
    push_int(
        lines,
        "MAX_AUTOMATION_PROJECT_ROOT_CHARACTERS",
        "usize",
        auto_project,
        "rootCharacters",
    )?;
    push_int(
        lines,
        "MAX_AUTOMATION_PROJECT_LABEL_CHARACTERS",
        "usize",
        auto_project,
        "labelCharacters",
    )?;
    push_int(
        lines,
        "MAX_AUTOMATION_EVENT_CLOCK_SKEW_MS",
        "u64",
        auto_storage_limits,
        "clockSkewMs",
    )?;
    push_int(
        lines,
        "MAX_AUTOMATION_TRIGGER_CHAIN",
        "usize",
        auto_limits,
        "triggerChain",
    )?;
    let catalog_compact = python_json_compact_sorted(&loaded.automation_actions)?;
    lines.push(format!(
        "pub const AUTOMATION_ACTION_CATALOG_JSON: &str = {};",
        json_str(&catalog_compact)?
    ));
    push_str_slice(
        lines,
        "AUTOMATION_TERMINAL_RUN_STATES",
        array(
            field(auto_runtime, "terminalRunStates", "x-runtime")?,
            "terminalRunStates",
        )?,
    )?;
    push_str_slice(
        lines,
        "AUTOMATION_ACTIVE_EFFECT_STEP_STATES",
        array(
            field(auto_runtime, "activeEffectStepStates", "x-runtime")?,
            "activeEffectStepStates",
        )?,
    )?;
    push_str_slice(
        lines,
        "AUTOMATION_CANCELLABLE_PENDING_STEP_STATES",
        array(
            field(auto_runtime, "cancellablePendingStepStates", "x-runtime")?,
            "cancellablePendingStepStates",
        )?,
    )?;

    for (name, key) in [
        ("WORKER_JOB_DOCUMENT_NAMESPACE", "physicalNamespace"),
        ("WORKER_JOB_IDEMPOTENCY_NAMESPACE", "idempotencyNamespace"),
        ("WORKER_JOB_QUEUED_INDEX_NAMESPACE", "queuedIndexNamespace"),
        (
            "WORKER_JOB_QUEUED_SUMMARY_NAMESPACE",
            "queuedSummaryNamespace",
        ),
        ("WORKER_JOB_LEASE_INDEX_NAMESPACE", "leaseIndexNamespace"),
    ] {
        push_str(lines, name, worker_jobs, key)?;
    }
    for (name, ty, key) in [
        (
            "MAX_WORKER_JOB_PAYLOAD_BYTES",
            "usize",
            "maximumPayloadBytes",
        ),
        ("MAX_WORKER_JOB_ERROR_BYTES", "usize", "maximumErrorBytes"),
        (
            "MAX_WORKER_JOB_CLAIM_KINDS",
            "usize",
            "maximumClaimTaskKinds",
        ),
        ("MAX_WORKER_JOB_PRIORITY", "usize", "maximumPriority"),
        (
            "MAX_WORKER_JOB_CLOCK_MILLISECONDS",
            "u64",
            "maximumClockMilliseconds",
        ),
    ] {
        push_int(lines, name, ty, worker_jobs, key)?;
    }
    let max_clock = field(
        worker_jobs,
        "maximumClockMilliseconds",
        "storage_worker_jobs",
    )?
    .as_i64()
    .ok_or_else(|| "maximumClockMilliseconds must be an integer".to_string())?;
    let max_lease = field(lease, "maximumLeaseMilliseconds", "leaseAuthority")?
        .as_i64()
        .ok_or_else(|| "maximumLeaseMilliseconds must be an integer".to_string())?;
    lines.push(format!(
        "pub const MAX_WORKER_JOB_LEASE_NOW_MILLISECONDS: u64 = {};",
        max_clock - max_lease
    ));
    push_int(
        lines,
        "MAX_WORKER_JOB_FUTURE_CLOCK_SKEW_MILLISECONDS",
        "u64",
        worker_jobs,
        "maximumFutureClockSkewMilliseconds",
    )?;

    for (name, key) in [
        ("COMPACTION_ARCHIVE_DOCUMENT_NAMESPACE", "physicalNamespace"),
        ("COMPACTION_ARCHIVE_MESSAGES_NAMESPACE", "messagesNamespace"),
        (
            "COMPACTION_ARCHIVE_POST_MESSAGES_NAMESPACE",
            "postMessagesNamespace",
        ),
        ("COMPACTION_ARCHIVE_SUMMARY_NAMESPACE", "summaryNamespace"),
        ("COMPACTION_ARCHIVE_RECEIPT_NAMESPACE", "receiptNamespace"),
        (
            "COMPACTION_ARCHIVE_CONVERSATION_INDEX_NAMESPACE",
            "conversationIndexNamespace",
        ),
        (
            "COMPACTION_ARCHIVE_COUNT_NAMESPACE",
            "conversationCountNamespace",
        ),
        (
            "COMPACTION_ARCHIVE_ID_CLAIM_NAMESPACE",
            "tenantGlobalClaimNamespace",
        ),
    ] {
        push_str(lines, name, archives, key)?;
    }
    push_int(
        lines,
        "MAX_COMPACTION_ARCHIVE_DOCUMENT_BYTES",
        "usize",
        archives,
        "maximumDocumentBytes",
    )?;
    push_int(
        lines,
        "MAX_COMPACTION_ARCHIVES_PER_CONVERSATION",
        "usize",
        archives,
        "maximumArchivesPerConversation",
    )?;

    Ok(())
}
