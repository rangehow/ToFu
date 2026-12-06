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
