//! Shared pure-`std` local filesystem mount confinement policy.
//!
//! Single authority reused by the HTTP Resource Hub routes (`tofu-front-host`)
//! and the resident engine's resource tools (`tofu-core-rs`) so mount-root
//! validation, protected server directory overlap checks (`config`, `data`,
//! `logs`, `uploads`), and enterprise `TOFU_TENANT_MOUNTS_ROOT` default-deny
//! confinement cannot drift.

use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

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
            return PathBuf::from(home).join(rest);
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
}
