//! Non-symlink host-tree integrity snapshots (`rootless_vm/integrity.py`).

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::error::OpsResult;

use super::common::{expand_user, map_io_err, opt_str, req_str, resolve_non_strict, sha256_file};

fn is_excluded(path: &Path, excluded: &[PathBuf]) -> bool {
    if excluded.is_empty() {
        return false;
    }
    let resolved = resolve_non_strict(path);
    excluded
        .iter()
        .any(|item| resolved == *item || resolved.starts_with(item))
}

fn walk_dir(
    root: &Path,
    current: &Path,
    excluded: &[PathBuf],
    entries: &mut Vec<Value>,
) -> OpsResult<()> {
    let mut dirnames: Vec<String> = Vec::new();
    let mut filenames: Vec<String> = Vec::new();
    let read_dir = fs::read_dir(current).map_err(|e| map_io_err(e, current))?;
    for item in read_dir {
        let entry = item.map_err(|e| map_io_err(e, current))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        let meta = fs::symlink_metadata(&path).map_err(|e| map_io_err(e, &path))?;
        if meta.file_type().is_dir() {
            dirnames.push(name);
        } else {
            filenames.push(name);
        }
    }
    dirnames.sort();
    dirnames.retain(|name| !is_excluded(&current.join(name), excluded));

    let mut combined: Vec<String> = Vec::with_capacity(dirnames.len() + filenames.len());
    combined.extend(dirnames.iter().cloned());
    combined.extend(filenames);
    combined.sort();

    for name in &combined {
        let path = current.join(name);
        if is_excluded(&path, excluded) {
            continue;
        }
        let meta = fs::symlink_metadata(&path).map_err(|e| map_io_err(e, &path))?;
        let relative = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .into_owned();
        let mode = meta.mode() & 0o7777;
        let size = meta.size();
        let ft = meta.file_type();
        let (kind, content) = if ft.is_symlink() {
            let link = fs::read_link(&path).map_err(|e| map_io_err(e, &path))?;
            ("symlink", link.to_string_lossy().into_owned())
        } else if ft.is_file() {
            ("file", sha256_file(&path)?)
        } else if ft.is_dir() {
            ("dir", String::new())
        } else {
            ("other", String::new())
        };
        entries.push(json!([relative, kind, mode, size, content]));
    }

    for dirname in &dirnames {
        walk_dir(root, &current.join(dirname), excluded, entries)?;
    }
    Ok(())
}

pub fn op_snapshot_tree(payload: &Value) -> OpsResult<Value> {
    let root_raw = req_str(payload, "root")?;
    let home = opt_str(payload, "home");
    let root_expanded = expand_user(root_raw, home);
    let root = fs::canonicalize(&root_expanded).map_err(|e| map_io_err(e, &root_expanded))?;
    let excluded: Vec<PathBuf> = payload
        .get("exclude")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(|s| resolve_non_strict(&expand_user(s, home)))
                .collect()
        })
        .unwrap_or_default();
    let mut entries = Vec::new();
    walk_dir(&root, &root, &excluded, &mut entries)?;
    Ok(json!({
        "root": root.to_string_lossy(),
        "entries": entries,
    }))
}
