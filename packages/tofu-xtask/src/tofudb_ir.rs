//! `contracts/tofudb_ir_v1.json` (+ `storage_operations_v1.json`,
//! `conversation_search_v2.json`, `worker_job_lifecycle_v1.json`,
//! `paper_build_v1.schema.json`, `automation_v1.schema.json`,
//! `automation_storage_v1.schema.json`, `automation_actions_v1.json`,
//! `automation_skill_sources_v1.json`)
//! -> Rust and C storage contract artefacts:
//!
//! - `packages/tofu-db/src/generated_paper_build.rs`
//! - `packages/tofu-db/src/generated_tofudb_ir.rs`
//! - `packages/tofu-db/src/generated_conversation_search.rs`
//! - `lib/storage_authority_sql/native_worker_clock/generated_clock_contract.h`
//!
//! Output bytes, `@generated` headers included, are part of `tofu-db`'s source
//! digest, so header text is preserved for stability.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;

use serde_json::{json, Map, Value};

use crate::json::{array, field, integer, object, string, Object};
use crate::output::{self, Output};
use crate::yaml_json::python_json_compact_sorted;

pub const CONTRACT: &str = "contracts/tofudb_ir_v1.json";
pub const CATALOG_CONTRACT: &str = "contracts/storage_operations_v1.json";
pub const SEARCH_CONTRACT: &str = "contracts/conversation_search_v2.json";
pub const WORKER_CONTRACT: &str = "contracts/worker_job_lifecycle_v1.json";
pub const PAPER_CONTRACT: &str = "contracts/paper_build_v1.schema.json";
pub const AUTOMATION_CONTRACT: &str = "contracts/automation_v1.schema.json";
pub const AUTOMATION_STORAGE_CONTRACT: &str = "contracts/automation_storage_v1.schema.json";
pub const AUTOMATION_ACTIONS_CONTRACT: &str = "contracts/automation_actions_v1.json";
pub const AUTOMATION_SKILL_SOURCES_CONTRACT: &str = "contracts/automation_skill_sources_v1.json";

pub const PAPER_OUTPUT: &str = "packages/tofu-db/src/generated_paper_build.rs";
pub const IR_OUTPUT: &str = "packages/tofu-db/src/generated_tofudb_ir.rs";
pub const SEARCH_OUTPUT: &str = "packages/tofu-db/src/generated_conversation_search.rs";
pub const CLOCK_OUTPUT: &str =
    "lib/storage_authority_sql/native_worker_clock/generated_clock_contract.h";

const RECEIPT_NAMES: [(&str, &str); 2] = [
    (
        "RECEIPT_COMPRESSION_THRESHOLD_BYTES",
        "compressionThresholdBytes",
    ),
    ("MAX_INLINE_RECEIPT_BYTES", "maximumInlineBytes"),
];

pub struct LoadedContracts {
    ir: Value,
    catalog: Value,
    search: Value,
    worker: Value,
    paper: Value,
    automation: Value,
    automation_storage: Value,
    automation_actions: Value,
    automation_skill_sources: Value,
}

fn is_identifier(text: &str) -> bool {
    let mut chars = text.chars();
    match chars.next() {
        Some(c) if c == '_' || c.is_alphabetic() => {}
        _ => return false,
    }
    chars.all(|c| c == '_' || c.is_alphanumeric())
}

fn positive_i64(value: &Value) -> Option<i64> {
    value.as_i64().filter(|n| *n > 0)
}

fn read_json_file(root: &Path, relative: &str) -> Result<Value, String> {
    let text =
        fs::read_to_string(root.join(relative)).map_err(|error| format!("{relative}: {error}"))?;
    serde_json::from_str(&text).map_err(|error| format!("{relative}: {error}"))
}

pub fn load_from_dir(root: &Path) -> Result<LoadedContracts, String> {
    let loaded = LoadedContracts {
        ir: read_json_file(root, CONTRACT)?,
        catalog: read_json_file(root, CATALOG_CONTRACT)?,
        search: read_json_file(root, SEARCH_CONTRACT)?,
        worker: read_json_file(root, WORKER_CONTRACT)?,
        paper: read_json_file(root, PAPER_CONTRACT)?,
        automation: read_json_file(root, AUTOMATION_CONTRACT)?,
        automation_storage: read_json_file(root, AUTOMATION_STORAGE_CONTRACT)?,
        automation_actions: read_json_file(root, AUTOMATION_ACTIONS_CONTRACT)?,
        automation_skill_sources: read_json_file(root, AUTOMATION_SKILL_SOURCES_CONTRACT)?,
    };
    validate_all(&loaded)?;
    Ok(loaded)
}

fn validate_all(loaded: &LoadedContracts) -> Result<(), String> {
    validate_ir(&loaded.ir, &loaded.catalog)?;
    validate_worker(&loaded.worker)?;
    validate_automation_runtime(&loaded.automation)?;
    validate_search(&loaded.search)?;
    validate_paper(&loaded.paper, &loaded.ir)?;
    Ok(())
}

fn validate_ir(ir: &Value, catalog: &Value) -> Result<(), String> {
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
    let max_inline = receipts["maximumInlineBytes"].as_i64().unwrap();
    let comp_thresh = receipts["compressionThresholdBytes"].as_i64().unwrap();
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
        .filter(|items| items.len() == 39)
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

fn validate_worker(worker: &Value) -> Result<(), String> {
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

fn validate_automation_runtime(automation: &Value) -> Result<(), String> {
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

fn validate_search(search: &Value) -> Result<(), String> {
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

const PAPER_SCHEMA_NAMES: [&str; 10] = [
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

const PAPER_CERTIFIED_LIMITS: [(&str, i64); 8] = [
    ("retained_chunk_bytes", 262_144),
    ("retained_receipt_bytes", 262_144),
    ("retained_upload_seconds", 300),
    ("retained_gc_chunks", 32),
    ("retained_gc_scan_rows", 128),
    ("viewer_lease_seconds", 240),
    ("document_request_seconds", 3600),
    ("reading_state_bytes", 1024),
];

fn check_paper_schema(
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

fn validate_paper(paper: &Value, ir: &Value) -> Result<(), String> {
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

fn index_tables(tables: &[Value]) -> Result<HashMap<&str, &Object>, String> {
    let mut map = HashMap::with_capacity(tables.len());
    for entry in tables {
        let obj = object(entry, "logicalTables entry")?;
        let name = string(field(obj, "name", "logicalTables entry")?, "table.name")?;
        map.insert(name, obj);
    }
    Ok(map)
}

fn table_ref<'a>(tables: &HashMap<&'a str, &'a Object>, name: &str) -> Result<&'a Object, String> {
    tables
        .get(name)
        .copied()
        .ok_or_else(|| format!("logicalTables missing {name:?}"))
}

fn json_str(value: &str) -> Result<String, String> {
    serde_json::to_string(value).map_err(|error| format!("encode string literal: {error}"))
}

fn push_str(lines: &mut Vec<String>, name: &str, obj: &Object, key: &str) -> Result<(), String> {
    let val = string(field(obj, key, name)?, name)?;
    lines.push(format!("pub const {name}: &str = {};", json_str(val)?));
    Ok(())
}

fn push_int(
    lines: &mut Vec<String>,
    name: &str,
    rust_ty: &str,
    obj: &Object,
    key: &str,
) -> Result<(), String> {
    let num = integer(field(obj, key, name)?, name)?;
    lines.push(format!("pub const {name}: {rust_ty} = {num};"));
    Ok(())
}

fn push_f64_int(
    lines: &mut Vec<String>,
    name: &str,
    obj: &Object,
    key: &str,
) -> Result<(), String> {
    let num = integer(field(obj, key, name)?, name)?;
    lines.push(format!("pub const {name}: f64 = {num}.0;"));
    Ok(())
}

fn push_str_slice(lines: &mut Vec<String>, name: &str, values: &[Value]) -> Result<(), String> {
    let mut items = Vec::with_capacity(values.len());
    for v in values {
        items.push(json_str(string(v, name)?)?);
    }
    lines.push(format!(
        "pub const {name}: &[&str] = &[{}];",
        items.join(", ")
    ));
    Ok(())
}

pub fn render_clock(loaded: &LoadedContracts) -> Result<String, String> {
    let document = object(&loaded.ir, CONTRACT)?;
    let tables = index_tables(array(
        field(document, "logicalTables", CONTRACT)?,
        "logicalTables",
    )?)?;
    let job_table = table_ref(&tables, "storage_worker_jobs")?;
    let worker = object(&loaded.worker, WORKER_CONTRACT)?;
    let lease = object(
        field(worker, "leaseAuthority", WORKER_CONTRACT)?,
        "leaseAuthority",
    )?;
    let server_clock = object(
        field(lease, "serverClock", "leaseAuthority")?,
        "serverClock",
    )?;

    let maximum_clock = field(job_table, "maximumClockMilliseconds", "storage_worker_jobs")?
        .as_i64()
        .ok_or_else(|| "maximumClockMilliseconds must be an integer".to_string())?;
    let maximum_lease = field(lease, "maximumLeaseMilliseconds", "leaseAuthority")?
        .as_i64()
        .ok_or_else(|| "maximumLeaseMilliseconds must be an integer".to_string())?;
    let maximum_now = maximum_clock - maximum_lease;
    let epoch_chars = field(lease, "epochCharacters", "leaseAuthority")?
        .as_i64()
        .ok_or_else(|| "epochCharacters must be an integer".to_string())?;
    let min_pg_major = field(server_clock, "minimumPostgresMajor", "serverClock")?
        .as_i64()
        .ok_or_else(|| "minimumPostgresMajor must be an integer".to_string())?;

    let clock_format = json_str(string(
        field(server_clock, "format", "serverClock")?,
        "format",
    )?)?;
    let max_state_bytes = integer(
        field(server_clock, "maximumStateBytes", "serverClock")?,
        "maximumStateBytes",
    )?;
    Ok(format!(
        "/* Generated by tofu-xtask contracts (packages/tofu-xtask); do not edit. */\n\
         #ifndef TOFU_WORKER_CLOCK_CONTRACT_H\n\
         #define TOFU_WORKER_CLOCK_CONTRACT_H\n\
         #define TOFU_WORKER_CLOCK_FORMAT {clock_format}\n\
         #define TOFU_WORKER_CLOCK_MIN_PG_VERSION {}\n\
         #define TOFU_WORKER_CLOCK_MAX_STATE_BYTES {max_state_bytes}\n\
         #define TOFU_WORKER_CLOCK_MAX_MS UINT64CONST({maximum_now})\n\
         #define TOFU_WORKER_CLOCK_EPOCH_BYTES {}\n\
         #endif\n",
        min_pg_major * 10_000,
        epoch_chars / 2,
    ))
}

const SEARCH_VOLUME_NAMES: [(&str, &str); 7] = [
    ("SEARCH_VOLUME_BYTES_RESERVE_DIVISOR", "bytesReserveDivisor"),
    ("SEARCH_VOLUME_MINIMUM_BYTES_RESERVE", "minimumBytesReserve"),
    ("SEARCH_VOLUME_MAXIMUM_BYTES_RESERVE", "maximumBytesReserve"),
    (
        "SEARCH_VOLUME_INODES_RESERVE_DIVISOR",
        "inodesReserveDivisor",
    ),
    (
        "SEARCH_VOLUME_MINIMUM_INODES_RESERVE",
        "minimumInodesReserve",
    ),
    (
        "SEARCH_VOLUME_MAXIMUM_INODES_RESERVE",
        "maximumInodesReserve",
    ),
    (
        "SEARCH_VOLUME_MAXIMUM_RESERVE_FRACTION_DIVISOR",
        "maximumReserveFractionDivisor",
    ),
];

const SEARCH_LIMIT_NAMES: [(&str, &str); 11] = [
    ("QUERY_CHARACTERS", "queryCharacters"),
    ("QUERY_TERMS", "queryTerms"),
    ("CURSOR_BYTES", "cursorBytes"),
    ("MAX_PAGE_RESULTS", "maximumPageResults"),
    ("CANDIDATE_SCAN_PAGE", "candidateScanPage"),
    ("CHUNK_SCAN_PAGE", "chunkScanPage"),
    ("CHUNK_SCAN_BATCH", "chunkScanBatch"),
    ("CHUNK_CHARACTERS", "chunkCharacters"),
    ("CHUNK_OVERLAP_CHARACTERS", "chunkOverlapCharacters"),
    ("SOURCE_PAGE_ROWS", "sourcePageRows"),
    ("SOURCE_PAGE_BYTES", "sourcePageBytes"),
];

pub fn render_search(loaded: &LoadedContracts) -> Result<String, String> {
    let root = object(&loaded.search, SEARCH_CONTRACT)?;
    let native = object(
        field(root, "nativeProjection", SEARCH_CONTRACT)?,
        "nativeProjection",
    )?;
    let limits = object(field(root, "limits", SEARCH_CONTRACT)?, "limits")?;
    let mut lines = vec![
        "//! @generated by tofu-xtask contracts (packages/tofu-xtask); do not edit.".to_string(),
        "//! Source: contracts/conversation_search_v2.json.".to_string(),
        String::new(),
    ];
    push_int(
        &mut lines,
        "PROJECTION_FORMAT_VERSION",
        "u8",
        native,
        "formatVersion",
    )?;
    push_int(
        &mut lines,
        "HEADER_SCAN_BATCH",
        "usize",
        native,
        "headerScanBatch",
    )?;
    push_int(
        &mut lines,
        "DIRTY_TOKEN_BYTES",
        "usize",
        native,
        "invalidationTokenBytes",
    )?;
    push_int(
        &mut lines,
        "LEGACY_DIRTY_TOKEN_BYTES",
        "usize",
        native,
        "legacyInvalidationTokenBytes",
    )?;
    if let Some(vg_val) = native.get("volumeGuard") {
        if !vg_val.is_null() {
            let vg = object(vg_val, "volumeGuard")?;
            for (name, key) in SEARCH_VOLUME_NAMES {
                push_int(&mut lines, name, "u64", vg, key)?;
            }
        }
    }
    for (name, key) in SEARCH_LIMIT_NAMES {
        push_int(&mut lines, name, "usize", limits, key)?;
    }
    Ok(lines.join("\n") + "\n")
}

pub fn render_paper(loaded: &LoadedContracts) -> Result<String, String> {
    let paper_obj = object(&loaded.paper, PAPER_CONTRACT)?;
    let defs = object(field(paper_obj, "$defs", PAPER_CONTRACT)?, "$defs")?;
    let mut definitions = Map::with_capacity(PAPER_SCHEMA_NAMES.len());
    for name in PAPER_SCHEMA_NAMES {
        definitions.insert(name.to_string(), field(defs, name, "$defs")?.clone());
    }
    let mut lines = vec![
        "//! @generated by tofu-xtask contracts (packages/tofu-xtask); do not edit.".to_string(),
        "//! Source: contracts/paper_build_v1.schema.json and tofudb_ir_v1.json.".to_string(),
        String::new(),
    ];
    for (name, value) in PAPER_CERTIFIED_LIMITS {
        lines.push(format!(
            "pub const {}: usize = {value};",
            name.to_ascii_uppercase()
        ));
    }
    lines.push("pub const BUDGET_NAMESPACE: &str = \"paper_build_budget\";".to_string());
    lines
        .push("pub const DOCUMENT_BUDGET_NAMESPACE: &str = \"paper_document_budget\";".to_string());
    lines.push("pub const DOCUMENT_MAX_JSON_BYTES: usize = 65536;".to_string());
    let mut wrapper = Map::with_capacity(1);
    wrapper.insert("$defs".to_string(), Value::Object(definitions));
    let encoded = serde_json::to_string(&Value::Object(wrapper))
        .map_err(|error| format!("encode paper receipt schema: {error}"))?;
    lines.push(format!(
        "pub const RECEIPT_SCHEMA: &str = r####\"{encoded}\"####;"
    ));
    Ok(lines.join("\n") + "\n")
}

pub fn render_native_ir(loaded: &LoadedContracts) -> Result<String, String> {
    let document = object(&loaded.ir, CONTRACT)?;
    let tables = index_tables(array(
        field(document, "logicalTables", CONTRACT)?,
        "logicalTables",
    )?)?;
    let mut lines = Vec::with_capacity(600);
    render_engine(document, &tables, &mut lines)?;
    render_identity(&tables, &mut lines)?;
    render_services(&tables, &mut lines)?;
    render_content(&tables, &mut lines)?;
    render_execution(loaded, &tables, &mut lines)?;
    render_migration_suffix(document, &mut lines)?;
    Ok(lines.join("\n") + "\n")
}

fn render_engine(
    document: &Object,
    tables: &HashMap<&str, &Object>,
    lines: &mut Vec<String>,
) -> Result<(), String> {
    let receipts = object(
        field(document, "commandReceipts", CONTRACT)?,
        "commandReceipts",
    )?;
    let event_format = object(field(document, "eventFormat", CONTRACT)?, "eventFormat")?;
    let bounds = object(field(document, "bounds", CONTRACT)?, "bounds")?;
    let physical_bounds = object(
        field(document, "physicalBounds", CONTRACT)?,
        "physicalBounds",
    )?;
    let persistent_snapshots = object(
        field(document, "persistentSnapshots", CONTRACT)?,
        "persistentSnapshots",
    )?;
    let maintenance_scheduler = object(
        field(document, "maintenanceScheduler", CONTRACT)?,
        "maintenanceScheduler",
    )?;
    let page_packing = object(
        field(document, "entityPagePacking", CONTRACT)?,
        "entityPagePacking",
    )?;
    let page_codec = object(
        field(document, "entityPageCodec", CONTRACT)?,
        "entityPageCodec",
    )?;
    let wal_rotation = object(
        field(document, "activeWalRotation", CONTRACT)?,
        "activeWalRotation",
    )?;
    let search_projection = object(
        field(document, "searchProjection", CONTRACT)?,
        "searchProjection",
    )?;
    let fs_cert = object(
        field(document, "filesystemCertification", CONTRACT)?,
        "filesystemCertification",
    )?;
    let cert_matrix = object(
        field(fs_cert, "matrix", "filesystemCertification")?,
        "matrix",
    )?;
    let resource_gate = object(
        field(fs_cert, "resourceGate", "filesystemCertification")?,
        "resourceGate",
    )?;
    let block_payload_cache = object(
        field(document, "blockPayloadReadCache", CONTRACT)?,
        "blockPayloadReadCache",
    )?;
    let payload_read_cache = object(
        field(document, "payloadSegmentReadCache", CONTRACT)?,
        "payloadSegmentReadCache",
    )?;
    let authority_gc = object(
        field(document, "authorityGarbageCollection", CONTRACT)?,
        "authorityGarbageCollection",
    )?;
    let records = table_ref(tables, "storage_records")?;

    lines.push(
        "//! @generated by tofu-xtask contracts (packages/tofu-xtask); do not edit.".to_string(),
    );
    lines.push(String::new());
    for (name, key) in RECEIPT_NAMES {
        push_int(lines, name, "usize", receipts, key)?;
    }
    push_str(
        lines,
        "COMMAND_RECEIPT_RETENTION_INDEX_NAMESPACE",
        receipts,
        "retentionIndexNamespace",
    )?;
    push_int(
        lines,
        "SCHEMA_IR_VERSION",
        "u32",
        document,
        "schemaIrVersion",
    )?;
    push_int(
        lines,
        "TRANSACTION_IR_VERSION",
        "u32",
        document,
        "transactionIrVersion",
    )?;
    push_int(
        lines,
        "EVENT_FORMAT_VERSION",
        "u32",
        event_format,
        "version",
    )?;
    push_int(
        lines,
        "MIN_SEARCH_PROJECTION_BYTES",
        "u64",
        search_projection,
        "minimumBytesPerOwner",
    )?;
    push_int(
        lines,
        "MAX_SEARCH_PROJECTION_BYTES",
        "u64",
        search_projection,
        "maximumBytesPerOwner",
    )?;
    push_int(
        lines,
        "SEARCH_PROJECTION_VOLUME_FREE_PERCENT",
        "u64",
        search_projection,
        "observedVolumeFreePercent",
    )?;
    push_int(
        lines,
        "MAX_LEGACY_DOCUMENT_BYTES",
        "usize",
        bounds,
        "maximumLegacyDocumentBytes",
    )?;
    push_int(
        lines,
        "MAX_TASK_RESULT_DOCUMENT_BYTES",
        "usize",
        records,
        "taskResultMaximumBytes",
    )?;
    for (name, key) in [
        (
            "TASK_RESULT_DOCUMENT_NAMESPACE",
            "taskResultPhysicalNamespace",
        ),
        ("TASK_RESULT_HEADER_NAMESPACE", "taskResultHeaderNamespace"),
        ("TASK_RESULT_REPLAY_NAMESPACE", "taskResultReplayNamespace"),
        (
            "TASK_RESULT_SUMMARY_NAMESPACE",
            "taskResultSummaryNamespace",
        ),
        ("TASK_RESULT_LIVE_NAMESPACE", "taskResultLiveNamespace"),
        (
            "TASK_RESULT_COST_EXPERIMENT_NAMESPACE",
            "taskResultCostExperimentNamespace",
        ),
    ] {
        push_str(lines, name, records, key)?;
    }
    for (name, key) in [
        (
            "MAX_TASK_RESULT_SUMMARY_ROWS",
            "taskResultMaximumSummaryRows",
        ),
        (
            "MAX_TASK_RESULT_SUMMARY_SCAN_ROWS",
            "taskResultMaximumSummaryScanRows",
        ),
        ("TASK_RESULT_SUMMARY_PAGE_ROWS", "taskResultSummaryPageRows"),
        (
            "MAX_TASK_RESULT_RECOVERY_ROWS",
            "taskResultMaximumRecoveryRows",
        ),
        (
            "MAX_TASK_RESULT_RECOVERY_SCAN_ROWS",
            "taskResultMaximumRecoveryScanRows",
        ),
        (
            "MAX_TASK_RESULT_COST_EXPERIMENT_ROWS",
            "taskResultMaximumCostExperimentRows",
        ),
        (
            "MAX_TASK_RESULT_COST_EXPERIMENT_SCAN_ROWS",
            "taskResultMaximumCostExperimentScanRows",
        ),
    ] {
        push_int(lines, name, "usize", records, key)?;
    }
    push_str(
        lines,
        "TASK_RESULT_CHECKPOINT_GUARD_CONTRACT",
        records,
        "taskResultCheckpointGuardContract",
    )?;
    push_str(
        lines,
        "TASK_RESULT_CACHE_SETTINGS_CONTRACT",
        records,
        "taskResultCacheSettingsContract",
    )?;
    push_int(
        lines,
        "MAX_TASK_RESULT_CACHE_FACT",
        "u64",
        records,
        "taskResultCacheFactMaximum",
    )?;
    push_int(
        lines,
        "MAX_TASK_RESULT_CACHE_BASELINE_BYTES",
        "usize",
        records,
        "taskResultCacheBaselineMaximumBytes",
    )?;
    for (name, ty, key) in [
        (
            "ACTIVE_LOG_CHECKPOINT_BYTES",
            "u64",
            "synchronousCheckpointBytes",
        ),
        ("ACTIVE_LOG_ROTATE_BYTES", "u64", "softThresholdBytes"),
        (
            "WAL_RECOVERY_READ_BUFFER_BYTES",
            "usize",
            "recoveryReadBufferBytes",
        ),
        (
            "MAX_CHECKPOINT_MATERIALIZE_BATCH_BYTES",
            "u64",
            "foregroundMaterializeTargetBytes",
        ),
        (
            "HISTORY_PREPARATION_TARGET_BYTES",
            "usize",
            "historyPreparationTargetBytes",
        ),
        (
            "MAX_HISTORY_PREPARATION_BYTES",
            "usize",
            "maximumHistoryPreparationBytes",
        ),
        (
            "BACKGROUND_PACK_WAIT_ROUND_MILLISECONDS",
            "u64",
            "backgroundWaitRoundMilliseconds",
        ),
        (
            "BACKGROUND_PACK_DEFAULT_WAIT_ROUNDS",
            "u32",
            "maximumBackgroundWaitRounds",
        ),
    ] {
        push_int(lines, name, ty, wal_rotation, key)?;
    }
    push_int(
        lines,
        "ENTITY_PAGE_TARGET_BYTES",
        "usize",
        page_packing,
        "targetBytes",
    )?;
    push_int(
        lines,
        "MAX_ENTITY_PAGE_BYTES",
        "usize",
        page_packing,
        "maximumBytes",
    )?;
    push_int(
        lines,
        "ENTITY_PAGE_WRITE_VERSION",
        "u32",
        page_codec,
        "writeVersion",
    )?;
    push_int(
        lines,
        "MAX_ENTITY_PAGE_EXPANDED_BYTES",
        "usize",
        page_codec,
        "maximumExpandedBytes",
    )?;
    push_int(
        lines,
        "MIN_ENTITY_INTERNAL_SPLIT_CHILDREN",
        "usize",
        page_packing,
        "minimumChildrenPerSplitPage",
    )?;
    for (name, key) in [
        ("MAX_ENTITY_KEY_BYTES", "maximumEntityKeyBytes"),
        (
            "MAX_ENTITY_INLINE_VALUE_BYTES",
            "maximumEntityInlineValueBytes",
        ),
        ("MAX_ENTITY_RANGE_ROWS", "maximumEntityRangeRows"),
        (
            "MAX_ENTITY_REACHABILITY_PAGES",
            "maximumEntityReachabilityPages",
        ),
        (
            "MAX_ENTITY_REACHABILITY_FRONTIER",
            "maximumEntityReachabilityFrontier",
        ),
        ("MAX_ENTITY_RETIRED_RANGES", "maximumEntityRetiredRanges"),
        (
            "MAX_ENTITY_ROOT_RANGE_MOUNTS",
            "maximumEntityRootRangeMounts",
        ),
        (
            "MAX_ENTITY_MOUNT_CONSOLIDATION_ROWS",
            "maximumEntityMountConsolidationRows",
        ),
        (
            "MAX_ENTITY_MOUNT_CONSOLIDATION_BYTES",
            "maximumEntityMountConsolidationBytes",
        ),
        ("MAX_STREAM_EVENT_BYTES", "maximumStreamEventBytes"),
        ("MAX_STREAM_READ_EVENTS", "maximumStreamReadEvents"),
        ("MAX_STREAM_READ_BYTES", "maximumStreamReadBytes"),
    ] {
        push_int(lines, name, "usize", physical_bounds, key)?;
    }
    push_str(
        lines,
        "PERSISTENT_ENTITY_ROOT_PIN_NAMESPACE",
        persistent_snapshots,
        "rootPinNamespace",
    )?;
    push_str(
        lines,
        "PERSISTENT_ENTITY_ROOT_PIN_CATALOG_NAMESPACE",
        persistent_snapshots,
        "catalogNamespace",
    )?;
    for (name, key) in [
        ("MAX_PERSISTENT_ENTITY_ROOT_PINS", "maximumPinsPerAuthority"),
        (
            "MAX_LEGACY_PERSISTENT_ENTITY_ROOT_PINS",
            "maximumLegacyPinsWithoutCatalog",
        ),
        (
            "MAX_PERSISTENT_ENTITY_ROOT_PIN_ID_BYTES",
            "maximumPinIdBytes",
        ),
        (
            "MAX_PERSISTENT_ENTITY_CAPSULE_RANGES",
            "maximumRangesPerCapsule",
        ),
    ] {
        push_int(lines, name, "usize", persistent_snapshots, key)?;
    }
    for (name, ty, key) in [
        ("MAX_MAINTENANCE_WORKERS", "usize", "maximumWorkers"),
        ("MAX_MAINTENANCE_SCOPES", "usize", "maximumScopes"),
        (
            "MAINTENANCE_WORKER_STACK_BYTES",
            "usize",
            "workerStackBytes",
        ),
        (
            "OBSERVED_MAINTENANCE_IDLE_INTERVAL_MILLISECONDS",
            "u64",
            "observedIdleIntervalMilliseconds",
        ),
        (
            "LEAN_MAINTENANCE_IDLE_INTERVAL_MILLISECONDS",
            "u64",
            "leanIdleIntervalMilliseconds",
        ),
        (
            "MAX_MAINTENANCE_IDLE_INTERVAL_MILLISECONDS",
            "u64",
            "maximumIdleIntervalMilliseconds",
        ),
        (
            "OBSERVED_HISTORY_RETAINED_SEGMENTS",
            "usize",
            "observedHistoryRetainedSegments",
        ),
        (
            "LEAN_HISTORY_RETAINED_SEGMENTS",
            "usize",
            "leanHistoryRetainedSegments",
        ),
        (
            "MAX_HISTORY_RETAINED_SEGMENTS",
            "usize",
            "maximumHistoryRetainedSegments",
        ),
        (
            "TOOL_RESULT_PRUNE_ROWS_PER_MAINTENANCE_ROUND",
            "usize",
            "toolResultPruneRowsPerRound",
        ),
        (
            "SEARCH_PROJECTION_BACKFILL_PAGE_ROWS",
            "usize",
            "searchProjectionBackfillPageRows",
        ),
        (
            "SEARCH_PROJECTION_MAXIMUM_DIRTY_CONVERSATIONS",
            "usize",
            "searchProjectionMaximumDirtyConversations",
        ),
        (
            "SEARCH_PROJECTION_MAXIMUM_SOURCE_PAGES",
            "usize",
            "searchProjectionMaximumSourcePagesPerConversation",
        ),
    ] {
        push_int(lines, name, ty, maintenance_scheduler, key)?;
    }
    push_int(
        lines,
        "FILESYSTEM_CERTIFICATION_PAYLOAD_BLOCK_BYTES",
        "usize",
        fs_cert,
        "payloadBlockBytes",
    )?;
    push_int(
        lines,
        "FILESYSTEM_CERTIFICATION_MAXIMUM_RETAINED_ENTRIES",
        "usize",
        fs_cert,
        "maximumRetainedEntries",
    )?;
    push_str(
        lines,
        "FILESYSTEM_CERTIFICATION_MATRIX_FORMAT",
        cert_matrix,
        "format",
    )?;
    push_str(
        lines,
        "FILESYSTEM_CERTIFICATION_MATRIX_COMMAND",
        cert_matrix,
        "operatorCommand",
    )?;
    push_str(
        lines,
        "FILESYSTEM_CERTIFICATION_MATRIX_MOUNT_ENV",
        cert_matrix,
        "mountDirectoryEnvironment",
    )?;
    push_int(
        lines,
        "FILESYSTEM_CERTIFICATION_MATRIX_MAX_TRACE_OPERATIONS",
        "usize",
        cert_matrix,
        "maximumTraceOperations",
    )?;
    push_int(
        lines,
        "FILESYSTEM_CERTIFICATION_MATRIX_MAX_DETAIL_CHARACTERS",
        "usize",
        cert_matrix,
        "maximumDetailCharacters",
    )?;
    push_str(lines, "RESOURCE_GATE_FORMAT", resource_gate, "format")?;
    push_str(
        lines,
        "RESOURCE_GATE_COMMAND",
        resource_gate,
        "operatorCommand",
    )?;
    for (name, ty, key) in [
        ("RESOURCE_GATE_COMMIT_INLINE_OPS", "usize", "inlineCommits"),
        ("RESOURCE_GATE_COMMIT_BLOCK_OPS", "usize", "blockCommits"),
        ("RESOURCE_GATE_BLOCK_BYTES", "usize", "blockBytes"),
        (
            "RESOURCE_GATE_MAX_INLINE_BYTES",
            "usize",
            "maximumInlineBytes",
        ),
        (
            "RESOURCE_GATE_REFERENCE_VOLUME_BYTES",
            "u64",
            "referenceVolumeBytes",
        ),
        (
            "RESOURCE_GATE_REFERENCE_MEMORY_BYTES",
            "u64",
            "referenceMemoryBytes",
        ),
        (
            "RESOURCE_GATE_REFERENCE_PEAK_RSS_BYTES",
            "u64",
            "referencePeakRssBytes",
        ),
        (
            "RESOURCE_GATE_REFERENCE_RETAINED_BYTES",
            "u64",
            "referenceRetainedBytes",
        ),
        (
            "RESOURCE_GATE_REFERENCE_COMMIT_MEAN_MICROS",
            "u64",
            "referenceCommitMeanMicros",
        ),
        (
            "RESOURCE_GATE_REFERENCE_TOTAL_MICROS",
            "u64",
            "referenceTotalMicros",
        ),
    ] {
        push_int(lines, name, ty, resource_gate, key)?;
    }
    push_int(
        lines,
        "BLOCK_PAYLOAD_CACHE_ENTRY_OVERHEAD_BYTES",
        "usize",
        block_payload_cache,
        "entryOverheadBytes",
    )?;
    for (name, key) in [
        ("MAX_PERSISTED_PAYLOAD_HINTS", "maximumPersistedHints"),
        (
            "PAYLOAD_SEGMENT_CACHE_BYTES",
            "maximumResidentIndexAndFilterBytes",
        ),
        (
            "MAX_PAYLOAD_SEGMENT_CACHE_SEGMENTS",
            "maximumResidentSegments",
        ),
        (
            "MAX_PAYLOAD_SEGMENT_CACHE_RECENCY_RECORDS",
            "maximumRecencyRecords",
        ),
        (
            "PAYLOAD_SEGMENT_FILTER_BITS_PER_BLOCK",
            "membershipFilterBitsPerBlock",
        ),
        (
            "MIN_PAYLOAD_SEGMENT_FILTER_BITS",
            "membershipFilterMinimumBits",
        ),
        (
            "PAYLOAD_SEGMENT_FILTER_HASH_ROUNDS",
            "membershipFilterHashRounds",
        ),
        (
            "MAX_PAYLOAD_SEGMENT_FILTER_BYTES",
            "maximumFilterBytesPerSegment",
        ),
    ] {
        push_int(lines, name, "usize", payload_read_cache, key)?;
    }
    for (name, ty, key) in [
        (
            "MAX_AUTHORITY_GC_SESSION_CALLS",
            "u32",
            "maximumSessionCalls",
        ),
        (
            "MAX_AUTHORITY_GC_OPERATOR_MILLISECONDS",
            "u64",
            "maximumOperatorMilliseconds",
        ),
        (
            "DEFAULT_AUTHORITY_GC_OPERATOR_MILLISECONDS",
            "u64",
            "defaultOperatorMilliseconds",
        ),
        (
            "MAX_AUTHORITY_GC_VICTIM_BYTES",
            "u64",
            "maximumVictimBytesPerRound",
        ),
        (
            "MAX_AUTHORITY_GC_TEMPORARY_BYTES",
            "u64",
            "maximumTemporaryBytes",
        ),
        (
            "AUTHORITY_GC_TEMPORARY_FREE_SPACE_PERCENT",
            "u64",
            "temporaryFreeSpacePercent",
        ),
        (
            "LEAN_AUTHORITY_GC_TEMPORARY_BYTES",
            "u64",
            "leanTemporaryBytes",
        ),
        (
            "MAX_AUTHORITY_GC_BLOCKS_PER_ROUND",
            "usize",
            "maximumBlocksPerRound",
        ),
        (
            "AUTHORITY_GC_RPC_PHYSICAL_BLOCKS_PER_REQUESTED_MILLISECOND",
            "usize",
            "rpcMaximumPhysicalBlocksPerRequestedMillisecond",
        ),
        (
            "MAX_AUTHORITY_GC_TEMPORARY_BLOCK_FILES_REMOVED",
            "usize",
            "maximumTemporaryBlockFilesRemovedPerRound",
        ),
        (
            "MAX_AUTHORITY_GC_PAYLOAD_SEGMENT_FILES_SCANNED",
            "usize",
            "maximumPayloadSegmentFilesScannedPerRound",
        ),
        (
            "MAX_AUTHORITY_GC_ORPHAN_PAYLOAD_SEGMENT_FILES_REMOVED",
            "usize",
            "maximumOrphanPayloadSegmentFilesRemovedPerRound",
        ),
        (
            "MAX_AUTHORITY_GC_PAYLOAD_SEGMENTS_SCANNED",
            "usize",
            "maximumPayloadSegmentsScannedPerRound",
        ),
        (
            "MIN_AUTHORITY_GC_PAYLOAD_COMPACTION_BLOCKS",
            "usize",
            "minimumPayloadCompactionBlocks",
        ),
    ] {
        push_int(lines, name, ty, authority_gc, key)?;
    }
    Ok(())
}

fn render_identity(tables: &HashMap<&str, &Object>, lines: &mut Vec<String>) -> Result<(), String> {
    let desktop = table_ref(tables, "desktop_egress_preferences")?;
    let tenant_users = table_ref(tables, "tenant_users")?;
    let credentials = table_ref(tables, "auth_credentials")?;
    let billing = table_ref(tables, "billing_wallets_and_ledger")?;
    let native_admission = object(
        field(billing, "nativeAdmission", "billing")?,
        "nativeAdmission",
    )?;
    let request_settlement = object(
        field(billing, "requestSettlement", "billing")?,
        "requestSettlement",
    )?;

    push_str(
        lines,
        "DESKTOP_PREFERENCE_NAMESPACE",
        desktop,
        "physicalNamespace",
    )?;
    push_str_slice(
        lines,
        "BILLING_LEDGER_KINDS",
        array(field(billing, "ledgerKinds", "billing")?, "ledgerKinds")?,
    )?;
    push_str(
        lines,
        "BILLING_NATIVE_ADMISSION_KIND",
        native_admission,
        "ledgerKind",
    )?;
    push_str(
        lines,
        "BILLING_REQUEST_ADMISSION_KIND",
        request_settlement,
        "admissionKind",
    )?;
    push_str(
        lines,
        "BILLING_REQUEST_INVOICE_KIND",
        request_settlement,
        "invoiceKind",
    )?;
    for (name, key) in [
        ("BILLING_WALLET_NAMESPACE", "walletNamespace"),
        ("BILLING_LEDGER_NAMESPACE", "ledgerNamespace"),
        (
            "BILLING_LEDGER_ID_CLAIM_NAMESPACE",
            "ledgerIdClaimNamespace",
        ),
        ("BILLING_IDEMPOTENCY_NAMESPACE", "idempotencyNamespace"),
        (
            "BILLING_USER_TIME_INDEX_NAMESPACE",
            "userTimeIndexNamespace",
        ),
        ("BILLING_USER_AGGREGATE_NAMESPACE", "userAggregateNamespace"),
        ("BILLING_RESERVE_STATE_NAMESPACE", "reserveStateNamespace"),
        (
            "BILLING_RESERVE_AGE_INDEX_NAMESPACE",
            "reserveAgeIndexNamespace",
        ),
        (
            "BILLING_PAYMENT_DOCUMENT_NAMESPACE",
            "paymentDocumentNamespace",
        ),
        (
            "BILLING_PAYMENT_ID_CLAIM_NAMESPACE",
            "paymentIdClaimNamespace",
        ),
        (
            "BILLING_PAYMENT_PROVIDER_CLAIM_NAMESPACE",
            "paymentProviderClaimNamespace",
        ),
        (
            "BILLING_PAYMENT_CREATED_INDEX_NAMESPACE",
            "paymentCreatedIndexNamespace",
        ),
        ("BILLING_PAYMENT_COUNT_NAMESPACE", "paymentCountNamespace"),
        (
            "BILLING_REDEEM_BATCH_DOCUMENT_NAMESPACE",
            "redeemBatchDocumentNamespace",
        ),
        (
            "BILLING_REDEEM_CODE_LOCATOR_NAMESPACE",
            "redeemCodeLocatorNamespace",
        ),
        (
            "BILLING_REDEEM_CODE_STATE_NAMESPACE",
            "redeemCodeStateNamespace",
        ),
        (
            "BILLING_REDEEM_CREATED_INDEX_NAMESPACE",
            "redeemCreatedIndexNamespace",
        ),
        (
            "BILLING_REDEEM_BATCH_CREATED_INDEX_NAMESPACE",
            "redeemBatchCreatedIndexNamespace",
        ),
        ("BILLING_REDEEM_COUNT_NAMESPACE", "redeemCountNamespace"),
    ] {
        push_str(lines, name, billing, key)?;
    }
    for (name, key) in [
        (
            "MAX_BILLING_LEDGER_ENTRIES_PER_USER",
            "maximumLedgerEntriesPerUser",
        ),
        ("MAX_BILLING_PAYMENTS", "maximumPayments"),
        (
            "MAX_BILLING_PAYMENT_DOCUMENT_BYTES",
            "maximumPaymentDocumentBytes",
        ),
        ("MAX_BILLING_REDEEM_CODES", "maximumRedeemCodes"),
        (
            "MAX_BILLING_REDEEM_CODES_PER_MINT",
            "maximumRedeemCodesPerMint",
        ),
        (
            "MAX_BILLING_REDEEM_BATCH_DOCUMENT_BYTES",
            "maximumRedeemBatchDocumentBytes",
        ),
        ("BILLING_REDEEM_BATCH_SHARDS", "redeemBatchShards"),
        (
            "MAX_BILLING_REDEEM_BATCH_SHARD_BYTES",
            "maximumRedeemBatchShardBytes",
        ),
        ("BILLING_REDEEM_LOCATOR_SHARDS", "redeemLocatorShards"),
        (
            "MAX_BILLING_REDEEM_LOCATOR_SHARD_BYTES",
            "maximumRedeemLocatorShardBytes",
        ),
        (
            "MAX_BILLING_REDEEM_STATE_SHARD_BYTES",
            "maximumRedeemStateShardBytes",
        ),
        ("MAX_BILLING_LIST_ROWS", "maximumListRows"),
        ("MAX_BILLING_LIST_SCAN_ROWS", "maximumListScanRows"),
        ("MAX_BILLING_RESPONSE_BYTES", "maximumResponseBytes"),
        ("MAX_BILLING_NOTE_CHARACTERS", "maximumNoteCharacters"),
    ] {
        push_int(lines, name, "usize", billing, key)?;
    }
    for (name, key) in [
        ("TENANT_USER_PROFILE_NAMESPACE", "profileNamespace"),
        ("TENANT_USER_STATE_NAMESPACE", "stateNamespace"),
        ("TENANT_USER_EMAIL_INDEX_NAMESPACE", "emailIndexNamespace"),
        (
            "TENANT_USER_CREATED_INDEX_NAMESPACE",
            "createdIndexNamespace",
        ),
        ("TENANT_USER_STATUS_INDEX_NAMESPACE", "statusIndexNamespace"),
        (
            "TENANT_USER_OWNER_SEQUENCE_NAMESPACE",
            "ownerSequenceNamespace",
        ),
    ] {
        push_str(lines, name, tenant_users, key)?;
    }
    for (name, key) in [
        ("MAX_TENANT_USER_DOCUMENT_BYTES", "maximumDocumentBytes"),
        ("MAX_TENANT_USER_LIST_ROWS", "maximumListRows"),
        ("MAX_TENANT_USER_LIST_SCAN_ROWS", "maximumListScanRows"),
        ("MAX_TENANT_USER_RESPONSE_BYTES", "maximumResponseBytes"),
    ] {
        push_int(lines, name, "usize", tenant_users, key)?;
    }
    for (name, key) in [
        ("CREDENTIAL_CORE_NAMESPACE", "coreNamespace"),
        ("CREDENTIAL_SETTINGS_NAMESPACE", "settingsNamespace"),
        ("CREDENTIAL_STATE_NAMESPACE", "stateNamespace"),
        ("CREDENTIAL_SECRET_INDEX_NAMESPACE", "secretIndexNamespace"),
        ("CREDENTIAL_OWNER_INDEX_NAMESPACE", "ownerIndexNamespace"),
        ("CREDENTIAL_OWNER_COUNT_NAMESPACE", "ownerCountNamespace"),
    ] {
        push_str(lines, name, credentials, key)?;
    }
    for (name, key) in [
        ("MAX_CREDENTIAL_DOCUMENT_BYTES", "maximumDocumentBytes"),
        ("MAX_CREDENTIAL_SCOPES", "maximumScopes"),
        ("MAX_CREDENTIAL_RESPONSE_BYTES", "maximumResponseBytes"),
    ] {
        push_int(lines, name, "usize", credentials, key)?;
    }
    push_f64_int(
        lines,
        "MAX_CREDENTIAL_TIMESTAMP_SECONDS",
        credentials,
        "maximumTimestampSeconds",
    )?;
    Ok(())
}

fn render_services(tables: &HashMap<&str, &Object>, lines: &mut Vec<String>) -> Result<(), String> {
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

fn render_content(tables: &HashMap<&str, &Object>, lines: &mut Vec<String>) -> Result<(), String> {
    let providers = table_ref(tables, "byo_providers")?;
    let artifacts = table_ref(tables, "chat_artifacts")?;
    let tool_result_artifacts = table_ref(tables, "tool_result_artifacts")?;
    let log_aggregates = table_ref(tables, "log_aggregates")?;
    let optimizer_actions = table_ref(tables, "optimizer_actions")?;
    let optimizer_proposals = table_ref(tables, "optimizer_proposals")?;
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
    for (name, key) in [
        ("OPTIMIZER_PROPOSAL_DOCUMENT_NAMESPACE", "physicalNamespace"),
        (
            "OPTIMIZER_PROPOSAL_CREATED_INDEX_NAMESPACE",
            "createdIndexNamespace",
        ),
        (
            "OPTIMIZER_PROPOSAL_STATUS_INDEX_NAMESPACE",
            "statusCreatedIndexNamespace",
        ),
        ("OPTIMIZER_PROPOSAL_STATUS_NAMESPACE", "statusNamespace"),
        ("OPTIMIZER_PROPOSAL_COUNT_NAMESPACE", "countNamespace"),
    ] {
        push_str(lines, name, optimizer_proposals, key)?;
    }
    for (name, key) in [
        ("OPTIMIZER_ACTION_DOCUMENT_NAMESPACE", "physicalNamespace"),
        (
            "OPTIMIZER_ACTION_APPLIED_INDEX_NAMESPACE",
            "appliedIndexNamespace",
        ),
        (
            "OPTIMIZER_ACTION_ACTIVE_APPLIED_INDEX_NAMESPACE",
            "activeAppliedIndexNamespace",
        ),
        (
            "OPTIMIZER_ACTION_PROPOSAL_INDEX_NAMESPACE",
            "proposalIndexNamespace",
        ),
        (
            "OPTIMIZER_ACTION_EXPIRY_INDEX_NAMESPACE",
            "expiryIndexNamespace",
        ),
        ("OPTIMIZER_ACTION_COUNT_NAMESPACE", "countNamespace"),
    ] {
        push_str(lines, name, optimizer_actions, key)?;
    }
    push_int(
        lines,
        "DEFAULT_OPTIMIZER_LIST_ROWS",
        "usize",
        optimizer_proposals,
        "defaultListRows",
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

fn render_execution(
    loaded: &LoadedContracts,
    tables: &HashMap<&str, &Object>,
    lines: &mut Vec<String>,
) -> Result<(), String> {
    let desktop = table_ref(tables, "desktop_egress_preferences")?;
    let worker_jobs = table_ref(tables, "storage_worker_jobs")?;
    let conversations = table_ref(tables, "conversations")?;
    let turns = table_ref(tables, "conversation_turns")?;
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

    let agent_field = array(
        field(desktop, "fields", "desktop_egress_preferences")?,
        "fields",
    )?
    .iter()
    .filter_map(Value::as_object)
    .find(|f| f.get("name").and_then(Value::as_str) == Some("agent_id"))
    .ok_or_else(|| "desktop_egress_preferences.fields missing agent_id".to_string())?;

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

fn render_migration_suffix(document: &Object, lines: &mut Vec<String>) -> Result<(), String> {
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
            "MIGRATION_SESSION_OPTIMIZER_OPERATIONS",
            "optimizerOperations",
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

pub fn render_all(loaded: &LoadedContracts, root: &Path) -> Result<Vec<Output>, String> {
    let clock_text = render_clock(loaded)?;
    Ok(vec![
        Output::borrowed(
            PAPER_OUTPUT,
            output::rustfmt(root, PAPER_OUTPUT, render_paper(loaded)?)?,
        ),
        Output::borrowed(
            IR_OUTPUT,
            output::rustfmt(root, IR_OUTPUT, render_native_ir(loaded)?)?,
        ),
        Output::borrowed(
            SEARCH_OUTPUT,
            output::rustfmt(root, SEARCH_OUTPUT, render_search(loaded)?)?,
        ),
        Output::borrowed(CLOCK_OUTPUT, clock_text),
    ])
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use super::*;

    fn repo_root() -> &'static Path {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .expect("packages/tofu-xtask sits two levels below repository root")
    }

    #[test]
    fn committed_outputs_match_byte_for_byte() {
        let root = repo_root();
        let loaded = load_from_dir(root).expect("load tofudb-ir contracts");
        let outputs = render_all(&loaded, root).expect("render all outputs");
        assert_eq!(outputs.len(), 4);
        for item in outputs {
            let committed = fs::read_to_string(root.join(item.path.as_ref()))
                .unwrap_or_else(|error| panic!("read {}: {error}", item.path));
            assert_eq!(item.text, committed, "byte mismatch in {}", item.path);
        }
    }

    #[test]
    fn rejects_invalid_worker_search_paper_and_catalog_drift() {
        let root = repo_root();

        let mut loaded = load_from_dir(root).unwrap();
        loaded.worker["terminalStates"] = json!([]);
        assert!(validate_all(&loaded)
            .unwrap_err()
            .contains("invalid canonical worker lifecycle"));

        let mut loaded = load_from_dir(root).unwrap();
        loaded.search["nativeProjection"]["volumeGuard"]["bytesReserveDivisor"] = json!(0);
        assert!(validate_all(&loaded)
            .unwrap_err()
            .contains("invalid conversation search volume geometry"));

        let mut loaded = load_from_dir(root).unwrap();
        loaded.paper["$defs"]["PaperBuildReceiptV1"]["additionalProperties"] = json!(true);
        assert!(validate_all(&loaded)
            .unwrap_err()
            .contains("must reject unknown properties"));

        let mut loaded = load_from_dir(root).unwrap();
        loaded.catalog["operations"] = json!([]);
        assert!(validate_all(&loaded)
            .unwrap_err()
            .contains("application catalog"));

        let mut loaded = load_from_dir(root).unwrap();
        loaded.automation["x-runtime"]["terminalRunStates"] = json!([]);
        assert!(validate_all(&loaded)
            .unwrap_err()
            .contains("Invalid automation lifecycle vocabulary"));
    }

    #[test]
    fn absent_volume_guard_omits_rust_consts() {
        let root = repo_root();
        let mut loaded = load_from_dir(root).unwrap();
        loaded.search["nativeProjection"]
            .as_object_mut()
            .unwrap()
            .shift_remove("volumeGuard");
        validate_all(&loaded).expect("absent volumeGuard is valid");
        let search = render_search(&loaded).unwrap();
        assert!(!search.contains("SEARCH_VOLUME_"));
    }
}
