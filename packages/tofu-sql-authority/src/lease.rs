//! Process-held exclusive project lease (`packages/tofu-storage-client/src`).
//!
//! Shared between the resident `serve` authority and the offline SQLite
//! maintenance CLI commands (`status`, `preflight`, `backup`, `baseline`,
//! `integrity-check`, `restore`, `retire-fastpath`).

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};

use crate::error::StorageError;
use crate::platform;
use crate::server::PROTOCOL_VERSION;

pub(crate) const PROJECT_LOCK_FILE: &str = ".storage-sidecar.lock";
#[cfg(unix)]
const MAX_STATE_FILE_BYTES: u64 = 65536;

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|duration| duration.as_millis() as i64).unwrap_or(0)
}

pub fn hostname() -> String {
    platform::hostname()
}

#[cfg(unix)]
fn proc_start_ticks(pid: i64) -> Option<i64> {
    if pid <= 0 {
        return None;
    }
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after_comm = stat.rsplit_once(')')?.1;
    after_comm.split_whitespace().nth(19)?.parse::<i64>().ok()
}

#[cfg(unix)]
fn process_matches(pid: Option<i64>, ticks: Option<i64>) -> bool {
    let (Some(pid), Some(ticks)) = (pid, ticks) else {
        return false;
    };
    if pid <= 0 || ticks <= 0 {
        return false;
    }
    if !platform::pid_signalable_alive(pid as i32) {
        return false;
    }
    proc_start_ticks(pid) == Some(ticks)
}

#[cfg(unix)]
fn read_private_state_file(state_path: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let mut options = OpenOptions::new();
    options.read(true);
    platform::set_open_nofollow(&mut options, true);
    let file = options.open(state_path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.file_type().is_file() || (meta.mode() & 0o077) != 0 || meta.len() == 0 || meta.len() > MAX_STATE_FILE_BYTES
    {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_STATE_FILE_BYTES + 1).read_to_end(&mut bytes).ok()?;
    if bytes.is_empty() || bytes.len() as u64 > MAX_STATE_FILE_BYTES {
        return None;
    }
    String::from_utf8(bytes).ok()
}

#[cfg(unix)]
fn serves_web_owner(state_path: &Path, service_id: &str, host_pid: i32, web_pid: i32) -> bool {
    let Some(raw) = read_private_state_file(state_path) else {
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

#[cfg(not(unix))]
fn serves_web_owner(_state_path: &Path, _service_id: &str, _host_pid: i32, _web_pid: i32) -> bool {
    false
}

fn assert_server_owner_is_parent(data_dir: &Path, expected_parent_pid: Option<i32>) -> Result<(), StorageError> {
    let unavailable = || StorageError::new("database_unavailable", "A Web process still owns project storage");
    let server_lock = data_dir.join(".server.lock");
    #[cfg(not(unix))]
    if std::fs::symlink_metadata(&server_lock).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err(unavailable());
    }
    let mut options = OpenOptions::new();
    options.read(true);
    platform::set_open_nofollow(&mut options, true);
    let mut handle = match options.open(&server_lock) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err(unavailable()),
    };
    if !handle.metadata().map(|meta| meta.is_file()).unwrap_or(false) {
        return Err(unavailable());
    }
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
    if platform::try_lock_exclusive(&handle).is_err() {
        return Err(StorageError::new("database_unavailable", "A Web process still owns project storage"));
    }
    platform::unlock_file(&handle);
    Ok(())
}

/// `ProjectLease`: process-held exclusive OS lock plus atomic auditable stamp
/// and credential-free diagnostic locator (`packages/tofu-storage-client/src`).
pub struct ProjectLease {
    lock: File,
    lease_path: PathBuf,
    stamp: Map<String, Value>,
    released: bool,
}

impl ProjectLease {
    fn write_stamp(lease_path: &Path, stamp: &Map<String, Value>) -> std::io::Result<()> {
        if std::fs::symlink_metadata(lease_path).is_ok_and(|meta| meta.file_type().is_symlink()) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "storage lease stamp must not be a symlink",
            ));
        }
        let mut temp_name = lease_path.as_os_str().to_os_string();
        temp_name.push(format!(".new-{}", uuid::Uuid::new_v4().simple()));
        let replacement = PathBuf::from(temp_name);
        let encoded = serde_json::to_vec(stamp).map_err(std::io::Error::other)?;
        let mut options = OpenOptions::new();
        options.create_new(true).write(true);
        platform::set_open_mode(&mut options, 0o600);
        platform::set_open_nofollow(&mut options, true);
        let mut stream = options.open(&replacement)?;
        let result = (|| {
            platform::set_file_mode(&stream, 0o600)?;
            stream.write_all(&encoded)?;
            stream.flush()?;
            stream.sync_all()?;
            drop(stream);
            std::fs::rename(&replacement, lease_path)?;
            let parent = lease_path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
            platform::sync_directory(parent)
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&replacement);
        }
        result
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
        let lock_path = data_dir.join(PROJECT_LOCK_FILE);
        #[cfg(not(unix))]
        if std::fs::symlink_metadata(&lock_path).is_ok_and(|meta| meta.file_type().is_symlink()) {
            return Err(StorageError::new("database_unavailable", "storage project lease is unavailable"));
        }
        let mut lock_options = OpenOptions::new();
        lock_options.create(true).truncate(false).read(true).write(true);
        platform::set_open_mode(&mut lock_options, 0o600);
        platform::set_open_nofollow(&mut lock_options, true);
        let mut lock = lock_options
            .open(&lock_path)
            .map_err(|_| StorageError::new("database_unavailable", "storage project lease is unavailable"))?;
        if !lock.metadata().map(|meta| meta.is_file()).unwrap_or(false) {
            return Err(StorageError::new("database_unavailable", "storage project lease is unavailable"));
        }
        if lock.seek(SeekFrom::End(0)).unwrap_or(0) == 0 {
            let _ = lock.write_all(&[0u8]);
            let _ = lock.flush();
        }
        let _ = lock.seek(SeekFrom::Start(0));
        if platform::try_lock_exclusive(&lock).is_err() {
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
        platform::unlock_file(&self.lock);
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
        assert!(platform::try_lock_exclusive(&web_lock).is_ok());

        let rejected = ProjectLease::acquire(&data_dir, None);
        assert!(rejected.is_err());

        let mut admitted = ProjectLease::acquire(&data_dir, Some(std::process::id() as i32)).expect("parent admitted");
        admitted.release();
        platform::unlock_file(&web_lock);
    }

    #[cfg(unix)]
    #[test]
    fn project_lease_rejects_symlinked_lock_server_lock_and_stamp() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().expect("tempdir");

        // Symlinked .storage-sidecar.lock
        let lock_dir = dir.path().join("lock_case");
        std::fs::create_dir_all(&lock_dir).unwrap();
        let outside_lock = dir.path().join("outside.lock");
        std::fs::write(&outside_lock, b"keep").unwrap();
        symlink(&outside_lock, lock_dir.join(PROJECT_LOCK_FILE)).unwrap();
        assert!(ProjectLease::acquire(&lock_dir, None).is_err());
        assert_eq!(std::fs::read(&outside_lock).unwrap(), b"keep");

        // Dangling symlinked .server.lock
        let dangling_dir = dir.path().join("dangling_server");
        std::fs::create_dir_all(&dangling_dir).unwrap();
        symlink(dir.path().join("does-not-exist"), dangling_dir.join(".server.lock")).unwrap();
        assert!(ProjectLease::acquire(&dangling_dir, None).is_err());

        // Symlinked .server.lock pointing at parent-owned file
        let server_dir = dir.path().join("server_case");
        std::fs::create_dir_all(&server_dir).unwrap();
        let outside_server = dir.path().join("outside-server.lock");
        std::fs::write(&outside_server, format!("{}@host\n", std::process::id())).unwrap();
        symlink(&outside_server, server_dir.join(".server.lock")).unwrap();
        assert!(ProjectLease::acquire(&server_dir, Some(std::process::id() as i32)).is_err());

        // Directory at .server.lock
        let dir_lock_case = dir.path().join("dir_server");
        std::fs::create_dir_all(dir_lock_case.join(".server.lock")).unwrap();
        assert!(assert_server_owner_is_parent(&dir_lock_case, None).is_err());

        // Symlinked stamp file
        let stamp_dir = dir.path().join("stamp_case");
        std::fs::create_dir_all(&stamp_dir).unwrap();
        let outside_stamp = dir.path().join("outside-stamp.json");
        std::fs::write(&outside_stamp, b"keep-stamp").unwrap();
        let stamp_path = stamp_dir.join(".storage-sidecar-lease.json");
        symlink(&outside_stamp, &stamp_path).unwrap();
        assert!(ProjectLease::write_stamp(&stamp_path, &Map::new()).is_err());
        assert_eq!(std::fs::read(&outside_stamp).unwrap(), b"keep-stamp");
    }

    #[cfg(unix)]
    #[test]
    fn write_stamp_uses_unique_temp_and_0o600_mode() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let dir = tempfile::tempdir().expect("tempdir");
        let data_dir = dir.path().join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let victim = dir.path().join("victim");
        std::fs::write(&victim, b"untouched").unwrap();

        let stamp_path = data_dir.join(".storage-sidecar-lease.json");
        symlink(&victim, stamp_path.with_extension("new")).unwrap();

        let mut stamp = Map::new();
        stamp.insert("status".into(), json!("running"));
        ProjectLease::write_stamp(&stamp_path, &stamp).unwrap();

        assert_eq!(std::fs::read(&victim).unwrap(), b"untouched");
        let meta = std::fs::symlink_metadata(&stamp_path).unwrap();
        assert!(meta.file_type().is_file());
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        let leftovers: Vec<_> = std::fs::read_dir(&data_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".new-"))
            .collect();
        assert!(leftovers.is_empty(), "unexpected leftover temp files: {leftovers:?}");
    }

    #[cfg(unix)]
    #[test]
    fn serves_web_owner_rejects_symlink_and_oversized_state() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("target.json");
        std::fs::write(&target, b"{}").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();

        let link = dir.path().join("state-link.json");
        symlink(&target, &link).unwrap();
        assert!(!serves_web_owner(&link, "svc", 1, 1));

        let oversized = dir.path().join("oversized.json");
        std::fs::write(&oversized, vec![b' '; 65537]).unwrap();
        std::fs::set_permissions(&oversized, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(!serves_web_owner(&oversized, "svc", 1, 1));

        let exact = dir.path().join("exact.json");
        std::fs::write(&exact, vec![b' '; 65536]).unwrap();
        std::fs::set_permissions(&exact, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(read_private_state_file(&exact).map(|s| s.len()), Some(65536));
        assert!(read_private_state_file(&oversized).is_none());
        assert!(read_private_state_file(&link).is_none());

        let wide = dir.path().join("wide.json");
        std::fs::write(&wide, b"{}").unwrap();
        std::fs::set_permissions(&wide, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read_private_state_file(&wide).is_none());

        let empty = dir.path().join("empty.json");
        std::fs::write(&empty, b"").unwrap();
        std::fs::set_permissions(&empty, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(read_private_state_file(&empty).is_none());

        let subdir = dir.path().join("state-dir");
        std::fs::create_dir(&subdir).unwrap();
        std::fs::set_permissions(&subdir, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(read_private_state_file(&subdir).is_none());

        let blocked = dir.path().join("blocked-stamp");
        std::fs::create_dir(&blocked).unwrap();
        std::fs::write(blocked.join("keep"), b"x").unwrap();
        assert!(ProjectLease::write_stamp(&blocked, &Map::new()).is_err());
        assert!(std::fs::read_dir(dir.path()).unwrap().all(|e| !e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .contains(".new-")));
    }
}
