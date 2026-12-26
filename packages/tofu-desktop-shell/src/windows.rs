//! Windows-only Win32 desktop shell FFI (`user32`, `gdi32`, `dwmapi`, `shell32`,
//! `advapi32`, `kernel32`).
//!
//! Kept strictly under `#[cfg(windows)]` inside `tofu-desktop-shell` so all
//! Windows windowing, DWM framing, icon, AppUserModelID, HKCU URL-protocol
//! registration, `ShellExecuteW`, `MessageBoxW`, and locale logic lives in one
//! small, isolated file that Windows contributors can iterate on without
//! touching `tofu-manager` or `tofu-cli`.

use crate::geometry::{work_area_from_rect_and_dpi, WorkArea};
use crate::window::{rgb_to_win32_colorref, WindowFrameStyle};
use std::ffi::c_void;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use tofu_bytes_util::path_norm::normalize_windows_verbatim;

type Handle = *mut c_void;
type Bool = i32;

const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
const STILL_ACTIVE: u32 = 259;
const ERROR_ACCESS_DENIED: i32 = 5;

const MB_OK: u32 = 0x0000_0000;
const MB_ICONERROR: u32 = 0x0000_0010;
const MB_SETFOREGROUND: u32 = 0x0001_0000;
const SW_SHOWNORMAL: i32 = 1;

const SPI_GETWORKAREA: u32 = 0x0030;
const LOGPIXELSX: i32 = 88;
const GW_OWNER: u32 = 4;
const WM_SETICON: u32 = 0x0080;
const ICON_SMALL: usize = 0;
const ICON_BIG: usize = 1;
const IMAGE_ICON: u32 = 1;
const LR_LOADFROMFILE: u32 = 0x0000_0010;

const DWMWA_USE_IMMERSIVE_DARK_MODE: u32 = 20;
const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;
const DWMWA_BORDER_COLOR: u32 = 34;
const DWMWA_CAPTION_COLOR: u32 = 35;
const DWMWA_TEXT_COLOR: u32 = 36;
const DWMWCP_ROUND: u32 = 2;

const HKEY_CURRENT_USER: isize = -2147483647_isize; // 0x80000001
const KEY_SET_VALUE: u32 = 0x0002;
const KEY_CREATE_SUB_KEY: u32 = 0x0004;
const REG_SZ: u32 = 1;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Rect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

#[link(name = "kernel32")]
extern "system" {
    fn OpenProcess(desired_access: u32, inherit_handle: Bool, process_id: u32) -> Handle;
    fn GetExitCodeProcess(process: Handle, exit_code: *mut u32) -> Bool;
    fn CloseHandle(handle: Handle) -> Bool;
    fn GetUserDefaultLocaleName(locale_name: *mut u16, count: i32) -> i32;
}

#[link(name = "user32")]
extern "system" {
    fn MessageBoxW(hwnd: Handle, text: *const u16, caption: *const u16, utype: u32) -> i32;
    fn SystemParametersInfoW(
        ui_action: u32,
        ui_param: u32,
        pv_param: *mut c_void,
        f_win_ini: u32,
    ) -> Bool;
    fn GetDC(hwnd: Handle) -> Handle;
    fn ReleaseDC(hwnd: Handle, hdc: Handle) -> i32;
    fn EnumWindows(callback: extern "system" fn(Handle, isize) -> Bool, lparam: isize) -> Bool;
    fn GetWindowThreadProcessId(hwnd: Handle, process_id: *mut u32) -> u32;
    fn IsWindowVisible(hwnd: Handle) -> Bool;
    fn GetWindow(hwnd: Handle, cmd: u32) -> Handle;
    fn GetWindowRect(hwnd: Handle, rect: *mut Rect) -> Bool;
    fn LoadImageW(
        hinst: Handle,
        name: *const u16,
        image_type: u32,
        cx: i32,
        cy: i32,
        load_flags: u32,
    ) -> Handle;
    fn SendMessageW(hwnd: Handle, msg: u32, wparam: usize, lparam: isize) -> isize;
}

#[link(name = "gdi32")]
extern "system" {
    fn GetDeviceCaps(hdc: Handle, index: i32) -> i32;
}

#[link(name = "dwmapi")]
extern "system" {
    fn DwmSetWindowAttribute(
        hwnd: Handle,
        dw_attribute: u32,
        pv_attribute: *const c_void,
        cb_attribute: u32,
    ) -> i32;
}

#[link(name = "shell32")]
extern "system" {
    fn ShellExecuteW(
        hwnd: Handle,
        operation: *const u16,
        file: *const u16,
        parameters: *const u16,
        directory: *const u16,
        show_cmd: i32,
    ) -> isize;
    fn SetCurrentProcessExplicitAppUserModelID(app_id: *const u16) -> i32;
}

#[link(name = "advapi32")]
extern "system" {
    fn RegCreateKeyExW(
        hkey: isize,
        subkey: *const u16,
        reserved: u32,
        class: *const u16,
        options: u32,
        sam_desired: u32,
        security_attributes: *const c_void,
        result: *mut isize,
        disposition: *mut u32,
    ) -> i32;
    fn RegSetValueExW(
        hkey: isize,
        value_name: *const u16,
        reserved: u32,
        value_type: u32,
        data: *const u8,
        cb_data: u32,
    ) -> i32;
    fn RegCloseKey(hkey: isize) -> i32;
}

pub fn wide_nul(text: &str) -> Vec<u16> {
    text.chars()
        .map(|ch| if ch == '\0' { ' ' } else { ch })
        .collect::<String>()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect()
}

fn pid_is_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    // SAFETY: queries process exit code via limited-information handle.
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

/// Active Windows user locale tag (e.g. `zh-CN`, `en-US`).
pub fn user_locale_name() -> Option<String> {
    let mut buffer = [0u16; 85];
    // SAFETY: `buffer` is valid writable memory of length 85 UTF-16 units.
    let written = unsafe { GetUserDefaultLocaleName(buffer.as_mut_ptr(), buffer.len() as i32) };
    (written > 1).then(|| String::from_utf16_lossy(&buffer[..written as usize - 1]))
}

/// Open a local file or directory path via `ShellExecuteW("open", path)`
/// without flashing a console window.
pub fn open_path_native(path: &Path) -> io::Result<()> {
    let op_w = wide_nul("open");
    let path_w: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: `op_w` and `path_w` are NUL-terminated UTF-16 strings.
    let code = unsafe {
        ShellExecuteW(
            null_mut(),
            op_w.as_ptr(),
            path_w.as_ptr(),
            null(),
            null(),
            SW_SHOWNORMAL,
        )
    };
    if code > 32 {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "ShellExecuteW failed to open {} (code {code})",
            path.display()
        )))
    }
}

/// Display a native Win32 modal error dialog so a GUI-subsystem launcher
/// (`Tofu.exe`) never exits silently with zero feedback when startup fails.
pub fn show_error_dialog(title: &str, message: &str) {
    let title_w = wide_nul(title);
    let message_w = wide_nul(message);
    // SAFETY: both buffers are NUL-terminated UTF-16 strings alive for the
    // duration of the blocking `MessageBoxW` call.
    unsafe {
        MessageBoxW(
            null_mut(),
            message_w.as_ptr(),
            title_w.as_ptr(),
            MB_OK | MB_ICONERROR | MB_SETFOREGROUND,
        );
    }
}

/// Open an `http://` or `https://` URL in the user's default browser via
/// `ShellExecuteW`, avoiding `rundll32.exe` subprocesses.
pub fn open_url_native(url: &str) -> io::Result<()> {
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing to open non-HTTP(S) URL",
        ));
    }
    let op_w = wide_nul("open");
    let url_w = wide_nul(url);
    // SAFETY: `op_w` and `url_w` are NUL-terminated UTF-16 strings.
    // Per Win32 docs, `ShellExecuteW` returns an HINSTANCE > 32 on success.
    let code = unsafe {
        ShellExecuteW(
            null_mut(),
            op_w.as_ptr(),
            url_w.as_ptr(),
            null(),
            null(),
            SW_SHOWNORMAL,
        )
    };
    if code > 32 {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "ShellExecuteW failed to open URL (code {code})"
        )))
    }
}

fn reg_set_sz(subkey: &str, name: Option<&str>, value: &str) -> io::Result<()> {
    let subkey_w = wide_nul(subkey);
    let mut hkey: isize = 0;
    // SAFETY: `subkey_w` is NUL-terminated UTF-16; `hkey` receives the opened handle.
    let status = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            subkey_w.as_ptr(),
            0,
            null(),
            0,
            KEY_SET_VALUE | KEY_CREATE_SUB_KEY,
            null(),
            &mut hkey,
            null_mut(),
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status));
    }
    let name_w = name.map(wide_nul);
    let value_w = wide_nul(value);
    let byte_len = u32::try_from(value_w.len() * std::mem::size_of::<u16>())
        .map_err(|_| io::Error::other("registry string too large"))?;
    // SAFETY: `hkey` is an open registry key handle; `value_w` is valid for `byte_len` bytes.
    let set_status = unsafe {
        RegSetValueExW(
            hkey,
            name_w.as_ref().map_or(null(), |w| w.as_ptr()),
            0,
            REG_SZ,
            value_w.as_ptr().cast::<u8>(),
            byte_len,
        )
    };
    unsafe {
        RegCloseKey(hkey);
    }
    if set_status != 0 {
        return Err(io::Error::from_raw_os_error(set_status));
    }
    Ok(())
}

/// Idempotently register a per-user custom URL protocol handler
/// (`HKCU\Software\Classes\<scheme>`) pointing to `exe_path` without
/// requiring Administrator privileges or spawning external tools.
pub fn register_url_protocol_hkcu(scheme: &str, exe_path: &Path) -> io::Result<()> {
    let clean = scheme.trim().to_ascii_lowercase();
    if clean.is_empty()
        || !clean.chars().all(|c| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || c == '+' || c == '-' || c == '.'
        })
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid URL protocol scheme",
        ));
    }
    let exe_norm = normalize_windows_verbatim(exe_path.to_path_buf());
    let exe_str = exe_norm.to_string_lossy();
    let root_key = format!(r"Software\Classes\{clean}");
    reg_set_sz(&root_key, None, "URL:Tofu Protocol")?;
    reg_set_sz(&root_key, Some("URL Protocol"), "")?;
    reg_set_sz(
        &format!(r"{root_key}\DefaultIcon"),
        None,
        &format!("\"{exe_str}\",0"),
    )?;
    reg_set_sz(
        &format!(r"{root_key}\shell\open\command"),
        None,
        &format!("\"{exe_str}\" \"%1\""),
    )?;
    Ok(())
}

/// Bind this Windows process to Tofu's explicit Application User Model ID
/// so taskbar grouping, shortcuts, and notifications share one identity.
pub fn set_app_user_model_id(app_id: &str) {
    if app_id.trim().is_empty() {
        return;
    }
    let wide = wide_nul(app_id);
    // SAFETY: NUL-terminated UTF-16 AppUserModelID string.
    let _ = unsafe { SetCurrentProcessExplicitAppUserModelID(wide.as_ptr()) };
}

/// Query the primary monitor's usable work area (excluding the taskbar)
/// normalized into 96-DPI logical DIPs regardless of process DPI awareness.
pub fn primary_work_area_dip() -> Option<WorkArea> {
    let mut rect = Rect::default();
    // SAFETY: `rect` is a valid writable Win32 RECT for SPI_GETWORKAREA.
    if unsafe {
        SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            (&mut rect as *mut Rect).cast::<c_void>(),
            0,
        )
    } == 0
    {
        return None;
    }
    let dpi = unsafe {
        let dc = GetDC(null_mut());
        if dc.is_null() {
            96
        } else {
            let px = GetDeviceCaps(dc, LOGPIXELSX);
            ReleaseDC(null_mut(), dc);
            px
        }
    };
    work_area_from_rect_and_dpi(rect.left, rect.top, rect.right, rect.bottom, dpi)
}

struct EnumPidState {
    target_pid: u32,
    found_hwnd: Handle,
}

extern "system" fn find_top_window_for_pid(hwnd: Handle, lparam: isize) -> Bool {
    if lparam == 0 {
        return 0;
    }
    // SAFETY: `lparam` points to `EnumPidState` living on the caller's stack
    // for the synchronous duration of `EnumWindows`.
    let state = unsafe { &mut *(lparam as *mut EnumPidState) };
    let mut pid: u32 = 0;
    unsafe {
        GetWindowThreadProcessId(hwnd, &mut pid);
    }
    if pid != state.target_pid {
        return 1;
    }
    if unsafe { IsWindowVisible(hwnd) } == 0 {
        return 1;
    }
    if !unsafe { GetWindow(hwnd, GW_OWNER) }.is_null() {
        return 1;
    }
    let mut rect = Rect::default();
    if unsafe { GetWindowRect(hwnd, &mut rect) } == 0 {
        return 1;
    }
    if rect.right - rect.left < 160 || rect.bottom - rect.top < 120 {
        return 1;
    }
    state.found_hwnd = hwnd;
    0
}

fn apply_dwm_frame_to_hwnd(hwnd: Handle, style: WindowFrameStyle) {
    let dark: Bool = if style.dark_mode { 1 } else { 0 };
    let corner: u32 = DWMWCP_ROUND;
    // SAFETY: all attributes pass exact 4-byte Win32 scalar values for `hwnd`.
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&dark as *const Bool).cast::<c_void>(),
            std::mem::size_of::<Bool>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&corner as *const u32).cast::<c_void>(),
            std::mem::size_of::<u32>() as u32,
        );
        if let Some((r, g, b)) = style.caption_rgb {
            let color = rgb_to_win32_colorref(r, g, b);
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_CAPTION_COLOR,
                (&color as *const u32).cast::<c_void>(),
                std::mem::size_of::<u32>() as u32,
            );
        }
        if let Some((r, g, b)) = style.text_rgb {
            let color = rgb_to_win32_colorref(r, g, b);
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_TEXT_COLOR,
                (&color as *const u32).cast::<c_void>(),
                std::mem::size_of::<u32>() as u32,
            );
        }
        if let Some((r, g, b)) = style.border_rgb {
            let color = rgb_to_win32_colorref(r, g, b);
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_BORDER_COLOR,
                (&color as *const u32).cast::<c_void>(),
                std::mem::size_of::<u32>() as u32,
            );
        }
    }
}

fn apply_window_icon_from_ico(hwnd: Handle, ico_path: &Path) {
    let norm = normalize_windows_verbatim(ico_path.to_path_buf());
    let wide: Vec<u16> = norm
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: `wide` is NUL-terminated UTF-16; returned HICONs remain owned
    // for the lifetime of this process while the app window uses them.
    unsafe {
        let big = LoadImageW(
            null_mut(),
            wide.as_ptr(),
            IMAGE_ICON,
            32,
            32,
            LR_LOADFROMFILE,
        );
        if !big.is_null() {
            SendMessageW(hwnd, WM_SETICON, ICON_BIG, big as isize);
        }
        let small = LoadImageW(
            null_mut(),
            wide.as_ptr(),
            IMAGE_ICON,
            16,
            16,
            LR_LOADFROMFILE,
        );
        if !small.is_null() {
            SendMessageW(hwnd, WM_SETICON, ICON_SMALL, small as isize);
        }
    }
}

/// Asynchronously locate the visible top-level window created by `pid` and
/// polish its native Win32 outer frame (Windows 11 DWM rounded corners,
/// caption/border/text colors, dark/light mode, and crisp `tofu.ico` icon).
pub fn style_app_window_for_pid(pid: u32, icon_path: Option<PathBuf>, style: WindowFrameStyle) {
    if pid == 0 {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("tofu-win-frame-polish".into())
        .spawn(move || {
            for _ in 0..80 {
                let mut state = EnumPidState {
                    target_pid: pid,
                    found_hwnd: null_mut(),
                };
                // SAFETY: `state` lives on this stack frame for `EnumWindows`.
                unsafe {
                    EnumWindows(
                        find_top_window_for_pid,
                        (&mut state as *mut EnumPidState) as isize,
                    );
                }
                if !state.found_hwnd.is_null() {
                    apply_dwm_frame_to_hwnd(state.found_hwnd, style);
                    if let Some(ref ico) = icon_path {
                        if ico.is_file() {
                            apply_window_icon_from_ico(state.found_hwnd, ico);
                        }
                    }
                    return;
                }
                if !pid_is_alive(pid) {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(75));
            }
        });
}
