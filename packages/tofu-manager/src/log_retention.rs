//! Bounded log retention and private-mode enforcement for manager streams
//! (`packages/tofu-front-rs/host/src/routes/logs` and `packages/tofu-front-rs/host/src/routes/logs`).
//!
//! Responsibility: enforce 0700 log directories, 0600 direct regular log files
//! (never following symlinks), locked append (`append_bytes_locked`), and
//! bounded complete-line copy-truncate rotation for `server-console.log`,
//! `server-manager.log` and `native-storage-host.log` while never dropping
//! backups closed during the current local day.
//!
//! Entry points: [`maintain_manager_logs`], [`ensure_private_log_directory`],
//! [`ensure_private_log_file`], [`append_bytes_locked`],
//! [`copytruncate_if_oversize`]. Dependencies: stdlib, `libc`, [`crate::timing`].

#[cfg(unix)]
use std::ffi::CString;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
#[cfg(unix)]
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
const NATIVE_STORAGE_HOST_DEFAULT_MAX_BYTES: u64 = 32 * MIB;
const NATIVE_STORAGE_HOST_DEFAULT_BACKUPS: usize = 3;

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
        "native_storage_host" => Some((
            NATIVE_STORAGE_HOST_DEFAULT_MAX_BYTES,
            NATIVE_STORAGE_HOST_DEFAULT_BACKUPS,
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

#[cfg(unix)]
fn path_cstring(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL byte"))
}

#[cfg(unix)]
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

#[cfg(unix)]
fn fstat_raw(fd: RawFd) -> io::Result<libc::stat> {
    let mut info: libc::stat = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::fstat(fd, &mut info) };
    if rc == 0 {
        Ok(info)
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(unix)]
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

#[cfg(unix)]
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

#[cfg(unix)]
pub(crate) fn flock_exclusive_guard(fd: RawFd) -> FlockGuard {
    flock_best_effort(fd, libc::LOCK_EX);
    FlockGuard(fd)
}

#[cfg(unix)]
pub(crate) struct FlockGuard(RawFd);

#[cfg(unix)]
impl Drop for FlockGuard {
    fn drop(&mut self) {
        flock_best_effort(self.0, libc::LOCK_UN);
    }
}

#[cfg(unix)]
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

#[cfg(unix)]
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

#[cfg(unix)]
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

#[cfg(unix)]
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

#[cfg(unix)]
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
    builder.recursive(true);
    #[cfg(unix)]
    builder.mode(LOG_DIRECTORY_MODE);
    builder.create(path)?;

    let info = fs::symlink_metadata(path)?;
    if info.file_type().is_symlink() || !info.file_type().is_dir() {
        return Err(io::Error::other(format!(
            "log root is not a direct directory: {}",
            path.display()
        )));
    }
    #[cfg(unix)]
    {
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
    #[cfg(not(unix))]
    {
        Ok(false)
    }
}

/// Exact port of `lib.logging_pkg.log_retention.ensure_private_log_file`.
pub fn ensure_private_log_file(path: &Path, create: bool) -> io::Result<bool> {
    #[cfg(unix)]
    {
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
    #[cfg(not(unix))]
    {
        if let Ok(info) = fs::symlink_metadata(path) {
            if info.file_type().is_symlink() || !info.file_type().is_file() {
                return Err(io::Error::other(format!(
                    "log target is not a regular file: {}",
                    path.display()
                )));
            }
            return Ok(false);
        }
        if create {
            let _ = OpenOptions::new().create(true).append(true).open(path)?;
            Ok(true)
        } else {
            Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("log target missing: {}", path.display()),
            ))
        }
    }
}

/// Exact port of `lib.logging_pkg.log_retention.append_bytes_locked`.
pub fn append_bytes_locked(path: &Path, payload: &[u8], _mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        let flags =
            libc::O_WRONLY | libc::O_APPEND | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_NONBLOCK;
        let fd = open_raw(path, flags, _mode)?;
        let opened = fstat_raw(fd.as_raw_fd())?;
        if (opened.st_mode & libc::S_IFMT) != libc::S_IFREG {
            return Err(io::Error::other(format!(
                "diagnostic target is not a regular file: {}",
                path.display()
            )));
        }
        fchmod_raw(fd.as_raw_fd(), _mode)?;
        flock_best_effort(fd.as_raw_fd(), libc::LOCK_EX);
        let _unlock = FlockGuard(fd.as_raw_fd());
        write_all_raw(
            fd.as_raw_fd(),
            payload,
            "zero-length append to diagnostic log",
        )
    }
    #[cfg(windows)]
    {
        if let Ok(info) = fs::symlink_metadata(path) {
            if info.file_type().is_symlink() || !info.file_type().is_file() {
                return Err(io::Error::other(format!(
                    "diagnostic target is not a regular file: {}",
                    path.display()
                )));
            }
        }
        let mut file = OpenOptions::new().create(true).append(true).open(path)?;
        let _ = crate::win32::lock_file_advisory_tail(&file, true, false);
        let res = file.write_all(payload);
        let _ = crate::win32::unlock_file_advisory_tail(&file);
        res
    }
}

/// Exact port of `lib.logging_pkg.log_retention.current_day_start`.
pub fn current_day_start(now: f64) -> i64 {
    let seconds = now.floor() as i64;
    let Some(civil) = crate::timing::local_civil(seconds) else {
        return 0;
    };
    crate::timing::local_epoch_seconds(civil.year, civil.month, civil.day, 0, 0, 0).unwrap_or(0)
}

fn numbered_backup_path(path: &Path, index: usize) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".{index}"));
    PathBuf::from(name)
}

fn metadata_mtime_secs(info: &fs::Metadata) -> i64 {
    #[cfg(unix)]
    {
        info.mtime()
    }
    #[cfg(not(unix))]
    {
        info.modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0)
    }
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
        if info.file_type().is_symlink()
            || !info.file_type().is_file()
            || metadata_mtime_secs(&info) < floor
        {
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

fn shift_numbered_backups(path: &Path, backups: usize, now: f64) -> io::Result<()> {
    let slots = numbered_backup_slots(path, backups, now);
    let oldest = numbered_backup_path(path, slots);
    if direct_regular_file(&oldest).is_some() {
        fs::remove_file(&oldest).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("remove oldest log backup {}: {error}", oldest.display()),
            )
        })?;
    }
    for index in (1..slots).rev() {
        let source = numbered_backup_path(path, index);
        let target = numbered_backup_path(path, index + 1);
        if direct_regular_file(&source).is_some() {
            fs::rename(&source, &target).map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!(
                        "rename log backup {} to {}: {error}",
                        source.display(),
                        target.display()
                    ),
                )
            })?;
        }
    }
    Ok(())
}

/// Exact port of `lib.logging_pkg.log_retention._bounded_complete_tail_range`.
#[cfg(unix)]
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
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(LOG_FILE_MODE);
        match options.open(&candidate) {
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
#[cfg(unix)]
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
    shift_numbered_backups(path, backups, now)?;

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

#[cfg(not(unix))]
pub fn copytruncate_if_oversize(
    path: &Path,
    max_bytes: u64,
    backup_count: usize,
    now: f64,
) -> io::Result<bool> {
    use std::io::{Read, Seek, SeekFrom};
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

    let mut source = OpenOptions::new().read(true).write(true).open(path)?;
    #[cfg(windows)]
    let _ = crate::win32::lock_file_advisory_tail(&source, true, false);
    let res = (|| -> io::Result<bool> {
        let size = source.metadata()?.len();
        if size <= ceiling {
            return Ok(false);
        }
        let start = size.saturating_sub(ceiling);
        source.seek(SeekFrom::Start(start))?;
        shift_numbered_backups(path, backups, now)?;
        let (mut temp_file, temp_path) = create_temp_rotation_file(directory, &file_name)?;
        let copy_res = (|| -> io::Result<()> {
            let mut remaining = size.saturating_sub(start);
            let mut buffer = vec![0u8; (remaining as usize).min(COPY_CHUNK_BYTES)];
            while remaining > 0 {
                let want = (remaining as usize).min(buffer.len());
                let read_len = source.read(&mut buffer[..want])?;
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
        if let Err(err) = copy_res {
            let _ = fs::remove_file(&temp_path);
            return Err(err);
        }
        let backup = numbered_backup_path(path, 1);
        if let Err(err) = fs::rename(&temp_path, &backup) {
            let _ = fs::remove_file(&temp_path);
            return Err(err);
        }
        source.set_len(0)?;
        source.sync_all()?;
        Ok(true)
    })();
    #[cfg(windows)]
    let _ = crate::win32::unlock_file_advisory_tail(&source);
    res
}

/// Ensure one managed stream is a private regular log and bounded by its
/// stream policy. `copytruncate` keeps prior generations and never truncates
/// evidence at spawn; returns whether a rotation happened.
pub fn maintain_stream_log(path: &Path, stream_name: &str) -> io::Result<bool> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        ensure_private_log_directory(parent)?;
    }
    ensure_private_log_file(path, true)?;
    copytruncate_if_oversize(
        path,
        stream_max_bytes(stream_name),
        stream_backup_count(stream_name),
        crate::timing::now(),
    )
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
        ("native_storage_host", "native-storage-host.log"),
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

#[cfg(all(test, unix))]
#[path = "log_retention_tests.rs"]
mod tests;
