//! Filesystem abstraction (`Vfs`), POSIX `RealVfs`, `DeterministicVfs` fault
//! & power-loss simulator, and `ReadOnlyShadowVfs` copy-up overlay.
//!
//! ## Responsibility
//! Isolates every byte of durable I/O behind two safe traits ([`Vfs`] and
//! [`VfsFile`]) so that the entire storage engine runs identically against:
//! 1. [`RealVfs`] — real POSIX/OS files with positional `pread`/`pwrite`,
//!    single-syscall `sync_data`/`sync_all`/`sync_directory` (zero double-fsync),
//!    and exclusive `fs2` locks.
//! 2. [`DeterministicVfs`] — an in-memory POSIX crash model with separate
//!    `working`, `synced`, and `durable` layers, parent-directory sync
//!    enforcement, deterministic fault injection (`ErrorBefore`, `ShortWrite`,
//!    `DropSync`), and [`DeterministicVfs::crash_fork`] power-loss snapshots.
//! 3. [`ReadOnlyShadowVfs`] — a copy-up in-memory overlay wrapping any [`Vfs`]
//!    so offline verification and salvage NEVER mutate a single byte of the
//!    underlying store.
//!
//! ## Invariants
//! - Zero `unsafe` code.
//! - Every `RealVfs` sync method performs exactly ONE underlying OS sync call.
//! - [`ReadOnlyShadowVfs`] NEVER forwards `create_dir_all`, `write_all_at`,
//!   `set_len`, `sync_*`, `rename`, `remove_file`, or `lock_exclusive` to its
//!   wrapped `Vfs`.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use fs2::FileExt as Fs2FileExt;
use parking_lot::Mutex;

#[cfg(unix)]
use std::os::unix::fs::FileExt as UnixFileExt;

#[cfg(not(unix))]
use std::io::{Read, Seek, SeekFrom, Write};

/// File open flags passed to [`Vfs::open`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct OpenRequest {
    pub read: bool,
    pub write: bool,
    pub create: bool,
    pub create_new: bool,
    pub truncate: bool,
}

impl OpenRequest {
    /// Opens an existing file for reading only.
    pub const fn read_only() -> Self {
        Self {
            read: true,
            write: false,
            create: false,
            create_new: false,
            truncate: false,
        }
    }

    /// Opens an existing file or creates it for reading and writing without truncating.
    pub const fn read_write_create() -> Self {
        Self {
            read: true,
            write: true,
            create: true,
            create_new: false,
            truncate: false,
        }
    }

    /// Creates a brand new file (failing with `AlreadyExists` if present) for read+write.
    pub const fn create_new_rw() -> Self {
        Self {
            read: true,
            write: true,
            create: false,
            create_new: true,
            truncate: false,
        }
    }

    /// Opens or creates a file, truncating any previous contents.
    pub const fn create_truncate_rw() -> Self {
        Self {
            read: true,
            write: true,
            create: true,
            create_new: false,
            truncate: true,
        }
    }
}

/// Kind of a directory entry or filesystem object.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileKind {
    File,
    Directory,
}

/// Metadata returned by [`Vfs::metadata`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FileMetadata {
    pub kind: FileKind,
    pub len: u64,
}

/// One entry returned by [`Vfs::read_dir`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DirEntry {
    pub path: PathBuf,
    pub file_name: String,
    pub kind: FileKind,
}

/// Positional, syncable file handle abstracted behind [`Vfs`].
pub trait VfsFile: Send + Sync {
    /// Reads exactly `buf.len()` bytes starting at `offset` without mutating
    /// any shared cursor.
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()>;

    /// Reads up to `buf.len()` bytes starting at `offset`, returning the byte
    /// count read (`0` on EOF).
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize>;

    /// Writes all bytes in `buf` starting at `offset`.
    fn write_all_at(&self, offset: u64, buf: &[u8]) -> io::Result<()>;

    /// Flushes file data to durable storage (`fdatasync` / `sync_data`).
    fn sync_data(&self) -> io::Result<()>;

    /// Flushes file data and metadata to durable storage (`fsync` / `sync_all`).
    fn sync_all(&self) -> io::Result<()>;

    /// Truncates or zero-extends the file to `len` bytes.
    fn set_len(&self, len: u64) -> io::Result<()>;

    /// Returns the current byte length of the file.
    fn len(&self) -> io::Result<u64>;

    /// Returns `true` if the file has zero length.
    fn is_empty(&self) -> io::Result<bool> {
        Ok(self.len()? == 0)
    }

    /// Acquires a non-blocking exclusive advisory lock on this file.
    fn lock_exclusive(&self) -> io::Result<()>;
}

/// Filesystem operations abstracted for real disk, deterministic simulation,
/// and read-only shadow overlays.
pub trait Vfs: Send + Sync {
    /// Opens or creates a file at `path`.
    fn open(&self, path: &Path, req: OpenRequest) -> io::Result<Box<dyn VfsFile>>;

    /// Recursively creates `path` and all missing parent directories.
    fn create_dir_all(&self, path: &Path) -> io::Result<()>;

    /// Persists directory entry mutations in `path` to durable storage.
    fn sync_directory(&self, path: &Path) -> io::Result<()>;

    /// Atomically renames `from` to `to` (replacing `to` if it exists).
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()>;

    /// Removes the regular file at `path`.
    fn remove_file(&self, path: &Path) -> io::Result<()>;

    /// Lists direct children of directory `path` in deterministic sorted order.
    fn read_dir(&self, path: &Path) -> io::Result<Vec<DirEntry>>;

    /// Returns `true` if a file or directory exists at `path`.
    fn exists(&self, path: &Path) -> io::Result<bool>;

    /// Returns metadata (`FileKind` and byte length) for `path`.
    fn metadata(&self, path: &Path) -> io::Result<FileMetadata>;
}

/// Reads the entire contents of a file via [`Vfs`].
pub fn read_file_all(vfs: &dyn Vfs, path: &Path) -> io::Result<Vec<u8>> {
    let file = vfs.open(path, OpenRequest::read_only())?;
    let len = file.len()? as usize;
    let mut buf = vec![0u8; len];
    if len > 0 {
        file.read_exact_at(0, &mut buf)?;
    }
    Ok(buf)
}

/// Atomically writes `data` to `target` via sibling temp file -> `sync_data()`
/// -> `rename` -> `sync_directory(parent)`.
pub fn write_file_atomic(vfs: &dyn Vfs, target: &Path, data: &[u8]) -> io::Result<()> {
    let parent = target.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("target path has no parent: {}", target.display()),
        )
    })?;
    let file_name = target
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid file name: {}", target.display()),
            )
        })?;
    let tmp_name = format!(".{file_name}.tmp.{}", uuid::Uuid::new_v4().simple());
    let tmp_path = parent.join(tmp_name);

    {
        let tmp = vfs.open(&tmp_path, OpenRequest::create_new_rw())?;
        if let Err(err) = tmp.write_all_at(0, data).and_then(|()| tmp.sync_data()) {
            let _ = vfs.remove_file(&tmp_path);
            return Err(err);
        }
    }
    if let Err(err) = vfs.rename(&tmp_path, target) {
        let _ = vfs.remove_file(&tmp_path);
        return Err(err);
    }
    vfs.sync_directory(parent)?;
    Ok(())
}

// ============================================================================
// RealVfs — Real POSIX / OS Filesystem (Single-Fsync, Positional Pread/Pwrite)
// ============================================================================

/// Production [`Vfs`] backed by `std::fs` with positional I/O, single-call
/// fsyncs, and non-blocking `fs2` exclusive file locks.
#[derive(Clone, Debug, Default)]
pub struct RealVfs;

impl RealVfs {
    /// Creates a new `RealVfs` handle.
    pub fn new() -> Self {
        Self
    }
}

struct RealVfsFile {
    #[cfg(unix)]
    file: File,
    #[cfg(not(unix))]
    file: Mutex<File>,
}

impl VfsFile for RealVfsFile {
    #[cfg(unix)]
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        UnixFileExt::read_exact_at(&self.file, buf, offset)
    }

    #[cfg(not(unix))]
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let mut f = self.file.lock();
        f.seek(SeekFrom::Start(offset))?;
        f.read_exact(buf)
    }

    #[cfg(unix)]
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        UnixFileExt::read_at(&self.file, buf, offset)
    }

    #[cfg(not(unix))]
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let mut f = self.file.lock();
        f.seek(SeekFrom::Start(offset))?;
        f.read(buf)
    }

    #[cfg(unix)]
    fn write_all_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
        UnixFileExt::write_all_at(&self.file, buf, offset)
    }

    #[cfg(not(unix))]
    fn write_all_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
        let mut f = self.file.lock();
        f.seek(SeekFrom::Start(offset))?;
        f.write_all(buf)
    }

    fn sync_data(&self) -> io::Result<()> {
        #[cfg(unix)]
        {
            self.file.sync_data()
        }
        #[cfg(not(unix))]
        {
            self.file.lock().sync_data()
        }
    }

    fn sync_all(&self) -> io::Result<()> {
        #[cfg(unix)]
        {
            self.file.sync_all()
        }
        #[cfg(not(unix))]
        {
            self.file.lock().sync_all()
        }
    }

    fn set_len(&self, len: u64) -> io::Result<()> {
        #[cfg(unix)]
        {
            self.file.set_len(len)
        }
        #[cfg(not(unix))]
        {
            self.file.lock().set_len(len)
        }
    }

    fn len(&self) -> io::Result<u64> {
        #[cfg(unix)]
        {
            Ok(self.file.metadata()?.len())
        }
        #[cfg(not(unix))]
        {
            Ok(self.file.lock().metadata()?.len())
        }
    }

    fn lock_exclusive(&self) -> io::Result<()> {
        #[cfg(unix)]
        {
            Fs2FileExt::try_lock_exclusive(&self.file)
        }
        #[cfg(not(unix))]
        {
            Fs2FileExt::try_lock_exclusive(&*self.file.lock())
        }
    }
}

impl Vfs for RealVfs {
    fn open(&self, path: &Path, req: OpenRequest) -> io::Result<Box<dyn VfsFile>> {
        let mut opts = OpenOptions::new();
        opts.read(req.read)
            .write(req.write)
            .create(req.create)
            .create_new(req.create_new)
            .truncate(req.truncate);
        let file = opts.open(path)?;
        Ok(Box::new(RealVfsFile {
            #[cfg(unix)]
            file,
            #[cfg(not(unix))]
            file: Mutex::new(file),
        }))
    }

    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        fs::create_dir_all(path)
    }

    fn sync_directory(&self, path: &Path) -> io::Result<()> {
        #[cfg(unix)]
        {
            let dir = File::open(path)?;
            dir.sync_all()
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            Ok(())
        }
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        fs::rename(from, to)
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        fs::remove_file(path)
    }

    fn read_dir(&self, path: &Path) -> io::Result<Vec<DirEntry>> {
        let mut entries = Vec::new();
        for item in fs::read_dir(path)? {
            let item = item?;
            let file_type = item.file_type()?;
            let kind = if file_type.is_dir() {
                FileKind::Directory
            } else if file_type.is_file() {
                FileKind::File
            } else {
                continue;
            };
            let file_name = item.file_name().to_string_lossy().into_owned();
            entries.push(DirEntry {
                path: item.path(),
                file_name,
                kind,
            });
        }
        entries.sort_by(|a, b| a.file_name.cmp(&b.file_name));
        Ok(entries)
    }

    fn exists(&self, path: &Path) -> io::Result<bool> {
        Ok(path.exists())
    }

    fn metadata(&self, path: &Path) -> io::Result<FileMetadata> {
        let meta = fs::metadata(path)?;
        let kind = if meta.is_dir() {
            FileKind::Directory
        } else {
            FileKind::File
        };
        Ok(FileMetadata {
            kind,
            len: meta.len(),
        })
    }
}

// ============================================================================
// DeterministicVfs — Full In-Memory POSIX Durability & Fault Simulator
// ============================================================================

/// Kind of VFS operation for deterministic fault injection targeting.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VfsOp {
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
    ReadDir,
    LockExclusive,
}

/// Fault action injected by [`DeterministicVfs`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FaultAction {
    /// Return an I/O error BEFORE executing the operation (zero side effects).
    ErrorBefore(io::ErrorKind),
    /// For writes: persist only the first `usize` bytes into the working layer,
    /// then return `io::ErrorKind::WriteZero` to simulate a torn/partial write.
    ShortWrite(usize),
    /// For `SyncData`/`SyncAll`/`SyncDirectory`: return `Ok(())` while silently
    /// NOT copying working state into the synced/durable layer.
    DropSync,
}

/// Scheduled fault injection rule.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FaultRule {
    /// If `Some(n)`, triggers on the exact 1-based operation index `n`.
    /// If `None`, triggers on the very next operation matching `op_filter`.
    pub op_index: Option<u64>,
    /// Optional operation type filter (`None` matches any operation).
    pub op_filter: Option<VfsOp>,
    /// Fault behavior to execute when matched.
    pub action: FaultAction,
}

type InodeId = u64;

#[derive(Clone, Debug)]
struct DeterministicState {
    next_inode: InodeId,
    op_counter: u64,
    sync_counter: u64,

    // Layer 1: Working (live in-memory view, includes unsynced writes & dir ops).
    working_dirs: BTreeSet<PathBuf>,
    working_files: BTreeMap<PathBuf, InodeId>,
    working_inodes: BTreeMap<InodeId, Vec<u8>>,

    // Layer 2: Synced file data (updated only by sync_data / sync_all).
    synced_inodes: BTreeMap<InodeId, Vec<u8>>,

    // Layer 3: Durable directory namespace (updated only by sync_directory).
    durable_dirs: BTreeSet<PathBuf>,
    durable_files: BTreeMap<PathBuf, InodeId>,

    // Advisory exclusive locks held by live open handles (cleared on crash_fork).
    locks: BTreeSet<InodeId>,

    // Pending fault rules.
    faults: VecDeque<FaultRule>,
}

impl DeterministicState {
    fn new() -> Self {
        let mut working_dirs = BTreeSet::new();
        let mut durable_dirs = BTreeSet::new();
        working_dirs.insert(PathBuf::from("/"));
        durable_dirs.insert(PathBuf::from("/"));
        Self {
            next_inode: 1,
            op_counter: 0,
            sync_counter: 0,
            working_dirs,
            working_files: BTreeMap::new(),
            working_inodes: BTreeMap::new(),
            synced_inodes: BTreeMap::new(),
            durable_dirs,
            durable_files: BTreeMap::new(),
            locks: BTreeSet::new(),
            faults: VecDeque::new(),
        }
    }

    fn next_op_and_fault(&mut self, op: VfsOp) -> Option<FaultAction> {
        self.op_counter += 1;
        let idx = self.op_counter;
        let match_pos = self.faults.iter().position(|rule| {
            let idx_ok = rule.op_index.is_none_or(|target| target == idx);
            let op_ok = rule.op_filter.is_none_or(|target| target == op);
            idx_ok && op_ok
        });
        match_pos.map(|pos| self.faults.remove(pos).unwrap().action)
    }

    fn alloc_inode(&mut self, initial: Vec<u8>) -> InodeId {
        let id = self.next_inode;
        self.next_inode += 1;
        self.working_inodes.insert(id, initial);
        id
    }
}

/// Full in-memory POSIX filesystem simulator with `working` / `synced` / `durable`
/// layers, parent-directory sync enforcement, deterministic fault injection,
/// and [`DeterministicVfs::crash_fork`].
#[derive(Clone, Debug)]
pub struct DeterministicVfs {
    state: Arc<Mutex<DeterministicState>>,
}

impl Default for DeterministicVfs {
    fn default() -> Self {
        Self::new()
    }
}

impl DeterministicVfs {
    /// Creates an empty deterministic filesystem rooted at `/`.
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(DeterministicState::new())),
        }
    }

    /// Creates a deterministic filesystem with `root` (and its ancestors)
    /// pre-existing in both working and durable layers (like an existing mount
    /// directory on a real OS).
    pub fn with_durable_root(root: impl AsRef<Path>) -> Self {
        let vfs = Self::new();
        let norm = normalize_path(root.as_ref());
        let mut st = vfs.state.lock();
        let mut cur = PathBuf::new();
        for comp in norm.components() {
            cur.push(comp);
            st.working_dirs.insert(cur.clone());
            st.durable_dirs.insert(cur.clone());
        }
        drop(st);
        vfs
    }

    /// Schedules a fault rule on this simulator.
    pub fn push_fault(&self, rule: FaultRule) {
        self.state.lock().faults.push_back(rule);
    }

    /// Convenience helper: injects `action` on the very next operation of kind `op`.
    pub fn inject_next_fault(&self, op: VfsOp, action: FaultAction) {
        self.push_fault(FaultRule {
            op_index: None,
            op_filter: Some(op),
            action,
        });
    }

    /// Clears all pending fault rules.
    pub fn clear_faults(&self) {
        self.state.lock().faults.clear();
    }

    /// Total number of VFS operations executed since creation (or last crash fork).
    pub fn op_count(&self) -> u64 {
        self.state.lock().op_counter
    }

    /// Total number of `sync_data`/`sync_all`/`sync_directory` calls executed.
    pub fn sync_count(&self) -> u64 {
        self.state.lock().sync_counter
    }

    /// Simulates an instantaneous power-loss crash and returns a brand-new
    /// [`DeterministicVfs`] containing ONLY durable directory entries and synced
    /// inode data!
    ///
    /// - Any file created/renamed/removed without a subsequent `sync_directory`
    ///   on its parent directory reverts to its previous durable entry (or vanishes).
    /// - Any write/truncate without a subsequent `sync_data`/`sync_all` is lost.
    /// - Any newly created file whose parent directory was synced, but whose
    ///   own bytes were NEVER synced, appears as an empty 0-byte file.
    /// - All process locks and fault rules are cleared.
    pub fn crash_fork(&self) -> DeterministicVfs {
        let st = self.state.lock();
        let mut crashed = DeterministicState::new();
        crashed.next_inode = st.next_inode;
        crashed.working_dirs = st.durable_dirs.clone();
        crashed.durable_dirs = st.durable_dirs.clone();
        crashed.working_files = st.durable_files.clone();
        crashed.durable_files = st.durable_files.clone();

        for &inode_id in st.durable_files.values() {
            let durable_bytes = st
                .synced_inodes
                .get(&inode_id)
                .cloned()
                .unwrap_or_default();
            crashed.working_inodes.insert(inode_id, durable_bytes.clone());
            crashed.synced_inodes.insert(inode_id, durable_bytes);
        }

        DeterministicVfs {
            state: Arc::new(Mutex::new(crashed)),
        }
    }

    /// Simulates a power-loss crash that ALSO leaves a torn partial write
    /// (`extra_tail`) appended to `path` (if `path` exists in the crashed image).
    pub fn crash_fork_with_torn_tail(&self, path: &Path, extra_tail: &[u8]) -> DeterministicVfs {
        let crashed = self.crash_fork();
        let norm = normalize_path(path);
        let mut st = crashed.state.lock();
        if let Some(&inode_id) = st.working_files.get(&norm) {
            if let Some(buf) = st.working_inodes.get_mut(&inode_id) {
                buf.extend_from_slice(extra_tail);
                let updated = buf.clone();
                st.synced_inodes.insert(inode_id, updated);
            }
        }
        drop(st);
        crashed
    }

    /// Direct inspection helper: returns current working bytes of `path`, if any.
    pub fn working_bytes(&self, path: &Path) -> Option<Vec<u8>> {
        let st = self.state.lock();
        let norm = normalize_path(path);
        let inode = st.working_files.get(&norm)?;
        st.working_inodes.get(inode).cloned()
    }

    /// Direct inspection helper: overwrites bytes directly in both working and
    /// synced layers (used by corruption/salvage unit tests to inject bit-flips).
    pub fn corrupt_file_bytes(&self, path: &Path, bytes: Vec<u8>) -> bool {
        let mut st = self.state.lock();
        let norm = normalize_path(path);
        let Some(&inode) = st.working_files.get(&norm) else {
            return false;
        };
        st.working_inodes.insert(inode, bytes.clone());
        st.synced_inodes.insert(inode, bytes);
        true
    }
}

struct DeterministicFile {
    state: Arc<Mutex<DeterministicState>>,
    inode: InodeId,
    can_read: bool,
    can_write: bool,
    holds_lock: Mutex<bool>,
}

impl Drop for DeterministicFile {
    fn drop(&mut self) {
        if *self.holds_lock.lock() {
            self.state.lock().locks.remove(&self.inode);
        }
    }
}

impl VfsFile for DeterministicFile {
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        if !self.can_read {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "file not opened for reading",
            ));
        }
        let mut st = self.state.lock();
        if let Some(FaultAction::ErrorBefore(kind)) = st.next_op_and_fault(VfsOp::Read) {
            return Err(io::Error::new(kind, "injected deterministic read fault"));
        }
        let data = st.working_inodes.get(&self.inode).ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "inode missing in simulator")
        })?;
        let start = offset as usize;
        let end = start
            .checked_add(buf.len())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "offset overflow"))?;
        if end > data.len() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "read_exact_at past EOF",
            ));
        }
        buf.copy_from_slice(&data[start..end]);
        Ok(())
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        if !self.can_read {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "file not opened for reading",
            ));
        }
        let mut st = self.state.lock();
        if let Some(FaultAction::ErrorBefore(kind)) = st.next_op_and_fault(VfsOp::Read) {
            return Err(io::Error::new(kind, "injected deterministic read fault"));
        }
        let data = st.working_inodes.get(&self.inode).ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "inode missing in simulator")
        })?;
        let start = offset as usize;
        if start >= data.len() {
            return Ok(0);
        }
        let count = (data.len() - start).min(buf.len());
        buf[..count].copy_from_slice(&data[start..start + count]);
        Ok(count)
    }

    fn write_all_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
        if !self.can_write {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "file not opened for writing",
            ));
        }
        let mut st = self.state.lock();
        let fault = st.next_op_and_fault(VfsOp::Write);
        if let Some(FaultAction::ErrorBefore(kind)) = fault {
            return Err(io::Error::new(kind, "injected deterministic write fault"));
        }

        let write_len = match fault {
            Some(FaultAction::ShortWrite(n)) => n.min(buf.len()),
            _ => buf.len(),
        };

        let data = st.working_inodes.get_mut(&self.inode).ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "inode missing in simulator")
        })?;
        let start = offset as usize;
        let end = start
            .checked_add(write_len)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "offset overflow"))?;
        if end > data.len() {
            data.resize(end, 0);
        }
        data[start..end].copy_from_slice(&buf[..write_len]);

        if matches!(fault, Some(FaultAction::ShortWrite(_))) {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                format!("injected short write ({write_len} of {} bytes)", buf.len()),
            ));
        }
        Ok(())
    }

    fn sync_data(&self) -> io::Result<()> {
        let mut st = self.state.lock();
        st.sync_counter += 1;
        match st.next_op_and_fault(VfsOp::SyncData) {
            Some(FaultAction::ErrorBefore(kind)) => {
                return Err(io::Error::new(kind, "injected sync_data fault"));
            }
            Some(FaultAction::DropSync) => {
                return Ok(());
            }
            _ => {}
        }
        if let Some(bytes) = st.working_inodes.get(&self.inode).cloned() {
            st.synced_inodes.insert(self.inode, bytes);
        }
        Ok(())
    }

    fn sync_all(&self) -> io::Result<()> {
        let mut st = self.state.lock();
        st.sync_counter += 1;
        match st.next_op_and_fault(VfsOp::SyncAll) {
            Some(FaultAction::ErrorBefore(kind)) => {
                return Err(io::Error::new(kind, "injected sync_all fault"));
            }
            Some(FaultAction::DropSync) => {
                return Ok(());
            }
            _ => {}
        }
        if let Some(bytes) = st.working_inodes.get(&self.inode).cloned() {
            st.synced_inodes.insert(self.inode, bytes);
        }
        Ok(())
    }

    fn set_len(&self, len: u64) -> io::Result<()> {
        if !self.can_write {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "file not opened for writing",
            ));
        }
        let mut st = self.state.lock();
        if let Some(FaultAction::ErrorBefore(kind)) = st.next_op_and_fault(VfsOp::SetLen) {
            return Err(io::Error::new(kind, "injected set_len fault"));
        }
        let data = st.working_inodes.get_mut(&self.inode).ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "inode missing in simulator")
        })?;
        data.resize(len as usize, 0);
        Ok(())
    }

    fn len(&self) -> io::Result<u64> {
        let st = self.state.lock();
        let data = st.working_inodes.get(&self.inode).ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "inode missing in simulator")
        })?;
        Ok(data.len() as u64)
    }

    fn lock_exclusive(&self) -> io::Result<()> {
        let mut st = self.state.lock();
        if let Some(FaultAction::ErrorBefore(kind)) = st.next_op_and_fault(VfsOp::LockExclusive) {
            return Err(io::Error::new(kind, "injected lock fault"));
        }
        let mut holds = self.holds_lock.lock();
        if *holds {
            return Ok(());
        }
        if !st.locks.insert(self.inode) {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "file is already exclusively locked",
            ));
        }
        *holds = true;
        Ok(())
    }
}

impl Vfs for DeterministicVfs {
    fn open(&self, path: &Path, req: OpenRequest) -> io::Result<Box<dyn VfsFile>> {
        let norm = normalize_path(path);
        let mut st = self.state.lock();
        if let Some(FaultAction::ErrorBefore(kind)) = st.next_op_and_fault(VfsOp::Open) {
            return Err(io::Error::new(kind, "injected open fault"));
        }
        if st.working_dirs.contains(&norm) {
            return Err(io::Error::new(
                io::ErrorKind::IsADirectory,
                format!("path is a directory: {}", norm.display()),
            ));
        }
        let parent = norm.parent().map(normalize_path).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "cannot open path without parent")
        })?;
        if !st.working_dirs.contains(&parent) {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("parent directory does not exist: {}", parent.display()),
            ));
        }

        let inode = match st.working_files.get(&norm).copied() {
            Some(existing) => {
                if req.create_new {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        format!("file already exists: {}", norm.display()),
                    ));
                }
                if req.truncate {
                    if !req.write {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "truncate requires write access",
                        ));
                    }
                    if let Some(buf) = st.working_inodes.get_mut(&existing) {
                        buf.clear();
                    }
                }
                existing
            }
            None => {
                if !req.create && !req.create_new {
                    return Err(io::Error::new(
                        io::ErrorKind::NotFound,
                        format!("file not found: {}", norm.display()),
                    ));
                }
                let id = st.alloc_inode(Vec::new());
                st.working_files.insert(norm, id);
                id
            }
        };

        Ok(Box::new(DeterministicFile {
            state: Arc::clone(&self.state),
            inode,
            can_read: req.read,
            can_write: req.write,
            holds_lock: Mutex::new(false),
        }))
    }

    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        let norm = normalize_path(path);
        let mut st = self.state.lock();
        if let Some(FaultAction::ErrorBefore(kind)) = st.next_op_and_fault(VfsOp::CreateDir) {
            return Err(io::Error::new(kind, "injected create_dir_all fault"));
        }
        let mut cur = PathBuf::new();
        for comp in norm.components() {
            cur.push(comp);
            if st.working_files.contains_key(&cur) {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("path component is a regular file: {}", cur.display()),
                ));
            }
            st.working_dirs.insert(cur.clone());
        }
        Ok(())
    }

    fn sync_directory(&self, path: &Path) -> io::Result<()> {
        let norm = normalize_path(path);
        let mut st = self.state.lock();
        st.sync_counter += 1;
        match st.next_op_and_fault(VfsOp::SyncDirectory) {
            Some(FaultAction::ErrorBefore(kind)) => {
                return Err(io::Error::new(kind, "injected sync_directory fault"));
            }
            Some(FaultAction::DropSync) => {
                return Ok(());
            }
            _ => {}
        }
        if !st.working_dirs.contains(&norm) {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("directory not found for sync: {}", norm.display()),
            ));
        }

        // Persist direct child files in `norm`.
        st.durable_files
            .retain(|p, _| p.parent().map(normalize_path).as_deref() != Some(norm.as_path()));
        let direct_files: Vec<(PathBuf, InodeId)> = st
            .working_files
            .iter()
            .filter(|(p, _)| p.parent().map(normalize_path).as_deref() == Some(norm.as_path()))
            .map(|(p, &id)| (p.clone(), id))
            .collect();
        for (p, id) in direct_files {
            st.durable_files.insert(p, id);
        }

        // Persist direct child directories in `norm`.
        let direct_dirs: Vec<PathBuf> = st
            .working_dirs
            .iter()
            .filter(|p| {
                *p != &norm && p.parent().map(normalize_path).as_deref() == Some(norm.as_path())
            })
            .cloned()
            .collect();
        st.durable_dirs.retain(|p| {
            p == &norm || p.parent().map(normalize_path).as_deref() != Some(norm.as_path())
        });
        for d in direct_dirs {
            st.durable_dirs.insert(d);
        }
        Ok(())
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        let from_norm = normalize_path(from);
        let to_norm = normalize_path(to);
        let mut st = self.state.lock();
        if let Some(FaultAction::ErrorBefore(kind)) = st.next_op_and_fault(VfsOp::Rename) {
            return Err(io::Error::new(kind, "injected rename fault"));
        }
        let to_parent = to_norm.parent().map(normalize_path).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "rename target has no parent")
        })?;
        if !st.working_dirs.contains(&to_parent) {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("rename target parent missing: {}", to_parent.display()),
            ));
        }
        let inode = st.working_files.remove(&from_norm).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("rename source not found: {}", from_norm.display()),
            )
        })?;
        st.working_files.insert(to_norm, inode);
        Ok(())
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        let norm = normalize_path(path);
        let mut st = self.state.lock();
        if let Some(FaultAction::ErrorBefore(kind)) = st.next_op_and_fault(VfsOp::RemoveFile) {
            return Err(io::Error::new(kind, "injected remove_file fault"));
        }
        if st.working_files.remove(&norm).is_none() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("file not found for remove: {}", norm.display()),
            ));
        }
        Ok(())
    }

    fn read_dir(&self, path: &Path) -> io::Result<Vec<DirEntry>> {
        let norm = normalize_path(path);
        let mut st = self.state.lock();
        if let Some(FaultAction::ErrorBefore(kind)) = st.next_op_and_fault(VfsOp::ReadDir) {
            return Err(io::Error::new(kind, "injected read_dir fault"));
        }
        if !st.working_dirs.contains(&norm) {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("directory not found: {}", norm.display()),
            ));
        }

        let mut entries = Vec::new();
        for dir in &st.working_dirs {
            if dir != &norm && dir.parent().map(normalize_path).as_deref() == Some(norm.as_path()) {
                if let Some(name) = dir.file_name().and_then(|s| s.to_str()) {
                    entries.push(DirEntry {
                        path: dir.clone(),
                        file_name: name.to_string(),
                        kind: FileKind::Directory,
                    });
                }
            }
        }
        for file in st.working_files.keys() {
            if file.parent().map(normalize_path).as_deref() == Some(norm.as_path()) {
                if let Some(name) = file.file_name().and_then(|s| s.to_str()) {
                    entries.push(DirEntry {
                        path: file.clone(),
                        file_name: name.to_string(),
                        kind: FileKind::File,
                    });
                }
            }
        }
        entries.sort_by(|a, b| a.file_name.cmp(&b.file_name));
        Ok(entries)
    }

    fn exists(&self, path: &Path) -> io::Result<bool> {
        let norm = normalize_path(path);
        let st = self.state.lock();
        Ok(st.working_files.contains_key(&norm) || st.working_dirs.contains(&norm))
    }

    fn metadata(&self, path: &Path) -> io::Result<FileMetadata> {
        let norm = normalize_path(path);
        let st = self.state.lock();
        if st.working_dirs.contains(&norm) {
            return Ok(FileMetadata {
                kind: FileKind::Directory,
                len: 0,
            });
        }
        if let Some(&inode) = st.working_files.get(&norm) {
            let len = st.working_inodes.get(&inode).map_or(0, Vec::len) as u64;
            return Ok(FileMetadata {
                kind: FileKind::File,
                len,
            });
        }
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("path not found: {}", norm.display()),
        ))
    }
}

// ============================================================================
// ReadOnlyShadowVfs — Zero-Source-Mutation Copy-Up Overlay
// ============================================================================

#[derive(Default)]
struct ShadowOverlay {
    files: BTreeMap<PathBuf, Vec<u8>>,
    removed: BTreeSet<PathBuf>,
    dirs: BTreeSet<PathBuf>,
    locks: BTreeSet<PathBuf>,
}

/// Wraps any [`Vfs`] in read-only mode with an in-memory copy-up overlay.
///
/// Any write, truncate, rename, remove, directory creation, sync, or lock is
/// absorbed purely inside the in-memory overlay; the underlying `inner` VFS
/// NEVER receives a single mutating call.
pub struct ReadOnlyShadowVfs {
    inner: Arc<dyn Vfs>,
    overlay: Arc<Mutex<ShadowOverlay>>,
    overlay_write_count: Arc<AtomicU64>,
}

impl ReadOnlyShadowVfs {
    /// Wraps `inner` with an initially empty copy-up overlay.
    pub fn new(inner: Arc<dyn Vfs>) -> Self {
        Self {
            inner,
            overlay: Arc::new(Mutex::new(ShadowOverlay::default())),
            overlay_write_count: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Number of write/truncate mutations absorbed by the in-memory overlay.
    pub fn overlay_writes(&self) -> u64 {
        self.overlay_write_count.load(Ordering::Relaxed)
    }

    fn copy_up_locked(&self, ov: &mut ShadowOverlay, norm: &Path) -> io::Result<()> {
        if ov.files.contains_key(norm) {
            return Ok(());
        }
        if ov.removed.contains(norm) {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("file removed in shadow overlay: {}", norm.display()),
            ));
        }
        let bytes = read_file_all(self.inner.as_ref(), norm)?;
        ov.files.insert(norm.to_path_buf(), bytes);
        Ok(())
    }

    fn path_exists_locked(&self, ov: &ShadowOverlay, norm: &Path) -> io::Result<bool> {
        if ov.removed.contains(norm) {
            return Ok(false);
        }
        if ov.files.contains_key(norm) || ov.dirs.contains(norm) {
            return Ok(true);
        }
        self.inner.exists(norm)
    }
}

struct ShadowVfsFile {
    inner_vfs: Arc<dyn Vfs>,
    overlay: Arc<Mutex<ShadowOverlay>>,
    overlay_write_count: Arc<AtomicU64>,
    path: PathBuf,
    can_read: bool,
    can_write: bool,
    holds_lock: Mutex<bool>,
}

impl Drop for ShadowVfsFile {
    fn drop(&mut self) {
        if *self.holds_lock.lock() {
            self.overlay.lock().locks.remove(&self.path);
        }
    }
}

impl ShadowVfsFile {
    fn ensure_copied_up(&self, ov: &mut ShadowOverlay) -> io::Result<()> {
        if ov.files.contains_key(&self.path) {
            return Ok(());
        }
        if ov.removed.contains(&self.path) {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "shadow file removed",
            ));
        }
        let bytes = read_file_all(self.inner_vfs.as_ref(), &self.path)?;
        ov.files.insert(self.path.clone(), bytes);
        Ok(())
    }
}

impl VfsFile for ShadowVfsFile {
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        if !self.can_read {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "shadow file not opened for reading",
            ));
        }
        let ov = self.overlay.lock();
        if let Some(bytes) = ov.files.get(&self.path) {
            let start = offset as usize;
            let end = start
                .checked_add(buf.len())
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "offset overflow"))?;
            if end > bytes.len() {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "read_exact_at past EOF in shadow file",
                ));
            }
            buf.copy_from_slice(&bytes[start..end]);
            return Ok(());
        }
        if ov.removed.contains(&self.path) {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "shadow file removed",
            ));
        }
        drop(ov);
        let f = self.inner_vfs.open(&self.path, OpenRequest::read_only())?;
        f.read_exact_at(offset, buf)
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        if !self.can_read {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "shadow file not opened for reading",
            ));
        }
        let ov = self.overlay.lock();
        if let Some(bytes) = ov.files.get(&self.path) {
            let start = offset as usize;
            if start >= bytes.len() {
                return Ok(0);
            }
            let count = (bytes.len() - start).min(buf.len());
            buf[..count].copy_from_slice(&bytes[start..start + count]);
            return Ok(count);
        }
        if ov.removed.contains(&self.path) {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "shadow file removed",
            ));
        }
        drop(ov);
        let f = self.inner_vfs.open(&self.path, OpenRequest::read_only())?;
        f.read_at(offset, buf)
    }

    fn write_all_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
        if !self.can_write {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "shadow file not opened for writing",
            ));
        }
        let mut ov = self.overlay.lock();
        self.ensure_copied_up(&mut ov)?;
        let bytes = ov.files.get_mut(&self.path).unwrap();
        let start = offset as usize;
        let end = start
            .checked_add(buf.len())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "offset overflow"))?;
        if end > bytes.len() {
            bytes.resize(end, 0);
        }
        bytes[start..end].copy_from_slice(buf);
        self.overlay_write_count.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn sync_data(&self) -> io::Result<()> {
        Ok(())
    }

    fn sync_all(&self) -> io::Result<()> {
        Ok(())
    }

    fn set_len(&self, len: u64) -> io::Result<()> {
        if !self.can_write {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "shadow file not opened for writing",
            ));
        }
        let mut ov = self.overlay.lock();
        self.ensure_copied_up(&mut ov)?;
        ov.files.get_mut(&self.path).unwrap().resize(len as usize, 0);
        self.overlay_write_count.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn len(&self) -> io::Result<u64> {
        let ov = self.overlay.lock();
        if let Some(bytes) = ov.files.get(&self.path) {
            return Ok(bytes.len() as u64);
        }
        if ov.removed.contains(&self.path) {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "shadow file removed",
            ));
        }
        drop(ov);
        Ok(self.inner_vfs.metadata(&self.path)?.len)
    }

    fn lock_exclusive(&self) -> io::Result<()> {
        let mut ov = self.overlay.lock();
        let mut holds = self.holds_lock.lock();
        if *holds {
            return Ok(());
        }
        if !ov.locks.insert(self.path.clone()) {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "shadow file already locked",
            ));
        }
        *holds = true;
        Ok(())
    }
}

impl Vfs for ReadOnlyShadowVfs {
    fn open(&self, path: &Path, req: OpenRequest) -> io::Result<Box<dyn VfsFile>> {
        let norm = normalize_path(path);
        let mut ov = self.overlay.lock();
        let exists = self.path_exists_locked(&ov, &norm)?;
        if exists {
            if req.create_new {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("file already exists: {}", norm.display()),
                ));
            }
            if req.truncate {
                if !req.write {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "truncate requires write access",
                    ));
                }
                ov.removed.remove(&norm);
                ov.files.insert(norm.clone(), Vec::new());
                self.overlay_write_count.fetch_add(1, Ordering::Relaxed);
            }
        } else {
            if !req.create && !req.create_new {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("file not found: {}", norm.display()),
                ));
            }
            ov.removed.remove(&norm);
            ov.files.insert(norm.clone(), Vec::new());
            self.overlay_write_count.fetch_add(1, Ordering::Relaxed);
        }

        Ok(Box::new(ShadowVfsFile {
            inner_vfs: Arc::clone(&self.inner),
            overlay: Arc::clone(&self.overlay),
            overlay_write_count: Arc::clone(&self.overlay_write_count),
            path: norm,
            can_read: req.read,
            can_write: req.write,
            holds_lock: Mutex::new(false),
        }))
    }

    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        let norm = normalize_path(path);
        let mut ov = self.overlay.lock();
        let mut cur = PathBuf::new();
        for comp in norm.components() {
            cur.push(comp);
            ov.dirs.insert(cur.clone());
        }
        Ok(())
    }

    fn sync_directory(&self, _path: &Path) -> io::Result<()> {
        Ok(())
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        let from_norm = normalize_path(from);
        let to_norm = normalize_path(to);
        let mut ov = self.overlay.lock();
        self.copy_up_locked(&mut ov, &from_norm)?;
        let bytes = ov.files.remove(&from_norm).unwrap();
        ov.removed.insert(from_norm);
        ov.removed.remove(&to_norm);
        ov.files.insert(to_norm, bytes);
        self.overlay_write_count.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        let norm = normalize_path(path);
        let mut ov = self.overlay.lock();
        if !self.path_exists_locked(&ov, &norm)? {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("file not found: {}", norm.display()),
            ));
        }
        ov.files.remove(&norm);
        ov.removed.insert(norm);
        self.overlay_write_count.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn read_dir(&self, path: &Path) -> io::Result<Vec<DirEntry>> {
        let norm = normalize_path(path);
        let ov = self.overlay.lock();
        let mut merged: BTreeMap<String, DirEntry> = BTreeMap::new();

        if let Ok(inner_entries) = self.inner.read_dir(&norm) {
            for entry in inner_entries {
                let entry_norm = normalize_path(&entry.path);
                if !ov.removed.contains(&entry_norm) {
                    merged.insert(
                        entry.file_name.clone(),
                        DirEntry {
                            path: entry_norm,
                            file_name: entry.file_name,
                            kind: entry.kind,
                        },
                    );
                }
            }
        } else if !ov.dirs.contains(&norm) {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("directory not found: {}", norm.display()),
            ));
        }

        for dir in &ov.dirs {
            if dir != &norm && dir.parent().map(normalize_path).as_deref() == Some(norm.as_path()) {
                if let Some(name) = dir.file_name().and_then(|s| s.to_str()) {
                    merged.insert(
                        name.to_string(),
                        DirEntry {
                            path: dir.clone(),
                            file_name: name.to_string(),
                            kind: FileKind::Directory,
                        },
                    );
                }
            }
        }
        for file in ov.files.keys() {
            if file.parent().map(normalize_path).as_deref() == Some(norm.as_path()) {
                if let Some(name) = file.file_name().and_then(|s| s.to_str()) {
                    merged.insert(
                        name.to_string(),
                        DirEntry {
                            path: file.clone(),
                            file_name: name.to_string(),
                            kind: FileKind::File,
                        },
                    );
                }
            }
        }
        Ok(merged.into_values().collect())
    }

    fn exists(&self, path: &Path) -> io::Result<bool> {
        let norm = normalize_path(path);
        let ov = self.overlay.lock();
        self.path_exists_locked(&ov, &norm)
    }

    fn metadata(&self, path: &Path) -> io::Result<FileMetadata> {
        let norm = normalize_path(path);
        let ov = self.overlay.lock();
        if ov.removed.contains(&norm) {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("path removed in shadow overlay: {}", norm.display()),
            ));
        }
        if let Some(bytes) = ov.files.get(&norm) {
            return Ok(FileMetadata {
                kind: FileKind::File,
                len: bytes.len() as u64,
            });
        }
        if ov.dirs.contains(&norm) {
            return Ok(FileMetadata {
                kind: FileKind::Directory,
                len: 0,
            });
        }
        drop(ov);
        self.inner.metadata(&norm)
    }
}

/// Normalizes redundant `.` and `..` path components consistently across VFS layers.
pub(crate) fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from("/")
    } else {
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deterministic_vfs_enforces_sync_and_parent_dir_sync() {
        let vfs = DeterministicVfs::with_durable_root("/store");
        let file_path = Path::new("/store/data.bin");

        // Write + sync_data WITHOUT sync_directory -> lost on crash!
        {
            let f = vfs.open(file_path, OpenRequest::create_new_rw()).unwrap();
            f.write_all_at(0, b"hello").unwrap();
            f.sync_data().unwrap();
        }
        let crashed_before_dir_sync = vfs.crash_fork();
        assert!(!crashed_before_dir_sync.exists(file_path).unwrap());

        // Now sync parent directory -> survives crash!
        vfs.sync_directory(Path::new("/store")).unwrap();
        let crashed_after_dir_sync = vfs.crash_fork();
        assert_eq!(
            read_file_all(&crashed_after_dir_sync, file_path).unwrap(),
            b"hello"
        );

        // Append unsynced bytes -> reverted on crash!
        {
            let f = vfs.open(file_path, OpenRequest::read_write_create()).unwrap();
            f.write_all_at(5, b" world").unwrap();
        }
        assert_eq!(read_file_all(&vfs, file_path).unwrap(), b"hello world");
        let crashed_unsynced_append = vfs.crash_fork();
        assert_eq!(
            read_file_all(&crashed_unsynced_append, file_path).unwrap(),
            b"hello"
        );
    }

    #[test]
    fn deterministic_vfs_fault_injection_short_write_and_drop_sync() {
        let vfs = DeterministicVfs::with_durable_root("/store");
        let p = Path::new("/store/wal.log");
        write_file_atomic(&vfs, p, b"ABCD").unwrap();

        // Short write leaves partial tail in working state and returns WriteZero.
        vfs.inject_next_fault(VfsOp::Write, FaultAction::ShortWrite(2));
        {
            let f = vfs.open(p, OpenRequest::read_write_create()).unwrap();
            let err = f.write_all_at(4, b"EFGH").unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::WriteZero);
        }
        assert_eq!(read_file_all(&vfs, p).unwrap(), b"ABCDEF");

        // DropSync returns Ok(()) but does NOT move bytes to synced layer.
        vfs.inject_next_fault(VfsOp::SyncData, FaultAction::DropSync);
        {
            let f = vfs.open(p, OpenRequest::read_write_create()).unwrap();
            f.sync_data().unwrap();
        }
        let crashed = vfs.crash_fork();
        assert_eq!(read_file_all(&crashed, p).unwrap(), b"ABCD");
    }

    #[test]
    fn read_only_shadow_vfs_never_mutates_source() {
        let base = Arc::new(DeterministicVfs::with_durable_root("/store"));
        let p = Path::new("/store/control");
        write_file_atomic(base.as_ref(), p, b"original-bytes").unwrap();

        let shadow = ReadOnlyShadowVfs::new(base.clone());
        {
            let f = shadow.open(p, OpenRequest::read_write_create()).unwrap();
            f.write_all_at(0, b"MODIFIED").unwrap();
            f.set_len(8).unwrap();
            f.sync_data().unwrap();
        }
        shadow.remove_file(p).unwrap();

        assert!(!shadow.exists(p).unwrap());
        assert!(shadow.overlay_writes() >= 3);
        // Base is 100% untouched!
        assert!(base.exists(p).unwrap());
        assert_eq!(read_file_all(base.as_ref(), p).unwrap(), b"original-bytes");
    }

    #[test]
    fn real_vfs_atomic_write_and_exclusive_lock() {
        let dir = tempfile::tempdir().unwrap();
        let vfs = RealVfs::new();
        let target = dir.path().join("test.bin");
        write_file_atomic(&vfs, &target, b"durable payload").unwrap();
        assert_eq!(read_file_all(&vfs, &target).unwrap(), b"durable payload");

        let lock_path = dir.path().join("LOCK");
        let f1 = vfs.open(&lock_path, OpenRequest::read_write_create()).unwrap();
        f1.lock_exclusive().unwrap();
        let f2 = vfs.open(&lock_path, OpenRequest::read_write_create()).unwrap();
        assert!(f2.lock_exclusive().is_err());
    }
}
