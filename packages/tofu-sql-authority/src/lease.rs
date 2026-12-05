//! Process-held exclusive project lease (`lib/storage/preflight.py::ProjectLease`).
//!
//! Shared between the resident `serve` authority and the offline SQLite
//! maintenance CLI commands (`status`, `preflight`, `backup`, `baseline`,
//! `integrity-check`, `restore`, `retire-fastpath`).

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};

use crate::error::StorageError;
use crate::server::PROTOCOL_VERSION;

pub(crate) const PROJECT_LOCK_FILE: &str = ".storage-sidecar.lock";

/// Hold an existing project lease against writers without creating or stamping a lock.
pub(crate) fn lock_existing_for_readonly(data_dir: &Path) -> Result<Option<File>, StorageError> {
    let lock = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(data_dir.join(PROJECT_LOCK_FILE))
    {
        Ok(lock) => lock,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(StorageError::new("database_unavailable", "Cannot read the storage project lease")),
    };
    if !lock.metadata().is_ok_and(|metadata| metadata.is_file()) {
        return Err(StorageError::new("database_unavailable", "Storage project lease is not a regular file"));
    }
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } != 0 {
        return Err(StorageError::new("database_forbidden", "Another storage sidecar holds the project lease"));
    }
    Ok(Some(lock))
}

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|duration| duration.as_millis() as i64).unwrap_or(0)
}

pub fn hostname() -> String {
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
/// and credential-free diagnostic locator (`lib/storage/preflight.py`).
pub struct ProjectLease {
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

    pub fn acquire(data_dir: &Path, expected_parent_pid: Option<i32>) -> Result<Self, StorageError> {
        Self::acquire_with_owner(data_dir, expected_parent_pid, "storage_authority_sql", "Storage sidecar")
    }

    pub fn acquire_with_owner(
        data_dir: &Path,
        expected_parent_pid: Option<i32>,
        owner_kind: &str,
        owner_label: &str,
    ) -> Result<Self, StorageError> {
        assert_server_owner_is_parent(data_dir, expected_parent_pid)?;
        let mut lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(data_dir.join(PROJECT_LOCK_FILE))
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
        stamp.insert("owner_kind".into(), json!(owner_kind));
        stamp.insert("owner_label".into(), json!(owner_label));
        stamp.insert("implementation".into(), json!("rust"));
        stamp.insert("protocol".into(), json!(PROTOCOL_VERSION));
        if let Err(error) = Self::write_stamp(&lease_path, &stamp) {
            eprintln!("storage lease stamp write failed: {error}");
        }
        Ok(Self { lock, lease_path, stamp, released: false })
    }

    pub fn publish_storage_locator(&mut self, mut locator: Value) {
        if let Some(object) = locator.as_object_mut() {
            object.insert("published_unix_ms".into(), json!(now_ms()));
        }
        self.stamp.insert("storage_locator".into(), locator);
        if let Err(error) = Self::write_stamp(&self.lease_path, &self.stamp) {
            eprintln!("storage locator publish failed: {error}");
        }
    }

    pub fn release(&mut self) {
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

#[cfg(test)]
mod tests {
    use super::*;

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
