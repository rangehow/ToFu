//! Descriptor-relative I/O for native batch staging.

use crate::repository::error;
use rustix::fd::OwnedFd;
use rustix::fs::{fsync, mkdirat, openat, Mode, OFlags};
use std::ffi::OsStr;
use std::fs::File;
use tofu_ops_tools::error::{RpcError, RpcResult};

pub(crate) const DIRECTORY_FLAGS: OFlags = OFlags::DIRECTORY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

pub(crate) fn create_staged_file(
    root: &OwnedFd,
    segments: &[&OsStr],
    mode: Mode,
) -> RpcResult<(OwnedFd, File)> {
    let (name, parent_segments) = segments
        .split_last()
        .ok_or_else(|| error("invalid_output", "File path has no final component"))?;
    let mut directory = root.try_clone().map_err(file_error)?;
    for parent in parent_segments {
        match mkdirat(&directory, *parent, Mode::RWXU) {
            Ok(()) => fsync(&directory).map_err(file_error)?,
            Err(rustix::io::Errno::EXIST) => {}
            Err(problem) => return Err(file_error(problem)),
        }
        directory =
            openat(&directory, *parent, DIRECTORY_FLAGS, Mode::empty()).map_err(file_error)?;
    }
    let flags = OFlags::WRONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::CREATE | OFlags::EXCL;
    let file = File::from(openat(&directory, *name, flags, mode).map_err(file_error)?);
    Ok((directory, file))
}

fn file_error(_: impl std::fmt::Display) -> RpcError {
    error(
        "staging_unavailable",
        "The private batch staging directory is unavailable",
    )
}
