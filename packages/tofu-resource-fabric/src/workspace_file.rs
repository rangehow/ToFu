//! Workspace read requests and bounded replies for the private Home socket,
//! paired stream and SSH helper.

use crate::{
    capability::{WORKSPACE_READ, WORKSPACE_SEARCH},
    workspace_directory::{DirectoryOptions, DirectoryRead},
};
use serde::{Deserialize, Serialize};
use std::io::{self, Read};

/// The existing read_file tool's maximum input window, including line ranges.
pub const HARD_READ_MAX_BYTES: usize = 1024 * 1024;
pub const PREFIX_HEADER_BYTES: usize = 12;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceFileRequest {
    pub uri: String,
    pub max_bytes: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileRead {
    pub relative: String,
    pub max_bytes: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceDirectoryRequest {
    pub uri: String,
    pub directory: DirectoryOptions,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum WorkspaceReadRequest {
    File(WorkspaceFileRequest),
    Directory(WorkspaceDirectoryRequest),
}

impl WorkspaceReadRequest {
    pub fn uri(&self) -> &str {
        match self {
            Self::File(request) => &request.uri,
            Self::Directory(request) => &request.uri,
        }
    }

    pub fn capability(&self) -> &'static str {
        match self {
            Self::File(_) => WORKSPACE_READ,
            Self::Directory(_) => WORKSPACE_SEARCH,
        }
    }

    pub fn validate(&self) -> io::Result<()> {
        match self {
            Self::File(request) => validate_limit(request.max_bytes),
            Self::Directory(request) => request.directory.validate(),
        }
    }

    pub fn response_limit(&self) -> usize {
        match self {
            Self::File(request) => request.max_bytes,
            Self::Directory(_) => HARD_READ_MAX_BYTES,
        }
    }

    pub fn at(self, relative: String) -> WorkspaceReadOperation {
        match self {
            Self::File(request) => WorkspaceReadOperation::File(FileRead {
                relative,
                max_bytes: request.max_bytes,
            }),
            Self::Directory(request) => WorkspaceReadOperation::Directory(DirectoryRead {
                relative,
                options: request.directory,
            }),
        }
    }
}

pub enum WorkspaceReadOperation {
    File(FileRead),
    Directory(DirectoryRead),
}

impl WorkspaceReadOperation {
    pub fn max_bytes(&self) -> usize {
        match self {
            Self::File(request) => request.max_bytes,
            Self::Directory(_) => HARD_READ_MAX_BYTES,
        }
    }

    #[cfg(unix)]
    pub fn read_from(&self, root: &std::path::Path) -> io::Result<FilePrefix> {
        match self {
            Self::File(request) => crate::migration::read_file_prefix(root, request),
            Self::Directory(request) => crate::migration::list_directory(root, request),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct FilePrefix {
    pub total_bytes: u64,
    pub bytes: Vec<u8>,
}

pub(crate) fn validate_limit(max_bytes: usize) -> io::Result<()> {
    if (1..=HARD_READ_MAX_BYTES).contains(&max_bytes) {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid workspace file read limit.",
        ))
    }
}

impl FilePrefix {
    pub fn header(&self) -> [u8; PREFIX_HEADER_BYTES] {
        let mut header = [0; PREFIX_HEADER_BYTES];
        header[..8].copy_from_slice(&self.total_bytes.to_be_bytes());
        header[8..].copy_from_slice(&(self.bytes.len() as u32).to_be_bytes());
        header
    }

    pub fn decode_header(
        header: [u8; PREFIX_HEADER_BYTES],
        max_bytes: usize,
    ) -> io::Result<(u64, usize)> {
        validate_limit(max_bytes)?;
        let [b0, b1, b2, b3, b4, b5, b6, b7, s0, s1, s2, s3] = header;
        let total_bytes = u64::from_be_bytes([b0, b1, b2, b3, b4, b5, b6, b7]);
        let size = u32::from_be_bytes([s0, s1, s2, s3]) as usize;
        if size as u64 != total_bytes.min(max_bytes as u64) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Invalid workspace file prefix length.",
            ));
        }
        Ok((total_bytes, size))
    }

    pub fn read(mut input: impl Read, max_bytes: usize) -> io::Result<Self> {
        let mut header = [0; PREFIX_HEADER_BYTES];
        input.read_exact(&mut header)?;
        let (total_bytes, size) = Self::decode_header(header, max_bytes)?;
        let mut bytes = vec![0; size];
        input.read_exact(&mut bytes)?;
        if input.read(&mut [0])? != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Unexpected data after the workspace file prefix.",
            ));
        }
        Ok(Self { total_bytes, bytes })
    }

    pub fn into_reader(self) -> impl Read {
        io::Cursor::new(self.header()).chain(io::Cursor::new(self.bytes))
    }
}
