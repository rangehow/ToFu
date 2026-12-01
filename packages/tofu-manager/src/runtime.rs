//! Worker runtime replica selection, leasing, rejection, and build launching
//! (`serverctl_pkg/runtime_replica.py`).
//!
//! Selection, fingerprinting, lease acquisition, rejection markers, and
//! detached background build requests all run natively here. Shared `flock`
//! leases on `.tofu-replica.lease` are acquired once during selection and held
//! directly in the manager for the worker's lifetime.

use crate::bytecode_cache;
use crate::child::{self, Spec};
use crate::envpolicy::{process_environment, Env};
use crate::json::{python_compact_sorted, Object, ObjectExt};
use crate::local_placement::{
    choose_local_root, ensure_private_directory, has_free_space, is_within, realpath_non_strict,
    PURPOSE_RUNTIME,
};
use crate::timing::now;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::ffi::CString;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

const REPLICA_SCHEMA: i64 = 1;
const MANIFEST_NAME: &str = ".tofu-replica.json";
const LEASE_NAME: &str = ".tofu-replica.lease";
const REJECTED_NAME: &str = ".tofu-replica.rejected";
const LIVE_NAME: &str = "live";
const STATUS_NAME: &str = "build-status.json";
const LOCK_NAME: &str = "build.lock";
const LOG_NAME: &str = "build.log";
const ACTIVE_LOCK_NAME: &str = ".active.lock";

const BUILDING_STATE: &str = "building";
const UNSUPPORTED_STATE: &str = "unsupported";
const REJECTIONS_BEFORE_UNSUPPORTED: i64 = 3;
const FAILURE_BACKOFF_SECONDS: f64 = 1800.0;
const MAX_FAILURE_BACKOFF_SECONDS: f64 = 24.0 * 3600.0;
const LOG_ROTATE_BYTES: u64 = 1024 * 1024;
const PROBE_TIMEOUT_SECONDS: f64 = 120.0;

const SYSTEM_PREFIXES: [&str; 6] = ["/", "/usr", "/usr/local", "/opt", "/bin", "/sbin"];

const DESCRIBE_SOURCE: &str = concat!(
    "import json, sys, sysconfig\n",
    "paths = sysconfig.get_paths()\n",
    "print(json.dumps({\"prefix\": sys.prefix, \"base_prefix\": sys.base_prefix,",
    " \"executable\": sys.executable,",
    " \"base_executable\": getattr(sys, \"_base_executable\", \"\") or \"\",",
    " \"purelib\": paths[\"purelib\"], \"platlib\": paths[\"platlib\"],",
    " \"stdlib\": paths[\"stdlib\"], \"cache_tag\": sys.implementation.cache_tag}))\n",
);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Environment {
    pub prefix: String,
    pub base_prefix: String,
    pub python: String,
    pub purelib: String,
    pub platlib: String,
    pub stdlib: String,
    pub cache_tag: String,
    pub base_python: String,
}

impl Environment {
    pub fn kind(&self) -> &'static str {
        if self.prefix != self.base_prefix {
            "venv"
        } else {
            "prefix"
        }
    }
}

/// An owned `O_CLOEXEC` file descriptor holding an `flock` lease.
///
/// Explicitly calls `flock(LOCK_UN)` before closing so releasing a lease never
/// lingers through a concurrent thread's brief `fork()`-before-`exec()` window.
#[derive(Debug)]
pub struct FlockLease(OwnedFd);

impl FlockLease {
    pub fn from_owned(fd: OwnedFd) -> Self {
        FlockLease(fd)
    }
}

impl AsRawFd for FlockLease {
    fn as_raw_fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }
}

impl Drop for FlockLease {
    fn drop(&mut self) {
        // SAFETY: `self.0` is a valid open descriptor owned by this lease.
        unsafe {
            libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

#[derive(Debug)]
pub struct WorkerRuntime {
    pub python: String,
    pub replica: bool,
    pub reason: String,
    pub generations: Vec<String>,
    pub lease_fds: Vec<FlockLease>,
    pub build_root: String,
    pub build_pythons: Vec<String>,
    pub status: Object,
}

impl WorkerRuntime {
    pub fn status_object(&self) -> Object {
        let mut map = self.status.clone();
        map.insert("replica".into(), json!(self.replica));
        map.insert("reason".into(), json!(self.reason));
        map.insert("python".into(), json!(self.python));
        map.insert("generationPaths".into(), json!(self.generations));
        map
    }
}

fn read_json_object(path: &Path) -> Option<Object> {
    let text = fs::read_to_string(path).ok()?;
    match serde_json::from_str::<Value>(&text).ok()? {
        Value::Object(map) => Some(map),
        _ => None,
    }
}

fn manifest(generation: &Path) -> Option<Object> {
    let map = read_json_object(&generation.join(MANIFEST_NAME))?;
    (map.get("schema").and_then(Value::as_i64) == Some(REPLICA_SCHEMA)).then_some(map)
}

fn write_json_atomic(path: &Path, value: &Value) -> std::io::Result<()> {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let temporary = path.with_file_name(format!(".{name}.{}.tmp", std::process::id()));
    let mut file = fs::File::create(&temporary)?;
    let encoded = python_compact_sorted(value);
    file.write_all(encoded.as_bytes())?;
    file.flush()?;
    file.sync_all()?;
    drop(file);
    fs::rename(&temporary, path)
}

fn open_lock(path: &Path, exclusive: bool, create: bool, private_file: bool) -> Option<FlockLease> {
    let raw = CString::new(path.as_os_str().as_bytes()).ok()?;
    let flags =
        libc::O_RDWR | libc::O_NOFOLLOW | libc::O_CLOEXEC | if create { libc::O_CREAT } else { 0 };
    // SAFETY: a valid NUL-terminated path; the descriptor is owned below.
    let fd = unsafe { libc::open(raw.as_ptr(), flags, 0o600 as libc::c_uint) };
    if fd < 0 {
        return None;
    }
    // SAFETY: `fd` was just opened by this process and is owned once.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    if private_file {
        // SAFETY: zeroed stat is a valid out-parameter for fstat.
        let mut info: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `fd` is open; `info` is a valid pointer.
        if unsafe { libc::fstat(fd, &mut info) } != 0
            || info.st_mode & libc::S_IFMT != libc::S_IFREG
            // SAFETY: getuid has no preconditions.
            || info.st_uid != unsafe { libc::getuid() }
            || info.st_mode & 0o077 != 0
        {
            return None;
        }
    }
    let op = if exclusive {
        libc::LOCK_EX
    } else {
        libc::LOCK_SH
    };
    // SAFETY: `fd` is open.
    if unsafe { libc::flock(fd, op | libc::LOCK_NB) } != 0 {
        return None;
    }
    Some(FlockLease::from_owned(owned))
}

fn mark_used(generation: &Path) {
    let lease_path = generation.join(LEASE_NAME);
    if let Ok(file) = fs::File::options().write(true).open(&lease_path) {
        let _ = file.set_modified(std::time::SystemTime::now());
    }
}

/// `runtime_replica.lease_generation`.
pub fn lease_generation(generation: &Path) -> Option<FlockLease> {
    let lease_path = generation.join(LEASE_NAME);
    let descriptor = open_lock(&lease_path, false, false, false)?;
    manifest(generation)?;
    mark_used(generation);
    Some(descriptor)
}

/// The namespace lease `prepare_server_python_cache` holds for the worker.
pub fn lease_bytecode_namespace(cache_root: &str, namespace: &str) -> Option<FlockLease> {
    if cache_root.is_empty() || namespace.is_empty() || namespace.contains('/') {
        return None;
    }
    open_lock(
        &Path::new(cache_root).join(namespace).join(ACTIVE_LOCK_NAME),
        false,
        false,
        true,
    )
}

fn access_executable(path: &Path) -> bool {
    let Ok(raw) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: valid NUL-terminated path.
    unsafe { libc::access(raw.as_ptr(), libc::X_OK) == 0 }
}

/// `runtime_replica.authoritative_interpreter`: a replica interpreter maps to
/// its source interpreter; every other interpreter maps to itself.
pub fn authoritative_interpreter(python: &str) -> String {
    if python.is_empty() {
        return python.to_owned();
    }
    let path = Path::new(python);
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        match std::env::current_dir() {
            Ok(cwd) => cwd.join(path),
            Err(_) => return python.to_owned(),
        }
    };
    let Some(directory) = absolute
        .parent()
        .and_then(|parent| fs::canonicalize(parent).ok())
    else {
        return python.to_owned();
    };
    let candidates: Vec<PathBuf> = [
        Some(directory.clone()),
        directory.parent().map(Path::to_path_buf),
    ]
    .into_iter()
    .flatten()
    .collect();
    for generation in candidates {
        let Some(manifest) = manifest(&generation) else {
            continue;
        };
        if let Some(source) = manifest.get("sourcePython").and_then(Value::as_str) {
            let source_path = Path::new(source);
            if source_path.is_absolute() && access_executable(source_path) {
                return source.to_owned();
            }
        }
        break;
    }
    python.to_owned()
}

fn clean_environment() -> Env {
    let mut env: Env = process_environment()
        .into_iter()
        .filter(|(key, _)| {
            !key.starts_with("PYTHON")
                && !key.starts_with("VIRTUAL_ENV")
                && !key.starts_with("CONDA")
                && !matches!(
                    key.as_str(),
                    "LD_PRELOAD" | "LD_LIBRARY_PATH" | "__PYVENV_LAUNCHER__"
                )
        })
        .collect();
    env.insert("PYTHONDONTWRITEBYTECODE".into(), "1".into());
    env
}

fn lexical_abspath(path: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(path)
    };
    let mut out = PathBuf::new();
    for comp in joined.components() {
        match comp {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// Exact match for Python `os.path.relpath(path, start)` for normalized absolute POSIX paths.
fn relpath_posix(path: &str, start: &str) -> String {
    let p_parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let s_parts: Vec<&str> = start.split('/').filter(|s| !s.is_empty()).collect();
    let mut common = 0;
    while common < p_parts.len() && common < s_parts.len() && p_parts[common] == s_parts[common] {
        common += 1;
    }
    let mut rel: Vec<&str> = vec![".."; s_parts.len() - common];
    rel.extend_from_slice(&p_parts[common..]);
    if rel.is_empty() {
        ".".to_owned()
    } else {
        rel.join("/")
    }
}

fn join_posix(base: &str, child: &str) -> String {
    if child.starts_with('/') {
        return child.to_owned();
    }
    if base.is_empty() {
        return child.to_owned();
    }
    if base.ends_with('/') {
        format!("{base}{child}")
    } else {
        format!("{base}/{child}")
    }
}

/// `runtime_replica.describe_environment`.
pub fn describe_environment(python: &str) -> Option<Environment> {
    let py_path = Path::new(python);
    if python.is_empty() || !py_path.is_absolute() || !access_executable(py_path) {
        return None;
    }
    let env = clean_environment();
    let output = child::run(Spec {
        argv: vec![
            python.to_owned(),
            "-I".into(),
            "-c".into(),
            DESCRIBE_SOURCE.into(),
        ],
        cwd: Path::new("/"),
        environment: &env,
        timeout: PROBE_TIMEOUT_SECONDS,
        progress: None,
        termination_grace: 5.0,
        failure_subject: "Python runtime probe",
        stdin: None,
    })
    .ok()?;
    let last_line = output.stdout.trim().lines().last()?;
    let Value::Object(report) = serde_json::from_str::<Value>(last_line).ok()? else {
        return None;
    };
    let req_str = |key: &str| report.get(key).and_then(Value::as_str);
    let prefix = realpath_non_strict(Path::new(req_str("prefix")?))
        .to_string_lossy()
        .into_owned();
    let base_prefix = realpath_non_strict(Path::new(req_str("base_prefix")?))
        .to_string_lossy()
        .into_owned();
    let exec_raw = req_str("executable")
        .filter(|s| !s.is_empty())
        .unwrap_or(python);
    let executable = lexical_abspath(Path::new(exec_raw));
    let base_executable = report
        .get("base_executable")
        .and_then(Value::as_str)
        .unwrap_or("");
    let purelib = realpath_non_strict(Path::new(req_str("purelib")?))
        .to_string_lossy()
        .into_owned();
    let platlib = realpath_non_strict(Path::new(req_str("platlib")?))
        .to_string_lossy()
        .into_owned();
    let stdlib = realpath_non_strict(Path::new(req_str("stdlib")?))
        .to_string_lossy()
        .into_owned();
    let cache_tag = report
        .get("cache_tag")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let invoked_parent = realpath_non_strict(executable.parent().unwrap_or(Path::new("/")))
        .to_string_lossy()
        .into_owned();

    if SYSTEM_PREFIXES.contains(&prefix.as_str())
        || !is_within(&invoked_parent, &prefix)
        || !is_within(&purelib, &prefix)
        || !is_within(&platlib, &prefix)
        || !is_within(&stdlib, &base_prefix)
    {
        return None;
    }

    bytecode_cache::remember_cache_tag(python, &cache_tag);

    let exe_name = executable
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let rel_python = join_posix(&relpath_posix(&invoked_parent, &prefix), &exe_name);
    let base_python = if prefix != base_prefix && !base_executable.is_empty() {
        lexical_abspath(Path::new(base_executable))
            .to_string_lossy()
            .into_owned()
    } else {
        String::new()
    };

    Some(Environment {
        purelib: relpath_posix(&purelib, &prefix),
        platlib: relpath_posix(&platlib, &prefix),
        stdlib: relpath_posix(&stdlib, &base_prefix),
        prefix,
        base_prefix,
        python: rel_python,
        cache_tag,
        base_python,
    })
}

fn excluded_top_level(prefix: &Path) -> &'static [&'static str] {
    if prefix.join("condabin").is_dir() {
        &["envs", "pkgs"]
    } else {
        &[]
    }
}

fn fingerprint_directories(environment: &Environment) -> Vec<PathBuf> {
    let prefix = Path::new(&environment.prefix);
    let mut dirs = vec![
        prefix.to_path_buf(),
        prefix.join("bin"),
        prefix.join("lib"),
        prefix.join(&environment.purelib),
        prefix.join(&environment.platlib),
    ];
    if environment.kind() == "prefix" {
        let stdlib = prefix.join(&environment.stdlib);
        dirs.push(stdlib.clone());
        dirs.push(stdlib.join("lib-dynload"));
        dirs.push(prefix.join("conda-meta"));
    }
    let unique: BTreeSet<String> = dirs
        .into_iter()
        .filter(|path| path.is_dir())
        .map(|path| path.to_string_lossy().into_owned())
        .collect();
    unique.into_iter().map(PathBuf::from).collect()
}

fn mtime_ns(meta: &fs::Metadata) -> i128 {
    (meta.mtime() as i128) * 1_000_000_000 + (meta.mtime_nsec() as i128)
}

/// Python `json.dumps` with `ensure_ascii=True` and default separators `(", ", ": ")`.
fn json_dumps_ascii_array(items: &[Value]) -> String {
    let mut out = String::from("[");
    for (idx, item) in items.iter().enumerate() {
        if idx > 0 {
            out.push_str(", ");
        }
        match item {
            Value::Number(n) => out.push_str(&n.to_string()),
            Value::String(s) => {
                out.push('"');
                for ch in s.chars() {
                    match ch {
                        '"' => out.push_str("\\\""),
                        '\\' => out.push_str("\\\\"),
                        '\n' => out.push_str("\\n"),
                        '\r' => out.push_str("\\r"),
                        '\t' => out.push_str("\\t"),
                        '\u{08}' => out.push_str("\\b"),
                        '\u{0c}' => out.push_str("\\f"),
                        c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
                        c if (c as u32) > 0x7f => {
                            let mut buf = [0u16; 2];
                            for code_unit in c.encode_utf16(&mut buf) {
                                out.push_str(&format!("\\u{:04x}", code_unit));
                            }
                        }
                        c => out.push(c),
                    }
                }
                out.push('"');
            }
            other => out.push_str(&other.to_string()),
        }
    }
    out.push(']');
    out
}

/// Exact port of `runtime_replica.fingerprint`.
pub fn fingerprint(environment: &Environment) -> Option<String> {
    let mut digest = Sha256::new();
    let header_json = json_dumps_ascii_array(&[
        json!(REPLICA_SCHEMA),
        json!(environment.kind()),
        json!(environment.python),
        json!(environment.cache_tag),
        json!(environment.purelib),
        json!(environment.platlib),
        json!(environment.stdlib),
    ]);
    digest.update(header_json.as_bytes());

    let pkg_purelib = join_posix(&environment.prefix, &environment.purelib);
    let pkg_platlib = join_posix(&environment.prefix, &environment.platlib);

    if environment.kind() == "venv" {
        let cfg = fs::read(Path::new(&environment.prefix).join("pyvenv.cfg")).ok()?;
        digest.update(&cfg);
    }
    let excluded = excluded_top_level(Path::new(&environment.prefix));
    for directory in fingerprint_directories(environment) {
        let dir_str = directory.to_string_lossy();
        let packages = dir_str == pkg_purelib.as_str() || dir_str == pkg_platlib.as_str();
        let mut header = relpath_posix(&dir_str, &environment.prefix);
        if !packages {
            let meta = fs::metadata(&directory).ok()?;
            header.push(':');
            header.push_str(&mtime_ns(&meta).to_string());
        }
        digest.update(b"\0D");
        digest.update(header.as_bytes());

        let mut rows: Vec<Vec<u8>> = Vec::new();
        let entries = fs::read_dir(&directory).ok()?;
        for entry in entries {
            let entry = entry.ok()?;
            let name_os = entry.file_name();
            let name_bytes = name_os.as_bytes();
            if name_bytes == b"__pycache__" {
                continue;
            }
            if dir_str == environment.prefix.as_str()
                && excluded.iter().any(|ex| ex.as_bytes() == name_bytes)
            {
                continue;
            }
            let ft = entry.file_type().ok()?;
            let mut row = Vec::with_capacity(name_bytes.len() + 32);
            row.extend_from_slice(name_bytes);
            if ft.is_symlink() {
                row.extend_from_slice(b"\0l");
            } else if ft.is_dir() {
                row.extend_from_slice(b"\0d");
            } else {
                row.extend_from_slice(b"\0f");
            }
            if packages
                && (name_bytes.ends_with(b".dist-info")
                    || name_bytes.ends_with(b".egg-info")
                    || name_bytes.ends_with(b".pth"))
            {
                let meta = fs::symlink_metadata(entry.path()).ok()?;
                row.push(0);
                row.extend_from_slice(format!("{}:{}", meta.size(), mtime_ns(&meta)).as_bytes());
            }
            rows.push(row);
        }
        rows.sort();
        for row in rows {
            digest.update(b"\0");
            digest.update(&row);
        }
    }
    Some(
        digest
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect(),
    )
}

/// `runtime_replica.registry_path`.
pub fn registry_path(root: &Path, source_prefix: &str) -> PathBuf {
    let real = realpath_non_strict(Path::new(source_prefix));
    let real_str = real.to_string_lossy();
    let digest = Sha256::digest(real_str.as_bytes());
    let key: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
    let base = real
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let label: String = base
        .chars()
        .map(|ch| {
            if ch.is_alphanumeric() || matches!(ch, '-' | '_' | '.') {
                ch
            } else {
                '-'
            }
        })
        .take(32)
        .collect();
    let label = if label.is_empty() {
        "env".into()
    } else {
        label
    };
    root.join(format!("{label}-{key}"))
}

fn live_generation(registry: &Path) -> Option<PathBuf> {
    let target = fs::read_link(registry.join(LIVE_NAME)).ok()?;
    let target_str = target.to_string_lossy();
    if target_str.contains('/') || !target_str.starts_with("g-") {
        return None;
    }
    Some(registry.join(target))
}

fn as_int(value: Option<&Value>, default: i64) -> i64 {
    match value {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(default),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(default),
        _ => default,
    }
}

fn carried_rejections(previous: &Object, digest: &str) -> i64 {
    if previous.get("fingerprint").and_then(Value::as_str) != Some(digest) {
        return 0;
    }
    as_int(previous.get("rejections"), 0)
}

/// `runtime_replica.reject_generation`.
pub fn reject_generation(generation: &Path, reason: &str) {
    let manifest_obj = manifest(generation);
    let reason_short: String = reason.chars().take(500).collect();
    let _ = write_json_atomic(
        &generation.join(REJECTED_NAME),
        &json!({"reason": reason_short, "rejectedAt": now()}),
    );
    if let Some(manifest_obj) = manifest_obj {
        let digest = manifest_obj.str_of("fingerprint").to_owned();
        if let Some(parent) = generation.parent() {
            let previous = read_json_object(&parent.join(STATUS_NAME)).unwrap_or_default();
            let rejections = 1 + carried_rejections(&previous, &digest);
            let state = if rejections < REJECTIONS_BEFORE_UNSUPPORTED {
                "rejected"
            } else {
                UNSUPPORTED_STATE
            };
            let _ = write_json_atomic(
                &parent.join(STATUS_NAME),
                &json!({
                    "state": state,
                    "fingerprint": digest,
                    "sourcePrefix": manifest_obj.get("sourcePrefix").cloned().unwrap_or(Value::Null),
                    "error": reason_short,
                    "finishedAt": now(),
                    "rejections": rejections,
                }),
            );
        }
    }
}

fn base_of(environment: &Environment) -> Option<(Environment, String)> {
    if environment.kind() != "venv" || environment.base_python.is_empty() {
        return None;
    }
    let base = describe_environment(&environment.base_python)?;
    if base.kind() != "prefix" || base.prefix != environment.base_prefix {
        return None;
    }
    let digest = fingerprint(&base)?;
    Some((base, digest))
}

fn fresh_generation(
    root: &Path,
    environment: &Environment,
    digest: &str,
    base: Option<&(Environment, String)>,
) -> Option<PathBuf> {
    let generation = live_generation(&registry_path(root, &environment.prefix))?;
    let manifest_obj = manifest(&generation)?;
    if manifest_obj.str_of("fingerprint") != digest
        || manifest_obj.str_of("sourcePrefix") != environment.prefix
        || generation.join(REJECTED_NAME).exists()
        || !access_executable(&generation.join(&environment.python))
    {
        return None;
    }
    if environment.kind() == "venv" {
        let base_generation = base
            .and_then(|(b_env, b_dig)| fresh_generation(root, b_env, b_dig, None))
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        if manifest_obj.str_of("baseGeneration") != base_generation {
            return None;
        }
    }
    Some(generation)
}

fn build_admissible(root: &Path, environment: &Environment, digest: &str) -> bool {
    let registry = registry_path(root, &environment.prefix);
    let status = read_json_object(&registry.join(STATUS_NAME)).unwrap_or_default();
    if status.get("fingerprint").and_then(Value::as_str) != Some(digest) {
        return true;
    }
    let state = status.str_of("state");
    if state == UNSUPPORTED_STATE {
        return false;
    }
    if state == "insufficient-space" {
        let copied_bytes = as_int(status.get("copiedBytes"), 0).max(0) as u64;
        let copied_inodes = as_int(status.get("copiedInodes"), 0).max(0) as u64;
        return has_free_space(&registry, copied_bytes, copied_inodes);
    }
    let (attempts, since_key) = match state {
        BUILDING_STATE => (as_int(status.get("failures"), 0) + 1, "startedAt"),
        "failed" => (as_int(status.get("failures"), 1), "finishedAt"),
        "rejected" => (as_int(status.get("rejections"), 1), "finishedAt"),
        _ => return true,
    };
    let since = status.get(since_key).and_then(Value::as_f64).unwrap_or(0.0);
    let shift = (attempts.max(1) - 1).min(16) as u32;
    let backoff = MAX_FAILURE_BACKOFF_SECONDS.min(FAILURE_BACKOFF_SECONDS * (1u64 << shift) as f64);
    now() - since >= backoff
}

fn placement_for_python(python: &str, environ: &Env) -> crate::local_placement::Placement {
    let abs = lexical_abspath(Path::new(python));
    let dir = abs.parent().unwrap_or(Path::new("/"));
    choose_local_root(dir, PURPOSE_RUNTIME, environ, 0, None, true)
}

fn build_plan(
    root: &Path,
    environment: &Environment,
    python: &str,
    digest: &str,
    base: Option<&(Environment, String)>,
    environ: &Env,
) -> Vec<String> {
    let mut plan = Vec::new();
    if let Some((b_env, b_dig)) = base {
        if placement_for_python(&environment.base_python, environ).selected {
            if let Some(gen) = fresh_generation(root, b_env, b_dig, None) {
                mark_used(&gen);
            } else if build_admissible(root, b_env, b_dig) {
                plan.push(environment.base_python.clone());
            }
        }
    }
    if let Some(gen) = fresh_generation(root, environment, digest, base) {
        mark_used(&gen);
    } else if !plan.is_empty() || build_admissible(root, environment, digest) {
        plan.push(python.to_owned());
    }
    plan
}

/// Exact port of `runtime_replica.select_worker_runtime`, returning held shared
/// `OwnedFd` leases directly.
pub fn select_worker_runtime(python: &str, environ: &Env, avoid: &str) -> WorkerRuntime {
    let mode = crate::local_placement::placement_mode(PURPOSE_RUNTIME, environ);
    let mut status = Object::new();
    status.insert("mode".into(), json!(mode));
    status.insert("sourcePython".into(), json!(python));

    let fallback = |reason: &str,
                    status: Object,
                    build_root: String,
                    build_pythons: Vec<String>| WorkerRuntime {
        python: python.to_owned(),
        replica: false,
        reason: reason.to_owned(),
        generations: Vec::new(),
        lease_fds: Vec::new(),
        build_root,
        build_pythons,
        status,
    };

    if mode == "off" {
        return fallback("disabled", status, String::new(), Vec::new());
    }
    let placement = placement_for_python(python, environ);
    status.insert("placement".into(), Value::Object(placement.as_status()));
    if !placement.selected {
        let reason = placement.reason.clone();
        return fallback(&reason, status, String::new(), Vec::new());
    }
    let Some(environment) = describe_environment(python) else {
        return fallback("environment-unsupported", status, String::new(), Vec::new());
    };
    status.insert("sourcePrefix".into(), json!(environment.prefix));
    let Some(digest) = fingerprint(&environment) else {
        return fallback("fingerprint-unavailable", status, String::new(), Vec::new());
    };
    let root = PathBuf::from(&placement.root);
    let build_status =
        read_json_object(&registry_path(&root, &environment.prefix).join(STATUS_NAME))
            .unwrap_or_default();
    status.insert("build".into(), Value::Object(build_status));

    let base = base_of(&environment);
    let generation = fresh_generation(&root, &environment, &digest, base.as_ref());
    let builds = build_plan(&root, &environment, python, &digest, base.as_ref(), environ);
    let build_root = root.to_string_lossy().into_owned();

    let Some(generation) = generation else {
        let reason = if builds.is_empty() {
            "replica-unavailable"
        } else {
            "replica-pending"
        };
        return fallback(reason, status, build_root, builds);
    };
    if !avoid.is_empty()
        && realpath_non_strict(Path::new(avoid)) == realpath_non_strict(&generation)
    {
        return fallback("replica-suspect", status, build_root, builds);
    }
    let mut generations = vec![generation.clone()];
    if let Some(base_gen) = manifest(&generation)
        .and_then(|m| {
            m.get("baseGeneration")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .filter(|s| !s.is_empty())
    {
        generations.push(PathBuf::from(base_gen));
    }
    let mut leases = Vec::with_capacity(generations.len());
    for path in &generations {
        match lease_generation(path) {
            Some(fd) => leases.push(fd),
            None => {
                return fallback("replica-lease-unavailable", status, build_root, builds);
            }
        }
    }
    if let Some(name) = generation.file_name() {
        status.insert("generation".into(), json!(name.to_string_lossy()));
    }
    WorkerRuntime {
        python: generation
            .join(&environment.python)
            .to_string_lossy()
            .into_owned(),
        replica: true,
        reason: "replica".into(),
        generations: generations
            .into_iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect(),
        lease_fds: leases,
        build_root,
        build_pythons: builds,
        status,
    }
}

/// Exact port of `runtime_replica.request_build`.
pub fn request_build(pythons: &[String], root: &Path, launcher: &str, source_root: &Path) -> bool {
    let mut sources = Vec::new();
    for py in pythons {
        if !py.is_empty() && !sources.contains(py) {
            sources.push(py.clone());
        }
    }
    if sources.is_empty() {
        return false;
    }
    if ensure_private_directory(root).is_err() {
        return false;
    }
    let Some(probe) = open_lock(&root.join(LOCK_NAME), true, true, false) else {
        return false;
    };
    drop(probe);

    let log_path = root.join(LOG_NAME);
    if fs::metadata(&log_path).is_ok_and(|meta| meta.len() > LOG_ROTATE_BYTES) {
        let _ = fs::rename(&log_path, root.join(format!("{LOG_NAME}.1")));
    }

    let Ok(log_out) = OpenOptions::new().create(true).append(true).open(&log_path) else {
        return false;
    };
    let Ok(log_err) = log_out.try_clone() else {
        return false;
    };

    let mut argv = vec![
        "-s".to_owned(),
        "-m".to_owned(),
        "serverctl_pkg.runtime_replica".to_owned(),
        "build".to_owned(),
        "--root".to_owned(),
        root.to_string_lossy().into_owned(),
    ];
    for py in &sources {
        argv.push("--python".to_owned());
        argv.push(py.clone());
    }

    let mut command = Command::new(authoritative_interpreter(launcher));
    command
        .args(&argv)
        .current_dir(source_root)
        .env_clear()
        .envs(&clean_environment())
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_out))
        .stderr(Stdio::from(log_err));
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
    use std::os::fd::AsRawFd;

    fn generation(root: &Path, schema: i64) -> PathBuf {
        let generation = root.join("g-1");
        fs::create_dir_all(generation.join("bin")).unwrap();
        fs::write(
            generation.join(MANIFEST_NAME),
            format!("{{\"schema\": {schema}, \"sourcePython\": \"/bin/sh\"}}"),
        )
        .unwrap();
        fs::write(generation.join(LEASE_NAME), "").unwrap();
        generation
    }

    fn temp(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("tofu-runtime-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn a_published_generation_is_leased_shared_and_blocks_collection() {
        let root = temp("lease");
        let generation = generation(&root, 1);
        let lease = lease_generation(&generation).expect("lease");
        let second = lease_generation(&generation).expect("leases are shared");
        let raw = CString::new(generation.join(LEASE_NAME).as_os_str().as_bytes()).unwrap();
        // SAFETY: test-only probe of an exclusive claim, closed below.
        let probe = unsafe { libc::open(raw.as_ptr(), libc::O_RDWR) };
        // SAFETY: probe is open.
        assert_ne!(
            unsafe { libc::flock(probe, libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        // SAFETY: probe is open.
        unsafe { libc::close(probe) };
        assert!(lease.as_raw_fd() >= 0 && second.as_raw_fd() >= 0);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_generation_without_its_manifest_is_never_leased() {
        let root = temp("manifest");
        let generation = generation(&root, 2);
        assert!(lease_generation(&generation).is_none());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_replica_interpreter_maps_to_its_source() {
        let root = temp("source");
        let generation = generation(&root, 1);
        let python = generation.join("bin/python");
        assert_eq!(
            authoritative_interpreter(&python.to_string_lossy()),
            "/bin/sh"
        );
        assert_eq!(
            authoritative_interpreter("/usr/bin/python3"),
            "/usr/bin/python3"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_shared_cache_lock_must_be_a_private_owned_file() {
        let root = temp("cache");
        let namespace = root.join("ns-a");
        fs::create_dir_all(&namespace).unwrap();
        let lock = namespace.join(ACTIVE_LOCK_NAME);
        fs::write(&lock, "").unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&lock, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(lease_bytecode_namespace(&root.to_string_lossy(), "ns-a").is_none());
        fs::set_permissions(&lock, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(lease_bytecode_namespace(&root.to_string_lossy(), "ns-a").is_some());
        assert!(lease_bytecode_namespace(&root.to_string_lossy(), "../x").is_none());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn reject_generation_writes_marker_and_escalates_after_three_rejections() {
        let root = temp("reject");
        let reg = root.join("env-0123456789abcdef");
        let gen = reg.join("g-1");
        fs::create_dir_all(&gen).unwrap();
        fs::write(
            gen.join(MANIFEST_NAME),
            json!({"schema": 1, "fingerprint": "abc", "sourcePrefix": "/src/env"}).to_string(),
        )
        .unwrap();

        reject_generation(&gen, "boot crashed");
        assert!(gen.join(REJECTED_NAME).is_file());
        let status1 = read_json_object(&reg.join(STATUS_NAME)).unwrap();
        assert_eq!(status1.str_of("state"), "rejected");
        assert_eq!(status1.i64_of("rejections"), Some(1));

        reject_generation(&gen, "boot crashed 2");
        reject_generation(&gen, "boot crashed 3");
        let status3 = read_json_object(&reg.join(STATUS_NAME)).unwrap();
        assert_eq!(status3.str_of("state"), UNSUPPORTED_STATE);
        assert_eq!(status3.i64_of("rejections"), Some(3));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn request_build_respects_build_lock_and_starts_once() {
        let root = temp("reqbuild");
        let target = root.join("replicas");
        ensure_private_directory(&target).unwrap();
        let held = open_lock(&target.join(LOCK_NAME), true, true, false).unwrap();
        assert!(!request_build(
            &["/bin/true".into()],
            &target,
            "/bin/true",
            &root
        ));
        drop(held);
        assert!(request_build(
            &["/bin/true".into()],
            &target,
            "/bin/true",
            &root
        ));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn registry_path_sanitizes_label_and_hashes_realpath() {
        let path = registry_path(Path::new("/cache"), "/opt/my env@1");
        let name = path.file_name().unwrap().to_string_lossy();
        assert!(name.starts_with("my-env-1-"));
        assert_eq!(name.len(), "my-env-1-".len() + 16);
    }
}
