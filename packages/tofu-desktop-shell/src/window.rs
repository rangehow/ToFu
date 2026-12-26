//! Cross-platform desktop window chrome types and OS shims.

use crate::geometry::WorkArea;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Win32 `CREATE_NO_WINDOW` process creation flag.
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Explicit Windows AppUserModelID shared by shortcuts, taskbar grouping, and `Tofu.exe`.
pub const WINDOWS_APP_USER_MODEL_ID: &str = "Tofu.Desktop.App";

/// Native outer-frame styling parameters applied to a standalone desktop app window
/// (Windows 11/10 DWM caption, border, text color, and dark/light frame mode).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowFrameStyle {
    pub caption_rgb: Option<(u8, u8, u8)>,
    pub text_rgb: Option<(u8, u8, u8)>,
    pub border_rgb: Option<(u8, u8, u8)>,
    pub dark_mode: bool,
}

impl WindowFrameStyle {
    /// Warm Tofu parchment light desktop frame matching `--bg-secondary: #F1EADC`.
    pub const TOFU_LIGHT: Self = Self {
        caption_rgb: Some((0xF1, 0xEA, 0xDC)),
        text_rgb: Some((0x2C, 0x26, 0x1D)),
        border_rgb: Some((0xD6, 0xC8, 0xAE)),
        dark_mode: false,
    };

    /// Crisp Light desktop frame matching `--bg-secondary: #ECEAE4`.
    pub const LIGHT: Self = Self {
        caption_rgb: Some((0xEC, 0xEA, 0xE4)),
        text_rgb: Some((0x27, 0x27, 0x32)),
        border_rgb: Some((0xC2, 0xBE, 0xB3)),
        dark_mode: false,
    };

    /// Warm Charcoal dark desktop frame matching `--bg-secondary: #1C1B18`.
    pub const DARK: Self = Self {
        caption_rgb: Some((0x1C, 0x1B, 0x18)),
        text_rgb: Some((0xF0, 0xE7, 0xD8)),
        border_rgb: Some((0x3A, 0x35, 0x2E)),
        dark_mode: true,
    };

    /// Walnut Office world frame matching `--studio-walnut: #22170F`.
    pub const WORLD_WALNUT: Self = Self {
        caption_rgb: Some((0x22, 0x17, 0x0F)),
        text_rgb: Some((0xFB, 0xF1, 0xDA)),
        border_rgb: Some((0x44, 0x30, 0x21)),
        dark_mode: true,
    };
}

/// Pack `(r, g, b)` into Win32 `COLORREF` (`0x00BBGGRR`).
pub const fn rgb_to_win32_colorref(r: u8, g: u8, b: u8) -> u32 {
    (r as u32) | ((g as u32) << 8) | ((b as u32) << 16)
}

/// Configure a spawned helper command so Windows never flashes a console window.
/// No-op on Unix.
pub fn configure_background_command(command: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    {
        let _ = command;
    }
}

/// Best-effort per-user URL protocol registration (Windows HKCU; no-op on
/// Unix where macOS `Info.plist` / Linux `.desktop` own registration).
pub fn ensure_url_protocol_registered(scheme: &str, exe_path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        crate::windows::register_url_protocol_hkcu(scheme, exe_path)
    }
    #[cfg(not(windows))]
    {
        let _ = (scheme, exe_path);
        Ok(())
    }
}

/// Show a native Win32 modal error dialog on Windows (no-op on non-Windows targets).
pub fn show_error_dialog(title: &str, message: &str) {
    #[cfg(windows)]
    {
        crate::windows::show_error_dialog(title, message);
    }
    #[cfg(not(windows))]
    {
        let _ = (title, message);
    }
}

/// Bind this process to an explicit Windows AppUserModelID (no-op on Unix).
pub fn set_app_user_model_id(app_id: &str) {
    #[cfg(windows)]
    {
        crate::windows::set_app_user_model_id(app_id);
    }
    #[cfg(not(windows))]
    {
        let _ = app_id;
    }
}

/// Return the primary monitor's usable work area in logical DIPs on Windows
/// (`None` on Unix where desktop shells use proportional defaults).
pub fn primary_work_area_dip() -> Option<WorkArea> {
    #[cfg(windows)]
    {
        crate::windows::primary_work_area_dip()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Best-effort native Windows outer-frame styling (DWM caption/border/corners +
/// Tofu icon) for a newly spawned standalone desktop app window (no-op on Unix).
pub fn style_app_window_for_pid(pid: u32, icon_path: Option<PathBuf>, style: WindowFrameStyle) {
    #[cfg(windows)]
    {
        crate::windows::style_app_window_for_pid(pid, icon_path, style);
    }
    #[cfg(not(windows))]
    {
        let _ = (pid, icon_path, style);
    }
}

/// Return the active Windows user locale tag (e.g. `zh-CN`, `en-US`) on Windows.
pub fn user_locale_name() -> Option<String> {
    #[cfg(windows)]
    {
        crate::windows::user_locale_name()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Open an `http://` or `https://` URL via `ShellExecuteW` on Windows.
#[cfg(windows)]
pub fn open_url_native(url: &str) -> io::Result<()> {
    crate::windows::open_url_native(url)
}

/// Open an `http://` or `https://` URL via `ShellExecuteW` (unsupported error on non-Windows).
#[cfg(not(windows))]
pub fn open_url_native(_url: &str) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "ShellExecuteW is only available on Windows",
    ))
}
