//! Safe, atomic filesystem helpers shared by storage, profile, resident listing,
//! and verification engines (100% `#![forbid(unsafe_code)]`, MSRV 1.85).

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};

use serde_json::Value;
use tofu_contracts::generated_storage_v2::MAX_PAYLOAD_BYTES;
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

fn ensure_regular_file(file: File) -> io::Result<(File, fs::Metadata)> {
    let meta = file.metadata()?;
    if meta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::IsADirectory,
            "path is a directory",
        ));
    }
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path must be a regular file",
        ));
    }
    Ok((file, meta))
}

fn open_regular_nofollow_with_meta(path: &Path) -> io::Result<(File, fs::Metadata)> {
    #[cfg(unix)]
    let file = {
        use rustix::fs::{open, Mode, OFlags};

        let fd = open(
            path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(io::Error::from)?;
        File::from(fd)
    };
    #[cfg(not(unix))]
    let file = {
        let link_meta = fs::symlink_metadata(path)?;
        if link_meta.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "refusing to follow symbolic link",
            ));
        }
        if link_meta.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::IsADirectory,
                "path is a directory",
            ));
        }
        if !link_meta.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "path must be a regular file",
            ));
        }
        File::open(path)?
    };
    ensure_regular_file(file)
}

/// Open `path` without following a final symlink or blocking on FIFOs/devices,
/// verifying the opened descriptor refers to a regular file.
pub fn open_regular_nofollow(path: &Path) -> io::Result<File> {
    open_regular_nofollow_with_meta(path).map(|(file, _)| file)
}

/// Open `path` via [`open_regular_nofollow`] and read at most `max_bytes` UTF-8 bytes
/// without blindly pre-allocating from caller-supplied bounds.
pub fn read_regular_nofollow_to_string_bounded(
    path: &Path,
    max_bytes: usize,
) -> io::Result<String> {
    let (file, meta) = open_regular_nofollow_with_meta(path)?;
    let limit_u64 = max_bytes as u64;
    if meta.len() > limit_u64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("file exceeds maximum allowed size of {max_bytes} bytes"),
        ));
    }
    let mut bytes = Vec::new();
    file.take(limit_u64.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("file exceeds maximum allowed size of {max_bytes} bytes"),
        ));
    }
    String::from_utf8(bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Exclusively create a new regular file without following a symlink at `path`.
/// If `Err` is returned, callers must NOT remove `path` (either creation failed
/// or this helper already removed the file it created).
pub(crate) fn create_new_nofollow(path: &Path, mode: Option<u32>) -> io::Result<File> {
    #[cfg(unix)]
    {
        use rustix::fs::{open, Mode, OFlags};

        let create_mode = match mode {
            Some(0o600) => Mode::RUSR | Mode::WUSR,
            Some(m) => Mode::from_raw_mode(m as _),
            None => Mode::RUSR | Mode::WUSR | Mode::RGRP | Mode::WGRP | Mode::ROTH | Mode::WOTH,
        };
        let fd = open(
            path,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            create_mode,
        )
        .map_err(io::Error::from)?;
        let file = File::from(fd);
        if let Some(m) = mode {
            if let Err(err) = file.set_permissions(fs::Permissions::from_mode(m)) {
                drop(file);
                let _ = fs::remove_file(path);
                return Err(err);
            }
        }
        Ok(file)
    }
    #[cfg(not(unix))]
    {
        let _ = mode;
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
    }
}

fn atomic_write_text_with_tmp(
    path: &Path,
    tmp_path: &Path,
    content: &str,
    mode: Option<u32>,
    fsync: bool,
) -> Result<(), String> {
    let mut file = create_new_nofollow(tmp_path, mode).map_err(|e| e.to_string())?;
    let write_res = (|| -> Result<(), String> {
        file.write_all(content.as_bytes())
            .map_err(|e| e.to_string())?;
        if fsync {
            file.sync_all().map_err(|e| e.to_string())?;
        }
        drop(file);
        fs::rename(tmp_path, path).map_err(|e| e.to_string())
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(tmp_path);
    }
    write_res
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
    atomic_write_text_with_tmp(path, &tmp_path, content, mode, fsync)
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
    let raw = match read_regular_nofollow_to_string_bounded(path, MAX_PAYLOAD_BYTES) {
        Ok(s) => s,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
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

#[cfg(all(test, unix))]
pub(crate) fn make_fifo(path: &Path) {
    let status = std::process::Command::new("mkfifo")
        .arg(path)
        .status()
        .expect("spawn mkfifo");
    assert!(status.success(), "mkfifo failed for {}", path.display());
}

#[cfg(all(test, unix))]
pub(crate) fn run_nonblocking<T: Send + 'static>(
    label: &str,
    f: impl FnOnce() -> T + Send + 'static,
) -> T {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(std::time::Duration::from_secs(2))
        .unwrap_or_else(|err| panic!("{label} blocked or panicked: {err}"))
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

    #[cfg(unix)]
    #[test]
    fn read_json_file_rejects_symlink_fifo_and_oversized() {
        use std::os::unix::fs::symlink;
        use tofu_contracts::generated_storage_v2::MAX_PAYLOAD_BYTES;

        let tmp = TempDirGuard::new("read-json-nofollow");
        let target = tmp.0.join("real.json");
        fs::write(&target, r#"{"ok":true}"#).unwrap();

        let link = tmp.0.join("link.json");
        symlink(&target, &link).unwrap();
        assert!(read_json_file(&link, true).is_err());
        assert_eq!(read_json_file(&link, false), Ok(None));

        let dangling = tmp.0.join("dangling.json");
        symlink(tmp.0.join("missing.json"), &dangling).unwrap();
        assert!(read_json_file(&dangling, true).is_err());
        assert_eq!(read_json_file(&dangling, false), Ok(None));

        let fifo = tmp.0.join("pipe.json");
        make_fifo(&fifo);
        let fifo_strict = fifo.clone();
        assert!(run_nonblocking("read_json_file(fifo, true)", move || {
            read_json_file(&fifo_strict, true)
        })
        .is_err());
        assert_eq!(
            run_nonblocking("read_json_file(fifo, false)", move || {
                read_json_file(&fifo, false)
            }),
            Ok(None)
        );

        let oversized = tmp.0.join("oversized.json");
        let f = File::create(&oversized).unwrap();
        f.set_len((MAX_PAYLOAD_BYTES + 1) as u64).unwrap();
        drop(f);
        let err = read_json_file(&oversized, true).unwrap_err();
        assert!(
            err.contains("exceeds maximum"),
            "expected size limit error, got: {err}"
        );
        assert_eq!(read_json_file(&oversized, false), Ok(None));
    }

    #[cfg(unix)]
    #[test]
    fn atomic_write_text_does_not_follow_target_symlink() {
        use std::os::unix::fs::symlink;

        let tmp = TempDirGuard::new("atomic-sym");
        let victim = tmp.0.join("victim.txt");
        fs::write(&victim, "original").unwrap();
        let link_target = tmp.0.join("target.txt");
        symlink(&victim, &link_target).unwrap();

        atomic_write_text(&link_target, "replacement", Some(0o600), false).unwrap();
        assert_eq!(fs::read_to_string(&victim).unwrap(), "original");
        let meta = fs::symlink_metadata(&link_target).unwrap();
        assert!(!meta.file_type().is_symlink());
        assert!(meta.file_type().is_file());
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        assert_eq!(fs::read_to_string(&link_target).unwrap(), "replacement");
    }

    #[test]
    fn open_and_read_regular_nofollow_enforce_type_and_bounds() {
        let tmp = TempDirGuard::new("open-read-nofollow");
        let missing = tmp.0.join("missing.txt");
        assert_eq!(
            open_regular_nofollow(&missing).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );

        let empty = tmp.0.join("empty.txt");
        fs::write(&empty, b"").unwrap();
        assert_eq!(
            read_regular_nofollow_to_string_bounded(&empty, 0).unwrap(),
            ""
        );

        let exact = tmp.0.join("exact.txt");
        fs::write(&exact, b"hello").unwrap();
        assert_eq!(
            read_regular_nofollow_to_string_bounded(&exact, 5).unwrap(),
            "hello"
        );
        assert_eq!(
            read_regular_nofollow_to_string_bounded(&exact, 4)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );

        let bad_utf8 = tmp.0.join("bad.bin");
        fs::write(&bad_utf8, [0xff, 0xfe]).unwrap();
        assert_eq!(
            read_regular_nofollow_to_string_bounded(&bad_utf8, 8)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );

        assert_eq!(
            open_regular_nofollow(&tmp.0).unwrap_err().kind(),
            io::ErrorKind::IsADirectory
        );
        assert_eq!(
            read_regular_nofollow_to_string_bounded(&tmp.0, 16)
                .unwrap_err()
                .kind(),
            io::ErrorKind::IsADirectory
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            let link = tmp.0.join("link.txt");
            symlink(&exact, &link).unwrap();
            assert!(open_regular_nofollow(&link).is_err());
            assert!(read_regular_nofollow_to_string_bounded(&link, 16).is_err());

            let dangling = tmp.0.join("dangling.txt");
            symlink(tmp.0.join("absent.txt"), &dangling).unwrap();
            assert_ne!(
                open_regular_nofollow(&dangling).unwrap_err().kind(),
                io::ErrorKind::NotFound
            );

            let fifo = tmp.0.join("pipe.fifo");
            make_fifo(&fifo);
            let f1 = fifo.clone();
            assert!(run_nonblocking("open_regular_nofollow(fifo)", move || {
                open_regular_nofollow(&f1)
            })
            .is_err());
            assert!(
                run_nonblocking("read_regular_nofollow_to_string_bounded(fifo)", move || {
                    read_regular_nofollow_to_string_bounded(&fifo, 16)
                })
                .is_err()
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn atomic_write_text_rejects_and_preserves_existing_tmp_symlink() {
        use std::os::unix::fs::symlink;

        let tmp = TempDirGuard::new("atomic-tmp-sym");
        let victim = tmp.0.join("victim.txt");
        fs::write(&victim, "keep-me").unwrap();
        let tmp_link = tmp.0.join("preplanted.tmp");
        symlink(&victim, &tmp_link).unwrap();
        let dest = tmp.0.join("dest.txt");

        assert!(
            atomic_write_text_with_tmp(&dest, &tmp_link, "overwrite", Some(0o600), false).is_err()
        );
        assert_eq!(fs::read_to_string(&victim).unwrap(), "keep-me");
        assert!(fs::symlink_metadata(&tmp_link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(!dest.exists());

        let existing_tmp = tmp.0.join("existing.tmp");
        fs::write(&existing_tmp, "unowned").unwrap();
        assert!(
            atomic_write_text_with_tmp(&dest, &existing_tmp, "overwrite", Some(0o600), false)
                .is_err()
        );
        assert_eq!(fs::read_to_string(&existing_tmp).unwrap(), "unowned");
        assert!(!dest.exists());
    }
}
