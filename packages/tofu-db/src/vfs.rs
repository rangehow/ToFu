//! Bounded filesystem interface and deterministic durability simulator.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, IoSlice, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use fs2::FileExt;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct OpenRequest {
    pub read: bool,
    pub write: bool,
    pub create: bool,
    pub create_new: bool,
    pub truncate: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileKind {
    File,
    Directory,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct BoundedDirectoryEntries {
    pub entries: Vec<PathBuf>,
    pub has_more: bool,
}

/// One directory entry and the kind its listing reported. `None` means the
/// listing established neither a regular file nor a directory (`DT_UNKNOWN`,
/// a symbolic link or another kind); a caller that needs the kind asks
/// [`Vfs::metadata`], which classifies and refuses exactly.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DirectoryEntry {
    pub path: PathBuf,
    pub kind: Option<FileKind>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct BoundedDirectoryMatches {
    pub matches: Vec<PathBuf>,
    pub scanned_entries: usize,
    pub has_more_entries: bool,
    pub has_more_matches: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Operation {
    Open,
    CreateDir,
    Read,
    Write,
    SetLen,
    SyncData,
    SyncAll,
    SyncDirectory,
    Rename,
    RemoveFile,
    Metadata,
    ReadDirectory,
    LockExclusive,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FaultAction {
    ErrorBefore(io::ErrorKind),
    ShortWrite(usize),
    DropSync,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FaultRule {
    pub operation_number: u64,
    pub action: FaultAction,
}

/// A write that failed before any byte of its call reached the file, so the
/// file is exactly what it was. Only
/// `VfsFile::write_all_vectored_at_proving_nothing_written` attaches it.
#[derive(Debug)]
pub struct NothingWritten(io::Error);

impl std::fmt::Display for NothingWritten {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(formatter)
    }
}

impl std::error::Error for NothingWritten {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

fn nothing_written(error: io::Error) -> io::Error {
    io::Error::new(error.kind(), NothingWritten(error))
}

/// Whether `error` proves that its write left the file untouched.
pub fn wrote_nothing(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|inner| inner.is::<NothingWritten>())
}

/// A volume refusing space (ENOSPC) or quota (EDQUOT).
pub fn is_storage_full(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
    )
}

/// An OS error of a real filesystem call with the call and the path it named,
/// so one log line tells a source read from a destination write
/// (`Remote I/O error (os error 121) op=create_new path=…`). The `io::Error`
/// that carries it keeps the original kind.
#[derive(Debug)]
pub struct PathIoError {
    operation: &'static str,
    path: PathBuf,
    destination: Option<PathBuf>,
    source: io::Error,
}

impl std::fmt::Display for PathIoError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "{} op={} path={}",
            self.source,
            self.operation,
            self.path.display()
        )?;
        if let Some(destination) = &self.destination {
            write!(formatter, " destination={}", destination.display())?;
        }
        Ok(())
    }
}

impl std::error::Error for PathIoError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// The OS error code of `error`, also through a `PathIoError` annotation.
pub(crate) fn os_error_code(error: &io::Error) -> Option<i32> {
    error.raw_os_error().or_else(|| {
        error
            .get_ref()?
            .downcast_ref::<PathIoError>()?
            .source
            .raw_os_error()
    })
}

/// A name the filesystem refused for want of room: a volume or quota refusal,
/// or EREMOTEIO, which DolphinFS (BeeGFS) returns for a new name in a
/// directory past its entry cap (docs/STORAGE_OPERATIONS.md, "Loose shards
/// past a per-directory entry cap").
pub(crate) fn is_name_refusal(error: &io::Error) -> bool {
    #[cfg(target_os = "linux")]
    let entry_cap = os_error_code(error) == Some(libc::EREMOTEIO);
    #[cfg(not(target_os = "linux"))]
    let entry_cap = false;
    entry_cap || is_storage_full(error)
}

fn on_path<'a>(
    operation: &'static str,
    path: &'a Path,
) -> impl FnOnce(io::Error) -> io::Error + 'a {
    move |error| annotate(operation, path, None, error)
}

/// Only OS errors are annotated: errors the engine builds already say what
/// failed. Retry and lock-contention kinds pass through bare, and so does
/// ENOMEM, which `resource_exhaustion` classifies by its errno.
fn annotate(
    operation: &'static str,
    path: &Path,
    destination: Option<&Path>,
    error: io::Error,
) -> io::Error {
    if error.raw_os_error().is_none()
        || matches!(
            error.kind(),
            io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
        )
        || crate::resource_exhaustion::is_refusal(&error)
    {
        return error;
    }
    io::Error::new(
        error.kind(),
        PathIoError {
            operation,
            path: path.to_path_buf(),
            destination: destination.map(Path::to_path_buf),
            source: error,
        },
    )
}

pub trait VfsFile: Send {
    fn len(&self) -> io::Result<u64>;
    fn is_empty(&self) -> io::Result<bool> {
        Ok(self.len()? == 0)
    }
    fn read_all(&mut self, maximum_bytes: usize) -> io::Result<Vec<u8>>;
    /// Reuse a length already observed on this handle as an allocation hint.
    /// The read must still enforce maximum_bytes against actual returned data.
    /// Wrappers keep their existing read/fault boundary through this default.
    fn read_all_with_observed_length(
        &mut self,
        maximum_bytes: usize,
        _observed_length: u64,
    ) -> io::Result<Vec<u8>> {
        self.read_all(maximum_bytes)
    }
    fn read_exact_at(&mut self, offset: u64, bytes: &mut [u8]) -> io::Result<()>;
    fn write_all_at(&mut self, offset: u64, bytes: &[u8]) -> io::Result<()>;
    /// Wrappers retain one existing write/fault boundary. Real files override
    /// this to submit borrowed frame segments without a temporary byte copy.
    fn write_all_vectored_at(
        &mut self,
        offset: u64,
        buffers: &mut [IoSlice<'_>],
    ) -> io::Result<()> {
        let length = vectored_length(buffers)?;
        let mut bytes = Vec::with_capacity(length);
        for buffer in buffers {
            bytes.extend_from_slice(buffer);
        }
        self.write_all_at(offset, &bytes)
    }
    /// `write_all_vectored_at`, whose error also carries [`NothingWritten`]
    /// when this implementation proves that no byte of the call reached the
    /// file. The default never claims it: a wrapper that splits one call into
    /// several inner writes cannot, so its callers treat a failure as torn.
    fn write_all_vectored_at_proving_nothing_written(
        &mut self,
        offset: u64,
        buffers: &mut [IoSlice<'_>],
    ) -> io::Result<()> {
        self.write_all_vectored_at(offset, buffers)
    }
    fn set_len(&mut self, length: u64) -> io::Result<()>;
    /// Extends the file with zero-initialized allocated extents up to at least
    /// `target_len` and synchronizes metadata once, so subsequent positioned
    /// writes below `target_len` do not extend `i_size` or convert unwritten
    /// extents during `sync_data`. Implementations that do not benefit (such as
    /// in-memory simulators or framed encrypting wrappers) return `Ok(0)`.
    fn preallocate_zeroed(&mut self, _target_len: u64) -> io::Result<u64> {
        Ok(0)
    }
    fn sync_data(&mut self) -> io::Result<()>;
    fn sync_all(&mut self) -> io::Result<()>;
    /// Whether durability barriers must issue a second sync call to tolerate a
    /// single silently lost sync in fault simulation. Real filesystems
    /// (`RealFile`) return `false` so barriers issue one fsync instead of two;
    /// `SimulatedFile` overrides this to `true` so `DeterministicVfs` `DropSync`
    /// fault-injection suites keep exercising single-lost-sync resilience.
    fn requires_double_sync_barrier(&self) -> bool {
        false
    }
    fn try_lock_exclusive(&mut self) -> io::Result<()>;
}

/// A read-only handle whose offsets are independent across callers. Wrappers
/// with mutable decrypt/read state may keep the ordinary VfsFile fallback.
pub trait VfsPositionedReader: Send + Sync {
    fn len(&self) -> io::Result<u64>;
    fn is_empty(&self) -> io::Result<bool> {
        Ok(self.len()? == 0)
    }
    fn read_exact_at(&self, offset: u64, bytes: &mut [u8]) -> io::Result<()>;
}

/// A read-only file many threads read at once: positioned reads on one shared
/// descriptor where the VFS offers them (`open_positioned_reader`), otherwise
/// one ordinary handle behind its own mutex, for VFSes whose handles keep
/// mutable read state. History sources and payload-segment read handles share
/// it, so concurrent readers of one file never open a second descriptor.
pub(crate) enum SharedReadFile {
    Positioned(Arc<dyn VfsPositionedReader>),
    Cursor(Mutex<Box<dyn VfsFile>>),
}

impl SharedReadFile {
    pub(crate) fn open(vfs: &dyn Vfs, path: &Path) -> io::Result<Self> {
        Ok(match vfs.open_positioned_reader(path)? {
            Some(file) => Self::Positioned(file),
            None => Self::Cursor(Mutex::new(vfs.open(
                path,
                OpenRequest {
                    read: true,
                    ..OpenRequest::default()
                },
            )?)),
        })
    }

    pub(crate) fn len(&self) -> io::Result<u64> {
        match self {
            Self::Positioned(file) => file.len(),
            Self::Cursor(file) => Self::cursor(file)?.len(),
        }
    }

    pub(crate) fn read_exact_at(&self, offset: u64, bytes: &mut [u8]) -> io::Result<()> {
        match self {
            Self::Positioned(file) => file.read_exact_at(offset, bytes),
            Self::Cursor(file) => Self::cursor(file)?.read_exact_at(offset, bytes),
        }
    }

    /// `read_exact_at` timing a cursor handle's lock wait as `wait_stage` and
    /// the read itself as `read_stage` (diagnostic stage timers).
    pub(crate) fn read_exact_at_staged(
        &self,
        offset: u64,
        bytes: &mut [u8],
        wait_stage: usize,
        read_stage: usize,
    ) -> io::Result<()> {
        match self {
            Self::Positioned(file) => {
                let _read = crate::fsync_stats::StageTimer::diagnostic(read_stage);
                file.read_exact_at(offset, bytes)
            }
            Self::Cursor(file) => {
                let waiting = crate::fsync_stats::StageTimer::diagnostic(wait_stage);
                let mut file = Self::cursor(file)?;
                drop(waiting);
                let _read = crate::fsync_stats::StageTimer::diagnostic(read_stage);
                file.read_exact_at(offset, bytes)
            }
        }
    }

    fn cursor(file: &Mutex<Box<dyn VfsFile>>) -> io::Result<MutexGuard<'_, Box<dyn VfsFile>>> {
        file.lock()
            .map_err(|_| io::Error::other("shared read file lock poisoned"))
    }
}

/// Persists file data. Issues a second sync only on VFS implementations that
/// explicitly request double-sync barriers for single-lost-sync fault
/// simulation (`DeterministicVfs`); real filesystems pay a single `fdatasync`.
/// Explicit sync errors always fail immediately.
pub(crate) fn sync_data_barrier(file: &mut dyn VfsFile) -> io::Result<()> {
    file.sync_data()?;
    if file.requires_double_sync_barrier() {
        file.sync_data()?;
    }
    Ok(())
}

/// Persists file data and metadata. Issues a second sync only when the file's
/// VFS requests double-sync barriers (`DeterministicVfs`); real filesystems pay
/// a single `fsync`.
pub(crate) fn sync_all_barrier(file: &mut dyn VfsFile) -> io::Result<()> {
    file.sync_all()?;
    if file.requires_double_sync_barrier() {
        file.sync_all()?;
    }
    Ok(())
}

/// Publishes namespace changes. Issues a second directory sync only when the
/// VFS requests double-sync barriers (`DeterministicVfs`); real filesystems pay
/// a single directory `fsync`.
pub(crate) fn sync_directory_barrier(vfs: &dyn Vfs, path: &Path) -> io::Result<()> {
    vfs.sync_directory(path)?;
    if vfs.requires_double_sync_barrier() {
        vfs.sync_directory(path)?;
    }
    Ok(())
}

/// Names the staging file a rename-publishing writer fills and syncs beside
/// its destination: `prefix` then `identifier` in canonical lowercase
/// hyphenated form. A crash before the rename leaves this exact name for the
/// collectors, which recognize it with [`is_hyphenated_temporary_name`].
pub(crate) fn hyphenated_temporary_name(prefix: &str, identifier: uuid::Uuid) -> String {
    format!("{prefix}{}", identifier.hyphenated())
}

/// Whether `name` is exactly what [`hyphenated_temporary_name`] mints for
/// `prefix`. Other spellings of a UUID (simple, braced, uppercase) are not
/// recognized, so a collector removes only files an engine writer created.
pub(crate) fn is_hyphenated_temporary_name(name: &str, prefix: &str) -> bool {
    name.strip_prefix(prefix).is_some_and(|identifier| {
        uuid::Uuid::parse_str(identifier)
            .is_ok_and(|parsed| parsed.hyphenated().to_string() == identifier)
    })
}

/// Independently observed filesystem dimensions; unknown accounting is explicit.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct FilesystemCapacity {
    pub total_bytes: Option<u64>,
    pub available_bytes: Option<u64>,
    pub total_inodes: Option<u64>,
    pub available_inodes: Option<u64>,
}

pub trait Vfs: Send + Sync {
    /// Independent ordinary file handles share current lengths and may append
    /// disjoint WAL regions. Stateful/encrypting wrappers default to fallback.
    fn supports_buffered_wal_writes(&self) -> bool {
        false
    }

    /// Independent files may be created, written, synced and renamed from
    /// concurrent threads, each sequence keeping its own order. Wrappers that
    /// impose one global operation order (deterministic simulation, gated
    /// race specifications) or keep per-store mutable state default to one
    /// caller at a time.
    fn supports_concurrent_file_publication(&self) -> bool {
        false
    }

    /// Whether directory durability barriers must issue a second
    /// `sync_directory` call to tolerate a single silently dropped sync in
    /// fault simulation (`DeterministicVfs`). Real filesystems (`RealVfs`)
    /// return `false` to avoid redundant directory fsyncs.
    fn requires_double_sync_barrier(&self) -> bool {
        false
    }

    fn filesystem_capacity(&self, _path: &Path) -> io::Result<FilesystemCapacity> {
        Ok(FilesystemCapacity::default())
    }
    fn open(&self, path: &Path, request: OpenRequest) -> io::Result<Box<dyn VfsFile>>;
    fn open_positioned_reader(
        &self,
        _path: &Path,
    ) -> io::Result<Option<Arc<dyn VfsPositionedReader>>> {
        Ok(None)
    }
    fn create_dir(&self, path: &Path) -> io::Result<()>;
    fn rename(&self, source: &Path, destination: &Path) -> io::Result<()>;
    fn remove_file(&self, path: &Path) -> io::Result<()>;
    fn metadata(&self, path: &Path) -> io::Result<FileKind>;
    fn read_directory(&self, path: &Path) -> io::Result<Vec<PathBuf>>;
    /// Every entry of `path`, sorted by path, with the kind the listing
    /// itself reports. The default reports none, so a caller classifies each
    /// entry it needs with one [`Vfs::metadata`] call.
    fn read_directory_entries(&self, path: &Path) -> io::Result<Vec<DirectoryEntry>> {
        Ok(self
            .read_directory(path)?
            .into_iter()
            .map(|path| DirectoryEntry { path, kind: None })
            .collect())
    }
    fn read_directory_bounded(
        &self,
        path: &Path,
        maximum_entries: usize,
    ) -> io::Result<BoundedDirectoryEntries>;
    fn match_directory_prefix_bounded(
        &self,
        path: &Path,
        name_prefix: &str,
        maximum_entries_scanned: usize,
        maximum_matches: usize,
    ) -> io::Result<BoundedDirectoryMatches>;
    fn sync_directory(&self, path: &Path) -> io::Result<()>;
}

pub struct RealVfs;

struct RealFile {
    file: File,
    path: PathBuf,
    owns_exclusive_lock: bool,
}

impl Drop for RealFile {
    fn drop(&mut self) {
        if self.owns_exclusive_lock {
            // dup/fork aliases may outlive this lease until child exec. An
            // explicit unlock binds authority ownership to this guard, matching
            // SimulatedFile, rather than to the last inherited descriptor.
            let _ = FileExt::unlock(&self.file);
        }
    }
}

fn vectored_length(buffers: &[IoSlice<'_>]) -> io::Result<usize> {
    buffers.iter().try_fold(0_usize, |length, buffer| {
        length.checked_add(buffer.len()).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "vectored write length overflow",
            )
        })
    })
}

fn write_all_vectored(writer: &mut impl Write, buffers: &mut [IoSlice<'_>]) -> io::Result<()> {
    write_all_vectored_reporting(writer, buffers).map_err(|(error, _)| error)
}

/// `write_all_vectored`, whose error says whether any byte was written first.
fn write_all_vectored_reporting(
    writer: &mut impl Write,
    mut buffers: &mut [IoSlice<'_>],
) -> Result<(), (io::Error, bool)> {
    let mut wrote = false;
    while !buffers.is_empty() {
        if buffers[0].is_empty() {
            buffers = &mut buffers[1..];
            continue;
        }
        match writer.write_vectored(buffers) {
            Ok(0) => {
                return Err((
                    io::Error::new(io::ErrorKind::WriteZero, "vectored write made no progress"),
                    wrote,
                ))
            }
            Ok(written) => {
                wrote = true;
                IoSlice::advance_slices(&mut buffers, written);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err((error, wrote)),
        }
    }
    Ok(())
}

impl VfsFile for RealFile {
    fn len(&self) -> io::Result<u64> {
        let _profile = crate::request_profile::Probe::new(crate::request_profile::VFS_METADATA);
        Ok(self
            .file
            .metadata()
            .map_err(on_path("len", &self.path))?
            .len())
    }

    fn read_all(&mut self, maximum_bytes: usize) -> io::Result<Vec<u8>> {
        let length = VfsFile::len(self)?;
        self.read_all_with_observed_length(maximum_bytes, length)
    }

    fn read_all_with_observed_length(
        &mut self,
        maximum_bytes: usize,
        length: u64,
    ) -> io::Result<Vec<u8>> {
        let _profile = crate::request_profile::Probe::new(crate::request_profile::VFS_READ);
        crate::request_profile::work(crate::request_profile::Work::ReadBytes, length);
        if length > maximum_bytes as u64 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "file exceeds its read admission bound",
            ));
        }
        self.file
            .seek(SeekFrom::Start(0))
            .map_err(on_path("read", &self.path))?;
        let mut bytes = Vec::with_capacity(length as usize);
        Read::by_ref(&mut self.file)
            .take(maximum_bytes.saturating_add(1) as u64)
            .read_to_end(&mut bytes)
            .map_err(on_path("read", &self.path))?;
        if bytes.len() > maximum_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "file exceeds its read admission bound",
            ));
        }
        Ok(bytes)
    }

    fn read_exact_at(&mut self, offset: u64, bytes: &mut [u8]) -> io::Result<()> {
        let _profile = crate::request_profile::Probe::new(crate::request_profile::VFS_READ);
        self.file
            .seek(SeekFrom::Start(offset))
            .map_err(on_path("read", &self.path))?;
        crate::request_profile::work(crate::request_profile::Work::ReadBytes, bytes.len() as u64);
        self.file
            .read_exact(bytes)
            .map_err(on_path("read", &self.path))
    }

    fn write_all_at(&mut self, offset: u64, bytes: &[u8]) -> io::Result<()> {
        let _profile = crate::request_profile::Probe::new(crate::request_profile::VFS_WRITE);
        self.file
            .seek(SeekFrom::Start(offset))
            .map_err(on_path("write", &self.path))?;
        crate::request_profile::work(crate::request_profile::Work::WriteBytes, bytes.len() as u64);
        self.file
            .write_all(bytes)
            .map_err(on_path("write", &self.path))
    }

    fn write_all_vectored_at(
        &mut self,
        offset: u64,
        buffers: &mut [IoSlice<'_>],
    ) -> io::Result<()> {
        let _profile = crate::request_profile::Probe::new(crate::request_profile::VFS_WRITE);
        let length = vectored_length(buffers)?;
        self.file
            .seek(SeekFrom::Start(offset))
            .map_err(on_path("write", &self.path))?;
        crate::request_profile::work(crate::request_profile::Work::WriteBytes, length as u64);
        write_all_vectored(&mut self.file, buffers).map_err(on_path("write", &self.path))
    }

    /// A write syscall that fails returns no count, so a failure before the
    /// first successful call wrote nothing; one after it may have.
    fn write_all_vectored_at_proving_nothing_written(
        &mut self,
        offset: u64,
        buffers: &mut [IoSlice<'_>],
    ) -> io::Result<()> {
        let _profile = crate::request_profile::Probe::new(crate::request_profile::VFS_WRITE);
        let length = vectored_length(buffers).map_err(nothing_written)?;
        self.file
            .seek(SeekFrom::Start(offset))
            .map_err(|error| nothing_written(annotate("write", &self.path, None, error)))?;
        crate::request_profile::work(crate::request_profile::Work::WriteBytes, length as u64);
        write_all_vectored_reporting(&mut self.file, buffers).map_err(|(error, wrote)| {
            let error = annotate("write", &self.path, None, error);
            if wrote {
                error
            } else {
                nothing_written(error)
            }
        })
    }

    fn set_len(&mut self, length: u64) -> io::Result<()> {
        let _profile = crate::request_profile::Probe::new(crate::request_profile::VFS_MUTATE);
        self.file
            .set_len(length)
            .map_err(on_path("set_len", &self.path))
    }

    fn preallocate_zeroed(&mut self, target_len: u64) -> io::Result<u64> {
        let current_len = VfsFile::len(self)?;
        if target_len <= current_len {
            return Ok(current_len);
        }
        static ZERO_CHUNK: [u8; 64 * 1024] = [0_u8; 64 * 1024];
        let _profile = crate::request_profile::Probe::new(crate::request_profile::VFS_WRITE);
        self.file
            .seek(SeekFrom::Start(current_len))
            .map_err(on_path("preallocate_zeroed", &self.path))?;
        let mut remaining = target_len - current_len;
        while remaining > 0 {
            let chunk = (remaining as usize).min(ZERO_CHUNK.len());
            if let Err(error) = self.file.write_all(&ZERO_CHUNK[..chunk]) {
                // Restore original length so a volume-full refusal leaves the
                // file untouched and callers can fall back to exact-size writes.
                let _ = self.file.set_len(current_len);
                return Err(annotate("preallocate_zeroed", &self.path, None, error));
            }
            remaining -= chunk as u64;
        }
        crate::request_profile::work(
            crate::request_profile::Work::WriteBytes,
            target_len - current_len,
        );
        if let Err(error) = self.file.sync_all() {
            let _ = self.file.set_len(current_len);
            return Err(annotate("preallocate_zeroed", &self.path, None, error));
        }
        Ok(target_len)
    }

    fn sync_data(&mut self) -> io::Result<()> {
        let _profile = crate::request_profile::Probe::new(crate::request_profile::VFS_SYNC);
        self.file
            .sync_data()
            .map_err(on_path("sync_data", &self.path))
    }

    fn sync_all(&mut self) -> io::Result<()> {
        let _profile = crate::request_profile::Probe::new(crate::request_profile::VFS_SYNC);
        self.file
            .sync_all()
            .map_err(on_path("sync_all", &self.path))
    }

    fn try_lock_exclusive(&mut self) -> io::Result<()> {
        let _profile = crate::request_profile::Probe::new(crate::request_profile::VFS_MUTATE);
        self.file
            .try_lock_exclusive()
            .map_err(on_path("lock", &self.path))?;
        self.owns_exclusive_lock = true;
        Ok(())
    }
}

impl Vfs for RealVfs {
    fn supports_buffered_wal_writes(&self) -> bool {
        true
    }
    fn supports_concurrent_file_publication(&self) -> bool {
        true
    }
    #[allow(clippy::useless_conversion)]
    fn filesystem_capacity(&self, path: &Path) -> io::Result<FilesystemCapacity> {
        let mut probe = path;
        loop {
            match fs::metadata(probe) {
                Ok(_) => break,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    probe = probe.parent().ok_or(error)?;
                }
                Err(error) => return Err(annotate("metadata", probe, None, error)),
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let path = std::ffi::CString::new(probe.as_os_str().as_bytes()).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "filesystem path contains NUL")
            })?;
            let mut info = std::mem::MaybeUninit::<libc::statvfs>::uninit();
            // SAFETY: path is NUL terminated and info points to writable statvfs storage.
            if unsafe { libc::statvfs(path.as_ptr(), info.as_mut_ptr()) } != 0 {
                return Err(annotate("statvfs", probe, None, io::Error::last_os_error()));
            }
            // SAFETY: a successful statvfs initialized the complete structure.
            let info = unsafe { info.assume_init() };
            // statvfs counter widths are platform-defined (macOS reports u32
            // block/inode counts, Linux u64); normalize once so the capacity
            // math compiles and saturates identically on every unix target.
            let f_blocks: u64 = info.f_blocks.into();
            let f_frsize: u64 = info.f_frsize.into();
            let f_bavail: u64 = info.f_bavail.into();
            let f_files: u64 = info.f_files.into();
            let f_favail: u64 = info.f_favail.into();
            let bytes_known = f_blocks > 0 && f_frsize > 0;
            let inodes_known = f_files > 0;
            Ok(FilesystemCapacity {
                total_bytes: bytes_known.then(|| f_blocks.saturating_mul(f_frsize)),
                available_bytes: bytes_known.then(|| f_bavail.saturating_mul(f_frsize)),
                total_inodes: inodes_known.then_some(f_files),
                available_inodes: inodes_known.then_some(f_favail),
            })
        }
        #[cfg(not(unix))]
        {
            Ok(FilesystemCapacity {
                total_bytes: fs2::total_space(probe).ok(),
                available_bytes: fs2::available_space(probe).ok(),
                ..FilesystemCapacity::default()
            })
        }
    }

    fn open_positioned_reader(
        &self,
        path: &Path,
    ) -> io::Result<Option<Arc<dyn VfsPositionedReader>>> {
        #[cfg(unix)]
        {
            let _open = crate::request_profile::Probe::new(crate::request_profile::VFS_OPEN);
            let file = OpenOptions::new()
                .read(true)
                .open(path)
                .map_err(on_path("open", path))?;
            Ok(Some(Arc::new(RealFile {
                file,
                path: path.to_path_buf(),
                owns_exclusive_lock: false,
            })))
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            Ok(None)
        }
    }
    fn open(&self, path: &Path, request: OpenRequest) -> io::Result<Box<dyn VfsFile>> {
        let _profile = crate::request_profile::Probe::new(crate::request_profile::VFS_OPEN);
        let operation = if request.create_new {
            "create_new"
        } else if request.create {
            "create"
        } else if request.write {
            "open_write"
        } else {
            "open"
        };
        let file = OpenOptions::new()
            .read(request.read)
            .write(request.write)
            .create(request.create)
            .create_new(request.create_new)
            .truncate(request.truncate)
            .open(path)
            .map_err(on_path(operation, path))?;
        Ok(Box::new(RealFile {
            file,
            path: path.to_path_buf(),
            owns_exclusive_lock: false,
        }))
    }

    fn create_dir(&self, path: &Path) -> io::Result<()> {
        let _profile = crate::request_profile::Probe::new(crate::request_profile::VFS_MUTATE);
        fs::create_dir(path).map_err(on_path("create_dir", path))
    }

    fn rename(&self, source: &Path, destination: &Path) -> io::Result<()> {
        let _profile = crate::request_profile::Probe::new(crate::request_profile::VFS_MUTATE);
        fs::rename(source, destination)
            .map_err(|error| annotate("rename", source, Some(destination), error))
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        let _profile = crate::request_profile::Probe::new(crate::request_profile::VFS_MUTATE);
        fs::remove_file(path).map_err(on_path("remove_file", path))
    }

    fn metadata(&self, path: &Path) -> io::Result<FileKind> {
        let _profile = crate::request_profile::Probe::new(crate::request_profile::VFS_METADATA);
        let metadata = fs::symlink_metadata(path).map_err(on_path("metadata", path))?;
        if metadata.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "VFS path may not be a symbolic link",
            ));
        }
        if metadata.file_type().is_file() {
            Ok(FileKind::File)
        } else if metadata.file_type().is_dir() {
            Ok(FileKind::Directory)
        } else {
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "VFS path has an unsupported file kind",
            ))
        }
    }

    fn read_directory(&self, path: &Path) -> io::Result<Vec<PathBuf>> {
        let _profile = crate::request_profile::Probe::new(crate::request_profile::VFS_DIRECTORY);
        let mut entries = Vec::new();
        for entry in fs::read_dir(path).map_err(on_path("read_directory", path))? {
            entries.push(entry.map_err(on_path("read_directory", path))?.path());
        }
        entries.sort();
        Ok(entries)
    }

    fn read_directory_entries(&self, path: &Path) -> io::Result<Vec<DirectoryEntry>> {
        let _profile = crate::request_profile::Probe::new(crate::request_profile::VFS_DIRECTORY);
        let mut entries = Vec::new();
        for entry in fs::read_dir(path).map_err(on_path("read_directory", path))? {
            let entry = entry.map_err(on_path("read_directory", path))?;
            // `d_type` where the filesystem reports it; std falls back to one
            // `lstat` only for `DT_UNKNOWN`. Links and other kinds, and an
            // entry that vanished before that fallback, stay unclassified, so
            // `metadata` answers for them exactly as it always did.
            let kind = match entry.file_type() {
                Ok(file_type) if file_type.is_file() => Some(FileKind::File),
                Ok(file_type) if file_type.is_dir() => Some(FileKind::Directory),
                _ => None,
            };
            entries.push(DirectoryEntry {
                path: entry.path(),
                kind,
            });
        }
        entries.sort_unstable_by(|left, right| left.path.cmp(&right.path));
        Ok(entries)
    }

    fn read_directory_bounded(
        &self,
        path: &Path,
        maximum_entries: usize,
    ) -> io::Result<BoundedDirectoryEntries> {
        let _profile = crate::request_profile::Probe::new(crate::request_profile::VFS_DIRECTORY);
        if maximum_entries == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "directory entry bound must be nonzero",
            ));
        }
        let mut entries = Vec::with_capacity(maximum_entries);
        let mut has_more = false;
        for entry in fs::read_dir(path).map_err(on_path("read_directory", path))? {
            if entries.len() == maximum_entries {
                has_more = true;
                break;
            }
            entries.push(entry.map_err(on_path("read_directory", path))?.path());
        }
        entries.sort();
        Ok(BoundedDirectoryEntries { entries, has_more })
    }

    fn match_directory_prefix_bounded(
        &self,
        path: &Path,
        name_prefix: &str,
        maximum_entries_scanned: usize,
        maximum_matches: usize,
    ) -> io::Result<BoundedDirectoryMatches> {
        let _profile = crate::request_profile::Probe::new(crate::request_profile::VFS_DIRECTORY);
        if name_prefix.is_empty() || maximum_entries_scanned == 0 || maximum_matches == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "directory match bounds and prefix must be nonzero",
            ));
        }
        let mut result = BoundedDirectoryMatches::default();
        for entry in fs::read_dir(path).map_err(on_path("read_directory", path))? {
            if result.scanned_entries == maximum_entries_scanned {
                result.has_more_entries = true;
                break;
            }
            let candidate = entry.map_err(on_path("read_directory", path))?.path();
            result.scanned_entries += 1;
            if candidate
                .file_name()
                .and_then(|value| value.to_str())
                .is_some_and(|name| name.starts_with(name_prefix))
            {
                if result.matches.len() < maximum_matches {
                    result.matches.push(candidate);
                    if result.matches.len() == maximum_matches {
                        result.has_more_entries = true;
                        break;
                    }
                } else {
                    result.has_more_matches = true;
                }
            }
        }
        result.matches.sort();
        Ok(result)
    }

    fn sync_directory(&self, path: &Path) -> io::Result<()> {
        let _profile = crate::request_profile::Probe::new(crate::request_profile::VFS_SYNC);
        #[cfg(unix)]
        {
            File::open(path)
                .map_err(on_path("sync_directory", path))?
                .sync_all()
                .map_err(on_path("sync_directory", path))
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            Ok(())
        }
    }
}

#[derive(Clone)]
pub struct DeterministicVfs {
    shared: Arc<Mutex<SimulatedState>>,
}

struct SimulatedState {
    working_files: BTreeMap<PathBuf, Vec<u8>>,
    synced_files: BTreeMap<PathBuf, Vec<u8>>,
    durable_files: BTreeMap<PathBuf, Vec<u8>>,
    working_directories: BTreeSet<PathBuf>,
    durable_directories: BTreeSet<PathBuf>,
    locked_files: BTreeSet<PathBuf>,
    operation_count: u64,
    faults: Vec<FaultRule>,
    trace: Vec<Operation>,
    /// Paths whose entries a test listing read since the last fault reset.
    /// `trace` records only the operation kind, so a specification that must
    /// separate a data-root scan from a block-shard listing reads this.
    #[cfg(test)]
    directory_reads: Vec<PathBuf>,
    #[cfg(test)]
    operation_fault: Option<(Operation, usize, FaultAction, bool)>,
    #[cfg(test)]
    capacity: FilesystemCapacity,
    #[cfg(test)]
    concurrent_file_publication: bool,
    #[cfg(test)]
    directory_entry_caps: BTreeMap<PathBuf, usize>,
    #[cfg(test)]
    directory_held_entries: BTreeMap<PathBuf, usize>,
}

/// Refuses a new name in a directory holding at least its cap of names, as a
/// DolphinFS directory past its entry cap does. A rename's source still
/// counts while it moves, so a rename can be refused where the create of its
/// source was not.
#[cfg(test)]
fn refuse_name_past_cap(state: &SimulatedState, path: &Path) -> io::Result<()> {
    let Some(directory) = path.parent() else {
        return Ok(());
    };
    let Some(&cap) = state.directory_entry_caps.get(directory) else {
        return Ok(());
    };
    let names = state
        .working_files
        .keys()
        .chain(state.working_directories.iter())
        .filter(|candidate| candidate.parent() == Some(directory))
        .count()
        + state
            .directory_held_entries
            .get(directory)
            .copied()
            .unwrap_or(0);
    if names < cap {
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    return Err(io::Error::from_raw_os_error(libc::EREMOTEIO));
    #[cfg(not(target_os = "linux"))]
    return Err(io::Error::from(io::ErrorKind::StorageFull));
}

struct SimulatedFile {
    path: PathBuf,
    readable: bool,
    writable: bool,
    owns_exclusive_lock: bool,
    shared: Arc<Mutex<SimulatedState>>,
}

fn poisoned() -> io::Error {
    io::Error::other("deterministic VFS state lock was poisoned")
}

fn parent(path: &Path) -> io::Result<&Path> {
    path.parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "VFS path has no parent"))
}

fn state(shared: &Arc<Mutex<SimulatedState>>) -> io::Result<MutexGuard<'_, SimulatedState>> {
    shared.lock().map_err(|_| poisoned())
}

fn before(state: &mut SimulatedState, operation: Operation) -> io::Result<Option<FaultAction>> {
    state.operation_count = state
        .operation_count
        .checked_add(1)
        .ok_or_else(|| io::Error::other("VFS operation counter overflow"))?;
    state.trace.push(operation);
    let action = state
        .faults
        .iter()
        .find(|fault| fault.operation_number == state.operation_count)
        .map(|fault| fault.action);
    #[cfg(test)]
    let action = if let Some((target, remaining, injected, fired)) = &mut state.operation_fault {
        if *target == operation && !*fired {
            *remaining -= 1;
            if *remaining == 0 {
                *fired = true;
                Some(*injected)
            } else {
                action
            }
        } else {
            action
        }
    } else {
        action
    };
    if let Some(FaultAction::ErrorBefore(kind)) = action {
        return Err(io::Error::new(kind, "deterministic VFS injected error"));
    }
    if matches!(action, Some(FaultAction::ShortWrite(_))) && operation != Operation::Write {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "ShortWrite fault did not target a write",
        ));
    }
    if matches!(action, Some(FaultAction::DropSync))
        && !matches!(
            operation,
            Operation::SyncData | Operation::SyncAll | Operation::SyncDirectory
        )
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "DropSync fault did not target a sync",
        ));
    }
    Ok(action)
}

impl DeterministicVfs {
    #[cfg(test)]
    pub(crate) fn set_filesystem_capacity(&self, capacity: FilesystemCapacity) -> io::Result<()> {
        state(&self.shared)?.capacity = capacity;
        Ok(())
    }

    /// Lets a specification drive concurrent file publication through the
    /// simulation; operations still serialize on the state lock, so outcomes
    /// stay checkable while their interleaving varies between runs.
    #[cfg(test)]
    pub(crate) fn allow_concurrent_file_publication(&self) -> io::Result<()> {
        state(&self.shared)?.concurrent_file_publication = true;
        Ok(())
    }

    /// Caps `directory` (which may not exist yet) at `names` entries: a create
    /// of a file or directory there, or a rename into it, that would add a name
    /// to a directory already holding `names` fails with EREMOTEIO and changes
    /// nothing, like a DolphinFS directory past its entry cap.
    #[cfg(test)]
    pub(crate) fn cap_directory_entries(&self, directory: &Path, names: usize) -> io::Result<()> {
        state(&self.shared)?
            .directory_entry_caps
            .insert(directory.to_path_buf(), names);
        Ok(())
    }

    /// Counts `names` more entries in `directory` toward its entry cap
    /// without creating them: no listing, read or crash image shows them. A
    /// DolphinFS shard holding a million names is modelled without a million
    /// simulated files.
    #[cfg(test)]
    pub(crate) fn hold_directory_entries(&self, directory: &Path, names: usize) -> io::Result<()> {
        state(&self.shared)?
            .directory_held_entries
            .insert(directory.to_path_buf(), names);
        Ok(())
    }

    pub fn new(fault: Option<FaultRule>) -> Self {
        let root = PathBuf::from("/");
        Self {
            shared: Arc::new(Mutex::new(SimulatedState {
                working_files: BTreeMap::new(),
                synced_files: BTreeMap::new(),
                durable_files: BTreeMap::new(),
                working_directories: BTreeSet::from([root.clone()]),
                durable_directories: BTreeSet::from([root]),
                locked_files: BTreeSet::new(),
                operation_count: 0,
                faults: fault.into_iter().collect(),
                trace: Vec::new(),
                #[cfg(test)]
                directory_reads: Vec::new(),
                #[cfg(test)]
                operation_fault: None,
                #[cfg(test)]
                capacity: FilesystemCapacity::default(),
                #[cfg(test)]
                concurrent_file_publication: false,
                #[cfg(test)]
                directory_entry_caps: BTreeMap::new(),
                #[cfg(test)]
                directory_held_entries: BTreeMap::new(),
            })),
        }
    }

    /// Independent crash image for repeatable fault campaigns. Reusing one
    /// durable seed keeps authority UUIDs and content-derived directory layouts
    /// identical; no volatile bytes, live locks, counters or faults are copied.
    #[cfg(test)]
    pub(crate) fn fork_durable(&self) -> io::Result<Self> {
        let source = state(&self.shared)?;
        Ok(Self {
            shared: Arc::new(Mutex::new(SimulatedState {
                working_files: source.durable_files.clone(),
                synced_files: source.durable_files.clone(),
                durable_files: source.durable_files.clone(),
                working_directories: source.durable_directories.clone(),
                durable_directories: source.durable_directories.clone(),
                locked_files: BTreeSet::new(),
                operation_count: 0,
                faults: Vec::new(),
                trace: Vec::new(),
                #[cfg(test)]
                directory_reads: Vec::new(),
                #[cfg(test)]
                operation_fault: None,
                #[cfg(test)]
                capacity: FilesystemCapacity::default(),
                #[cfg(test)]
                concurrent_file_publication: false,
                #[cfg(test)]
                directory_entry_caps: BTreeMap::new(),
                #[cfg(test)]
                directory_held_entries: BTreeMap::new(),
            })),
        })
    }

    pub fn crash(&self) -> io::Result<()> {
        let mut state = state(&self.shared)?;
        state.working_files = state.durable_files.clone();
        state.synced_files = state.durable_files.clone();
        state.working_directories = state.durable_directories.clone();
        state.locked_files.clear();
        Ok(())
    }

    pub fn arm_fault(&self, fault: Option<FaultRule>) -> io::Result<()> {
        self.arm_faults(fault.as_slice())
    }

    /// Arms several faults at once for correlated-loss certification: each
    /// rule fires when the operation counter reaches its number, so two
    /// dropped syncs in one crash window model a power failure that loses
    /// more than one barrier call. Rules are stored sorted by operation
    /// number; duplicate numbers collapse to the first rule.
    pub fn arm_faults(&self, faults: &[FaultRule]) -> io::Result<()> {
        let mut state = state(&self.shared)?;
        state.operation_count = 0;
        state.trace.clear();
        #[cfg(test)]
        {
            state.directory_reads.clear();
            state.operation_fault = None;
        }
        let mut rules = faults.to_vec();
        rules.sort_by_key(|rule| rule.operation_number);
        rules.dedup_by_key(|rule| rule.operation_number);
        state.faults = rules;
        Ok(())
    }

    /// Targets the nth operation of one kind when randomized segment paths
    /// change interleaving. Callers must assert firing before claiming coverage.
    #[cfg(test)]
    pub(crate) fn arm_operation_fault(
        &self,
        operation: Operation,
        occurrence: usize,
        action: FaultAction,
    ) -> io::Result<()> {
        assert!(occurrence > 0);
        self.arm_fault(None)?;
        state(&self.shared)?.operation_fault = Some((operation, occurrence, action, false));
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn operation_fault_fired(&self) -> io::Result<bool> {
        Ok(state(&self.shared)?
            .operation_fault
            .is_some_and(|(_, _, _, fired)| fired))
    }

    pub fn trace(&self) -> io::Result<Vec<Operation>> {
        Ok(state(&self.shared)?.trace.clone())
    }

    /// Paths whose entries a test directory listing read since the last
    /// [`Self::arm_fault`] reset, in call order. The operation trace names only
    /// the kind, so a specification that must separate a data-root scan from a
    /// block-shard listing reads this.
    #[cfg(test)]
    pub(crate) fn directory_reads(&self) -> io::Result<Vec<PathBuf>> {
        Ok(state(&self.shared)?.directory_reads.clone())
    }

    pub fn durable_file(&self, path: &Path) -> io::Result<Option<Vec<u8>>> {
        Ok(state(&self.shared)?.durable_files.get(path).cloned())
    }
}

impl Vfs for DeterministicVfs {
    fn supports_buffered_wal_writes(&self) -> bool {
        true
    }
    fn requires_double_sync_barrier(&self) -> bool {
        true
    }
    fn supports_concurrent_file_publication(&self) -> bool {
        #[cfg(test)]
        {
            state(&self.shared).is_ok_and(|state| state.concurrent_file_publication)
        }
        #[cfg(not(test))]
        {
            false
        }
    }
    fn filesystem_capacity(&self, _path: &Path) -> io::Result<FilesystemCapacity> {
        #[cfg(test)]
        {
            Ok(state(&self.shared)?.capacity)
        }
        #[cfg(not(test))]
        {
            Ok(FilesystemCapacity::default())
        }
    }

    fn open_positioned_reader(
        &self,
        path: &Path,
    ) -> io::Result<Option<Arc<dyn VfsPositionedReader>>> {
        // Use ordinary admission and the same Open fault before sharing a
        // cursor-free simulated handle; every read still records its fault.
        self.open(
            path,
            OpenRequest {
                read: true,
                ..OpenRequest::default()
            },
        )?;
        Ok(Some(Arc::new(SimulatedFile {
            shared: Arc::clone(&self.shared),
            path: path.to_owned(),
            readable: true,
            writable: false,
            owns_exclusive_lock: false,
        })))
    }
    fn open(&self, path: &Path, request: OpenRequest) -> io::Result<Box<dyn VfsFile>> {
        let mut state = state(&self.shared)?;
        before(&mut state, Operation::Open)?;
        if !state.working_directories.contains(parent(path)?) {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "VFS parent is missing",
            ));
        }
        let exists = state.working_files.contains_key(path);
        if request.create_new && exists {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "VFS file exists",
            ));
        }
        if !(exists || request.create || request.create_new) {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("VFS file is missing: {}", path.display()),
            ));
        }
        #[cfg(test)]
        if !exists {
            refuse_name_past_cap(&state, path)?;
        }
        if !exists || request.truncate {
            state.working_files.insert(path.to_path_buf(), Vec::new());
        }
        Ok(Box::new(SimulatedFile {
            path: path.to_path_buf(),
            readable: request.read,
            writable: request.write,
            owns_exclusive_lock: false,
            shared: Arc::clone(&self.shared),
        }))
    }

    fn create_dir(&self, path: &Path) -> io::Result<()> {
        let mut state = state(&self.shared)?;
        before(&mut state, Operation::CreateDir)?;
        if !state.working_directories.contains(parent(path)?) {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "VFS parent is missing",
            ));
        }
        #[cfg(test)]
        if !state.working_directories.contains(path) {
            refuse_name_past_cap(&state, path)?;
        }
        if !state.working_directories.insert(path.to_path_buf()) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "VFS directory exists",
            ));
        }
        Ok(())
    }

    fn rename(&self, source: &Path, destination: &Path) -> io::Result<()> {
        let mut state = state(&self.shared)?;
        before(&mut state, Operation::Rename)?;
        if state.working_files.contains_key(destination) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "VFS rename destination exists",
            ));
        }
        #[cfg(test)]
        refuse_name_past_cap(&state, destination)?;
        let bytes = state
            .working_files
            .remove(source)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "VFS source is missing"))?;
        state.working_files.insert(destination.to_path_buf(), bytes);
        if let Some(synced) = state.synced_files.remove(source) {
            state.synced_files.insert(destination.to_path_buf(), synced);
        }
        Ok(())
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        let mut state = state(&self.shared)?;
        before(&mut state, Operation::RemoveFile)?;
        state
            .working_files
            .remove(path)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "VFS file is missing"))?;
        state.synced_files.remove(path);
        Ok(())
    }

    fn metadata(&self, path: &Path) -> io::Result<FileKind> {
        let mut state = state(&self.shared)?;
        before(&mut state, Operation::Metadata)?;
        if state.working_files.contains_key(path) {
            Ok(FileKind::File)
        } else if state.working_directories.contains(path) {
            Ok(FileKind::Directory)
        } else {
            Err(io::Error::new(
                io::ErrorKind::NotFound,
                "VFS path is missing",
            ))
        }
    }

    fn read_directory(&self, path: &Path) -> io::Result<Vec<PathBuf>> {
        let mut state = state(&self.shared)?;
        before(&mut state, Operation::ReadDirectory)?;
        #[cfg(test)]
        state.directory_reads.push(path.to_path_buf());
        if !state.working_directories.contains(path) {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "VFS directory is missing",
            ));
        }
        let mut entries: Vec<_> = state
            .working_files
            .keys()
            .chain(state.working_directories.iter())
            .filter(|candidate| candidate.parent() == Some(path))
            .cloned()
            .collect();
        entries.sort();
        Ok(entries)
    }

    fn read_directory_entries(&self, path: &Path) -> io::Result<Vec<DirectoryEntry>> {
        let mut state = state(&self.shared)?;
        before(&mut state, Operation::ReadDirectory)?;
        #[cfg(test)]
        state.directory_reads.push(path.to_path_buf());
        if !state.working_directories.contains(path) {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "VFS directory is missing",
            ));
        }
        let files = state
            .working_files
            .keys()
            .filter(|candidate| candidate.parent() == Some(path))
            .map(|candidate| DirectoryEntry {
                path: candidate.clone(),
                kind: Some(FileKind::File),
            });
        let directories = state
            .working_directories
            .iter()
            .filter(|candidate| candidate.parent() == Some(path))
            .map(|candidate| DirectoryEntry {
                path: candidate.clone(),
                kind: Some(FileKind::Directory),
            });
        let mut entries: Vec<_> = files.chain(directories).collect();
        entries.sort_unstable_by(|left, right| left.path.cmp(&right.path));
        Ok(entries)
    }

    fn read_directory_bounded(
        &self,
        path: &Path,
        maximum_entries: usize,
    ) -> io::Result<BoundedDirectoryEntries> {
        if maximum_entries == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "directory entry bound must be nonzero",
            ));
        }
        let mut state = state(&self.shared)?;
        before(&mut state, Operation::ReadDirectory)?;
        #[cfg(test)]
        state.directory_reads.push(path.to_path_buf());
        if !state.working_directories.contains(path) {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "VFS directory is missing",
            ));
        }
        let mut entries = state
            .working_files
            .keys()
            .chain(state.working_directories.iter())
            .filter(|candidate| candidate.parent() == Some(path))
            .take(maximum_entries + 1)
            .cloned()
            .collect::<Vec<_>>();
        entries.sort();
        let has_more = entries.len() > maximum_entries;
        entries.truncate(maximum_entries);
        Ok(BoundedDirectoryEntries { entries, has_more })
    }

    fn match_directory_prefix_bounded(
        &self,
        path: &Path,
        name_prefix: &str,
        maximum_entries_scanned: usize,
        maximum_matches: usize,
    ) -> io::Result<BoundedDirectoryMatches> {
        if name_prefix.is_empty() || maximum_entries_scanned == 0 || maximum_matches == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "directory match bounds and prefix must be nonzero",
            ));
        }
        let mut state = state(&self.shared)?;
        before(&mut state, Operation::ReadDirectory)?;
        #[cfg(test)]
        state.directory_reads.push(path.to_path_buf());
        if !state.working_directories.contains(path) {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "VFS directory is missing",
            ));
        }
        let mut result = BoundedDirectoryMatches::default();
        for candidate in state
            .working_files
            .keys()
            .chain(state.working_directories.iter())
            .filter(|candidate| candidate.parent() == Some(path))
        {
            if result.scanned_entries == maximum_entries_scanned {
                result.has_more_entries = true;
                break;
            }
            result.scanned_entries += 1;
            if candidate
                .file_name()
                .and_then(|value| value.to_str())
                .is_some_and(|name| name.starts_with(name_prefix))
            {
                if result.matches.len() < maximum_matches {
                    result.matches.push(candidate.clone());
                    if result.matches.len() == maximum_matches {
                        result.has_more_entries = true;
                        break;
                    }
                } else {
                    result.has_more_matches = true;
                }
            }
        }
        result.matches.sort();
        Ok(result)
    }

    fn sync_directory(&self, path: &Path) -> io::Result<()> {
        let mut state = state(&self.shared)?;
        if matches!(
            before(&mut state, Operation::SyncDirectory)?,
            Some(FaultAction::DropSync)
        ) {
            return Ok(());
        }
        if !state.working_directories.contains(path) {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "VFS directory is missing",
            ));
        }
        if !state.durable_directories.contains(path) {
            // fsync on a newly created directory does not publish that
            // directory's name in its parent. The parent must be synced first.
            return Ok(());
        }
        let working_file_names: BTreeSet<_> = state
            .working_files
            .keys()
            .filter(|candidate| candidate.parent() == Some(path))
            .cloned()
            .collect();
        let durable_file_names: Vec<_> = state
            .durable_files
            .keys()
            .filter(|candidate| candidate.parent() == Some(path))
            .cloned()
            .collect();
        for stale in durable_file_names {
            if !working_file_names.contains(&stale) {
                state.durable_files.remove(&stale);
            }
        }
        for name in working_file_names {
            if let Some(bytes) = state.synced_files.get(&name).cloned() {
                state.durable_files.insert(name, bytes);
            }
        }
        let child_directories: Vec<_> = state
            .working_directories
            .iter()
            .filter(|candidate| candidate.parent() == Some(path))
            .cloned()
            .collect();
        state.durable_directories.extend(child_directories);
        Ok(())
    }
}

impl VfsFile for SimulatedFile {
    fn len(&self) -> io::Result<u64> {
        let mut state = state(&self.shared)?;
        before(&mut state, Operation::Metadata)?;
        Ok(state
            .working_files
            .get(&self.path)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "VFS file is missing"))?
            .len() as u64)
    }

    fn read_all(&mut self, maximum_bytes: usize) -> io::Result<Vec<u8>> {
        if !self.readable {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "VFS file is not readable",
            ));
        }
        let mut state = state(&self.shared)?;
        before(&mut state, Operation::Read)?;
        let bytes = state
            .working_files
            .get(&self.path)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "VFS file is missing"))?;
        if bytes.len() > maximum_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "file exceeds its read admission bound",
            ));
        }
        Ok(bytes.clone())
    }

    fn read_exact_at(&mut self, offset: u64, output: &mut [u8]) -> io::Result<()> {
        self.read_exact_at_shared(offset, output)
    }

    fn write_all_at(&mut self, offset: u64, bytes: &[u8]) -> io::Result<()> {
        if self.copy_at(offset, bytes)? != bytes.len() {
            return Err(injected_short_write());
        }
        Ok(())
    }

    /// Every failure but an injected short write happens before a byte is
    /// copied, matching a real write syscall that returns no count.
    fn write_all_vectored_at_proving_nothing_written(
        &mut self,
        offset: u64,
        buffers: &mut [IoSlice<'_>],
    ) -> io::Result<()> {
        let length = vectored_length(buffers).map_err(nothing_written)?;
        let mut bytes = Vec::with_capacity(length);
        for buffer in buffers.iter() {
            bytes.extend_from_slice(buffer);
        }
        if self.copy_at(offset, &bytes).map_err(nothing_written)? != bytes.len() {
            return Err(injected_short_write());
        }
        Ok(())
    }

    fn set_len(&mut self, length: u64) -> io::Result<()> {
        if !self.writable {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "VFS file is not writable",
            ));
        }
        let mut state = state(&self.shared)?;
        before(&mut state, Operation::SetLen)?;
        let length = usize::try_from(length)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "VFS length overflow"))?;
        state
            .working_files
            .get_mut(&self.path)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "VFS file is missing"))?
            .resize(length, 0);
        Ok(())
    }

    fn sync_data(&mut self) -> io::Result<()> {
        self.sync(Operation::SyncData)
    }

    fn sync_all(&mut self) -> io::Result<()> {
        self.sync(Operation::SyncAll)
    }

    fn requires_double_sync_barrier(&self) -> bool {
        true
    }

    fn try_lock_exclusive(&mut self) -> io::Result<()> {
        let mut state = state(&self.shared)?;
        before(&mut state, Operation::LockExclusive)?;
        if !state.locked_files.insert(self.path.clone()) {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "deterministic VFS file is already locked",
            ));
        }
        self.owns_exclusive_lock = true;
        Ok(())
    }
}

impl Drop for SimulatedFile {
    fn drop(&mut self) {
        if self.owns_exclusive_lock {
            if let Ok(mut state) = self.shared.lock() {
                state.locked_files.remove(&self.path);
            }
        }
    }
}

fn injected_short_write() -> io::Error {
    io::Error::new(
        io::ErrorKind::WriteZero,
        "deterministic VFS injected short write",
    )
}

impl SimulatedFile {
    /// Copies `bytes` (a prefix of them under a short-write fault) and returns
    /// how many; every error happens before anything is copied.
    fn copy_at(&mut self, offset: u64, bytes: &[u8]) -> io::Result<usize> {
        if !self.writable {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "VFS file is not writable",
            ));
        }
        let mut state = state(&self.shared)?;
        let action = before(&mut state, Operation::Write)?;
        let write_len = match action {
            Some(FaultAction::ShortWrite(maximum)) => maximum.min(bytes.len()),
            Some(FaultAction::DropSync) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "DropSync fault targeted a write",
                ));
            }
            _ => bytes.len(),
        };
        let offset = usize::try_from(offset)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "VFS offset overflow"))?;
        let file = state
            .working_files
            .get_mut(&self.path)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "VFS file is missing"))?;
        let end = offset
            .checked_add(write_len)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "VFS write overflow"))?;
        if file.len() < end {
            file.resize(end, 0);
        }
        file[offset..end].copy_from_slice(&bytes[..write_len]);
        Ok(write_len)
    }

    fn sync(&mut self, operation: Operation) -> io::Result<()> {
        let mut state = state(&self.shared)?;
        if matches!(before(&mut state, operation)?, Some(FaultAction::DropSync)) {
            return Ok(());
        }
        let bytes = state
            .working_files
            .get(&self.path)
            .cloned()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "VFS file is missing"))?;
        state.synced_files.insert(self.path.clone(), bytes.clone());
        if state.durable_files.contains_key(&self.path) {
            state.durable_files.insert(self.path.clone(), bytes);
        }
        Ok(())
    }
}

#[cfg(unix)]
impl VfsPositionedReader for RealFile {
    fn len(&self) -> io::Result<u64> {
        VfsFile::len(self)
    }
    fn read_exact_at(&self, offset: u64, bytes: &mut [u8]) -> io::Result<()> {
        let _read = crate::request_profile::Probe::new(crate::request_profile::VFS_READ);
        crate::request_profile::work(crate::request_profile::Work::ReadBytes, bytes.len() as u64);
        std::os::unix::fs::FileExt::read_exact_at(&self.file, bytes, offset)
            .map_err(on_path("read", &self.path))
    }
}

impl VfsPositionedReader for SimulatedFile {
    fn len(&self) -> io::Result<u64> {
        VfsFile::len(self)
    }
    fn read_exact_at(&self, offset: u64, bytes: &mut [u8]) -> io::Result<()> {
        self.read_exact_at_shared(offset, bytes)
    }
}

impl SimulatedFile {
    fn read_exact_at_shared(&self, offset: u64, output: &mut [u8]) -> io::Result<()> {
        if !self.readable {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "VFS file is not readable",
            ));
        }
        let mut state = state(&self.shared)?;
        before(&mut state, Operation::Read)?;
        let offset = usize::try_from(offset)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "VFS offset overflow"))?;
        let end = offset
            .checked_add(output.len())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "VFS read overflow"))?;
        let file = state
            .working_files
            .get(&self.path)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "VFS file is missing"))?;
        let source = file.get(offset..end).ok_or_else(|| {
            io::Error::new(io::ErrorKind::UnexpectedEof, "VFS range is truncated")
        })?;
        output.copy_from_slice(source);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn real_vfs_filesystem_capacity_reports_positive_totals_for_a_live_path() {
        let directory = tempfile::tempdir().unwrap();
        let capacity = RealVfs.filesystem_capacity(directory.path()).unwrap();
        assert!(capacity.total_bytes.unwrap_or(0) > 0);
        assert!(capacity.available_bytes.unwrap_or(0) > 0);
        assert!(capacity.total_inodes.unwrap_or(0) > 0);
        assert!(capacity.available_inodes.unwrap_or(0) > 0);
    }

    #[test]
    fn observed_length_read_retains_actual_bounds_when_file_grows_or_shrinks() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("bounded-read");
        fs::write(&path, b"seed").unwrap();
        let mut file = RealVfs
            .open(
                &path,
                OpenRequest {
                    read: true,
                    ..OpenRequest::default()
                },
            )
            .unwrap();
        let observed = file.len().unwrap();
        fs::write(&path, b"seed-grown").unwrap();
        assert_eq!(
            file.read_all_with_observed_length(16, observed).unwrap(),
            b"seed-grown"
        );
        fs::write(&path, b"x").unwrap();
        assert_eq!(
            file.read_all_with_observed_length(16, observed).unwrap(),
            b"x"
        );
        fs::write(&path, vec![b'x'; 256 * 1024]).unwrap();
        assert_eq!(
            file.read_all_with_observed_length(16, observed)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            file.read_all(16).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    /// Every OS error of a real filesystem call names the call and its path
    /// and keeps its kind; a write's nothing-written proof survives it.
    #[cfg(unix)]
    #[test]
    fn real_filesystem_errors_name_their_operation_and_path() {
        let directory = tempfile::tempdir().unwrap();
        let plain = directory.path().join("plain");
        fs::write(&plain, b"x").unwrap();
        // Every call through a regular file fails with ENOTDIR, also as root.
        let below = plain.join("child.blk");
        let expect = |error: io::Error, operation: &str, path: &Path, kind: io::ErrorKind| {
            assert_eq!(error.kind(), kind, "{error}");
            let message = error.to_string();
            assert!(
                message.contains(&format!(" op={operation} path={}", path.display())),
                "{message}"
            );
        };
        let not_a_directory = fs::metadata(&below).unwrap_err().kind();
        let read = OpenRequest {
            read: true,
            ..OpenRequest::default()
        };
        let create_new = OpenRequest {
            write: true,
            create_new: true,
            ..OpenRequest::default()
        };
        expect(
            RealVfs.metadata(&below).unwrap_err(),
            "metadata",
            &below,
            not_a_directory,
        );
        expect(
            RealVfs.open(&below, read).err().unwrap(),
            "open",
            &below,
            not_a_directory,
        );
        expect(
            RealVfs.open(&below, create_new).err().unwrap(),
            "create_new",
            &below,
            not_a_directory,
        );
        expect(
            RealVfs.open_positioned_reader(&below).err().unwrap(),
            "open",
            &below,
            not_a_directory,
        );
        expect(
            RealVfs.create_dir(&below).unwrap_err(),
            "create_dir",
            &below,
            not_a_directory,
        );
        expect(
            RealVfs.remove_file(&below).unwrap_err(),
            "remove_file",
            &below,
            not_a_directory,
        );
        expect(
            RealVfs.read_directory(&plain).unwrap_err(),
            "read_directory",
            &plain,
            not_a_directory,
        );
        expect(
            RealVfs.read_directory_entries(&plain).unwrap_err(),
            "read_directory",
            &plain,
            not_a_directory,
        );
        expect(
            RealVfs.sync_directory(&below).unwrap_err(),
            "sync_directory",
            &below,
            not_a_directory,
        );
        let target = directory.path().join("target.blk");
        let renamed = RealVfs.rename(&below, &target).unwrap_err();
        assert!(
            renamed
                .to_string()
                .ends_with(&format!(" destination={}", target.display())),
            "{renamed}"
        );
        expect(renamed, "rename", &below, not_a_directory);
        let missing = directory.path().join("missing.blk");
        expect(
            RealVfs.open(&missing, read).err().unwrap(),
            "open",
            &missing,
            io::ErrorKind::NotFound,
        );

        // A read-only handle refuses writes with EBADF.
        let mut handle = RealVfs.open(&plain, read).unwrap();
        let refused = handle.write_all_at(0, b"y").unwrap_err();
        let bad_descriptor = refused.kind();
        expect(refused, "write", &plain, bad_descriptor);
        let refused = handle
            .write_all_vectored_at_proving_nothing_written(0, &mut [IoSlice::new(b"y")])
            .unwrap_err();
        assert!(wrote_nothing(&refused), "{refused}");
        expect(refused, "write", &plain, bad_descriptor);

        // Errors the engine builds itself already say what failed.
        assert_eq!(
            handle.read_all(0).unwrap_err().to_string(),
            "file exceeds its read admission bound"
        );
    }

    /// The simulated per-directory entry cap refuses every new name the way a
    /// DolphinFS directory past its cap does, and changes nothing when it does.
    #[test]
    fn a_capped_directory_refuses_new_names_and_changes_nothing() {
        let vfs = DeterministicVfs::new(None);
        let shard = Path::new("/c6");
        vfs.create_dir(shard).unwrap();
        vfs.cap_directory_entries(shard, 2).unwrap();
        let create = OpenRequest {
            write: true,
            create_new: true,
            ..OpenRequest::default()
        };
        vfs.open(&shard.join("a.blk"), create).unwrap();
        vfs.open(&shard.join(".new-x.blk"), create).unwrap();
        let refused = vfs.open(&shard.join("b.blk"), create).err().unwrap();
        assert!(is_name_refusal(&refused), "{refused}");
        assert_eq!(
            vfs.metadata(&shard.join("b.blk")).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        assert!(is_name_refusal(
            &vfs.create_dir(&shard.join("leaf")).unwrap_err()
        ));
        // A rename's source still counts while it moves.
        let renamed = vfs
            .rename(&shard.join(".new-x.blk"), &shard.join("x.blk"))
            .unwrap_err();
        assert!(is_name_refusal(&renamed), "{renamed}");
        assert_eq!(
            vfs.metadata(&shard.join(".new-x.blk")).unwrap(),
            FileKind::File
        );
        vfs.open(Path::new("/elsewhere.blk"), create).unwrap();
        assert!(is_name_refusal(
            &vfs.rename(Path::new("/elsewhere.blk"), &shard.join("e.blk"))
                .unwrap_err()
        ));
        assert_eq!(
            vfs.metadata(Path::new("/elsewhere.blk")).unwrap(),
            FileKind::File
        );
        // Existing names stay writable, a removal frees room, and other
        // directories are unaffected.
        vfs.open(
            &shard.join("a.blk"),
            OpenRequest {
                write: true,
                create: true,
                ..OpenRequest::default()
            },
        )
        .unwrap();
        vfs.remove_file(&shard.join(".new-x.blk")).unwrap();
        vfs.open(&shard.join("b.blk"), create).unwrap();
        vfs.open(Path::new("/free.blk"), create).unwrap();
    }

    #[test]
    fn observed_length_default_preserves_simulated_read_faults() {
        let vfs = DeterministicVfs::new(Some(FaultRule {
            operation_number: 4,
            action: FaultAction::ErrorBefore(io::ErrorKind::Other),
        }));
        vfs.create_dir(Path::new("/data")).unwrap();
        let mut file = vfs.open(Path::new("/data/value"), writable(true)).unwrap();
        file.write_all_at(0, b"seed").unwrap();
        assert_eq!(
            file.read_all_with_observed_length(16, 4)
                .unwrap_err()
                .kind(),
            io::ErrorKind::Other
        );
        assert_eq!(vfs.trace().unwrap().last(), Some(&Operation::Read));
    }

    #[test]
    fn vectored_write_preserves_segment_boundaries_across_short_writes_and_interrupts() {
        struct ShortWriter {
            bytes: Vec<u8>,
            calls: usize,
            fail: Option<io::ErrorKind>,
        }
        impl Write for ShortWriter {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                panic!("must submit vectored writes")
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
            fn write_vectored(&mut self, buffers: &[IoSlice<'_>]) -> io::Result<usize> {
                self.calls += 1;
                if self.calls == 1 {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                if let Some(kind) = self.fail {
                    return if kind == io::ErrorKind::WriteZero {
                        Ok(0)
                    } else {
                        Err(kind.into())
                    };
                }
                let mut written = 0;
                for buffer in buffers {
                    let take = buffer.len().min(3 - written);
                    self.bytes.extend_from_slice(&buffer[..take]);
                    written += take;
                    if written == 3 {
                        break;
                    }
                }
                Ok(written)
            }
        }
        let mut writer = ShortWriter {
            bytes: Vec::new(),
            calls: 0,
            fail: None,
        };
        let mut buffers = [
            IoSlice::new(b""),
            IoSlice::new(b"head"),
            IoSlice::new(b""),
            IoSlice::new(b"payload"),
            IoSlice::new(b"tail"),
            IoSlice::new(b""),
        ];
        write_all_vectored(&mut writer, &mut buffers).unwrap();
        assert_eq!(writer.bytes, b"headpayloadtail");
        assert_eq!(writer.calls, 6);
        for kind in [io::ErrorKind::WriteZero, io::ErrorKind::PermissionDenied] {
            let mut writer = ShortWriter {
                bytes: Vec::new(),
                calls: 0,
                fail: Some(kind),
            };
            assert_eq!(
                write_all_vectored(&mut writer, &mut [IoSlice::new(b"x")])
                    .unwrap_err()
                    .kind(),
                kind
            );
            assert!(writer.bytes.is_empty());
        }
    }

    use super::*;

    #[cfg(unix)]
    #[test]
    fn dropping_the_lease_unlocks_even_while_an_inherited_descriptor_remains_open() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("LOCK");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        let inherited = file.try_clone().unwrap();
        let mut lease = RealFile {
            file,
            path: path.clone(),
            owns_exclusive_lock: false,
        };
        lease.try_lock_exclusive().unwrap();
        let request = OpenRequest {
            read: true,
            write: true,
            ..OpenRequest::default()
        };
        let mut next = RealVfs.open(&path, request).unwrap();
        assert_eq!(
            next.try_lock_exclusive().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        drop(lease);
        // dup/fork share the open-file description. The lease owner, not the
        // last inherited descriptor, determines the authority lifetime.
        next.try_lock_exclusive().unwrap();
        drop(inherited);
        let mut third = RealVfs.open(&path, request).unwrap();
        assert_eq!(
            third.try_lock_exclusive().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        drop(next);
        third.try_lock_exclusive().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_live_child_descriptor_does_not_extend_the_parent_lease() {
        use std::io::{BufRead, BufReader};
        use std::process::{Command, Stdio};
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("LOCK");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        let inherited = file.try_clone().unwrap();
        let mut lease = RealFile {
            file,
            path: path.clone(),
            owns_exclusive_lock: false,
        };
        lease.try_lock_exclusive().unwrap();
        // Stdio transfers a duplicate to the actual child without unsafe fork
        // callbacks in this multi-threaded test process. It performs no writes
        // to that descriptor and holds it until the parent closes stdin.
        let mut child = Command::new("/bin/sh")
            .args(["-c", "printf 'ready\\n'; read token; exit 0"])
            .env("LC_ALL", "C")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(inherited))
            .spawn()
            .unwrap();
        let mut readiness = String::new();
        let read = BufReader::new(child.stdout.as_mut().unwrap()).read_line(&mut readiness);
        let alive = child.try_wait();
        drop(lease);
        let request = OpenRequest {
            read: true,
            write: true,
            ..OpenRequest::default()
        };
        let acquired = RealVfs.open(&path, request).and_then(|mut file| {
            file.try_lock_exclusive()?;
            Ok(file)
        });
        drop(child.stdin.take());
        let exit = child.wait().unwrap();
        assert!(read.is_ok() && readiness == "ready\n");
        assert!(alive.unwrap().is_none());
        assert!(exit.success());
        assert!(
            acquired.is_ok(),
            "child retained lease: {:?}",
            acquired.err()
        );
    }

    fn writable(create_new: bool) -> OpenRequest {
        OpenRequest {
            read: true,
            write: true,
            create_new,
            ..OpenRequest::default()
        }
    }

    #[test]
    fn new_file_requires_file_and_directory_sync() {
        let vfs = DeterministicVfs::new(None);
        vfs.create_dir(Path::new("/data")).unwrap();
        vfs.sync_directory(Path::new("/")).unwrap();
        let mut file = vfs.open(Path::new("/data/block"), writable(true)).unwrap();
        file.write_all_at(0, b"durable").unwrap();
        file.sync_all().unwrap();
        vfs.crash().unwrap();
        assert_eq!(
            vfs.metadata(Path::new("/data/block")).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );

        let mut file = vfs.open(Path::new("/data/block"), writable(true)).unwrap();
        file.write_all_at(0, b"durable").unwrap();
        file.sync_all().unwrap();
        vfs.sync_directory(Path::new("/data")).unwrap();
        vfs.crash().unwrap();
        assert_eq!(
            vfs.durable_file(Path::new("/data/block")).unwrap().unwrap(),
            b"durable"
        );
    }

    #[test]
    fn dropped_sync_and_short_write_are_reproducible() {
        for action in [FaultAction::DropSync, FaultAction::ShortWrite(2)] {
            let run = || {
                let operation_number = match action {
                    FaultAction::DropSync => 5,
                    FaultAction::ShortWrite(_) => 4,
                    FaultAction::ErrorBefore(_) => unreachable!(),
                };
                let vfs = DeterministicVfs::new(Some(FaultRule {
                    operation_number,
                    action,
                }));
                vfs.create_dir(Path::new("/data")).unwrap();
                vfs.sync_directory(Path::new("/")).unwrap();
                let mut file = vfs.open(Path::new("/data/value"), writable(true)).unwrap();
                let _ = file.write_all_at(0, b"abcdef");
                let _ = file.sync_all();
                let _ = vfs.sync_directory(Path::new("/data"));
                let trace = vfs.trace().unwrap();
                vfs.crash().unwrap();
                (trace, vfs.durable_file(Path::new("/data/value")).unwrap())
            };
            let first = run();
            assert_eq!(first, run());
            match action {
                FaultAction::DropSync => assert_eq!(first.1, None),
                FaultAction::ShortWrite(_) => assert_eq!(first.1.unwrap(), b"ab"),
                FaultAction::ErrorBefore(_) => unreachable!(),
            }
        }
    }

    #[test]
    fn rename_requires_directory_sync() {
        let vfs = DeterministicVfs::new(None);
        vfs.create_dir(Path::new("/data")).unwrap();
        vfs.sync_directory(Path::new("/")).unwrap();
        let mut file = vfs
            .open(Path::new("/data/temporary"), writable(true))
            .unwrap();
        file.write_all_at(0, b"segment").unwrap();
        file.sync_all().unwrap();
        vfs.sync_directory(Path::new("/data")).unwrap();
        vfs.rename(Path::new("/data/temporary"), Path::new("/data/final"))
            .unwrap();
        vfs.crash().unwrap();
        assert!(vfs
            .durable_file(Path::new("/data/final"))
            .unwrap()
            .is_none());
        assert_eq!(
            vfs.durable_file(Path::new("/data/temporary"))
                .unwrap()
                .unwrap(),
            b"segment"
        );

        vfs.rename(Path::new("/data/temporary"), Path::new("/data/final"))
            .unwrap();
        vfs.sync_directory(Path::new("/data")).unwrap();
        vfs.crash().unwrap();
        assert_eq!(
            vfs.durable_file(Path::new("/data/final")).unwrap().unwrap(),
            b"segment"
        );
    }

    #[test]
    fn enospc_and_eio_before_write_publish_no_bytes() {
        for kind in [io::ErrorKind::StorageFull, io::ErrorKind::Other] {
            let vfs = DeterministicVfs::new(Some(FaultRule {
                operation_number: 4,
                action: FaultAction::ErrorBefore(kind),
            }));
            vfs.create_dir(Path::new("/data")).unwrap();
            vfs.sync_directory(Path::new("/")).unwrap();
            let mut file = vfs.open(Path::new("/data/value"), writable(true)).unwrap();
            assert_eq!(file.write_all_at(0, b"bytes").unwrap_err().kind(), kind);
            vfs.crash().unwrap();
            assert!(vfs
                .durable_file(Path::new("/data/value"))
                .unwrap()
                .is_none());
        }
    }

    #[test]
    fn only_a_write_that_copied_nothing_proves_it_wrote_nothing() {
        for (action, untouched) in [
            (FaultAction::ErrorBefore(io::ErrorKind::StorageFull), true),
            (FaultAction::ErrorBefore(io::ErrorKind::QuotaExceeded), true),
            (FaultAction::ShortWrite(2), false),
        ] {
            let vfs = DeterministicVfs::new(Some(FaultRule {
                operation_number: 4,
                action,
            }));
            vfs.create_dir(Path::new("/data")).unwrap();
            vfs.sync_directory(Path::new("/")).unwrap();
            let mut file = vfs.open(Path::new("/data/value"), writable(true)).unwrap();
            let error = file
                .write_all_vectored_at_proving_nothing_written(
                    0,
                    &mut [IoSlice::new(b"by"), IoSlice::new(b"tes")],
                )
                .unwrap_err();
            assert_eq!(wrote_nothing(&error), untouched, "{action:?}");
            assert_eq!(is_storage_full(&error), untouched, "{action:?}");
        }
        // The ordinary write path never claims it.
        let vfs = DeterministicVfs::new(Some(FaultRule {
            operation_number: 4,
            action: FaultAction::ErrorBefore(io::ErrorKind::StorageFull),
        }));
        vfs.create_dir(Path::new("/data")).unwrap();
        vfs.sync_directory(Path::new("/")).unwrap();
        let mut file = vfs.open(Path::new("/data/value"), writable(true)).unwrap();
        let error = file.write_all_at(0, b"bytes").unwrap_err();
        assert!(is_storage_full(&error) && !wrote_nothing(&error));
    }

    #[test]
    fn a_failed_vectored_write_reports_whether_it_wrote_first() {
        // Accepts `accept` bytes, then refuses every later call with `kind`.
        struct FullAfter {
            accept: usize,
            written: Vec<u8>,
            kind: io::ErrorKind,
        }
        impl Write for FullAfter {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                panic!("must submit vectored writes")
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
            fn write_vectored(&mut self, buffers: &[IoSlice<'_>]) -> io::Result<usize> {
                let room = self.accept - self.written.len();
                if room == 0 {
                    return Err(self.kind.into());
                }
                let mut taken = 0;
                for buffer in buffers {
                    let take = buffer.len().min(room - taken);
                    self.written.extend_from_slice(&buffer[..take]);
                    taken += take;
                    if taken == room {
                        break;
                    }
                }
                Ok(taken)
            }
        }
        for kind in [io::ErrorKind::StorageFull, io::ErrorKind::QuotaExceeded] {
            for (accept, wrote) in [(0, false), (3, true)] {
                let mut writer = FullAfter {
                    accept,
                    written: Vec::new(),
                    kind,
                };
                let (error, reported) = write_all_vectored_reporting(
                    &mut writer,
                    &mut [IoSlice::new(b"head"), IoSlice::new(b"tail")],
                )
                .unwrap_err();
                assert_eq!(
                    (error.kind(), reported, writer.written.len()),
                    (kind, wrote, accept)
                );
            }
        }
    }

    #[test]
    fn synced_existing_file_survives_later_unsynced_write() {
        let vfs = DeterministicVfs::new(None);
        vfs.create_dir(Path::new("/data")).unwrap();
        vfs.sync_directory(Path::new("/")).unwrap();
        let mut file = vfs
            .open(Path::new("/data/control"), writable(true))
            .unwrap();
        file.write_all_at(0, b"old").unwrap();
        file.sync_all().unwrap();
        vfs.sync_directory(Path::new("/data")).unwrap();
        file.write_all_at(0, b"new").unwrap();
        vfs.crash().unwrap();
        assert_eq!(
            vfs.durable_file(Path::new("/data/control"))
                .unwrap()
                .unwrap(),
            b"old"
        );
    }

    #[test]
    fn real_vfs_barriers_issue_single_sync_while_deterministic_vfs_survives_drop_sync() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingFile {
            inner: Box<dyn VfsFile>,
            data_syncs: Arc<AtomicUsize>,
            all_syncs: Arc<AtomicUsize>,
        }
        impl VfsFile for CountingFile {
            fn len(&self) -> io::Result<u64> {
                self.inner.len()
            }
            fn read_all(&mut self, max: usize) -> io::Result<Vec<u8>> {
                self.inner.read_all(max)
            }
            fn read_exact_at(&mut self, offset: u64, bytes: &mut [u8]) -> io::Result<()> {
                self.inner.read_exact_at(offset, bytes)
            }
            fn write_all_at(&mut self, offset: u64, bytes: &[u8]) -> io::Result<()> {
                self.inner.write_all_at(offset, bytes)
            }
            fn set_len(&mut self, length: u64) -> io::Result<()> {
                self.inner.set_len(length)
            }
            fn sync_data(&mut self) -> io::Result<()> {
                self.data_syncs.fetch_add(1, Ordering::Relaxed);
                self.inner.sync_data()
            }
            fn sync_all(&mut self) -> io::Result<()> {
                self.all_syncs.fetch_add(1, Ordering::Relaxed);
                self.inner.sync_all()
            }
            fn requires_double_sync_barrier(&self) -> bool {
                self.inner.requires_double_sync_barrier()
            }
            fn try_lock_exclusive(&mut self) -> io::Result<()> {
                self.inner.try_lock_exclusive()
            }
        }
        struct CountingVfs {
            inner: RealVfs,
            dir_syncs: Arc<AtomicUsize>,
            data_syncs: Arc<AtomicUsize>,
            all_syncs: Arc<AtomicUsize>,
        }
        impl Vfs for CountingVfs {
            fn requires_double_sync_barrier(&self) -> bool {
                self.inner.requires_double_sync_barrier()
            }
            fn open(&self, path: &Path, request: OpenRequest) -> io::Result<Box<dyn VfsFile>> {
                Ok(Box::new(CountingFile {
                    inner: self.inner.open(path, request)?,
                    data_syncs: Arc::clone(&self.data_syncs),
                    all_syncs: Arc::clone(&self.all_syncs),
                }))
            }
            fn create_dir(&self, path: &Path) -> io::Result<()> {
                self.inner.create_dir(path)
            }
            fn rename(&self, source: &Path, destination: &Path) -> io::Result<()> {
                self.inner.rename(source, destination)
            }
            fn remove_file(&self, path: &Path) -> io::Result<()> {
                self.inner.remove_file(path)
            }
            fn metadata(&self, path: &Path) -> io::Result<FileKind> {
                self.inner.metadata(path)
            }
            fn read_directory(&self, path: &Path) -> io::Result<Vec<PathBuf>> {
                self.inner.read_directory(path)
            }
            fn read_directory_bounded(
                &self,
                path: &Path,
                maximum_entries: usize,
            ) -> io::Result<BoundedDirectoryEntries> {
                self.inner.read_directory_bounded(path, maximum_entries)
            }
            fn match_directory_prefix_bounded(
                &self,
                path: &Path,
                name_prefix: &str,
                maximum_entries_scanned: usize,
                maximum_matches: usize,
            ) -> io::Result<BoundedDirectoryMatches> {
                self.inner.match_directory_prefix_bounded(
                    path,
                    name_prefix,
                    maximum_entries_scanned,
                    maximum_matches,
                )
            }
            fn sync_directory(&self, path: &Path) -> io::Result<()> {
                self.dir_syncs.fetch_add(1, Ordering::Relaxed);
                self.inner.sync_directory(path)
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let data_syncs = Arc::new(AtomicUsize::new(0));
        let all_syncs = Arc::new(AtomicUsize::new(0));
        let dir_syncs = Arc::new(AtomicUsize::new(0));
        let counting = CountingVfs {
            inner: RealVfs,
            dir_syncs: Arc::clone(&dir_syncs),
            data_syncs: Arc::clone(&data_syncs),
            all_syncs: Arc::clone(&all_syncs),
        };
        assert!(!counting.requires_double_sync_barrier());
        let mut file = counting
            .open(&dir.path().join("probe"), writable(true))
            .unwrap();
        assert!(!file.requires_double_sync_barrier());
        file.write_all_at(0, b"single-sync").unwrap();
        sync_data_barrier(file.as_mut()).unwrap();
        sync_all_barrier(file.as_mut()).unwrap();
        sync_directory_barrier(&counting, dir.path()).unwrap();
        assert_eq!(data_syncs.load(Ordering::Relaxed), 1);
        assert_eq!(all_syncs.load(Ordering::Relaxed), 1);
        assert_eq!(dir_syncs.load(Ordering::Relaxed), 1);

        // DeterministicVfs requests double sync barriers so single DropSync
        // injection still reaches durable storage on data, all, and dir syncs.
        let sim = DeterministicVfs::new(None);
        assert!(sim.requires_double_sync_barrier());
        sim.create_dir(Path::new("/data")).unwrap();
        sim.sync_directory(Path::new("/")).unwrap();
        let mut sim_file = sim.open(Path::new("/data/item"), writable(true)).unwrap();
        assert!(sim_file.requires_double_sync_barrier());
        sim_file
            .write_all_at(0, b"durable-across-drop-sync")
            .unwrap();
        sim.arm_operation_fault(Operation::SyncAll, 1, FaultAction::DropSync)
            .unwrap();
        sync_all_barrier(sim_file.as_mut()).unwrap();
        sim.arm_operation_fault(Operation::SyncDirectory, 1, FaultAction::DropSync)
            .unwrap();
        sync_directory_barrier(&sim, Path::new("/data")).unwrap();
        sim.crash().unwrap();
        assert_eq!(
            sim.durable_file(Path::new("/data/item")).unwrap().unwrap(),
            b"durable-across-drop-sync"
        );
    }
}
