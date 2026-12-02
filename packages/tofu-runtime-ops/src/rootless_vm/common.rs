//! Shared helpers for pure-Rust `rootless_vm/` domain operations.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use serde_json::{Map, Value};
use sha2::{Digest, Sha256, Sha512};

use crate::error::{OpsError, OpsResult};

pub fn py_repr_str(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    let quote = if value.contains('\'') && !value.contains('"') {
        '"'
    } else {
        '\''
    };
    out.push(quote);
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || (c as u32) == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

pub fn shlex_quote(s: &str) -> String {
    if s.is_empty() {
        return "''".to_string();
    }
    let safe = s.bytes().all(|b| {
        b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'_' | b'@' | b'%' | b'+' | b'=' | b':' | b',' | b'.' | b'/' | b'-'
            )
    });
    if safe {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\"'\"'"))
    }
}

pub fn shlex_join<S: AsRef<str>>(parts: &[S]) -> String {
    parts
        .iter()
        .map(|p| shlex_quote(p.as_ref()))
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn sort_json_value(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut sorted: BTreeMap<&String, Value> = BTreeMap::new();
            for (k, v) in map {
                sorted.insert(k, sort_json_value(v));
            }
            let mut out = Map::with_capacity(sorted.len());
            for (k, v) in sorted {
                out.insert(k.clone(), v);
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(sort_json_value).collect()),
        _ => value.clone(),
    }
}

pub fn canonical_json_string(value: &Value) -> OpsResult<String> {
    let sorted = sort_json_value(value);
    serde_json::to_string(&sorted)
        .map_err(|e| OpsError::value_error(format!("failed to serialize canonical JSON: {e}")))
}

pub fn canonical_sha256(value: &Value) -> OpsResult<String> {
    let encoded = canonical_json_string(value)?;
    Ok(sha256_bytes(encoded.as_bytes()))
}

pub fn sha256_bytes(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hex::encode(hasher.finalize())
}

pub fn sha256_file(path: &Path) -> OpsResult<String> {
    let mut file = File::open(path).map_err(|e| map_io_err(e, path))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(|e| map_io_err(e, path))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

pub fn sha512_file(path: &Path) -> OpsResult<String> {
    let mut file = File::open(path).map_err(|e| map_io_err(e, path))?;
    let mut hasher = Sha512::new();
    let mut buf = vec![0u8; 4 * 1024 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(|e| map_io_err(e, path))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

pub fn verify_hex_sha256(expected: &str, label: &str) -> OpsResult<String> {
    let normalized = expected
        .strip_prefix("sha256:")
        .unwrap_or(expected)
        .to_ascii_lowercase();
    if normalized.len() != 64
        || !normalized
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(OpsError::value_error(format!(
            "{label} SHA-256 must contain exactly 64 hexadecimal digits"
        )));
    }
    Ok(normalized)
}

pub fn verify_file_sha256(path: &Path, expected: &str, label: &str) -> OpsResult<String> {
    let normalized = verify_hex_sha256(expected, label)?;
    let actual = sha256_file(path)?;
    if actual != normalized {
        return Err(OpsError::value_error(format!("{label} SHA-256 mismatch")));
    }
    Ok(normalized)
}

pub fn map_io_err(err: std::io::Error, path: &Path) -> OpsError {
    match err.kind() {
        std::io::ErrorKind::NotFound => {
            OpsError::file_not_found(format!("{}: {}", err, path.display()))
        }
        std::io::ErrorKind::PermissionDenied => {
            OpsError::permission_error(format!("{}: {}", err, path.display()))
        }
        std::io::ErrorKind::AlreadyExists => {
            OpsError::file_exists(format!("{}: {}", err, path.display()))
        }
        _ => OpsError::os_error(format!("{}: {}", err, path.display())),
    }
}

pub fn expand_user(raw: &str, home: Option<&str>) -> PathBuf {
    if raw == "~" {
        if let Some(h) = home {
            return PathBuf::from(h);
        }
    } else if let Some(rest) = raw.strip_prefix("~/") {
        if let Some(h) = home {
            return PathBuf::from(h).join(rest);
        }
    }
    PathBuf::from(raw)
}

/// Normalize a POSIX path string like Python's `str(PurePosixPath(s))` / `Path(s)`.
/// Note: preserves `..` components so callers can explicitly reject them.
pub fn normalize_posix_lexical(raw: &str) -> String {
    if raw.is_empty() {
        return ".".to_string();
    }
    let bytes = raw.as_bytes();
    let double_slash_root = bytes.len() >= 2
        && bytes[0] == b'/'
        && bytes[1] == b'/'
        && (bytes.len() == 2 || bytes[2] != b'/');
    let is_abs = bytes[0] == b'/';
    let mut parts: Vec<&str> = Vec::new();
    for seg in raw.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        parts.push(seg);
    }
    if is_abs {
        let prefix = if double_slash_root { "//" } else { "/" };
        if parts.is_empty() {
            prefix.to_string()
        } else {
            format!("{prefix}{}", parts.join("/"))
        }
    } else if parts.is_empty() {
        ".".to_string()
    } else {
        parts.join("/")
    }
}

/// Resolve a path non-strictly (mirrors Python's `Path(p).resolve(strict=False)`).
pub fn resolve_non_strict(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    let mut current = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(path)
    };
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    while !current.exists() {
        if let Some(name) = current.file_name() {
            tail.push(name.to_os_string());
            if !current.pop() {
                break;
            }
        } else {
            break;
        }
    }
    let mut base = fs::canonicalize(&current).unwrap_or(current);
    for seg in tail.into_iter().rev() {
        if seg == "." {
            continue;
        }
        if seg == ".." {
            base.pop();
        } else {
            base.push(seg);
        }
    }
    base
}

pub fn make_absolute(path: &Path, cwd: Option<&str>) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else if let Some(c) = cwd {
        PathBuf::from(c).join(path)
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(path)
    }
}

pub fn has_parent_dir(path: &Path) -> bool {
    path.components().any(|c| matches!(c, Component::ParentDir))
}

pub fn mkdir_p_mode(path: &Path, mode: u32) -> OpsResult<()> {
    let mut missing = Vec::new();
    let mut cur = path.to_path_buf();
    while !cur.exists() {
        missing.push(cur.clone());
        if !cur.pop() {
            break;
        }
    }
    for dir in missing.into_iter().rev() {
        let res = fs::DirBuilder::new().mode(mode).create(&dir);
        if let Err(err) = res {
            if err.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(map_io_err(err, &dir));
            }
        }
    }
    Ok(())
}

pub fn checked_regular_file(raw: &str, home: Option<&str>, label: &str) -> OpsResult<PathBuf> {
    let expanded = expand_user(raw, home);
    let resolved = fs::canonicalize(&expanded).map_err(|e| map_io_err(e, &expanded))?;
    let meta = fs::metadata(&resolved).map_err(|e| map_io_err(e, &resolved))?;
    if !meta.is_file() {
        return Err(OpsError::value_error(format!(
            "{label} must be a regular file: {}",
            resolved.display()
        )));
    }
    Ok(resolved)
}

pub fn check_existing_private_dir(
    raw: &str,
    home: Option<&str>,
    euid: Option<u32>,
    label: &str,
    symlink_msg: Option<&str>,
    perm_msg: Option<&str>,
) -> OpsResult<PathBuf> {
    let expanded = expand_user(raw, home);
    if let Ok(lmeta) = fs::symlink_metadata(&expanded) {
        if lmeta.file_type().is_symlink() {
            let msg = symlink_msg.map(|m| m.to_string()).unwrap_or_else(|| {
                format!(
                    "{label} must not be a symbolic link: {}",
                    expanded.display()
                )
            });
            return Err(OpsError::value_error(msg));
        }
    }
    let resolved = fs::canonicalize(&expanded).map_err(|e| map_io_err(e, &expanded))?;
    let meta = fs::metadata(&resolved).map_err(|e| map_io_err(e, &resolved))?;
    if !meta.is_dir() {
        if let Some(pmsg) = perm_msg {
            return Err(OpsError::permission_error(pmsg));
        }
        return Err(OpsError::value_error(format!(
            "{label} must be a directory: {}",
            resolved.display()
        )));
    }
    let bad_uid = euid.is_some_and(|u| meta.uid() != u);
    let bad_mode = (meta.mode() & 0o077) != 0;
    if bad_uid || bad_mode {
        let msg = perm_msg.map(|m| m.to_string()).unwrap_or_else(|| {
            format!(
                "{label} must not be group/world accessible: {}",
                resolved.display()
            )
        });
        return Err(OpsError::permission_error(msg));
    }
    Ok(resolved)
}

pub fn atomic_write_private_bytes(
    path: &Path,
    bytes: &[u8],
    fsync_file: bool,
    suffix_token: Option<&str>,
) -> OpsResult<()> {
    if let Some(parent) = path.parent() {
        mkdir_p_mode(parent, 0o700)?;
    }
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| OpsError::value_error(format!("invalid file path: {}", path.display())))?;
    let temp_name = match suffix_token {
        Some(tok) => format!(".{file_name}.{tok}.partial"),
        None => format!(".{file_name}.partial"),
    };
    let temporary = path.with_file_name(temp_name);
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&temporary)
        .map_err(|e| map_io_err(e, &temporary))?;
    if let Err(err) = file.write_all(bytes) {
        let _ = fs::remove_file(&temporary);
        return Err(map_io_err(err, &temporary));
    }
    if let Err(err) = file.flush() {
        let _ = fs::remove_file(&temporary);
        return Err(map_io_err(err, &temporary));
    }
    if fsync_file {
        if let Err(err) = file.sync_all() {
            let _ = fs::remove_file(&temporary);
            return Err(map_io_err(err, &temporary));
        }
    }
    drop(file);
    fs::set_permissions(&temporary, fs::Permissions::from_mode(0o600))
        .map_err(|e| map_io_err(e, &temporary))?;
    fs::rename(&temporary, path).map_err(|e| {
        let _ = fs::remove_file(&temporary);
        map_io_err(e, path)
    })?;
    Ok(())
}

pub fn atomic_write_private_json(
    path: &Path,
    value: &Value,
    sort_keys: bool,
    fsync_file: bool,
) -> OpsResult<()> {
    let to_write = if sort_keys {
        sort_json_value(value)
    } else {
        value.clone()
    };
    let mut rendered = serde_json::to_string_pretty(&to_write)
        .map_err(|e| OpsError::value_error(format!("JSON encode failed: {e}")))?;
    rendered.push('\n');
    atomic_write_private_bytes(path, rendered.as_bytes(), fsync_file, None)
}

pub fn req_str<'a>(payload: &'a Value, key: &str) -> OpsResult<&'a str> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error(format!("missing string field '{key}'")))
}

pub fn opt_str<'a>(payload: &'a Value, key: &str) -> Option<&'a str> {
    payload.get(key).and_then(Value::as_str)
}

pub fn opt_bool(payload: &Value, key: &str, default: bool) -> bool {
    payload.get(key).and_then(Value::as_bool).unwrap_or(default)
}

pub fn opt_i64(payload: &Value, key: &str) -> Option<i64> {
    payload
        .get(key)
        .and_then(|v| if v.is_boolean() { None } else { v.as_i64() })
}

pub fn opt_u32(payload: &Value, key: &str) -> Option<u32> {
    opt_i64(payload, key).and_then(|v| u32::try_from(v).ok())
}

pub fn opt_f64(payload: &Value, key: &str) -> Option<f64> {
    payload
        .get(key)
        .and_then(|v| if v.is_boolean() { None } else { v.as_f64() })
}
