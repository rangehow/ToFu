//! Write and remove Knowledge sources through the shared owner directories.
#[cfg(unix)]
use std::fs::File;
#[cfg(not(unix))]
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::Path;
#[cfg(not(unix))]
use std::path::PathBuf;

#[cfg(unix)]
use rustix::fd::{AsFd, OwnedFd};
#[cfg(unix)]
use rustix::fs::{fsync, openat, unlinkat, AtFlags, Mode, OFlags};
#[cfg(unix)]
use tofu_knowledge_studio::knowledge::source_files::knowledge_directory;
#[cfg(not(unix))]
use tofu_knowledge_studio::knowledge::source_files::knowledge_directory_path;
use tofu_knowledge_studio::knowledge::source_files::{validate_stored_name, FileArea};

pub(super) use tofu_knowledge_studio::knowledge::source_files::{open_asset, open_document_source};

/// Keep the source directory handle for cleanup even if a path is replaced.
pub(super) struct SourceCandidate {
    #[cfg(unix)]
    directory: OwnedFd,
    #[cfg(not(unix))]
    directory: PathBuf,
    name: String,
}

impl SourceCandidate {
    #[cfg(unix)]
    fn unlink(&self) {
        let _ = unlinkat(self.directory.as_fd(), &self.name, AtFlags::empty());
        let _ = fsync(&self.directory);
    }

    #[cfg(not(unix))]
    fn unlink(&self) {
        let path = self.directory.join(&self.name);
        if std::fs::symlink_metadata(&path)
            .is_ok_and(|meta| !meta.file_type().is_symlink() && meta.is_file())
        {
            let _ = std::fs::remove_file(&path);
        }
    }

    pub(super) async fn remove(self) {
        let _ = crate::spawn_blocking(move || self.unlink()).await;
    }
}

#[cfg(unix)]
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

#[cfg(not(unix))]
pub(super) fn write_candidate(
    data_dir: &Path,
    owner: i64,
    stored_name: String,
    bytes: &[u8],
) -> io::Result<SourceCandidate> {
    validate_stored_name(&stored_name)?;
    let directory = knowledge_directory_path(data_dir, owner, FileArea::Original, true)?;
    let path = directory.join(&stored_name);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)?;
    // Only the storage transaction can expose this candidate to HTTP callers.
    let candidate = SourceCandidate {
        directory,
        name: stored_name,
    };
    let write_result = file.write_all(bytes).and_then(|_| file.sync_all());
    if let Err(error) = write_result {
        drop(file);
        candidate.unlink();
        return Err(error);
    }
    Ok(candidate)
}

#[cfg(unix)]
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

#[cfg(not(unix))]
fn unlink_knowledge_file(
    data_dir: &Path,
    owner: i64,
    area: FileArea,
    stored_name: &str,
) -> io::Result<()> {
    validate_stored_name(stored_name)?;
    let directory = knowledge_directory_path(data_dir, owner, area, false)?;
    let path = directory.join(stored_name);
    let metadata = std::fs::symlink_metadata(&path)?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid knowledge source type",
        ));
    }
    std::fs::remove_file(&path)?;
    Ok(())
}

pub(super) fn unlink_original(data_dir: &Path, owner: i64, stored_name: &str) -> io::Result<()> {
    unlink_knowledge_file(data_dir, owner, FileArea::Original, stored_name)
}

pub(super) fn unlink_asset(data_dir: &Path, owner: i64, stored_name: &str) -> io::Result<()> {
    unlink_knowledge_file(data_dir, owner, FileArea::Asset, stored_name)
}
