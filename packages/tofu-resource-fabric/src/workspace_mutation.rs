//! File intent for the ordinary write and exact-text edit tools. The
//! filesystem authority applies an edit to the live file before publishing.

use serde::{Deserialize, Serialize};
use std::{fs::File, io, path::Path};

/// The completed download is staged on the task filesystem. An anonymous
/// file keeps it out of workspace listings and cleans up when its owner exits.
pub fn stage_download(workspace: &Path) -> io::Result<File> {
    tempfile::tempfile_in(workspace)
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileUpload {
    pub bytes: u64,
    #[serde(default)]
    pub overwrite: bool,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceUploadRequest {
    pub uri: String,
    pub file: FileUpload,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteUpload {
    pub mutation: RemoteMutation,
    pub file: FileUpload,
}

pub const WRITE_STREAM_NAMESPACE: &str = "resource_fabric.workspace_write.v1";

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceMutationRequest {
    pub uri: String,
    pub operation: FileMutation,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum FileMutation {
    Write {
        content: String,
        append: bool,
        overwrite: bool,
    },
    Edit {
        edits: Vec<TextEdit>,
    },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TextEdit {
    pub target: String,
    pub replacement: String,
    pub replace_all: bool,
}

impl TextEdit {
    pub fn apply(&self, text: &mut String) -> io::Result<usize> {
        if self.target.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "edit_file target must not be empty",
            ));
        }
        let count = text.matches(&self.target).count();
        if count == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "exact target text not found",
            ));
        }
        if count > 1 && !self.replace_all {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "target matched {count} times; provide more context or set replace_all=true"
                ),
            ));
        }
        *text = text.replace(&self.target, &self.replacement);
        Ok(count)
    }
}

pub fn looks_binary(sample: &[u8]) -> bool {
    const BINARY_SNIFF_BYTES: usize = 8192;
    let inspect = &sample[..sample.len().min(BINARY_SNIFF_BYTES)];
    if inspect.contains(&0) {
        return true;
    }
    if std::str::from_utf8(inspect).is_ok() {
        return false;
    }
    let non_text = inspect
        .iter()
        .filter(|&&b| b < 0x09 || (b > 0x0d && b < 0x20))
        .count();
    non_text * 10 > inspect.len() * 3
}

/// One attempt in the Home's ordered stream for a logical binding.
#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MutationTicket {
    pub stream: String,
    pub sequence: u64,
}

impl MutationTicket {
    pub fn validate(&self) -> io::Result<()> {
        if self.sequence == 0
            || self.stream.len() != 32
            || !self
                .stream
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid workspace mutation ticket.",
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum MutationReceipt {
    Applied { summary: String },
    Refused { detail: String },
    NotStarted,
    Unknown,
    Busy,
    CommandRunning { boot: String },
    CommandFinished { cancelled: bool },
}

impl MutationReceipt {
    pub fn may_still_change_files(&self) -> bool {
        matches!(self, Self::Busy | Self::CommandRunning { .. })
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteMutation {
    pub ticket: MutationTicket,
    pub relative: String,
}

#[cfg(unix)]
mod checkpoint;
#[cfg(unix)]
pub use checkpoint::{
    apply_remote_mutation, apply_remote_upload, execute_remote_command, seal_remote_mutation,
};
