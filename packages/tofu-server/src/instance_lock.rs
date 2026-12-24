//! The one instance lock every launcher already agrees on.
//!
//! `tofu-manager`, `tofu ctl`, `stop.sh` and the native server entrypoint all
//! read `<data root>/.server.lock`, whose first line is `<pid>@<host>`. A
//! `tofu-server` process must publish that document or the manager cannot
//! attribute the listener to its worker and a second start would not be
//! refused. The kernel exclusive lock (released on process death) is the
//! liveness proof; the line is the human/manager identity.
//!
//! `TOFU_SKIP_LOCK=1` is the established explicit bypass. Without it a busy
//! lock is a typed startup refusal, never a second serving instance.

use std::fs::File;
#[cfg(not(target_os = "linux"))]
use std::fs::OpenOptions;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use fs2::FileExt;
use tofu_core_utils::network_auth::sync_http::MAX_ERROR_BODY_BYTES;

/// File name shared with the Python entrypoint, manager and stop script.
pub const INSTANCE_LOCK_FILE: &str = ".server.lock";
/// The established explicit bypass.
pub const SKIP_ENV: &str = "TOFU_SKIP_LOCK";

#[derive(Debug)]
pub enum LockError {
    /// Another live process holds the exclusive region.
    Busy { owner: String },
    /// The lock path could not be opened or written.
    Io(String),
}

impl std::fmt::Display for LockError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy { owner } => write!(
                formatter,
                "another Tofu server instance already holds this data root (owner {owner}); \
                 set TOFU_SKIP_LOCK=1 only when that is deliberate"
            ),
            Self::Io(detail) => write!(formatter, "instance lock: {detail}"),
        }
    }
}

impl std::error::Error for LockError {}

/// Held for the process lifetime; dropping releases the kernel lock and removes
/// the identity line only when this process still owns the file.
#[derive(Debug)]
pub struct InstanceLock {
    path: PathBuf,
    #[cfg(not(unix))]
    lock_path: PathBuf,
    file: Option<File>,
    owner: String,
    skipped: bool,
}

impl InstanceLock {
    /// Acquire `<data_dir>/.server.lock`.
    pub fn acquire(data_dir: &Path) -> Result<Self, LockError> {
        let path = data_dir.join(INSTANCE_LOCK_FILE);
        #[cfg(not(unix))]
        let lock_path = data_dir.join(format!("{INSTANCE_LOCK_FILE}.lck"));
        if skip_requested() {
            return Ok(Self {
                path,
                #[cfg(not(unix))]
                lock_path,
                file: None,
                owner: format!("{}@{} (lock skipped)", std::process::id(), hostname()),
                skipped: true,
            });
        }
        std::fs::create_dir_all(data_dir)
            .map_err(|error| LockError::Io(format!("create {}: {error}", data_dir.display())))?;
        #[cfg(unix)]
        {
            let mut file = open_lockfile_nofollow(&path)
                .map_err(|error| LockError::Io(format!("open {}: {error}", path.display())))?;
            if FileExt::try_lock_exclusive(&file).is_err() {
                let _ = file.seek(SeekFrom::Start(0));
                let prior = read_bounded_lock_text(&mut file);
                return Err(LockError::Busy {
                    owner: parse_lock_owner(&prior),
                });
            }
            let owner = format!("{}@{}", std::process::id(), hostname());
            file.set_len(0)
                .map_err(|error| LockError::Io(format!("truncate {}: {error}", path.display())))?;
            file.seek(SeekFrom::Start(0))
                .map_err(|error| LockError::Io(format!("seek {}: {error}", path.display())))?;
            file.write_all(format!("{owner}\n").as_bytes())
                .map_err(|error| LockError::Io(format!("write {}: {error}", path.display())))?;
            file.flush()
                .map_err(|error| LockError::Io(format!("flush {}: {error}", path.display())))?;
            Ok(Self {
                path,
                file: Some(file),
                owner,
                skipped: false,
            })
        }
        #[cfg(not(unix))]
        {
            // On Windows, kernel byte-range locks are mandatory: locking
            // `.server.lock` directly would prevent `tofu-manager` and
            // `tofu doctor` from reading the `<pid>@<host>` owner line.
            // Hold the kernel exclusive lock on a sibling `.server.lock.lck`
            // sentinel and keep `.server.lock` readable at all times.
            let lock_file = open_lockfile_nofollow(&lock_path)
                .map_err(|error| LockError::Io(format!("open {}: {error}", lock_path.display())))?;
            if FileExt::try_lock_exclusive(&lock_file).is_err() {
                let prior = read_bounded_lock_path(&path).unwrap_or_default();
                return Err(LockError::Busy {
                    owner: parse_lock_owner(&prior),
                });
            }
            let owner = format!("{}@{}", std::process::id(), hostname());
            let mut identity = open_lockfile_nofollow(&path)
                .map_err(|error| LockError::Io(format!("open {}: {error}", path.display())))?;
            identity
                .set_len(0)
                .map_err(|error| LockError::Io(format!("truncate {}: {error}", path.display())))?;
            identity
                .seek(SeekFrom::Start(0))
                .map_err(|error| LockError::Io(format!("seek {}: {error}", path.display())))?;
            identity
                .write_all(format!("{owner}\n").as_bytes())
                .map_err(|error| LockError::Io(format!("write {}: {error}", path.display())))?;
            identity
                .flush()
                .map_err(|error| LockError::Io(format!("flush {}: {error}", path.display())))?;
            drop(identity);
            Ok(Self {
                path,
                lock_path,
                file: Some(lock_file),
                owner,
                skipped: false,
            })
        }
    }

    pub fn owner(&self) -> &str {
        &self.owner
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn skipped(&self) -> bool {
        self.skipped
    }
}

impl Drop for InstanceLock {
    fn drop(&mut self) {
        if self.skipped {
            return;
        }
        // Remove only when this process still owns the identity line; a
        // replacement may already have rewritten it after an unclean exit.
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if let Some(mut file) = self.file.take() {
                let same_inode = match (std::fs::symlink_metadata(&self.path), file.metadata()) {
                    (Ok(path_meta), Ok(file_meta)) => {
                        !path_meta.file_type().is_symlink()
                            && path_meta.dev() == file_meta.dev()
                            && path_meta.ino() == file_meta.ino()
                    }
                    _ => false,
                };
                if same_inode {
                    let _ = file.seek(SeekFrom::Start(0));
                    let current = read_bounded_lock_text(&mut file);
                    if current.lines().next().map(str::trim) == Some(self.owner.as_str()) {
                        let _ = std::fs::remove_file(&self.path);
                    }
                }
            }
        }
        #[cfg(not(unix))]
        {
            if let Some(lock_file) = self.file.take() {
                if let Ok(current) = read_bounded_lock_path(&self.path) {
                    if current.lines().next().map(str::trim) == Some(self.owner.as_str()) {
                        let _ = std::fs::remove_file(&self.path);
                    }
                }
                let _ = FileExt::unlock(&lock_file);
                drop(lock_file);
                let _ = std::fs::remove_file(&self.lock_path);
            }
        }
    }
}

/// Open a lock file read-write without following symlinks or blocking on
/// special files such as FIFOs, verifying the opened descriptor is a regular
/// file. New lock files are created with mode `0o600` on Unix.
pub(crate) fn open_lockfile_nofollow(path: &Path) -> io::Result<File> {
    #[cfg(target_os = "linux")]
    let file = {
        use rustix::fs::{open, Mode, OFlags};
        open(
            path,
            OFlags::CREATE | OFlags::RDWR | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )
        .map(File::from)
        .map_err(io::Error::from)?
    };
    #[cfg(not(target_os = "linux"))]
    let file = {
        if let Ok(meta) = std::fs::symlink_metadata(path) {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "lock path is not a regular file",
                ));
            }
        }
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options.open(path)?
    };
    if !file.metadata()?.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "lock path is not a regular file",
        ));
    }
    Ok(file)
}

fn read_bounded_lock_text(file: &mut File) -> String {
    let mut buf = Vec::new();
    let _ = file.take(MAX_ERROR_BODY_BYTES as u64).read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).into_owned()
}

#[cfg(not(unix))]
fn read_bounded_lock_path(path: &Path) -> io::Result<String> {
    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "lock path is not a regular file",
        ));
    }
    let mut file = File::open(path)?;
    if !file.metadata()?.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "lock path is not a regular file",
        ));
    }
    Ok(read_bounded_lock_text(&mut file))
}

fn parse_lock_owner(text: &str) -> String {
    text.lines()
        .next()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("unknown")
        .to_owned()
}

fn skip_requested() -> bool {
    std::env::var(SKIP_ENV)
        .ok()
        .is_some_and(|value| matches!(value.trim(), "1" | "true" | "yes" | "on"))
}

fn nonempty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// The local host name, matching `tofu_manager::procfs::hostname()` so the
/// manager recognizes the lock owner written by this process. Never consult
/// Linux `/proc` or `HOSTNAME` on Windows: the former can be readable under
/// compatibility layers with a hostname of a different case, and the latter
/// may be inherited from an MSYS/Cygwin shell.
fn hostname() -> String {
    let name = tofu_core_rs::local_hostname();
    if name.is_empty() {
        nonempty_env("COMPUTERNAME")
            .or_else(|| nonempty_env("HOSTNAME"))
            .unwrap_or_else(|| "localhost".to_owned())
    } else {
        name
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(label: &str) -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("tofu-server-lock-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn writes_the_owner_line_and_removes_it_on_drop() {
        let dir = scratch("owner");
        let lock = InstanceLock::acquire(&dir).expect("acquire");
        let text = std::fs::read_to_string(dir.join(INSTANCE_LOCK_FILE)).unwrap();
        assert_eq!(text.trim(), lock.owner());
        assert!(lock.owner().starts_with(&std::process::id().to_string()));
        drop(lock);
        assert!(!dir.join(INSTANCE_LOCK_FILE).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_second_holder_is_refused_with_the_owner() {
        let dir = scratch("busy");
        let first = InstanceLock::acquire(&dir).expect("first acquires");
        let error = InstanceLock::acquire(&dir).expect_err("second must fail");
        match error {
            LockError::Busy { owner } => assert_eq!(owner, first.owner()),
            other => panic!("expected Busy, got {other}"),
        }
        drop(first);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_file_without_a_live_lock_is_reclaimed() {
        let dir = scratch("stale");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(INSTANCE_LOCK_FILE), "999999@stale-host\n").unwrap();
        let lock = InstanceLock::acquire(&dir).expect("stale lock is reusable");
        let text = std::fs::read_to_string(dir.join(INSTANCE_LOCK_FILE)).unwrap();
        assert_eq!(text.trim(), lock.owner());
        drop(lock);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_without_truncating_or_creating_target() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().expect("tempdir");
        let victim = dir.path().join("victim");
        std::fs::write(&victim, b"preserve-me").expect("write victim");
        let lock_path = dir.path().join(INSTANCE_LOCK_FILE);
        symlink(&victim, &lock_path).expect("symlink existing");

        let err = InstanceLock::acquire(dir.path()).expect_err("existing symlink must be rejected");
        assert!(matches!(err, LockError::Io(_)), "expected Io, got {err}");
        assert_eq!(
            std::fs::read(&victim).expect("read victim"),
            b"preserve-me",
            "symlink target must not be truncated"
        );
        assert!(std::fs::symlink_metadata(&lock_path)
            .expect("symlink metadata")
            .file_type()
            .is_symlink());

        let dangling_dir = tempfile::tempdir().expect("tempdir");
        let missing = dangling_dir.path().join("missing-target");
        symlink(&missing, dangling_dir.path().join(INSTANCE_LOCK_FILE)).expect("symlink dangling");
        let err = InstanceLock::acquire(dangling_dir.path())
            .expect_err("dangling symlink must be rejected");
        assert!(matches!(err, LockError::Io(_)), "expected Io, got {err}");
        assert!(!missing.exists(), "dangling symlink target must not exist");
    }

    #[cfg(unix)]
    #[test]
    fn rejects_fifo_without_blocking() {
        use std::sync::mpsc;
        use std::time::Duration;

        let dir = tempfile::tempdir().expect("tempdir");
        let fifo = dir.path().join(INSTANCE_LOCK_FILE);
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("run mkfifo");
        assert!(status.success(), "mkfifo failed: {status}");

        let dir_path = dir.path().to_path_buf();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(InstanceLock::acquire(&dir_path));
        });
        let result = match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(res) => res,
            Err(_) => {
                #[cfg(target_os = "linux")]
                let _unblock = rustix::fs::open(
                    &fifo,
                    rustix::fs::OFlags::RDWR | rustix::fs::OFlags::NONBLOCK,
                    rustix::fs::Mode::empty(),
                );
                panic!("InstanceLock::acquire blocked on FIFO");
            }
        };
        let err = result.expect_err("FIFO lockfile must be rejected");
        match err {
            LockError::Io(detail) => assert!(
                detail.contains("open "),
                "FIFO must be rejected during open, got: {detail}"
            ),
            other => panic!("expected LockError::Io, got {other}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn creates_lockfile_with_mode_0600() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let lock = InstanceLock::acquire(dir.path()).expect("acquire");
        let mode = std::fs::symlink_metadata(lock.path())
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn busy_lock_caps_prior_owner_read() {
        let limit = tofu_core_utils::network_auth::sync_http::MAX_ERROR_BODY_BYTES;
        let dir = tempfile::tempdir().expect("tempdir");
        let lock_path = dir.path().join(INSTANCE_LOCK_FILE);
        std::fs::write(&lock_path, vec![b'a'; limit * 4]).expect("write oversized owner");
        let holder = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .expect("open holder");
        FileExt::try_lock_exclusive(&holder).expect("lock holder");

        let err = InstanceLock::acquire(dir.path()).expect_err("must be busy");
        match err {
            LockError::Busy { owner } => {
                assert_eq!(owner.len(), limit, "prior owner read must be capped");
                assert!(owner.bytes().all(|b| b == b'a'));
            }
            other => panic!("expected Busy, got {other}"),
        }
        drop(holder);
    }

    #[cfg(unix)]
    #[test]
    fn drop_caps_current_lock_text_read() {
        let limit = tofu_core_utils::network_auth::sync_http::MAX_ERROR_BODY_BYTES;
        let dir = tempfile::tempdir().expect("tempdir");
        let lock = InstanceLock::acquire(dir.path()).expect("acquire");
        let lock_path = lock.path().to_path_buf();
        let mut payload = format!("{}\n", lock.owner()).into_bytes();
        payload.resize(limit + 64, b'x');
        payload.push(0xff);
        std::fs::write(&lock_path, &payload).expect("write padded lock");

        drop(lock);
        assert!(
            !lock_path.exists(),
            "drop must ignore bytes past MAX_ERROR_BODY_BYTES and remove owned lock"
        );
    }

    #[cfg(unix)]
    #[test]
    fn drop_does_not_unlink_replaced_inode() {
        use std::os::unix::fs::MetadataExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let first = InstanceLock::acquire(dir.path()).expect("first");
        let lock_path = first.path().to_path_buf();
        let first_meta = std::fs::symlink_metadata(&lock_path).expect("first meta");
        let first_id = (first_meta.dev(), first_meta.ino());

        std::fs::remove_file(&lock_path).expect("unlink first path");
        let second = InstanceLock::acquire(dir.path()).expect("second");
        assert_eq!(first.owner(), second.owner());
        let second_meta = std::fs::symlink_metadata(&lock_path).expect("second meta");
        let second_id = (second_meta.dev(), second_meta.ino());
        assert_ne!(first_id, second_id, "replacement must occupy a new inode");

        drop(first);
        let after_meta =
            std::fs::symlink_metadata(&lock_path).expect("replaced lockfile must survive drop");
        assert_eq!((after_meta.dev(), after_meta.ino()), second_id);

        drop(second);
        assert!(!lock_path.exists());
    }

    #[test]
    fn read_bounded_lock_text_stops_at_max_error_body_bytes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("oversized.lock");
        std::fs::write(&path, vec![b'z'; MAX_ERROR_BODY_BYTES * 3]).expect("write");
        let mut file = File::open(&path).expect("open");
        let text = read_bounded_lock_text(&mut file);
        assert_eq!(text.len(), MAX_ERROR_BODY_BYTES);
        assert_eq!(
            file.stream_position().expect("stream position"),
            MAX_ERROR_BODY_BYTES as u64
        );
    }
}
