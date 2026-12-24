//! Durable small lineage records and exact front installation primitives.
use crate::error::{Failure, OpResult, StorageError};
use serde_json::Value;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

const MAX_MANIFEST_BYTES: u64 = 65536;

fn parent_dir(path: &Path) -> &Path {
    path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."))
}

pub(super) fn io(error: std::io::Error) -> Failure {
    StorageError::new("database_unavailable", format!("Fastpath filesystem I/O failed: {error}")).into()
}
pub(super) fn appended(path: &Path, suffix: &str) -> PathBuf {
    let mut value = path.as_os_str().to_os_string();
    value.push(suffix);
    PathBuf::from(value)
}
pub(super) fn deadline(at: Instant) -> OpResult<()> {
    if Instant::now() >= at {
        return Err(StorageError::retryable("database_timeout", "SQLite backup deadline expired", 100).into());
    }
    Ok(())
}
pub(super) fn sync_dir(path: &Path) -> OpResult<()> {
    crate::platform::sync_directory(path).map_err(io)
}
pub(super) fn size(path: &Path) -> OpResult<u64> {
    match fs::metadata(path) {
        Ok(m) => Ok(m.len()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(e) => Err(io(e)),
    }
}
pub(super) fn load(path: &Path) -> OpResult<Option<Value>> {
    let not_regular = || -> Failure {
        StorageError::new("database_integrity", "fastpath manifest is not a bounded regular file").into()
    };
    #[cfg(not(unix))]
    if fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(not_regular());
    }
    let mut options = OpenOptions::new();
    options.read(true);
    crate::platform::set_open_nofollow(&mut options, true);
    let file = match options.open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        #[cfg(unix)]
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => return Err(not_regular()),
        Err(e) => return Err(io(e)),
    };
    let metadata = file.metadata().map_err(io)?;
    if !metadata.file_type().is_file() || metadata.len() > MAX_MANIFEST_BYTES {
        return Err(not_regular());
    }
    let mut bytes = Vec::new();
    file.take(MAX_MANIFEST_BYTES + 1).read_to_end(&mut bytes).map_err(io)?;
    if bytes.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(not_regular());
    }
    let value: Value = serde_json::from_slice(&bytes).map_err(|e| Failure::Internal(e.to_string()))?;
    if !value.is_object() {
        return Err(StorageError::new(
            "database_integrity",
            "fastpath manifest is invalid; refusing authority fallback",
        )
        .into());
    }
    Ok(Some(value))
}
pub(super) fn write_json(path: &Path, value: &Value) -> OpResult<()> {
    let temporary = appended(path, &format!(".new-{}", uuid::Uuid::new_v4().simple()));
    let mut options = OpenOptions::new();
    options.create_new(true).write(true);
    crate::platform::set_open_mode(&mut options, 0o600);
    crate::platform::set_open_nofollow(&mut options, true);
    let mut output = options.open(&temporary).map_err(io)?;
    let result = (|| {
        crate::platform::set_file_mode(&output, 0o600).map_err(io)?;
        output.write_all(&crate::json::dumps_sorted(value)).map_err(io)?;
        output.write_all(b"\n").map_err(io)?;
        output.sync_all().map_err(io)?;
        drop(output);
        #[cfg(test)]
        super::fault::check("manifest_replace")?;
        fs::rename(&temporary, path).map_err(io)?;
        sync_dir(parent_dir(path))
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}
pub(super) fn header(path: &Path) -> OpResult<Option<[u8; 32]>> {
    let mut input = match File::open(path) {
        Ok(v) => v,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io(e)),
    };
    let mut bytes = [0; 32];
    match input.read_exact(&mut bytes) {
        Ok(()) => Ok(Some(bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => Ok(None),
        Err(e) => Err(io(e)),
    }
}
pub(super) fn manifest_path(shadow: &Path, value: &Value, key: &str, default: &str) -> OpResult<PathBuf> {
    let name = value[key].as_str().unwrap_or(default);
    if Path::new(name).components().count() != 1
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
    {
        return Err(StorageError::new("database_integrity", "Invalid fastpath shadow artifact name").into());
    }
    Ok(shadow.join(name))
}
pub(super) fn copy_durable(source: &Path, destination: &Path, at: Instant) -> OpResult<()> {
    let source_symlink =
        || -> Failure { StorageError::new("database_integrity", "fastpath copy source must not be a symlink").into() };
    #[cfg(not(unix))]
    if fs::symlink_metadata(source).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(source_symlink());
    }
    if fs::symlink_metadata(destination).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(StorageError::new("database_integrity", "fastpath copy destination must not be a symlink").into());
    }
    let mut input_options = OpenOptions::new();
    input_options.read(true);
    crate::platform::set_open_nofollow(&mut input_options, true);
    let mut input = match input_options.open(source) {
        Ok(file) => file,
        #[cfg(unix)]
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => return Err(source_symlink()),
        Err(e) => return Err(io(e)),
    };
    if !input.metadata().map_err(io)?.file_type().is_file() {
        return Err(StorageError::new("database_integrity", "fastpath copy source must be a regular file").into());
    }
    let temporary = appended(destination, &format!(".copy-{}", uuid::Uuid::new_v4().simple()));
    let mut output_options = OpenOptions::new();
    output_options.create_new(true).write(true);
    crate::platform::set_open_mode(&mut output_options, 0o600);
    crate::platform::set_open_nofollow(&mut output_options, true);
    let mut output = output_options.open(&temporary).map_err(io)?;
    let result = (|| {
        crate::platform::set_file_mode(&output, 0o600).map_err(io)?;
        let mut buffer = vec![0; 8 * 1024 * 1024];
        loop {
            deadline(at)?;
            let n = input.read(&mut buffer).map_err(io)?;
            if n == 0 {
                break;
            }
            output.write_all(&buffer[..n]).map_err(io)?;
        }
        #[cfg(test)]
        super::fault::check("snapshot_sync")?;
        output.sync_all().map_err(io)?;
        drop(output);
        fs::rename(&temporary, destination).map_err(io)?;
        sync_dir(parent_dir(destination))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}
pub(super) fn link_replace(source: &Path, destination: &Path) -> OpResult<()> {
    if source == destination {
        return Ok(());
    }
    let temporary = appended(destination, &format!(".link-{}", uuid::Uuid::new_v4().simple()));
    fs::hard_link(source, &temporary).map_err(io)?;
    if let Err(error) = fs::rename(&temporary, destination) {
        let _ = fs::remove_file(&temporary);
        return Err(io(error));
    }
    Ok(())
}
pub(super) fn free_bytes(path: &Path) -> OpResult<u64> {
    crate::platform::volume_space(path).map(|space| space.available_bytes).map_err(io)
}
pub(super) fn require_capacity(path: &Path, bytes: u64) -> OpResult<()> {
    let reserve = (bytes / 20).clamp(1024 * 1024 * 1024, 8 * 1024 * 1024 * 1024);
    let required = (2 * 1024 * 1024 * 1024u64).max(bytes.saturating_add(reserve));
    if free_bytes(path)? < required {
        return Err(
            StorageError::new("database_unavailable", "Insufficient free space for fastpath authority copy").into()
        );
    }
    Ok(())
}

pub(super) fn reclaim_generations(shadow: &Path, snapshot: &Path, wal: &Path) -> OpResult<()> {
    let pattern = regex::Regex::new(r"^(?:snapshot-[0-9]+-[0-9a-f]{32}\.sqlite3|shadow-[0-9]+-[0-9a-f]{32}\.wal)$")
        .expect("owned generation names");
    for entry in fs::read_dir(shadow).map_err(io)? {
        let entry = entry.map_err(io)?;
        let path = entry.path();
        if path == snapshot || path == wal || !pattern.is_match(&entry.file_name().to_string_lossy()) {
            continue;
        }
        if entry.file_type().map_err(io)?.is_file() {
            fs::remove_file(path).map_err(io)?;
        }
    }
    sync_dir(shadow)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::Duration;

    fn at() -> Instant {
        Instant::now() + Duration::from_secs(30)
    }

    #[cfg(unix)]
    #[test]
    fn load_rejects_symlink_directory_and_oversized() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.json");
        fs::write(&target, b"{\"ok\":true}").unwrap();
        let link = dir.path().join("manifest.json");
        symlink(&target, &link).unwrap();
        assert!(matches!(load(&link), Err(Failure::Storage(e)) if e.code == "database_integrity"));

        let dangling = dir.path().join("dangling.json");
        symlink(dir.path().join("missing.json"), &dangling).unwrap();
        assert!(matches!(load(&dangling), Err(Failure::Storage(e)) if e.code == "database_integrity"));

        let subdir = dir.path().join("subdir");
        fs::create_dir(&subdir).unwrap();
        assert!(matches!(load(&subdir), Err(Failure::Storage(e)) if e.code == "database_integrity"));

        let prefix = b"{\"p\":\"";
        let suffix = b"\"}";
        let mut exact_bytes = Vec::with_capacity(65536);
        exact_bytes.extend_from_slice(prefix);
        exact_bytes.resize(65536 - suffix.len(), b'a');
        exact_bytes.extend_from_slice(suffix);
        let exact = dir.path().join("exact.json");
        fs::write(&exact, &exact_bytes).unwrap();
        assert!(load(&exact).unwrap().is_some());

        let mut oversized_bytes = Vec::with_capacity(65537);
        oversized_bytes.extend_from_slice(prefix);
        oversized_bytes.resize(65537 - suffix.len(), b'a');
        oversized_bytes.extend_from_slice(suffix);
        let oversized = dir.path().join("oversized.json");
        fs::write(&oversized, &oversized_bytes).unwrap();
        assert!(matches!(load(&oversized), Err(Failure::Storage(e)) if e.code == "database_integrity"));
    }

    #[cfg(unix)]
    #[test]
    fn write_json_writes_0o600_and_cleans_temp_on_error() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("manifest.json");
        write_json(&path, &json!({"generation": 1})).unwrap();
        let mode = fs::symlink_metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let blocked = dir.path().join("blocked");
        fs::create_dir(&blocked).unwrap();
        fs::write(blocked.join("keep"), b"x").unwrap();
        assert!(write_json(&blocked, &json!({"generation": 2})).is_err());
        assert!(fs::read_dir(dir.path()).unwrap().all(|e| !e.unwrap().file_name().to_string_lossy().contains(".new-")));
    }

    #[cfg(unix)]
    #[test]
    fn copy_durable_rejects_symlinks_and_writes_0o600() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("source.db");
        fs::write(&src, b"sqlite-payload").unwrap();

        let dest = dir.path().join("dest.db");
        copy_durable(&src, &dest, at()).unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"sqlite-payload");
        assert_eq!(fs::symlink_metadata(&dest).unwrap().permissions().mode() & 0o777, 0o600);

        // Overwriting an existing regular file succeeds atomically with 0o600.
        let src_updated = dir.path().join("source-updated.db");
        fs::write(&src_updated, b"updated-payload").unwrap();
        copy_durable(&src_updated, &dest, at()).unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"updated-payload");
        assert_eq!(fs::symlink_metadata(&dest).unwrap().permissions().mode() & 0o777, 0o600);

        let src_link = dir.path().join("src-link.db");
        symlink(&src, &src_link).unwrap();
        let dest_from_link = dir.path().join("dest-from-link.db");
        assert!(copy_durable(&src_link, &dest_from_link, at()).is_err());
        assert!(!dest_from_link.exists());

        let victim = dir.path().join("victim.db");
        fs::write(&victim, b"untouched").unwrap();
        let dest_link = dir.path().join("dest-link.db");
        symlink(&victim, &dest_link).unwrap();
        assert!(copy_durable(&src, &dest_link, at()).is_err());
        assert_eq!(fs::read(&victim).unwrap(), b"untouched");
        assert!(fs::symlink_metadata(&dest_link).unwrap().file_type().is_symlink());

        let missing = dir.path().join("missing-victim.db");
        let dest_dangling = dir.path().join("dest-dangling.db");
        symlink(&missing, &dest_dangling).unwrap();
        assert!(copy_durable(&src, &dest_dangling, at()).is_err());
        assert!(!missing.exists());

        let subdir = dir.path().join("dir-source");
        fs::create_dir(&subdir).unwrap();
        assert!(copy_durable(&subdir, &dir.path().join("dest-dir-src.db"), at()).is_err());

        assert!(fs::read_dir(dir.path()).unwrap().all(|e| !e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .contains(".copy-")));
    }

    #[test]
    fn link_replace_cleans_up_temporary_on_rename_failure() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("source.db");
        fs::write(&src, b"data").unwrap();

        let dest_dir = dir.path().join("nonempty");
        fs::create_dir(&dest_dir).unwrap();
        fs::write(dest_dir.join("keep"), b"x").unwrap();

        assert!(link_replace(&src, &dest_dir).is_err());
        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".link-"))
            .collect();
        assert!(leftovers.is_empty(), "leaked hard link temp files: {leftovers:?}");

        let dest = dir.path().join("target.db");
        fs::write(&dest, b"old").unwrap();
        link_replace(&src, &dest).unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"data");
        assert!(fs::read_dir(dir.path()).unwrap().all(|e| !e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .contains(".link-")));
    }
}
