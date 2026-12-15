//! Minimal Win32 `kernel32` bindings for Windows process identity and console
//! shutdown handling inside `tofu-core-rs`.
//!
//! Kept self-contained behind `#[cfg(windows)]` so `scratch`, `serve`,
//! `signals_and_leases`, and `response_documents` share one audited Win32 FFI
//! surface without pulling extra crate dependencies.

use std::ffi::c_void;
use std::io;

pub type Handle = *mut c_void;
pub type Bool = i32;

const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
const STILL_ACTIVE: u32 = 259;
const ERROR_ACCESS_DENIED: i32 = 5;

pub const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
pub const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

pub const CTRL_C_EVENT: u32 = 0;
pub const CTRL_BREAK_EVENT: u32 = 1;
pub const CTRL_CLOSE_EVENT: u32 = 2;
pub const CTRL_LOGOFF_EVENT: u32 = 5;
pub const CTRL_SHUTDOWN_EVENT: u32 = 6;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct FileTime {
    low: u32,
    high: u32,
}

impl FileTime {
    fn as_u64(self) -> u64 {
        ((self.high as u64) << 32) | (self.low as u64)
    }
}

#[link(name = "kernel32")]
extern "system" {
    fn OpenProcess(desired_access: u32, inherit_handle: Bool, process_id: u32) -> Handle;
    fn GetExitCodeProcess(process: Handle, exit_code: *mut u32) -> Bool;
    fn GetProcessTimes(
        process: Handle,
        creation_time: *mut FileTime,
        exit_time: *mut FileTime,
        kernel_time: *mut FileTime,
        user_time: *mut FileTime,
    ) -> Bool;
    fn CloseHandle(handle: Handle) -> Bool;
    fn SetConsoleCtrlHandler(handler: Option<extern "system" fn(u32) -> Bool>, add: Bool) -> Bool;
}

/// True when `pid` refers to a currently running Windows process.
pub fn pid_is_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    // SAFETY: queries process exit code via a limited-information handle.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return io::Error::last_os_error().raw_os_error() == Some(ERROR_ACCESS_DENIED);
    }
    let mut exit_code: u32 = 0;
    let ok = unsafe { GetExitCodeProcess(handle, &mut exit_code) };
    unsafe {
        CloseHandle(handle);
    }
    ok != 0 && exit_code == STILL_ACTIVE
}

/// Kernel creation timestamp (`FILETIME` 100ns ticks) for `pid`, matching
/// `tofu-manager`'s `win32::process_start_ticks` so `--manager-start` and
/// `processStartTime` share identical units across both binaries.
pub fn process_start_ticks(pid: u32) -> Option<u64> {
    if pid == 0 {
        return None;
    }
    // SAFETY: opens process with limited query rights and closes the handle before returning.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return None;
    }
    let mut creation = FileTime::default();
    let mut exit = FileTime::default();
    let mut kernel = FileTime::default();
    let mut user = FileTime::default();
    let ok = unsafe { GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user) };
    unsafe {
        CloseHandle(handle);
    }
    if ok == 0 {
        return None;
    }
    let ticks = creation.as_u64();
    (ticks > 0).then_some(ticks)
}

pub fn install_ctrl_handler(handler: extern "system" fn(u32) -> Bool) -> bool {
    // SAFETY: registers a valid `extern "system"` console control handler.
    unsafe { SetConsoleCtrlHandler(Some(handler), 1) != 0 }
}

pub fn remove_ctrl_handler(handler: extern "system" fn(u32) -> Bool) -> bool {
    // SAFETY: unregisters a previously installed `extern "system"` handler.
    unsafe { SetConsoleCtrlHandler(Some(handler), 0) != 0 }
}
