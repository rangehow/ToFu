//! Native search-projection path validation, capacity guard, owner markers, and durable settings IO.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};

use serde_json::{json, Value};
use uuid::Uuid;

use crate::codecs::sha256_hex;
use crate::rpc::{RpcError, RpcResult};

const MAX_DIRECTORY_LENGTH: usize = 4096;
const OWNER_MARKER_SUFFIX: &str = ".authority";

/// Lexical + symlink resolution matching Python's `Path(p).resolve(strict=False)`,
/// including resolving dangling symlinks whose target does not yet exist.
fn resolve_path(raw: &str) -> PathBuf {
    let mut path = PathBuf::from(raw);
    for _ in 0..40 {
        if let Ok(canon) = fs::canonicalize(&path) {
            return canon;
        }
        let mut built = PathBuf::new();
        let mut comps = path.components().peekable();
        let mut expanded = false;
        while let Some(comp) = comps.next() {
            match comp {
                Component::CurDir => {}
                Component::ParentDir => {
                    built.pop();
                }
                Component::RootDir | Component::Prefix(_) => {
                    built.push(comp.as_os_str());
                }
                Component::Normal(part) => {
                    built.push(part);
                    if let Ok(meta) = fs::symlink_metadata(&built) {
                        if meta.file_type().is_symlink() {
                            if let Ok(target) = fs::read_link(&built) {
                                let mut next = if target.is_absolute() {
                                    target
                                } else {
                                    built.pop();
                                    built.join(target)
                                };
                                for rem in comps {
                                    next.push(rem.as_os_str());
                                }
                                path = next;
                                expanded = true;
                                break;
                            }
                        }
                    }
                }
            }
        }
        if !expanded {
            return normalize_lexical(&built);
        }
    }
    normalize_lexical(&path)
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

pub fn namespace_identity_str(authority: &str) -> String {
    sha256_hex(authority.as_bytes())
}

fn absolute_directory(value: &Value, field: &str) -> RpcResult<PathBuf> {
    let Some(s) = value.as_str() else {
        return Err(RpcError::value(format!("{field} must be a string")));
    };
    if s.len() > MAX_DIRECTORY_LENGTH || s.contains('\0') {
        return Err(RpcError::value(format!(
            "{field} is too long or contains NUL"
        )));
    }
    if s.is_empty() || !Path::new(s).is_absolute() {
        return Err(RpcError::value(format!("{field} must be an absolute path")));
    }
    Ok(resolve_path(s))
}

fn reject_overlap(directory: &Path, authority: &Path) -> RpcResult<()> {
    if directory.starts_with(authority) || authority.starts_with(directory) {
        return Err(RpcError::value(
            "searchProjection.directory must not overlap authority data",
        ));
    }
    Ok(())
}

pub fn op_namespace_identity(payload: &Value) -> RpcResult<Value> {
    let auth = payload
        .get("authority")
        .and_then(Value::as_str)
        .unwrap_or("");
    Ok(Value::String(namespace_identity_str(auth)))
}

pub fn op_validate_dir(payload: &Value) -> RpcResult<Value> {
    let field = payload
        .get("field")
        .and_then(Value::as_str)
        .unwrap_or("searchProjection.directory");
    let target = absolute_directory(payload.get("directory").unwrap_or(&Value::Null), field)?;
    let auth_raw = payload
        .get("authority")
        .and_then(Value::as_str)
        .unwrap_or("");
    let auth = resolve_path(auth_raw);
    reject_overlap(&target, &auth)?;
    Ok(Value::String(target.to_string_lossy().into_owned()))
}

pub fn op_check_capacity(payload: &Value) -> RpcResult<Value> {
    let policy = payload.get("policy").unwrap_or(&Value::Null);
    let max_frac = policy["maximumReserveFractionDivisor"]
        .as_u64()
        .unwrap_or(1)
        .max(1);

    let checks = [
        (
            "inodes",
            payload.get("f_files").and_then(Value::as_u64).unwrap_or(0),
            payload.get("f_favail").and_then(Value::as_u64),
            "minimumInodesReserve",
            "maximumInodesReserve",
            "inodesReserveDivisor",
        ),
        (
            "space",
            payload
                .get("total_bytes")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            payload.get("avail_bytes").and_then(Value::as_u64),
            "minimumBytesReserve",
            "maximumBytesReserve",
            "bytesReserveDivisor",
        ),
    ];
    for (label, total, avail_opt, min_k, max_k, div_k) in checks {
        let Some(avail) = avail_opt else {
            continue;
        };
        if total == 0 {
            continue;
        }
        let min_r = policy[min_k].as_u64().unwrap_or(0);
        let max_r = policy[max_k].as_u64().unwrap_or(u64::MAX);
        let div = policy[div_k].as_u64().unwrap_or(1).max(1);
        let reserve = (total / div).min(max_r).max(min_r).min(total / max_frac);
        if avail == 0 || avail < reserve {
            return Err(RpcError::value(format!(
                "searchProjection.directory filesystem has too little free {label} ({avail} free, need at least {reserve}); choose a base on a volume with more free {label}"
            )));
        }
    }
    Ok(json!({"ok": true}))
}

fn marker_path(namespaced: &Path) -> Option<PathBuf> {
    let name = namespaced.file_name()?.to_str()?;
    Some(namespaced.with_file_name(format!("{name}{OWNER_MARKER_SUFFIX}")))
}

pub fn op_read_owner(payload: &Value) -> RpcResult<Value> {
    let ns_str = payload
        .get("namespaced")
        .and_then(Value::as_str)
        .unwrap_or("");
    let ns = Path::new(ns_str);
    let Some(marker) = marker_path(ns) else {
        return Ok(Value::Null);
    };
    let Ok(text) = fs::read_to_string(&marker) else {
        return Ok(Value::Null);
    };
    let owner = Path::new(&text);
    let ns_name = ns.file_name().and_then(|s| s.to_str()).unwrap_or("");
    if !owner.is_absolute() || namespace_identity_str(&text) != ns_name {
        return Ok(Value::Null);
    }
    Ok(Value::String(text))
}

pub fn op_record_owner(payload: &Value) -> RpcResult<Value> {
    let ns_str = payload
        .get("namespaced")
        .and_then(Value::as_str)
        .unwrap_or("");
    let auth_str = payload
        .get("authority")
        .and_then(Value::as_str)
        .unwrap_or("");
    let ns = Path::new(ns_str);
    if op_read_owner(payload)?.as_str() == Some(auth_str) {
        return Ok(json!({"ok": true}));
    }
    let Some(marker) = marker_path(ns) else {
        return Err(RpcError::new("OSError", "invalid namespace path"));
    };
    let mname = marker
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("owner");
    let temp = marker.with_file_name(format!(".{mname}.{}.tmp", std::process::id()));
    fs::write(&temp, auth_str.as_bytes()).map_err(|e| RpcError::new("OSError", e.to_string()))?;
    fs::rename(&temp, &marker).map_err(|e| {
        let _ = fs::remove_file(&temp);
        RpcError::new("OSError", e.to_string())
    })?;
    Ok(json!({"ok": true}))
}

pub fn op_prepare_dir(payload: &Value) -> RpcResult<Value> {
    let target_str = op_validate_dir(payload)?;
    let target = PathBuf::from(target_str.as_str().unwrap_or(""));
    let probe_dir = if target.exists() {
        if !target.is_dir() {
            return Err(RpcError::value(
                "searchProjection.directory must be a writable directory",
            ));
        }
        let mut iter = fs::read_dir(&target).map_err(|_| {
            RpcError::value("searchProjection.directory must be a writable directory")
        })?;
        if iter.next().is_none() {
            return Err(RpcError::value(
                "searchProjection.directory is an existing empty index directory; choose a new base directory",
            ));
        }
        target.clone()
    } else {
        let parent = target.parent().ok_or_else(|| {
            RpcError::value("searchProjection.directory must be a writable directory")
        })?;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)
            .map_err(|_| {
                RpcError::value("searchProjection.directory must be a writable directory")
            })?;
        parent.to_path_buf()
    };

    let probe_file = probe_dir.join(format!(
        ".tofu-projection-probe-{}",
        Uuid::new_v4().simple()
    ));
    let probe_res = (|| -> std::io::Result<()> {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&probe_file)?;
        f.write_all(b"tofu-search-projection-probe")?;
        f.flush()?;
        Ok(())
    })();
    let _ = fs::remove_file(&probe_file);
    if probe_res.is_err() {
        return Err(RpcError::value(
            "searchProjection.directory must be a writable directory",
        ));
    }

    Ok(json!({
        "target": target.to_string_lossy(),
        "probe_directory": probe_dir.to_string_lossy(),
    }))
}

fn fsync_dir(dir: &Path) -> std::io::Result<()> {
    let f = File::open(dir)?;
    f.sync_all()
}

fn prepare_settings_dir(dir: &Path) -> std::io::Result<()> {
    if !dir.is_dir() {
        if let Some(parent) = dir.parent() {
            prepare_settings_dir(parent)?;
        }
        let mut builder = fs::DirBuilder::new();
        builder.mode(0o700);
        match builder.create(dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && dir.is_dir() => {}
            Err(e) => return Err(e),
        }
    }
    if let Some(parent) = dir.parent() {
        fsync_dir(parent)?;
    }
    Ok(())
}

pub fn op_write_settings_file(payload: &Value) -> RpcResult<Value> {
    let path_str = payload
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value("path is required"))?;
    let text = payload
        .get("text")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value("text is required"))?;
    let path = Path::new(path_str);
    let parent = path
        .parent()
        .ok_or_else(|| RpcError::new("OSError", "missing parent directory"))?;
    prepare_settings_dir(parent).map_err(|e| RpcError::new("OSError", e.to_string()))?;

    let temp = parent.join(format!(".server-config-{}.tmp", Uuid::new_v4().simple()));
    let write_res = (|| -> std::io::Result<()> {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)?;
        f.write_all(text.as_bytes())?;
        f.flush()?;
        f.sync_all()?;
        drop(f);
        fs::rename(&temp, path)?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = fs::remove_file(&temp);
        return Err(RpcError::new("OSError", e.to_string()));
    }
    fsync_dir(parent).map_err(|e| RpcError::new("OSError", e.to_string()))?;
    Ok(json!({"ok": true}))
}
