//! Stage owned batch output files behind pinned Linux directory handles.

use crate::job_runner::{validate_outputs, OutputReceipt, DIRECTORY_FLAGS};
use crate::repository::error;
use rustix::fd::{AsRawFd, OwnedFd};
use rustix::fs::{fsync, mkdirat, open, openat, renameat_with, Mode, OFlags, RenameFlags};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use tofu_ops_tools::error::{RpcError, RpcResult};
use uuid::Uuid;

pub(crate) struct StagedOutputs {
    directory: OwnedFd,
    temporary: tempfile::TempDir,
    root: OwnedFd,
    destination: PathBuf,
}

impl StagedOutputs {
    pub(crate) fn new(project: &Path) -> RpcResult<Self> {
        let root = open(project, DIRECTORY_FLAGS, Mode::empty()).map_err(file_error)?;
        let fd_path = PathBuf::from(format!("/proc/self/fd/{}", root.as_raw_fd()));
        let temporary = tempfile::Builder::new()
            .prefix(".tofu-compute-staging-")
            .tempdir_in(fd_path)
            .map_err(file_error)?;
        let directory = openat(
            &root,
            stage_name(&temporary)?,
            DIRECTORY_FLAGS,
            Mode::empty(),
        )
        .map_err(file_error)?;
        Ok(Self {
            directory,
            temporary,
            root,
            destination: project.join(format!("compute-result-{}", Uuid::new_v4())),
        })
    }

    pub(crate) fn destination(&self) -> &Path {
        &self.destination
    }

    pub(crate) fn collect(
        &self,
        names: &[Value],
        maximum: u64,
        mut source: impl FnMut(&str) -> RpcResult<Box<dyn Read>>,
    ) -> RpcResult<(Vec<OutputReceipt>, u64)> {
        let names = validate_outputs(names)
            .map_err(|_| error("invalid_output", "Invalid or duplicate job output path"))?;
        let mut remaining = maximum;
        let mut receipts = Vec::with_capacity(names.len());
        for (name, segments) in names {
            let (file_name, parents) = segments.split_last().ok_or_else(invalid_path)?;
            let mut directory = self.directory.try_clone().map_err(file_error)?;
            for parent in parents {
                match mkdirat(&directory, *parent, Mode::RWXU) {
                    Ok(()) => fsync(&directory).map_err(file_error)?,
                    Err(rustix::io::Errno::EXIST) => {}
                    Err(failure) => return Err(file_error(failure)),
                }
                directory = openat(&directory, *parent, DIRECTORY_FLAGS, Mode::empty())
                    .map_err(file_error)?;
            }
            let mut input = source(name)?;
            let flags =
                OFlags::WRONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::CREATE | OFlags::EXCL;
            let mut file = File::from(
                openat(&directory, *file_name, flags, Mode::RUSR | Mode::WUSR)
                    .map_err(file_error)?,
            );
            let (bytes, sha256) = copy_result(&mut input, &mut file, &mut remaining)?;
            fsync(&directory).map_err(file_error)?;
            receipts.push(OutputReceipt {
                name: name.into(),
                bytes,
                sha256,
            });
        }
        Ok((receipts, maximum - remaining))
    }

    pub(crate) fn publish(self) -> RpcResult<()> {
        let original = stage_name(&self.temporary)?;
        let destination = self.destination.file_name().ok_or_else(invalid_path)?;
        renameat_with(
            &self.root,
            original,
            &self.root,
            destination,
            RenameFlags::NOREPLACE,
        )
        .map_err(file_error)?;
        fsync(&self.root).map_err(file_error)
    }
}

fn stage_name(temporary: &tempfile::TempDir) -> RpcResult<&OsStr> {
    temporary.path().file_name().ok_or_else(invalid_path)
}

fn copy_result(
    input: &mut dyn Read,
    file: &mut File,
    remaining: &mut u64,
) -> RpcResult<(u64, String)> {
    let mut bytes = 0u64;
    let mut digest = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let allowed = (*remaining).saturating_add(1).min(buffer.len() as u64) as usize;
        let count = match input.read(&mut buffer[..allowed]) {
            Ok(0) => break,
            Ok(count) => count,
            Err(failure) if failure.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => {
                return Err(error(
                    "output_unavailable",
                    "The provider could not stream the owned output",
                ))
            }
        };
        *remaining = remaining.checked_sub(count as u64).ok_or_else(|| {
            error(
                "result_limit",
                "Collected output exceeds the approved byte bound",
            )
        })?;
        let chunk = buffer
            .get(..count)
            .ok_or_else(|| error("provider_protocol", "Invalid job output chunk"))?;
        file.write_all(chunk).map_err(file_error)?;
        digest.update(chunk);
        bytes += count as u64;
    }
    file.sync_all().map_err(file_error)?;
    Ok((bytes, format!("{:x}", digest.finalize())))
}

fn invalid_path() -> RpcError {
    error("invalid_output", "Invalid job output path")
}

fn file_error(_: impl std::fmt::Display) -> RpcError {
    error(
        "output_unavailable",
        "The owned project output could not be published",
    )
}
