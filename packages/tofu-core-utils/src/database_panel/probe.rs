//! Pure-Rust engine status assembly, path classification, and candidate ranking for `probe.py`.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use crate::error::CoreUtilsResult;

use super::util::{json_str_or_empty, json_truthy, opt_f64, opt_str};

const DEFAULT_WALK_LIMIT: usize = 200_000;
const DEFAULT_WALK_DEADLINE_S: f64 = 20.0;
const DEFAULT_RECOMMEND_MIN_FREE_BYTES: i64 = 2 * 1024 * 1024 * 1024;

/// Cheap positive/absent witness matching `probe._status_has_data`.
pub(crate) fn status_has_data(path: &Path) -> Option<bool> {
    match fs::metadata(path) {
        Ok(meta) => {
            if meta.is_file() {
                return Some(meta.len() > 0);
            }
            let wal = path.join("active.wal");
            match fs::metadata(wal) {
                Ok(wm) if wm.is_file() && wm.len() > 0 => Some(true),
                _ => None,
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Some(false),
        Err(_) => None,
    }
}

/// Bounded directory byte walk with entry cap and wall-clock deadline (never follows symlinks).
pub(crate) fn op_walk_dir_bytes(payload: &Value) -> CoreUtilsResult<Value> {
    let root = Path::new(opt_str(payload, "root").unwrap_or(""));
    let walk_limit = payload
        .get("walk_limit")
        .and_then(Value::as_u64)
        .map_or(DEFAULT_WALK_LIMIT, |v| v as usize);
    let deadline_s = opt_f64(payload, "deadline_s")
        .filter(|v| v.is_finite() && *v >= 0.0)
        .unwrap_or(DEFAULT_WALK_DEADLINE_S);
    let deadline = Instant::now() + Duration::from_secs_f64(deadline_s);

    let mut total: u64 = 0;
    let mut walked: usize = 0;
    let mut stack = vec![root.to_path_buf()];

    while let Some(current) = stack.pop() {
        let Ok(entries) = fs::read_dir(&current) else {
            return Ok(Value::Null);
        };
        for item in entries {
            let Ok(entry) = item else {
                return Ok(Value::Null);
            };
            walked += 1;
            if walked > walk_limit {
                return Ok(json!(total));
            }
            if (walked & 0x3FF) == 0 && Instant::now() > deadline {
                return Ok(json!(total));
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_dir() {
                stack.push(entry.path());
            } else if ft.is_file() {
                if let Ok(meta) = fs::symlink_metadata(entry.path()) {
                    total = total.saturating_add(meta.len());
                }
            }
        }
    }

    Ok(json!(total))
}

/// Expose cheap data witness as an RPC op.
pub(crate) fn op_status_has_data(payload: &Value) -> CoreUtilsResult<Value> {
    let path = Path::new(opt_str(payload, "path").unwrap_or(""));
    Ok(status_has_data(path).map_or(Value::Null, Value::Bool))
}

/// Assemble the light display snapshot for `probe.engine_status`.
pub(crate) fn op_engine_status(payload: &Value) -> CoreUtilsResult<Value> {
    let empty = Map::new();
    let selection = payload
        .get("selection")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let runtime = payload
        .get("runtime")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let fs_map = payload
        .get("fs")
        .and_then(Value::as_object)
        .unwrap_or(&empty);

    let mut backend = opt_str(payload, "backend").unwrap_or("unknown").to_owned();
    let runtime_ready = json_truthy(runtime.get("ready"));
    if runtime_ready {
        if let Some(rb) = runtime
            .get("backend")
            .and_then(Value::as_str)
            .filter(|rb| matches!(*rb, "sqlite" | "tofudb" | "postgres"))
        {
            backend = rb.to_owned();
        }
    }

    let root_str = opt_str(payload, "data_root").unwrap_or("");
    let root = Path::new(root_str);
    let sqlite_db = root.join("tofu.db");
    let tofudb_dir = root.join("tofudb-authority");

    let native_fastpath = if backend == "tofudb" {
        runtime
            .get("native_fastpath")
            .cloned()
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    };

    let authority_path: PathBuf = if backend == "tofudb" {
        if let Some(fp_obj) = native_fastpath.as_object() {
            if let Some(local) = fp_obj.get("localAuthority").and_then(Value::as_str) {
                PathBuf::from(local)
            } else {
                tofudb_dir.clone()
            }
        } else {
            tofudb_dir.clone()
        }
    } else if runtime_ready
        && runtime.get("backend").and_then(Value::as_str) == Some("sqlite")
        && json_truthy(runtime.get("authority_path"))
    {
        PathBuf::from(json_str_or_empty(runtime.get("authority_path")))
    } else {
        sqlite_db.clone()
    };

    let auth_str = authority_path.to_string_lossy().into_owned();
    let mut data_bytes: Option<u64> = None;
    let mut needs_dir_bytes_path: Option<String> = None;

    if authority_path.is_file() {
        let mut sum: Option<u64> = fs::metadata(&authority_path).ok().map(|m| m.len());
        if let Some(ref mut total) = sum {
            for suffix in ["-wal", "-shm"] {
                let side = PathBuf::from(format!("{auth_str}{suffix}"));
                if side.is_file() {
                    match fs::metadata(&side) {
                        Ok(m) => *total = total.saturating_add(m.len()),
                        Err(_) => {
                            sum = None;
                            break;
                        }
                    }
                }
            }
        }
        data_bytes = sum;
    } else if authority_path.is_dir() {
        needs_dir_bytes_path = Some(auth_str.clone());
    }

    let native_running = backend == "tofudb" && runtime_ready;
    let state_str = {
        let s = json_str_or_empty(runtime.get("state"));
        if s.is_empty() {
            "unknown".to_owned()
        } else {
            s
        }
    };
    let last_error = json_str_or_empty(runtime.get("last_error"));
    let backend_source = selection
        .get("source")
        .cloned()
        .unwrap_or_else(|| json!("unknown"));
    let migration_required = selection
        .get("migrationRequired")
        .cloned()
        .unwrap_or_else(|| json!(false));
    let deployment_mode = opt_str(payload, "deployment_mode").unwrap_or("unknown");

    let status = json!({
        "backend": backend,
        "backendSource": backend_source,
        "migrationRequired": migration_required,
        "deploymentMode": deployment_mode,
        "ready": runtime_ready,
        "state": state_str,
        "lastError": last_error,
        "dataRoot": root_str,
        "authorityPath": auth_str,
        "nativeFastpath": native_fastpath,
        "dataBytes": data_bytes,
        "filesystem": {
            "type": fs_map.get("filesystem_type").cloned().unwrap_or(Value::Null),
            "class": fs_map.get("storage_class").cloned().unwrap_or(Value::Null),
            "persistence": fs_map.get("persistence").cloned().unwrap_or(Value::Null),
            "freeBytes": fs_map.get("free_bytes").cloned().unwrap_or(Value::Null),
            "probeLatencyMs": fs_map.get("probe_latency_ms").cloned().unwrap_or(Value::Null),
            "evidence": "read-only",
        },
        "engines": {
            "sqlite": {
                "available": true,
                "availabilityState": "supported",
                "launchVerification": "not-checked",
                "hasData": status_has_data(&sqlite_db),
            },
            "tofudb": {
                "available": if native_running { Value::Bool(true) } else { Value::Null },
                "availabilityState": if native_running { "running" } else { "unknown" },
                "launchVerification": "not-checked",
                "binaryPath": "",
                "hasData": status_has_data(&tofudb_dir),
            },
        },
    });

    Ok(json!({
        "status": status,
        "needs_dir_bytes_path": needs_dir_bytes_path,
    }))
}

/// Format the `search_projection_state` response payload.
pub(crate) fn op_search_projection_state(payload: &Value) -> CoreUtilsResult<Value> {
    let active = opt_str(payload, "active").unwrap_or("");
    let configured = opt_str(payload, "configured_directory").unwrap_or("");
    let default_dir = opt_str(payload, "default_directory").unwrap_or("");
    let pending = opt_str(payload, "pending_directory").unwrap_or("");
    Ok(json!({
        "required": true,
        "directory": active,
        "configuredDirectory": configured,
        "defaultDirectory": default_dir,
        "pendingDirectory": pending,
        "restartRequired": active != pending,
    }))
}

/// Build `fastpath_state` for non-TofuDB backends (SQLite or unavailable).
pub(crate) fn op_sqlite_fastpath_state(payload: &Value) -> CoreUtilsResult<Value> {
    let backend = opt_str(payload, "backend").unwrap_or("");
    let empty = Map::new();
    let runtime = payload
        .get("runtime")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let supported = backend == "sqlite";

    let mut state = json!({
        "supported": supported,
        "kind": if supported { "sqlite" } else { "unavailable" },
        "mode": "unavailable",
        "enabled": false,
        "directory": "",
        "active": Value::Null,
        "activeDirectory": "",
        "restartRequired": false,
        "locked": false,
        "lockReason": "",
        "authorityPath": "",
        "shadowPath": "",
    });

    if !supported {
        return Ok(state);
    }

    let raw_mode = opt_str(payload, "env_mode").unwrap_or("off").trim();
    let mode = if raw_mode.is_empty() { "off" } else { raw_mode };
    let enabled = matches!(mode, "auto" | "required");
    let directory = opt_str(payload, "env_dir").unwrap_or("").trim();

    if let Some(obj) = state.as_object_mut() {
        obj.insert("mode".into(), json!(mode));
        obj.insert("enabled".into(), json!(enabled));
        obj.insert("directory".into(), json!(directory));

        if json_truthy(runtime.get("ready"))
            && runtime.get("backend").and_then(Value::as_str) == Some(backend)
        {
            if let Some(active) = runtime.get("fastpath_active").and_then(Value::as_bool) {
                let authority = json_str_or_empty(runtime.get("authority_path"));
                let shadow = json_str_or_empty(runtime.get("shadow_dir"));
                obj.insert("active".into(), json!(active));
                obj.insert("activeDirectory".into(), json!(authority));
                obj.insert("authorityPath".into(), json!(authority));
                obj.insert("shadowPath".into(), json!(shadow));
                obj.insert("restartRequired".into(), json!(enabled != active));
            }
        }
    }

    Ok(state)
}

/// Build the ordered list of candidate storage paths for discovery.
pub(crate) fn op_candidate_paths(payload: &Value) -> CoreUtilsResult<Value> {
    let mut candidates: Vec<String> = Vec::new();
    if let Some(root) = opt_str(payload, "data_root") {
        candidates.push(root.to_owned());
    }
    if let Some(tmp) = opt_str(payload, "temp_dir") {
        candidates.push(tmp.to_owned());
    }
    let dev_shm = Path::new("/dev/shm");
    if dev_shm.is_dir() {
        candidates.push("/dev/shm".to_owned());
    }
    if let Some(xdg) = opt_str(payload, "xdg_runtime_dir")
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        candidates.push(xdg.to_owned());
    }
    if let Some(home) = opt_str(payload, "home_dir")
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let cache = Path::new(home).join(".cache");
        candidates.push(cache.to_string_lossy().into_owned());
    }
    Ok(json!(candidates))
}

fn is_volatile_path(resolved_path: &str, storage_class: &str, ephemeral_roots: &[String]) -> bool {
    if storage_class == "memory-filesystem" {
        return true;
    }
    let sep = std::path::MAIN_SEPARATOR;
    ephemeral_roots.iter().any(|root| {
        if root.is_empty() {
            return false;
        }
        resolved_path == root || resolved_path.starts_with(&format!("{root}{sep}"))
    })
}

fn extract_str_vec(payload: &Value, key: &str) -> Vec<String> {
    payload
        .get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// Classify whether a storage path is volatile (memory-filesystem or under ephemeral roots).
pub(crate) fn op_is_volatile(payload: &Value) -> CoreUtilsResult<Value> {
    let resolved = opt_str(payload, "resolved_path").unwrap_or("");
    let storage_class = opt_str(payload, "storage_class").unwrap_or("");
    let ephemeral_roots = extract_str_vec(payload, "ephemeral_roots");
    Ok(Value::Bool(is_volatile_path(
        resolved,
        storage_class,
        &ephemeral_roots,
    )))
}

/// Normalize candidate probe observations, filter eligible paths, and rank the fastest recommendation.
pub(crate) fn op_rank_candidates(payload: &Value) -> CoreUtilsResult<Value> {
    let current_root = opt_str(payload, "current_root").unwrap_or("");
    let ephemeral_roots = extract_str_vec(payload, "ephemeral_roots");
    let min_free_bytes = payload
        .get("min_free_bytes")
        .and_then(Value::as_i64)
        .unwrap_or(DEFAULT_RECOMMEND_MIN_FREE_BYTES);
    let now = opt_f64(payload, "now").unwrap_or(0.0);

    let empty = Vec::new();
    let observations = payload
        .get("observations")
        .and_then(Value::as_array)
        .unwrap_or(&empty);

    let mut entries: Vec<Map<String, Value>> = Vec::with_capacity(observations.len());

    for obs in observations {
        let Some(obj) = obs.as_object() else {
            continue;
        };
        let resolved = obj
            .get("resolved_path")
            .and_then(Value::as_str)
            .unwrap_or("");
        let is_current = resolved == current_root;

        if let Some(err_type) = obj.get("error_type").and_then(Value::as_str) {
            let mut entry = Map::new();
            entry.insert("path".into(), json!(resolved));
            entry.insert("writable".into(), json!(false));
            entry.insert("storageClass".into(), json!("unknown"));
            entry.insert("persistence".into(), json!("unknown"));
            entry.insert("freeBytes".into(), Value::Null);
            entry.insert("latencyMs".into(), Value::Null);
            entry.insert("volatile".into(), json!(false));
            entry.insert("isCurrent".into(), json!(is_current));
            entry.insert("limitations".into(), json!([format!("probe:{err_type}")]));
            entries.push(entry);
            continue;
        }

        let storage_class = json_str_or_empty(obj.get("storage_class"));
        let filesystem_type = json_str_or_empty(obj.get("filesystem_type"));
        let persistence = json_str_or_empty(obj.get("persistence"));
        let writable = json_truthy(obj.get("writable"));
        let free_bytes = obj.get("free_bytes").cloned().unwrap_or(Value::Null);
        let latency_ms = obj.get("latency_ms").cloned().unwrap_or(Value::Null);
        let volatile = is_volatile_path(resolved, &storage_class, &ephemeral_roots);
        let limitations: Vec<Value> = obj
            .get("limitations")
            .and_then(Value::as_array)
            .map(|a| a.iter().take(4).cloned().collect())
            .unwrap_or_default();

        let mut entry = Map::new();
        entry.insert("path".into(), json!(resolved));
        entry.insert("writable".into(), json!(writable));
        entry.insert("storageClass".into(), json!(storage_class));
        entry.insert("filesystemType".into(), json!(filesystem_type));
        entry.insert("persistence".into(), json!(persistence));
        entry.insert("freeBytes".into(), free_bytes);
        entry.insert("latencyMs".into(), latency_ms);
        entry.insert("volatile".into(), json!(volatile));
        entry.insert("isCurrent".into(), json!(is_current));
        entry.insert("limitations".into(), Value::Array(limitations));
        entries.push(entry);
    }

    let mut recommended_path: Option<String> = None;
    let mut best_latency: Option<f64> = None;

    for entry in &entries {
        let writable = entry
            .get("writable")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let volatile = entry
            .get("volatile")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let is_current = entry
            .get("isCurrent")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let persistent = entry.get("persistence").and_then(Value::as_str) == Some("persistent");
        let free = entry.get("freeBytes").and_then(Value::as_i64).unwrap_or(0);
        let latency = entry
            .get("latencyMs")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite());

        if !writable || volatile || is_current || !persistent || free < min_free_bytes {
            continue;
        }
        let Some(lat) = latency else {
            continue;
        };
        if best_latency.is_none_or(|best| lat < best) {
            best_latency = Some(lat);
            recommended_path = entry
                .get("path")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
        }
    }

    for entry in &mut entries {
        let is_rec = recommended_path
            .as_deref()
            .is_some_and(|rec| entry.get("path").and_then(Value::as_str) == Some(rec));
        entry.insert("recommended".into(), json!(is_rec));
    }

    let candidates: Vec<Value> = entries.into_iter().map(Value::Object).collect();
    Ok(json!({
        "probedAt": now,
        "inProgress": false,
        "candidates": candidates,
        "recommendedPath": recommended_path.unwrap_or_default(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn test_rank_candidates_selects_lowest_latency_non_volatile_non_current() {
        let res = op_rank_candidates(&json!({
            "current_root": "/fake/root",
            "ephemeral_roots": ["/tmp"],
            "min_free_bytes": 2_147_483_648i64,
            "now": 42.0,
            "observations": [
                {
                    "resolved_path": "/fake/root",
                    "writable": true,
                    "storage_class": "local-block",
                    "filesystem_type": "ext4",
                    "persistence": "persistent",
                    "free_bytes": 10_000_000_000i64,
                    "latency_ms": 0.1,
                    "limitations": []
                },
                {
                    "resolved_path": "/fake/tmp",
                    "writable": true,
                    "storage_class": "memory-filesystem",
                    "filesystem_type": "tmpfs",
                    "persistence": "persistent",
                    "free_bytes": 10_000_000_000i64,
                    "latency_ms": 0.2,
                    "limitations": []
                },
                {
                    "resolved_path": "/fake/fast",
                    "writable": true,
                    "storage_class": "local-block",
                    "filesystem_type": "ext4",
                    "persistence": "persistent",
                    "free_bytes": 10_000_000_000i64,
                    "latency_ms": 0.5,
                    "limitations": []
                },
                {
                    "resolved_path": "/fake/slow",
                    "writable": true,
                    "storage_class": "local-block",
                    "filesystem_type": "ext4",
                    "persistence": "persistent",
                    "free_bytes": 10_000_000_000i64,
                    "latency_ms": 5.0,
                    "limitations": []
                }
            ]
        }))
        .unwrap();
        assert_eq!(res["recommendedPath"], json!("/fake/fast"));
        let candidates = res["candidates"].as_array().unwrap();
        assert_eq!(candidates[1]["volatile"], json!(true));
        assert_eq!(candidates[2]["recommended"], json!(true));
        assert_eq!(candidates[3]["recommended"], json!(false));
    }

    #[test]
    fn test_sqlite_fastpath_state_distinguishes_unknown_from_inactive() {
        let unknown = op_sqlite_fastpath_state(&json!({
            "backend": "sqlite",
            "runtime": {"ready": true, "backend": "sqlite"},
            "env_mode": "auto",
            "env_dir": "/next"
        }))
        .unwrap();
        assert_eq!(unknown["enabled"], json!(true));
        assert!(unknown["active"].is_null());

        let inactive = op_sqlite_fastpath_state(&json!({
            "backend": "sqlite",
            "runtime": {
                "ready": true,
                "backend": "sqlite",
                "fastpath_active": false,
                "authority_path": "/live/tofu.db"
            },
            "env_mode": "auto",
            "env_dir": "/next"
        }))
        .unwrap();
        assert_eq!(inactive["active"], json!(false));
        assert_eq!(inactive["restartRequired"], json!(true));
        assert_eq!(inactive["authorityPath"], json!("/live/tofu.db"));
    }

    #[test]
    fn test_walk_dir_bytes_and_status_has_data() {
        let dir = std::env::temp_dir().join(format!("tofu-dbp-probe-{}", Uuid::new_v4().simple()));
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("active.wal"), b"123456").unwrap();
        fs::write(dir.join("sub/file.bin"), b"abcd").unwrap();

        assert_eq!(status_has_data(&dir), Some(true));
        let walked = op_walk_dir_bytes(&json!({"root": dir.to_string_lossy()})).unwrap();
        assert_eq!(walked, json!(10));
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(status_has_data(&dir), Some(false));
    }
}
