//! One binding lease for workspace cutover and owner chat mutations.

use rustix::fs::{flock, open, openat, FlockOperation, Mode, OFlags};
use sha2::{Digest, Sha256};
use std::{io, os::fd::OwnedFd, path::Path};
use tofu_resource_fabric::WorkspaceId;

pub(super) fn acquire(
    data: &Path,
    owner: u64,
    workspace: &WorkspaceId,
    alias: &str,
    operation: FlockOperation,
) -> io::Result<OwnedFd> {
    let directory = data.join("resource-workspace-leases");
    std::fs::create_dir_all(&directory)?;
    let directory = open(
        &directory,
        OFlags::DIRECTORY | OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let name = format!(
        "{:x}",
        Sha256::digest(format!("{owner}:{workspace}:{alias}"))
    );
    let file = openat(
        &directory,
        name,
        OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?;
    flock(&file, operation)?;
    Ok(file)
}
