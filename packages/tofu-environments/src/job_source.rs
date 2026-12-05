//! Recover a pinned local ZIP into a private directory owned by the batch caller.

use crate::job_files::{create_staged_file, DIRECTORY_FLAGS};
use crate::repository::{error, Actor};
use rustix::fd::{AsRawFd, OwnedFd};
use rustix::fs::{fchmod, fsync, open, openat, Mode, OFlags};
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::ffi::OsStr;
use std::fs::File;
use std::io::{BufReader, Read, Seek, Write};
use std::path::{Component, Path, PathBuf};
use tofu_knowledge_studio::zip_util::{inspect_eocd, ZipEntryInfo, ZipReader};
use tofu_ops_tools::environments::jobs::{
    job_source_validate_entries, job_source_validate_request,
};
use tofu_ops_tools::error::{RpcError, RpcResult};

pub struct SourceLimits {
    pub archive_bytes: u64,
    pub entries: u64,
}

#[derive(Serialize)]
pub struct SourceReceipt {
    pub source_sha256: String,
    pub files: Vec<SourceFile>,
    pub total_bytes: u64,
}

#[derive(Serialize)]
pub struct SourceFile {
    pub path: String,
    pub bytes: u64,
    pub sha256: String,
}

pub struct StagedJobSource {
    // TempDir cleans up through /proc/self/fd before the parent fd is dropped.
    _stage: tempfile::TempDir,
    _staging_root: OwnedFd,
    path: PathBuf,
    pub receipt: SourceReceipt,
}

impl StagedJobSource {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

pub fn stage_job_source(
    actor: &Actor,
    source: &Value,
    staging_root: &Path,
    limits: SourceLimits,
    reserved: &[String],
) -> RpcResult<StagedJobSource> {
    let digest = source["sha256"]
        .as_str()
        .filter(|digest| {
            digest.len() == 64
                && digest
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        })
        .ok_or_else(|| error("source_changed", "Source requires its pinned SHA256"))?;
    let root = open(staging_root, DIRECTORY_FLAGS, Mode::empty()).map_err(staging_error)?;
    let fd_path = PathBuf::from(format!("/proc/self/fd/{}", root.as_raw_fd()));
    let stage = tempfile::Builder::new()
        .prefix("job-source-")
        .tempdir_in(fd_path)
        .map_err(staging_error)?;
    let name = stage
        .path()
        .file_name()
        .ok_or_else(|| staging_error("missing stage name"))?;
    let path = staging_root.join(name);
    let directory = openat(&root, name, DIRECTORY_FLAGS, Mode::empty()).map_err(staging_error)?;
    let checked = job_source_validate_request(&json!({
        "project_root":actor.project_root(),"source_uri":source["uri"],"destination":path,
        "byte_limit":limits.archive_bytes,"file_limit":limits.entries,
    }))?;
    let resolved_root = checked["root_path"]
        .as_str()
        .map(Path::new)
        .ok_or_else(invalid_source)?;
    let source_path = checked["source_path"]
        .as_str()
        .map(Path::new)
        .ok_or_else(invalid_source)?;
    let original = open_original(resolved_root, source_path)?;
    let mut snapshot = snapshot(original, stage.path(), digest, limits.archive_bytes)?;
    let directory_info = inspect_eocd(&mut snapshot).map_err(|_| invalid_source())?;
    if directory_info.total_entries > limits.entries
        || directory_info.cd_size > limits.archive_bytes
    {
        return Err(error(
            "source_limit",
            "Archive directory exceeds the approved source bounds",
        ));
    }
    let mut archive = ZipReader::open(snapshot, Some(limits.entries), Some(limits.archive_bytes))
        .map_err(|_| invalid_source())?;
    let entries: Vec<Value> = archive
        .entries
        .iter()
        .map(|entry| {
            json!({
                "filename":entry.name,"is_dir":entry.is_dir(),"external_attr":entry.external_attr,
                "flag_bits":entry.flags,"file_size":entry.uncomp_size,
            })
        })
        .collect();
    let validated = job_source_validate_entries(&json!({
        "entries":entries,"byte_limit":limits.archive_bytes,"file_limit":limits.entries,"reserved":reserved,
    }))?;
    let mut files = Vec::new();
    let mut total_bytes = 0;
    for item in validated["files"].as_array().ok_or_else(invalid_source)? {
        let index = item["index"]
            .as_u64()
            .and_then(|index| usize::try_from(index).ok())
            .ok_or_else(invalid_source)?;
        let entry = archive
            .entries
            .get(index)
            .ok_or_else(invalid_source)?
            .clone();
        let segments = item["parts"]
            .as_array()
            .ok_or_else(invalid_source)?
            .iter()
            .map(|part| part.as_str().map(OsStr::new).ok_or_else(invalid_source))
            .collect::<RpcResult<Vec<_>>>()?;
        let mode = item["chmod_mode"]
            .as_u64()
            .and_then(|mode| u32::try_from(mode).ok())
            .map(Mode::from_bits_truncate)
            .ok_or_else(invalid_source)?;
        let (parent, file) = create_staged_file(&directory, &segments, mode)?;
        let (bytes, sha256) = extract(&mut archive, &entry, file, mode)?;
        fsync(&parent).map_err(staging_error)?;
        let relative = item["name"].as_str().ok_or_else(invalid_source)?;
        files.push(SourceFile {
            path: relative.into(),
            bytes,
            sha256,
        });
        total_bytes += bytes;
    }
    Ok(StagedJobSource {
        _stage: stage,
        _staging_root: root,
        path,
        receipt: SourceReceipt {
            source_sha256: digest.into(),
            files,
            total_bytes,
        },
    })
}

fn open_original(root: &Path, path: &Path) -> RpcResult<File> {
    let relative = path.strip_prefix(root).map_err(|_| invalid_source())?;
    let components = relative
        .components()
        .map(|part| match part {
            Component::Normal(name) => Ok(name),
            _ => Err(invalid_source()),
        })
        .collect::<RpcResult<Vec<_>>>()?;
    let (file, parents) = components.split_last().ok_or_else(invalid_source)?;
    let mut directory = open(root, DIRECTORY_FLAGS, Mode::empty()).map_err(staging_error)?;
    for parent in parents {
        directory = openat(&directory, *parent, DIRECTORY_FLAGS, Mode::empty())
            .map_err(|_| invalid_source())?;
    }
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file =
        File::from(openat(&directory, *file, flags, Mode::empty()).map_err(|_| invalid_source())?);
    if !file.metadata().map_err(|_| invalid_source())?.is_file() {
        return Err(invalid_source());
    }
    Ok(file)
}

fn snapshot(original: File, staging: &Path, digest: &str, limit: u64) -> RpcResult<File> {
    if original.metadata().map_err(|_| invalid_source())?.len() > limit {
        return Err(error(
            "source_limit",
            "Archive exceeds the approved source byte bound",
        ));
    }
    let mut input = BufReader::new(original).take(limit.saturating_add(1));
    let mut output = tempfile::tempfile_in(staging).map_err(staging_error)?;
    let mut hasher = Sha256::new();
    let mut copied = 0u64;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let size = input.read(&mut buffer).map_err(|_| invalid_source())?;
        if size == 0 {
            break;
        }
        copied += size as u64;
        if copied > limit {
            return Err(error(
                "source_limit",
                "Archive exceeds the approved source byte bound",
            ));
        }
        output.write_all(&buffer[..size]).map_err(staging_error)?;
        hasher.update(&buffer[..size]);
    }
    if format!("{:x}", hasher.finalize()) != digest {
        return Err(error(
            "source_changed",
            "Source archive differs from its pinned hash",
        ));
    }
    output.rewind().map_err(staging_error)?;
    Ok(output)
}

fn extract(
    archive: &mut ZipReader<File>,
    entry: &ZipEntryInfo,
    mut output: File,
    mode: Mode,
) -> RpcResult<(u64, String)> {
    let mut hasher = Sha256::new();
    let mut sink_failure = None;
    let decoded = archive.stream_entry_with_crc(entry, Some(entry.uncomp_size), |chunk| {
        if let Err(failure) = output.write_all(chunk) {
            sink_failure = Some(failure);
            return Err("source staging write failed".into());
        }
        hasher.update(chunk);
        Ok(())
    });
    if let Some(failure) = sink_failure {
        return Err(staging_error(failure));
    }
    let bytes = decoded.map_err(|_| invalid_source())?;
    if bytes != entry.uncomp_size {
        return Err(error(
            "source_changed",
            "Archive entry length differs from its declaration",
        ));
    }
    fchmod(&output, mode).map_err(staging_error)?;
    output.sync_all().map_err(staging_error)?;
    Ok((bytes, format!("{:x}", hasher.finalize())))
}

fn invalid_source() -> RpcError {
    error(
        "source_invalid",
        "The owned source archive could not be verified",
    )
}

fn staging_error(_: impl std::fmt::Display) -> RpcError {
    error(
        "staging_unavailable",
        "The private batch staging directory is unavailable",
    )
}
