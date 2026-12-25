//! Filesystem copy and atomic directory replacement primitives for `ship::publish`.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::path::Path;

pub(super) fn remove_path_if_exists(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_dir() {
                fs::remove_dir_all(path)
                    .map_err(|e| format!("remove dir {}: {e}", path.display()))?;
            } else {
                fs::remove_file(path)
                    .map_err(|e| format!("remove file {}: {e}", path.display()))?;
            }
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!("stat {}: {err}", path.display())),
    }
}

fn is_too_many_links(err: &io::Error) -> bool {
    #[cfg(unix)]
    {
        err.raw_os_error() == Some(31) // EMLINK
    }
    #[cfg(not(unix))]
    {
        let _ = err;
        false
    }
}

fn copy_tree_recursive<F>(
    src: &Path,
    dst: &Path,
    link_file: &mut F,
    try_hardlink: &mut bool,
) -> Result<(), String>
where
    F: FnMut(&Path, &Path) -> io::Result<()>,
{
    let src_meta = fs::symlink_metadata(src).map_err(|e| format!("stat {}: {e}", src.display()))?;
    if src_meta.file_type().is_symlink() {
        return Err(format!("refusing to copy symlink {}", src.display()));
    }
    if !src_meta.is_dir() {
        return Err(format!("expected directory at {}", src.display()));
    }
    fs::create_dir_all(dst).map_err(|e| format!("create dir {}: {e}", dst.display()))?;
    let entries = fs::read_dir(src).map_err(|e| format!("read dir {}: {e}", src.display()))?;
    for entry_res in entries {
        let entry = entry_res.map_err(|e| format!("read entry in {}: {e}", src.display()))?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        let meta = fs::symlink_metadata(&src_path)
            .map_err(|e| format!("stat {}: {e}", src_path.display()))?;
        let ft = meta.file_type();
        if ft.is_symlink() {
            return Err(format!("refusing to copy symlink {}", src_path.display()));
        }
        if ft.is_dir() {
            copy_tree_recursive(&src_path, &dst_path, link_file, try_hardlink)?;
        } else if ft.is_file() {
            if *try_hardlink {
                match link_file(&src_path, &dst_path) {
                    Ok(()) => continue,
                    Err(err)
                        if matches!(
                            err.kind(),
                            io::ErrorKind::CrossesDevices | io::ErrorKind::Unsupported
                        ) =>
                    {
                        *try_hardlink = false;
                    }
                    Err(err) if is_too_many_links(&err) => {}
                    Err(err) => {
                        return Err(format!(
                            "hardlink {} -> {}: {err}",
                            src_path.display(),
                            dst_path.display()
                        ));
                    }
                }
            }
            fs::copy(&src_path, &dst_path).map_err(|e| {
                format!("copy {} -> {}: {e}", src_path.display(), dst_path.display())
            })?;
        } else {
            return Err(format!(
                "refusing to copy non-regular file {}",
                src_path.display()
            ));
        }
    }
    Ok(())
}

/// Recursively copy `src` into `dst` using `link_file` first, falling back to
/// `fs::copy` on cross-device (`EXDEV`), unsupported, or per-file `EMLINK`
/// failures. Symlinks and non-regular entries are refused fail-closed.
pub(super) fn copy_tree_hardlink_or_copy_with<F>(
    src: &Path,
    dst: &Path,
    mut link_file: F,
) -> Result<(), String>
where
    F: FnMut(&Path, &Path) -> io::Result<()>,
{
    let mut try_hardlink = true;
    copy_tree_recursive(src, dst, &mut link_file, &mut try_hardlink)
}

pub(super) fn copy_tree_hardlink_or_copy(src: &Path, dst: &Path) -> Result<(), String> {
    copy_tree_hardlink_or_copy_with(src, dst, |from, to| fs::hard_link(from, to))
}

fn format_sibling_name(name: &OsStr, suffix: &str, pid: u32) -> OsString {
    let mut out = OsString::from(".");
    out.push(name);
    out.push(format!("-{suffix}-{pid}"));
    out
}

pub(super) enum ExchangeOutcome {
    Swapped,
    UnsupportedFallback,
    Fatal(String),
}

#[cfg(target_os = "linux")]
fn linux_rename_exchange(staging: &Path, dst: &Path) -> ExchangeOutcome {
    use rustix::fs::{renameat_with, RenameFlags, CWD};
    // Both entries exist. Swap them with a single syscall so a reader never
    // sees an absent manifest between renames.
    match renameat_with(CWD, staging, CWD, dst, RenameFlags::EXCHANGE) {
        Ok(()) => ExchangeOutcome::Swapped,
        Err(rustix::io::Errno::NOSYS | rustix::io::Errno::INVAL | rustix::io::Errno::OPNOTSUPP) => {
            // Filesystems such as FUSE/overlayfs reject RENAME_EXCHANGE.
            // Preserve `&staging` and fall through to the portable two-rename swap.
            ExchangeOutcome::UnsupportedFallback
        }
        Err(e) => ExchangeOutcome::Fatal(format!(
            "exchange {} and {}: {e}",
            staging.display(),
            dst.display()
        )),
    }
}

#[cfg(not(target_os = "linux"))]
fn linux_rename_exchange(_staging: &Path, _dst: &Path) -> ExchangeOutcome {
    ExchangeOutcome::UnsupportedFallback
}

/// Exercise the portable rollback path, even where Linux supports exchange.
#[cfg(test)]
pub(super) fn replace_dir_atomically_with_rename<F>(
    src: &Path,
    dst: &Path,
    rename_fn: F,
) -> Result<(), String>
where
    F: FnMut(&Path, &Path) -> io::Result<()>,
{
    replace_directory_with(
        src,
        dst,
        rename_fn,
        None::<fn(&Path, &Path) -> ExchangeOutcome>,
    )
}

/// Exercise `RENAME_EXCHANGE` fallback behavior directly in unit tests.
#[cfg(test)]
pub(super) fn replace_dir_atomically_with_exchange<F, E>(
    src: &Path,
    dst: &Path,
    rename_fn: F,
    exchange_fn: E,
) -> Result<(), String>
where
    F: FnMut(&Path, &Path) -> io::Result<()>,
    E: FnOnce(&Path, &Path) -> ExchangeOutcome,
{
    replace_directory_with(src, dst, rename_fn, Some(exchange_fn))
}

fn replace_directory_with<F, E>(
    src: &Path,
    dst: &Path,
    mut rename_fn: F,
    exchange_fn: Option<E>,
) -> Result<(), String>
where
    F: FnMut(&Path, &Path) -> io::Result<()>,
    E: FnOnce(&Path, &Path) -> ExchangeOutcome,
{
    let src_meta = fs::symlink_metadata(src).map_err(|e| format!("stat {}: {e}", src.display()))?;
    if src_meta.file_type().is_symlink() {
        return Err(format!("refusing to copy symlink {}", src.display()));
    }
    if !src_meta.is_dir() {
        return Err(format!("expected directory at {}", src.display()));
    }
    let parent = dst
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| format!("target {} has no parent directory", dst.display()))?;
    let name = dst
        .file_name()
        .ok_or_else(|| format!("target {} has no file name", dst.display()))?;
    fs::create_dir_all(parent).map_err(|e| format!("create dir {}: {e}", parent.display()))?;

    let pid = std::process::id();
    let staging = parent.join(format_sibling_name(name, "restore", pid));
    let backup = parent.join(format_sibling_name(name, "old", pid));
    remove_path_if_exists(&staging)?;
    remove_path_if_exists(&backup)?;

    if let Err(err) = copy_tree_hardlink_or_copy(src, &staging) {
        let _ = remove_path_if_exists(&staging);
        return Err(err);
    }

    match fs::symlink_metadata(dst) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                let _ = remove_path_if_exists(&staging);
                return Err(format!("refusing to replace symlink {}", dst.display()));
            }
            if !meta.is_dir() {
                let _ = remove_path_if_exists(&staging);
                return Err(format!(
                    "refusing to replace non-directory {}",
                    dst.display()
                ));
            }
            if let Some(exchange) = exchange_fn {
                match exchange(&staging, dst) {
                    ExchangeOutcome::Swapped => {
                        if let Err(e) = fs::remove_dir_all(&staging) {
                            eprintln!(
                                "[ship] warning: remove {} after exchange: {e}",
                                staging.display()
                            );
                        }
                        return Ok(());
                    }
                    ExchangeOutcome::UnsupportedFallback => {
                        // Preserve `&staging` and fall through to portable two-rename swap.
                    }
                    ExchangeOutcome::Fatal(err) => {
                        let _ = remove_path_if_exists(&staging);
                        return Err(err);
                    }
                }
            }
            if let Err(err) = rename_fn(dst, &backup) {
                let _ = remove_path_if_exists(&staging);
                return Err(format!(
                    "move existing {} -> {}: {err}",
                    dst.display(),
                    backup.display()
                ));
            }
            if let Err(err) = rename_fn(&staging, dst) {
                let rollback_note = match rename_fn(&backup, dst) {
                    Ok(()) => String::new(),
                    Err(rb) => format!(
                        " (rollback {} -> {} also failed: {rb})",
                        backup.display(),
                        dst.display()
                    ),
                };
                let _ = remove_path_if_exists(&staging);
                return Err(format!(
                    "install {} -> {}: {err}{rollback_note}",
                    staging.display(),
                    dst.display()
                ));
            }
            if let Err(err) = fs::remove_dir_all(&backup) {
                eprintln!(
                    "[ship] warning: failed to remove swapped backup {}: {err}",
                    backup.display()
                );
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            if let Err(rename_err) = rename_fn(&staging, dst) {
                let _ = remove_path_if_exists(&staging);
                return Err(format!(
                    "install {} -> {}: {rename_err}",
                    staging.display(),
                    dst.display()
                ));
            }
        }
        Err(err) => {
            let _ = remove_path_if_exists(&staging);
            return Err(format!("stat {}: {err}", dst.display()));
        }
    }
    Ok(())
}

pub(super) fn replace_dir_atomically(src: &Path, dst: &Path) -> Result<(), String> {
    replace_directory_with(
        src,
        dst,
        |from, to| fs::rename(from, to),
        cfg!(target_os = "linux").then_some(linux_rename_exchange),
    )
}
