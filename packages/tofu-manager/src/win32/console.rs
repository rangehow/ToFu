//! Win32 console control handlers and GUI-subsystem parent console attachment.

use super::process::{Bool, Handle};
use std::ffi::c_void;
use std::ptr::{null, null_mut};

pub const CTRL_C_EVENT: u32 = 0;
pub const CTRL_BREAK_EVENT: u32 = 1;
pub const CTRL_CLOSE_EVENT: u32 = 2;
pub const CTRL_LOGOFF_EVENT: u32 = 5;
pub const CTRL_SHUTDOWN_EVENT: u32 = 6;

const STD_INPUT_HANDLE: u32 = 0xFFFF_FFF6;
const STD_OUTPUT_HANDLE: u32 = 0xFFFF_FFF5;
const STD_ERROR_HANDLE: u32 = 0xFFFF_FFF4;
const ATTACH_PARENT_PROCESS: u32 = 0xFFFF_FFFF;
const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
const FILE_SHARE_READ: u32 = 0x0000_0001;
const FILE_SHARE_WRITE: u32 = 0x0000_0002;
const OPEN_EXISTING: u32 = 3;

#[link(name = "kernel32")]
extern "system" {
    fn SetConsoleCtrlHandler(handler: Option<extern "system" fn(u32) -> Bool>, add: Bool) -> Bool;
    fn GetStdHandle(std_handle: u32) -> Handle;
    fn SetStdHandle(std_handle: u32, handle: Handle) -> Bool;
    fn AttachConsole(process_id: u32) -> Bool;
    fn CreateFileW(
        file_name: *const u16,
        desired_access: u32,
        share_mode: u32,
        security_attributes: *const c_void,
        creation_disposition: u32,
        flags_and_attributes: u32,
        template_file: Handle,
    ) -> Handle;
}

pub(crate) fn valid_handle(handle: Handle) -> bool {
    !handle.is_null() && handle as isize != -1
}

fn open_console_device(name: &str) -> Option<Handle> {
    let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: `wide` is NUL-terminated and all other arguments are valid
    // constant flags for opening a console device.
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            null(),
            OPEN_EXISTING,
            0,
            null_mut(),
        )
    };
    valid_handle(handle).then_some(handle)
}

pub fn install_ctrl_handler(handler: extern "system" fn(u32) -> Bool) -> bool {
    // SAFETY: installs a valid `extern "system"` console control handler.
    unsafe { SetConsoleCtrlHandler(Some(handler), 1) != 0 }
}

/// Give a GUI-subsystem CLI invocation usable std handles when a parent
/// console exists (cmd.exe / PowerShell). Launched from Explorer or an
/// installer there is no parent console and no window is allocated.
pub fn ensure_console_handles() {
    let stdout = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
    let stderr = unsafe { GetStdHandle(STD_ERROR_HANDLE) };
    let stdin = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
    if valid_handle(stdout) && valid_handle(stderr) && valid_handle(stdin) {
        return;
    }
    // SAFETY: attaching to the parent process's console is a standard
    // console setup call; failure simply means there is no parent console.
    if unsafe { AttachConsole(ATTACH_PARENT_PROCESS) } != 0 {
        if !valid_handle(stdin) {
            if let Some(handle) = open_console_device("CONIN$") {
                unsafe {
                    SetStdHandle(STD_INPUT_HANDLE, handle);
                }
            }
        }
        if !valid_handle(stdout) {
            if let Some(handle) = open_console_device("CONOUT$") {
                unsafe {
                    SetStdHandle(STD_OUTPUT_HANDLE, handle);
                }
            }
        }
        if !valid_handle(stderr) {
            if let Some(handle) = open_console_device("CONOUT$") {
                unsafe {
                    SetStdHandle(STD_ERROR_HANDLE, handle);
                }
            }
        }
    }
    // Even without a console, redirected std handles remain usable.
}
