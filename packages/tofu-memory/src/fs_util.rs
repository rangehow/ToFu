//! Safe, atomic filesystem helpers shared by storage, profile, resident listing,
//! and verification engines (100% `#![forbid(unsafe_code)]`, MSRV 1.85).

use std::fs::{self, File};
use std::io::Write;
use std::path::{Component, Path, PathBuf};

use serde_json::Value;
use uuid::Uuid;

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

/// Set Unix file/dir permissions when `mode` is provided (no-op on non-Unix).
pub fn set_mode(path: &Path, mode: u32) -> Result<(), String> {
    #[cfg(unix)]
    {
        let perms = fs::Permissions::from_mode(mode);
        fs::set_permissions(path, perms).map_err(|e| e.to_string())?;
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
    }
    Ok(())
}

/// Ensure parent directory exists, optionally restricting its mode.
pub fn ensure_parent_dir(path: &Path, dir_mode: Option<u32>) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            if let Some(m) = dir_mode {
                set_mode(parent, m)?;
            }
        }
    }
    Ok(())
}

/// Atomically write UTF-8 text via a sibling temp file + `fs::rename`.
pub fn atomic_write_text(
    path: &Path,
    content: &str,
    mode: Option<u32>,
    fsync: bool,
) -> Result<(), String> {
    ensure_parent_dir(path, None)?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let tmp_name = format!(
        ".tofu-tmp-{}-{}.tmp",
        std::process::id(),
        Uuid::new_v4().simple()
    );
    let tmp_path = parent.join(tmp_name);

    let write_res = (|| -> Result<(), String> {
        let mut file = File::create(&tmp_path).map_err(|e| e.to_string())?;
        if let Some(m) = mode {
            set_mode(&tmp_path, m)?;
        }
        file.write_all(content.as_bytes())
            .map_err(|e| e.to_string())?;
        if fsync {
            file.sync_all().map_err(|e| e.to_string())?;
        }
        drop(file);
        fs::rename(&tmp_path, path).map_err(|e| e.to_string())
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_res
}

/// Atomically serialize and write JSON (matching Python `json.dumps(..., indent=2, ensure_ascii=False)`).
pub fn atomic_write_json_pretty(
    path: &Path,
    value: &Value,
    mode: Option<u32>,
    fsync: bool,
) -> Result<(), String> {
    let encoded = serde_json::to_string_pretty(value).map_err(|e| e.to_string())?;
    atomic_write_text(path, &encoded, mode, fsync)
}

/// Read JSON from `path`; returns `Ok(None)` if missing or unreadable/corrupt when `strict == false`.
pub fn read_json_file(path: &Path, strict: bool) -> Result<Option<Value>, String> {
    let raw = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            if strict {
                return Err(e.to_string());
            }
            return Ok(None);
        }
    };
    match serde_json::from_str::<Value>(&raw) {
        Ok(v) => Ok(Some(v)),
        Err(e) => {
            if strict {
                Err(e.to_string())
            } else {
                Ok(None)
            }
        }
    }
}

/// Normalize lexical `.` / `..` segments without touching the filesystem.
pub fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(comp.as_os_str());
                }
            }
            Component::Normal(c) => out.push(c),
        }
    }
    out
}

/// Match Python `os.path.normcase(os.path.realpath(os.path.abspath(raw)))` even when
/// the leaf file does not exist yet (resolves deepest existing ancestor via `fs::canonicalize`).
pub fn canonical_realpath(raw: &str) -> String {
    let p = PathBuf::from(raw);
    let abs = if p.is_absolute() {
        p
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(p)
    } else {
        p
    };
    let abs = normalize_lexical(&abs);
    if let Ok(canon) = fs::canonicalize(&abs) {
        return canon.to_string_lossy().into_owned();
    }
    let mut cur: &Path = &abs;
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    while let Some(parent) = cur.parent() {
        if let Some(name) = cur.file_name() {
            tail.push(name.to_os_string());
        }
        if let Ok(canon) = fs::canonicalize(parent) {
            let mut result = canon;
            for seg in tail.into_iter().rev() {
                result.push(seg);
            }
            return result.to_string_lossy().into_owned();
        }
        cur = parent;
    }
    abs.to_string_lossy().into_owned()
}
