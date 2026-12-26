#![forbid(unsafe_code)]
//! GitOperations argument/budget/result validation, workspace usage, request writing, resource budgeting, and push argv.

use crate::error::{RpcError, RpcResult};
use crate::overleaf_mcp::contract::{file_limit, file_receipts_schema, write_err};
use crate::overleaf_mcp::json_schema::{
    as_schema_f64, as_strict_i64, as_strict_u64, validate_schema,
};
use serde_json::{json, Value};
use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};

const MIB: i128 = 1024 * 1024;

fn is_valid_project_id(id: &str) -> bool {
    id.len() == 24 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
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
    let path = Path::new(payload.get("path").and_then(Value::as_str).unwrap_or(""));
    let value = payload.get("value").unwrap_or(&Value::Null);
    let maximum = payload
        .get("maximum")
        .and_then(as_strict_u64)
        .unwrap_or_else(|| file_limit("overleaf_git_request_bytes")) as usize;

    let encoded = serde_json::to_vec(value).map_err(|_| write_err("git_arguments_invalid"))?;
    if encoded.len() > maximum {
        return Err(write_err("git_request_limit"));
    }
    let mut file = crate::create_new_private_file(path)
        .map_err(|e| RpcError::os_error(format!("open request failed: {e}")))?;
    if let Err(e) = file.write_all(&encoded) {
        drop(file);
        let _ = fs::remove_file(path);
        return Err(RpcError::os_error(format!("write request failed: {e}")));
    }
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
    if !project.is_some_and(is_valid_project_id) {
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

    let file = crate::open_regular_file(Path::new(path))
        .map_err(|e| RpcError::os_error(format!("open result failed: {e}")))?;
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

/// Compute the fixed, hardware-independent Overleaf git worker budget.
///
/// Per Standing Principle 3 (hardware never limits work), host memory, CPU
/// affinity, cgroup quotas, and free disk space never size, cap, or shrink
/// worker budgets. Only explicit schema-bounded overrides (`env_memory_mib`
/// and `env_workspace_mib`) adjust the fixed defaults within contract limits.
pub fn git_compute_budget(payload: &Value) -> RpcResult<Value> {
    let max_mem = i128::from(file_limit("overleaf_git_memory_bytes"));
    let max_ws = i128::from(file_limit("overleaf_git_workspace_bytes"));

    let mut memory: i128 = 256 * MIB;
    let mut disk: i128 = 64 * MIB;
    let cpu: i128 = 1;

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

    let to_i64 = |v: i128| i64::try_from(v).unwrap_or(if v < 0 { i64::MIN } else { i64::MAX });
    Ok(json!({
        "memory_bytes": to_i64(memory),
        "workspace_bytes": to_i64(disk),
        "cpu_count": to_i64(cpu),
        "memory_capacity": 0,
        "memory_available": 0,
        "disk_free": -1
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
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    struct ScopedDir(PathBuf);

    impl ScopedDir {
        fn new(label: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "tofu-overleaf-gitops-{label}-{}-{}",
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
    fn validates_git_arguments_and_control_schema() {
        let proj = "a".repeat(24);
        assert_eq!(
            git_ops_validate_arguments(&json!({
                "arguments": {
                    "project_id": proj,
                    "file_path": "main.tex",
                    "tofu_write_receipt": {"owner_user_id": 7, "request_id": "b".repeat(32)}
                }
            }))
            .unwrap(),
            json!({"ok": true})
        );

        let bad_proj = git_ops_validate_arguments(&json!({
            "arguments": {"project_id": "../bad"}
        }))
        .unwrap_err();
        assert_eq!(bad_proj.error_type, "WriteError");
        assert_eq!(bad_proj.message, "write_project_invalid");

        let nested = git_ops_validate_arguments(&json!({
            "arguments": {"project_id": proj, "nested": {"a": 1}}
        }))
        .unwrap_err();
        assert_eq!(nested.error_type, "WriteError");
        assert_eq!(nested.message, "git_arguments_invalid");

        let bad_ctrl = git_ops_validate_arguments(&json!({
            "arguments": {
                "project_id": proj,
                "tofu_write_receipt": {"owner_user_id": 0, "request_id": "b".repeat(32)}
            }
        }))
        .unwrap_err();
        assert_eq!(bad_ctrl.error_type, "WriteError");
        assert_eq!(bad_ctrl.message, "git_arguments_invalid");

        let long_key = git_ops_validate_arguments(&json!({
            "arguments": {"project_id": proj, "k".repeat(129): "v"}
        }))
        .unwrap_err();
        assert_eq!(long_key.message, "git_arguments_invalid");
    }

    #[test]
    fn validates_budget_workspace_usage_request_write_and_result_reading() {
        let tools = git_ops_tools(&json!({})).unwrap();
        let tool_list = tools.as_array().unwrap();
        assert!(tool_list.contains(&json!("rewrite_file")));
        assert!(tool_list.contains(&json!("read_file")));

        let valid_budget = git_ops_validate_budget(&json!({
            "memory_bytes": 256 * 1024 * 1024,
            "workspace_bytes": 1024 * 1024,
            "seconds": null,
        }))
        .unwrap();
        assert_eq!(
            valid_budget["seconds"],
            json!(file_limit("overleaf_write_seconds"))
        );

        for bad_budget in [
            json!({"memory_bytes": 64 * 1024 * 1024, "workspace_bytes": 1024}),
            json!({"memory_bytes": 256 * 1024 * 1024, "workspace_bytes": -1}),
            json!({"memory_bytes": 256 * 1024 * 1024, "workspace_bytes": 1024, "seconds": 0}),
            json!({"memory_bytes": 256 * 1024 * 1024, "workspace_bytes": 1024, "seconds": true}),
        ] {
            let err = git_ops_validate_budget(&bad_budget).unwrap_err();
            assert_eq!(err.error_type, "WriteError");
            assert_eq!(err.message, "git_budget_invalid");
        }

        let dir = ScopedDir::new("io");
        fs::write(dir.0.join("a.tex"), b"hello").unwrap();
        fs::write(dir.0.join("b.tex"), b"world!").unwrap();
        let usage = git_ops_workspace_usage(&json!({
            "root": dir.0.to_string_lossy(),
            "maximum_files": 10,
        }))
        .unwrap();
        assert_eq!(usage["count"], json!(2));
        assert_eq!(usage["size"], json!(11));

        let too_many = git_ops_workspace_usage(&json!({
            "root": dir.0.to_string_lossy(),
            "maximum_files": 1,
        }))
        .unwrap_err();
        assert_eq!(too_many.message, "git_workspace_file_limit");

        let req_path = dir.0.join("req.json");
        let written = git_ops_write_request(&json!({
            "path": req_path.to_string_lossy(),
            "value": {"hello": "world"},
            "maximum": 64,
        }))
        .unwrap();
        assert_eq!(written["bytes"], json!(17));

        let too_big_req = git_ops_write_request(&json!({
            "path": dir.0.join("req2.json").to_string_lossy(),
            "value": {"hello": "world"},
            "maximum": 4,
        }))
        .unwrap_err();
        assert_eq!(too_big_req.message, "git_request_limit");

        // Read result for read tool vs error result vs invalid non-string read result.
        let ok_res = dir.0.join("ok.json");
        fs::write(&ok_res, br#"{"ok":true,"result":"file contents"}"#).unwrap();
        assert_eq!(
            git_ops_read_result(&json!({"path": ok_res.to_string_lossy(), "name": "read_file"}))
                .unwrap(),
            json!("file contents")
        );

        let err_res = dir.0.join("err.json");
        fs::write(&err_res, br#"{"ok":false,"error":"git_auth_failed"}"#).unwrap();
        assert_eq!(
            git_ops_read_result(&json!({"path": err_res.to_string_lossy(), "name": "read_file"}))
                .unwrap_err()
                .message,
            "git_auth_failed"
        );

        let bad_shape = dir.0.join("bad_shape.json");
        fs::write(&bad_shape, br#"{"ok":true,"result":123}"#).unwrap();
        assert_eq!(
            git_ops_read_result(&json!({"path": bad_shape.to_string_lossy(), "name": "read_file"}))
                .unwrap_err()
                .message,
            "git_result_invalid"
        );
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

    #[test]
    fn write_request_over_limit_leaves_no_file() {
        let dir = ScopedDir::new("req-limit");
        let req = dir.0.join("oversized.json");
        let err = git_ops_write_request(&json!({
            "path": req.to_string_lossy(),
            "value": {"hello": "world"},
            "maximum": 4
        }))
        .unwrap_err();
        assert_eq!(err.error_type, "WriteError");
        assert_eq!(err.message, "git_request_limit");
        assert!(fs::symlink_metadata(&req).is_err());
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn git_ops_hardens_request_result_and_cgroup_io() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let mode_of = |p: &Path| fs::symlink_metadata(p).unwrap().permissions().mode() & 0o777;
        let dir = ScopedDir::new("hardening");

        // git_ops_write_request writes 0o600, refuses existing files, and refuses dangling symlinks.
        let req = dir.0.join("req.json");
        git_ops_write_request(&json!({
            "path": req.to_string_lossy(),
            "value": {"ok": true},
            "maximum": 64
        }))
        .unwrap();
        assert_eq!(mode_of(&req), 0o600);
        assert!(git_ops_write_request(&json!({
            "path": req.to_string_lossy(),
            "value": {"ok": false},
            "maximum": 64
        }))
        .is_err());
        assert_eq!(fs::read(&req).unwrap(), br#"{"ok":true}"#);

        let missing_target = dir.0.join("never-created.json");
        let dangling_req = dir.0.join("dangling-req.json");
        symlink(&missing_target, &dangling_req).unwrap();
        assert!(git_ops_write_request(&json!({
            "path": dangling_req.to_string_lossy(),
            "value": {"ok": true},
            "maximum": 64
        }))
        .is_err());
        assert!(fs::symlink_metadata(&missing_target).is_err());

        // git_ops_read_result rejects symlinks and FIFOs without blocking.
        let real_res = dir.0.join("real-res.json");
        fs::write(&real_res, br#"{"ok":true,"result":"ok"}"#).unwrap();
        let sym_res = dir.0.join("sym-res.json");
        symlink(&real_res, &sym_res).unwrap();
        assert!(git_ops_read_result(&json!({
            "path": sym_res.to_string_lossy(),
            "name": "read_file"
        }))
        .is_err());

        let fifo_res = dir.0.join("fifo-res.json");
        crate::tests::make_fifo(&fifo_res);
        let fifo_res_str = fifo_res.to_string_lossy().into_owned();
        let fifo_read = crate::tests::run_nonblocking("git_ops_read_result(fifo)", move || {
            git_ops_read_result(&json!({
                "path": fifo_res_str,
                "name": "read_file"
            }))
        });
        assert!(fifo_read.is_err());

        // Principle 3: git_compute_budget must never probe cgroups or size/shrink
        // budgets from host CPU, memory, or disk headroom (even when cgroup_root
        // holds FIFOs or tiny quotas/disk_free values).
        let cg_fifo = dir.0.join("cg-fifo");
        fs::create_dir(&cg_fifo).unwrap();
        crate::tests::make_fifo(&cg_fifo.join("memory.max"));
        crate::tests::make_fifo(&cg_fifo.join("cpu.max"));
        let cg_fifo_str = cg_fifo.to_string_lossy().into_owned();
        let out = crate::tests::run_nonblocking("git_compute_budget ignores cgroup", move || {
            git_compute_budget(&json!({
                "probe_ok": true,
                "memory_total": 1_073_741_824_i64,
                "memory_available": 1_073_741_824_i64,
                "cpu_affinity_count": 16,
                "disk_free": 1024,
                "cgroup_root": cg_fifo_str
            }))
        })
        .unwrap();
        assert_eq!(out["memory_bytes"], 256 * 1024 * 1024);
        assert_eq!(out["workspace_bytes"], 64 * 1024 * 1024);
        assert_eq!(out["cpu_count"], 1);
        assert_eq!(out["memory_capacity"], 0);
        assert_eq!(out["memory_available"], 0);
        assert_eq!(out["disk_free"], -1);

        // Explicit schema-bounded overrides still work without hardware probing.
        let overridden = git_compute_budget(&json!({
            "probe_ok": true,
            "disk_free": 1024,
            "env_memory_mib": 384,
            "env_workspace_mib": 128
        }))
        .unwrap();
        assert_eq!(overridden["memory_bytes"], 384 * 1024 * 1024);
        assert_eq!(overridden["workspace_bytes"], 128 * 1024 * 1024);
        assert_eq!(overridden["cpu_count"], 1);
    }
}
