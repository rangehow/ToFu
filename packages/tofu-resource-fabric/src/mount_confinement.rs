//! Shared local filesystem mount confinement policy and descriptor-confined I/O.
//!
//! Single authority reused by the HTTP Resource Hub routes (`tofu-front-host`)
//! and the resident engine's resource tools (`tofu-core-rs`) so mount-root
//! validation, protected server directory overlap checks (`config`, `data`,
//! `logs`, `uploads`), enterprise `TOFU_TENANT_MOUNTS_ROOT` default-deny
//! confinement, and descriptor-confined directory/file operations (Unix
//! `openat`/`statat`/`fstat`/`O_NOFOLLOW`/`O_NONBLOCK` via `rustix`, with
//! `symlink_metadata` fallback on `#[cfg(not(unix))]`) cannot drift.

#[cfg(unix)]
use rustix::fs::{
    fchmod, fcntl_getfl, fcntl_setfl, fstat, mkdirat, open, openat, renameat, statat, unlinkat,
    AtFlags, Dir, FileType, Mode, OFlags,
};
#[cfg(unix)]
use rustix::io::Errno;
use std::ffi::{OsStr, OsString};
use std::fmt;
#[cfg(not(unix))]
use std::fs::OpenOptions;
use std::fs::{self, File};
use std::io::{self, Write as _};
#[cfg(unix)]
use std::os::fd::OwnedFd;
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Environment variable naming the root directory under which multi-tenant
/// callers may mount host-local paths (`<root>/<tenant_id>/u<owner_user_id>`).
pub const TENANT_MOUNTS_ROOT_ENV: &str = "TOFU_TENANT_MOUNTS_ROOT";

pub const MOUNT_FORBIDDEN_MSG: &str =
    "Mounted storage resources cannot access restricted Tofu server directories.";
pub const MOUNT_FORBIDDEN_MULTITENANT_MSG: &str =
    "Mounted directory is outside the caller's tenant storage root.";
pub const MOUNT_INVALID_TENANT_MSG: &str = "Invalid tenant scope for local filesystem mount.";
pub const MOUNT_MULTITENANT_DISABLED_MSG: &str =
    "Host-local filesystem mounts are disabled in multi-tenant deployments unless confined under TOFU_TENANT_MOUNTS_ROOT.";
pub const SYMLINK_FORBIDDEN_MSG: &str =
    "Symlink traversal is not permitted inside mounted directories.";
pub const NON_REGULAR_FILE_MSG: &str =
    "Only regular files can be accessed inside mounted directories.";

/// Outcome of validating a candidate local mount root against tenant and
/// protected-server-directory policy before opening it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResolvedMountPath {
    /// The candidate path exists and passed policy; holds its canonical path.
    Existing(PathBuf),
    /// The candidate path passed policy via its canonicalized existing ancestor,
    /// though the leaf does not currently exist on disk.
    Missing,
}

/// Typed policy refusal for local filesystem mounts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MountPolicyError {
    /// `tenant_id` contained disallowed characters/traversal segments, or
    /// `owner_user_id` was invalid for a multi-tenant scope.
    InvalidTenantScope,
    /// A non-empty `tenant_id` was supplied while `TOFU_TENANT_MOUNTS_ROOT`
    /// was unset or blank (default-deny).
    MultiTenantMountsDisabled,
    /// The candidate path fell outside `<TOFU_TENANT_MOUNTS_ROOT>/<tenant>/u<owner>`
    /// or could not be resolved while a tenant scope was active.
    OutsideTenantScope,
    /// The candidate path overlapped a protected server directory or could not
    /// be verified against protected server directories.
    ProtectedDirectoryOverlap,
}

impl MountPolicyError {
    /// Stable machine-readable HTTP problem code matching `resources_hub_cloud`.
    pub fn error_code(self) -> &'static str {
        match self {
            Self::InvalidTenantScope | Self::ProtectedDirectoryOverlap => "mount_forbidden",
            Self::MultiTenantMountsDisabled | Self::OutsideTenantScope => {
                "mount_forbidden_multitenant"
            }
        }
    }

    /// Oracle-safe user-facing refusal message.
    pub fn message(self) -> &'static str {
        match self {
            Self::InvalidTenantScope => MOUNT_INVALID_TENANT_MSG,
            Self::MultiTenantMountsDisabled => MOUNT_MULTITENANT_DISABLED_MSG,
            Self::OutsideTenantScope => MOUNT_FORBIDDEN_MULTITENANT_MSG,
            Self::ProtectedDirectoryOverlap => MOUNT_FORBIDDEN_MSG,
        }
    }
}

impl fmt::Display for MountPolicyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for MountPolicyError {}

/// Expand a leading `~` or `~/` using `HOME` after trimming whitespace.
pub fn expand_tilde(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            let rel = rest.trim_start_matches('/');
            return if rel.is_empty() {
                PathBuf::from(home)
            } else {
                PathBuf::from(home).join(rel)
            };
        }
    } else if trimmed == "~" {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home);
        }
    }
    PathBuf::from(trimmed)
}

/// Resolve a policy path (protected server directories `config_dir`,
/// `data_dir`, `logs_dir`, `uploads_dir`, or a candidate local mount root) to
/// its canonical path, falling back to its deepest existing ancestor ONLY when
/// the missing suffix genuinely does not exist. Any unexpected error
/// (including `EACCES`, `ELOOP`, `ENOTDIR`, dangling symlinks, or `..` above a
/// missing segment) returns `Err` so callers fail closed.
pub fn canonicalize_for_policy(path: &Path) -> io::Result<PathBuf> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut cur = abs.as_path();
    let mut tail: Vec<OsString> = Vec::new();
    loop {
        match fs::canonicalize(cur) {
            Ok(mut base) => {
                for part in tail.into_iter().rev() {
                    base.push(part);
                }
                return Ok(base);
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                match fs::symlink_metadata(cur) {
                    Ok(_) => {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "Policy path contains a dangling symlink.",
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

/// True when `a` and `b` are equal or either is a path-component ancestor of the other.
pub fn paths_overlap(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

/// True when `tenant_id` is a safe single path segment for tenant mount scoping.
pub fn is_valid_tenant_id(tenant_id: &str) -> bool {
    !tenant_id.is_empty()
        && !tenant_id.contains('/')
        && !tenant_id.contains('\\')
        && tenant_id != "."
        && tenant_id != ".."
        && tenant_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// Compute the required `<TOFU_TENANT_MOUNTS_ROOT>/<tenant_id>/u<owner_user_id>`
/// confinement directory for a caller.
///
/// Single-tenant callers (`tenant_id` absent or blank) return `Ok(None)`.
/// Multi-tenant callers fail closed unless `tenant_id` is a valid path segment,
/// `owner_user_id > 0`, and `TOFU_TENANT_MOUNTS_ROOT` is configured.
pub fn validate_tenant_mount_scope(
    tenant_id: Option<&str>,
    owner_user_id: u64,
) -> Result<Option<PathBuf>, MountPolicyError> {
    let mounts_root = std::env::var(TENANT_MOUNTS_ROOT_ENV).ok();
    validate_tenant_mount_scope_with_root(tenant_id, owner_user_id, mounts_root.as_deref())
}

/// Deterministic variant of [`validate_tenant_mount_scope`] taking an explicit
/// `TOFU_TENANT_MOUNTS_ROOT` value instead of reading the process environment.
pub fn validate_tenant_mount_scope_with_root(
    tenant_id: Option<&str>,
    owner_user_id: u64,
    mounts_root: Option<&str>,
) -> Result<Option<PathBuf>, MountPolicyError> {
    let Some(tenant_id) = tenant_id.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if !is_valid_tenant_id(tenant_id) || owner_user_id == 0 {
        return Err(MountPolicyError::InvalidTenantScope);
    }
    let Some(base_root) = mounts_root.map(str::trim).filter(|s| !s.is_empty()) else {
        return Err(MountPolicyError::MultiTenantMountsDisabled);
    };
    Ok(Some(
        PathBuf::from(base_root)
            .join(tenant_id)
            .join(format!("u{owner_user_id}")),
    ))
}

/// Validate `expanded` against an optional `tenant_scope` and the caller's
/// `protected_dirs` (`config`, `data`, `logs`, `uploads`).
///
/// Tenant confinement runs before protected-directory checks so multi-tenant
/// callers receive an identical `OutsideTenantScope` refusal for every path
/// outside `<TOFU_TENANT_MOUNTS_ROOT>/<tenant_id>/u<owner>` (avoiding existence
/// and server-layout oracles).
pub fn resolve_allowed_mount_path<P: AsRef<Path>>(
    expanded: &Path,
    protected_dirs: &[P],
    tenant_scope: Option<&Path>,
) -> Result<ResolvedMountPath, MountPolicyError> {
    let scope_err = if tenant_scope.is_some() {
        MountPolicyError::OutsideTenantScope
    } else {
        MountPolicyError::ProtectedDirectoryOverlap
    };
    let (policy_root, exists) = match fs::canonicalize(expanded) {
        Ok(canonical) => (canonical, true),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let resolved = canonicalize_for_policy(expanded).map_err(|_| scope_err)?;
            (resolved, false)
        }
        Err(_) => return Err(scope_err),
    };
    if let Some(scoped_root) = tenant_scope {
        let canonical_tenant_root =
            fs::canonicalize(scoped_root).map_err(|_| MountPolicyError::OutsideTenantScope)?;
        if !policy_root.starts_with(&canonical_tenant_root) {
            return Err(MountPolicyError::OutsideTenantScope);
        }
    }
    for protected_raw in protected_dirs {
        let protected = canonicalize_for_policy(protected_raw.as_ref())
            .map_err(|_| MountPolicyError::ProtectedDirectoryOverlap)?;
        if paths_overlap(&policy_root, &protected) {
            return Err(MountPolicyError::ProtectedDirectoryOverlap);
        }
    }
    Ok(if exists {
        ResolvedMountPath::Existing(policy_root)
    } else {
        ResolvedMountPath::Missing
    })
}

fn push_unique(out: &mut Vec<PathBuf>, path: PathBuf) {
    if !out.iter().any(|existing| existing == &path) {
        out.push(path);
    }
}

fn trimmed_env(get_env: &impl Fn(&str) -> Option<String>, key: &str) -> Option<String> {
    get_env(key)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// Mirror `tofu-front-host::auth_mode::data_dir` and
/// `tofu-manager::datapaths::storage_data_directory`: an explicit `TOFU_DATA_DIR`
/// ending in `data` is the data directory itself; otherwise it is the runtime
/// base containing `data/`.
fn normalize_env_data_dir(raw: &str) -> PathBuf {
    let path = PathBuf::from(raw);
    if path.file_name().is_some_and(|name| name == "data") {
        path
    } else {
        path.join("data")
    }
}

fn dir_is_populated(path: &Path) -> bool {
    fs::read_dir(path)
        .ok()
        .and_then(|mut entries| entries.next())
        .is_some()
}

fn default_data_dir(get_env: &impl Fn(&str) -> Option<String>) -> PathBuf {
    let layout = trimmed_env(get_env, "TOFU_DATA_LAYOUT")
        .map(|value| value.to_ascii_lowercase())
        .unwrap_or_else(|| "auto".to_owned());
    let intree = PathBuf::from("data");
    if layout == "intree" || (layout != "xdg" && dir_is_populated(&intree)) {
        return intree;
    }
    let xdg_base = trimmed_env(get_env, "XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let home = trimmed_env(get_env, "HOME").unwrap_or_else(|| ".".to_owned());
            PathBuf::from(home).join(".local").join("share")
        });
    xdg_base.join("Tofu").join("data")
}

fn push_layout_for_data_dir(
    out: &mut Vec<PathBuf>,
    data_dir: &Path,
    explicit_config: Option<&Path>,
    explicit_logs: Option<&Path>,
    explicit_uploads: Option<&Path>,
) {
    if let Some(cfg) = explicit_config {
        push_unique(out, cfg.to_path_buf());
    }
    push_unique(out, data_dir.join("config"));
    push_unique(out, data_dir.to_path_buf());
    let base = data_dir
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    push_unique(
        out,
        explicit_logs
            .map(Path::to_path_buf)
            .unwrap_or_else(|| base.join("logs")),
    );
    push_unique(
        out,
        explicit_uploads
            .map(Path::to_path_buf)
            .unwrap_or_else(|| base.join("uploads")),
    );
}

/// Derive the protected Tofu server directories (`config`, `data`, `logs`,
/// `uploads`) from explicit `config_dir` / `data_root` hints plus environment
/// overrides (`TOFU_DATA_DIR`, `TOFU_CONFIG_DIR`, `TOFU_LOGS_DIR`,
/// `TOFU_UPLOADS_DIR`), matching `NativeRoutes` and `auth_mode::data_dir`.
pub fn resolve_protected_dirs(config_dir: Option<&Path>, data_root: Option<&Path>) -> Vec<PathBuf> {
    resolve_protected_dirs_with_env(config_dir, data_root, |key| std::env::var(key).ok())
}

/// Deterministic variant of [`resolve_protected_dirs`] taking an explicit
/// environment lookup closure.
pub fn resolve_protected_dirs_with_env<F>(
    config_dir: Option<&Path>,
    data_root: Option<&Path>,
    get_env: F,
) -> Vec<PathBuf>
where
    F: Fn(&str) -> Option<String>,
{
    let env_data = trimmed_env(&get_env, "TOFU_DATA_DIR").map(|raw| normalize_env_data_dir(&raw));
    let env_config = trimmed_env(&get_env, "TOFU_CONFIG_DIR").map(PathBuf::from);
    let env_logs = trimmed_env(&get_env, "TOFU_LOGS_DIR").map(PathBuf::from);
    let env_uploads = trimmed_env(&get_env, "TOFU_UPLOADS_DIR").map(PathBuf::from);

    let mut out = Vec::new();
    let mut had_explicit_root = false;

    if let Some(root) = data_root {
        had_explicit_root = true;
        push_layout_for_data_dir(
            &mut out,
            root,
            config_dir.or(env_config.as_deref()),
            env_logs.as_deref(),
            env_uploads.as_deref(),
        );
    } else if let Some(cfg) = config_dir {
        had_explicit_root = true;
        if let Some(parent) = cfg.parent().filter(|parent| !parent.as_os_str().is_empty()) {
            push_layout_for_data_dir(
                &mut out,
                parent,
                Some(cfg),
                env_logs.as_deref(),
                env_uploads.as_deref(),
            );
        } else {
            push_unique(&mut out, cfg.to_path_buf());
        }
    }

    if let Some(ref data_dir) = env_data {
        had_explicit_root = true;
        push_layout_for_data_dir(
            &mut out,
            data_dir,
            env_config.as_deref(),
            env_logs.as_deref(),
            env_uploads.as_deref(),
        );
    }

    if !had_explicit_root {
        let fallback_data = default_data_dir(&get_env);
        push_layout_for_data_dir(
            &mut out,
            &fallback_data,
            env_config.as_deref(),
            env_logs.as_deref(),
            env_uploads.as_deref(),
        );
    }

    for extra in [env_config, env_logs, env_uploads].into_iter().flatten() {
        push_unique(&mut out, extra);
    }

    out
}

static CONFINED_TMP_NONCE: AtomicU64 = AtomicU64::new(1);

#[cfg(unix)]
const DIR_OFLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC)
    .union(OFlags::NONBLOCK);

#[cfg(any(target_os = "linux", target_os = "android"))]
const ANCESTOR_DIR_OFLAGS: OFlags = OFlags::PATH
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
const ANCESTOR_DIR_OFLAGS: OFlags = DIR_OFLAGS;

/// Typed error for descriptor-confined local mount operations.
#[derive(Debug)]
pub enum ConfinedFsError {
    Escaped(&'static str),
    NotFound,
    NotADirectory,
    IsADirectory,
    Io(io::Error),
}

impl fmt::Display for ConfinedFsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Escaped(msg) => f.write_str(msg),
            Self::NotFound => f.write_str("No such file or directory."),
            Self::NotADirectory => f.write_str("Not a directory."),
            Self::IsADirectory => f.write_str("Is a directory."),
            Self::Io(err) => fmt::Display::fmt(err, f),
        }
    }
}

impl std::error::Error for ConfinedFsError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

/// File type accepted by confined mount operations (symlinks and special files
/// such as FIFOs, sockets, and devices are always rejected).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfinedEntryKind {
    Directory,
    RegularFile,
}

/// Non-following metadata for an entry inside a [`ConfinedDir`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConfinedMetadata {
    pub kind: ConfinedEntryKind,
    pub size_bytes: u64,
}

/// One regular file or subdirectory observed by [`ConfinedDir::read_dir`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfinedDirEntry {
    pub name: OsString,
    pub kind: ConfinedEntryKind,
    pub size_bytes: u64,
}

/// Parse a mount-relative path into validated single normal path segments,
/// rejecting NUL bytes, `..`, and non-normal components (such as Windows prefixes).
pub fn parse_confined_segments(raw_rel: &str) -> Result<Vec<String>, ConfinedFsError> {
    let trimmed = raw_rel.trim();
    if trimmed.contains('\0') {
        return Err(ConfinedFsError::Escaped("Path contains invalid null byte."));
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
        validate_segment(OsStr::new(piece))?;
        segments.push(piece.to_owned());
    }
    Ok(segments)
}

fn validate_segment(name: &OsStr) -> Result<(), ConfinedFsError> {
    if name.is_empty() || name == "." || name == ".." {
        return Err(ConfinedFsError::Escaped(
            "Path escapes mounted directory root.",
        ));
    }
    #[cfg(unix)]
    {
        let bytes = name.as_bytes();
        if bytes.contains(&0) {
            return Err(ConfinedFsError::Escaped("Path contains invalid null byte."));
        }
        if bytes.contains(&b'/') || bytes.contains(&b'\\') {
            return Err(ConfinedFsError::Escaped(
                "Path escapes mounted directory root.",
            ));
        }
    }
    #[cfg(not(unix))]
    if let Some(text) = name.to_str() {
        if text.contains('\0') {
            return Err(ConfinedFsError::Escaped("Path contains invalid null byte."));
        }
        if text.contains('/') || text.contains('\\') {
            return Err(ConfinedFsError::Escaped(
                "Path escapes mounted directory root.",
            ));
        }
    }
    let mut comps = Path::new(name).components();
    match (comps.next(), comps.next()) {
        (Some(Component::Normal(_)), None) => Ok(()),
        _ => Err(ConfinedFsError::Escaped(
            "Path escapes mounted directory root.",
        )),
    }
}

fn next_temp_name(leaf: &OsStr) -> String {
    let pid = std::process::id();
    loop {
        let nonce = CONFINED_TMP_NONCE.fetch_add(1, Ordering::Relaxed);
        let candidate = format!(".tofu-mount-tmp.{pid}.{nonce}");
        if OsStr::new(&candidate) != leaf {
            return candidate;
        }
    }
}

/// Pinned local directory handle that confines every descendant lookup, stat,
/// read, atomic write, and directory creation beneath the opened mount root.
///
/// On Unix, wraps an `OwnedFd` and performs component-by-component `*at` calls
/// with `O_NOFOLLOW | O_CLOEXEC | O_NONBLOCK` and `AT_SYMLINK_NOFOLLOW`.
/// On non-Unix targets, falls back to `fs::symlink_metadata` checks.
#[derive(Debug)]
pub struct ConfinedDir {
    #[cfg(unix)]
    fd: OwnedFd,
    #[cfg(not(unix))]
    path: PathBuf,
}

#[cfg(unix)]
struct UnixEntryInfo {
    meta: ConfinedMetadata,
    mode: Mode,
}

#[cfg(unix)]
fn classify_root_open_err(path: &Path, err: Errno) -> ConfinedFsError {
    match err {
        Errno::NOENT => ConfinedFsError::NotFound,
        Errno::LOOP => ConfinedFsError::Escaped(SYMLINK_FORBIDDEN_MSG),
        Errno::NOTDIR => match fs::symlink_metadata(path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                ConfinedFsError::Escaped(SYMLINK_FORBIDDEN_MSG)
            }
            Ok(_) => ConfinedFsError::NotADirectory,
            Err(io_err) if io_err.kind() == io::ErrorKind::NotFound => ConfinedFsError::NotFound,
            Err(io_err) => ConfinedFsError::Io(io_err),
        },
        other => ConfinedFsError::Io(other.into()),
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
        other => match statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(st) if FileType::from_raw_mode(st.st_mode) == FileType::Symlink => {
                ConfinedFsError::Escaped(SYMLINK_FORBIDDEN_MSG)
            }
            _ => ConfinedFsError::Io(other.into()),
        },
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
fn inspect_unix_entry(parent: &OwnedFd, name: &OsStr) -> Result<UnixEntryInfo, ConfinedFsError> {
    let st = statat(parent, name, AtFlags::SYMLINK_NOFOLLOW).map_err(|err| match err {
        Errno::NOENT => ConfinedFsError::NotFound,
        Errno::NOTDIR => ConfinedFsError::NotADirectory,
        Errno::LOOP => ConfinedFsError::Escaped(SYMLINK_FORBIDDEN_MSG),
        other => ConfinedFsError::Io(other.into()),
    })?;
    let size_bytes = u64::try_from(st.st_size).unwrap_or(0);
    let kind = match FileType::from_raw_mode(st.st_mode) {
        FileType::Directory => ConfinedEntryKind::Directory,
        FileType::RegularFile => ConfinedEntryKind::RegularFile,
        FileType::Symlink => return Err(ConfinedFsError::Escaped(SYMLINK_FORBIDDEN_MSG)),
        _ => return Err(ConfinedFsError::Escaped(NON_REGULAR_FILE_MSG)),
    };
    Ok(UnixEntryInfo {
        meta: ConfinedMetadata { kind, size_bytes },
        // Preserve ordinary rwx bits only; never carry setuid/setgid/sticky bits.
        mode: Mode::from_bits_truncate(st.st_mode & 0o777),
    })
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
struct StagedTempFile<'a> {
    dir: &'a OwnedFd,
    name: String,
    published: bool,
}

#[cfg(unix)]
impl Drop for StagedTempFile<'_> {
    fn drop(&mut self) {
        if !self.published {
            let _ = unlinkat(self.dir, &self.name, AtFlags::empty());
        }
    }
}

#[cfg(not(unix))]
struct StagedTempFile {
    path: PathBuf,
    published: bool,
}

#[cfg(not(unix))]
impl Drop for StagedTempFile {
    fn drop(&mut self) {
        if !self.published {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[cfg(not(unix))]
fn inspect_std_entry(path: &Path) -> Result<ConfinedMetadata, ConfinedFsError> {
    let meta = fs::symlink_metadata(path).map_err(|err| {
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
        Ok(ConfinedMetadata {
            kind: ConfinedEntryKind::Directory,
            size_bytes: meta.len(),
        })
    } else if meta.is_file() {
        Ok(ConfinedMetadata {
            kind: ConfinedEntryKind::RegularFile,
            size_bytes: meta.len(),
        })
    } else {
        Err(ConfinedFsError::Escaped(NON_REGULAR_FILE_MSG))
    }
}

impl ConfinedDir {
    /// Open and pin an already-canonicalized absolute mount root directory,
    /// refusing any symlink in the root path or non-directory leaf.
    pub fn open_root(canonical_root: &Path) -> Result<Self, ConfinedFsError> {
        #[cfg(unix)]
        {
            let tail = canonical_root.strip_prefix("/").map_err(|_| {
                ConfinedFsError::Escaped("Mounted directory root must be an absolute path.")
            })?;
            let mut names = Vec::new();
            for component in tail.components() {
                let Component::Normal(name) = component else {
                    return Err(ConfinedFsError::Escaped(
                        "Mounted directory root contains an invalid component.",
                    ));
                };
                names.push(name);
            }
            let Some((last, ancestors)) = names.split_last() else {
                let fd = open("/", DIR_OFLAGS, Mode::empty())
                    .map_err(|err| classify_root_open_err(Path::new("/"), err))?;
                return Ok(Self { fd });
            };
            let mut current = open("/", ANCESTOR_DIR_OFLAGS, Mode::empty())
                .map_err(|err| classify_root_open_err(Path::new("/"), err))?;
            for name in ancestors {
                current = openat(&current, *name, ANCESTOR_DIR_OFLAGS, Mode::empty())
                    .map_err(|err| classify_dir_open_err(&current, name, err))?;
            }
            let fd = openat(&current, *last, DIR_OFLAGS, Mode::empty())
                .map_err(|err| classify_dir_open_err(&current, last, err))?;
            Ok(Self { fd })
        }
        #[cfg(not(unix))]
        {
            if !canonical_root.is_absolute() {
                return Err(ConfinedFsError::Escaped(
                    "Mounted directory root must be an absolute path.",
                ));
            }
            let meta = inspect_std_entry(canonical_root)?;
            if meta.kind != ConfinedEntryKind::Directory {
                return Err(ConfinedFsError::NotADirectory);
            }
            Ok(Self {
                path: canonical_root.to_path_buf(),
            })
        }
    }

    fn walk_segments<S: AsRef<OsStr>>(
        &self,
        segments: &[S],
        create: bool,
    ) -> Result<Self, ConfinedFsError> {
        for seg in segments {
            validate_segment(seg.as_ref())?;
        }
        #[cfg(unix)]
        {
            let mut current = openat(&self.fd, ".", DIR_OFLAGS, Mode::empty())
                .map_err(|err| ConfinedFsError::Io(err.into()))?;
            let dir_mode = Mode::RWXU | Mode::RGRP | Mode::XGRP | Mode::ROTH | Mode::XOTH;
            for seg in segments {
                let name = seg.as_ref();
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
            Ok(Self { fd: current })
        }
        #[cfg(not(unix))]
        {
            let mut current = self.path.clone();
            for seg in segments {
                current.push(seg.as_ref());
                match inspect_std_entry(&current) {
                    Ok(meta) if meta.kind == ConfinedEntryKind::Directory => {}
                    Ok(_) => return Err(ConfinedFsError::NotADirectory),
                    Err(ConfinedFsError::NotFound) if create => {
                        match fs::create_dir(&current) {
                            Ok(()) => {}
                            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                            Err(err) => return Err(ConfinedFsError::Io(err)),
                        }
                        let meta = inspect_std_entry(&current)?;
                        if meta.kind != ConfinedEntryKind::Directory {
                            return Err(ConfinedFsError::NotADirectory);
                        }
                    }
                    Err(err) => return Err(err),
                }
            }
            Ok(Self { path: current })
        }
    }

    /// Open a descendant directory by mount-relative string path.
    pub fn open_dir(&self, rel_path: &str) -> Result<Self, ConfinedFsError> {
        let segments = parse_confined_segments(rel_path)?;
        self.open_dir_segments(&segments)
    }

    /// Open a descendant directory by pre-split path segments.
    pub fn open_dir_segments<S: AsRef<OsStr>>(
        &self,
        segments: &[S],
    ) -> Result<Self, ConfinedFsError> {
        self.walk_segments(segments, false)
    }

    /// Open a direct child directory by single path segment without following symlinks.
    pub fn open_child_dir(&self, name: &OsStr) -> Result<Self, ConfinedFsError> {
        validate_segment(name)?;
        #[cfg(unix)]
        {
            let fd = openat(&self.fd, name, DIR_OFLAGS, Mode::empty())
                .map_err(|err| classify_dir_open_err(&self.fd, name, err))?;
            Ok(Self { fd })
        }
        #[cfg(not(unix))]
        {
            let child = self.path.join(name);
            let meta = inspect_std_entry(&child)?;
            if meta.kind != ConfinedEntryKind::Directory {
                return Err(ConfinedFsError::NotADirectory);
            }
            Ok(Self { path: child })
        }
    }

    /// Create a descendant directory and any missing intermediate directories inside `self`.
    pub fn mkdir(&self, rel_path: &str) -> Result<Self, ConfinedFsError> {
        let segments = parse_confined_segments(rel_path)?;
        self.mkdir_segments(&segments)
    }

    /// Create a descendant directory (and missing parents) by pre-split segments.
    pub fn mkdir_segments<S: AsRef<OsStr>>(&self, segments: &[S]) -> Result<Self, ConfinedFsError> {
        self.walk_segments(segments, true)
    }

    /// Inspect metadata for this pinned directory itself.
    pub fn stat_self(&self) -> Result<ConfinedMetadata, ConfinedFsError> {
        #[cfg(unix)]
        {
            let st = fstat(&self.fd).map_err(|err| ConfinedFsError::Io(err.into()))?;
            Ok(ConfinedMetadata {
                kind: ConfinedEntryKind::Directory,
                size_bytes: u64::try_from(st.st_size).unwrap_or(0),
            })
        }
        #[cfg(not(unix))]
        {
            let meta = inspect_std_entry(&self.path)?;
            if meta.kind != ConfinedEntryKind::Directory {
                return Err(ConfinedFsError::NotADirectory);
            }
            Ok(meta)
        }
    }

    /// Inspect a direct child entry without following symlinks.
    pub fn stat_child(&self, name: &OsStr) -> Result<ConfinedMetadata, ConfinedFsError> {
        validate_segment(name)?;
        #[cfg(unix)]
        {
            inspect_unix_entry(&self.fd, name).map(|info| info.meta)
        }
        #[cfg(not(unix))]
        {
            inspect_std_entry(&self.path.join(name))
        }
    }

    /// Inspect a descendant path without following symlinks.
    pub fn stat(&self, rel_path: &str) -> Result<ConfinedMetadata, ConfinedFsError> {
        let segments = parse_confined_segments(rel_path)?;
        self.stat_segments(&segments)
    }

    /// Inspect a descendant path by pre-split segments without following symlinks.
    pub fn stat_segments<S: AsRef<OsStr>>(
        &self,
        segments: &[S],
    ) -> Result<ConfinedMetadata, ConfinedFsError> {
        let Some((leaf, parent_segs)) = segments.split_last() else {
            return self.stat_self();
        };
        validate_segment(leaf.as_ref())?;
        if parent_segs.is_empty() {
            return self.stat_child(leaf.as_ref());
        }
        let parent = self.walk_segments(parent_segs, false)?;
        parent.stat_child(leaf.as_ref())
    }

    /// List sorted direct child names (excluding `.` and `..`) using a fresh
    /// directory cursor so repeated calls on the same handle never race or
    /// observe an exhausted offset.
    pub fn read_dir_names(&self) -> Result<Vec<OsString>, ConfinedFsError> {
        #[cfg(unix)]
        {
            let listing_fd = openat(&self.fd, ".", DIR_OFLAGS, Mode::empty())
                .map_err(|err| ConfinedFsError::Io(err.into()))?;
            let mut iter =
                Dir::read_from(&listing_fd).map_err(|err| ConfinedFsError::Io(err.into()))?;
            let mut names = Vec::new();
            while let Some(entry) = iter.read() {
                let entry = entry.map_err(|err| ConfinedFsError::Io(err.into()))?;
                let raw = entry.file_name().to_bytes();
                if matches!(raw, b"." | b"..") {
                    continue;
                }
                names.push(OsStr::from_bytes(raw).to_os_string());
            }
            names.sort();
            Ok(names)
        }
        #[cfg(not(unix))]
        {
            let mut names = Vec::new();
            for entry in fs::read_dir(&self.path).map_err(ConfinedFsError::Io)? {
                let entry = entry.map_err(ConfinedFsError::Io)?;
                names.push(entry.file_name());
            }
            names.sort();
            Ok(names)
        }
    }

    /// Read sorted regular-file and subdirectory entries inside `self`,
    /// skipping symlinks, special files (FIFOs/sockets/devices), and
    /// concurrently removed entries without following links.
    pub fn read_dir(&self) -> Result<Vec<ConfinedDirEntry>, ConfinedFsError> {
        let mut out = Vec::new();
        for name in self.read_dir_names()? {
            let Ok(meta) = self.stat_child(&name) else {
                continue;
            };
            out.push(ConfinedDirEntry {
                name,
                kind: meta.kind,
                size_bytes: meta.size_bytes,
            });
        }
        Ok(out)
    }

    /// Open a descendant regular file for reading without following symlinks
    /// or blocking on FIFOs/special files.
    pub fn open_read(&self, rel_path: &str) -> Result<File, ConfinedFsError> {
        let segments = parse_confined_segments(rel_path)?;
        self.open_read_segments(&segments)
    }

    /// Open a descendant regular file for reading by pre-split segments.
    pub fn open_read_segments<S: AsRef<OsStr>>(
        &self,
        segments: &[S],
    ) -> Result<File, ConfinedFsError> {
        let Some((leaf, parent_segs)) = segments.split_last() else {
            return Err(ConfinedFsError::IsADirectory);
        };
        let leaf = leaf.as_ref();
        validate_segment(leaf)?;
        let owned_parent;
        let parent = if parent_segs.is_empty() {
            self
        } else {
            owned_parent = self.walk_segments(parent_segs, false)?;
            &owned_parent
        };
        #[cfg(unix)]
        {
            match inspect_unix_entry(&parent.fd, leaf)? {
                UnixEntryInfo {
                    meta:
                        ConfinedMetadata {
                            kind: ConfinedEntryKind::RegularFile,
                            ..
                        },
                    ..
                } => {}
                UnixEntryInfo {
                    meta:
                        ConfinedMetadata {
                            kind: ConfinedEntryKind::Directory,
                            ..
                        },
                    ..
                } => return Err(ConfinedFsError::IsADirectory),
            }
            let fd = openat(
                &parent.fd,
                leaf,
                OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|err| classify_file_open_err(&parent.fd, leaf, err))?;
            let file = File::from(fd);
            let meta = file.metadata().map_err(ConfinedFsError::Io)?;
            if meta.is_dir() {
                return Err(ConfinedFsError::IsADirectory);
            }
            if !meta.is_file() {
                return Err(ConfinedFsError::Escaped(NON_REGULAR_FILE_MSG));
            }
            clear_nonblock(&file).map_err(ConfinedFsError::Io)?;
            Ok(file)
        }
        #[cfg(not(unix))]
        {
            match inspect_std_entry(&parent.path.join(leaf))? {
                ConfinedMetadata {
                    kind: ConfinedEntryKind::RegularFile,
                    ..
                } => {}
                ConfinedMetadata {
                    kind: ConfinedEntryKind::Directory,
                    ..
                } => return Err(ConfinedFsError::IsADirectory),
            }
            let file = File::open(parent.path.join(leaf)).map_err(|err| {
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
            Ok(file)
        }
    }

    /// Atomically create or replace a descendant regular file (creating missing
    /// intermediate directories inside `self`), refusing directories, symlinks,
    /// and FIFOs/non-regular files without leaving staging files behind on error.
    pub fn write_atomic(&self, rel_path: &str, bytes: &[u8]) -> Result<(), ConfinedFsError> {
        let segments = parse_confined_segments(rel_path)?;
        self.write_atomic_segments(&segments, bytes)
    }

    /// Atomically create or replace a descendant regular file by pre-split segments.
    pub fn write_atomic_segments<S: AsRef<OsStr>>(
        &self,
        segments: &[S],
        bytes: &[u8],
    ) -> Result<(), ConfinedFsError> {
        let Some((leaf, parent_segs)) = segments.split_last() else {
            return Err(ConfinedFsError::IsADirectory);
        };
        let leaf = leaf.as_ref();
        validate_segment(leaf)?;
        let owned_parent;
        let parent = if parent_segs.is_empty() {
            self
        } else {
            owned_parent = self.walk_segments(parent_segs, true)?;
            &owned_parent
        };
        #[cfg(unix)]
        {
            let existing_mode = match inspect_unix_entry(&parent.fd, leaf) {
                Ok(UnixEntryInfo {
                    meta:
                        ConfinedMetadata {
                            kind: ConfinedEntryKind::RegularFile,
                            ..
                        },
                    mode,
                }) => Some(mode),
                Ok(UnixEntryInfo {
                    meta:
                        ConfinedMetadata {
                            kind: ConfinedEntryKind::Directory,
                            ..
                        },
                    ..
                }) => return Err(ConfinedFsError::IsADirectory),
                Err(ConfinedFsError::NotFound) => None,
                Err(err) => return Err(err),
            };
            let mode =
                existing_mode.unwrap_or_else(|| Mode::RUSR | Mode::WUSR | Mode::RGRP | Mode::ROTH);
            let (mut file, mut staged) = loop {
                let tmp_name = next_temp_name(leaf);
                match openat(
                    &parent.fd,
                    &tmp_name,
                    OFlags::WRONLY
                        | OFlags::CREATE
                        | OFlags::EXCL
                        | OFlags::NOFOLLOW
                        | OFlags::CLOEXEC,
                    mode,
                ) {
                    Ok(fd) => {
                        let staged = StagedTempFile {
                            dir: &parent.fd,
                            name: tmp_name,
                            published: false,
                        };
                        break (File::from(fd), staged);
                    }
                    Err(Errno::EXIST) => continue,
                    Err(err) => {
                        return Err(classify_file_open_err(
                            &parent.fd,
                            OsStr::new(&tmp_name),
                            err,
                        ));
                    }
                }
            };
            if existing_mode.is_some() {
                fchmod(&file, mode).map_err(|err| ConfinedFsError::Io(err.into()))?;
            }
            file.write_all(bytes).map_err(ConfinedFsError::Io)?;
            file.sync_all().map_err(ConfinedFsError::Io)?;
            drop(file);
            match inspect_unix_entry(&parent.fd, leaf) {
                Ok(UnixEntryInfo {
                    meta:
                        ConfinedMetadata {
                            kind: ConfinedEntryKind::RegularFile,
                            ..
                        },
                    ..
                })
                | Err(ConfinedFsError::NotFound) => {}
                Ok(UnixEntryInfo {
                    meta:
                        ConfinedMetadata {
                            kind: ConfinedEntryKind::Directory,
                            ..
                        },
                    ..
                }) => return Err(ConfinedFsError::IsADirectory),
                Err(err) => return Err(err),
            }
            renameat(&parent.fd, &staged.name, &parent.fd, leaf).map_err(|err| match err {
                Errno::ISDIR | Errno::NOTEMPTY | Errno::EXIST => ConfinedFsError::IsADirectory,
                Errno::NOENT => ConfinedFsError::NotFound,
                other => ConfinedFsError::Io(other.into()),
            })?;
            staged.published = true;
            Ok(())
        }
        #[cfg(not(unix))]
        {
            let target = parent.path.join(leaf);
            match inspect_std_entry(&target) {
                Ok(ConfinedMetadata {
                    kind: ConfinedEntryKind::RegularFile,
                    ..
                })
                | Err(ConfinedFsError::NotFound) => {}
                Ok(ConfinedMetadata {
                    kind: ConfinedEntryKind::Directory,
                    ..
                }) => return Err(ConfinedFsError::IsADirectory),
                Err(err) => return Err(err),
            }
            let (mut file, mut staged) = loop {
                let tmp_path = parent.path.join(next_temp_name(leaf));
                match OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&tmp_path)
                {
                    Ok(file) => {
                        break (
                            file,
                            StagedTempFile {
                                path: tmp_path,
                                published: false,
                            },
                        );
                    }
                    Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(err) => return Err(ConfinedFsError::Io(err)),
                }
            };
            file.write_all(bytes).map_err(ConfinedFsError::Io)?;
            file.sync_all().map_err(ConfinedFsError::Io)?;
            drop(file);
            match inspect_std_entry(&target) {
                Ok(ConfinedMetadata {
                    kind: ConfinedEntryKind::RegularFile,
                    ..
                })
                | Err(ConfinedFsError::NotFound) => {}
                Ok(ConfinedMetadata {
                    kind: ConfinedEntryKind::Directory,
                    ..
                }) => return Err(ConfinedFsError::IsADirectory),
                Err(err) => return Err(err),
            }
            fs::rename(&staged.path, &target).map_err(ConfinedFsError::Io)?;
            staged.published = true;
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn canonicalize_for_policy_handles_absent_tail_and_fails_closed() {
        let base = tempfile::tempdir().unwrap();
        let canon_base = fs::canonicalize(base.path()).unwrap();

        let absent = base.path().join("no").join("such").join("logs");
        assert_eq!(
            canonicalize_for_policy(&absent).unwrap(),
            canon_base.join("no").join("such").join("logs")
        );

        let file_path = base.path().join("not-a-dir");
        fs::write(&file_path, b"x").unwrap();
        assert!(canonicalize_for_policy(&file_path.join("child")).is_err());

        // `..` above a missing segment cannot be resolved safely and fails closed.
        assert!(canonicalize_for_policy(&base.path().join("missing").join("..")).is_err());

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
    fn validate_tenant_mount_scope_enforces_default_deny_and_segment_safety() {
        assert_eq!(
            validate_tenant_mount_scope_with_root(None, 7, None),
            Ok(None)
        );
        assert_eq!(
            validate_tenant_mount_scope_with_root(Some("   "), 7, None),
            Ok(None)
        );
        assert_eq!(
            validate_tenant_mount_scope_with_root(Some("acme"), 7, None),
            Err(MountPolicyError::MultiTenantMountsDisabled)
        );
        assert_eq!(
            validate_tenant_mount_scope_with_root(Some("acme"), 7, Some("  ")),
            Err(MountPolicyError::MultiTenantMountsDisabled)
        );
        for bad in ["..", ".", "a/b", r"a\b", "acme corp", "acme\0"] {
            assert_eq!(
                validate_tenant_mount_scope_with_root(Some(bad), 7, Some("/srv/tenants")),
                Err(MountPolicyError::InvalidTenantScope),
                "tenant_id {bad:?} must be rejected"
            );
        }
        assert_eq!(
            validate_tenant_mount_scope_with_root(Some("acme"), 0, Some("/srv/tenants")),
            Err(MountPolicyError::InvalidTenantScope)
        );
        assert_eq!(
            validate_tenant_mount_scope_with_root(
                Some(" acme-1.org_2 "),
                7,
                Some(" /srv/tenants ")
            ),
            Ok(Some(PathBuf::from("/srv/tenants/acme-1.org_2/u7")))
        );
    }

    #[test]
    fn resolve_allowed_mount_path_enforces_tenant_and_protected_boundaries() {
        let base = tempfile::tempdir().unwrap();
        let data_dir = base.path().join("data");
        let config_dir = data_dir.join("config");
        let logs_dir = base.path().join("logs");
        let uploads_dir = base.path().join("uploads");
        let ok_dir = base.path().join("ok");
        let tenant_root = base.path().join("tenants").join("acme").join("u7");
        let tenant_drive = tenant_root.join("drive");
        for dir in [&config_dir, &logs_dir, &uploads_dir, &ok_dir, &tenant_drive] {
            fs::create_dir_all(dir).unwrap();
        }
        let protected = [config_dir, data_dir.clone(), logs_dir, uploads_dir];

        assert_eq!(
            resolve_allowed_mount_path(&ok_dir, &protected, None),
            Ok(ResolvedMountPath::Existing(
                fs::canonicalize(&ok_dir).unwrap()
            ))
        );
        assert_eq!(
            resolve_allowed_mount_path(&ok_dir.join("absent"), &protected, None),
            Ok(ResolvedMountPath::Missing)
        );
        for candidate in [
            data_dir.clone(),
            data_dir.join("absent"),
            base.path().to_path_buf(),
            base.path().join("logs"),
            base.path().join("uploads"),
        ] {
            assert_eq!(
                resolve_allowed_mount_path(&candidate, &protected, None),
                Err(MountPolicyError::ProtectedDirectoryOverlap),
                "{}",
                candidate.display()
            );
        }

        // Tenant check precedes protected-directory check and rejects u70 sibling prefix.
        for candidate in [
            ok_dir.clone(),
            data_dir.clone(),
            data_dir.join("absent"),
            base.path().join("tenants").join("acme").join("u70"),
        ] {
            assert_eq!(
                resolve_allowed_mount_path(&candidate, &protected, Some(&tenant_root)),
                Err(MountPolicyError::OutsideTenantScope),
                "{}",
                candidate.display()
            );
        }
        assert_eq!(
            resolve_allowed_mount_path(&tenant_drive, &protected, Some(&tenant_root)),
            Ok(ResolvedMountPath::Existing(
                fs::canonicalize(&tenant_drive).unwrap()
            ))
        );
        assert_eq!(
            resolve_allowed_mount_path(
                &tenant_root.join("uploads").join("x"),
                &[tenant_root.join("uploads")],
                Some(&tenant_root),
            ),
            Err(MountPolicyError::ProtectedDirectoryOverlap)
        );
    }

    #[test]
    fn resolve_protected_dirs_matches_server_layout_and_env_overrides() {
        let env_from = |pairs: &[(&str, &str)]| {
            let map: BTreeMap<String, String> = pairs
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect();
            move |key: &str| map.get(key).cloned()
        };

        let dirs = resolve_protected_dirs_with_env(
            Some(Path::new("/srv/tofu/data/config")),
            None,
            env_from(&[]),
        );
        assert_eq!(
            dirs,
            vec![
                PathBuf::from("/srv/tofu/data/config"),
                PathBuf::from("/srv/tofu/data"),
                PathBuf::from("/srv/tofu/logs"),
                PathBuf::from("/srv/tofu/uploads"),
            ]
        );

        let from_data_root = resolve_protected_dirs_with_env(
            None,
            Some(Path::new("/srv/tofu/data")),
            env_from(&[
                ("TOFU_LOGS_DIR", "/var/log/tofu"),
                ("TOFU_UPLOADS_DIR", "/var/lib/tofu-uploads"),
            ]),
        );
        assert_eq!(
            from_data_root,
            vec![
                PathBuf::from("/srv/tofu/data/config"),
                PathBuf::from("/srv/tofu/data"),
                PathBuf::from("/var/log/tofu"),
                PathBuf::from("/var/lib/tofu-uploads"),
            ]
        );

        let from_env_base = resolve_protected_dirs_with_env(
            None,
            None,
            env_from(&[
                ("TOFU_DATA_DIR", "/opt/instance"),
                ("TOFU_CONFIG_DIR", "/etc/tofu"),
            ]),
        );
        assert_eq!(
            from_env_base,
            vec![
                PathBuf::from("/etc/tofu"),
                PathBuf::from("/opt/instance/data/config"),
                PathBuf::from("/opt/instance/data"),
                PathBuf::from("/opt/instance/logs"),
                PathBuf::from("/opt/instance/uploads"),
            ]
        );
    }

    #[test]
    fn parse_confined_segments_rejects_traversal_and_nul() {
        assert!(parse_confined_segments("").unwrap().is_empty());
        assert!(parse_confined_segments("  .  ").unwrap().is_empty());
        assert!(parse_confined_segments("/").unwrap().is_empty());
        assert_eq!(
            parse_confined_segments("/Papers/./notes.md").unwrap(),
            vec!["Papers", "notes.md"]
        );
        for bad in ["..", "/..", "a/../b", "a/../../b", "bad\0name", r"a\..\b"] {
            assert!(
                matches!(
                    parse_confined_segments(bad),
                    Err(ConfinedFsError::Escaped(_))
                ),
                "expected Escaped for {bad:?}"
            );
        }
    }

    #[test]
    fn confined_dir_supports_roundtrip_and_refuses_escape_and_special_files() {
        use std::io::Read as _;

        let base = tempfile::tempdir().unwrap();
        let canon_base = fs::canonicalize(base.path()).unwrap();
        let mount = canon_base.join("mount");
        let outside = canon_base.join("outside");
        fs::create_dir_all(&mount).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let outside_file = outside.join("secret.txt");
        fs::write(&outside_file, b"outside-secret").unwrap();

        assert!(matches!(
            ConfinedDir::open_root(Path::new("relative/path")),
            Err(ConfinedFsError::Escaped(_))
        ));
        assert!(matches!(
            ConfinedDir::open_root(&outside_file),
            Err(ConfinedFsError::NotADirectory)
        ));
        assert!(matches!(
            ConfinedDir::open_root(&canon_base.join("missing")),
            Err(ConfinedFsError::NotFound)
        ));

        let root = ConfinedDir::open_root(&mount).unwrap();
        assert_eq!(root.stat(".").unwrap().kind, ConfinedEntryKind::Directory);
        assert!(matches!(
            root.stat("missing"),
            Err(ConfinedFsError::NotFound)
        ));

        root.mkdir("a/b").unwrap();
        root.write_atomic("a/b/hello.txt", b"hello-world").unwrap();
        let mut buf = String::new();
        root.open_read("a/b/hello.txt")
            .unwrap()
            .read_to_string(&mut buf)
            .unwrap();
        assert_eq!(buf, "hello-world");

        // Overwrite truncates cleanly and preserves ordinary rwx mode bits on Unix.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(
                mount.join("a/b/hello.txt"),
                fs::Permissions::from_mode(0o755),
            )
            .unwrap();
        }
        root.write_atomic("a/b/hello.txt", b"hi").unwrap();
        assert_eq!(fs::read(mount.join("a/b/hello.txt")).unwrap(), b"hi");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::symlink_metadata(mount.join("a/b/hello.txt"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o755);
        }

        // Reject reading/writing a directory.
        assert!(matches!(
            root.open_read("a/b"),
            Err(ConfinedFsError::IsADirectory)
        ));
        assert!(matches!(
            root.write_atomic("a/b", b"x"),
            Err(ConfinedFsError::IsADirectory)
        ));

        #[cfg(unix)]
        {
            use std::os::unix::fs::{symlink, FileTypeExt as _};

            let link_root = canon_base.join("link-root");
            symlink(&mount, &link_root).unwrap();
            assert!(matches!(
                ConfinedDir::open_root(&link_root),
                Err(ConfinedFsError::Escaped(_))
            ));
            let inner = mount.join("real");
            fs::create_dir_all(&inner).unwrap();
            assert!(matches!(
                ConfinedDir::open_root(&link_root.join("real")),
                Err(ConfinedFsError::Escaped(_))
            ));

            symlink(&outside_file, mount.join("sym_file")).unwrap();
            symlink(&outside, mount.join("sym_dir")).unwrap();
            symlink(outside.join("dangling.txt"), mount.join("sym_dangling")).unwrap();

            assert!(matches!(
                root.stat("sym_file"),
                Err(ConfinedFsError::Escaped(_))
            ));
            assert!(matches!(
                root.stat("sym_dir"),
                Err(ConfinedFsError::Escaped(_))
            ));
            assert!(matches!(
                root.open_dir("sym_dir"),
                Err(ConfinedFsError::Escaped(_))
            ));
            assert!(matches!(
                root.open_read("sym_file"),
                Err(ConfinedFsError::Escaped(_))
            ));
            assert!(matches!(
                root.write_atomic("sym_file", b"bad"),
                Err(ConfinedFsError::Escaped(_))
            ));
            assert!(matches!(
                root.write_atomic("sym_dangling", b"bad"),
                Err(ConfinedFsError::Escaped(_))
            ));
            assert!(matches!(
                root.mkdir("sym_dir/sub"),
                Err(ConfinedFsError::Escaped(_))
            ));
            assert_eq!(fs::read(&outside_file).unwrap(), b"outside-secret");
            assert!(!outside.join("dangling.txt").exists());
            assert!(!outside.join("sub").exists());

            let fifo = mount.join("pipe");
            let status = std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap();
            assert!(status.success(), "mkfifo failed");
            assert!(matches!(
                root.stat("pipe"),
                Err(ConfinedFsError::Escaped(_))
            ));
            assert!(matches!(
                root.open_read("pipe"),
                Err(ConfinedFsError::Escaped(_))
            ));
            assert!(matches!(
                root.write_atomic("pipe", b"bad"),
                Err(ConfinedFsError::Escaped(_))
            ));
            assert!(fs::symlink_metadata(&fifo).unwrap().file_type().is_fifo());

            // Calling `read_dir` twice yields the same sorted, filtered entries (no symlinks/FIFOs).
            let first: Vec<OsString> = root
                .read_dir()
                .unwrap()
                .into_iter()
                .map(|e| e.name)
                .collect();
            let second: Vec<OsString> = root
                .read_dir()
                .unwrap()
                .into_iter()
                .map(|e| e.name)
                .collect();
            assert_eq!(first, vec![OsString::from("a"), OsString::from("real")]);
            assert_eq!(first, second);
        }

        // No leftover `.tofu-mount-tmp.*` files remain after writes/refusals.
        for entry in root.read_dir_names().unwrap() {
            assert!(
                !entry.to_string_lossy().starts_with(".tofu-mount-tmp."),
                "leftover temp file: {entry:?}"
            );
        }
    }

    #[test]
    fn expand_tilde_strips_multiple_leading_slashes_and_never_escapes_home() {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
        let expected = PathBuf::from(&home).join("etc/passwd");
        assert_eq!(expand_tilde("~//etc/passwd"), expected);
        assert_eq!(expand_tilde("~///etc/passwd"), expected);
        assert_eq!(expand_tilde("~///"), PathBuf::from(&home));
    }
}
