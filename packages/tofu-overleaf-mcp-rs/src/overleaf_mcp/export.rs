#![forbid(unsafe_code)]
//! ExportStore configuration validation, lease identity, manifest/chunk/release assembly & checks.

use crate::error::RpcResult;
use crate::overleaf_mcp::contract::{export_err, validate_paper_value};
use crate::overleaf_mcp::json_schema::{as_schema_f64, as_strict_i64};
use serde_json::{json, Map, Value};

pub fn export_validate_config(payload: &Value) -> RpcResult<Value> {
    if let Some(cache) = payload.get("cache_bytes") {
        if !cache.is_null() && as_strict_i64(cache).is_none_or(|v| v < 0) {
            return Err(export_err("export_configuration"));
        }
    }
    if let Some(secs) = payload.get("compile_seconds") {
        if !secs.is_null() && as_schema_f64(secs).is_none_or(|v| v <= 0.0) {
            return Err(export_err("export_configuration"));
        }
    }
    Ok(json!({ "ok": true }))
}

fn extract_identity_and_key(value: &Value) -> RpcResult<(Value, Value)> {
    let Some(obj) = value.as_object() else {
        return Err(export_err("export_contract"));
    };
    let mut id = Map::new();
    for field in [
        "schema_version",
        "owner_user_id",
        "project_id",
        "request_id",
    ] {
        let v = obj
            .get(field)
            .cloned()
            .ok_or_else(|| export_err("export_contract"))?;
        id.insert(field.to_string(), v);
    }
    let key = json!([id["owner_user_id"], id["project_id"], id["request_id"]]);
    Ok((Value::Object(id), key))
}

pub fn export_lease_identity(payload: &Value) -> RpcResult<Value> {
    let request = payload.get("request").unwrap_or(&Value::Null);
    if let Some(schema_name) = payload.get("schema_name").and_then(Value::as_str) {
        validate_paper_value(request, schema_name)?;
    }
    let (identity, key) = extract_identity_and_key(request)?;
    Ok(json!({ "identity": identity, "key": key }))
}

pub fn export_build_manifest(payload: &Value) -> RpcResult<Value> {
    let identity = payload
        .get("identity")
        .and_then(Value::as_object)
        .ok_or_else(|| export_err("export_contract"))?;
    let lease_token = payload
        .get("lease_token")
        .and_then(Value::as_str)
        .unwrap_or("");
    let build_id = payload
        .get("build_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let status = payload.get("status").and_then(Value::as_str).unwrap_or("");
    let files: Vec<&str> = payload
        .get("files")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let has_pdf = files.contains(&"document.pdf");
    if status == "success" && !has_pdf {
        return Err(export_err("export_artifact"));
    }
    if status == "failed" && has_pdf {
        return Err(export_err("export_artifact"));
    }
    let main_file = payload.get("main_file").and_then(Value::as_str);
    let expected_main = payload.get("expected_main").and_then(Value::as_str);
    if status == "success" && main_file.is_none() {
        return Err(export_err("overleaf_main_file_unavailable"));
    }
    if let (Some(exp), Some(actual)) = (expected_main.filter(|s| !s.is_empty()), main_file) {
        if actual != exp {
            return Err(export_err("overleaf_main_file_changed"));
        }
    }
    let lease_seconds = payload
        .get("lease_seconds")
        .and_then(as_strict_i64)
        .unwrap_or(120);
    let artifacts = payload
        .get("artifacts")
        .cloned()
        .unwrap_or_else(|| Value::Array(vec![]));

    let mut manifest = identity.clone();
    manifest.insert(
        "lease_token".to_string(),
        Value::String(lease_token.to_string()),
    );
    manifest.insert(
        "remote_build_id".to_string(),
        Value::String(build_id.to_string()),
    );
    manifest.insert(
        "compile_status".to_string(),
        Value::String(status.to_string()),
    );
    manifest.insert("version_verified".to_string(), Value::Bool(false));
    manifest.insert(
        "main_file".to_string(),
        main_file
            .map(|s| Value::String(s.to_string()))
            .unwrap_or(Value::Null),
    );
    manifest.insert("source_digest".to_string(), Value::Null);
    manifest.insert("expires_in_seconds".to_string(), json!(lease_seconds));
    manifest.insert("artifacts".to_string(), artifacts);

    validate_paper_value(&Value::Object(manifest), "PaperMcpManifestV1")
}

pub fn export_refresh_manifest(payload: &Value) -> RpcResult<Value> {
    let mut manifest = payload.get("manifest").cloned().unwrap_or(Value::Null);
    let expires = payload
        .get("expires")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
    let remaining = ((expires - now).ceil() as i64).max(1);
    if let Value::Object(ref mut map) = manifest {
        map.insert("expires_in_seconds".to_string(), json!(remaining));
    }
    validate_paper_value(&manifest, "PaperMcpManifestV1")
}

pub fn export_prepare_read(payload: &Value) -> RpcResult<Value> {
    let request = payload.get("request").unwrap_or(&Value::Null);
    validate_paper_value(request, "PaperMcpReadRequestV1")?;
    let artifacts = payload
        .get("artifacts")
        .and_then(Value::as_array)
        .ok_or_else(|| export_err("export_artifact_range"))?;
    let name = request
        .get("artifact")
        .and_then(Value::as_str)
        .unwrap_or("");
    let offset = request.get("offset").and_then(as_strict_i64).unwrap_or(-1);
    let found = artifacts
        .iter()
        .find(|row| row.get("name").and_then(Value::as_str) == Some(name));
    let Some(artifact) = found else {
        return Err(export_err("export_artifact_range"));
    };
    let size_bytes = artifact
        .get("size_bytes")
        .and_then(as_strict_i64)
        .unwrap_or(-1);
    if offset < 0 || offset > size_bytes {
        return Err(export_err("export_artifact_range"));
    }
    Ok(json!({
        "artifact": name,
        "offset": offset,
        "size_bytes": size_bytes
    }))
}

pub fn export_build_chunk(payload: &Value) -> RpcResult<Value> {
    let identity = payload
        .get("identity")
        .and_then(Value::as_object)
        .ok_or_else(|| export_err("export_contract"))?;
    let artifact = payload
        .get("artifact")
        .and_then(Value::as_str)
        .unwrap_or("");
    let offset = payload.get("offset").and_then(as_strict_i64).unwrap_or(0);
    let data_b64 = payload
        .get("data_b64")
        .and_then(Value::as_str)
        .unwrap_or("");
    let chunk_len = payload
        .get("chunk_len")
        .and_then(as_strict_i64)
        .unwrap_or(0);
    let size_bytes = payload
        .get("size_bytes")
        .and_then(as_strict_i64)
        .unwrap_or(0);

    let mut chunk = identity.clone();
    chunk.insert("artifact".to_string(), Value::String(artifact.to_string()));
    chunk.insert("offset".to_string(), json!(offset));
    chunk.insert("data".to_string(), Value::String(data_b64.to_string()));
    chunk.insert(
        "eof".to_string(),
        Value::Bool(offset.checked_add(chunk_len) == Some(size_bytes)),
    );
    validate_paper_value(&Value::Object(chunk), "PaperMcpChunkV1")
}

pub fn export_build_release(payload: &Value) -> RpcResult<Value> {
    let identity = payload
        .get("identity")
        .and_then(Value::as_object)
        .ok_or_else(|| export_err("export_contract"))?;
    let released = payload
        .get("released")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut out = identity.clone();
    out.insert("released".to_string(), Value::Bool(released));
    validate_paper_value(&Value::Object(out), "PaperMcpReleaseResultV1")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_identity() -> Value {
        json!({
            "schema_version": 1,
            "owner_user_id": 7,
            "project_id": "a".repeat(24),
            "request_id": "b".repeat(32)
        })
    }

    #[test]
    fn validates_export_config_edge_cases() {
        assert_eq!(
            export_validate_config(&json!({"cache_bytes": 0, "compile_seconds": null})).unwrap(),
            json!({"ok": true})
        );
        assert_eq!(
            export_validate_config(&json!({"cache_bytes": 4096, "compile_seconds": 30.5})).unwrap(),
            json!({"ok": true})
        );
        for bad in [
            json!({"cache_bytes": true}),
            json!({"cache_bytes": -1}),
            json!({"compile_seconds": 0}),
            json!({"compile_seconds": -5.0}),
            json!({"compile_seconds": true}),
        ] {
            let err = export_validate_config(&bad).unwrap_err();
            assert_eq!(err.error_type, "ExportError", "case {bad}");
            assert_eq!(err.message, "export_configuration", "case {bad}");
        }
    }

    #[test]
    fn manifest_enforces_main_file_and_pdf_consistency() {
        let id = sample_identity();
        let artifact_pdf =
            json!({"name": "document.pdf", "size_bytes": 10, "sha256": "c".repeat(64)});
        let artifact_log = json!({"name": "build.log", "size_bytes": 12, "sha256": "d".repeat(64)});

        // Changed main file refused.
        let changed = export_build_manifest(&json!({
            "identity": id,
            "lease_token": "e".repeat(64),
            "build_id": "compile-1",
            "status": "success",
            "files": ["document.pdf"],
            "artifacts": [artifact_pdf],
            "main_file": "main.tex",
            "expected_main": "other.tex",
            "lease_seconds": 120
        }))
        .unwrap_err();
        assert_eq!(changed.error_type, "ExportError");
        assert_eq!(changed.message, "overleaf_main_file_changed");

        // Success without PDF refused.
        let no_pdf = export_build_manifest(&json!({
            "identity": id,
            "lease_token": "e".repeat(64),
            "build_id": "compile-1",
            "status": "success",
            "files": ["build.log"],
            "artifacts": [artifact_log],
            "main_file": "main.tex",
            "lease_seconds": 120
        }))
        .unwrap_err();
        assert_eq!(no_pdf.message, "export_artifact");

        // Failed with PDF refused.
        let failed_pdf = export_build_manifest(&json!({
            "identity": id,
            "lease_token": "e".repeat(64),
            "build_id": "compile-1",
            "status": "failed",
            "files": ["document.pdf"],
            "artifacts": [artifact_pdf],
            "lease_seconds": 120
        }))
        .unwrap_err();
        assert_eq!(failed_pdf.message, "export_artifact");

        // Success with missing main_file refused.
        let no_main = export_build_manifest(&json!({
            "identity": id,
            "lease_token": "e".repeat(64),
            "build_id": "compile-1",
            "status": "success",
            "files": ["document.pdf"],
            "artifacts": [artifact_pdf],
            "lease_seconds": 120
        }))
        .unwrap_err();
        assert_eq!(no_main.message, "overleaf_main_file_unavailable");
    }

    #[test]
    fn lease_identity_refresh_prepare_read_chunk_and_release_contracts() {
        let id = sample_identity();
        let lease_id = export_lease_identity(&json!({
            "request": id,
            "schema_name": "PaperMcpBuildRequestV1",
        }))
        .unwrap();
        assert_eq!(lease_id["identity"], id);
        assert_eq!(lease_id["key"], json!([7, "a".repeat(24), "b".repeat(32)]));

        let manifest = export_build_manifest(&json!({
            "identity": id,
            "lease_token": "e".repeat(64),
            "build_id": "compile-1",
            "status": "success",
            "files": ["document.pdf"],
            "artifacts": [{"name": "document.pdf", "size_bytes": 100, "sha256": "c".repeat(64)}],
            "main_file": "main.tex",
            "lease_seconds": 120
        }))
        .unwrap();
        let refreshed = export_refresh_manifest(&json!({
            "manifest": manifest,
            "expires": 200.2,
            "now": 199.0,
        }))
        .unwrap();
        assert_eq!(refreshed["expires_in_seconds"], json!(2));
        let floor_refreshed = export_refresh_manifest(&json!({
            "manifest": manifest,
            "expires": 100.0,
            "now": 200.0,
        }))
        .unwrap();
        assert_eq!(floor_refreshed["expires_in_seconds"], json!(1));

        let read_req = json!({
            "schema_version": 1,
            "owner_user_id": 7,
            "project_id": "a".repeat(24),
            "request_id": "b".repeat(32),
            "lease_token": "e".repeat(64),
            "artifact": "document.pdf",
            "offset": 40
        });
        let prep = export_prepare_read(&json!({
            "request": read_req,
            "artifacts": manifest["artifacts"],
        }))
        .unwrap();
        assert_eq!(
            prep,
            json!({"artifact": "document.pdf", "offset": 40, "size_bytes": 100})
        );

        let mut oob = read_req.clone();
        oob["offset"] = json!(101);
        let oob_err = export_prepare_read(&json!({
            "request": oob,
            "artifacts": manifest["artifacts"],
        }))
        .unwrap_err();
        assert_eq!(oob_err.message, "export_artifact_range");

        let chunk = export_build_chunk(&json!({
            "identity": id,
            "artifact": "document.pdf",
            "offset": 40,
            "data_b64": "AAAA",
            "chunk_len": 60,
            "size_bytes": 100,
        }))
        .unwrap();
        assert_eq!(chunk["eof"], json!(true));

        let mid_chunk = export_build_chunk(&json!({
            "identity": id,
            "artifact": "document.pdf",
            "offset": 0,
            "data_b64": "AAAA",
            "chunk_len": 40,
            "size_bytes": 100,
        }))
        .unwrap();
        assert_eq!(mid_chunk["eof"], json!(false));

        let release = export_build_release(&json!({"identity": id, "released": true})).unwrap();
        assert_eq!(release["released"], json!(true));
    }
}
