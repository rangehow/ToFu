#![forbid(unsafe_code)]
//! Git workspace ownership markers, sweep planning, and git worker IPC/env/error helpers.

use crate::environments::json_schema::{as_schema_f64, as_strict_i64, as_strict_u64};
use crate::error::{RpcError, RpcResult};
use crate::overleaf_mcp::contract::{file_limit, write_err};
use base64::Engine as _;
use serde_json::{json, Value};
use std::fs::{self, File};
use std::io::Write;
use std::path::Path;

pub fn git_workspace_validate_alive_record(payload: &Value) -> RpcResult<Value> {
    let value = payload.get("value").unwrap_or(&Value::Null);
    let Some(obj) = value.as_object() else {
        return Ok(json!({ "valid": false }));
    };
    let Some(pid) = obj.get("pid").and_then(as_strict_i64).filter(|&p| p > 0) else {
        return Ok(json!({ "valid": false }));
    };
    let Some(created) = obj
        .get("created")
        .and_then(as_schema_f64)
        .filter(|&c| c > 0.0)
    else {
        return Ok(json!({ "valid": false }));
    };
    Ok(json!({ "valid": true, "pid": pid, "created": created }))
}

pub fn git_workspace_update_marker(payload: &Value) -> RpcResult<Value> {
    let root = Path::new(payload.get("root").and_then(Value::as_str).unwrap_or(""));
    let mode = payload
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("create");
    let marker = root.join("owner.json");

    match mode {
        "create" => {
            let parent = payload.get("parent").cloned().unwrap_or(Value::Null);
            let value = json!({ "schema": 1, "parent": parent });
            let encoded = serde_json::to_string(&value)
                .map_err(|e| RpcError::value_error(format!("serialize marker failed: {e}")))?;
            fs::write(&marker, encoded)
                .map_err(|e| RpcError::os_error(format!("write marker failed: {e}")))?;
            Ok(json!({ "ok": true }))
        }
        "worker" | "retire" => {
            let bytes = fs::read(&marker)
                .map_err(|e| RpcError::os_error(format!("read marker failed: {e}")))?;
            let mut value: Value = serde_json::from_slice(&bytes)
                .map_err(|e| RpcError::value_error(format!("parse marker failed: {e}")))?;
            if let Value::Object(ref mut map) = value {
                if mode == "worker" {
                    map.insert(
                        "worker".to_string(),
                        payload.get("worker").cloned().unwrap_or(Value::Null),
                    );
                } else {
                    map.insert("retired".to_string(), Value::Bool(true));
                }
            }
            let encoded = serde_json::to_string(&value)
                .map_err(|e| RpcError::value_error(format!("serialize marker failed: {e}")))?;
            let replacement = root.join("owner.next");
            fs::write(&replacement, encoded)
                .map_err(|e| RpcError::os_error(format!("write marker.next failed: {e}")))?;
            fs::rename(&replacement, &marker)
                .map_err(|e| RpcError::os_error(format!("replace marker failed: {e}")))?;
            Ok(json!({ "ok": true }))
        }
        _ => Err(RpcError::value_error(format!(
            "unknown git_workspace_update_marker mode: {mode}"
        ))),
    }
}

pub fn git_workspace_plan_sweep(payload: &Value) -> RpcResult<Value> {
    let root = Path::new(payload.get("root").and_then(Value::as_str).unwrap_or(""));
    let maximum = file_limit("overleaf_git_workspace_jobs") as usize;
    let entries = fs::read_dir(root)
        .map_err(|e| RpcError::os_error(format!("scandir workspace root failed: {e}")))?;

    let mut count: usize = 0;
    let mut candidates: Vec<Value> = Vec::new();

    for entry in entries {
        let entry =
            entry.map_err(|e| RpcError::os_error(format!("read workspace entry failed: {e}")))?;
        count += 1;
        if count > maximum * 2 {
            return Err(write_err("git_workspace_capacity"));
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !name_str.starts_with("job-") || !ft.is_dir() || ft.is_symlink() {
            continue;
        }
        let path = entry.path();
        let marker = path.join("owner.json");
        let Ok(lmeta) = fs::symlink_metadata(&marker) else {
            continue;
        };
        if lmeta.file_type().is_symlink() || lmeta.len() > 1024 {
            continue;
        }
        let Ok(raw) = fs::read(&marker) else {
            continue;
        };
        let Ok(value) = serde_json::from_slice::<Value>(&raw) else {
            continue;
        };
        let Some(obj) = value.as_object() else {
            continue;
        };
        if obj.get("schema").and_then(as_strict_i64) != Some(1) {
            continue;
        }
        let retired = obj.get("retired") == Some(&Value::Bool(true));
        let Some(parent) = obj.get("parent") else {
            if !retired {
                continue;
            }
            candidates.push(json!({
                "path": path.to_string_lossy(),
                "parent": Value::Null,
                "retired": true,
                "worker": obj.get("worker").cloned().unwrap_or(Value::Null)
            }));
            continue;
        };
        candidates.push(json!({
            "path": path.to_string_lossy(),
            "parent": parent.clone(),
            "retired": retired,
            "worker": obj.get("worker").cloned().unwrap_or(Value::Null)
        }));
    }

    Ok(json!({
        "maximum": maximum,
        "total": count,
        "candidates": candidates
    }))
}

pub fn git_worker_write_result(payload: &Value) -> RpcResult<Value> {
    let path = payload.get("path").and_then(Value::as_str).unwrap_or("");
    let value = payload.get("value").unwrap_or(&Value::Null);
    let maximum = payload
        .get("maximum")
        .and_then(as_strict_u64)
        .unwrap_or_else(|| file_limit("overleaf_git_response_bytes")) as usize;

    let mut file = File::create(path)
        .map_err(|e| RpcError::os_error(format!("open result file failed: {e}")))?;
    let encoded = serde_json::to_vec(value)
        .map_err(|e| RpcError::value_error(format!("encode result failed: {e}")))?;
    if encoded.len() > maximum {
        return Err(write_err("git_response_limit"));
    }
    file.write_all(&encoded)
        .map_err(|e| RpcError::os_error(format!("write result failed: {e}")))?;
    Ok(json!({ "bytes": encoded.len() }))
}

pub fn git_worker_auth_env(payload: &Value) -> RpcResult<Value> {
    let git_host = payload
        .get("git_host")
        .and_then(Value::as_str)
        .unwrap_or("");
    let project_id = payload
        .get("project_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let git_token = payload
        .get("git_token")
        .and_then(Value::as_str)
        .unwrap_or("");
    let index = payload
        .get("config_index")
        .and_then(as_strict_u64)
        .unwrap_or(0);

    let encoded = base64::engine::general_purpose::STANDARD.encode(format!("git:{git_token}"));
    let mut env = serde_json::Map::new();
    env.insert(
        "GIT_CONFIG_COUNT".to_string(),
        Value::String((index + 1).to_string()),
    );
    env.insert(
        format!("GIT_CONFIG_KEY_{index}"),
        Value::String(format!("http.https://{git_host}/.extraHeader")),
    );
    env.insert(
        format!("GIT_CONFIG_VALUE_{index}"),
        Value::String(format!("Authorization: Basic {encoded}")),
    );
    Ok(json!({
        "remote_url": format!("https://{git_host}/{project_id}"),
        "env": Value::Object(env)
    }))
}

pub fn git_worker_base_env(payload: &Value) -> RpcResult<Value> {
    let source_dir = payload
        .get("source_dir")
        .and_then(Value::as_str)
        .unwrap_or("");
    let window = file_limit("overleaf_pack_window_bytes");
    let delta = file_limit("overleaf_pack_delta_bytes");
    Ok(json!({
        "OVERLEAF_TEMP_DIR": source_dir,
        "GIT_TERMINAL_PROMPT": "0",
        "GIT_CONFIG_COUNT": "3",
        "GIT_CONFIG_KEY_0": "pack.threads",
        "GIT_CONFIG_VALUE_0": "1",
        "GIT_CONFIG_KEY_1": "pack.windowMemory",
        "GIT_CONFIG_VALUE_1": window.to_string(),
        "GIT_CONFIG_KEY_2": "pack.deltaCacheSize",
        "GIT_CONFIG_VALUE_2": delta.to_string()
    }))
}

pub fn git_worker_classify_error(payload: &Value) -> RpcResult<Value> {
    let is_memory = payload
        .get("is_memory_error")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let is_write = payload
        .get("is_write_error")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let message = payload.get("message").and_then(Value::as_str).unwrap_or("");
    let code = if is_memory {
        "git_memory_limit"
    } else if is_write {
        message
    } else {
        "git_operation_unconfirmed"
    };
    Ok(Value::String(code.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alive_record_rejects_bool_pid_and_zero_created() {
        assert_eq!(
            git_workspace_validate_alive_record(&json!({"value": {"pid": true, "created": 1.0}}))
                .unwrap()["valid"],
            false
        );
        assert_eq!(
            git_workspace_validate_alive_record(&json!({"value": {"pid": 123, "created": 0}}))
                .unwrap()["valid"],
            false
        );
        let ok = git_workspace_validate_alive_record(
            &json!({"value": {"pid": 123, "created": 12345.5}}),
        )
        .unwrap();
        assert_eq!(ok["valid"], true);
        assert_eq!(ok["pid"], 123);
    }

    #[test]
    fn worker_auth_env_scopes_origin_and_encodes_basic_auth() {
        let res = git_worker_auth_env(&json!({
            "git_host": "git.overleaf.com",
            "project_id": "a".repeat(24),
            "git_token": "tok",
            "config_index": 3
        }))
        .unwrap();
        assert_eq!(
            res["remote_url"],
            format!("https://git.overleaf.com/{}", "a".repeat(24))
        );
        assert_eq!(res["env"]["GIT_CONFIG_COUNT"], "4");
        assert_eq!(
            res["env"]["GIT_CONFIG_KEY_3"],
            "http.https://git.overleaf.com/.extraHeader"
        );
        assert!(res["env"]["GIT_CONFIG_VALUE_3"]
            .as_str()
            .unwrap()
            .starts_with("Authorization: Basic "));
    }
}
