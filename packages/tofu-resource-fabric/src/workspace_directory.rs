//! Directory queries and results for a registered workspace. Entry paths are
//! relative to the requested directory, so callers can retain logical URIs.

use crate::{path::normalize_relative, workspace_file::FilePrefix};
use serde::{Deserialize, Serialize};
use std::io;

pub const DEFAULT_DIRECTORY_ENTRIES: usize = 500;
pub const MAX_DIRECTORY_ENTRIES: usize = 5000;

pub fn ignored_directory(name: &str) -> bool {
    matches!(
        name,
        ".git" | "target" | "node_modules" | ".venv" | "__pycache__"
    )
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DirectoryOptions {
    pub recursive: bool,
    pub include_ignored: bool,
    pub max_entries: usize,
}

impl DirectoryOptions {
    pub(crate) fn validate(self) -> io::Result<()> {
        if (1..=MAX_DIRECTORY_ENTRIES).contains(&self.max_entries) {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid workspace directory entry limit.",
            ))
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DirectoryRead {
    pub relative: String,
    pub options: DirectoryOptions,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DirectoryEntry {
    pub path: String,
    /// Size in bytes for regular files. None denotes a directory.
    pub size: Option<u64>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DirectoryListing {
    pub entries: Vec<DirectoryEntry>,
    pub truncated: bool,
}

impl DirectoryListing {
    pub fn decode(prefix: FilePrefix, options: DirectoryOptions) -> io::Result<Self> {
        options.validate()?;
        let invalid = || {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "Invalid workspace directory response.",
            )
        };
        if prefix.total_bytes != prefix.bytes.len() as u64 {
            return Err(invalid());
        }
        let listing: Self = serde_json::from_slice(&prefix.bytes).map_err(io::Error::other)?;
        if listing.entries.len() > options.max_entries
            || listing.entries.iter().any(|entry| {
                entry.path.is_empty()
                    || (!options.recursive && entry.path.contains('/'))
                    || normalize_relative(&entry.path).as_ref() != Ok(&entry.path)
            })
        {
            return Err(invalid());
        }
        Ok(listing)
    }

    #[cfg(unix)]
    pub(crate) fn into_prefix(self) -> io::Result<FilePrefix> {
        let bytes = serde_json::to_vec(&self).map_err(io::Error::other)?;
        Ok(FilePrefix {
            total_bytes: bytes.len() as u64,
            bytes,
        })
    }
}
