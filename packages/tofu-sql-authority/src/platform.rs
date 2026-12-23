//! OS platform boundary for `tofu-sql-authority`: file locking, process liveness,
//! parent supervision, volume capacity, file identity, OS CSPRNG, and UTC formatting.
//!
//! Unix paths preserve POSIX/Linux semantics identically; Windows paths implement
//! genuine Win32 behavior via minimal `extern "system"` bindings with no extra crates.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use std::time::Duration;

use serde_json::{json, Value};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VolumeSpace {
    pub available_bytes: u64,
    pub total_bytes: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PidProbe {
    Dead,
    Unknown,
    Alive,
}

// ── UTC timestamp formatting (platform-independent, zero-unsafe) ────────────

/// Convert Unix epoch seconds to `(year, month, day, hour, minute, second)` in UTC.
pub fn utc_ymdhms(unix_secs: i64) -> (i64, u32, u32, u32, u32, u32) {
    let days = unix_secs.div_euclid(86_400);
    let secs_of_day = unix_secs.rem_euclid(86_400) as u32;
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;

    // Howard Hinnant's proleptic Gregorian calendar algorithm.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };
    (year, month as u32, day as u32, hour, minute, second)
}

/// Format a `Duration` since `UNIX_EPOCH` as `(YYYYMMDDTHHMMSSZ, YYYY-MM-DDTHH:MM:SS.ffffff+00:00)`.
pub fn format_utc_timestamps(since_epoch: Duration) -> (String, String) {
    let (year, month, day, hour, minute, second) = utc_ymdhms(since_epoch.as_secs() as i64);
    let compact = format!("{year:04}{month:02}{day:02}T{hour:02}{minute:02}{second:02}Z");
    let iso = format!(
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{:06}+00:00",
        since_epoch.subsec_micros()
    );
    (compact, iso)
}

/// Format fractional Unix epoch seconds as `YYYY-MM-DDTHH:MM:SS.ffffff+00:00`.
pub fn format_utc_iso_from_secs_f64(seconds: f64) -> String {
    let whole = seconds as i64;
    let micros = (seconds.fract().max(0.0) * 1e6) as u32;
    let (year, month, day, hour, minute, second) = utc_ymdhms(whole);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{micros:06}+00:00")
}

// ── Shutdown signal / console control handling ──────────────────────────────

static SHUTDOWN_FLAG: AtomicPtr<AtomicBool> = AtomicPtr::new(std::ptr::null_mut());

#[cfg(unix)]
extern "C" fn unix_stop_handler(_signal: libc::c_int) {
    let ptr = SHUTDOWN_FLAG.load(Ordering::Acquire);
    if !ptr.is_null() {
        // SAFETY: pointer was registered from `&'static AtomicBool`.
        unsafe { (*ptr).store(true, Ordering::SeqCst) };
    }
}

#[cfg(windows)]
extern "system" fn windows_console_ctrl_handler(ctrl_type: u32) -> i32 {
    const CTRL_C_EVENT: u32 = 0;
    const CTRL_BREAK_EVENT: u32 = 1;
    const CTRL_CLOSE_EVENT: u32 = 2;
    const CTRL_SHUTDOWN_EVENT: u32 = 6;
    if matches!(ctrl_type, CTRL_C_EVENT | CTRL_BREAK_EVENT | CTRL_CLOSE_EVENT | CTRL_SHUTDOWN_EVENT) {
        let ptr = SHUTDOWN_FLAG.load(Ordering::Acquire);
        if !ptr.is_null() {
            // SAFETY: pointer was registered from `&'static AtomicBool`.
            unsafe { (*ptr).store(true, Ordering::SeqCst) };
        }
        1
    } else {
        0
    }
}

pub fn install_shutdown_handlers(stop: &'static AtomicBool) {
    SHUTDOWN_FLAG.store((stop as *const AtomicBool).cast_mut(), Ordering::Release);
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGTERM, unix_stop_handler as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, unix_stop_handler as *const () as libc::sighandler_t);
    }
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        extern "system" {
            fn SetConsoleCtrlHandler(handler: Option<extern "system" fn(u32) -> i32>, add: i32) -> i32;
        }
        // SAFETY: `windows_console_ctrl_handler` has the required Win32 signature.
        unsafe {
            SetConsoleCtrlHandler(Some(windows_console_ctrl_handler), 1);
        }
    }
}

// ── File locking ────────────────────────────────────────────────────────────

#[cfg(unix)]
pub fn lock_exclusive(file: &File) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    // SAFETY: `file` owns a valid file descriptor for the duration of the call.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(unix)]
pub fn try_lock_exclusive(file: &File) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    // SAFETY: `file` owns a valid file descriptor for the duration of the call.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(unix)]
pub fn unlock_file(file: &File) {
    use std::os::fd::AsRawFd;
    // SAFETY: `file` owns a valid file descriptor for the duration of the call.
    unsafe {
        libc::flock(file.as_raw_fd(), libc::LOCK_UN);
    }
}

#[cfg(windows)]
#[repr(C)]
struct WinOverlapped {
    internal: usize,
    internal_high: usize,
    offset: u32,
    offset_high: u32,
    h_event: *mut std::ffi::c_void,
}

#[cfg(windows)]
fn win_lock_file(file: &File, flags: u32) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    #[link(name = "kernel32")]
    extern "system" {
        fn LockFileEx(
            h_file: *mut std::ffi::c_void,
            dw_flags: u32,
            dw_reserved: u32,
            n_number_of_bytes_to_lock_low: u32,
            n_number_of_bytes_to_lock_high: u32,
            lp_overlapped: *mut WinOverlapped,
        ) -> i32;
    }
    let mut overlapped =
        WinOverlapped { internal: 0, internal_high: 0, offset: 0, offset_high: 0, h_event: std::ptr::null_mut() };
    // Match `fs2` / `std::fs::File::try_lock` whole-file range `(0, u64::MAX)`.
    // SAFETY: `file` owns a valid Win32 handle and `overlapped` is a zeroed stack struct.
    let ok = unsafe { LockFileEx(file.as_raw_handle(), flags, 0, u32::MAX, u32::MAX, &mut overlapped) };
    if ok != 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(windows)]
pub fn lock_exclusive(file: &File) -> io::Result<()> {
    const LOCKFILE_EXCLUSIVE_LOCK: u32 = 0x0000_0002;
    win_lock_file(file, LOCKFILE_EXCLUSIVE_LOCK)
}

#[cfg(windows)]
pub fn try_lock_exclusive(file: &File) -> io::Result<()> {
    const LOCKFILE_FAIL_IMMEDIATELY: u32 = 0x0000_0001;
    const LOCKFILE_EXCLUSIVE_LOCK: u32 = 0x0000_0002;
    win_lock_file(file, LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY)
}

#[cfg(windows)]
pub fn unlock_file(file: &File) {
    use std::os::windows::io::AsRawHandle;
    #[link(name = "kernel32")]
    extern "system" {
        fn UnlockFileEx(
            h_file: *mut std::ffi::c_void,
            dw_reserved: u32,
            n_number_of_bytes_to_unlock_low: u32,
            n_number_of_bytes_to_unlock_high: u32,
            lp_overlapped: *mut WinOverlapped,
        ) -> i32;
    }
    let mut overlapped =
        WinOverlapped { internal: 0, internal_high: 0, offset: 0, offset_high: 0, h_event: std::ptr::null_mut() };
    // SAFETY: `file` owns a valid Win32 handle and `overlapped` is a zeroed stack struct.
    unsafe {
        UnlockFileEx(file.as_raw_handle(), 0, u32::MAX, u32::MAX, &mut overlapped);
    }
}

// ── Volume capacity & classification ────────────────────────────────────────

#[cfg(unix)]
pub fn volume_space(path: &Path) -> io::Result<VolumeSpace> {
    use std::os::unix::ffi::OsStrExt;
    let cstr = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `cstr` is NUL-terminated and `stats` is a valid out-pointer.
    if unsafe { libc::statvfs(cstr.as_ptr(), stats.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `statvfs` returned 0 so `stats` is initialized.
    let stats = unsafe { stats.assume_init() };
    #[allow(clippy::unnecessary_cast)]
    let frsize = stats.f_frsize as u64;
    #[allow(clippy::unnecessary_cast)]
    let available_bytes = (stats.f_bavail as u64).saturating_mul(frsize);
    #[allow(clippy::unnecessary_cast)]
    let total_bytes = (stats.f_blocks as u64).saturating_mul(frsize);
    Ok(VolumeSpace { available_bytes, total_bytes })
}

#[cfg(windows)]
pub fn volume_space(path: &Path) -> io::Result<VolumeSpace> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    extern "system" {
        fn GetDiskFreeSpaceExW(
            lp_directory_name: *const u16,
            lp_free_bytes_available_to_caller: *mut u64,
            lp_total_number_of_bytes: *mut u64,
            lp_total_number_of_free_bytes: *mut u64,
        ) -> i32;
    }
    let target = if path.is_file() {
        path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."))
    } else {
        path
    };
    let wide: Vec<u16> = target.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let mut available = 0u64;
    let mut total = 0u64;
    let mut total_free = 0u64;
    // SAFETY: `wide` is NUL-terminated UTF-16 and all out pointers are valid stack locals.
    let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut available, &mut total, &mut total_free) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(VolumeSpace { available_bytes: available, total_bytes: total })
}

#[cfg(windows)]
pub fn windows_volume_info(path: &Path) -> Option<(String, String, &'static str)> {
    use std::os::windows::ffi::OsStrExt;
    const DRIVE_REMOTE: u32 = 4;
    const DRIVE_RAMDISK: u32 = 6;
    #[link(name = "kernel32")]
    extern "system" {
        fn GetVolumePathNameW(
            lpsz_file_name: *const u16,
            lpsz_volume_path_name: *mut u16,
            cch_buffer_length: u32,
        ) -> i32;
        fn GetDriveTypeW(lp_root_path_name: *const u16) -> u32;
        fn GetVolumeInformationW(
            lp_root_path_name: *const u16,
            lp_volume_name_buffer: *mut u16,
            n_volume_name_size: u32,
            lp_volume_serial_number: *mut u32,
            lp_maximum_component_length: *mut u32,
            lp_file_system_flags: *mut u32,
            lp_file_system_name_buffer: *mut u16,
            n_file_system_name_size: u32,
        ) -> i32;
    }
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let resolved_str = resolved.to_string_lossy();
    let query_path = resolved_str
        .strip_prefix(r"\\?\")
        .filter(|rest| rest.len() >= 2 && rest.as_bytes()[1] == b':')
        .unwrap_or(&resolved_str);
    let wide: Vec<u16> = std::ffi::OsStr::new(query_path).encode_wide().chain(std::iter::once(0)).collect();
    let mut root_buf = vec![0u16; wide.len().max(261)];
    // SAFETY: `wide` is NUL-terminated UTF-16 and `root_buf` has capacity `root_buf.len()`.
    if unsafe { GetVolumePathNameW(wide.as_ptr(), root_buf.as_mut_ptr(), root_buf.len() as u32) } == 0 {
        return None;
    }
    let root_len = root_buf.iter().position(|&c| c == 0).unwrap_or(root_buf.len());
    let mount_point = String::from_utf16_lossy(&root_buf[..root_len]);
    // SAFETY: `root_buf` is NUL-terminated UTF-16 written by `GetVolumePathNameW`.
    let drive_type = unsafe { GetDriveTypeW(root_buf.as_ptr()) };
    let mut fs_buf = [0u16; 64];
    // SAFETY: `root_buf` is NUL-terminated UTF-16 and `fs_buf` has capacity `fs_buf.len()`.
    let fs_ok = unsafe {
        GetVolumeInformationW(
            root_buf.as_ptr(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            fs_buf.as_mut_ptr(),
            fs_buf.len() as u32,
        )
    };
    let fs_name = if fs_ok != 0 {
        let len = fs_buf.iter().position(|&c| c == 0).unwrap_or(fs_buf.len());
        String::from_utf16_lossy(&fs_buf[..len]).to_ascii_lowercase()
    } else {
        String::new()
    };
    let storage_class = if drive_type == DRIVE_REMOTE {
        "network-filesystem"
    } else if drive_type == DRIVE_RAMDISK {
        "memory-filesystem"
    } else if fs_name == "refs" {
        "local-block"
    } else {
        crate::mount::classify(&fs_name)
    };
    let filesystem_type = if fs_name.is_empty() { "unknown".to_owned() } else { fs_name };
    Some((mount_point, filesystem_type, storage_class))
}

// ── Hostname & user identity ────────────────────────────────────────────────

#[cfg(unix)]
pub fn hostname() -> String {
    let mut buffer = [0u8; 256];
    // SAFETY: `buffer` is writable for `buffer.len()` bytes.
    let status = unsafe { libc::gethostname(buffer.as_mut_ptr().cast::<libc::c_char>(), buffer.len()) };
    if status != 0 {
        return String::new();
    }
    let length = buffer.iter().position(|byte| *byte == 0).unwrap_or(buffer.len());
    String::from_utf8_lossy(&buffer[..length]).into_owned()
}

#[cfg(windows)]
pub fn hostname() -> String {
    if let Ok(name) = std::env::var("COMPUTERNAME") {
        let trimmed = name.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetComputerNameW(lp_buffer: *mut u16, n_size: *mut u32) -> i32;
    }
    let mut buf = [0u16; 256];
    let mut len = buf.len() as u32;
    // SAFETY: `buf` is writable for `len` UTF-16 code units.
    if unsafe { GetComputerNameW(buf.as_mut_ptr(), &mut len) } != 0 {
        String::from_utf16_lossy(&buf[..len as usize])
    } else {
        String::new()
    }
}

#[cfg(unix)]
pub fn current_user_tag() -> String {
    // SAFETY: `getuid()` has no preconditions.
    unsafe { libc::getuid() }.to_string()
}

#[cfg(windows)]
pub fn current_user_tag() -> String {
    let raw = std::env::var("USERNAME").unwrap_or_default();
    let clean: String = raw.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')).collect();
    if clean.is_empty() {
        "user".to_owned()
    } else {
        clean
    }
}

// ── Process liveness & parent supervision ───────────────────────────────────

#[cfg(unix)]
pub fn pid_is_alive(pid: u32) -> bool {
    if pid == 0 || pid > i32::MAX as u32 {
        return false;
    }
    if pid == std::process::id() {
        return true;
    }
    // SAFETY: `kill(pid, 0)` probes liveness without sending a signal.
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM) }
}

#[cfg(windows)]
pub fn pid_is_alive(pid: u32) -> bool {
    match probe_pid_liveness_u32(pid) {
        PidProbe::Alive => true,
        PidProbe::Dead => false,
        PidProbe::Unknown => true,
    }
}

#[cfg(unix)]
pub fn pid_signalable_alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    // SAFETY: `kill(pid, 0)` probes liveness without sending a signal.
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
}

#[cfg(windows)]
pub fn pid_signalable_alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    pid_is_alive(pid as u32)
}

#[cfg(windows)]
fn probe_pid_liveness_u32(pid: u32) -> PidProbe {
    if pid == 0 {
        return PidProbe::Dead;
    }
    if pid == std::process::id() {
        return PidProbe::Alive;
    }
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const STILL_ACTIVE: u32 = 259;
    const ERROR_ACCESS_DENIED: i32 = 5;
    const ERROR_INVALID_PARAMETER: i32 = 87;
    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(dw_desired_access: u32, b_inherit_handle: i32, dw_process_id: u32) -> *mut std::ffi::c_void;
        fn GetExitCodeProcess(h_process: *mut std::ffi::c_void, lp_exit_code: *mut u32) -> i32;
        fn CloseHandle(h_object: *mut std::ffi::c_void) -> i32;
    }
    // SAFETY: `OpenProcess` returns NULL or an owned process handle closed below.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return match io::Error::last_os_error().raw_os_error() {
            Some(ERROR_INVALID_PARAMETER) => PidProbe::Dead,
            Some(ERROR_ACCESS_DENIED) => PidProbe::Alive,
            _ => PidProbe::Unknown,
        };
    }
    let mut exit_code: u32 = 0;
    // SAFETY: `handle` is valid and `exit_code` is writable.
    let ok = unsafe { GetExitCodeProcess(handle, &mut exit_code) };
    // SAFETY: `handle` was opened by `OpenProcess` above and is closed once.
    unsafe { CloseHandle(handle) };
    if ok == 0 {
        PidProbe::Unknown
    } else if exit_code == STILL_ACTIVE {
        PidProbe::Alive
    } else {
        PidProbe::Dead
    }
}

#[cfg(windows)]
pub fn probe_pid_liveness(pid: i32) -> PidProbe {
    if pid <= 0 {
        return PidProbe::Dead;
    }
    probe_pid_liveness_u32(pid as u32)
}

#[cfg(unix)]
pub fn parent_process_alive(expected_parent_pid: i32) -> bool {
    // SAFETY: `getppid()` has no preconditions.
    unsafe { libc::getppid() == expected_parent_pid }
}

#[cfg(windows)]
pub fn parent_process_alive(expected_parent_pid: i32) -> bool {
    expected_parent_pid > 0 && pid_is_alive(expected_parent_pid as u32)
}

#[cfg(unix)]
pub fn wait_for_parent_exit(expected_parent_pid: i32) {
    loop {
        if !parent_process_alive(expected_parent_pid) {
            return;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

#[cfg(windows)]
pub fn wait_for_parent_exit(expected_parent_pid: i32) {
    if expected_parent_pid <= 0 {
        return;
    }
    const SYNCHRONIZE: u32 = 0x0010_0000;
    const INFINITE: u32 = 0xFFFF_FFFF;
    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(dw_desired_access: u32, b_inherit_handle: i32, dw_process_id: u32) -> *mut std::ffi::c_void;
        fn WaitForSingleObject(h_handle: *mut std::ffi::c_void, dw_milliseconds: u32) -> u32;
        fn CloseHandle(h_object: *mut std::ffi::c_void) -> i32;
    }
    // SAFETY: `OpenProcess` returns NULL or an owned process handle closed below.
    let handle = unsafe { OpenProcess(SYNCHRONIZE, 0, expected_parent_pid as u32) };
    if !handle.is_null() {
        // SAFETY: `handle` is valid and `CloseHandle` runs once after wait returns.
        unsafe {
            WaitForSingleObject(handle, INFINITE);
            CloseHandle(handle);
        }
        return;
    }
    loop {
        if !parent_process_alive(expected_parent_pid) {
            return;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

// ── Directory sync, fadvise, OS CSPRNG ──────────────────────────────────────

#[cfg(unix)]
pub fn sync_directory(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()
}

#[cfg(windows)]
pub fn sync_directory(path: &Path) -> io::Result<()> {
    // Windows forbids FlushFileBuffers on non-privileged directory handles; NTFS
    // journals directory metadata updates on file flush and rename. Still verify
    // that the directory exists and is accessible.
    let meta = fs::metadata(path)?;
    if !meta.is_dir() {
        return Err(io::Error::new(io::ErrorKind::NotADirectory, "not a directory"));
    }
    Ok(())
}

pub fn advise_dontneed(file: &File) {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: `file` owns a valid file descriptor for the duration of the call.
        unsafe {
            libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED);
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = file;
    }
}

#[cfg(unix)]
pub fn fill_os_random(buf: &mut [u8]) -> io::Result<()> {
    use std::io::Read;
    File::open("/dev/urandom")?.read_exact(buf)
}

#[cfg(windows)]
pub fn fill_os_random(buf: &mut [u8]) -> io::Result<()> {
    const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 0x0000_0002;
    #[link(name = "bcrypt")]
    extern "system" {
        fn BCryptGenRandom(
            h_algorithm: *mut std::ffi::c_void,
            pb_buffer: *mut u8,
            cb_buffer: u32,
            dw_flags: u32,
        ) -> i32;
    }
    for chunk in buf.chunks_mut(u32::MAX as usize) {
        // SAFETY: `chunk` is a valid mutable byte slice of length `<= u32::MAX`.
        let status = unsafe {
            BCryptGenRandom(
                std::ptr::null_mut(),
                chunk.as_mut_ptr(),
                chunk.len() as u32,
                BCRYPT_USE_SYSTEM_PREFERRED_RNG,
            )
        };
        if status != 0 {
            return Err(io::Error::other(format!("BCryptGenRandom failed: NTSTATUS 0x{:08x}", status as u32)));
        }
    }
    Ok(())
}

// ── File metadata, identity, permissions, hardlink errors ───────────────────

#[cfg(unix)]
pub fn allocated_bytes(meta: &fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    let blocks = meta.blocks() * 512;
    if blocks > 0 {
        blocks
    } else {
        meta.len()
    }
}

#[cfg(not(unix))]
pub fn allocated_bytes(meta: &fs::Metadata) -> u64 {
    meta.len()
}

#[cfg(unix)]
pub fn mtime_secs_nanos(meta: &fs::Metadata) -> (i64, i64) {
    use std::os::unix::fs::MetadataExt;
    (meta.mtime(), meta.mtime_nsec())
}

#[cfg(not(unix))]
pub fn mtime_secs_nanos(meta: &fs::Metadata) -> (i64, i64) {
    use std::time::UNIX_EPOCH;
    match meta.modified() {
        Ok(time) => match time.duration_since(UNIX_EPOCH) {
            Ok(d) => (d.as_secs() as i64, d.subsec_nanos() as i64),
            Err(err) => {
                let d = err.duration();
                let secs = d.as_secs() as i64;
                let nanos = d.subsec_nanos() as i64;
                if nanos == 0 {
                    (-secs, 0)
                } else {
                    (-secs - 1, 1_000_000_000 - nanos)
                }
            }
        },
        Err(_) => (0, 0),
    }
}

pub fn mtime_secs_f64(meta: &fs::Metadata) -> f64 {
    let (secs, nanos) = mtime_secs_nanos(meta);
    secs as f64 + nanos as f64 / 1e9
}

#[cfg(windows)]
#[repr(C)]
struct WinFileTime {
    low: u32,
    high: u32,
}

#[cfg(windows)]
#[repr(C)]
struct WinByHandleFileInformation {
    file_attributes: u32,
    creation_time: WinFileTime,
    last_access_time: WinFileTime,
    last_write_time: WinFileTime,
    volume_serial_number: u32,
    file_size_high: u32,
    file_size_low: u32,
    number_of_links: u32,
    file_index_high: u32,
    file_index_low: u32,
}

#[cfg(windows)]
fn win_handle_file_info(handle: *mut std::ffi::c_void) -> io::Result<WinByHandleFileInformation> {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetFileInformationByHandle(
            h_file: *mut std::ffi::c_void,
            lp_file_information: *mut WinByHandleFileInformation,
        ) -> i32;
    }
    let mut info = std::mem::MaybeUninit::<WinByHandleFileInformation>::zeroed();
    // SAFETY: `handle` is valid and `info` is a properly aligned out-pointer.
    if unsafe { GetFileInformationByHandle(handle, info.as_mut_ptr()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `GetFileInformationByHandle` succeeded and initialized `info`.
    Ok(unsafe { info.assume_init() })
}

#[cfg(windows)]
fn win_path_file_info(path: &Path, follow_symlinks: bool) -> io::Result<WinByHandleFileInformation> {
    use std::os::windows::ffi::OsStrExt;
    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;
    const FILE_SHARE_DELETE: u32 = 0x0000_0004;
    const OPEN_EXISTING: u32 = 3;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const INVALID_HANDLE_VALUE: *mut std::ffi::c_void = (-1isize) as *mut std::ffi::c_void;
    #[link(name = "kernel32")]
    extern "system" {
        fn CreateFileW(
            lp_file_name: *const u16,
            dw_desired_access: u32,
            dw_share_mode: u32,
            lp_security_attributes: *mut std::ffi::c_void,
            dw_creation_disposition: u32,
            dw_flags_and_attributes: u32,
            h_template_file: *mut std::ffi::c_void,
        ) -> *mut std::ffi::c_void;
        fn CloseHandle(h_object: *mut std::ffi::c_void) -> i32;
    }
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let flags = if follow_symlinks {
        FILE_FLAG_BACKUP_SEMANTICS
    } else {
        FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT
    };
    // SAFETY: `wide` is NUL-terminated UTF-16; returned handle is checked and closed below.
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null_mut(),
            OPEN_EXISTING,
            flags,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE || handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    let result = win_handle_file_info(handle);
    // SAFETY: `handle` is valid and closed once.
    unsafe { CloseHandle(handle) };
    result
}

#[cfg(unix)]
pub fn file_identity(path: &Path) -> io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let meta = fs::metadata(path)?;
    Ok((meta.dev(), meta.ino()))
}

#[cfg(windows)]
pub fn file_identity(path: &Path) -> io::Result<(u64, u64)> {
    let info = win_path_file_info(path, true)?;
    let index = ((info.file_index_high as u64) << 32) | (info.file_index_low as u64);
    Ok((info.volume_serial_number as u64, index))
}

#[cfg(unix)]
pub fn symlink_file_identity(path: &Path) -> io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let meta = fs::symlink_metadata(path)?;
    Ok((meta.dev(), meta.ino()))
}

#[cfg(windows)]
pub fn symlink_file_identity(path: &Path) -> io::Result<(u64, u64)> {
    let info = win_path_file_info(path, false)?;
    let index = ((info.file_index_high as u64) << 32) | (info.file_index_low as u64);
    Ok((info.volume_serial_number as u64, index))
}

#[cfg(unix)]
pub fn file_identity_from_file(file: &File) -> io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let meta = file.metadata()?;
    Ok((meta.dev(), meta.ino()))
}

#[cfg(windows)]
pub fn file_identity_from_file(file: &File) -> io::Result<(u64, u64)> {
    use std::os::windows::io::AsRawHandle;
    let info = win_handle_file_info(file.as_raw_handle())?;
    let index = ((info.file_index_high as u64) << 32) | (info.file_index_low as u64);
    Ok((info.volume_serial_number as u64, index))
}

pub fn same_volume(a: &Path, b: &Path) -> bool {
    match (file_identity(a), file_identity(b)) {
        (Ok((dev_a, _)), Ok((dev_b, _))) => dev_a == dev_b,
        _ => true,
    }
}

#[cfg(unix)]
pub fn hard_link_count(_path: &Path, meta: &fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    meta.nlink().max(1)
}

#[cfg(windows)]
pub fn hard_link_count(path: &Path, _meta: &fs::Metadata) -> u64 {
    win_path_file_info(path, false).map(|info| u64::from(info.number_of_links.max(1))).unwrap_or(1)
}

pub fn set_open_mode(opts: &mut OpenOptions, mode: u32) -> &mut OpenOptions {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(mode);
    }
    #[cfg(not(unix))]
    {
        let _ = mode;
    }
    opts
}

pub fn set_open_nofollow(opts: &mut OpenOptions, nonblock: bool) -> &mut OpenOptions {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let flags = if nonblock {
            libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC
        } else {
            libc::O_NOFOLLOW | libc::O_CLOEXEC
        };
        opts.custom_flags(flags);
    }
    #[cfg(not(unix))]
    {
        let _ = nonblock;
    }
    opts
}

pub fn set_file_mode(file: &File, mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(mode))
    }
    #[cfg(not(unix))]
    {
        let _ = (file, mode);
        Ok(())
    }
}

pub fn set_path_mode(path: &Path, mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
        Ok(())
    }
}

#[cfg(unix)]
pub fn hard_link_fallback_allowed(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(libc::EXDEV | libc::EPERM | libc::EOPNOTSUPP))
}

#[cfg(windows)]
pub fn hard_link_fallback_allowed(error: &io::Error) -> bool {
    const ERROR_INVALID_FUNCTION: i32 = 1;
    const ERROR_ACCESS_DENIED: i32 = 5;
    const ERROR_NOT_SAME_DEVICE: i32 = 17;
    const ERROR_NOT_SUPPORTED: i32 = 50;
    matches!(
        error.raw_os_error(),
        Some(ERROR_INVALID_FUNCTION | ERROR_ACCESS_DENIED | ERROR_NOT_SAME_DEVICE | ERROR_NOT_SUPPORTED)
    )
}

#[cfg(unix)]
pub fn is_cross_device_error(error: &io::Error) -> bool {
    error.raw_os_error() == Some(libc::EXDEV)
}

#[cfg(windows)]
pub fn is_cross_device_error(error: &io::Error) -> bool {
    const ERROR_NOT_SAME_DEVICE: i32 = 17;
    error.raw_os_error() == Some(ERROR_NOT_SAME_DEVICE)
}

/// Encode a path as a SQLite `file:...` URI with `immutable=1`.
pub fn sqlite_immutable_uri(path: &Path) -> String {
    let raw = path.to_string_lossy();
    #[cfg(windows)]
    {
        let stripped =
            raw.strip_prefix(r"\\?\").filter(|rest| rest.len() >= 2 && rest.as_bytes()[1] == b':').unwrap_or(&raw);
        let slash = stripped.replace('\\', "/");
        let escaped = slash.replace('%', "%25").replace('?', "%3f").replace('#', "%23");
        if escaped.as_bytes().get(1) == Some(&b':') {
            format!("file:///{escaped}?immutable=1")
        } else {
            format!("file:{escaped}?immutable=1")
        }
    }
    #[cfg(not(windows))]
    {
        format!("file:{}?immutable=1", raw.replace('%', "%25").replace('?', "%3f").replace('#', "%23"))
    }
}

// ── Process metrics ─────────────────────────────────────────────────────────

#[cfg(unix)]
pub fn process_metrics() -> Value {
    // SAFETY: `sysconf(_SC_PAGESIZE)` has no preconditions.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(1) as u64;
    let rss = fs::read_to_string("/proc/self/statm")
        .ok()
        .and_then(|text| text.split_whitespace().nth(1).and_then(|pages| pages.parse::<u64>().ok()))
        .unwrap_or(0)
        * page;
    let handles = fs::read_dir("/proc/self/fd").map(|entries| entries.count()).unwrap_or(0);
    let threads = fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|text| {
            text.lines().find_map(|line| line.strip_prefix("Threads:").and_then(|n| n.trim().parse::<u64>().ok()))
        })
        .unwrap_or(0);
    json!({"rss_bytes": rss, "open_fds_or_handles": handles, "threads": threads})
}

#[cfg(windows)]
pub fn process_metrics() -> Value {
    #[repr(C)]
    struct ProcessMemoryCounters {
        cb: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool_usage: usize,
        quota_paged_pool_usage: usize,
        quota_peak_non_paged_pool_usage: usize,
        quota_non_paged_pool_usage: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> *mut std::ffi::c_void;
        fn K32GetProcessMemoryInfo(
            process: *mut std::ffi::c_void,
            ppsmem_counters: *mut ProcessMemoryCounters,
            cb: u32,
        ) -> i32;
        fn GetProcessHandleCount(h_process: *mut std::ffi::c_void, pdw_handle_count: *mut u32) -> i32;
    }
    // SAFETY: `GetCurrentProcess()` returns a pseudo-handle valid for the current process.
    let current = unsafe { GetCurrentProcess() };
    let mut mem = ProcessMemoryCounters {
        cb: std::mem::size_of::<ProcessMemoryCounters>() as u32,
        page_fault_count: 0,
        peak_working_set_size: 0,
        working_set_size: 0,
        quota_peak_paged_pool_usage: 0,
        quota_paged_pool_usage: 0,
        quota_peak_non_paged_pool_usage: 0,
        quota_non_paged_pool_usage: 0,
        pagefile_usage: 0,
        peak_pagefile_usage: 0,
    };
    // SAFETY: `mem` is an initialized out-buffer of size `mem.cb`.
    let rss = if unsafe { K32GetProcessMemoryInfo(current, &mut mem, mem.cb) } != 0 {
        mem.working_set_size as u64
    } else {
        0
    };
    let mut handles = 0u32;
    // SAFETY: `handles` is a valid out-pointer.
    let open_handles = if unsafe { GetProcessHandleCount(current, &mut handles) } != 0 { handles as usize } else { 0 };
    json!({"rss_bytes": rss, "open_fds_or_handles": open_handles, "threads": 0u64})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_calendar_matches_known_dates_and_leap_years() {
        assert_eq!(utc_ymdhms(0), (1970, 1, 1, 0, 0, 0));
        assert_eq!(utc_ymdhms(951_782_400), (2000, 2, 29, 0, 0, 0));
        assert_eq!(utc_ymdhms(1_709_164_800), (2024, 2, 29, 0, 0, 0));
        assert_eq!(utc_ymdhms(1_709_251_199), (2024, 2, 29, 23, 59, 59));
        assert_eq!(utc_ymdhms(1_709_251_200), (2024, 3, 1, 0, 0, 0));
        let (compact, iso) = format_utc_timestamps(Duration::new(1_709_164_805, 123_456_000));
        assert_eq!(compact, "20240229T000005Z");
        assert_eq!(iso, "2024-02-29T00:00:05.123456+00:00");
        assert_eq!(format_utc_iso_from_secs_f64(1_709_164_805.25), "2024-02-29T00:00:05.250000+00:00");
    }

    #[test]
    fn current_process_is_alive_and_zero_is_not() {
        assert!(pid_is_alive(std::process::id()));
        assert!(!pid_is_alive(0));
    }

    #[test]
    fn os_random_and_volume_space_succeed() {
        let mut buf = [0u8; 32];
        fill_os_random(&mut buf).unwrap();
        assert!(buf.iter().any(|&b| b != 0));
        let dir = tempfile::tempdir().unwrap();
        let space = volume_space(dir.path()).unwrap();
        assert!(space.total_bytes > 0);
    }
}
