#![forbid(unsafe_code)]
//! Overleaf write-path guards, write-receipt assembly/validation, and MCP server descriptors/errors.

use crate::error::RpcResult;
use crate::overleaf_mcp::contract::{
    build_paper_definition, file_limit, file_receipts_schema, paper_build_schema, write_err,
};
use crate::overleaf_mcp::git_ops::file_receipt_definition;
use crate::overleaf_mcp::json_schema::{sha256_hex, validate_schema};
use regex::Regex;
use serde_json::{json, Map, Value};
use std::fs;
use std::path::PathBuf;
use std::sync::OnceLock;

fn project_id_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[0-9a-f]{24}$").expect("valid project id regex"))
}

pub fn writes_definition(payload: &Value) -> RpcResult<Value> {
    let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
    file_receipt_definition(name)
}

pub fn validate_write_path_str(value: &str) -> RpcResult<String> {
    let char_len = value.chars().count();
    if char_len == 0 || char_len > 1024 {
        return Err(write_err("write_path_invalid"));
    }
    if value.chars().any(|c| c == '\\' || (c as u32) <= 0x1f) {
        return Err(write_err("write_path_invalid"));
    }
    if value.starts_with('/') {
        return Err(write_err("write_path_invalid"));
    }
    let bytes = value.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(write_err("write_path_invalid"));
    }
    let parts: Vec<&str> = value
        .split('/')
        .filter(|seg| !seg.is_empty() && *seg != ".")
        .collect();
    if parts.is_empty()
        || parts.contains(&"..")
        || parts.iter().any(|p| p.eq_ignore_ascii_case(".git"))
    {
        return Err(write_err("write_path_invalid"));
    }
    Ok(parts.join("/"))
}

pub fn writes_validate_path(payload: &Value) -> RpcResult<Value> {
    let value = payload
        .get("value")
        .and_then(Value::as_str)
        .ok_or_else(|| write_err("write_path_invalid"))?;
    Ok(Value::String(validate_write_path_str(value)?))
}

fn expand_user_path(raw: &str, home_dir: Option<&str>, cwd: Option<&std::path::Path>) -> PathBuf {
    let p = if let Some(home) = home_dir {
        if raw == "~" {
            PathBuf::from(home)
        } else if let Some(rest) = raw.strip_prefix("~/") {
            PathBuf::from(home).join(rest)
        } else {
            PathBuf::from(raw)
        }
    } else {
        PathBuf::from(raw)
    };
    if p.is_absolute() {
        p
    } else if let Some(dir) = cwd {
        dir.join(p)
    } else {
        p
    }
}

pub fn writes_validate_invoke(payload: &Value) -> RpcResult<Value> {
    let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
    let raw_args = payload.get("arguments").unwrap_or(&Value::Null);
    let Some(args_obj) = raw_args.as_object() else {
        return Err(write_err("write_project_invalid"));
    };
    let mut args = args_obj.clone();
    let schema = file_receipts_schema();
    let control_field = schema["x-mcp-write-protocol"]["control_field"]
        .as_str()
        .unwrap_or("tofu_write_receipt");

    let control = args.shift_remove(control_field);
    let (request_id, owner_user_id) = match control {
        Some(ref ctrl) if !ctrl.is_null() => {
            let control_schema = file_receipt_definition("OverleafWriteControlV1")?;
            if !validate_schema(ctrl, &control_schema, None) {
                return Err(write_err("git_arguments_invalid"));
            }
            (
                ctrl.get("request_id").cloned().unwrap_or(Value::Null),
                ctrl.get("owner_user_id").cloned().unwrap_or(Value::Null),
            )
        }
        _ => (Value::Null, Value::Null),
    };

    let project_id = args
        .get("project_id")
        .and_then(Value::as_str)
        .filter(|p| project_id_re().is_match(p))
        .ok_or_else(|| write_err("write_project_invalid"))?
        .to_string();

    let file_path_raw = args
        .get("file_path")
        .and_then(Value::as_str)
        .ok_or_else(|| write_err("write_path_invalid"))?;
    let clean_path = validate_write_path_str(file_path_raw)?;

    let maximum = file_limit("overleaf_file_bytes") as usize;
    for key in ["content", "old_string", "new_string", "new_content"] {
        if let Some(v) = args.get(key) {
            let Some(s) = v.as_str() else {
                return Err(write_err("write_file_limit"));
            };
            if s.len() > maximum {
                return Err(write_err("write_file_limit"));
            }
        }
    }

    if name == "upload_file" {
        let src_raw = args
            .get("source_path")
            .and_then(Value::as_str)
            .unwrap_or("");
        let home_dir = payload.get("home_dir").and_then(Value::as_str);
        let cwd = payload
            .get("cwd")
            .and_then(Value::as_str)
            .map(std::path::Path::new);
        let source = expand_user_path(src_raw, home_dir, cwd);
        let meta = fs::metadata(&source).map_err(|_| write_err("write_file_limit"))?;
        if !meta.is_file() || meta.len() > (maximum as u64) {
            return Err(write_err("write_file_limit"));
        }
    }

    let action = schema["x-mcp-write-tools"]
        .get(name)
        .and_then(Value::as_str)
        .ok_or_else(|| write_err("git_tool_invalid"))?;
    let seconds = file_limit("overleaf_write_seconds");

    Ok(json!({
        "args": Value::Object(args),
        "project_id": project_id,
        "path": clean_path,
        "action": action,
        "seconds": seconds,
        "request_id": request_id,
        "owner_user_id": owner_user_id
    }))
}

pub fn writes_augment_tool(payload: &Value) -> RpcResult<Value> {
    let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
    let schema = file_receipts_schema();
    let is_write = schema["x-mcp-write-tools"]
        .as_object()
        .is_some_and(|m| m.contains_key(name));
    if !is_write {
        return Ok(json!({ "augmented": false }));
    }
    let control_field = schema["x-mcp-write-protocol"]["control_field"]
        .as_str()
        .unwrap_or("tofu_write_receipt");
    let meta_key = schema["x-mcp-write-protocol"]["metadata_key"]
        .as_str()
        .unwrap_or("tofu/project-file-receipts");

    let mut inputs = payload
        .get("input_schema")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut props = inputs
        .get("properties")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    props.insert(
        control_field.to_string(),
        file_receipt_definition("OverleafWriteControlV1")?,
    );
    inputs.insert("properties".to_string(), Value::Object(props));

    let mut meta = payload
        .get("meta")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    meta.insert(
        meta_key.to_string(),
        json!({ "schema_version": 1, "source": "overleaf" }),
    );

    Ok(json!({
        "augmented": true,
        "input_schema": Value::Object(inputs),
        "output_schema": file_receipt_definition("OverleafWriteReceiptV1")?,
        "meta": Value::Object(meta)
    }))
}

pub fn writes_build_change_entry(payload: &Value) -> RpcResult<Value> {
    let request_id = payload
        .get("request_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let path = payload.get("path").and_then(Value::as_str).unwrap_or("");
    let commit_hexsha = payload
        .get("commit_hexsha")
        .and_then(Value::as_str)
        .unwrap_or("");
    let action = payload.get("action").and_then(Value::as_str).unwrap_or("");

    let change_id =
        sha256_hex(format!("{request_id}{path}{commit_hexsha}").as_bytes())[..32].to_string();
    let mut entry = Map::new();
    entry.insert("changeId".to_string(), Value::String(change_id));
    entry.insert("path".to_string(), Value::String(path.to_string()));
    entry.insert("action".to_string(), Value::String(action.to_string()));
    if let Some(hash) = payload.get("source_hash").and_then(Value::as_str) {
        entry.insert("sourceHash".to_string(), Value::String(hash.to_string()));
    }
    Ok(Value::Object(entry))
}

pub fn writes_finalize_receipt(payload: &Value) -> RpcResult<Value> {
    let mut proof = payload
        .get("proof")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| write_err("write_push_unconfirmed"))?;
    let output_raw = payload.get("output").and_then(Value::as_str).unwrap_or("");
    let truncated: String = output_raw.chars().take(4096).collect();
    proof.insert("output".to_string(), Value::String(truncated));

    let result = Value::Object(proof);
    let receipt_schema = file_receipt_definition("OverleafWriteReceiptV1")?;
    if !validate_schema(&result, &receipt_schema, None) {
        return Err(write_err("write_receipt_invalid"));
    }
    Ok(result)
}

pub fn server_export_tool_specs(_payload: &Value) -> RpcResult<Value> {
    let schema = paper_build_schema();
    let tools_map = schema["x-mcp-tools"]
        .as_object()
        .ok_or_else(|| write_err("export_contract"))?;
    let mut specs = Vec::with_capacity(tools_map.len());
    for (role, row) in tools_map {
        let name = row.get("name").and_then(Value::as_str).unwrap_or("");
        let description = row.get("description").and_then(Value::as_str).unwrap_or("");
        let input_name = row.get("input").and_then(Value::as_str).unwrap_or("");
        let output_name = row.get("output").and_then(Value::as_str).unwrap_or("");
        specs.push(json!({
            "role": role,
            "name": name,
            "description": description,
            "inputSchema": build_paper_definition(input_name)?,
            "outputSchema": build_paper_definition(output_name)?,
            "annotations": {
                "readOnlyHint": role == "read",
                "destructiveHint": false,
                "idempotentHint": role != "build"
            },
            "_meta": {
                "tofu/paper-build": {
                    "schema_version": 1,
                    "role": role,
                    "version_verified": false,
                    "remote_cancel": false
                }
            }
        }));
    }
    Ok(Value::Array(specs))
}

pub fn server_parse_origins(payload: &Value) -> RpcResult<Value> {
    let raw = payload.get("raw").and_then(Value::as_str).unwrap_or("");
    let origins: Vec<Value> = raw
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| Value::String(s.to_string()))
        .collect();
    Ok(Value::Array(origins))
}

pub fn server_format_error(payload: &Value) -> RpcResult<Value> {
    let kind = payload.get("kind").and_then(Value::as_str).unwrap_or("");
    let file_write = payload
        .get("file_write")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let git_operation = payload
        .get("git_operation")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let (code, log_kind) = match kind {
        "export_or_write" => (
            payload
                .get("code")
                .and_then(Value::as_str)
                .unwrap_or("export_unavailable")
                .to_string(),
            None,
        ),
        "timeout" => (
            if file_write {
                "write_timeout"
            } else if git_operation {
                "git_timeout"
            } else {
                "export_timeout"
            }
            .to_string(),
            None,
        ),
        _ => (
            if file_write {
                "write_unconfirmed"
            } else if git_operation {
                "git_operation_unconfirmed"
            } else {
                "export_unavailable"
            }
            .to_string(),
            Some(if file_write {
                "write"
            } else if git_operation {
                "Git read"
            } else {
                "export"
            }),
        ),
    };

    let needs_recovery = file_write
        && matches!(
            code.as_str(),
            "write_unconfirmed"
                | "write_timeout"
                | "git_operation_unconfirmed"
                | "git_worker_failed"
                | "git_memory_limit"
                | "git_workspace_limit"
                | "git_response_limit"
        );
    let recovery = if needs_recovery {
        " Read remote state before retrying."
    } else {
        ""
    };

    Ok(json!({
        "code": code,
        "text": format!("Error: {code}{recovery}"),
        "log_kind": log_kind
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    struct ScopedDir(PathBuf);

    impl ScopedDir {
        fn new(label: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "tofu-overleaf-writes-{label}-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&dir).expect("create tempdir");
            Self(dir)
        }
    }

    impl Drop for ScopedDir {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).ok();
        }
    }

    #[test]
    fn write_path_blocks_traversal_git_control_chars_and_drive_letters() {
        assert_eq!(
            validate_write_path_str("chapters/./a.tex").unwrap(),
            "chapters/a.tex"
        );
        assert_eq!(
            writes_validate_path(&json!({"value": "sections/intro.tex"})).unwrap(),
            json!("sections/intro.tex")
        );
        for bad in [
            "../main.tex",
            "/main.tex",
            ".git/config",
            "a/.GIT/config",
            "a\\main.tex",
            "C:foo.tex",
            "a\nb.tex",
            ".",
            "",
            &"a".repeat(1025),
        ] {
            let err = validate_write_path_str(bad).unwrap_err();
            assert_eq!(err.error_type, "WriteError", "bad path {bad}");
            assert_eq!(err.message, "write_path_invalid", "bad path {bad}");
        }
    }

    #[test]
    fn validates_write_invocations_augments_tools_and_builds_server_descriptors() {
        let proj = "a".repeat(24);
        let req_id = "b".repeat(32);

        // Valid rewrite_file invocation strips control field and normalizes path.
        let invoked = writes_validate_invoke(&json!({
            "name": "rewrite_file",
            "arguments": {
                "project_id": proj,
                "file_path": "./chapters/sec1.tex",
                "content": "\\section{Intro}",
                "tofu_write_receipt": {"owner_user_id": 7, "request_id": req_id}
            }
        }))
        .unwrap();
        assert_eq!(invoked["path"], "chapters/sec1.tex");
        assert_eq!(invoked["action"], "written");
        assert_eq!(invoked["owner_user_id"], 7);
        assert_eq!(invoked["request_id"], req_id);
        assert!(invoked["args"].get("tofu_write_receipt").is_none());

        // Unknown write tool fails with git_tool_invalid.
        let unknown_tool = writes_validate_invoke(&json!({
            "name": "delete_everything",
            "arguments": {"project_id": proj, "file_path": "main.tex"}
        }))
        .unwrap_err();
        assert_eq!(unknown_tool.message, "git_tool_invalid");

        // upload_file validates source file existence & size.
        let dir = ScopedDir::new("upload");
        let fig = dir.0.join("fig.png");
        fs::write(&fig, b"png-bytes").unwrap();
        let uploaded = writes_validate_invoke(&json!({
            "name": "upload_file",
            "cwd": dir.0.to_string_lossy(),
            "arguments": {
                "project_id": proj,
                "file_path": "figures/fig.png",
                "source_path": "fig.png"
            }
        }))
        .unwrap();
        assert_eq!(uploaded["path"], "figures/fig.png");

        let missing_src = writes_validate_invoke(&json!({
            "name": "upload_file",
            "cwd": dir.0.to_string_lossy(),
            "arguments": {
                "project_id": proj,
                "file_path": "figures/missing.png",
                "source_path": "missing.png"
            }
        }))
        .unwrap_err();
        assert_eq!(missing_src.message, "write_file_limit");

        // Tool augmentation only mutates declared write tools.
        let aug_write = writes_augment_tool(&json!({
            "name": "rewrite_file",
            "input_schema": {"type": "object", "properties": {"project_id": {"type": "string"}}},
            "meta": {}
        }))
        .unwrap();
        assert_eq!(aug_write["augmented"], json!(true));
        assert!(aug_write["input_schema"]["properties"]
            .get("tofu_write_receipt")
            .is_some());
        assert_eq!(
            aug_write["meta"]["tofu/project-file-receipts"]["source"],
            json!("overleaf")
        );

        let aug_read = writes_augment_tool(&json!({"name": "read_file"})).unwrap();
        assert_eq!(aug_read, json!({"augmented": false}));

        // Server helpers.
        let specs = server_export_tool_specs(&json!({})).unwrap();
        assert_eq!(specs.as_array().unwrap().len(), 3);
        assert_eq!(
            server_parse_origins(&json!({"raw": " https://a.test , , https://b.test "})).unwrap(),
            json!(["https://a.test", "https://b.test"])
        );
        let def = writes_definition(&json!({"name": "OverleafWriteControlV1"})).unwrap();
        assert_eq!(def["type"], json!("object"));
    }

    #[test]
    fn builds_change_entry_and_validates_final_receipt() {
        let entry = writes_build_change_entry(&json!({
            "request_id": "b".repeat(32),
            "path": "main.tex",
            "commit_hexsha": "f".repeat(40),
            "action": "written",
            "source_hash": "c".repeat(64)
        }))
        .unwrap();
        assert_eq!(entry["changeId"].as_str().unwrap().len(), 32);

        let long_output = "x".repeat(5000);
        let receipt = writes_finalize_receipt(&json!({
            "proof": {
                "file_receipts_version": 1,
                "source": "overleaf",
                "project_id": "a".repeat(24),
                "request_id": "b".repeat(32),
                "owner_user_id": 7,
                "source_revision": "f".repeat(40),
                "file_changes": [entry]
            },
            "output": long_output
        }))
        .unwrap();
        assert_eq!(receipt["output"].as_str().unwrap().len(), 4096);

        assert_eq!(
            writes_finalize_receipt(&json!({})).unwrap_err().message,
            "write_push_unconfirmed"
        );
        assert_eq!(
            writes_finalize_receipt(&json!({"proof": {"invalid": true}}))
                .unwrap_err()
                .message,
            "write_receipt_invalid"
        );
    }

    #[test]
    fn server_error_appends_recovery_only_for_unconfirmed_writes() {
        let out = server_format_error(&json!({
            "kind": "timeout",
            "file_write": true,
            "git_operation": true
        }))
        .unwrap();
        assert_eq!(
            out["text"],
            "Error: write_timeout Read remote state before retrying."
        );

        let read_out = server_format_error(&json!({
            "kind": "timeout",
            "file_write": false,
            "git_operation": true
        }))
        .unwrap();
        assert_eq!(read_out["text"], "Error: git_timeout");

        let export_out = server_format_error(&json!({
            "kind": "unexpected",
            "file_write": false,
            "git_operation": false
        }))
        .unwrap();
        assert_eq!(export_out["code"], "export_unavailable");
        assert_eq!(export_out["log_kind"], "export");
    }
}
