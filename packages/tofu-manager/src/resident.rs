//! Manager ownership of resident hosts (`serverctl_pkg/resident_service.py`).
//!
//! One process lease retained across API restarts and manager exec. This
//! owner alone publishes PID evidence, signals and proves physical drain:
//! the host inherits a private lease (flock) and the reader of a pipe whose
//! writer only this manager keeps, so manager death is the host's EOF.
//! Policies (storage, execution) supply identity, launch and preparation.

use crate::child::{self, Spec};
use crate::datapaths;
use crate::envpolicy::Env;
use crate::json::{read_object, write_private_atomic, Object, ObjectExt};
use crate::process_owner::{self, RecordExitError};
use crate::procfs;
use crate::timing::{sleep, Deadline};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::{AsRawFd, FromRawFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;

/// `restart_budget.NATIVE_SERVICE_STOP_SECONDS`.
pub const NATIVE_SERVICE_STOP_SECONDS: f64 = 100.0;
/// `restart_budget.NATIVE_SERVICE_PREPARATION_SECONDS`.
pub const NATIVE_SERVICE_PREPARATION_SECONDS: f64 = 120.0;
/// `restart_budget.NATIVE_GENERATION_PROBE_SECONDS`.
pub const NATIVE_GENERATION_PROBE_SECONDS: f64 = NATIVE_SERVICE_PREPARATION_SECONDS;
/// Existing registered binary override knob (`contracts/config_knobs_v1.json`).
pub const EXECUTION_ENGINE_BIN_ENV: &str = "TOFU_CORE_RS_BIN";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Storage,
    Execution,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExecutionRuntime {
    Python,
    Rust(PathBuf),
}

enum ManagedChild {
    Std(Child),
    Pid(libc::pid_t),
}

impl ManagedChild {
    fn try_wait_exited(&mut self) -> Option<String> {
        match self {
            ManagedChild::Std(child) => match child.try_wait() {
                Ok(Some(status)) => Some(status.to_string()),
                Ok(None) => None,
                Err(error) => Some(error.to_string()),
            },
            ManagedChild::Pid(pid) => {
                let mut status: libc::c_int = 0;
                let rc = unsafe { libc::waitpid(*pid, &mut status, libc::WNOHANG) };
                if rc > 0 {
                    if libc::WIFEXITED(status) {
                        Some(format!("exit status: {}", libc::WEXITSTATUS(status)))
                    } else if libc::WIFSIGNALED(status) {
                        Some(format!("signal: {}", libc::WTERMSIG(status)))
                    } else {
                        Some(format!("wait status: {status}"))
                    }
                } else if rc < 0
                    && std::io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD)
                {
                    Some("already reaped".to_owned())
                } else {
                    None
                }
            }
        }
    }

    fn wait_blocking(&mut self) {
        match self {
            ManagedChild::Std(child) => {
                let _ = child.wait();
            }
            ManagedChild::Pid(pid) => {
                let mut status: libc::c_int = 0;
                loop {
                    let rc = unsafe { libc::waitpid(*pid, &mut status, 0) };
                    if rc >= 0 {
                        break;
                    }
                    if std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                        break;
                    }
                }
            }
        }
    }
}

struct RawFdGuard(i32);

impl RawFdGuard {
    fn fd(&self) -> i32 {
        self.0
    }

    fn close(&mut self) {
        if self.0 >= 0 {
            unsafe {
                libc::close(self.0);
            }
            self.0 = -1;
        }
    }
}

impl Drop for RawFdGuard {
    fn drop(&mut self) {
        self.close();
    }
}

#[derive(Debug)]
pub enum ServiceError {
    /// The previous host still holds its lease; it has not finished exiting.
    Draining(String),
    Failed(String),
}

impl std::fmt::Display for ServiceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ServiceError::Draining(message) | ServiceError::Failed(message) => f.write_str(message),
        }
    }
}

pub struct ResidentService {
    pub kind: Kind,
    pub project: PathBuf,
    pub source_root: Option<PathBuf>,
    pub python: String,
    pub state_path: PathBuf,
    pub lock_path: PathBuf,
    process: Mutex<Option<ManagedChild>>,
}

pub fn process_matches(pid: Option<i64>, ticks: Option<i64>) -> bool {
    match (pid, ticks) {
        (Some(pid), Some(ticks)) if pid > 0 && ticks > 0 => {
            procfs::pid_is_alive(pid) && procfs::start_ticks(pid) == Some(ticks)
        }
        _ => false,
    }
}

/// Verify an endpoint against its private kernel pipe identity.
pub fn manager_control_matches(record: &Object, descriptor: i64, write: bool) -> bool {
    let control = record.obj_of("managerControl");
    if control.is_empty() || descriptor < 0 || descriptor > i32::MAX as i64 {
        return false;
    }
    let fd = descriptor as i32;
    let mut info: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut info) } != 0 {
        return false;
    }
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return false;
    }
    (info.st_mode & libc::S_IFMT) == libc::S_IFIFO
        && control.get("device").and_then(Value::as_u64) == Some(info.st_dev)
        && control.get("inode").and_then(Value::as_u64) == Some(info.st_ino)
        && (flags & libc::O_ACCMODE)
            == if write {
                libc::O_WRONLY
            } else {
                libc::O_RDONLY
            }
}

fn manager_identity() -> (i64, Option<i64>) {
    let me = std::process::id() as i64;
    (me, procfs::start_ticks(me))
}

/// Only this manager may close the exact writer it published, including after exec.
pub fn close_manager_control(record: &Object) {
    let (me, ticks) = manager_identity();
    if record.i64_of("managerPid") != Some(me)
        || !process_matches(Some(me), record.i64_of("managerStartTime"))
        || ticks.is_none()
    {
        return;
    }
    let descriptor = record.obj_of("managerControl").i64_of("fd").unwrap_or(-1);
    if manager_control_matches(record, descriptor, true) {
        unsafe {
            libc::close(descriptor as i32);
        }
    }
}

/// The writer descriptor this manager published, if it still holds it.
pub fn owned_control_descriptor(record: &Object) -> Option<i32> {
    let (me, _) = manager_identity();
    if record.i64_of("managerPid") != Some(me) {
        return None;
    }
    let descriptor = record.obj_of("managerControl").i64_of("fd")?;
    manager_control_matches(record, descriptor, true).then_some(descriptor as i32)
}

pub fn host_matches(record: &Object, host_module: &str) -> bool {
    host_matches_kind(record, host_module, false, false)
}

fn host_matches_kind(
    record: &Object,
    host_module: &str,
    allow_rust_engine: bool,
    allow_rust_storage: bool,
) -> bool {
    if record.str_of("host") != procfs::hostname() {
        return false;
    }
    let pid = record.i64_of("pid");
    if !process_matches(pid, record.i64_of("processStartTime")) {
        return false;
    }
    let Some(args) = procfs::cmdline_args(pid.unwrap()) else {
        return false;
    };
    let service_match = args.windows(2).any(|pair| {
        pair[0].as_slice() == b"--service-id"
            && pair[1].as_slice() == record.str_of("serviceId").as_bytes()
    });
    let python_match = args
        .iter()
        .any(|arg| arg.as_slice() == host_module.as_bytes());
    let rust_engine_match = allow_rust_engine
        && args.iter().skip(1).any(|arg| arg.as_slice() == b"serve")
        && args.iter().any(|arg| arg.as_slice() == b"--state-file");
    let rust_storage_match = allow_rust_storage
        && record.str_of("implementation") == "rust"
        && args.iter().skip(1).any(|arg| arg.as_slice() == b"serve")
        && args.iter().any(|arg| arg.as_slice() == b"--data-dir")
        && args.first().map(|arg| arg.as_slice())
            == Some(record.obj_of("plan").str_of("binary").as_bytes());
    ((python_match || rust_engine_match) && service_match) || rust_storage_match
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() || (meta.permissions().mode() & 0o111 == 0) {
        return false;
    }
    CString::new(path.as_os_str().as_bytes())
        .map(|cpath| unsafe { libc::access(cpath.as_ptr(), libc::X_OK) } == 0)
        .unwrap_or(false)
}

fn canonical_executable(path: &Path) -> Option<PathBuf> {
    if !is_executable_file(path) {
        return None;
    }
    Some(std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()))
}

/// Resolve the resident execution runtime (`tofu-engine serve` vs Python `execution_host`).
///
/// Precedence:
/// 1. Explicit `TOFU_CORE_RS_BIN`:
///    - `"python"` (case-insensitive) explicitly selects Python `serverctl_pkg.execution_host`.
///    - Any other non-empty path MUST be an executable file (fail closed otherwise).
/// 2. When `TOFU_CORE_RS_BIN` is unset:
///    - Non-TofuDB SQLite/Postgres backends (`TOFU_PERSONAL_STORAGE_BACKEND != tofudb`)
///      keep Python `execution_host` because `tofu-engine serve` speaks Storage v2.
///    - Project-local compiled `tofu-engine` binaries are used if present.
///    - Test fixtures that install a local fake `serverctl_pkg/execution_host.py` without
///      `packages/tofu-core-rs/Cargo.toml` keep their Python test double deterministically.
///    - Real Tofu projects auto-discover compiled `tofu-engine` beside `current_exe()`,
///      under `source_root`, or on `PATH`, falling back to Python only if none is built.
pub fn resolve_execution_runtime(
    project: &Path,
    source_root: Option<&Path>,
    environment: &Env,
) -> Result<ExecutionRuntime, String> {
    if let Some(raw) = environment
        .get(EXECUTION_ENGINE_BIN_ENV)
        .map(|v| v.trim())
        .filter(|v| !v.is_empty())
    {
        if raw.eq_ignore_ascii_case("python") {
            return Ok(ExecutionRuntime::Python);
        }
        let candidate = Path::new(raw);
        let resolved = if candidate.is_absolute() {
            candidate.to_path_buf()
        } else {
            project.join(candidate)
        };
        return canonical_executable(&resolved)
            .map(ExecutionRuntime::Rust)
            .ok_or_else(|| format!("{EXECUTION_ENGINE_BIN_ENV} is not an executable file: {raw}"));
    }

    let backend = environment
        .get("TOFU_PERSONAL_STORAGE_BACKEND")
        .map(|v| v.trim().to_ascii_lowercase())
        .unwrap_or_default();
    if !backend.is_empty() && backend != "tofudb" {
        return Ok(ExecutionRuntime::Python);
    }

    for candidate in [
        project.join("packages/tofu-core-rs/target/release/tofu-engine"),
        project.join("packages/tofu-core-rs/target/debug/tofu-engine"),
        project.join("target/release/tofu-engine"),
        project.join("target/debug/tofu-engine"),
    ] {
        if let Some(bin) = canonical_executable(&candidate) {
            return Ok(ExecutionRuntime::Rust(bin));
        }
    }

    let is_fake_python_fixture = project.join("serverctl_pkg/execution_host.py").is_file()
        && !project.join("packages/tofu-core-rs/Cargo.toml").is_file();
    if is_fake_python_fixture {
        return Ok(ExecutionRuntime::Python);
    }

    let mut external_candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            external_candidates.push(dir.join("tofu-engine"));
        }
    }
    if let Some(root) = source_root {
        external_candidates.extend([
            root.join("packages/tofu-core-rs/target/release/tofu-engine"),
            root.join("packages/tofu-core-rs/target/debug/tofu-engine"),
            root.join("target/release/tofu-engine"),
            root.join("target/debug/tofu-engine"),
        ]);
    }
    for candidate in external_candidates {
        if let Some(bin) = canonical_executable(&candidate) {
            return Ok(ExecutionRuntime::Rust(bin));
        }
    }

    let path_var = environment
        .get("PATH")
        .cloned()
        .or_else(|| std::env::var("PATH").ok())
        .unwrap_or_default();
    for entry in std::env::split_paths(&path_var) {
        if let Some(bin) = canonical_executable(&entry.join("tofu-engine")) {
            return Ok(ExecutionRuntime::Rust(bin));
        }
    }

    Ok(ExecutionRuntime::Python)
}

fn sha256_file(path: &Path) -> Result<String, String> {
    use std::io::Read;
    let mut file = File::open(path)
        .map_err(|error| format!("cannot read execution binary {}: {error}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        let read = file
            .read(&mut buf)
            .map_err(|error| format!("cannot hash execution binary {}: {error}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

fn configuration_sha256(environment: &Env) -> String {
    let mut automatic: BTreeSet<&str> = environment
        .get(crate::resource_policy::RESOURCE_BUDGET_AUTOMATIC_ENV)
        .map(|raw| {
            raw.split(',')
                .map(str::trim)
                .filter(|key| !key.is_empty())
                .collect()
        })
        .unwrap_or_default();
    automatic.insert(crate::resource_policy::RESOURCE_BUDGET_AUTOMATIC_ENV);
    automatic.insert(crate::resource_policy::RESOURCE_BUDGET_POLICY_ENV);
    automatic.insert("TOFU_STORAGE_RETAINED_ENGINE_SHA256");
    let filtered: Object = environment
        .iter()
        .filter(|(key, _)| !automatic.contains(key.as_str()))
        .map(|(key, value)| (key.clone(), Value::String(value.clone())))
        .collect();
    let encoded = crate::json::python_compact_sorted(&Value::Object(filtered));
    Sha256::digest(encoded.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn prepare_rust_execution_plan(
    project: &Path,
    binary: &Path,
    environment: &Env,
) -> Result<Value, String> {
    let binary_sha256 = sha256_file(binary)?;
    let data_root = datapaths::runtime_base(project, environment).join("data");
    let storage_config = environment
        .get("TOFU_STORAGE_CONNECTION_FILE")
        .map(|v| v.trim())
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| project.join("data/native-storage-connection.json"));
    Ok(json!({
        "format": crate::execution_plan::PLAN_FORMAT,
        "implementation": "rust",
        "binary": binary.to_string_lossy(),
        "binarySha256": binary_sha256,
        "dataRoot": data_root.to_string_lossy(),
        "storageConfig": storage_config.to_string_lossy(),
        "configurationSha256": configuration_sha256(environment),
    }))
}

/// Native resident storage plan: `tofu-db serve` owns the authority, the
/// manager owns its stdin, connection document and supervision.
fn prepare_rust_storage_plan(project: &Path, environment: &Env) -> Result<Option<Value>, String> {
    let backend = crate::resource_policy::deployment_storage_backend(project, environment)?;
    if backend != "tofudb" {
        return Ok(None);
    }
    let project = std::fs::canonicalize(project).unwrap_or_else(|_| project.to_path_buf());
    let data_root = datapaths::runtime_base(&project, environment).join("data");
    let data_directory = data_root.join("tofudb-authority");
    if !data_directory.is_dir() {
        return Err(format!(
            "native storage authority is missing: {}; initialize it with `tofu-db init --data-dir <path>`",
            data_directory.display()
        ));
    }
    let projection = data_root.join("projections/tofudb-search");
    let backup = data_root.join("backups");
    std::fs::create_dir_all(&projection)
        .map_err(|error| format!("search projection directory: {error}"))?;
    std::fs::create_dir_all(&backup).map_err(|error| format!("backup directory: {error}"))?;
    let binary = crate::native_engine::managed_engine_destination(&project, environment);
    if !is_executable_file(&binary) {
        return Err(format!(
            "managed storage engine is missing or not executable: {}",
            binary.display()
        ));
    }
    let binary_sha256 = sha256_file(&binary)?;
    let owner_id = match environment
        .get("TOFUDB_OWNER_ID")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
    {
        Some(raw) => raw
            .parse::<u64>()
            .ok()
            .filter(|owner| *owner > 0)
            .ok_or_else(|| format!("TOFUDB_OWNER_ID is not a positive integer: {raw}"))?,
        None => 1,
    };
    let tenant_id = match environment
        .get("TOFUDB_TENANT_ID")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
    {
        Some(raw) => Some(
            raw.parse::<u64>()
                .ok()
                .filter(|tenant| *tenant > 0)
                .ok_or_else(|| format!("TOFUDB_TENANT_ID is not a positive integer: {raw}"))?,
        ),
        // Personal installs keep the historical tenant 1; search projections
        // require an explicit tenant even when the owner matches it.
        None => Some(1),
    };
    let storage_config = project.join("data/native-storage-connection.json");
    Ok(Some(json!({
        "format": crate::execution_plan::PLAN_FORMAT,
        "implementation": "rust",
        "binary": binary.to_string_lossy(),
        "binarySha256": binary_sha256,
        "dataRoot": data_root.to_string_lossy(),
        "storageConfig": storage_config.to_string_lossy(),
        "dataDirectory": data_directory.to_string_lossy(),
        "searchProjectionDirectory": projection.to_string_lossy(),
        "backupDirectory": backup.to_string_lossy(),
        "ownerId": owner_id,
        "tenantId": tenant_id,
        "configurationSha256": configuration_sha256(environment),
    })))
}

struct StorageReady {
    port: u16,
    native_fastpath: Value,
}

impl StorageReady {
    fn from_record(record: &Value) -> Result<Self, ServiceError> {
        if record.get("protocol").and_then(Value::as_u64) != Some(2)
            || record.get("backend").and_then(Value::as_str) != Some("tofudb")
        {
            return Err(ServiceError::Failed(
                "storage.ready has an incompatible protocol or backend".into(),
            ));
        }
        let port = record["port"]
            .as_u64()
            .and_then(|port| u16::try_from(port).ok())
            .filter(|&port| port != 0)
            .ok_or_else(|| ServiceError::Failed("storage.ready has no valid port".into()))?;
        Ok(Self {
            port,
            native_fastpath: record["nativeFastpath"].clone(),
        })
    }
}

/// Wait for the same structured readiness record during probe and live startup.
fn await_storage_ready(
    log: &Path,
    timeout: f64,
    mut try_exit: impl FnMut() -> Result<Option<String>, ServiceError>,
) -> Result<StorageReady, ServiceError> {
    let deadline = Deadline::after(timeout);
    loop {
        if let Some(status) = try_exit()? {
            return Err(ServiceError::Failed(format!(
                "native storage service exited before readiness ({status}); see {}",
                log.display()
            )));
        }
        if let Ok(text) = std::fs::read_to_string(log) {
            if let Some(record) = text
                .lines()
                .rev()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .find(|record| record.get("type").and_then(Value::as_str) == Some("storage.ready"))
            {
                return StorageReady::from_record(&record);
            }
        }
        if deadline.expired() {
            return Err(ServiceError::Failed(format!(
                "native storage service did not publish storage.ready within {timeout:.0}s; see {}",
                log.display()
            )));
        }
        sleep(0.05);
    }
}

/// One private v2 attachment document for the daemon this manager owns.
fn storage_connection_document(
    project: &Path,
    plan: &Value,
    ready: &StorageReady,
    token: &str,
    pid: i64,
    service_id: &str,
) -> Result<Value, ServiceError> {
    let process_start = procfs::start_ticks(pid).ok_or_else(|| {
        ServiceError::Failed("native storage process identity is unreadable".into())
    })?;
    let field = |name: &str| plan.get(name).and_then(Value::as_str).unwrap_or("");
    Ok(json!({
        "format": "tofu.storage-connection/v2",
        "protocol": 2,
        "backend": "tofudb",
        "host": "127.0.0.1",
        "port": ready.port,
        "token": token,
        "ownerId": plan.get("ownerId").and_then(Value::as_u64).unwrap_or(1),
        "tenantId": plan.get("tenantId").cloned().unwrap_or(Value::Null),
        "pid": pid,
        "processStartTime": process_start,
        "projectPath": project.to_string_lossy(),
        "dataDirectory": field("dataDirectory"),
        "binarySha256": field("binarySha256"),
        "serviceId": service_id,
        "searchProjectionDirectory": field("searchProjectionDirectory"),
        "nativeFastpath": ready.native_fastpath,
    }))
}

fn wait_for_storage_config(project: &Path, storage_config: &Path) -> Result<(), ServiceError> {
    let storage_state_path = project.join("data/native-storage-service.json");
    let project_str = project.to_string_lossy();
    let deadline = Deadline::after(NATIVE_SERVICE_PREPARATION_SECONDS);
    loop {
        let storage_record =
            read_record_file(&storage_state_path, "tofu.native-storage-service/v1");
        let managed_storage =
            !storage_record.is_empty() && storage_record.str_of("projectPath") == project_str;
        if managed_storage
            && storage_record.str_of("state") == "failed"
            && !storage_record.truthy("retrying")
        {
            let detail = storage_record.str_of("error");
            return Err(ServiceError::Failed(format!(
                "native storage service failed before execution launch: {}",
                if detail.is_empty() {
                    "unknown error"
                } else {
                    detail
                }
            )));
        }
        let storage_ready = !managed_storage || storage_record.str_of("state") == "ready";
        if storage_ready && storage_config.is_file() {
            let doc = read_object(storage_config);
            let port_ok = doc
                .get("port")
                .and_then(Value::as_u64)
                .is_some_and(|port| (1..=65535).contains(&port));
            let service_ok = if managed_storage {
                let expected = storage_record.str_of("serviceId");
                let actual = doc.str_of("serviceId");
                expected.is_empty() || actual.is_empty() || actual == expected
            } else {
                true
            };
            if port_ok && service_ok {
                return Ok(());
            }
        }
        if deadline.expired() {
            return Err(ServiceError::Failed(format!(
                "storage connection file {} did not become ready within {:.0}s",
                storage_config.display(),
                NATIVE_SERVICE_PREPARATION_SECONDS
            )));
        }
        sleep(0.05);
    }
}

/// Fork a resident host child, allow the parent to atomically publish its
/// `tofu.execution-service/v1` record with the child's exact PID and Linux
/// start ticks, and only then release the child to `execve`. This eliminates
/// any startup race where `tofu-engine serve` inspects `--state-file` before
/// the manager finishes `fsync`+`rename`.
#[allow(clippy::too_many_arguments)]
fn spawn_prepublished<F>(
    program: &Path,
    args: &[String],
    cwd: &Path,
    env: &Env,
    log_path: &Path,
    lease_fd: i32,
    reader_fd: i32,
    stdin_fd: Option<i32>,
    service_name: &str,
    publish: F,
) -> Result<libc::pid_t, ServiceError>
where
    F: FnOnce(i64) -> Result<(), ServiceError>,
{
    let prog_c = CString::new(program.as_os_str().as_bytes())
        .map_err(|_| ServiceError::Failed(format!("{service_name} binary path contains NUL")))?;
    let cwd_c = CString::new(cwd.as_os_str().as_bytes())
        .map_err(|_| ServiceError::Failed(format!("{service_name} cwd contains NUL")))?;
    let mut argv_c = Vec::with_capacity(args.len());
    for arg in args {
        argv_c.push(
            CString::new(arg.as_bytes())
                .map_err(|_| ServiceError::Failed(format!("{service_name} arg contains NUL")))?,
        );
    }
    let mut argv_ptrs: Vec<*const libc::c_char> = argv_c.iter().map(|s| s.as_ptr()).collect();
    argv_ptrs.push(std::ptr::null());

    let mut envp_c = Vec::with_capacity(env.len());
    for (key, value) in env {
        let entry = format!("{key}={value}");
        envp_c.push(
            CString::new(entry.as_bytes())
                .map_err(|_| ServiceError::Failed(format!("{service_name} env contains NUL")))?,
        );
    }
    let mut envp_ptrs: Vec<*const libc::c_char> = envp_c.iter().map(|s| s.as_ptr()).collect();
    envp_ptrs.push(std::ptr::null());

    let dev_null = OpenOptions::new()
        .read(true)
        .open("/dev/null")
        .map_err(|e| ServiceError::Failed(format!("cannot open /dev/null: {e}")))?;
    let log_file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(log_path)
        .map_err(|e| ServiceError::Failed(format!("cannot open {}: {e}", log_path.display())))?;
    let dev_null_fd = dev_null.as_raw_fd();
    let log_fd = log_file.as_raw_fd();

    let mut ready_fds = [0i32; 2];
    if unsafe { libc::pipe2(ready_fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(ServiceError::Failed(format!(
            "ready pipe failed: {}",
            std::io::Error::last_os_error()
        )));
    }
    let mut ready_r = RawFdGuard(ready_fds[0]);
    let mut ready_w = RawFdGuard(ready_fds[1]);

    let mut err_fds = [0i32; 2];
    if unsafe { libc::pipe2(err_fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(ServiceError::Failed(format!(
            "exec error pipe failed: {}",
            std::io::Error::last_os_error()
        )));
    }
    let mut err_r = RawFdGuard(err_fds[0]);
    let mut err_w = RawFdGuard(err_fds[1]);

    let raw_pid = unsafe { libc::fork() };
    if raw_pid < 0 {
        return Err(ServiceError::Failed(format!(
            "{service_name} host fork failed: {}",
            std::io::Error::last_os_error()
        )));
    }

    if raw_pid == 0 {
        // Child process: strictly async-signal-safe syscalls only.
        let child_ready_r = ready_r.fd();
        let child_ready_w = ready_w.fd();
        let child_err_r = err_r.fd();
        let child_err_w = err_w.fd();
        unsafe {
            libc::close(child_ready_w);
            libc::close(child_err_r);
            libc::setsid();
            libc::signal(libc::SIGPIPE, libc::SIG_DFL);

            let mut go = 0u8;
            let go_ok = loop {
                let n = libc::read(child_ready_r, (&mut go as *mut u8).cast(), 1);
                if n == 1 {
                    break go == b'G';
                }
                if n < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                break false;
            };
            libc::close(child_ready_r);
            if !go_ok {
                libc::close(child_err_w);
                libc::_exit(126);
            }

            let redirect = |src: i32, dst: i32| -> bool {
                if src == dst {
                    clear_cloexec(dst);
                    true
                } else {
                    libc::dup2(src, dst) >= 0
                }
            };
            let stdin_ok = match stdin_fd {
                Some(fd) => redirect(fd, 0),
                None => redirect(dev_null_fd, 0),
            };
            if !stdin_ok || !redirect(log_fd, 1) || !redirect(log_fd, 2) {
                let code = std::io::Error::last_os_error()
                    .raw_os_error()
                    .unwrap_or(libc::EIO);
                let bytes = code.to_ne_bytes();
                let _ = libc::write(child_err_w, bytes.as_ptr().cast(), bytes.len());
                libc::_exit(127);
            }
            clear_cloexec(lease_fd);
            clear_cloexec(reader_fd);

            if libc::chdir(cwd_c.as_ptr()) != 0 {
                let code = std::io::Error::last_os_error()
                    .raw_os_error()
                    .unwrap_or(libc::EIO);
                let bytes = code.to_ne_bytes();
                let _ = libc::write(child_err_w, bytes.as_ptr().cast(), bytes.len());
                libc::_exit(127);
            }

            libc::execve(prog_c.as_ptr(), argv_ptrs.as_ptr(), envp_ptrs.as_ptr());
            let code = std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO);
            let bytes = code.to_ne_bytes();
            let _ = libc::write(child_err_w, bytes.as_ptr().cast(), bytes.len());
            libc::_exit(127);
        }
    }

    // Parent process.
    ready_r.close();
    err_w.close();
    drop(dev_null);
    drop(log_file);

    let reap_pid = |pid: libc::pid_t| {
        let mut status: libc::c_int = 0;
        loop {
            let rc = unsafe { libc::waitpid(pid, &mut status, 0) };
            if rc >= 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                break;
            }
        }
    };

    if let Err(error) = publish(raw_pid as i64) {
        ready_w.close();
        err_r.close();
        reap_pid(raw_pid);
        return Err(error);
    }

    let go = b'G';
    let written = loop {
        let rc = unsafe { libc::write(ready_w.fd(), (&go as *const u8).cast(), 1) };
        if rc == 1 {
            break true;
        }
        if rc < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        break false;
    };
    ready_w.close();
    if !written {
        err_r.close();
        reap_pid(raw_pid);
        return Err(ServiceError::Failed(format!(
            "{service_name} host spawn synchronization failed"
        )));
    }

    let mut errno_buf = [0u8; 4];
    let mut total = 0usize;
    while total < errno_buf.len() {
        let rc = unsafe {
            libc::read(
                err_r.fd(),
                errno_buf[total..].as_mut_ptr().cast(),
                errno_buf.len() - total,
            )
        };
        if rc == 0 {
            break;
        }
        if rc < 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            break;
        }
        total += rc as usize;
    }
    err_r.close();

    if total == errno_buf.len() {
        let code = i32::from_ne_bytes(errno_buf);
        reap_pid(raw_pid);
        return Err(ServiceError::Failed(format!(
            "{service_name} host spawn failed: {}",
            std::io::Error::from_raw_os_error(code)
        )));
    }

    Ok(raw_pid)
}

/// `resident_service.read_record`: private, bounded, of the expected format.
pub fn read_record_file(path: &Path, record_format: &str) -> Object {
    let Ok(info) = std::fs::symlink_metadata(path) else {
        return Object::new();
    };
    if !info.file_type().is_file()
        || info.mode() & 0o077 != 0
        || info.len() == 0
        || info.len() > 65536
    {
        return Object::new();
    }
    let record = read_object(path);
    if record.str_of("format") == record_format {
        record
    } else {
        Object::new()
    }
}

fn acquire_service_lock(path: &Path) -> Result<File, ServiceError> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|error| {
            ServiceError::Failed(format!("resident service lock unavailable: {error}"))
        })?;
    let info = file
        .metadata()
        .map_err(|error| ServiceError::Failed(error.to_string()))?;
    if !info.file_type().is_file()
        || info.uid() != unsafe { libc::geteuid() }
        || info.mode() & 0o077 != 0
    {
        return Err(ServiceError::Failed(
            "resident service lock is not private".into(),
        ));
    }
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(ServiceError::Draining(
            "resident service owner is still draining".into(),
        ));
    }
    Ok(file)
}

fn new_service_id() -> String {
    let mut bytes = [0u8; 16];
    if let Ok(mut random) = File::open("/dev/urandom") {
        use std::io::Read;
        let _ = random.read_exact(&mut bytes);
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn clear_cloexec(fd: i32) {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFD);
        if flags >= 0 {
            libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC);
        }
    }
}

impl ResidentService {
    pub fn new(kind: Kind, project: &Path, python: &str) -> Self {
        let state_name = match kind {
            Kind::Storage => "native-storage-service",
            Kind::Execution => "execution-service",
        };
        ResidentService {
            kind,
            project: project.to_path_buf(),
            source_root: None,
            python: python.to_owned(),
            state_path: project.join("data").join(format!("{state_name}.json")),
            lock_path: project.join("data").join(format!(".{state_name}.lock")),
            process: Mutex::new(None),
        }
    }

    pub fn with_source_root(mut self, source_root: PathBuf) -> Self {
        self.source_root = Some(source_root);
        self
    }

    pub fn service_name(&self) -> &'static str {
        match self.kind {
            Kind::Storage => "native storage",
            Kind::Execution => "execution",
        }
    }

    pub fn record_format(&self) -> &'static str {
        match self.kind {
            Kind::Storage => "tofu.native-storage-service/v1",
            Kind::Execution => "tofu.execution-service/v1",
        }
    }

    pub fn host_module(&self) -> &'static str {
        match self.kind {
            Kind::Storage => "serverctl_pkg.native_storage_host",
            Kind::Execution => "serverctl_pkg.execution_host",
        }
    }

    pub fn connection_path(&self) -> PathBuf {
        self.project.join("data/native-storage-connection.json")
    }

    fn identity_fields(&self) -> Object {
        let mut fields = Object::new();
        if self.kind == Kind::Storage {
            fields.insert(
                "connectionFile".into(),
                json!(self.connection_path().to_string_lossy()),
            );
        }
        fields
    }

    pub fn result_path(&self) -> String {
        match self.kind {
            Kind::Storage => self.connection_path().to_string_lossy().into_owned(),
            Kind::Execution => self.state_path.to_string_lossy().into_owned(),
        }
    }

    pub fn host_matches(&self, record: &Object) -> bool {
        host_matches_kind(
            record,
            self.host_module(),
            self.kind == Kind::Execution,
            self.kind == Kind::Storage,
        )
    }

    pub fn process_environment(&self, environment: &Env) -> Env {
        let mut env = environment.clone();
        match self.kind {
            Kind::Storage => {
                env.remove("TOFU_STORAGE_CONNECTION_FILE");
            }
            Kind::Execution => {
                env.insert("TOFU_PROCESS_ROLE".into(), "execution".into());
            }
        }
        env
    }

    fn launch_python(&self, plan: &Value) -> String {
        match self.kind {
            Kind::Execution => plan
                .get("python")
                .and_then(Value::as_str)
                .filter(|python| !python.is_empty())
                .unwrap_or(&self.python)
                .to_owned(),
            Kind::Storage => self.python.clone(),
        }
    }

    /// `ExecutionService._preparation_python`: the installed marker's interpreter.
    fn preparation_python(&self) -> String {
        let marker = read_object(&self.project.join(".tofu_env.json"));
        let candidate = marker.str_of("python");
        let executable = !candidate.is_empty()
            && std::ffi::CString::new(candidate)
                .map(|path| unsafe { libc::access(path.as_ptr(), libc::X_OK) } == 0)
                .unwrap_or(false);
        if executable {
            candidate.to_owned()
        } else {
            self.python.clone()
        }
    }

    pub fn record(&self) -> Object {
        let record = read_record_file(&self.state_path, self.record_format());
        if record.str_of("projectPath") != self.project.to_string_lossy()
            || self
                .identity_fields()
                .iter()
                .any(|(key, value)| record.get(key) != Some(value))
        {
            return Object::new();
        }
        record
    }

    pub fn needs_replacement(&self, plan: Option<&Value>, reset_failed: bool) -> bool {
        let record = self.record();
        !record.is_empty()
            && match plan {
                None => true,
                Some(plan) => {
                    record.get("plan") != Some(plan)
                        || (reset_failed && record.str_of("state") == "failed")
                }
            }
    }

    fn stop_refusal(&self, record: &Object) -> String {
        let host = record.get("host");
        if !matches!(host, None | Some(Value::Null)) && record.str_of("host") != procfs::hostname()
        {
            return format!("{} service belongs to another host", self.service_name());
        }
        let (me, _) = manager_identity();
        if self.host_matches(record)
            && record.i64_of("managerPid") != Some(me)
            && process_matches(
                record.i64_of("managerPid"),
                record.i64_of("managerStartTime"),
            )
        {
            return format!(
                "{} service belongs to another live manager",
                self.service_name()
            );
        }
        String::new()
    }

    fn ensure_refusal(&self, plan: &Value, record: &Object) -> String {
        let host = record.get("host");
        if !matches!(host, None | Some(Value::Null)) && record.str_of("host") != procfs::hostname()
        {
            return format!("{} service belongs to another host", self.service_name());
        }
        let (me, _) = manager_identity();
        if self.host_matches(record) {
            if record.i64_of("managerPid") != Some(me)
                || !process_matches(
                    record.i64_of("managerPid"),
                    record.i64_of("managerStartTime"),
                )
                || record.get("plan") != Some(plan)
                || record.str_of("state") == "failed"
            {
                return format!(
                    "{} replacement requires a drained worker",
                    self.service_name()
                );
            }
            match record.get("managerControl") {
                None | Some(Value::Null) => {}
                Some(Value::Object(control)) => {
                    let fd = control.get("fd").and_then(Value::as_i64).unwrap_or(-1);
                    if !manager_control_matches(record, fd, true) {
                        return format!(
                            "{} manager control was lost; drain the host",
                            self.service_name()
                        );
                    }
                }
                Some(_) => {
                    return format!(
                        "{} manager control was lost; drain the host",
                        self.service_name()
                    )
                }
            }
            return String::new();
        }
        if record.str_of("state") == "failed" {
            return format!(
                "{} service failed; explicit restart required",
                self.service_name()
            );
        }
        String::new()
    }

    /// Why an explicit replacement would refuse this host, decided while the old API serves.
    pub fn replacement_refusal(&self, plan: Option<&Value>, replace: bool) -> String {
        let record = self.record();
        if replace {
            return self.stop_refusal(&record);
        }
        match plan {
            Some(plan) if !plan.is_null() => self.ensure_refusal(plan, &record),
            _ => String::new(),
        }
    }

    fn rust_engine_launch<'a>(&self, plan: &'a Value) -> Option<&'a str> {
        if plan.get("implementation").and_then(Value::as_str) != Some("rust") {
            return None;
        }
        if self.kind == Kind::Storage
            && plan
                .get("dataDirectory")
                .and_then(Value::as_str)
                .map(str::is_empty)
                .unwrap_or(true)
        {
            return None;
        }
        plan.get("binary")
            .and_then(Value::as_str)
            .filter(|binary| !binary.is_empty())
    }

    pub fn ensure(&self, plan: &Value, environment: &Env) -> Result<String, ServiceError> {
        let record = self.record();
        let refusal = self.ensure_refusal(plan, &record);
        if !refusal.is_empty() {
            return Err(ServiceError::Failed(refusal));
        }
        if self.host_matches(&record) {
            return Ok(self.result_path());
        }
        let rust_binary = match self.rust_engine_launch(plan) {
            Some(raw) => {
                let path = Path::new(raw);
                let resolved = canonical_executable(path).ok_or_else(|| {
                    ServiceError::Failed(format!(
                        "{EXECUTION_ENGINE_BIN_ENV} is not an executable file: {raw}"
                    ))
                })?;
                Some(resolved)
            }
            None => None,
        };
        let env = self.process_environment(environment);
        let rust_paths = if let Some(binary) = rust_binary
            .as_ref()
            .filter(|_| self.kind == Kind::Execution)
        {
            let data_root = plan
                .get("dataRoot")
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| datapaths::runtime_base(&self.project, &env).join("data"));
            let storage_config = plan
                .get("storageConfig")
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .or_else(|| {
                    env.get("TOFU_STORAGE_CONNECTION_FILE")
                        .map(|v| v.trim())
                        .filter(|v| !v.is_empty())
                        .map(PathBuf::from)
                })
                .unwrap_or_else(|| self.connection_path());
            wait_for_storage_config(&self.project, &storage_config)?;
            Some((binary, data_root, storage_config))
        } else {
            None
        };
        if let Some(parent) = self.state_path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| ServiceError::Failed(e.to_string()))?;
        }
        let lease = acquire_service_lock(&self.lock_path)?;
        close_manager_control(&record);
        let mut fds = [0i32; 2];
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            return Err(ServiceError::Failed(format!(
                "pipe failed: {}",
                std::io::Error::last_os_error()
            )));
        }
        let (reader, writer) = (unsafe { File::from_raw_fd(fds[0]) }, fds[1]);
        let mut published = false;
        let result = (|| {
            let mut control_info: libc::stat = unsafe { std::mem::zeroed() };
            unsafe {
                libc::fstat(writer, &mut control_info);
            }
            let service_id = new_service_id();
            let (me, ticks) = manager_identity();
            let ticks = ticks.ok_or_else(|| {
                ServiceError::Failed(format!(
                    "{} requires verifiable manager process identity",
                    self.service_name()
                ))
            })?;
            let log = self.project.join("logs/server-console.log");
            if let Some(parent) = log.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let lease_fd = lease.as_raw_fd();
            let reader_fd = reader.as_raw_fd();

            if let Some(binary) = rust_binary.as_ref().filter(|_| self.kind == Kind::Storage) {
                let data_directory = plan
                    .get("dataDirectory")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| {
                        ServiceError::Failed("storage plan has no dataDirectory".into())
                    })?;
                let owner_id = plan.get("ownerId").and_then(Value::as_u64).unwrap_or(1);
                let log = self.project.join("logs/native-storage-host.log");
                if let Some(parent) = log.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let _ = OpenOptions::new()
                    .create(true)
                    .truncate(true)
                    .write(true)
                    .open(&log);
                let token = format!("{}{}", new_service_id(), new_service_id());
                let mut storage_env = env.clone();
                storage_env.insert("TOFU_STORAGE_TOKEN".into(), token.clone());
                let mut args = vec![
                    binary.to_string_lossy().into_owned(),
                    "serve".to_owned(),
                    "--data-dir".to_owned(),
                    data_directory.to_owned(),
                    "--owner-id".to_owned(),
                    owner_id.to_string(),
                ];
                if let Some(tenant_id) = plan.get("tenantId").and_then(Value::as_u64) {
                    args.push("--tenant-id".to_owned());
                    args.push(tenant_id.to_string());
                }
                for (field, flag) in [
                    ("searchProjectionDirectory", "--search-projection-dir"),
                    ("backupDirectory", "--backup-dir"),
                ] {
                    if let Some(value) = plan
                        .get(field)
                        .and_then(Value::as_str)
                        .filter(|value| !value.is_empty())
                    {
                        args.push(flag.to_owned());
                        args.push(value.to_owned());
                    }
                }
                let raw_pid = match spawn_prepublished(
                    binary,
                    &args,
                    &self.project,
                    &storage_env,
                    &log,
                    lease_fd,
                    reader_fd,
                    Some(reader_fd),
                    self.service_name(),
                    |pid| {
                        let mut record = Object::new();
                        record.insert("format".into(), json!(self.record_format()));
                        record.insert("host".into(), json!(procfs::hostname()));
                        record.insert("projectPath".into(), json!(self.project.to_string_lossy()));
                        for (key, value) in self.identity_fields() {
                            record.insert(key, value);
                        }
                        record.insert("serviceId".into(), json!(service_id));
                        record.insert("pid".into(), json!(pid));
                        record.insert("processStartTime".into(), json!(procfs::start_ticks(pid)));
                        record.insert("managerPid".into(), json!(me));
                        record.insert("managerStartTime".into(), json!(ticks));
                        record.insert(
                            "managerControl".into(),
                            json!({"fd": writer, "device": control_info.st_dev, "inode": control_info.st_ino}),
                        );
                        record.insert("implementation".into(), json!("rust"));
                        record.insert("plan".into(), plan.clone());
                        record.insert("state".into(), json!("starting"));
                        write_private_atomic(&self.state_path, &Value::Object(record)).map_err(
                            |error| {
                                ServiceError::Failed(format!(
                                    "{} record could not be published: {error}",
                                    self.service_name()
                                ))
                            },
                        )
                    },
                ) {
                    Ok(pid) => pid,
                    Err(error) => {
                        if self.record().str_of("serviceId") == service_id {
                            let _ = std::fs::remove_file(&self.state_path);
                        }
                        return Err(error);
                    }
                };
                *self.process.lock().unwrap() = Some(ManagedChild::Pid(raw_pid));
                let publish_ready = || {
                    let ready =
                        await_storage_ready(&log, NATIVE_SERVICE_PREPARATION_SECONDS, || {
                            Ok(self.try_reap_status())
                        })?;
                    let document = storage_connection_document(
                        &self.project,
                        plan,
                        &ready,
                        &token,
                        raw_pid as i64,
                        &service_id,
                    )?;
                    write_private_atomic(&self.connection_path(), &document).map_err(|error| {
                        ServiceError::Failed(format!(
                            "{} connection document could not be published: {error}",
                            self.service_name()
                        ))
                    })?;
                    let mut record = self.record();
                    record.insert("state".into(), json!("ready"));
                    record.insert(
                        "connectionFile".into(),
                        json!(self.connection_path().to_string_lossy()),
                    );
                    record.insert("port".into(), json!(ready.port));
                    write_private_atomic(&self.state_path, &Value::Object(record)).map_err(
                        |error| {
                            ServiceError::Failed(format!(
                                "{} ready record could not be published: {error}",
                                self.service_name()
                            ))
                        },
                    )
                };
                if let Err(error) = publish_ready() {
                    if let Some(mut child) = self.process.lock().unwrap().take() {
                        unsafe {
                            libc::kill(raw_pid, libc::SIGKILL);
                        }
                        child.wait_blocking();
                    }
                    let _ = std::fs::remove_file(self.connection_path());
                    let _ = std::fs::remove_file(&self.state_path);
                    return Err(error);
                }
                published = true;
                return Ok(self.result_path());
            }

            if let Some((binary, data_root, storage_config)) = rust_paths {
                let args = vec![
                    binary.to_string_lossy().into_owned(),
                    "serve".to_owned(),
                    "--storage-config".to_owned(),
                    storage_config.to_string_lossy().into_owned(),
                    "--data-root".to_owned(),
                    data_root.to_string_lossy().into_owned(),
                    "--state-file".to_owned(),
                    self.state_path.to_string_lossy().into_owned(),
                    "--service-id".to_owned(),
                    service_id.clone(),
                    "--manager-pid".to_owned(),
                    me.to_string(),
                    "--manager-start".to_owned(),
                    ticks.to_string(),
                    "--manager-fd".to_owned(),
                    reader_fd.to_string(),
                    "--lease-fd".to_owned(),
                    lease_fd.to_string(),
                ];
                let raw_pid = match spawn_prepublished(
                    &binary,
                    &args,
                    &self.project,
                    &env,
                    &log,
                    lease_fd,
                    reader_fd,
                    None,
                    self.service_name(),
                    |pid| {
                        let mut record = Object::new();
                        record.insert("format".into(), json!(self.record_format()));
                        record.insert("host".into(), json!(procfs::hostname()));
                        record.insert("projectPath".into(), json!(self.project.to_string_lossy()));
                        for (key, value) in self.identity_fields() {
                            record.insert(key, value);
                        }
                        record.insert("serviceId".into(), json!(service_id));
                        record.insert("pid".into(), json!(pid));
                        record.insert("processStartTime".into(), json!(procfs::start_ticks(pid)));
                        record.insert("managerPid".into(), json!(me));
                        record.insert("managerStartTime".into(), json!(ticks));
                        record.insert(
                            "managerControl".into(),
                            json!({"fd": writer, "device": control_info.st_dev, "inode": control_info.st_ino}),
                        );
                        record.insert("implementation".into(), json!("rust"));
                        record.insert("plan".into(), plan.clone());
                        record.insert("state".into(), json!("starting"));
                        write_private_atomic(&self.state_path, &Value::Object(record)).map_err(
                            |error| {
                                ServiceError::Failed(format!(
                                    "{} record could not be published: {error}",
                                    self.service_name()
                                ))
                            },
                        )
                    },
                ) {
                    Ok(pid) => pid,
                    Err(error) => {
                        if self.record().str_of("serviceId") == service_id {
                            let _ = std::fs::remove_file(&self.state_path);
                        }
                        return Err(error);
                    }
                };
                *self.process.lock().unwrap() = Some(ManagedChild::Pid(raw_pid));
                self.wait_for_rust_ready(raw_pid, &service_id)?;
                published = true;
                return Ok(self.result_path());
            }

            let output = OpenOptions::new()
                .create(true)
                .append(true)
                .mode(0o600)
                .open(&log)
                .map_err(|e| ServiceError::Failed(format!("cannot open {}: {e}", log.display())))?;
            let mut command = Command::new(self.launch_python(plan));
            command
                .args(["-m", self.host_module(), "--service-id", &service_id])
                .args([
                    "--manager-pid",
                    &me.to_string(),
                    "--manager-start",
                    &ticks.to_string(),
                ])
                .args([
                    "--manager-fd",
                    &reader_fd.to_string(),
                    "--lease-fd",
                    &lease_fd.to_string(),
                ])
                .args(["--state-file", &self.state_path.to_string_lossy()])
                .current_dir(&self.project)
                .env_clear()
                .envs(&env)
                .stdin(Stdio::null())
                .stdout(Stdio::from(
                    output
                        .try_clone()
                        .map_err(|e| ServiceError::Failed(e.to_string()))?,
                ))
                .stderr(Stdio::from(output));
            unsafe {
                command.pre_exec(move || {
                    libc::setsid();
                    clear_cloexec(lease_fd);
                    clear_cloexec(reader_fd);
                    Ok(())
                });
            }
            let child = command.spawn().map_err(|e| {
                ServiceError::Failed(format!("{} host spawn failed: {e}", self.service_name()))
            })?;
            let pid = child.id() as i64;
            let mut record = Object::new();
            record.insert("format".into(), json!(self.record_format()));
            record.insert("host".into(), json!(procfs::hostname()));
            record.insert("projectPath".into(), json!(self.project.to_string_lossy()));
            for (key, value) in self.identity_fields() {
                record.insert(key, value);
            }
            record.insert("serviceId".into(), json!(service_id));
            record.insert("pid".into(), json!(pid));
            record.insert("processStartTime".into(), json!(procfs::start_ticks(pid)));
            record.insert("managerPid".into(), json!(me));
            record.insert("managerStartTime".into(), json!(ticks));
            record.insert(
                "managerControl".into(),
                json!({"fd": writer, "device": control_info.st_dev, "inode": control_info.st_ino}),
            );
            record.insert("plan".into(), plan.clone());
            record.insert("state".into(), json!("starting"));
            *self.process.lock().unwrap() = Some(ManagedChild::Std(child));
            if let Err(error) = write_private_atomic(&self.state_path, &Value::Object(record)) {
                unsafe {
                    libc::kill(pid as i32, libc::SIGTERM);
                }
                if let Some(mut child) = self.process.lock().unwrap().take() {
                    let deadline = Deadline::after(10.0);
                    while !deadline.expired() && child.try_wait_exited().is_none() {
                        sleep(0.05);
                    }
                }
                return Err(ServiceError::Failed(format!(
                    "{} record could not be published: {error}",
                    self.service_name()
                )));
            }
            published = true;
            Ok(self.result_path())
        })();
        drop(lease);
        drop(reader);
        if !published {
            unsafe {
                libc::close(writer);
            }
        }
        result
    }

    fn wait_for_rust_ready(&self, pid: libc::pid_t, service_id: &str) -> Result<(), ServiceError> {
        let deadline = Deadline::after(NATIVE_SERVICE_PREPARATION_SECONDS);
        loop {
            let current = self.record();
            if current.str_of("serviceId") == service_id {
                match current.str_of("state") {
                    "ready" => return Ok(()),
                    "failed" => {
                        let detail = current.str_of("error");
                        let detail = if detail.is_empty() {
                            "execution host failed before readiness"
                        } else {
                            detail
                        };
                        self.reap_process();
                        return Err(ServiceError::Failed(format!(
                            "{} host failed to start: {detail}",
                            self.service_name()
                        )));
                    }
                    _ => {}
                }
            }
            if let Some(status) = self.try_reap_status() {
                let current = self.record();
                let detail = if current.str_of("serviceId") == service_id
                    && !current.str_of("error").is_empty()
                {
                    current.str_of("error").to_owned()
                } else {
                    format!("exited before readiness ({status})")
                };
                if current.str_of("serviceId") == service_id {
                    let _ = std::fs::remove_file(&self.state_path);
                }
                return Err(ServiceError::Failed(format!(
                    "{} host failed to start: {detail}",
                    self.service_name()
                )));
            }
            if deadline.expired() {
                unsafe {
                    libc::kill(pid, libc::SIGTERM);
                }
                let stop_deadline = Deadline::after(10.0);
                while !stop_deadline.expired() && self.try_reap_status().is_none() {
                    sleep(0.05);
                }
                if let Some(mut child) = self.process.lock().unwrap().take() {
                    unsafe {
                        libc::kill(pid, libc::SIGKILL);
                    }
                    child.wait_blocking();
                }
                if self.record().str_of("serviceId") == service_id {
                    let _ = std::fs::remove_file(&self.state_path);
                }
                return Err(ServiceError::Failed(format!(
                    "{} host did not become ready within {:.0}s",
                    self.service_name(),
                    NATIVE_SERVICE_PREPARATION_SECONDS
                )));
            }
            sleep(0.02);
        }
    }

    fn try_reap_status(&self) -> Option<String> {
        let mut guard = self.process.lock().unwrap();
        let status = guard.as_mut()?.try_wait_exited()?;
        *guard = None;
        Some(status)
    }

    fn has_live_child(&self) -> bool {
        self.process.lock().unwrap().is_some()
    }

    fn reap_process(&self) {
        let _ = self.try_reap_status();
    }

    /// Signal, join physical exit and release the lease of this manager's host.
    pub fn stop(&self, timeout: f64, retire_failed_close: bool) -> Result<String, ServiceError> {
        let record = self.record();
        let refusal = self.stop_refusal(&record);
        if !refusal.is_empty() {
            return Err(ServiceError::Failed(refusal));
        }
        let mut retired = String::new();
        let mut deadline = Deadline::after(timeout);
        if self.host_matches(&record) {
            let pid = record.i64_of("pid").unwrap_or(0) as i32;
            unsafe {
                libc::kill(pid, libc::SIGTERM);
            }
            while self.host_matches(&record) && !deadline.expired() {
                self.reap_process();
                sleep(0.05);
            }
            if self.host_matches(&record) {
                if !retire_failed_close {
                    return Err(ServiceError::Failed(format!(
                        "{} service has not finished draining",
                        self.service_name()
                    )));
                }
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                }
                retired = format!("did not stop within {timeout:.0}s; killed");
                deadline = Deadline::after(timeout);
                while self.host_matches(&record) && !deadline.expired() {
                    self.reap_process();
                    sleep(0.05);
                }
                if self.host_matches(&record) {
                    return Err(ServiceError::Draining(format!(
                        "{} service survived SIGKILL",
                        self.service_name()
                    )));
                }
            }
            let stopped = self.record();
            if retired.is_empty()
                && (stopped.get("serviceId") != record.get("serviceId")
                    || stopped.str_of("state") != "stopped")
            {
                let detail = match stopped.get("error") {
                    Some(error) if crate::json::truthy(Some(error)) => error
                        .as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| error.to_string()),
                    _ => "clean close was not confirmed".to_owned(),
                };
                let detail: String = detail.chars().take(300).collect();
                if !retire_failed_close || stopped.get("serviceId") != record.get("serviceId") {
                    return Err(ServiceError::Failed(format!(
                        "{} shutdown failed: {detail}",
                        self.service_name()
                    )));
                }
                retired = detail;
            }
            // Wait for the kernel to finish `exit_files()` + `exit_notify()` on
            // our signaled direct child so its own `lease_fd` is closed before
            // `acquire_released_lease` probes the flock.
            while self.has_live_child() && !deadline.expired() {
                self.reap_process();
                if !self.has_live_child() {
                    break;
                }
                sleep(0.01);
            }
        }
        self.reap_process();
        if self.lock_path.exists() {
            let lease = self.acquire_released_lease(retire_failed_close.then_some(deadline))?;
            if !record.is_empty() && self.record().get("serviceId") == record.get("serviceId") {
                self.record_exit(&record, deadline);
                close_manager_control(&record);
                let _ = std::fs::remove_file(&self.state_path);
            }
            drop(lease);
        }
        Ok(retired)
    }

    /// Publish the joined exit of the host's self-reported incarnation (`_record_exit`).
    fn record_exit(&self, record: &Object, deadline: Deadline) {
        let owner = record.obj_of("processOwner");
        let directory = record.str_of("exitEvidence");
        if owner.is_empty()
            || directory.is_empty()
            || owner.get("pid") != record.get("pid")
            || owner.str_of("started")
                != record
                    .get("processStartTime")
                    .map(|v| v.to_string())
                    .unwrap_or_default()
        {
            return;
        }
        let owner_value = Value::Object(owner);
        let directory_path = Path::new(directory);
        let error = loop {
            match process_owner::record_exit(&owner_value, directory_path) {
                Ok(_) => return,
                Err(RecordExitError::NotProved) if !deadline.expired() => sleep(0.05),
                Err(err) => break err.to_string(),
            }
        };
        crate::log::write(
            crate::log::Level::Warning,
            "serverctl_pkg.resident_service",
            &format!(
                "{} exit evidence for pid {} was not recorded: {error}",
                self.service_name(),
                record.get("pid").map(|v| v.to_string()).unwrap_or_default()
            ),
        );
    }

    fn acquire_released_lease(&self, deadline: Option<Deadline>) -> Result<File, ServiceError> {
        loop {
            match acquire_service_lock(&self.lock_path) {
                Ok(file) => return Ok(file),
                Err(ServiceError::Draining(message)) => {
                    if deadline.is_none_or(|deadline| deadline.expired()) {
                        return Err(ServiceError::Draining(message));
                    }
                }
                Err(error) => return Err(error),
            }
            sleep(0.05);
        }
    }

    /// Prepare this host's plan; `None` when another owner keeps the resource.
    pub fn prepare(&self, environment: &Env) -> Result<Option<Value>, String> {
        if self.kind == Kind::Storage
            && (!cfg!(target_os = "linux")
                || environment.contains_key("TOFU_STORAGE_CONNECTION_FILE")
                || !self
                    .project
                    .join("contracts/native_storage_connection_v2.json")
                    .is_file())
        {
            return Ok(None);
        }
        if self.kind == Kind::Storage {
            return prepare_rust_storage_plan(&self.project, environment);
        }
        if self.kind == Kind::Execution {
            let execution_env = self.process_environment(environment);
            if let ExecutionRuntime::Rust(binary) = resolve_execution_runtime(
                &self.project,
                self.source_root.as_deref(),
                &execution_env,
            )? {
                return prepare_rust_execution_plan(&self.project, &binary, &execution_env)
                    .map(Some);
            }
        }
        let scratch = std::env::temp_dir().join(format!(
            "tofu-manager-plan-{}-{}",
            std::process::id(),
            (crate::timing::now() * 1e6) as u64
        ));
        std::fs::DirBuilder::new()
            .recursive(true)
            .create(&scratch)
            .map_err(|error| error.to_string())?;
        let output_path = scratch.join("plan.json");
        let (python, environment, subject) = match self.kind {
            Kind::Storage => (
                self.python.clone(),
                environment.clone(),
                "Storage engine preparation",
            ),
            Kind::Execution => (
                self.preparation_python(),
                self.process_environment(environment),
                "Execution service preparation",
            ),
        };
        let result = child::run(Spec {
            argv: vec![
                python,
                "-m".into(),
                self.host_module().into(),
                "--plan".into(),
                "--plan-output".into(),
                output_path.to_string_lossy().into_owned(),
            ],
            cwd: &self.project,
            environment: &environment,
            timeout: NATIVE_SERVICE_PREPARATION_SECONDS,
            progress: None,
            termination_grace: 5.0,
            failure_subject: subject,
            stdin: None,
        })
        .and_then(|_| {
            let text = std::fs::read_to_string(&output_path).map_err(|e| e.to_string())?;
            serde_json::from_str::<Value>(&text).map_err(|e| e.to_string())
        });
        let _ = std::fs::remove_dir_all(&scratch);
        let plan = result?;
        Ok(match self.kind {
            Kind::Storage if !crate::json::truthy(Some(&plan)) => None,
            _ => Some(plan),
        })
    }

    /// This manager's ready storage host's own plan, or `None` when it cannot be kept.
    pub fn retained_plan(&self) -> Option<Value> {
        let record = self.record();
        let (me, _) = manager_identity();
        if record.str_of("state") != "ready"
            || !matches!(record.get("plan"), Some(Value::Object(_)))
            || !self.host_matches(&record)
            || record.i64_of("managerPid") != Some(me)
            || !process_matches(
                record.i64_of("managerPid"),
                record.i64_of("managerStartTime"),
            )
        {
            return None;
        }
        record.get("plan").cloned()
    }

    /// Start a candidate engine on a disposable authority before drain (`probe_generation`).
    ///
    /// Replaces the retired `scripts/check_tofudb_engine_drift.py`: the
    /// candidate must initialize an empty authority and publish the current
    /// `storage.ready` protocol. User data is never opened.
    pub fn probe_generation(&self, plan: Option<&Value>, environment: &Env) -> Result<(), String> {
        let serving = self.record().obj_of("plan");
        let Some(plan) = plan else { return Ok(()) };
        let binary = plan
            .get("binary")
            .and_then(Value::as_str)
            .filter(|binary| !binary.is_empty())
            .ok_or("storage plan has no candidate binary")?;
        if plan.get("binarySha256") == serving.get("binarySha256") {
            return Ok(());
        }
        let root = std::env::temp_dir().join(format!(
            "tofu-engine-probe-{}-{}",
            std::process::id(),
            new_service_id()
        ));
        let authority = root.join("authority");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&root)
            .map_err(|error| error.to_string())?;
        let result = (|| {
            let init = std::process::Command::new(binary)
                .args(["init", "--data-dir", authority.to_string_lossy().as_ref()])
                .env_clear()
                .envs(environment)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .output()
                .map_err(|error| format!("candidate engine init failed: {error}"))?;
            if !init.status.success() {
                return Err(format!(
                    "candidate engine init failed: {}",
                    String::from_utf8_lossy(&init.stderr).trim()
                ));
            }
            let log_path = root.join("serve.log");
            let log = OpenOptions::new()
                .create(true)
                .append(true)
                .mode(0o600)
                .open(&log_path)
                .map_err(|error| error.to_string())?;
            let token = format!("{}{}", new_service_id(), new_service_id());
            let mut child = std::process::Command::new(binary)
                .args([
                    "serve",
                    "--data-dir",
                    authority.to_string_lossy().as_ref(),
                    "--owner-id",
                    "1",
                ])
                .env_clear()
                .envs(environment)
                .env("TOFU_STORAGE_TOKEN", token)
                .stdin(Stdio::piped())
                .stdout(Stdio::from(
                    log.try_clone().map_err(|error| error.to_string())?,
                ))
                .stderr(Stdio::from(log))
                .spawn()
                .map_err(|error| format!("candidate engine did not start: {error}"))?;
            let readiness = await_storage_ready(&log_path, NATIVE_GENERATION_PROBE_SECONDS, || {
                child
                    .try_wait()
                    .map(|status| status.map(|status| status.to_string()))
                    .map_err(|error| {
                        ServiceError::Failed(format!("candidate engine wait failed: {error}"))
                    })
            })
            .map_err(|error| error.to_string());
            // The probe owns only disposable data. Reap even a candidate that
            // ignores graceful shutdown before removing its temporary authority.
            let _ = child.kill();
            let reaped = child
                .wait()
                .map_err(|error| format!("candidate engine could not be reaped: {error}"));
            readiness.and(reaped).map(|_| ())
        })();
        let _ = std::fs::remove_dir_all(&root);
        result
    }

    /// Whether the storage lease is this manager's own host's daemon (`owns_lease`).
    pub fn owns_lease(&self, lease: &Object) -> bool {
        if self.kind != Kind::Storage {
            return false;
        }
        let record = self.record();
        if !lease.truthy("held")
            || !lease.truthy("holderVerified")
            || lease.str_of("kind") != "storage_authority_sql"
            || !self.host_matches(&record)
        {
            return false;
        }
        let (me, _) = manager_identity();
        if record.i64_of("managerPid") != Some(me)
            || !process_matches(
                record.i64_of("managerPid"),
                record.i64_of("managerStartTime"),
            )
        {
            return false;
        }
        lease
            .i64_of("pid")
            .and_then(procfs::stat_fields)
            .and_then(|fields| fields[1].parse::<i64>().ok())
            == record.i64_of("pid")
    }

    /// `ExecutionService.readiness_error`: a live API is ready only with a ready executor.
    pub fn readiness_error(&self, record: &Object, recovery: &Object) -> String {
        if record.is_empty() || (record.str_of("state") == "ready" && self.host_matches(record)) {
            return String::new();
        }
        for candidate in [recovery.get("error"), record.get("error")] {
            if crate::json::truthy(candidate) {
                return candidate
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .unwrap_or_default();
            }
        }
        "execution service is not ready".to_owned()
    }

    /// Writer descriptors that must survive this manager's exec.
    pub fn exec_retained_descriptor(&self) -> Option<i32> {
        owned_control_descriptor(&self.record())
    }
}

/// Mark every inherited descriptor above stderr close-on-exec, so no child
/// inherits a descriptor it was not passed (Python's `close_fds=True`).
pub fn close_inherited_descriptors_on_exec() {
    let Ok(entries) = std::fs::read_dir("/proc/self/fd") else {
        return;
    };
    let descriptors: Vec<i32> = entries
        .flatten()
        .filter_map(|entry| entry.file_name().to_string_lossy().parse().ok())
        .filter(|fd| *fd > 2)
        .collect();
    for fd in descriptors {
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFD);
            if flags >= 0 {
                libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
            }
        }
    }
}

/// Keep `fd` open across this process's own exec (`/reload`).
pub fn retain_across_exec(fd: i32) {
    clear_cloexec(fd);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn temp_dir(label: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let id = SEQ.fetch_add(1, Ordering::SeqCst);
        let dir =
            std::env::temp_dir().join(format!("tofu-resident-{label}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_executable(path: &Path, body: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, body).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn explicit_env_selects_python_rust_or_fails_closed() {
        let root = temp_dir("explicit-env");
        let project = root.join("project");
        std::fs::create_dir_all(&project).unwrap();
        let bin = root.join("bin/tofu-engine");
        write_executable(&bin, "#!/bin/sh\nexit 0\n");

        let mut env = Env::new();
        env.insert(EXECUTION_ENGINE_BIN_ENV.into(), "python".into());
        assert_eq!(
            resolve_execution_runtime(&project, None, &env).unwrap(),
            ExecutionRuntime::Python
        );

        env.insert(
            EXECUTION_ENGINE_BIN_ENV.into(),
            bin.to_string_lossy().into_owned(),
        );
        assert_eq!(
            resolve_execution_runtime(&project, None, &env).unwrap(),
            ExecutionRuntime::Rust(std::fs::canonicalize(&bin).unwrap())
        );

        let non_exec = root.join("not-executable");
        std::fs::write(&non_exec, "not a binary").unwrap();
        env.insert(
            EXECUTION_ENGINE_BIN_ENV.into(),
            non_exec.to_string_lossy().into_owned(),
        );
        let err = resolve_execution_runtime(&project, None, &env).unwrap_err();
        assert!(err.contains(EXECUTION_ENGINE_BIN_ENV), "{err}");

        env.insert(
            EXECUTION_ENGINE_BIN_ENV.into(),
            root.join("missing-bin").to_string_lossy().into_owned(),
        );
        let err = resolve_execution_runtime(&project, None, &env).unwrap_err();
        assert!(err.contains(EXECUTION_ENGINE_BIN_ENV), "{err}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn auto_discovery_respects_fake_project_fixtures_and_discovers_real_checkouts() {
        let root = temp_dir("auto-discover");
        let source = root.join("source");
        let source_bin = source.join("packages/tofu-core-rs/target/release/tofu-engine");
        write_executable(&source_bin, "#!/bin/sh\nexit 0\n");

        // Fake project double (has serverctl_pkg/execution_host.py, no packages/tofu-core-rs/Cargo.toml)
        // must keep its Python double even when source_root has a compiled tofu-engine!
        let fake_project = root.join("fake-project");
        std::fs::create_dir_all(fake_project.join("serverctl_pkg")).unwrap();
        std::fs::write(
            fake_project.join("serverctl_pkg/execution_host.py"),
            "# double\n",
        )
        .unwrap();
        let mut env = Env::new();
        env.insert("PATH".into(), String::new());
        assert_eq!(
            resolve_execution_runtime(&fake_project, Some(&source), &env).unwrap(),
            ExecutionRuntime::Python
        );

        // Real Tofu checkout (has packages/tofu-core-rs/Cargo.toml) auto-discovers tofu-engine.
        let real_project = root.join("real-project");
        std::fs::create_dir_all(real_project.join("serverctl_pkg")).unwrap();
        std::fs::create_dir_all(real_project.join("packages/tofu-core-rs")).unwrap();
        std::fs::write(
            real_project.join("serverctl_pkg/execution_host.py"),
            "# real\n",
        )
        .unwrap();
        std::fs::write(
            real_project.join("packages/tofu-core-rs/Cargo.toml"),
            "[package]\n",
        )
        .unwrap();
        assert_eq!(
            resolve_execution_runtime(&real_project, Some(&source), &env).unwrap(),
            ExecutionRuntime::Rust(std::fs::canonicalize(&source_bin).unwrap())
        );

        // Project-local release binary takes precedence over source_root.
        let local_bin = real_project.join("packages/tofu-core-rs/target/release/tofu-engine");
        write_executable(&local_bin, "#!/bin/sh\nexit 0\n");
        assert_eq!(
            resolve_execution_runtime(&real_project, Some(&source), &env).unwrap(),
            ExecutionRuntime::Rust(std::fs::canonicalize(&local_bin).unwrap())
        );

        // Explicit sqlite backend keeps Python execution host when TOFU_CORE_RS_BIN is unset.
        let mut sqlite_env = env.clone();
        sqlite_env.insert("TOFU_PERSONAL_STORAGE_BACKEND".into(), "sqlite".into());
        assert_eq!(
            resolve_execution_runtime(&real_project, Some(&source), &sqlite_env).unwrap(),
            ExecutionRuntime::Python
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rust_engine_lifecycle_prepublishes_before_exec_and_stops_cleanly() {
        let root = temp_dir("rust-lifecycle");
        let project = root.join("project");
        std::fs::create_dir_all(project.join("data")).unwrap();
        std::fs::create_dir_all(project.join("logs")).unwrap();
        let storage_cfg = project.join("data/native-storage-connection.json");
        std::fs::write(
            &storage_cfg,
            json!({"host": "127.0.0.1", "port": 15432, "ownerId": 1, "token": "0123456789abcdef0123456789abcdef"}).to_string(),
        )
        .unwrap();

        // A fake `tofu-engine` binary that strictly enforces the real `tofu-engine serve`
        // contract: the prepublished state file MUST already exist on the very first read
        // (zero race!), managerControl pipe + flock lease MUST be inherited, SIGTERM writes
        // state="stopped", and pipe EOF unlinks state file.
        let fake_engine = root.join("tofu-engine");
        write_executable(
            &fake_engine,
            r#"#!/usr/bin/env python3
import fcntl, json, os, select, signal, stat, sys, threading
from pathlib import Path

assert sys.argv[1] == "serve", sys.argv
args = {}
i = 2
while i < len(sys.argv):
    args[sys.argv[i]] = sys.argv[i + 1]
    i += 2

state_path = Path(args["--state-file"])
service_id = args["--service-id"]
manager_fd = int(args["--manager-fd"])
lease_fd = int(args["--lease-fd"])

# Must be prepublished BEFORE execve with matching pid, serviceId, projectPath, managerControl!
record = json.loads(state_path.read_text(encoding="utf-8"))
assert record["format"] == "tofu.execution-service/v1", record
assert record["serviceId"] == service_id, record
assert record["pid"] == os.getpid(), record
assert record["managerPid"] == int(args["--manager-pid"]), record
assert record["managerStartTime"] == int(args["--manager-start"]), record

st = os.fstat(manager_fd)
assert stat.S_ISFIFO(st.st_mode)
assert st.st_dev == record["managerControl"]["device"]
assert st.st_ino == record["managerControl"]["inode"]
os.fstat(lease_fd)

record["implementation"] = "rust"
record["state"] = "ready"
record["error"] = ""
tmp = state_path.with_name(f".{state_path.name}.{os.getpid()}.tmp")
fd = os.open(tmp, os.O_CREAT | os.O_WRONLY | os.O_TRUNC, 0o600)
with os.fdopen(fd, "w", encoding="utf-8") as fh:
    json.dump(record, fh)
os.replace(tmp, state_path)

stopped = threading.Event()
signal.signal(signal.SIGTERM, lambda *_: stopped.set())
hit_eof = False
while not stopped.is_set():
    if select.select([manager_fd], [], [], 0.05)[0]:
        if not os.read(manager_fd, 64):
            hit_eof = True
            break

if not hit_eof:
    record["state"] = "stopped"
    record["error"] = ""
    fd = os.open(tmp, os.O_CREAT | os.O_WRONLY | os.O_TRUNC, 0o600)
    with os.fdopen(fd, "w", encoding="utf-8") as fh:
        json.dump(record, fh)
    os.replace(tmp, state_path)
else:
    state_path.unlink(missing_ok=True)
"#,
        );

        let mut env = Env::new();
        env.insert(
            EXECUTION_ENGINE_BIN_ENV.into(),
            fake_engine.to_string_lossy().into_owned(),
        );
        env.insert(
            "TOFU_STORAGE_CONNECTION_FILE".into(),
            storage_cfg.to_string_lossy().into_owned(),
        );
        if let Ok(path) = std::env::var("PATH") {
            env.insert("PATH".into(), path);
        }

        let service = ResidentService::new(Kind::Execution, &project, "python3");
        let plan = service.prepare(&env).unwrap().unwrap();
        assert_eq!(plan["implementation"], "rust");
        assert_eq!(plan["binarySha256"].as_str().unwrap().len(), 64);

        let result_path = service.ensure(&plan, &env).unwrap();
        assert_eq!(result_path, service.state_path.to_string_lossy());

        let record = service.record();
        assert_eq!(record.str_of("implementation"), "rust");
        assert_eq!(record.str_of("state"), "ready");
        assert!(service.host_matches(&record));
        assert!(!service.needs_replacement(Some(&plan), false));
        assert!(service.exec_retained_descriptor().is_some());

        // Second ensure with identical plan reuses the running process!
        let pid_before = record.i64_of("pid").unwrap();
        service.ensure(&plan, &env).unwrap();
        assert_eq!(service.record().i64_of("pid").unwrap(), pid_before);

        // Clean SIGTERM stop confirms state="stopped", releases lease, and removes state file.
        let retired = service.stop(10.0, false).unwrap();
        assert!(retired.is_empty(), "expected clean stop, got: {retired}");
        assert!(service.record().is_empty());
        assert!(!procfs::pid_is_alive(pid_before));

        let _ = std::fs::remove_dir_all(&root);
    }
    #[test]
    fn storage_plan_targets_the_managed_engine_and_private_paths() {
        let root = temp_dir("storage-plan");
        let project = root.join("project");
        std::fs::create_dir_all(project.join("data/tofudb-authority")).unwrap();
        let engine = project.join("packages/tofu-db/target/release/tofu-db");
        write_executable(&engine, "#!/bin/sh\nexit 0\n");

        let mut env = Env::new();
        env.insert("TOFU_PERSONAL_STORAGE_BACKEND".into(), "tofudb".into());
        env.insert("TOFU_DATA_LAYOUT".into(), "intree".into());
        env.insert("TOFUDB_OWNER_ID".into(), "7".into());
        env.insert("TOFUDB_TENANT_ID".into(), "3".into());

        let plan = prepare_rust_storage_plan(&project, &env).unwrap().unwrap();
        assert_eq!(plan["implementation"], "rust");
        assert_eq!(plan["ownerId"], 7);
        assert_eq!(plan["tenantId"], 3);
        assert_eq!(plan["binarySha256"].as_str().unwrap().len(), 64);
        assert_eq!(
            plan["dataDirectory"].as_str().unwrap(),
            project.join("data/tofudb-authority").to_string_lossy()
        );
        assert!(std::path::Path::new(plan["searchProjectionDirectory"].as_str().unwrap()).is_dir());
        assert!(std::path::Path::new(plan["backupDirectory"].as_str().unwrap()).is_dir());
        assert!(plan["storageConfig"]
            .as_str()
            .unwrap()
            .ends_with("data/native-storage-connection.json"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn storage_connection_document_carries_the_private_attachment() {
        let root = temp_dir("storage-connection");
        let project = root.join("project");
        std::fs::create_dir_all(&project).unwrap();
        let engine = project.join("tofu-db");
        write_executable(&engine, "#!/bin/sh\nexit 0\n");
        let digest = sha256_file(&engine).unwrap();
        let plan = json!({
            "binary": engine.to_string_lossy(),
            "binarySha256": digest,
            "dataDirectory": project.join("data/tofudb-authority").to_string_lossy(),
            "searchProjectionDirectory": project.join("data/projections").to_string_lossy(),
            "ownerId": 1,
            "tenantId": null,
        });
        let ready = StorageReady::from_record(&json!({
            "protocol": 2, "backend": "tofudb", "port": 41234,
        }))
        .unwrap();
        let pid = std::process::id() as i64;
        let document = storage_connection_document(
            &project,
            &plan,
            &ready,
            "a".repeat(64).as_str(),
            pid,
            "service",
        )
        .unwrap();
        assert_eq!(document["format"], "tofu.storage-connection/v2");
        assert_eq!(document["protocol"], 2);
        assert_eq!(document["backend"], "tofudb");
        assert_eq!(document["port"], 41234);
        assert_eq!(document["pid"], pid);
        assert_eq!(document["serviceId"], "service");
        assert_eq!(document["projectPath"], project.to_string_lossy().as_ref());
        assert!(document["tenantId"].is_null());
        assert!(document["processStartTime"].as_i64().unwrap() > 0);

        let _ = std::fs::remove_dir_all(&root);
    }
    #[test]
    fn probe_generation_accepts_a_candidate_that_serves_the_protocol() {
        let root = temp_dir("engine-probe");
        let project = root.join("project");
        std::fs::create_dir_all(&project).unwrap();
        let engine = root.join("tofu-db");
        write_executable(
            &engine,
            concat!(
                "#!/bin/sh\nif [ \"$1\" = init ]; then exit 0; fi\n",
                "echo '{ \"type\": \"storage.ready\", \"protocol\": 2, \"backend\": \"tofudb\", \"port\": 12345 }'\n",
                "echo '{\"nested\":{\"type\":\"storage.ready\"}}'\n",
                "exec /bin/cat >/dev/null\n"
            ),
        );
        let service = ResidentService::new(Kind::Storage, &project, "python3");
        let plan = json!({
            "binary": engine.to_string_lossy(),
            "binarySha256": "a".repeat(64),
        });
        service
            .probe_generation(Some(&plan), &Env::new())
            .expect("candidate should pass the protocol probe");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn probe_and_managed_start_reject_a_ready_record_without_a_listening_port() {
        let root = temp_dir("engine-probe-invalid-port");
        let project = root.join("project");
        std::fs::create_dir_all(&project).unwrap();
        let engine = root.join("tofu-db");
        write_executable(
            &engine,
            concat!(
                "#!/bin/sh\nif [ \"$1\" = init ]; then exit 0; fi\n",
                "echo '{\"type\":\"storage.ready\",\"protocol\":2,\"backend\":\"tofudb\",\"port\":0}'\n",
                "exec /bin/cat >/dev/null\n"
            ),
        );
        let service = ResidentService::new(Kind::Storage, &project, "python3");
        let plan = json!({
            "implementation": "rust",
            "binary": engine.to_string_lossy(),
            "binarySha256": "a".repeat(64),
            "dataDirectory": project.join("authority"),
        });
        let environment = Env::new();
        let probe = service.probe_generation(Some(&plan), &environment);
        let launch = service.ensure(&plan, &environment);
        assert!(!service.connection_path().exists());
        assert!(!service.state_path.exists());
        assert!(!service.has_live_child());
        let _ = std::fs::remove_dir_all(&root);
        for error in [probe.unwrap_err(), launch.unwrap_err().to_string()] {
            assert!(error.contains("storage.ready has no valid port"), "{error}");
        }
    }
}
