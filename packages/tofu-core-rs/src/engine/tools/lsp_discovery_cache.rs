//! Exact-invalidation negative cache for LSP server discovery (`lsp_unavailable_cache`).
//!
//! Captures:
//! - `tofu.toolchains.json` presence/mtime/size (failing closed to `None` on
//!   any non-`NotFound` I/O error such as transient FUSE errors or permission
//!   errors so a transient failure can NEVER poison the negative cache);
//! - repo-local toolchain bin directories (`node_modules/.bin`, `.venv/bin`,
//!   `venv/bin`, `.cargo/bin`);
//! - every `PATH` directory's mtime so installing `rust-analyzer`,
//!   `typescript-language-server`, etc. into `/usr/local/bin` or `~/.cargo/bin`
//!   immediately invalidates the negative cache without modifying `PATH`.

use super::LspLang;
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::UNIX_EPOCH;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PathEntryStamp {
    Absent,
    Present { mtime_ns: i128, len: u64 },
    PermissionDenied,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct LspDiscoveryStamp {
    toolchains: PathEntryStamp,
    path_env: OsString,
    path_dir_stamps: Vec<(PathBuf, PathEntryStamp)>,
    node_bin: PathEntryStamp,
    dot_venv_bin: PathEntryStamp,
    venv_bin: PathEntryStamp,
    dot_cargo_bin: PathEntryStamp,
}

fn stat_metadata(path: &Path) -> io::Result<(i128, u64)> {
    let meta = fs::metadata(path)?;
    let mtime = meta.modified()?;
    let mtime_ns = mtime
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as i128)
        .unwrap_or_else(|e| -(e.duration().as_nanos() as i128));
    Ok((mtime_ns, meta.len()))
}

fn stat_strict_toolchains_file<F>(path: &Path, stat_fn: &mut F) -> Option<PathEntryStamp>
where
    F: FnMut(&Path) -> io::Result<(i128, u64)>,
{
    match stat_fn(path) {
        Ok((mtime_ns, len)) => Some(PathEntryStamp::Present { mtime_ns, len }),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Some(PathEntryStamp::Absent),
        // Never cache a negative stamp on non-NotFound I/O errors (transient
        // FUSE errors, permission errors, interrupted syscalls, etc.).
        Err(_) => None,
    }
}

fn stat_search_dir<F>(path: &Path, stat_fn: &mut F) -> Option<PathEntryStamp>
where
    F: FnMut(&Path) -> io::Result<(i128, u64)>,
{
    match stat_fn(path) {
        Ok((mtime_ns, len)) => Some(PathEntryStamp::Present { mtime_ns, len }),
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Some(PathEntryStamp::Absent)
        }
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
            Some(PathEntryStamp::PermissionDenied)
        }
        // Fail closed on transient I/O errors (e.g. FUSE EIO/ESTALE) so we
        // never poison the negative cache.
        Err(_) => None,
    }
}

pub(super) fn capture_stamp_with<F>(
    canonical_root: &Path,
    path_env: &OsStr,
    mut stat_fn: F,
) -> Option<LspDiscoveryStamp>
where
    F: FnMut(&Path) -> io::Result<(i128, u64)>,
{
    let toolchains =
        stat_strict_toolchains_file(&canonical_root.join("tofu.toolchains.json"), &mut stat_fn)?;
    let node_bin = stat_search_dir(
        &canonical_root.join("node_modules").join(".bin"),
        &mut stat_fn,
    )?;
    let dot_venv_bin = stat_search_dir(&canonical_root.join(".venv").join("bin"), &mut stat_fn)?;
    let venv_bin = stat_search_dir(&canonical_root.join("venv").join("bin"), &mut stat_fn)?;
    let dot_cargo_bin = stat_search_dir(&canonical_root.join(".cargo").join("bin"), &mut stat_fn)?;

    let mut seen_dirs = HashSet::new();
    let mut path_dir_stamps = Vec::new();
    for raw_dir in std::env::split_paths(path_env) {
        let dir = if raw_dir.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            raw_dir
        };
        if !seen_dirs.insert(dir.clone()) {
            continue;
        }
        let stamp = stat_search_dir(&dir, &mut stat_fn)?;
        path_dir_stamps.push((dir, stamp));
    }

    Some(LspDiscoveryStamp {
        toolchains,
        path_env: path_env.to_os_string(),
        path_dir_stamps,
        node_bin,
        dot_venv_bin,
        venv_bin,
        dot_cargo_bin,
    })
}

pub(super) fn capture_stamp(canonical_root: &Path) -> Option<LspDiscoveryStamp> {
    let path_env = std::env::var_os("PATH").unwrap_or_default();
    capture_stamp_with(canonical_root, &path_env, stat_metadata)
}

pub(super) fn unavailable_cache() -> &'static Mutex<HashMap<(PathBuf, LspLang), LspDiscoveryStamp>>
{
    static CACHE: OnceLock<Mutex<HashMap<(PathBuf, LspLang), LspDiscoveryStamp>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn make_temp_dir(label: &str) -> PathBuf {
        let unique = format!(
            "tofu-lsp-cache-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        );
        let dir = std::env::temp_dir().join(unique);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn path_dir_mtime_change_invalidates_discovery_stamp() {
        let root = Path::new("/tmp/ws-mock");
        let bin_dir = PathBuf::from("/usr/local/bin");
        let path_env = OsString::from("/usr/local/bin:/home/u/.cargo/bin");

        let bin_mtime = RefCell::new(1_000_000_000i128);
        let probe = |p: &Path| -> io::Result<(i128, u64)> {
            if p == bin_dir.as_path() {
                Ok((*bin_mtime.borrow(), 4096))
            } else if p == Path::new("/home/u/.cargo/bin") {
                Ok((2_000_000_000i128, 4096))
            } else {
                Err(io::Error::new(io::ErrorKind::NotFound, "absent"))
            }
        };

        let before = capture_stamp_with(root, &path_env, &probe)
            .expect("confirmed absence of toolchains file must produce cacheable stamp");
        let same = capture_stamp_with(root, &path_env, &probe).unwrap();
        assert_eq!(before, same);

        // Installing a language server into `/usr/local/bin` bumps that directory's mtime
        // without changing the `PATH` string.
        *bin_mtime.borrow_mut() = 1_000_005_000i128;
        let after = capture_stamp_with(root, &path_env, &probe).unwrap();
        assert_ne!(
            before, after,
            "installing a binary into a PATH directory must invalidate LspDiscoveryStamp"
        );
    }

    #[test]
    fn non_not_found_io_error_on_toolchains_file_refuses_negative_stamp() {
        let root = Path::new("/tmp/ws-fuse");
        let toolchains_path = root.join("tofu.toolchains.json");
        let path_env = OsString::from("/usr/bin");

        for kind in [
            io::ErrorKind::Other,
            io::ErrorKind::PermissionDenied,
            io::ErrorKind::Interrupted,
            io::ErrorKind::TimedOut,
        ] {
            let stamp = capture_stamp_with(root, &path_env, |p| {
                if p == toolchains_path.as_path() {
                    Err(io::Error::new(kind, "transient FUSE or metadata error"))
                } else {
                    Err(io::Error::new(io::ErrorKind::NotFound, "absent"))
                }
            });
            assert!(
                stamp.is_none(),
                "non-NotFound error ({kind:?}) on tofu.toolchains.json must return None to avoid negative cache poisoning"
            );
        }

        // Confirmed absence (`NotFound`) still yields a cacheable stamp.
        let absent_stamp = capture_stamp_with(root, &path_env, |_| {
            Err(io::Error::new(io::ErrorKind::NotFound, "absent"))
        });
        assert!(absent_stamp.is_some());
    }

    #[test]
    fn transient_io_error_on_path_dir_refuses_negative_stamp() {
        let root = Path::new("/tmp/ws-path-err");
        let path_env = OsString::from("/mnt/fuse/bin");

        let stamp = capture_stamp_with(root, &path_env, |p| {
            if p == Path::new("/mnt/fuse/bin") {
                Err(io::Error::new(io::ErrorKind::Other, "FUSE EIO"))
            } else {
                Err(io::Error::new(io::ErrorKind::NotFound, "absent"))
            }
        });
        assert!(
            stamp.is_none(),
            "transient I/O error on a PATH directory must not poison negative cache"
        );

        // PermissionDenied on an unreachable system PATH dir does not disable caching.
        let perm_stamp = capture_stamp_with(root, &path_env, |p| {
            if p == Path::new("/mnt/fuse/bin") {
                Err(io::Error::new(io::ErrorKind::PermissionDenied, "EACCES"))
            } else {
                Err(io::Error::new(io::ErrorKind::NotFound, "absent"))
            }
        });
        assert!(perm_stamp.is_some());
    }

    #[test]
    fn real_filesystem_path_dir_creation_and_toolchains_edit_invalidate_stamp() {
        let root = make_temp_dir("real-fs");
        let bin_dir = root.join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let path_env = OsString::from(bin_dir.as_os_str());

        let s1 = capture_stamp_with(&root, &path_env, stat_metadata).unwrap();
        assert_eq!(s1.toolchains, PathEntryStamp::Absent);

        // Writing `tofu.toolchains.json` changes the stamp from Absent -> Present.
        let tc_file = root.join("tofu.toolchains.json");
        fs::write(&tc_file, "{}").unwrap();
        let s2 = capture_stamp_with(&root, &path_env, stat_metadata).unwrap();
        assert_ne!(s1, s2);
        assert!(matches!(s2.toolchains, PathEntryStamp::Present { .. }));

        // Updating `tofu.toolchains.json` size invalidates even within the same mtime tick.
        fs::write(&tc_file, "{\"rust\": {\"location\": \"/opt/rust\"}}").unwrap();
        let s3 = capture_stamp_with(&root, &path_env, stat_metadata).unwrap();
        assert_ne!(s2, s3);

        let _ = fs::remove_dir_all(&root);
    }
}
