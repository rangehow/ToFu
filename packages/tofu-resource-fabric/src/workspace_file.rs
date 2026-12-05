//! Bounded file-prefix reads for a registered workspace. The private Home
//! socket, paired stream and SSH helper use the same binary prefix frame.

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
        let total_bytes = u64::from_be_bytes(header[..8].try_into().unwrap());
        let size = u32::from_be_bytes(header[8..].try_into().unwrap()) as usize;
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
