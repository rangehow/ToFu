//! Skill package validation, canonical SHA-256 sealing, manifest verification,
//! snapshot staging, and atomic directory swap/rollback.

use crate::error::{StudioError, StudioResult};
use crate::skills::zip_safe::{
    has_reserved_metadata, is_denied, normalized_parts, safe_extract_zip_file, unicode_casefold,
    DENYLIST_NAMES, MAX_DIRECTORIES, MAX_FILES, RESERVED_METADATA_NAMES,
};
use crate::skills::{
    constant_time_eq, make_memory_id, py_repr_str, py_val_to_str_or_empty, to_sorted_compact_json,
};
use crate::util::{opt_str, realpath_lenient};
use chrono::Utc;
use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use uuid::Uuid;

#[cfg(unix)]
use rustix::fd::OwnedFd;
#[cfg(unix)]
use rustix::fs::{fstat, mkdirat, open, openat, statat, AtFlags, Dir, FileType, Mode, OFlags};
#[cfg(unix)]
use rustix::io::Errno;
#[cfg(unix)]
use std::ffi::CString;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt};

pub const DEFAULT_MAX_BYTES: u64 = 25 * 1024 * 1024;
const MAX_PACKAGE_SCAN_ENTRIES: usize = 6_000;
const MAX_SKILL_MD_BYTES: u64 = 2 * 1024 * 1024;
const COPY_CHUNK_BYTES: usize = 64 * 1024;
const DIGEST_DOMAIN: &[u8] = b"tofu-skill-content-v1\0";

static CATALOG_ID_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A[a-z0-9][a-z0-9_.-]{0,127}\z").expect("valid CATALOG_ID_RE"));
static SOURCE_REVISION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\A[0-9A-Za-z][0-9A-Za-z._+-]{0,127}\z").expect("valid SOURCE_REVISION_RE")
});
static SOURCE_REGISTRY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\A[a-z0-9][a-z0-9.-]{0,63}\z").expect("valid SOURCE_REGISTRY_RE")
});
static HEX_64_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A[0-9a-f]{64}\z").expect("valid HEX_64_RE"));

fn is_digest_ignored(part: &str) -> bool {
    DENYLIST_NAMES.contains(&part) || RESERVED_METADATA_NAMES.contains(&part)
}

pub fn max_bytes_from(payload: &Value) -> u64 {
    payload
        .get("max_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_MAX_BYTES)
}

#[cfg(unix)]
pub fn resolve_current_uid(payload: &Value) -> Option<u32> {
    if let Some(u) = payload.get("current_uid").and_then(Value::as_u64) {
        return u32::try_from(u).ok();
    }
    fs::metadata("/proc/self").ok().map(|m| m.uid())
}

#[cfg(unix)]
fn open_package_dir_nofollow(path: &Path) -> StudioResult<OwnedFd> {
    let root_meta = fs::symlink_metadata(path)
        .map_err(|_| StudioError::installer_error("Cannot scan package directory"))?;
    if root_meta.file_type().is_symlink() {
        return Err(StudioError::installer_error(
            "Symlink package roots are rejected",
        ));
    }
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    open(path, flags, Mode::empty()).map_err(|err| {
        if err == Errno::LOOP {
            StudioError::installer_error("Symlink package roots are rejected")
        } else {
            StudioError::installer_error("Cannot scan package directory")
        }
    })
}

#[cfg(unix)]
fn walk_validated_files_unix(
    root: &Path,
    max_bytes: u64,
) -> StudioResult<Vec<(String, PathBuf, u64)>> {
    let root_fd = open_package_dir_nofollow(root)?;
    let root_real = realpath_lenient(root);
    let mut total_bytes: u64 = 0;
    let mut file_count: usize = 0;
    let mut directory_count: usize = 0;
    let mut scanned_entries: usize = 0;
    let mut out: Vec<(String, PathBuf, u64)> = Vec::new();
    let mut pending: Vec<(String, OwnedFd, PathBuf)> = vec![(String::new(), root_fd, root_real)];

    while let Some((relative_dir, dir_fd, dir_path)) = pending.pop() {
        let dir_iter = Dir::read_from(&dir_fd)
            .map_err(|_| StudioError::installer_error("Cannot scan package directory"))?;
        let mut entries: Vec<(String, CString)> = Vec::new();
        for entry_res in dir_iter {
            let entry = entry_res
                .map_err(|_| StudioError::installer_error("Cannot scan package directory"))?;
            let raw_bytes = entry.file_name().to_bytes();
            if raw_bytes == b"." || raw_bytes == b".." {
                continue;
            }
            scanned_entries += 1;
            if scanned_entries > MAX_PACKAGE_SCAN_ENTRIES {
                return Err(StudioError::installer_error(format!(
                    "Package scan exceeds {MAX_PACKAGE_SCAN_ENTRIES} entries"
                )));
            }
            let name = String::from_utf8_lossy(raw_bytes).into_owned();
            entries.push((name, entry.file_name().to_owned()));
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));

        let mut child_directories: Vec<(String, OwnedFd, PathBuf)> = Vec::new();
        for (name, raw_name) in entries {
            if DENYLIST_NAMES.contains(&name.as_str()) {
                continue;
            }
            let relative_raw = if relative_dir.is_empty() {
                name.clone()
            } else {
                format!("{relative_dir}/{name}")
            };
            let st =
                statat(&dir_fd, raw_name.as_c_str(), AtFlags::SYMLINK_NOFOLLOW).map_err(|_| {
                    StudioError::installer_error(format!("Cannot stat package file: {name}"))
                })?;
            let ft = FileType::from_raw_mode(st.st_mode);
            if ft == FileType::Symlink {
                return Err(StudioError::installer_error(format!(
                    "Symlink package entry rejected: {relative_raw}"
                )));
            }
            if ft == FileType::Directory {
                directory_count += 1;
                if directory_count > MAX_DIRECTORIES {
                    return Err(StudioError::installer_error(format!(
                        "Package exceeds {MAX_DIRECTORIES} directories"
                    )));
                }
                let child_fd = openat(
                    &dir_fd,
                    raw_name.as_c_str(),
                    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                )
                .map_err(|err| {
                    if err == Errno::LOOP {
                        StudioError::installer_error(format!(
                            "Symlink package entry rejected: {relative_raw}"
                        ))
                    } else {
                        StudioError::installer_error("Cannot scan package directory")
                    }
                })?;
                child_directories.push((relative_raw, child_fd, dir_path.join(&name)));
                continue;
            }
            if ft != FileType::RegularFile {
                return Err(StudioError::installer_error(format!(
                    "Special package entry rejected: {relative_raw}"
                )));
            }
            let parts = normalized_parts(&relative_raw)?;
            let relative = parts.join("/");
            let size = u64::try_from(st.st_size).unwrap_or(0);
            file_count += 1;
            total_bytes = total_bytes.saturating_add(size);
            if file_count > MAX_FILES {
                return Err(StudioError::installer_error(format!(
                    "Package exceeds {MAX_FILES} files"
                )));
            }
            if total_bytes > max_bytes {
                return Err(StudioError::installer_error(format!(
                    "Package exceeds {} MiB unpacked",
                    max_bytes / (1024 * 1024)
                )));
            }
            out.push((relative, dir_path.join(&name), size));
        }
        for child in child_directories.into_iter().rev() {
            pending.push(child);
        }
    }
    Ok(out)
}

pub fn walk_validated_files(
    root: &Path,
    max_bytes: u64,
) -> StudioResult<Vec<(String, PathBuf, u64)>> {
    #[cfg(unix)]
    {
        walk_validated_files_unix(root, max_bytes)
    }
    #[cfg(not(unix))]
    {
        let root_meta = fs::symlink_metadata(root)
            .map_err(|_| StudioError::installer_error("Cannot scan package directory"))?;
        if root_meta.file_type().is_symlink() {
            return Err(StudioError::installer_error(
                "Symlink package roots are rejected",
            ));
        }
        let root_real = realpath_lenient(root);
        let mut total_bytes: u64 = 0;
        let mut file_count: usize = 0;
        let mut directory_count: usize = 0;
        let mut scanned_entries: usize = 0;
        let mut out: Vec<(String, PathBuf, u64)> = Vec::new();
        let mut pending: Vec<(String, PathBuf)> = vec![(String::new(), root_real)];

        while let Some((relative_dir, directory)) = pending.pop() {
            let dir_meta = fs::symlink_metadata(&directory)
                .map_err(|_| StudioError::installer_error("Cannot scan package directory"))?;
            if dir_meta.file_type().is_symlink() || !dir_meta.file_type().is_dir() {
                return Err(StudioError::installer_error(format!(
                    "Symlink package entry rejected: {relative_dir}"
                )));
            }
            let read_dir = fs::read_dir(&directory)
                .map_err(|_| StudioError::installer_error("Cannot scan package directory"))?;
            let mut entries: Vec<(String, PathBuf)> = Vec::new();
            for entry_res in read_dir {
                scanned_entries += 1;
                if scanned_entries > MAX_PACKAGE_SCAN_ENTRIES {
                    return Err(StudioError::installer_error(format!(
                        "Package scan exceeds {MAX_PACKAGE_SCAN_ENTRIES} entries"
                    )));
                }
                let entry = entry_res
                    .map_err(|_| StudioError::installer_error("Cannot scan package directory"))?;
                entries.push((
                    entry.file_name().to_string_lossy().into_owned(),
                    entry.path(),
                ));
            }
            entries.sort_by(|a, b| a.0.cmp(&b.0));

            let mut child_directories: Vec<(String, PathBuf)> = Vec::new();
            for (name, path) in entries {
                if DENYLIST_NAMES.contains(&name.as_str()) {
                    continue;
                }
                let relative_raw = if relative_dir.is_empty() {
                    name.clone()
                } else {
                    format!("{relative_dir}/{name}")
                };
                let meta = fs::symlink_metadata(&path).map_err(|_| {
                    StudioError::installer_error(format!("Cannot stat package file: {name}"))
                })?;
                let ft = meta.file_type();
                if ft.is_symlink() {
                    return Err(StudioError::installer_error(format!(
                        "Symlink package entry rejected: {relative_raw}"
                    )));
                }
                if ft.is_dir() {
                    directory_count += 1;
                    if directory_count > MAX_DIRECTORIES {
                        return Err(StudioError::installer_error(format!(
                            "Package exceeds {MAX_DIRECTORIES} directories"
                        )));
                    }
                    child_directories.push((relative_raw, path));
                    continue;
                }
                if !ft.is_file() {
                    return Err(StudioError::installer_error(format!(
                        "Special package entry rejected: {relative_raw}"
                    )));
                }
                let parts = normalized_parts(&relative_raw)?;
                let relative = parts.join("/");
                let size = meta.len();
                file_count += 1;
                total_bytes = total_bytes.saturating_add(size);
                if file_count > MAX_FILES {
                    return Err(StudioError::installer_error(format!(
                        "Package exceeds {MAX_FILES} files"
                    )));
                }
                if total_bytes > max_bytes {
                    return Err(StudioError::installer_error(format!(
                        "Package exceeds {} MiB unpacked",
                        max_bytes / (1024 * 1024)
                    )));
                }
                out.push((relative, path, size));
            }
            for child in child_directories.into_iter().rev() {
                pending.push(child);
            }
        }
        Ok(out)
    }
}

pub(crate) fn open_regular_file_nofollow(path: &Path) -> io::Result<(File, fs::Metadata)> {
    tofu_bytes_util::fs_safe::open_regular_nofollow_with_meta(path)
}

pub(crate) fn read_bounded_bytes<R: Read>(
    reader: R,
    max_bytes: u64,
) -> io::Result<Option<Vec<u8>>> {
    let mut raw = Vec::new();
    reader
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut raw)?;
    if raw.len() as u64 > max_bytes {
        Ok(None)
    } else {
        Ok(Some(raw))
    }
}

fn copy_stream_bounded(
    src: &mut File,
    dst: &mut File,
    expected: u64,
    max_bytes: u64,
) -> StudioResult<u64> {
    let mut copied: u64 = 0;
    let mut buf = [0u8; COPY_CHUNK_BYTES];
    loop {
        let n = src
            .read(&mut buf)
            .map_err(|e| StudioError::installer_error(format!("Cannot read package file: {e}")))?;
        if n == 0 {
            break;
        }
        copied = copied.saturating_add(n as u64);
        if copied > expected || copied > max_bytes {
            return Err(StudioError::installer_error(
                "Archive entry expanded beyond its declared size",
            ));
        }
        dst.write_all(&buf[..n])
            .map_err(|e| StudioError::installer_error(format!("Cannot write package file: {e}")))?;
    }
    if copied != expected {
        return Err(StudioError::installer_error(
            "Archive entry size did not match its declaration",
        ));
    }
    Ok(copied)
}

#[cfg(any(not(unix), test))]
fn bounded_copy_file(
    src_path: &Path,
    dst_path: &Path,
    expected: u64,
    max_bytes: u64,
) -> StudioResult<u64> {
    let (mut src, _) = open_regular_file_nofollow(src_path)
        .map_err(|e| StudioError::installer_error(format!("Cannot read package file: {e}")))?;
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags((OFlags::NOFOLLOW | OFlags::CLOEXEC).bits() as i32);
    }
    let mut dst = opts
        .open(dst_path)
        .map_err(|e| StudioError::installer_error(format!("Cannot write package file: {e}")))?;
    copy_stream_bounded(&mut src, &mut dst, expected, max_bytes)
}

#[cfg(unix)]
fn copy_validated_tree_unix(
    source: &Path,
    destination: &Path,
    exclude_root_origin_markers: bool,
    max_bytes: u64,
) -> StudioResult<usize> {
    let src_root_fd = open_package_dir_nofollow(source)?;
    fs::create_dir(destination)
        .map_err(|e| StudioError::installer_error(format!("Cannot create stage directory: {e}")))?;
    let dir_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let dst_root_fd = open(destination, dir_flags, Mode::empty())
        .map_err(|e| StudioError::installer_error(format!("Cannot open stage directory: {e}")))?;

    let mut total_bytes: u64 = 0;
    let mut file_count: usize = 0;
    let mut directory_count: usize = 0;
    let mut scanned_entries: usize = 0;
    let mut copied_count: usize = 0;
    let mut pending: Vec<(String, OwnedFd)> = vec![(String::new(), src_root_fd)];

    while let Some((relative_dir, src_dir_fd)) = pending.pop() {
        let dir_iter = Dir::read_from(&src_dir_fd)
            .map_err(|_| StudioError::installer_error("Cannot scan package directory"))?;
        let mut entries: Vec<(String, CString)> = Vec::new();
        for entry_res in dir_iter {
            let entry = entry_res
                .map_err(|_| StudioError::installer_error("Cannot scan package directory"))?;
            let raw_bytes = entry.file_name().to_bytes();
            if raw_bytes == b"." || raw_bytes == b".." {
                continue;
            }
            scanned_entries += 1;
            if scanned_entries > MAX_PACKAGE_SCAN_ENTRIES {
                return Err(StudioError::installer_error(format!(
                    "Package scan exceeds {MAX_PACKAGE_SCAN_ENTRIES} entries"
                )));
            }
            let name = String::from_utf8_lossy(raw_bytes).into_owned();
            entries.push((name, entry.file_name().to_owned()));
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));

        let mut child_directories: Vec<(String, OwnedFd)> = Vec::new();
        for (name, raw_name) in entries {
            if DENYLIST_NAMES.contains(&name.as_str()) {
                continue;
            }
            let relative_raw = if relative_dir.is_empty() {
                name.clone()
            } else {
                format!("{relative_dir}/{name}")
            };
            let st = statat(&src_dir_fd, raw_name.as_c_str(), AtFlags::SYMLINK_NOFOLLOW).map_err(
                |_| StudioError::installer_error(format!("Cannot stat package file: {name}")),
            )?;
            let ft = FileType::from_raw_mode(st.st_mode);
            if ft == FileType::Symlink {
                return Err(StudioError::installer_error(format!(
                    "Symlink package entry rejected: {relative_raw}"
                )));
            }
            if ft == FileType::Directory {
                directory_count += 1;
                if directory_count > MAX_DIRECTORIES {
                    return Err(StudioError::installer_error(format!(
                        "Package exceeds {MAX_DIRECTORIES} directories"
                    )));
                }
                let child_fd = openat(&src_dir_fd, raw_name.as_c_str(), dir_flags, Mode::empty())
                    .map_err(|err| {
                    if err == Errno::LOOP {
                        StudioError::installer_error(format!(
                            "Symlink package entry rejected: {relative_raw}"
                        ))
                    } else {
                        StudioError::installer_error("Cannot scan package directory")
                    }
                })?;
                child_directories.push((relative_raw, child_fd));
                continue;
            }
            if ft != FileType::RegularFile {
                return Err(StudioError::installer_error(format!(
                    "Special package entry rejected: {relative_raw}"
                )));
            }
            let parts = normalized_parts(&relative_raw)?;
            let relative = parts.join("/");
            let size = u64::try_from(st.st_size).unwrap_or(0);
            file_count += 1;
            total_bytes = total_bytes.saturating_add(size);
            if file_count > MAX_FILES {
                return Err(StudioError::installer_error(format!(
                    "Package exceeds {MAX_FILES} files"
                )));
            }
            if total_bytes > max_bytes {
                return Err(StudioError::installer_error(format!(
                    "Package exceeds {} MiB unpacked",
                    max_bytes / (1024 * 1024)
                )));
            }
            if exclude_root_origin_markers && RESERVED_METADATA_NAMES.contains(&relative.as_str()) {
                continue;
            }
            if parts
                .iter()
                .any(|part| RESERVED_METADATA_NAMES.contains(&part.as_str()))
            {
                return Err(StudioError::installer_error(
                    "Package contains reserved Tofu origin metadata",
                ));
            }

            let src_fd = openat(
                &src_dir_fd,
                raw_name.as_c_str(),
                OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|e| StudioError::installer_error(format!("Cannot read package file: {e}")))?;
            let src_stat = fstat(&src_fd).map_err(|e| {
                StudioError::installer_error(format!("Cannot read package file: {e}"))
            })?;
            if FileType::from_raw_mode(src_stat.st_mode) != FileType::RegularFile {
                return Err(StudioError::installer_error(format!(
                    "Special package entry rejected: {relative_raw}"
                )));
            }
            let mut src_file = File::from(src_fd);

            let (file_part, parent_parts) = match parts.split_last() {
                Some(pair) => pair,
                None => {
                    return Err(StudioError::installer_error(
                        "Archive contains an empty or invalid path",
                    ));
                }
            };
            let mut dst_parent_opt: Option<OwnedFd> = None;
            for dir_comp in parent_parts {
                let current_parent = dst_parent_opt.as_ref().unwrap_or(&dst_root_fd);
                match mkdirat(
                    current_parent,
                    dir_comp.as_str(),
                    Mode::RUSR
                        | Mode::WUSR
                        | Mode::XUSR
                        | Mode::RGRP
                        | Mode::XGRP
                        | Mode::ROTH
                        | Mode::XOTH,
                ) {
                    Ok(()) | Err(Errno::EXIST) => {}
                    Err(e) => {
                        return Err(StudioError::installer_error(format!(
                            "Cannot create directory: {e}"
                        )));
                    }
                }
                let next_fd = openat(current_parent, dir_comp.as_str(), dir_flags, Mode::empty())
                    .map_err(|e| {
                    StudioError::installer_error(format!("Cannot create directory: {e}"))
                })?;
                dst_parent_opt = Some(next_fd);
            }
            let dst_parent = dst_parent_opt.as_ref().unwrap_or(&dst_root_fd);
            let dst_fd = openat(
                dst_parent,
                file_part.as_str(),
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::RUSR | Mode::WUSR | Mode::RGRP | Mode::ROTH,
            )
            .map_err(|e| StudioError::installer_error(format!("Cannot write package file: {e}")))?;
            let mut dst_file = File::from(dst_fd);
            copy_stream_bounded(&mut src_file, &mut dst_file, size, max_bytes)?;
            copied_count += 1;
        }
        for child in child_directories.into_iter().rev() {
            pending.push(child);
        }
    }
    Ok(copied_count)
}

pub fn copy_validated_tree(
    source: &Path,
    destination: &Path,
    exclude_root_origin_markers: bool,
    max_bytes: u64,
) -> StudioResult<usize> {
    #[cfg(unix)]
    {
        copy_validated_tree_unix(source, destination, exclude_root_origin_markers, max_bytes)
    }
    #[cfg(not(unix))]
    {
        fs::create_dir(destination).map_err(|e| {
            StudioError::installer_error(format!("Cannot create stage directory: {e}"))
        })?;
        let mut count = 0usize;
        for (relative, full, size) in walk_validated_files(source, max_bytes)? {
            if exclude_root_origin_markers && RESERVED_METADATA_NAMES.contains(&relative.as_str()) {
                continue;
            }
            if relative
                .split('/')
                .any(|part| RESERVED_METADATA_NAMES.contains(&part))
            {
                return Err(StudioError::installer_error(
                    "Package contains reserved Tofu origin metadata",
                ));
            }
            let mut target = destination.to_path_buf();
            for part in relative.split('/') {
                target.push(part);
            }
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).map_err(|e| {
                    StudioError::installer_error(format!("Cannot create directory: {e}"))
                })?;
            }
            bounded_copy_file(&full, &target, size, max_bytes)?;
            count += 1;
        }
        Ok(count)
    }
}

pub fn find_skill_root(start_dir: &Path) -> StudioResult<Option<PathBuf>> {
    if start_dir.join("SKILL.md").is_file() {
        return Ok(Some(start_dir.to_path_buf()));
    }
    let mut matches: Vec<PathBuf> = Vec::new();
    let mut stack: Vec<PathBuf> = vec![start_dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(read_dir) = fs::read_dir(&dir) else {
            continue;
        };
        let mut subdirs: Vec<(String, PathBuf)> = Vec::new();
        let mut has_skill_md = false;
        for entry_res in read_dir.flatten() {
            let name = entry_res.file_name().to_string_lossy().into_owned();
            let path = entry_res.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            let ft = meta.file_type();
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                if !DENYLIST_NAMES.contains(&name.as_str()) {
                    subdirs.push((name, path));
                }
            } else if name == "SKILL.md" {
                has_skill_md = true;
            }
        }
        if has_skill_md {
            matches.push(dir);
        }
        subdirs.sort_by(|a, b| a.0.cmp(&b.0));
        for (_name, path) in subdirs.into_iter().rev() {
            stack.push(path);
        }
    }
    if matches.len() == 1 {
        Ok(matches.into_iter().next())
    } else if matches.len() > 1 {
        Err(StudioError::installer_error(
            "Package contains multiple SKILL.md roots; select an exact subdir",
        ))
    } else {
        Ok(None)
    }
}

pub fn validate_skill_md(path: &Path) -> StudioResult<Map<String, Value>> {
    let read_err = || StudioError::installer_error("Cannot read package SKILL.md");
    let size_err = || StudioError::installer_error("SKILL.md exceeds the 2 MiB instruction limit");
    let (file, meta) = open_regular_file_nofollow(path).map_err(|_| read_err())?;
    if meta.len() > MAX_SKILL_MD_BYTES {
        return Err(size_err());
    }
    let raw = read_bounded_bytes(file, MAX_SKILL_MD_BYTES)
        .map_err(|_| read_err())?
        .ok_or_else(size_err)?;
    let text = String::from_utf8(raw)
        .map_err(|_| StudioError::installer_error("SKILL.md is not valid UTF-8"))?;
    let (fm, _body) = tofu_memory::frontmatter::parse_frontmatter_ref(&text);
    let name = fm
        .get("name")
        .map(py_val_to_str_or_empty)
        .unwrap_or_default()
        .trim()
        .to_string();
    if name.is_empty() {
        return Err(StudioError::installer_error(
            "SKILL.md frontmatter missing required key: name",
        ));
    }
    if name.chars().count() > 128 {
        return Err(StudioError::installer_error(
            "SKILL.md name exceeds 128 characters",
        ));
    }
    let description = fm
        .get("description")
        .map(py_val_to_str_or_empty)
        .unwrap_or_default()
        .trim()
        .to_string();
    if description.is_empty() {
        return Err(StudioError::installer_error(
            "SKILL.md frontmatter missing required key: description",
        ));
    }
    Ok(fm)
}

pub fn skill_package_seal(
    skill_root: &Path,
    include_manifest: bool,
    max_bytes: u64,
) -> StudioResult<Value> {
    let mut digest = Sha256::new();
    digest.update(DIGEST_DOMAIN);

    let mut rows: Vec<(String, PathBuf, u64)> = walk_validated_files(skill_root, max_bytes)?
        .into_iter()
        .filter(|(rel, _, _)| !rel.split('/').any(is_digest_ignored))
        .collect();
    rows.sort_by(|a, b| a.0.cmp(&b.0));

    let mut manifest = Map::new();
    let mut total_bytes: u64 = 0;
    let mut buf = [0u8; COPY_CHUNK_BYTES];

    for (relative, full, size) in &rows {
        let encoded_path = relative.as_bytes();
        let path_len = u32::try_from(encoded_path.len())
            .map_err(|_| StudioError::installer_error("Archive path exceeds package limits"))?;
        digest.update(path_len.to_be_bytes());
        digest.update(encoded_path);
        digest.update(size.to_be_bytes());

        let (mut file, _) = open_regular_file_nofollow(full)
            .map_err(|e| StudioError::os_error(format!("Cannot read {}: {e}", full.display())))?;
        let mut hashed: u64 = 0;
        let mut file_digest = if include_manifest {
            Some(Sha256::new())
        } else {
            None
        };
        loop {
            let n = file.read(&mut buf).map_err(|e| {
                StudioError::os_error(format!("Cannot read {}: {e}", full.display()))
            })?;
            if n == 0 {
                break;
            }
            hashed = hashed.saturating_add(n as u64);
            if hashed > *size || hashed > max_bytes {
                return Err(StudioError::installer_error(
                    "Package file changed while its digest was computed",
                ));
            }
            digest.update(&buf[..n]);
            if let Some(ref mut fd) = file_digest {
                fd.update(&buf[..n]);
            }
        }
        if hashed != *size {
            return Err(StudioError::installer_error(
                "Package file changed while its digest was computed",
            ));
        }
        total_bytes = total_bytes.saturating_add(hashed);
        if let Some(fd) = file_digest {
            manifest.insert(
                relative.clone(),
                json!({
                    "size": size,
                    "sha256": hex::encode(fd.finalize()),
                }),
            );
        }
    }

    Ok(json!({
        "content_sha256": hex::encode(digest.finalize()),
        "files": Value::Object(manifest),
        "file_count": rows.len(),
        "total_bytes": total_bytes,
    }))
}

pub fn canonical_skill_content_sha256(skill_root: &Path, max_bytes: u64) -> StudioResult<String> {
    let seal = skill_package_seal(skill_root, false, max_bytes)?;
    Ok(seal["content_sha256"].as_str().unwrap_or("").to_string())
}

fn normalized_file_manifest(
    manifest_val: Option<&Value>,
    max_bytes: u64,
) -> StudioResult<BTreeMap<String, (u64, String)>> {
    let Some(val) = manifest_val else {
        return Ok(BTreeMap::new());
    };
    if val.is_null() {
        return Ok(BTreeMap::new());
    }
    let Some(obj) = val.as_object() else {
        return Err(StudioError::installer_error(
            "Expected file manifest must be a non-empty object",
        ));
    };
    if obj.is_empty() {
        return Err(StudioError::installer_error(
            "Expected file manifest must be a non-empty object",
        ));
    }
    if obj.len() > MAX_FILES {
        return Err(StudioError::installer_error(format!(
            "Expected file manifest exceeds {MAX_FILES} files"
        )));
    }
    let mut normalized: BTreeMap<String, (u64, String)> = BTreeMap::new();
    let mut portable_paths: HashSet<String> = HashSet::new();
    let mut total_bytes: u64 = 0;

    for (raw_path, raw_spec) in obj {
        let parts = normalized_parts(raw_path)?;
        if is_denied(&parts) || has_reserved_metadata(&parts) {
            return Err(StudioError::installer_error(
                "Expected file manifest contains a denied path",
            ));
        }
        let relative = parts.join("/");
        let portable = unicode_casefold(&relative);
        if !portable_paths.insert(portable) {
            return Err(StudioError::installer_error(
                "Expected file manifest has a path collision",
            ));
        }
        let Some(spec) = raw_spec.as_object() else {
            return Err(StudioError::installer_error(
                "Expected file manifest entry is invalid",
            ));
        };
        let size_i64 = match spec.get("size") {
            Some(Value::Number(n)) => n.as_i64(),
            Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
            _ => None,
        }
        .ok_or_else(|| StudioError::installer_error("Expected file manifest size is invalid"))?;
        let digest = spec
            .get("sha256")
            .map(py_val_to_str_or_empty)
            .unwrap_or_default()
            .to_lowercase();
        if size_i64 < 0 || (size_i64 as u64) > max_bytes || !HEX_64_RE.is_match(&digest) {
            return Err(StudioError::installer_error(
                "Expected file manifest entry is invalid",
            ));
        }
        let size = size_i64 as u64;
        total_bytes = total_bytes.saturating_add(size);
        if total_bytes > max_bytes {
            return Err(StudioError::installer_error(format!(
                "Expected file manifest exceeds {} MiB",
                max_bytes / (1024 * 1024)
            )));
        }
        normalized.insert(relative, (size, digest));
    }

    if !normalized.contains_key("SKILL.md") {
        return Err(StudioError::installer_error(
            "Expected file manifest does not contain SKILL.md",
        ));
    }
    Ok(normalized)
}

fn verify_file_manifest(
    skill_root: &Path,
    expected: &BTreeMap<String, (u64, String)>,
    max_bytes: u64,
) -> StudioResult<()> {
    if expected.is_empty() {
        return Ok(());
    }
    let actual: HashMap<String, (PathBuf, u64)> = walk_validated_files(skill_root, max_bytes)?
        .into_iter()
        .filter(|(rel, _, _)| !rel.split('/').any(is_digest_ignored))
        .map(|(rel, full, size)| (rel, (full, size)))
        .collect();
    if actual.len() != expected.len() || !expected.keys().all(|k| actual.contains_key(k)) {
        return Err(StudioError::installer_error(
            "Registry file manifest does not match the selected package",
        ));
    }
    let mut buf = [0u8; COPY_CHUNK_BYTES];
    for (relative, (expected_size, expected_digest)) in expected {
        let (full, actual_size) = &actual[relative];
        if actual_size != expected_size {
            return Err(StudioError::installer_error(
                "Registry file manifest size does not match the package",
            ));
        }
        let (mut file, _) = open_regular_file_nofollow(full)
            .map_err(|e| StudioError::os_error(format!("Cannot read {}: {e}", full.display())))?;
        let mut hasher = Sha256::new();
        let mut hashed: u64 = 0;
        loop {
            let n = file.read(&mut buf).map_err(|e| {
                StudioError::os_error(format!("Cannot read {}: {e}", full.display()))
            })?;
            if n == 0 {
                break;
            }
            hashed = hashed.saturating_add(n as u64);
            if hashed > *expected_size {
                return Err(StudioError::installer_error(
                    "Package file changed during manifest verification",
                ));
            }
            hasher.update(&buf[..n]);
        }
        let actual_hex = hex::encode(hasher.finalize());
        if hashed != *expected_size
            || !constant_time_eq(actual_hex.as_bytes(), expected_digest.as_bytes())
        {
            return Err(StudioError::installer_error(
                "Registry file manifest digest does not match the package",
            ));
        }
    }
    Ok(())
}

pub fn detect_install_hints(skill_root: &Path) -> Vec<Value> {
    let mut hints = Vec::new();
    for name in ["install.sh", "install-cc.sh", "install-openclaw.sh"] {
        if skill_root.join(name).is_file() {
            hints.push(json!({
                "file": name,
                "note": "Installer script retained but never auto-executed. \
                         Inspect it before running it manually.",
            }));
        }
    }
    hints
}

fn write_origin_markers(
    stage: &Path,
    catalog_id: Option<&str>,
    source_revision: Option<&str>,
    content_sha256: &str,
    owner_user_id: Option<i64>,
    source_registry: Option<&str>,
    source_url: Option<&str>,
) -> StudioResult<()> {
    if let Some(cid) = catalog_id {
        if !cid.is_empty() {
            let mut f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(stage.join(".catalog_id"))
                .map_err(|e| StudioError::os_error(format!("Cannot write .catalog_id: {e}")))?;
            f.write_all(format!("{}\n", cid.trim()).as_bytes())
                .map_err(|e| StudioError::os_error(format!("Cannot write .catalog_id: {e}")))?;
        }
    }
    let origin = json!({
        "contract": "tofu.skill-origin/v1",
        "catalog_id": catalog_id.unwrap_or(""),
        "source_revision": source_revision.unwrap_or(""),
        "source_registry": source_registry.unwrap_or(""),
        "source_url": source_url.unwrap_or(""),
        "content_sha256": content_sha256,
        "owner_user_id": owner_user_id,
        "installed_at": Utc::now().to_rfc3339(),
        "scripts_executed": false,
    });
    let serialized = format!("{}\n", to_sorted_compact_json(&origin));
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(stage.join(".skill-origin.json"))
        .map_err(|e| StudioError::os_error(format!("Cannot write .skill-origin.json: {e}")))?;
    f.write_all(serialized.as_bytes())
        .map_err(|e| StudioError::os_error(format!("Cannot write .skill-origin.json: {e}")))?;
    Ok(())
}

fn existing_catalog_target(
    target_root: &Path,
    catalog_id: Option<&str>,
) -> StudioResult<(Option<String>, usize)> {
    let read_dir = fs::read_dir(target_root)
        .map_err(|_| StudioError::installer_error("Cannot inspect the skill installation root"))?;
    let mut matches: Vec<String> = Vec::new();
    let mut scanned: usize = 0;
    for entry_res in read_dir {
        let Ok(entry) = entry_res else {
            continue;
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        scanned += 1;
        if scanned > MAX_FILES {
            return Err(StudioError::installer_error(format!(
                "Skills root exceeds {MAX_FILES} package entries"
            )));
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.file_type().is_dir() {
            continue;
        }
        let Some(cid) = catalog_id.filter(|s| !s.is_empty()) else {
            continue;
        };
        let marker = path.join(".catalog_id");
        let Ok((f, _)) = open_regular_file_nofollow(&marker) else {
            continue;
        };
        let mut raw = Vec::new();
        if f.take(129).read_to_end(&mut raw).is_err() {
            continue;
        }
        let Ok(text) = String::from_utf8(raw) else {
            continue;
        };
        let trimmed = text.trim();
        if trimmed == cid && trimmed.chars().count() <= 128 {
            matches.push(name);
        }
    }
    if matches.len() > 1 {
        return Err(StudioError::installer_error(format!(
            "Catalog skill {} has multiple installed targets",
            py_repr_str(catalog_id.unwrap_or(""))
        )));
    }
    Ok((matches.into_iter().next(), scanned))
}

// ── RPC operations ──────────────────────────────────────────────────────────

pub fn op_canonical_sha256(payload: &Value) -> StudioResult<Value> {
    let root = opt_str(payload, "skill_root").unwrap_or("");
    let digest = canonical_skill_content_sha256(Path::new(root), max_bytes_from(payload))?;
    Ok(Value::String(digest))
}

pub fn op_validated_seal(payload: &Value) -> StudioResult<Value> {
    let root = opt_str(payload, "skill_root").unwrap_or("");
    skill_package_seal(Path::new(root), true, max_bytes_from(payload))
}

pub fn op_validate_skill_md(payload: &Value) -> StudioResult<Value> {
    let path = opt_str(payload, "path").unwrap_or("");
    let meta = validate_skill_md(Path::new(path))?;
    Ok(Value::Object(meta))
}

pub fn op_detect_hints(payload: &Value) -> StudioResult<Value> {
    let root = opt_str(payload, "skill_root").unwrap_or("");
    Ok(Value::Array(detect_install_hints(Path::new(root))))
}

pub fn op_stage_snapshot(payload: &Value) -> StudioResult<Value> {
    let archive_path = opt_str(payload, "archive_path").unwrap_or("");
    let extract_dir = opt_str(payload, "extract_dir").unwrap_or("");
    let parent_directory = opt_str(payload, "parent_directory").unwrap_or("");
    let max_bytes = max_bytes_from(payload);

    let parent_p = Path::new(parent_directory);
    if !parent_p.is_absolute() {
        return Err(StudioError::installer_error(
            "Snapshot staging requires an absolute owned filesystem parent",
        ));
    }
    let parent_real = fs::canonicalize(parent_p)
        .map_err(|e| StudioError::os_error(format!("Cannot stat snapshot parent: {e}")))?;
    #[cfg(unix)]
    {
        let current_uid = resolve_current_uid(payload).ok_or_else(|| {
            StudioError::installer_error(
                "Snapshot staging requires an absolute owned filesystem parent",
            )
        })?;
        let parent_stat = fs::metadata(&parent_real)
            .map_err(|e| StudioError::os_error(format!("Cannot stat snapshot parent: {e}")))?;
        if !parent_stat.is_dir()
            || (parent_stat.mode() & 0o077) != 0
            || parent_stat.uid() != current_uid
        {
            return Err(StudioError::installer_error(
                "Snapshot staging requires an owned private parent",
            ));
        }
    }

    let extract_path = Path::new(extract_dir);
    if extract_dir.is_empty() || !extract_path.is_absolute() {
        return Err(StudioError::installer_error(
            "Snapshot extract directory must be strictly inside parent_directory",
        ));
    }
    let extract_real = realpath_lenient(extract_path);
    if extract_real == parent_real || !extract_real.starts_with(&parent_real) {
        return Err(StudioError::installer_error(
            "Snapshot extract directory must be strictly inside parent_directory",
        ));
    }
    #[cfg(unix)]
    {
        fs::DirBuilder::new()
            .mode(0o700)
            .create(extract_path)
            .map_err(|e| StudioError::os_error(format!("Cannot create extract dir: {e}")))?;
    }
    #[cfg(not(unix))]
    {
        fs::create_dir(extract_path)
            .map_err(|e| StudioError::os_error(format!("Cannot create extract dir: {e}")))?;
    }
    let created_real = fs::canonicalize(extract_path).map_err(|e| {
        let _ = fs::remove_dir(extract_path);
        StudioError::os_error(format!("Cannot verify extract dir: {e}"))
    })?;
    if created_real == parent_real || !created_real.starts_with(&parent_real) {
        let _ = fs::remove_dir(extract_path);
        return Err(StudioError::installer_error(
            "Snapshot extract directory must be strictly inside parent_directory",
        ));
    }

    safe_extract_zip_file(
        Path::new(archive_path),
        extract_path,
        None,
        &HashSet::new(),
        max_bytes,
        "Snapshot is not a valid ZIP archive",
    )?;
    let root = find_skill_root(extract_path)?.ok_or_else(|| {
        StudioError::installer_error("No unambiguous SKILL.md package root was found")
    })?;
    if !root.join("SKILL.md").is_file() {
        return Err(StudioError::installer_error(
            "No unambiguous SKILL.md package root was found",
        ));
    }
    walk_validated_files(&root, max_bytes)?;
    let metadata = validate_skill_md(&root.join("SKILL.md"))?;
    let seal = skill_package_seal(&root, true, max_bytes)?;
    Ok(json!({
        "root": root.to_string_lossy().into_owned(),
        "metadata": Value::Object(metadata),
        "seal": seal,
    }))
}

pub fn op_install_prepare(payload: &Value) -> StudioResult<Value> {
    let max_bytes = max_bytes_from(payload);
    let scope = opt_str(payload, "scope").unwrap_or("global");
    if scope != "project" && scope != "global" {
        return Err(StudioError::installer_error(format!(
            "Invalid scope: {}",
            py_repr_str(scope)
        )));
    }

    let catalog_id = opt_str(payload, "catalog_id")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    let source_revision = opt_str(payload, "source_revision")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    let source_registry = opt_str(payload, "source_registry")
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty());
    let source_url = opt_str(payload, "source_url")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    let subdir = opt_str(payload, "subdir")
        .filter(|s| !s.is_empty())
        .map(String::from);
    let exclude_origin = payload
        .get("exclude_source_origin_markers")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let expected_manifest =
        normalized_file_manifest(payload.get("expected_file_manifest"), max_bytes)?;
    let expected_digest_raw = opt_str(payload, "expected_content_sha256")
        .unwrap_or("")
        .to_lowercase();

    if catalog_id.is_some()
        && (source_revision.is_none()
            || (expected_digest_raw.is_empty() && expected_manifest.is_empty()))
    {
        return Err(StudioError::installer_error(
            "Catalog installs require an immutable revision and content seal",
        ));
    }
    if let Some(ref cid) = catalog_id {
        if !CATALOG_ID_RE.is_match(cid) {
            return Err(StudioError::installer_error(
                "Catalog id must be a normalized package identifier",
            ));
        }
        if let Some(ref rev) = source_revision {
            if !SOURCE_REVISION_RE.is_match(rev) {
                return Err(StudioError::installer_error(
                    "Catalog source revision is invalid",
                ));
            }
        }
    }
    if let Some(ref reg) = source_registry {
        if !SOURCE_REGISTRY_RE.is_match(reg) {
            return Err(StudioError::installer_error(
                "Source registry identifier is invalid",
            ));
        }
    }
    if let Some(ref url) = source_url {
        if url.chars().count() > 2_048 || !url.starts_with("https://") {
            return Err(StudioError::installer_error(
                "Source URL must be a bounded HTTPS URL",
            ));
        }
    }
    if !expected_digest_raw.is_empty() && !HEX_64_RE.is_match(&expected_digest_raw) {
        return Err(StudioError::installer_error(
            "Expected content digest must be 64 lowercase hex chars",
        ));
    }

    let mut ignored_paths: HashSet<String> = HashSet::new();
    if let Some(arr) = payload
        .get("ignored_archive_paths")
        .and_then(Value::as_array)
    {
        for item in arr {
            let p = py_val_to_str_or_empty(item);
            let parts = normalized_parts(&p)?;
            ignored_paths.insert(parts.join("/"));
        }
    }
    if ignored_paths.contains("SKILL.md") {
        return Err(StudioError::installer_error(
            "SKILL.md cannot be ignored during installation",
        ));
    }

    let source_kind = opt_str(payload, "source_kind").unwrap_or("");
    let source_path_str = opt_str(payload, "source_path").unwrap_or("");
    let extract_dir_str = opt_str(payload, "extract_dir").unwrap_or("");
    let mut extracted = PathBuf::from(extract_dir_str);
    fs::create_dir_all(&extracted)
        .map_err(|e| StudioError::os_error(format!("Cannot create extract dir: {e}")))?;

    let mut selected_is_root = false;
    match source_kind {
        "bytes" => {
            safe_extract_zip_file(
                Path::new(source_path_str),
                &extracted,
                subdir.as_deref(),
                &ignored_paths,
                max_bytes,
                "Zip archive has no valid end directory record",
            )?;
            selected_is_root = subdir.is_some();
        }
        "dir" => {
            let mut selected_source = PathBuf::from(source_path_str);
            if let Some(ref sub) = subdir {
                for part in normalized_parts(sub.trim_matches('/'))? {
                    selected_source.push(part);
                }
                if !selected_source.is_dir() {
                    return Err(StudioError::installer_error(format!(
                        "Sub-skill {} was not found",
                        py_repr_str(sub)
                    )));
                }
                selected_is_root = true;
            }
            if fs::symlink_metadata(&selected_source)
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false)
            {
                return Err(StudioError::installer_error(
                    "Symlink package roots are rejected",
                ));
            }
            let copied = extracted.join("package");
            copy_validated_tree(&selected_source, &copied, exclude_origin, max_bytes)?;
            extracted = copied;
        }
        "file" => {
            safe_extract_zip_file(
                Path::new(source_path_str),
                &extracted,
                subdir.as_deref(),
                &ignored_paths,
                max_bytes,
                "Only zip archives and directories are supported",
            )?;
            selected_is_root = subdir.is_some();
        }
        _ => {
            return Err(StudioError::installer_error(format!(
                "Cannot read source: {}",
                py_repr_str(source_path_str)
            )));
        }
    }

    let skill_root = if selected_is_root {
        extracted
    } else {
        find_skill_root(&extracted)?.ok_or_else(|| {
            StudioError::installer_error("No unambiguous SKILL.md package root was found")
        })?
    };
    if !skill_root.join("SKILL.md").is_file() {
        return Err(StudioError::installer_error(
            "No unambiguous SKILL.md package root was found",
        ));
    }

    walk_validated_files(&skill_root, max_bytes)?;
    verify_file_manifest(&skill_root, &expected_manifest, max_bytes)?;
    let metadata = validate_skill_md(&skill_root.join("SKILL.md"))?;
    let name_str = metadata
        .get("name")
        .map(py_val_to_str_or_empty)
        .unwrap_or_default();
    let skill_id = make_memory_id(name_str.trim());
    if skill_id.is_empty() {
        return Err(StudioError::installer_error(
            "SKILL.md name does not produce a valid id",
        ));
    }
    let content_sha256 = canonical_skill_content_sha256(&skill_root, max_bytes)?;
    if !expected_digest_raw.is_empty()
        && !constant_time_eq(content_sha256.as_bytes(), expected_digest_raw.as_bytes())
    {
        return Err(StudioError::installer_error(
            "Catalog content digest mismatch; the package was not installed",
        ));
    }

    Ok(json!({
        "skill_root": skill_root.to_string_lossy().into_owned(),
        "skill_id": skill_id,
        "content_sha256": content_sha256,
        "catalog_id": catalog_id,
        "source_revision": source_revision,
        "source_registry": source_registry,
        "source_url": source_url,
    }))
}

pub fn op_install_stage(payload: &Value) -> StudioResult<Value> {
    let max_bytes = max_bytes_from(payload);
    let skill_root = Path::new(opt_str(payload, "skill_root").unwrap_or(""));
    let target_root = Path::new(opt_str(payload, "target_root").unwrap_or(""));
    let skill_id = opt_str(payload, "skill_id").unwrap_or("");
    let content_sha256 = opt_str(payload, "content_sha256").unwrap_or("");
    let overwrite = payload
        .get("overwrite")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let catalog_id = opt_str(payload, "catalog_id").filter(|s| !s.is_empty());
    let source_revision = opt_str(payload, "source_revision").filter(|s| !s.is_empty());
    let source_registry = opt_str(payload, "source_registry").filter(|s| !s.is_empty());
    let source_url = opt_str(payload, "source_url").filter(|s| !s.is_empty());
    let owner_user_id = payload.get("owner_user_id").and_then(Value::as_i64);

    let target_root_real = realpath_lenient(target_root);
    let (catalog_target_id, existing_root_entries) =
        existing_catalog_target(target_root, catalog_id)?;
    if let Some(ref existing_id) = catalog_target_id {
        if !overwrite {
            return Err(StudioError::installer_error(format!(
                "Catalog skill {} is already installed as {}; set overwrite=true to replace it",
                py_repr_str(catalog_id.unwrap_or("")),
                py_repr_str(existing_id)
            )));
        }
    }

    let mut target_id = catalog_target_id
        .clone()
        .unwrap_or_else(|| skill_id.to_string());
    let mut target = target_root.join(&target_id);
    let replace_target = overwrite && (catalog_id.is_none() || catalog_target_id.is_some());
    if target.exists() && !replace_target {
        let mut suffix: usize = 2;
        while target_root.join(format!("{skill_id}_{suffix}")).exists() {
            suffix += 1;
        }
        target_id = format!("{skill_id}_{suffix}");
        target = target_root.join(&target_id);
    }
    if !replace_target && existing_root_entries >= MAX_FILES {
        return Err(StudioError::installer_error(format!(
            "Skills root already contains {MAX_FILES} package entries"
        )));
    }
    let target_real = realpath_lenient(&target);
    if target_real != target_root_real && !target_real.starts_with(&target_root_real) {
        return Err(StudioError::installer_error(
            "Resolved install target escapes skills root",
        ));
    }

    let replaced = target.exists();
    let stage = target_root.join(format!(".stage-{target_id}-{}", Uuid::new_v4().simple()));
    let backup = target_root.join(format!(".backup-{target_id}-{}", Uuid::new_v4().simple()));

    let stage_result: StudioResult<()> = (|| {
        copy_validated_tree(skill_root, &stage, false, max_bytes)?;
        let staged_digest = canonical_skill_content_sha256(&stage, max_bytes)?;
        if !constant_time_eq(staged_digest.as_bytes(), content_sha256.as_bytes()) {
            return Err(StudioError::installer_error(
                "Package content changed while it was staged",
            ));
        }
        write_origin_markers(
            &stage,
            catalog_id,
            source_revision,
            content_sha256,
            owner_user_id,
            source_registry,
            source_url,
        )?;
        Ok(())
    })();

    if let Err(err) = stage_result {
        if stage.is_dir() {
            let _ = fs::remove_dir_all(&stage);
        }
        return Err(err);
    }

    Ok(json!({
        "target_id": target_id,
        "target": target.to_string_lossy().into_owned(),
        "stage": stage.to_string_lossy().into_owned(),
        "backup": backup.to_string_lossy().into_owned(),
        "replaced": replaced,
    }))
}

pub fn op_install_swap(payload: &Value) -> StudioResult<Value> {
    let stage = Path::new(opt_str(payload, "stage").unwrap_or(""));
    let target = Path::new(opt_str(payload, "target").unwrap_or(""));
    let backup = Path::new(opt_str(payload, "backup").unwrap_or(""));
    let replaced = payload
        .get("replaced")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if replaced {
        fs::rename(target, backup)
            .map_err(|e| StudioError::os_error(format!("Cannot back up target: {e}")))?;
    }
    if let Err(e) = fs::rename(stage, target) {
        if replaced && fs::symlink_metadata(backup).is_ok() && fs::symlink_metadata(target).is_err()
        {
            if let Err(restore_err) = fs::rename(backup, target) {
                return Err(StudioError::os_error(format!(
                    "Cannot activate stage: {e}; additionally failed to restore backup: {restore_err}"
                )));
            }
        }
        return Err(StudioError::os_error(format!("Cannot activate stage: {e}")));
    }
    tofu_bytes_util::fs_safe::sync_parent_dir(tofu_bytes_util::fs_safe::parent_dir_or_dot(target))
        .map_err(|e| StudioError::os_error(format!("Cannot sync skills parent directory: {e}")))?;
    Ok(Value::Bool(true))
}

pub fn op_install_rollback(payload: &Value) -> StudioResult<Value> {
    let target_str = opt_str(payload, "target").unwrap_or("");
    let backup_str = opt_str(payload, "backup").unwrap_or("");
    let replaced = payload
        .get("replaced")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if target_str.is_empty() {
        return Err(StudioError::installer_error(
            "Rollback target path is missing",
        ));
    }
    let target = Path::new(target_str);
    match fs::symlink_metadata(target) {
        Ok(meta) => {
            let ft = meta.file_type();
            if ft.is_symlink() {
                return Err(StudioError::installer_error(
                    "Refusing to remove symlink rollback target",
                ));
            }
            if ft.is_dir() {
                fs::remove_dir_all(target).map_err(|e| {
                    StudioError::os_error(format!("Cannot remove target during rollback: {e}"))
                })?;
            } else {
                fs::remove_file(target).map_err(|e| {
                    StudioError::os_error(format!("Cannot remove target during rollback: {e}"))
                })?;
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(StudioError::os_error(format!(
                "Cannot inspect target during rollback: {e}"
            )));
        }
    }
    if replaced {
        if backup_str.is_empty() {
            return Err(StudioError::installer_error(
                "Rollback backup path is missing",
            ));
        }
        let backup = Path::new(backup_str);
        let backup_meta = fs::symlink_metadata(backup).map_err(|e| {
            StudioError::os_error(format!("Cannot restore backup during rollback: {e}"))
        })?;
        if backup_meta.file_type().is_symlink() {
            return Err(StudioError::installer_error(
                "Refusing to restore symlink rollback backup",
            ));
        }
        fs::rename(backup, target).map_err(|e| {
            StudioError::os_error(format!("Cannot restore backup during rollback: {e}"))
        })?;
    }
    tofu_bytes_util::fs_safe::sync_parent_dir(tofu_bytes_util::fs_safe::parent_dir_or_dot(target))
        .map_err(|e| StudioError::os_error(format!("Cannot sync skills parent directory: {e}")))?;
    Ok(Value::Bool(true))
}

#[cfg(test)]
#[path = "installer_tests.rs"]
mod tests;
