use std::collections::HashSet;

use serde_json::{json, Map, Value};

use crate::json::{array, field, object, string};

use super::contracts::*;
use super::targets::{SEARCH_LIMIT_NAMES, SEARCH_VOLUME_NAMES};

pub(super) fn validate_ir(ir: &Value, catalog: &Value) -> Result<(), String> {
    let document = object(ir, CONTRACT)?;
    if document.get("format").and_then(Value::as_str) != Some("tofu.database-ir.v1") {
        return Err("tofudb_ir_v1.json has an unexpected format".into());
    }
    let receipts = object(
        field(document, "commandReceipts", CONTRACT)?,
        "commandReceipts",
    )?;
    for (_, key) in RECEIPT_NAMES {
        if positive_i64(field(receipts, key, "commandReceipts")?).is_none() {
            return Err("invalid command receipt byte budget".into());
        }
    }
    let max_inline = receipts
        .get("maximumInlineBytes")
        .and_then(Value::as_i64)
        .ok_or_else(|| "invalid command receipt byte budget".to_string())?;
    let comp_thresh = receipts
        .get("compressionThresholdBytes")
        .and_then(Value::as_i64)
        .ok_or_else(|| "invalid command receipt byte budget".to_string())?;
    if !(max_inline < comp_thresh
        && receipts.get("payloadAdmission").and_then(Value::as_str)
            == Some("complete-receipt-without-private-stored-or-decoded-byte-quota"))
    {
        return Err("inconsistent command receipt admission".into());
    }
    if receipts
        .get("retentionIndexNamespace")
        .and_then(Value::as_str)
        .is_none_or(str::is_empty)
    {
        return Err("command receipt retention index namespace is missing".into());
    }

    let catalog_obj = object(catalog, CATALOG_CONTRACT)?;
    let catalog_ops = array(
        field(catalog_obj, "operations", CATALOG_CONTRACT)?,
        "storage_operations_v1.operations",
    )?;
    let mut catalog_names: Vec<String> = Vec::with_capacity(catalog_ops.len());
    for op in catalog_ops {
        let op_obj = object(op, "storage_operations_v1 operation")?;
        catalog_names.push(string(field(op_obj, "name", "operation")?, "operation.name")?.into());
    }
    catalog_names.sort();

    let bounds = object(field(document, "bounds", CONTRACT)?, "bounds")?;
    let operations = document
        .get("executableOperations")
        .and_then(Value::as_array)
        .filter(|items| !items.is_empty())
        .ok_or_else(|| "Tofu-DB IR needs executable operations".to_string())?;
    let expected_op_count = bounds
        .get("maximumExecutableOperations")
        .and_then(Value::as_u64)
        .ok_or_else(|| "Tofu-DB IR bounds differ from the certified v1 bounds".to_string())?;
    if operations.len() as u64 != expected_op_count {
        return Err(
            "executable operation inventory exceeds or differs from its certified count".into(),
        );
    }
    let mut names: Vec<String> = Vec::with_capacity(operations.len());
    for op in operations {
        let op_obj = object(op, "executableOperation")?;
        names.push(
            string(
                field(op_obj, "name", "executableOperation")?,
                "operation.name",
            )?
            .to_string(),
        );
    }
    let mut sorted_names = names.clone();
    sorted_names.sort();
    let unique_names: HashSet<&str> = names.iter().map(String::as_str).collect();
    if names != sorted_names || unique_names.len() != names.len() {
        return Err("Tofu-DB executable operations must be sorted and unique".into());
    }
    if names != catalog_names {
        return Err("native executable operations differ from the application catalog".into());
    }

    if document.get("physicalFamilies") != Some(&json!(["entity", "stream", "blob"])) {
        return Err("Tofu-DB IR physical families are incomplete".into());
    }
    let tables = document
        .get("logicalTables")
        .and_then(Value::as_array)
        .filter(|items| items.len() == 37)
        .ok_or_else(|| "Tofu-DB IR v1 must declare its implemented logical tables".to_string())?;
    let table_map = index_tables(tables)?;

    // Verify billing ledgerKinds sorted/unique and nativeAdmission membership.
    let billing = table_ref(&table_map, "billing_wallets_and_ledger")?;
    let ledger_kinds = array(
        field(billing, "ledgerKinds", "billing_wallets_and_ledger")?,
        "billing_wallets_and_ledger.ledgerKinds",
    )?;
    let kind_strs: Vec<&str> = ledger_kinds
        .iter()
        .map(|v| string(v, "ledgerKind"))
        .collect::<Result<_, _>>()?;
    let mut sorted_kinds = kind_strs.clone();
    sorted_kinds.sort_unstable();
    sorted_kinds.dedup();
    if kind_strs != sorted_kinds {
        return Err("Tofu-DB billing ledger must be bounded and exact".into());
    }
    let native_kind = string(
        field(
            object(
                field(billing, "nativeAdmission", "billing_wallets_and_ledger")?,
                "nativeAdmission",
            )?,
            "ledgerKind",
            "nativeAdmission",
        )?,
        "nativeAdmission.ledgerKind",
    )?;
    if !kind_strs.contains(&native_kind) {
        return Err("Tofu-DB billing ledger must be bounded and exact".into());
    }

    Ok(())
}

pub(super) fn validate_worker(worker: &Value) -> Result<(), String> {
    let document = object(worker, WORKER_CONTRACT)?;
    let states = document
        .get("states")
        .and_then(Value::as_array)
        .ok_or_else(|| "invalid canonical worker lifecycle".to_string())?;
    let state_strs: Vec<&str> = states
        .iter()
        .map(|v| v.as_str().filter(|s| is_identifier(s)))
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| "invalid canonical worker lifecycle".to_string())?;
    let state_set: HashSet<&str> = state_strs.iter().copied().collect();
    let expected_terminals = ["succeeded", "failed", "cancelled"];
    let terminals_ok = document
        .get("terminalStates")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter().map(Value::as_str).collect::<Vec<_>>()
                == expected_terminals
                    .iter()
                    .map(|s| Some(*s))
                    .collect::<Vec<_>>()
        })
        .unwrap_or(false);
    let claimable_ok = document
        .get("claimableStates")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter().map(Value::as_str).collect::<Vec<_>>()
                == vec![Some("queued"), Some("suspended")]
        })
        .unwrap_or(false);
    if document.get("format").and_then(Value::as_str) != Some("tofu.worker-job-lifecycle/v1")
        || state_set.len() != state_strs.len()
        || !terminals_ok
        || !expected_terminals.iter().all(|s| state_set.contains(s))
        || !claimable_ok
    {
        return Err("invalid canonical worker lifecycle".into());
    }

    let exit_receipt = document
        .get("conversationExecutionExit")
        .and_then(Value::as_object)
        .ok_or_else(|| "invalid conversation execution exit contract".to_string())?;
    if exit_receipt.get("format").and_then(Value::as_str)
        != Some("tofu.conversation-worker-exit/v1")
        || exit_receipt.get("metadataKey").and_then(Value::as_str) != Some("conversationWorkerExit")
        || exit_receipt.get("proofs") != Some(&json!(["joined", "process_dead"]))
        || exit_receipt.get("settlements") != Some(&json!(["confirmed", "unknown"]))
    {
        return Err("invalid conversation execution exit contract".into());
    }

    let witness = document
        .get("conversationExecutionWitness")
        .and_then(Value::as_object)
        .ok_or_else(|| "invalid conversation execution witness contract".to_string())?;
    if witness.get("format").and_then(Value::as_str)
        != Some("tofu.conversation-worker-execution/v1")
        || witness.get("configKey").and_then(Value::as_str) != Some("_conversationWorkerExecution")
        || witness.get("processField").and_then(Value::as_str) != Some("worker_process")
        || witness.get("processFields")
            != Some(&json!(["host", "boot", "pid_namespace", "pid", "started"]))
    {
        return Err("invalid conversation execution witness contract".into());
    }

    let lease = document
        .get("leaseAuthority")
        .and_then(Value::as_object)
        .ok_or_else(|| "invalid worker lease authority contract".to_string())?;
    let lease_strings_ok = ["clock", "lifetime", "callerTime", "restart", "legacy"]
        .iter()
        .all(|key| {
            lease
                .get(*key)
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
        });
    if lease.get("leaseIndexMarker").and_then(Value::as_i64) != Some(255)
        || lease.get("epochCharacters").and_then(Value::as_i64) != Some(32)
        || lease.get("epochRangesPerKind").and_then(Value::as_i64) != Some(4)
        || !lease_strings_ok
    {
        return Err("invalid worker lease authority contract".into());
    }

    let server = lease
        .get("serverClock")
        .and_then(Value::as_object)
        .ok_or_else(|| "invalid shared server worker clock contract".to_string())?;
    if lease
        .get("maximumLeaseMilliseconds")
        .and_then(Value::as_i64)
        != Some(300_000)
        || server.get("format").and_then(Value::as_str) != Some("tofu.worker-lease-clock/v1")
        || server.get("minimumPostgresMajor").and_then(Value::as_i64) != Some(17)
        || server.get("maximumStateBytes").and_then(Value::as_i64) != Some(128)
        || server.get("fields") != Some(&json!(["format", "epoch", "nowMs", "utcMs", "stateBytes"]))
        || lease
            .get("eligibilityClock")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
    {
        return Err("invalid shared server worker clock contract".into());
    }
    Ok(())
}

pub(super) fn validate_automation_runtime(automation: &Value) -> Result<(), String> {
    let root = object(automation, AUTOMATION_CONTRACT)?;
    let runtime = object(field(root, "x-runtime", AUTOMATION_CONTRACT)?, "x-runtime")?;
    for key in [
        "terminalRunStates",
        "activeEffectStepStates",
        "cancellablePendingStepStates",
    ] {
        let values = runtime
            .get(key)
            .and_then(Value::as_array)
            .filter(|items| !items.is_empty())
            .ok_or_else(|| "Invalid automation lifecycle vocabulary".to_string())?;
        let mut seen = HashSet::new();
        for item in values {
            let text = item
                .as_str()
                .filter(|s| is_identifier(s))
                .ok_or_else(|| "Invalid automation lifecycle vocabulary".to_string())?;
            if !seen.insert(text) {
                return Err("Invalid automation lifecycle vocabulary".into());
            }
        }
    }
    Ok(())
}

pub(super) fn validate_search(search: &Value) -> Result<(), String> {
    let root = object(search, SEARCH_CONTRACT)?;
    if root.get("format").and_then(Value::as_str) != Some("tofu.conversation-search.v2") {
        return Err("conversation search contract format differs".into());
    }
    let native = object(
        field(root, "nativeProjection", SEARCH_CONTRACT)?,
        "nativeProjection",
    )?;
    let limits = object(field(root, "limits", SEARCH_CONTRACT)?, "limits")?;
    let candidate_scan_page = limits
        .get("candidateScanPage")
        .and_then(Value::as_i64)
        .ok_or_else(|| "invalid native search header batch".to_string())?;
    let header_scan_batch = native
        .get("headerScanBatch")
        .and_then(Value::as_i64)
        .filter(|v| *v >= 1 && *v <= candidate_scan_page)
        .ok_or_else(|| "invalid native search header batch".to_string())?;
    let _ = header_scan_batch;
    if native.get("formatVersion").and_then(Value::as_i64) != Some(7)
        || native.get("invalidationTokenBytes").and_then(Value::as_i64) != Some(16)
        || native
            .get("legacyInvalidationTokenBytes")
            .and_then(Value::as_i64)
            != Some(8)
    {
        return Err("native search projection encoding differs".into());
    }
    if let Some(vg_val) = native.get("volumeGuard") {
        if !vg_val.is_null() {
            let vg = object(vg_val, "nativeProjection.volumeGuard")?;
            for (_, key) in SEARCH_VOLUME_NAMES {
                if positive_i64(field(vg, key, "volumeGuard")?).is_none() {
                    return Err(format!(
                        "invalid conversation search volume geometry: {key}"
                    ));
                }
            }
        }
    }
    for (_, key) in SEARCH_LIMIT_NAMES {
        if positive_i64(field(limits, key, "limits")?).is_none() {
            return Err(format!("invalid conversation search bound: {key}"));
        }
    }
    Ok(())
}

pub(super) const PAPER_SCHEMA_NAMES: [&str; 10] = [
    "PaperBuildReceiptV1",
    "PaperBuildArtifactV1",
    "PaperBuildDiagnosticV1",
    "PaperDocumentV1",
    "PaperLocalDocumentV1",
    "PaperOverleafDocumentV1",
    "PaperStoredSourceV1",
    "PaperResearchSourceV1",
    "PaperReadingStateV1",
    "PaperReadingStateRequestV1",
];

pub(super) const PAPER_CERTIFIED_LIMITS: [(&str, i64); 8] = [
    ("retained_chunk_bytes", 262_144),
    ("retained_receipt_bytes", 262_144),
    ("retained_upload_seconds", 300),
    ("retained_gc_chunks", 32),
    ("retained_gc_scan_rows", 128),
    ("viewer_lease_seconds", 240),
    ("document_request_seconds", 3600),
    ("reading_state_bytes", 1024),
];

pub(super) fn check_paper_schema(
    schema: &Value,
    definitions: &Map<String, Value>,
    path: &[&str],
) -> Result<(), String> {
    const KEYWORDS: [&str; 18] = [
        "type",
        "required",
        "properties",
        "additionalProperties",
        "enum",
        "const",
        "minimum",
        "maximum",
        "maxLength",
        "minLength",
        "maxItems",
        "items",
        "$ref",
        "anyOf",
        "allOf",
        "if",
        "then",
        "pattern",
    ];
    const PATTERNS: [&str; 4] = [
        "^[0-9a-f]{24}$",
        "^[0-9a-f]{32}$",
        "^[0-9a-f]{64}$",
        "^[a-zA-Z0-9_-]{1,128}$",
    ];
    const ALLOWED_TYPES: [&str; 7] = [
        "object", "string", "integer", "number", "boolean", "null", "array",
    ];

    let Some(map) = schema.as_object() else {
        return Err("native retained receipt schema vocabulary changed".into());
    };
    if path.len() > 16 || map.keys().any(|k| !KEYWORDS.contains(&k.as_str())) {
        return Err("native retained receipt schema vocabulary changed".into());
    }
    if let Some(pat) = map.get("pattern") {
        if pat.as_str().is_none_or(|s| !PATTERNS.contains(&s)) {
            return Err("native retained receipt pattern changed".into());
        }
    }
    if let Some(additional) = map.get("additionalProperties") {
        if additional != &Value::Bool(false) {
            return Err("native retained receipt must reject unknown properties".into());
        }
    }
    if let Some(type_val) = map.get("type") {
        let valid = match type_val {
            Value::String(s) => ALLOWED_TYPES.contains(&s.as_str()),
            Value::Array(items) => {
                !items.is_empty()
                    && items
                        .iter()
                        .all(|item| item.as_str().is_some_and(|s| ALLOWED_TYPES.contains(&s)))
            }
            _ => false,
        };
        if !valid {
            return Err("native retained receipt type changed".into());
        }
    }
    if let Some(ref_val) = map.get("$ref") {
        let raw = ref_val
            .as_str()
            .ok_or_else(|| "native retained receipt reference changed".to_string())?;
        let name = raw.strip_prefix("#/$defs/").unwrap_or(raw);
        let Some(target) = definitions.get(name) else {
            return Err("native retained receipt reference changed".into());
        };
        if path.contains(&name) {
            return Err("native retained receipt reference changed".into());
        }
        let mut next_path = path.to_vec();
        next_path.push(name);
        check_paper_schema(target, definitions, &next_path)?;
    }
    if let Some(props) = map.get("properties").and_then(Value::as_object) {
        let mut next_path = path.to_vec();
        next_path.push("property");
        for child in props.values() {
            check_paper_schema(child, definitions, &next_path)?;
        }
    }
    for key in ["items", "if", "then"] {
        if let Some(child) = map.get(key) {
            let mut next_path = path.to_vec();
            next_path.push(key);
            check_paper_schema(child, definitions, &next_path)?;
        }
    }
    for key in ["anyOf", "allOf"] {
        if let Some(items) = map.get(key).and_then(Value::as_array) {
            let mut next_path = path.to_vec();
            next_path.push(key);
            for child in items {
                check_paper_schema(child, definitions, &next_path)?;
            }
        }
    }
    Ok(())
}

pub(super) fn validate_paper(paper: &Value, ir: &Value) -> Result<(), String> {
    let paper_obj = object(paper, PAPER_CONTRACT)?;
    let defs = object(field(paper_obj, "$defs", PAPER_CONTRACT)?, "$defs")?;
    let mut definitions = Map::with_capacity(PAPER_SCHEMA_NAMES.len());
    for name in PAPER_SCHEMA_NAMES {
        definitions.insert(name.to_string(), field(defs, name, "$defs")?.clone());
    }
    for (name, schema) in &definitions {
        check_paper_schema(schema, &definitions, &[name.as_str()])?;
    }
    let limits = object(
        field(paper_obj, "x-resource-limits", PAPER_CONTRACT)?,
        "x-resource-limits",
    )?;
    for (key, expected) in PAPER_CERTIFIED_LIMITS {
        if limits.get(key).and_then(Value::as_i64) != Some(expected) {
            return Err("native retained artifact resource bounds changed".into());
        }
    }
    let ir_obj = object(ir, CONTRACT)?;
    let policy = object(
        field(ir_obj, "retainedPaperArtifacts", CONTRACT)?,
        "retainedPaperArtifacts",
    )?;
    if policy.get("chunkAdmission").and_then(Value::as_str)
        != Some("strict-base64-once;immutable-canonical-data-and-digest;literal-budget-from-bounded-fields;no-validation-reserialization")
    {
        return Err("native retained artifact admission contract changed".into());
    }
    if policy.get("budgetNamespace").and_then(Value::as_str) != Some("paper_build_budget") {
        return Err("native retained artifact budget namespace changed".into());
    }
    let expected_saved = json!({
        "contract": "paper_build_v1.schema.json",
        "budgetNamespace": "paper_document_budget",
        "budgetScope": "tenant-shared-usage-accounting;no-count-admission",
        "physicalDocuments": "storage_records;owner-bound-versioned-document-and-blob",
        "identity": "opaque-64-hex;python-canonical-source-binding-sha256",
        "publication": "requested-generation-first-terminal-receipt-and-retained-pin-in-one-authority-transaction",
        "reading": "revision-CAS;writer-base-revision-and-monotonic-sequence",
        "reclamation": "explicit-owner-lifecycle;never-delete-user-state",
        "maximumDocumentJSONBytes": 65536,
        "budgetAdmission": "only-transactions-containing-saved-document-IR"
    });
    if ir_obj.get("savedPaperDocuments") != Some(&expected_saved) {
        return Err("native saved paper document policy changed".into());
    }
    Ok(())
}
