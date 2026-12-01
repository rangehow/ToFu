//! Process entry point (`lib/storage_authority_sql/__main__.py`): the same
//! environment, project lease, stdout startup envelope and stdin/PPID
//! ownership channel as the Python Sidecar, so `StorageSupervisor` can own
//! either implementation.
//!
//! `tofu-sql-authority [serve] [--root <project_root>]` serves one data
//! directory; `tofu-sql-authority unported` lists catalog operations not yet
//! registered.

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};
use tofu_sql_authority::backend::{Backend, Config};
use tofu_sql_authority::error::StorageError;
use tofu_sql_authority::server::{Server, PROTOCOL_VERSION};

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn request_stop(_signal: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

#[derive(Debug, PartialEq, Eq)]
enum Command {
    Serve { root: Option<PathBuf> },
    Unported,
}

fn parse_args<I, S>(args: I) -> Result<Command, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let items: Vec<String> = args.into_iter().map(|item| item.as_ref().to_owned()).collect();
    if items.is_empty() {
        return Ok(Command::Serve { root: None });
    }
    let mut index = 0usize;
    match items[0].as_str() {
        "unported" => {
            if items.len() > 1 {
                return Err(format!("unexpected argument {:?} for unported", items[1]));
            }
            return Ok(Command::Unported);
        }
        "serve" => index = 1,
        other if other == "--root" || other.starts_with("--root=") => {}
        other => return Err(format!("unknown command {other:?}; expected serve or unported")),
    }
    let mut root: Option<PathBuf> = None;
    while index < items.len() {
        let arg = items[index].as_str();
        if arg == "--root" {
            index += 1;
            let Some(value) = items.get(index) else {
                return Err("--root requires a path".into());
            };
            if value.trim().is_empty() {
                return Err("--root requires a non-empty path".into());
            }
            root = Some(PathBuf::from(value));
            index += 1;
        } else if let Some(value) = arg.strip_prefix("--root=") {
            if value.trim().is_empty() {
                return Err("--root requires a non-empty path".into());
            }
            root = Some(PathBuf::from(value));
            index += 1;
        } else {
            return Err(format!("unknown argument {arg:?}"));
        }
    }
    Ok(Command::Serve { root })
}

fn startup_error(code: &str, diagnostic: &str) {
    let line = json!({
        "type": "storage.error",
        "protocol": PROTOCOL_VERSION,
        "code": code.chars().take(80).collect::<String>(),
        "diagnostic": diagnostic.chars().take(500).collect::<String>(),
    });
    let mut stdout = std::io::stdout();
    let _ = writeln!(stdout, "{line}");
    let _ = stdout.flush();
}

struct Environment {
    data_dir: PathBuf,
    token: String,
    parent_pid: Option<i32>,
}

fn environment(cli_root: Option<PathBuf>) -> Result<Environment, String> {
    let allow_override = std::env::var("TOFU_STORAGE_ALLOW_PROJECT_OVERRIDE").as_deref() == Ok("1");
    let backend = std::env::var("TOFU_STORAGE_TEST_BACKEND").unwrap_or_default().trim().to_lowercase();
    if !backend.is_empty() {
        if !allow_override {
            return Err("TOFU_STORAGE_TEST_BACKEND requires explicit test authority".into());
        }
        if backend != "sqlite" {
            return Err("the Rust SQL authority serves only the SQLite backend".into());
        }
    }
    if !std::env::var("TOFU_STORAGE_CONNECTION_FILE").unwrap_or_default().trim().is_empty() {
        return Err("connection-file mode is not ported to the Rust SQL authority".into());
    }
    if !std::env::var("TOFU_STORAGE_NATIVE_CHECKPOINT").unwrap_or_default().is_empty() {
        return Err("configured native checkpoint control is not ported to the Rust SQL authority".into());
    }
    let token = std::env::var("TOFU_STORAGE_TOKEN").unwrap_or_default();
    if token.len() < 32 {
        return Err("TOFU_STORAGE_TOKEN is missing or too short".into());
    }
    let env_root = std::env::var("TOFU_STORAGE_PROJECT_ROOT").unwrap_or_default();
    let env_root = env_root.trim();
    let requested_root = if !env_root.is_empty() {
        if !allow_override {
            return Err("project-root override requires explicit test authority".into());
        }
        PathBuf::from(env_root)
    } else if let Some(root) = cli_root {
        root
    } else {
        return Err("the Rust SQL authority requires --root or TOFU_STORAGE_PROJECT_ROOT".into());
    };
    std::fs::create_dir_all(&requested_root).map_err(|error| format!("project root: {error}"))?;
    let project_root = std::fs::canonicalize(&requested_root).map_err(|error| format!("project root: {error}"))?;
    let data_dir = project_root.join("data");
    std::fs::create_dir_all(&data_dir).map_err(|error| format!("data dir: {error}"))?;
    std::fs::create_dir_all(project_root.join("logs")).map_err(|error| format!("logs dir: {error}"))?;
    let parent_pid = match std::env::var("TOFU_STORAGE_PARENT_PID").unwrap_or_default().trim() {
        "" => None,
        raw => match raw.parse::<i32>() {
            Ok(pid) if pid > 1 => Some(pid),
            _ => return Err("invalid TOFU_STORAGE_PARENT_PID".into()),
        },
    };
    Ok(Environment { data_dir, token, parent_pid })
}

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|duration| duration.as_millis() as i64).unwrap_or(0)
}

fn hostname() -> String {
    let mut buffer = [0u8; 256];
    let status = unsafe { libc::gethostname(buffer.as_mut_ptr().cast::<libc::c_char>(), buffer.len()) };
    if status != 0 {
        return String::new();
    }
    let length = buffer.iter().position(|byte| *byte == 0).unwrap_or(buffer.len());
    String::from_utf8_lossy(&buffer[..length]).into_owned()
}

fn proc_start_ticks(pid: i64) -> Option<i64> {
    if pid <= 0 {
        return None;
    }
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after_comm = stat.rsplit_once(')')?.1;
    after_comm.split_whitespace().nth(19)?.parse::<i64>().ok()
}

fn process_matches(pid: Option<i64>, ticks: Option<i64>) -> bool {
    let (Some(pid), Some(ticks)) = (pid, ticks) else {
        return false;
    };
    if pid <= 0 || ticks <= 0 {
        return false;
    }
    if unsafe { libc::kill(pid as libc::pid_t, 0) } != 0 {
        return false;
    }
    proc_start_ticks(pid) == Some(ticks)
}

fn serves_web_owner(state_path: &Path, service_id: &str, host_pid: i32, web_pid: i32) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(state_path) else {
        return false;
    };
    if !meta.file_type().is_file() || (meta.mode() & 0o077) != 0 || meta.len() == 0 || meta.len() > 65536 {
        return false;
    }
    let Ok(raw) = std::fs::read_to_string(state_path) else {
        return false;
    };
    let Ok(record) = serde_json::from_str::<Value>(&raw) else {
        return false;
    };
    if record.get("format").and_then(Value::as_str) != Some("tofu.native-storage-service/v1")
        || record.get("serviceId").and_then(Value::as_str) != Some(service_id)
        || record.get("pid").and_then(Value::as_i64) != Some(i64::from(host_pid))
        || record.get("host").and_then(Value::as_str) != Some(hostname().as_str())
    {
        return false;
    }
    if !process_matches(
        record.get("pid").and_then(Value::as_i64),
        record.get("processStartTime").and_then(Value::as_i64),
    ) || !process_matches(
        record.get("managerPid").and_then(Value::as_i64),
        record.get("managerStartTime").and_then(Value::as_i64),
    ) {
        return false;
    }
    let Ok(cmdline) = std::fs::read(format!("/proc/{host_pid}/cmdline")) else {
        return false;
    };
    let args: Vec<&[u8]> = cmdline.split(|byte| *byte == 0).collect();
    let Some(flag_index) = args.iter().position(|arg| *arg == b"--service-id") else {
        return false;
    };
    if !args.contains(&b"serverctl_pkg.native_storage_host".as_slice())
        || args.get(flag_index + 1).copied() != Some(service_id.as_bytes())
    {
        return false;
    }
    let (Some(connection_file), Some(project_path)) =
        (record.get("connectionFile").and_then(Value::as_str), record.get("projectPath").and_then(Value::as_str))
    else {
        return false;
    };
    let Ok(environ) = std::fs::read(format!("/proc/{web_pid}/environ")) else {
        return false;
    };
    let mut found_connection = false;
    let mut found_project = false;
    for entry in environ.split(|byte| *byte == 0) {
        if let Some(pos) = entry.iter().position(|byte| *byte == b'=') {
            let (key, value) = (&entry[..pos], &entry[pos + 1..]);
            if key == b"TOFU_STORAGE_CONNECTION_FILE" && value == connection_file.as_bytes() {
                found_connection = true;
            } else if key == b"TOFU_PROJECT_PATH" && value == project_path.as_bytes() {
                found_project = true;
            }
        }
    }
    found_connection && found_project
}

fn assert_server_owner_is_parent(data_dir: &Path, expected_parent_pid: Option<i32>) -> Result<(), StorageError> {
    let server_lock = data_dir.join(".server.lock");
    if !server_lock.exists() {
        return Ok(());
    }
    let mut handle = File::open(&server_lock)
        .map_err(|_| StorageError::new("database_unavailable", "A Web process still owns project storage"))?;
    let mut header = [0u8; 512];
    let read = handle.read(&mut header).unwrap_or(0);
    let line = String::from_utf8_lossy(&header[..read]);
    let entry = line.lines().next().unwrap_or("").trim();
    let owner_pid = entry.split_once('@').and_then(|(pid_text, _)| {
        if pid_text.bytes().all(|b| b.is_ascii_digit()) {
            pid_text.parse::<i32>().ok()
        } else {
            None
        }
    });
    if owner_pid.is_some() && owner_pid == expected_parent_pid {
        return Ok(());
    }
    if let (Some(web_pid), Some(host_pid)) = (owner_pid, expected_parent_pid) {
        let service_id = std::env::var("TOFU_STORAGE_SERVICE_ID").unwrap_or_default();
        let service_state = std::env::var("TOFU_STORAGE_SERVICE_STATE").unwrap_or_default();
        if !service_id.is_empty()
            && !service_state.is_empty()
            && serves_web_owner(Path::new(&service_state), &service_id, host_pid, web_pid)
        {
            return Ok(());
        }
    }
    if unsafe { libc::flock(handle.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(StorageError::new("database_unavailable", "A Web process still owns project storage"));
    }
    unsafe { libc::flock(handle.as_raw_fd(), libc::LOCK_UN) };
    Ok(())
}

/// `ProjectLease`: process-held exclusive OS lock plus atomic auditable stamp
/// and credential-free diagnostic locator (`lib/storage_authority_sql/preflight.py`).
struct ProjectLease {
    lock: File,
    lease_path: PathBuf,
    stamp: Map<String, Value>,
    released: bool,
}

impl ProjectLease {
    fn write_stamp(lease_path: &Path, stamp: &Map<String, Value>) -> std::io::Result<()> {
        let replacement = lease_path.with_extension("new");
        let encoded = serde_json::to_vec(stamp).map_err(std::io::Error::other)?;
        {
            let mut stream = OpenOptions::new().create(true).truncate(true).write(true).open(&replacement)?;
            stream.write_all(&encoded)?;
            stream.flush()?;
            stream.sync_all()?;
        }
        std::fs::rename(&replacement, lease_path)
    }

    fn acquire(data_dir: &Path, expected_parent_pid: Option<i32>) -> Result<Self, StorageError> {
        assert_server_owner_is_parent(data_dir, expected_parent_pid)?;
        let mut lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(data_dir.join(".storage-sidecar.lock"))
            .map_err(|_| StorageError::new("database_unavailable", "storage project lease is unavailable"))?;
        if lock.seek(SeekFrom::End(0)).unwrap_or(0) == 0 {
            let _ = lock.write_all(&[0u8]);
            let _ = lock.flush();
        }
        let _ = lock.seek(SeekFrom::Start(0));
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(StorageError::new("database_unavailable", "Another storage sidecar holds the project lease"));
        }
        let lease_path = data_dir.join(".storage-sidecar-lease.json");
        let mut stamp = Map::new();
        stamp.insert("host".into(), json!(hostname()));
        stamp.insert("pid".into(), json!(std::process::id()));
        stamp.insert("started_unix_ms".into(), json!(now_ms()));
        stamp.insert("lease_id".into(), json!(uuid::Uuid::new_v4().simple().to_string()));
        stamp.insert("status".into(), json!("running"));
        stamp.insert("owner_kind".into(), json!("storage_authority_sql"));
        stamp.insert("owner_label".into(), json!("Storage sidecar"));
        stamp.insert("implementation".into(), json!("rust"));
        stamp.insert("protocol".into(), json!(PROTOCOL_VERSION));
        if let Err(error) = Self::write_stamp(&lease_path, &stamp) {
            eprintln!("storage lease stamp write failed: {error}");
        }
        Ok(Self { lock, lease_path, stamp, released: false })
    }

    fn publish_storage_locator(&mut self, mut locator: Value) {
        if let Some(object) = locator.as_object_mut() {
            object.insert("published_unix_ms".into(), json!(now_ms()));
        }
        self.stamp.insert("storage_locator".into(), locator);
        if let Err(error) = Self::write_stamp(&self.lease_path, &self.stamp) {
            eprintln!("storage locator publish failed: {error}");
        }
    }

    fn release(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        self.stamp.insert("status".into(), json!("stopped"));
        self.stamp.insert("stopped_unix_ms".into(), json!(now_ms()));
        if let Err(error) = Self::write_stamp(&self.lease_path, &self.stamp) {
            eprintln!("storage lease stop stamp failed: {error}");
        }
        unsafe { libc::flock(self.lock.as_raw_fd(), libc::LOCK_UN) };
    }
}

impl Drop for ProjectLease {
    fn drop(&mut self) {
        self.release();
    }
}

fn watch_parent(parent_pid: i32) {
    std::thread::Builder::new()
        .name("storage-parent-watch".into())
        .spawn(move || {
            let mut stdin = std::io::stdin();
            let mut byte = [0u8; 1];
            // EOF on the ownership pipe covers parent death and exec.
            loop {
                match stdin.read(&mut byte) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => continue,
                }
            }
            STOP.store(true, Ordering::SeqCst);
        })
        .expect("parent watch thread");
    std::thread::Builder::new()
        .name("storage-ppid-watch".into())
        .spawn(move || loop {
            if unsafe { libc::getppid() } != parent_pid {
                STOP.store(true, Ordering::SeqCst);
                return;
            }
            std::thread::sleep(Duration::from_millis(250));
        })
        .expect("ppid watch thread");
}

fn serve(cli_root: Option<PathBuf>) -> i32 {
    let environment = match environment(cli_root) {
        Ok(environment) => environment,
        Err(diagnostic) => {
            startup_error("database_unavailable", &diagnostic);
            return 2;
        }
    };
    let mut lease = match ProjectLease::acquire(&environment.data_dir, environment.parent_pid) {
        Ok(lease) => lease,
        Err(error) => {
            startup_error(&error.code, &error.message);
            return 2;
        }
    };
    let config = match Config::from_environment(environment.data_dir.clone()) {
        Ok(config) => config,
        Err(diagnostic) => {
            startup_error("database_unavailable", &diagnostic);
            return 2;
        }
    };
    let backend = match Backend::start(config) {
        Ok(backend) => Arc::new(backend),
        Err(error) => {
            startup_error(&error.code, &error.message);
            return 2;
        }
    };
    lease.publish_storage_locator(backend.diagnostic_locator());
    let listener = match Server::bind() {
        Ok(listener) => listener,
        Err(error) => {
            startup_error("database_unavailable", &format!("bind failed: {error}"));
            return 2;
        }
    };
    let port = listener.local_addr().map(|address| address.port()).unwrap_or(0);
    unsafe {
        libc::signal(libc::SIGTERM, request_stop as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, request_stop as *const () as libc::sighandler_t);
    }
    if let Some(parent) = environment.parent_pid {
        watch_parent(parent);
        if unsafe { libc::getppid() } != parent {
            startup_error("database_unavailable", "Storage supervisor exited during startup");
            return 2;
        }
    }
    let server = Server::new(Arc::clone(&backend), environment.token, false);
    let accept_server = Arc::clone(&server);
    std::thread::Builder::new()
        .name("storage-accept".into())
        .spawn(move || accept_server.serve(listener))
        .expect("accept thread");
    let ready = json!({"type": "storage.ready", "protocol": PROTOCOL_VERSION, "port": port, "backend": "sqlite"});
    let mut stdout = std::io::stdout();
    let _ = writeln!(stdout, "{ready}");
    let _ = stdout.flush();
    while !STOP.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(200));
    }
    server.stop();
    backend.close();
    lease.release();
    0
}

fn main() {
    let command = match parse_args(std::env::args().skip(1)) {
        Ok(command) => command,
        Err(diagnostic) => {
            eprintln!("{diagnostic}");
            std::process::exit(2);
        }
    };
    let code = match command {
        Command::Serve { root } => serve(root),
        Command::Unported => {
            for name in tofu_sql_authority::ops::unported_operations() {
                println!("{name}");
            }
            0
        }
    };
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_args_accepts_serve_root_and_unported() {
        assert_eq!(parse_args::<_, &str>([]), Ok(Command::Serve { root: None }));
        assert_eq!(parse_args(["serve"]), Ok(Command::Serve { root: None }));
        assert_eq!(
            parse_args(["--root", "/tmp/project"]),
            Ok(Command::Serve { root: Some(PathBuf::from("/tmp/project")) })
        );
        assert_eq!(
            parse_args(["serve", "--root", "/tmp/project"]),
            Ok(Command::Serve { root: Some(PathBuf::from("/tmp/project")) })
        );
        assert_eq!(
            parse_args(["--root=/tmp/project"]),
            Ok(Command::Serve { root: Some(PathBuf::from("/tmp/project")) })
        );
        assert_eq!(parse_args(["unported"]), Ok(Command::Unported));
        assert!(parse_args(["--root"]).is_err());
        assert!(parse_args(["--root", ""]).is_err());
        assert!(parse_args(["unknown"]).is_err());
        assert!(parse_args(["unported", "--root", "/tmp/x"]).is_err());
    }

    #[test]
    fn project_lease_writes_auditable_stamp_locator_and_stopped_state() {
        let dir = tempfile::tempdir().expect("tempdir");
        let data_dir = dir.path().join("data");
        std::fs::create_dir_all(&data_dir).expect("data dir");

        let mut lease = ProjectLease::acquire(&data_dir, None).expect("acquire");
        let lease_path = data_dir.join(".storage-sidecar-lease.json");
        let running: Value = serde_json::from_str(&std::fs::read_to_string(&lease_path).unwrap()).unwrap();
        assert_eq!(running["status"], "running");
        assert_eq!(running["owner_kind"], "storage_authority_sql");
        assert_eq!(running["owner_label"], "Storage sidecar");
        assert_eq!(running["pid"], std::process::id());
        assert_eq!(running["host"], hostname());

        // Contention must fail closed while held.
        let contended = ProjectLease::acquire(&data_dir, None);
        assert!(contended.is_err());

        lease.publish_storage_locator(json!({
            "format": "tofu.storage-locator/v1",
            "backend": "sqlite",
            "authority_path": data_dir.join("tofu.db").display().to_string(),
            "configured_path": data_dir.join("tofu.db").display().to_string(),
            "fastpath_active": false,
        }));
        let located: Value = serde_json::from_str(&std::fs::read_to_string(&lease_path).unwrap()).unwrap();
        assert_eq!(located["storage_locator"]["format"], "tofu.storage-locator/v1");
        assert!(
            located["storage_locator"]["published_unix_ms"].as_i64().unwrap()
                >= running["started_unix_ms"].as_i64().unwrap()
        );

        lease.release();
        let stopped: Value = serde_json::from_str(&std::fs::read_to_string(&lease_path).unwrap()).unwrap();
        assert_eq!(stopped["status"], "stopped");
        assert_eq!(stopped["lease_id"], running["lease_id"]);
        assert_eq!(stopped["storage_locator"], located["storage_locator"]);
        assert!(stopped["stopped_unix_ms"].as_i64().unwrap() >= running["started_unix_ms"].as_i64().unwrap());
    }

    #[test]
    fn project_lease_rejects_foreign_web_owner_but_admits_parent() {
        let dir = tempfile::tempdir().expect("tempdir");
        let data_dir = dir.path().join("data");
        std::fs::create_dir_all(&data_dir).expect("data dir");

        let server_lock = data_dir.join(".server.lock");
        std::fs::write(&server_lock, format!("{}@test-host\n", std::process::id())).unwrap();
        let web_lock = OpenOptions::new().read(true).write(true).open(&server_lock).unwrap();
        assert_eq!(unsafe { libc::flock(web_lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, 0);

        let rejected = ProjectLease::acquire(&data_dir, None);
        assert!(rejected.is_err());

        let mut admitted = ProjectLease::acquire(&data_dir, Some(std::process::id() as i32)).expect("parent admitted");
        admitted.release();
        unsafe { libc::flock(web_lock.as_raw_fd(), libc::LOCK_UN) };
    }
}
