//! Lightweight OS-level kernel sandbox for everyday `run_command` executions.
//!
//! - **Linux (kernel >= 5.13)**: Native Landlock LSM via direct `libc::syscall`
//!   (zero external crates, zero `bwrap` fork overhead, works inside containers
//!   without user namespaces). Pre-compiles a single `O_CLOEXEC` ruleset FD in
//!   the parent before `fork()` so `pre_exec` runs strictly two async-signal-safe
//!   syscalls: `prctl(PR_SET_NO_NEW_PRIVS, 1)` + `landlock_restrict_self(fd, 0)`.
//! - **macOS**: Generates a minimal Seatbelt (`.sb`) profile for `/usr/bin/sandbox-exec`
//!   confining writes to the workspace and scratch roots and denying reads of
//!   sensitive user credential directories (`~/.ssh`, `~/.aws`, `~/.gnupg`, etc.).
//!
//! Security boundary:
//! - Filesystem **writes/creates/deletes/renames/truncates** are strictly confined
//!   to: the task workspace root, explicitly granted extra workspace roots,
//!   managed scratch/`TMPDIR`, the linked Git common directory (when `workspace`
//!   is a Git worktree so `git commit` works normally), and standard device nodes
//!   (`/dev/null`, `/dev/zero`, `/dev/tty`, `/dev/pts`).
//! - Sensitive host credential directories inside `$HOME` (`.ssh`, `.aws`,
//!   `.gnupg`, `.kube`, `.docker`, `.netrc`, `.git-credentials`, `.npmrc`,
//!   `.pypirc`, `.github_token`) are excluded from read allowlists so a prompt-
//!   injected command cannot exfiltrate host keys even when reading elsewhere.
//! - On kernels without Landlock support, degrades gracefully without breaking
//!   execution (static guards `dangerous_cmd`/`delete_guard`/`git_guard` remain active).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;
use tofu_core_utils::json_store::read_regular_nofollow_to_string_bounded;

/// Sensitive entries directly under `$HOME` denied to everyday shell commands.
pub const SENSITIVE_HOME_ENTRIES: &[&str] = &[
    ".ssh",
    ".aws",
    ".gnupg",
    ".kube",
    ".docker",
    ".netrc",
    ".git-credentials",
    ".npmrc",
    ".github_token",
    ".pypirc",
];

/// Execution sandbox mode for standalone headless runs (`tofu run`).
///
/// Server/daemon executions (`tofu-server`, `tofu-engine`) always confine to
/// workspace roots (`Workspace`) regardless of containerization to preserve
/// multi-user isolation boundaries. Standalone `tofu run` defaults to `Auto`,
/// enforcing full OS Landlock/Seatbelt confinement on bare-metal hosts while
/// deferring to the container boundary when already running inside an OCI
/// container (`/.dockerenv` or `/run/.containerenv`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SandboxMode {
    /// Enforce workspace confinement on hosts; use container boundary when
    /// running inside an OCI container (`/.dockerenv` / `/run/.containerenv`).
    Auto,
    /// Always enforce OS Landlock/Seatbelt + workspace path confinement.
    #[default]
    Workspace,
    /// Disable OS write confinement and allow full filesystem access.
    None,
}

impl SandboxMode {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "workspace" | "strict" => Some(Self::Workspace),
            "none" | "off" | "disabled" => Some(Self::None),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Workspace => "workspace",
            Self::None => "none",
        }
    }

    /// Resolve whether full filesystem access (skipping redundant OS Landlock/Seatbelt
    /// write confinement) applies for the current runtime environment.
    pub fn allows_full_filesystem(self) -> bool {
        match self {
            Self::None => true,
            Self::Workspace => false,
            Self::Auto => is_running_in_container(),
        }
    }

    /// Effective mode label after resolving `Auto` against container detection.
    pub fn effective_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Workspace => "workspace",
            Self::Auto => {
                if is_running_in_container() {
                    "container"
                } else {
                    "workspace"
                }
            }
        }
    }
}

/// Detect standard Linux OCI/Docker/Podman container markers.
pub fn is_running_in_container() -> bool {
    #[cfg(target_os = "linux")]
    {
        Path::new("/.dockerenv").exists() || Path::new("/run/.containerenv").exists()
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// Policy inputs describing what a single `run_command` child may touch.
#[derive(Debug, Clone)]
pub struct SandboxPolicy {
    /// Confined workspace root (writes allowed). If `/` (synthetic unit tests),
    /// write confinement is skipped so host-root test fixtures keep working.
    pub workspace_root: PathBuf,
    /// Additional explicitly authorized writable roots (e.g., extra roots, `TMPDIR`).
    pub extra_writable_roots: Vec<PathBuf>,
    /// Explicitly authorized read-only roots outside standard system paths.
    pub extra_readable_roots: Vec<PathBuf>,
    /// Optional home directory whose sensitive credential subpaths are withheld
    /// from read access (defaults to `$HOME`).
    pub home_dir: Option<PathBuf>,
    /// Additional exact paths (files or directories) explicitly withheld from
    /// read/write access (primarily used by tests and sensitive data dirs).
    pub denied_subpaths: Vec<PathBuf>,
}

impl SandboxPolicy {
    pub fn for_workspace(workspace_root: PathBuf, extra_writable_roots: Vec<PathBuf>) -> Self {
        let home_dir = std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|p| !p.as_os_str().is_empty());
        Self {
            workspace_root,
            extra_writable_roots,
            extra_readable_roots: Vec::new(),
            home_dir,
            denied_subpaths: Vec::new(),
        }
    }

    /// Resolve a linked Git worktree's shared `.git` common dir (if `workspace_root/.git`
    /// is a `gitdir: ...` file) so `git status`/`git commit` inside worktrees work cleanly.
    fn linked_git_common_dir(&self) -> Option<PathBuf> {
        let dot_git = self.workspace_root.join(".git");
        let meta = std::fs::symlink_metadata(&dot_git).ok()?;
        if !meta.file_type().is_file() {
            return None;
        }
        let raw = read_regular_nofollow_to_string_bounded(&dot_git, MAX_FRAME_BODY_BYTES).ok()?;
        let gitdir = raw.trim().strip_prefix("gitdir:")?.trim();
        let gitdir_path = if Path::new(gitdir).is_absolute() {
            PathBuf::from(gitdir)
        } else {
            self.workspace_root.join(gitdir)
        };
        let canon = std::fs::canonicalize(&gitdir_path).ok()?;
        // `.git/worktrees/<name>` -> common `.git` dir is two levels up when commondir says `../..`.
        let commondir_file = canon.join("commondir");
        if let Ok(rel) =
            read_regular_nofollow_to_string_bounded(&commondir_file, MAX_FRAME_BODY_BYTES)
        {
            let rel = rel.trim();
            if !rel.is_empty() {
                let common = if Path::new(rel).is_absolute() {
                    PathBuf::from(rel)
                } else {
                    canon.join(rel)
                };
                if let Ok(c) = std::fs::canonicalize(common) {
                    return Some(c);
                }
            }
        }
        Some(canon)
    }

    /// Collect canonical writable directories for this command.
    fn writable_dirs(&self) -> BTreeSet<PathBuf> {
        let mut out = BTreeSet::new();
        let mut push = |p: &Path| {
            if let Ok(c) = std::fs::canonicalize(p) {
                if c != Path::new("/") {
                    out.insert(c);
                }
            } else if p.is_absolute() && p != Path::new("/") {
                out.insert(p.to_path_buf());
            }
        };
        push(&self.workspace_root);
        for extra in &self.extra_writable_roots {
            push(extra);
        }
        if let Some(git_common) = self.linked_git_common_dir() {
            push(&git_common);
        }
        out
    }
}

// ── Linux Landlock Implementation ────────────────────────────────────────────

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::sync::OnceLock;

    const SYS_LANDLOCK_CREATE_RULESET: libc::c_long = 444;
    const SYS_LANDLOCK_ADD_RULE: libc::c_long = 445;
    const SYS_LANDLOCK_RESTRICT_SELF: libc::c_long = 446;

    const LANDLOCK_CREATE_RULESET_VERSION: u32 = 1 << 0;
    const LANDLOCK_RULE_PATH_BENEATH: u32 = 1;

    const ACCESS_FS_EXECUTE: u64 = 1 << 0;
    const ACCESS_FS_WRITE_FILE: u64 = 1 << 1;
    const ACCESS_FS_READ_FILE: u64 = 1 << 2;
    const ACCESS_FS_READ_DIR: u64 = 1 << 3;
    const ACCESS_FS_REMOVE_DIR: u64 = 1 << 4;
    const ACCESS_FS_REMOVE_FILE: u64 = 1 << 5;
    const ACCESS_FS_MAKE_CHAR: u64 = 1 << 6;
    const ACCESS_FS_MAKE_DIR: u64 = 1 << 7;
    const ACCESS_FS_MAKE_REG: u64 = 1 << 8;
    const ACCESS_FS_MAKE_SOCK: u64 = 1 << 9;
    const ACCESS_FS_MAKE_FIFO: u64 = 1 << 10;
    const ACCESS_FS_MAKE_BLOCK: u64 = 1 << 11;
    const ACCESS_FS_MAKE_SYM: u64 = 1 << 12;
    const ACCESS_FS_REFER: u64 = 1 << 13;
    const ACCESS_FS_TRUNCATE: u64 = 1 << 14;

    const FS_V1_ALL: u64 = ACCESS_FS_EXECUTE
        | ACCESS_FS_WRITE_FILE
        | ACCESS_FS_READ_FILE
        | ACCESS_FS_READ_DIR
        | ACCESS_FS_REMOVE_DIR
        | ACCESS_FS_REMOVE_FILE
        | ACCESS_FS_MAKE_CHAR
        | ACCESS_FS_MAKE_DIR
        | ACCESS_FS_MAKE_REG
        | ACCESS_FS_MAKE_SOCK
        | ACCESS_FS_MAKE_FIFO
        | ACCESS_FS_MAKE_BLOCK
        | ACCESS_FS_MAKE_SYM;

    const FS_READ_DIR_RIGHTS: u64 = ACCESS_FS_EXECUTE | ACCESS_FS_READ_FILE | ACCESS_FS_READ_DIR;
    const FS_FILE_ONLY_MASK: u64 =
        ACCESS_FS_EXECUTE | ACCESS_FS_WRITE_FILE | ACCESS_FS_READ_FILE | ACCESS_FS_TRUNCATE;

    #[repr(C)]
    struct LandlockRulesetAttr {
        handled_access_fs: u64,
    }

    #[repr(C, packed)]
    struct LandlockPathBeneathAttr {
        allowed_access: u64,
        parent_fd: i32,
    }

    pub fn detected_abi_version() -> Option<u32> {
        static ABI: OnceLock<Option<u32>> = OnceLock::new();
        *ABI.get_or_init(|| {
            // SAFETY: query-only syscall passing null attr & 0 size with VERSION flag.
            let rc = unsafe {
                libc::syscall(
                    SYS_LANDLOCK_CREATE_RULESET,
                    std::ptr::null::<LandlockRulesetAttr>(),
                    0usize,
                    LANDLOCK_CREATE_RULESET_VERSION,
                )
            };
            if rc > 0 {
                Some(rc as u32)
            } else {
                None
            }
        })
    }

    fn handled_fs_rights(abi: u32) -> u64 {
        let mut rights = FS_V1_ALL;
        if abi >= 2 {
            rights |= ACCESS_FS_REFER;
        }
        if abi >= 3 {
            rights |= ACCESS_FS_TRUNCATE;
        }
        rights
    }

    fn add_path_rule(ruleset_fd: RawFd, path: &Path, mut allowed: u64) {
        let Ok(cpath) = CString::new(path.as_os_str().as_bytes()) else {
            return;
        };
        let fd = unsafe {
            libc::open(
                cpath.as_ptr(),
                libc::O_PATH | libc::O_CLOEXEC | libc::O_NOFOLLOW,
            )
        };
        if fd < 0 {
            return;
        }
        let owned = unsafe { OwnedFd::from_raw_fd(fd) };
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(owned.as_raw_fd(), &mut st) } != 0 {
            return;
        }
        let is_dir = (st.st_mode & libc::S_IFMT) == libc::S_IFDIR;
        if !is_dir {
            allowed &= FS_FILE_ONLY_MASK;
        }
        if allowed == 0 {
            return;
        }
        let attr = LandlockPathBeneathAttr {
            allowed_access: allowed,
            parent_fd: owned.as_raw_fd(),
        };
        // SAFETY: `ruleset_fd` and `attr.parent_fd` are live open fds.
        let _ = unsafe {
            libc::syscall(
                SYS_LANDLOCK_ADD_RULE,
                ruleset_fd,
                LANDLOCK_RULE_PATH_BENEATH,
                (&attr as *const LandlockPathBeneathAttr).cast::<libc::c_void>(),
                0u32,
            )
        };
    }

    /// Standard system roots granted read+exec when a directory cannot be listed.
    ///
    /// A parent that refuses `read_dir` (nested Landlock rulesets, containers,
    /// strict ACLs) must not collapse the whole read allowance to nothing: that
    /// would make every `run_command` child fail `execve` with `EACCES`. Granting
    /// these well-known roots individually keeps toolchains usable while still
    /// withholding the sensitive subpaths.
    const SYSTEM_READ_ROOTS: &[&str] = &[
        "/usr", "/bin", "/sbin", "/lib", "/lib32", "/lib64", "/etc", "/proc", "/sys", "/dev",
        "/run", "/var", "/tmp", "/opt", "/nix", "/snap", "/boot", "/srv", "/media", "/mnt",
        "/home", "/root",
    ];

    /// Add read+exec access to `parent` subtree while withholding `excluded`
    /// children by enumerating non-excluded siblings (one level at a time down
    /// to each excluded target).
    fn add_read_excluding(
        ruleset_fd: RawFd,
        root: &Path,
        excluded: &BTreeSet<PathBuf>,
        read_rights: u64,
    ) {
        let Ok(canon_root) = std::fs::canonicalize(root) else {
            return;
        };
        if excluded.contains(&canon_root) {
            return;
        }
        let has_excluded_descendant = excluded
            .iter()
            .any(|ex| ex.starts_with(&canon_root) && ex != &canon_root);
        if !has_excluded_descendant {
            add_path_rule(ruleset_fd, &canon_root, read_rights);
            return;
        }
        // Directory contains a sensitive descendant: do NOT grant recursive read on
        // the directory itself; instead recurse into non-excluded children.
        let entries = match std::fs::read_dir(&canon_root) {
            Ok(entries) => entries,
            Err(_) => {
                // The directory cannot be listed (nested Landlock ruleset, container
                // runtime, or strict ACL). Grant the well-known system roots beneath it
                // one by one instead of granting nothing, so a host whose `/` is not
                // listable still gets a usable read+exec allowlist.
                for candidate in SYSTEM_READ_ROOTS {
                    let path = Path::new(candidate);
                    if path == canon_root || !path.starts_with(&canon_root) {
                        continue;
                    }
                    add_read_excluding(ruleset_fd, path, excluded, read_rights);
                }
                return;
            }
        };
        for entry in entries.flatten() {
            let child = entry.path();
            if excluded.contains(&child) {
                continue;
            }
            if let Ok(canon_child) = std::fs::canonicalize(&child) {
                if excluded.contains(&canon_child) {
                    continue;
                }
                add_read_excluding(ruleset_fd, &canon_child, excluded, read_rights);
            }
        }
    }

    pub struct PreparedLandlock {
        ruleset: OwnedFd,
    }

    impl PreparedLandlock {
        pub fn raw_fd(&self) -> RawFd {
            self.ruleset.as_raw_fd()
        }
    }

    pub fn prepare(policy: &SandboxPolicy) -> Option<PreparedLandlock> {
        // Synthetic unit tests passing `/` as workspace, or standalone container /
        // `--sandbox none` runs that explicitly grant `/` as an extra writable root,
        // skip redundant OS write confinement so container paths (`/tmp`, `/results`,
        // `/output`, `/var/lib/apt`, etc.) remain usable.
        if policy.workspace_root == Path::new("/")
            || policy
                .extra_writable_roots
                .iter()
                .any(|p| p == Path::new("/"))
        {
            return None;
        }
        let abi = detected_abi_version()?;
        let handled = handled_fs_rights(abi);
        let attr = LandlockRulesetAttr {
            handled_access_fs: handled,
        };
        // SAFETY: `attr` matches kernel ABI v1-v3 size (`size_of::<u64>()`).
        let fd = unsafe {
            libc::syscall(
                SYS_LANDLOCK_CREATE_RULESET,
                (&attr as *const LandlockRulesetAttr).cast::<libc::c_void>(),
                std::mem::size_of::<LandlockRulesetAttr>(),
                0u32,
            )
        };
        if fd < 0 {
            return None;
        }
        // Mark O_CLOEXEC so the ruleset fd closes automatically on execve.
        let ruleset = unsafe { OwnedFd::from_raw_fd(fd as RawFd) };
        unsafe {
            libc::fcntl(ruleset.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
        }

        let writable_dirs = policy.writable_dirs();
        if writable_dirs.is_empty() {
            return None;
        }

        // Build set of withheld sensitive paths (only those outside explicit
        // writable roots so a user intentionally working inside e.g. a temp
        // checkout is never locked out).
        let mut excluded: BTreeSet<PathBuf> = BTreeSet::new();
        if let Some(home) = &policy.home_dir {
            if let Ok(canon_home) = std::fs::canonicalize(home) {
                for entry in SENSITIVE_HOME_ENTRIES {
                    let candidate = canon_home.join(entry);
                    if candidate.exists()
                        && !writable_dirs.iter().any(|w| w.starts_with(&candidate))
                    {
                        excluded.insert(candidate);
                    }
                }
            }
        }
        for denied in &policy.denied_subpaths {
            let p = std::fs::canonicalize(denied).unwrap_or_else(|_| denied.clone());
            if !writable_dirs.iter().any(|w| w.starts_with(&p)) {
                excluded.insert(p);
            }
        }

        let read_rights = FS_READ_DIR_RIGHTS & handled;
        let rw_rights = handled;

        // 1. Grant read+exec across `/` while carving out excluded sensitive paths
        //    so standard toolchains (`/usr`, `/bin`, `/lib`, `/etc`, `/proc`,
        //    `/opt`, `/nix`, `$HOME/.cargo`, `$HOME/.local`, etc.) work seamlessly
        //    while `~/.ssh`, `~/.aws`, `~/.gnupg`, etc. are blocked by the kernel.
        add_read_excluding(ruleset.as_raw_fd(), Path::new("/"), &excluded, read_rights);

        // 2. Grant explicit extra readable roots (unless excluded).
        for root in &policy.extra_readable_roots {
            add_read_excluding(ruleset.as_raw_fd(), root, &excluded, read_rights);
        }

        // 3. Grant read+write strictly on workspace, extra_writable_roots,
        //    managed scratch/TMPDIR, and linked Git common dir.
        for dir in &writable_dirs {
            add_path_rule(ruleset.as_raw_fd(), dir, rw_rights);
        }

        // 4. Grant write on standard null/tty device nodes needed by shells & CLI tools.
        let dev_rw = (ACCESS_FS_READ_FILE | ACCESS_FS_WRITE_FILE | ACCESS_FS_TRUNCATE) & handled;
        for dev in ["/dev/null", "/dev/zero", "/dev/full", "/dev/tty"] {
            add_path_rule(ruleset.as_raw_fd(), Path::new(dev), dev_rw);
        }
        add_path_rule(ruleset.as_raw_fd(), Path::new("/dev/pts"), dev_rw);

        Some(PreparedLandlock { ruleset })
    }

    /// Async-signal-safe enforcement called inside `CommandExt::pre_exec`.
    /// Performs ONLY `prctl(PR_SET_NO_NEW_PRIVS, 1)` + `landlock_restrict_self`.
    pub unsafe fn enforce_in_pre_exec(ruleset_fd: RawFd) -> std::io::Result<()> {
        if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let rc = libc::syscall(SYS_LANDLOCK_RESTRICT_SELF, ruleset_fd, 0u32);
        if rc != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
}

// ── macOS Seatbelt Profile Generator ─────────────────────────────────────────

/// Escape a path string for Apple Seatbelt `.sb` string literals.
fn escape_sb_string(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Build a macOS Seatbelt (`.sb`) profile matching the Linux Landlock boundary:
/// - Allow default read/process/network operations,
/// - Deny all file writes outside `{workspace, extra_writable_roots, /dev/*}`,
/// - Deny reads of sensitive `$HOME` credential directories (`~/.ssh`, `~/.aws`, ...).
pub fn build_macos_seatbelt_profile(policy: &SandboxPolicy) -> Option<String> {
    if policy.workspace_root == Path::new("/")
        || policy
            .extra_writable_roots
            .iter()
            .any(|p| p == Path::new("/"))
    {
        return None;
    }
    let writable_dirs = policy.writable_dirs();
    if writable_dirs.is_empty() {
        return None;
    }
    let mut profile = String::from(
        "(version 1)\n\
         (allow default)\n\
         (deny file-write*)\n\
         (allow file-write* (literal \"/dev/null\") (literal \"/dev/zero\") (literal \"/dev/tty\") (subpath \"/dev/fd\"))\n",
    );
    for dir in &writable_dirs {
        let escaped = escape_sb_string(&dir.to_string_lossy());
        profile.push_str(&format!("(allow file-write* (subpath \"{escaped}\"))\n"));
    }
    if let Some(home) = &policy.home_dir {
        let canon_home = std::fs::canonicalize(home).unwrap_or_else(|_| home.clone());
        for entry in SENSITIVE_HOME_ENTRIES {
            let candidate = canon_home.join(entry);
            if !writable_dirs.iter().any(|w| w.starts_with(&candidate)) {
                let escaped = escape_sb_string(&candidate.to_string_lossy());
                profile.push_str(&format!("(deny file-read* (subpath \"{escaped}\"))\n"));
            }
        }
    }
    for denied in &policy.denied_subpaths {
        let p = std::fs::canonicalize(denied).unwrap_or_else(|_| denied.clone());
        if !writable_dirs.iter().any(|w| w.starts_with(&p)) {
            let escaped = escape_sb_string(&p.to_string_lossy());
            profile.push_str(&format!(
                "(deny file-read* file-write* (subpath \"{escaped}\"))\n"
            ));
        }
    }
    Some(profile)
}

// ── Cross-Platform Prepared Handle ───────────────────────────────────────────

pub struct PreparedSandbox {
    #[cfg(target_os = "linux")]
    landlock: Option<linux::PreparedLandlock>,
    #[cfg(target_os = "macos")]
    seatbelt_profile: Option<String>,
}

impl PreparedSandbox {
    pub fn prepare(policy: &SandboxPolicy) -> Self {
        #[cfg(target_os = "linux")]
        {
            Self {
                landlock: linux::prepare(policy),
            }
        }
        #[cfg(target_os = "macos")]
        {
            Self {
                seatbelt_profile: build_macos_seatbelt_profile(policy),
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = policy;
            Self {}
        }
    }

    pub fn is_active(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.landlock.is_some()
        }
        #[cfg(target_os = "macos")]
        {
            self.seatbelt_profile.is_some()
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            false
        }
    }

    #[cfg(target_os = "linux")]
    pub fn landlock_fd(&self) -> Option<std::os::fd::RawFd> {
        self.landlock.as_ref().map(linux::PreparedLandlock::raw_fd)
    }

    #[cfg(target_os = "macos")]
    pub fn seatbelt_profile(&self) -> Option<&str> {
        self.seatbelt_profile.as_deref()
    }

    /// Enforce the Landlock ruleset inside a `pre_exec` child hook.
    ///
    /// # Safety
    /// Must only be called in a freshly forked child process (`pre_exec`) with a
    /// valid, open Landlock ruleset file descriptor `ruleset_fd`, using only
    /// async-signal-safe syscalls.
    #[cfg(target_os = "linux")]
    pub unsafe fn enforce_in_pre_exec(ruleset_fd: std::os::fd::RawFd) -> std::io::Result<()> {
        linux::enforce_in_pre_exec(ruleset_fd)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn seatbelt_profile_confines_writes_and_blocks_ssh() {
        let mut policy = SandboxPolicy::for_workspace(
            PathBuf::from("/tmp/ws-demo"),
            vec![PathBuf::from("/tmp/scratch-demo")],
        );
        policy.home_dir = Some(PathBuf::from("/Users/dev"));
        let sb = build_macos_seatbelt_profile(&policy).expect("seatbelt profile");
        assert!(sb.contains("(deny file-write*)"));
        assert!(sb.contains("(allow file-write* (subpath \"/tmp/ws-demo\"))"));
        assert!(sb.contains("(deny file-read* (subpath \"/Users/dev/.ssh\"))"));
        assert!(sb.contains("(deny file-read* (subpath \"/Users/dev/.docker\"))"));
        assert!(sb.contains("(deny file-read* (subpath \"/Users/dev/.npmrc\"))"));
    }

    #[test]
    fn docker_and_npmrc_are_withheld_from_sandbox() {
        assert!(SENSITIVE_HOME_ENTRIES.contains(&".docker"));
        assert!(SENSITIVE_HOME_ENTRIES.contains(&".npmrc"));

        #[cfg(target_os = "linux")]
        {
            if linux::detected_abi_version().is_none() {
                return;
            }
            use std::os::unix::process::CommandExt;

            let base = std::env::temp_dir().join(format!(
                "tofu-landlock-docker-npmrc-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            let ws = base.join("workspace");
            let fake_home = base.join("fake_home");
            let docker_dir = fake_home.join(".docker");
            let docker_cfg = docker_dir.join("config.json");
            let npmrc_file = fake_home.join(".npmrc");
            std::fs::create_dir_all(&ws).unwrap();
            std::fs::create_dir_all(&docker_dir).unwrap();
            std::fs::write(&docker_cfg, r#"{"auths":{"registry":{"auth":"SECRET"}}}"#).unwrap();
            std::fs::write(&npmrc_file, "//registry.npmjs.org/:_authToken=NPM_SECRET\n").unwrap();

            let mut policy = SandboxPolicy::for_workspace(ws.clone(), vec![]);
            policy.home_dir = Some(fake_home);
            let prepared = PreparedSandbox::prepare(&policy);
            let fd = prepared.landlock_fd().expect("landlock ruleset fd");

            for secret_path in [&docker_cfg, &npmrc_file] {
                let mut cmd = Command::new("/bin/sh");
                cmd.arg("-c")
                    .arg(format!("cat '{}'", secret_path.display()))
                    .current_dir(&ws);
                unsafe {
                    cmd.pre_exec(move || PreparedSandbox::enforce_in_pre_exec(fd));
                }
                let out = cmd.output().unwrap();
                assert!(
                    !out.status.success(),
                    "sensitive path {} was unexpectedly readable: {}",
                    secret_path.display(),
                    String::from_utf8_lossy(&out.stdout)
                );
            }

            let _ = std::fs::remove_dir_all(&base);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_landlock_blocks_outside_writes_and_sensitive_reads() {
        if linux::detected_abi_version().is_none() {
            return;
        }
        use std::os::unix::process::CommandExt;

        let base = std::env::temp_dir().join(format!(
            "tofu-landlock-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let ws = base.join("workspace");
        let outside = base.join("outside");
        let secret_dir = base.join("fake_home").join(".ssh");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::create_dir_all(&secret_dir).unwrap();
        let secret_file = secret_dir.join("id_rsa");
        std::fs::write(&secret_file, "TOP-SECRET-KEY").unwrap();

        let mut policy = SandboxPolicy::for_workspace(ws.clone(), vec![]);
        policy.home_dir = Some(base.join("fake_home"));
        let prepared = PreparedSandbox::prepare(&policy);
        let fd = prepared.landlock_fd().expect("landlock ruleset fd");

        // 1. Writing inside workspace MUST succeed.
        let mut ok_cmd = Command::new("/bin/sh");
        ok_cmd
            .arg("-c")
            .arg("echo ok > allowed.txt && cat allowed.txt")
            .current_dir(&ws);
        unsafe {
            ok_cmd.pre_exec(move || PreparedSandbox::enforce_in_pre_exec(fd));
        }
        let ok_out = ok_cmd.output().unwrap();
        assert!(
            ok_out.status.success(),
            "in-workspace write failed: {}",
            String::from_utf8_lossy(&ok_out.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&ok_out.stdout).trim(), "ok");

        // 2. Writing outside workspace MUST be blocked by kernel Landlock.
        let escape_target = outside.join("escaped.txt");
        let mut write_escape = Command::new("/bin/sh");
        write_escape
            .arg("-c")
            .arg(format!("echo pwn > '{}'", escape_target.display()))
            .current_dir(&ws);
        unsafe {
            write_escape.pre_exec(move || PreparedSandbox::enforce_in_pre_exec(fd));
        }
        let write_out = write_escape.output().unwrap();
        assert!(
            !write_out.status.success(),
            "outside write unexpectedly succeeded!"
        );
        assert!(!escape_target.exists());

        // 3. Reading withheld sensitive credential file MUST be blocked by kernel Landlock.
        let mut read_secret = Command::new("/bin/sh");
        read_secret
            .arg("-c")
            .arg(format!("cat '{}'", secret_file.display()))
            .current_dir(&ws);
        unsafe {
            read_secret.pre_exec(move || PreparedSandbox::enforce_in_pre_exec(fd));
        }
        let secret_out = read_secret.output().unwrap();
        assert!(
            !secret_out.status.success(),
            "secret read unexpectedly succeeded: {}",
            String::from_utf8_lossy(&secret_out.stdout)
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn sandbox_mode_parse_and_root_grant_skips_confinement() {
        assert_eq!(SandboxMode::parse("auto"), Some(SandboxMode::Auto));
        assert_eq!(
            SandboxMode::parse("workspace"),
            Some(SandboxMode::Workspace)
        );
        assert_eq!(SandboxMode::parse("none"), Some(SandboxMode::None));
        assert_eq!(SandboxMode::parse("off"), Some(SandboxMode::None));
        assert_eq!(SandboxMode::parse("bogus"), None);

        assert!(!SandboxMode::Workspace.allows_full_filesystem());
        assert!(SandboxMode::None.allows_full_filesystem());

        // Granting `/` via extra_writable_roots (container / --sandbox none mode)
        // must bypass redundant OS write confinement while keeping `workspace_root`
        // as the working directory.
        let policy = SandboxPolicy::for_workspace(
            PathBuf::from("/tmp/ws-container"),
            vec![PathBuf::from("/")],
        );
        assert!(build_macos_seatbelt_profile(&policy).is_none());
        let prepared = PreparedSandbox::prepare(&policy);
        assert!(!prepared.is_active());
    }

    #[cfg(unix)]
    fn make_fifo(path: &Path) {
        let status = std::process::Command::new("mkfifo")
            .arg(path)
            .status()
            .expect("spawn mkfifo");
        assert!(status.success(), "mkfifo failed for {}", path.display());
    }

    #[cfg(unix)]
    fn run_nonblocking<T: Send + 'static>(
        fifo: &Path,
        label: &str,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        use std::os::unix::fs::OpenOptionsExt as _;
        use std::sync::mpsc;
        use std::time::Duration;
        let (tx, rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        match rx.recv_timeout(Duration::from_secs(3)) {
            Ok(value) => {
                let _ = handle.join();
                value
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let _ = handle.join();
                panic!("{label}: worker thread panicked on FIFO");
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let _ = std::fs::OpenOptions::new()
                    .write(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(fifo);
                let _ = handle.join();
                panic!("{label}: blocked on FIFO");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn linked_git_common_dir_refuses_symlink_fifo_and_oversized_files() {
        use std::os::unix::fs::symlink;

        let base = tempfile::tempdir().unwrap();
        let ws = base.path().join("ws");
        let gitdir = base.path().join("repo").join("worktrees").join("wt");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&gitdir).unwrap();
        std::fs::write(ws.join(".git"), format!("gitdir: {}\n", gitdir.display())).unwrap();
        let canon_gitdir = std::fs::canonicalize(&gitdir).unwrap();
        let policy = SandboxPolicy::for_workspace(ws.clone(), vec![]);
        let common = base.path().join("common.git");
        std::fs::create_dir_all(&common).unwrap();
        let commondir = gitdir.join("commondir");

        let symlink_target = base.path().join("symlink-commondir");
        std::fs::write(&symlink_target, format!("{}\n", common.display())).unwrap();
        symlink(&symlink_target, &commondir).unwrap();
        assert_eq!(
            policy.linked_git_common_dir(),
            Some(canon_gitdir.clone()),
            "symlinked commondir must be ignored"
        );

        std::fs::remove_file(&commondir).unwrap();
        make_fifo(&commondir);
        let fifo_policy = policy.clone();
        let got = run_nonblocking(&commondir, "git commondir", move || {
            fifo_policy.linked_git_common_dir()
        });
        assert_eq!(
            got,
            Some(canon_gitdir.clone()),
            "FIFO commondir must be ignored without blocking"
        );

        std::fs::remove_file(&commondir).unwrap();
        std::fs::write(
            &commondir,
            format!(
                "{}\n{}",
                common.display(),
                " ".repeat(tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES)
            ),
        )
        .unwrap();
        assert_eq!(
            policy.linked_git_common_dir(),
            Some(canon_gitdir),
            "oversized commondir must be ignored"
        );

        let ws_oversized = base.path().join("ws-oversized-dot-git");
        std::fs::create_dir_all(&ws_oversized).unwrap();
        std::fs::write(
            ws_oversized.join(".git"),
            format!(
                "gitdir: {}\n{}",
                gitdir.display(),
                " ".repeat(tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES)
            ),
        )
        .unwrap();
        assert!(
            SandboxPolicy::for_workspace(ws_oversized, vec![])
                .linked_git_common_dir()
                .is_none(),
            "oversized .git file must be ignored"
        );

        let ws_symlink = base.path().join("ws-symlink-dot-git");
        std::fs::create_dir_all(&ws_symlink).unwrap();
        let dot_git_target = base.path().join("dot-git-target");
        std::fs::write(&dot_git_target, format!("gitdir: {}\n", gitdir.display())).unwrap();
        symlink(&dot_git_target, ws_symlink.join(".git")).unwrap();
        assert!(
            SandboxPolicy::for_workspace(ws_symlink, vec![])
                .linked_git_common_dir()
                .is_none(),
            "symlinked .git file must be ignored"
        );

        let ws_fifo = base.path().join("ws-fifo-dot-git");
        std::fs::create_dir_all(&ws_fifo).unwrap();
        let dot_git_fifo = ws_fifo.join(".git");
        make_fifo(&dot_git_fifo);
        assert!(
            SandboxPolicy::for_workspace(ws_fifo, vec![])
                .linked_git_common_dir()
                .is_none(),
            "FIFO .git file must be ignored"
        );
    }
}
