//! Host-local bytecode cache for managed server workers
//! (`serverctl_pkg/python_bytecode_cache.py`).
//!
//! Selects and maintains one private local `PYTHONPYCACHEPREFIX`, reclaims
//! dead/expired namespaces, validates and reacquires shared namespace leases
//! directly as `OwnedFd`s in this manager process, and launches detached
//! bytecode sweeps when due.

use crate::child::{self, Spec};
use crate::envpolicy::{process_environment, Env};
use crate::json::{python_compact_sorted, Object};
use crate::local_placement::{
    describe_volume, gettempdir, has_free_space, nearest_existing, process_home,
    realpath_non_strict, user_id, Volume,
};
use crate::runtime::FlockLease;
use crate::timing::now;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::ffi::CString;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};

pub const TTL_SECONDS: f64 = 7.0 * 24.0 * 60.0 * 60.0;
pub const SWEEP_INTERVAL_SECONDS: f64 = 6.0 * 60.0 * 60.0;
pub const IDENTITY_NAME: &str = ".identity.json";
pub const SWEEP_MARKER_NAME: &str = ".last-swept";
pub const SWEEP_LOCK_NAME: &str = ".sweep.lock";
pub const ACTIVE_LOCK_NAME: &str = ".active.lock";
const MAINTENANCE_LOCK_NAME: &str = ".maintenance.lock";
const LAST_USED_NAME: &str = ".last-used";

const OFF_VALUES: [&str; 5] = ["0", "false", "no", "off", "disabled"];
const ON_VALUES: [&str; 6] = ["1", "true", "yes", "on", "enabled", "force"];

type CacheTagKey = (PathBuf, u64, u64, u64, i128);
static CACHE_TAG_MEMO: OnceLock<Mutex<HashMap<CacheTagKey, String>>> = OnceLock::new();

#[derive(Debug)]
pub struct BytecodeActivation {
    pub selected: bool,
    pub managed: bool,
    pub reason: String,
    pub mode: String,
    pub source_filesystem: String,
    pub cache_filesystem: String,
    pub namespace: String,
    pub pycache_prefix: String,
    pub cache_root: String,
    pub lock_fd: Option<FlockLease>,
}

impl BytecodeActivation {
    pub fn as_status(&self) -> Object {
        let mut map = Object::new();
        map.insert("selected".into(), json!(self.selected));
        map.insert("managed".into(), json!(self.managed));
        map.insert("reason".into(), json!(self.reason));
        map.insert("mode".into(), json!(self.mode));
        map.insert("sourceFilesystem".into(), json!(self.source_filesystem));
        map.insert("cacheFilesystem".into(), json!(self.cache_filesystem));
        map.insert("namespace".into(), json!(self.namespace));
        map.insert("cacheRoot".into(), json!(self.cache_root));
        map
    }
}

fn disabled(
    reason: &str,
    mode: &str,
    source: &Volume,
    cache: &Volume,
    selected: bool,
) -> BytecodeActivation {
    BytecodeActivation {
        selected,
        managed: false,
        reason: reason.to_owned(),
        mode: mode.to_owned(),
        source_filesystem: source.filesystem_type.clone(),
        cache_filesystem: cache.filesystem_type.clone(),
        namespace: String::new(),
        pycache_prefix: String::new(),
        cache_root: String::new(),
        lock_fd: None,
    }
}

fn cache_mode(environment: &Env) -> &'static str {
    let value = environment
        .get("TOFU_SERVER_PYTHON_CACHE")
        .map(|v| v.trim().to_ascii_lowercase())
        .unwrap_or_else(|| "auto".to_owned());
    if OFF_VALUES.contains(&value.as_str()) {
        return "off";
    }
    if ON_VALUES.contains(&value.as_str()) {
        return "on";
    }
    "auto"
}

fn is_lower_hex(text: &str) -> bool {
    text.bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// `^ns-[0-9a-f]{16}-[0-9a-f]{16}$`
pub fn is_server_namespace(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("ns-") else {
        return false;
    };
    let Some((a, b)) = rest.split_once('-') else {
        return false;
    };
    a.len() == 16 && b.len() == 16 && is_lower_hex(a) && is_lower_hex(b)
}

/// `^ns-[0-9a-f]{12}-[0-9a-f]{16}-[0-9a-f]{16}$`
pub fn is_run_namespace(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("ns-") else {
        return false;
    };
    let parts: Vec<&str> = rest.split('-').collect();
    parts.len() == 3
        && parts[0].len() == 12
        && parts[1].len() == 16
        && parts[2].len() == 16
        && parts.iter().all(|p| is_lower_hex(p))
}

fn is_remote_source_class(storage_class: &str) -> bool {
    matches!(storage_class, "network-filesystem" | "userspace-filesystem")
}

fn is_local_cache_class(storage_class: &str) -> bool {
    matches!(
        storage_class,
        "local-block" | "container-overlay" | "memory-filesystem"
    )
}

fn resolve_cache_root(project_path: &Path, environment: &Env) -> Option<PathBuf> {
    let configured = environment
        .get("TOFU_SERVER_PYTHON_CACHE_DIR")
        .map(|v| v.trim())
        .unwrap_or("");
    let candidate = if !configured.is_empty() {
        PathBuf::from(configured)
    } else {
        gettempdir().join(format!("tofu-server-pycache-{}", user_id()))
    };
    if !candidate.is_absolute() {
        return None;
    }
    if fs::symlink_metadata(&candidate).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return None;
    }
    let resolved = realpath_non_strict(&candidate);
    resolved.parent()?;
    let mut broad_roots = vec![
        PathBuf::from("/"),
        realpath_non_strict(&gettempdir()),
        realpath_non_strict(project_path),
    ];
    if let Some(home) = process_home() {
        broad_roots.push(realpath_non_strict(&home));
    }
    if broad_roots.contains(&resolved) {
        return None;
    }
    Some(resolved)
}

fn ensure_private_directory(path: &Path) -> Result<(), String> {
    let existed = fs::symlink_metadata(path).is_ok();
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .map_err(|e| e.to_string())?;
    let meta = fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    if !meta.file_type().is_dir()
        || meta.file_type().is_symlink()
        || meta.uid() != user_id()
        || (existed && (meta.mode() & 0o077) != 0)
    {
        return Err("server bytecode cache directory is not privately owned".into());
    }
    if !existed {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())?;
    }
    Ok(())
}

pub fn is_private_directory(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    meta.file_type().is_dir()
        && !meta.file_type().is_symlink()
        && meta.uid() == user_id()
        && (meta.mode() & 0o077) == 0
}

fn open_lock(path: &Path, exclusive: bool) -> Option<FlockLease> {
    let raw = CString::new(path.as_os_str().as_bytes()).ok()?;
    let flags = libc::O_RDWR | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: valid NUL-terminated path; owned below when >= 0.
    let fd = unsafe { libc::open(raw.as_ptr(), flags, 0o600 as libc::c_uint) };
    if fd < 0 {
        return None;
    }
    // SAFETY: fd was opened here and is uniquely owned.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    // SAFETY: zeroed stat is a valid out-parameter.
    let mut info: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: fd is open; info is valid.
    if unsafe { libc::fstat(fd, &mut info) } != 0
        || (info.st_mode & libc::S_IFMT) != libc::S_IFREG
        || info.st_uid != user_id()
        || (info.st_mode & 0o077) != 0
    {
        return None;
    }
    let op = if exclusive {
        libc::LOCK_EX
    } else {
        libc::LOCK_SH
    };
    // SAFETY: fd is open.
    if unsafe { libc::flock(fd, op | libc::LOCK_NB) } != 0 {
        return None;
    }
    Some(FlockLease::from_owned(owned))
}

fn touch_private_marker(path: &Path) -> Result<(), String> {
    let raw = CString::new(path.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
    let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: valid NUL-terminated path; wrapped immediately in OwnedFd.
    let fd = unsafe { libc::open(raw.as_ptr(), flags, 0o600 as libc::c_uint) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    // SAFETY: fd was opened here.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    // SAFETY: zeroed stat is a valid out-parameter.
    let mut info: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: fd is open.
    if unsafe { libc::fstat(owned.as_raw_fd(), &mut info) } != 0
        || (info.st_mode & libc::S_IFMT) != libc::S_IFREG
        || info.st_uid != user_id()
        || (info.st_mode & 0o077) != 0
    {
        return Err("unsafe bytecode cache marker".into());
    }
    // SAFETY: futimens with NULL sets atime/mtime to current time.
    if unsafe { libc::futimens(owned.as_raw_fd(), std::ptr::null()) } != 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    Ok(())
}

fn write_private_json(path: &Path, value: &Value) -> Result<(), String> {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let temporary = path.with_file_name(format!(".{name}.{}.tmp", std::process::id()));
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&temporary)
        .map_err(|e| e.to_string())?;
    let encoded = python_compact_sorted(value);
    file.write_all(encoded.as_bytes())
        .map_err(|e| e.to_string())?;
    drop(file);
    fs::rename(&temporary, path).map_err(|e| e.to_string())
}

fn short_hash(value: &[u8]) -> String {
    let digest = Sha256::digest(value);
    digest.iter().take(8).map(|b| format!("{b:02x}")).collect()
}

fn mtime_ns(meta: &fs::Metadata) -> i128 {
    (meta.mtime() as i128) * 1_000_000_000 + (meta.mtime_nsec() as i128)
}

/// Record a known `sys.implementation.cache_tag` for `python` so bytecode cache
/// setup avoids spawning a separate query when `describe_environment` ran first.
pub fn remember_cache_tag(python: &str, cache_tag: &str) {
    let real = realpath_non_strict(Path::new(python));
    let Ok(meta) = fs::metadata(&real) else {
        return;
    };
    let key = (real, meta.dev(), meta.ino(), meta.size(), mtime_ns(&meta));
    let memo = CACHE_TAG_MEMO.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = memo.lock().unwrap_or_else(|p| p.into_inner());
    guard.insert(key, cache_tag.to_owned());
}

fn interpreter_cache_tag(python: &str, real_interpreter: &Path, meta: &fs::Metadata) -> String {
    let key = (
        real_interpreter.to_path_buf(),
        meta.dev(),
        meta.ino(),
        meta.size(),
        mtime_ns(meta),
    );
    let memo = CACHE_TAG_MEMO.get_or_init(|| Mutex::new(HashMap::new()));
    {
        let guard = memo.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(tag) = guard.get(&key) {
            return tag.clone();
        }
    }
    let mut env = Env::new();
    for (k, v) in process_environment() {
        if !k.starts_with("PYTHON")
            && !k.starts_with("VIRTUAL_ENV")
            && !k.starts_with("CONDA")
            && k != "LD_PRELOAD"
            && k != "LD_LIBRARY_PATH"
            && k != "__PYVENV_LAUNCHER__"
        {
            env.insert(k, v);
        }
    }
    env.insert("PYTHONDONTWRITEBYTECODE".into(), "1".into());
    let tag = child::run(Spec {
        argv: vec![
            python.to_owned(),
            "-I".into(),
            "-S".into(),
            "-c".into(),
            "import sys; print(getattr(sys.implementation, 'cache_tag', '') or '')".into(),
        ],
        cwd: Path::new("/"),
        environment: &env,
        timeout: 15.0,
        progress: None,
        termination_grace: 2.0,
        failure_subject: "Python cache tag probe",
        stdin: None,
    })
    .map(|out| out.stdout.trim().to_owned())
    .unwrap_or_default();
    let mut guard = memo.lock().unwrap_or_else(|p| p.into_inner());
    guard.insert(key, tag.clone());
    tag
}

/// `python_bytecode_cache._namespace_name`.
pub fn namespace_name(
    project_path: &Path,
    python_executable: &str,
    cache_tag_override: Option<&str>,
) -> Option<String> {
    let project = fs::canonicalize(project_path).ok()?;
    let interpreter = fs::canonicalize(python_executable).ok()?;
    let project_stat = fs::metadata(&project).ok()?;
    let interpreter_stat = fs::metadata(&interpreter).ok()?;

    let project_key = short_hash(
        format!(
            "{}\0{}\0{}",
            project.to_string_lossy(),
            project_stat.dev(),
            project_stat.ino()
        )
        .as_bytes(),
    );
    let cache_tag = match cache_tag_override {
        Some(tag) => tag.to_owned(),
        None => interpreter_cache_tag(python_executable, &interpreter, &interpreter_stat),
    };
    let interpreter_key = short_hash(
        format!(
            "{}\0{}\0{}\0{}\0{}\0{}",
            interpreter.to_string_lossy(),
            interpreter_stat.dev(),
            interpreter_stat.ino(),
            interpreter_stat.size(),
            mtime_ns(&interpreter_stat),
            cache_tag,
        )
        .as_bytes(),
    );
    Some(format!("ns-{project_key}-{interpreter_key}"))
}

fn parent_visible(path: &Path) -> bool {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("/"));
    fs::read_dir(parent)
        .map(|mut entries| entries.next().is_some())
        .unwrap_or(false)
}

fn source_state(path: &Path, directory: bool) -> &'static str {
    match fs::metadata(path) {
        Ok(meta) => {
            if directory && !meta.is_dir() {
                "removed"
            } else {
                "present"
            }
        }
        Err(err)
            if err.kind() == std::io::ErrorKind::NotFound
                || err.raw_os_error() == Some(libc::ENOTDIR) =>
        {
            if parent_visible(path) {
                "removed"
            } else {
                "unknown"
            }
        }
        Err(_) => "unknown",
    }
}

fn identity_removed(namespace: &Path) -> bool {
    let Ok(text) = fs::read_to_string(namespace.join(IDENTITY_NAME)) else {
        return false;
    };
    let Ok(Value::Object(record)) = serde_json::from_str::<Value>(&text) else {
        return false;
    };
    let Some(Value::Array(paths)) = record.get("paths") else {
        return false;
    };
    paths.iter().any(|item| {
        item.as_str()
            .filter(|s| Path::new(s).is_absolute())
            .is_some_and(|s| source_state(Path::new(s), false) == "removed")
    })
}

fn last_used_mtime(namespace: &Path) -> f64 {
    for candidate in [namespace.join(LAST_USED_NAME), namespace.to_path_buf()] {
        if let Ok(meta) = fs::symlink_metadata(&candidate) {
            return (meta.mtime() as f64) + (meta.mtime_nsec() as f64) / 1e9;
        }
    }
    0.0
}

fn safe_remove_namespace(root: &Path, namespace: &Path) -> bool {
    if namespace.parent() != Some(root) {
        return false;
    }
    let Some(name) = namespace.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if !is_server_namespace(name) {
        return false;
    }
    let Ok(meta) = fs::symlink_metadata(namespace) else {
        return false;
    };
    if !meta.file_type().is_dir() || meta.file_type().is_symlink() {
        return false;
    }
    let Some(_lock) = open_lock(&namespace.join(ACTIVE_LOCK_NAME), true) else {
        return false;
    };
    fs::remove_dir_all(namespace).is_ok()
}

fn reclaim_namespaces(root: &Path, keep: &str, current: f64) -> usize {
    let Ok(entries) = fs::read_dir(root) else {
        return 0;
    };
    let mut candidates = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == keep || !is_server_namespace(&name) {
            continue;
        }
        if entry.file_type().is_ok_and(|ft| ft.is_dir()) {
            candidates.push(entry.path());
        }
    }
    let mut removed = 0usize;
    let mut remaining: Vec<(f64, String, PathBuf)> = Vec::new();
    for namespace in candidates {
        let used = last_used_mtime(&namespace);
        if (current - used > TTL_SECONDS || identity_removed(&namespace))
            && safe_remove_namespace(root, &namespace)
        {
            removed += 1;
        } else {
            let name = namespace
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            remaining.push((used, name, namespace));
        }
    }
    remaining.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    for (_, _, namespace) in remaining {
        if has_free_space(root, 0, 0) {
            break;
        }
        if safe_remove_namespace(root, &namespace) {
            removed += 1;
        }
    }
    removed
}

/// Exact port of `python_bytecode_cache.prepare_server_python_cache`, retaining
/// the shared namespace lease `OwnedFd` directly for the worker's lifetime.
pub fn prepare_server_python_cache(
    project_path: &Path,
    python_executable: &str,
    environment: &Env,
    mountinfo_text: Option<&str>,
    cache_tag_override: Option<&str>,
) -> BytecodeActivation {
    let empty_vol = Volume::default();
    let mode = cache_mode(environment);
    if !environment
        .get("PYTHONDONTWRITEBYTECODE")
        .map(|v| v.trim())
        .unwrap_or("")
        .is_empty()
    {
        return disabled(
            "python-bytecode-writes-disabled",
            mode,
            &empty_vol,
            &empty_vol,
            false,
        );
    }
    if !environment
        .get("PYTHONPYCACHEPREFIX")
        .map(|v| v.trim())
        .unwrap_or("")
        .is_empty()
    {
        return disabled("operator-python-prefix", mode, &empty_vol, &empty_vol, true);
    }
    if mode == "off" {
        return disabled("disabled", mode, &empty_vol, &empty_vol, false);
    }

    let Some(cache_root) = resolve_cache_root(project_path, environment) else {
        return disabled("unsafe-cache-root", mode, &empty_vol, &empty_vol, false);
    };
    let source_mount = describe_volume(project_path, mountinfo_text, environment);
    let cache_mount = describe_volume(&nearest_existing(&cache_root), mountinfo_text, environment);
    if !is_local_cache_class(&cache_mount.storage_class) {
        return disabled("cache-not-local", mode, &source_mount, &cache_mount, false);
    }
    if mode == "auto" && !is_remote_source_class(&source_mount.storage_class) {
        return disabled(
            "source-not-remote",
            mode,
            &source_mount,
            &cache_mount,
            false,
        );
    }

    let Some(ns_name) = namespace_name(project_path, python_executable, cache_tag_override) else {
        return disabled(
            "identity-unavailable",
            mode,
            &source_mount,
            &cache_mount,
            false,
        );
    };
    let namespace = cache_root.join(&ns_name);
    let prefix = namespace.join("pycache");

    if ensure_private_directory(&cache_root).is_err() {
        return disabled(
            "cache-setup-failed",
            mode,
            &source_mount,
            &cache_mount,
            false,
        );
    }
    let Some(_maintenance_lock) = open_lock(&cache_root.join(MAINTENANCE_LOCK_NAME), true) else {
        return disabled("maintenance-busy", mode, &source_mount, &cache_mount, false);
    };
    reclaim_namespaces(&cache_root, &ns_name, now());
    if !has_free_space(&cache_root, 0, 0) {
        return disabled(
            "insufficient-cache-space",
            mode,
            &source_mount,
            &cache_mount,
            false,
        );
    }
    if ensure_private_directory(&namespace).is_err() {
        return disabled(
            "cache-setup-failed",
            mode,
            &source_mount,
            &cache_mount,
            false,
        );
    }
    let Some(namespace_lock) = open_lock(&namespace.join(ACTIVE_LOCK_NAME), false) else {
        return disabled("namespace-busy", mode, &source_mount, &cache_mount, false);
    };
    if ensure_private_directory(&prefix).is_err()
        || touch_private_marker(&namespace.join(LAST_USED_NAME)).is_err()
        || write_private_json(
            &namespace.join(IDENTITY_NAME),
            &json!({
                "paths": [
                    realpath_non_strict(project_path).to_string_lossy(),
                    realpath_non_strict(Path::new(python_executable)).to_string_lossy(),
                ]
            }),
        )
        .is_err()
    {
        return disabled(
            "cache-setup-failed",
            mode,
            &source_mount,
            &cache_mount,
            false,
        );
    }

    BytecodeActivation {
        selected: true,
        managed: true,
        reason: if mode == "auto" {
            "remote-source-local-cache".into()
        } else {
            "forced".into()
        },
        mode: mode.to_owned(),
        source_filesystem: source_mount.filesystem_type,
        cache_filesystem: cache_mount.filesystem_type,
        namespace: ns_name,
        pycache_prefix: prefix.to_string_lossy().into_owned(),
        cache_root: cache_root.to_string_lossy().into_owned(),
        lock_fd: Some(namespace_lock),
    }
}

/// Exact port of `python_bytecode_cache.reacquire_server_python_cache_lease`.
pub fn reacquire_server_python_cache_lease(
    project_path: &Path,
    python_executable: &str,
    cache_root: &str,
    namespace: &str,
    mountinfo_text: Option<&str>,
) -> Option<FlockLease> {
    let expected = namespace_name(project_path, python_executable, None)?;
    if namespace != expected {
        return None;
    }
    let root_input = Path::new(cache_root);
    if !root_input.is_absolute()
        || fs::symlink_metadata(root_input).is_ok_and(|m| m.file_type().is_symlink())
    {
        return None;
    }
    let root = fs::canonicalize(root_input).ok()?;
    root.parent()?;
    let candidate = root.join(namespace);
    let env = process_environment();
    if !is_private_directory(&root)
        || !is_private_directory(&candidate)
        || !is_local_cache_class(&describe_volume(&root, mountinfo_text, &env).storage_class)
    {
        return None;
    }
    open_lock(&candidate.join(ACTIVE_LOCK_NAME), false)
}

fn sweepable(cache_root: &Path, namespace: &str) -> bool {
    (is_server_namespace(namespace) || is_run_namespace(namespace))
        && is_private_directory(cache_root)
        && is_private_directory(&cache_root.join(namespace))
}

/// Exact port of `python_bytecode_cache.request_bytecode_sweep`.
pub fn request_bytecode_sweep(
    cache_root: &str,
    namespace: &str,
    interval_seconds: f64,
    python: &str,
    source_root: &Path,
) -> bool {
    let root = Path::new(cache_root);
    if !sweepable(root, namespace) {
        return false;
    }
    let directory = root.join(namespace);
    let marker = directory.join(SWEEP_MARKER_NAME);
    match fs::symlink_metadata(&marker) {
        Ok(meta) => {
            let mtime = (meta.mtime() as f64) + (meta.mtime_nsec() as f64) / 1e9;
            if now() - mtime < interval_seconds {
                return false;
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return false,
    }
    let Some(probe) = open_lock(&directory.join(SWEEP_LOCK_NAME), true) else {
        return false;
    };
    drop(probe);
    if touch_private_marker(&marker).is_err() {
        return false;
    }
    let mut environment: Env = process_environment()
        .into_iter()
        .filter(|(key, _)| !key.starts_with("PYTHON"))
        .collect();
    environment.insert("PYTHONDONTWRITEBYTECODE".into(), "1".into());
    let mut command = Command::new(python);
    command
        .args([
            "-s",
            "-m",
            "serverctl_pkg.python_bytecode_cache",
            "sweep",
            "--root",
            cache_root,
            "--namespace",
            namespace,
        ])
        .current_dir(source_root)
        .env_clear()
        .envs(&environment)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: setsid is async-signal-safe in pre_exec.
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    command.spawn().is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tofu-bcc-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn namespace_patterns_match_server_and_run_formats() {
        assert!(is_server_namespace("ns-0123456789abcdef-fedcba9876543210"));
        assert!(!is_server_namespace("ns-0123456789abcdef-short"));
        assert!(!is_server_namespace("../escape"));
        assert!(is_run_namespace(
            "ns-0123456789ab-0123456789abcdef-fedcba9876543210"
        ));
    }

    #[test]
    fn prepare_and_reacquire_hold_private_namespace_lease() {
        let root = temp("prepare");
        let project = root.join("proj");
        let cache = root.join("cache");
        fs::create_dir_all(&project).unwrap();
        let fake_py = root.join("python");
        fs::write(&fake_py, "#!/bin/sh\necho cpython-312\n").unwrap();
        fs::set_permissions(&fake_py, fs::Permissions::from_mode(0o755)).unwrap();

        let mountinfo = format!(
            "10 1 8:1 / {} rw - ext4 /dev/sda1 rw\n20 1 0:40 / {} rw - fuse.bgfuse bgfuse rw\n",
            realpath_non_strict(&root).display(),
            realpath_non_strict(&project).display()
        );
        let mut env = Env::new();
        env.insert(
            "TOFU_SERVER_PYTHON_CACHE_DIR".into(),
            cache.to_string_lossy().into_owned(),
        );
        let act = prepare_server_python_cache(
            &project,
            &fake_py.to_string_lossy(),
            &env,
            Some(&mountinfo),
            Some("cpython-312"),
        );
        assert!(act.managed, "{act:?}");
        assert_eq!(act.reason, "remote-source-local-cache");
        assert!(act.lock_fd.is_some());
        assert!(Path::new(&act.pycache_prefix).is_dir());

        // Exclusive lock is blocked while the activation holds the shared lease.
        let ns_dir = Path::new(&act.cache_root).join(&act.namespace);
        assert!(open_lock(&ns_dir.join(ACTIVE_LOCK_NAME), true).is_none());

        // Reacquire validates namespace and takes another shared lease.
        remember_cache_tag(&fake_py.to_string_lossy(), "cpython-312");
        let reacquired = reacquire_server_python_cache_lease(
            &project,
            &fake_py.to_string_lossy(),
            &act.cache_root,
            &act.namespace,
            Some(&mountinfo),
        );
        assert!(reacquired.is_some());
        assert!(reacquire_server_python_cache_lease(
            &project,
            &fake_py.to_string_lossy(),
            &act.cache_root,
            "ns-0000000000000000-0000000000000000",
            Some(&mountinfo),
        )
        .is_none());

        drop(act);
        drop(reacquired);
        assert!(open_lock(&ns_dir.join(ACTIVE_LOCK_NAME), true).is_some());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn request_sweep_respects_marker_interval_and_active_lock() {
        let root = temp("sweep");
        let cache = root.join("cache");
        let ns = "ns-0123456789abcdef-fedcba9876543210";
        let ns_dir = cache.join(ns);
        ensure_private_directory(&cache).unwrap();
        ensure_private_directory(&ns_dir).unwrap();
        let lock = open_lock(&ns_dir.join(SWEEP_LOCK_NAME), true).unwrap();
        assert!(!request_bytecode_sweep(
            &cache.to_string_lossy(),
            ns,
            SWEEP_INTERVAL_SECONDS,
            "/bin/true",
            &root,
        ));
        drop(lock);
        assert!(request_bytecode_sweep(
            &cache.to_string_lossy(),
            ns,
            SWEEP_INTERVAL_SECONDS,
            "/bin/true",
            &root,
        ));
        // Second immediate call is suppressed by the freshly touched marker.
        assert!(!request_bytecode_sweep(
            &cache.to_string_lossy(),
            ns,
            SWEEP_INTERVAL_SECONDS,
            "/bin/true",
            &root,
        ));
        let _ = fs::remove_dir_all(&root);
    }
}
