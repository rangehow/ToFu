//! `logs/server-manager.log` lines, byte-compatible with the Python manager.
//!
//! Emits `%(asctime)s %(levelname)s [%(name)s] %(message)s` directly to the
//! configured `O_APPEND` `logs/server-manager.log` file (mode `0600` inside a
//! `0700` directory, refusing symlinks) so lifecycle outcomes are recorded
//! even when a supervisor unit (such as systemd/journald) does not redirect
//! stderr into the log file. Mirrors to stderr only when stderr does not
//! already refer to the same `(dev, ino)` as the active log file.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
#[cfg(unix)]
use std::os::unix::io::{AsRawFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::log_retention::ensure_private_log_directory;
#[cfg(unix)]
use crate::log_retention::LOG_FILE_MODE;

#[derive(Debug)]
struct FileSink {
    path: PathBuf,
    file: File,
    write_failed: bool,
    #[cfg(unix)]
    dev_ino: (u64, u64),
}

impl FileSink {
    fn open(path: &Path) -> io::Result<Self> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            ensure_private_log_directory(parent)?;
        }
        #[cfg(unix)]
        {
            let mut options = OpenOptions::new();
            options
                .write(true)
                .append(true)
                .create(true)
                .mode(LOG_FILE_MODE)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
            let file = options.open(path)?;
            let meta = file.metadata()?;
            if !meta.file_type().is_file() {
                return Err(io::Error::other(format!(
                    "log target is not a regular file: {}",
                    path.display()
                )));
            }
            if (meta.mode() & 0o7777) != LOG_FILE_MODE {
                file.set_permissions(fs::Permissions::from_mode(LOG_FILE_MODE))?;
            }
            Ok(Self {
                path: path.to_path_buf(),
                file,
                write_failed: false,
                dev_ino: (meta.dev(), meta.ino()),
            })
        }
        #[cfg(not(unix))]
        {
            if let Ok(meta) = fs::symlink_metadata(path) {
                if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                    return Err(io::Error::other(format!(
                        "log target is not a regular file: {}",
                        path.display()
                    )));
                }
            }
            let file = OpenOptions::new()
                .write(true)
                .append(true)
                .create(true)
                .open(path)?;
            Ok(Self {
                path: path.to_path_buf(),
                file,
                write_failed: false,
            })
        }
    }

    /// Re-open when the path was unlinked, replaced by a different inode, or
    /// turned into a non-regular file (e.g., external rename rotation).
    /// `copytruncate` rotation keeps the same inode and truncates it; because
    /// the descriptor is `O_APPEND`, writes land cleanly at EOF (offset 0)
    /// without NUL-padded holes.
    fn refresh_if_rotated(&mut self) -> io::Result<()> {
        #[cfg(unix)]
        {
            let needs_reopen = match fs::symlink_metadata(&self.path) {
                Ok(meta) => !meta.file_type().is_file() || (meta.dev(), meta.ino()) != self.dev_ino,
                Err(_) => true,
            };
            if needs_reopen {
                *self = Self::open(&self.path)?;
            }
        }
        #[cfg(not(unix))]
        {
            if fs::symlink_metadata(&self.path)
                .map(|meta| meta.file_type().is_symlink() || !meta.file_type().is_file())
                .unwrap_or(true)
            {
                *self = Self::open(&self.path)?;
            }
        }
        Ok(())
    }

    fn append(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.refresh_if_rotated()?;
        #[cfg(unix)]
        {
            let _lock = crate::log_retention::flock_exclusive_guard(self.file.as_raw_fd());
            self.file.write_all(bytes)?;
            self.file.flush()
        }
        #[cfg(windows)]
        {
            let _ = crate::win32::lock_file_advisory_tail(&self.file, true, false);
            let res = self.file.write_all(bytes).and_then(|()| self.file.flush());
            let _ = crate::win32::unlock_file_advisory_tail(&self.file);
            res
        }
        #[cfg(not(any(unix, windows)))]
        {
            self.file.write_all(bytes)?;
            self.file.flush()
        }
    }
}

#[cfg(unix)]
fn fd_matches_dev_ino(fd: RawFd, target: (u64, u64)) -> bool {
    // SAFETY: zeroed `libc::stat` is a valid out-parameter for `libc::fstat`.
    let mut info: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `fstat` validates `fd` and writes to `info` on success.
    unsafe { libc::fstat(fd, &mut info) == 0 && (info.st_dev, info.st_ino) == target }
}

#[cfg(unix)]
fn should_mirror_to_fd(sink: Option<&FileSink>, file_written: bool, fd: RawFd) -> bool {
    if !file_written {
        return true;
    }
    match sink {
        Some(active) => !fd_matches_dev_ino(fd, active.dev_ino),
        None => true,
    }
}

fn should_mirror_to_stderr(sink: Option<&FileSink>, file_written: bool) -> bool {
    #[cfg(unix)]
    {
        should_mirror_to_fd(sink, file_written, libc::STDERR_FILENO)
    }
    #[cfg(windows)]
    {
        if !file_written {
            return true;
        }
        sink.is_none_or(|active| !crate::win32::stderr_is_file(&active.file))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = sink;
        let _ = file_written;
        true
    }
}

static SINK: Mutex<Option<FileSink>> = Mutex::new(None);

/// Configure the direct `O_APPEND` file sink (typically
/// `<source_root>/logs/server-manager.log`).
pub fn init_file_sink(path: &Path) -> io::Result<()> {
    let sink = FileSink::open(path)?;
    let mut guard = SINK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    *guard = Some(sink);
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Info,
    Warning,
    Error,
}

impl Level {
    pub fn name(self) -> &'static str {
        match self {
            Level::Info => "INFO",
            Level::Warning => "WARNING",
            Level::Error => "ERROR",
        }
    }
}

/// Python logging's default `asctime`: local `YYYY-MM-DD HH:MM:SS,mmm`.
pub fn asctime(epoch: f64) -> String {
    let seconds = epoch.floor() as i64;
    let millis = ((epoch - epoch.floor()) * 1000.0).floor() as u32;
    let Some(civil) = crate::timing::local_civil(seconds) else {
        return format!("1970-01-01 00:00:00,{:03}", millis.min(999));
    };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02},{:03}",
        civil.year,
        civil.month,
        civil.day,
        civil.hour,
        civil.minute,
        civil.second,
        millis.min(999)
    )
}

pub fn format_line(epoch: f64, level: Level, logger: &str, message: &str) -> String {
    format!(
        "{} {} [{}] {}\n",
        asctime(epoch),
        level.name(),
        logger,
        message
    )
}

/// The single diagnostic line emitted when a manager log append fails. It
/// carries the target path and the OS error and is reported once per failure
/// episode (reset by the next successful append).
pub(crate) fn append_failure_line(path: &Path, error: &io::Error) -> String {
    format!(
        "manager log append failed path={} error={error}",
        path.display()
    )
}

pub fn write(level: Level, logger: &str, message: &str) {
    let line = format_line(crate::timing::now(), level, logger, message);
    let mut guard = SINK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut failure: Option<(PathBuf, io::Error)> = None;
    let file_written = match guard.as_mut() {
        Some(sink) => match sink.append(line.as_bytes()) {
            Ok(()) => {
                sink.write_failed = false;
                true
            }
            Err(error) => {
                if !sink.write_failed {
                    sink.write_failed = true;
                    failure = Some((sink.path.clone(), error));
                }
                false
            }
        },
        None => false,
    };
    let mirror = should_mirror_to_stderr(guard.as_ref(), file_written);
    drop(guard);
    if mirror || failure.is_some() {
        let mut stderr = std::io::stderr().lock();
        if mirror {
            let _ = stderr.write_all(line.as_bytes());
            let _ = stderr.flush();
        }
        if let Some((path, error)) = failure {
            let _ = writeln!(stderr, "{}", append_failure_line(&path, &error));
            let _ = stderr.flush();
        }
    }
}

/// Messages of the lifecycle state machine (`server_manager` in Python).
#[macro_export]
macro_rules! mlog {
    ($level:ident, $($arg:tt)*) => {
        $crate::log::write($crate::log::Level::$level, "server_manager", &format!($($arg)*))
    };
}

/// Messages of the HTTP door (`supervisor` in Python).
#[macro_export]
macro_rules! slog {
    ($level:ident, $($arg:tt)*) => {
        $crate::log::write($crate::log::Level::$level, "supervisor", &format!($($arg)*))
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn append_failure_line_names_target_path_and_error() {
        let line = append_failure_line(
            Path::new("/tmp/logs/server-manager.log"),
            &io::Error::new(io::ErrorKind::PermissionDenied, "denied"),
        );
        assert!(line.contains("path=/tmp/logs/server-manager.log"), "{line}");
        assert!(line.contains("error=denied"), "{line}");
    }

    #[test]
    fn line_matches_python_logging_layout() {
        let line = format_line(
            1_700_000_000.25,
            Level::Error,
            "server_manager",
            "worker restart refused",
        );
        let (stamp, rest) = line.split_at(23);
        assert_eq!(rest, " ERROR [server_manager] worker restart refused\n");
        assert_eq!(&stamp[4..5], "-");
        assert_eq!(&stamp[10..11], " ");
        assert_eq!(&stamp[19..20], ",");
        assert_eq!(&stamp[20..23], "250");
    }

    #[cfg(unix)]
    #[test]
    fn file_sink_creates_0600_log_handles_copytruncate_rename_and_dedups_same_inode() {
        use std::sync::atomic::{AtomicU64, Ordering};

        static SEQ: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "tofu-log-sink-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        let log_path = root.join("logs/server-manager.log");

        let mut sink = FileSink::open(&log_path).unwrap();
        assert_eq!(
            fs::metadata(root.join("logs"))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o700
        );
        assert_eq!(
            fs::metadata(&log_path).unwrap().permissions().mode() & 0o7777,
            0o600
        );

        // Same-inode descriptor suppresses duplicate mirroring; a distinct file still mirrors.
        let same_fd = File::open(&log_path).unwrap();
        let other_path = root.join("other.log");
        let other_fd = File::create(&other_path).unwrap();
        assert!(!should_mirror_to_fd(Some(&sink), true, same_fd.as_raw_fd()));
        assert!(should_mirror_to_fd(Some(&sink), true, other_fd.as_raw_fd()));
        assert!(should_mirror_to_fd(Some(&sink), false, same_fd.as_raw_fd()));
        assert!(should_mirror_to_fd(None, false, same_fd.as_raw_fd()));

        sink.append(b"first line\n").unwrap();
        assert_eq!(fs::read(&log_path).unwrap(), b"first line\n");

        // Copytruncate empties the inode in place; O_APPEND must write at offset 0 with no NUL holes.
        OpenOptions::new()
            .write(true)
            .open(&log_path)
            .unwrap()
            .set_len(0)
            .unwrap();
        sink.append(b"after truncate\n").unwrap();
        let after_trunc = fs::read(&log_path).unwrap();
        assert_eq!(after_trunc, b"after truncate\n");
        assert!(!after_trunc.contains(&0));

        // Rename rotation replaces the inode; FileSink must re-open the new path.
        let rotated = root.join("logs/server-manager.log.1");
        fs::rename(&log_path, &rotated).unwrap();
        sink.append(b"after rotate\n").unwrap();
        assert_eq!(fs::read(&rotated).unwrap(), b"after truncate\n");
        assert_eq!(fs::read(&log_path).unwrap(), b"after rotate\n");
        assert_eq!(
            fs::metadata(&log_path).unwrap().permissions().mode() & 0o7777,
            0o600
        );

        // Symlink replacement is refused fail-closed via O_NOFOLLOW.
        let outside = root.join("outside.log");
        fs::write(&outside, b"").unwrap();
        fs::remove_file(&log_path).unwrap();
        std::os::unix::fs::symlink(&outside, &log_path).unwrap();
        assert!(sink.append(b"should not follow\n").is_err());
        assert_eq!(fs::read(&outside).unwrap(), b"");

        let _ = fs::remove_dir_all(&root);
    }
}
