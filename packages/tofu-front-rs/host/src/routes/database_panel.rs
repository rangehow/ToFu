//! Native Rust handlers for database-panel admin endpoints and lifecycle
//! restart/shutdown approval gates (mirrors `packages/tofu-front-rs/host/src/routes`
//! and `packages/tofu-front-rs/host/src/routes:{update_restart,update_shutdown}`):
//! - `GET` / `HEAD` `/api/v4/database/status`
//! - `GET` / `HEAD` `/api/v4/database/paths`
//! - `POST` `/api/v4/database/paths`
//! - `POST` `/api/v4/database/backup`
//! - `POST` `/api/v4/database/backend`
//! - `POST` `/api/v4/update/restart` (human-approval gate + validation native)
//! - `POST` `/api/v4/update/shutdown` (human-approval gate + validation native)

use super::lifecycle_restart::{self, ApprovalError, Submission};
use crate::auth::{AuthContext, ADMIN_SCOPE};
use crate::routes::{
    is_personal_deployment, now_seconds, parse_json_body, random_hex, require_owner_id,
    resolve_realpath_lexical, update_json_file_atomic, v4_bad_request,
    v4_conditional_read_response, v4_conflict, v4_forbidden, v4_internal_error, v4_json_response,
    v4_problem_with_code, v4_problem_with_extensions, v4_storage_problem, v4_unauthorized,
    NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::net::IpAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, OnceLock};

const APPROVAL_TTL_SEC: f64 = 600.0;
const APPROVAL_HISTORY_CAP: usize = 50;
const MIN_FASTPATH_FREE_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const MAX_DOTENV_BYTES: usize = 256 * 1024;

#[cfg(any(target_os = "linux", test))]
const NETWORK_FILESYSTEMS: [&str; 20] = [
    "9p",
    "afs",
    "beegfs",
    "bgfuse",
    "ceph",
    "cifs",
    "davfs",
    "davfs2",
    "gfs2",
    "glusterfs",
    "gpfs",
    "lustre",
    "ncpfs",
    "nfs",
    "nfs4",
    "ocfs2",
    "smb",
    "smb2",
    "smb3",
    "sshfs",
];

#[cfg(any(target_os = "linux", test))]
const NETWORK_FUSE_PREFIXES: [&str; 5] = [
    "fuse.beegfs",
    "fuse.bgfuse",
    "fuse.ceph",
    "fuse.glusterfs",
    "fuse.sshfs",
];

#[cfg(any(target_os = "linux", test))]
const LOCAL_BLOCK_FILESYSTEMS: [&str; 19] = [
    "apfs", "bcachefs", "btrfs", "exfat", "ext2", "ext3", "ext4", "f2fs", "hfs", "hfsplus", "jfs",
    "nilfs2", "ntfs", "ntfs3", "reiserfs", "ufs", "vfat", "xfs", "zfs",
];

#[cfg(any(target_os = "linux", test))]
const MEMORY_FILESYSTEMS: [&str; 2] = ["ramfs", "tmpfs"];
#[cfg(any(target_os = "linux", test))]
const OVERLAY_FILESYSTEMS: [&str; 3] = ["aufs", "overlay", "overlayfs"];

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    *method == Method::POST
        && matches!(
            path,
            "/api/v4/database/paths"
                | "/api/v4/database/backup"
                | "/api/v4/database/backend"
                | "/api/v4/update/restart"
                | "/api/v4/update/shutdown"
        )
}

fn require_admin_personal(
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Result<i64, Response<BoxBody>> {
    let Some(owner) = require_owner_id(principal) else {
        return Err(v4_unauthorized(method, path, request_id));
    };
    if !principal.is_some_and(|p| p.has_scope(ADMIN_SCOPE)) {
        return Err(v4_forbidden(
            method,
            "Admin scope required",
            path,
            request_id,
        ));
    }
    if !is_personal_deployment() {
        return Err(v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "personal_only",
            "database panel is available in personal deployments only",
            path,
            request_id,
        ));
    }
    Ok(owner)
}

fn active_backend_name() -> &'static str {
    let raw = std::env::var("TOFU_PERSONAL_STORAGE_BACKEND")
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if raw == "sqlite" {
        "sqlite"
    } else {
        "tofudb"
    }
}

#[derive(Clone, Debug)]
struct PanelEnv {
    backend: &'static str,
    search_projection_env_dir: String,
    storage_fastpath_mode: String,
    storage_fastpath_dir: String,
    db_fastpath_dir: String,
}

impl PanelEnv {
    fn from_process() -> Self {
        Self {
            backend: active_backend_name(),
            search_projection_env_dir: std::env::var("TOFUDB_SEARCH_PROJECTION_DIR")
                .unwrap_or_default()
                .trim()
                .to_owned(),
            storage_fastpath_mode: std::env::var("TOFU_STORAGE_FASTPATH")
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase(),
            storage_fastpath_dir: std::env::var("TOFU_STORAGE_FASTPATH_DIR")
                .unwrap_or_default()
                .trim()
                .to_owned(),
            db_fastpath_dir: std::env::var("TOFU_DB_FASTPATH_DIR")
                .unwrap_or_default()
                .trim()
                .to_owned(),
        }
    }
}

#[derive(Clone, Debug)]
struct VolumeInfo {
    filesystem_type: String,
    storage_class: String,
    persistence: String,
}

#[cfg(any(target_os = "linux", test))]
fn decode_mount_path(value: &str) -> String {
    value
        .replace("\\040", " ")
        .replace("\\011", "\t")
        .replace("\\012", "\n")
        .replace("\\134", "\\")
}

fn is_within_root(path: &str, root: &str) -> bool {
    let trimmed = root.trim_end_matches('/');
    let root_norm = if trimmed.is_empty() { "/" } else { trimmed };
    if path == root_norm {
        return true;
    }
    if root_norm == "/" {
        return path.starts_with('/');
    }
    path.strip_prefix(root_norm)
        .is_some_and(|rest| rest.starts_with('/'))
}

#[cfg(any(target_os = "linux", test))]
fn classify_filesystem(filesystem_type: &str) -> &'static str {
    let normalized = filesystem_type.to_ascii_lowercase();
    if NETWORK_FILESYSTEMS.contains(&normalized.as_str())
        || NETWORK_FUSE_PREFIXES
            .iter()
            .any(|prefix| normalized.starts_with(prefix))
    {
        return "network-filesystem";
    }
    if MEMORY_FILESYSTEMS.contains(&normalized.as_str()) {
        return "memory-filesystem";
    }
    if OVERLAY_FILESYSTEMS.contains(&normalized.as_str()) {
        return "container-overlay";
    }
    if LOCAL_BLOCK_FILESYSTEMS.contains(&normalized.as_str()) {
        return "local-block";
    }
    if normalized.starts_with("fuse") {
        return "userspace-filesystem";
    }
    "unknown"
}

#[cfg(any(target_os = "linux", test))]
fn describe_volume_from_mountinfo(path_str: &str, mountinfo_text: &str) -> VolumeInfo {
    let mut best_mount = String::new();
    let mut best_fs = String::new();
    for line in mountinfo_text.lines() {
        let Some((before, after)) = line.split_once(" - ") else {
            continue;
        };
        let mount_fields: Vec<&str> = before.split_whitespace().collect();
        let fs_fields: Vec<&str> = after.split_whitespace().collect();
        if mount_fields.len() < 5 || fs_fields.is_empty() {
            continue;
        }
        let decoded = decode_mount_path(mount_fields[4]);
        let trimmed = decoded.trim_end_matches('/');
        let mount_point = if trimmed.is_empty() {
            "/".to_owned()
        } else {
            trimmed.to_owned()
        };
        if is_within_root(path_str, &mount_point) && mount_point.len() >= best_mount.len() {
            best_mount = mount_point;
            best_fs = fs_fields[0].to_owned();
        }
    }
    let storage_class = classify_filesystem(&best_fs).to_owned();
    let mut persistence = match storage_class.as_str() {
        "local-block" => "persistent",
        "memory-filesystem" => "ephemeral",
        _ => "unknown",
    }
    .to_owned();
    if persistence != "ephemeral"
        && (is_within_root(path_str, "/tmp")
            || is_within_root(path_str, "/dev/shm")
            || is_within_root(path_str, "/run"))
    {
        persistence = "ephemeral".to_owned();
    }
    VolumeInfo {
        filesystem_type: if best_fs.is_empty() {
            "unknown".to_owned()
        } else {
            best_fs
        },
        storage_class,
        persistence,
    }
}

fn describe_volume_for_path(path: &Path) -> VolumeInfo {
    let resolved = resolve_realpath_lexical(path);
    let path_str = resolved.to_string_lossy();
    #[cfg(target_os = "linux")]
    {
        if let Ok(text) = std::fs::read_to_string("/proc/self/mountinfo") {
            return describe_volume_from_mountinfo(&path_str, &text);
        }
    }
    let ephemeral = is_within_root(&path_str, "/tmp")
        || is_within_root(&path_str, "/dev/shm")
        || is_within_root(&path_str, "/run");
    let (storage_class, fs_type) =
        if is_within_root(&path_str, "/dev/shm") || is_within_root(&path_str, "/run") {
            ("memory-filesystem", "tmpfs")
        } else {
            ("local-block", "ext4")
        };
    VolumeInfo {
        filesystem_type: fs_type.to_owned(),
        storage_class: storage_class.to_owned(),
        persistence: if ephemeral {
            "ephemeral".to_owned()
        } else {
            "persistent".to_owned()
        },
    }
}

fn volume_is_rejected_for_native_fastpath(vol: &VolumeInfo) -> bool {
    vol.persistence == "ephemeral"
        || matches!(
            vol.storage_class.as_str(),
            "memory-filesystem" | "network-filesystem" | "userspace-filesystem"
        )
}

fn free_bytes_for_path(path: &Path) -> Result<u64, String> {
    #[cfg(unix)]
    {
        let stat = rustix::fs::statvfs(path)
            .map_err(|err| format!("Could not stat filesystem free space: {err}"))?;
        let unit = if stat.f_frsize > 0 {
            stat.f_frsize as u128
        } else {
            stat.f_bsize as u128
        };
        let avail = (stat.f_bavail as u128).saturating_mul(unit);
        Ok(u64::try_from(avail).unwrap_or(u64::MAX))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(MIN_FASTPATH_FREE_BYTES)
    }
}

fn paths_overlap(a: &Path, b: &Path) -> bool {
    a == b || a.starts_with(b) || b.starts_with(a)
}

fn valid_dotenv_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn has_forbidden_dotenv_char(value: &str) -> bool {
    value.chars().any(|ch| {
        matches!(
            ch,
            '\0' | '\r'
                | '\n'
                | '\u{0b}'
                | '\u{0c}'
                | '\u{1c}'
                | '\u{1d}'
                | '\u{1e}'
                | '\u{85}'
                | '\u{2028}'
                | '\u{2029}'
        )
    })
}

fn parse_dotenv(text: &str) -> BTreeMap<String, String> {
    let mut values = BTreeMap::new();
    for raw in text.lines() {
        let line = raw.trim().trim_start_matches('\u{feff}');
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((name, value)) = line.split_once('=') else {
            continue;
        };
        let name = name.trim();
        if !valid_dotenv_name(name) {
            continue;
        }
        let value = value.trim().trim_matches('"').trim_matches('\'');
        values.insert(name.to_owned(), value.to_owned());
    }
    values
}

/// Typed failure from opening or reading a regular file without following
/// symlinks and within a caller-supplied existing byte limit.
#[derive(Debug)]
pub(crate) enum BoundedReadError {
    NotFound,
    Symlink,
    NotRegularFile,
    TooLarge { limit: usize },
    Io(std::io::Error),
}

impl std::fmt::Display for BoundedReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => f.write_str("file not found"),
            Self::Symlink => f.write_str("refusing to follow symlink"),
            Self::NotRegularFile => f.write_str("path is not a regular file"),
            Self::TooLarge { limit } => {
                write!(f, "file exceeds maximum size of {limit} bytes")
            }
            Self::Io(err) => err.fmt(f),
        }
    }
}

impl std::error::Error for BoundedReadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

#[cfg(unix)]
fn map_open_errno(err: rustix::io::Errno) -> BoundedReadError {
    use rustix::io::Errno;
    match err {
        Errno::NOENT => BoundedReadError::NotFound,
        Errno::LOOP => BoundedReadError::Symlink,
        Errno::ISDIR | Errno::NXIO => BoundedReadError::NotRegularFile,
        other => BoundedReadError::Io(other.into()),
    }
}

#[cfg(not(unix))]
fn map_open_io_error(err: std::io::Error) -> BoundedReadError {
    if err.kind() == std::io::ErrorKind::NotFound {
        BoundedReadError::NotFound
    } else {
        BoundedReadError::Io(err)
    }
}

fn open_regular_nofollow_with_meta(
    path: &Path,
) -> Result<(std::fs::File, std::fs::Metadata), BoundedReadError> {
    #[cfg(unix)]
    let file = {
        use rustix::fs::{open, Mode, OFlags};

        let fd = open(
            path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(map_open_errno)?;
        std::fs::File::from(fd)
    };
    #[cfg(not(unix))]
    let file = {
        let lmeta = std::fs::symlink_metadata(path).map_err(map_open_io_error)?;
        if lmeta.file_type().is_symlink() {
            return Err(BoundedReadError::Symlink);
        }
        if !lmeta.file_type().is_file() {
            return Err(BoundedReadError::NotRegularFile);
        }
        std::fs::File::open(path).map_err(map_open_io_error)?
    };
    let meta = file.metadata().map_err(BoundedReadError::Io)?;
    if !meta.is_file() {
        return Err(BoundedReadError::NotRegularFile);
    }
    Ok((file, meta))
}

fn read_open_regular_bounded(
    file: std::fs::File,
    meta: &std::fs::Metadata,
    max_bytes: usize,
) -> Result<Vec<u8>, BoundedReadError> {
    let limit_u64 = u64::try_from(max_bytes).unwrap_or(u64::MAX);
    if meta.len() > limit_u64 {
        return Err(BoundedReadError::TooLarge { limit: max_bytes });
    }
    let mut bytes = Vec::new();
    file.take(limit_u64.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(BoundedReadError::Io)?;
    if bytes.len() > max_bytes {
        return Err(BoundedReadError::TooLarge { limit: max_bytes });
    }
    Ok(bytes)
}

/// Open `path` read-only without following a final symlink or blocking on
/// FIFOs/special files, verifying `fstat` reports a regular file.
pub(crate) fn open_regular_nofollow(path: &Path) -> Result<std::fs::File, BoundedReadError> {
    open_regular_nofollow_with_meta(path).map(|(file, _)| file)
}

/// Open `path` via [`open_regular_nofollow`] and read at most `max_bytes`.
pub(crate) fn read_regular_nofollow_bounded(
    path: &Path,
    max_bytes: usize,
) -> Result<Vec<u8>, BoundedReadError> {
    let (file, meta) = open_regular_nofollow_with_meta(path)?;
    read_open_regular_bounded(file, &meta, max_bytes)
}

/// Open `path` via [`open_regular_nofollow`] and read at most `max_bytes` of UTF-8.
pub(crate) fn read_regular_nofollow_to_string_bounded(
    path: &Path,
    max_bytes: usize,
) -> Result<String, BoundedReadError> {
    let bytes = read_regular_nofollow_bounded(path, max_bytes)?;
    String::from_utf8(bytes).map_err(|err| {
        BoundedReadError::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, err))
    })
}

/// Atomically open a single-segment regular file `leaf` directly inside `dir`
/// without following symlinks on either `dir` or `leaf`, and read at most
/// `max_bytes`.
pub(crate) fn read_regular_nofollow_in_dir_bounded(
    dir: &Path,
    leaf: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, BoundedReadError> {
    let mut comps = Path::new(leaf).components();
    if !matches!(
        (comps.next(), comps.next()),
        (Some(Component::Normal(_)), None)
    ) {
        return Err(BoundedReadError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "file name must be a single path segment",
        )));
    }
    #[cfg(unix)]
    let file = {
        use rustix::fs::{open, openat, Mode, OFlags};

        let dir_fd = open(
            dir,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(map_open_errno)?;
        let file_fd = openat(
            &dir_fd,
            leaf,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(map_open_errno)?;
        std::fs::File::from(file_fd)
    };
    #[cfg(not(unix))]
    let file = {
        let dir_meta = std::fs::symlink_metadata(dir).map_err(map_open_io_error)?;
        if dir_meta.file_type().is_symlink() {
            return Err(BoundedReadError::Symlink);
        }
        if !dir_meta.file_type().is_dir() {
            return Err(BoundedReadError::Io(std::io::Error::new(
                std::io::ErrorKind::NotADirectory,
                "parent path is not a directory",
            )));
        }
        let candidate = dir.join(leaf);
        let lmeta = std::fs::symlink_metadata(&candidate).map_err(map_open_io_error)?;
        if lmeta.file_type().is_symlink() {
            return Err(BoundedReadError::Symlink);
        }
        let canon_dir = std::fs::canonicalize(dir).map_err(map_open_io_error)?;
        let canon_file = std::fs::canonicalize(&candidate).map_err(map_open_io_error)?;
        if !canon_file.starts_with(&canon_dir) {
            return Err(BoundedReadError::Symlink);
        }
        std::fs::File::open(&candidate).map_err(map_open_io_error)?
    };
    let meta = file.metadata().map_err(BoundedReadError::Io)?;
    if !meta.is_file() {
        return Err(BoundedReadError::NotRegularFile);
    }
    read_open_regular_bounded(file, &meta, max_bytes)
}

fn read_dotenv(path: &Path) -> BTreeMap<String, String> {
    read_regular_nofollow_to_string_bounded(path, MAX_DOTENV_BYTES)
        .map(|text| parse_dotenv(&text))
        .unwrap_or_default()
}

fn dotenv_mutex() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn update_dotenv_file_atomic(
    path: &Path,
    updates: &BTreeMap<String, String>,
    remove: &[&str],
) -> Result<(), String> {
    let _guard = dotenv_mutex().lock().unwrap_or_else(|e| e.into_inner());
    let (raw, existed) = match read_regular_nofollow_bounded(path, MAX_DOTENV_BYTES) {
        Ok(bytes) => (bytes, true),
        Err(BoundedReadError::NotFound) => (Vec::new(), false),
        Err(BoundedReadError::Symlink) => {
            return Err("Refusing to rewrite a symlinked .env file".to_owned());
        }
        Err(BoundedReadError::NotRegularFile) => {
            return Err("Refusing to rewrite a non-regular .env file".to_owned());
        }
        Err(BoundedReadError::TooLarge { .. }) => {
            return Err(".env exceeds maximum size limit".to_owned());
        }
        Err(BoundedReadError::Io(err)) => return Err(err.to_string()),
    };
    for (name, value) in updates {
        if !valid_dotenv_name(name)
            || has_forbidden_dotenv_char(value)
            || parse_dotenv(&format!("{name}={value}")).get(name) != Some(value)
        {
            return Err(format!(
                "Configuration value for {name} cannot round-trip through .env"
            ));
        }
    }
    let existing = String::from_utf8(raw)
        .map_err(|_| format!("{}: .env must be valid UTF-8", path.display()))?;
    let mut touched: BTreeSet<&str> = updates.keys().map(String::as_str).collect();
    for key in remove {
        touched.insert(*key);
    }
    let mut text = String::new();
    for line in existing.split_inclusive('\n') {
        let parsed = parse_dotenv(line);
        if parsed.keys().any(|k| touched.contains(k.as_str())) {
            continue;
        }
        text.push_str(line);
    }
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    for (name, value) in updates {
        text.push_str(name);
        text.push('=');
        text.push_str(value);
        text.push('\n');
    }
    let encoded = text.into_bytes();
    if encoded.len() > MAX_DOTENV_BYTES {
        return Err(".env exceeds maximum size limit".to_owned());
    }
    if existed && encoded == existing.as_bytes() {
        return Ok(());
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let suffix = random_hex(8).unwrap_or_else(|_| "0".to_owned());
    let temp = parent.join(format!(".env-{}-{suffix}.tmp", std::process::id()));
    let write_res = (|| -> std::io::Result<()> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&temp)?;
        file.write_all(&encoded)?;
        file.flush()?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temp, path)
    })();
    if write_res.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    write_res.map_err(|e| e.to_string())
}

fn read_panel_raw(config_dir: &Path) -> Map<String, Value> {
    let path = config_dir.join("database_panel.json");
    read_regular_nofollow_to_string_bounded(&path, crate::MAX_NATIVE_JSON_BODY_BYTES)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

fn preferences_from_panel_raw(raw: &Map<String, Value>) -> Value {
    let backup = raw
        .get("backup")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    json!({
        "backup": {
            "enabled": backup.get("enabled").and_then(Value::as_bool).unwrap_or(false),
            "directory": backup.get("directory").and_then(Value::as_str).unwrap_or(""),
        },
        "lastBackup": raw.get("lastBackup").cloned().unwrap_or(Value::Null),
    })
}

fn read_migration_checkpoint_from(data_dir: &Path) -> Value {
    let cp = data_dir.join("tofudb-import-checkpoint.json");
    read_regular_nofollow_to_string_bounded(&cp, crate::MAX_NATIVE_JSON_BODY_BYTES)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .unwrap_or(Value::Null)
}

fn read_storage_connection_doc(data_dir: &Path) -> Map<String, Value> {
    for filename in ["native-storage-connection.json", "storage-connection.json"] {
        let path = data_dir.join(filename);
        if let Ok(text) =
            read_regular_nofollow_to_string_bounded(&path, crate::MAX_NATIVE_JSON_BODY_BYTES)
        {
            if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&text) {
                return obj;
            }
        }
    }
    Map::new()
}

struct ComputedPathsState {
    fastpath: Value,
    search_projection: Value,
    fastpath_restart_required: bool,
    projection_restart_required: bool,
}

fn compute_paths_state(
    panel_raw: &Map<String, Value>,
    dotenv: &BTreeMap<String, String>,
    conn_doc: &Map<String, Value>,
    data_dir: &Path,
    fastpath_locked: bool,
    env: &PanelEnv,
) -> ComputedPathsState {
    let backend = env.backend;
    let panel_fp = panel_raw.get("fastPath").and_then(Value::as_object);
    let panel_fp_enabled = panel_fp
        .and_then(|m| m.get("enabled"))
        .and_then(Value::as_bool);
    let panel_fp_dir = panel_fp
        .and_then(|m| m.get("directory"))
        .and_then(Value::as_str)
        .map(str::trim)
        .map(str::to_owned);

    let (
        fp_kind,
        fp_mode,
        fp_enabled,
        fp_dir,
        active_fp,
        active_fp_dir,
        fp_restart,
        auth_path,
        shadow_path,
    ) = if backend == "tofudb" {
        let dotenv_dir = dotenv
            .get("TOFU_DB_FASTPATH_DIR")
            .map(|s| s.trim().to_owned())
            .unwrap_or_default();
        let saved_dir = if panel_fp_enabled.is_some() {
            panel_fp_dir.unwrap_or_default()
        } else {
            dotenv_dir
        };
        let saved_enabled = panel_fp_enabled.unwrap_or(!saved_dir.is_empty());
        let saved_mode = if saved_enabled { "on" } else { "off" };

        let native_fp_witness = conn_doc.get("nativeFastpath").and_then(Value::as_object);
        let active = native_fp_witness
            .and_then(|w| w.get("active"))
            .and_then(Value::as_bool)
            .unwrap_or(fastpath_locked);
        let active_dir = native_fp_witness
            .and_then(|w| {
                w.get("directory")
                    .or_else(|| w.get("root"))
                    .and_then(Value::as_str)
            })
            .map(str::trim)
            .unwrap_or("")
            .to_owned();
        let launched_enabled = active || !env.db_fastpath_dir.is_empty();
        let launched_dir = if !active_dir.is_empty() {
            active_dir.clone()
        } else {
            env.db_fastpath_dir.clone()
        };
        let restart =
            (saved_enabled != launched_enabled) || (saved_enabled && saved_dir != launched_dir);
        let authority_path = data_dir
            .join("tofudb-authority")
            .to_string_lossy()
            .into_owned();
        let shadow = native_fp_witness
            .and_then(|w| w.get("shadowPath").and_then(Value::as_str))
            .unwrap_or("")
            .to_owned();
        (
            "native",
            saved_mode,
            saved_enabled,
            saved_dir,
            active,
            active_dir,
            restart,
            authority_path,
            shadow,
        )
    } else {
        let dotenv_mode = dotenv
            .get("TOFU_STORAGE_FASTPATH")
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_default();
        let dotenv_dir = dotenv
            .get("TOFU_STORAGE_FASTPATH_DIR")
            .map(|s| s.trim().to_owned())
            .unwrap_or_default();
        let saved_enabled = panel_fp_enabled.unwrap_or({
            matches!(
                dotenv_mode.as_str(),
                "auto" | "required" | "on" | "1" | "true"
            )
        });
        let saved_dir = if panel_fp_enabled.is_some() {
            panel_fp_dir.unwrap_or_default()
        } else {
            dotenv_dir
        };
        let saved_mode = if !saved_enabled {
            "off"
        } else if dotenv_mode == "required" {
            "required"
        } else {
            "auto"
        };
        let launched_enabled = matches!(
            env.storage_fastpath_mode.as_str(),
            "auto" | "required" | "on" | "1" | "true"
        );
        let active_dir = if launched_enabled {
            env.storage_fastpath_dir.clone()
        } else {
            String::new()
        };
        let restart = (saved_enabled != launched_enabled)
            || (saved_enabled && saved_dir != env.storage_fastpath_dir);
        let authority_path = data_dir.join("tofu.db").to_string_lossy().into_owned();
        (
            "sqlite",
            saved_mode,
            saved_enabled,
            saved_dir,
            launched_enabled,
            active_dir,
            restart,
            authority_path,
            String::new(),
        )
    };

    let locked = backend == "tofudb" && fastpath_locked;
    let lock_reason = if locked {
        "Native Fast Path is active or fenced by a retained FASTPATH marker."
    } else {
        ""
    };
    let fastpath = json!({
        "supported": true,
        "kind": fp_kind,
        "mode": fp_mode,
        "enabled": fp_enabled,
        "active": active_fp,
        "directory": fp_dir,
        "activeDirectory": active_fp_dir,
        "restartRequired": fp_restart,
        "locked": locked,
        "lockReason": lock_reason,
        "authorityPath": auth_path,
        "shadowPath": shadow_path,
    });

    let default_projection_dir = data_dir
        .join("projections")
        .join("tofudb-search")
        .to_string_lossy()
        .into_owned();
    let env_override = !env.search_projection_env_dir.is_empty();
    let configured_dir = panel_raw
        .get("searchProjection")
        .and_then(Value::as_object)
        .and_then(|m| m.get("directory"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let conn_projection_dir = conn_doc
        .get("searchProjectionDirectory")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let active_projection_dir = if env_override {
        env.search_projection_env_dir.clone()
    } else if !conn_projection_dir.is_empty() {
        conn_projection_dir
    } else {
        default_projection_dir.clone()
    };
    let pending_projection_dir = if env_override {
        env.search_projection_env_dir.clone()
    } else if !configured_dir.is_empty() {
        configured_dir.clone()
    } else {
        default_projection_dir.clone()
    };
    let projection_restart =
        backend == "tofudb" && !env_override && pending_projection_dir != active_projection_dir;

    let search_projection = json!({
        "supported": backend == "tofudb",
        "required": backend == "tofudb",
        "directory": active_projection_dir,
        "configuredDirectory": configured_dir,
        "defaultDirectory": default_projection_dir,
        "pendingDirectory": pending_projection_dir,
        "effectiveDirectory": active_projection_dir,
        "envOverride": env_override,
        "restartRequired": projection_restart,
    });

    ComputedPathsState {
        fastpath,
        search_projection,
        fastpath_restart_required: fp_restart,
        projection_restart_required: projection_restart,
    }
}

struct PathValidationFailure {
    status: StatusCode,
    code: &'static str,
    detail: String,
}

fn validate_target_directory(
    raw_dir: &str,
    data_dir: &Path,
    require_fastpath_space: bool,
    reject_native_fastpath_mounts: bool,
) -> Result<String, PathValidationFailure> {
    if raw_dir.len() > 4096
        || raw_dir.contains('\0')
        || raw_dir.contains('\n')
        || raw_dir.contains('\r')
    {
        return Err(PathValidationFailure {
            status: StatusCode::BAD_REQUEST,
            code: "bad_request",
            detail: "directory must be a valid string path".to_owned(),
        });
    }
    let target = Path::new(raw_dir);
    if !target.is_absolute() {
        return Err(PathValidationFailure {
            status: StatusCode::BAD_REQUEST,
            code: "bad_request",
            detail: "directory must be absolute".to_owned(),
        });
    }
    if target
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(PathValidationFailure {
            status: StatusCode::BAD_REQUEST,
            code: "bad_request",
            detail: "directory must not contain '..' segments".to_owned(),
        });
    }

    // Reject symlinks anywhere along the path and reject existing non-directories.
    let mut prefix = PathBuf::new();
    for comp in target.components() {
        prefix.push(comp.as_os_str());
        if let Ok(meta) = std::fs::symlink_metadata(&prefix) {
            if meta.file_type().is_symlink() {
                return Err(PathValidationFailure {
                    status: StatusCode::BAD_REQUEST,
                    code: "path_symlink_rejected",
                    detail: "Target directory must not be or traverse a symlink".to_owned(),
                });
            }
            if prefix == target && !meta.file_type().is_dir() {
                return Err(PathValidationFailure {
                    status: StatusCode::BAD_REQUEST,
                    code: "path_not_directory",
                    detail: "Target path exists and is not a directory".to_owned(),
                });
            }
        }
    }

    let resolved_target = resolve_realpath_lexical(target);
    let resolved_data = resolve_realpath_lexical(data_dir);
    let resolved_authority = resolve_realpath_lexical(&data_dir.join("tofudb-authority"));
    if paths_overlap(&resolved_target, &resolved_data)
        || paths_overlap(&resolved_target, &resolved_authority)
    {
        return Err(PathValidationFailure {
            status: StatusCode::BAD_REQUEST,
            code: "path_overlaps_authority",
            detail: "Target directory must not overlap the data or authority directory".to_owned(),
        });
    }

    if reject_native_fastpath_mounts {
        let vol = describe_volume_for_path(&resolved_target);
        if volume_is_rejected_for_native_fastpath(&vol) {
            return Err(PathValidationFailure {
                status: StatusCode::BAD_REQUEST,
                code: "fastpath_mount_unsupported",
                detail: format!(
                    "Native TofuDB fastPath requires a persistent local filesystem (got {} / {})",
                    vol.filesystem_type, vol.persistence
                ),
            });
        }
    }

    if let Err(err) = std::fs::create_dir_all(target) {
        return Err(PathValidationFailure {
            status: StatusCode::BAD_REQUEST,
            code: "path_not_writable",
            detail: format!("Could not create target directory: {err}"),
        });
    }
    match std::fs::symlink_metadata(target) {
        Ok(meta) if meta.file_type().is_dir() && !meta.file_type().is_symlink() => {}
        _ => {
            return Err(PathValidationFailure {
                status: StatusCode::BAD_REQUEST,
                code: "path_symlink_rejected",
                detail: "Target path is not a real directory".to_owned(),
            })
        }
    }

    // Disposable write + unlink probe.
    let suffix = random_hex(8).unwrap_or_else(|_| "probe".to_owned());
    let probe_path = target.join(format!(".tofu-path-probe-{}-{suffix}", std::process::id()));
    let probe_res = (|| -> std::io::Result<()> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&probe_path)?;
        file.write_all(b"tofu-path-probe\n")?;
        file.flush()?;
        drop(file);
        std::fs::remove_file(&probe_path)
    })();
    if let Err(err) = probe_res {
        let _ = std::fs::remove_file(&probe_path);
        return Err(PathValidationFailure {
            status: StatusCode::BAD_REQUEST,
            code: "path_not_writable",
            detail: format!("Target directory write probe failed: {err}"),
        });
    }

    let free_bytes = free_bytes_for_path(target).map_err(|detail| PathValidationFailure {
        status: StatusCode::BAD_REQUEST,
        code: "path_unusable",
        detail,
    })?;
    if require_fastpath_space && free_bytes < MIN_FASTPATH_FREE_BYTES {
        return Err(PathValidationFailure {
            status: StatusCode::BAD_REQUEST,
            code: "insufficient_free_space",
            detail: format!(
                "fastPath target directory requires at least 2 GiB free space (available: {free_bytes} bytes)"
            ),
        });
    }

    Ok(resolve_realpath_lexical(target)
        .to_string_lossy()
        .into_owned())
}

fn probe_candidate_entry(path: &Path, is_current: bool) -> Value {
    let exists = path.is_dir();
    let writable = exists
        && std::fs::metadata(path)
            .map(|m| !m.permissions().readonly())
            .unwrap_or(false);
    let path_str = path.to_string_lossy().into_owned();
    let vol = describe_volume_for_path(path);
    let free_bytes = if exists {
        free_bytes_for_path(path).unwrap_or(0)
    } else {
        0
    };
    let volatile = vol.persistence == "ephemeral" || vol.storage_class == "memory-filesystem";
    json!({
        "path": path_str,
        "writable": writable,
        "storageClass": vol.storage_class,
        "filesystemType": vol.filesystem_type,
        "persistence": vol.persistence,
        "freeBytes": free_bytes,
        "latencyMs": 0.1,
        "volatile": volatile,
        "isCurrent": is_current,
        "limitations": [],
        "recommended": false,
    })
}

pub(crate) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    peer_ip: Option<IpAddr>,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    match (method, path) {
        (&Method::GET | &Method::HEAD, "/api/v4/database/status") => {
            handle_database_status(routes, method, path, headers, principal, request_id).await
        }
        (&Method::GET | &Method::HEAD, "/api/v4/database/paths") => {
            handle_database_paths_get(routes, method, path, headers, principal, request_id).await
        }
        (&Method::POST, "/api/v4/database/paths") => {
            handle_database_paths_post(routes, method, path, headers, body, principal, request_id)
                .await
        }
        (&Method::POST, "/api/v4/database/backup") => {
            handle_database_backup(routes, method, path, headers, body, principal, request_id).await
        }
        (&Method::POST, "/api/v4/database/backend") => {
            handle_database_backend(routes, method, path, headers, body, principal, request_id)
        }
        (&Method::POST, "/api/v4/update/restart") => {
            handle_update_lifecycle(
                routes, method, path, headers, body, peer_ip, principal, request_id, "restart",
            )
            .await
        }
        (&Method::POST, "/api/v4/update/shutdown") => {
            handle_update_lifecycle(
                routes, method, path, headers, body, peer_ip, principal, request_id, "shutdown",
            )
            .await
        }
        _ => None,
    }
}

async fn handle_database_status(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    handle_database_status_with_env(
        routes,
        method,
        path,
        headers,
        principal,
        request_id,
        &PanelEnv::from_process(),
    )
    .await
}

async fn handle_database_status_with_env(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
    env: &PanelEnv,
) -> Option<Response<BoxBody>> {
    if let Err(resp) = require_admin_personal(method, path, principal, request_id) {
        return Some(resp);
    }
    let backend = env.backend;
    let ready = match routes.query("system.health", Map::new()).await {
        Ok(val) => val.get("ready").and_then(Value::as_bool).unwrap_or(true),
        Err(err)
            if matches!(
                err.code.as_str(),
                "unknown_operation" | "unsupported_operation"
            ) =>
        {
            routes
                .query("system.schema_version", Map::new())
                .await
                .is_ok()
        }
        Err(_) => false,
    };

    let data_dir = routes.data_dir();
    let config_dir = routes.config_dir();
    let project_root = routes.project_root_override.clone();
    let env_clone = env.clone();
    let snapshot = crate::spawn_blocking(move || {
        let tofudb_has_data =
            data_dir.join("tofudb").is_dir() || data_dir.join("tofudb-authority").is_dir();
        let sqlite_has_data = data_dir.join("tofu.db").is_file();
        let fastpath_locked = data_dir.join("tofudb-authority/FASTPATH").exists();
        let panel_raw = read_panel_raw(&config_dir);
        let preferences = preferences_from_panel_raw(&panel_raw);
        let dotenv = project_root
            .as_ref()
            .map(|root| read_dotenv(&root.join(".env")))
            .unwrap_or_default();
        let conn_doc = read_storage_connection_doc(&data_dir);
        let migration = read_migration_checkpoint_from(&data_dir);
        let vol = describe_volume_for_path(&data_dir);
        let paths_state = compute_paths_state(
            &panel_raw,
            &dotenv,
            &conn_doc,
            &data_dir,
            fastpath_locked,
            &env_clone,
        );
        let data_path_str = data_dir.to_string_lossy().into_owned();
        (
            tofudb_has_data,
            sqlite_has_data,
            preferences,
            migration,
            vol,
            paths_state,
            data_path_str,
        )
    })
    .await;

    let (tofudb_has_data, sqlite_has_data, preferences, migration, vol, paths_state, data_path_str) =
        match snapshot {
            Ok(values) => values,
            Err(err) => {
                return Some(v4_internal_error(
                    method,
                    &format!("Failed to inspect database status: {err}"),
                    path,
                    request_id,
                ))
            }
        };

    let payload = json!({
        "engine": {
            "backend": backend,
            "ready": ready,
            "dataDir": data_path_str,
            "storageClass": vol.storage_class,
            "filesystemType": vol.filesystem_type,
            "persistence": vol.persistence,
            "deploymentMode": "personal",
        },
        "fastpath": paths_state.fastpath,
        "searchProjection": paths_state.search_projection,
        "backends": {
            "tofudb": {
                "active": backend == "tofudb",
                "available": true,
                "hasData": tofudb_has_data,
            },
            "sqlite": {
                "active": backend == "sqlite",
                "available": true,
                "hasData": sqlite_has_data,
            },
        },
        "preferences": preferences,
        "migration": migration,
    });
    Some(v4_conditional_read_response(
        method, headers, &payload, request_id,
    ))
}

async fn handle_database_paths_get(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if let Err(resp) = require_admin_personal(method, path, principal, request_id) {
        return Some(resp);
    }
    let data_dir = routes.data_dir();
    let candidates = crate::spawn_blocking(move || {
        let mut out = vec![probe_candidate_entry(&data_dir, true)];
        for extra in ["/tmp", "/dev/shm"] {
            let p = PathBuf::from(extra);
            if p.is_dir() && p != data_dir {
                out.push(probe_candidate_entry(&p, false));
            }
        }
        out
    })
    .await
    .unwrap_or_default();
    Some(v4_conditional_read_response(
        method,
        headers,
        &json!({
            "probedAt": now_seconds(),
            "inProgress": false,
            "candidates": candidates,
            "recommendedPath": null,
        }),
        request_id,
    ))
}

async fn handle_database_paths_post(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    handle_database_paths_post_with_env(
        routes,
        method,
        path,
        headers,
        body,
        principal,
        request_id,
        &PanelEnv::from_process(),
    )
    .await
}

async fn handle_database_paths_post_with_env(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
    env: &PanelEnv,
) -> Option<Response<BoxBody>> {
    if let Err(resp) = require_admin_personal(method, path, principal, request_id) {
        return Some(resp);
    }
    let parsed = match parse_json_body(
        body,
        headers,
        true,
        true,
        Some(&["fastPath", "searchProjection"]),
    ) {
        Ok(m) => m,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };
    if parsed.len() != 1 {
        return Some(v4_bad_request(
            method,
            "Provide exactly one of fastPath or searchProjection",
            path,
            request_id,
        ));
    }

    let backend = env.backend;
    let data_dir = routes.data_dir();
    let config_dir = routes.config_dir();
    let project_root = routes.project_root_override.clone();

    if let Some(proj) = parsed.get("searchProjection") {
        let Some(obj) = proj.as_object() else {
            return Some(v4_bad_request(
                method,
                "searchProjection requires a string directory",
                path,
                request_id,
            ));
        };
        if obj.len() != 1 || !obj.get("directory").is_some_and(Value::is_string) {
            return Some(v4_bad_request(
                method,
                "searchProjection requires a string directory",
                path,
                request_id,
            ));
        }
        if backend != "tofudb" {
            return Some(v4_problem_with_code(
                method,
                StatusCode::CONFLICT,
                "search_projection_unsupported",
                "search projection configuration requires TofuDB",
                path,
                request_id,
            ));
        }
        if !env.search_projection_env_dir.is_empty() {
            return Some(v4_problem_with_code(
                method,
                StatusCode::CONFLICT,
                "search_projection_env_override",
                "TOFUDB_SEARCH_PROJECTION_DIR environment variable overrides search projection placement",
                path,
                request_id,
            ));
        }
        let raw_dir = obj
            .get("directory")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        if raw_dir.len() > 4096 || raw_dir.contains('\0') {
            return Some(v4_bad_request(
                method,
                "searchProjection.directory must be a valid string path",
                path,
                request_id,
            ));
        }
        if !raw_dir.is_empty() && !Path::new(&raw_dir).is_absolute() {
            return Some(v4_bad_request(
                method,
                "searchProjection.directory must be absolute",
                path,
                request_id,
            ));
        }

        let env_clone = env.clone();
        let outcome = crate::spawn_blocking(move || {
            let final_dir = if raw_dir.is_empty() {
                String::new()
            } else {
                validate_target_directory(&raw_dir, &data_dir, false, false)?
            };
            let panel_path = config_dir.join("database_panel.json");
            let dir_for_panel = final_dir.clone();
            let panel_raw = update_json_file_atomic(
                &panel_path,
                json!({}),
                false,
                move |current| -> Result<(Option<Value>, Map<String, Value>), String> {
                    let mut root = match current {
                        Value::Object(m) => m,
                        _ => Map::new(),
                    };
                    root.insert(
                        "searchProjection".to_owned(),
                        json!({ "directory": dir_for_panel }),
                    );
                    Ok((Some(Value::Object(root.clone())), root))
                },
            )
            .map_err(|err| {
                eprintln!(
                    "[database_panel] search_projection persist failed path={} detail={err:?}",
                    panel_path.display()
                );
                PathValidationFailure {
                    status: StatusCode::INTERNAL_SERVER_ERROR,
                    code: "internal_error",
                    detail: "Failed to persist database panel configuration".to_owned(),
                }
            })?;

            if let Some(root) = project_root.as_ref() {
                let mut updates = BTreeMap::new();
                updates.insert("TOFU_INDEX_FASTPATH".to_owned(), "auto".to_owned());
                update_dotenv_file_atomic(&root.join(".env"), &updates, &[]).map_err(|detail| {
                    PathValidationFailure {
                        status: StatusCode::INTERNAL_SERVER_ERROR,
                        code: "internal_error",
                        detail,
                    }
                })?;
            }

            let dotenv = project_root
                .as_ref()
                .map(|root| read_dotenv(&root.join(".env")))
                .unwrap_or_default();
            let conn_doc = read_storage_connection_doc(&data_dir);
            let fastpath_locked = data_dir.join("tofudb-authority/FASTPATH").exists();
            let computed = compute_paths_state(
                &panel_raw,
                &dotenv,
                &conn_doc,
                &data_dir,
                fastpath_locked,
                &env_clone,
            );
            Ok::<_, PathValidationFailure>(computed)
        })
        .await;

        return match outcome {
            Ok(Ok(computed)) => Some(v4_json_response(
                method,
                StatusCode::OK,
                &json!({
                    "ok": true,
                    "restartRequired": computed.projection_restart_required,
                    "searchProjection": computed.search_projection,
                }),
                request_id,
            )),
            Ok(Err(failure)) => Some(v4_problem_with_code(
                method,
                failure.status,
                failure.code,
                &failure.detail,
                path,
                request_id,
            )),
            Err(err) => Some(v4_internal_error(
                method,
                &format!("Database path validation task failed: {err}"),
                path,
                request_id,
            )),
        };
    }

    if let Some(fp) = parsed.get("fastPath") {
        let Some(obj) = fp.as_object() else {
            return Some(v4_bad_request(
                method,
                "fastPath requires a boolean enabled",
                path,
                request_id,
            ));
        };
        let keys_ok = obj.contains_key("enabled")
            && obj.get("enabled").is_some_and(Value::is_boolean)
            && obj.keys().all(|k| k == "enabled" || k == "directory");
        if !keys_ok {
            return Some(v4_bad_request(
                method,
                "fastPath requires a boolean enabled",
                path,
                request_id,
            ));
        }
        let enabled = obj.get("enabled").and_then(Value::as_bool).unwrap_or(false);
        let raw_dir = match obj.get("directory") {
            None => String::new(),
            Some(dir_val) => {
                let Some(dir) = dir_val.as_str() else {
                    return Some(v4_bad_request(
                        method,
                        "fastPath.directory must be a valid string path",
                        path,
                        request_id,
                    ));
                };
                let trimmed = dir.trim();
                if trimmed.len() > 4096 || trimmed.contains('\0') {
                    return Some(v4_bad_request(
                        method,
                        "fastPath.directory must be a valid string path",
                        path,
                        request_id,
                    ));
                }
                if !trimmed.is_empty() && !Path::new(trimmed).is_absolute() {
                    return Some(v4_bad_request(
                        method,
                        "fastPath.directory must be absolute",
                        path,
                        request_id,
                    ));
                }
                trimmed.to_owned()
            }
        };
        if backend == "tofudb" && enabled && raw_dir.is_empty() {
            return Some(v4_bad_request(
                method,
                "fastPath.directory is required when enabling native TofuDB fastPath",
                path,
                request_id,
            ));
        }

        let env_clone = env.clone();
        let outcome = crate::spawn_blocking(move || {
            let fastpath_locked =
                backend == "tofudb" && data_dir.join("tofudb-authority/FASTPATH").exists();
            if fastpath_locked {
                return Err(PathValidationFailure {
                    status: StatusCode::CONFLICT,
                    code: "fastpath_locked",
                    detail: "Native Fast Path is active or fenced by a retained FASTPATH marker; export and retire it offline before changing or disabling.".to_owned(),
                });
            }

            let final_dir = if !enabled || raw_dir.is_empty() {
                String::new()
            } else {
                validate_target_directory(&raw_dir, &data_dir, true, backend == "tofudb")?
            };

            let panel_path = config_dir.join("database_panel.json");
            let dir_for_panel = final_dir.clone();
            let panel_raw = update_json_file_atomic(
                &panel_path,
                json!({}),
                false,
                move |current| -> Result<(Option<Value>, Map<String, Value>), String> {
                    let mut root = match current {
                        Value::Object(m) => m,
                        _ => Map::new(),
                    };
                    root.insert(
                        "fastPath".to_owned(),
                        json!({
                            "enabled": enabled,
                            "directory": dir_for_panel,
                        }),
                    );
                    Ok((Some(Value::Object(root.clone())), root))
                },
            )
            .map_err(|err| {
                eprintln!(
                    "[database_panel] fast_path persist failed path={} detail={err:?}",
                    panel_path.display()
                );
                PathValidationFailure {
                    status: StatusCode::INTERNAL_SERVER_ERROR,
                    code: "internal_error",
                    detail: "Failed to persist database panel configuration".to_owned(),
                }
            })?;

            if let Some(root) = project_root.as_ref() {
                let mut updates = BTreeMap::new();
                let mut remove: Vec<&str> = Vec::new();
                if backend == "tofudb" {
                    if enabled && !final_dir.is_empty() {
                        updates.insert("TOFU_DB_FASTPATH_DIR".to_owned(), final_dir.clone());
                    } else {
                        remove.push("TOFU_DB_FASTPATH_DIR");
                    }
                } else if enabled {
                    updates.insert("TOFU_STORAGE_FASTPATH".to_owned(), "auto".to_owned());
                    if !final_dir.is_empty() {
                        updates.insert("TOFU_STORAGE_FASTPATH_DIR".to_owned(), final_dir.clone());
                    } else {
                        remove.push("TOFU_STORAGE_FASTPATH_DIR");
                    }
                } else {
                    updates.insert("TOFU_STORAGE_FASTPATH".to_owned(), "off".to_owned());
                    remove.push("TOFU_STORAGE_FASTPATH_DIR");
                }
                update_dotenv_file_atomic(&root.join(".env"), &updates, &remove).map_err(
                    |detail| PathValidationFailure {
                        status: StatusCode::INTERNAL_SERVER_ERROR,
                        code: "internal_error",
                        detail,
                    },
                )?;
            }

            let dotenv = project_root
                .as_ref()
                .map(|root| read_dotenv(&root.join(".env")))
                .unwrap_or_default();
            let conn_doc = read_storage_connection_doc(&data_dir);
            let computed = compute_paths_state(
                &panel_raw,
                &dotenv,
                &conn_doc,
                &data_dir,
                fastpath_locked,
                &env_clone,
            );
            Ok::<_, PathValidationFailure>(computed)
        })
        .await;

        return match outcome {
            Ok(Ok(computed)) => Some(v4_json_response(
                method,
                StatusCode::OK,
                &json!({
                    "ok": true,
                    "restartRequired": computed.fastpath_restart_required,
                    "fastpath": computed.fastpath,
                }),
                request_id,
            )),
            Ok(Err(failure)) => Some(v4_problem_with_code(
                method,
                failure.status,
                failure.code,
                &failure.detail,
                path,
                request_id,
            )),
            Err(err) => Some(v4_internal_error(
                method,
                &format!("Database path validation task failed: {err}"),
                path,
                request_id,
            )),
        };
    }

    Some(v4_bad_request(
        method,
        "Provide exactly one of fastPath or searchProjection",
        path,
        request_id,
    ))
}

async fn handle_database_backup(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if let Err(resp) = require_admin_personal(method, path, principal, request_id) {
        return Some(resp);
    }
    let parsed = match parse_json_body(body, headers, false, false, Some(&["directory"])) {
        Ok(m) => m,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };
    let req_dir = parsed
        .get("directory")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let config_dir = routes.config_dir();
    let prefs =
        crate::spawn_blocking(move || preferences_from_panel_raw(&read_panel_raw(&config_dir)))
            .await
            .unwrap_or_else(
                |_| json!({"backup": {"enabled": false, "directory": ""}, "lastBackup": null}),
            );
    let target_dir = if !req_dir.is_empty() {
        req_dir
    } else {
        prefs
            .get("backup")
            .and_then(|b| b.get("directory"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned()
    };
    if target_dir.is_empty() {
        return Some(v4_bad_request(
            method,
            "No backup directory configured",
            path,
            request_id,
        ));
    }
    let dir_path = Path::new(&target_dir);
    if !dir_path.is_absolute() {
        return Some(v4_bad_request(
            method,
            "backup directory must be absolute",
            path,
            request_id,
        ));
    }
    let mut rpc_payload = Map::new();
    rpc_payload.insert("destination_dir".to_owned(), Value::String(target_dir));
    match routes.command("system.backup", rpc_payload, None).await {
        Ok(val) => Some(v4_json_response(
            method,
            StatusCode::OK,
            &json!({ "backup": val }),
            request_id,
        )),
        Err(err) => Some(v4_storage_problem(method, &err, path, request_id, false)),
    }
}

fn handle_database_backend(
    _routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if let Err(resp) = require_admin_personal(method, path, principal, request_id) {
        return Some(resp);
    }
    let parsed = match parse_json_body(body, headers, false, false, Some(&["backend", "migrate"])) {
        Ok(m) => m,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };
    let target = parsed
        .get("backend")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if !matches!(target.as_str(), "tofudb" | "sqlite") {
        return Some(v4_problem_with_code(
            method,
            StatusCode::BAD_REQUEST,
            "invalid_backend",
            &format!("unknown backend: '{target}'"),
            path,
            request_id,
        ));
    }
    let current = active_backend_name();
    if target == current {
        return Some(v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "already_active",
            &format!("{target} is already active"),
            path,
            request_id,
        ));
    }
    Some(v4_problem_with_code(
        method,
        StatusCode::CONFLICT,
        "database_backend_switch_unavailable",
        "Switching the storage backend needs the lifecycle manager",
        path,
        request_id,
    ))
}

async fn handle_update_lifecycle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    peer_ip: Option<IpAddr>,
    principal: Option<&AuthContext>,
    request_id: &str,
    action: &'static str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    if !principal.is_some_and(|p| p.has_scope(ADMIN_SCOPE)) {
        return Some(v4_forbidden(
            method,
            "Admin scope required",
            path,
            request_id,
        ));
    }
    let allowed: &[&str] = if action == "restart" {
        &["approvalId", "approval_id", "convId", "conv_id", "force"]
    } else {
        &["approvalId", "approval_id", "convId", "conv_id"]
    };
    let parsed = match parse_json_body(body, headers, false, false, Some(allowed)) {
        Ok(m) => m,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };
    let approval_id = parsed
        .get("approvalId")
        .or_else(|| parsed.get("approval_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let conv_id = parsed
        .get("convId")
        .or_else(|| parsed.get("conv_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let force = parsed
        .get("force")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let approvals_path = routes.data_dir().join("lifecycle_approvals.json");
    if approval_id.is_empty() {
        let ua = headers
            .get(http::header::USER_AGENT)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_owned();
        let has_cred = headers.contains_key(http::header::AUTHORIZATION)
            || headers.contains_key(http::header::COOKIE);
        let remote_addr = peer_ip.map(|ip| ip.to_string()).unwrap_or_default();
        let origin = json!({
            "ua": ua,
            "remote_addr": remote_addr,
            "conv_id": conv_id,
            "force": force,
            "running_tasks": 0,
            "credential": has_cred,
        });
        let Ok(new_id) = random_hex(12) else {
            return Some(v4_internal_error(
                method,
                "Could not generate an approval ID",
                path,
                request_id,
            ));
        };
        let now_s = now_seconds();
        let rec = json!({
            "id": new_id,
            "action": action,
            "status": "pending",
            "requested_at": now_s,
            "expires_at": now_s + APPROVAL_TTL_SEC,
            "origin": origin,
        });
        let rec_clone = rec.clone();
        let res = crate::spawn_blocking(move || {
            update_json_file_atomic(&approvals_path, json!({"records": []}), true, |mut root| {
                let records = root
                    .as_object_mut()
                    .ok_or(())?
                    .entry("records")
                    .or_insert_with(|| json!([]))
                    .as_array_mut()
                    .ok_or(())?;
                records.push(rec_clone);
                if records.len() > APPROVAL_HISTORY_CAP {
                    if let Some(settled) = records.iter().position(|r| {
                        matches!(
                            r["status"].as_str(),
                            Some("consumed" | "denied" | "expired")
                        )
                    }) {
                        records.remove(settled);
                    }
                }
                Ok::<_, ()>((Some(root), ()))
            })
        })
        .await;
        if !matches!(res, Ok(Ok(()))) {
            return Some(v4_internal_error(
                method,
                "Could not register the lifecycle approval",
                path,
                request_id,
            ));
        }
        let rec_id = rec.get("id").and_then(Value::as_str).unwrap_or("");
        return Some(v4_json_response(
            method,
            StatusCode::ACCEPTED,
            &json!({
                "needsApproval": true,
                "pendingApproval": rec,
                "message": format!(
                    "A live-server {action} requires HUMAN approval. The request was registered as pending; approve it in the Tofu UI (Settings → 更新/Update), then retry with {{\"approvalId\": \"{rec_id}\"}}."
                ),
            }),
            request_id,
        ));
    }

    if !matches!(action, "restart" | "shutdown") {
        return Some(v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "lifecycle_action_unavailable",
            "Unsupported lifecycle action",
            path,
            request_id,
        ));
    }
    let Some(port) = routes.restart_supervisor_port() else {
        return Some(v4_problem_with_code(
            method,
            StatusCode::SERVICE_UNAVAILABLE,
            "restart_supervisor_unavailable",
            "No restart supervisor is attached.",
            path,
            request_id,
        ));
    };
    if action == "restart" && !force {
        let query = Map::from_iter([
            ("user_id".to_owned(), json!(owner_id)),
            (
                "task_kinds".to_owned(),
                json!([super::conversations::CONVERSATION_TASK_KIND]),
            ),
        ]);
        match routes.query("worker_job.active.list", query).await {
            Ok(Value::Array(rows)) => {
                let siblings: Vec<_> = rows
                    .iter()
                    .filter(|row| {
                        conv_id.is_empty()
                            || row
                                .get("conversationId")
                                .or_else(|| row.get("convId"))
                                .and_then(Value::as_str)
                                != Some(conv_id.as_str())
                    })
                    .map(|row| json!({"taskId": row["taskId"], "convId": row["conversationId"]}))
                    .collect();
                if !siblings.is_empty() {
                    let mut extensions = Map::new();
                    extensions.insert("needsForce".to_owned(), Value::Bool(true));
                    extensions.insert("runningTasks".to_owned(), Value::Array(siblings));
                    return Some(v4_problem_with_extensions(
                        method,
                        StatusCode::CONFLICT,
                        "restart_running_tasks",
                        "Restart confirmation required",
                        "Other conversations have active tasks.",
                        path,
                        request_id,
                        &extensions,
                    ));
                }
            }
            _ => {
                return Some(v4_problem_with_code(
                    method,
                    StatusCode::SERVICE_UNAVAILABLE,
                    "restart_activity_unavailable",
                    "The server could not check for other running tasks.",
                    path,
                    request_id,
                ))
            }
        }
    }

    let claim_path = approvals_path.clone();
    let claim_id = approval_id.clone();
    let requested_at = match crate::spawn_blocking(move || {
        lifecycle_restart::claim(&claim_path, &claim_id, action)
    })
    .await
    {
        Ok(Ok(requested_at)) => requested_at,
        Ok(Err(ApprovalError::Missing)) => {
            return Some(v4_conflict(
                method,
                &format!("A current, unused {action} approval is required."),
                path,
                request_id,
            ))
        }
        _ => {
            return Some(v4_internal_error(
                method,
                &format!("Could not consume the {action} approval"),
                path,
                request_id,
            ))
        }
    };
    let project = routes.project_root();
    let submission = if action == "shutdown" {
        lifecycle_restart::submit_shutdown(port, &project).await
    } else {
        lifecycle_restart::submit(port, &project, requested_at).await
    };
    match submission {
        Submission::Accepted => {
            let body = if action == "shutdown" {
                json!({"shutdownAccepted": true, "ok": true, "previousBootId": super::non_v4::boot_id()})
            } else {
                json!({"restartAccepted": true, "previousBootId": super::non_v4::boot_id()})
            };
            Some(v4_json_response(
                method,
                StatusCode::ACCEPTED,
                &body,
                request_id,
            ))
        }
        Submission::Refused(detail) => {
            if !matches!(
                crate::spawn_blocking(move || lifecycle_restart::release(
                    &approvals_path,
                    &approval_id,
                    action,
                    requested_at
                ))
                .await,
                Ok(Ok(()))
            ) {
                return Some(v4_internal_error(
                    method,
                    &format!(
                        "The manager refused {action} and the approval could not be restored."
                    ),
                    path,
                    request_id,
                ));
            }
            Some(v4_conflict(method, &detail, path, request_id))
        }
        Submission::Unknown => {
            let body = if action == "shutdown" {
                json!({"shutdownAccepted": false, "acknowledgementUnknown": true,
                    "previousBootId": super::non_v4::boot_id()})
            } else {
                json!({"restartAccepted": false, "acknowledgementUnknown": true,
                    "previousBootId": super::non_v4::boot_id()})
            };
            Some(v4_json_response(
                method,
                StatusCode::ACCEPTED,
                &body,
                request_id,
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::{ApiStoragePort, RouteStorageError};
    use std::sync::Arc;

    struct DummyDbStore;

    impl ApiStoragePort for DummyDbStore {
        fn query(
            &self,
            operation: &str,
            _payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            match operation {
                "system.health" => Ok(json!({ "ready": true })),
                _ => Ok(json!({})),
            }
        }

        fn command(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            Ok(json!({}))
        }
    }

    async fn read_json(resp: Response<BoxBody>) -> (StatusCode, Value) {
        use http_body_util::BodyExt as _;
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let value = serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null);
        (status, value)
    }

    fn json_headers() -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("application/json"),
        );
        h
    }

    fn test_env(backend: &'static str) -> PanelEnv {
        PanelEnv {
            backend,
            search_projection_env_dir: String::new(),
            storage_fastpath_mode: String::new(),
            storage_fastpath_dir: String::new(),
            db_fastpath_dir: String::new(),
        }
    }

    #[tokio::test]
    async fn database_paths_search_projection_validates_persists_and_reflects_status() {
        let root = tempfile::tempdir().unwrap();
        let data_dir = root.path().join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let dotenv_path = root.path().join(".env");
        std::fs::write(
            &dotenv_path,
            "# keep comment\nTOFU_PERSONAL_STORAGE_BACKEND=tofudb\nUNRELATED_KEY=keep_me\n",
        )
        .unwrap();

        let routes = NativeRoutes::with_store(Arc::new(DummyDbStore))
            .with_data_dir(&data_dir)
            .with_project_root(root.path());
        let principal = crate::auth::local_admin_context();
        let headers = json_headers();
        let env = test_env("tofudb");

        // 1. Relative path is rejected with 400.
        let resp = handle_database_paths_post_with_env(
            &routes,
            &Method::POST,
            "/api/v4/database/paths",
            &headers,
            br#"{"searchProjection":{"directory":"relative/path"}}"#,
            Some(&principal),
            "db-rel",
            &env,
        )
        .await
        .unwrap();
        let (st, _) = read_json(resp).await;
        assert_eq!(st, StatusCode::BAD_REQUEST);

        // 2. Overlapping data_dir is rejected with 400.
        let overlap_body = json!({
            "searchProjection": { "directory": data_dir.join("sub").to_string_lossy() }
        });
        let resp = handle_database_paths_post_with_env(
            &routes,
            &Method::POST,
            "/api/v4/database/paths",
            &headers,
            overlap_body.to_string().as_bytes(),
            Some(&principal),
            "db-overlap",
            &env,
        )
        .await
        .unwrap();
        let (st, body) = read_json(resp).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "body={body}");
        assert_eq!(body["code"], "path_overlaps_authority");

        // 3. Symlink target is rejected with 400.
        #[cfg(unix)]
        {
            let real_dir = root.path().join("real-proj");
            std::fs::create_dir_all(&real_dir).unwrap();
            let link_dir = root.path().join("link-proj");
            std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();
            let link_body = json!({
                "searchProjection": { "directory": link_dir.to_string_lossy() }
            });
            let resp = handle_database_paths_post_with_env(
                &routes,
                &Method::POST,
                "/api/v4/database/paths",
                &headers,
                link_body.to_string().as_bytes(),
                Some(&principal),
                "db-symlink",
                &env,
            )
            .await
            .unwrap();
            let (st, body) = read_json(resp).await;
            assert_eq!(st, StatusCode::BAD_REQUEST, "body={body}");
            assert_eq!(body["code"], "path_symlink_rejected");
        }

        // 4. Env override returns 409 search_projection_env_override.
        let mut override_env = env.clone();
        override_env.search_projection_env_dir = "/env/override/search".to_owned();
        let valid_dir = root.path().join("custom-projection");
        let valid_body = json!({
            "searchProjection": { "directory": valid_dir.to_string_lossy() }
        });
        let resp = handle_database_paths_post_with_env(
            &routes,
            &Method::POST,
            "/api/v4/database/paths",
            &headers,
            valid_body.to_string().as_bytes(),
            Some(&principal),
            "db-env-override",
            &override_env,
        )
        .await
        .unwrap();
        let (st, body) = read_json(resp).await;
        assert_eq!(st, StatusCode::CONFLICT, "body={body}");
        assert_eq!(body["code"], "search_projection_env_override");

        // 5. Valid searchProjection persists to database_panel.json and .env, and status reflects restartRequired.
        let resp = handle_database_paths_post_with_env(
            &routes,
            &Method::POST,
            "/api/v4/database/paths",
            &headers,
            valid_body.to_string().as_bytes(),
            Some(&principal),
            "db-proj-ok",
            &env,
        )
        .await
        .unwrap();
        let (st, body) = read_json(resp).await;
        assert_eq!(st, StatusCode::OK, "body={body}");
        assert_eq!(body["data"]["restartRequired"], true);
        let expected_dir = resolve_realpath_lexical(&valid_dir)
            .to_string_lossy()
            .into_owned();
        assert_eq!(
            body["data"]["searchProjection"]["configuredDirectory"],
            expected_dir
        );

        let dotenv_text = std::fs::read_to_string(&dotenv_path).unwrap();
        assert!(dotenv_text.contains("# keep comment"));
        assert!(dotenv_text.contains("UNRELATED_KEY=keep_me"));
        assert!(dotenv_text.contains("TOFU_INDEX_FASTPATH=auto"));

        let status_resp = handle_database_status_with_env(
            &routes,
            &Method::GET,
            "/api/v4/database/status",
            &HeaderMap::new(),
            Some(&principal),
            "db-status-1",
            &env,
        )
        .await
        .unwrap();
        let (st, status_body) = read_json(status_resp).await;
        assert_eq!(st, StatusCode::OK, "body={status_body}");
        assert_eq!(
            status_body["data"]["searchProjection"]["configuredDirectory"],
            expected_dir
        );
        assert_eq!(
            status_body["data"]["searchProjection"]["pendingDirectory"],
            expected_dir
        );
        assert_eq!(
            status_body["data"]["searchProjection"]["restartRequired"],
            true
        );

        // 6. Resetting searchProjection directory back to "" clears restartRequired.
        let reset_resp = handle_database_paths_post_with_env(
            &routes,
            &Method::POST,
            "/api/v4/database/paths",
            &headers,
            br#"{"searchProjection":{"directory":""}}"#,
            Some(&principal),
            "db-proj-reset",
            &env,
        )
        .await
        .unwrap();
        let (st, reset_body) = read_json(reset_resp).await;
        assert_eq!(st, StatusCode::OK, "body={reset_body}");
        assert_eq!(reset_body["data"]["restartRequired"], false);
    }

    #[tokio::test]
    async fn database_paths_fastpath_lock_mount_policy_and_sqlite_persistence() {
        let root = tempfile::tempdir().unwrap();
        let data_dir = root.path().join("data");
        std::fs::create_dir_all(data_dir.join("tofudb-authority")).unwrap();
        let dotenv_path = root.path().join(".env");
        std::fs::write(&dotenv_path, "# sqlite test\nKEEP=1\n").unwrap();

        let routes = NativeRoutes::with_store(Arc::new(DummyDbStore))
            .with_data_dir(&data_dir)
            .with_project_root(root.path());
        let principal = crate::auth::local_admin_context();
        let headers = json_headers();

        // Mountinfo classification rejects tmpfs, network, and /tmp for native TofuDB fastPath,
        // while admitting persistent local ext4 mounts.
        let mountinfo = "\
31 1 252:0 / / rw,relatime - ext4 /dev/sda1 rw
33 27 0:28 / /dev/shm rw - tmpfs tmpfs rw
40 31 0:40 / /mnt/nfs rw - nfs4 server:/export rw
41 31 0:41 / /mnt/bg rw - fuse.bgfuse bgfuse rw
60 31 252:1 / /mnt/nvme rw - ext4 /dev/nvme0n1 rw
";
        assert!(volume_is_rejected_for_native_fastpath(
            &describe_volume_from_mountinfo("/dev/shm/fast", mountinfo)
        ));
        assert!(volume_is_rejected_for_native_fastpath(
            &describe_volume_from_mountinfo("/mnt/nfs/fast", mountinfo)
        ));
        assert!(volume_is_rejected_for_native_fastpath(
            &describe_volume_from_mountinfo("/mnt/bg/fast", mountinfo)
        ));
        assert!(volume_is_rejected_for_native_fastpath(
            &describe_volume_from_mountinfo("/tmp/fast", mountinfo)
        ));
        assert!(!volume_is_rejected_for_native_fastpath(
            &describe_volume_from_mountinfo("/mnt/nvme/fast", mountinfo)
        ));

        // Native TofuDB fastPath refuses with 409 fastpath_locked when FASTPATH marker exists.
        let tofudb_env = test_env("tofudb");
        let marker = data_dir.join("tofudb-authority/FASTPATH");
        std::fs::write(&marker, "active\n").unwrap();
        let locked_resp = handle_database_paths_post_with_env(
            &routes,
            &Method::POST,
            "/api/v4/database/paths",
            &headers,
            br#"{"fastPath":{"enabled":false}}"#,
            Some(&principal),
            "db-fp-locked",
            &tofudb_env,
        )
        .await
        .unwrap();
        let (st, body) = read_json(locked_resp).await;
        assert_eq!(st, StatusCode::CONFLICT, "body={body}");
        assert_eq!(body["code"], "fastpath_locked");
        std::fs::remove_file(&marker).unwrap();

        // SQLite fastPath enable + disable updates database_panel.json and .env cleanly.
        let sqlite_env = test_env("sqlite");
        let resp = handle_database_paths_post_with_env(
            &routes,
            &Method::POST,
            "/api/v4/database/paths",
            &headers,
            br#"{"fastPath":{"enabled":true}}"#,
            Some(&principal),
            "db-sqlite-fp-on",
            &sqlite_env,
        )
        .await
        .unwrap();
        let (st, body) = read_json(resp).await;
        assert_eq!(st, StatusCode::OK, "body={body}");
        assert_eq!(body["data"]["restartRequired"], true);
        assert_eq!(body["data"]["fastpath"]["enabled"], true);
        assert_eq!(body["data"]["fastpath"]["kind"], "sqlite");

        let dotenv_after_on = std::fs::read_to_string(&dotenv_path).unwrap();
        assert!(dotenv_after_on.contains("# sqlite test"));
        assert!(dotenv_after_on.contains("KEEP=1"));
        assert!(dotenv_after_on.contains("TOFU_STORAGE_FASTPATH=auto"));

        let status_resp = handle_database_status_with_env(
            &routes,
            &Method::GET,
            "/api/v4/database/status",
            &HeaderMap::new(),
            Some(&principal),
            "db-sqlite-status",
            &sqlite_env,
        )
        .await
        .unwrap();
        let (st, status_body) = read_json(status_resp).await;
        assert_eq!(st, StatusCode::OK, "body={status_body}");
        assert_eq!(status_body["data"]["fastpath"]["enabled"], true);
        assert_eq!(status_body["data"]["fastpath"]["restartRequired"], true);

        let off_resp = handle_database_paths_post_with_env(
            &routes,
            &Method::POST,
            "/api/v4/database/paths",
            &headers,
            br#"{"fastPath":{"enabled":false}}"#,
            Some(&principal),
            "db-sqlite-fp-off",
            &sqlite_env,
        )
        .await
        .unwrap();
        let (st, off_body) = read_json(off_resp).await;
        assert_eq!(st, StatusCode::OK, "body={off_body}");
        assert_eq!(off_body["data"]["restartRequired"], false);
        assert_eq!(off_body["data"]["fastpath"]["enabled"], false);
        let dotenv_after_off = std::fs::read_to_string(&dotenv_path).unwrap();
        assert!(dotenv_after_off.contains("TOFU_STORAGE_FASTPATH=off"));
        assert!(!dotenv_after_off.contains("TOFU_STORAGE_FASTPATH_DIR="));

        // On Linux, native TofuDB fastPath targeting /dev/shm is rejected as an ephemeral mount.
        #[cfg(target_os = "linux")]
        {
            let tmpfs_resp = handle_database_paths_post_with_env(
                &routes,
                &Method::POST,
                "/api/v4/database/paths",
                &headers,
                br#"{"fastPath":{"enabled":true,"directory":"/dev/shm/tofu-fp-rejected"}}"#,
                Some(&principal),
                "db-fp-tmpfs",
                &tofudb_env,
            )
            .await
            .unwrap();
            let (st, body) = read_json(tmpfs_resp).await;
            assert_eq!(st, StatusCode::BAD_REQUEST, "body={body}");
            assert_eq!(body["code"], "fastpath_mount_unsupported");
        }

        // Without project_root configured, database_panel.json persists without touching any .env.
        let isolated = tempfile::tempdir().unwrap();
        let no_root_routes = NativeRoutes::with_store(Arc::new(DummyDbStore))
            .with_data_dir(isolated.path().join("data"));
        let no_root_resp = handle_database_paths_post_with_env(
            &no_root_routes,
            &Method::POST,
            "/api/v4/database/paths",
            &headers,
            br#"{"fastPath":{"enabled":true}}"#,
            Some(&principal),
            "db-no-root",
            &sqlite_env,
        )
        .await
        .unwrap();
        let (st, no_root_body) = read_json(no_root_resp).await;
        assert_eq!(st, StatusCode::OK, "body={no_root_body}");
        assert!(!isolated.path().join(".env").exists());
    }

    #[tokio::test]
    async fn database_paths_persist_failure_omits_debug_formatting() {
        let root = tempfile::tempdir().unwrap();
        let data_dir = root.path().join("data");
        let routes = NativeRoutes::with_store(Arc::new(DummyDbStore))
            .with_data_dir(&data_dir)
            .with_project_root(root.path());
        std::fs::create_dir_all(routes.config_dir().join("database_panel.json")).unwrap();
        let principal = crate::auth::local_admin_context();
        let headers = json_headers();
        let root_str = root.path().to_string_lossy().into_owned();

        for (payload, backend, req_id) in [
            (
                br#"{"searchProjection":{"directory":""}}"#.as_slice(),
                "tofudb",
                "db-err-proj",
            ),
            (
                br#"{"fastPath":{"enabled":false}}"#.as_slice(),
                "sqlite",
                "db-err-fp",
            ),
        ] {
            let env = test_env(backend);
            let resp = handle_database_paths_post_with_env(
                &routes,
                &Method::POST,
                "/api/v4/database/paths",
                &headers,
                payload,
                Some(&principal),
                req_id,
                &env,
            )
            .await
            .expect("matched database paths");
            let (st, body) = read_json(resp).await;
            assert_eq!(st, StatusCode::INTERNAL_SERVER_ERROR, "body={body}");
            assert_eq!(body["code"], "internal_error");
            let text = body.to_string();
            assert!(!text.contains("Io("), "leaked Debug Io: {text}");
            assert!(!text.contains("os error"), "leaked os error: {text}");
            assert!(!text.contains(&root_str), "leaked path: {text}");
        }
    }

    #[test]
    fn database_panel_reads_reject_symlinks_and_oversized_files() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let make_sparse = |path: &Path, len: usize| {
            let f = std::fs::File::create(path).unwrap();
            f.set_len(len as u64).unwrap();
        };
        let pad_json = |payload: &str| {
            let pad = (crate::MAX_NATIVE_JSON_BODY_BYTES + 1).saturating_sub(payload.len());
            format!("{}{payload}", " ".repeat(pad))
        };

        // Valid baseline reads still succeed.
        let valid_env = root.path().join("valid.env");
        std::fs::write(&valid_env, "OK=yes\n").unwrap();
        assert_eq!(
            read_dotenv(&valid_env).get("OK").map(String::as_str),
            Some("yes")
        );

        // read_dotenv: symlink and oversized sparse file are rejected as empty.
        #[cfg(unix)]
        {
            let secret_env = outside.path().join("secret.env");
            std::fs::write(&secret_env, "SECRET=leaked\n").unwrap();
            let env_link = root.path().join("link.env");
            std::os::unix::fs::symlink(&secret_env, &env_link).unwrap();
            assert!(
                read_dotenv(&env_link).is_empty(),
                "read_dotenv must refuse symlinked .env"
            );

            let mut updates = BTreeMap::new();
            updates.insert("K".to_owned(), "V".to_owned());
            let err = update_dotenv_file_atomic(&env_link, &updates, &[])
                .expect_err("update_dotenv_file_atomic must refuse live symlink");
            assert!(err.contains("symlink"), "unexpected err: {err}");

            let dangling = root.path().join("dangling.env");
            std::os::unix::fs::symlink(outside.path().join("missing.env"), &dangling).unwrap();
            let err = update_dotenv_file_atomic(&dangling, &updates, &[])
                .expect_err("update_dotenv_file_atomic must refuse dangling symlink");
            assert!(err.contains("symlink"), "unexpected err: {err}");
        }
        let sparse_env = root.path().join("sparse.env");
        make_sparse(&sparse_env, MAX_DOTENV_BYTES + 1);
        assert!(read_dotenv(&sparse_env).is_empty());
        let mut updates = BTreeMap::new();
        updates.insert("K".to_owned(), "V".to_owned());
        let err = update_dotenv_file_atomic(&sparse_env, &updates, &[])
            .expect_err("update_dotenv_file_atomic must reject oversized sparse .env");
        assert!(err.contains("maximum size"), "unexpected err: {err}");

        let dir_env = root.path().join("dir.env");
        std::fs::create_dir(&dir_env).unwrap();
        let err = update_dotenv_file_atomic(&dir_env, &updates, &[])
            .expect_err("update_dotenv_file_atomic must reject directory");
        assert!(err.contains("non-regular"), "unexpected err: {err}");

        // read_panel_raw, read_migration_checkpoint_from, read_storage_connection_doc.
        #[cfg(unix)]
        {
            let secret_json = outside.path().join("secret.json");
            std::fs::write(&secret_json, r#"{"leaked":true}"#).unwrap();

            let cfg_dir = root.path().join("cfg-link");
            std::fs::create_dir(&cfg_dir).unwrap();
            std::os::unix::fs::symlink(&secret_json, cfg_dir.join("database_panel.json")).unwrap();
            assert!(read_panel_raw(&cfg_dir).is_empty());

            let data_dir = root.path().join("data-link");
            std::fs::create_dir(&data_dir).unwrap();
            std::os::unix::fs::symlink(
                &secret_json,
                data_dir.join("tofudb-import-checkpoint.json"),
            )
            .unwrap();
            assert_eq!(read_migration_checkpoint_from(&data_dir), Value::Null);
            std::os::unix::fs::symlink(
                &secret_json,
                data_dir.join("native-storage-connection.json"),
            )
            .unwrap();
            assert!(read_storage_connection_doc(&data_dir).is_empty());
        }

        let cfg_big = root.path().join("cfg-big");
        std::fs::create_dir(&cfg_big).unwrap();
        std::fs::write(
            cfg_big.join("database_panel.json"),
            pad_json(r#"{"big":true}"#),
        )
        .unwrap();
        assert!(read_panel_raw(&cfg_big).is_empty());
        make_sparse(
            &cfg_big.join("database_panel.json"),
            crate::MAX_NATIVE_JSON_BODY_BYTES + 1,
        );
        assert!(read_panel_raw(&cfg_big).is_empty());

        let data_big = root.path().join("data-big");
        std::fs::create_dir(&data_big).unwrap();
        std::fs::write(
            data_big.join("tofudb-import-checkpoint.json"),
            pad_json(r#"{"step":9}"#),
        )
        .unwrap();
        assert_eq!(read_migration_checkpoint_from(&data_big), Value::Null);
        std::fs::write(
            data_big.join("native-storage-connection.json"),
            pad_json(r#"{"mode":"native"}"#),
        )
        .unwrap();
        assert!(read_storage_connection_doc(&data_big).is_empty());
        make_sparse(
            &data_big.join("native-storage-connection.json"),
            crate::MAX_NATIVE_JSON_BODY_BYTES + 1,
        );
        assert!(read_storage_connection_doc(&data_big).is_empty());

        // Exact boundary & NotFound & FIFO non-blocking coverage for the shared helper.
        assert!(matches!(
            read_regular_nofollow_bounded(&root.path().join("absent"), 16),
            Err(BoundedReadError::NotFound)
        ));
        let exact = root.path().join("exact.bin");
        std::fs::write(&exact, b"abcd").unwrap();
        assert_eq!(read_regular_nofollow_bounded(&exact, 4).unwrap(), b"abcd");
        assert!(matches!(
            read_regular_nofollow_bounded(&exact, 3),
            Err(BoundedReadError::TooLarge { limit: 3 })
        ));
        #[cfg(unix)]
        {
            let fifo = root.path().join("pipe.env");
            let status = std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap();
            assert!(status.success(), "mkfifo failed");
            assert!(matches!(
                read_regular_nofollow_bounded(&fifo, MAX_DOTENV_BYTES),
                Err(BoundedReadError::NotRegularFile)
            ));
            let err = update_dotenv_file_atomic(&fifo, &updates, &[])
                .expect_err("FIFO .env must be rejected without blocking");
            assert!(err.contains("non-regular"), "unexpected err: {err}");
        }
    }
}
