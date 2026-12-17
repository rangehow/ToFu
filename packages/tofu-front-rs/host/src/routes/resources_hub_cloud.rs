//! Native cloud-drive protocol execution, authenticated health/quota probing,
//! unified cloud + mounted-directory file browsing/read/write handlers, and
//! read-only local resource auto-discovery for the Resource Hub.

use crate::auth::AuthContext;
use crate::routes::fernet::open_bound_secret_async;
use crate::routes::{
    now_millis, parse_json_body, parse_query_pairs, v4_bad_request, v4_conditional_read_response,
    v4_forbidden, v4_internal_error, v4_json_response, v4_not_found, v4_payload_too_large,
    v4_problem_with_code, v4_storage_problem, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
#[cfg(unix)]
use rustix::fd::OwnedFd;
#[cfg(unix)]
use rustix::fs::{
    fcntl_getfl, fcntl_setfl, mkdirat, open, openat, statat, AtFlags, Dir, FileType, Mode, OFlags,
};
#[cfg(unix)]
use rustix::io::Errno;
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::fs::File;
#[cfg(not(unix))]
use std::fs::OpenOptions;
use std::future::Future;
use std::io::{self, Read, Write};
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tofu_knowledge_studio::knowledge::ingest::{py_splitext_ext, PLAIN_EXTENSIONS};
use tofu_knowledge_studio::knowledge::store_domain::op_sanitize_display_name;
use tofu_resource_fabric::cloud_drive::{
    self, CloudDriveConfig, CloudDriveDriver, CloudDriveEntry, CloudDriveError, CloudHttpTransport,
    HttpReply, HttpRequest,
};
use tofu_resource_fabric::hub::{
    is_http_probeable, CustomResourceRecord, HubAccessMode, HubActionHint, HubCategory,
    HubDiscoveryCandidate, HubHealthStatus, HubMetric, HubProbeSnapshot, HubResourceItem,
    HubSourceKind, HUB_SECRET_PURPOSE,
};

const DEFAULT_PREVIEW_BYTES: usize = 65_536;
const MAX_PREVIEW_BYTES: usize = 262_144;
const MAX_WRITE_BYTES: usize = 2 * 1024 * 1024;
const LOCAL_PROBE_TIMEOUT_MS: u64 = 250;
const KNOWLEDGE_UPLOAD_PATH: &str = "/api/v4/knowledge/documents";
const UNSUPPORTED_KNOWLEDGE_FORMAT_MSG: &str = "This document format has no native parser";
const SYMLINK_FORBIDDEN_MSG: &str =
    "Symlink traversal is not permitted inside mounted directories.";
const NON_REGULAR_FILE_MSG: &str = "Only regular files can be accessed inside mounted directories.";
const MOUNT_FORBIDDEN_MSG: &str =
    "Mounted storage resources cannot access restricted Tofu server directories.";
const MOUNT_FORBIDDEN_MULTITENANT_MSG: &str =
    "Mounted directory is outside the caller's tenant storage root.";
const PROBE_MOUNT_FORBIDDEN_DETAIL: &str = "Mount path is not permitted by server policy";

#[cfg(unix)]
const DIR_OFLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

#[cfg(unix)]
type LocalDirHandle = OwnedFd;
#[cfg(not(unix))]
type LocalDirHandle = PathBuf;

struct LocalMountRoot {
    dir: LocalDirHandle,
}

#[derive(Debug)]
enum ConfinedFsError {
    Escaped(&'static str),
    NotFound,
    NotADirectory,
    IsADirectory,
    Io(io::Error),
}

enum ConfinedEntryKind {
    Directory,
    RegularFile,
}

struct FilePreviewBytes {
    bytes: Vec<u8>,
    size_bytes: u64,
    truncated: bool,
}

enum BoundedImportReadError {
    TooLarge,
    Fs(ConfinedFsError),
}

enum ConfinedImportTarget {
    File {
        display_name: String,
        bytes: Vec<u8>,
    },
    Unsupported {
        display_name: String,
    },
    TooLarge,
    Dir {
        dir: Arc<LocalDirHandle>,
        children: Vec<(String, OsString)>,
    },
}

fn now_secs_i64() -> i64 {
    now_millis().div_euclid(1000)
}

/// Owner-bound outbound HTTP transport used by native cloud-drive drivers
/// (Baidu Netdisk, Quark Drive, Aliyun Drive, 123Pan, AList, WebDAV, S3/OSS,
/// OneDrive, Dropbox) and authenticated custom endpoint probes.
pub trait CloudDriveTransport: Send + Sync {
    fn send<'a>(
        &'a self,
        owner: u64,
        request: HttpRequest,
    ) -> Pin<Box<dyn Future<Output = Result<HttpReply, String>> + Send + 'a>>;
}

struct OwnerBoundTransport {
    owner: u64,
    inner: Arc<dyn CloudDriveTransport>,
}

impl CloudHttpTransport for OwnerBoundTransport {
    fn send<'a>(
        &'a self,
        request: HttpRequest,
    ) -> Pin<Box<dyn Future<Output = Result<HttpReply, String>> + Send + 'a>> {
        self.inner.send(self.owner, request)
    }
}

async fn unseal_item_secret(
    routes: &NativeRoutes,
    owner: i64,
    record: &CustomResourceRecord,
) -> Option<String> {
    let sealed = record.sealed_secret.as_deref().filter(|s| !s.is_empty())?;
    open_bound_secret_async(
        &routes.config_dir(),
        sealed,
        HUB_SECRET_PURPOSE,
        owner,
        &record.id,
    )
    .await
    .ok()
    .filter(|s| !s.is_empty())
}

async fn build_drive_config(
    routes: &NativeRoutes,
    owner: i64,
    record: &CustomResourceRecord,
    driver: CloudDriveDriver,
) -> CloudDriveConfig {
    CloudDriveConfig {
        driver,
        endpoint: record.endpoint.clone(),
        region: record.region.clone(),
        secret: unseal_item_secret(routes, owner, record).await,
        cached_drive_id: record
            .last_probe
            .as_ref()
            .and_then(|p| p.remote_drive_id.clone()),
    }
}

fn expand_tilde(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home).join(rest);
        }
    } else if trimmed == "~" {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home);
        }
    }
    PathBuf::from(trimmed)
}

fn stat_disk_bytes(dir: &LocalDirHandle) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        rustix::fs::fstatvfs(dir).ok().map(|st| {
            let total = (st.f_blocks).saturating_mul(st.f_frsize);
            let free = (st.f_bavail).saturating_mul(st.f_frsize);
            let used = total.saturating_sub(free);
            (used, total)
        })
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        None
    }
}

fn parse_confined_segments(raw_rel: &str) -> Result<Vec<String>, &'static str> {
    let trimmed = raw_rel.trim();
    if trimmed.contains('\0') {
        return Err("Path contains invalid null byte.");
    }
    if trimmed.is_empty() || trimmed == "." || trimmed == "/" {
        return Ok(Vec::new());
    }
    let rel_str = trimmed.trim_start_matches(['/', '\\']);
    let mut segments = Vec::new();
    for piece in rel_str.split(['/', '\\']) {
        if piece.is_empty() || piece == "." {
            continue;
        }
        if piece == ".." {
            return Err("Path escapes mounted directory root.");
        }
        let mut comps = Path::new(piece).components();
        match (comps.next(), comps.next()) {
            (Some(Component::Normal(_)), None) => segments.push(piece.to_owned()),
            _ => return Err("Path escapes mounted directory root."),
        }
    }
    Ok(segments)
}

fn sanitize_knowledge_display_name(raw_name: &str) -> String {
    op_sanitize_display_name(&json!({ "filename": raw_name }))
        .ok()
        .and_then(|value| value["display_name"].as_str().map(str::to_owned))
        .unwrap_or_else(|| "document".into())
}

fn is_supported_knowledge_filename(name: &str) -> bool {
    let ext = py_splitext_ext(name);
    PLAIN_EXTENSIONS.contains(&ext.as_str()) || matches!(ext.as_str(), ".rtf" | ".docx")
}

fn format_upload_ceiling_error(max_bytes: usize) -> String {
    const MIB: usize = 1024 * 1024;
    if max_bytes % MIB == 0 {
        format!(
            "File exceeds maximum knowledge upload size ({} MiB)",
            max_bytes / MIB
        )
    } else {
        format!("File exceeds maximum knowledge upload size ({max_bytes} bytes)")
    }
}

/// Resolve a policy path (protected server directories `config_dir`,
/// `data_dir`, `logs_dir`, `uploads_dir`, or a candidate local mount root) to
/// its canonical path, falling back to its deepest existing ancestor ONLY when
/// the missing suffix genuinely does not exist. Any unexpected error
/// (including `EACCES`, `ELOOP`, `ENOTDIR`, dangling symlinks, or `..` above a
/// missing segment) returns `Err` so callers fail closed.
fn canonicalize_for_policy(path: &Path) -> io::Result<PathBuf> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut cur = abs.as_path();
    let mut tail: Vec<OsString> = Vec::new();
    loop {
        match std::fs::canonicalize(cur) {
            Ok(mut base) => {
                for part in tail.into_iter().rev() {
                    base.push(part);
                }
                return Ok(base);
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                match std::fs::symlink_metadata(cur) {
                    Ok(_) => {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "Protected server directory contains a dangling symlink.",
                        ));
                    }
                    Err(meta_err) if meta_err.kind() != io::ErrorKind::NotFound => {
                        return Err(meta_err);
                    }
                    Err(_) => {}
                }
                match (cur.components().next_back(), cur.parent()) {
                    (Some(Component::Normal(name)), Some(parent)) => {
                        tail.push(name.to_os_string());
                        cur = parent;
                    }
                    (Some(Component::CurDir), Some(parent)) => {
                        cur = parent;
                    }
                    _ => return Err(err),
                }
            }
            Err(err) => return Err(err),
        }
    }
}

#[cfg(unix)]
fn classify_dir_open_err(parent: &OwnedFd, name: &OsStr, err: Errno) -> ConfinedFsError {
    match err {
        Errno::NOENT => ConfinedFsError::NotFound,
        Errno::LOOP => ConfinedFsError::Escaped(SYMLINK_FORBIDDEN_MSG),
        Errno::NOTDIR => match statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(st) if FileType::from_raw_mode(st.st_mode) == FileType::Symlink => {
                ConfinedFsError::Escaped(SYMLINK_FORBIDDEN_MSG)
            }
            Ok(_) => ConfinedFsError::NotADirectory,
            Err(Errno::NOENT) => ConfinedFsError::NotFound,
            Err(stat_err) => ConfinedFsError::Io(stat_err.into()),
        },
        other => ConfinedFsError::Io(other.into()),
    }
}

#[cfg(unix)]
fn classify_file_open_err(parent: &OwnedFd, name: &OsStr, err: Errno) -> ConfinedFsError {
    match err {
        Errno::NOENT => ConfinedFsError::NotFound,
        Errno::LOOP => ConfinedFsError::Escaped(SYMLINK_FORBIDDEN_MSG),
        Errno::ISDIR => ConfinedFsError::IsADirectory,
        Errno::NXIO => ConfinedFsError::Escaped(NON_REGULAR_FILE_MSG),
        Errno::NOTDIR => classify_dir_open_err(parent, name, err),
        other => match statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(st) if FileType::from_raw_mode(st.st_mode) == FileType::Symlink => {
                ConfinedFsError::Escaped(SYMLINK_FORBIDDEN_MSG)
            }
            Ok(st)
                if !matches!(
                    FileType::from_raw_mode(st.st_mode),
                    FileType::RegularFile | FileType::Directory
                ) =>
            {
                ConfinedFsError::Escaped(NON_REGULAR_FILE_MSG)
            }
            _ => ConfinedFsError::Io(other.into()),
        },
    }
}

#[cfg(unix)]
fn clear_nonblock(file: &File) -> io::Result<()> {
    let flags = fcntl_getfl(file).map_err(io::Error::from)?;
    if flags.contains(OFlags::NONBLOCK) {
        fcntl_setfl(file, flags.difference(OFlags::NONBLOCK)).map_err(io::Error::from)?;
    }
    Ok(())
}

#[cfg(unix)]
fn open_root_dir(canonical_root: &Path) -> Result<LocalDirHandle, ConfinedFsError> {
    open(canonical_root, DIR_OFLAGS, Mode::empty()).map_err(|err| match err {
        Errno::NOENT => ConfinedFsError::NotFound,
        Errno::LOOP => ConfinedFsError::Escaped(SYMLINK_FORBIDDEN_MSG),
        Errno::NOTDIR => match std::fs::symlink_metadata(canonical_root) {
            Ok(meta) if meta.file_type().is_symlink() => {
                ConfinedFsError::Escaped(SYMLINK_FORBIDDEN_MSG)
            }
            Ok(_) => ConfinedFsError::NotADirectory,
            Err(e) if e.kind() == io::ErrorKind::NotFound => ConfinedFsError::NotFound,
            Err(e) => ConfinedFsError::Io(e),
        },
        other => ConfinedFsError::Io(other.into()),
    })
}

#[cfg(not(unix))]
fn open_root_dir(canonical_root: &Path) -> Result<LocalDirHandle, ConfinedFsError> {
    let meta = std::fs::symlink_metadata(canonical_root).map_err(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            ConfinedFsError::NotFound
        } else {
            ConfinedFsError::Io(err)
        }
    })?;
    if meta.file_type().is_symlink() {
        return Err(ConfinedFsError::Escaped(SYMLINK_FORBIDDEN_MSG));
    }
    if !meta.is_dir() {
        return Err(ConfinedFsError::NotADirectory);
    }
    Ok(canonical_root.to_path_buf())
}

#[cfg(unix)]
fn walk_dir(
    mut current: LocalDirHandle,
    segments: &[String],
    create: bool,
) -> Result<LocalDirHandle, ConfinedFsError> {
    let dir_mode = Mode::RWXU | Mode::RGRP | Mode::XGRP | Mode::ROTH | Mode::XOTH;
    for seg in segments {
        let name = OsStr::new(seg);
        current = match openat(&current, name, DIR_OFLAGS, Mode::empty()) {
            Ok(next) => next,
            Err(Errno::NOENT) if create => {
                match mkdirat(&current, name, dir_mode) {
                    Ok(()) | Err(Errno::EXIST) => {}
                    Err(err) => return Err(classify_dir_open_err(&current, name, err)),
                }
                openat(&current, name, DIR_OFLAGS, Mode::empty())
                    .map_err(|err| classify_dir_open_err(&current, name, err))?
            }
            Err(err) => return Err(classify_dir_open_err(&current, name, err)),
        };
    }
    Ok(current)
}

#[cfg(not(unix))]
fn walk_dir(
    mut current: LocalDirHandle,
    segments: &[String],
    create: bool,
) -> Result<LocalDirHandle, ConfinedFsError> {
    for seg in segments {
        current.push(seg);
        match std::fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(ConfinedFsError::Escaped(SYMLINK_FORBIDDEN_MSG));
            }
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return Err(ConfinedFsError::NotADirectory),
            Err(err) if err.kind() == io::ErrorKind::NotFound && create => {
                match std::fs::create_dir(&current) {
                    Ok(()) => {}
                    Err(create_err) if create_err.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(create_err) => return Err(ConfinedFsError::Io(create_err)),
                }
                let meta = std::fs::symlink_metadata(&current).map_err(ConfinedFsError::Io)?;
                if meta.file_type().is_symlink() {
                    return Err(ConfinedFsError::Escaped(SYMLINK_FORBIDDEN_MSG));
                }
                if !meta.is_dir() {
                    return Err(ConfinedFsError::NotADirectory);
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Err(ConfinedFsError::NotFound);
            }
            Err(err) => return Err(ConfinedFsError::Io(err)),
        }
    }
    Ok(current)
}

#[cfg(unix)]
fn open_child_dir(
    parent: &LocalDirHandle,
    name: &OsStr,
) -> Result<LocalDirHandle, ConfinedFsError> {
    openat(parent, name, DIR_OFLAGS, Mode::empty())
        .map_err(|err| classify_dir_open_err(parent, name, err))
}

#[cfg(not(unix))]
fn open_child_dir(
    parent: &LocalDirHandle,
    name: &OsStr,
) -> Result<LocalDirHandle, ConfinedFsError> {
    let child = parent.join(name);
    open_root_dir(&child)
}

#[cfg(unix)]
fn inspect_entry_kind(
    dir: &LocalDirHandle,
    name: &OsStr,
) -> Result<(ConfinedEntryKind, Option<u64>), ConfinedFsError> {
    let st = statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)
        .map_err(|err| classify_file_open_err(dir, name, err))?;
    match FileType::from_raw_mode(st.st_mode) {
        FileType::Directory => Ok((ConfinedEntryKind::Directory, None)),
        FileType::RegularFile => Ok((
            ConfinedEntryKind::RegularFile,
            u64::try_from(st.st_size).ok(),
        )),
        FileType::Symlink => Err(ConfinedFsError::Escaped(SYMLINK_FORBIDDEN_MSG)),
        _ => Err(ConfinedFsError::Escaped(NON_REGULAR_FILE_MSG)),
    }
}

#[cfg(not(unix))]
fn inspect_entry_kind(
    dir: &LocalDirHandle,
    name: &OsStr,
) -> Result<(ConfinedEntryKind, Option<u64>), ConfinedFsError> {
    let meta = std::fs::symlink_metadata(dir.join(name)).map_err(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            ConfinedFsError::NotFound
        } else {
            ConfinedFsError::Io(err)
        }
    })?;
    if meta.file_type().is_symlink() {
        return Err(ConfinedFsError::Escaped(SYMLINK_FORBIDDEN_MSG));
    }
    if meta.is_dir() {
        Ok((ConfinedEntryKind::Directory, None))
    } else if meta.is_file() {
        Ok((ConfinedEntryKind::RegularFile, Some(meta.len())))
    } else {
        Err(ConfinedFsError::Escaped(NON_REGULAR_FILE_MSG))
    }
}

#[cfg(unix)]
fn open_regular_file_for_read_in_dir(
    dir: &LocalDirHandle,
    name: &OsStr,
) -> Result<(File, std::fs::Metadata), ConfinedFsError> {
    match inspect_entry_kind(dir, name)? {
        (ConfinedEntryKind::RegularFile, _) => {}
        (ConfinedEntryKind::Directory, _) => return Err(ConfinedFsError::IsADirectory),
    }
    let fd = openat(
        dir,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|err| classify_file_open_err(dir, name, err))?;
    let file = File::from(fd);
    let meta = file.metadata().map_err(ConfinedFsError::Io)?;
    if meta.is_dir() {
        return Err(ConfinedFsError::IsADirectory);
    }
    if !meta.is_file() {
        return Err(ConfinedFsError::Escaped(NON_REGULAR_FILE_MSG));
    }
    clear_nonblock(&file).map_err(ConfinedFsError::Io)?;
    Ok((file, meta))
}

#[cfg(not(unix))]
fn open_regular_file_for_read_in_dir(
    dir: &LocalDirHandle,
    name: &OsStr,
) -> Result<(File, std::fs::Metadata), ConfinedFsError> {
    match inspect_entry_kind(dir, name)? {
        (ConfinedEntryKind::RegularFile, _) => {}
        (ConfinedEntryKind::Directory, _) => return Err(ConfinedFsError::IsADirectory),
    }
    let file = File::open(dir.join(name)).map_err(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            ConfinedFsError::NotFound
        } else {
            ConfinedFsError::Io(err)
        }
    })?;
    let meta = file.metadata().map_err(ConfinedFsError::Io)?;
    if meta.is_dir() {
        return Err(ConfinedFsError::IsADirectory);
    }
    if !meta.is_file() {
        return Err(ConfinedFsError::Escaped(NON_REGULAR_FILE_MSG));
    }
    Ok((file, meta))
}

#[cfg(unix)]
fn write_regular_file_in_dir(
    dir: &LocalDirHandle,
    name: &OsStr,
    bytes: &[u8],
) -> Result<(), ConfinedFsError> {
    match inspect_entry_kind(dir, name) {
        Ok((ConfinedEntryKind::RegularFile, _)) | Err(ConfinedFsError::NotFound) => {}
        Ok((ConfinedEntryKind::Directory, _)) => return Err(ConfinedFsError::IsADirectory),
        Err(err) => return Err(err),
    }
    let file_mode = Mode::RUSR | Mode::WUSR | Mode::RGRP | Mode::ROTH;
    let fd = openat(
        dir,
        name,
        OFlags::WRONLY | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        file_mode,
    )
    .map_err(|err| classify_file_open_err(dir, name, err))?;
    let mut file = File::from(fd);
    let meta = file.metadata().map_err(ConfinedFsError::Io)?;
    if meta.is_dir() {
        return Err(ConfinedFsError::IsADirectory);
    }
    if !meta.is_file() {
        return Err(ConfinedFsError::Escaped(NON_REGULAR_FILE_MSG));
    }
    clear_nonblock(&file).map_err(ConfinedFsError::Io)?;
    file.set_len(0).map_err(ConfinedFsError::Io)?;
    file.write_all(bytes).map_err(ConfinedFsError::Io)?;
    Ok(())
}

#[cfg(not(unix))]
fn write_regular_file_in_dir(
    dir: &LocalDirHandle,
    name: &OsStr,
    bytes: &[u8],
) -> Result<(), ConfinedFsError> {
    let target = dir.join(name);
    let mut file = match inspect_entry_kind(dir, name) {
        Err(ConfinedFsError::NotFound) => {
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&target)
            {
                Ok(f) => f,
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                    match inspect_entry_kind(dir, name)? {
                        (ConfinedEntryKind::RegularFile, _) => {}
                        (ConfinedEntryKind::Directory, _) => {
                            return Err(ConfinedFsError::IsADirectory);
                        }
                    }
                    OpenOptions::new()
                        .write(true)
                        .open(&target)
                        .map_err(ConfinedFsError::Io)?
                }
                Err(err) => return Err(ConfinedFsError::Io(err)),
            }
        }
        Ok((ConfinedEntryKind::RegularFile, _)) => OpenOptions::new()
            .write(true)
            .open(&target)
            .map_err(ConfinedFsError::Io)?,
        Ok((ConfinedEntryKind::Directory, _)) => return Err(ConfinedFsError::IsADirectory),
        Err(err) => return Err(err),
    };
    let meta = file.metadata().map_err(ConfinedFsError::Io)?;
    if meta.is_dir() {
        return Err(ConfinedFsError::IsADirectory);
    }
    if !meta.is_file() {
        return Err(ConfinedFsError::Escaped(NON_REGULAR_FILE_MSG));
    }
    file.set_len(0).map_err(ConfinedFsError::Io)?;
    file.write_all(bytes).map_err(ConfinedFsError::Io)?;
    Ok(())
}

#[cfg(unix)]
fn read_dir_entry_names(dir: &LocalDirHandle) -> Result<Vec<OsString>, ConfinedFsError> {
    let mut names = Vec::new();
    let mut iter = Dir::read_from(dir).map_err(|err| ConfinedFsError::Io(err.into()))?;
    while let Some(entry) = iter.read() {
        let entry = entry.map_err(|err| ConfinedFsError::Io(err.into()))?;
        let raw = entry.file_name().to_bytes();
        if matches!(raw, b"." | b"..") {
            continue;
        }
        names.push(OsStr::from_bytes(raw).to_os_string());
    }
    Ok(names)
}

#[cfg(not(unix))]
fn read_dir_entry_names(dir: &LocalDirHandle) -> Result<Vec<OsString>, ConfinedFsError> {
    let mut names = Vec::new();
    for entry in std::fs::read_dir(dir).map_err(ConfinedFsError::Io)? {
        let entry = entry.map_err(ConfinedFsError::Io)?;
        names.push(entry.file_name());
    }
    Ok(names)
}

fn list_confined_dir(
    root: LocalMountRoot,
    segments: &[String],
    needle: Option<&str>,
    limit: usize,
) -> Result<Vec<(String, bool, Option<u64>)>, ConfinedFsError> {
    let dir = walk_dir(root.dir, segments, false)?;
    let mut out = Vec::new();
    for raw_name in read_dir_entry_names(&dir)? {
        let fname = raw_name.to_string_lossy().into_owned();
        if let Some(q) = needle {
            if !fname.to_lowercase().contains(q) {
                continue;
            }
        }
        let Ok((kind, size_bytes)) = inspect_entry_kind(&dir, &raw_name) else {
            // Skip symlinks, special files, and concurrently removed entries.
            continue;
        };
        let is_folder = matches!(kind, ConfinedEntryKind::Directory);
        out.push((fname, is_folder, size_bytes));
        if out.len() >= limit {
            break;
        }
    }
    Ok(out)
}

fn list_regular_children(dir: &LocalDirHandle) -> Result<Vec<(String, OsString)>, ConfinedFsError> {
    let mut children = Vec::new();
    for raw_name in read_dir_entry_names(dir)? {
        let fname = raw_name.to_string_lossy().into_owned();
        if fname.starts_with('.') {
            continue;
        }
        if matches!(
            inspect_entry_kind(dir, &raw_name),
            Ok((ConfinedEntryKind::RegularFile, _))
        ) {
            children.push((fname, raw_name));
        }
    }
    children.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(children)
}

fn read_preview_from_reader<R: Read>(
    reader: R,
    stat_len: u64,
    max_bytes: usize,
) -> io::Result<FilePreviewBytes> {
    let probe_limit = (max_bytes as u64).saturating_add(1);
    let cap = stat_len.min(probe_limit) as usize;
    let mut bytes = Vec::with_capacity(cap);
    reader.take(probe_limit).read_to_end(&mut bytes)?;
    let read_more = bytes.len() > max_bytes;
    let size_bytes = stat_len.max(bytes.len() as u64);
    let truncated = read_more || stat_len > max_bytes as u64;
    bytes.truncate(max_bytes);
    Ok(FilePreviewBytes {
        bytes,
        size_bytes,
        truncated,
    })
}

fn read_confined_file_preview(
    root: LocalMountRoot,
    segments: &[String],
    max_bytes: usize,
) -> Result<FilePreviewBytes, ConfinedFsError> {
    let Some((leaf, parent_segs)) = segments.split_last() else {
        return Err(ConfinedFsError::IsADirectory);
    };
    let parent = walk_dir(root.dir, parent_segs, false)?;
    let (file, meta) = open_regular_file_for_read_in_dir(&parent, OsStr::new(leaf))?;
    read_preview_from_reader(file, meta.len(), max_bytes).map_err(ConfinedFsError::Io)
}

fn mkdir_confined(root: LocalMountRoot, segments: &[String]) -> Result<(), ConfinedFsError> {
    let _ = walk_dir(root.dir, segments, true)?;
    Ok(())
}

fn write_confined_file(
    root: LocalMountRoot,
    segments: &[String],
    bytes: &[u8],
) -> Result<(), ConfinedFsError> {
    let Some((leaf, parent_segs)) = segments.split_last() else {
        return Err(ConfinedFsError::IsADirectory);
    };
    let parent = walk_dir(root.dir, parent_segs, true)?;
    write_regular_file_in_dir(&parent, OsStr::new(leaf), bytes)
}

fn read_file_within_ceiling(
    file: File,
    stat_len: u64,
    max_bytes: usize,
) -> Result<Vec<u8>, BoundedImportReadError> {
    let ceiling = max_bytes as u64;
    if stat_len > ceiling {
        return Err(BoundedImportReadError::TooLarge);
    }
    let mut bytes = Vec::with_capacity(stat_len as usize);
    file.take(ceiling.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|err| BoundedImportReadError::Fs(ConfinedFsError::Io(err)))?;
    if bytes.len() > max_bytes {
        return Err(BoundedImportReadError::TooLarge);
    }
    Ok(bytes)
}

fn read_confined_child_for_import(
    dir: &LocalDirHandle,
    name: &OsStr,
    max_bytes: usize,
) -> Result<Vec<u8>, BoundedImportReadError> {
    let (file, meta) =
        open_regular_file_for_read_in_dir(dir, name).map_err(BoundedImportReadError::Fs)?;
    read_file_within_ceiling(file, meta.len(), max_bytes)
}

fn open_confined_import_target(
    root: LocalMountRoot,
    segments: &[String],
    explicit_name: Option<String>,
    max_bytes: usize,
) -> Result<ConfinedImportTarget, ConfinedFsError> {
    let Some((leaf, parent_segs)) = segments.split_last() else {
        let dir = Arc::new(root.dir);
        let children = list_regular_children(&dir)?;
        return Ok(ConfinedImportTarget::Dir { dir, children });
    };
    let parent = walk_dir(root.dir, parent_segs, false)?;
    let leaf_os = OsStr::new(leaf);
    match inspect_entry_kind(&parent, leaf_os)? {
        (ConfinedEntryKind::Directory, _) => {
            let dir = Arc::new(open_child_dir(&parent, leaf_os)?);
            let children = list_regular_children(&dir)?;
            Ok(ConfinedImportTarget::Dir { dir, children })
        }
        (ConfinedEntryKind::RegularFile, _) => {
            let raw_name = explicit_name.as_deref().unwrap_or(leaf.as_str());
            let display_name = sanitize_knowledge_display_name(raw_name);
            if !is_supported_knowledge_filename(&display_name) {
                return Ok(ConfinedImportTarget::Unsupported { display_name });
            }
            match read_confined_child_for_import(&parent, leaf_os, max_bytes) {
                Ok(bytes) => Ok(ConfinedImportTarget::File {
                    display_name,
                    bytes,
                }),
                Err(BoundedImportReadError::TooLarge) => Ok(ConfinedImportTarget::TooLarge),
                Err(BoundedImportReadError::Fs(err)) => Err(err),
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ResolvedMountPath {
    Existing(PathBuf),
    Missing,
}

fn resolve_allowed_mount_path_blocking(
    expanded: &Path,
    protected_dirs: &[(&'static str, PathBuf)],
    tenant_scope: Option<&Path>,
) -> Result<ResolvedMountPath, (StatusCode, &'static str, String)> {
    let scope_err = || {
        if tenant_scope.is_some() {
            (
                StatusCode::FORBIDDEN,
                "mount_forbidden_multitenant",
                MOUNT_FORBIDDEN_MULTITENANT_MSG.to_owned(),
            )
        } else {
            (
                StatusCode::FORBIDDEN,
                "mount_forbidden",
                MOUNT_FORBIDDEN_MSG.to_owned(),
            )
        }
    };
    let (policy_root, exists) = match std::fs::canonicalize(expanded) {
        Ok(canonical) => (canonical, true),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let resolved = canonicalize_for_policy(expanded).map_err(|_| scope_err())?;
            (resolved, false)
        }
        Err(_) => return Err(scope_err()),
    };
    // Enforce tenant confinement before server-directory boundaries so a
    // multi-tenant caller receives an identical forbidden response for every
    // path outside `<TOFU_TENANT_MOUNTS_ROOT>/<tenant_id>/u<owner>`.
    if let Some(scoped_root) = tenant_scope {
        let canonical_tenant_root = std::fs::canonicalize(scoped_root).map_err(|_| scope_err())?;
        if !policy_root.starts_with(&canonical_tenant_root) {
            return Err(scope_err());
        }
    }
    for (_label, protected_raw) in protected_dirs {
        let protected = canonicalize_for_policy(protected_raw).map_err(|_| {
            (
                StatusCode::FORBIDDEN,
                "mount_forbidden",
                MOUNT_FORBIDDEN_MSG.to_owned(),
            )
        })?;
        if policy_root.starts_with(&protected) || protected.starts_with(&policy_root) {
            return Err((
                StatusCode::FORBIDDEN,
                "mount_forbidden",
                MOUNT_FORBIDDEN_MSG.to_owned(),
            ));
        }
    }
    Ok(if exists {
        ResolvedMountPath::Existing(policy_root)
    } else {
        ResolvedMountPath::Missing
    })
}

fn open_mount_root_blocking(
    expanded: &Path,
    raw_mount: &str,
    protected_dirs: &[(&'static str, PathBuf)],
    tenant_scope: Option<&Path>,
) -> Result<LocalMountRoot, (StatusCode, &'static str, String)> {
    let canonical_root =
        match resolve_allowed_mount_path_blocking(expanded, protected_dirs, tenant_scope)? {
            ResolvedMountPath::Existing(path) => path,
            ResolvedMountPath::Missing => {
                return Err((
                    StatusCode::BAD_GATEWAY,
                    "mount_unavailable",
                    format!("Mounted directory '{raw_mount}' is unreachable."),
                ));
            }
        };
    let dir = open_root_dir(&canonical_root).map_err(|err| match err {
        ConfinedFsError::NotADirectory => (
            StatusCode::BAD_GATEWAY,
            "mount_not_dir",
            format!("Mount path '{raw_mount}' is not a directory."),
        ),
        ConfinedFsError::Escaped(msg) => (StatusCode::FORBIDDEN, "mount_forbidden", msg.into()),
        ConfinedFsError::NotFound | ConfinedFsError::IsADirectory => (
            StatusCode::BAD_GATEWAY,
            "mount_unavailable",
            format!("Mounted directory '{raw_mount}' is unreachable."),
        ),
        ConfinedFsError::Io(io_err) => (
            StatusCode::BAD_GATEWAY,
            "mount_unavailable",
            format!("Mounted directory '{raw_mount}' is unreachable: {io_err}"),
        ),
    })?;
    Ok(LocalMountRoot { dir })
}

async fn open_local_mount_path(
    routes: &NativeRoutes,
    principal: Option<&AuthContext>,
    owner: i64,
    mount_path: &str,
) -> Result<LocalMountRoot, (StatusCode, &'static str, String)> {
    let raw_mount = mount_path.trim();
    if raw_mount.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            "mount_path_missing",
            "This resource has no local mount_path or native cloud driver configured.".into(),
        ));
    }
    let expanded = expand_tilde(raw_mount);
    let raw_mount_owned = raw_mount.to_owned();
    let protected_dirs = vec![
        ("configuration", routes.config_dir()),
        ("data", routes.data_dir()),
        ("log", routes.logs_dir()),
        ("uploads", routes.uploads_dir()),
    ];
    // Enterprise multi-tenant isolation (default-deny): host-local workstation
    // paths are permitted only for single-tenant personal requests unless the
    // deployment explicitly configures `TOFU_TENANT_MOUNTS_ROOT` and confines
    // the mount within `<TOFU_TENANT_MOUNTS_ROOT>/<tenant_id>/u<owner>`.
    let tenant_scope = if let Some(tenant_id) = principal
        .and_then(|ctx| ctx.tenant_id.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let valid_tenant = !tenant_id.contains('/')
            && !tenant_id.contains('\\')
            && tenant_id != "."
            && tenant_id != ".."
            && tenant_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
        if !valid_tenant {
            return Err((
                StatusCode::FORBIDDEN,
                "mount_forbidden",
                "Invalid tenant scope for local filesystem mount.".into(),
            ));
        }
        let Some(base_root) = std::env::var("TOFU_TENANT_MOUNTS_ROOT")
            .ok()
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
        else {
            return Err((
                StatusCode::FORBIDDEN,
                "mount_forbidden_multitenant",
                "Host-local filesystem mounts are disabled in multi-tenant deployments unless confined under TOFU_TENANT_MOUNTS_ROOT."
                    .into(),
            ));
        };
        Some(
            PathBuf::from(base_root)
                .join(tenant_id)
                .join(format!("u{owner}")),
        )
    } else {
        None
    };
    crate::spawn_blocking(move || {
        open_mount_root_blocking(
            &expanded,
            &raw_mount_owned,
            &protected_dirs,
            tenant_scope.as_deref(),
        )
    })
    .await
    .map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "Mounted filesystem worker stopped unexpectedly.".into(),
        )
    })?
}

async fn open_local_mount_root(
    routes: &NativeRoutes,
    principal: Option<&AuthContext>,
    owner: i64,
    record: &CustomResourceRecord,
) -> Result<LocalMountRoot, (StatusCode, &'static str, String)> {
    open_local_mount_path(
        routes,
        principal,
        owner,
        record.mount_path.as_deref().unwrap_or(""),
    )
    .await
}

/// Validate a caller-supplied local `mount_path` against protected server
/// directories (`config_dir`, `data_dir`, `logs_dir`, `uploads_dir`) and
/// `TOFU_TENANT_MOUNTS_ROOT` confinement via the shared `open_local_mount_path`
/// boundary. Allows registering an allowed path that is not currently mounted
/// while rejecting every policy violation with `403`.
pub(super) async fn validate_local_mount_path(
    routes: &NativeRoutes,
    principal: Option<&AuthContext>,
    owner: i64,
    mount_path: &str,
) -> Result<(), (StatusCode, &'static str, String)> {
    match open_local_mount_path(routes, principal, owner, mount_path).await {
        Ok(_) | Err((StatusCode::BAD_GATEWAY, "mount_unavailable" | "mount_not_dir", _)) => Ok(()),
        Err(err) => Err(err),
    }
}

/// Protocol-aware live health + account + storage quota probe for any custom resource item.
pub(super) async fn probe_custom_record(
    routes: &NativeRoutes,
    principal: Option<&AuthContext>,
    owner: i64,
    record: &CustomResourceRecord,
) -> HubProbeSnapshot {
    let started = Instant::now();
    let now_ms = now_millis();

    // 1. Native cloud drive driver probe (Baidu, Quark, Aliyun, 123Pan, AList, WebDAV, S3/OSS, OneDrive, Dropbox)
    if let Some(driver) = record.cloud_driver() {
        let needs_secret = matches!(
            driver,
            CloudDriveDriver::BaiduPan
                | CloudDriveDriver::QuarkPan
                | CloudDriveDriver::AliyunDrive
                | CloudDriveDriver::Pan123
                | CloudDriveDriver::S3Compat
                | CloudDriveDriver::OneDrive
                | CloudDriveDriver::Dropbox
        );
        if (!needs_secret || record.has_secret())
            && (driver != CloudDriveDriver::WebDav || record.endpoint.is_some())
            && (driver != CloudDriveDriver::Alist || record.endpoint.is_some())
        {
            if let Some(transport_arc) = routes.cloud_drive_transport() {
                let bound = OwnerBoundTransport {
                    owner: owner as u64,
                    inner: transport_arc,
                };
                let cfg = build_drive_config(routes, owner, record, driver).await;
                let elapsed = || Some(started.elapsed().as_millis() as u64);
                return match cloud_drive::probe(&cfg, &bound, now_secs_i64()).await {
                    Ok(quota) => HubProbeSnapshot {
                        status: HubHealthStatus::Online,
                        probed_at_ms: now_ms,
                        latency_ms: elapsed(),
                        http_status: quota.http_status.or(Some(200)),
                        detail: quota
                            .detail
                            .or_else(|| Some(format!("{} connected", driver.display_name()))),
                        account_label: quota.account_label,
                        storage_used_bytes: quota.used_bytes,
                        storage_total_bytes: quota.total_bytes,
                        remote_drive_id: quota.drive_id,
                    },
                    Err(CloudDriveError::Auth(msg)) => HubProbeSnapshot {
                        status: HubHealthStatus::Attention,
                        probed_at_ms: now_ms,
                        latency_ms: elapsed(),
                        http_status: Some(401),
                        detail: Some(msg),
                        account_label: None,
                        storage_used_bytes: None,
                        storage_total_bytes: None,
                        remote_drive_id: None,
                    },
                    Err(CloudDriveError::Upstream { status, message }) => HubProbeSnapshot {
                        status: if status.is_some() {
                            HubHealthStatus::Degraded
                        } else {
                            HubHealthStatus::Offline
                        },
                        probed_at_ms: now_ms,
                        latency_ms: elapsed(),
                        http_status: status,
                        detail: Some(message),
                        account_label: None,
                        storage_used_bytes: None,
                        storage_total_bytes: None,
                        remote_drive_id: None,
                    },
                    Err(other) => HubProbeSnapshot {
                        status: HubHealthStatus::Degraded,
                        probed_at_ms: now_ms,
                        latency_ms: elapsed(),
                        http_status: None,
                        detail: Some(other.to_string()),
                        account_label: None,
                        storage_used_bytes: None,
                        storage_total_bytes: None,
                        remote_drive_id: None,
                    },
                };
            }
        }
    }

    // 2. Local / LAN OpenAI-compatible inference server probe (discovers live model count!)
    if record.subtype == "local_llm_serve" {
        if let Some(ep) = record.endpoint.as_deref().filter(|e| is_http_probeable(e)) {
            if let Some(transport_arc) = routes.cloud_drive_transport() {
                let models_url = if ep.ends_with("/models") {
                    ep.to_owned()
                } else {
                    format!("{}/models", ep.trim_end_matches('/'))
                };
                let mut req = HttpRequest::get(models_url);
                if let Some(secret) = unseal_item_secret(routes, owner, record).await {
                    req = req.with_header("authorization", format!("Bearer {}", secret.trim()));
                }
                if let Ok(rep) = transport_arc.send(owner as u64, req).await {
                    let ms = started.elapsed().as_millis() as u64;
                    if rep.is_success() {
                        let count = rep
                            .json()
                            .get("data")
                            .and_then(Value::as_array)
                            .map(Vec::len)
                            .unwrap_or(0);
                        return HubProbeSnapshot {
                            status: HubHealthStatus::Online,
                            probed_at_ms: now_ms,
                            latency_ms: Some(ms),
                            http_status: Some(rep.status),
                            detail: Some(if count > 0 {
                                format!("OpenAI API online · {count} model(s) loaded")
                            } else {
                                format!("HTTP {}", rep.status)
                            }),
                            account_label: (count > 0).then(|| format!("{count} models")),
                            storage_used_bytes: None,
                            storage_total_bytes: None,
                            remote_drive_id: None,
                        };
                    }
                }
            }
        }
    }

    // 3. Generic HTTP(S) endpoint probe (authenticated via sealed Bearer secret when present)
    if let Some(endpoint) = record.endpoint.as_deref().filter(|e| is_http_probeable(e)) {
        if let Some(transport_arc) = routes.cloud_drive_transport() {
            let mut req = HttpRequest::get(endpoint);
            if let Some(secret) = unseal_item_secret(routes, owner, record).await {
                let trimmed = secret.trim();
                let auth_val = if trimmed.starts_with("Bearer ") || trimmed.starts_with("Basic ") {
                    trimmed.to_owned()
                } else if record.subtype == "notion" {
                    req = req.with_header("notion-version", "2022-06-28");
                    format!("Bearer {trimmed}")
                } else if record.subtype == "zotero_library" {
                    req = req.with_header("zotero-api-key", trimmed);
                    String::new()
                } else {
                    format!("Bearer {trimmed}")
                };
                if !auth_val.is_empty() {
                    req = req.with_header("authorization", auth_val);
                }
            }
            match transport_arc.send(owner as u64, req).await {
                Ok(rep) => {
                    let status = if (200..400).contains(&rep.status) {
                        HubHealthStatus::Online
                    } else if rep.status == 401 || rep.status == 403 {
                        HubHealthStatus::Attention
                    } else {
                        HubHealthStatus::Degraded
                    };
                    return HubProbeSnapshot {
                        status,
                        probed_at_ms: now_ms,
                        latency_ms: Some(started.elapsed().as_millis() as u64),
                        http_status: Some(rep.status),
                        detail: Some(format!("HTTP {}", rep.status)),
                        account_label: None,
                        storage_used_bytes: None,
                        storage_total_bytes: None,
                        remote_drive_id: None,
                    };
                }
                Err(_) => {
                    // Fall through to resource_endpoint_probe if attached (e.g. test fixtures).
                }
            }
        }
        if let Some(probe_port) = &routes.resource_endpoint_probe {
            return match probe_port.status(owner as u64, endpoint).await {
                Ok(code) => {
                    let status = if code.is_success() || code.is_redirection() {
                        HubHealthStatus::Online
                    } else if code == StatusCode::UNAUTHORIZED || code == StatusCode::FORBIDDEN {
                        HubHealthStatus::Attention
                    } else {
                        HubHealthStatus::Degraded
                    };
                    HubProbeSnapshot {
                        status,
                        probed_at_ms: now_ms,
                        latency_ms: Some(started.elapsed().as_millis() as u64),
                        http_status: Some(code.as_u16()),
                        detail: Some(format!("HTTP {}", code.as_u16())),
                        account_label: None,
                        storage_used_bytes: None,
                        storage_total_bytes: None,
                        remote_drive_id: None,
                    }
                }
                Err(_) => HubProbeSnapshot {
                    status: HubHealthStatus::Offline,
                    probed_at_ms: now_ms,
                    latency_ms: Some(started.elapsed().as_millis() as u64),
                    http_status: None,
                    detail: Some("Endpoint unreachable via Home network".into()),
                    account_label: None,
                    storage_used_bytes: None,
                    storage_total_bytes: None,
                    remote_drive_id: None,
                },
            };
        }
        return HubProbeSnapshot {
            status: HubHealthStatus::Ready,
            probed_at_ms: now_ms,
            latency_ms: None,
            http_status: None,
            detail: Some("HTTP endpoint probe port unavailable on this host".into()),
            account_label: None,
            storage_used_bytes: None,
            storage_total_bytes: None,
            remote_drive_id: None,
        };
    }

    // 4. Local mounted directory reachability + disk capacity stats
    if record
        .mount_path
        .as_deref()
        .map(str::trim)
        .is_some_and(|s| !s.is_empty())
    {
        return match open_local_mount_root(routes, principal, owner, record).await {
            Ok(root) => {
                let (used, total) = crate::spawn_blocking(move || stat_disk_bytes(&root.dir))
                    .await
                    .ok()
                    .flatten()
                    .map(|(u, t)| (Some(u), Some(t)))
                    .unwrap_or((None, None));
                HubProbeSnapshot {
                    status: HubHealthStatus::Online,
                    probed_at_ms: now_ms,
                    latency_ms: Some(started.elapsed().as_millis() as u64),
                    http_status: None,
                    detail: Some("Mounted directory reachable".into()),
                    account_label: None,
                    storage_used_bytes: used,
                    storage_total_bytes: total,
                    remote_drive_id: None,
                }
            }
            Err((StatusCode::FORBIDDEN, _, _)) => HubProbeSnapshot {
                status: HubHealthStatus::Attention,
                probed_at_ms: now_ms,
                latency_ms: None,
                http_status: None,
                detail: Some(PROBE_MOUNT_FORBIDDEN_DETAIL.into()),
                account_label: None,
                storage_used_bytes: None,
                storage_total_bytes: None,
                remote_drive_id: None,
            },
            Err((StatusCode::BAD_GATEWAY, "mount_not_dir", _)) => HubProbeSnapshot {
                status: HubHealthStatus::Degraded,
                probed_at_ms: now_ms,
                latency_ms: Some(started.elapsed().as_millis() as u64),
                http_status: None,
                detail: Some("Mount path exists but is not a directory".into()),
                account_label: None,
                storage_used_bytes: None,
                storage_total_bytes: None,
                remote_drive_id: None,
            },
            Err(_) => HubProbeSnapshot {
                status: HubHealthStatus::Offline,
                probed_at_ms: now_ms,
                latency_ms: Some(started.elapsed().as_millis() as u64),
                http_status: None,
                detail: Some("Mount path not currently mounted or accessible".into()),
                account_label: None,
                storage_used_bytes: None,
                storage_total_bytes: None,
                remote_drive_id: None,
            },
        };
    }

    HubProbeSnapshot {
        status: HubHealthStatus::Ready,
        probed_at_ms: now_ms,
        latency_ms: None,
        http_status: None,
        detail: Some(
            "Registered logical resource (no HTTP endpoint or local mount to probe)".into(),
        ),
        account_label: None,
        storage_used_bytes: None,
        storage_total_bytes: None,
        remote_drive_id: None,
    }
}

fn cloud_err_response(
    method: &Method,
    path: &str,
    request_id: &str,
    err: CloudDriveError,
) -> Response<BoxBody> {
    match err {
        CloudDriveError::Auth(msg) => v4_problem_with_code(
            method,
            StatusCode::PRECONDITION_FAILED,
            "cloud_drive_auth_failed",
            &msg,
            path,
            request_id,
        ),
        CloudDriveError::InvalidInput(msg) | CloudDriveError::Unsupported(msg) => {
            v4_bad_request(method, &msg, path, request_id)
        }
        CloudDriveError::NotFound(msg) => v4_not_found(method, &msg, path, request_id),
        CloudDriveError::Upstream { message, .. } => v4_problem_with_code(
            method,
            StatusCode::BAD_GATEWAY,
            "cloud_drive_upstream_error",
            &message,
            path,
            request_id,
        ),
    }
}

/// `GET` / `HEAD` `/api/v4/resources/hub/items/{item_id}/files?path=&q=&limit=`
pub(super) async fn handle_files_list(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    item_id: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let owner = match super::require_admin_owner_pub(method, path, principal, request_id) {
        Ok(o) => o,
        Err(resp) => return resp,
    };
    let found = match super::get_custom_record_pub(routes, owner, item_id).await {
        Ok(f) => f,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let Some((record, _)) = found else {
        return v4_not_found(method, "Resource item not found.", path, request_id);
    };
    if !record.enabled {
        return v4_problem_with_code(
            method,
            StatusCode::PRECONDITION_FAILED,
            "resource_disabled",
            "Enable this resource before browsing files.",
            path,
            request_id,
        );
    }
    if *method == Method::HEAD {
        return v4_conditional_read_response(method, headers, &json!({}), request_id);
    }

    let params: std::collections::BTreeMap<String, String> =
        parse_query_pairs(query).into_iter().collect();
    let req_path = params
        .get("path")
        .map(String::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("/");
    let search_q = params
        .get("q")
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let limit = params
        .get("limit")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(100)
        .clamp(1, 200);

    // Prefer native remote protocol when configured with driver & transport; fall back to local mount_path.
    if let Some(driver) = record.cloud_driver() {
        let can_use_native = match driver {
            CloudDriveDriver::BaiduPan
            | CloudDriveDriver::QuarkPan
            | CloudDriveDriver::AliyunDrive
            | CloudDriveDriver::Pan123
            | CloudDriveDriver::OneDrive
            | CloudDriveDriver::Dropbox => record.has_secret(),
            CloudDriveDriver::Alist | CloudDriveDriver::WebDav => record.endpoint.is_some(),
            CloudDriveDriver::S3Compat => {
                record.has_secret() && record.endpoint.as_deref().is_some_and(is_http_probeable)
            }
        };
        if can_use_native {
            let Some(transport_arc) = routes.cloud_drive_transport() else {
                return v4_problem_with_code(
                    method,
                    StatusCode::SERVICE_UNAVAILABLE,
                    "cloud_drive_transport_unavailable",
                    "Cloud drive network transport is unavailable on this host.",
                    path,
                    request_id,
                );
            };
            let bound = OwnerBoundTransport {
                owner: owner as u64,
                inner: transport_arc,
            };
            let cfg = build_drive_config(routes, owner, &record, driver).await;
            let res = if let Some(q) = search_q {
                cloud_drive::search(&cfg, &bound, q, limit, now_secs_i64()).await
            } else {
                cloud_drive::list(&cfg, &bound, req_path, limit, now_secs_i64()).await
            };
            return match res {
                Ok(files) => v4_conditional_read_response(
                    method,
                    headers,
                    &json!({
                        "item_id": record.id,
                        "name": record.name,
                        "driver": driver.as_str(),
                        "path": req_path,
                        "query": search_q.unwrap_or(""),
                        "writable": record.access_mode != Some(HubAccessMode::ReadOnly),
                        "files": files,
                    }),
                    request_id,
                ),
                Err(err) => cloud_err_response(method, path, request_id, err),
            };
        }
    }

    // Local mounted directory fallback (tenant-confined when multi-tenant).
    let root = match open_local_mount_root(routes, principal, owner, &record).await {
        Ok(r) => r,
        Err((status, code, msg)) => {
            return v4_problem_with_code(method, status, code, &msg, path, request_id);
        }
    };
    let segments = match parse_confined_segments(req_path) {
        Ok(s) => s,
        Err(msg) => return v4_bad_request(method, msg, path, request_id),
    };
    let needle = search_q.map(str::to_lowercase);
    let raw_entries = match crate::spawn_blocking(move || {
        list_confined_dir(root, &segments, needle.as_deref(), limit)
    })
    .await
    {
        Ok(Ok(entries)) => entries,
        Ok(Err(ConfinedFsError::Escaped(msg))) => {
            return v4_forbidden(method, msg, path, request_id);
        }
        Ok(Err(
            ConfinedFsError::NotFound
            | ConfinedFsError::NotADirectory
            | ConfinedFsError::IsADirectory,
        )) => {
            return v4_bad_request(method, "Target path is not a directory.", path, request_id);
        }
        Ok(Err(ConfinedFsError::Io(err))) => {
            return v4_problem_with_code(
                method,
                StatusCode::BAD_GATEWAY,
                "mount_read_failed",
                &format!("Failed to list mounted directory: {err}"),
                path,
                request_id,
            );
        }
        Err(_) => {
            return v4_internal_error(
                method,
                "Mounted filesystem worker stopped unexpectedly.",
                path,
                request_id,
            );
        }
    };

    let mut files: Vec<CloudDriveEntry> = raw_entries
        .into_iter()
        .map(|(fname, is_folder, size_bytes)| {
            let rel_path = if req_path == "/" || req_path == "." {
                format!("/{fname}")
            } else {
                format!("{}/{fname}", req_path.trim_end_matches('/'))
            };
            CloudDriveEntry {
                id: rel_path.clone(),
                name: fname,
                path: rel_path,
                is_folder,
                size_bytes,
                mime_type: None,
                modified_time: None,
                web_view_link: None,
            }
        })
        .collect();
    files.sort_by(|a, b| {
        b.is_folder
            .cmp(&a.is_folder)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    v4_conditional_read_response(
        method,
        headers,
        &json!({
            "item_id": record.id,
            "name": record.name,
            "driver": "local_mount",
            "path": req_path,
            "query": search_q.unwrap_or(""),
            "writable": record.access_mode != Some(HubAccessMode::ReadOnly),
            "files": files,
        }),
        request_id,
    )
}

/// `POST /api/v4/resources/hub/items/{item_id}/files/read`
pub(super) async fn handle_files_read(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    item_id: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let owner = match super::require_admin_owner_pub(method, path, principal, request_id) {
        Ok(o) => o,
        Err(resp) => return resp,
    };
    let parsed = match parse_json_body(
        body,
        headers,
        true,
        true,
        Some(&["path", "file_id", "max_bytes"]),
    ) {
        Ok(m) => m,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let found = match super::get_custom_record_pub(routes, owner, item_id).await {
        Ok(f) => f,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let Some((record, _)) = found else {
        return v4_not_found(method, "Resource item not found.", path, request_id);
    };
    let req_path = parsed
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let file_id = parsed
        .get("file_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if req_path.is_empty() && file_id.is_none() {
        return v4_bad_request(method, "path or file_id is required.", path, request_id);
    }
    let max_bytes = parsed
        .get("max_bytes")
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(DEFAULT_PREVIEW_BYTES)
        .clamp(1, MAX_PREVIEW_BYTES);

    if let Some(driver) = record.cloud_driver() {
        let can_use_native = match driver {
            CloudDriveDriver::BaiduPan
            | CloudDriveDriver::QuarkPan
            | CloudDriveDriver::AliyunDrive
            | CloudDriveDriver::Pan123
            | CloudDriveDriver::OneDrive
            | CloudDriveDriver::Dropbox => record.has_secret(),
            CloudDriveDriver::Alist | CloudDriveDriver::WebDav => record.endpoint.is_some(),
            CloudDriveDriver::S3Compat => {
                record.has_secret() && record.endpoint.as_deref().is_some_and(is_http_probeable)
            }
        };
        if can_use_native {
            let Some(transport_arc) = routes.cloud_drive_transport() else {
                return v4_problem_with_code(
                    method,
                    StatusCode::SERVICE_UNAVAILABLE,
                    "cloud_drive_transport_unavailable",
                    "Cloud drive network transport is unavailable on this host.",
                    path,
                    request_id,
                );
            };
            let bound = OwnerBoundTransport {
                owner: owner as u64,
                inner: transport_arc,
            };
            let cfg = build_drive_config(routes, owner, &record, driver).await;
            return match cloud_drive::read(
                &cfg,
                &bound,
                if req_path.is_empty() { "/" } else { req_path },
                file_id,
                max_bytes,
                now_secs_i64(),
            )
            .await
            {
                Ok(res) => v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({
                        "file": res.entry,
                        "binary": res.binary,
                        "size_bytes": res.size_bytes,
                        "truncated": res.truncated,
                        "content": res.content,
                    }),
                    request_id,
                ),
                Err(err) => cloud_err_response(method, path, request_id, err),
            };
        }
    }

    let root = match open_local_mount_root(routes, principal, owner, &record).await {
        Ok(r) => r,
        Err((status, code, msg)) => {
            return v4_problem_with_code(method, status, code, &msg, path, request_id);
        }
    };
    let segments = match parse_confined_segments(req_path) {
        Ok(s) => s,
        Err(msg) => return v4_bad_request(method, msg, path, request_id),
    };
    let preview =
        match crate::spawn_blocking(move || read_confined_file_preview(root, &segments, max_bytes))
            .await
        {
            Ok(Ok(p)) => p,
            Ok(Err(ConfinedFsError::Escaped(msg))) => {
                return v4_forbidden(method, msg, path, request_id);
            }
            Ok(Err(
                ConfinedFsError::NotFound
                | ConfinedFsError::IsADirectory
                | ConfinedFsError::NotADirectory,
            )) => {
                return v4_not_found(
                    method,
                    "File not found in mounted directory.",
                    path,
                    request_id,
                );
            }
            Ok(Err(ConfinedFsError::Io(err))) => {
                return v4_problem_with_code(
                    method,
                    StatusCode::BAD_GATEWAY,
                    "mount_read_failed",
                    &format!("Failed to read mounted file: {err}"),
                    path,
                    request_id,
                );
            }
            Err(_) => {
                return v4_internal_error(
                    method,
                    "Mounted filesystem worker stopped unexpectedly.",
                    path,
                    request_id,
                );
            }
        };
    let slice = preview.bytes.as_slice();
    let binary = slice.iter().take(8192).any(|&b| b == 0);
    let entry = CloudDriveEntry {
        id: req_path.to_owned(),
        name: req_path.rsplit('/').next().unwrap_or(req_path).to_owned(),
        path: req_path.to_owned(),
        is_folder: false,
        size_bytes: Some(preview.size_bytes),
        mime_type: None,
        modified_time: None,
        web_view_link: None,
    };
    v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "file": entry,
            "binary": binary,
            "size_bytes": preview.size_bytes,
            "truncated": preview.truncated,
            "content": (!binary).then(|| String::from_utf8_lossy(slice).into_owned()),
        }),
        request_id,
    )
}

/// `POST /api/v4/resources/hub/items/{item_id}/files/write`
pub(super) async fn handle_files_write(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    item_id: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let owner = match super::require_admin_owner_pub(method, path, principal, request_id) {
        Ok(o) => o,
        Err(resp) => return resp,
    };
    let parsed = match parse_json_body(
        body,
        headers,
        true,
        true,
        Some(&["action", "path", "content"]),
    ) {
        Ok(m) => m,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let found = match super::get_custom_record_pub(routes, owner, item_id).await {
        Ok(f) => f,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let Some((record, _)) = found else {
        return v4_not_found(method, "Resource item not found.", path, request_id);
    };
    if record.access_mode == Some(HubAccessMode::ReadOnly) {
        return v4_forbidden(
            method,
            "This storage resource is configured as read_only.",
            path,
            request_id,
        );
    }
    let action = parsed
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("write")
        .trim()
        .to_ascii_lowercase();
    let req_path = parsed
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let Some(req_path) = req_path else {
        return v4_bad_request(method, "path is required.", path, request_id);
    };
    let content = parsed.get("content").and_then(Value::as_str).unwrap_or("");
    if action == "write" && content.len() > MAX_WRITE_BYTES {
        return v4_bad_request(
            method,
            "File content exceeds 2 MiB write limit.",
            path,
            request_id,
        );
    }
    if action != "write" && action != "mkdir" {
        return v4_bad_request(
            method,
            "action must be 'write' or 'mkdir'.",
            path,
            request_id,
        );
    }

    if let Some(driver) = record.cloud_driver() {
        let can_use_native = match driver {
            CloudDriveDriver::BaiduPan
            | CloudDriveDriver::QuarkPan
            | CloudDriveDriver::AliyunDrive
            | CloudDriveDriver::Pan123
            | CloudDriveDriver::OneDrive
            | CloudDriveDriver::Dropbox => record.has_secret(),
            CloudDriveDriver::Alist | CloudDriveDriver::WebDav => record.endpoint.is_some(),
            CloudDriveDriver::S3Compat => {
                record.has_secret() && record.endpoint.as_deref().is_some_and(is_http_probeable)
            }
        };
        if can_use_native {
            let Some(transport_arc) = routes.cloud_drive_transport() else {
                return v4_problem_with_code(
                    method,
                    StatusCode::SERVICE_UNAVAILABLE,
                    "cloud_drive_transport_unavailable",
                    "Cloud drive network transport is unavailable on this host.",
                    path,
                    request_id,
                );
            };
            let bound = OwnerBoundTransport {
                owner: owner as u64,
                inner: transport_arc,
            };
            let cfg = build_drive_config(routes, owner, &record, driver).await;
            let res = if action == "mkdir" {
                cloud_drive::mkdir(&cfg, &bound, req_path, now_secs_i64()).await
            } else {
                cloud_drive::write(&cfg, &bound, req_path, content.as_bytes(), now_secs_i64()).await
            };
            return match res {
                Ok(receipt) => v4_json_response(
                    method,
                    StatusCode::OK,
                    &serde_json::to_value(receipt).unwrap_or_else(|_| json!({ "ok": true })),
                    request_id,
                ),
                Err(err) => cloud_err_response(method, path, request_id, err),
            };
        }
    }

    // Local mount path write / mkdir
    let root = match open_local_mount_root(routes, principal, owner, &record).await {
        Ok(r) => r,
        Err((status, code, msg)) => {
            return v4_problem_with_code(method, status, code, &msg, path, request_id);
        }
    };
    let segments = match parse_confined_segments(req_path) {
        Ok(s) => s,
        Err(msg) => return v4_bad_request(method, msg, path, request_id),
    };
    if action == "mkdir" {
        match crate::spawn_blocking(move || mkdir_confined(root, &segments)).await {
            Ok(Ok(())) => {}
            Ok(Err(ConfinedFsError::Escaped(msg))) => {
                return v4_forbidden(method, msg, path, request_id);
            }
            Ok(Err(ConfinedFsError::NotADirectory)) => {
                return v4_bad_request(
                    method,
                    "Target path component is not a directory.",
                    path,
                    request_id,
                );
            }
            Ok(Err(ConfinedFsError::IsADirectory | ConfinedFsError::NotFound)) => {
                return v4_bad_request(method, "Invalid directory target path.", path, request_id);
            }
            Ok(Err(ConfinedFsError::Io(err))) => {
                return v4_problem_with_code(
                    method,
                    StatusCode::BAD_GATEWAY,
                    "mount_mkdir_failed",
                    &format!("Failed to create directory: {err}"),
                    path,
                    request_id,
                );
            }
            Err(_) => {
                return v4_internal_error(
                    method,
                    "Mounted filesystem worker stopped unexpectedly.",
                    path,
                    request_id,
                );
            }
        }
        return v4_json_response(
            method,
            StatusCode::OK,
            &json!({ "path": req_path, "bytes_written": 0, "is_folder": true, "ok": true }),
            request_id,
        );
    }
    if segments.is_empty() {
        return v4_bad_request(
            method,
            "Target path must name a file inside the mounted directory.",
            path,
            request_id,
        );
    }
    let write_bytes = content.as_bytes().to_vec();
    match crate::spawn_blocking(move || write_confined_file(root, &segments, &write_bytes)).await {
        Ok(Ok(())) => {}
        Ok(Err(ConfinedFsError::Escaped(msg))) => {
            return v4_forbidden(method, msg, path, request_id);
        }
        Ok(Err(ConfinedFsError::NotADirectory)) => {
            return v4_bad_request(
                method,
                "Target path component is not a directory.",
                path,
                request_id,
            );
        }
        Ok(Err(ConfinedFsError::IsADirectory)) => {
            return v4_bad_request(method, "Target path is a directory.", path, request_id);
        }
        Ok(Err(ConfinedFsError::NotFound)) => {
            return v4_not_found(
                method,
                "Parent directory not found in mounted directory.",
                path,
                request_id,
            );
        }
        Ok(Err(ConfinedFsError::Io(err))) => {
            return v4_problem_with_code(
                method,
                StatusCode::BAD_GATEWAY,
                "mount_write_failed",
                &format!("Failed to write file: {err}"),
                path,
                request_id,
            );
        }
        Err(_) => {
            return v4_internal_error(
                method,
                "Mounted filesystem worker stopped unexpectedly.",
                path,
                request_id,
            );
        }
    }
    v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "path": req_path,
            "bytes_written": content.len(),
            "is_folder": false,
            "ok": true,
        }),
        request_id,
    )
}

async fn ingest_drive_bytes_to_knowledge(
    routes: &NativeRoutes,
    owner: i64,
    raw_name: &str,
    bytes: Vec<u8>,
    indexed: &mut Vec<Value>,
    errors: &mut Vec<Value>,
    duplicate_count: &mut usize,
) {
    use crate::routes::knowledge::row_to_document;
    use crate::routes::media::attachment_ref;
    use crate::routes::media_document_upload::{store_document, UploadError, UploadTarget};

    let display_name = sanitize_knowledge_display_name(raw_name);
    match store_document(
        routes,
        owner,
        display_name.clone(),
        bytes,
        UploadTarget::Library,
    )
    .await
    {
        Ok((document, duplicate)) => {
            if duplicate {
                *duplicate_count += 1;
            }
            let mut projected = row_to_document(&document);
            projected["duplicate"] = Value::Bool(duplicate);
            projected["sourceUrl"] = attachment_ref(&document)["sourceUrl"].clone();
            indexed.push(projected);
        }
        Err(error) => {
            let detail = match error {
                UploadError::Unsupported => UNSUPPORTED_KNOWLEDGE_FORMAT_MSG,
                UploadError::Invalid => "No searchable text could be extracted",
                UploadError::Storage(err) if err.code == "database_conflict" => {
                    "The document changed during import"
                }
                _ => "Unexpected indexing failure",
            };
            errors.push(json!({ "name": display_name, "error": detail }));
        }
    }
}

/// `POST /api/v4/resources/hub/items/{item_id}/files/import-knowledge`
///
/// Downloads a single file or syncs all files in a folder from a connected cloud
/// drive or local mount and indexes them directly into the owner's Knowledge Base
/// via the shared `store_document(..., UploadTarget::Library)` authority.
pub(super) async fn handle_files_import_knowledge(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    item_id: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let owner = match super::require_admin_owner_pub(method, path, principal, request_id) {
        Ok(o) => o,
        Err(resp) => return resp,
    };
    let parsed = match parse_json_body(
        body,
        headers,
        true,
        true,
        Some(&["path", "file_id", "mode", "name"]),
    ) {
        Ok(m) => m,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let found = match super::get_custom_record_pub(routes, owner, item_id).await {
        Ok(f) => f,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let Some((record, _)) = found else {
        return v4_not_found(method, "Resource item not found.", path, request_id);
    };
    let req_path = parsed
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("/");
    let file_id = parsed
        .get("file_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let explicit_name = parsed
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let mode = parsed
        .get("mode")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or(if file_id.is_some() { "file" } else { "auto" });
    if !matches!(mode, "auto" | "file" | "folder") {
        return v4_bad_request(
            method,
            "mode must be 'auto', 'file', or 'folder'.",
            path,
            request_id,
        );
    }

    let mut indexed = Vec::new();
    let mut errors = Vec::new();
    let mut duplicate_count: usize = 0;

    if let Some(driver) = record.cloud_driver() {
        let can_use_native = match driver {
            CloudDriveDriver::BaiduPan
            | CloudDriveDriver::QuarkPan
            | CloudDriveDriver::AliyunDrive
            | CloudDriveDriver::Pan123
            | CloudDriveDriver::OneDrive
            | CloudDriveDriver::Dropbox => record.has_secret(),
            CloudDriveDriver::Alist | CloudDriveDriver::WebDav => record.endpoint.is_some(),
            CloudDriveDriver::S3Compat => {
                record.has_secret() && record.endpoint.as_deref().is_some_and(is_http_probeable)
            }
        };
        if can_use_native {
            let Some(transport_arc) = routes.cloud_drive_transport() else {
                return v4_problem_with_code(
                    method,
                    StatusCode::SERVICE_UNAVAILABLE,
                    "cloud_drive_transport_unavailable",
                    "Cloud drive network transport is unavailable on this host.",
                    path,
                    request_id,
                );
            };
            let bound = OwnerBoundTransport {
                owner: owner as u64,
                inner: transport_arc,
            };
            let cfg = build_drive_config(routes, owner, &record, driver).await;
            let now = now_secs_i64();
            let folder_sync = mode == "folder"
                || (mode == "auto"
                    && file_id.is_none()
                    && (req_path.is_empty() || req_path == "/" || req_path.ends_with('/')));
            if folder_sync {
                let list_path = if req_path.is_empty() { "/" } else { req_path };
                let entries = match cloud_drive::list(&cfg, &bound, list_path, 200, now).await {
                    Ok(entries) => entries,
                    Err(err) => return cloud_err_response(method, path, request_id, err),
                };
                for entry in entries.into_iter().filter(|e| !e.is_folder) {
                    let target_path = if entry.path.is_empty() {
                        format!("{}/{}", list_path.trim_end_matches('/'), entry.name)
                    } else {
                        entry.path.clone()
                    };
                    let entry_id = (!entry.id.is_empty()).then_some(entry.id.as_str());
                    match cloud_drive::read_raw(&cfg, &bound, &target_path, entry_id, now).await {
                        Ok(res) => {
                            let bytes = res
                                .raw_bytes
                                .or_else(|| res.content.map(String::into_bytes))
                                .unwrap_or_default();
                            ingest_drive_bytes_to_knowledge(
                                routes,
                                owner,
                                &entry.name,
                                bytes,
                                &mut indexed,
                                &mut errors,
                                &mut duplicate_count,
                            )
                            .await;
                        }
                        Err(err) => {
                            errors.push(json!({ "name": entry.name, "error": err.to_string() }));
                        }
                    }
                }
            } else {
                let target_path = if req_path.is_empty() { "/" } else { req_path };
                match cloud_drive::read_raw(&cfg, &bound, target_path, file_id, now).await {
                    Ok(res) => {
                        let raw_name = explicit_name
                            .or_else(|| {
                                (!res.entry.name.is_empty()).then_some(res.entry.name.as_str())
                            })
                            .or_else(|| target_path.rsplit('/').next().filter(|s| !s.is_empty()))
                            .unwrap_or("document");
                        let bytes = res
                            .raw_bytes
                            .or_else(|| res.content.map(String::into_bytes))
                            .unwrap_or_default();
                        ingest_drive_bytes_to_knowledge(
                            routes,
                            owner,
                            raw_name,
                            bytes,
                            &mut indexed,
                            &mut errors,
                            &mut duplicate_count,
                        )
                        .await;
                    }
                    Err(err) => return cloud_err_response(method, path, request_id, err),
                }
            }
            return v4_json_response(
                method,
                StatusCode::OK,
                &json!({
                    "item_id": record.id,
                    "name": record.name,
                    "path": req_path,
                    "imported_count": indexed.len().saturating_sub(duplicate_count),
                    "duplicate_count": duplicate_count,
                    "error_count": errors.len(),
                    "indexed": indexed,
                    "errors": errors,
                }),
                request_id,
            );
        }
    }

    // Local mounted directory import (single file or directory sync)
    let root = match open_local_mount_root(routes, principal, owner, &record).await {
        Ok(r) => r,
        Err((status, code, msg)) => {
            return v4_problem_with_code(method, status, code, &msg, path, request_id);
        }
    };
    let segments = match parse_confined_segments(req_path) {
        Ok(s) => s,
        Err(msg) => return v4_bad_request(method, msg, path, request_id),
    };
    let max_import_bytes = routes.max_mutation_body_bytes(&Method::POST, KNOWLEDGE_UPLOAD_PATH);
    let explicit_name_owned = explicit_name.map(str::to_owned);
    let target = match crate::spawn_blocking(move || {
        open_confined_import_target(root, &segments, explicit_name_owned, max_import_bytes)
    })
    .await
    {
        Ok(Ok(target)) => target,
        Ok(Err(ConfinedFsError::Escaped(msg))) => {
            return v4_forbidden(method, msg, path, request_id);
        }
        Ok(Err(ConfinedFsError::NotFound | ConfinedFsError::NotADirectory)) => {
            return v4_not_found(
                method,
                "Target file or folder not found in mounted directory.",
                path,
                request_id,
            );
        }
        Ok(Err(ConfinedFsError::IsADirectory)) => {
            return v4_bad_request(method, "Target path is a directory.", path, request_id);
        }
        Ok(Err(ConfinedFsError::Io(err))) => {
            return v4_problem_with_code(
                method,
                StatusCode::BAD_GATEWAY,
                "mount_read_failed",
                &format!("Failed to read mounted path: {err}"),
                path,
                request_id,
            );
        }
        Err(_) => {
            return v4_internal_error(
                method,
                "Mounted filesystem worker stopped unexpectedly.",
                path,
                request_id,
            );
        }
    };
    match target {
        ConfinedImportTarget::File {
            display_name,
            bytes,
        } => {
            ingest_drive_bytes_to_knowledge(
                routes,
                owner,
                &display_name,
                bytes,
                &mut indexed,
                &mut errors,
                &mut duplicate_count,
            )
            .await;
        }
        ConfinedImportTarget::Unsupported { display_name } => {
            errors.push(json!({
                "name": display_name,
                "error": UNSUPPORTED_KNOWLEDGE_FORMAT_MSG,
            }));
        }
        ConfinedImportTarget::TooLarge => {
            return v4_payload_too_large(method, max_import_bytes, path, request_id);
        }
        ConfinedImportTarget::Dir { dir, children } => {
            for (name, os_name) in children {
                let display_name = sanitize_knowledge_display_name(&name);
                if !is_supported_knowledge_filename(&display_name) {
                    errors.push(json!({
                        "name": display_name,
                        "error": UNSUPPORTED_KNOWLEDGE_FORMAT_MSG,
                    }));
                    continue;
                }
                let dir_handle = Arc::clone(&dir);
                match crate::spawn_blocking(move || {
                    read_confined_child_for_import(&dir_handle, &os_name, max_import_bytes)
                })
                .await
                {
                    Ok(Ok(bytes)) => {
                        ingest_drive_bytes_to_knowledge(
                            routes,
                            owner,
                            &display_name,
                            bytes,
                            &mut indexed,
                            &mut errors,
                            &mut duplicate_count,
                        )
                        .await;
                    }
                    Ok(Err(BoundedImportReadError::TooLarge)) => {
                        errors.push(json!({
                            "name": display_name,
                            "error": format_upload_ceiling_error(max_import_bytes),
                        }));
                    }
                    Ok(Err(BoundedImportReadError::Fs(ConfinedFsError::Escaped(msg)))) => {
                        errors.push(json!({ "name": display_name, "error": msg }));
                    }
                    Ok(Err(BoundedImportReadError::Fs(
                        ConfinedFsError::NotFound
                        | ConfinedFsError::IsADirectory
                        | ConfinedFsError::NotADirectory,
                    ))) => {
                        errors.push(json!({
                            "name": display_name,
                            "error": "File is no longer a readable regular file.",
                        }));
                    }
                    Ok(Err(BoundedImportReadError::Fs(ConfinedFsError::Io(err)))) => {
                        errors.push(json!({ "name": display_name, "error": err.to_string() }));
                    }
                    Err(_) => {
                        errors.push(json!({
                            "name": display_name,
                            "error": "Mounted filesystem worker stopped unexpectedly.",
                        }));
                    }
                }
            }
        }
    }
    v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "item_id": record.id,
            "name": record.name,
            "path": req_path,
            "imported_count": indexed.len().saturating_sub(duplicate_count),
            "duplicate_count": duplicate_count,
            "error_count": errors.len(),
            "indexed": indexed,
            "errors": errors,
        }),
        request_id,
    )
}

/// Read-only local environment discovery (loopback ports, rclone remote names,
/// local cloud-drive / knowledge sync folders, Docker socket). Never reads
/// secrets or auto-grants access.
pub(super) async fn discover_local_candidates(
    existing: &[(CustomResourceRecord, i64)],
) -> Vec<HubDiscoveryCandidate> {
    let mut existing_endpoints = BTreeSet::new();
    let mut existing_mounts = BTreeSet::new();
    for (rec, _) in existing {
        if let Some(ep) = rec.endpoint.as_deref() {
            existing_endpoints.insert(ep.trim().trim_end_matches('/').to_ascii_lowercase());
        }
        if let Some(mp) = rec.mount_path.as_deref() {
            existing_mounts.insert(mp.trim().trim_end_matches('/').to_owned());
        }
    }

    let mut out: Vec<HubDiscoveryCandidate> = Vec::new();

    // 1. Loopback local service port probes (fast concurrent 250ms TCP connect on 127.0.0.1)
    let port_specs: &[(&str, u16, HubCategory, &str, &str, &str, &str, &str)] = &[
        (
            "discover-ollama",
            11434,
            HubCategory::Compute,
            "local_llm_serve",
            "Ollama Local GPU LLM",
            "Ollama (127.0.0.1:11434)",
            "http://127.0.0.1:11434/v1",
            "Detected running Ollama inference daemon on localhost:11434",
        ),
        (
            "discover-lmstudio",
            1234,
            HubCategory::Compute,
            "local_llm_serve",
            "LM Studio Local LLM",
            "LM Studio (127.0.0.1:1234)",
            "http://127.0.0.1:1234/v1",
            "Detected running LM Studio server on localhost:1234",
        ),
        (
            "discover-vllm",
            8000,
            HubCategory::Compute,
            "local_llm_serve",
            "vLLM / SGLang Inference",
            "Local GPU Server (:8000)",
            "http://127.0.0.1:8000/v1",
            "Detected local OpenAI-compatible HTTP server on localhost:8000",
        ),
        (
            "discover-alist",
            5244,
            HubCategory::Storage,
            "alist",
            "AList / OpenList 本地聚合网盘",
            "AList / OpenList (127.0.0.1:5244)",
            "http://127.0.0.1:5244",
            "Detected running AList/OpenList gateway on localhost:5244 (aggregates Baidu/Quark/Aliyun/115/etc.)",
        ),
        (
            "discover-minio",
            9000,
            HubCategory::Storage,
            "s3_oss",
            "MinIO Local Object Storage",
            "MinIO S3 (127.0.0.1:9000)",
            "http://127.0.0.1:9000/default",
            "Detected local MinIO S3-compatible service on localhost:9000",
        ),
        (
            "discover-postgres",
            5432,
            HubCategory::Knowledge,
            "database_conn",
            "Local PostgreSQL",
            "PostgreSQL (127.0.0.1:5432)",
            "postgres://127.0.0.1:5432/postgres",
            "Detected local PostgreSQL database listening on localhost:5432",
        ),
        (
            "discover-redis",
            6379,
            HubCategory::Knowledge,
            "database_conn",
            "Local Redis",
            "Redis (127.0.0.1:6379)",
            "redis://127.0.0.1:6379/0",
            "Detected local Redis cache/store listening on localhost:6379",
        ),
    ];

    let mut handles = Vec::with_capacity(port_specs.len());
    for &(id, port, cat, subtype, name, provider, ep, detail) in port_specs {
        handles.push(async move {
            let addr = format!("127.0.0.1:{port}");
            let reachable = tokio::time::timeout(
                Duration::from_millis(LOCAL_PROBE_TIMEOUT_MS),
                tokio::net::TcpStream::connect(&addr),
            )
            .await
            .is_ok_and(|res| res.is_ok());
            (reachable, id, cat, subtype, name, provider, ep, detail)
        });
    }
    for (reachable, id, cat, subtype, name, provider, ep, detail) in
        futures_util::future::join_all(handles).await
    {
        if !reachable {
            continue;
        }
        let ep_norm = ep.trim_end_matches('/').to_ascii_lowercase();
        out.push(HubDiscoveryCandidate {
            id: id.into(),
            category: cat,
            subtype: subtype.into(),
            name: name.into(),
            provider: provider.into(),
            detail: detail.into(),
            endpoint: Some(ep.into()),
            mount_path: None,
            access_mode: (cat == HubCategory::Storage).then_some(HubAccessMode::ReadWrite),
            already_registered: existing_endpoints.contains(&ep_norm),
            tags: vec!["discovered".into(), "local".into()],
        });
    }

    // 2. Local Docker socket
    if tokio::fs::metadata("/var/run/docker.sock").await.is_ok() {
        let ep = "unix:///var/run/docker.sock";
        out.push(HubDiscoveryCandidate {
            id: "discover-docker".into(),
            category: HubCategory::Compute,
            subtype: "container_runtime".into(),
            name: "Local Docker Engine".into(),
            provider: "Docker".into(),
            detail: "Detected local Docker daemon socket (/var/run/docker.sock)".into(),
            endpoint: Some(ep.into()),
            mount_path: None,
            access_mode: None,
            already_registered: existing_endpoints.contains(ep),
            tags: vec!["discovered".into(), "docker".into()],
        });
    }

    // 3. Home directory cloud-sync & knowledge folders (existence only; never lists contents)
    if let Ok(home) = std::env::var("HOME") {
        let home_path = PathBuf::from(&home);
        let folder_specs: &[(&str, &str, HubCategory, &str, &str, &str)] = &[
            (
                "Nutstore Files",
                "nutstore-local",
                HubCategory::Storage,
                "nutstore",
                "坚果云本地同步目录",
                "Nutstore",
            ),
            (
                "坚果云",
                "nutstore-cn",
                HubCategory::Storage,
                "nutstore",
                "坚果云本地同步目录",
                "Nutstore",
            ),
            (
                "BaiduNetdisk",
                "baidu-local",
                HubCategory::Storage,
                "baidu_pan",
                "百度网盘本地同步目录",
                "百度网盘",
            ),
            (
                "百度网盘",
                "baidu-cn",
                HubCategory::Storage,
                "baidu_pan",
                "百度网盘本地同步目录",
                "百度网盘",
            ),
            (
                "OneDrive",
                "onedrive-local",
                HubCategory::Storage,
                "onedrive",
                "OneDrive 本地目录",
                "Microsoft OneDrive",
            ),
            (
                "Dropbox",
                "dropbox-local",
                HubCategory::Storage,
                "dropbox",
                "Dropbox 本地目录",
                "Dropbox",
            ),
            (
                "Obsidian",
                "obsidian-home",
                HubCategory::Knowledge,
                "obsidian_vault",
                "Obsidian 笔记库",
                "Obsidian",
            ),
            (
                "Documents/Obsidian",
                "obsidian-docs",
                HubCategory::Knowledge,
                "obsidian_vault",
                "Obsidian 笔记库",
                "Obsidian",
            ),
            (
                "Zotero",
                "zotero-home",
                HubCategory::Knowledge,
                "zotero_library",
                "Zotero 科研文献库",
                "Zotero",
            ),
        ];
        for &(rel, slug, cat, subtype, name, provider) in folder_specs {
            let full = home_path.join(rel);
            if tokio::fs::metadata(&full).await.is_ok_and(|m| m.is_dir()) {
                let full_str = full.to_string_lossy().into_owned();
                let tilde_str = format!("~/{rel}");
                let already = existing_mounts.contains(full_str.trim_end_matches('/'))
                    || existing_mounts.contains(tilde_str.trim_end_matches('/'));
                out.push(HubDiscoveryCandidate {
                    id: format!("discover-{slug}"),
                    category: cat,
                    subtype: subtype.into(),
                    name: name.into(),
                    provider: provider.into(),
                    detail: format!("Detected local folder {tilde_str}"),
                    endpoint: None,
                    mount_path: Some(full_str),
                    access_mode: Some(HubAccessMode::ReadWrite),
                    already_registered: already,
                    tags: vec!["discovered".into(), "local".into()],
                });
            }
        }

        // 4. Rclone remotes (reads ONLY [section] names and `type = ...`, NEVER reads tokens!)
        let rclone_cfg = home_path.join(".config/rclone/rclone.conf");
        if let Ok(text) = tokio::fs::read_to_string(&rclone_cfg).await {
            let mut cur_name: Option<String> = None;
            let mut cur_type: Option<String> = None;
            let flush = |name: Option<String>,
                         rtype: Option<String>,
                         out: &mut Vec<HubDiscoveryCandidate>,
                         existing_eps: &BTreeSet<String>| {
                let Some(remote) = name else { return };
                if remote.is_empty() {
                    return;
                }
                let ep = format!("rclone://{remote}");
                let rtype_s = rtype.unwrap_or_else(|| "rclone".into());
                out.push(HubDiscoveryCandidate {
                    id: format!("discover-rclone-{}", remote.to_ascii_lowercase().replace(|c: char| !c.is_ascii_alphanumeric(), "-")),
                    category: HubCategory::Storage,
                    subtype: "rclone".into(),
                    name: format!("Rclone · {remote}"),
                    provider: format!("Rclone ({rtype_s})"),
                    detail: format!("Found rclone remote [{remote}] (type={rtype_s}) in ~/.config/rclone/rclone.conf"),
                    endpoint: Some(ep.clone()),
                    mount_path: None,
                    access_mode: Some(HubAccessMode::ReadWrite),
                    already_registered: existing_eps.contains(&ep.to_ascii_lowercase()),
                    tags: vec!["discovered".into(), "rclone".into()],
                });
            };
            for line in text.lines() {
                let trimmed = line.trim();
                if trimmed.starts_with('[') && trimmed.ends_with(']') && trimmed.len() > 2 {
                    flush(
                        cur_name.take(),
                        cur_type.take(),
                        &mut out,
                        &existing_endpoints,
                    );
                    cur_name = Some(trimmed[1..trimmed.len() - 1].trim().to_owned());
                } else if let Some((k, v)) = trimmed.split_once('=') {
                    if k.trim().eq_ignore_ascii_case("type") {
                        cur_type = Some(v.trim().to_owned());
                    }
                }
            }
            flush(
                cur_name.take(),
                cur_type.take(),
                &mut out,
                &existing_endpoints,
            );
        }
    }

    out
}

/// Project owner's Knowledge Base into the Resource Hub `knowledge` pillar.
pub(super) async fn collect_knowledge_item(
    routes: &NativeRoutes,
    owner: i64,
) -> Option<HubResourceItem> {
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner));
    payload.insert("page".to_owned(), Value::from(1));
    payload.insert("page_size".to_owned(), Value::from(1));
    payload.insert("query".to_owned(), Value::String(String::new()));
    payload.insert("category".to_owned(), Value::String("all".into()));
    payload.insert("sort".to_owned(), Value::String("updated_desc".into()));
    let raw = routes.query("knowledge.catalog", payload).await.ok()?;
    let obj = raw.as_object()?;
    let total_docs = raw
        .pointer("/totals/documents")
        .and_then(Value::as_u64)
        .or_else(|| {
            raw.pointer("/pagination/total_items")
                .and_then(Value::as_u64)
        })
        .or_else(|| obj.get("total").and_then(Value::as_u64))
        .or_else(|| {
            obj.get("documents")
                .and_then(Value::as_array)
                .map(|a| a.len() as u64)
        })
        .unwrap_or(0);
    Some(HubResourceItem {
        id: "knowledge:tofu-library".into(),
        category: HubCategory::Knowledge,
        subtype: "knowledge_base".into(),
        name: "Tofu Knowledge Base".into(),
        provider: Some("Tofu Knowledge Studio".into()),
        status: if total_docs > 0 {
            HubHealthStatus::Online
        } else {
            HubHealthStatus::Ready
        },
        summary: if total_docs > 0 {
            format!("{total_docs} indexed document(s) · Full-text & semantic retrieval ready")
        } else {
            "Local document & paper knowledge library · Upload PDF/Markdown/Office docs for RAG"
                .into()
        },
        location: Some("Tofu Home".into()),
        endpoint: None,
        mount_path: None,
        access_mode: Some(HubAccessMode::ReadWrite),
        linked_subscription: None,
        metrics: vec![HubMetric::text("Documents", total_docs.to_string())
            .with_tone(if total_docs > 0 { "success" } else { "muted" })],
        tags: vec!["knowledge".into(), "rag".into(), "papers".into()],
        notes: None,
        source: HubSourceKind::Knowledge,
        managed: false,
        enabled: true,
        has_secret: false,
        version: None,
        last_probe: None,
        action: Some(HubActionHint {
            kind: "ask_chat".into(),
            target: Some("Knowledge Base".into()),
        }),
        supply_tier: None,
        free_quota: Some(true),
        meta: Some(json!({ "document_count": total_docs })),
    })
}

/// Project configured messaging & collaboration channels (`channels.v1`) into `network`.
pub(super) async fn collect_channel_items(
    routes: &NativeRoutes,
    owner: i64,
) -> Vec<HubResourceItem> {
    const CHANNELS: &[(&str, &str, &str)] = &[
        ("wechat", "WeChat (微信)", "WeChat Bridge"),
        ("wecom", "WeCom (企业微信)", "WeCom Bot"),
        ("qq", "QQ Bot (QQ 机器人)", "QQ Bridge"),
        ("github", "GitHub Channel", "GitHub Webhook / Issues"),
    ];
    let mut items = Vec::new();
    for &(ch, label, provider) in CHANNELS {
        let key = format!("u{owner}/account/{ch}");
        let Ok(row) = routes
            .query(
                "record.get",
                serde_json::from_value::<Map<String, Value>>(json!({
                    "namespace": "channels.v1",
                    "key": key,
                    "user_id": owner,
                }))
                .unwrap_or_default(),
            )
            .await
        else {
            continue;
        };
        if row.is_null() {
            continue;
        }
        let val = &row["value"];
        let enabled = val.get("enabled").and_then(Value::as_bool).unwrap_or(true);
        let state = val
            .get("state")
            .or_else(|| val.get("status"))
            .and_then(Value::as_str)
            .unwrap_or("configured");
        let status = if !enabled {
            HubHealthStatus::Offline
        } else if matches!(
            state,
            "connected" | "running" | "online" | "active" | "ready"
        ) {
            HubHealthStatus::Online
        } else if matches!(state, "error" | "expired" | "login_required") {
            HubHealthStatus::Attention
        } else {
            HubHealthStatus::Ready
        };
        let acct = val
            .get("accountName")
            .or_else(|| val.get("nickname"))
            .or_else(|| val.get("botName"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        items.push(HubResourceItem {
            id: format!("channel:{ch}"),
            category: HubCategory::Network,
            subtype: format!("channel_{ch}"),
            name: label.into(),
            provider: Some(acct.unwrap_or(provider).to_owned()),
            status,
            summary: format!("Messaging channel · {state}"),
            location: Some("Channels Router".into()),
            endpoint: None,
            mount_path: None,
            access_mode: None,
            linked_subscription: None,
            metrics: vec![HubMetric::text("State", state)],
            tags: vec!["channel".into(), ch.into()],
            notes: None,
            source: HubSourceKind::Channels,
            managed: false,
            enabled,
            has_secret: true,
            version: None,
            last_probe: None,
            action: Some(HubActionHint {
                kind: "open_settings_tab".into(),
                target: Some("channels".into()),
            }),
            supply_tier: None,
            free_quota: None,
            meta: Some(json!({ "channel": ch, "state": state })),
        });
    }
    items
}

#[cfg(test)]
mod resources_hub_cloud_tests {
    use super::*;

    struct CountingReader {
        remaining: usize,
        bytes_read: usize,
        fill: u8,
    }

    impl Read for &mut CountingReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = buf.len().min(self.remaining);
            buf[..n].fill(self.fill);
            self.remaining -= n;
            self.bytes_read += n;
            Ok(n)
        }
    }

    #[test]
    fn parse_confined_segments_rejects_traversal_and_nul() {
        assert_eq!(parse_confined_segments("").unwrap(), Vec::<String>::new());
        assert_eq!(parse_confined_segments("/").unwrap(), Vec::<String>::new());
        assert_eq!(parse_confined_segments(".").unwrap(), Vec::<String>::new());
        assert_eq!(
            parse_confined_segments("/a/./b//c.txt").unwrap(),
            vec!["a", "b", "c.txt"]
        );
        assert!(parse_confined_segments("../etc/passwd").is_err());
        assert!(parse_confined_segments("/a/../../b").is_err());
        assert!(parse_confined_segments(r"a\..\b").is_err());
        assert!(parse_confined_segments("a/\0b.txt").is_err());
    }

    #[test]
    fn canonicalize_for_policy_handles_absent_tail_and_fails_closed() {
        let base = tempfile::tempdir().unwrap();
        let canon_base = std::fs::canonicalize(base.path()).unwrap();

        let absent = base.path().join("no").join("such").join("logs");
        assert_eq!(
            canonicalize_for_policy(&absent).unwrap(),
            canon_base.join("no").join("such").join("logs")
        );

        let file_path = base.path().join("not-a-dir");
        std::fs::write(&file_path, b"x").unwrap();
        assert!(canonicalize_for_policy(&file_path.join("child")).is_err());

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let dangling = base.path().join("dangling");
            symlink(base.path().join("missing-target"), &dangling).unwrap();
            assert!(canonicalize_for_policy(&dangling).is_err());
            assert!(canonicalize_for_policy(&dangling.join("nested")).is_err());

            let loop_a = base.path().join("loop-a");
            let loop_b = base.path().join("loop-b");
            symlink(&loop_b, &loop_a).unwrap();
            symlink(&loop_a, &loop_b).unwrap();
            assert!(canonicalize_for_policy(&loop_a).is_err());
        }
    }

    #[test]
    fn read_preview_from_reader_reads_at_most_max_plus_one() {
        let huge_len: u64 = 1 << 30;
        let mut reader = CountingReader {
            remaining: usize::MAX,
            bytes_read: 0,
            fill: b'x',
        };
        let preview = read_preview_from_reader(&mut reader, huge_len, 4096).unwrap();
        assert_eq!(reader.bytes_read, 4097);
        assert_eq!(preview.bytes.len(), 4096);
        assert!(preview.truncated);
        assert_eq!(preview.size_bytes, huge_len);

        let mut exact = CountingReader {
            remaining: 16,
            bytes_read: 0,
            fill: b'z',
        };
        let exact_preview = read_preview_from_reader(&mut exact, 16, 16).unwrap();
        assert_eq!(exact.bytes_read, 16);
        assert!(!exact_preview.truncated);
        assert_eq!(exact_preview.size_bytes, 16);

        let mut growing = CountingReader {
            remaining: 100,
            bytes_read: 0,
            fill: b'g',
        };
        let growing_preview = read_preview_from_reader(&mut growing, 0, 16).unwrap();
        assert_eq!(growing.bytes_read, 17);
        assert!(growing_preview.truncated);
        assert_eq!(growing_preview.size_bytes, 17);
        assert_eq!(growing_preview.bytes.len(), 16);
    }

    #[test]
    fn is_supported_knowledge_filename_matches_native_parsers() {
        for ok in [
            "note.md",
            "README.TXT",
            "table.csv",
            "table.tsv",
            "memo.rtf",
            "paper.docx",
            "main.rs",
        ] {
            assert!(is_supported_knowledge_filename(ok), "expected ok: {ok}");
        }
        for bad in [
            "video.bin",
            "photo.png",
            "movie.mp4",
            "archive.zip",
            "app.exe",
            "paper.pdf",
            "README",
        ] {
            assert!(!is_supported_knowledge_filename(bad), "expected bad: {bad}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn confined_helpers_reject_fifo_without_blocking() {
        let base = tempfile::tempdir().unwrap();
        let fifo_path = base.path().join("pipe.md");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo_path)
            .status()
            .unwrap();
        assert!(status.success(), "mkfifo failed");

        let dir = open_root_dir(&std::fs::canonicalize(base.path()).unwrap()).unwrap();
        assert!(matches!(
            open_regular_file_for_read_in_dir(&dir, OsStr::new("pipe.md")),
            Err(ConfinedFsError::Escaped(_))
        ));
        assert!(matches!(
            write_regular_file_in_dir(&dir, OsStr::new("pipe.md"), b"data"),
            Err(ConfinedFsError::Escaped(_))
        ));
        assert!(matches!(
            open_confined_import_target(
                LocalMountRoot { dir },
                &["pipe.md".to_owned()],
                None,
                1024,
            ),
            Err(ConfinedFsError::Escaped(_))
        ));
    }

    #[test]
    fn write_confined_file_truncates_and_read_handles_1gib_sparse_file() {
        let base = tempfile::tempdir().unwrap();
        let canon = std::fs::canonicalize(base.path()).unwrap();

        let root = LocalMountRoot {
            dir: open_root_dir(&canon).unwrap(),
        };
        write_confined_file(root, &["a".into(), "msg.txt".into()], b"hello-world").unwrap();
        let root = LocalMountRoot {
            dir: open_root_dir(&canon).unwrap(),
        };
        write_confined_file(root, &["a".into(), "msg.txt".into()], b"hi").unwrap();
        assert_eq!(std::fs::read(canon.join("a/msg.txt")).unwrap(), b"hi");

        let sparse = canon.join("huge.bin");
        let mut f = File::create(&sparse).unwrap();
        f.write_all(&vec![b'B'; 512]).unwrap();
        let len_1gib: u64 = 1 << 30;
        f.set_len(len_1gib).unwrap();
        drop(f);

        let root = LocalMountRoot {
            dir: open_root_dir(&canon).unwrap(),
        };
        let preview = read_confined_file_preview(root, &["huge.bin".into()], 256).unwrap();
        assert_eq!(preview.bytes, vec![b'B'; 256]);
        assert!(preview.truncated);
        assert_eq!(preview.size_bytes, len_1gib);
    }

    #[test]
    fn resolve_allowed_mount_path_blocks_uploads_and_avoids_existence_oracle() {
        let base = tempfile::tempdir().unwrap();
        let data_dir = base.path().join("data");
        let config_dir = data_dir.join("config");
        let logs_dir = base.path().join("logs");
        let uploads_dir = base.path().join("uploads");
        let ok_dir = base.path().join("ok");
        let tenant_root = base.path().join("tenants").join("acme").join("u7");
        let tenant_drive = tenant_root.join("drive");
        for dir in [&config_dir, &logs_dir, &uploads_dir, &ok_dir, &tenant_drive] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let data_file = data_dir.join("secret.db");
        std::fs::write(&data_file, b"secret").unwrap();

        let protected = vec![
            ("configuration", config_dir),
            ("data", data_dir.clone()),
            ("log", logs_dir),
            ("uploads", uploads_dir.clone()),
        ];

        assert_eq!(
            resolve_allowed_mount_path_blocking(&ok_dir, &protected, None).unwrap(),
            ResolvedMountPath::Existing(std::fs::canonicalize(&ok_dir).unwrap())
        );
        assert_eq!(
            resolve_allowed_mount_path_blocking(&ok_dir.join("absent"), &protected, None).unwrap(),
            ResolvedMountPath::Missing
        );

        let expected_single = (
            StatusCode::FORBIDDEN,
            "mount_forbidden",
            MOUNT_FORBIDDEN_MSG.to_owned(),
        );
        for candidate in [
            data_dir.clone(),
            data_dir.join("absent"),
            data_file.clone(),
            data_file.join("child"),
            uploads_dir.clone(),
            uploads_dir.join("absent"),
            base.path().to_path_buf(),
        ] {
            assert_eq!(
                resolve_allowed_mount_path_blocking(&candidate, &protected, None),
                Err(expected_single.clone()),
                "single-tenant mismatch for {}",
                candidate.display()
            );
        }

        let expected_tenant = (
            StatusCode::FORBIDDEN,
            "mount_forbidden_multitenant",
            MOUNT_FORBIDDEN_MULTITENANT_MSG.to_owned(),
        );
        for candidate in [
            ok_dir.clone(),
            ok_dir.join("absent"),
            data_dir.clone(),
            data_dir.join("absent"),
            data_file.join("child"),
            base.path().join("tenants").join("acme").join("u70"),
        ] {
            assert_eq!(
                resolve_allowed_mount_path_blocking(&candidate, &protected, Some(&tenant_root)),
                Err(expected_tenant.clone()),
                "multi-tenant mismatch for {}",
                candidate.display()
            );
        }
        assert_eq!(
            resolve_allowed_mount_path_blocking(&tenant_drive, &protected, Some(&tenant_root))
                .unwrap(),
            ResolvedMountPath::Existing(std::fs::canonicalize(&tenant_drive).unwrap())
        );

        // Even when a protected dir sits inside the tenant root, it stays forbidden.
        let nested_protected = vec![("uploads", tenant_root.join("uploads"))];
        assert_eq!(
            resolve_allowed_mount_path_blocking(
                &tenant_root.join("uploads").join("x"),
                &nested_protected,
                Some(&tenant_root),
            ),
            Err(expected_single)
        );
    }
}
