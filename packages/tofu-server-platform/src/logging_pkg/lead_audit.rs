#![forbid(unsafe_code)]
//! Durable lead-audit JSONL writer and age-pruning engine
//! (`lib/logging_pkg/lead_audit.py`).

use crate::error::{RpcError, RpcResult};
use crate::logging_pkg::common::{
    o_directory_flag, o_nofollow_flag, o_nonblock_flag, LOG_DIRECTORY_MODE, LOG_FILE_MODE,
};
use fs2::FileExt;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::OnceLock;

fn file_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^lead-audit-(\d{4}-\d{2}-\d{2})\.jsonl$").expect("lead audit re")
    })
}

fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    let mut builder = DirBuilder::new();
    builder.recursive(true).mode(LOG_DIRECTORY_MODE);
    builder.create(dir)?;
    let info = fs::symlink_metadata(dir)?;
    if info.file_type().is_symlink() || !info.file_type().is_dir() {
        return Err(io::Error::other(format!(
            "log root is not a direct directory: {}",
            dir.display()
        )));
    }
    if (info.mode() & 0o7777) != LOG_DIRECTORY_MODE {
        let fd = OpenOptions::new()
            .read(true)
            .custom_flags(o_directory_flag() | o_nofollow_flag())
            .open(dir)?;
        let opened = fd.metadata()?;
        if (opened.dev(), opened.ino()) != (info.dev(), info.ino()) {
            return Err(io::Error::other(format!(
                "log root changed while securing it: {}",
                dir.display()
            )));
        }
        fd.set_permissions(fs::Permissions::from_mode(LOG_DIRECTORY_MODE))?;
    }
    Ok(())
}

fn append_bytes_private_locked(path: &Path, payload: &[u8]) -> io::Result<()> {
    let mut file = OpenOptions::new()
        .append(true)
        .create(true)
        .mode(LOG_FILE_MODE)
        .custom_flags(o_nofollow_flag() | o_nonblock_flag())
        .open(path)?;
    let info = file.metadata()?;
    if !info.file_type().is_file() {
        return Err(io::Error::other(format!(
            "diagnostic target is not a regular file: {}",
            path.display()
        )));
    }
    if (info.mode() & 0o7777) != LOG_FILE_MODE {
        file.set_permissions(fs::Permissions::from_mode(LOG_FILE_MODE))?;
    }
    let _ = FileExt::lock_exclusive(&file);
    let write_res = file.write_all(payload);
    let _ = FileExt::unlock(&file);
    write_res
}

fn prune_directory(dir: &Path, today: &str, oldest: &str) -> io::Result<Vec<String>> {
    let re = file_re();
    let mut removed = Vec::new();
    for entry in fs::read_dir(dir)? {
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if let Some(cap) = re.captures(name) {
            let file_day = cap.get(1).map(|m| m.as_str()).unwrap_or("");
            if file_day < oldest && file_day != today && path.is_file() {
                match fs::remove_file(&path) {
                    Ok(()) => removed.push(path.to_string_lossy().into_owned()),
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {
                        removed.push(path.to_string_lossy().into_owned())
                    }
                    Err(err) => return Err(err),
                }
            }
        }
    }
    Ok(removed)
}

pub fn dispatch(
    pruned_days: &mut HashMap<String, String>,
    op: &str,
    payload: &Value,
) -> RpcResult<Value> {
    if op != "logging_pkg.lead_audit_record" {
        return Err(RpcError::value_error(format!(
            "unknown lead_audit op: {op}"
        )));
    }
    let directory = payload
        .get("directory")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error("missing directory"))?;
    let kind = payload
        .get("kind")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error("missing kind"))?;
    let ts_ms = payload
        .get("ts_ms")
        .and_then(Value::as_i64)
        .ok_or_else(|| RpcError::value_error("missing ts_ms"))?;
    let day = payload
        .get("day")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error("missing day"))?;
    let oldest_day = payload
        .get("oldest_day")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error("missing oldest_day"))?;
    let fields = payload
        .get("fields")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("fields must be an object"))?;

    let dir_path = Path::new(directory);
    ensure_private_dir(dir_path).map_err(|e| RpcError::os_error(e.to_string()))?;

    let mut obj = Map::with_capacity(fields.len() + 2);
    obj.insert("ts".to_string(), json!(ts_ms));
    obj.insert("kind".to_string(), json!(kind));
    for (k, v) in fields {
        obj.insert(k.clone(), v.clone());
    }
    let mut line = serde_json::to_string(&Value::Object(obj))
        .map_err(|e| RpcError::value_error(e.to_string()))?;
    line.push('\n');

    let file_path = dir_path.join(format!("lead-audit-{day}.jsonl"));
    append_bytes_private_locked(&file_path, line.as_bytes())
        .map_err(|e| RpcError::os_error(e.to_string()))?;

    let mut removed = Vec::new();
    if pruned_days.get(directory).map(String::as_str) != Some(day) {
        pruned_days.insert(directory.to_string(), day.to_string());
        removed = prune_directory(dir_path, day, oldest_day)
            .map_err(|e| RpcError::os_error(e.to_string()))?;
    }

    Ok(json!({ "removed": removed }))
}
