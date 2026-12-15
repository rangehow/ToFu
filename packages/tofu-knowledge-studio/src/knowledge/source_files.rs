//! Read and write an owner's immutable originals below opened directories.
use std::fs::File;
use std::io;
use std::path::Path;
#[cfg(not(unix))]
use std::path::PathBuf;

#[cfg(unix)]
use rustix::fd::OwnedFd;
#[cfg(unix)]
use rustix::fs::{fsync, mkdirat, open, openat, Mode, OFlags};
#[cfg(unix)]
use rustix::io::Errno;

#[derive(Clone, Copy)]
pub enum FileArea {
    Original,
    Asset,
}

impl FileArea {
    fn directory(self) -> &'static str {
        match self {
            Self::Original => "sources",
            Self::Asset => "assets",
        }
    }
}

#[cfg(unix)]
pub fn knowledge_directory(
    data_dir: &Path,
    owner: i64,
    area: FileArea,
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
    subdirectory(&owner_dir, area.directory())
}

#[cfg(not(unix))]
pub fn knowledge_directory_path(
    data_dir: &Path,
    owner: i64,
    area: FileArea,
    create: bool,
) -> io::Result<PathBuf> {
    if owner <= 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid knowledge source owner",
        ));
    }
    if !std::fs::metadata(data_dir)?.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Knowledge data directory is not a directory",
        ));
    }
    let mut current = data_dir.to_path_buf();
    let owner_segment = owner.to_string();
    for segment in ["knowledge-files", owner_segment.as_str(), area.directory()] {
        current.push(segment);
        if create {
            match std::fs::create_dir(&current) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        let metadata = std::fs::symlink_metadata(&current)?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid knowledge directory type",
            ));
        }
    }
    Ok(current)
}

pub fn validate_stored_name(stored_name: &str) -> io::Result<()> {
    let invalid_windows_colon = cfg!(windows) && stored_name.contains(':');
    if Path::new(stored_name)
        .file_name()
        .and_then(|name| name.to_str())
        != Some(stored_name)
        || stored_name.contains(['/', '\\'])
        || invalid_windows_colon
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid knowledge source identity",
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn open_knowledge_file(
    data_dir: &Path,
    owner: i64,
    area: FileArea,
    stored_name: &str,
) -> io::Result<File> {
    validate_stored_name(stored_name)?;
    let directory = knowledge_directory(data_dir, owner, area, false)?;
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

#[cfg(not(unix))]
fn open_knowledge_file(
    data_dir: &Path,
    owner: i64,
    area: FileArea,
    stored_name: &str,
) -> io::Result<File> {
    validate_stored_name(stored_name)?;
    let directory = knowledge_directory_path(data_dir, owner, area, false)?;
    let path = directory.join(stored_name);
    let link_meta = std::fs::symlink_metadata(&path)?;
    if link_meta.file_type().is_symlink() || !link_meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid knowledge source type",
        ));
    }
    let source = File::open(&path)?;
    if !source.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid knowledge source type",
        ));
    }
    Ok(source)
}

pub fn open_document_source(data_dir: &Path, owner: i64, stored_name: &str) -> io::Result<File> {
    open_knowledge_file(data_dir, owner, FileArea::Original, stored_name)
}

pub fn open_asset(data_dir: &Path, owner: i64, stored_name: &str) -> io::Result<File> {
    open_knowledge_file(data_dir, owner, FileArea::Asset, stored_name)
}
