//! Bounded log retention and private-mode enforcement for manager streams
//! (`packages/tofu-front-rs/host/src/routes/logs` and `packages/tofu-front-rs/host/src/routes/logs`).
//!
//! Responsibility: enforce 0700 log directories, 0600 direct regular log files
//! (never following symlinks), locked append (`append_bytes_locked`), and
//! bounded complete-line copy-truncate rotation for `server-console.log` and
//! `server-manager.log` while never dropping backups closed during the current
//! local day.
//!
//! Entry points: [`maintain_manager_logs`], [`ensure_private_log_directory`],
//! [`ensure_private_log_file`], [`append_bytes_locked`],
//! [`copytruncate_if_oversize`]. Dependencies: stdlib, `libc`, [`crate::timing`].

use std::ffi::CString;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub const MIB: u64 = 1024 * 1024;
pub const GIB: u64 = 1024 * MIB;
pub const LOG_FILE_MODE: u32 = 0o600;
pub const LOG_DIRECTORY_MODE: u32 = 0o700;

const SERVER_CONSOLE_DEFAULT_MAX_BYTES: u64 = 32 * MIB;
const SERVER_CONSOLE_DEFAULT_BACKUPS: usize = 3;
const SERVER_MANAGER_DEFAULT_MAX_BYTES: u64 = 8 * MIB;
const SERVER_MANAGER_DEFAULT_BACKUPS: usize = 3;

const MIN_STREAM_MAX_BYTES: u64 = MIB;
const MAX_STREAM_MAX_BYTES: u64 = GIB;
const MIN_BACKUP_COUNT: usize = 1;
const MAX_BACKUP_COUNT: usize = 64;
const COPY_CHUNK_BYTES: usize = 1024 * 1024;

static ROTATE_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Exact port of `log_policy._bounded_int` for arbitrary-length integer strings.
fn bounded_int(raw: Option<&str>, default: i128, minimum: i128, maximum: i128) -> i128 {
    let parsed = raw.and_then(|text| {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return None;
        }
        match trimmed.parse::<i128>() {
            Ok(value) => Some(value),
            Err(_) => {
                // Python's int() has arbitrary precision and then clamps.
                let (negative, digits) = if let Some(rest) = trimmed.strip_prefix('-') {
                    (true, rest)
                } else if let Some(rest) = trimmed.strip_prefix('+') {
                    (false, rest)
                } else {
                    (false, trimmed)
                };
                if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                    Some(if negative { i128::MIN } else { i128::MAX })
                } else {
                    None
                }
            }
        }
    });
    parsed.unwrap_or(default).clamp(minimum, maximum)
}

fn stream_defaults(name: &str) -> Option<(u64, usize)> {
    match name {
        "server_console" => Some((
            SERVER_CONSOLE_DEFAULT_MAX_BYTES,
            SERVER_CONSOLE_DEFAULT_BACKUPS,
        )),
        "server_manager" => Some((
            SERVER_MANAGER_DEFAULT_MAX_BYTES,
            SERVER_MANAGER_DEFAULT_BACKUPS,
        )),
        _ => None,
    }
}

pub fn stream_max_bytes_from_raw(default: u64, raw: Option<&str>) -> u64 {
    bounded_int(
        raw,
        default as i128,
        MIN_STREAM_MAX_BYTES as i128,
        MAX_STREAM_MAX_BYTES as i128,
    ) as u64
}

pub fn stream_backup_count_from_raw(default: usize, raw: Option<&str>) -> usize {
    bounded_int(
        raw,
        default as i128,
        MIN_BACKUP_COUNT as i128,
        MAX_BACKUP_COUNT as i128,
    ) as usize
}

/// Exact port of `lib.logging_pkg.log_policy.stream_max_bytes` for manager streams.
pub fn stream_max_bytes(name: &str) -> u64 {
    let (default, _) = stream_defaults(name).unwrap_or((SERVER_MANAGER_DEFAULT_MAX_BYTES, 3));
    let env_name = format!("TOFU_{}_LOG_MAX_BYTES", name.to_ascii_uppercase());
    let raw = std::env::var(&env_name).ok();
    stream_max_bytes_from_raw(default, raw.as_deref())
}

/// Exact port of `lib.logging_pkg.log_policy.stream_backup_count` for manager streams.
pub fn stream_backup_count(name: &str) -> usize {
    let (_, default) = stream_defaults(name).unwrap_or((SERVER_MANAGER_DEFAULT_MAX_BYTES, 3));
    let env_name = format!("TOFU_{}_LOG_BACKUPS", name.to_ascii_uppercase());
    let raw = std::env::var(&env_name).ok();
    stream_backup_count_from_raw(default, raw.as_deref())
}

fn path_cstring(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL byte"))
}

fn open_raw(path: &Path, flags: libc::c_int, mode: u32) -> io::Result<OwnedFd> {
    let c_path = path_cstring(path)?;
    loop {
        let fd = unsafe {
            libc::open(
                c_path.as_ptr(),
                flags | libc::O_CLOEXEC,
                mode as libc::c_uint,
            )
        };
        if fd >= 0 {
            return Ok(unsafe { OwnedFd::from_raw_fd(fd) });
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(err);
    }
}

fn fstat_raw(fd: RawFd) -> io::Result<libc::stat> {
    let mut info: libc::stat = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::fstat(fd, &mut info) };
    if rc == 0 {
        Ok(info)
    } else {
        Err(io::Error::last_os_error())
    }
}

fn fchmod_raw(fd: RawFd, mode: u32) -> io::Result<()> {
    loop {
        let rc = unsafe { libc::fchmod(fd, mode as libc::mode_t) };
        if rc == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(err);
    }
}

fn flock_best_effort(fd: RawFd, operation: libc::c_int) {
    loop {
        let rc = unsafe { libc::flock(fd, operation) };
        if rc == 0 {
            return;
        }
        if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return;
        }
    }
}

struct FlockGuard(RawFd);

impl Drop for FlockGuard {
    fn drop(&mut self) {
        flock_best_effort(self.0, libc::LOCK_UN);
    }
}

fn lseek_raw(fd: RawFd, offset: u64) -> io::Result<()> {
    let target = i64::try_from(offset)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "offset overflow"))?;
    let rc = unsafe { libc::lseek(fd, target as libc::off_t, libc::SEEK_SET) };
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn read_chunk(fd: RawFd, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        let n = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
        if n >= 0 {
            return Ok(n as usize);
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(err);
    }
}

fn write_all_raw(fd: RawFd, mut payload: &[u8], zero_message: &str) -> io::Result<()> {
    while !payload.is_empty() {
        let n = unsafe { libc::write(fd, payload.as_ptr() as *const libc::c_void, payload.len()) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if n == 0 {
            return Err(io::Error::other(zero_message));
        }
        payload = &payload[n as usize..];
    }
    Ok(())
}

fn ftruncate_raw(fd: RawFd, size: u64) -> io::Result<()> {
    let target = i64::try_from(size)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "size overflow"))?;
    loop {
        let rc = unsafe { libc::ftruncate(fd, target as libc::off_t) };
        if rc == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(err);
    }
}

fn fsync_raw(fd: RawFd) -> io::Result<()> {
    loop {
        let rc = unsafe { libc::fsync(fd) };
        if rc == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(err);
    }
}

/// Exact port of `lib.logging_pkg.log_retention.ensure_private_log_directory`.
pub fn ensure_private_log_directory(path: &Path) -> io::Result<bool> {
    let mut builder = DirBuilder::new();
    builder.recursive(true).mode(LOG_DIRECTORY_MODE);
    builder.create(path)?;

    let info = fs::symlink_metadata(path)?;
    if info.file_type().is_symlink() || !info.file_type().is_dir() {
        return Err(io::Error::other(format!(
            "log root is not a direct directory: {}",
            path.display()
        )));
    }
    if (info.mode() & 0o7777) == LOG_DIRECTORY_MODE {
        return Ok(false);
    }
    let fd = open_raw(
        path,
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW,
        0,
    )?;
    let opened = fstat_raw(fd.as_raw_fd())?;
    if (opened.st_dev, opened.st_ino) != (info.dev(), info.ino()) {
        return Err(io::Error::other(format!(
            "log root changed while securing it: {}",
            path.display()
        )));
    }
    fchmod_raw(fd.as_raw_fd(), LOG_DIRECTORY_MODE)?;
    Ok(true)
}

/// Exact port of `lib.logging_pkg.log_retention.ensure_private_log_file`.
pub fn ensure_private_log_file(path: &Path, create: bool) -> io::Result<bool> {
    let mut flags = libc::O_NOFOLLOW | libc::O_NONBLOCK;
    if create {
        flags |= libc::O_WRONLY | libc::O_APPEND | libc::O_CREAT;
    } else {
        flags |= libc::O_RDONLY;
    }
    let fd = open_raw(path, flags, LOG_FILE_MODE)?;
    let opened = fstat_raw(fd.as_raw_fd())?;
    if (opened.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Err(io::Error::other(format!(
            "log target is not a regular file: {}",
            path.display()
        )));
    }
    let changed = (opened.st_mode & 0o7777) != LOG_FILE_MODE;
    if changed {
        fchmod_raw(fd.as_raw_fd(), LOG_FILE_MODE)?;
    }
    Ok(changed)
}

/// Exact port of `lib.logging_pkg.log_retention.append_bytes_locked`.
pub fn append_bytes_locked(path: &Path, payload: &[u8], mode: u32) -> io::Result<()> {
    let flags =
        libc::O_WRONLY | libc::O_APPEND | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_NONBLOCK;
    let fd = open_raw(path, flags, mode)?;
    let opened = fstat_raw(fd.as_raw_fd())?;
    if (opened.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Err(io::Error::other(format!(
            "diagnostic target is not a regular file: {}",
            path.display()
        )));
    }
    fchmod_raw(fd.as_raw_fd(), mode)?;
    flock_best_effort(fd.as_raw_fd(), libc::LOCK_EX);
    let _unlock = FlockGuard(fd.as_raw_fd());
    write_all_raw(
        fd.as_raw_fd(),
        payload,
        "zero-length append to diagnostic log",
    )
}

/// Exact port of `lib.logging_pkg.log_retention.current_day_start`.
pub fn current_day_start(now: f64) -> i64 {
    let seconds = now.floor() as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&seconds, &mut tm);
    }
    tm.tm_hour = 0;
    tm.tm_min = 0;
    tm.tm_sec = 0;
    tm.tm_isdst = -1;
    unsafe { libc::mktime(&mut tm) as i64 }
}

fn numbered_backup_path(path: &Path, index: usize) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".{index}"));
    PathBuf::from(name)
}

/// Exact port of `lib.logging_pkg.log_retention.numbered_backup_slots`:
/// never drops a backup closed during the current local day.
pub fn numbered_backup_slots(path: &Path, backups: usize, now: f64) -> usize {
    let floor = current_day_start(now);
    let mut slots = backups.max(1);
    loop {
        let candidate = numbered_backup_path(path, slots);
        let Ok(info) = fs::symlink_metadata(&candidate) else {
            return slots;
        };
        if info.file_type().is_symlink() || !info.file_type().is_file() || info.mtime() < floor {
            return slots;
        }
        slots += 1;
    }
}

fn direct_regular_file(path: &Path) -> Option<fs::Metadata> {
    let info = fs::symlink_metadata(path).ok()?;
    if info.file_type().is_symlink() || !info.file_type().is_file() {
        return None;
    }
    Some(info)
}

fn shift_numbered_backups(path: &Path, backups: usize, now: f64) {
    let slots = numbered_backup_slots(path, backups, now);
    let oldest = numbered_backup_path(path, slots);
    if direct_regular_file(&oldest).is_some() {
        let _ = fs::remove_file(&oldest);
    }
    for index in (1..slots).rev() {
        let source = numbered_backup_path(path, index);
        let target = numbered_backup_path(path, index + 1);
        if direct_regular_file(&source).is_some() {
            let _ = fs::rename(&source, &target);
        }
    }
}

/// Exact port of `lib.logging_pkg.log_retention._bounded_complete_tail_range`.
fn bounded_complete_tail_range(
    source_fd: RawFd,
    file_size: u64,
    ceiling: u64,
) -> io::Result<(u64, u64)> {
    let keep = file_size.min(ceiling.max(1));
    let lower_bound = file_size - keep;
    if keep == 0 {
        return Ok((0, 0));
    }

    let starts_at_boundary = if lower_bound == 0 {
        true
    } else {
        lseek_raw(source_fd, lower_bound - 1)?;
        let mut prev = [0u8; 1];
        read_chunk(source_fd, &mut prev)? == 1 && prev[0] == b'\n'
    };

    lseek_raw(source_fd, lower_bound)?;
    let mut cursor = lower_bound;
    let mut remaining = keep;
    let mut first_newline: Option<u64> = None;
    let mut last_newline: Option<u64> = None;
    let mut last_byte: Option<u8> = None;
    let mut buffer = vec![0u8; (remaining as usize).min(COPY_CHUNK_BYTES)];

    while remaining > 0 {
        let want = (remaining as usize).min(buffer.len());
        let read_len = read_chunk(source_fd, &mut buffer[..want])?;
        if read_len == 0 {
            break;
        }
        let chunk = &buffer[..read_len];
        if first_newline.is_none() {
            if let Some(pos) = chunk.iter().position(|&b| b == b'\n') {
                first_newline = Some(cursor + pos as u64);
            }
        }
        if let Some(pos) = chunk.iter().rposition(|&b| b == b'\n') {
            last_newline = Some(cursor + pos as u64);
        }
        last_byte = chunk.last().copied();
        cursor += read_len as u64;
        remaining -= read_len as u64;
    }

    let observed_end = cursor;
    let end = if last_byte == Some(b'\n') && observed_end == file_size {
        file_size
    } else if let Some(last_nl) = last_newline {
        last_nl + 1
    } else {
        return Ok((file_size, file_size));
    };

    let start = if starts_at_boundary {
        lower_bound
    } else if let Some(first_nl) = first_newline {
        first_nl + 1
    } else {
        end
    };

    if start >= end {
        Ok((end, end))
    } else {
        Ok((start, end))
    }
}

fn create_temp_rotation_file(directory: &Path, name: &str) -> io::Result<(fs::File, PathBuf)> {
    let pid = std::process::id();
    loop {
        let seq = ROTATE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = directory.join(format!(".{name}.rotate-{pid}-{seq}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(LOG_FILE_MODE)
            .open(&candidate)
        {
            Ok(file) => return Ok((file, candidate)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
}

/// Exact port of `lib.logging_pkg.log_retention.copytruncate_if_oversize`.
///
/// Returns `Ok(true)` when the file was rotated, `Ok(false)` when no rotation
/// was needed or a concurrent owner replaced the file.
pub fn copytruncate_if_oversize(
    path: &Path,
    max_bytes: u64,
    backup_count: usize,
    now: f64,
) -> io::Result<bool> {
    let Some(info) = direct_regular_file(path) else {
        return Ok(false);
    };
    let ceiling = max_bytes.max(1);
    let backups = backup_count.max(1);
    if info.len() <= ceiling {
        return Ok(false);
    }

    let directory = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "log".to_owned());

    let source_fd = open_raw(path, libc::O_RDWR | libc::O_NOFOLLOW, 0)?;
    flock_best_effort(source_fd.as_raw_fd(), libc::LOCK_EX);
    let _unlock = FlockGuard(source_fd.as_raw_fd());

    let opened = fstat_raw(source_fd.as_raw_fd())?;
    if (opened.st_dev, opened.st_ino) != (info.dev(), info.ino()) {
        return Ok(false);
    }
    let opened_size = opened.st_size.max(0) as u64;
    if opened_size <= ceiling {
        return Ok(false);
    }

    let (tail_start, tail_end) =
        bounded_complete_tail_range(source_fd.as_raw_fd(), opened_size, ceiling)?;
    shift_numbered_backups(path, backups, now);

    let (mut temp_file, temp_path) = create_temp_rotation_file(directory, &file_name)?;
    let copy_result = (|| -> io::Result<()> {
        fchmod_raw(temp_file.as_raw_fd(), LOG_FILE_MODE)?;
        lseek_raw(source_fd.as_raw_fd(), tail_start)?;
        let mut remaining = tail_end.saturating_sub(tail_start);
        let mut buffer = vec![0u8; (remaining as usize).min(COPY_CHUNK_BYTES)];
        while remaining > 0 {
            let want = (remaining as usize).min(buffer.len());
            let read_len = read_chunk(source_fd.as_raw_fd(), &mut buffer[..want])?;
            if read_len == 0 {
                break;
            }
            temp_file.write_all(&buffer[..read_len])?;
            remaining -= read_len as u64;
        }
        temp_file.sync_all()?;
        drop(temp_file);
        Ok(())
    })();

    if let Err(err) = copy_result {
        let _ = fs::remove_file(&temp_path);
        return Err(err);
    }

    let backup = numbered_backup_path(path, 1);
    if let Err(err) = fs::rename(&temp_path, &backup) {
        let _ = fs::remove_file(&temp_path);
        return Err(err);
    }

    // Re-check descriptor identity immediately before truncation. A concurrent
    // owner rollover means our fd is stale; preserve it and discard our backup.
    let current = direct_regular_file(path);
    if current
        .as_ref()
        .is_some_and(|meta| (meta.dev(), meta.ino()) == (opened.st_dev, opened.st_ino))
    {
        ftruncate_raw(source_fd.as_raw_fd(), 0)?;
        fsync_raw(source_fd.as_raw_fd())?;
        Ok(true)
    } else {
        if direct_regular_file(&backup).is_some() {
            let _ = fs::remove_file(&backup);
        }
        Ok(false)
    }
}

/// Exact port of `LifecycleManager._maintain_process_logs` on the manager's two streams.
///
/// Returns nonfatal warning messages for any stream whose maintenance failed.
pub fn maintain_manager_logs(logs_dir: &Path) -> Vec<String> {
    if let Err(err) = ensure_private_log_directory(logs_dir) {
        return vec![format!(
            "lifecycle log maintenance failed for directory={}: {err}",
            logs_dir.display()
        )];
    }
    let moment = crate::timing::now();
    let mut failures = Vec::new();
    for (name, filename) in [
        ("server_console", "server-console.log"),
        ("server_manager", "server-manager.log"),
    ] {
        let path = logs_dir.join(filename);
        let outcome = (|| -> io::Result<()> {
            ensure_private_log_file(&path, true)?;
            copytruncate_if_oversize(
                &path,
                stream_max_bytes(name),
                stream_backup_count(name),
                moment,
            )?;
            Ok(())
        })();
        if let Err(err) = outcome {
            failures.push(format!(
                "lifecycle log maintenance failed for stream={name} path={}: {err}",
                path.display()
            ));
        }
    }
    failures
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    fn temp_dir(label: &str) -> PathBuf {
        let seq = ROTATE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "tofu-manager-log-retention-{label}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn local_epoch(year: i32, month: i32, day: i32, hour: i32, min: i32) -> f64 {
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        tm.tm_year = year - 1900;
        tm.tm_mon = month - 1;
        tm.tm_mday = day;
        tm.tm_hour = hour;
        tm.tm_min = min;
        tm.tm_sec = 0;
        tm.tm_isdst = -1;
        unsafe { libc::mktime(&mut tm) as f64 }
    }

    fn set_mtime(path: &Path, epoch: f64) {
        let secs = epoch.floor() as libc::time_t;
        let times = [
            libc::timespec {
                tv_sec: secs,
                tv_nsec: 0,
            },
            libc::timespec {
                tv_sec: secs,
                tv_nsec: 0,
            },
        ];
        let c_path = path_cstring(path).unwrap();
        let rc = unsafe { libc::utimensat(libc::AT_FDCWD, c_path.as_ptr(), times.as_ptr(), 0) };
        assert_eq!(rc, 0, "utimensat failed: {}", io::Error::last_os_error());
    }

    #[test]
    fn stream_policy_defaults_and_bounds_match_log_policy() {
        assert_eq!(
            stream_max_bytes_from_raw(SERVER_CONSOLE_DEFAULT_MAX_BYTES, None),
            32 * MIB
        );
        assert_eq!(
            stream_max_bytes_from_raw(SERVER_MANAGER_DEFAULT_MAX_BYTES, None),
            8 * MIB
        );
        assert_eq!(
            stream_max_bytes_from_raw(SERVER_MANAGER_DEFAULT_MAX_BYTES, Some("invalid")),
            8 * MIB
        );
        assert_eq!(
            stream_max_bytes_from_raw(SERVER_MANAGER_DEFAULT_MAX_BYTES, Some("10")),
            MIB
        );
        assert_eq!(
            stream_max_bytes_from_raw(
                SERVER_MANAGER_DEFAULT_MAX_BYTES,
                Some("99999999999999999999999999999999999999999")
            ),
            GIB
        );
        assert_eq!(stream_backup_count_from_raw(3, None), 3);
        assert_eq!(stream_backup_count_from_raw(3, Some("0")), 1);
        assert_eq!(stream_backup_count_from_raw(3, Some("999")), 64);
        assert_eq!(stream_backup_count_from_raw(3, Some("  5 ")), 5);
    }

    #[test]
    fn private_directory_and_file_hardening_never_follow_symlinks() {
        let dir = temp_dir("modes");
        let logs = dir.join("logs");
        assert!(!ensure_private_log_directory(&logs).unwrap());
        assert_eq!(
            fs::metadata(&logs).unwrap().permissions().mode() & 0o7777,
            0o700
        );

        fs::set_permissions(&logs, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(ensure_private_log_directory(&logs).unwrap());
        assert_eq!(
            fs::metadata(&logs).unwrap().permissions().mode() & 0o7777,
            0o700
        );

        let target = logs.join("server-console.log");
        assert!(!ensure_private_log_file(&target, true).unwrap());
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o7777,
            0o600
        );
        fs::write(&target, b"keep-me\n").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o664)).unwrap();
        assert!(ensure_private_log_file(&target, false).unwrap());
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o7777,
            0o600
        );
        assert_eq!(fs::read(&target).unwrap(), b"keep-me\n");

        // Symlink log target is refused and its destination is untouched.
        let outside = dir.join("outside.log");
        fs::write(&outside, b"owner data").unwrap();
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o644)).unwrap();
        let linked = logs.join("linked.log");
        symlink(&outside, &linked).unwrap();
        assert!(ensure_private_log_file(&linked, true).is_err());
        assert_eq!(
            fs::metadata(&outside).unwrap().permissions().mode() & 0o7777,
            0o644
        );

        // Symlink log directory is refused.
        let real_dir = dir.join("real-dir");
        fs::create_dir(&real_dir).unwrap();
        let linked_dir = dir.join("linked-dir");
        symlink(&real_dir, &linked_dir).unwrap();
        assert!(ensure_private_log_directory(&linked_dir).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn copytruncate_preserves_descriptor_tail_boundaries_and_private_mode() {
        let dir = temp_dir("copytruncate");
        let path = dir.join("server-console.log");
        let mut writer = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .unwrap();
        let payload = "old-line\n".repeat(300);
        writer.write_all(payload.as_bytes()).unwrap();
        let before_ino = fs::metadata(&path).unwrap().ino();

        assert!(copytruncate_if_oversize(&path, 1024, 2, crate::timing::now()).unwrap());
        assert_eq!(fs::metadata(&path).unwrap().ino(), before_ino);
        assert_eq!(fs::metadata(&path).unwrap().len(), 0);
        writer.write_all(b"new-line\n").unwrap();
        drop(writer);

        assert_eq!(fs::read(&path).unwrap(), b"new-line\n");
        let backup = dir.join("server-console.log.1");
        let backup_meta = fs::metadata(&backup).unwrap();
        assert!(backup_meta.len() > 0 && backup_meta.len() <= 1024);
        assert_eq!(backup_meta.permissions().mode() & 0o7777, 0o600);

        // Exact line-boundary start keeps the first line.
        let boundary = dir.join("boundary.log");
        fs::write(&boundary, b"old-line\nkeep-one\nkeep-two\n").unwrap();
        assert!(copytruncate_if_oversize(&boundary, 18, 1, crate::timing::now()).unwrap());
        assert_eq!(
            fs::read(dir.join("boundary.log.1")).unwrap(),
            b"keep-one\nkeep-two\n"
        );

        // Incomplete trailing record is excluded.
        let trailing = dir.join("trailing.log");
        fs::write(
            &trailing,
            b"old-record\nkeep-complete\ncredential-tail-fragment",
        )
        .unwrap();
        assert!(copytruncate_if_oversize(&trailing, 40, 1, crate::timing::now()).unwrap());
        assert_eq!(
            fs::read(dir.join("trailing.log.1")).unwrap(),
            b"keep-complete\n"
        );

        // Unbounded partial record with no newline drops cleanly to empty .1 and truncated active.
        let partial = dir.join("partial.log");
        fs::write(&partial, vec![b'x'; 200]).unwrap();
        assert!(copytruncate_if_oversize(&partial, 100, 1, crate::timing::now()).unwrap());
        assert_eq!(fs::read(&partial).unwrap(), b"");
        assert_eq!(fs::read(dir.join("partial.log.1")).unwrap(), b"");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn numbered_copytruncate_grows_instead_of_dropping_todays_backup() {
        let dir = temp_dir("today");
        let now = local_epoch(2026, 11, 12, 19, 38);
        let active = dir.join("server-console.log");
        let backup1 = dir.join("server-console.log.1");
        let backup2 = dir.join("server-console.log.2");
        let backup3 = dir.join("server-console.log.3");

        fs::write(&active, "a".repeat(299) + "\n").unwrap();
        set_mtime(&active, now);
        fs::write(&backup1, "b".repeat(99) + "\n").unwrap();
        set_mtime(&backup1, local_epoch(2026, 11, 12, 9, 0));

        assert!(copytruncate_if_oversize(&active, 200, 1, now).unwrap());
        assert_eq!(fs::metadata(&backup2).unwrap().len(), 100);
        assert!(backup1.is_file());

        // An older-than-today backup at slot 3 IS dropped on the next rollover.
        fs::write(&backup3, "c".repeat(99) + "\n").unwrap();
        set_mtime(&backup3, local_epoch(2026, 11, 11, 9, 0));
        fs::write(&active, "d".repeat(299) + "\n").unwrap();
        set_mtime(&active, now);

        assert!(copytruncate_if_oversize(&active, 200, 1, now).unwrap());
        assert_eq!(fs::metadata(&backup3).unwrap().len(), 100);
        assert!(fs::read(&backup3).unwrap().starts_with(b"b"));
        assert!(!dir.join("server-console.log.4").exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn maintain_manager_logs_secures_streams_and_reports_nonfatal_failures() {
        let dir = temp_dir("maintain");
        let logs = dir.join("logs");
        let failures = maintain_manager_logs(&logs);
        assert!(failures.is_empty(), "failures={failures:?}");
        assert_eq!(
            fs::metadata(&logs).unwrap().permissions().mode() & 0o7777,
            0o700
        );
        for name in ["server-console.log", "server-manager.log"] {
            let path = logs.join(name);
            assert!(path.is_file());
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o7777,
                0o600
            );
        }

        // Replace server-console.log with a symlink: failure is reported for
        // server_console while server_manager still succeeds.
        let outside = dir.join("outside.log");
        fs::write(&outside, b"x").unwrap();
        fs::remove_file(logs.join("server-console.log")).unwrap();
        symlink(&outside, logs.join("server-console.log")).unwrap();
        let failures = maintain_manager_logs(&logs);
        assert_eq!(failures.len(), 1, "failures={failures:?}");
        assert!(
            failures[0].contains("stream=server_console"),
            "{failures:?}"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
