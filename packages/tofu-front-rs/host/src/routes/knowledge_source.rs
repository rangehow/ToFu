//! Read and write an owner's immutable originals below opened directories.
use std::fs::File;
use std::io::{self, Write};
use std::path::Path;

use rustix::fd::{AsFd, OwnedFd};
use rustix::fs::{fsync, mkdirat, open, openat, unlinkat, AtFlags, Mode, OFlags};
use rustix::io::Errno;

fn knowledge_directory(
    data_dir: &Path,
    owner: i64,
    child: &str,
    create: bool,
) -> io::Result<OwnedFd> {
    if owner <= 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid knowledge source owner",
        ));
    }
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let data = open(data_dir, flags, Mode::empty())?;
    let subdirectory = |parent: &OwnedFd, name: &str| -> io::Result<OwnedFd> {
        if create {
            match mkdirat(parent, name, Mode::RUSR | Mode::WUSR | Mode::XUSR) {
                Ok(()) | Err(Errno::EXIST) => {}
                Err(error) => return Err(error.into()),
            }
            // Reconcile a preceding writer that created the name but had not
            // reached its directory barrier when this one observed it.
            fsync(parent)?;
        }
        Ok(openat(
            parent,
            name,
            flags | OFlags::NOFOLLOW,
            Mode::empty(),
        )?)
    };
    let owned = subdirectory(&data, "knowledge-files")?;
    let owner_dir = subdirectory(&owned, &owner.to_string())?;
    subdirectory(&owner_dir, child)
}

fn validate_stored_name(stored_name: &str) -> io::Result<()> {
    if !super::media::is_safe_basename(stored_name) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid knowledge source identity",
        ));
    }
    Ok(())
}

fn open_knowledge_file(
    data_dir: &Path,
    owner: i64,
    child: &str,
    stored_name: &str,
) -> io::Result<File> {
    validate_stored_name(stored_name)?;
    let directory = knowledge_directory(data_dir, owner, child, false)?;
    let source = File::from(openat(
        &directory,
        stored_name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    if !source.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid knowledge source type",
        ));
    }
    Ok(source)
}

pub(super) fn open_document_source(
    data_dir: &Path,
    owner: i64,
    stored_name: &str,
) -> io::Result<File> {
    open_knowledge_file(data_dir, owner, "sources", stored_name)
}

pub(super) fn open_asset(data_dir: &Path, owner: i64, stored_name: &str) -> io::Result<File> {
    open_knowledge_file(data_dir, owner, "assets", stored_name)
}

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
    let directory = knowledge_directory(data_dir, owner, "sources", true)?;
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
    child: &str,
    stored_name: &str,
) -> io::Result<()> {
    validate_stored_name(stored_name)?;
    let directory = knowledge_directory(data_dir, owner, child, false)?;
    unlinkat(&directory, stored_name, AtFlags::empty())?;
    fsync(&directory)?;
    Ok(())
}

pub(super) fn unlink_original(data_dir: &Path, owner: i64, stored_name: &str) -> io::Result<()> {
    unlink_knowledge_file(data_dir, owner, "sources", stored_name)
}

pub(super) fn unlink_asset(data_dir: &Path, owner: i64, stored_name: &str) -> io::Result<()> {
    unlink_knowledge_file(data_dir, owner, "assets", stored_name)
}
