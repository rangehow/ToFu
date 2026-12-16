//! Renderers for project dispatch, continuity, coordination/router, and
//! segmented dispatch storage contracts.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::Path;

use serde_json::Value;

use crate::json;
use crate::json_schema_ts::resolve_pointer;
use crate::yaml_json::{python_json_ascii, python_json_ascii_string};

pub const DISPATCH_CONTRACT: &str = "contracts/project_dispatch_v1.schema.json";
pub const DISPATCH_TS_OUTPUT: &str = "frontend/src/api/project-dispatch.generated.ts";

pub const CONTINUITY_SOURCES: &[(&str, &str)] = &[
    ("ProjectScopeChange", "project_scope_change_v1.schema.json"),
    (
        "ProjectResponsibility",
        "project_responsibility_v1.schema.json",
    ),
    ("ProjectSharedFiles", "project_shared_files_v1.schema.json"),
];
pub const CONTINUITY_TS_OUTPUT: &str = "frontend/src/api/project-continuity.generated.ts";

pub const COORDINATION_CONTRACT: &str = "contracts/project_coordination_v1.schema.json";
pub const MESSAGES_CONTRACT: &str = "contracts/project_messages_v1.json";
pub const ROUTER_CONTRACT: &str = "contracts/router_v1.schema.json";
pub const COORDINATION_TS_OUTPUT: &str = "frontend/src/api/project-coordination.generated.ts";
pub const ROUTER_TS_OUTPUT: &str = "frontend/src/api/router.generated.ts";

pub const DISPATCH_STORAGE_CONTRACT: &str = "contracts/project_dispatch_storage_v2.json";
pub const DISPATCH_STORAGE_RS_OUTPUT: &str =
    "packages/tofu-db/src/generated_project_dispatch_storage.rs";

pub const DELIVERY_MANIFEST_CONTRACT: &str = "contracts/delivery_manifest_v1.schema.json";
pub const DELIVERY_MANIFEST_TS_OUTPUT: &str = "frontend/src/api/delivery-manifest.generated.ts";
pub const DELIVERY_MANIFEST_RS_OUTPUT: &str =
    "packages/tofu-contracts/src/generated_delivery_manifest.rs";

// ── Project dispatch DTOs ───────────────────────────────────────────────────

const DISPATCH_EXPORTS: &[(&str, &str)] = &[
    ("ProjectDispatchRequest", "publicRequest"),
    ("ProjectDispatchListQuery", "listQuery"),
    ("CoordinatorUsageState", "coordinatorUsageState"),
    ("ProjectDispatchBatchRequest", "batchRequest"),
    ("ProjectDispatchBatchRetry", "batchRetry"),
    ("ProjectDispatchBatchView", "batchView"),
    ("ProjectDispatchProfile", "profile"),
    ("ProjectDispatchReworkOf", "reworkOf"),
    ("ProjectDispatchDependency", "dependency"),
    ("ProjectDispatchDependencyState", "dependencyState"),
    ("ProjectDispatchPublishRequest", "publishRequest"),
    ("ProjectDispatchAdmission", "admission"),
    ("ProjectDispatchRetry", "retry"),
    ("ProjectDispatchRevoke", "revoke"),
    ("ProjectDispatchReviewRequest", "reviewRequest"),
    ("ProjectDispatchView", "view"),
    ("ProjectDispatchHistoryRow", "historyRow"),
    ("ProjectDispatchPage", "historyPage"),
    ("ProjectDispatchLookup", "assignmentLookup"),
];

fn dispatch_ts(schema: &Value, root: &Value) -> Result<String, String> {
    let map = json::object(schema, "dispatch schema")?;
    if let Some(any_of) = map.get("anyOf") {
        let items = json::array(any_of, "anyOf")?;
        let mut parts = Vec::with_capacity(items.len());
        for item in items {
            parts.push(dispatch_ts(item, root)?);
        }
        return Ok(parts.join(" | "));
    }
    if let Some(ref_val) = map.get("$ref") {
        let reference = json::string(ref_val, "$ref")?;
        let target = resolve_pointer(root, reference)?;
        return dispatch_ts(target, root);
    }
    if let Some(constant) = map.get("const") {
        return python_json_ascii(constant);
    }
    if let Some(enum_val) = map.get("enum") {
        let items = json::array(enum_val, "enum")?;
        let mut parts = Vec::with_capacity(items.len());
        for item in items {
            parts.push(python_json_ascii(item)?);
        }
        return Ok(parts.join(" | "));
    }
    if let Some(kind) = map.get("type") {
        if let Some(kinds) = kind.as_array() {
            let mut parts = Vec::with_capacity(kinds.len());
            for variant in kinds {
                let mut sub = map.clone();
                sub.insert("type".into(), variant.clone());
                parts.push(dispatch_ts(&Value::Object(sub), root)?);
            }
            return Ok(parts.join(" | "));
        }
        match kind.as_str() {
            Some("null") => return Ok("null".into()),
            Some("integer" | "number") => return Ok("number".into()),
            Some("string") => return Ok("string".into()),
            Some("boolean") => return Ok("boolean".into()),
            Some("array") => {
                let items = json::field(map, "items", "array schema")?;
                return Ok(format!("({})[]", dispatch_ts(items, root)?));
            }
            Some("object") => {
                let Some(props_val) = map.get("properties") else {
                    return Ok("Record<string, unknown>".into());
                };
                let props = json::object(props_val, "properties")?;
                let required: Vec<&str> = match map.get("required") {
                    Some(req_val) => {
                        let arr = json::array(req_val, "required")?;
                        let mut out = Vec::with_capacity(arr.len());
                        for item in arr {
                            out.push(json::string(item, "required item")?);
                        }
                        out
                    }
                    None => Vec::new(),
                };
                let mut parts = Vec::with_capacity(props.len());
                for (key, value) in props {
                    let opt = if required.contains(&key.as_str()) {
                        ""
                    } else {
                        "?"
                    };
                    parts.push(format!("{key}{opt}: {};", dispatch_ts(value, root)?));
                }
                return Ok(format!("{{ {} }}", parts.join(" ")));
            }
            _ => {}
        }
    }
    Err(format!("Unsupported dispatch schema: {schema}"))
}

pub fn render_dispatch_ts(schema_text: &str) -> Result<String, String> {
    let schema: Value = serde_json::from_str(schema_text)
        .map_err(|error| format!("{DISPATCH_CONTRACT}: {error}"))?;
    let defs = json::object(
        json::field(
            json::object(&schema, DISPATCH_CONTRACT)?,
            "$defs",
            DISPATCH_CONTRACT,
        )?,
        "$defs",
    )?;
    let mut content =
        String::from("// Generated by tofu-xtask contracts (packages/tofu-xtask); do not edit.\n");
    for (name, def_key) in DISPATCH_EXPORTS {
        let def = json::field(defs, def_key, "$defs")?;
        content.push_str(&format!(
            "export type {name} = {};\n",
            dispatch_ts(def, &schema)?
        ));
    }
    Ok(content)
}

// ── Project continuity DTOs ─────────────────────────────────────────────────

fn continuity_ts(
    schema: &Value,
    source_name: &str,
    contracts_dir: &Path,
    cache: &mut HashMap<String, Value>,
) -> Result<String, String> {
    let map = json::object(schema, source_name)?;
    if let Some(ref_val) = map.get("$ref") {
        let reference = json::string(ref_val, "$ref")?;
        let (filename, fragment) = match reference.split_once('#') {
            Some((f, frag)) => (f, frag),
            None => (reference, ""),
        };
        let target_name = if filename.is_empty() {
            source_name.to_string()
        } else {
            filename.to_string()
        };
        if !cache.contains_key(&target_name) {
            let path = contracts_dir.join(&target_name);
            let text = fs::read_to_string(&path)
                .map_err(|error| format!("contracts/{target_name}: {error}"))?;
            let parsed: Value = serde_json::from_str(&text)
                .map_err(|error| format!("contracts/{target_name}: {error}"))?;
            cache.insert(target_name.clone(), parsed);
        }
        let target_val = resolve_pointer(&cache[&target_name], fragment)?.clone();
        return continuity_ts(&target_val, &target_name, contracts_dir, cache);
    }
    for union_key in ["anyOf", "oneOf"] {
        if let Some(variants) = map.get(union_key) {
            let items = json::array(variants, union_key)?;
            let mut parts = Vec::with_capacity(items.len());
            for item in items {
                parts.push(continuity_ts(item, source_name, contracts_dir, cache)?);
            }
            return Ok(parts.join(" | "));
        }
    }
    if let Some(all_of) = map.get("allOf") {
        if !map.contains_key("type") {
            let items = json::array(all_of, "allOf")?;
            let mut parts = Vec::with_capacity(items.len());
            for item in items {
                parts.push(continuity_ts(item, source_name, contracts_dir, cache)?);
            }
            return Ok(parts.join(" & "));
        }
    }
    if let Some(constant) = map.get("const") {
        return python_json_ascii(constant);
    }
    if let Some(enum_val) = map.get("enum") {
        let items = json::array(enum_val, "enum")?;
        let mut parts = Vec::with_capacity(items.len());
        for item in items {
            parts.push(python_json_ascii(item)?);
        }
        return Ok(parts.join(" | "));
    }
    let Some(kind) = map.get("type") else {
        return Ok("unknown".into());
    };
    if let Some(kinds) = kind.as_array() {
        let mut parts = Vec::with_capacity(kinds.len());
        for variant in kinds {
            let mut sub = map.clone();
            sub.insert("type".into(), variant.clone());
            parts.push(continuity_ts(
                &Value::Object(sub),
                source_name,
                contracts_dir,
                cache,
            )?);
        }
        return Ok(parts.join(" | "));
    }
    match kind.as_str() {
        Some("null") => Ok("null".into()),
        Some("number" | "integer") => Ok("number".into()),
        Some("string") => Ok("string".into()),
        Some("boolean") => Ok("boolean".into()),
        Some("array") => {
            let items = json::field(map, "items", "array schema")?;
            Ok(format!(
                "({})[]",
                continuity_ts(items, source_name, contracts_dir, cache)?
            ))
        }
        Some("object") => {
            let Some(props_val) = map.get("properties") else {
                let additional = match map.get("additionalProperties") {
                    Some(v) if v.is_object() => {
                        continuity_ts(v, source_name, contracts_dir, cache)?
                    }
                    _ => "unknown".into(),
                };
                return Ok(format!("Record<string, {additional}>"));
            };
            let props = json::object(props_val, "properties")?;
            let required: Vec<&str> = match map.get("required") {
                Some(req_val) => {
                    let arr = json::array(req_val, "required")?;
                    let mut out = Vec::with_capacity(arr.len());
                    for item in arr {
                        out.push(json::string(item, "required item")?);
                    }
                    out
                }
                None => Vec::new(),
            };
            let mut parts = Vec::with_capacity(props.len());
            for (key, value) in props {
                let opt = if required.contains(&key.as_str()) {
                    ""
                } else {
                    "?"
                };
                parts.push(format!(
                    "{}{opt}: {};",
                    python_json_ascii_string(key),
                    continuity_ts(value, source_name, contracts_dir, cache)?
                ));
            }
            Ok(format!("{{ {} }}", parts.join(" ")))
        }
        _ => Err(format!("Unsupported schema in {source_name}: {schema}")),
    }
}

fn continuity_suffix(name: &str) -> String {
    let mut out = String::new();
    for part in name.replace('_', "-").split('-') {
        let mut chars = part.chars();
        if let Some(first) = chars.next() {
            out.extend(first.to_uppercase());
            out.push_str(chars.as_str());
        }
    }
    out
}

pub fn render_continuity_ts(root: &Path) -> Result<String, String> {
    let contracts_dir = root.join("contracts");
    let mut cache: HashMap<String, Value> = HashMap::new();
    let mut content =
        String::from("// Generated by tofu-xtask contracts (packages/tofu-xtask); do not edit.\n");
    for (prefix, filename) in CONTINUITY_SOURCES {
        let path = contracts_dir.join(filename);
        let text =
            fs::read_to_string(&path).map_err(|error| format!("contracts/{filename}: {error}"))?;
        let schema: Value = serde_json::from_str(&text)
            .map_err(|error| format!("contracts/{filename}: {error}"))?;
        cache.insert((*filename).to_string(), schema.clone());
        let defs = json::object(
            json::field(json::object(&schema, filename)?, "$defs", filename)?,
            "$defs",
        )?;
        if *prefix == "ProjectScopeChange" {
            let limit = json::integer(
                &schema["$defs"]["request"]["properties"]["targets"]["maxItems"],
                "maxItems",
            )?;
            content.push_str(&format!(
                "export const PROJECT_SCOPE_TARGET_LIMIT = {limit};\n"
            ));
        }
        for (name, def) in defs {
            let suffix = continuity_suffix(name);
            content.push_str(&format!(
                "export type {prefix}{suffix} = {};\n",
                continuity_ts(def, filename, &contracts_dir, &mut cache)?
            ));
        }
    }
    Ok(content)
}

// ── Project coordination & Global Router DTOs ───────────────────────────────

const COORDINATION_EXPORTS: &[(&str, &str)] = &[
    ("CoordinatorConversationPage", "conversationPage"),
    ("CoordinatorReportState", "reportState"),
    ("CoordinatorReportReadRequest", "reportReadRequest"),
    ("CoordinatorProgressTask", "progressTask"),
    ("CoordinatorProgressBoard", "progressBoard"),
    ("CoordinatorProgressTranslation", "progressTranslation"),
    ("CoordinatorProgressWaitKind", "progressWaitKind"),
    (
        "CoordinatorProgressWaitDiagnostics",
        "progressWaitDiagnostics",
    ),
    ("CoordinatorProgressState", "progressState"),
    ("CoordinatorProgressReviveRequest", "progressReviveRequest"),
    (
        "CoordinatorProgressReviveResponse",
        "progressReviveResponse",
    ),
    ("CoordinatorProgressHistoryGroup", "progressHistoryGroup"),
    ("CoordinatorProgressHistoryTask", "progressHistoryTask"),
    ("CoordinatorProgressHistoryPage", "progressHistoryPage"),
    ("LeadDeliverableKind", "deliverableKind"),
    ("LeadDeliverableTurn", "deliverableTurn"),
    ("LeadDeliverable", "deliverableItem"),
    ("LeadDeliverablePage", "deliverablePage"),
];

const ROUTER_EXPORTS: &[(&str, &str)] = &[
    ("RouterState", "routerState"),
    ("RouterEnsureRequest", "ensureRequest"),
    ("RouterWorkerModelRequest", "workerModelRequest"),
    ("RouterInstruction", "instruction"),
    ("RouterInstructionApplication", "instructionApplication"),
    ("RouterInstructionPage", "instructionPage"),
    ("RouterInstructionDetail", "instructionDetail"),
    ("RouterInstructionCancelRequest", "instructionCancelRequest"),
    ("RouterInstructionPauseRequest", "instructionPauseRequest"),
    ("RouterInstructionResumeRequest", "instructionResumeRequest"),
    ("RouterWorkerModelQuery", "workerModelQuery"),
    ("RouterPortfolioState", "portfolioState"),
    ("RouterPortfolioReviewRequest", "portfolioReviewRequest"),
    ("RouterProjectSummary", "routerProjectSummary"),
    ("RouterProjectsPage", "routerProjectsPage"),
    ("RouterWatchdogState", "watchdogState"),
    ("RouterWatchdogReviewRequest", "watchdogReviewRequest"),
    ("RouterOwnerDelegationState", "ownerDelegationState"),
    ("RouterOwnerDelegationRequest", "ownerDelegationRequest"),
    ("RouterOfficeFact", "officeFact"),
    ("RouterOfficeFacts", "officeFacts"),
    ("RouterOfficePayrollModel", "officePayrollModel"),
    ("RouterOfficePayrollStaff", "officePayrollStaff"),
    ("RouterOfficePayrollDepartment", "officePayrollDepartment"),
    ("RouterOfficePayrollCompany", "officePayrollCompany"),
    ("RouterOfficePayroll", "officePayroll"),
    (
        "RouterOwnerQuestionConfirmRequest",
        "ownerQuestionConfirmRequest",
    ),
    (
        "RouterOwnerQuestionConfirmation",
        "ownerQuestionConfirmation",
    ),
];

fn coordination_ts(schema: &Value, root: Option<&Value>) -> Result<String, String> {
    let map = json::object(schema, "coordination schema")?;
    if let Some(ref_val) = map.get("$ref") {
        let reference = json::string(ref_val, "$ref")?;
        let base = root.ok_or_else(|| format!("$ref without root: {reference}"))?;
        let target = resolve_pointer(base, reference)?;
        return coordination_ts(target, root);
    }
    if let Some(variants) = map.get("anyOf").or_else(|| map.get("oneOf")) {
        let items = json::array(variants, "anyOf/oneOf")?;
        let is_required_only_constraint = map.get("type").and_then(Value::as_str) == Some("object")
            && map.contains_key("properties")
            && items.iter().all(|item| {
                item.as_object().is_some_and(|obj| {
                    obj.contains_key("required")
                        && !obj.contains_key("type")
                        && !obj.contains_key("properties")
                        && !obj.contains_key("$ref")
                        && !obj.contains_key("const")
                        && !obj.contains_key("enum")
                })
            });
        if !is_required_only_constraint {
            let mut parts = Vec::with_capacity(items.len());
            for item in items {
                parts.push(coordination_ts(item, root)?);
            }
            return Ok(parts.join(" | "));
        }
    }
    if let Some(constant) = map.get("const") {
        return python_json_ascii(constant);
    }
    if let Some(enum_val) = map.get("enum") {
        let items = json::array(enum_val, "enum")?;
        let mut parts = Vec::with_capacity(items.len());
        for item in items {
            parts.push(python_json_ascii(item)?);
        }
        return Ok(parts.join(" | "));
    }
    if let Some(kind) = map.get("type") {
        if let Some(kinds) = kind.as_array() {
            let mut parts = Vec::with_capacity(kinds.len());
            for variant in kinds {
                let mut sub = map.clone();
                sub.insert("type".into(), variant.clone());
                parts.push(coordination_ts(&Value::Object(sub), root)?);
            }
            return Ok(parts.join(" | "));
        }
        match kind.as_str() {
            Some("null") => return Ok("null".into()),
            Some("array") => {
                let items = json::field(map, "items", "array schema")?;
                return Ok(format!("({})[]", coordination_ts(items, root)?));
            }
            Some("integer" | "number") => return Ok("number".into()),
            Some("string") => return Ok("string".into()),
            Some("boolean") => return Ok("boolean".into()),
            Some("object") => {
                let Some(props_val) = map.get("properties") else {
                    let additional = match map.get("additionalProperties") {
                        Some(v) if v.is_object() => coordination_ts(v, root)?,
                        _ => "unknown".into(),
                    };
                    return Ok(format!("Record<string, {additional}>"));
                };
                let props = json::object(props_val, "properties")?;
                let required: Vec<&str> = match map.get("required") {
                    Some(req_val) => {
                        let arr = json::array(req_val, "required")?;
                        let mut out = Vec::with_capacity(arr.len());
                        for item in arr {
                            out.push(json::string(item, "required item")?);
                        }
                        out
                    }
                    None => Vec::new(),
                };
                let mut parts = Vec::with_capacity(props.len());
                for (key, value) in props {
                    let opt = if required.contains(&key.as_str()) {
                        ""
                    } else {
                        "?"
                    };
                    parts.push(format!("{key}{opt}: {};", coordination_ts(value, root)?));
                }
                return Ok(format!("{{ {} }}", parts.join(" ")));
            }
            _ => {}
        }
    }
    Err(format!("Unsupported coordination schema: {schema}"))
}

pub fn render_coordination_ts(
    coordination_text: &str,
    messages_text: &str,
) -> Result<String, String> {
    let schema: Value = serde_json::from_str(coordination_text)
        .map_err(|error| format!("{COORDINATION_CONTRACT}: {error}"))?;
    let defs = json::object(
        json::field(
            json::object(&schema, COORDINATION_CONTRACT)?,
            "$defs",
            COORDINATION_CONTRACT,
        )?,
        "$defs",
    )?;
    let mut content =
        String::from("// Generated by tofu-xtask contracts (packages/tofu-xtask); do not edit.\n");
    content.push_str(&format!(
        "export type CoordinationBinding = {};\n",
        coordination_ts(&schema, None)?
    ));
    content.push_str(&format!(
        "export type CoordinationBindRequest = {};\n",
        coordination_ts(json::field(defs, "bindRequest", "$defs")?, None)?
    ));
    content.push_str(&format!(
        "export type CoordinationCreateRequest = {};\n",
        coordination_ts(json::field(defs, "createRequest", "$defs")?, None)?
    ));
    for (name, definition) in COORDINATION_EXPORTS {
        let def = json::field(defs, definition, "$defs")?;
        content.push_str(&format!(
            "export type {name} = {};\n",
            coordination_ts(def, Some(&schema))?
        ));
    }
    let message_schema: Value = serde_json::from_str(messages_text)
        .map_err(|error| format!("{MESSAGES_CONTRACT}: {error}"))?;
    let message_defs = json::object(
        json::field(
            json::object(&message_schema, MESSAGES_CONTRACT)?,
            "$defs",
            MESSAGES_CONTRACT,
        )?,
        "$defs",
    )?;
    content.push_str(&format!(
        "export type ProjectMessageView = {};\n",
        coordination_ts(
            json::field(message_defs, "messageView", "$defs")?,
            Some(&message_schema)
        )?
    ));
    content.push_str(&format!(
        "export type ProjectMessagePage = {};\n",
        coordination_ts(
            json::field(message_defs, "pageView", "$defs")?,
            Some(&message_schema)
        )?
    ));
    Ok(content)
}

pub fn render_router_ts(router_text: &str) -> Result<String, String> {
    let router_schema: Value =
        serde_json::from_str(router_text).map_err(|error| format!("{ROUTER_CONTRACT}: {error}"))?;
    let defs = json::object(
        json::field(
            json::object(&router_schema, ROUTER_CONTRACT)?,
            "$defs",
            ROUTER_CONTRACT,
        )?,
        "$defs",
    )?;
    let mut router =
        String::from("// Generated by tofu-xtask contracts (packages/tofu-xtask); do not edit.\n");
    for (name, definition) in ROUTER_EXPORTS {
        let def = json::field(defs, definition, "$defs")?;
        router.push_str(&format!(
            "export type {name} = {};\n",
            coordination_ts(def, Some(&router_schema))?
        ));
    }
    Ok(router)
}

// ── Project dispatch segmented storage ──────────────────────────────────────

fn is_namespace_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.')
}

fn is_collection_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 32
        && name.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
}

fn camel_to_upper_snake(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 6);
    for (index, ch) in name.chars().enumerate() {
        if index > 0 && ch.is_ascii_uppercase() {
            out.push('_');
        }
        out.push(ch.to_ascii_uppercase());
    }
    out
}

pub fn load_dispatch_storage(text: &str) -> Result<Value, String> {
    let spec: Value = serde_json::from_str(text)
        .map_err(|error| format!("{DISPATCH_STORAGE_CONTRACT}: {error}"))?;
    let obj = json::object(&spec, DISPATCH_STORAGE_CONTRACT)?;
    let format_ok =
        obj.get("format").and_then(Value::as_str) == Some("tofu.project-dispatch-storage/v2");
    let namespaces = obj.get("namespaces").and_then(Value::as_object);
    let ns_keys_ok = namespaces.is_some_and(|ns| {
        let keys: BTreeSet<&str> = ns.keys().map(String::as_str).collect();
        let expected: BTreeSet<&str> = ["heads", "documents"].into_iter().collect();
        let vals: HashSet<&str> = ns.values().filter_map(Value::as_str).collect();
        keys == expected && vals.len() == 2 && vals.iter().all(|v| is_namespace_name(v))
    });
    let collections = obj.get("collections").and_then(Value::as_array);
    let cols_ok = collections.is_some_and(|cols| {
        let strs: Vec<&str> = cols.iter().filter_map(Value::as_str).collect();
        let set: HashSet<&str> = strs.iter().copied().collect();
        strs.len() == cols.len()
            && set.len() == strs.len()
            && set.contains("indexes")
            && strs.iter().all(|s| is_collection_name(s))
    });
    let limits = obj.get("limits").and_then(Value::as_object);
    let limits_positive =
        limits.is_some_and(|lim| lim.values().all(|v| v.as_i64().is_some_and(|n| n > 0)));
    if !(format_ok && ns_keys_ok && cols_ok && limits_positive) {
        return Err("Invalid segmented dispatch storage contract".into());
    }
    let lim = limits.expect("checked");
    let get_lim = |k: &str| -> Result<i64, String> {
        lim.get(k)
            .and_then(Value::as_i64)
            .ok_or_else(|| format!("missing limit {k:?}"))
    };
    let index_bytes = get_lim("indexBytes")?;
    let head_bytes = get_lim("headBytes")?;
    let document_bytes = get_lim("documentBytes")?;
    let commit_bytes = get_lim("commitBytes")?;
    let identity_chars = get_lim("identityCharacters")?;
    let max_revision = get_lim("maximumRevision")?;
    if !(index_bytes <= head_bytes
        && head_bytes <= document_bytes
        && document_bytes <= commit_bytes
        && identity_chars <= 256
        && max_revision < ((1i64 << 53) - 1))
    {
        return Err("Inconsistent dispatch wire bounds".into());
    }
    Ok(spec)
}

pub fn render_dispatch_storage_rs(spec: &Value) -> Result<String, String> {
    let obj = json::object(spec, DISPATCH_STORAGE_CONTRACT)?;
    let fmt = json::string(
        json::field(obj, "format", DISPATCH_STORAGE_CONTRACT)?,
        "format",
    )?;
    let mut lines = vec![
        "//! Generated by tofu-xtask contracts (packages/tofu-xtask); do not edit.".to_string(),
        format!(
            "pub const FORMAT: &str = {};",
            python_json_ascii_string(fmt)
        ),
    ];
    for (name, value) in json::object(
        json::field(obj, "namespaces", DISPATCH_STORAGE_CONTRACT)?,
        "namespaces",
    )? {
        let val = json::string(value, name)?;
        lines.push(format!(
            "pub const {}: &str = {};",
            name.to_uppercase(),
            python_json_ascii_string(val)
        ));
    }
    let collections = json::array(
        json::field(obj, "collections", DISPATCH_STORAGE_CONTRACT)?,
        "collections",
    )?;
    let col_parts: Vec<String> = collections
        .iter()
        .map(python_json_ascii)
        .collect::<Result<_, _>>()?;
    lines.push(format!(
        "pub const COLLECTIONS: &[&str] = &[{}];",
        col_parts.join(", ")
    ));
    for (name, value) in json::object(
        json::field(obj, "limits", DISPATCH_STORAGE_CONTRACT)?,
        "limits",
    )? {
        let constant = camel_to_upper_snake(name);
        let int_val = json::integer(value, name)?;
        lines.push(format!("pub const {constant}: usize = {int_val};"));
    }
    lines.push(String::new());
    Ok(lines.join("\n"))
}

// ── Deterministic delivery manifest & ResolverPacket ────────────────────────

const DELIVERY_MANIFEST_EXPORTS: &[(&str, &str)] = &[
    ("DeliveryPostLandPolicy", "postLandPolicy"),
    ("DeliveryResolverKind", "resolverKind"),
    ("DeliveryManifestV1", "manifest"),
    ("DeliveryCommitSummary", "commitSummary"),
    ("DeliveryResolverPacket", "resolverPacket"),
    ("DeliveryStateV1", "deliveryState"),
];

pub fn render_delivery_manifest_ts(text: &str) -> Result<String, String> {
    let schema: Value = serde_json::from_str(text)
        .map_err(|error| format!("{DELIVERY_MANIFEST_CONTRACT}: {error}"))?;
    let defs = json::object(
        json::field(
            json::object(&schema, DELIVERY_MANIFEST_CONTRACT)?,
            "$defs",
            DELIVERY_MANIFEST_CONTRACT,
        )?,
        "$defs",
    )?;
    let mut out =
        String::from("// Generated by tofu-xtask contracts (packages/tofu-xtask); do not edit.\n");
    for (name, definition) in DELIVERY_MANIFEST_EXPORTS {
        let def = json::field(defs, definition, "$defs")?;
        out.push_str(&format!(
            "export type {name} = {};\n",
            coordination_ts(def, Some(&schema))?
        ));
    }
    Ok(out)
}

fn snake_to_pascal(name: &str) -> String {
    let mut out = String::new();
    for part in name.split('_') {
        let mut chars = part.chars();
        if let Some(first) = chars.next() {
            out.extend(first.to_uppercase());
            out.push_str(chars.as_str());
        }
    }
    out
}

pub fn render_delivery_manifest_rs(text: &str) -> Result<String, String> {
    let schema: Value = serde_json::from_str(text)
        .map_err(|error| format!("{DELIVERY_MANIFEST_CONTRACT}: {error}"))?;
    let root = json::object(&schema, DELIVERY_MANIFEST_CONTRACT)?;
    let contract_id = json::string(json::field(root, "$id", DELIVERY_MANIFEST_CONTRACT)?, "$id")?;
    let manifest_filename = json::string(
        json::field(root, "manifestFilename", DELIVERY_MANIFEST_CONTRACT)?,
        "manifestFilename",
    )?;
    let state_filename = json::string(
        json::field(root, "stateFilename", DELIVERY_MANIFEST_CONTRACT)?,
        "stateFilename",
    )?;
    let sentinel = json::string(
        json::field(root, "selfRebuildEnvSentinel", DELIVERY_MANIFEST_CONTRACT)?,
        "selfRebuildEnvSentinel",
    )?;
    let defs = json::object(
        json::field(root, "$defs", DELIVERY_MANIFEST_CONTRACT)?,
        "$defs",
    )?;
    let manifest_def = json::object(json::field(defs, "manifest", "$defs")?, "manifest")?;
    let manifest_props = json::object(
        json::field(manifest_def, "properties", "manifest")?,
        "properties",
    )?;
    let schema_version = json::integer(
        json::field(
            json::object(
                json::field(manifest_props, "schemaVersion", "properties")?,
                "schemaVersion",
            )?,
            "const",
            "schemaVersion",
        )?,
        "schemaVersion.const",
    )?;
    let policies: Vec<&str> = json::array(
        json::field(
            json::object(
                json::field(defs, "postLandPolicy", "$defs")?,
                "postLandPolicy",
            )?,
            "enum",
            "postLandPolicy",
        )?,
        "postLandPolicy.enum",
    )?
    .iter()
    .map(|v| json::string(v, "postLandPolicy variant"))
    .collect::<Result<_, _>>()?;
    let resolver_kinds: Vec<&str> = json::array(
        json::field(
            json::object(json::field(defs, "resolverKind", "$defs")?, "resolverKind")?,
            "enum",
            "resolverKind",
        )?,
        "resolverKind.enum",
    )?
    .iter()
    .map(|v| json::string(v, "resolverKind variant"))
    .collect::<Result<_, _>>()?;

    let mut lines = vec![
        "//! @generated by tofu-xtask contracts (packages/tofu-xtask) from contracts/delivery_manifest_v1.schema.json; do not edit.".to_string(),
        "//!".to_string(),
        "//! Project-level declarative delivery manifest (`tofu.delivery.json`), crash-consistent".to_string(),
        "//! delivery train state, and structured `ResolverPacket` exception payloads.".to_string(),
        String::new(),
        "use serde::{Deserialize, Serialize};".to_string(),
        "use serde_json::{Map, Value};".to_string(),
        "use std::collections::BTreeMap;".to_string(),
        String::new(),
        format!("pub const CONTRACT_ID: &str = {};", python_json_ascii_string(contract_id)),
        format!("pub const SCHEMA_VERSION: u32 = {schema_version};"),
        format!("pub const MANIFEST_FILENAME: &str = {};", python_json_ascii_string(manifest_filename)),
        format!("pub const STATE_FILENAME: &str = {};", python_json_ascii_string(state_filename)),
        format!("pub const SELF_REBUILD_ENV_SENTINEL: &str = {};", python_json_ascii_string(sentinel)),
        format!(
            "pub const POST_LAND_POLICIES: &[&str] = &[{}];",
            policies
                .iter()
                .map(|p| python_json_ascii_string(p))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        format!(
            "pub const RESOLVER_KINDS: &[&str] = &[{}];",
            resolver_kinds
                .iter()
                .map(|k| python_json_ascii_string(k))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        String::new(),
        "#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]".to_string(),
        "#[serde(rename_all = \"snake_case\")]".to_string(),
        "pub enum PostLandPolicy {".to_string(),
    ];
    for p in &policies {
        lines.push(format!("    {},", snake_to_pascal(p)));
    }
    lines.push("}".to_string());
    lines.push(String::new());
    lines.push("impl PostLandPolicy {".to_string());
    lines.push("    pub const fn as_str(self) -> &'static str {".to_string());
    lines.push("        match self {".to_string());
    for p in &policies {
        lines.push(format!(
            "            Self::{} => {},",
            snake_to_pascal(p),
            python_json_ascii_string(p)
        ));
    }
    lines.push("        }".to_string());
    lines.push("    }".to_string());
    lines.push("}".to_string());
    lines.push(String::new());
    lines.push("#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]".to_string());
    lines.push("#[serde(rename_all = \"snake_case\")]".to_string());
    lines.push("pub enum ResolverKind {".to_string());
    for k in &resolver_kinds {
        lines.push(format!("    {},", snake_to_pascal(k)));
    }
    lines.push("}".to_string());
    lines.push(String::new());
    lines.push("impl ResolverKind {".to_string());
    lines.push("    pub const fn as_str(self) -> &'static str {".to_string());
    lines.push("        match self {".to_string());
    for k in &resolver_kinds {
        lines.push(format!(
            "            Self::{} => {},",
            snake_to_pascal(k),
            python_json_ascii_string(k)
        ));
    }
    lines.push("        }".to_string());
    lines.push("    }".to_string());
    lines.push("}".to_string());
    lines.push(String::new());
    lines.push("fn default_cleanup_worktree() -> bool { true }".to_string());
    lines.push(String::new());
    lines.push("#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]".to_string());
    lines.push("#[serde(rename_all = \"camelCase\", deny_unknown_fields)]".to_string());
    lines.push("pub struct DeliveryManifestV1 {".to_string());
    lines.push("    pub schema_version: u32,".to_string());
    lines.push("    pub land_branch: String,".to_string());
    lines.push("    pub generators: Vec<String>,".to_string());
    lines.push("    #[serde(default)]".to_string());
    lines.push("    pub verify_cmd: Option<String>,".to_string());
    lines.push("    #[serde(default)]".to_string());
    lines.push("    pub ship_cmd: Option<String>,".to_string());
    lines.push("    pub post_land_policy: PostLandPolicy,".to_string());
    lines.push("    #[serde(default = \"default_cleanup_worktree\")]".to_string());
    lines.push("    pub cleanup_worktree: bool,".to_string());
    lines.push("    #[serde(default)]".to_string());
    lines.push("    pub tool_rebuild_cmd: Option<String>,".to_string());
    lines.push("    #[serde(default)]".to_string());
    lines.push("    pub resolver_hook: Option<String>,".to_string());
    lines.push("    #[serde(default)]".to_string());
    lines.push("    pub probes: Vec<String>,".to_string());
    lines.push("}".to_string());
    lines.push(String::new());
    lines.push("#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]".to_string());
    lines.push("#[serde(rename_all = \"camelCase\", deny_unknown_fields)]".to_string());
    lines.push("pub struct CommitSummaryV1 {".to_string());
    lines.push("    pub sha: String,".to_string());
    lines.push("    pub subject: String,".to_string());
    lines.push("    pub body: String,".to_string());
    lines.push("}".to_string());
    lines.push(String::new());
    lines.push("#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]".to_string());
    lines.push("#[serde(rename_all = \"camelCase\", deny_unknown_fields)]".to_string());
    lines.push("pub struct ResolverPacketV1 {".to_string());
    lines.push("    pub schema_version: u32,".to_string());
    lines.push("    pub packet_id: String,".to_string());
    lines.push("    pub kind: ResolverKind,".to_string());
    lines.push("    pub repository: String,".to_string());
    lines.push("    pub checkout: String,".to_string());
    lines.push("    pub land_branch: String,".to_string());
    lines.push("    pub branch: Option<String>,".to_string());
    lines.push("    pub owner: Option<String>,".to_string());
    lines.push("    pub owner_user_id: Option<i64>,".to_string());
    lines.push("    pub source_tip: Option<String>,".to_string());
    lines.push("    pub target_head: String,".to_string());
    lines.push("    pub source_intent: Option<CommitSummaryV1>,".to_string());
    lines.push("    pub target_intent: Vec<CommitSummaryV1>,".to_string());
    lines.push("    pub conflict_paths: Vec<String>,".to_string());
    lines.push("    pub conflict_diff: Option<String>,".to_string());
    lines.push("    pub command: Option<String>,".to_string());
    lines.push("    pub exit_code: Option<i32>,".to_string());
    lines.push("    pub stdout: String,".to_string());
    lines.push("    pub stderr: String,".to_string());
    lines.push("    pub rollback_receipt: Option<Map<String, Value>>,".to_string());
    lines.push("    pub resume_command: String,".to_string());
    lines.push("    pub created_at: u64,".to_string());
    lines.push("}".to_string());
    lines.push(String::new());
    lines.push("#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]".to_string());
    lines.push("#[serde(rename_all = \"camelCase\", deny_unknown_fields)]".to_string());
    lines.push("pub struct DeliveryStateV1 {".to_string());
    lines.push("    pub schema_version: u32,".to_string());
    lines.push("    pub land_branch: String,".to_string());
    lines.push("    pub last_landed_head: Option<String>,".to_string());
    lines.push("    pub last_shipped_head: Option<String>,".to_string());
    lines.push("    pub last_ship_at: Option<u64>,".to_string());
    lines.push("    pub last_ship_receipt: Option<Map<String, Value>>,".to_string());
    lines.push("    pub blocked_packets: BTreeMap<String, ResolverPacketV1>,".to_string());
    lines.push("}".to_string());
    lines.push(String::new());
    Ok(lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output;

    #[test]
    fn renders_committed_project_contracts_byte_for_byte() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .unwrap();
        assert_eq!(
            render_dispatch_ts(&fs::read_to_string(root.join(DISPATCH_CONTRACT)).unwrap()).unwrap(),
            fs::read_to_string(root.join(DISPATCH_TS_OUTPUT)).unwrap()
        );
        assert_eq!(
            render_continuity_ts(root).unwrap(),
            fs::read_to_string(root.join(CONTINUITY_TS_OUTPUT)).unwrap()
        );
        assert_eq!(
            render_coordination_ts(
                &fs::read_to_string(root.join(COORDINATION_CONTRACT)).unwrap(),
                &fs::read_to_string(root.join(MESSAGES_CONTRACT)).unwrap(),
            )
            .unwrap(),
            fs::read_to_string(root.join(COORDINATION_TS_OUTPUT)).unwrap()
        );
        assert_eq!(
            render_router_ts(&fs::read_to_string(root.join(ROUTER_CONTRACT)).unwrap()).unwrap(),
            fs::read_to_string(root.join(ROUTER_TS_OUTPUT)).unwrap()
        );
        let storage = load_dispatch_storage(
            &fs::read_to_string(root.join(DISPATCH_STORAGE_CONTRACT)).unwrap(),
        )
        .unwrap();
        let rs = output::rustfmt(
            root,
            DISPATCH_STORAGE_RS_OUTPUT,
            render_dispatch_storage_rs(&storage).unwrap(),
        )
        .unwrap();
        assert_eq!(
            rs,
            fs::read_to_string(root.join(DISPATCH_STORAGE_RS_OUTPUT)).unwrap()
        );
        let delivery_text = fs::read_to_string(root.join(DELIVERY_MANIFEST_CONTRACT)).unwrap();
        assert_eq!(
            render_delivery_manifest_ts(&delivery_text).unwrap(),
            fs::read_to_string(root.join(DELIVERY_MANIFEST_TS_OUTPUT)).unwrap()
        );
        let delivery_rs = output::rustfmt(
            root,
            DELIVERY_MANIFEST_RS_OUTPUT,
            render_delivery_manifest_rs(&delivery_text).unwrap(),
        )
        .unwrap();
        assert_eq!(
            delivery_rs,
            fs::read_to_string(root.join(DELIVERY_MANIFEST_RS_OUTPUT)).unwrap()
        );
    }
}
