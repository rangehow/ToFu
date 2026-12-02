#![forbid(unsafe_code)]
//! GitOperations argument/budget/result validation, workspace usage, request writing, resource budgeting, and push argv.

use crate::environments::json_schema::{
    as_schema_f64, as_strict_i64, as_strict_u64, validate_schema,
};
use crate::error::{RpcError, RpcResult};
use crate::overleaf_mcp::contract::{file_limit, file_receipts_schema, write_err};
use regex::Regex;
use serde_json::{json, Value};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

const MIB: i128 = 1024 * 1024;

fn project_id_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[0-9a-f]{24}$").expect("valid project id regex"))
}

pub fn file_receipt_definition(name: &str) -> RpcResult<Value> {
    let schema = file_receipts_schema();
    let defs = schema
        .get("$defs")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::key_error("$defs"))?;
    let base = defs
        .get(name)
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::key_error(name))?;
    let mut out = base.clone();
    if name == "OverleafWriteReceiptV1" {
        out.insert("$defs".to_string(), Value::Object(defs.clone()));
    }
    Ok(Value::Object(out))
}

pub fn git_ops_tools(_payload: &Value) -> RpcResult<Value> {
    let schema = file_receipts_schema();
    let mut tools: Vec<String> = Vec::new();
    if let Some(writes) = schema.get("x-mcp-write-tools").and_then(Value::as_object) {
        tools.extend(writes.keys().cloned());
    }
    if let Some(reads) = schema.get("x-mcp-git-read-tools").and_then(Value::as_array) {
        for item in reads {
            if let Some(s) = item.as_str() {
                tools.push(s.to_string());
            }
        }
    }
    Ok(json!(tools))
}

pub fn git_ops_workspace_usage(payload: &Value) -> RpcResult<Value> {
    let root = payload.get("root").and_then(Value::as_str).unwrap_or("");
    let maximum_files = payload
        .get("maximum_files")
        .and_then(as_strict_u64)
        .unwrap_or_else(|| file_limit("overleaf_git_workspace_files"));

    let mut size: u64 = 0;
    let mut count: u64 = 0;
    let mut pending = vec![PathBuf::from(root)];

    while let Some(dir) = pending.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(RpcError::os_error(format!("scandir failed: {e}"))),
        };
        for entry in entries {
            let entry = match entry {
                Ok(e) => e,
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                Err(e) => return Err(RpcError::os_error(format!("dir entry failed: {e}"))),
            };
            count += 1;
            if count > maximum_files {
                return Err(write_err("git_workspace_file_limit"));
            }
            let path = entry.path();
            match fs::symlink_metadata(&path) {
                Ok(meta) => {
                    size = size.saturating_add(meta.len());
                    if meta.file_type().is_dir() && !meta.file_type().is_symlink() {
                        pending.push(path);
                    }
                }
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => return Err(RpcError::os_error(format!("lstat failed: {e}"))),
            }
        }
    }
    Ok(json!({ "size": size, "count": count }))
}

pub fn git_ops_write_request(payload: &Value) -> RpcResult<Value> {
    let path = payload.get("path").and_then(Value::as_str).unwrap_or("");
    let value = payload.get("value").unwrap_or(&Value::Null);
    let maximum = payload
        .get("maximum")
        .and_then(as_strict_u64)
        .unwrap_or_else(|| file_limit("overleaf_git_request_bytes")) as usize;

    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| RpcError::os_error(format!("open request failed: {e}")))?;

    let encoded = serde_json::to_vec(value).map_err(|_| write_err("git_arguments_invalid"))?;
    if encoded.len() > maximum {
        return Err(write_err("git_request_limit"));
    }
    file.write_all(&encoded)
        .map_err(|e| RpcError::os_error(format!("write request failed: {e}")))?;
    Ok(json!({ "bytes": encoded.len() }))
}

pub fn git_ops_validate_arguments(payload: &Value) -> RpcResult<Value> {
    let arguments = payload.get("arguments").unwrap_or(&Value::Null);
    let Some(obj) = arguments.as_object() else {
        return Err(write_err("git_arguments_invalid"));
    };
    if obj.len() > 32 {
        return Err(write_err("git_arguments_invalid"));
    }
    let project = obj.get("project_id").and_then(Value::as_str);
    if !project.is_some_and(|p| project_id_re().is_match(p)) {
        return Err(write_err("write_project_invalid"));
    }
    let control_field = file_receipts_schema()["x-mcp-write-protocol"]["control_field"]
        .as_str()
        .unwrap_or("tofu_write_receipt");
    let maximum = file_limit("overleaf_file_bytes") as usize;
    let control_schema = file_receipt_definition("OverleafWriteControlV1")?;

    for (key, value) in obj {
        if key.chars().count() > 128 {
            return Err(write_err("git_arguments_invalid"));
        }
        if key == control_field {
            if !validate_schema(value, &control_schema, None) {
                return Err(write_err("git_arguments_invalid"));
            }
        } else if let Some(s) = value.as_str() {
            if s.len() > maximum {
                return Err(write_err("write_file_limit"));
            }
        } else if !value.is_null()
            && !value.is_boolean()
            && as_strict_i64(value).is_none()
            && as_strict_u64(value).is_none()
        {
            return Err(write_err("git_arguments_invalid"));
        }
    }
    Ok(json!({ "ok": true }))
}

pub fn git_ops_validate_budget(payload: &Value) -> RpcResult<Value> {
    let max_mem = file_limit("overleaf_git_memory_bytes") as i64;
    let max_ws = file_limit("overleaf_git_workspace_bytes") as i64;
    let max_secs = file_limit("overleaf_write_seconds") as i64;

    let mem = payload
        .get("memory_bytes")
        .and_then(as_strict_i64)
        .ok_or_else(|| write_err("git_budget_invalid"))?;
    let ws = payload
        .get("workspace_bytes")
        .and_then(as_strict_i64)
        .ok_or_else(|| write_err("git_budget_invalid"))?;
    if mem < 128 * 1024 * 1024 || mem > max_mem || ws < 0 || ws > max_ws {
        return Err(write_err("git_budget_invalid"));
    }

    let seconds_val = match payload.get("seconds") {
        None | Some(Value::Null) => json!(max_secs),
        Some(v) => {
            let Some(f) = as_schema_f64(v) else {
                return Err(write_err("git_budget_invalid"));
            };
            if f <= 0.0 || f > (max_secs as f64) {
                return Err(write_err("git_budget_invalid"));
            }
            v.clone()
        }
    };

    Ok(json!({
        "seconds": seconds_val,
        "limits": file_receipts_schema()["x-resource-limits"]
    }))
}

pub fn git_ops_read_result(payload: &Value) -> RpcResult<Value> {
    let path = payload.get("path").and_then(Value::as_str).unwrap_or("");
    let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
    let max_resp = file_limit("overleaf_git_response_bytes") as usize;

    let file =
        File::open(path).map_err(|e| RpcError::os_error(format!("open result failed: {e}")))?;
    let mut data = Vec::new();
    file.take((max_resp + 1) as u64)
        .read_to_end(&mut data)
        .map_err(|e| RpcError::os_error(format!("read result failed: {e}")))?;
    if data.len() > max_resp {
        return Err(write_err("git_response_limit"));
    }
    let result: Value = serde_json::from_slice(&data)
        .map_err(|e| RpcError::value_error(format!("invalid result json: {e}")))?;
    if result.get("ok") != Some(&Value::Bool(true)) {
        let code = result
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("git_operation_unconfirmed");
        return Err(write_err(code));
    }
    let value = result
        .get("result")
        .cloned()
        .ok_or_else(|| RpcError::key_error("result"))?;

    let is_write = file_receipts_schema()["x-mcp-write-tools"]
        .as_object()
        .is_some_and(|m| m.contains_key(name));
    if is_write {
        let receipt_schema = file_receipt_definition("OverleafWriteReceiptV1")?;
        if !validate_schema(&value, &receipt_schema, None) {
            return Err(write_err("git_result_invalid"));
        }
    } else if !value.is_string() {
        return Err(write_err("git_result_invalid"));
    }
    Ok(value)
}

fn parse_env_mib(val: &Value) -> RpcResult<i128> {
    if let Some(i) = as_strict_i64(val) {
        return Ok(i128::from(i).saturating_mul(MIB));
    }
    if let Some(s) = val.as_str() {
        let parsed = s
            .trim()
            .parse::<i128>()
            .map_err(|_| RpcError::value_error("git_budget_invalid"))?;
        return Ok(parsed.saturating_mul(MIB));
    }
    Err(RpcError::value_error("git_budget_invalid"))
}

pub fn git_compute_budget(payload: &Value) -> RpcResult<Value> {
    let max_mem = i128::from(file_limit("overleaf_git_memory_bytes"));
    let max_ws = i128::from(file_limit("overleaf_git_workspace_bytes"));

    let probe_ok = payload
        .get("probe_ok")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut capacity: i128 = 0;
    let mut available: i128 = 0;
    let mut cpu: i128 = 1;

    if probe_ok {
        let raw_total = payload
            .get("memory_total")
            .and_then(as_strict_i64)
            .unwrap_or(0);
        let raw_avail = payload
            .get("memory_available")
            .and_then(as_strict_i64)
            .unwrap_or(0);
        let raw_cpu = payload
            .get("cpu_affinity_count")
            .and_then(as_strict_i64)
            .unwrap_or(1);
        capacity = i128::from(raw_total);
        available = i128::from(raw_avail);
        cpu = i128::from(raw_cpu).max(1);

        let cgroup_root = payload
            .get("cgroup_root")
            .and_then(Value::as_str)
            .unwrap_or("/sys/fs/cgroup");
        let cgroup = Path::new(cgroup_root);
        let cgroup_result: Result<(), ()> = (|| {
            let mem_max_path = cgroup.join("memory.max");
            if mem_max_path.is_file() {
                let text = fs::read_to_string(&mem_max_path).map_err(|_| ())?;
                let maximum = text.trim();
                if maximum != "max" {
                    let max_num = maximum.parse::<i128>().map_err(|_| ())?;
                    let cur_text =
                        fs::read_to_string(cgroup.join("memory.current")).map_err(|_| ())?;
                    let cur_num = cur_text.trim().parse::<i128>().map_err(|_| ())?;
                    capacity = capacity.min(max_num);
                    available = available.min((max_num - cur_num).max(0));
                }
            }
            let cpu_max_path = cgroup.join("cpu.max");
            if cpu_max_path.is_file() {
                let text = fs::read_to_string(&cpu_max_path).map_err(|_| ())?;
                let mut parts = text.split_whitespace();
                let quota = parts.next().ok_or(())?;
                let period = parts.next().ok_or(())?;
                if parts.next().is_some() {
                    return Err(());
                }
                if quota != "max" {
                    let q = quota.parse::<f64>().map_err(|_| ())?;
                    let p = period.parse::<f64>().map_err(|_| ())?;
                    if p <= 0.0 {
                        return Err(());
                    }
                    let capped = (q / p).ceil() as i128;
                    cpu = cpu.min(capped.max(1));
                }
            }
            Ok(())
        })();
        if cgroup_result.is_err() {
            capacity = 0;
            available = 0;
            cpu = 1;
        }
    }

    let disk_free = payload.get("disk_free").and_then(as_strict_i64);
    let mut memory: i128 = 256 * MIB;
    let mut disk: i128 = match disk_free {
        Some(free) => max_ws.min(i128::from(free) / 64),
        None => 64 * MIB,
    };

    if let Some(val) = payload.get("env_memory_mib").filter(|v| !v.is_null()) {
        let parsed = parse_env_mib(val)?;
        if parsed < 128 * MIB || parsed > max_mem {
            return Err(RpcError::value_error("git_budget_invalid"));
        }
        memory = parsed;
    }
    if let Some(val) = payload.get("env_workspace_mib").filter(|v| !v.is_null()) {
        let parsed = parse_env_mib(val)?;
        if parsed < MIB || parsed > max_ws {
            return Err(RpcError::value_error("git_budget_invalid"));
        }
        disk = parsed;
    }

    Ok(json!({
        "memory_bytes": memory as i64,
        "workspace_bytes": disk as i64,
        "cpu_count": cpu as i64,
        "memory_capacity": capacity as i64,
        "memory_available": available as i64,
        "disk_free": disk_free.unwrap_or(-1)
    }))
}

pub fn git_push_argv(payload: &Value) -> RpcResult<Value> {
    let git_exe = payload
        .get("git_executable")
        .and_then(Value::as_str)
        .unwrap_or("git");
    let working_tree_dir = payload
        .get("working_tree_dir")
        .and_then(Value::as_str)
        .unwrap_or("");
    let commit = payload.get("commit").and_then(Value::as_str).unwrap_or("");
    let target = payload.get("target").and_then(Value::as_str).unwrap_or("");
    let window = payload
        .get("pack_window_bytes")
        .and_then(as_strict_u64)
        .unwrap_or_else(|| file_limit("overleaf_pack_window_bytes"));
    let delta = payload
        .get("pack_delta_bytes")
        .and_then(as_strict_u64)
        .unwrap_or_else(|| file_limit("overleaf_pack_delta_bytes"));

    Ok(json!([
        git_exe,
        "-C",
        working_tree_dir,
        "-c",
        "pack.threads=1",
        "-c",
        format!("pack.windowMemory={window}"),
        "-c",
        format!("pack.deltaCacheSize={delta}"),
        "push",
        "--porcelain",
        "--",
        "origin",
        format!("{commit}:{target}")
    ]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_git_arguments_and_control_schema() {
        let proj = "a".repeat(24);
        assert!(git_ops_validate_arguments(&json!({
            "arguments": {
                "project_id": proj,
                "file_path": "main.tex",
                "tofu_write_receipt": {"owner_user_id": 7, "request_id": "b".repeat(32)}
            }
        }))
        .is_ok());

        assert!(git_ops_validate_arguments(&json!({
            "arguments": {"project_id": "../bad"}
        }))
        .is_err());

        assert!(git_ops_validate_arguments(&json!({
            "arguments": {"project_id": proj, "nested": {"a": 1}}
        }))
        .is_err());

        assert!(git_ops_validate_arguments(&json!({
            "arguments": {
                "project_id": proj,
                "tofu_write_receipt": {"owner_user_id": 0, "request_id": "b".repeat(32)}
            }
        }))
        .is_err());
    }

    #[test]
    fn computes_fixed_memory_budget_and_enforces_override_ceilings() {
        let out = git_compute_budget(&json!({
            "probe_ok": false,
            "disk_free": null,
            "cgroup_root": "/nonexistent"
        }))
        .unwrap();
        assert_eq!(out["memory_bytes"], 256 * 1024 * 1024);
        assert_eq!(out["workspace_bytes"], 64 * 1024 * 1024);
        assert_eq!(out["cpu_count"], 1);

        let err = git_compute_budget(&json!({
            "probe_ok": false,
            "env_memory_mib": "513",
            "cgroup_root": "/nonexistent"
        }))
        .unwrap_err();
        assert_eq!(err.message, "git_budget_invalid");
    }

    #[test]
    fn builds_git_push_argv() {
        let argv = git_push_argv(&json!({
            "git_executable": "/usr/bin/git",
            "working_tree_dir": "/tmp/repo",
            "commit": "c".repeat(40),
            "target": "refs/heads/master",
            "pack_window_bytes": 33554432,
            "pack_delta_bytes": 8388608
        }))
        .unwrap();
        let arr = argv.as_array().unwrap();
        assert_eq!(arr[0], "/usr/bin/git");
        assert!(arr.iter().any(|v| v == "pack.threads=1"));
        assert!(arr.iter().any(|v| v == "pack.windowMemory=33554432"));
    }
}
