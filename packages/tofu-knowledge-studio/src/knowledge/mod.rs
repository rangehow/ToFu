//! Pure-Rust knowledge domain module.

pub mod assets;
pub mod chunking;
pub mod enrichment;
pub mod indexed_document;
pub mod ingest;
pub mod search;
pub mod source_files;
pub mod store_domain;
pub mod tables;
pub mod tokenize;
pub mod xml_lite;

use crate::error::{StudioError, StudioResult};
use crate::skills::installer::open_regular_file_nofollow;
use base64::Engine as _;
use serde_json::Value;
use std::fs::File;
use std::io::{self, Cursor, Read, Seek, SeekFrom};
use std::path::Path;

/// Streaming binary source backed either by an open temp file (`call_with_bytes`
/// handoff above 1 MiB) or an in-memory decoded slice. Keeps 200+ MiB archives
/// O(CD) in memory when used with `crate::zip_util::ZipReader`.
pub enum ByteSource {
    File(File),
    Mem(Cursor<Vec<u8>>),
}

impl ByteSource {
    /// Read up to `max_len` bytes starting from offset 0.
    pub fn read_prefix(&mut self, max_len: usize) -> io::Result<Vec<u8>> {
        self.seek(SeekFrom::Start(0))?;
        let mut buf = Vec::with_capacity(max_len.min(8192));
        self.take(max_len as u64).read_to_end(&mut buf)?;
        Ok(buf)
    }
}

impl Read for ByteSource {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            ByteSource::File(f) => f.read(buf),
            ByteSource::Mem(c) => c.read(buf),
        }
    }
}

impl Seek for ByteSource {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        match self {
            ByteSource::File(f) => f.seek(pos),
            ByteSource::Mem(c) => c.seek(pos),
        }
    }
}

/// Open a binary RPC payload from either a temp-file path or inline base64
/// without copying large temp files into RAM.
pub fn open_payload_source(
    payload: &Value,
    path_key: &str,
    b64_key: &str,
) -> StudioResult<ByteSource> {
    if let Some(p) = payload.get(path_key).and_then(Value::as_str) {
        if !p.is_empty() {
            let (file, _meta) = open_regular_file_nofollow(Path::new(p))
                .map_err(|e| StudioError::os_error(format!("failed to open {p}: {e}")))?;
            return Ok(ByteSource::File(file));
        }
    }
    if let Some(b64) = payload.get(b64_key).and_then(Value::as_str) {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .map_err(|e| StudioError::value_error(format!("invalid base64 in {b64_key}: {e}")))?;
        return Ok(ByteSource::Mem(Cursor::new(bytes)));
    }
    Err(StudioError::value_error(format!(
        "missing required {path_key} or {b64_key}"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;
    use uuid::Uuid;

    #[test]
    fn open_payload_source_reads_regular_file_and_rejects_symlink() {
        let dir = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("tofu-know-src-{}", Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("payload.bin");
        fs::write(&target, b"hello-payload").unwrap();

        let mut src = open_payload_source(&json!({"path": target}), "path", "bytes_b64").unwrap();
        assert_eq!(src.read_prefix(5).unwrap(), b"hello");

        #[cfg(unix)]
        {
            let link = dir.join("payload-link.bin");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            let err = match open_payload_source(&json!({"path": link}), "path", "bytes_b64") {
                Ok(_) => panic!("expected symlink payload path to be rejected"),
                Err(e) => e,
            };
            assert_eq!(err.error_type, "OSError");
            assert!(err.message.contains("failed to open"));
        }

        fs::remove_dir_all(&dir).unwrap();
    }
}
