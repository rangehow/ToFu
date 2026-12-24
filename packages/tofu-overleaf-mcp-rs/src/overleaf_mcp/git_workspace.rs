#![forbid(unsafe_code)]
//! Git workspace ownership markers, sweep planning, and git worker IPC/env/error helpers.

use crate::error::{RpcError, RpcResult};
use crate::overleaf_mcp::contract::{file_limit, write_err};
use crate::overleaf_mcp::json_schema::{as_schema_f64, as_strict_i64, as_strict_u64};
use base64::Engine as _;
use serde_json::{json, Value};
use std::fs;
use std::io::Read;
use std::path::Path;

const MAX_OWNER_MARKER_BYTES: u64 = 1024;

fn read_owner_marker(path: &Path) -> std::io::Result<Vec<u8>> {
    let file = crate::open_regular_file(path)?;
    let mut bytes = Vec::new();
    file.take(MAX_OWNER_MARKER_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_OWNER_MARKER_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "owner marker exceeds maximum size",
        ));
    }
    Ok(bytes)
}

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
            crate::write_file_atomic_private(&marker, encoded.as_bytes())
                .map_err(|e| RpcError::os_error(format!("write marker failed: {e}")))?;
            Ok(json!({ "ok": true }))
        }
        "worker" | "retire" => {
            let bytes = read_owner_marker(&marker)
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
            crate::write_file_atomic_private(&marker, encoded.as_bytes())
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
        if count > maximum.saturating_mul(2) {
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
        let Ok(raw) = read_owner_marker(&marker) else {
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

    let encoded = serde_json::to_vec(value)
        .map_err(|e| RpcError::value_error(format!("encode result failed: {e}")))?;
    if encoded.len() > maximum {
        return Err(write_err("git_response_limit"));
    }
    crate::write_file_atomic_private(Path::new(path), &encoded)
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
    let next_count = index
        .checked_add(1)
        .ok_or_else(|| RpcError::value_error("config_index overflow"))?;
    let mut env = serde_json::Map::new();
    env.insert(
        "GIT_CONFIG_COUNT".to_string(),
        Value::String(next_count.to_string()),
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
        assert_eq!(
            res["env"]["GIT_CONFIG_VALUE_3"],
            format!(
                "Authorization: Basic {}",
                base64::engine::general_purpose::STANDARD.encode("git:tok")
            )
        );
    }

    #[test]
    fn workspace_marker_lifecycle_sweep_planning_result_limits_and_error_classification() {
        use std::path::PathBuf;
        use std::sync::atomic::{AtomicU64, Ordering};

        static SEQ: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "tofu-overleaf-ws-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let job1 = root.join("job-1");
        let job2 = root.join("job-2");
        let ignored = root.join("not-a-job");
        fs::create_dir_all(&job1).unwrap();
        fs::create_dir_all(&job2).unwrap();
        fs::create_dir_all(&ignored).unwrap();
        let _cleanup = scopeguard_dir(root.clone());

        // Create -> worker -> retire marker lifecycle on job-1.
        assert_eq!(
            git_workspace_update_marker(&json!({
                "root": job1.to_string_lossy(),
                "mode": "create",
                "parent": {"pid": 111, "created": 10.0}
            }))
            .unwrap(),
            json!({"ok": true})
        );
        assert_eq!(
            git_workspace_update_marker(&json!({
                "root": job1.to_string_lossy(),
                "mode": "worker",
                "worker": {"pid": 222, "created": 11.0}
            }))
            .unwrap(),
            json!({"ok": true})
        );
        assert_eq!(
            git_workspace_update_marker(&json!({
                "root": job1.to_string_lossy(),
                "mode": "retire"
            }))
            .unwrap(),
            json!({"ok": true})
        );
        let bad_mode = git_workspace_update_marker(&json!({
            "root": job1.to_string_lossy(),
            "mode": "invalid"
        }))
        .unwrap_err();
        assert_eq!(bad_mode.error_type, "ValueError");
        assert_eq!(
            bad_mode.message,
            "unknown git_workspace_update_marker mode: invalid"
        );

        // job-2 with wrong schema is ignored by sweep; job-1 is surfaced with parent, worker, and retired=true.
        fs::write(job2.join("owner.json"), br#"{"schema":99}"#).unwrap();
        let plan = git_workspace_plan_sweep(&json!({"root": root.to_string_lossy()})).unwrap();
        let candidates = plan["candidates"].as_array().unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0]["retired"], json!(true));
        assert_eq!(candidates[0]["parent"]["pid"], json!(111));
        assert_eq!(candidates[0]["worker"]["pid"], json!(222));

        // Result writer enforces maximum byte bound.
        let res_file = root.join("res.json");
        let ok_w = git_worker_write_result(&json!({
            "path": res_file.to_string_lossy(),
            "value": {"ok": true},
            "maximum": 64
        }))
        .unwrap();
        assert_eq!(ok_w["bytes"], json!(11));
        let over_w = git_worker_write_result(&json!({
            "path": res_file.to_string_lossy(),
            "value": {"ok": true, "blob": "x".repeat(100)},
            "maximum": 32
        }))
        .unwrap_err();
        assert_eq!(over_w.error_type, "WriteError");
        assert_eq!(over_w.message, "git_response_limit");

        // Base env sets non-interactive git prompt and pack limits.
        let base_env = git_worker_base_env(&json!({"source_dir": "/tmp/src"})).unwrap();
        assert_eq!(base_env["OVERLEAF_TEMP_DIR"], json!("/tmp/src"));
        assert_eq!(base_env["GIT_TERMINAL_PROMPT"], json!("0"));
        assert_eq!(base_env["GIT_CONFIG_COUNT"], json!("3"));

        // Error classification precedence: memory > write > unconfirmed.
        assert_eq!(
            git_worker_classify_error(
                &json!({"is_memory_error": true, "is_write_error": true, "message": "x"})
            )
            .unwrap(),
            json!("git_memory_limit")
        );
        assert_eq!(
            git_worker_classify_error(
                &json!({"is_memory_error": false, "is_write_error": true, "message": "write_conflict"})
            )
            .unwrap(),
            json!("write_conflict")
        );
        assert_eq!(
            git_worker_classify_error(
                &json!({"is_memory_error": false, "is_write_error": false, "message": "boom"})
            )
            .unwrap(),
            json!("git_operation_unconfirmed")
        );

        fn scopeguard_dir(path: PathBuf) -> impl Drop {
            struct Guard(PathBuf);
            impl Drop for Guard {
                fn drop(&mut self) {
                    fs::remove_dir_all(&self.0).ok();
                }
            }
            Guard(path)
        }
    }

    fn fresh_temp_dir(label: &str) -> (std::path::PathBuf, impl Drop) {
        struct Guard(std::path::PathBuf);
        impl Drop for Guard {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let dir = std::env::temp_dir().join(format!(
            "tofu-overleaf-ws-{label}-{}",
            uuid::Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&dir).unwrap();
        (dir.clone(), Guard(dir))
    }

    #[test]
    fn worker_write_result_over_limit_leaves_no_file_and_preserves_existing() {
        let (dir, _guard) = fresh_temp_dir("limit");
        let missing = dir.join("missing.json");
        let err = git_worker_write_result(&json!({
            "path": missing.to_string_lossy(),
            "value": {"blob": "x".repeat(64)},
            "maximum": 16
        }))
        .unwrap_err();
        assert_eq!(err.error_type, "WriteError");
        assert_eq!(err.message, "git_response_limit");
        assert!(fs::symlink_metadata(&missing).is_err());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);

        let existing = dir.join("existing.json");
        fs::write(&existing, br#"{"keep":1}"#).unwrap();
        let err = git_worker_write_result(&json!({
            "path": existing.to_string_lossy(),
            "value": {"blob": "x".repeat(64)},
            "maximum": 16
        }))
        .unwrap_err();
        assert_eq!(err.error_type, "WriteError");
        assert_eq!(err.message, "git_response_limit");
        assert_eq!(fs::read(&existing).unwrap(), br#"{"keep":1}"#);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);

        let ok = git_worker_write_result(&json!({
            "path": existing.to_string_lossy(),
            "value": {"ok": true},
            "maximum": 64
        }))
        .unwrap();
        assert_eq!(ok["bytes"], json!(11));
        assert_eq!(fs::read(&existing).unwrap(), br#"{"ok":true}"#);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);

        // Failed rename onto an existing directory cleans up its temporary sibling.
        let as_dir = dir.join("occupied-dir");
        fs::create_dir(&as_dir).unwrap();
        let dir_err = git_worker_write_result(&json!({
            "path": as_dir.to_string_lossy(),
            "value": {"ok": true},
            "maximum": 64
        }));
        assert!(dir_err.is_err());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn workspace_marker_and_result_harden_symlinks_fifos_bounds_and_modes() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let mode_of = |p: &Path| fs::symlink_metadata(p).unwrap().permissions().mode() & 0o777;
        let base_marker = r#"{"schema":1,"parent":{"pid":1,"created":1.0}}"#;
        let padded_marker =
            |len: usize| format!("{base_marker}{}", " ".repeat(len - base_marker.len()));

        let (dir, _guard) = fresh_temp_dir("hardening");
        let victim = dir.join("victim.json");
        fs::write(&victim, base_marker).unwrap();

        // create replaces a pre-planted symlink without following it, producing a 0o600 file.
        let job_create = dir.join("job-create");
        fs::create_dir(&job_create).unwrap();
        let create_marker = job_create.join("owner.json");
        symlink(&victim, &create_marker).unwrap();
        git_workspace_update_marker(&json!({
            "root": job_create.to_string_lossy(),
            "mode": "create",
            "parent": {"pid": 9, "created": 2.0}
        }))
        .unwrap();
        assert_eq!(fs::read_to_string(&victim).unwrap(), base_marker);
        assert!(!fs::symlink_metadata(&create_marker)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(mode_of(&create_marker), 0o600);
        assert_eq!(fs::read_dir(&job_create).unwrap().count(), 1);

        // worker and retire ignore a pre-planted symlink at fixed owner.next and keep mode 0o600.
        let next_victim = dir.join("next-victim.json");
        fs::write(&next_victim, "SENTINEL").unwrap();
        symlink(&next_victim, job_create.join("owner.next")).unwrap();
        git_workspace_update_marker(&json!({
            "root": job_create.to_string_lossy(),
            "mode": "worker",
            "worker": {"pid": 10, "created": 3.0}
        }))
        .unwrap();
        assert_eq!(fs::read_to_string(&next_victim).unwrap(), "SENTINEL");
        assert_eq!(mode_of(&create_marker), 0o600);
        assert_eq!(fs::read_dir(&job_create).unwrap().count(), 2);

        git_workspace_update_marker(&json!({
            "root": job_create.to_string_lossy(),
            "mode": "retire"
        }))
        .unwrap();
        assert_eq!(fs::read_to_string(&next_victim).unwrap(), "SENTINEL");
        assert_eq!(mode_of(&create_marker), 0o600);
        assert_eq!(fs::read_dir(&job_create).unwrap().count(), 2);

        // worker and retire reject symlink, FIFO, and 1025-byte owner markers.
        let job_sym = dir.join("job-sym");
        fs::create_dir(&job_sym).unwrap();
        symlink(&victim, job_sym.join("owner.json")).unwrap();
        for mode in ["worker", "retire"] {
            assert!(git_workspace_update_marker(&json!({
                "root": job_sym.to_string_lossy(),
                "mode": mode,
                "worker": {"pid": 11, "created": 4.0}
            }))
            .is_err());
        }
        assert_eq!(fs::read_to_string(&victim).unwrap(), base_marker);

        let job_fifo = dir.join("job-fifo");
        fs::create_dir(&job_fifo).unwrap();
        crate::tests::make_fifo(&job_fifo.join("owner.json"));
        for mode in ["worker", "retire"] {
            let root_str = job_fifo.to_string_lossy().into_owned();
            let res = crate::tests::run_nonblocking(mode, move || {
                git_workspace_update_marker(&json!({
                    "root": root_str,
                    "mode": mode,
                    "worker": {"pid": 12, "created": 5.0}
                }))
            });
            assert!(res.is_err(), "{mode} must reject FIFO owner marker");
        }

        let job_big = dir.join("job-big");
        fs::create_dir(&job_big).unwrap();
        fs::write(job_big.join("owner.json"), padded_marker(1025)).unwrap();
        for mode in ["worker", "retire"] {
            assert!(git_workspace_update_marker(&json!({
                "root": job_big.to_string_lossy(),
                "mode": mode,
                "worker": {"pid": 13, "created": 6.0}
            }))
            .is_err());
        }

        let job_exact = dir.join("job-exact");
        fs::create_dir(&job_exact).unwrap();
        fs::write(job_exact.join("owner.json"), padded_marker(1024)).unwrap();

        // plan_sweep includes only valid markers <= 1024 bytes and never blocks on FIFO.
        let sweep_root = dir.to_string_lossy().into_owned();
        let plan = crate::tests::run_nonblocking("plan_sweep", move || {
            git_workspace_plan_sweep(&json!({"root": sweep_root}))
        })
        .unwrap();
        let mut paths: Vec<String> = plan["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["path"].as_str().unwrap().to_owned())
            .collect();
        paths.sort();
        let mut expected = vec![
            job_create.to_string_lossy().into_owned(),
            job_exact.to_string_lossy().into_owned(),
        ];
        expected.sort();
        assert_eq!(paths, expected);

        // Exactly 1024 bytes is also accepted by worker update.
        git_workspace_update_marker(&json!({
            "root": job_exact.to_string_lossy(),
            "mode": "worker",
            "worker": {"pid": 14, "created": 7.0}
        }))
        .unwrap();
        assert_eq!(mode_of(&job_exact.join("owner.json")), 0o600);

        // git_worker_write_result writes 0o600 and does not follow symlinks.
        let res_dir = dir.join("results");
        fs::create_dir(&res_dir).unwrap();
        let fresh_res = res_dir.join("out.json");
        git_worker_write_result(&json!({
            "path": fresh_res.to_string_lossy(),
            "value": {"ok": true},
            "maximum": 64
        }))
        .unwrap();
        assert_eq!(mode_of(&fresh_res), 0o600);
        assert_eq!(fs::read_dir(&res_dir).unwrap().count(), 1);

        let sym_res = res_dir.join("sym.json");
        symlink(&next_victim, &sym_res).unwrap();
        git_worker_write_result(&json!({
            "path": sym_res.to_string_lossy(),
            "value": {"ok": true},
            "maximum": 64
        }))
        .unwrap();
        assert_eq!(fs::read_to_string(&next_victim).unwrap(), "SENTINEL");
        assert!(!fs::symlink_metadata(&sym_res)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(mode_of(&sym_res), 0o600);
    }
}
