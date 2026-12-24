#![forbid(unsafe_code)]
//! Overleaf MCP wire schema definitions, strict validation, and main-file recovery.

use crate::error::{RpcError, RpcResult};
use crate::overleaf_mcp::json_schema::{as_strict_i64, validate_schema};
use serde_json::{Map, Value};
use std::sync::OnceLock;

pub const PAPER_BUILD_SCHEMA_STR: &str =
    include_str!("../../../../contracts/generated/paper_build_v1.json");

pub const FILE_RECEIPTS_SCHEMA_STR: &str =
    include_str!("../../../../contracts/generated/file_receipts_v1.json");

pub fn export_err(code: &str) -> RpcError {
    RpcError::custom("ExportError", code)
}

pub fn write_err(code: &str) -> RpcError {
    RpcError::custom("WriteError", code)
}

pub fn paper_build_schema() -> &'static Value {
    static SCHEMA: OnceLock<Value> = OnceLock::new();
    SCHEMA.get_or_init(|| {
        serde_json::from_str(PAPER_BUILD_SCHEMA_STR)
            .expect("embedded paper_build_v1.json must be valid JSON")
    })
}

pub fn file_receipts_schema() -> &'static Value {
    static SCHEMA: OnceLock<Value> = OnceLock::new();
    SCHEMA.get_or_init(|| {
        serde_json::from_str(FILE_RECEIPTS_SCHEMA_STR)
            .expect("embedded file_receipts_v1.json must be valid JSON")
    })
}

pub fn paper_limit(name: &str) -> u64 {
    paper_build_schema()["x-resource-limits"][name]
        .as_u64()
        .unwrap_or(0)
}

pub fn file_limit(name: &str) -> u64 {
    file_receipts_schema()["x-resource-limits"][name]
        .as_u64()
        .unwrap_or(0)
}

fn collect_refs(value: &Value, all_defs: &Map<String, Value>, collected: &mut Map<String, Value>) {
    match value {
        Value::Array(items) => {
            for item in items {
                collect_refs(item, all_defs, collected);
            }
        }
        Value::Object(map) => {
            if let Some(reference) = map.get("$ref").and_then(Value::as_str) {
                if let Some(key) = reference.strip_prefix("#/$defs/") {
                    if !collected.contains_key(key) {
                        if let Some(def) = all_defs.get(key) {
                            collected.insert(key.to_string(), def.clone());
                            collect_refs(def, all_defs, collected);
                        }
                    }
                }
            }
            for item in map.values() {
                collect_refs(item, all_defs, collected);
            }
        }
        _ => {}
    }
}

pub fn build_paper_definition(name: &str) -> RpcResult<Value> {
    let all_defs = paper_build_schema()
        .get("$defs")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::key_error("$defs"))?;
    let base = all_defs
        .get(name)
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::key_error(name))?;
    let mut result = base.clone();
    let mut definitions = Map::new();
    collect_refs(&Value::Object(result.clone()), all_defs, &mut definitions);
    if !definitions.is_empty() {
        result.insert("$defs".to_string(), Value::Object(definitions));
    }
    Ok(Value::Object(result))
}

pub fn contract_definition(payload: &Value) -> RpcResult<Value> {
    let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
    build_paper_definition(name)
}

pub fn validate_paper_value(value: &Value, name: &str) -> RpcResult<Value> {
    let Some(obj) = value.as_object() else {
        return Err(export_err("export_contract"));
    };
    if obj.get("schema_version").and_then(as_strict_i64).is_none() {
        return Err(export_err("export_contract"));
    }
    let def = build_paper_definition(name).map_err(|_| export_err("export_contract"))?;
    if !validate_schema(value, &def, None) {
        return Err(export_err("export_contract"));
    }
    Ok(value.clone())
}

pub fn contract_validate(payload: &Value) -> RpcResult<Value> {
    let value = payload.get("value").unwrap_or(&Value::Null);
    let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
    validate_paper_value(value, name)
}

fn posix_suffix(last_part: &str) -> &str {
    let trimmed = last_part.trim_start_matches('.');
    if let Some(dot) = trimmed.rfind('.') {
        &trimmed[dot..]
    } else {
        ""
    }
}

pub fn compiled_main_file(payload: &Value) -> RpcResult<Value> {
    let matched_tail: Option<String> =
        if let Some(line) = payload.get("line").and_then(Value::as_str) {
            let stripped = line.trim_end_matches(['\r', '\n']);
            stripped
                .strip_prefix("**")
                .filter(|rest| !rest.is_empty())
                .map(ToString::to_string)
        } else if let Some(log) = payload.get("log").and_then(Value::as_str) {
            log.split('\n').find_map(|raw_line| {
                let stripped = raw_line.trim_end_matches(['\r', '\n']);
                stripped
                    .strip_prefix("**")
                    .filter(|rest| !rest.is_empty())
                    .map(ToString::to_string)
            })
        } else {
            None
        };

    let Some(raw_tail) = matched_tail else {
        return Err(export_err("overleaf_main_file_unavailable"));
    };
    let mut value = raw_tail.trim().trim_matches('"');
    if let Some(after_compile) = value.strip_prefix("/compile/") {
        value = after_compile;
    }

    let maximum = paper_build_schema()["$defs"]["PaperBuildReceiptV1"]["properties"]["main_file"]
        ["maxLength"]
        .as_u64()
        .unwrap_or(512) as usize;

    let parts: Vec<&str> = value
        .split('/')
        .filter(|seg| !seg.is_empty() && *seg != ".")
        .collect();
    let suffix = parts
        .last()
        .map(|p| posix_suffix(p).to_ascii_lowercase())
        .unwrap_or_default();

    if value.is_empty()
        || value.chars().count() > maximum
        || value.starts_with('/')
        || parts.contains(&"..")
        || value.chars().any(|c| (c as u32) < 32)
        || value.contains('\\')
        || value.contains(':')
        || (suffix != ".tex" && suffix != ".ltx")
    {
        return Err(export_err("overleaf_main_file_unavailable"));
    }

    Ok(Value::String(parts.join("/")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn definition_collects_transitive_refs() {
        let def = build_paper_definition("PaperMcpManifestV1").unwrap();
        assert!(def["$defs"].get("PaperBuildArtifactV1").is_some());
        let lease = build_paper_definition("PaperMcpLeaseV1").unwrap();
        assert!(lease.get("$defs").is_none());
    }

    #[test]
    fn validate_rejects_float_schema_version_and_invalid_manifest() {
        let base_req = json!({
            "schema_version": 1,
            "owner_user_id": 7,
            "project_id": "a".repeat(24),
            "request_id": "b".repeat(32)
        });
        assert_eq!(
            validate_paper_value(&base_req, "PaperMcpBuildRequestV1").unwrap(),
            base_req
        );

        let mut float_ver = base_req.clone();
        float_ver["schema_version"] = json!(1.0);
        let float_err = validate_paper_value(&float_ver, "PaperMcpBuildRequestV1").unwrap_err();
        assert_eq!(float_err.error_type, "ExportError");
        assert_eq!(float_err.message, "export_contract");

        let mut manifest = json!({
            "schema_version": 1,
            "owner_user_id": 7,
            "project_id": "a".repeat(24),
            "request_id": "b".repeat(32),
            "lease_token": "e".repeat(64),
            "remote_build_id": "compile-123",
            "compile_status": "success",
            "version_verified": false,
            "source_digest": null,
            "main_file": "main.tex",
            "expires_in_seconds": 120,
            "artifacts": [{
                "name": "document.pdf",
                "sha256": "c".repeat(64),
                "size_bytes": 100
            }]
        });
        assert_eq!(
            validate_paper_value(&manifest, "PaperMcpManifestV1").unwrap(),
            manifest
        );

        // Sibling constraint on $ref: sources.json is not allowed in MCP manifest.
        manifest["artifacts"][0]["name"] = json!("sources.json");
        let sibling_err = validate_paper_value(&manifest, "PaperMcpManifestV1").unwrap_err();
        assert_eq!(sibling_err.error_type, "ExportError");
        assert_eq!(sibling_err.message, "export_contract");

        // Non-object and unknown schema definition both yield export_contract.
        let non_obj_err =
            validate_paper_value(&json!("not-an-object"), "PaperMcpManifestV1").unwrap_err();
        assert_eq!(non_obj_err.error_type, "ExportError");
        assert_eq!(non_obj_err.message, "export_contract");
        let unknown_schema_err = validate_paper_value(&base_req, "UnknownSchemaV99").unwrap_err();
        assert_eq!(unknown_schema_err.error_type, "ExportError");
        assert_eq!(unknown_schema_err.message, "export_contract");
    }

    #[test]
    fn compiled_main_file_extracts_and_validates() {
        assert_eq!(
            compiled_main_file(&json!({"log": "This is pdfTeX\n**/compile/main.tex\nDone"}))
                .unwrap(),
            "main.tex"
        );
        assert_eq!(
            compiled_main_file(&json!({"line": "**\"chapters/paper.tex\"\r\n"})).unwrap(),
            "chapters/paper.tex"
        );
        assert_eq!(
            compiled_main_file(&json!({"line": "**./sub/paper.LTX"})).unwrap(),
            "sub/paper.LTX"
        );
        for bad in [
            json!({"line": "**/etc/passwd.tex"}),
            json!({"line": "**../escape.tex"}),
            json!({"line": "**main.pdf"}),
            json!({"line": "**sub\\main.tex"}),
            json!({"line": "**C:main.tex"}),
            json!({"line": "**main\x07.tex"}),
            json!({"log": "no star line present"}),
            json!({}),
        ] {
            let err = compiled_main_file(&bad).unwrap_err();
            assert_eq!(err.error_type, "ExportError", "case {bad}");
            assert_eq!(err.message, "overleaf_main_file_unavailable", "case {bad}");
        }
    }
}
