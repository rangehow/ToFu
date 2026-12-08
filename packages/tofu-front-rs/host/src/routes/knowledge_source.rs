//! Write and remove Knowledge sources through the shared owner directories.
use std::fs::File;
use std::io::{self, Write};
use std::path::Path;

use rustix::fd::{AsFd, OwnedFd};
use rustix::fs::{fsync, openat, unlinkat, AtFlags, Mode, OFlags};
use tofu_knowledge_studio::knowledge::source_files::{
    knowledge_directory, validate_stored_name, FileArea,
};

pub(super) use tofu_knowledge_studio::knowledge::source_files::{open_asset, open_document_source};

/// Keep the source directory handle for cleanup even if a path is replaced.
pub(super) struct SourceCandidate {
    directory: OwnedFd,
    name: String,
}

impl SourceCandidate {
    fn unlink(&self) {
        let _ = unlinkat(self.directory.as_fd(), &self.name, AtFlags::empty());
        let _ = fsync(&self.directory);
    }

    pub(super) async fn remove(self) {
        let _ = tokio::task::spawn_blocking(move || self.unlink()).await;
    }
}

pub(super) fn write_candidate(
    data_dir: &Path,
    owner: i64,
    stored_name: String,
    bytes: &[u8],
) -> io::Result<SourceCandidate> {
    validate_stored_name(&stored_name)?;
    let directory = knowledge_directory(data_dir, owner, FileArea::Original, true)?;
    let mut file = File::from(openat(
        &directory,
        &stored_name,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?);
    // Only the storage transaction can expose this candidate to HTTP callers.
    let candidate = SourceCandidate {
        directory,
        name: stored_name,
    };
    if let Err(error) = file
        .write_all(bytes)
        .and_then(|_| file.sync_all())
        .and_then(|_| fsync(&candidate.directory).map_err(io::Error::from))
    {
        candidate.unlink();
        return Err(error);
    }
    Ok(candidate)
}

fn unlink_knowledge_file(
    data_dir: &Path,
    owner: i64,
    area: FileArea,
    stored_name: &str,
) -> io::Result<()> {
    validate_stored_name(stored_name)?;
    let directory = knowledge_directory(data_dir, owner, area, false)?;
    unlinkat(&directory, stored_name, AtFlags::empty())?;
    fsync(&directory)?;
    Ok(())
}

pub(super) fn unlink_original(data_dir: &Path, owner: i64, stored_name: &str) -> io::Result<()> {
    unlink_knowledge_file(data_dir, owner, FileArea::Original, stored_name)
}

pub(super) fn unlink_asset(data_dir: &Path, owner: i64, stored_name: &str) -> io::Result<()> {
    unlink_knowledge_file(data_dir, owner, FileArea::Asset, stored_name)
}
