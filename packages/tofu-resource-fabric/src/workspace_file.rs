//! Workspace read requests and bounded replies for the private Home socket,
//! paired stream and SSH helper.

use crate::{
    capability::{WORKSPACE_READ, WORKSPACE_SEARCH},
    workspace_directory::{DirectoryOptions, DirectoryRead},
};
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::Path;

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

fn open_regular_nofollow_with_meta(path: &Path) -> io::Result<(File, fs::Metadata)> {
    #[cfg(unix)]
    let file = {
        use rustix::fs::{open, Mode, OFlags};
        let fd = open(
            path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(io::Error::from)?;
        File::from(fd)
    };
    #[cfg(not(unix))]
    let file = {
        let link_meta = fs::symlink_metadata(path)?;
        let link_type = link_meta.file_type();
        if link_type.is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("refusing to follow symlink: {}", path.display()),
            ));
        }
        if link_type.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::IsADirectory,
                format!("path is a directory: {}", path.display()),
            ));
        }
        if !link_type.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("path is not a regular file: {}", path.display()),
            ));
        }
        File::open(path)?
    };
    let meta = file.metadata()?;
    let file_type = meta.file_type();
    if file_type.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::IsADirectory,
            format!("path is a directory: {}", path.display()),
        ));
    }
    if !file_type.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("path is not a regular file: {}", path.display()),
        ));
    }
    Ok((file, meta))
}

/// Open `path` read-only without following a final symlink or blocking on FIFOs,
/// verifying via `fstat` that the opened descriptor refers to a regular file.
pub fn open_regular_nofollow(path: &Path) -> io::Result<File> {
    open_regular_nofollow_with_meta(path).map(|(file, _)| file)
}

/// Open `path` via [`open_regular_nofollow`] and read at most `max_bytes`.
/// Rejects files whose reported or observed length exceeds `max_bytes` with
/// [`io::ErrorKind::InvalidData`].
pub fn read_regular_nofollow_bounded(path: &Path, max_bytes: usize) -> io::Result<Vec<u8>> {
    let (file, meta) = open_regular_nofollow_with_meta(path)?;
    let limit = max_bytes as u64;
    if meta.len() > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("file exceeds maximum size of {max_bytes} bytes"),
        ));
    }
    let mut buf = Vec::new();
    file.take(limit.saturating_add(1)).read_to_end(&mut buf)?;
    if buf.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("file exceeds maximum size of {max_bytes} bytes"),
        ));
    }
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_and_read_regular_nofollow_enforces_type_and_size() {
        let root = tempfile::tempdir().expect("tempdir");

        let missing = root.path().join("missing");
        assert_eq!(
            open_regular_nofollow(&missing).expect_err("missing").kind(),
            io::ErrorKind::NotFound
        );

        assert_eq!(
            open_regular_nofollow(root.path())
                .expect_err("directory")
                .kind(),
            io::ErrorKind::IsADirectory
        );

        let empty = root.path().join("empty");
        fs::write(&empty, b"").expect("write empty");
        assert_eq!(
            read_regular_nofollow_bounded(&empty, 0).expect("empty within 0"),
            b""
        );

        let regular = root.path().join("data.txt");
        fs::write(&regular, b"abcd").expect("write regular");
        let mut content = String::new();
        open_regular_nofollow(&regular)
            .expect("open regular")
            .read_to_string(&mut content)
            .expect("read regular");
        assert_eq!(content, "abcd");
        assert_eq!(
            read_regular_nofollow_bounded(&regular, 4).expect("exact limit"),
            b"abcd"
        );
        assert_eq!(
            read_regular_nofollow_bounded(&regular, 3)
                .expect_err("limit + 1")
                .kind(),
            io::ErrorKind::InvalidData
        );

        let sparse = root.path().join("sparse.bin");
        let file = File::create(&sparse).expect("create sparse");
        file.set_len(HARD_READ_MAX_BYTES as u64 + 1)
            .expect("set_len sparse");
        assert_eq!(
            read_regular_nofollow_bounded(&sparse, HARD_READ_MAX_BYTES)
                .expect_err("sparse oversize")
                .kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[cfg(unix)]
    #[test]
    fn open_regular_nofollow_rejects_symlinks_device_and_fifo_without_blocking() {
        use rustix::fs::{mknodat, FileType, Mode, CWD};
        use std::os::unix::fs::symlink;
        use std::sync::mpsc;
        use std::time::Duration;

        let root = tempfile::tempdir().expect("tempdir");
        let target = root.path().join("target.txt");
        fs::write(&target, b"ok").expect("write target");

        let link = root.path().join("link.txt");
        symlink(&target, &link).expect("symlink");
        assert!(open_regular_nofollow(&link).is_err());
        assert!(read_regular_nofollow_bounded(&link, 16).is_err());

        let dangling = root.path().join("dangling.txt");
        symlink(root.path().join("absent.txt"), &dangling).expect("dangling symlink");
        assert!(open_regular_nofollow(&dangling).is_err());

        assert!(open_regular_nofollow(Path::new("/dev/null")).is_err());

        let fifo = root.path().join("pipe.fifo");
        mknodat(CWD, &fifo, FileType::Fifo, Mode::RUSR | Mode::WUSR, 0).expect("mkfifo");
        let fifo_bg = fifo.clone();
        let (tx, rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            let _ = tx.send((
                open_regular_nofollow(&fifo_bg).is_err(),
                read_regular_nofollow_bounded(&fifo_bg, 16).is_err(),
            ));
        });
        let (open_err, read_err) = match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(outcome) => outcome,
            Err(_) => {
                let _ = fs::OpenOptions::new().write(true).open(&fifo);
                let _ = handle.join();
                panic!("open_regular_nofollow blocked on FIFO");
            }
        };
        let _ = handle.join();
        assert!(open_err);
        assert!(read_err);
    }
}
