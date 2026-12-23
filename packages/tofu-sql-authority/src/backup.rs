//! Online SQLite maintenance: verified project-local recovery copies and baseline.
//! Callers own the read lease and nonblocking backup lock; source connections may
//! belong to either the classic authority or a fastpath snapshot owner.

pub(crate) mod policy;

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rusqlite::{ffi, Connection};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::error::{Failure, OpResult, StorageError};
use crate::platform;
use crate::session::Session;

// Reuses the 64 KiB small-metadata bound from `lease.rs` / `fastpath/storage.rs`
// (`tofu.storage-backup.v1` is a single-artifact JSON object; `policy.rs` caps
// `publication_valid` even tighter at 16 KiB).
const MAX_MANIFEST_BYTES: u64 = 65536;

fn io(error: std::io::Error) -> Failure {
    Failure::Internal(error.to_string())
}

fn deadline(at: Instant, message: &str) -> OpResult<()> {
    if Instant::now() >= at {
        return Err(StorageError::retryable("database_timeout", message, 100).into());
    }
    Ok(())
}

fn appended(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

pub(crate) fn sync_directory(path: &Path) -> OpResult<()> {
    platform::sync_directory(path).map_err(io)
}

pub(crate) fn sync_file(path: &Path) -> OpResult<()> {
    File::open(path).map_err(io)?.sync_all().map_err(io)
}

pub(crate) fn load_manifest(path: &Path) -> OpResult<Option<Value>> {
    let unreadable =
        || -> Failure { StorageError::new("database_integrity", "backup checksum manifest is unreadable").into() };
    let manifest_path = appended(path, ".manifest.json");
    #[cfg(not(unix))]
    if fs::symlink_metadata(&manifest_path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err(unreadable());
    }
    let mut options = OpenOptions::new();
    options.read(true);
    platform::set_open_nofollow(&mut options, true);
    let file = match options.open(&manifest_path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(unreadable()),
    };
    let metadata = file.metadata().map_err(|_| unreadable())?;
    if !metadata.file_type().is_file() || metadata.len() > MAX_MANIFEST_BYTES {
        return Err(unreadable());
    }
    let mut bytes = Vec::new();
    file.take(MAX_MANIFEST_BYTES + 1).read_to_end(&mut bytes).map_err(|_| unreadable())?;
    if bytes.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(unreadable());
    }
    let value: Value = serde_json::from_slice(&bytes).map_err(|_| unreadable())?;
    if !value.is_object() {
        return Err(StorageError::new("database_integrity", "backup checksum manifest is invalid").into());
    }
    Ok(Some(value))
}

pub(crate) fn write_json(path: &Path, value: &Value) -> OpResult<()> {
    let replacement = appended(path, &format!(".new-{}", uuid::Uuid::new_v4().simple()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    platform::set_open_mode(&mut options, 0o600);
    platform::set_open_nofollow(&mut options, true);
    let mut file = options.open(&replacement).map_err(io)?;
    let result = (|| {
        platform::set_file_mode(&file, 0o600).map_err(io)?;
        file.write_all(&crate::json::dumps_sorted(value)).map_err(io)?;
        file.write_all(b"\n").map_err(io)?;
        file.sync_all().map_err(io)?;
        drop(file);
        fs::rename(&replacement, path).map_err(io)?;
        let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
        sync_directory(parent)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&replacement);
    }
    result
}

pub(crate) fn checksum(path: &Path, at: Instant) -> OpResult<String> {
    let mut input = File::open(path).map_err(io)?;
    let mut digest = Sha256::new();
    let mut buffer = vec![0; 4 * 1024 * 1024];
    let result = (|| loop {
        deadline(at, "Storage maintenance deadline expired")?;
        let count = input.read(&mut buffer).map_err(io)?;
        if count == 0 {
            return Ok(hex::encode(digest.finalize()));
        }
        digest.update(&buffer[..count]);
    })();
    platform::advise_dontneed(&input);
    result
}

pub(crate) fn timestamps() -> (String, String) {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    platform::format_utc_timestamps(now)
}

struct ManifestLock(File);

impl ManifestLock {
    fn acquire(manifest: &Path) -> OpResult<Self> {
        let lock_path = appended(manifest, ".lock");
        let invalid = || -> Failure {
            StorageError::new("database_integrity", "backup manifest lock must be a regular file").into()
        };
        #[cfg(not(unix))]
        if fs::symlink_metadata(&lock_path).is_ok_and(|meta| meta.file_type().is_symlink()) {
            return Err(invalid());
        }
        let mut options = OpenOptions::new();
        options.write(true).create(true).truncate(false);
        platform::set_open_mode(&mut options, 0o600);
        platform::set_open_nofollow(&mut options, true);
        let file = match options.open(&lock_path) {
            Ok(file) => file,
            #[cfg(unix)]
            Err(error) if error.raw_os_error() == Some(libc::ELOOP) => return Err(invalid()),
            Err(error) => return Err(io(error)),
        };
        if !file.metadata().map_err(io)?.file_type().is_file() {
            return Err(invalid());
        }
        // json_store.locked_path also degrades on filesystems without flock;
        // the caller's backup lock still excludes concurrent local jobs.
        let _ = platform::lock_exclusive(&file);
        Ok(Self(file))
    }
}

impl Drop for ManifestLock {
    fn drop(&mut self) {
        platform::unlock_file(&self.0);
    }
}

pub(crate) fn job(temporary: &Path, source: &Path, state: &str, estimate: u64, pages: Option<i32>) -> OpResult<()> {
    let _lock = ManifestLock::acquire(&appended(temporary, ".job.json"))?;
    let mut value = json!({"version":1,"pid":std::process::id(),"source":source,
        "temporary_path":temporary,"state":state,"updated_at":SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs_f64(),
        "estimated_bytes":estimate});
    if let Some(pages) = pages {
        value["total_pages"] = json!(pages);
    }
    write_json(&appended(temporary, ".job.json"), &value)
}

fn unlink(path: &Path) -> OpResult<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(io(error)),
    }
}

pub(crate) fn retire_job(path: &Path) -> OpResult<()> {
    unlink(&appended(path, ".job.json"))?;
    unlink(&appended(path, ".job.json.lock"))
}

pub(crate) fn cleanup(path: &Path) -> OpResult<()> {
    let mut failure = None;
    let mut attempt = |result: OpResult<()>| {
        if let Err(error) = result {
            failure.get_or_insert(error);
        }
    };
    attempt(unlink(path));
    attempt(unlink(&appended(path, "-wal")));
    attempt(unlink(&appended(path, "-shm")));
    attempt(retire_job(path));
    match failure {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

fn finish_backup_attempt(
    result: OpResult<Value>,
    temporary: &Path,
    target: &Path,
    manifest_path: &Path,
) -> OpResult<Value> {
    if result.is_ok() {
        retire_job(temporary)?;
        return result;
    }
    let _ = cleanup(temporary);
    if target.exists() && !manifest_path.exists() {
        let _ = unlink(target);
    }
    let _ = retire_job(temporary);
    result
}

fn copy(
    source: &Connection,
    destination: &Connection,
    at: Instant,
    complete: impl FnOnce(i32) -> OpResult<()>,
) -> OpResult<()> {
    struct Copy(*mut ffi::sqlite3_backup);
    impl Drop for Copy {
        fn drop(&mut self) {
            unsafe {
                ffi::sqlite3_backup_finish(self.0);
            }
        }
    }
    // The two Connections outlive Copy; no other call accesses their handles
    // while sqlite3_backup_step owns the destination connection.
    let backup =
        unsafe { ffi::sqlite3_backup_init(destination.handle(), c"main".as_ptr(), source.handle(), c"main".as_ptr()) };
    if backup.is_null() {
        return Err(rusqlite::Error::SqliteFailure(
            unsafe { ffi::Error::new(ffi::sqlite3_errcode(destination.handle())) },
            None,
        )
        .into());
    }
    let backup = Copy(backup);
    loop {
        let status = unsafe { ffi::sqlite3_backup_step(backup.0, 4096) };
        deadline(at, "SQLite backup deadline expired")?;
        match status {
            ffi::SQLITE_DONE => {
                complete(unsafe { ffi::sqlite3_backup_pagecount(backup.0) })?;
                return Ok(());
            }
            ffi::SQLITE_OK => {}
            ffi::SQLITE_BUSY | ffi::SQLITE_LOCKED => std::thread::sleep(Duration::from_millis(10)),
            code => return Err(rusqlite::Error::SqliteFailure(ffi::Error::new(code), None).into()),
        }
    }
}

/// Publish a copy without assuming the source's physical location. The caller
/// must not wrap this in a write transaction or hold an uncheckpointed fastpath
/// pin beyond its own owner-defined lifecycle.
pub fn backup_from_connection(
    source: &Connection,
    authority_path: &Path,
    data_dir: &Path,
    project_root: &Path,
    at: Instant,
) -> OpResult<Value> {
    backup_from_connection_with_mode(source, authority_path, data_dir, project_root, at, None)
}

pub fn backup_from_connection_with_mode(
    source: &Connection,
    authority_path: &Path,
    data_dir: &Path,
    project_root: &Path,
    at: Instant,
    source_mode: Option<&str>,
) -> OpResult<Value> {
    let backups = data_dir.join("backups");
    fs::create_dir_all(&backups).map_err(io)?;
    let reclaimed = policy::reclaim(&backups)?;
    let (stamp, _) = timestamps();
    let id = uuid::Uuid::new_v4().simple().to_string();
    let target = backups.join(format!("storage-sqlite-{stamp}-{}.sqlite3", &id[..8]));
    let target_name = target
        .file_name()
        .ok_or_else(|| Failure::Internal("backup target path has no file name".into()))?
        .to_string_lossy()
        .into_owned();
    let temporary = backups.join(format!(".{target_name}.tmp-{}", uuid::Uuid::new_v4().simple()));
    if target.exists() {
        return Err(StorageError::new("database_conflict", "Backup target already exists").into());
    }
    let manifest_path = appended(&target, ".manifest.json");
    let result = (|| {
        let count: u64 = source.query_row("PRAGMA page_count", [], |row| row.get(0))?;
        let size: u64 = source.query_row("PRAGMA page_size", [], |row| row.get(0))?;
        let capacity = policy::capacity(&backups, count * size)?;
        job(&temporary, authority_path, "copying", count * size, None)?;
        {
            let destination = Connection::open(&temporary)?;
            destination.busy_timeout(Duration::from_millis(2000))?;
            destination.progress_handler(10_000, Some(move || Instant::now() >= at));
            copy(source, &destination, at, |pages| {
                job(&temporary, authority_path, "verifying", count * size, Some(pages))
            })?;
            let integrity = destination.query_row("PRAGMA integrity_check", [], |row| row.get::<_, String>(0));
            match integrity {
                Err(_) if Instant::now() >= at => {
                    return Err(StorageError::retryable(
                        "database_timeout",
                        "SQLite backup verification deadline expired",
                        100,
                    )
                    .into())
                }
                Err(error) => return Err(error.into()),
                Ok(value) if value != "ok" => {
                    return Err(StorageError::new("database_integrity", "SQLite backup verification failed").into())
                }
                Ok(_) => {}
            }
            destination.close().map_err(|(_, error)| Failure::Sqlite(error))?;
        }
        File::open(&temporary).map_err(io)?.sync_all().map_err(io)?;
        let bytes = fs::metadata(&temporary).map_err(io)?.len();
        let sha256 = checksum(&temporary, at)?;
        fs::rename(&temporary, &target).map_err(io)?;
        sync_directory(&backups)?;
        let mut manifest = json!({
            "format": "tofu.storage-backup.v1",
            "backend": "sqlite",
            "created_at": timestamps().1,
            "artifact": target_name,
            "bytes": bytes,
            "sha256": sha256,
            "integrity": "ok"
        });
        if let Some(mode) = source_mode {
            manifest["source_mode"] = json!(mode);
        }
        write_json(&manifest_path, &manifest)?;
        let pruned = policy::prune(&backups, &target)?;
        let relative = |path: &Path| {
            if project_root == Path::new(".") && !path.is_absolute() {
                return Ok(path.strip_prefix(project_root).unwrap_or(path).to_string_lossy().into_owned());
            }
            path.strip_prefix(project_root)
                .map(|p| p.to_string_lossy().into_owned())
                .map_err(|e| Failure::Internal(e.to_string()))
        };
        let mut result = capacity;
        let object = result
            .as_object_mut()
            .ok_or_else(|| Failure::Internal("backup capacity report is not an object".into()))?;
        object.insert("ok".into(), json!(true));
        object.insert("backup".into(), json!(relative(&target)?));
        object.insert("manifest".into(), json!(relative(&manifest_path)?));
        object.insert("bytes".into(), json!(bytes));
        object.insert("sha256".into(), json!(sha256));
        object.insert("reclaimed_temp_artifacts".into(), json!(reclaimed));
        object.insert("pruned".into(), json!(pruned));
        Ok(result)
    })();
    finish_backup_attempt(result, &temporary, &target, &manifest_path)
}

/// Copy a source path whose lifetime/fastpath pin is owned by the caller.
pub fn backup_from_path(
    source_path: &Path,
    authority_path: &Path,
    data_dir: &Path,
    project_root: &Path,
    at: Instant,
) -> OpResult<Value> {
    let connection = Connection::open_with_flags(source_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    connection.busy_timeout(at.saturating_duration_since(Instant::now()))?;
    connection.progress_handler(1000, Some(move || Instant::now() >= at));
    backup_from_connection(&connection, authority_path, data_dir, project_root, at)
}

pub fn baseline(session: &Session<'_>, authority_path: &Path, at: Instant) -> OpResult<Value> {
    let rows = session.fetch_all("SELECT name, type, sql FROM sqlite_master WHERE type IN ('table', 'index') AND name NOT LIKE 'sqlite_%' ORDER BY type, name", &[])?;
    let mut tables = Vec::new();
    let mut indexes = Vec::new();
    for row in &rows {
        if row.text("type") == "index" {
            indexes.push(row.text("name"));
            continue;
        }
        deadline(at, "Storage baseline deadline expired")?;
        let identifier = row.text("name").replace('"', "\"\"");
        let count = session
            .fetch_one(&format!("SELECT COUNT(*) AS count FROM \"{identifier}\""), &[])?
            .ok_or_else(|| Failure::Internal("baseline COUNT query returned no row".into()))?
            .int("count")?;
        tables.push(json!({"name":row.text("name"),"rows":count}));
    }
    let version = session
        .fetch_one("SELECT meta_value FROM storage_meta WHERE meta_key = ?", &crate::params!["schema_version"])?;
    let version = version.map(|row| row.int("meta_value")).transpose()?;
    Ok(json!({"backend":"sqlite","schema_version":version,"tables":tables,"indexes":indexes,
        "database_bytes":fs::metadata(authority_path).map_err(io)?.len()}))
}

#[cfg(test)]
mod tests;

#[cfg(all(test, unix))]
mod atomic_io_tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    #[test]
    fn manifest_lock_rejects_symlink_and_sets_0o600() {
        let dir = tempfile::tempdir().unwrap();
        let manifest = dir.path().join("job.json");
        let lock = ManifestLock::acquire(&manifest).unwrap();
        let lock_path = appended(&manifest, ".lock");
        assert_eq!(fs::symlink_metadata(&lock_path).unwrap().permissions().mode() & 0o777, 0o600);
        drop(lock);

        let victim = dir.path().join("victim.lock");
        fs::write(&victim, b"keep").unwrap();
        let manifest2 = dir.path().join("job2.json");
        symlink(&victim, appended(&manifest2, ".lock")).unwrap();
        assert!(ManifestLock::acquire(&manifest2).is_err());
        assert_eq!(fs::read(&victim).unwrap(), b"keep");

        let missing = dir.path().join("missing.lock");
        let manifest3 = dir.path().join("job3.json");
        symlink(&missing, appended(&manifest3, ".lock")).unwrap();
        assert!(ManifestLock::acquire(&manifest3).is_err());
        assert!(!missing.exists());

        let manifest4 = dir.path().join("job4.json");
        fs::create_dir(appended(&manifest4, ".lock")).unwrap();
        assert!(ManifestLock::acquire(&manifest4).is_err());
    }

    #[test]
    fn load_manifest_rejects_symlink_directory_and_oversized() {
        let dir = tempfile::tempdir().unwrap();
        let absent = dir.path().join("absent.sqlite3");
        assert!(load_manifest(&absent).unwrap().is_none());

        let target = dir.path().join("real.json");
        fs::write(&target, b"{\"ok\":true}").unwrap();
        let artifact = dir.path().join("backup.sqlite3");
        symlink(&target, appended(&artifact, ".manifest.json")).unwrap();
        assert!(matches!(load_manifest(&artifact), Err(Failure::Storage(e)) if e.code == "database_integrity"));

        let dangling_art = dir.path().join("dangling.sqlite3");
        symlink(dir.path().join("missing.json"), appended(&dangling_art, ".manifest.json")).unwrap();
        assert!(matches!(load_manifest(&dangling_art), Err(Failure::Storage(e)) if e.code == "database_integrity"));

        let dir_art = dir.path().join("dir.sqlite3");
        fs::create_dir(appended(&dir_art, ".manifest.json")).unwrap();
        assert!(matches!(load_manifest(&dir_art), Err(Failure::Storage(e)) if e.code == "database_integrity"));

        let prefix = b"{\"p\":\"";
        let suffix = b"\"}";
        let mut exact_bytes = Vec::with_capacity(65536);
        exact_bytes.extend_from_slice(prefix);
        exact_bytes.resize(65536 - suffix.len(), b'a');
        exact_bytes.extend_from_slice(suffix);
        let exact_art = dir.path().join("exact.sqlite3");
        fs::write(appended(&exact_art, ".manifest.json"), &exact_bytes).unwrap();
        assert!(load_manifest(&exact_art).unwrap().is_some());

        let mut oversized_bytes = Vec::with_capacity(65537);
        oversized_bytes.extend_from_slice(prefix);
        oversized_bytes.resize(65537 - suffix.len(), b'a');
        oversized_bytes.extend_from_slice(suffix);
        let oversized_art = dir.path().join("oversized.sqlite3");
        fs::write(appended(&oversized_art, ".manifest.json"), &oversized_bytes).unwrap();
        assert!(matches!(load_manifest(&oversized_art), Err(Failure::Storage(e)) if e.code == "database_integrity"));
    }

    #[test]
    fn write_json_ignores_preplanted_new_symlink_and_sets_0o600() {
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("victim");
        fs::write(&victim, b"untouched").unwrap();
        let target = dir.path().join("manifest.json");
        symlink(&victim, appended(&target, ".new")).unwrap();

        write_json(&target, &json!({"ok": true})).unwrap();
        assert_eq!(fs::read(&victim).unwrap(), b"untouched");
        let meta = fs::symlink_metadata(&target).unwrap();
        assert!(meta.file_type().is_file());
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);

        let blocked = dir.path().join("blocked");
        fs::create_dir(&blocked).unwrap();
        fs::write(blocked.join("keep"), b"x").unwrap();
        assert!(write_json(&blocked, &json!({"ok": true})).is_err());
        assert!(fs::read_dir(dir.path()).unwrap().all(|e| !e.unwrap().file_name().to_string_lossy().contains(".new-")));
    }
}
