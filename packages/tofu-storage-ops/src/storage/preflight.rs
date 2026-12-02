//! Project-filesystem durability preflight and ProjectLease metadata/locator validation.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use fs2::FileExt;
use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::rpc::{RpcError, RpcResult};

pub fn op_validate_owner(payload: &Value) -> RpcResult<Value> {
    let kind_raw = payload
        .get("owner_kind")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_lowercase();
    if kind_raw.is_empty()
        || kind_raw.len() > 64
        || !kind_raw
            .bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.'))
    {
        return Err(RpcError::value("invalid storage lease owner_kind"));
    }
    let label_raw = payload
        .get("owner_label")
        .and_then(Value::as_str)
        .unwrap_or("");
    let normalized_label: String = label_raw
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(120)
        .collect();
    if normalized_label.is_empty() {
        return Err(RpcError::value("invalid storage lease owner_label"));
    }
    Ok(json!({
        "owner_kind": kind_raw,
        "owner_label": normalized_label,
    }))
}

pub fn op_validate_locator(payload: &Value) -> RpcResult<Value> {
    let Some(loc) = payload.get("locator").and_then(Value::as_object) else {
        return Err(RpcError::value("invalid storage locator format"));
    };
    let allowed: HashSet<&str> = [
        "format",
        "backend",
        "authority_path",
        "configured_path",
        "shadow_dir",
        "fastpath_active",
    ]
    .into_iter()
    .collect();
    let mut unknown: Vec<&str> = loc
        .keys()
        .map(String::as_str)
        .filter(|k| !allowed.contains(k))
        .collect();
    if !unknown.is_empty() {
        unknown.sort();
        return Err(RpcError::value(format!(
            "storage locator contains unsupported fields: {}",
            unknown.join(", ")
        )));
    }
    if loc.get("format").and_then(Value::as_str) != Some("tofu.storage-locator/v1") {
        return Err(RpcError::value("invalid storage locator format"));
    }
    let backend = loc
        .get("backend")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_lowercase();
    if backend.is_empty()
        || backend.len() > 32
        || !backend
            .bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_'))
    {
        return Err(RpcError::value("invalid storage locator backend"));
    }
    let mut out = Map::new();
    out.insert("format".into(), json!("tofu.storage-locator/v1"));
    out.insert("backend".into(), Value::String(backend));
    for key in ["authority_path", "configured_path", "shadow_dir"] {
        if let Some(v) = loc.get(key) {
            let raw = match v {
                Value::String(s) => s.trim().to_owned(),
                Value::Null => String::new(),
                other => other.to_string().trim().to_owned(),
            };
            if raw.is_empty()
                || raw.len() > 4096
                || raw.contains('\0')
                || !Path::new(&raw).is_absolute()
            {
                return Err(RpcError::value(format!("invalid storage locator {key}")));
            }
            out.insert(key.into(), Value::String(raw));
        }
    }
    if let Some(fp) = loc.get("fastpath_active") {
        if !fp.is_boolean() {
            return Err(RpcError::value("invalid storage locator fastpath_active"));
        }
        out.insert("fastpath_active".into(), fp.clone());
    }
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    out.insert("published_unix_ms".into(), json!(now_ms));
    Ok(Value::Object(out))
}

pub fn op_run_fs_probe(payload: &Value) -> RpcResult<Value> {
    let dir_str = payload
        .get("data_dir")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value("data_dir is required"))?;
    let data_dir = Path::new(dir_str);
    let stem = format!(".storage-preflight-{}", Uuid::new_v4().simple());
    let source = data_dir.join(format!("{stem}.new"));
    let target = data_dir.join(format!("{stem}.ready"));
    let lock_path = data_dir.join(format!("{stem}.lock"));

    let started = Instant::now();
    let mut bytes = vec![0u8; 4096];
    for (i, b) in bytes.iter_mut().enumerate() {
        *b = stem.as_bytes()[i % stem.len()] ^ ((i & 0xff) as u8);
    }

    let probe_res: std::io::Result<bool> = (|| {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&source)?;
        f.write_all(&bytes)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&source, &target)?;
        if fs::read(&target)? != bytes {
            return Err(std::io::Error::other("atomic replacement content mismatch"));
        }
        let dir_f = File::open(data_dir)?;
        dir_f.sync_all()?;

        let mut owner = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&lock_path)?;
        owner.write_all(&[0u8])?;
        owner.flush()?;
        owner.seek(SeekFrom::Start(0))?;
        let contender = OpenOptions::new().read(true).write(true).open(&lock_path)?;
        owner.try_lock_exclusive()?;
        let locked = match contender.try_lock_exclusive() {
            Ok(()) => {
                let _ = fs2::FileExt::unlock(&contender);
                false
            }
            Err(_) => true,
        };
        let _ = fs2::FileExt::unlock(&owner);
        if !locked {
            return Err(std::io::Error::other(
                "filesystem lock exclusion is not enforced",
            ));
        }
        Ok(locked)
    })();

    for p in [&source, &target, &lock_path] {
        let _ = fs::remove_file(p);
    }

    let locked = probe_res.map_err(|_| {
        RpcError::storage(
            "database_unavailable",
            "Project filesystem failed storage durability preflight",
        )
    })?;
    let fsync_ms = started.elapsed().as_secs_f64() * 1000.0;
    Ok(json!({
        "fsync_ms": fsync_ms,
        "atomic_replace": true,
        "file_lock": locked,
    }))
}
