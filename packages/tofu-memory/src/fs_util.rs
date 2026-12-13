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
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {
                    // Cannot traverse above root/prefix; clamp at root.
                }
                None | Some(Component::ParentDir) => {
                    out.push(comp.as_os_str());
                }
                Some(Component::CurDir) => {
                    out.pop();
                    out.push(comp.as_os_str());
                }
            },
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(label: &str) -> Self {
            let dir = std::env::temp_dir()
                .join(format!("tofu-fs-util-{label}-{}", Uuid::new_v4().simple()));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            if self.0.exists() {
                fs::remove_dir_all(&self.0).unwrap();
            }
        }
    }

    #[test]
    fn atomic_write_creates_parents_applies_mode_and_leaves_no_temp_files() {
        let tmp = TempDirGuard::new("atomic");
        let target = tmp.0.join("nested/sub/record.json");
        atomic_write_json_pretty(&target, &json!({"k": "中"}), Some(0o600), true).unwrap();

        let loaded = read_json_file(&target, true).unwrap().unwrap();
        assert_eq!(loaded, json!({"k": "中"}));

        #[cfg(unix)]
        {
            let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        // Overwrite atomically and confirm no sibling `.tofu-tmp-*` files remain.
        atomic_write_text(&target, "{\"k\": 2}", Some(0o640), false).unwrap();
        assert_eq!(
            read_json_file(&target, true).unwrap(),
            Some(json!({"k": 2}))
        );
        let parent_entries: Vec<String> = fs::read_dir(target.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(parent_entries, vec!["record.json".to_owned()]);
    }

    #[test]
    fn atomic_write_cleans_up_temp_file_when_rename_fails() {
        let tmp = TempDirGuard::new("rename-fail");
        let dir_as_target = tmp.0.join("existing_dir");
        fs::create_dir_all(&dir_as_target).unwrap();

        let err = atomic_write_text(&dir_as_target, "data", Some(0o600), false).unwrap_err();
        assert!(
            err.to_lowercase().contains("directory") || err.to_lowercase().contains("exist"),
            "expected directory/rename OS error, got: {err}"
        );

        // Sibling temp file must have been removed on failure.
        let leftover_tmps: Vec<String> = fs::read_dir(&tmp.0)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with(".tofu-tmp-"))
            .collect();
        assert!(
            leftover_tmps.is_empty(),
            "leftover tmp files: {leftover_tmps:?}"
        );
    }

    #[test]
    fn read_json_file_distinguishes_missing_corrupt_and_strict_mode() {
        let tmp = TempDirGuard::new("read-json");
        let missing = tmp.0.join("missing.json");
        assert_eq!(read_json_file(&missing, false), Ok(None));
        assert_eq!(read_json_file(&missing, true), Ok(None));

        let corrupt = tmp.0.join("corrupt.json");
        fs::write(&corrupt, "{not-valid-json").unwrap();
        assert_eq!(read_json_file(&corrupt, false), Ok(None));
        let err = read_json_file(&corrupt, true).unwrap_err();
        assert!(
            err.contains("key must be a string"),
            "unexpected parse err: {err}"
        );

        // Unreadable directory target returns None in non-strict mode, Err in strict mode.
        assert_eq!(read_json_file(&tmp.0, false), Ok(None));
        let dir_err = read_json_file(&tmp.0, true).unwrap_err();
        assert!(
            dir_err.to_lowercase().contains("directory"),
            "expected IsADirectory error, got: {dir_err}"
        );
    }

    #[test]
    fn normalize_lexical_clamps_root_traversal_and_preserves_relative_parent_segments() {
        assert_eq!(
            normalize_lexical(Path::new("/a/b/../c")),
            PathBuf::from("/a/c")
        );
        assert_eq!(
            normalize_lexical(Path::new("/a/./b/./")),
            PathBuf::from("/a/b")
        );
        assert_eq!(normalize_lexical(Path::new("/")), PathBuf::from("/"));

        // Regression: absolute paths traversing above root must clamp at `/` (never `/../...`).
        assert_eq!(
            normalize_lexical(Path::new("/../etc/passwd")),
            PathBuf::from("/etc/passwd")
        );
        assert_eq!(
            normalize_lexical(Path::new("/a/../../b")),
            PathBuf::from("/b")
        );
        assert_eq!(
            normalize_lexical(Path::new("/../../..")),
            PathBuf::from("/")
        );

        // Regression: consecutive relative `..` segments must NEVER cancel each other!
        assert_eq!(
            normalize_lexical(Path::new("../../secret")),
            PathBuf::from("../../secret")
        );
        assert_eq!(
            normalize_lexical(Path::new("a/../../../b")),
            PathBuf::from("../../b")
        );
        assert_eq!(
            normalize_lexical(Path::new("../a/../b")),
            PathBuf::from("../b")
        );
    }

    #[test]
    fn canonical_realpath_resolves_symlinked_ancestor_even_for_nonexistent_leaf() {
        let tmp = TempDirGuard::new("realpath");
        let real_dir = tmp.0.join("real");
        fs::create_dir_all(&real_dir).unwrap();

        #[cfg(unix)]
        {
            let link_dir = tmp.0.join("link");
            std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();
            let raw = link_dir.join("sub/../future_leaf.md");
            let resolved = canonical_realpath(&raw.to_string_lossy());
            let expected = fs::canonicalize(&real_dir)
                .unwrap()
                .join("future_leaf.md")
                .to_string_lossy()
                .into_owned();
            assert_eq!(resolved, expected);
        }
    }
}
