//! Cross-platform tray URL launching (delegated to `tofu-desktop-shell`)
//! and native dialog facade (`dialogs_windows.rs` / `dialogs_unix.rs`).

use crate::log;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use tofu_desktop_shell::{
    configured_window_mode, is_loopback_http_url, open_default_browser_url,
    open_desktop_surface_with_options, DesktopSurfaceOptions, SurfaceKind, WindowFrameStyle,
    WindowMode,
};

pub(super) fn answered(command: &mut Command) -> Option<String> {
    let out = command.stdin(Stdio::null()).stderr(Stdio::null()).output();
    match out {
        Ok(out) if out.status.success() => {
            Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
        }
        Ok(_) => None,
        Err(error) => {
            log::warn(&format!("input dialog unavailable: {error}"));
            None
        }
    }
}

fn discover_tray_icon_path() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("TOFU_DESKTOP_APP_ICON") {
        let path = PathBuf::from(explicit.trim());
        if path.is_file() {
            return Some(path);
        }
    }
    let exe = std::env::current_exe().ok()?;
    for ancestor in exe.ancestors().skip(1).take(3) {
        let cand = ancestor.join("static").join("icons").join("tofu.ico");
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

/// Open `url` directly in the user's default browser tab (bypassing standalone
/// app-window mode so users can switch cleanly between Desktop App and Browser).
pub fn open_url_in_browser(url: &str) {
    if let Err(error) = open_default_browser_url(url) {
        log::warn(&format!("could not open {url}: {error}"));
    }
}

/// Open a URL with the unified desktop surface (`tofu-desktop-shell`), matching
/// the exact isolated profile, DPI-aware geometry, DWM framing, and `tofu.ico`
/// icon used by `Tofu.exe`.
pub fn open_url(url: &str) {
    let mode = if is_loopback_http_url(url) {
        configured_window_mode(false)
    } else {
        WindowMode::Browser
    };
    if mode == WindowMode::App {
        let profile_dir = std::env::var("TOFU_DESKTOP_SHELL_PROFILE")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let icon_path = discover_tray_icon_path();
        let opts = DesktopSurfaceOptions {
            profile_dir: profile_dir.as_deref(),
            icon_path: icon_path.as_deref(),
            frame_style: Some(WindowFrameStyle::WORLD_WALNUT),
            geometry: None,
        };
        if let Err(error) =
            open_desktop_surface_with_options(url, SurfaceKind::Workspace, mode, &opts)
        {
            log::warn(&format!("could not open {url}: {error}"));
        }
        return;
    }
    open_url_in_browser(url);
}

/// A native one-line input dialog.
pub fn prompt(title: &str, text: &str) -> Option<String> {
    #[cfg(windows)]
    {
        super::dialogs_windows::prompt(title, text)
    }
    #[cfg(not(windows))]
    {
        super::dialogs_unix::prompt(title, text)
    }
}

/// A native warning/refusal message box.
pub fn alert(title: &str, text: &str) {
    #[cfg(windows)]
    {
        super::dialogs_windows::alert(title, text);
    }
    #[cfg(not(windows))]
    {
        super::dialogs_unix::alert(title, text);
    }
}

/// A native folder picker, falling back to a one-line path prompt.
pub(super) fn pick_folder(title: &str, text: &str) -> Option<String> {
    #[cfg(windows)]
    {
        super::dialogs_windows::pick_folder(title, text)
    }
    #[cfg(not(windows))]
    {
        super::dialogs_unix::pick_folder(title, text)
    }
}

/// A native informational message box.
pub fn notify_info(title: &str, text: &str) {
    #[cfg(windows)]
    {
        super::dialogs_windows::notify_info(title, text);
    }
    #[cfg(not(windows))]
    {
        super::dialogs_unix::notify_info(title, text);
    }
}
