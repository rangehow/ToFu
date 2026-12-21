//! Manager ownership of native storage and execution hosts.
//!
//! One process lease retained across API restarts and manager exec. This
//! owner alone publishes PID evidence, signals and proves physical drain:
//! the host inherits a private lease (flock) and the reader of a pipe whose
//! writer only this manager keeps, so manager death is the host's EOF.
//! Policies (storage, execution) supply identity, launch and preparation.

use crate::datapaths;
use crate::envpolicy::Env;
use crate::flock::FlockLease;
use crate::json::{read_object, write_private_atomic, Object, ObjectExt};
use crate::log_retention::LOG_FILE_MODE;
use crate::process_owner::{self, RecordExitError};
use crate::procfs;
use crate::timing::{sleep, Deadline};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
#[cfg(unix)]
use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek};
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
#[cfg(unix)]
use std::os::unix::io::{AsRawFd, FromRawFd};
#[cfg(unix)]
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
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

#[cfg(unix)]
struct ManagedChild(libc::pid_t);

#[cfg(unix)]
impl ManagedChild {
    fn poll_exit(&mut self) -> std::io::Result<Option<ExitStatus>> {
        let mut status = 0;
        let rc = unsafe { libc::waitpid(self.0, &mut status, libc::WNOHANG) };
        if rc > 0 {
            return Ok(Some(ExitStatus::from_raw(status)));
        }
        if rc < 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::EINTR) {
                return Err(error);
            }
        }
        Ok(None)
    }

    fn try_wait_exited(&mut self) -> Option<String> {
        match self.poll_exit() {
            Ok(status) => status.map(|status| status.to_string()),
            Err(error) if error.raw_os_error() == Some(libc::ECHILD) => {
                Some("already reaped".into())
            }
            Err(error) => Some(error.to_string()),
        }
    }

    fn wait_blocking(self) {
        let mut status: libc::c_int = 0;
        loop {
            let rc = unsafe { libc::waitpid(self.0, &mut status, 0) };
            if rc >= 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                break;
            }
        }
    }
}

#[cfg(windows)]
struct ManagedChild {
    child: std::process::Child,
    control_stdin: Option<std::process::ChildStdin>,
    _lease: Option<FlockLease>,
}

#[cfg(windows)]
impl ManagedChild {
    fn pid(&self) -> i64 {
        self.child.id() as i64
    }

    fn close_control(&mut self) {
        self.control_stdin = None;
    }

    fn poll_exit(&mut self) -> std::io::Result<Option<ExitStatus>> {
        self.child.try_wait()
    }

    fn try_wait_exited(&mut self) -> Option<String> {
        match self.poll_exit() {
            Ok(status) => status.map(|status| status.to_string()),
            Err(error) => Some(error.to_string()),
        }
    }

    fn kill_and_wait(mut self) {
        self.control_stdin = None;
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(unix)]
struct RawFdGuard(i32);

#[cfg(unix)]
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

#[cfg(unix)]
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
    pub data_dir: PathBuf,
    pub logs_dir: PathBuf,
    pub source_root: Option<PathBuf>,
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
#[cfg(unix)]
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

#[cfg(not(unix))]
pub fn manager_control_matches(_record: &Object, _descriptor: i64, _write: bool) -> bool {
    false
}

fn manager_identity() -> (i64, Option<i64>) {
    let me = std::process::id() as i64;
    (me, procfs::start_ticks(me))
}

/// Only this manager may close the exact writer it published, including after exec.
#[cfg(unix)]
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

#[cfg(not(unix))]
pub fn close_manager_control(_record: &Object) {}

/// The writer descriptor this manager published, if it still holds it.
#[cfg(unix)]
pub fn owned_control_descriptor(record: &Object) -> Option<i32> {
    let (me, _) = manager_identity();
    if record.i64_of("managerPid") != Some(me) {
        return None;
    }
    let descriptor = record.obj_of("managerControl").i64_of("fd")?;
    manager_control_matches(record, descriptor, true).then_some(descriptor as i32)
}

#[cfg(not(unix))]
pub fn owned_control_descriptor(_record: &Object) -> Option<i32> {
    None
}

fn host_matches_kind(record: &Object, allow_rust_engine: bool, allow_rust_storage: bool) -> bool {
    if !procfs::same_host(record.str_of("host"), &procfs::hostname()) {
        return false;
    }
    let Some(pid) = record.i64_of("pid").filter(|&pid| pid > 0) else {
        return false;
    };
    if !process_matches(Some(pid), record.i64_of("processStartTime")) {
        return false;
    }
    #[cfg(unix)]
    {
        let Some(args) = procfs::cmdline_args(pid) else {
            return false;
        };
        let service_match = args.windows(2).any(|pair| {
            pair[0].as_slice() == b"--service-id"
                && pair[1].as_slice() == record.str_of("serviceId").as_bytes()
        });
        let rust_engine_match = allow_rust_engine
            && args.iter().skip(1).any(|arg| arg.as_slice() == b"serve")
            && args.iter().any(|arg| arg.as_slice() == b"--state-file");
        let rust_storage_match = allow_rust_storage
            && record.str_of("implementation") == "rust"
            && args.iter().skip(1).any(|arg| arg.as_slice() == b"serve")
            && storage_invocation_matches(&args, &record.obj_of("plan"))
            && args.first().map(|arg| arg.as_slice())
                == Some(record.obj_of("plan").str_of("binary").as_bytes());
        (rust_engine_match && service_match) || rust_storage_match
    }
    #[cfg(windows)]
    {
        if !allow_rust_engine && !allow_rust_storage {
            return false;
        }
        let expected_bin = record.obj_of("plan").str_of("binary").to_owned();
        if expected_bin.is_empty() {
            return false;
        }
        let Some(actual_exe) = procfs::executable_path(pid) else {
            return false;
        };
        let actual = crate::win32::canonical_path(&actual_exe)
            .to_string_lossy()
            .to_ascii_lowercase();
        let expected = crate::win32::canonical_path(Path::new(&expected_bin))
            .to_string_lossy()
            .to_ascii_lowercase();
        actual == expected
    }
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        if !meta.is_file() || (meta.permissions().mode() & 0o111 == 0) {
            return false;
        }
        CString::new(path.as_os_str().as_bytes())
            .map(|cpath| unsafe { libc::access(cpath.as_ptr(), libc::X_OK) } == 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        meta.is_file()
    }
}

fn canonical_executable(path: &Path) -> Option<PathBuf> {
    if !is_executable_file(path) {
        return None;
    }
    Some(crate::win32::canonical_path(path))
}

/// Native executables (ELF on Linux, PE `MZ` on Windows, Mach-O on macOS) can
/// be proven against the running process image; shell wrappers in fixtures
/// cannot and are left to their own readiness handshake.
fn is_native_executable(path: &Path) -> bool {
    use std::io::Read;
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let mut magic = [0u8; 4];
    if file.read_exact(&mut magic).is_err() {
        return false;
    }
    if cfg!(windows) {
        magic[0] == b'M' && magic[1] == b'Z'
    } else if cfg!(target_os = "macos") {
        matches!(
            magic,
            [0xfe, 0xed, 0xfa, 0xcf]
                | [0xcf, 0xfa, 0xed, 0xfe]
                | [0xca, 0xfe, 0xba, 0xbe]
                | [0xfe, 0xed, 0xfa, 0xce]
                | [0xce, 0xfa, 0xed, 0xfe]
        )
    } else {
        magic == *b"\x7fELF"
    }
}

#[cfg(unix)]
fn storage_invocation_matches(args: &[Vec<u8>], plan: &Object) -> bool {
    if plan.str_of("backend") != "sqlite" {
        return args.iter().any(|arg| arg.as_slice() == b"--data-dir");
    }
    let Some(root) = Path::new(plan.str_of("dataDirectory")).parent() else {
        return false;
    };
    args.windows(2)
        .any(|pair| pair[0] == b"--root" && pair[1] == root.as_os_str().as_bytes())
        && args
            .windows(2)
            .any(|pair| pair[0] == b"--backend" && pair[1] == b"sqlite")
}

pub fn resolve_sql_authority(project: &Path, environment: &Env) -> Result<PathBuf, String> {
    let name = crate::win32::exe_name("tofu-sql-authority");
    if let Some(raw) = environment
        .get("TOFU_SQL_AUTHORITY_BIN")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
    {
        let candidate = Path::new(raw);
        let resolved = if candidate.is_absolute() {
            candidate.to_path_buf()
        } else {
            project.join(candidate)
        };
        return canonical_executable(&resolved)
            .ok_or_else(|| format!("TOFU_SQL_AUTHORITY_BIN is not an executable file: {raw}"));
    }
    let local = [
        project.join("current").join("bin").join(&name),
        project.join("bin").join(&name),
        project.join("target").join("release").join(&name),
        project.join("target").join("debug").join(&name),
    ];
    let sibling = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join(&name)));
    let path = environment
        .get("PATH")
        .cloned()
        .or_else(|| std::env::var("PATH").ok())
        .unwrap_or_default();
    local
        .into_iter()
        .chain(sibling)
        .chain(std::env::split_paths(&path).map(|dir| dir.join(&name)))
        .find_map(|candidate| canonical_executable(&candidate))
        .ok_or_else(|| format!("Native SQLite Sidecar '{name}' not found; run make build-native."))
}

/// Find the native execution binary using the explicit override, checkout
/// outputs, the manager's sibling binaries, the source root, then PATH.
/// The execution binary uses the selected authority's connection document.
pub fn resolve_execution_runtime(
    project: &Path,
    source_root: Option<&Path>,
    environment: &Env,
) -> Result<PathBuf, String> {
    let name = crate::win32::exe_name("tofu-engine");
    if let Some(raw) = environment
        .get(EXECUTION_ENGINE_BIN_ENV)
        .map(|v| v.trim())
        .filter(|v| !v.is_empty())
    {
        let candidate = Path::new(raw);
        let resolved = if candidate.is_absolute() {
            candidate.to_path_buf()
        } else {
            project.join(candidate)
        };
        return canonical_executable(&resolved)
            .ok_or_else(|| format!("{EXECUTION_ENGINE_BIN_ENV} is not an executable file: {raw}"));
    }

    for candidate in [
        project.join("current").join("bin").join(&name),
        project.join("bin").join(&name),
        project.join("target").join("release").join(&name),
        project.join("target").join("debug").join(&name),
    ] {
        if let Some(bin) = canonical_executable(&candidate) {
            return Ok(bin);
        }
    }

    let mut external_candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            external_candidates.push(dir.join(&name));
        }
    }
    if let Some(root) = source_root {
        external_candidates.extend([
            root.join("target").join("release").join(&name),
            root.join("target").join("debug").join(&name),
        ]);
    }
    for candidate in external_candidates {
        if let Some(bin) = canonical_executable(&candidate) {
            return Ok(bin);
        }
    }

    let path_var = environment
        .get("PATH")
        .cloned()
        .or_else(|| std::env::var("PATH").ok())
        .unwrap_or_default();
    for entry in std::env::split_paths(&path_var) {
        if let Some(bin) = canonical_executable(&entry.join(&name)) {
            return Ok(bin);
        }
    }

    Err(format!(
        "Native execution binary '{name}' not found. Build it with cargo build --release -p tofu-core-rs --bin tofu-engine or set {EXECUTION_ENGINE_BIN_ENV} to its path."
    ))
}

#[cfg(all(test, unix))]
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
    Ok(hex::encode(hasher.finalize()))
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
    // The generation digest and source revision describe the build that
    // produced the selected binary; the binary's own SHA-256 already tells the
    // resident plan whether it changed. Keeping the revision out of the
    // configuration digest avoids replacing an unchanged engine on every
    // application-only commit.
    automatic.insert(crate::runtime_binaries::GENERATION_ENV);
    automatic.insert(crate::runtime_binaries::SOURCE_REVISION_ENV);
    automatic.insert(crate::runtime_binaries::ENGINE_SOURCE_ROOT_ENV);
    let filtered: Object = environment
        .iter()
        .filter(|(key, _)| !automatic.contains(key.as_str()))
        .map(|(key, value)| (key.clone(), Value::String(value.clone())))
        .collect();
    let encoded = crate::json::python_compact_sorted(&Value::Object(filtered));
    hex::encode(Sha256::digest(encoded.as_bytes()))
}

fn prepare_rust_execution_plan(
    project: &Path,
    binary: &Path,
    environment: &Env,
) -> Result<Value, String> {
    let binary_sha256 = crate::fingerprint::cached_binary_sha256(project, binary)?;
    let data_root = datapaths::runtime_base(project, environment).join("data");
    let storage_config = crate::resource_policy::configured_storage_connection(environment)
        .map(|path| project.join(path))
        .unwrap_or_else(|| data_root.join("native-storage-connection.json"));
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

fn checked_tofudb_authority(data_root: &Path) -> Result<PathBuf, String> {
    use crate::native_engine::{inspect_tofudb_authority, TofuDbAuthorityState};

    let authority = data_root.join("tofudb-authority");
    match inspect_tofudb_authority(&authority)? {
        TofuDbAuthorityState::Initialized => Ok(authority),
        TofuDbAuthorityState::Missing => Err(format!(
            "native storage authority is missing: {}; initialize it with `tofu-db init --data-dir <path>`",
            authority.display()
        )),
        TofuDbAuthorityState::Empty => Err(format!(
            "native storage CONTROL file is missing: {}",
            authority.join("CONTROL").display()
        )),
    }
}

/// Prepare the selected authority. The manager owns the private connection
/// document, lifecycle control pipe and process supervision.
fn prepare_rust_storage_plan(project: &Path, environment: &Env) -> Result<Option<Value>, String> {
    let backend = crate::resource_policy::deployment_storage_backend(project, environment)?;
    if !matches!(backend.as_str(), "tofudb" | "sqlite") {
        return Ok(None);
    }
    let project = crate::win32::canonical_path(project);
    let data_root = datapaths::runtime_base(&project, environment).join("data");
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
    let storage_config = data_root.join("native-storage-connection.json");
    if backend == "sqlite" {
        let binary = resolve_sql_authority(&project, environment)?;
        return Ok(Some(json!({
            "format": crate::execution_plan::PLAN_FORMAT,
            "implementation": "rust",
            "backend": backend,
            "binary": binary,
            "binarySha256": crate::fingerprint::cached_binary_sha256(&project, &binary)?,
            "dataRoot": data_root,
            "dataDirectory": data_root,
            "storageConfig": storage_config,
            "ownerId": owner_id,
            "configurationSha256": configuration_sha256(environment),
        })));
    }
    let data_directory = checked_tofudb_authority(&data_root)?;
    let projection = data_root.join("projections").join("tofudb-search");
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
    let binary_sha256 = crate::fingerprint::cached_binary_sha256(&project, &binary)?;
    crate::native_engine::verify_engine_pin(&binary, environment, &binary_sha256)?;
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
    let mut plan = json!({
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
    });
    if binary.starts_with(crate::native_engine::managed_engine_root(&project)) {
        let staged =
            crate::runtime_binaries::stage_storage_binary(&project, &binary, &binary_sha256)?;
        plan["deploymentBinary"] = json!(binary);
        plan["binary"] = json!(staged);
    }
    Ok(Some(plan))
}

/// The final admission check and the actual launch both validate the same
/// image. A retained host needs no executable until it is replaced.
pub(crate) fn verify_storage_binary(plan: &Value) -> Result<(), String> {
    if storage_backend(plan) == "sqlite" {
        return Ok(());
    }
    let binary = Path::new(plan["binary"].as_str().unwrap_or_default());
    let expected = plan["binarySha256"]
        .as_str()
        .filter(|sha| crate::certification::is_sha256(sha))
        .ok_or("Storage plan has no valid SHA-256")?;
    if !is_executable_file(binary)
        || crate::win32::canonical_path(binary) != binary
        || crate::certification::sha256_file(binary).ok().as_deref() != Some(expected)
    {
        return Err(format!(
            "Prepared storage engine changed: {}",
            binary.display()
        ));
    }
    Ok(())
}

struct StorageReady {
    port: u16,
    unix_socket: Option<String>,
    native_fastpath: Value,
}

fn storage_backend(plan: &Value) -> &str {
    plan["backend"].as_str().unwrap_or("tofudb")
}

fn storage_protocol(backend: &str) -> Value {
    if backend == "sqlite" {
        json!("storage.v1")
    } else {
        json!(2)
    }
}

fn storage_arguments(binary: &Path, plan: &Value) -> Result<Vec<String>, ServiceError> {
    let mut args = vec![binary.to_string_lossy().into_owned(), "serve".into()];
    let directory = plan["dataDirectory"]
        .as_str()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| ServiceError::Failed("storage plan has no dataDirectory".into()))?;
    match storage_backend(plan) {
        "sqlite" => {
            let root = Path::new(directory).parent().ok_or_else(|| {
                ServiceError::Failed("SQLite authority has no runtime root".into())
            })?;
            args.extend([
                "--root".into(),
                root.to_string_lossy().into_owned(),
                "--backend".into(),
                "sqlite".into(),
            ]);
            return Ok(args);
        }
        "tofudb" => {}
        _ => {
            return Err(ServiceError::Failed(
                "Unknown managed storage backend".into(),
            ))
        }
    }
    let owner = plan["ownerId"].as_u64().unwrap_or(1);
    args.extend([
        "--data-dir".into(),
        directory.to_owned(),
        "--owner-id".into(),
        owner.to_string(),
    ]);
    if let Some(tenant) = plan["tenantId"].as_u64() {
        args.extend(["--tenant-id".into(), tenant.to_string()]);
    }
    for (field, flag) in [
        ("searchProjectionDirectory", "--search-projection-dir"),
        ("backupDirectory", "--backup-dir"),
    ] {
        if let Some(value) = plan[field].as_str().filter(|value| !value.is_empty()) {
            args.extend([flag.to_owned(), value.to_owned()]);
        }
    }
    Ok(args)
}

impl StorageReady {
    fn from_record(record: &Value, backend: &str) -> Result<Self, ServiceError> {
        if !matches!(backend, "tofudb" | "sqlite")
            || record["protocol"] != storage_protocol(backend)
            || record["backend"] != backend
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
            unix_socket: record
                .get("unixSocket")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            native_fastpath: record["nativeFastpath"].clone(),
        })
    }
}

/// Byte position where the next storage process's log output begins. The log
/// is append-retained across restarts, so readiness must only accept a record
/// published after the current process spawned; a previous boot's
/// `storage.ready` would otherwise pass immediately while authority open and
/// trash migration are still running.
fn storage_log_offset(log: &Path) -> u64 {
    std::fs::metadata(log).map(|meta| meta.len()).unwrap_or(0)
}

fn read_storage_log_since(log: &Path, from_offset: u64) -> Option<String> {
    let mut file = File::open(log).ok()?;
    let len = file.metadata().ok()?.len();
    let start = if len < from_offset { 0 } else { from_offset };
    file.seek(std::io::SeekFrom::Start(start)).ok()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// Wait for the same structured readiness record during probe and live startup.
fn await_storage_ready(
    log: &Path,
    backend: &str,
    timeout: f64,
    from_offset: u64,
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
        if let Some(text) = read_storage_log_since(log, from_offset) {
            if let Some(record) = text
                .lines()
                .rev()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .find(|record| record.get("type").and_then(Value::as_str) == Some("storage.ready"))
            {
                return StorageReady::from_record(&record, backend);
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

/// One private attachment document for the authority this manager owns.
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
    let backend = storage_backend(plan);
    let mut document = json!({
        "protocol": storage_protocol(backend),
        "backend": backend,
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
    });
    if backend == "tofudb" {
        document["format"] = json!("tofu.storage-connection/v2");
        if let Some(ref sock) = ready.unix_socket {
            document["unixSocket"] = json!(sock);
        }
    }
    Ok(document)
}

fn wait_for_storage_config(project: &Path, storage_config: &Path) -> Result<(), ServiceError> {
    let managed_state = storage_config
        .file_name()
        .is_some_and(|name| name == "native-storage-connection.json")
        .then(|| {
            storage_config
                .parent()
                .unwrap_or(project)
                .join("native-storage-service.json")
        });
    let project_str = project.to_string_lossy();
    let deadline = Deadline::after(NATIVE_SERVICE_PREPARATION_SECONDS);
    loop {
        let storage_record = managed_state
            .as_ref()
            .map(|path| read_record_file(path, "tofu.native-storage-service/v1"))
            .unwrap_or_default();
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

/// Open a resident-service log file without following symlinks or blocking on
/// FIFOs, enforcing mode `0600` on Unix and truncating only after verifying the
/// opened descriptor is a regular file.
fn open_log_file_nofollow(path: &Path, truncate: bool) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).write(true);
    if !truncate {
        options.append(true);
    }
    #[cfg(unix)]
    options
        .mode(LOG_FILE_MODE)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
    #[cfg(not(unix))]
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("log target is not a regular file: {}", path.display()),
            ));
        }
    }
    let file = options.open(path)?;
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("log target is not a regular file: {}", path.display()),
        ));
    }
    #[cfg(unix)]
    if (meta.mode() & 0o7777) != LOG_FILE_MODE {
        file.set_permissions(std::fs::Permissions::from_mode(LOG_FILE_MODE))?;
    }
    if truncate {
        file.set_len(0)?;
    }
    Ok(file)
}

/// Source tag for lines relayed from the execution engine into
/// `server-console.log`.
pub(crate) const CONSOLE_SOURCE_ENGINE: &str = "tofu-engine";
/// Source tag for lines relayed from the serving worker into
/// `server-console.log`.
pub(crate) const CONSOLE_SOURCE_WORKER: &str = "tofu-server";

fn is_ascii_digits(bytes: &[u8]) -> bool {
    !bytes.is_empty() && bytes.iter().all(u8::is_ascii_digit)
}

/// True when a line already carries the manager's full prefix
/// `YYYY-MM-DD HH:MM:SS,mmm LEVEL [source] `, so relay never stamps it twice.
/// Only the prefix shape is checked; the payload stays verbatim.
pub(crate) fn has_manager_prefix(line: &[u8]) -> bool {
    if line.len() < 26 {
        return false;
    }
    if !(is_ascii_digits(&line[0..4])
        && line[4] == b'-'
        && is_ascii_digits(&line[5..7])
        && line[7] == b'-'
        && is_ascii_digits(&line[8..10])
        && line[10] == b' '
        && is_ascii_digits(&line[11..13])
        && line[13] == b':'
        && is_ascii_digits(&line[14..16])
        && line[16] == b':'
        && is_ascii_digits(&line[17..19])
        && line[19] == b','
        && is_ascii_digits(&line[20..23])
        && line[23] == b' ')
    {
        return false;
    }
    let mut cursor = 24;
    let level_start = cursor;
    while cursor < line.len() && line[cursor].is_ascii_uppercase() {
        cursor += 1;
    }
    if cursor == level_start || cursor >= line.len() || line[cursor] != b' ' {
        return false;
    }
    cursor += 1;
    if cursor >= line.len() || line[cursor] != b'[' {
        return false;
    }
    let Some(close) = line[cursor + 1..].iter().position(|&b| b == b']') else {
        return false;
    };
    let after = cursor + 1 + close + 1;
    after < line.len() && line[after] == b' '
}

/// The single owner seam rendering one relayed console line: a line already
/// carrying the full manager prefix passes through untouched; every other line
/// gets `YYYY-MM-DD HH:MM:SS,mmm INFO [source] ` with its payload preserved
/// byte-for-byte.
pub(crate) fn prefix_console_line(line: &[u8], epoch: f64, source: &str) -> Vec<u8> {
    if has_manager_prefix(line) {
        return line.to_vec();
    }
    let mut out = format!(
        "{} {} [{}] ",
        crate::log::asctime(epoch),
        crate::log::Level::Info.name(),
        source
    )
    .into_bytes();
    out.extend_from_slice(line);
    out
}

/// Drain one relayed child stream line by line into `log_path`, prefixing each
/// line through [`prefix_console_line`] and appending under the managed log
/// lock. A write failure is logged and the pipe keeps draining so the child
/// never blocks on a full pipe.
pub(crate) fn relay_console_reader<R: Read>(
    reader: R,
    log_path: &Path,
    source: &str,
) -> std::io::Result<()> {
    let mut reader = BufReader::new(reader);
    let mut line = Vec::new();
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            return Ok(());
        }
        let out = prefix_console_line(&line, crate::timing::now(), source);
        if let Err(error) = crate::log_retention::append_bytes_locked(log_path, &out, LOG_FILE_MODE)
        {
            crate::mlog!(
                Warning,
                "console relay source={source} could not append to {}: {error}",
                log_path.display()
            );
        }
    }
}

/// Start the detached relay thread for one piped child stream.
pub(crate) fn console_relay_failure_line(
    log_path: &Path,
    source: &str,
    stage: &str,
    error: &std::io::Error,
) -> String {
    format!(
        "console relay source={source} stage={stage} path={} error={error}",
        log_path.display()
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConsoleRelayEntry {
    pub fd: i32,
    pub log_path: PathBuf,
    pub source: String,
}

pub const INHERITED_CONSOLE_RELAYS_ENV: &str = "TOFU_MANAGER_INHERITED_CONSOLE_RELAYS";

#[cfg(unix)]
static CONSOLE_RELAY_REGISTRY: Mutex<Vec<ConsoleRelayEntry>> = Mutex::new(Vec::new());

#[cfg(unix)]
fn register_console_relay(entry: ConsoleRelayEntry) {
    let mut registry = CONSOLE_RELAY_REGISTRY
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    registry.retain(|existing| existing.fd != entry.fd);
    registry.push(entry);
}

#[cfg(unix)]
fn deregister_console_relay(fd: i32) {
    let mut registry = CONSOLE_RELAY_REGISTRY
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    registry.retain(|existing| existing.fd != fd);
}

#[cfg(unix)]
fn console_relay_registry_snapshot() -> Vec<ConsoleRelayEntry> {
    CONSOLE_RELAY_REGISTRY
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// Mark active console relay read ends to survive this supervisor's own exec.
///
/// Supervisor reload replaces the process image (`execve`). The relay read ends
/// are pipe fds created with CLOEXEC so they do not leak into unrelated spawned
/// children; without this retention `execve` closes them and the still-running
/// child process (engine/worker) gets EPIPE on its next stderr/stdout write,
/// which Rust surfaces as `failed printing to stderr: Broken pipe` and aborts.
#[cfg(unix)]
pub fn prepare_console_relays_for_exec() -> Vec<ConsoleRelayEntry> {
    let entries = console_relay_registry_snapshot();
    for entry in &entries {
        retain_across_exec(entry.fd);
    }
    entries
}

#[cfg(not(unix))]
pub fn prepare_console_relays_for_exec() -> Vec<ConsoleRelayEntry> {
    Vec::new()
}

pub fn serialize_inherited_console_relays(entries: &[ConsoleRelayEntry]) -> String {
    entries
        .iter()
        .map(|entry| {
            format!(
                "{}\t{}\t{}",
                entry.fd,
                entry.log_path.to_string_lossy(),
                entry.source
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn parse_inherited_console_relays(raw: &str) -> Vec<ConsoleRelayEntry> {
    raw.lines()
        .filter(|line| !line.is_empty())
        .filter_map(|line| {
            let mut parts = line.splitn(3, '\t');
            let fd = parts.next()?.parse::<i32>().ok()?;
            let log_path = PathBuf::from(parts.next()?);
            let source = parts.next()?.to_string();
            if fd <= 2 || source.is_empty() {
                return None;
            }
            Some(ConsoleRelayEntry {
                fd,
                log_path,
                source,
            })
        })
        .collect()
}

/// Adopt console relay pipe read ends inherited across a supervisor re-exec.
///
/// The previous supervisor image cleared CLOEXEC on these fds and passed their
/// metadata via [`INHERITED_CONSOLE_RELAYS_ENV`]; this image must keep draining
/// them or the child's next write fills the pipe and blocks.
#[cfg(unix)]
pub fn adopt_inherited_console_relays(raw: &str) {
    for entry in parse_inherited_console_relays(raw) {
        let flags = unsafe { libc::fcntl(entry.fd, libc::F_GETFD) };
        if flags < 0 {
            crate::mlog!(
                Warning,
                "skipping inherited console relay fd={} source={} path={}: fd is not open",
                entry.fd,
                entry.source,
                entry.log_path.display()
            );
            continue;
        }
        let file = unsafe { std::fs::File::from_raw_fd(entry.fd) };
        spawn_console_relay(file, entry.log_path, &entry.source);
    }
}

#[cfg(not(unix))]
pub fn adopt_inherited_console_relays(_raw: &str) {}

/// Read and clear the inherited console relay handoff env, then adopt relays.
/// The env is removed immediately so a stale value cannot leak across supervisor
/// generations and cause unrelated fds to be adopted.
pub fn adopt_inherited_console_relays_from_env() {
    let Ok(raw) = std::env::var(INHERITED_CONSOLE_RELAYS_ENV) else {
        return;
    };
    std::env::remove_var(INHERITED_CONSOLE_RELAYS_ENV);
    if raw.is_empty() {
        return;
    }
    adopt_inherited_console_relays(&raw);
}

/// Prepare console relay handoff for a supervisor reload command.
///
/// Always removes the handoff env (even when there are no relays to carry) so a
/// stale inherited value cannot survive into the next image.
pub fn apply_console_relay_env(cmd: &mut std::process::Command) {
    let relay_entries = prepare_console_relays_for_exec();
    let relay_env = serialize_inherited_console_relays(&relay_entries);
    cmd.env_remove(INHERITED_CONSOLE_RELAYS_ENV);
    if !relay_env.is_empty() {
        cmd.env(INHERITED_CONSOLE_RELAYS_ENV, &relay_env);
    }
}

#[cfg(unix)]
pub(crate) fn spawn_console_relay<R: Read + std::os::unix::io::AsRawFd + Send + 'static>(
    reader: R,
    log_path: PathBuf,
    source: &str,
) {
    let thread_path = log_path.clone();
    let source_owned = source.to_string();
    let fd = reader.as_raw_fd();
    register_console_relay(ConsoleRelayEntry {
        fd,
        log_path: log_path.clone(),
        source: source_owned.clone(),
    });
    let thread_source = source_owned.clone();
    if let Err(error) = std::thread::Builder::new()
        .name(format!("console-relay-{source_owned}"))
        .spawn(move || {
            if let Err(error) = relay_console_reader(reader, &log_path, &thread_source) {
                crate::mlog!(
                    Warning,
                    "{}",
                    console_relay_failure_line(&log_path, &thread_source, "read", &error)
                );
            }
            deregister_console_relay(fd);
        })
    {
        deregister_console_relay(fd);
        crate::mlog!(
            Warning,
            "{}",
            console_relay_failure_line(&thread_path, &source_owned, "spawn", &error)
        );
    }
}

#[cfg(not(unix))]
pub(crate) fn spawn_console_relay<R: Read + Send + 'static>(
    reader: R,
    log_path: PathBuf,
    source: &str,
) {
    let thread_path = log_path.clone();
    let source_owned = source.to_string();
    let thread_source = source_owned.clone();
    if let Err(error) = std::thread::Builder::new()
        .name(format!("console-relay-{source_owned}"))
        .spawn(move || {
            if let Err(error) = relay_console_reader(reader, &log_path, &thread_source) {
                crate::mlog!(
                    Warning,
                    "{}",
                    console_relay_failure_line(&log_path, &thread_source, "read", &error)
                );
            }
        })
    {
        crate::mlog!(
            Warning,
            "{}",
            console_relay_failure_line(&thread_path, &source_owned, "spawn", &error)
        );
    }
}

/// Fork a resident host child, allow the parent to atomically publish its
/// `tofu.execution-service/v1` record with the child's exact PID and Linux
/// start ticks, and only then release the child to `execve`. This eliminates
/// any startup race where `tofu-engine serve` inspects `--state-file` before
/// the manager finishes `fsync`+`rename`.
#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
fn spawn_prepublished<F>(
    program: &Path,
    args: &[String],
    cwd: &Path,
    env: &Env,
    log_path: &Path,
    console_source: Option<&'static str>,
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
    let dev_null_fd = dev_null.as_raw_fd();
    let direct_log = match console_source {
        Some(_) => None,
        None => Some(open_log_file_nofollow(log_path, false).map_err(|e| {
            ServiceError::Failed(format!("cannot open {}: {e}", log_path.display()))
        })?),
    };
    #[cfg(unix)]
    let direct_log_fd = direct_log
        .as_ref()
        .map(|file| file.as_raw_fd())
        .unwrap_or(-1);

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

    let mut out_r = None;
    let mut out_w = None;
    if console_source.is_some() {
        let mut out_fds = [0i32; 2];
        if unsafe { libc::pipe2(out_fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            return Err(ServiceError::Failed(format!(
                "console pipe failed: {}",
                std::io::Error::last_os_error()
            )));
        }
        out_r = Some(RawFdGuard(out_fds[0]));
        out_w = Some(RawFdGuard(out_fds[1]));
    }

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
        let relayed = console_source.is_some();
        let child_out_r = out_r.as_ref().map(RawFdGuard::fd).unwrap_or(-1);
        let child_out_w = out_w.as_ref().map(RawFdGuard::fd).unwrap_or(-1);
        unsafe {
            libc::close(child_ready_w);
            libc::close(child_err_r);
            if relayed {
                libc::close(child_out_r);
            }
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
            let output = if relayed { child_out_w } else { direct_log_fd };
            if !stdin_ok || !redirect(output, 1) || !redirect(output, 2) {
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
    if let (Some(mut out_w), Some(mut out_r), Some(source)) =
        (out_w.take(), out_r.take(), console_source)
    {
        out_w.close();
        let relay_reader_fd = out_r.0;
        out_r.0 = -1;
        let relay_reader = unsafe { File::from_raw_fd(relay_reader_fd) };
        spawn_console_relay(relay_reader, log_path.to_path_buf(), source);
    }
    drop(direct_log);
    drop(dev_null);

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
    #[cfg(unix)]
    let bad_mode = info.mode() & 0o077 != 0;
    #[cfg(not(unix))]
    let bad_mode = false;
    if !info.file_type().is_file() || bad_mode || info.len() == 0 || info.len() > 65536 {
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
    #[cfg(unix)]
    {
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
    #[cfg(windows)]
    {
        if let Ok(meta) = std::fs::symlink_metadata(path) {
            if meta.file_type().is_symlink() {
                return Err(ServiceError::Failed(
                    "resident service lock must not be a symlink".into(),
                ));
            }
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .map_err(|error| {
                ServiceError::Failed(format!("resident service lock unavailable: {error}"))
            })?;
        if !file.metadata().is_ok_and(|meta| meta.file_type().is_file()) {
            return Err(ServiceError::Failed(
                "resident service lock is not a regular file".into(),
            ));
        }
        if crate::win32::lock_file(&file, true, true).is_err() {
            return Err(ServiceError::Draining(
                "resident service owner is still draining".into(),
            ));
        }
        Ok(file)
    }
}

fn fill_random_bytes(buf: &mut [u8]) -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        let mut filled = 0usize;
        while filled < buf.len() {
            // SAFETY: `buf[filled..]` is a valid writable byte slice.
            let rc = unsafe {
                libc::getrandom(
                    buf[filled..].as_mut_ptr().cast::<libc::c_void>(),
                    buf.len() - filled,
                    0,
                )
            };
            if rc > 0 {
                filled += rc as usize;
                continue;
            }
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                if err.raw_os_error() == Some(libc::ENOSYS) {
                    break;
                }
                return Err(err);
            }
            return Err(std::io::Error::other("getrandom returned 0 bytes"));
        }
        if filled == buf.len() {
            return Ok(());
        }
    }
    #[cfg(windows)]
    {
        return crate::win32::fill_random_bytes(buf);
    }
    #[cfg(not(windows))]
    {
        use std::io::Read;
        let mut random = File::open("/dev/urandom")?;
        random.read_exact(buf)
    }
}

fn new_service_id() -> Result<String, ServiceError> {
    let mut bytes = [0u8; 16];
    fill_random_bytes(&mut bytes).map_err(|error| {
        ServiceError::Failed(format!("failed to generate random service id: {error}"))
    })?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Ok(hex::encode(bytes))
}

#[cfg(unix)]
fn clear_cloexec(fd: i32) {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFD);
        if flags >= 0 {
            libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC);
        }
    }
}

fn probe_init_authority(
    binary: &str,
    authority: &Path,
    environment: &Env,
    timeout: f64,
) -> Result<(), String> {
    let init = crate::child::run_captured(crate::child::CaptureSpec {
        program: std::ffi::OsStr::new(binary),
        args: vec![
            std::ffi::OsString::from("init"),
            std::ffi::OsString::from("--data-dir"),
            authority.as_os_str().to_os_string(),
        ],
        cwd: None,
        env_clear: true,
        envs: environment
            .iter()
            .map(|(key, value)| {
                (
                    std::ffi::OsString::from(key),
                    std::ffi::OsString::from(value),
                )
            })
            .collect(),
        timeout,
        stdin: None,
        cancel: None,
    })
    .map_err(|error| format!("candidate engine init failed: {error}"))?;
    if !init.status.success() {
        return Err(format!(
            "candidate engine init failed: {}",
            String::from_utf8_lossy(&init.stderr).trim()
        ));
    }
    Ok(())
}

impl ResidentService {
    pub fn new(kind: Kind, project: &Path) -> Self {
        let data_dir = project.join("data");
        let logs_dir = project.join("logs");
        let state_name = Self::state_name(kind);
        ResidentService {
            kind,
            project: project.to_path_buf(),
            state_path: data_dir.join(format!("{state_name}.json")),
            lock_path: data_dir.join(format!(".{state_name}.lock")),
            data_dir,
            logs_dir,
            source_root: None,
            process: Mutex::new(None),
        }
    }

    fn state_name(kind: Kind) -> &'static str {
        match kind {
            Kind::Storage => "native-storage-service",
            Kind::Execution => "execution-service",
        }
    }

    pub fn with_runtime_dirs(mut self, data_dir: PathBuf, logs_dir: PathBuf) -> Self {
        let state_name = Self::state_name(self.kind);
        self.state_path = data_dir.join(format!("{state_name}.json"));
        self.lock_path = data_dir.join(format!(".{state_name}.lock"));
        self.data_dir = data_dir;
        self.logs_dir = logs_dir;
        self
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

    pub fn connection_path(&self) -> PathBuf {
        self.data_dir.join("native-storage-connection.json")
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
                        || (reset_failed && matches!(record.str_of("state"), "failed" | "draining"))
                }
            }
    }

    fn stop_refusal(&self, record: &Object) -> String {
        let host = record.get("host");
        if !matches!(host, None | Some(Value::Null))
            && !procfs::same_host(record.str_of("host"), &procfs::hostname())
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
        if !matches!(host, None | Some(Value::Null))
            && !procfs::same_host(record.str_of("host"), &procfs::hostname())
        {
            return format!("{} service belongs to another host", self.service_name());
        }
        if record.str_of("state") == "draining" {
            return format!("{} service is still draining", self.service_name());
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

    pub fn ensure(&self, plan: &Value, environment: &Env) -> Result<String, ServiceError> {
        if plan.get("implementation").and_then(Value::as_str) != Some("rust") {
            return Err(ServiceError::Failed(format!(
                "{} plan must select a native Rust binary",
                self.service_name()
            )));
        }
        let raw = plan
            .get("binary")
            .and_then(Value::as_str)
            .filter(|binary| !binary.is_empty())
            .ok_or_else(|| {
                ServiceError::Failed(format!("{} plan has no binary", self.service_name()))
            })?;
        let record = self.record();
        let refusal = self.ensure_refusal(plan, &record);
        if !refusal.is_empty() {
            return Err(ServiceError::Failed(refusal));
        }
        if self.host_matches(&record) {
            return Ok(self.result_path());
        }
        if self.kind == Kind::Storage {
            verify_storage_binary(plan).map_err(ServiceError::Failed)?;
            let data_dir = crate::native_engine::storage_plan_data_root(&self.project, plan);
            if let Some(data_dir) = data_dir.filter(|_| storage_backend(plan) == "tofudb") {
                let ran_build_info_probe = crate::native_engine::store_features_require_readable(
                    &self.project,
                    &data_dir,
                    Path::new(raw),
                    "storage start",
                )
                .map_err(ServiceError::Failed)?;
                if ran_build_info_probe {
                    verify_storage_binary(plan).map_err(ServiceError::Failed)?;
                }
            }
        }
        let binary = canonical_executable(Path::new(raw)).ok_or_else(|| {
            ServiceError::Failed(format!(
                "{} plan binary is not executable: {raw}",
                self.service_name()
            ))
        })?;
        let mut env = self.process_environment(environment);
        let execution_paths = if self.kind == Kind::Execution {
            env.insert("TOFU_MANAGED_BY".into(), "supervisor".into());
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
                .map(|path| self.project.join(path))
                .or_else(|| {
                    crate::resource_policy::configured_storage_connection(&env)
                        .map(|path| self.project.join(path))
                })
                .unwrap_or_else(|| self.connection_path());
            wait_for_storage_config(&self.project, &storage_config)?;
            Some((data_root, storage_config))
        } else {
            None
        };
        if let Some(parent) = self
            .state_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
        {
            std::fs::create_dir_all(parent).map_err(|e| ServiceError::Failed(e.to_string()))?;
        }
        #[cfg(unix)]
        {
            self.ensure_unix(plan, &binary, &env, &record, execution_paths)
        }
        #[cfg(windows)]
        {
            self.ensure_windows(plan, &binary, &env, execution_paths)
        }
    }

    #[cfg(unix)]
    fn ensure_unix(
        &self,
        plan: &Value,
        binary: &Path,
        env: &Env,
        record: &Object,
        execution_paths: Option<(PathBuf, PathBuf)>,
    ) -> Result<String, ServiceError> {
        let lease = acquire_service_lock(&self.lock_path)?;
        close_manager_control(record);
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
            let service_id = new_service_id()?;
            let (me, ticks) = manager_identity();
            let ticks = ticks.ok_or_else(|| {
                ServiceError::Failed(format!(
                    "{} requires verifiable manager process identity",
                    self.service_name()
                ))
            })?;
            let log = self.logs_dir.join("server-console.log");
            crate::log_retention::maintain_stream_log(&log, "server_console")
                .map_err(|e| ServiceError::Failed(format!("open execution log: {e}")))?;
            let lease_fd = lease.as_raw_fd();
            let reader_fd = reader.as_raw_fd();

            if let Some((data_root, storage_config)) = execution_paths {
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
                    binary,
                    &args,
                    &self.project,
                    env,
                    &log,
                    Some(CONSOLE_SOURCE_ENGINE),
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
                *self.process.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some(ManagedChild(raw_pid));
                self.wait_for_rust_ready(raw_pid as i64, &service_id)?;
                if let Err(error) = self.verify_running_binary(raw_pid as i64, plan) {
                    unsafe {
                        libc::kill(raw_pid, libc::SIGKILL);
                    }
                    self.reap_process();
                    if self.record().str_of("serviceId") == service_id {
                        let _ = std::fs::remove_file(&self.state_path);
                    }
                    return Err(error);
                }
                published = true;
                Ok(self.result_path())
            } else {
                let backend = storage_backend(plan);
                let args = storage_arguments(binary, plan)?;
                let log = self.logs_dir.join("native-storage-host.log");
                crate::log_retention::maintain_stream_log(&log, "native_storage_host").map_err(
                    |e| ServiceError::Failed(format!("cannot open {}: {e}", log.display())),
                )?;
                let log_offset = storage_log_offset(&log);
                let token = format!("{}{}", new_service_id()?, new_service_id()?);
                let mut storage_env = env.clone();
                storage_env.insert("TOFU_STORAGE_TOKEN".into(), token.clone());
                if backend == "sqlite" {
                    storage_env.insert("TOFU_STORAGE_PARENT_PID".into(), me.to_string());
                }
                let raw_pid = match spawn_prepublished(
                    binary,
                    &args,
                    &self.project,
                    &storage_env,
                    &log,
                    None,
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
                *self.process.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some(ManagedChild(raw_pid));
                let publish_ready = || {
                    let ready = await_storage_ready(
                        &log,
                        backend,
                        NATIVE_SERVICE_PREPARATION_SECONDS,
                        log_offset,
                        || Ok(self.try_reap_status()),
                    )?;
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
                    )?;
                    self.verify_running_binary(raw_pid as i64, plan)?;
                    Ok(())
                };
                if let Err(error) = publish_ready() {
                    if let Some(child) = self
                        .process
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .take()
                    {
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
                Ok(self.result_path())
            }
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

    #[cfg(windows)]
    fn ensure_windows(
        &self,
        plan: &Value,
        binary: &Path,
        env: &Env,
        execution_paths: Option<(PathBuf, PathBuf)>,
    ) -> Result<String, ServiceError> {
        let lease_file = acquire_service_lock(&self.lock_path)?;
        let lease = FlockLease::from_file(lease_file);
        let service_id = new_service_id()?;
        let (me, ticks) = manager_identity();
        let ticks = ticks.ok_or_else(|| {
            ServiceError::Failed(format!(
                "{} requires verifiable manager process identity",
                self.service_name()
            ))
        })?;

        let publish_starting = |pid: i64| -> Result<(), ServiceError> {
            let mut record = Object::new();
            record.insert("format".into(), json!(self.record_format()));
            record.insert("host".into(), json!(procfs::hostname()));
            record.insert("projectPath".into(), json!(self.project.to_string_lossy()));
            for (key, value) in self.identity_fields() {
                record.insert(key, value);
            }
            record.insert("serviceId".into(), json!(service_id));
            record.insert("pid".into(), json!(pid));
            let start_ticks = if pid > 0 {
                procfs::start_ticks(pid)
            } else {
                None
            };
            record.insert("processStartTime".into(), json!(start_ticks));
            record.insert("managerPid".into(), json!(me));
            record.insert("managerStartTime".into(), json!(ticks));
            record.insert("implementation".into(), json!("rust"));
            record.insert("plan".into(), plan.clone());
            record.insert("state".into(), json!("starting"));
            write_private_atomic(&self.state_path, &Value::Object(record)).map_err(|error| {
                ServiceError::Failed(format!(
                    "{} record could not be published: {error}",
                    self.service_name()
                ))
            })
        };

        if let Some((data_root, storage_config)) = execution_paths {
            let log = self.logs_dir.join("server-console.log");
            crate::log_retention::maintain_stream_log(&log, "server_console")
                .map_err(|e| ServiceError::Failed(format!("open execution log: {e}")))?;
            // Publish the pre-spawn placeholder BEFORE `CreateProcess` so
            // `tofu-engine serve` always observes `plan`, `projectPath`,
            // `managerPid`, and `managerStartTime`, and owns all subsequent
            // writes (`ready`/`failed`/`stopped`) with its real PID. That
            // preserves single-writer ownership of `--state-file` and prevents
            // a post-spawn `starting` write from clobbering a fast `ready`.
            publish_starting(0)?;
            let mut command = std::process::Command::new(binary);
            command
                .args([
                    "serve",
                    "--storage-config",
                    &storage_config.to_string_lossy(),
                    "--data-root",
                    &data_root.to_string_lossy(),
                    "--state-file",
                    &self.state_path.to_string_lossy(),
                    "--service-id",
                    &service_id,
                    "--manager-pid",
                    &me.to_string(),
                    "--manager-start",
                    &ticks.to_string(),
                ])
                .current_dir(&self.project)
                .env_clear()
                .envs(env)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            crate::win32::configure_background_command(&mut command);
            let mut child = match command.spawn() {
                Ok(child) => child,
                Err(error) => {
                    if self.record().str_of("serviceId") == service_id {
                        let _ = std::fs::remove_file(&self.state_path);
                    }
                    return Err(ServiceError::Failed(format!(
                        "{} host spawn failed: {error}",
                        self.service_name()
                    )));
                }
            };
            crate::win32::assign_to_process_job(&child);
            let pid = child.id() as i64;
            let control_stdin = child.stdin.take();
            if let Some(stdout) = child.stdout.take() {
                spawn_console_relay(stdout, log.clone(), CONSOLE_SOURCE_ENGINE);
            }
            if let Some(stderr) = child.stderr.take() {
                spawn_console_relay(stderr, log.clone(), CONSOLE_SOURCE_ENGINE);
            }
            *self.process.lock().unwrap_or_else(|e| e.into_inner()) = Some(ManagedChild {
                child,
                control_stdin,
                _lease: Some(lease),
            });
            self.wait_for_rust_ready(pid, &service_id)?;
            if let Err(error) = self.verify_running_binary(pid, plan) {
                if let Some(child) = self
                    .process
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take()
                {
                    child.kill_and_wait();
                }
                if self.record().str_of("serviceId") == service_id {
                    let _ = std::fs::remove_file(&self.state_path);
                }
                return Err(error);
            }
            Ok(self.result_path())
        } else {
            let backend = storage_backend(plan);
            let args = storage_arguments(binary, plan)?;
            let log = self.logs_dir.join("native-storage-host.log");
            crate::log_retention::maintain_stream_log(&log, "native_storage_host")
                .map_err(|e| ServiceError::Failed(format!("open storage log: {e}")))?;
            let log_file = open_log_file_nofollow(&log, false)
                .map_err(|e| ServiceError::Failed(format!("open storage log: {e}")))?;
            let log_err = log_file
                .try_clone()
                .map_err(|e| ServiceError::Failed(format!("clone storage log: {e}")))?;
            let log_offset = storage_log_offset(&log);
            let token = format!("{}{}", new_service_id()?, new_service_id()?);
            let mut storage_env = env.clone();
            storage_env.insert("TOFU_STORAGE_TOKEN".into(), token.clone());
            if backend == "sqlite" {
                storage_env.insert("TOFU_STORAGE_PARENT_PID".into(), me.to_string());
            }
            let mut command = std::process::Command::new(binary);
            command
                .args(&args[1..])
                .current_dir(&self.project)
                .env_clear()
                .envs(&storage_env)
                .stdin(Stdio::piped())
                .stdout(Stdio::from(log_file))
                .stderr(Stdio::from(log_err));
            crate::win32::configure_background_command(&mut command);
            let mut child = command.spawn().map_err(|error| {
                ServiceError::Failed(format!(
                    "{} host spawn failed: {error}",
                    self.service_name()
                ))
            })?;
            crate::win32::assign_to_process_job(&child);
            let pid = child.id() as i64;
            let control_stdin = child.stdin.take();
            if let Err(error) = publish_starting(pid) {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error);
            }
            *self.process.lock().unwrap_or_else(|e| e.into_inner()) = Some(ManagedChild {
                child,
                control_stdin,
                _lease: Some(lease),
            });
            let publish_ready = || {
                let ready = await_storage_ready(
                    &log,
                    backend,
                    NATIVE_SERVICE_PREPARATION_SECONDS,
                    log_offset,
                    || Ok(self.try_reap_status()),
                )?;
                let document = storage_connection_document(
                    &self.project,
                    plan,
                    &ready,
                    &token,
                    pid,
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
                )?;
                self.verify_running_binary(pid, plan)?;
                Ok(())
            };
            if let Err(error) = publish_ready() {
                if let Some(child) = self
                    .process
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take()
                {
                    child.kill_and_wait();
                }
                let _ = std::fs::remove_file(self.connection_path());
                let _ = std::fs::remove_file(&self.state_path);
                return Err(error);
            }
            Ok(self.result_path())
        }
    }

    /// Prove the ready process is the executable the plan selected. Script
    /// fixtures (whose `/proc/<pid>/exe` is the interpreter) are skipped.
    fn verify_running_binary(&self, pid: i64, plan: &Value) -> Result<(), ServiceError> {
        let expected = plan
            .get("binarySha256")
            .and_then(Value::as_str)
            .filter(|sha| !sha.is_empty());
        let binary = plan.get("binary").and_then(Value::as_str).map(Path::new);
        let (Some(expected), Some(binary)) = (expected, binary) else {
            return Ok(());
        };
        if !is_native_executable(binary) {
            return Ok(());
        }
        let exe = procfs::executable_path(pid).ok_or_else(|| {
            ServiceError::Failed(format!(
                "{} host pid={pid} executable identity could not be queried",
                self.service_name()
            ))
        })?;
        match crate::certification::sha256_file(&exe) {
            Ok(observed) if observed == expected => Ok(()),
            Ok(observed) => Err(ServiceError::Failed(format!(
                "{} host pid={pid} is running {observed}, not the prepared {expected}",
                self.service_name()
            ))),
            Err(error) => Err(ServiceError::Failed(format!(
                "{} host pid={pid} executable identity could not be verified: {error}",
                self.service_name()
            ))),
        }
    }

    fn wait_for_rust_ready(&self, pid: i64, service_id: &str) -> Result<(), ServiceError> {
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
                #[cfg(unix)]
                unsafe {
                    libc::kill(pid as libc::pid_t, libc::SIGTERM);
                }
                #[cfg(windows)]
                {
                    if let Some(child) = self
                        .process
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .as_mut()
                    {
                        child.close_control();
                    }
                }
                let stop_deadline = Deadline::after(10.0);
                while !stop_deadline.expired() && self.try_reap_status().is_none() {
                    sleep(0.05);
                }
                if let Some(child) = self
                    .process
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take()
                {
                    #[cfg(unix)]
                    {
                        unsafe {
                            libc::kill(pid as libc::pid_t, libc::SIGKILL);
                        }
                        child.wait_blocking();
                    }
                    #[cfg(windows)]
                    {
                        let _ = pid;
                        child.kill_and_wait();
                    }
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
        let mut guard = self.process.lock().unwrap_or_else(|e| e.into_inner());
        let status = guard.as_mut()?.try_wait_exited()?;
        *guard = None;
        Some(status)
    }

    fn has_live_child(&self) -> bool {
        self.process
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    fn reap_process(&self) {
        let _ = self.try_reap_status();
    }

    fn wait_for_native_storage_exit(
        &self,
        record: &Object,
        deadline: Deadline,
    ) -> Result<Option<ExitStatus>, String> {
        let pid = record.i64_of("pid").unwrap_or_default();
        loop {
            #[cfg(unix)]
            {
                let observed = procfs::start_ticks(pid);
                if pid <= 0 || observed.is_none() || observed != record.i64_of("processStartTime") {
                    return Err("native storage exit status is unavailable".into());
                }
                match ManagedChild(pid as libc::pid_t).poll_exit() {
                    Ok(Some(status)) => {
                        let mut tracked = self.process.lock().unwrap_or_else(|e| e.into_inner());
                        if tracked
                            .as_ref()
                            .is_some_and(|child| i64::from(child.0) == pid)
                        {
                            *tracked = None;
                        }
                        return Ok(Some(status));
                    }
                    Ok(None) => {}
                    Err(error)
                        if error.raw_os_error() == Some(libc::ECHILD)
                            && self.host_matches(record) => {}
                    Err(error) => {
                        return Err(format!("could not confirm native storage exit: {error}"))
                    }
                }
            }
            #[cfg(windows)]
            {
                let mut tracked = self.process.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(child) = tracked.as_mut().filter(|c| c.pid() == pid) {
                    match child.poll_exit() {
                        Ok(Some(status)) => {
                            *tracked = None;
                            return Ok(Some(status));
                        }
                        Ok(None) => {}
                        Err(error) => {
                            return Err(format!("could not confirm native storage exit: {error}"));
                        }
                    }
                } else {
                    drop(tracked);
                    if !self.host_matches(record) {
                        return Err("native storage exit status is unavailable".into());
                    }
                }
            }
            if deadline.expired() {
                return Ok(None);
            }
            sleep(0.05);
        }
    }

    fn stop_native_storage(
        &self,
        record: &Object,
        timeout: f64,
        deadline: &mut Deadline,
        retire_failed_close: bool,
    ) -> Result<String, ServiceError> {
        let live = self.host_matches(record);
        if !live && record.str_of("state") != "draining" {
            return Ok(String::new());
        }
        let mut draining = record.clone();
        if record.str_of("state") != "draining" {
            draining.insert("state".into(), json!("draining"));
            write_private_atomic(&self.state_path, &Value::Object(draining.clone())).map_err(
                |error| ServiceError::Failed(format!("could not record storage drain: {error}")),
            )?;
        }

        // Closing this exact writer delivers EOF to the authority’s graceful drain path.
        #[cfg(unix)]
        close_manager_control(record);
        #[cfg(windows)]
        {
            if let Some(child) = self
                .process
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_mut()
            {
                child.close_control();
            }
        }
        // EOF is the graceful stop path and must run to completion: a signal
        // sent before the child observes EOF pre-empts its own exit handling
        // (and its recorded exit status). The exit wait runs to the existing
        // stop deadline; only when that wait expires (`Ok(None)`) with
        // `retire_failed_close` set and the exact recorded process still alive
        // does the existing escalation path run — SIGKILL on Unix,
        // `terminate_pid(pid, 1)` (TerminateProcess) on Windows. This stop path
        // never sends SIGTERM to native storage.
        let mut exit = self.wait_for_native_storage_exit(record, *deadline);
        if matches!(exit, Ok(None)) && retire_failed_close && self.host_matches(record) {
            if let Some(pid) = record.i64_of("pid").filter(|&p| p > 0) {
                #[cfg(unix)]
                unsafe {
                    libc::kill(pid as libc::pid_t, libc::SIGKILL);
                }
                #[cfg(windows)]
                {
                    let _ = crate::win32::terminate_pid(pid as u32, 1);
                }
            }
            *deadline = Deadline::after(timeout);
            exit = self.wait_for_native_storage_exit(record, *deadline);
        }

        let detail = match exit {
            Ok(Some(status)) if status.success() => String::new(),
            Ok(Some(status)) => format!("native storage exited with {status}"),
            Ok(None) => {
                return Err(ServiceError::Draining(
                    "native storage is still draining".into(),
                ))
            }
            Err(error) => {
                let previous = record.str_of("error");
                if previous.is_empty() {
                    error
                } else {
                    previous.to_owned()
                }
            }
        };
        if detail.is_empty() {
            draining.insert("state".into(), json!("stopped"));
            draining.remove("error");
        } else {
            draining.insert("error".into(), json!(&detail));
        }
        if self.record().get("serviceId") != record.get("serviceId") {
            return Err(ServiceError::Failed(
                "native storage changed during drain".into(),
            ));
        }
        write_private_atomic(&self.state_path, &Value::Object(draining)).map_err(|error| {
            ServiceError::Failed(format!("could not record storage exit: {error}"))
        })?;
        if !detail.is_empty() && !retire_failed_close {
            return Err(ServiceError::Failed(detail));
        }
        Ok(detail)
    }

    /// Request drain, join physical exit and release this manager's host lease.
    pub fn stop(&self, timeout: f64, retire_failed_close: bool) -> Result<String, ServiceError> {
        let record = self.record();
        let refusal = self.stop_refusal(&record);
        if !refusal.is_empty() {
            return Err(ServiceError::Failed(refusal));
        }
        let mut retired = String::new();
        let mut deadline = Deadline::after(timeout);
        let native_storage =
            self.kind == Kind::Storage && record.str_of("implementation") == "rust";
        let live_execution = !native_storage && self.host_matches(&record);
        if native_storage {
            retired =
                self.stop_native_storage(&record, timeout, &mut deadline, retire_failed_close)?;
        } else if live_execution {
            let pid = record.i64_of("pid").filter(|&p| p > 0).map(|p| p as i32);
            #[cfg(unix)]
            if let Some(pid) = pid {
                unsafe {
                    libc::kill(pid, libc::SIGTERM);
                }
            }
            #[cfg(windows)]
            {
                if let Some(child) = self
                    .process
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .as_mut()
                {
                    child.close_control();
                }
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
                if let Some(pid) = pid {
                    #[cfg(unix)]
                    unsafe {
                        libc::kill(pid, libc::SIGKILL);
                    }
                    #[cfg(windows)]
                    {
                        let _ = crate::win32::terminate_pid(pid as u32, 1);
                    }
                }
                retired = format!("did not stop within {timeout:.0}s; killed");
                deadline = Deadline::after(timeout);
                while self.host_matches(&record) && !deadline.expired() {
                    self.reap_process();
                    sleep(0.05);
                }
                if self.host_matches(&record) {
                    return Err(ServiceError::Draining(format!(
                        "{} service survived termination",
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
            // Wait for the kernel to finish closing the child's handles before
            // `acquire_released_lease` probes the lock.
            while self.has_live_child() && !deadline.expired() {
                self.reap_process();
                if !self.has_live_child() {
                    break;
                }
                sleep(0.01);
            }
        }
        self.reap_process();
        #[cfg(windows)]
        {
            // Drop any tracked child handle (and its held `_lease`) now that
            // the process has exited so the lock is released cleanly.
            let mut guard = self.process.lock().unwrap_or_else(|e| e.into_inner());
            if guard
                .as_mut()
                .is_some_and(|c| c.try_wait_exited().is_some())
            {
                *guard = None;
            }
        }
        if self.lock_path.exists() {
            // A concurrent fork may retain a copy after the stopped child exits.
            // A retry can resume from the same manager's stopped record.
            let owned_stopped_execution = self.kind == Kind::Execution
                && record.str_of("state") == "stopped"
                && owned_control_descriptor(&record).is_some();
            let wait_for_lease =
                native_storage || live_execution || owned_stopped_execution || retire_failed_close;
            let lease = self.acquire_released_lease(wait_for_lease.then_some(deadline))?;
            if !record.is_empty() && self.record().get("serviceId") == record.get("serviceId") {
                self.record_exit(&record, deadline);
                close_manager_control(&record);
                if native_storage
                    && !record.str_of("serviceId").is_empty()
                    && read_object(&self.connection_path()).get("serviceId")
                        == record.get("serviceId")
                {
                    let _ = std::fs::remove_file(self.connection_path());
                }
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
            "tofu_manager.resident",
            &format!(
                "{} exit evidence for pid {} was not recorded: {error}",
                self.service_name(),
                record.get("pid").map(|v| v.to_string()).unwrap_or_default()
            ),
        );
    }

    fn acquire_released_lease(
        &self,
        deadline: Option<Deadline>,
    ) -> Result<FlockLease, ServiceError> {
        loop {
            match acquire_service_lock(&self.lock_path) {
                Ok(file) => {
                    #[cfg(unix)]
                    return Ok(FlockLease::from_owned(file.into()));
                    #[cfg(windows)]
                    return Ok(FlockLease::from_file(file));
                }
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

    fn manages_storage_authority(&self, environment: &Env) -> bool {
        crate::resource_policy::configured_storage_connection(environment).is_none()
            && (self
                .project
                .join("contracts/native_storage_connection_v2.json")
                .is_file()
                || crate::ownership::is_valid_project_root(&self.project))
    }

    /// The manager supplies the pinned backend and data root from launch admission.
    pub(crate) fn check_cold_storage_authority(
        &self,
        environment: &Env,
        data_root: &Path,
    ) -> Result<(), String> {
        if self.manages_storage_authority(environment)
            && environment
                .get("TOFU_PERSONAL_STORAGE_BACKEND")
                .is_some_and(|backend| backend == "tofudb")
        {
            checked_tofudb_authority(data_root)?;
        }
        Ok(())
    }

    /// Prepare this host's plan; `None` when another owner keeps the resource.
    pub fn prepare(&self, environment: &Env) -> Result<Option<Value>, String> {
        if self.kind == Kind::Storage {
            return if self.manages_storage_authority(environment) {
                prepare_rust_storage_plan(&self.project, environment)
            } else {
                Ok(None)
            };
        }
        let execution_env = self.process_environment(environment);
        let binary =
            resolve_execution_runtime(&self.project, self.source_root.as_deref(), &execution_env)?;
        prepare_rust_execution_plan(&self.project, &binary, &execution_env).map(Some)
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
    /// Replaces the retired `packages/tofu-xtask/src`: the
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
        verify_storage_binary(plan)?;
        if plan.get("binarySha256") == serving.get("binarySha256") {
            return Ok(());
        }
        let probe_id = new_service_id().map_err(|error| error.to_string())?;
        let root = std::env::temp_dir().join(format!(
            "tofu-engine-probe-{}-{probe_id}",
            std::process::id(),
        ));
        let authority = root.join("authority");
        #[allow(unused_mut)]
        let mut dir_builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        dir_builder.mode(0o700);
        dir_builder
            .create(&root)
            .map_err(|error| error.to_string())?;
        let result = (|| {
            let backend = storage_backend(plan);
            let probe_plan = if backend == "sqlite" {
                json!({"backend":"sqlite","dataDirectory":root.join("data")})
            } else {
                probe_init_authority(
                    binary,
                    &authority,
                    environment,
                    crate::native_engine::SMOKE_TIMEOUT_SECS,
                )?;
                json!({"dataDirectory":authority,"ownerId":1})
            };
            let args = storage_arguments(Path::new(binary), &probe_plan)
                .map_err(|error| error.to_string())?;
            let mut probe_environment = environment.clone();
            if backend == "sqlite" {
                probe_environment.retain(|key, _| {
                    !key.starts_with("TOFU_STORAGE_NATIVE_CHECKPOINT")
                        && key != "TOFU_STORAGE_CONNECTION_FILE"
                        && key != "TOFU_STORAGE_PROJECT_ROOT"
                        && key != "TOFU_STORAGE_PARENT_PID"
                        && key != "TOFU_TURN_SEARCH_PROJECTION_DIR"
                });
            }
            let log_path = root.join("serve.log");
            let log =
                open_log_file_nofollow(&log_path, false).map_err(|error| error.to_string())?;
            let token = format!(
                "{}{}",
                new_service_id().map_err(|error| error.to_string())?,
                new_service_id().map_err(|error| error.to_string())?,
            );
            // The disposable init and serve probes launch separate processes.
            verify_storage_binary(plan)?;
            let log_offset = storage_log_offset(&log_path);
            let mut serve_cmd = std::process::Command::new(binary);
            serve_cmd
                .args(&args[1..])
                .env_clear()
                .envs(&probe_environment)
                .env("TOFU_STORAGE_TOKEN", token)
                .stdin(Stdio::piped())
                .stdout(Stdio::from(
                    log.try_clone().map_err(|error| error.to_string())?,
                ))
                .stderr(Stdio::from(log));
            crate::win32::configure_background_command(&mut serve_cmd);
            let mut child = serve_cmd
                .spawn()
                .map_err(|error| format!("candidate engine did not start: {error}"))?;
            #[cfg(windows)]
            crate::win32::assign_to_process_job(&child);
            let readiness = await_storage_ready(
                &log_path,
                backend,
                NATIVE_GENERATION_PROBE_SECONDS,
                log_offset,
                || {
                    child
                        .try_wait()
                        .map(|status| status.map(|status| status.to_string()))
                        .map_err(|error| {
                            ServiceError::Failed(format!("candidate engine wait failed: {error}"))
                        })
                },
            )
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
        if record.obj_of("plan").str_of("backend") == "sqlite" {
            return lease.i64_of("pid") == record.i64_of("pid");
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
    #[cfg(unix)]
    {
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
}

/// Keep `fd` open across this process's own exec (`/reload`).
pub fn retain_across_exec(_fd: i32) {
    #[cfg(unix)]
    clear_cloexec(_fd);
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::write_executable;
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

    #[test]
    fn explicit_env_validates_and_selects_the_native_binary() {
        let root = temp_dir("explicit-env");
        let project = root.join("project");
        std::fs::create_dir_all(&project).unwrap();
        let bin = root.join("bin/tofu-engine");
        write_executable(&bin, "#!/bin/sh\nexit 0\n");

        let mut env = Env::new();
        env.insert(
            EXECUTION_ENGINE_BIN_ENV.into(),
            bin.to_string_lossy().into_owned(),
        );
        assert_eq!(
            resolve_execution_runtime(&project, None, &env).unwrap(),
            std::fs::canonicalize(&bin).unwrap()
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
    fn explicit_sql_authority_env_selects_the_prepared_generation() {
        let root = temp_dir("sql-authority-env");
        let project = root.join("project");
        std::fs::create_dir_all(project.join("target/release")).unwrap();
        let local = project.join("target/release/tofu-sql-authority");
        write_executable(&local, "#!/bin/sh\nexit 0\n");
        let prepared = root.join("generation/tofu-sql-authority");
        write_executable(&prepared, "#!/bin/sh\nexit 0\n");

        let mut env = Env::new();
        env.insert(
            "TOFU_SQL_AUTHORITY_BIN".into(),
            prepared.to_string_lossy().into_owned(),
        );
        assert_eq!(
            resolve_sql_authority(&project, &env).unwrap(),
            std::fs::canonicalize(&prepared).unwrap()
        );

        env.insert(
            "TOFU_SQL_AUTHORITY_BIN".into(),
            root.join("missing").to_string_lossy().into_owned(),
        );
        let error = resolve_sql_authority(&project, &env).unwrap_err();
        assert!(error.contains("TOFU_SQL_AUTHORITY_BIN"), "{error}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn new_service_id_produces_unique_uuidv4_hex() {
        let first = new_service_id().unwrap();
        let second = new_service_id().unwrap();
        assert_eq!(first.len(), 32);
        assert_eq!(second.len(), 32);
        assert_ne!(first, second);
        assert!(first.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(&first[12..13], "4");
        assert!(matches!(&first[16..17], "8" | "9" | "a" | "b"));
    }

    #[test]
    fn auto_discovery_uses_native_execution_for_each_storage_backend() {
        let root = temp_dir("auto-discover");
        let source = root.join("source");
        let source_bin = source.join("target/release/tofu-engine");
        write_executable(&source_bin, "#!/bin/sh\nexit 0\n");

        let mut env = Env::new();
        env.insert("PATH".into(), String::new());

        let project = root.join("project");
        for backend in ["tofudb", "sqlite", "postgres"] {
            env.insert("TOFU_PERSONAL_STORAGE_BACKEND".into(), backend.into());
            assert_eq!(
                resolve_execution_runtime(&project, Some(&source), &env).unwrap(),
                std::fs::canonicalize(&source_bin).unwrap(),
                "{backend}"
            );
        }

        // Project-local release binary takes precedence over source_root.
        let local_bin = project.join("target/release/tofu-engine");
        write_executable(&local_bin, "#!/bin/sh\nexit 0\n");
        assert_eq!(
            resolve_execution_runtime(&project, Some(&source), &env).unwrap(),
            std::fs::canonicalize(&local_bin).unwrap()
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ensure_refuses_legacy_and_incomplete_launch_plans() {
        let project = temp_dir("invalid-launch-plan");
        let service = ResidentService::new(Kind::Execution, &project);
        let legacy = json!({"implementation": "python", "python": "python3"});
        let error = service.ensure(&legacy, &Env::new()).unwrap_err();
        assert!(error
            .to_string()
            .contains("must select a native Rust binary"));
        let incomplete = json!({"implementation": "rust"});
        let error = service.ensure(&incomplete, &Env::new()).unwrap_err();
        assert!(error.to_string().contains("plan has no binary"));
        assert!(!service.state_path.exists());
        assert!(!service.lock_path.exists());
        let _ = std::fs::remove_dir_all(project);
    }

    #[test]
    fn external_storage_readiness_uses_its_selected_connection_document() {
        let project = temp_dir("external-storage");
        std::fs::create_dir_all(project.join("data")).unwrap();
        let managed = ResidentService::new(Kind::Storage, &project);
        write_private_atomic(
            &managed.state_path,
            &json!({
                "format": managed.record_format(),
                "projectPath": project,
                "state": "failed",
                "error": "fixture"
            }),
        )
        .unwrap();
        let external = project.join("data/sql-storage-connection.json");
        write_private_atomic(&external, &json!({"port": 14567})).unwrap();
        write_private_atomic(&managed.connection_path(), &json!({"port": 14568})).unwrap();
        write_executable(&project.join("tofu-engine"), "#!/bin/sh\nexit 0\n");
        let env = Env::from([
            (EXECUTION_ENGINE_BIN_ENV.into(), "tofu-engine".into()),
            (
                "TOFU_STORAGE_CONNECTION_FILE".into(),
                "data/sql-storage-connection.json".into(),
            ),
        ]);
        let execution = ResidentService::new(Kind::Execution, &project);
        let plan = execution.prepare(&env).unwrap().unwrap();
        assert_eq!(plan["storageConfig"], json!(external));
        let selected = Path::new(plan["storageConfig"].as_str().unwrap());
        assert!(wait_for_storage_config(&project, selected).is_ok());
        let error = wait_for_storage_config(&project, &managed.connection_path()).unwrap_err();
        assert!(error.to_string().contains("fixture"));
        let _ = std::fs::remove_dir_all(project);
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

        let fake_engine = root.join("tofu-engine");
        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/resident_engine.rs");
        let build =
            std::process::Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
                .arg("--edition=2021")
                .arg(fixture)
                .arg("-o")
                .arg(&fake_engine)
                .output()
                .unwrap();
        assert!(
            build.status.success(),
            "{}",
            String::from_utf8_lossy(&build.stderr)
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

        let service = ResidentService::new(Kind::Execution, &project);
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

        // The engine confirms clean exit before a fork copy of its lease closes.
        std::thread::scope(|threads| {
            let (completed, result) = std::sync::mpsc::channel();
            let service = &service;
            threads.spawn(move || completed.send(service.stop(10.0, false)).unwrap());
            let deadline = Deadline::after(10.0);
            while (service.record().str_of("state") != "stopped"
                || procfs::pid_is_alive(pid_before))
                && !deadline.expired()
            {
                sleep(0.02);
            }
            let stopped = service.record().str_of("state") == "stopped";
            let still_leased = matches!(
                acquire_service_lock(&service.lock_path),
                Err(ServiceError::Draining(_))
            );
            let before_release = result.recv_timeout(std::time::Duration::from_millis(100));
            std::fs::write(
                service.state_path.with_file_name("release-engine-lease"),
                [],
            )
            .unwrap();
            assert!(stopped, "the engine did not publish a clean stop");
            assert!(!procfs::pid_is_alive(pid_before), "the engine did not exit");
            assert!(still_leased, "the fork fixture did not retain its lease");
            assert!(
                matches!(before_release, Err(std::sync::mpsc::RecvTimeoutError::Timeout)),
                "the manager returned before the closed engine's lease became available: {before_release:?}"
            );
            assert_eq!(result.recv().unwrap().unwrap(), "");
        });
        assert!(service.record().is_empty());
        assert!(!procfs::pid_is_alive(pid_before));

        let _ = std::fs::remove_dir_all(&root);
    }
    #[test]
    fn storage_plan_targets_the_managed_engine_and_private_paths() {
        let root = temp_dir("storage-plan");
        let project = root.join("project");
        let authority = project.join("data/tofudb-authority");
        std::fs::create_dir_all(&authority).unwrap();
        std::fs::write(authority.join("CONTROL"), "fixture control").unwrap();
        let engine = project.join("target/release/tofu-db");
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

        // A damaged slot must fail before a probe or live start can run it.
        let staged = Path::new(plan["binary"].as_str().unwrap());
        assert_ne!(staged, engine);
        let replacement = project.join("tampered");
        write_executable(&replacement, "#!/bin/sh\necho ran > tampered-ran\nexit 1\n");
        std::fs::rename(replacement, staged).unwrap();
        let service = ResidentService::new(Kind::Storage, &project);
        assert!(verify_storage_binary(&plan).is_err());
        assert!(service
            .probe_generation(Some(&plan), &env)
            .unwrap_err()
            .contains("engine changed"));
        assert!(service
            .ensure(&plan, &env)
            .unwrap_err()
            .to_string()
            .contains("engine changed"));
        assert!(!project.join("tampered-ran").exists());
        assert!(!service.state_path.exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn storage_without_a_digest_cannot_skip_the_probe_or_launch() {
        let project = temp_dir("storage-no-digest");
        let engine = project.join("tofu-db");
        write_executable(&engine, "#!/bin/sh\necho ran > unprepared-ran\nexit 1\n");
        let service = ResidentService::new(Kind::Storage, &project);
        let plan = json!({
            "implementation": "rust",
            "binary": engine,
            "dataDirectory": project.join("authority"),
        });
        let probe = service.probe_generation(Some(&plan), &Env::new());
        let launch = service.ensure(&plan, &Env::new());
        assert!(!project.join("unprepared-ran").exists());
        assert!(probe.unwrap_err().contains("SHA-256"));
        assert!(launch.unwrap_err().to_string().contains("SHA-256"));
        assert!(!service.state_path.exists());
        std::fs::remove_dir_all(project).unwrap();
    }

    #[test]
    fn storage_launch_refuses_an_engine_missing_features_written_after_preflight() {
        let project = temp_dir("storage-feature-at-launch");
        let engine = project.join("tofu-db");
        let source = "a".repeat(64);
        write_executable(
            &engine,
            &format!(
                r#"#!/bin/sh
case "$1" in
    --build-info) echo '{{"format":"tofu-db-build.v1","source_sha256":"{source}"}}' ;;
    *) echo ran > "$0.invoked"; exit 1 ;;
esac
"#
            ),
        );
        let data_dir = project.join("selected-runtime/data");
        let authority = data_dir.join("tofudb-authority");
        let marker = authority.join("blocks-overflow");
        let plan = json!({
            "implementation": "rust",
            "binary": engine,
            "binarySha256": crate::certification::sha256_file(&engine).unwrap(),
            "dataRoot": data_dir,
            "dataDirectory": authority,
        });
        verify_storage_binary(&plan).unwrap();
        std::fs::create_dir_all(&marker).unwrap();

        let service = ResidentService::new(Kind::Storage, &project);
        let error = service.ensure(&plan, &Env::new()).unwrap_err().to_string();
        assert!(!engine.with_extension("invoked").exists());
        assert!(error.contains("loose-overflow-v1"), "{error}");
        assert!(error.contains(marker.to_str().unwrap()), "{error}");
        assert!(!service.state_path.exists());
        std::fs::remove_dir_all(project).unwrap();
    }

    #[test]
    fn storage_launch_verifies_the_engine_again_after_the_feature_probe() {
        let project = temp_dir("storage-feature-probe-digest");
        let engine = project.join("tofu-db");
        let source = "a".repeat(64);
        write_executable(
            &engine,
            &format!(
                r#"#!/bin/sh
if [ "$1" = --build-info ]; then
    mv -- "$0.next" "$0"
    echo '{{"format":"tofu-db-build.v1","source_sha256":"{source}","store_features":["loose-overflow-v1"]}}'
fi
"#
            ),
        );
        write_executable(
            &engine.with_extension("next"),
            "#!/bin/sh\necho ran > \"$0.invoked\"\nexit 1\n",
        );
        let data_dir = project.join("runtime/data");
        let authority = data_dir.join("tofudb-authority");
        std::fs::create_dir_all(authority.join("blocks-overflow")).unwrap();
        let plan = json!({
            "implementation": "rust",
            "binary": engine,
            "binarySha256": crate::certification::sha256_file(&engine).unwrap(),
            "dataRoot": data_dir,
            "dataDirectory": authority,
        });

        let service = ResidentService::new(Kind::Storage, &project);
        let error = service.ensure(&plan, &Env::new()).unwrap_err().to_string();
        assert!(error.contains("Prepared storage engine changed"), "{error}");
        assert!(!engine.with_extension("next").exists());
        assert!(!engine.with_extension("invoked").exists());
        assert!(!service.state_path.exists());
        std::fs::remove_dir_all(project).unwrap();
    }

    #[test]
    fn storage_launch_uses_the_probed_bytes_after_cargo_replaces_the_engine() {
        let project = temp_dir("storage-replaced");
        let authority = project.join("data/tofudb-authority");
        std::fs::create_dir_all(&authority).unwrap();
        std::fs::write(authority.join("CONTROL"), "fixture control").unwrap();
        let engine = project.join("target/release/tofu-db");
        write_executable(
            &engine,
            r#"#!/bin/bash
if [ "$1" = init ]; then exit 0; fi
exec -a "$0" /bin/bash -c '
    echo "{\"type\":\"storage.ready\",\"protocol\":2,\"backend\":\"tofudb\",\"port\":12345}"
    while read -r line; do :; done
' "$@"
"#,
        );
        let env = Env::from([
            ("TOFU_PERSONAL_STORAGE_BACKEND".into(), "tofudb".into()),
            ("TOFU_DATA_LAYOUT".into(), "intree".into()),
        ]);
        let service = ResidentService::new(Kind::Storage, &project);
        let plan = prepare_rust_storage_plan(&project, &env).unwrap().unwrap();
        service.probe_generation(Some(&plan), &env).unwrap();

        let replacement = engine.with_extension("new");
        write_executable(
            &replacement,
            "#!/bin/sh\necho ran > replacement-ran\nexit 1\n",
        );
        std::fs::rename(replacement, &engine).unwrap();
        assert_ne!(sha256_file(&engine).unwrap(), plan["binarySha256"]);
        let started = service.ensure(&plan, &env);
        assert!(!project.join("replacement-ran").exists(), "{started:?}");
        started.unwrap();
        assert!(service.host_matches(&service.record()));
        assert_eq!(service.stop(2.0, false).unwrap(), "");
        std::fs::remove_dir_all(project).unwrap();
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
        let ready = StorageReady::from_record(
            &json!({
                "protocol": 2, "backend": "tofudb", "port": 41234,
            }),
            "tofudb",
        )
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
    fn sqlite_storage_plan_uses_the_selected_data_root_and_v1_wire_contract() {
        let root = temp_dir("sqlite-storage-plan");
        let project = root.join("project");
        let binary = project.join("target/release/tofu-sql-authority");
        write_executable(&binary, "#!/bin/sh\nexit 0\n");
        let data = root.join("selected/data");
        let env = Env::from([
            ("TOFU_PERSONAL_STORAGE_BACKEND".into(), "sqlite".into()),
            ("TOFU_DATA_DIR".into(), data.to_string_lossy().into_owned()),
        ]);
        let plan = prepare_rust_storage_plan(&project, &env).unwrap().unwrap();
        assert_eq!(plan["backend"], "sqlite");
        assert_eq!(plan["dataDirectory"], json!(data));
        let args = storage_arguments(&binary, &plan).unwrap();
        assert_eq!(
            args[1..],
            [
                "serve",
                "--root",
                data.parent().unwrap().to_str().unwrap(),
                "--backend",
                "sqlite",
            ]
        );
        assert!(StorageReady::from_record(
            &json!({"protocol":2,"backend":"sqlite","port":40000}),
            "sqlite"
        )
        .is_err());
        let ready = StorageReady::from_record(
            &json!({"protocol":"storage.v1","backend":"sqlite","port":40000}),
            "sqlite",
        )
        .unwrap();
        let connection = storage_connection_document(
            &project,
            &plan,
            &ready,
            &"b".repeat(64),
            i64::from(std::process::id()),
            "test",
        )
        .unwrap();
        assert_eq!(connection["protocol"], "storage.v1");
        assert_eq!(connection["backend"], "sqlite");
        assert_eq!(connection["dataDirectory"], json!(data));
        assert!(connection.get("format").is_none());
        assert!(!project.join("data/tofudb-authority").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn managed_storage_shutdown_checks_exit_status_after_stdin_eof_and_manager_exec() {
        let project = temp_dir("storage-eof");
        let binary = project.join("tofu-db");
        write_executable(
            &binary,
            r#"#!/bin/bash
exec -a "$0" /bin/bash -c '
    trap "exit 72" TERM
    if [ -n "$TOFU_TEST_STORAGE_LEASE_RELEASE" ]; then
        (while [ ! -f "$TOFU_TEST_STORAGE_LEASE_RELEASE" ]; do /bin/sleep 0.02; done) </dev/null >/dev/null 2>&1 &
    fi
    echo "{\"type\":\"storage.ready\",\"protocol\":2,\"backend\":\"tofudb\",\"port\":12345}"
    while read -r line; do :; done
    if [ -n "$TOFU_TEST_STORAGE_GATE" ]; then
        while [ ! -f "$TOFU_TEST_STORAGE_GATE" ]; do /bin/sleep 0.02; done
    fi
    exit "${TOFU_TEST_STORAGE_EXIT_CODE:-0}"
' "$@"
"#,
        );
        let service = ResidentService::new(Kind::Storage, &project);
        let plan = json!({
            "implementation": "rust",
            "binary": binary,
            "binarySha256": sha256_file(&binary).unwrap(),
            "dataDirectory": project.join("authority"),
        });
        service.ensure(&plan, &Env::new()).unwrap();
        let record = service.record();
        assert!(service.host_matches(&record));
        let pid = record.i64_of("pid").unwrap();

        // An exec retains the recorded control descriptor but loses the in-memory child handle.
        let reloaded = ResidentService::new(Kind::Storage, &project);
        assert_eq!(reloaded.stop(2.0, false).unwrap(), "");
        assert!(!procfs::pid_is_alive(pid));
        assert!(reloaded.record().is_empty());
        assert!(!reloaded.connection_path().exists());

        let env = Env::from([("TOFU_TEST_STORAGE_EXIT_CODE".into(), "47".into())]);
        reloaded.ensure(&plan, &env).unwrap();
        let failure = reloaded.stop(2.0, false).unwrap_err().to_string();
        assert!(failure.contains("47"), "{failure}");
        assert_eq!(reloaded.record().str_of("state"), "draining");
        assert_eq!(reloaded.stop(2.0, false).unwrap_err().to_string(), failure);
        assert_eq!(reloaded.stop(2.0, true).unwrap(), failure);
        assert!(reloaded.record().is_empty());
        assert!(!reloaded.connection_path().exists());

        let gate = project.join("finish-drain");
        let env = Env::from([(
            "TOFU_TEST_STORAGE_GATE".into(),
            gate.to_string_lossy().into_owned(),
        )]);
        reloaded.ensure(&plan, &env).unwrap();
        let interrupted_stop = reloaded.stop(0.0, false);
        let during_drain = reloaded.record();
        let reuse = reloaded.ensure(&plan, &env);
        std::fs::write(gate, []).unwrap();
        assert_eq!(reloaded.stop(2.0, false).unwrap(), "");
        assert!(matches!(interrupted_stop, Err(ServiceError::Draining(_))));
        assert_eq!(during_drain.str_of("state"), "draining");
        assert!(reuse.is_err());
        assert!(reloaded.record().is_empty());

        let release = project.join("release-inherited-lease");
        let env = Env::from([(
            "TOFU_TEST_STORAGE_LEASE_RELEASE".into(),
            release.to_string_lossy().into_owned(),
        )]);
        reloaded.ensure(&plan, &env).unwrap();
        std::thread::scope(|threads| {
            let (completed_tx, completed_rx) = std::sync::mpsc::channel();
            let service = &reloaded;
            threads.spawn(move || {
                completed_tx
                    .send(service.stop(NATIVE_SERVICE_STOP_SECONDS, false))
                    .unwrap();
            });
            let deadline = Deadline::after(NATIVE_SERVICE_STOP_SECONDS);
            while reloaded.record().str_of("state") != "stopped" && !deadline.expired() {
                sleep(0.02);
            }
            let stopped = reloaded.record().str_of("state") == "stopped";
            let inherited = matches!(
                acquire_service_lock(&reloaded.lock_path),
                Err(ServiceError::Draining(_))
            );
            let before_release = completed_rx.recv_timeout(std::time::Duration::from_millis(100));
            std::fs::write(release, []).unwrap();
            assert!(
                stopped,
                "native process exit must be published before lease cleanup"
            );
            assert!(
                inherited,
                "the fixture must retain the native process lease"
            );
            assert!(
                matches!(
                    before_release,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                ),
                "native stop completed while the old lease was still held: {before_release:?}"
            );
            assert_eq!(completed_rx.recv().unwrap().unwrap(), "");
        });
        assert!(reloaded.record().is_empty());

        // A concurrent fork can retain a copy of the manager's final cleanup
        // descriptor until exec. The completed stop must release its flock.
        let cleanup = reloaded.acquire_released_lease(None).unwrap();
        let duplicate = unsafe { libc::fcntl(cleanup.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
        assert!(duplicate >= 0);
        let _fork_copy = RawFdGuard(duplicate);
        drop(cleanup);
        assert!(
            acquire_service_lock(&reloaded.lock_path).is_ok(),
            "a fork copy kept the completed cleanup lease locked"
        );
        let _ = std::fs::remove_dir_all(project);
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
        let service = ResidentService::new(Kind::Storage, &project);
        let plan = json!({
            "binary": engine.to_string_lossy(),
            "binarySha256": sha256_file(&engine).unwrap(),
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
        let service = ResidentService::new(Kind::Storage, &project);
        let plan = json!({
            "implementation": "rust",
            "binary": engine.to_string_lossy(),
            "binarySha256": sha256_file(&engine).unwrap(),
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

    #[test]
    fn probe_generation_init_preserves_env_clear_and_times_out() {
        let root = temp_dir("engine-probe-init");
        let authority = root.join("authority");
        let engine = root.join("tofu-db");
        assert!(std::env::var_os("CARGO_PKG_NAME").is_some());
        write_executable(
            &engine,
            concat!(
                "#!/bin/sh\n",
                "echo 'noisy stdout'\n",
                "if [ -n \"${CARGO_PKG_NAME:-}\" ] || [ -n \"${HOME:-}\" ] || [ \"${KEEP:-}\" != \"yes\" ]; then echo 'bad env' >&2; exit 1; fi\n",
                "echo 'init boom' >&2\n",
                "exit 2\n",
            ),
        );
        let env = Env::from([("KEEP".into(), "yes".into())]);
        let error =
            probe_init_authority(engine.to_str().unwrap(), &authority, &env, 5.0).unwrap_err();
        assert_eq!(error, "candidate engine init failed: init boom");

        let hanging = root.join("tofu-db-hang");
        write_executable(&hanging, "#!/bin/sh\nsleep 60 &\nwait\n");
        let started = std::time::Instant::now();
        let timeout_err =
            probe_init_authority(hanging.to_str().unwrap(), &authority, &env, 0.25).unwrap_err();
        assert!(started.elapsed().as_secs_f64() < 5.0);
        assert!(timeout_err.contains("timed out"), "{timeout_err}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn open_log_file_nofollow_enforces_private_mode_and_rejects_symlinks_and_fifos() {
        use std::io::Write;
        use std::os::unix::fs::symlink;
        use std::sync::mpsc;
        use std::time::Duration;

        let root = temp_dir("open-log-nofollow");

        // Newly created files in both append and truncate modes are mode 0600.
        for (name, truncate) in [("new-append.log", false), ("new-truncate.log", true)] {
            let path = root.join(name);
            let mut file = open_log_file_nofollow(&path, truncate).unwrap();
            file.write_all(b"hello\n").unwrap();
            let mode = std::fs::symlink_metadata(&path)
                .unwrap()
                .permissions()
                .mode()
                & 0o7777;
            assert_eq!(mode, 0o600, "{name} must be created mode 0600");
            assert_eq!(std::fs::read(&path).unwrap(), b"hello\n");
        }

        // Existing regular files preserve append semantics, truncate when requested,
        // and have overly broad modes tightened to 0600.
        let append_existing = root.join("existing-append.log");
        std::fs::write(&append_existing, b"first\n").unwrap();
        std::fs::set_permissions(&append_existing, std::fs::Permissions::from_mode(0o664)).unwrap();
        {
            let mut file = open_log_file_nofollow(&append_existing, false).unwrap();
            file.write_all(b"second\n").unwrap();
        }
        assert_eq!(std::fs::read(&append_existing).unwrap(), b"first\nsecond\n");
        assert_eq!(
            std::fs::symlink_metadata(&append_existing)
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o600
        );

        let truncate_existing = root.join("existing-truncate.log");
        std::fs::write(&truncate_existing, b"stale-data\n").unwrap();
        std::fs::set_permissions(&truncate_existing, std::fs::Permissions::from_mode(0o664))
            .unwrap();
        {
            let mut file = open_log_file_nofollow(&truncate_existing, true).unwrap();
            file.write_all(b"fresh\n").unwrap();
        }
        assert_eq!(std::fs::read(&truncate_existing).unwrap(), b"fresh\n");
        assert_eq!(
            std::fs::symlink_metadata(&truncate_existing)
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o600
        );

        // Symlinks (live and dangling) are rejected without touching the victim.
        let victim = root.join("victim.txt");
        std::fs::write(&victim, b"do-not-touch").unwrap();
        let link = root.join("linked.log");
        symlink(&victim, &link).unwrap();
        for truncate in [false, true] {
            assert!(
                open_log_file_nofollow(&link, truncate).is_err(),
                "symlink must be rejected (truncate={truncate})"
            );
            assert_eq!(std::fs::read(&victim).unwrap(), b"do-not-touch");
        }

        let dangling_target = root.join("dangling-target.txt");
        let dangling = root.join("dangling.log");
        symlink(&dangling_target, &dangling).unwrap();
        for truncate in [false, true] {
            assert!(
                open_log_file_nofollow(&dangling, truncate).is_err(),
                "dangling symlink must be rejected (truncate={truncate})"
            );
            assert!(!dangling_target.exists());
        }

        // FIFOs (both without and with a reader) are rejected without blocking.
        let fifo = root.join("pipe.log");
        let mkfifo = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(mkfifo.success());
        for truncate in [false, true] {
            let fifo_clone = fifo.clone();
            let (tx, rx) = mpsc::channel();
            let handle = std::thread::spawn(move || {
                let res = open_log_file_nofollow(&fifo_clone, truncate).map(|_| ());
                let _ = tx.send(res);
            });
            match rx.recv_timeout(Duration::from_secs(2)) {
                Ok(res) => {
                    handle.join().unwrap();
                    assert!(
                        res.is_err(),
                        "readerless FIFO must be rejected (truncate={truncate})"
                    );
                }
                Err(_) => {
                    let _unblock = OpenOptions::new()
                        .read(true)
                        .custom_flags(libc::O_NONBLOCK)
                        .open(&fifo);
                    let _ = handle.join();
                    panic!(
                        "open_log_file_nofollow blocked on readerless FIFO (truncate={truncate})"
                    );
                }
            }
        }
        let _reader = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&fifo)
            .unwrap();
        for truncate in [false, true] {
            assert!(
                open_log_file_nofollow(&fifo, truncate).is_err(),
                "FIFO with active reader must be rejected (truncate={truncate})"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn resident_log_storage_ensure_rejects_symlink_and_creates_private_log() {
        use std::os::unix::fs::symlink;

        let root = temp_dir("resident-log-ensure");
        let project = root.join("project");
        std::fs::create_dir_all(&project).unwrap();
        let engine = root.join("tofu-db");
        let ran_marker = root.join("engine-ran");
        write_executable(
            &engine,
            &format!(
                "#!/bin/sh\ntouch '{}'\necho 'startup-line'\nexit 1\n",
                ran_marker.display()
            ),
        );
        let service = ResidentService::new(Kind::Storage, &project);
        let plan = json!({
            "implementation": "rust",
            "binary": engine.to_string_lossy(),
            "binarySha256": sha256_file(&engine).unwrap(),
            "dataDirectory": project.join("authority"),
        });
        let env = Env::new();

        std::fs::create_dir_all(&service.logs_dir).unwrap();
        let victim = root.join("victim.txt");
        std::fs::write(&victim, b"preserve-me").unwrap();
        let storage_log = service.logs_dir.join("native-storage-host.log");
        symlink(&victim, &storage_log).unwrap();
        assert!(service.ensure(&plan, &env).is_err());
        assert_eq!(std::fs::read(&victim).unwrap(), b"preserve-me");
        assert!(
            !ran_marker.exists(),
            "engine must not start with symlink log"
        );

        std::fs::remove_file(&storage_log).unwrap();
        std::fs::write(&storage_log, b"prior-generation-evidence\n").unwrap();
        let _ = service.ensure(&plan, &env);
        let mode = std::fs::symlink_metadata(&storage_log)
            .unwrap()
            .permissions()
            .mode()
            & 0o7777;
        assert_eq!(mode, 0o600, "native-storage-host.log must be mode 0600");
        assert!(
            std::fs::read_to_string(&storage_log)
                .unwrap()
                .contains("startup-line"),
            "child output must reach native-storage-host.log"
        );
        let after_restart = std::fs::read_to_string(&storage_log).unwrap();
        assert!(
            after_restart.contains("prior-generation-evidence"),
            "storage spawn must not truncate prior generations: {after_restart:?}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    fn wait_for_log_contains(path: &Path, needle: &str) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            let written = std::fs::read_to_string(path).unwrap_or_default();
            if written.contains(needle) {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for log {} to contain {:?}, got {:?}",
                path.display(),
                needle,
                written
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn console_relay_read_end_survives_supervisor_exec_handoff() {
        // Regression: supervisor hot reload re-execs the manager process. Console
        // relay read ends were CLOEXEC pipes owned by relay threads; exec() closed
        // them, so the still-running child (engine/worker) hit EPIPE on the next
        // stderr/stdout write and Rust aborted with
        // "failed printing to stderr: Broken pipe (os error 32)".
        let root = temp_dir("relay-exec-retain");
        let log = root.join("server-console.log");
        let mut fds = [0i32; 2];
        let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
        assert_eq!(rc, 0, "pipe2 failed: {}", std::io::Error::last_os_error());
        let read_end = unsafe { File::from_raw_fd(fds[0]) };
        let mut write_end = unsafe { File::from_raw_fd(fds[1]) };

        spawn_console_relay(read_end, log.clone(), CONSOLE_SOURCE_ENGINE);

        let retained = prepare_console_relays_for_exec();
        assert!(
            retained.iter().any(|entry| entry.fd == fds[0]),
            "relay read fd must be registered for exec retention: {retained:?}"
        );
        let env_val = serialize_inherited_console_relays(&retained);
        let parsed = parse_inherited_console_relays(&env_val);
        assert!(
            parsed
                .iter()
                .any(|entry| entry.fd == fds[0] && entry.source == CONSOLE_SOURCE_ENGINE),
            "exec handoff env must round-trip relay metadata: {env_val:?} -> {parsed:?}"
        );
        for entry in &retained {
            let flags = unsafe { libc::fcntl(entry.fd, libc::F_GETFD) };
            assert!(flags >= 0, "fcntl(F_GETFD) failed for fd {}", entry.fd);
            assert_eq!(
                flags & libc::FD_CLOEXEC,
                0,
                "relay read fd {} must survive supervisor exec (CLOEXEC would close it)",
                entry.fd
            );
        }

        use std::io::Write;
        write_end
            .write_all(b"engine still alive after supervisor reload\n")
            .unwrap();
        drop(write_end);

        wait_for_log_contains(&log, "engine still alive after supervisor reload");

        // Cleanup: remove only our fd from the global registry (other tests may run).
        deregister_console_relay(fds[0]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn adopt_inherited_console_relays_drains_inherited_pipe() {
        let root = temp_dir("relay-adopt");
        let log = root.join("server-console.log");
        let mut fds = [0i32; 2];
        let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
        assert_eq!(rc, 0, "pipe2 failed: {}", std::io::Error::last_os_error());
        let read_fd = fds[0];
        let mut write_end = unsafe { File::from_raw_fd(fds[1]) };

        let env_val = format!("{read_fd}\t{}\t{CONSOLE_SOURCE_ENGINE}", log.display());
        adopt_inherited_console_relays(&env_val);

        use std::io::Write;
        write_end.write_all(b"adopted relay line\n").unwrap();
        drop(write_end);

        wait_for_log_contains(&log, "adopted relay line");
        deregister_console_relay(read_fd);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn adopt_inherited_console_relays_skips_invalid_fd() {
        let root = temp_dir("relay-adopt-invalid");
        let log = root.join("server-console.log");
        let bogus_fd = 999_999i32;
        let flags = unsafe { libc::fcntl(bogus_fd, libc::F_GETFD) };
        if flags >= 0 {
            let _ = std::fs::remove_dir_all(&root);
            return;
        }
        let env_val = format!("{bogus_fd}\t{}\t{CONSOLE_SOURCE_ENGINE}", log.display());
        adopt_inherited_console_relays(&env_val);
        let snapshot = console_relay_registry_snapshot();
        assert!(
            !snapshot.iter().any(|entry| entry.fd == bogus_fd),
            "invalid fd must not be registered: {snapshot:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn adopt_inherited_console_relays_from_env_clears_stale_env() {
        let key = INHERITED_CONSOLE_RELAYS_ENV;
        std::env::set_var(key, "999999\t/tmp/nope.log\tengine");
        adopt_inherited_console_relays_from_env();
        assert!(
            std::env::var_os(key).is_none(),
            "startup must remove inherited console relay env to prevent stale cross-generation adoption"
        );
    }

    #[test]
    fn apply_console_relay_env_removes_stale_var_when_empty() {
        let key = INHERITED_CONSOLE_RELAYS_ENV;
        let mut cmd = std::process::Command::new("true");
        cmd.env(key, "stale");
        let before = console_relay_registry_snapshot();
        apply_console_relay_env(&mut cmd);
        let vars: std::collections::HashMap<std::ffi::OsString, Option<std::ffi::OsString>> = cmd
            .get_envs()
            .map(|(k, v)| (k.to_os_string(), v.map(|v| v.to_os_string())))
            .collect();
        let val = vars.get(std::ffi::OsStr::new(key)).cloned().flatten();
        assert_ne!(
            val.as_deref(),
            Some(std::ffi::OsStr::new("stale")),
            "stale handoff env must never survive reload"
        );
        if before.is_empty() {
            assert!(
                val.is_none(),
                "empty relay registry must remove stale handoff env: {vars:?}"
            );
        }
    }

    #[test]
    fn console_relay_prefixes_raw_and_multiline_payloads_once() {
        let epoch = 1_700_000_000.25;
        let rendered = |payload: &str, source: &str| {
            String::from_utf8(prefix_console_line(payload.as_bytes(), epoch, source)).unwrap()
        };
        let stamp = crate::log::asctime(epoch);
        assert_eq!(
            rendered("raw engine line\n", CONSOLE_SOURCE_ENGINE),
            format!("{stamp} INFO [tofu-engine] raw engine line\n")
        );
        let stamped = "2026-12-18 12:05:58,301 WARNING [server_manager] already stamped\n";
        assert_eq!(
            rendered(stamped, CONSOLE_SOURCE_WORKER),
            stamped,
            "a full manager prefix must not be stamped twice"
        );
        assert!(has_manager_prefix(stamped.as_bytes()));
        assert!(!has_manager_prefix(b"2026-12-18 12:05:58,301 nope\n"));
        assert!(!has_manager_prefix(b"tofu-engine serve: raw\n"));

        let root = temp_dir("console-relay");
        let log = root.join("server-console.log");
        let payload = format!("raw-one\n[weird] raw-two\n{stamped}");
        relay_console_reader(payload.as_bytes(), &log, CONSOLE_SOURCE_WORKER).unwrap();
        let written = std::fs::read_to_string(&log).unwrap();
        let lines: Vec<&str> = written.lines().collect();
        assert_eq!(lines.len(), 3, "{written:?}");
        assert!(has_manager_prefix(lines[0].as_bytes()), "{written:?}");
        assert!(lines[0].ends_with(" INFO [tofu-server] raw-one"));
        assert!(has_manager_prefix(lines[1].as_bytes()), "{written:?}");
        assert!(lines[1].ends_with(" INFO [tofu-server] [weird] raw-two"));
        assert_eq!(lines[2], stamped.trim_end_matches('\n'));
        let failure = console_relay_failure_line(
            &log,
            CONSOLE_SOURCE_ENGINE,
            "read",
            &std::io::Error::new(std::io::ErrorKind::BrokenPipe, "pipe closed"),
        );
        assert!(failure.contains("source=tofu-engine"), "{failure}");
        assert!(failure.contains("stage=read"), "{failure}");
        assert!(
            failure.contains(&format!("path={}", log.display())),
            "{failure}"
        );
        assert!(failure.contains("error=pipe closed"), "{failure}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn storage_readiness_ignores_a_stale_ready_record_from_a_previous_boot() {
        let root = temp_dir("storage-stale-ready");
        let log = root.join("native-storage-host.log");
        std::fs::write(
            &log,
            "{\"type\":\"storage.ready\",\"protocol\":2,\"backend\":\"tofudb\",\"port\":1111}\n",
        )
        .unwrap();
        let log_offset = storage_log_offset(&log);
        let accepted = await_storage_ready(&log, "tofudb", 0.2, log_offset, || Ok(None)).is_ok();
        assert!(
            !accepted,
            "a retained storage.ready from a previous boot must not satisfy readiness"
        );

        let writer_log = log.clone();
        let writer = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(150));
            let mut file = OpenOptions::new().append(true).open(&writer_log).unwrap();
            use std::io::Write;
            writeln!(
                file,
                "{{\"type\":\"storage.ready\",\"protocol\":2,\"backend\":\"tofudb\",\"port\":2222}}"
            )
            .unwrap();
        });
        let ready = await_storage_ready(&log, "tofudb", 2.0, log_offset, || Ok(None)).unwrap();
        writer.join().unwrap();
        assert_eq!(ready.port, 2222);
        let _ = std::fs::remove_dir_all(&root);
    }
}
