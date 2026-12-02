#![forbid(unsafe_code)]
//! Shared utilities for `tofu_server_platform::runtime`.

use crate::error::{RpcError, RpcResult};
use serde_json::Value;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

pub fn now_unix_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn random_hex(num_bytes: usize) -> RpcResult<String> {
    let mut buf = vec![0u8; num_bytes];
    getrandom::getrandom(&mut buf)
        .map_err(|e| RpcError::os_error(format!("getrandom failed: {e}")))?;
    Ok(hex::encode(buf))
}

pub fn random_unit_f64() -> RpcResult<f64> {
    let mut buf = [0u8; 8];
    getrandom::getrandom(&mut buf)
        .map_err(|e| RpcError::os_error(format!("getrandom failed: {e}")))?;
    let val = u64::from_le_bytes(buf) >> 11;
    Ok((val as f64) / ((1u64 << 53) as f64))
}

/// Lexical `os.path.abspath` equivalent (does not follow symlinks).
pub fn abspath_lexical(path: &str, cwd: Option<&str>) -> String {
    let joined = if path.starts_with('/') {
        path.to_string()
    } else {
        let base = match cwd {
            Some(c) if !c.is_empty() => c.to_string(),
            _ => std::env::current_dir()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|_| "/".to_string()),
        };
        if path.is_empty() || path == "." {
            base
        } else if base.ends_with('/') {
            format!("{base}{path}")
        } else {
            format!("{base}/{path}")
        }
    };

    let double_slash = joined.starts_with("//") && !joined.starts_with("///");
    let mut parts: Vec<&str> = Vec::new();
    for seg in joined.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            parts.pop();
        } else {
            parts.push(seg);
        }
    }
    let prefix = if double_slash { "//" } else { "/" };
    if parts.is_empty() {
        prefix.to_string()
    } else {
        format!("{prefix}{}", parts.join("/"))
    }
}

pub fn map_io_error(err: &std::io::Error, context: &str) -> RpcError {
    let msg = format!("{context}: {err}");
    match err.kind() {
        std::io::ErrorKind::NotFound => RpcError::file_not_found(msg),
        std::io::ErrorKind::PermissionDenied => RpcError::permission_error(msg),
        _ => RpcError::os_error(msg),
    }
}

pub fn write_file_atomic(
    target: &Path,
    bytes: &[u8],
    mode: Option<u32>,
    staging_prefix: &str,
) -> RpcResult<()> {
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    if !parent.as_os_str().is_empty() {
        fs::create_dir_all(parent)
            .map_err(|e| map_io_error(&e, &format!("create_dir_all {}", parent.display())))?;
    }

    let mut staged: Option<PathBuf> = None;
    let mut file = None;
    for _ in 0..16 {
        let suffix = random_hex(8)?;
        let candidate = parent.join(format!("{staging_prefix}{suffix}"));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        if let Some(m) = mode {
            opts.mode(m);
        }
        match opts.open(&candidate) {
            Ok(f) => {
                staged = Some(candidate);
                file = Some(f);
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(map_io_error(
                    &e,
                    &format!("create staging file {}", candidate.display()),
                ))
            }
        }
    }

    let (staged_path, mut fh) = match (staged, file) {
        (Some(p), Some(f)) => (p, f),
        _ => return Err(RpcError::os_error("failed to allocate unique staging file")),
    };

    let write_res = (|| -> RpcResult<()> {
        fh.write_all(bytes)
            .map_err(|e| map_io_error(&e, &format!("write {}", staged_path.display())))?;
        fh.flush()
            .map_err(|e| map_io_error(&e, &format!("flush {}", staged_path.display())))?;
        drop(fh);
        #[cfg(unix)]
        if let Some(m) = mode {
            fs::set_permissions(&staged_path, fs::Permissions::from_mode(m))
                .map_err(|e| map_io_error(&e, &format!("chmod {}", staged_path.display())))?;
        }
        fs::rename(&staged_path, target).map_err(|e| {
            map_io_error(
                &e,
                &format!("rename {} -> {}", staged_path.display(), target.display()),
            )
        })?;
        Ok(())
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&staged_path);
    }
    write_res
}

pub fn req_str<'a>(payload: &'a Value, key: &str) -> RpcResult<&'a str> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error(format!("missing or invalid string field '{key}'")))
}

pub fn opt_str<'a>(payload: &'a Value, key: &str) -> Option<&'a str> {
    payload.get(key).and_then(Value::as_str)
}

pub fn req_u64(payload: &Value, key: &str) -> RpcResult<u64> {
    payload
        .get(key)
        .and_then(Value::as_u64)
        .ok_or_else(|| RpcError::value_error(format!("missing or invalid u64 field '{key}'")))
}

pub fn req_i64(payload: &Value, key: &str) -> RpcResult<i64> {
    payload
        .get(key)
        .and_then(Value::as_i64)
        .ok_or_else(|| RpcError::value_error(format!("missing or invalid i64 field '{key}'")))
}

pub fn req_f64(payload: &Value, key: &str) -> RpcResult<f64> {
    payload
        .get(key)
        .and_then(Value::as_f64)
        .ok_or_else(|| RpcError::value_error(format!("missing or invalid float field '{key}'")))
}

pub fn opt_f64(payload: &Value, key: &str) -> Option<f64> {
    payload.get(key).and_then(Value::as_f64)
}

pub fn opt_bool(payload: &Value, key: &str, default: bool) -> bool {
    payload.get(key).and_then(Value::as_bool).unwrap_or(default)
}

pub fn req_str_vec(payload: &Value, key: &str) -> RpcResult<Vec<String>> {
    let arr = payload
        .get(key)
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::value_error(format!("missing or invalid list field '{key}'")))?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let s = item
            .as_str()
            .ok_or_else(|| RpcError::value_error(format!("non-string element in '{key}'")))?;
        out.push(s.to_string());
    }
    Ok(out)
}

pub fn opt_str_vec(payload: &Value, key: &str) -> Vec<String> {
    payload
        .get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default()
}
