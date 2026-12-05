//! Read and write an owner's immutable originals below opened directories.
use std::fs::File;
use std::io;
use std::path::Path;

use rustix::fd::OwnedFd;
use rustix::fs::{fsync, mkdirat, open, openat, Mode, OFlags};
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

pub fn validate_stored_name(stored_name: &str) -> io::Result<()> {
    if Path::new(stored_name)
        .file_name()
        .and_then(|name| name.to_str())
        != Some(stored_name)
        || stored_name.contains(['/', '\\'])
    {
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

pub fn open_document_source(data_dir: &Path, owner: i64, stored_name: &str) -> io::Result<File> {
    open_knowledge_file(data_dir, owner, FileArea::Original, stored_name)
}

pub fn open_asset(data_dir: &Path, owner: i64, stored_name: &str) -> io::Result<File> {
    open_knowledge_file(data_dir, owner, FileArea::Asset, stored_name)
}
