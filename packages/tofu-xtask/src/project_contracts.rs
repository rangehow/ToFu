//! Renderers for project dispatch, continuity, and segmented dispatch storage contracts.
//! Mirrors `scripts/gen_project_dispatch_contract.py`,
//! `scripts/gen_project_continuity_contract.py`, and
//! `scripts/gen_project_dispatch_storage.py`.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::Path;

use serde_json::Value;

use crate::json;
use crate::json_schema_ts::resolve_pointer;
use crate::python::{python_json_ascii, python_json_ascii_string, python_pformat};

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

pub const DISPATCH_STORAGE_CONTRACT: &str = "contracts/project_dispatch_storage_v2.json";
pub const DISPATCH_STORAGE_PY_OUTPUT: &str = "lib/storage/generated_project_dispatch_contract.py";
pub const DISPATCH_STORAGE_RS_OUTPUT: &str =
    "packages/tofu-db/src/generated_project_dispatch_storage.rs";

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
        String::from("// Generated by scripts/gen_project_dispatch_contract.py; do not edit.\n");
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
        String::from("// Generated by scripts/gen_project_continuity_contract.py; do not edit.\n");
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

pub fn render_dispatch_storage_py(spec: &Value) -> String {
    format!(
        "\"\"\"Generated by scripts/gen_project_dispatch_storage.py; do not edit.\"\"\"\nSPEC = {}\n",
        python_pformat(spec, 100, false)
    )
}

pub fn render_dispatch_storage_rs(spec: &Value) -> Result<String, String> {
    let obj = json::object(spec, DISPATCH_STORAGE_CONTRACT)?;
    let fmt = json::string(
        json::field(obj, "format", DISPATCH_STORAGE_CONTRACT)?,
        "format",
    )?;
    let mut lines = vec![
        "//! Generated by scripts/gen_project_dispatch_storage.py; do not edit.".to_string(),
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
        let storage = load_dispatch_storage(
            &fs::read_to_string(root.join(DISPATCH_STORAGE_CONTRACT)).unwrap(),
        )
        .unwrap();
        assert_eq!(
            render_dispatch_storage_py(&storage),
            fs::read_to_string(root.join(DISPATCH_STORAGE_PY_OUTPUT)).unwrap()
        );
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
    }
}
