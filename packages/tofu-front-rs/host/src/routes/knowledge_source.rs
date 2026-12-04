//! Open an owner's immutable original without traversing links below the data root.
use std::fs::File;
use std::io;
use std::path::Path;

use rustix::fs::{open, openat, Mode, OFlags};

pub(super) fn open_document_source(
    data_dir: &Path,
    owner: i64,
    stored_name: &str,
) -> io::Result<File> {
    if owner <= 0 || !super::media::is_safe_basename(stored_name) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid knowledge source identity",
        ));
    }
    let dir = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let data = open(data_dir, dir, Mode::empty())?;
    let owned = openat(
        &data,
        "knowledge-files",
        dir | OFlags::NOFOLLOW,
        Mode::empty(),
    )?;
    let owner_dir = openat(
        &owned,
        owner.to_string(),
        dir | OFlags::NOFOLLOW,
        Mode::empty(),
    )?;
    let sources = openat(&owner_dir, "sources", dir | OFlags::NOFOLLOW, Mode::empty())?;
    let source = File::from(openat(
        &sources,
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
