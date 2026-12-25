//! Owned Overleaf MCP capability verification, source selection, binding,
//! chunk planning/verification, and receipt assembly (`overleaf_capabilities`, `overleaf`).

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::OnceLock;

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::build_ops::base64_decode_strict;
use crate::error::{PaperError, PaperResult};
use crate::security_qa::canonical_sort_json;

const MCP_MAX_DOCUMENT_BYTES: usize = 256 * 1024;
const MCP_MAX_DOCUMENT_NODES: usize = 8192;
const MCP_MAX_DOCUMENT_DEPTH: usize = 32;
const DEFAULT_OVERLEAF_SOURCES_LIMIT: usize = 16;
const DEFAULT_TRANSFER_CHUNK_BYTES: usize = 65_536;

/// Contract-backed maximum size for a single Overleaf build artifact.
///
/// Honors `PaperBuildArtifactV1.properties.size_bytes.maximum` in
/// `contracts/paper_build_v1.schema.json` when present, otherwise derives the
/// bound from `x-resource-limits.warm_state_total_bytes` (256 MiB).
pub(crate) fn max_overleaf_artifact_bytes() -> u64 {
    crate::build_runner::contract::schema()["$defs"]["PaperBuildArtifactV1"]["properties"]
        ["size_bytes"]["maximum"]
        .as_u64()
        .unwrap_or_else(|| crate::build_runner::contract::limit("warm_state_total_bytes"))
}

/// Matches `tofu-mcp-and-tooling`'s `py_json_dumps_sorted(v, false)` (`", "` / `": "`, sorted keys).
fn write_py_json_sorted_spaced(v: &Value, out: &mut String) {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => {
            out.push_str(&serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string()));
        }
        Value::Array(arr) => {
            out.push('[');
            for (i, item) in arr.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_py_json_sorted_spaced(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            for (i, k) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                out.push_str(&serde_json::to_string(k).unwrap_or_else(|_| "\"\"".to_string()));
                out.push_str(": ");
                write_py_json_sorted_spaced(&map[k], out);
            }
            out.push('}');
        }
    }
}

fn check_mcp_doc_bounds(
    v: &Value,
    depth: usize,
    nodes: &mut usize,
    string_bytes: &mut usize,
) -> Result<(), &'static str> {
    *nodes += 1;
    if depth > MCP_MAX_DOCUMENT_DEPTH || *nodes > MCP_MAX_DOCUMENT_NODES {
        return Err("MCP document exceeds its structure limit");
    }
    match v {
        Value::String(s) => {
            *string_bytes += s.len();
            if *string_bytes > MCP_MAX_DOCUMENT_BYTES {
                return Err("MCP document exceeds its byte limit");
            }
        }
        Value::Array(arr) => {
            for item in arr {
                check_mcp_doc_bounds(item, depth + 1, nodes, string_bytes)?;
            }
        }
        Value::Object(map) => {
            for (k, val) in map {
                *string_bytes += k.len();
                if *string_bytes > MCP_MAX_DOCUMENT_BYTES {
                    return Err("MCP document exceeds its byte limit");
                }
                check_mcp_doc_bounds(val, depth + 1, nodes, string_bytes)?;
            }
        }
        Value::Number(n) => {
            if let Some(f) = n.as_f64() {
                if !f.is_finite() {
                    return Err("MCP document contains a non-JSON value");
                }
            }
        }
        Value::Null | Value::Bool(_) => {}
    }
    Ok(())
}

fn encode_mcp_document(v: &Value) -> PaperResult<String> {
    let mut nodes = 0usize;
    let mut string_bytes = 0usize;
    check_mcp_doc_bounds(v, 0, &mut nodes, &mut string_bytes).map_err(|_| {
        PaperError::build_error(
            "overleaf_capability",
            "Invalid or oversized paper capability metadata",
        )
    })?;
    let mut out = String::new();
    write_py_json_sorted_spaced(v, &mut out);
    if out.len() > MCP_MAX_DOCUMENT_BYTES {
        return Err(PaperError::build_error(
            "overleaf_capability",
            "Invalid or oversized paper capability metadata",
        ));
    }
    Ok(out)
}

fn shape_schema_inner(document: &Value) -> PaperResult<Value> {
    let Some(doc_obj) = document.as_object() else {
        return Err(PaperError::build_error(
            "overleaf_capability",
            "Paper export schemas are unavailable",
        ));
    };
    let definitions: Map<String, Value> = match doc_obj.get("$defs") {
        None => Map::new(),
        Some(Value::Object(m)) => m.clone(),
        Some(_) => {
            return Err(PaperError::build_error(
                "overleaf_capability",
                "Invalid paper tool schema definitions",
            ))
        }
    };

    let mut referenced: BTreeMap<String, Option<Value>> = BTreeMap::new();
    let mut nodes = 0usize;

    fn visit(
        value: &Value,
        depth: usize,
        nodes: &mut usize,
        definitions: &Map<String, Value>,
        referenced: &mut BTreeMap<String, Option<Value>>,
    ) -> PaperResult<Value> {
        *nodes += 1;
        if depth > 32 || *nodes > 8192 {
            return Err(PaperError::build_error(
                "overleaf_capability",
                "Paper tool schema exceeds its nesting limit",
            ));
        }
        match value {
            Value::Array(arr) => {
                let mut out = Vec::with_capacity(arr.len());
                for item in arr {
                    out.push(visit(item, depth + 1, nodes, definitions, referenced)?);
                }
                Ok(Value::Array(out))
            }
            Value::Object(map) => {
                if let Some(reference) = map.get("$ref") {
                    let Some(ref_str) = reference.as_str() else {
                        return Err(PaperError::build_error(
                            "overleaf_capability",
                            "Paper tool schema requires local references",
                        ));
                    };
                    let Some(name) = ref_str.strip_prefix("#/$defs/") else {
                        return Err(PaperError::build_error(
                            "overleaf_capability",
                            "Paper tool schema requires local references",
                        ));
                    };
                    let Some(def_val) = definitions.get(name) else {
                        return Err(PaperError::build_error(
                            "overleaf_capability",
                            "Paper tool schema reference is unavailable",
                        ));
                    };
                    if !referenced.contains_key(name) {
                        referenced.insert(name.to_string(), None);
                        let shaped_def = visit(def_val, depth + 1, nodes, definitions, referenced)?;
                        referenced.insert(name.to_string(), Some(shaped_def));
                    }
                }
                let mut out = Map::new();
                for (k, v) in map {
                    out.insert(
                        k.clone(),
                        visit(v, depth + 1, nodes, definitions, referenced)?,
                    );
                }
                Ok(Value::Object(out))
            }
            other => Ok(other.clone()),
        }
    }

    let mut stripped = Map::new();
    for (k, v) in doc_obj {
        if k != "$defs" {
            stripped.insert(k.clone(), v.clone());
        }
    }
    let mut result = visit(
        &Value::Object(stripped),
        0,
        &mut nodes,
        &definitions,
        &mut referenced,
    )?;
    if !referenced.is_empty() {
        let mut defs_out = Map::new();
        for (k, v) in referenced {
            defs_out.insert(k, v.unwrap_or(Value::Null));
        }
        if let Some(obj) = result.as_object_mut() {
            obj.insert("$defs".to_string(), Value::Object(defs_out));
        }
    }
    Ok(result)
}

/// Op: `normalize_mcp_schema_shape`
pub fn normalize_mcp_schema_shape(payload: &Value) -> PaperResult<Value> {
    let doc = payload.get("document").unwrap_or(payload);
    shape_schema_inner(doc)
}

/// Op: `resolve_overleaf_enabled_capabilities`
pub fn resolve_overleaf_enabled_capabilities(payload: &Value) -> PaperResult<Value> {
    let settings = payload
        .get("settings")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mcp_enabled = matches!(settings.get("mcpEnabled"), None | Some(Value::Bool(true)));
    if !mcp_enabled {
        return Err(PaperError::build_error(
            "overleaf_capability",
            "MCP is disabled for this conversation",
        ));
    }

    let server_name = payload
        .get("server_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let catalog = payload
        .get("catalog")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let roles = payload
        .get("roles")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let expected_shapes = payload
        .get("expected_shapes")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    resolve_catalog_capabilities(server_name, catalog, &roles, &expected_shapes)
}

fn resolve_catalog_capabilities<'a>(
    server_name: &str,
    catalog: impl IntoIterator<Item = &'a Value>,
    roles: &Map<String, Value>,
    expected_shapes: &Map<String, Value>,
) -> PaperResult<Value> {
    let prefix = format!("mcp__{server_name}__");
    let mut result = Map::new();

    for row in catalog {
        let Some(row_obj) = row.as_object() else {
            continue;
        };
        if row_obj.get("server_name").and_then(Value::as_str) != Some(server_name) {
            continue;
        }
        let metadata = row_obj
            .get("meta")
            .and_then(Value::as_object)
            .and_then(|m| m.get("tofu/paper-build"))
            .and_then(Value::as_object);
        let Some(meta_obj) = metadata else {
            continue;
        };
        let sv = match meta_obj.get("schema_version") {
            Some(Value::Number(n)) if !n.is_f64() => n.as_i64(),
            _ => None,
        };
        if sv != Some(1) {
            continue;
        }
        let Some(role) = meta_obj.get("role").and_then(Value::as_str) else {
            continue;
        };
        if !roles.contains_key(role) {
            continue;
        }
        if result.contains_key(role) {
            return Err(PaperError::build_error(
                "overleaf_capability",
                "Select an unambiguous paper export capability",
            ));
        }

        let spec = &roles[role];
        let actual_input = row_obj
            .get("openai_def")
            .and_then(Value::as_object)
            .and_then(|d| d.get("function"))
            .and_then(Value::as_object)
            .and_then(|f| f.get("parameters"));
        let actual_output = row_obj.get("output_schema");
        let (Some(in_val), Some(out_val)) = (actual_input, actual_output) else {
            return Err(PaperError::build_error(
                "overleaf_capability",
                "Paper export schemas are unavailable",
            ));
        };
        if !in_val.is_object() || !out_val.is_object() {
            return Err(PaperError::build_error(
                "overleaf_capability",
                "Paper export schemas are unavailable",
            ));
        }
        let input_shape = shape_schema_inner(in_val)?;
        let output_shape = shape_schema_inner(out_val)?;

        let expected_in_name = spec.get("input").and_then(Value::as_str).unwrap_or("");
        let expected_out_name = spec.get("output").and_then(Value::as_str).unwrap_or("");
        let expected_in = expected_shapes
            .get(expected_in_name)
            .map(canonical_sort_json);
        let expected_out = expected_shapes
            .get(expected_out_name)
            .map(canonical_sort_json);
        let read_only = row_obj
            .get("read_only_hint")
            .map(crate::paper_tools::py_truthy)
            .unwrap_or(false);

        if Some(canonical_sort_json(&input_shape)) != expected_in
            || Some(canonical_sort_json(&output_shape)) != expected_out
            || read_only != (role == "read")
        {
            return Err(PaperError::build_error(
                "overleaf_capability",
                "Update the MCP paper export capability",
            ));
        }

        let Some(name) = row_obj.get("namespaced_name").and_then(Value::as_str) else {
            return Err(PaperError::build_error(
                "overleaf_capability",
                "Paper tool address does not match its connection",
            ));
        };
        if !name.starts_with(&prefix) {
            return Err(PaperError::build_error(
                "overleaf_capability",
                "Paper tool address does not match its connection",
            ));
        }

        let annotations = row_obj
            .get("annotations")
            .filter(|v| crate::paper_tools::py_truthy(v))
            .cloned()
            .unwrap_or_else(|| json!({}));

        let fingerprint = json!({
            "name": name,
            "input": input_shape,
            "output": output_shape,
            "metadata": Value::Object(meta_obj.clone()),
            "annotations": annotations,
        });
        let fingerprint_text = encode_mcp_document(&fingerprint)?;
        let mut hasher = Sha256::new();
        hasher.update(fingerprint_text.as_bytes());
        let contract_hash = hex::encode(hasher.finalize());

        result.insert(
            role.to_string(),
            json!({
                "name": name,
                "contract_hash": contract_hash,
            }),
        );
    }

    if result.len() != roles.len() || !roles.keys().all(|k| result.contains_key(k)) {
        return Err(PaperError::build_error(
            "overleaf_capability",
            "Connect an MCP server with the paper artifact capability",
        ));
    }

    Ok(Value::Object(result))
}

/// Verify the three paper-build MCP capabilities (`build`, `read`, `release`)
/// for `mcp_server` against conversation `settings` (`mcpEnabled`) and the
/// owner's resident MCP `catalog` snapshot.
pub fn resolve_overleaf_paper_capabilities(
    settings: &Value,
    catalog: &[Value],
    mcp_server: &str,
) -> PaperResult<Value> {
    let mcp_enabled = matches!(settings.get("mcpEnabled"), None | Some(Value::Bool(true)));
    if !mcp_enabled {
        return Err(PaperError::build_error(
            "overleaf_capability",
            "MCP is disabled for this conversation",
        ));
    }
    let schema = paper_build_schema();
    let roles = schema["x-mcp-tools"].as_object().expect("paper MCP roles");
    let expected_shapes = expected_paper_capability_shapes();
    let capabilities = resolve_catalog_capabilities(mcp_server, catalog, roles, expected_shapes)?;
    if !roles.keys().all(|role| {
        capabilities[role]["name"]
            .as_str()
            .is_some_and(|name| name.chars().count() <= 512)
    }) {
        return Err(PaperError::build_error(
            "overleaf_capability",
            "Paper export tool name exceeds contract limit",
        ));
    }
    Ok(capabilities)
}

fn paper_build_schema() -> &'static Value {
    static SCHEMA: OnceLock<Value> = OnceLock::new();
    SCHEMA.get_or_init(|| {
        serde_json::from_str(include_str!(
            "../../../contracts/generated/paper_build_v1.json"
        ))
        .expect("valid generated paper build contract")
    })
}

fn expected_paper_capability_shapes() -> &'static Map<String, Value> {
    static SHAPES: OnceLock<Map<String, Value>> = OnceLock::new();
    SHAPES.get_or_init(|| {
        let schema = paper_build_schema();
        let definitions = &schema["$defs"];
        let roles = schema["x-mcp-tools"].as_object().expect("paper MCP roles");
        roles
            .values()
            .flat_map(|role| [&role["input"], &role["output"]])
            .map(|name| {
                let name = name.as_str().expect("paper MCP definition name");
                let mut definition = definitions[name].clone();
                definition["$defs"] = definitions.clone();
                let shape = shape_schema_inner(&definition).expect("valid paper MCP schema");
                (name.to_owned(), canonical_sort_json(&shape))
            })
            .collect()
    })
}

#[derive(Debug, Default)]
pub struct CachedOverleafDiscovery {
    pub documents: Vec<Value>,
    pub servers: Vec<String>,
}

/// Project saved Overleaf sources from a full cached MCP inventory. The caller
/// supplies conversation settings and a resident snapshot from the same owner
/// and tenant. This function has no tool or storage access.
pub fn discover_cached_overleaf_sources(
    settings: &Value,
    catalog: &[Value],
) -> PaperResult<CachedOverleafDiscovery> {
    if !matches!(settings.get("mcpEnabled"), None | Some(Value::Bool(true))) {
        return Ok(CachedOverleafDiscovery::default());
    }
    let mut catalog_by_server: BTreeMap<&str, Vec<&Value>> = BTreeMap::new();
    for row in catalog {
        if let Some(server) = row["server_name"]
            .as_str()
            .filter(|name| !name.is_empty() && name.chars().count() <= 160)
        {
            catalog_by_server.entry(server).or_default().push(row);
        }
    }
    if catalog_by_server.is_empty() {
        return Ok(CachedOverleafDiscovery::default());
    }
    let schema = paper_build_schema();
    let roles = schema["x-mcp-tools"].as_object().expect("paper MCP roles");
    let expected_shapes = expected_paper_capability_shapes();
    let capabilities: BTreeMap<&str, Value> = catalog_by_server
        .into_iter()
        .filter_map(|(server, rows)| {
            resolve_catalog_capabilities(server, rows, roles, expected_shapes)
                .ok()
                .filter(|verified| {
                    roles.keys().all(|role| {
                        verified[role]["name"]
                            .as_str()
                            .is_some_and(|name| name.chars().count() <= 512)
                    })
                })
                .map(|capabilities| (server, capabilities))
        })
        .collect();
    if capabilities.is_empty() {
        return Ok(CachedOverleafDiscovery::default());
    }

    let max_sources = schema["x-resource-limits"]["overleaf_sources"]
        .as_u64()
        .expect("paper Overleaf source limit") as usize;
    let sources = validate_overleaf_sources_inner(settings, max_sources)?;
    let mut documents = Vec::new();
    for source in sources {
        let entry = source.as_object().expect("checked Overleaf source");
        let server = source["mcp_server"].as_str().unwrap_or_default();
        let has_contract_fields = entry.len() == 4
            && source["project_id"].as_str().is_some_and(|id| {
                id.len() == 24
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            })
            && entry.get("main_file").is_some_and(|main| {
                main.is_null()
                    || main
                        .as_str()
                        .is_some_and(|main| main.chars().count() <= 512)
            });
        if has_contract_fields
            && capabilities
                .get(server)
                .is_some_and(|current| source.get("capabilities") == Some(current))
        {
            documents.push(build_overleaf_source_document(&source)?);
        }
    }
    Ok(CachedOverleafDiscovery {
        documents,
        servers: capabilities
            .keys()
            .map(|server| (*server).to_owned())
            .collect(),
    })
}

fn normalize_overleaf_main_file_inner(value: Option<&Value>) -> PaperResult<Option<String>> {
    let Some(v) = value else {
        return Ok(None);
    };
    if v.is_null() {
        return Ok(None);
    }
    let Some(raw) = v.as_str() else {
        return Err(PaperError::build_error(
            "overleaf_main_file",
            "Choose a relative Overleaf main document",
        ));
    };
    if raw.starts_with('/')
        || raw.contains('\\')
        || raw.contains(':')
        || raw.chars().any(|c| (c as u32) < 32)
    {
        return Err(PaperError::build_error(
            "overleaf_main_file",
            "Choose a relative Overleaf main document",
        ));
    }
    let mut parts: Vec<&str> = Vec::new();
    for part in raw.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            return Err(PaperError::build_error(
                "overleaf_main_file",
                "Choose a relative Overleaf main document",
            ));
        }
        parts.push(part);
    }
    let posix = if parts.is_empty() {
        ".".to_string()
    } else {
        parts.join("/")
    };
    let ext = Path::new(&posix)
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy().to_ascii_lowercase()))
        .unwrap_or_default();
    if ext != ".tex" && ext != ".ltx" {
        return Err(PaperError::build_error(
            "overleaf_main_file",
            "Choose a relative Overleaf main document",
        ));
    }
    Ok(Some(posix))
}

/// Op: `normalize_overleaf_main_file`
pub fn normalize_overleaf_main_file(payload: &Value) -> PaperResult<Value> {
    let normalized = normalize_overleaf_main_file_inner(payload.get("value"))?;
    Ok(match normalized {
        Some(s) => Value::String(s),
        None => Value::Null,
    })
}

fn validate_overleaf_sources_inner(
    settings: &Value,
    max_sources: usize,
) -> PaperResult<Vec<Value>> {
    let values = match settings.get("paperOverleafSources") {
        None => Vec::new(),
        Some(Value::Array(arr)) => arr.clone(),
        Some(_) => {
            return Err(PaperError::build_error(
                "overleaf_binding",
                "Invalid Overleaf project selections",
            ))
        }
    };
    if values.len() > max_sources {
        return Err(PaperError::build_error(
            "overleaf_binding",
            "Invalid Overleaf project selections",
        ));
    }
    let mut keys: HashSet<(String, String)> = HashSet::new();
    for source in &values {
        let Some(obj) = source.as_object() else {
            return Err(PaperError::build_error(
                "overleaf_binding",
                "Invalid Overleaf project selections",
            ));
        };
        let mf_val = obj.get("main_file");
        let norm = normalize_overleaf_main_file_inner(mf_val)?;
        let expected_val = match norm {
            Some(s) => Value::String(s),
            None => Value::Null,
        };
        if mf_val.unwrap_or(&Value::Null) != &expected_val {
            return Err(PaperError::build_error(
                "overleaf_binding",
                "Invalid Overleaf main document selection",
            ));
        }
        let server = obj
            .get("mcp_server")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let project_id = obj
            .get("project_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if !keys.insert((server, project_id)) {
            return Err(PaperError::build_error(
                "overleaf_binding",
                "Duplicate Overleaf project selection",
            ));
        }
    }
    Ok(values)
}

/// Op: `validate_overleaf_sources`
pub fn validate_overleaf_sources(payload: &Value) -> PaperResult<Value> {
    let settings = payload.get("settings").unwrap_or(&Value::Null);
    let max_sources = payload
        .get("max_sources")
        .and_then(Value::as_u64)
        .map(|u| u as usize)
        .unwrap_or(DEFAULT_OVERLEAF_SOURCES_LIMIT);
    let sources = validate_overleaf_sources_inner(settings, max_sources)?;
    Ok(Value::Array(sources))
}

/// Op: `build_overleaf_source_document`
pub fn build_overleaf_source_document(payload: &Value) -> PaperResult<Value> {
    let source = payload.get("source").unwrap_or(payload);
    let project_id = source
        .get("project_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let mcp_server = source
        .get("mcp_server")
        .and_then(Value::as_str)
        .unwrap_or("");
    let main_file = source.get("main_file").cloned().unwrap_or(Value::Null);
    let short_pid: String = project_id.chars().take(8).collect();
    let label = match main_file.as_str() {
        Some(mf) if !mf.is_empty() => format!("{mcp_server} / {short_pid} / {mf}"),
        _ => format!("{mcp_server} / {short_pid}"),
    };
    Ok(json!({
        "source": "overleaf",
        "project_id": project_id,
        "mcp_server": mcp_server,
        "main_file": main_file,
        "label": label,
    }))
}

/// Op: `resolve_overleaf_bound_source`
pub fn resolve_overleaf_bound_source(payload: &Value) -> PaperResult<Value> {
    let req = payload
        .get("payload")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let settings = payload.get("settings").unwrap_or(&Value::Null);
    let max_sources = payload
        .get("max_sources")
        .and_then(Value::as_u64)
        .map(|u| u as usize)
        .unwrap_or(DEFAULT_OVERLEAF_SOURCES_LIMIT);
    let sources = validate_overleaf_sources_inner(settings, max_sources)?;

    let project_id = req.get("project_id").and_then(Value::as_str).unwrap_or("");
    let mcp_server = req
        .get("mcp_server")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());

    let selected: Vec<Value> = sources
        .into_iter()
        .filter(|s| {
            s.get("project_id").and_then(Value::as_str) == Some(project_id)
                && mcp_server
                    .map(|srv| s.get("mcp_server").and_then(Value::as_str) == Some(srv))
                    .unwrap_or(true)
        })
        .collect();

    if selected.len() != 1 {
        return Err(PaperError::build_error(
            "overleaf_binding",
            "Select this Overleaf project in the current conversation",
        ));
    }
    let source = selected.into_iter().next().expect("len == 1");
    if let Some(req_mf) = req
        .get("main_file")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        if source.get("main_file").and_then(Value::as_str) != Some(req_mf) {
            return Err(PaperError::build_error(
                "overleaf_binding",
                "Select the requested Overleaf main document first",
            ));
        }
    }

    if let Some(current_caps) = payload.get("current_capabilities").filter(|v| !v.is_null()) {
        let saved_caps = source.get("capabilities").unwrap_or(&Value::Null);
        if canonical_sort_json(saved_caps) != canonical_sort_json(current_caps) {
            return Err(PaperError::build_error(
                "overleaf_capability",
                "Paper export capability changed; select the project again",
            ));
        }
    }

    Ok(source)
}

/// Op: `plan_overleaf_source_mutation`
pub fn plan_overleaf_source_mutation(payload: &Value) -> PaperResult<Value> {
    let action = payload.get("action").and_then(Value::as_str).unwrap_or("");
    let mut current = payload
        .get("current")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let max_sources = payload
        .get("max_sources")
        .and_then(Value::as_u64)
        .map(|u| u as usize)
        .unwrap_or(DEFAULT_OVERLEAF_SOURCES_LIMIT);

    match action {
        "select" => {
            let mcp_enabled = matches!(current.get("mcpEnabled"), None | Some(Value::Bool(true)));
            if !mcp_enabled {
                return Err(PaperError::build_error(
                    "overleaf_capability",
                    "MCP is disabled for this conversation",
                ));
            }
            let source = payload.get("source").cloned().unwrap_or(Value::Null);
            let selected = payload.get("selected").cloned().unwrap_or(Value::Null);
            let target_server = source
                .get("mcp_server")
                .and_then(Value::as_str)
                .unwrap_or("");
            let target_pid = source
                .get("project_id")
                .and_then(Value::as_str)
                .unwrap_or("");

            let existing =
                validate_overleaf_sources_inner(&Value::Object(current.clone()), max_sources)?;
            let mut filtered: Vec<Value> = existing
                .into_iter()
                .filter(|v| {
                    !(v.get("mcp_server").and_then(Value::as_str) == Some(target_server)
                        && v.get("project_id").and_then(Value::as_str) == Some(target_pid))
                })
                .collect();
            if filtered.len() >= max_sources {
                return Err(PaperError::build_error(
                    "overleaf_binding",
                    "Overleaf project selection limit reached",
                ));
            }
            filtered.push(source);
            current.insert("paperOverleafSources".to_string(), Value::Array(filtered));
            current.insert("paperDocument".to_string(), selected);
            Ok(Value::Object(current))
        }
        "remove" => {
            let target_server = payload
                .get("mcp_server")
                .and_then(Value::as_str)
                .unwrap_or("");
            let target_pid = payload
                .get("project_id")
                .and_then(Value::as_str)
                .unwrap_or("");

            let existing =
                validate_overleaf_sources_inner(&Value::Object(current.clone()), max_sources)?;
            let filtered: Vec<Value> = existing
                .into_iter()
                .filter(|v| {
                    !(v.get("mcp_server").and_then(Value::as_str) == Some(target_server)
                        && v.get("project_id").and_then(Value::as_str) == Some(target_pid))
                })
                .collect();
            current.insert("paperOverleafSources".to_string(), Value::Array(filtered));
            let should_clear = current
                .get("paperDocument")
                .and_then(Value::as_object)
                .map(|doc| {
                    doc.get("source").and_then(Value::as_str) == Some("overleaf")
                        && doc.get("mcp_server").and_then(Value::as_str) == Some(target_server)
                        && doc.get("project_id").and_then(Value::as_str) == Some(target_pid)
                })
                .unwrap_or(false);
            if should_clear {
                current.remove("paperDocument");
            }
            Ok(Value::Object(current))
        }
        other => Err(PaperError::value_error(format!(
            "unknown overleaf mutation action: {other:?}"
        ))),
    }
}

/// Op: `bind_overleaf_identity`
pub fn bind_overleaf_identity(payload: &Value) -> PaperResult<Value> {
    let req = payload
        .get("payload")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let engine = req.get("engine").and_then(Value::as_str).unwrap_or("auto");
    let has_project_root = req
        .get("project_root")
        .map(crate::paper_tools::py_truthy)
        .unwrap_or(false);
    let has_project_path = req
        .get("project_path")
        .map(crate::paper_tools::py_truthy)
        .unwrap_or(false);
    if engine != "auto" || has_project_root || has_project_path {
        return Err(PaperError::build_error(
            "overleaf_capability",
            "Use the selected Overleaf project and its compiler settings",
        ));
    }

    let owner_user_id = payload
        .get("owner_user_id")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let source = payload.get("source").unwrap_or(&Value::Null);
    let identity = json!({
        "owner": owner_user_id,
        "target": "overleaf",
        "server": source.get("mcp_server").cloned().unwrap_or(Value::Null),
        "project": source.get("project_id").cloned().unwrap_or(Value::Null),
        "main": source.get("main_file").cloned().unwrap_or(Value::Null),
    });
    let sorted = canonical_sort_json(&identity);
    let encoded = serde_json::to_string(&sorted).unwrap_or_else(|_| "{}".to_string());
    let mut hasher = Sha256::new();
    hasher.update(encoded.as_bytes());
    let document_id = hex::encode(hasher.finalize());

    Ok(json!({
        "document_id": document_id,
    }))
}

/// Op: `plan_overleaf_chunk_reads`
pub fn plan_overleaf_chunk_reads(payload: &Value) -> PaperResult<Value> {
    let artifacts = payload
        .get("artifacts")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let chunk_bytes = payload
        .get("transfer_chunk_bytes")
        .and_then(Value::as_u64)
        .map(|u| u.max(1))
        .unwrap_or(DEFAULT_TRANSFER_CHUNK_BYTES as u64);
    let max_artifact_bytes = max_overleaf_artifact_bytes();
    let max_total_bytes = max_artifact_bytes.saturating_mul(3);
    // Derive the chunk-count safety bound purely from contract limits so tiny
    // caller-supplied chunk sizes cannot trigger millions of plan entries.
    let default_chunk = crate::build_runner::contract::limit("transfer_chunk_bytes").max(1);
    let max_plan_chunks = max_total_bytes
        .saturating_add(default_chunk - 1)
        .saturating_div(default_chunk)
        .max(1);

    let mut plan: Vec<Value> = Vec::new();
    let mut spool_offset: u64 = 0;

    for artifact in artifacts {
        let name = artifact.get("name").and_then(Value::as_str).unwrap_or("");
        let Some(size_bytes) = artifact.get("size_bytes").and_then(Value::as_u64) else {
            return Err(PaperError::build_error(
                "transfer_data",
                "Overleaf artifact size is missing or invalid",
            ));
        };
        if size_bytes > max_artifact_bytes {
            return Err(PaperError::build_error(
                "transfer_data",
                format!(
                    "Overleaf artifact size {size_bytes} exceeds contract limit {max_artifact_bytes}"
                ),
            ));
        }
        let next_total = spool_offset.checked_add(size_bytes).ok_or_else(|| {
            PaperError::build_error("transfer_data", "Overleaf artifact spool size overflow")
        })?;
        if next_total > max_total_bytes {
            return Err(PaperError::build_error(
                "transfer_data",
                "Overleaf total artifact size exceeds contract limit",
            ));
        }
        let chunks_for_artifact = if size_bytes == 0 {
            0
        } else {
            size_bytes
                .saturating_sub(1)
                .checked_div(chunk_bytes)
                .and_then(|q| q.checked_add(1))
                .ok_or_else(|| {
                    PaperError::build_error("transfer_data", "Overleaf chunk count overflow")
                })?
        };
        if (plan.len() as u64)
            .checked_add(chunks_for_artifact)
            .is_none_or(|total| total > max_plan_chunks)
        {
            return Err(PaperError::build_error(
                "transfer_data",
                "Overleaf chunk read plan exceeds contract bound",
            ));
        }
        let mut offset: u64 = 0;
        while offset < size_bytes {
            let expected_size = chunk_bytes.min(size_bytes - offset);
            let next_offset = offset.checked_add(expected_size).ok_or_else(|| {
                PaperError::build_error("transfer_data", "Overleaf chunk offset overflow")
            })?;
            let eof = next_offset == size_bytes;
            plan.push(json!({
                "artifact": name,
                "size_bytes": size_bytes,
                "offset": offset,
                "spool_offset": spool_offset,
                "expected_size": expected_size,
                "eof": eof,
            }));
            spool_offset = spool_offset.checked_add(expected_size).ok_or_else(|| {
                PaperError::build_error("transfer_data", "Overleaf spool offset overflow")
            })?;
            offset = next_offset;
        }
    }

    Ok(json!({
        "chunks": plan,
        "total_spool_bytes": spool_offset,
    }))
}

/// Op: `verify_overleaf_chunk`
pub fn verify_overleaf_chunk(payload: &Value) -> PaperResult<Value> {
    let chunk = payload
        .get("chunk")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            PaperError::build_error(
                "build_identity",
                "MCP artifact chunk does not match its leased build",
            )
        })?;
    let identity = payload
        .get("identity")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let artifact_name = payload
        .get("artifact_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let artifact_size = payload
        .get("artifact_size")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let offset = payload.get("offset").and_then(Value::as_u64).unwrap_or(0);
    let chunk_bytes = payload
        .get("transfer_chunk_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_TRANSFER_CHUNK_BYTES as u64);

    let expected_size = chunk_bytes.min(artifact_size.saturating_sub(offset));
    let expected_eof = offset.saturating_add(expected_size) == artifact_size;

    for (k, v) in &identity {
        if chunk.get(k) != Some(v) {
            return Err(PaperError::build_error(
                "build_identity",
                "MCP artifact chunk does not match its leased build",
            ));
        }
    }
    if chunk.get("artifact").and_then(Value::as_str) != Some(artifact_name)
        || chunk.get("offset").and_then(Value::as_u64) != Some(offset)
        || chunk.get("eof").and_then(Value::as_bool) != Some(expected_eof)
    {
        return Err(PaperError::build_error(
            "build_identity",
            "MCP artifact chunk does not match its leased build",
        ));
    }

    let Some(data_b64) = chunk.get("data").and_then(Value::as_str) else {
        return Err(PaperError::build_error(
            "transfer_data",
            "MCP artifact chunk is incomplete or corrupt",
        ));
    };
    let decoded = base64_decode_strict(data_b64).map_err(|_| {
        PaperError::build_error(
            "transfer_data",
            "MCP artifact chunk is incomplete or corrupt",
        )
    })?;
    if decoded.len() as u64 != expected_size {
        return Err(PaperError::build_error(
            "transfer_data",
            "MCP artifact chunk is incomplete or corrupt",
        ));
    }

    Ok(json!({
        "ok": true,
        "decoded_len": decoded.len(),
        "expected_size": expected_size,
        "eof": expected_eof,
    }))
}

/// Op: `build_overleaf_receipt`
pub fn build_overleaf_receipt(payload: &Value) -> PaperResult<Value> {
    let manifest = payload
        .get("manifest")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            PaperError::build_error(
                "build_identity",
                "MCP paper build identity does not match the request",
            )
        })?;
    let identity = payload
        .get("identity")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    for (k, v) in &identity {
        if manifest.get(k) != Some(v) {
            return Err(PaperError::build_error(
                "build_identity",
                "MCP paper build identity does not match the request",
            ));
        }
    }

    let doc_main = payload
        .get("document_main_file")
        .and_then(Value::as_str)
        .unwrap_or("");
    let manifest_main = manifest.get("main_file").and_then(Value::as_str);
    if !doc_main.is_empty() {
        if let Some(mm) = manifest_main {
            if mm != doc_main {
                return Err(PaperError::build_error(
                    "overleaf_main_file",
                    "Overleaf compiled a different main document",
                ));
            }
        }
    }

    let owner_user_id = payload
        .get("owner_user_id")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let document_id = payload
        .get("document_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let build_id = payload
        .get("build_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let started_at = payload
        .get("started_at")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let completed_at = payload
        .get("completed_at")
        .and_then(Value::as_i64)
        .unwrap_or(started_at);

    let status = manifest
        .get("compile_status")
        .and_then(Value::as_str)
        .unwrap_or("failed");
    let effective_main = manifest_main.filter(|s| !s.is_empty()).unwrap_or(doc_main);
    let diagnostics = if status == "success" {
        json!([])
    } else {
        json!([{
            "severity": "error",
            "code": "overleaf_compile_failed",
            "message": "Overleaf compilation failed; inspect the build log",
            "file": manifest_main.unwrap_or(""),
            "line": Value::Null,
        }])
    };

    Ok(json!({
        "schema_version": 1,
        "owner_user_id": owner_user_id,
        "document_id": document_id,
        "build_id": build_id,
        "target": "overleaf",
        "source_digest": Value::Null,
        "version_verified": false,
        "main_file": effective_main,
        "engine": "remote",
        "toolchain": "remote (unverified)",
        "remote_build_id": manifest.get("remote_build_id").cloned().unwrap_or(Value::Null),
        "status": status,
        "started_at": started_at,
        "completed_at": completed_at,
        "artifacts": manifest.get("artifacts").cloned().unwrap_or_else(|| json!([])),
        "diagnostics": diagnostics,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAVED_PROJECT: &str = "91b2d3207f1f24d2bd0af343";

    fn paper_catalog(server: &str) -> Vec<Value> {
        let schema = paper_build_schema();
        let definitions = &schema["$defs"];
        let definition = |name: &Value| {
            let mut document = definitions[name.as_str().unwrap()].clone();
            document["$defs"] = definitions.clone();
            document
        };
        schema["x-mcp-tools"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(role, spec)| {
                let tool = spec["name"].as_str().unwrap();
                let name = format!("mcp__{server}__{tool}");
                json!({
                    "server_name":server,
                    "namespaced_name":name,
                    "openai_def":{"function":{"parameters":definition(&spec["input"])}},
                    "output_schema":definition(&spec["output"]),
                    "meta":{"tofu/paper-build":{"schema_version":1,"role":role}},
                    "read_only_hint":role == "read",
                    "annotations":{"readOnlyHint":role == "read"},
                    "schema_hash":"ignored-provider-assertion",
                })
            })
            .collect()
    }

    fn saved_settings(catalog: &[Value]) -> Value {
        let capabilities = resolve_catalog_capabilities(
            "paper",
            catalog,
            paper_build_schema()["x-mcp-tools"].as_object().unwrap(),
            expected_paper_capability_shapes(),
        )
        .unwrap();
        json!({"paperOverleafSources":[{
            "project_id":SAVED_PROJECT,"mcp_server":"paper","main_file":"sections/main.tex",
            "capabilities":capabilities,
        }]})
    }

    #[test]
    fn cached_discovery_requires_exact_saved_grants_and_catalog_roles() {
        let catalog = paper_catalog("paper");
        let mut settings = saved_settings(&catalog);
        let mut other = settings["paperOverleafSources"][0].clone();
        other["project_id"] = json!("bbbbbbbbbbbbbbbbbbbbbbbb");
        other["capabilities"]["build"]["contract_hash"] = json!("0".repeat(64));
        settings["paperOverleafSources"]
            .as_array_mut()
            .unwrap()
            .push(other);
        let mut with_unowned_server = catalog.clone();
        with_unowned_server.extend(paper_catalog("another"));
        let discovery = discover_cached_overleaf_sources(&settings, &with_unowned_server).unwrap();
        assert_eq!(discovery.servers, ["another", "paper"]);
        assert_eq!(
            discovery.documents,
            [json!({
                "source":"overleaf","project_id":SAVED_PROJECT,"mcp_server":"paper",
                "main_file":"sections/main.tex","label":"paper / 91b2d320 / sections/main.tex",
            })]
        );

        let missing = discover_cached_overleaf_sources(&settings, &catalog[1..]).unwrap();
        assert!(missing.documents.is_empty());
        assert!(missing.servers.is_empty());
        let mut duplicate = catalog.clone();
        duplicate.push(catalog[0].clone());
        assert!(discover_cached_overleaf_sources(&settings, &duplicate)
            .unwrap()
            .servers
            .is_empty());

        let mut schema_drift = catalog.clone();
        schema_drift[0]["output_schema"]["title"] = json!("Different schema");
        assert!(discover_cached_overleaf_sources(&settings, &schema_drift)
            .unwrap()
            .servers
            .is_empty());
        let mut role_drift = catalog.clone();
        let read_only = role_drift[0]["read_only_hint"].as_bool().unwrap();
        role_drift[0]["read_only_hint"] = json!(!read_only);
        assert!(discover_cached_overleaf_sources(&settings, &role_drift)
            .unwrap()
            .servers
            .is_empty());

        let mut annotation_drift = catalog.clone();
        annotation_drift[0]["annotations"]["idempotentHint"] = json!(true);
        let changed = discover_cached_overleaf_sources(&settings, &annotation_drift).unwrap();
        assert_eq!(changed.servers, ["paper"]);
        assert!(changed.documents.is_empty());

        settings["mcpEnabled"] = json!(false);
        let disabled = discover_cached_overleaf_sources(&settings, &catalog).unwrap();
        assert!(disabled.documents.is_empty());
        assert!(disabled.servers.is_empty());
    }

    #[test]
    fn cached_discovery_preserves_grant_path_and_duplicate_checks() {
        let catalog = paper_catalog("paper");
        let mut settings = saved_settings(&catalog);
        let duplicate = settings["paperOverleafSources"][0].clone();
        settings["paperOverleafSources"]
            .as_array_mut()
            .unwrap()
            .push(duplicate);
        let dup_err = discover_cached_overleaf_sources(&settings, &catalog).unwrap_err();
        assert_eq!(dup_err.error_type, "BuildError");
        assert_eq!(dup_err.code(), Some("overleaf_binding"));

        let mut malformed = saved_settings(&catalog);
        malformed["paperOverleafSources"][0]["main_file"] = json!("sections/./main.tex");
        let path_err = discover_cached_overleaf_sources(&malformed, &catalog).unwrap_err();
        assert_eq!(path_err.error_type, "BuildError");
        assert_eq!(path_err.code(), Some("overleaf_binding"));

        malformed["paperOverleafSources"][0]["main_file"] = Value::Null;
        malformed["paperOverleafSources"][0]["project_id"] = json!("other-project");
        assert!(discover_cached_overleaf_sources(&malformed, &catalog)
            .unwrap()
            .documents
            .is_empty());
    }

    #[test]
    fn overleaf_main_file_and_chunk_verification() {
        assert_eq!(
            normalize_overleaf_main_file(&json!({"value": "sections/main.tex"})).unwrap(),
            "sections/main.tex"
        );
        assert_eq!(
            normalize_overleaf_main_file(&json!({"value": null})).unwrap(),
            Value::Null
        );
        for bad in [
            json!({"value": "../main.tex"}),
            json!({"value": "/abs/main.tex"}),
            json!({"value": "sections\\main.tex"}),
            json!({"value": "main.pdf"}),
            json!({"value": 42}),
        ] {
            let err = normalize_overleaf_main_file(&bad).unwrap_err();
            assert_eq!(err.error_type, "BuildError");
            assert_eq!(err.code(), Some("overleaf_main_file"));
            assert_eq!(err.message, "Choose a relative Overleaf main document");
        }

        let plan = plan_overleaf_chunk_reads(&json!({
            "artifacts": [{"name": "document.pdf", "size_bytes": 10}],
            "transfer_chunk_bytes": 4,
        }))
        .unwrap();
        assert_eq!(plan["chunks"].as_array().unwrap().len(), 3);
        assert_eq!(plan["chunks"][2]["expected_size"], 2);
        assert_eq!(plan["chunks"][2]["eof"], true);

        let verified = verify_overleaf_chunk(&json!({
            "chunk": {
                "schema_version": 1,
                "owner_user_id": 7,
                "project_id": "p1",
                "request_id": "r1",
                "artifact": "document.pdf",
                "offset": 0,
                "eof": true,
                "data": "SGVsbG8="
            },
            "identity": {"schema_version": 1, "owner_user_id": 7, "project_id": "p1", "request_id": "r1"},
            "artifact_name": "document.pdf",
            "artifact_size": 5,
            "offset": 0,
            "transfer_chunk_bytes": 65536,
        }))
        .unwrap();
        assert_eq!(verified["decoded_len"], 5);

        // Wrong owner identity in chunk fails closed with typed BuildError.
        let wrong_owner = verify_overleaf_chunk(&json!({
            "chunk": {
                "schema_version": 1,
                "owner_user_id": 99,
                "project_id": "p1",
                "request_id": "r1",
                "artifact": "document.pdf",
                "offset": 0,
                "eof": true,
                "data": "SGVsbG8="
            },
            "identity": {"schema_version": 1, "owner_user_id": 7, "project_id": "p1", "request_id": "r1"},
            "artifact_name": "document.pdf",
            "artifact_size": 5,
            "offset": 0,
            "transfer_chunk_bytes": 65536,
        }))
        .unwrap_err();
        assert_eq!(wrong_owner.error_type, "BuildError");
        assert_eq!(wrong_owner.code(), Some("build_identity"));
    }

    #[test]
    fn mcp_schema_shape_filters_unused_defs() {
        let shaped = normalize_mcp_schema_shape(&json!({
            "document": {
                "type": "object",
                "properties": {"a": {"$ref": "#/$defs/Used"}},
                "$defs": {
                    "Used": {"type": "string"},
                    "Unused": {"type": "number"},
                }
            }
        }))
        .unwrap();
        let defs = shaped["$defs"].as_object().unwrap();
        assert!(defs.contains_key("Used"));
        assert!(!defs.contains_key("Unused"));
    }

    #[test]
    fn resolve_overleaf_paper_capabilities_verifies_roles_and_mcp_enabled() {
        let catalog = paper_catalog("overleaf");
        let caps = resolve_overleaf_paper_capabilities(&json!({}), &catalog, "overleaf").unwrap();
        for role in ["build", "read", "release"] {
            assert!(caps[role]["name"]
                .as_str()
                .is_some_and(|n| n.starts_with("mcp__overleaf__")));
            assert_eq!(caps[role]["contract_hash"].as_str().unwrap().len(), 64);
        }

        let err = resolve_overleaf_paper_capabilities(
            &json!({"mcpEnabled": false}),
            &catalog,
            "overleaf",
        )
        .unwrap_err();
        assert_eq!(err.code(), Some("overleaf_capability"));

        let missing =
            resolve_overleaf_paper_capabilities(&json!({}), &catalog[1..], "overleaf").unwrap_err();
        assert_eq!(missing.code(), Some("overleaf_capability"));

        let wrong_server =
            resolve_overleaf_paper_capabilities(&json!({}), &catalog, "other").unwrap_err();
        assert_eq!(wrong_server.code(), Some("overleaf_capability"));
    }

    #[test]
    fn plan_overleaf_chunk_reads_rejects_unbounded_and_overflowing_sizes() {
        let max_bytes = max_overleaf_artifact_bytes();
        let huge = plan_overleaf_chunk_reads(&json!({
            "artifacts": [{"name": "document.pdf", "size_bytes": i64::MAX}],
            "transfer_chunk_bytes": 65536,
        }))
        .unwrap_err();
        assert_eq!(huge.code(), Some("transfer_data"));

        let over_limit = plan_overleaf_chunk_reads(&json!({
            "artifacts": [{"name": "document.pdf", "size_bytes": max_bytes + 1}],
            "transfer_chunk_bytes": 65536,
        }))
        .unwrap_err();
        assert_eq!(over_limit.code(), Some("transfer_data"));

        let missing_size = plan_overleaf_chunk_reads(&json!({
            "artifacts": [{"name": "document.pdf"}],
        }))
        .unwrap_err();
        assert_eq!(missing_size.code(), Some("transfer_data"));
    }
}
