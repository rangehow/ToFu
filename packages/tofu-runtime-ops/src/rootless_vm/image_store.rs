//! Digest-pinned per-task payload lookup (`rootless_vm/image_store.py`).

use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

use serde_json::{json, Map, Value};

use crate::error::{OpsError, OpsResult};

use super::common::{
    check_existing_private_dir, has_parent_dir, map_io_err, opt_str, py_repr_str, req_str,
    verify_file_sha256,
};

const SCHEMA: i64 = 1;
const MAX_CACHE_ENTRIES: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CacheKey {
    path: String,
    expected: String,
    dev: u64,
    ino: u64,
    size: u64,
    mtime: i64,
    mtime_nsec: i64,
}

fn sha_cache() -> &'static Mutex<HashSet<CacheKey>> {
    static CACHE: OnceLock<Mutex<HashSet<CacheKey>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashSet::new()))
}

fn verify_sha256_cached(path: &Path, expected: &str, meta: &fs::Metadata) -> OpsResult<()> {
    let key = CacheKey {
        path: path.to_string_lossy().into_owned(),
        expected: expected.to_string(),
        dev: meta.dev(),
        ino: meta.ino(),
        size: meta.size(),
        mtime: meta.mtime(),
        mtime_nsec: meta.mtime_nsec(),
    };
    if let Ok(guard) = sha_cache().lock() {
        if guard.contains(&key) {
            return Ok(());
        }
    }
    verify_file_sha256(path, expected, "image_store ISO")?;
    if let Ok(mut guard) = sha_cache().lock() {
        if guard.len() >= MAX_CACHE_ENTRIES {
            guard.clear();
        }
        guard.insert(key);
    }
    Ok(())
}

pub fn op_resolve_image_store_entry(payload: &Value) -> OpsResult<Value> {
    let store_value = req_str(payload, "store_value")?;
    let image_reference = req_str(payload, "image_reference")?;
    let home = opt_str(payload, "home");

    let store = check_existing_private_dir(store_value, home, None, "image_store", None, None)?;
    let index_path = store.join("index.json");
    let index_lmeta = fs::symlink_metadata(&index_path).ok();
    let is_regular = index_lmeta
        .as_ref()
        .is_some_and(|m| !m.file_type().is_symlink() && m.is_file());
    if !is_regular {
        return Err(OpsError::value_error(format!(
            "image_store index must be a regular file: {}",
            index_path.display()
        )));
    }
    let raw = fs::read_to_string(&index_path)
        .map_err(|_| OpsError::value_error("image_store index is not valid JSON"))?;
    let index: Value = serde_json::from_str(&raw)
        .map_err(|_| OpsError::value_error("image_store index is not valid JSON"))?;
    let Some(index_obj) = index.as_object() else {
        return Err(OpsError::value_error(
            "image_store index has an unsupported schema",
        ));
    };
    let schema_ok =
        index_obj
            .get("schema")
            .and_then(|v| if v.is_boolean() { None } else { v.as_i64() })
            == Some(SCHEMA);
    if !schema_ok {
        return Err(OpsError::value_error(
            "image_store index has an unsupported schema",
        ));
    }
    let Some(images) = index_obj.get("images").and_then(Value::as_object) else {
        return Err(OpsError::value_error("image_store index has no image map"));
    };
    let Some(entry) = images.get(image_reference).and_then(Value::as_object) else {
        return Err(OpsError::value_error(format!(
            "image_store has no payload for {}",
            py_repr_str(image_reference)
        )));
    };
    let relative = entry.get("iso").and_then(Value::as_str).unwrap_or("");
    let rel_path = Path::new(relative);
    if relative.is_empty() || rel_path.is_absolute() {
        return Err(OpsError::value_error(
            "image_store ISO path must be a non-empty relative path",
        ));
    }
    if has_parent_dir(rel_path) {
        return Err(OpsError::value_error(
            "image_store ISO path must not contain '..'",
        ));
    }
    let Some(expected_sha256) = entry.get("sha256").and_then(Value::as_str) else {
        return Err(OpsError::value_error(
            "image_store ISO is missing its SHA-256",
        ));
    };
    let Some(loaded_reference) = entry.get("loaded_image_reference").and_then(Value::as_str) else {
        return Err(OpsError::value_error(
            "image_store payload is missing its loaded image reference",
        ));
    };
    if !loaded_reference.starts_with("sha256:") {
        return Err(OpsError::value_error(
            "image_store payload is missing its loaded image reference",
        ));
    }
    let candidate = store.join(rel_path);
    if let Ok(cm) = fs::symlink_metadata(&candidate) {
        if cm.file_type().is_symlink() {
            return Err(OpsError::value_error(
                "image_store ISO must not be a symbolic link",
            ));
        }
    }
    let iso = fs::canonicalize(&candidate).map_err(|e| map_io_err(e, &candidate))?;
    let iso_meta = fs::metadata(&iso).map_err(|e| map_io_err(e, &iso))?;
    if !iso.starts_with(&store) || iso == store || !iso_meta.is_file() {
        return Err(OpsError::value_error(
            "image_store ISO escapes its private root",
        ));
    }
    verify_sha256_cached(&iso, expected_sha256, &iso_meta)?;

    let mut metadata = Map::new();
    for key in ["task", "agent_timeout_sec", "verifier_timeout_sec"] {
        if let Some(value) = entry.get(key) {
            if value.is_null() {
                continue;
            }
            if key.ends_with("_timeout_sec") {
                let num = if value.is_boolean() {
                    None
                } else {
                    value.as_f64()
                };
                match num {
                    Some(n) if (1.0..=86400.0).contains(&n) => {}
                    _ => {
                        return Err(OpsError::value_error(format!(
                            "image_store {key} must be between 1 and 86400"
                        )));
                    }
                }
            }
            metadata.insert(key.to_string(), value.clone());
        }
    }

    Ok(json!({
        "iso": iso.to_string_lossy(),
        "sha256": expected_sha256,
        "loaded_image_reference": loaded_reference,
        "metadata": Value::Object(metadata),
    }))
}
