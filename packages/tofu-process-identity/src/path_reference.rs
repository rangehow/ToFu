//! Kernel evidence that a live process still references a local path.
//!
//! Used by managed-scratch reclamation. A directory is reclaimable only when
//! no process has it as cwd or an open file, and no process environment names
//! it as `TMPDIR`/`TMP`/`TEMP`. Environment evidence matters because a
//! background command may have no open descriptor inside its scratch root.

use std::fs;
use std::path::Path;

fn is_or_under(candidate: &Path, root: &Path) -> bool {
    if candidate == root {
        return true;
    }
    candidate
        .strip_prefix(root)
        .is_ok_and(|suffix| suffix.components().next().is_some())
}

fn process_number(name: &std::ffi::OsStr) -> bool {
    name.to_str()
        .is_some_and(|name| !name.is_empty() && name.bytes().all(|byte| byte.is_ascii_digit()))
}

fn environment_references(path: &Path) -> bool {
    let Ok(entries) = fs::read_dir("/proc") else {
        return false;
    };
    for entry in entries.flatten() {
        if !process_number(&entry.file_name()) {
            continue;
        }
        let Ok(raw) = fs::read(entry.path().join("environ")) else {
            continue;
        };
        for item in raw.split(|byte| *byte == 0) {
            let Some(eq) = item.iter().position(|byte| *byte == b'=') else {
                continue;
            };
            let (key, value) = (&item[..eq], &item[eq + 1..]);
            if key != b"TMPDIR" && key != b"TMP" && key != b"TEMP" {
                continue;
            }
            let Ok(value) = std::str::from_utf8(value) else {
                continue;
            };
            if is_or_under(Path::new(value), path) {
                return true;
            }
        }
    }
    false
}

fn descriptor_or_cwd_references(path: &Path) -> bool {
    let Ok(entries) = fs::read_dir("/proc") else {
        return false;
    };
    for entry in entries.flatten() {
        if !process_number(&entry.file_name()) {
            continue;
        }
        let proc_dir = entry.path();
        if fs::read_link(proc_dir.join("cwd")).is_ok_and(|cwd| is_or_under(&cwd, path)) {
            return true;
        }
        let Ok(fds) = fs::read_dir(proc_dir.join("fd")) else {
            continue;
        };
        for fd in fds.flatten() {
            if fs::read_link(fd.path()).is_ok_and(|target| is_or_under(&target, path)) {
                return true;
            }
        }
    }
    false
}

/// Whether any live process still uses `path`. Missing `/proc` evidence is
/// reported as not referenced; callers must pair this with owner evidence
/// (a kernel process identity or a legacy grace period).
pub fn references(path: &Path) -> bool {
    environment_references(path) || descriptor_or_cwd_references(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(label: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "tofu-path-reference-{label}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn a_child_tmpdir_keeps_a_path_referenced_until_exit() {
        let path = temp_dir("live");
        let mut child = std::process::Command::new("sleep")
            .arg("5")
            .env("TMPDIR", &path)
            .spawn()
            .unwrap();
        assert!(references(&path));
        let _ = child.kill();
        let _ = child.wait();
        assert!(!references(&path));
        let _ = fs::remove_dir_all(&path);
    }

    #[test]
    fn a_sibling_prefix_is_not_a_reference() {
        let path = temp_dir("prefix");
        let sibling = PathBuf::from(format!("{}-sibling", path.display()));
        fs::create_dir_all(&sibling).unwrap();
        assert!(!references(&path));
        let _ = fs::remove_dir_all(&path);
        let _ = fs::remove_dir_all(&sibling);
    }
}
