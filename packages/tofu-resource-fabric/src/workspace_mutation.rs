//! File intent for the ordinary write and exact-text edit tools. The
//! filesystem authority applies an edit to the live file before publishing.

use serde::{Deserialize, Serialize};
use std::io;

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
