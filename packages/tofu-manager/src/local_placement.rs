//! Fast local placement policy.
//!
//! Classifies the mount holding a path, measures uncached lookup latency when
//! needed, enforces free-space / inode reserves and age-cleaner exclusion, and
//! chooses one private local root for local storage and build caches.

use crate::envpolicy::Env;
use crate::json::Object;
use serde_json::{json, Value};
#[cfg(unix)]
use std::ffi::CString;
use std::fs::{self, File};
use std::io::{self, Read};
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::time::Instant;

pub const PURPOSE_NATIVE_BUILD: &str = "native-build";
pub const PURPOSE_WORKSPACES: &str = "task-workspaces";
pub const PURPOSE_LANES: &str = "agent-lanes";
pub const PURPOSE_INDEXES: &str = "reconstructible-indexes";
pub const PURPOSE_NATIVE_AUTHORITY: &str = "native-authority";

pub const MIN_SPEEDUP: f64 = 3.0;
pub const SLOW_LOOKUP_US: f64 = 50.0;
const GIB: u64 = 1024 * 1024 * 1024;
const RESERVE_FLOOR_BYTES: u64 = 2 * GIB;
const RESERVE_CEILING_BYTES: u64 = 8 * GIB;
const RESERVE_FRACTION: f64 = 0.05;
const LATENCY_SAMPLES: usize = 24;

const OFF_VALUES: [&str; 5] = ["0", "false", "no", "off", "disabled"];
const ON_VALUES: [&str; 6] = ["1", "true", "yes", "on", "enabled", "force"];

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

const NETWORK_FUSE_PREFIXES: [&str; 5] = [
    "fuse.beegfs",
    "fuse.bgfuse",
    "fuse.ceph",
    "fuse.glusterfs",
    "fuse.sshfs",
];

const LOCAL_BLOCK_FILESYSTEMS: [&str; 19] = [
    "apfs", "bcachefs", "btrfs", "exfat", "ext2", "ext3", "ext4", "f2fs", "hfs", "hfsplus", "jfs",
    "nilfs2", "ntfs", "ntfs3", "reiserfs", "ufs", "vfat", "xfs", "zfs",
];

const MEMORY_FILESYSTEMS: [&str; 2] = ["ramfs", "tmpfs"];
const OVERLAY_FILESYSTEMS: [&str; 3] = ["aufs", "overlay", "overlayfs"];

const AGE_CLEANED_ROOTS: [&str; 1] = ["/var/tmp"];
const TMPFILES_DIRECTORIES: [&str; 5] = [
    "/etc/tmpfiles.d",
    "/run/tmpfiles.d",
    "/usr/local/lib/tmpfiles.d",
    "/usr/lib/tmpfiles.d",
    "/lib/tmpfiles.d",
];
const TMPFILES_AGED_TYPES: &str = "dDevqQC";
const CRON_AGE_CLEANERS: [&str; 2] = ["tmpreaper", "tmpwatch"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Volume {
    pub filesystem_type: String,
    pub mount_point: String,
    pub storage_class: String,
    pub persistence: String,
    pub executable: bool,
    pub device: String,
}

impl Default for Volume {
    fn default() -> Self {
        Volume {
            filesystem_type: "unknown".into(),
            mount_point: String::new(),
            storage_class: "unknown".into(),
            persistence: "unknown".into(),
            executable: true,
            device: String::new(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Placement {
    pub selected: bool,
    pub purpose: String,
    pub mode: String,
    pub reason: String,
    pub root: String,
    pub source: Volume,
    pub target: Volume,
    pub source_latency_us: Option<f64>,
    pub target_latency_us: Option<f64>,
    pub free_bytes: Option<u64>,
}

fn round_one_decimal(value: f64) -> f64 {
    (value * 10.0).round() / 10.0
}

impl Placement {
    pub fn as_status(&self) -> Object {
        let speedup = match (self.source_latency_us, self.target_latency_us) {
            (Some(s), Some(t)) if s != 0.0 && t != 0.0 => Some(round_one_decimal(s / t)),
            _ => None,
        };
        let mut map = Object::new();
        map.insert("selected".into(), json!(self.selected));
        map.insert("purpose".into(), json!(self.purpose));
        map.insert("mode".into(), json!(self.mode));
        map.insert("reason".into(), json!(self.reason));
        map.insert("root".into(), json!(self.root));
        map.insert(
            "sourceFilesystem".into(),
            json!(self.source.filesystem_type),
        );
        map.insert("sourceClass".into(), json!(self.source.storage_class));
        map.insert(
            "targetFilesystem".into(),
            json!(self.target.filesystem_type),
        );
        map.insert("targetClass".into(), json!(self.target.storage_class));
        map.insert("targetPersistence".into(), json!(self.target.persistence));
        map.insert(
            "sourceLatencyUs".into(),
            self.source_latency_us
                .map(|v| json!(round_one_decimal(v)))
                .unwrap_or(Value::Null),
        );
        map.insert(
            "targetLatencyUs".into(),
            self.target_latency_us
                .map(|v| json!(round_one_decimal(v)))
                .unwrap_or(Value::Null),
        );
        map.insert(
            "speedup".into(),
            speedup.map(|v| json!(v)).unwrap_or(Value::Null),
        );
        map.insert(
            "freeBytes".into(),
            self.free_bytes.map(|v| json!(v)).unwrap_or(Value::Null),
        );
        map
    }
}

pub fn user_id() -> u32 {
    #[cfg(unix)]
    {
        // SAFETY: getuid has no preconditions.
        unsafe { libc::getuid() }
    }
    #[cfg(not(unix))]
    {
        0
    }
}

/// Process HOME from `HOME`/`USERPROFILE` env or `/etc/passwd` (`Path.home()`).
pub fn process_home() -> Option<PathBuf> {
    for key in ["HOME", "USERPROFILE"] {
        if let Ok(home) = std::env::var(key) {
            if !home.is_empty() {
                return Some(PathBuf::from(home));
            }
        }
    }
    #[cfg(unix)]
    {
        // SAFETY: getpwuid returns a pointer into static memory or null; we only copy pw_dir.
        unsafe {
            let pw = libc::getpwuid(libc::getuid());
            if !pw.is_null() && !(*pw).pw_dir.is_null() {
                let dir = std::ffi::CStr::from_ptr((*pw).pw_dir);
                if let Ok(text) = dir.to_str() {
                    if !text.is_empty() {
                        return Some(PathBuf::from(text));
                    }
                }
            }
        }
    }
    None
}

/// `Path(raw).expanduser()` using process HOME.
pub fn expanduser(raw: &str) -> PathBuf {
    if raw == "~" {
        return process_home().unwrap_or_else(|| PathBuf::from(raw));
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        if let Some(home) = process_home() {
            return home.join(rest);
        }
    }
    PathBuf::from(raw)
}

/// Python `tempfile.gettempdir()` on POSIX: first usable `TMPDIR`, `TEMP`, `TMP`, else `/tmp`.
pub fn gettempdir() -> PathBuf {
    for key in ["TMPDIR", "TEMP", "TMP"] {
        if let Ok(val) = std::env::var(key) {
            if !val.is_empty() {
                let candidate = PathBuf::from(&val);
                if candidate.is_dir() {
                    return candidate;
                }
            }
        }
    }
    PathBuf::from("/tmp")
}

/// Component-by-component symlink resolution matching Python's `os.path.realpath`
/// / `Path.resolve(strict=False)` (works for non-existent tails too).
pub fn realpath_non_strict(path: &Path) -> PathBuf {
    // Keep the drive or UNC share even when the final file does not exist yet.
    fn volume_root(path: &Path) -> PathBuf {
        path.components()
            .take_while(|part| matches!(part, Component::Prefix(_) | Component::RootDir))
            .collect()
    }

    let normalized = crate::win32::normalize_path(path.to_path_buf());
    let absolute = if normalized.is_absolute() {
        normalized
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(normalized)
    };
    let mut stack: Vec<PathBuf> = absolute
        .components()
        .filter_map(|c| match c {
            Component::RootDir => None,
            Component::CurDir => None,
            Component::ParentDir => Some(PathBuf::from("..")),
            Component::Normal(part) => Some(PathBuf::from(part)),
            Component::Prefix(_) => None,
        })
        .collect();
    stack.reverse();

    let mut resolved = volume_root(&absolute);
    let mut links_followed: usize = 0;

    while let Some(part) = stack.pop() {
        if part.as_os_str() == ".." {
            resolved.pop();
            continue;
        }
        resolved.push(&part);
        if links_followed < 40 {
            if let Ok(meta) = fs::symlink_metadata(&resolved) {
                if meta.file_type().is_symlink() {
                    if let Ok(target) = fs::read_link(&resolved) {
                        links_followed += 1;
                        resolved.pop();
                        if target.is_absolute() {
                            resolved = volume_root(&target);
                        }
                        let mut extra: Vec<PathBuf> = target
                            .components()
                            .filter_map(|c| match c {
                                Component::RootDir | Component::CurDir => None,
                                Component::ParentDir => Some(PathBuf::from("..")),
                                Component::Normal(p) => Some(PathBuf::from(p)),
                                Component::Prefix(_) => None,
                            })
                            .collect();
                        extra.reverse();
                        stack.extend(extra);
                    }
                }
            }
        }
    }
    crate::win32::normalize_path(resolved)
}

fn resolved_string(path: &Path) -> String {
    let expanded = expanduser(&path.to_string_lossy());
    realpath_non_strict(&expanded)
        .to_string_lossy()
        .into_owned()
}

pub fn is_within(path: &str, root: &str) -> bool {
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

pub fn decode_mount_path(value: &str) -> String {
    value
        .replace("\\040", " ")
        .replace("\\011", "\t")
        .replace("\\012", "\n")
        .replace("\\134", "\\")
}

pub fn classify_filesystem(filesystem_type: &str) -> &'static str {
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

pub fn is_remote_class(storage_class: &str) -> bool {
    matches!(storage_class, "network-filesystem" | "userspace-filesystem")
}

pub fn is_local_class(storage_class: &str) -> bool {
    matches!(storage_class, "local-block" | "container-overlay")
}

pub fn read_mountinfo() -> String {
    fs::read_to_string("/proc/self/mountinfo").unwrap_or_default()
}

pub fn temporary_root() -> String {
    resolved_string(Path::new("/tmp"))
}

pub fn ephemeral_roots(environ: &Env) -> Vec<String> {
    let mut roots = vec![temporary_root()];
    let temp = resolved_string(&gettempdir());
    if !roots.contains(&temp) {
        roots.push(temp);
    }
    if let Some(runtime_dir) = environ
        .get("XDG_RUNTIME_DIR")
        .map(|v| v.trim())
        .filter(|v| !v.is_empty())
    {
        let resolved = resolved_string(Path::new(runtime_dir));
        if !roots.contains(&resolved) {
            roots.push(resolved);
        }
    }
    roots
}

pub fn describe_volume(path: &Path, mountinfo_text: Option<&str>, environ: &Env) -> Volume {
    let resolved = resolved_string(path);
    let owned_text;
    let text = match mountinfo_text {
        Some(t) => t,
        None => {
            owned_text = read_mountinfo();
            &owned_text
        }
    };
    let mut best_mount = String::new();
    let mut best_filesystem = String::new();
    let mut best_options: Vec<String> = Vec::new();
    let mut best_device = String::new();

    for line in text.lines() {
        let Some((before, after)) = line.split_once(" - ") else {
            continue;
        };
        let mount_fields: Vec<&str> = before.split_whitespace().collect();
        let filesystem_fields: Vec<&str> = after.split_whitespace().collect();
        if mount_fields.len() < 5 || filesystem_fields.is_empty() {
            continue;
        }
        let decoded = decode_mount_path(mount_fields[4]);
        let trimmed = decoded.trim_end_matches('/');
        let mount_point = if trimmed.is_empty() {
            "/".to_owned()
        } else {
            trimmed.to_owned()
        };
        if is_within(&resolved, &mount_point) && mount_point.len() >= best_mount.len() {
            best_mount = mount_point;
            best_filesystem = filesystem_fields[0].to_owned();
            best_options = mount_fields
                .get(5)
                .map(|opts| opts.split(',').map(str::to_owned).collect())
                .unwrap_or_default();
            best_device = mount_fields[2].to_owned();
        }
    }

    let storage_class = classify_filesystem(&best_filesystem).to_owned();
    let mut persistence = match storage_class.as_str() {
        "local-block" => "persistent",
        "memory-filesystem" => "ephemeral",
        _ => "unknown",
    }
    .to_owned();
    if persistence != "ephemeral"
        && ephemeral_roots(environ)
            .iter()
            .any(|root| is_within(&resolved, root))
    {
        persistence = "ephemeral".to_owned();
    }
    Volume {
        filesystem_type: if best_filesystem.is_empty() {
            "unknown".into()
        } else {
            best_filesystem
        },
        mount_point: best_mount,
        storage_class,
        persistence,
        executable: !best_options.iter().any(|opt| opt == "noexec"),
        device: best_device,
    }
}

fn random_hex_16() -> String {
    let mut bytes = [0u8; 16];
    if let Ok(mut f) = File::open("/dev/urandom") {
        let _ = f.read_exact(&mut bytes);
    }
    hex::encode(bytes)
}

pub fn measure_lookup_latency(directory: &Path, samples: usize) -> Option<f64> {
    if !directory.is_dir() {
        return None;
    }
    let count = samples.max(3);
    let mut timings = Vec::with_capacity(count);
    for _ in 0..count {
        let probe = directory.join(format!(".tofu-latency-{}", random_hex_16()));
        let started = Instant::now();
        match fs::metadata(&probe) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            _ => return None,
        }
        timings.push(started.elapsed().as_secs_f64());
    }
    timings.sort_by(|a, b| a.total_cmp(b));
    Some(timings[timings.len() / 2] * 1e6)
}

pub fn placement_mode(purpose: &str, environ: &Env) -> &'static str {
    let (knob, default_mode) = match purpose {
        PURPOSE_INDEXES => (Some("TOFU_INDEX_FASTPATH"), "auto"),
        PURPOSE_NATIVE_AUTHORITY => (Some("TOFU_DB_FASTPATH"), "auto"),
        PURPOSE_WORKSPACES | PURPOSE_LANES => (None, "on"),
        _ => (None, "auto"),
    };
    let Some(knob) = knob else {
        return default_mode;
    };
    let value = environ
        .get(knob)
        .map(|v| v.trim().to_ascii_lowercase())
        .unwrap_or_default();
    if OFF_VALUES.contains(&value.as_str()) {
        return "off";
    }
    if ON_VALUES.contains(&value.as_str()) {
        return "on";
    }
    if value == "auto" {
        return "auto";
    }
    default_mode
}

fn root_leaf(purpose: &str) -> Option<&'static str> {
    match purpose {
        PURPOSE_NATIVE_BUILD => Some("native-builds"),
        PURPOSE_WORKSPACES => Some("workspaces"),
        PURPOSE_LANES => Some("lanes"),
        PURPOSE_INDEXES => Some("indexes"),
        PURPOSE_NATIVE_AUTHORITY => Some("native-authority"),
        _ => None,
    }
}

fn is_durable_purpose(purpose: &str) -> bool {
    matches!(
        purpose,
        PURPOSE_WORKSPACES | PURPOSE_LANES | PURPOSE_NATIVE_AUTHORITY
    )
}

fn is_unreconstructible_purpose(purpose: &str) -> bool {
    purpose == PURPOSE_NATIVE_AUTHORITY
}

fn temporary_candidate(purpose: &str) -> Option<PathBuf> {
    let leaf = root_leaf(purpose)?;
    Some(PathBuf::from(temporary_root()).join(format!("tofu-{}-{leaf}", user_id())))
}

fn env_home(environ: &Env) -> Option<PathBuf> {
    let home = environ
        .get("HOME")
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(process_home)?;
    if !home.is_absolute() || resolved_string(&home) == "/" {
        return None;
    }
    Some(home)
}

fn env_xdg(environ: &Env, name: &str, fallback: &[&str]) -> Option<PathBuf> {
    if let Some(configured) = environ
        .get(name)
        .map(|v| v.trim())
        .filter(|v| !v.is_empty())
    {
        let path = PathBuf::from(configured);
        if path.is_absolute() {
            return Some(path);
        }
    }
    let mut base = env_home(environ)?;
    for part in fallback {
        base.push(part);
    }
    Some(base)
}

pub fn candidate_roots(purpose: &str, environ: &Env) -> Vec<PathBuf> {
    let Some(leaf) = root_leaf(purpose) else {
        return Vec::new();
    };
    if let Some(explicit) = environ
        .get("TOFU_LOCAL_DIR")
        .map(|v| v.trim())
        .filter(|v| !v.is_empty())
    {
        return vec![expanduser(explicit).join(leaf)];
    }
    let (name, fallback): (&str, &[&str]) = if !is_durable_purpose(purpose) {
        ("XDG_CACHE_HOME", &[".cache"])
    } else {
        ("XDG_STATE_HOME", &[".local", "state"])
    };
    let home = env_home(environ);
    let mut bases = Vec::new();
    if let Some(xdg) = env_xdg(environ, name, fallback) {
        bases.push(xdg);
    }
    if let Some(mut h) = home {
        for part in fallback {
            h.push(part);
        }
        bases.push(h);
    }
    let mut roots = Vec::new();
    if !is_unreconstructible_purpose(purpose) {
        if let Some(temp) = temporary_candidate(purpose) {
            roots.push(temp);
        }
    }
    for base in bases {
        let candidate = base.join("tofu").join(leaf);
        if !roots.contains(&candidate) {
            roots.push(candidate);
        }
    }
    roots
}

pub fn nearest_existing(path: &Path) -> PathBuf {
    let mut candidate = path.to_path_buf();
    while !candidate.exists() {
        let Some(parent) = candidate.parent() else {
            break;
        };
        if parent == candidate {
            break;
        }
        candidate = parent.to_path_buf();
    }
    candidate
}

pub fn ensure_private_directory(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    builder.mode(0o700);
    builder.create(path)?;
    let meta = fs::symlink_metadata(path)?;
    if !meta.file_type().is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "placement root is not a private directory: {}",
                path.display()
            ),
        ));
    }
    #[cfg(unix)]
    if meta.uid() != user_id() || (meta.mode() & 0o077) != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "placement root is not a private directory: {}",
                path.display()
            ),
        ));
    }
    Ok(())
}

pub fn reserve_bytes(total_bytes: u64) -> u64 {
    let quarter = total_bytes / 4;
    let frac = (total_bytes as f64 * RESERVE_FRACTION) as u64;
    quarter
        .min(RESERVE_CEILING_BYTES)
        .min(RESERVE_FLOOR_BYTES.max(frac))
}

pub fn statvfs_usage(path: &Path) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        let target = nearest_existing(path);
        let raw = CString::new(target.as_os_str().as_bytes()).ok()?;
        // SAFETY: zeroed statvfs is valid out-parameter.
        let mut info: libc::statvfs = unsafe { std::mem::zeroed() };
        // SAFETY: raw is NUL-terminated path; info is valid out-parameter.
        if unsafe { libc::statvfs(raw.as_ptr(), &mut info) } != 0 {
            return None;
        }
        let frsize = if info.f_frsize > 0 {
            info.f_frsize as u128
        } else {
            info.f_bsize as u128
        };
        let total = u64::try_from((info.f_blocks as u128).saturating_mul(frsize)).ok()?;
        let free = u64::try_from((info.f_bavail as u128).saturating_mul(frsize)).ok()?;
        Some((total, free))
    }
    #[cfg(windows)]
    {
        let (total, free) = crate::win32::disk_capacity_bytes(path);
        Some((total?, free?))
    }
}

pub fn has_free_inodes(path: &Path, required: u64) -> bool {
    #[cfg(unix)]
    {
        let target = nearest_existing(path);
        let Ok(raw) = CString::new(target.as_os_str().as_bytes()) else {
            return false;
        };
        // SAFETY: zeroed statvfs is valid out-parameter.
        let mut info: libc::statvfs = unsafe { std::mem::zeroed() };
        // SAFETY: raw is NUL-terminated path; info is valid out-parameter.
        if unsafe { libc::statvfs(raw.as_ptr(), &mut info) } != 0 {
            return false;
        }
        let total = info.f_files as u64;
        if total == 0 {
            return true;
        }
        let reserve = (total / 4).min(128u64.max(8192u64.min(total / 100)));
        let avail = info.f_favail as u64;
        avail > 0 && avail >= required.saturating_add(reserve)
    }
    #[cfg(not(unix))]
    {
        let _ = (path, required);
        true
    }
}

pub fn has_free_space(path: &Path, required_bytes: u64, required_inodes: u64) -> bool {
    let Some((total, free)) = statvfs_usage(path) else {
        return false;
    };
    free > 0
        && free >= required_bytes.saturating_add(reserve_bytes(total))
        && has_free_inodes(path, required_inodes)
}

fn tmpfiles_text() -> String {
    let mut chosen: std::collections::BTreeMap<String, PathBuf> = std::collections::BTreeMap::new();
    for directory in TMPFILES_DIRECTORIES {
        let Ok(entries) = fs::read_dir(directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with(".conf") {
                chosen.entry(name).or_insert_with(|| entry.path());
            }
        }
    }
    let mut parts = Vec::new();
    for path in chosen.values() {
        if let Ok(bytes) = fs::read(path) {
            parts.push(String::from_utf8_lossy(&bytes).into_owned());
        }
    }
    parts.join("\n")
}

/// Exact match for Python `fnmatch.fnmatchcase` (`*`, `?`, `[seq]`, `[!seq]`).
pub fn fnmatch_case(text: &str, pattern: &str) -> bool {
    let t: Vec<char> = text.chars().collect();
    let p: Vec<char> = pattern.chars().collect();
    fnmatch_inner(&t, &p)
}

fn fnmatch_inner(t: &[char], p: &[char]) -> bool {
    let (mut ti, mut pi) = (0usize, 0usize);
    while pi < p.len() {
        match p[pi] {
            '*' => {
                while pi < p.len() && p[pi] == '*' {
                    pi += 1;
                }
                if pi == p.len() {
                    return true;
                }
                for next_ti in ti..=t.len() {
                    if fnmatch_inner(&t[next_ti..], &p[pi..]) {
                        return true;
                    }
                }
                return false;
            }
            '?' => {
                if ti >= t.len() {
                    return false;
                }
                ti += 1;
                pi += 1;
            }
            '[' => {
                if ti >= t.len() {
                    return false;
                }
                let mut j = pi + 1;
                let negate = j < p.len() && p[j] == '!';
                if negate {
                    j += 1;
                }
                if j < p.len() && p[j] == ']' {
                    j += 1;
                }
                while j < p.len() && p[j] != ']' {
                    j += 1;
                }
                if j >= p.len() {
                    if t[ti] != '[' {
                        return false;
                    }
                    ti += 1;
                    pi += 1;
                } else {
                    let class_start = pi + 1 + usize::from(negate);
                    let class = &p[class_start..j];
                    let ch = t[ti];
                    let mut matched = false;
                    let mut k = 0;
                    while k < class.len() {
                        if k + 2 < class.len() && class[k + 1] == '-' {
                            if ch >= class[k] && ch <= class[k + 2] {
                                matched = true;
                            }
                            k += 3;
                        } else {
                            if ch == class[k] {
                                matched = true;
                            }
                            k += 1;
                        }
                    }
                    if matched == negate {
                        return false;
                    }
                    ti += 1;
                    pi = j + 1;
                }
            }
            ch => {
                if ti >= t.len() || t[ti] != ch {
                    return false;
                }
                ti += 1;
                pi += 1;
            }
        }
    }
    ti == t.len()
}

fn tmpfiles_ages(path: &str, text: &str) -> bool {
    let mut ancestors = Vec::new();
    let mut cur = PathBuf::from(path);
    loop {
        ancestors.push(cur.to_string_lossy().into_owned());
        let Some(parent) = cur.parent() else {
            break;
        };
        if parent == cur {
            break;
        }
        cur = parent.to_path_buf();
    }
    for line in text.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 6 || fields[0].starts_with('#') {
            continue;
        }
        let first_char = fields[0].chars().next().unwrap_or(' ');
        if !TMPFILES_AGED_TYPES.contains(first_char) || fields[5] == "-" {
            continue;
        }
        let mut pattern = fields[1].replace("%%", "\0");
        while let Some(idx) = pattern.find('%') {
            let next_end = pattern[idx + 1..]
                .chars()
                .next()
                .map(|c| idx + 1 + c.len_utf8())
                .unwrap_or(pattern.len());
            pattern.replace_range(idx..next_end, "*");
        }
        pattern = pattern.replace('\0', "%");
        let trimmed = pattern.trim_end_matches('/');
        let pattern = if trimmed.is_empty() { "/" } else { trimmed };
        if ancestors
            .iter()
            .any(|ancestor| fnmatch_case(ancestor, pattern))
        {
            return true;
        }
    }
    false
}

fn conventionally_age_cleaned(path: &str) -> bool {
    AGE_CLEANED_ROOTS
        .iter()
        .any(|root| is_within(path, &resolved_string(Path::new(root))))
}

fn which_on_path(binary: &str) -> bool {
    let name = crate::win32::exe_name(binary);
    let path_var = std::env::var_os("PATH").unwrap_or_default();
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(&name);
        if crate::server_binary::is_executable_file(&candidate) {
            return true;
        }
    }
    false
}

pub fn age_cleaned(
    path: &Path,
    tmpfiles_override: Option<&str>,
    cron_cleaners_override: Option<&[&str]>,
) -> bool {
    let resolved = resolved_string(path);
    if conventionally_age_cleaned(&resolved) {
        return true;
    }
    let owned_text;
    let text = match tmpfiles_override {
        Some(t) => t,
        None => {
            owned_text = tmpfiles_text();
            &owned_text
        }
    };
    if !text.is_empty() && tmpfiles_ages(&resolved, text) {
        return true;
    }
    if !is_within(&resolved, &temporary_root()) {
        return false;
    }
    if !cfg!(target_os = "linux") {
        return true;
    }
    match cron_cleaners_override {
        Some(list) => !list.is_empty(),
        None => CRON_AGE_CLEANERS.iter().any(|name| which_on_path(name)),
    }
}

fn dedicated_temporary_disk(target: &Volume) -> bool {
    let mount = if target.mount_point.is_empty() {
        "/"
    } else {
        target.mount_point.as_str()
    };
    target.storage_class == "local-block" && resolved_string(Path::new(mount)) == temporary_root()
}

pub fn scratch_disk(mountinfo_text: Option<&str>) -> Option<String> {
    let root = temporary_root();
    let empty = Env::new();
    let volume = describe_volume(Path::new(&root), mountinfo_text, &empty);
    if dedicated_temporary_disk(&volume) && !age_cleaned(Path::new(&root), None, None) {
        Some(root)
    } else {
        None
    }
}

fn persistence_admitted(purpose: &str, mode: &str, persistence: &str) -> bool {
    if persistence == "ephemeral" {
        return false;
    }
    if persistence == "unknown" && is_unreconstructible_purpose(purpose) {
        return mode == "on";
    }
    true
}

fn same_volume(source: &Volume, target: &Volume, source_path: &Path, target_path: &Path) -> bool {
    if !source.device.is_empty() && !target.device.is_empty() {
        return source.device == target.device;
    }
    #[cfg(unix)]
    {
        match (fs::metadata(source_path), fs::metadata(target_path)) {
            (Ok(a), Ok(b)) => a.dev() == b.dev(),
            _ => false,
        }
    }
    #[cfg(not(unix))]
    {
        source_path.components().next() == target_path.components().next()
    }
}

fn access_wx(path: &Path) -> bool {
    #[cfg(unix)]
    {
        let Ok(raw) = CString::new(path.as_os_str().as_bytes()) else {
            return false;
        };
        // SAFETY: raw is a valid NUL-terminated path.
        unsafe { libc::access(raw.as_ptr(), libc::W_OK | libc::X_OK) == 0 }
    }
    #[cfg(not(unix))]
    {
        path.is_dir()
    }
}

pub fn choose_local_root(
    source_path: &Path,
    purpose: &str,
    environ: &Env,
    required_bytes: u64,
    mountinfo_text: Option<&str>,
    create: bool,
) -> Placement {
    let mode = placement_mode(purpose, environ).to_owned();
    if mode == "off" {
        return Placement {
            selected: false,
            purpose: purpose.to_owned(),
            mode,
            reason: "disabled".into(),
            root: String::new(),
            source: Volume::default(),
            target: Volume::default(),
            source_latency_us: None,
            target_latency_us: None,
            free_bytes: None,
        };
    }
    let source = describe_volume(source_path, mountinfo_text, environ);
    if mode == "auto"
        && (is_local_class(&source.storage_class) || source.storage_class == "memory-filesystem")
    {
        return Placement {
            selected: false,
            purpose: purpose.to_owned(),
            mode,
            reason: "source-local".into(),
            root: String::new(),
            source,
            target: Volume::default(),
            source_latency_us: None,
            target_latency_us: None,
            free_bytes: None,
        };
    }
    let source_directory = nearest_existing(Path::new(&resolved_string(source_path)));
    let mut source_latency: Option<f64> = None;
    let mut reason = "no-candidate".to_owned();
    let mut last_target = Volume::default();
    let mut eligible: Vec<(u64, PathBuf, Volume, Option<f64>)> = Vec::new();
    let candidates = candidate_roots(purpose, environ);
    let temp_cand = temporary_candidate(purpose);
    let scratch = if temp_cand.as_ref().is_some_and(|t| candidates.contains(t)) {
        scratch_disk(mountinfo_text)
    } else {
        None
    };

    for candidate in candidates {
        if !candidate.is_absolute() {
            reason = "candidate-not-absolute".into();
            continue;
        }
        let existing = nearest_existing(&candidate);
        if !access_wx(&existing) {
            reason = "candidate-unusable".into();
            continue;
        }
        let target = describe_volume(&existing, mountinfo_text, environ);
        last_target = target.clone();
        if is_remote_class(&target.storage_class) || target.storage_class == "memory-filesystem" {
            reason = "candidate-not-local".into();
            continue;
        }
        if purpose == PURPOSE_INDEXES && !is_local_class(&target.storage_class) {
            reason = "candidate-not-local".into();
            continue;
        }
        if !target.executable && purpose != PURPOSE_INDEXES {
            reason = "candidate-noexec".into();
            continue;
        }
        let mut persistence = target.persistence.clone();
        if temp_cand.as_ref() == Some(&candidate) {
            if scratch.is_none()
                || !dedicated_temporary_disk(&target)
                || age_cleaned(Path::new(&resolved_string(&candidate)), None, None)
            {
                reason = "candidate-persistence-ephemeral".into();
                continue;
            }
            persistence = "unknown".into();
        } else if conventionally_age_cleaned(&resolved_string(&candidate)) {
            reason = "candidate-persistence-ephemeral".into();
            continue;
        } else if scratch.is_some() && target.storage_class == "container-overlay" {
            reason = "candidate-overlay-beside-temporary-disk".into();
            continue;
        }
        if !persistence_admitted(purpose, &mode, &persistence) {
            reason = format!("candidate-persistence-{persistence}");
            continue;
        }
        if same_volume(&source, &target, &source_directory, &existing) {
            reason = "candidate-on-source-volume".into();
            continue;
        }
        let Some((total, free)) = statvfs_usage(&existing) else {
            reason = "candidate-unusable".into();
            continue;
        };
        if free == 0 || free < required_bytes.saturating_add(reserve_bytes(total)) {
            reason = "insufficient-space".into();
            continue;
        }
        if !has_free_inodes(&existing, 0) {
            reason = "insufficient-inodes".into();
            continue;
        }
        let mut target_latency: Option<f64> = None;
        if mode == "auto" {
            if source_latency.is_none() {
                source_latency = measure_lookup_latency(&source_directory, LATENCY_SAMPLES);
            }
            target_latency = measure_lookup_latency(&existing, LATENCY_SAMPLES);
            let (Some(src_lat), Some(tgt_lat)) = (source_latency, target_latency) else {
                reason = "latency-unmeasured".into();
                continue;
            };
            if src_lat == 0.0 || tgt_lat == 0.0 {
                reason = "latency-unmeasured".into();
                continue;
            }
            if !is_remote_class(&source.storage_class) && src_lat < SLOW_LOOKUP_US {
                return Placement {
                    selected: false,
                    purpose: purpose.to_owned(),
                    mode,
                    reason: "source-fast".into(),
                    root: String::new(),
                    source,
                    target,
                    source_latency_us: Some(src_lat),
                    target_latency_us: Some(tgt_lat),
                    free_bytes: Some(free),
                };
            }
            if src_lat / tgt_lat < MIN_SPEEDUP {
                reason = "insufficient-speedup".into();
                continue;
            }
        }
        eligible.push((free, candidate, target, target_latency));
    }

    // Stable sort descending by free space (candidate order breaks ties, matching Python).
    eligible.sort_by_key(|a| std::cmp::Reverse(a.0));
    for (free, candidate, target, target_latency) in eligible {
        let ok = if create {
            ensure_private_directory(&candidate).is_ok()
        } else if let Ok(meta) = fs::symlink_metadata(&candidate) {
            #[cfg(unix)]
            {
                meta.file_type().is_dir()
                    && meta.uid() == user_id()
                    && (meta.permissions().mode() & 0o077) == 0
            }
            #[cfg(not(unix))]
            {
                meta.file_type().is_dir()
            }
        } else {
            true
        };
        if !ok {
            reason = "candidate-unusable".into();
            continue;
        }
        return Placement {
            selected: true,
            purpose: purpose.to_owned(),
            mode,
            reason: "selected".into(),
            root: candidate.to_string_lossy().into_owned(),
            source,
            target,
            source_latency_us: source_latency,
            target_latency_us: target_latency,
            free_bytes: Some(free),
        };
    }

    Placement {
        selected: false,
        purpose: purpose.to_owned(),
        mode,
        reason,
        root: String::new(),
        source,
        target: last_target,
        source_latency_us: source_latency,
        target_latency_us: None,
        free_bytes: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mountinfo_classification_matches_python_rules() {
        let mountinfo = "\
10 1 0:20 / / rw,relatime - overlay overlay rw
20 10 8:1 / /local rw,relatime - ext4 /dev/sda1 rw
21 10 8:2 / /noexec rw,noexec - ext4 /dev/sda2 rw
22 10 0:40 / /mnt/remote rw - fuse.bgfuse bgfuse rw
23 10 0:50 / /dev/shm rw - tmpfs tmpfs rw
";
        let env = Env::new();
        let remote = describe_volume(Path::new("/mnt/remote/project"), Some(mountinfo), &env);
        assert_eq!(remote.storage_class, "network-filesystem");
        assert_eq!(remote.filesystem_type, "fuse.bgfuse");
        assert_eq!(remote.persistence, "unknown");
        assert!(remote.executable);

        let local = describe_volume(Path::new("/local/cache"), Some(mountinfo), &env);
        assert_eq!(local.storage_class, "local-block");
        assert_eq!(local.persistence, "persistent");

        let noexec = describe_volume(Path::new("/noexec/bin"), Some(mountinfo), &env);
        assert!(!noexec.executable);

        let mem = describe_volume(Path::new("/dev/shm/x"), Some(mountinfo), &env);
        assert_eq!(mem.storage_class, "memory-filesystem");
        assert_eq!(mem.persistence, "ephemeral");
    }

    #[test]
    fn tmpfiles_aging_and_fnmatch_work() {
        assert!(fnmatch_case("/tmp/foo", "/tmp/*"));
        assert!(fnmatch_case("/tmp", "/tmp"));
        assert!(!fnmatch_case("/var/cache", "/tmp/*"));
        assert!(tmpfiles_ages(
            "/tmp/tofu-1000/x",
            "q /tmp 1777 root root 10d\n"
        ));
        assert!(!tmpfiles_ages(
            "/tmp/tofu-1000/x",
            "q /tmp 1777 root root -\n"
        ));
        assert!(tmpfiles_ages(
            "/run/user/1000/cache",
            "d /run/user/%u 0700 - - 30d\n"
        ));
    }

    #[test]
    fn reserve_bytes_bounds_match_python() {
        assert_eq!(reserve_bytes(100 * GIB), 5 * GIB);
        assert_eq!(reserve_bytes(10 * GIB), 2 * GIB);
        assert_eq!(reserve_bytes(1000 * GIB), 8 * GIB);
        assert_eq!(reserve_bytes(4 * GIB), GIB);
    }

    #[cfg(windows)]
    #[test]
    fn realpath_non_strict_preserves_windows_volume_for_missing_tails() {
        let root = std::env::temp_dir();
        let path = root
            .join("nonexistent-tofu-dir")
            .join("..")
            .join("tofu.exe");
        assert_eq!(realpath_non_strict(&path), root.join("tofu.exe"));
    }

    #[cfg(unix)]
    #[test]
    fn realpath_non_strict_resolves_symlinks_and_nonexistent_tails() {
        let base = std::env::temp_dir().join(format!("tofu-lp-rp-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let real = base.join("real");
        fs::create_dir_all(&real).unwrap();
        let link = base.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let resolved = realpath_non_strict(&link.join("missing/../tail"));
        assert_eq!(resolved, fs::canonicalize(&real).unwrap().join("tail"));
        let _ = fs::remove_dir_all(&base);
    }
}
