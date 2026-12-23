//! Audited, zero-unsafe filesystem safety primitives shared across first-party crates.
//!
//! Single canonical owner for:
//! - Symlink-free, non-blocking regular-file opens (`open_regular_nofollow*`) and
//!   bounded reads (`read_regular_nofollow_bounded*`) that reject symlinks, directories,
//!   FIFOs/devices, and sparse/oversized files without blocking or blind pre-allocation.
//! - Crash-safe atomic file publication (`write_file_atomic*`, `create_unique_temp_file`)
//!   using exclusive creation (`create_new` + `O_NOFOLLOW | O_CLOEXEC` on Unix),
//!   collision-safe retry without unlinking pre-existing entries, fd-based permission
//!   setting before `sync_all`, descriptor close before `rename`, RAII temp cleanup,
//!   optional symlink/non-regular target refusal, and parent-directory fsync.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const SYMLINK_REFUSED_MSG: &str = "refusing to follow symbolic link";
const TEMP_CREATE_ATTEMPTS: usize = 256;
const MAX_INITIAL_READ_CAPACITY: u64 = 64 * 1024;

#[cfg(windows)]
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
#[cfg(windows)]
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;

static ATOMIC_WRITE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Return `true` when `err` indicates that a nofollow open refused a symbolic link
/// or Windows reparse point.
pub fn is_nofollow_symlink_error(err: &io::Error) -> bool {
    #[cfg(unix)]
    {
        if matches!(err.raw_os_error(), Some(code) if is_unix_symlink_errno(code)) {
            return true;
        }
    }
    err.kind() == io::ErrorKind::InvalidInput && err.to_string().contains(SYMLINK_REFUSED_MSG)
}

#[cfg(unix)]
fn is_unix_symlink_errno(code: i32) -> bool {
    #[allow(unused_mut)]
    let mut matched = code == libc::ELOOP;
    #[cfg(any(target_os = "freebsd", target_os = "dragonfly"))]
    {
        matched |= code == libc::EMLINK;
    }
    #[cfg(target_os = "netbsd")]
    {
        matched |= code == libc::EFTYPE;
    }
    matched
}

/// Return `true` when `err` indicates that a nofollow open rejected a directory,
/// FIFO, device, or other non-regular file.
pub fn is_nofollow_non_regular_error(err: &io::Error) -> bool {
    if err.kind() == io::ErrorKind::IsADirectory {
        return true;
    }
    #[cfg(unix)]
    if matches!(err.raw_os_error(), Some(code) if code == libc::EISDIR || code == libc::ENXIO) {
        return true;
    }
    err.kind() == io::ErrorKind::InvalidInput && err.to_string().contains("not a regular file")
}

/// Open `path` read-only without following a final symlink or blocking on FIFOs/devices,
/// returning both the open [`File`] and its `fstat` [`fs::Metadata`] after verifying
/// the opened descriptor refers to a regular file.
pub fn open_regular_nofollow_with_meta(path: &Path) -> io::Result<(File, fs::Metadata)> {
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::OpenOptionsExt;
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(path)?
    };
    #[cfg(windows)]
    let file = {
        use std::os::windows::fs::OpenOptionsExt;
        OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?
    };
    #[cfg(not(any(unix, windows)))]
    let file = {
        let link_meta = fs::symlink_metadata(path)?;
        if link_meta.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{SYMLINK_REFUSED_MSG}: {}", path.display()),
            ));
        }
        if link_meta.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::IsADirectory,
                format!("path is a directory: {}", path.display()),
            ));
        }
        if !link_meta.file_type().is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("path is not a regular file: {}", path.display()),
            ));
        }
        File::open(path)?
    };

    let meta = file.metadata()?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{SYMLINK_REFUSED_MSG}: {}", path.display()),
            ));
        }
    }
    if meta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::IsADirectory,
            format!("path is a directory: {}", path.display()),
        ));
    }
    if !meta.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("path is not a regular file: {}", path.display()),
        ));
    }
    Ok((file, meta))
}

/// Open `path` read-only without following a final symlink or blocking on FIFOs/devices,
/// verifying via `fstat` that the opened descriptor refers to a regular file.
pub fn open_regular_nofollow(path: &Path) -> io::Result<File> {
    open_regular_nofollow_with_meta(path).map(|(file, _)| file)
}

/// Read an already-open regular `file` (whose `fstat` metadata is `meta`) up to
/// `max_bytes`, rejecting non-regular files and files whose reported or observed
/// length exceeds `max_bytes` with [`io::ErrorKind::InvalidData`].
pub fn read_open_regular_bounded(
    file: &mut File,
    meta: &fs::Metadata,
    max_bytes: u64,
) -> io::Result<Vec<u8>> {
    if meta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::IsADirectory,
            "path is a directory",
        ));
    }
    if !meta.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path is not a regular file",
        ));
    }
    if meta.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("file exceeds maximum size of {max_bytes} bytes"),
        ));
    }
    let init_cap = meta.len().min(MAX_INITIAL_READ_CAPACITY) as usize;
    let mut bytes = Vec::with_capacity(init_cap);
    (&mut *file)
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("file exceeds maximum size of {max_bytes} bytes"),
        ));
    }
    Ok(bytes)
}

/// Open `path` via [`open_regular_nofollow_with_meta`], read at most `max_bytes`,
/// and return the bytes alongside the still-open descriptor and its `fstat` metadata.
pub fn read_regular_nofollow_bounded_with_file(
    path: &Path,
    max_bytes: u64,
) -> io::Result<(Vec<u8>, File, fs::Metadata)> {
    let (mut file, meta) = open_regular_nofollow_with_meta(path)?;
    let bytes = read_open_regular_bounded(&mut file, &meta, max_bytes)?;
    Ok((bytes, file, meta))
}

/// Open `path` via [`open_regular_nofollow`] and read at most `max_bytes`.
/// Rejects files whose reported or observed length exceeds `max_bytes` with
/// [`io::ErrorKind::InvalidData`].
pub fn read_regular_nofollow_bounded(path: &Path, max_bytes: u64) -> io::Result<Vec<u8>> {
    read_regular_nofollow_bounded_with_file(path, max_bytes).map(|(bytes, _, _)| bytes)
}

/// Open `path` via [`read_regular_nofollow_bounded`] and decode it as UTF-8.
pub fn read_regular_nofollow_to_string_bounded(path: &Path, max_bytes: u64) -> io::Result<String> {
    let bytes = read_regular_nofollow_bounded(path, max_bytes)?;
    String::from_utf8(bytes).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

/// Options controlling crash-safe atomic file publication.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AtomicWriteOptions {
    /// Explicit POSIX file mode (masked to `0o7777`). When `None`, leaves the
    /// process umask default unless `preserve_existing_mode` is set.
    pub unix_mode: Option<u32>,
    /// When `unix_mode` is `None` and the target already exists on Unix, inherit
    /// its permission bits onto the newly staged file before renaming.
    pub preserve_existing_mode: bool,
    /// Create missing parent directories before staging.
    pub create_parents: bool,
    /// When `create_parents` creates missing directories on Unix, create them
    /// owner-only (`0o700`).
    pub private_parents: bool,
    /// Refuse to replace a symbolic link at the target path (checked before
    /// staging and immediately before rename).
    pub reject_symlink_target: bool,
    /// Refuse to overwrite a symbolic link, directory, or other non-regular file
    /// at the target path (stronger than `reject_symlink_target`).
    pub reject_non_regular_target: bool,
    /// Call `file.sync_all()` on the staged descriptor before closing and renaming.
    pub sync_file: bool,
    /// Sync the parent directory after renaming so the directory entry survives crashes.
    pub sync_parent_dir: bool,
}

impl Default for AtomicWriteOptions {
    fn default() -> Self {
        Self {
            unix_mode: None,
            preserve_existing_mode: false,
            create_parents: true,
            private_parents: false,
            reject_symlink_target: false,
            reject_non_regular_target: false,
            sync_file: true,
            sync_parent_dir: true,
        }
    }
}

impl AtomicWriteOptions {
    /// Owner-only (`0o600` file, `0o700` missing parents) with symlink refusal and full fsync.
    pub const fn private() -> Self {
        Self {
            unix_mode: Some(0o600),
            preserve_existing_mode: false,
            create_parents: true,
            private_parents: true,
            reject_symlink_target: true,
            reject_non_regular_target: false,
            sync_file: true,
            sync_parent_dir: true,
        }
    }

    /// Explicit POSIX file mode with symlink refusal and full fsync; sets `0o700`
    /// parents automatically when group/other bits are cleared.
    pub const fn with_mode(mode: u32) -> Self {
        Self {
            unix_mode: Some(mode),
            preserve_existing_mode: false,
            create_parents: true,
            private_parents: (mode & 0o077) == 0,
            reject_symlink_target: true,
            reject_non_regular_target: false,
            sync_file: true,
            sync_parent_dir: true,
        }
    }
}

struct TempFileGuard(Option<PathBuf>);

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }

    fn path(&self) -> Option<&Path> {
        self.0.as_deref()
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = fs::remove_file(path);
        }
    }
}

/// Exclusively create a new sibling temporary file inside `parent` using
/// `create_new(true)` (plus `O_NOFOLLOW | O_CLOEXEC` on Unix), retrying on
/// `AlreadyExists` without ever unlinking a pre-existing entry.
///
/// If `unix_mode` is `Some(mode)` on Unix, applies fd-based `set_permissions`
/// so umask never alters the requested bits; if that fails, closes and unlinks
/// the newly created file before returning the error.
pub fn create_unique_temp_file(
    parent: &Path,
    prefix: &str,
    unix_mode: Option<u32>,
) -> io::Result<(File, PathBuf)> {
    create_unique_temp_file_with_counter(parent, prefix, unix_mode, &ATOMIC_WRITE_SEQ)
}

fn create_unique_temp_file_with_counter(
    parent: &Path,
    prefix: &str,
    #[cfg_attr(not(unix), allow(unused_variables))] unix_mode: Option<u32>,
    counter: &AtomicU64,
) -> io::Result<(File, PathBuf)> {
    let safe_prefix = if prefix.is_empty() { "file" } else { prefix };
    let pid = std::process::id();
    for _ in 0..TEMP_CREATE_ATTEMPTS {
        let seq = counter.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".{safe_prefix}.{pid}.{seq}.tmp"));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
            if let Some(mode) = unix_mode {
                opts.mode(mode & 0o7777);
            }
        }
        match opts.open(&candidate) {
            Ok(file) => {
                #[cfg(unix)]
                if let Some(mode) = unix_mode {
                    use std::os::unix::fs::PermissionsExt;
                    if let Err(err) =
                        file.set_permissions(fs::Permissions::from_mode(mode & 0o7777))
                    {
                        drop(file);
                        let _ = fs::remove_file(&candidate);
                        return Err(err);
                    }
                }
                return Ok((file, candidate));
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "failed to allocate unique temporary file",
    ))
}

fn validate_write_target(path: &Path, opts: AtomicWriteOptions) -> io::Result<()> {
    if !opts.reject_symlink_target && !opts.reject_non_regular_target {
        return Ok(());
    }
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "refusing to replace symlink at target file path",
                ));
            }
            if opts.reject_non_regular_target {
                if meta.file_type().is_dir() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "refusing to overwrite directory",
                    ));
                }
                if !meta.file_type().is_file() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "refusing to overwrite non-regular file",
                    ));
                }
            }
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

/// Sync the parent directory `parent` (resolving an empty path to `"."`) so an
/// atomic rename into that directory survives crashes. Ignores filesystem-specific
/// unsupported-operation errnos (`EINVAL`, `ENOSYS`, `EOPNOTSUPP`, `EROFS`) while
/// propagating real I/O errors.
pub fn sync_parent_dir(parent: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        let dir = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        let file = File::open(dir)?;
        match file.sync_all() {
            Ok(()) => Ok(()),
            // Some virtual/FUSE/network filesystems do not support fsync on
            // directory descriptors and return EINVAL / ENOSYS / EOPNOTSUPP / EROFS.
            // Ignore those unsupported-operation codes while propagating real I/O faults.
            Err(err)
                if matches!(
                    err.raw_os_error(),
                    Some(code)
                        if code == libc::EINVAL
                            || code == libc::ENOSYS
                            || code == libc::EOPNOTSUPP
                            || code == libc::EROFS
                ) =>
            {
                Ok(())
            }
            Err(err) => Err(err),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = parent;
        Ok(())
    }
}

/// Return `path.parent()` if non-empty, otherwise `"."`.
pub fn parent_dir_or_dot(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

/// An exclusively created, fully written, synced, and closed temporary file
/// staged alongside its target path, ready for atomic `rename` publication.
///
/// Dropping a `StagedAtomicWrite` without calling [`StagedAtomicWrite::publish`]
/// unlinks the staged temporary file automatically.
pub struct StagedAtomicWrite {
    guard: TempFileGuard,
    opts: AtomicWriteOptions,
    parent_dir: PathBuf,
}

impl StagedAtomicWrite {
    /// Atomically rename this staged file onto `target`, re-validating any
    /// symlink/non-regular target policy first, and disarming temp cleanup on
    /// success. Does **not** sync the parent directory so multi-file callers
    /// can publish a batch and sync each unique parent directory once via
    /// [`sync_parent_dir`].
    pub fn publish(mut self, target: &Path) -> io::Result<()> {
        validate_write_target(target, self.opts)?;
        let staged = self.guard.path().ok_or_else(|| {
            io::Error::other("staged temporary file missing before atomic publish")
        })?;
        fs::rename(staged, target)?;
        self.guard.disarm();
        Ok(())
    }

    /// Parent directory that should be synced after [`Self::publish`].
    pub fn parent_dir(&self) -> &Path {
        &self.parent_dir
    }
}

/// Stage `bytes` into an exclusively created, synced, and closed temporary file
/// alongside `path` according to `opts`, returning a [`StagedAtomicWrite`] that
/// cleans itself up on drop if not published.
pub fn stage_file_atomic(
    path: &Path,
    bytes: &[u8],
    opts: AtomicWriteOptions,
) -> io::Result<StagedAtomicWrite> {
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "atomic write target must have a valid file name",
            )
        })?;
    validate_write_target(path, opts)?;

    let raw_parent = path.parent().filter(|p| !p.as_os_str().is_empty());
    if opts.create_parents {
        if let Some(dir) = raw_parent {
            #[cfg(unix)]
            if opts.private_parents {
                use std::os::unix::fs::DirBuilderExt;
                fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(dir)?;
            } else {
                fs::create_dir_all(dir)?;
            }
            #[cfg(not(unix))]
            fs::create_dir_all(dir)?;
        }
    }

    let parent_dir = raw_parent.unwrap_or_else(|| Path::new("."));

    #[cfg(unix)]
    let effective_mode = opts.unix_mode.or_else(|| {
        if opts.preserve_existing_mode {
            use std::os::unix::fs::PermissionsExt;
            fs::metadata(path)
                .ok()
                .map(|m| m.permissions().mode() & 0o7777)
        } else {
            None
        }
    });
    #[cfg(not(unix))]
    let effective_mode = opts.unix_mode;

    let (mut file, tmp_path) = create_unique_temp_file(parent_dir, file_name, effective_mode)?;
    let guard = TempFileGuard::new(tmp_path);

    let write_res = (|| -> io::Result<()> {
        file.write_all(bytes)?;
        if opts.sync_file {
            file.sync_all()?;
        }
        Ok(())
    })();
    // Always close the sole descriptor before publish or cleanup.
    drop(file);
    write_res?;

    Ok(StagedAtomicWrite {
        guard,
        opts,
        parent_dir: parent_dir.to_path_buf(),
    })
}

/// Atomically publish `bytes` to `path` under `opts`, running `before_publish`
/// after the staged file has been written, synced, and closed, but strictly
/// before `rename` makes it visible. Any failure in staging, `before_publish`,
/// or `rename` unlinks the staged temp file and leaves `path` untouched.
pub fn write_file_atomic_before_publish(
    path: &Path,
    bytes: &[u8],
    opts: AtomicWriteOptions,
    before_publish: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    let staged = stage_file_atomic(path, bytes, opts)?;
    before_publish()?;
    let parent_dir = staged.parent_dir().to_path_buf();
    staged.publish(path)?;
    if opts.sync_parent_dir {
        sync_parent_dir(&parent_dir)?;
    }
    Ok(())
}

/// Atomically write `bytes` to `path` according to `opts`.
pub fn write_file_atomic_with_options(
    path: &Path,
    bytes: &[u8],
    opts: AtomicWriteOptions,
) -> io::Result<()> {
    write_file_atomic_before_publish(path, bytes, opts, || Ok(()))
}

/// Atomically write `bytes` to `path` via an exclusive sibling temp file,
/// `sync_all`, rename, and parent-directory fsync.
pub fn write_file_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_file_atomic_with_options(path, bytes, AtomicWriteOptions::default())
}

/// Atomically write `bytes` to `path` with owner-only (`0o600` file, `0o700`
/// missing parents on Unix) permissions, symlink refusal, and full fsync.
pub fn write_file_atomic_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_file_atomic_with_options(path, bytes, AtomicWriteOptions::private())
}

/// Atomically write `bytes` to `path` with explicit POSIX `mode`, symlink
/// refusal, and full fsync.
pub fn write_file_atomic_with_mode(path: &Path, bytes: &[u8], mode: u32) -> io::Result<()> {
    write_file_atomic_with_options(path, bytes, AtomicWriteOptions::with_mode(mode))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_leftovers(dir: &Path) -> Vec<String> {
        let mut out = Vec::new();
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.ends_with(".tmp") {
                    out.push(name);
                }
            }
        }
        out
    }

    #[test]
    fn open_and_read_regular_nofollow_enforces_exact_and_oversize_bounds() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file_path = dir.path().join("payload.bin");
        fs::write(&file_path, b"0123456789").expect("write");

        let exact = read_regular_nofollow_bounded(&file_path, 10).expect("exact limit");
        assert_eq!(exact, b"0123456789");

        let text = read_regular_nofollow_to_string_bounded(&file_path, 10).expect("utf8");
        assert_eq!(text, "0123456789");

        let err = read_regular_nofollow_bounded(&file_path, 9).expect_err("oversize");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        let dir_err = open_regular_nofollow(dir.path()).expect_err("dir rejected");
        assert_eq!(dir_err.kind(), io::ErrorKind::IsADirectory);
        assert!(is_nofollow_non_regular_error(&dir_err));
    }

    #[cfg(unix)]
    #[test]
    fn open_regular_nofollow_rejects_symlink_and_fifo_without_blocking() {
        use std::os::unix::fs::symlink;
        use std::sync::mpsc;
        use std::time::Duration;

        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("real.txt");
        fs::write(&target, b"ok").expect("write target");
        let link = dir.path().join("link.txt");
        symlink(&target, &link).expect("symlink");

        let err = open_regular_nofollow(&link).expect_err("symlink rejected");
        assert!(is_nofollow_symlink_error(&err), "unexpected err: {err:?}");

        let fifo = dir.path().join("pipe.fifo");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("spawn mkfifo");
        assert!(status.success(), "mkfifo failed");

        let fifo_clone = fifo.clone();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(open_regular_nofollow(&fifo_clone));
        });
        let res = rx
            .recv_timeout(Duration::from_secs(3))
            .expect("open_regular_nofollow must not block on FIFO");
        let fifo_err = res.expect_err("fifo rejected");
        assert!(
            is_nofollow_non_regular_error(&fifo_err),
            "unexpected fifo err: {fifo_err:?}"
        );
    }

    #[test]
    fn create_unique_temp_file_retries_without_clobbering_existing_entry() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pid = std::process::id();
        let sentinel = dir.path().join(format!(".state.json.{pid}.0.tmp"));
        fs::write(&sentinel, b"keep-me").expect("write sentinel");

        let counter = AtomicU64::new(0);
        let (file, created) =
            create_unique_temp_file_with_counter(dir.path(), "state.json", Some(0o600), &counter)
                .expect("retry succeeds");
        drop(file);
        assert_ne!(created, sentinel);
        assert_eq!(fs::read(&sentinel).expect("sentinel preserved"), b"keep-me");
        let _ = fs::remove_file(&created);
    }

    #[test]
    fn write_file_atomic_private_sets_modes_refuses_symlinks_and_cleans_up() {
        let dir = tempfile::tempdir().expect("tempdir");
        let nested = dir.path().join("secret_dir").join("token.json");
        write_file_atomic_private(&nested, b"{\"k\":1}\n").expect("private write");
        assert_eq!(fs::read(&nested).expect("read"), b"{\"k\":1}\n");
        assert!(temp_leftovers(nested.parent().expect("parent")).is_empty());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&nested).expect("meta").permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(
                fs::metadata(nested.parent().expect("parent"))
                    .expect("dir meta")
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );

            let victim = dir.path().join("victim.txt");
            fs::write(&victim, b"original").expect("victim");
            let link = dir.path().join("link.txt");
            std::os::unix::fs::symlink(&victim, &link).expect("symlink");
            let err = write_file_atomic_private(&link, b"overwrite").expect_err("refuse symlink");
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
            assert_eq!(fs::read(&victim).expect("victim intact"), b"original");
            assert!(temp_leftovers(dir.path()).is_empty());
        }
    }

    #[test]
    fn write_file_atomic_before_publish_failure_rolls_back_cleanly() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("config.json");
        write_file_atomic(&target, b"v1").expect("v1");

        let err =
            write_file_atomic_before_publish(&target, b"v2", AtomicWriteOptions::default(), || {
                Err(io::Error::other("prereq failed"))
            })
            .expect_err("hook failure");
        assert!(err.to_string().contains("prereq failed"));
        assert_eq!(fs::read(&target).expect("v1 intact"), b"v1");
        assert!(temp_leftovers(dir.path()).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn preserve_existing_mode_retains_executable_bit() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let script = dir.path().join("run.sh");
        write_file_atomic_with_mode(&script, b"#!/bin/sh\n", 0o755).expect("initial");
        assert_eq!(
            fs::metadata(&script).expect("meta").permissions().mode() & 0o777,
            0o755
        );

        let opts = AtomicWriteOptions {
            preserve_existing_mode: true,
            ..AtomicWriteOptions::default()
        };
        write_file_atomic_with_options(&script, b"#!/bin/sh\necho hi\n", opts).expect("update");
        assert_eq!(
            fs::metadata(&script).expect("meta").permissions().mode() & 0o777,
            0o755
        );
    }
}
