//! Path normalization, boundary validation, realpath, and backup key hashing.

use std::collections::HashSet;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::error::{CoreUtilsError, CoreUtilsResult};

pub fn store_dir(base_path: &str) -> PathBuf {
    PathBuf::from(base_path).join(".tofu").join("file-history")
}

pub fn snapshots_path(base_path: &str) -> PathBuf {
    store_dir(base_path).join("snapshots.jsonl")
}

pub fn snapshot_tail_path(base_path: &str) -> PathBuf {
    store_dir(base_path).join("snapshot-tail.json")
}

pub fn backups_dir(base_path: &str) -> PathBuf {
    store_dir(base_path).join("backups")
}

pub fn readme_path(base_path: &str) -> PathBuf {
    store_dir(base_path).join("README.txt")
}

/// Stable filesystem-safe SHA-256 hex digest for a project-relative path.
pub fn hash_rel_path(rel_path: &str) -> String {
    let replaced = rel_path.replace('\\', "/");
    let norm = replaced.trim_start_matches('/').trim();
    let mut hasher = Sha256::new();
    hasher.update(norm.as_bytes());
    hex::encode(hasher.finalize())
}

pub fn backup_blob_path(base_path: &str, rel_path: &str, version: i64) -> PathBuf {
    let h = hash_rel_path(rel_path);
    backups_dir(base_path)
        .join(&h[..2])
        .join(format!("{h}@v{version}"))
}

fn lexical_abs_components(path: &str) -> Vec<&str> {
    let mut parts: Vec<&str> = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    parts
}

fn posix_relpath(path: &str, start: &str) -> String {
    let target = lexical_abs_components(path);
    let base = lexical_abs_components(start);
    let common = target
        .iter()
        .zip(base.iter())
        .take_while(|(a, b)| a == b)
        .count();
    let ups = base.len() - common;
    let mut out: Vec<&str> = Vec::with_capacity(ups + (target.len() - common));
    out.extend(std::iter::repeat_n("..", ups));
    out.extend_from_slice(&target[common..]);
    if out.is_empty() {
        ".".to_owned()
    } else {
        out.join("/")
    }
}

/// Coerce `rel_path` to a project-relative POSIX path, or return `None` if it
/// escapes `abs_base`. Strips only literal leading `./` prefixes so dotfiles
/// like `.gitignore` and `.tofu/x` are never mangled.
pub fn normalize_rel(abs_base: &str, rel_path: &str) -> Option<String> {
    let rp = if rel_path.starts_with('/') {
        posix_relpath(rel_path, abs_base)
    } else {
        rel_path.to_owned()
    };
    let replaced = rp.replace('\\', "/");
    let mut stripped = replaced.as_str();
    while let Some(rest) = stripped.strip_prefix("./") {
        stripped = rest;
    }
    if stripped.starts_with("../") || stripped == ".." {
        return None;
    }
    Some(stripped.to_owned())
}

/// Normalize and deduplicate a list of paths while preserving first-seen order.
pub fn normalize_rel_list(abs_base: &str, rel_paths: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(rel_paths.len());
    let mut seen = HashSet::with_capacity(rel_paths.len());
    for rp in rel_paths {
        if let Some(norm) = normalize_rel(abs_base, rp) {
            if !norm.is_empty() && seen.insert(norm.clone()) {
                out.push(norm);
            }
        }
    }
    out
}

/// Resolve symlinks like Python's `os.path.realpath`, tolerating trailing
/// components that do not exist yet.
pub fn realpath_like_python(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    let mut tail: Vec<OsString> = Vec::new();
    let mut cur = path;
    loop {
        if let Ok(canon) = fs::canonicalize(cur) {
            let mut result = canon;
            for part in tail.into_iter().rev() {
                result.push(part);
            }
            return result;
        }
        match cur.file_name() {
            Some(name) => {
                tail.push(name.to_os_string());
                match cur.parent() {
                    Some(parent) if parent != cur => cur = parent,
                    _ => break,
                }
            }
            None => break,
        }
    }
    path.to_path_buf()
}

/// Validate persisted snapshot keys rather than normalizing away unsafe
/// components, and return the realpath-anchored target path.
pub fn restore_target(abs_base: &str, rel: Option<&str>) -> CoreUtilsResult<String> {
    let reject = || CoreUtilsError::value_error("Restore path must be a project-relative file key");
    let Some(rel) = rel else {
        return Err(reject());
    };
    if rel.is_empty()
        || rel.contains('\\')
        || rel.contains('\0')
        || Path::new(rel).is_absolute()
        || rel.split('/').any(|part| matches!(part, "" | "." | ".."))
    {
        return Err(reject());
    }
    let mut out = realpath_like_python(Path::new(abs_base));
    for part in rel.split('/') {
        out.push(part);
    }
    Ok(out.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_rel_preserves_dotfiles_and_rejects_escape() {
        assert_eq!(
            normalize_rel("/tmp/proj", ".gitignore"),
            Some(".gitignore".to_owned())
        );
        assert_eq!(
            normalize_rel("/tmp/proj", "./.gitignore"),
            Some(".gitignore".to_owned())
        );
        assert_eq!(
            normalize_rel("/tmp/proj", "././a.py"),
            Some("a.py".to_owned())
        );
        assert_eq!(
            normalize_rel("/tmp/proj", "/tmp/proj/src/a.py"),
            Some("src/a.py".to_owned())
        );
        assert_eq!(normalize_rel("/tmp/proj", "../outside/a.py"), None);
        assert_eq!(normalize_rel("/tmp/proj", ".."), None);
        assert_eq!(normalize_rel("/tmp/proj", "/tmp/other/a.py"), None);
    }

    #[test]
    fn normalize_rel_list_deduplicates_preserving_order() {
        let got = normalize_rel_list(
            "/tmp/proj",
            &[
                "a.py".to_owned(),
                "./a.py".to_owned(),
                "/tmp/proj/a.py".to_owned(),
                "b.py".to_owned(),
                "../escape.py".to_owned(),
            ],
        );
        assert_eq!(got, vec!["a.py".to_owned(), "b.py".to_owned()]);
    }

    #[test]
    fn restore_target_rejects_unsafe_keys() {
        for bad in [
            "../outside/victim.txt",
            "src/../../outside/victim.txt",
            "src/../victim.txt",
            "./victim.txt",
            "",
            "src//victim.txt",
            "src\\victim.txt",
            "/absolute/victim.txt",
            "a\0b",
        ] {
            assert!(
                restore_target("/tmp", Some(bad)).is_err(),
                "should reject {bad:?}"
            );
        }
        assert!(restore_target("/tmp", None).is_err());
        let ok = restore_target("/tmp", Some("src/victim.txt")).unwrap();
        assert!(ok.ends_with("/src/victim.txt"));
    }

    #[test]
    fn backup_blob_path_matches_sha256_layout() {
        let p = backup_blob_path("/tmp/proj", "/a\\b.py ", 3);
        let h = hash_rel_path("a/b.py");
        assert_eq!(
            p,
            PathBuf::from(format!(
                "/tmp/proj/.tofu/file-history/backups/{}/{h}@v3",
                &h[..2]
            ))
        );
    }
}
