#![forbid(unsafe_code)]
//! Pure-Rust engine for `lib/runtime/protected_steps.py`.

use crate::error::{RpcError, RpcResult};
use crate::runtime::util::{
    now_unix_secs, opt_str, random_hex, req_i64, req_str, write_file_atomic,
};
use serde_json::{json, Map, Value};
use std::fs;
use std::path::Path;

const VALID_KINDS: &[&str] = &["git_land", "export"];

fn local_hostname() -> String {
    fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

/// Parse Linux `/proc/<pid>/stat` fields after comm (`)`); index 0 is field 3 (state).
fn proc_stat_fields(pid: i64) -> Option<Vec<String>> {
    if pid <= 0 {
        return None;
    }
    let raw = fs::read(format!("/proc/{pid}/stat")).ok()?;
    let rparen = raw.iter().rposition(|&b| b == b')')?;
    let tail = raw.get(rparen + 2..)?;
    let text = String::from_utf8_lossy(tail);
    let fields: Vec<String> = text.split_whitespace().map(ToString::to_string).collect();
    if fields.len() > 19 {
        Some(fields)
    } else {
        None
    }
}

fn proc_start_time(pid: i64) -> Option<String> {
    proc_stat_fields(pid).and_then(|f| f.get(19).cloned())
}

/// Zombie-aware liveness probe matching `runtime_guards.pid_is_alive`.
fn pid_is_alive(pid: i64) -> bool {
    if pid <= 0 {
        return false;
    }
    if Path::new("/proc/self/stat").exists() {
        let stat_path = format!("/proc/{pid}/stat");
        match fs::read(&stat_path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return false,
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => return true,
            Err(_) => return false,
            Ok(raw) => {
                let Some(rparen) = raw.iter().rposition(|&b| b == b')') else {
                    return true;
                };
                let Some(tail) = raw.get(rparen + 2..) else {
                    return true;
                };
                let text = String::from_utf8_lossy(tail);
                let fields: Vec<&str> = text.split_whitespace().collect();
                if fields.len() <= 19 {
                    return true;
                }
                if fields[0] != "Z" && fields[0] != "X" {
                    return true;
                }
                let threads_le_one = fields[17].parse::<i64>().map(|n| n <= 1).unwrap_or(false);
                return !threads_le_one;
            }
        }
    }
    // Non-Linux fallback without unsafe: treat as alive if /proc is absent.
    true
}

fn marker_is_alive(marker: &Map<String, Value>, local_host: &str) -> bool {
    if marker.get("host").and_then(Value::as_str) != Some(local_host) {
        return true;
    }
    let Some(pid) = marker.get("pid").and_then(Value::as_i64) else {
        return false;
    };
    if !pid_is_alive(pid) {
        return false;
    }
    let Some(expected) = marker.get("startTime") else {
        return true;
    };
    if expected.is_null() {
        return true;
    }
    match (expected.as_str(), proc_start_time(pid)) {
        (_, None) => true,
        (Some(exp), Some(actual)) => exp == actual,
        (None, Some(_)) => false,
    }
}

fn scan_active_steps(root: &str, local_host: &str) -> RpcResult<Vec<Value>> {
    let entries = match fs::read_dir(root) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(RpcError::os_error(format!("listdir {root}: {e}"))),
    };

    let mut names: Vec<String> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.ends_with(".json"))
        .collect();
    names.sort();

    let mut steps: Vec<(f64, Value)> = Vec::new();
    for name in names {
        let path = Path::new(root).join(&name);
        let path_str = path.to_string_lossy().into_owned();
        let parsed: Option<Value> = match fs::read_to_string(&path) {
            Ok(raw) => serde_json::from_str(&raw).ok(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => None,
        };

        let mut obj = match parsed {
            Some(Value::Object(map)) if map.get("startedAt").and_then(Value::as_f64).is_some() => {
                if !marker_is_alive(&map, local_host) {
                    continue;
                }
                map
            }
            _ => {
                let id = name.strip_suffix(".json").unwrap_or(&name);
                let mut fallback = Map::new();
                fallback.insert("id".into(), Value::String(id.to_string()));
                fallback.insert("kind".into(), Value::String("unknown".to_string()));
                fallback.insert("host".into(), Value::String(String::new()));
                fallback.insert("pid".into(), Value::Null);
                fallback.insert("startedAt".into(), json!(0.0));
                fallback.insert("unreadable".into(), Value::Bool(true));
                fallback
            }
        };

        let started_at = obj.get("startedAt").and_then(Value::as_f64).unwrap_or(0.0);
        obj.insert("path".into(), Value::String(path_str));
        steps.push((started_at, Value::Object(obj)));
    }

    steps.sort_by(|a, b| a.0.total_cmp(&b.0));
    Ok(steps.into_iter().map(|(_, v)| v).collect())
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "runtime.protected_steps.active_steps" => {
            let root = req_str(payload, "root")?;
            let host = opt_str(payload, "host")
                .map(ToString::to_string)
                .unwrap_or_else(local_hostname);
            let steps = scan_active_steps(root, &host)?;
            Ok(Value::Array(steps))
        }
        "runtime.protected_steps.create_marker" => {
            let root = req_str(payload, "root")?;
            let kind = req_str(payload, "kind")?;
            if !VALID_KINDS.contains(&kind) {
                return Err(RpcError::value_error(format!(
                    "unknown protected step: '{kind}'"
                )));
            }
            let detail: String = opt_str(payload, "detail")
                .unwrap_or("")
                .chars()
                .take(300)
                .collect();
            let host = opt_str(payload, "host")
                .map(ToString::to_string)
                .unwrap_or_else(local_hostname);
            let pid = req_i64(payload, "pid")?;
            let rand8 = random_hex(4)?;
            let identity = format!("{kind}-{host}-{pid}-{rand8}");
            let path = Path::new(root).join(format!("{identity}.json"));
            let marker = json!({
                "version": 1,
                "id": identity,
                "kind": kind,
                "host": host,
                "pid": pid,
                "startTime": proc_start_time(pid),
                "startedAt": now_unix_secs(),
                "detail": detail,
            });
            let bytes = serde_json::to_vec(&marker)
                .map_err(|e| RpcError::value_error(format!("serialize marker: {e}")))?;
            write_file_atomic(&path, &bytes, None, ".marker-")?;
            Ok(json!({
                "marker": marker,
                "path": path.to_string_lossy(),
            }))
        }
        "runtime.protected_steps.remove_marker" => {
            let path = req_str(payload, "path")?;
            match fs::remove_file(path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(RpcError::os_error(format!("unlink {path}: {e}"))),
            }
            Ok(Value::Null)
        }
        "runtime.protected_steps.write_pending_restart" => {
            let info_path = req_str(payload, "info_path")?;
            let host = opt_str(payload, "host")
                .map(ToString::to_string)
                .unwrap_or_else(local_hostname);
            let pid = req_i64(payload, "pid")?;
            let detail: String = opt_str(payload, "detail")
                .unwrap_or("")
                .chars()
                .take(300)
                .collect();
            let info = json!({
                "host": host,
                "pid": pid,
                "startedAt": now_unix_secs(),
                "detail": detail,
            });
            let bytes = serde_json::to_vec(&info)
                .map_err(|e| RpcError::value_error(format!("serialize pending restart: {e}")))?;
            write_file_atomic(Path::new(info_path), &bytes, None, ".pending-")?;
            Ok(info)
        }
        "runtime.protected_steps.read_pending_restart" => {
            let info_path = req_str(payload, "info_path")?;
            let parsed = fs::read_to_string(info_path)
                .ok()
                .and_then(|raw| serde_json::from_str::<Value>(&raw).ok());
            Ok(parsed.unwrap_or_else(|| json!({ "detail": "a restart (details unreadable)" })))
        }
        "runtime.protected_steps.format_wait_messages" => {
            let mode = req_str(payload, "mode")?;
            let message = match mode {
                "other_restart" => "Waiting for another pending restart to finish.".to_string(),
                "restart_precedence" => {
                    let root = req_str(payload, "root")?;
                    let host = opt_str(payload, "host")
                        .map(ToString::to_string)
                        .unwrap_or_else(local_hostname);
                    let steps = scan_active_steps(root, &host)?;
                    let summary: Vec<String> = steps
                        .iter()
                        .map(|s| {
                            let kind = s.get("kind").and_then(Value::as_str).unwrap_or("");
                            let detail = s
                                .get("detail")
                                .and_then(Value::as_str)
                                .filter(|d| !d.is_empty())
                                .or_else(|| s.get("id").and_then(Value::as_str))
                                .unwrap_or("");
                            format!("{kind} {detail}")
                        })
                        .collect();
                    format!(
                        "Waiting for running protected steps to finish: {}; new ones wait for this restart.",
                        summary.join(", ")
                    )
                }
                "protected_step" => {
                    let kind = req_str(payload, "kind")?;
                    let pending = payload.get("pending").and_then(Value::as_object);
                    let detail = pending
                        .and_then(|p| p.get("detail"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("details unreadable");
                    let pid_str = match pending.and_then(|p| p.get("pid")) {
                        Some(Value::Number(n)) => n.to_string(),
                        Some(Value::String(s)) => s.clone(),
                        _ => "None".to_string(),
                    };
                    format!(
                        "A restart is pending ({detail}, pid {pid_str}); this {kind} waits for it, then continues."
                    )
                }
                _ => {
                    return Err(RpcError::value_error(format!(
                        "unknown format_wait_messages mode: {mode}"
                    )))
                }
            };
            Ok(json!({ "message": message }))
        }
        _ => Err(RpcError::value_error(format!(
            "unknown runtime.protected_steps op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_scan_and_remove_marker_with_liveness_and_corrupt_fail_closed() {
        let dir = std::env::temp_dir().join(format!("tofu-psteps-test-{}", random_hex(6).unwrap()));
        let root = dir.to_string_lossy().into_owned();
        let pid = std::process::id() as i64;
        let host = local_hostname();

        let created = dispatch(
            "runtime.protected_steps.create_marker",
            &json!({"root": root, "kind": "git_land", "detail": "branch-a", "host": host, "pid": pid}),
        )
        .unwrap();
        let path = created["path"].as_str().unwrap().to_string();

        // Corrupt marker must fail closed as live unreadable.
        fs::write(dir.join("corrupt.json"), b"{bad json").unwrap();
        // Foreign host marker must fail closed as live.
        fs::write(
            dir.join("foreign.json"),
            r#"{"id":"f1","kind":"export","host":"other-host","pid":999999,"startedAt":1.0}"#,
        )
        .unwrap();
        // Dead local PID must be filtered out.
        fs::write(
            dir.join("dead.json"),
            format!(
                r#"{{"id":"d1","kind":"git_land","host":"{host}","pid":99999999,"startedAt":2.0}}"#
            ),
        )
        .unwrap();

        let active = dispatch(
            "runtime.protected_steps.active_steps",
            &json!({"root": root, "host": host}),
        )
        .unwrap();
        let arr = active.as_array().unwrap();
        assert_eq!(arr.len(), 3);
        assert_eq!(arr[0]["unreadable"], true);
        assert_eq!(arr[1]["id"], "f1");
        assert_eq!(arr[2]["kind"], "git_land");

        dispatch(
            "runtime.protected_steps.remove_marker",
            &json!({"path": path}),
        )
        .unwrap();
        assert!(!Path::new(&path).exists());

        let _ = fs::remove_dir_all(&dir);
    }
}
