//! The API host's existing private Codex credential file and locks.

use serde_json::Value;
use std::fs::{File, OpenOptions};
use std::path::Path;
use tofu_oauth::token_store::token_store_prepare_save;

/// Replace the record while its write lock is held.
pub(super) fn write_record(directory: &Path, record: &Value, now: f64) -> Option<()> {
    let written = token_store_prepare_save(Some(record), now);
    let file = tempfile::NamedTempFile::new_in(directory).ok()?;
    serde_json::to_writer(file.as_file(), written["payload"].as_object()?).ok()?;
    file.as_file().sync_all().ok()?;
    file.persist(directory.join("codex.json")).ok()?;
    #[cfg(unix)]
    File::open(directory).ok()?.sync_all().ok()?;
    Some(())
}

/// Write a shared Codex reference (never persists borrowed access/refresh/id tokens).
pub(super) fn write_shared_reference(directory: &Path, record: &Value, now: f64) -> Option<()> {
    let mut obj = record.as_object()?.clone();
    obj.remove("access_token");
    obj.remove("refresh_token");
    obj.remove("id_token");
    let secs = if now.is_finite() && now >= 0.0 {
        now as i64
    } else {
        0
    };
    let ts = chrono::DateTime::<chrono::Utc>::from_timestamp(secs, 0)
        .map(|dt| dt.format("%Y-%m-%dT%H:%M:%SZ").to_string())
        .unwrap_or_else(|| "1970-01-01T00:00:00Z".to_owned());
    obj.insert("_saved_at".to_owned(), Value::String(ts));
    let file = tempfile::NamedTempFile::new_in(directory).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = file
            .as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600));
    }
    serde_json::to_writer(file.as_file(), &obj).ok()?;
    file.as_file().sync_all().ok()?;
    file.persist(directory.join("codex.json")).ok()?;
    #[cfg(unix)]
    File::open(directory).ok()?.sync_all().ok()?;
    Some(())
}

/// Write a generic host OAuth token file (e.g. `claude.json`) atomically with 0600 mode.
pub(super) fn write_provider_record(
    directory: &Path,
    provider: &str,
    record: &Value,
    now: f64,
) -> Option<()> {
    if !matches!(provider, "claude" | "codex" | "kimi") {
        return None;
    }
    if provider == "codex" {
        return write_record(directory, record, now);
    }
    let written = token_store_prepare_save(Some(record), now);
    let file = tempfile::NamedTempFile::new_in(directory).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = file
            .as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600));
    }
    serde_json::to_writer(file.as_file(), written["payload"].as_object()?).ok()?;
    file.as_file().sync_all().ok()?;
    file.persist(directory.join(format!("{provider}.json")))
        .ok()?;
    #[cfg(unix)]
    File::open(directory).ok()?.sync_all().ok()?;
    Some(())
}

pub(super) fn lock_file(path: &Path) -> Option<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use rustix::fs::OFlags;
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32);
    }
    let file = options.open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    fs2::FileExt::lock_exclusive(&file).ok()?;
    Some(file)
}
