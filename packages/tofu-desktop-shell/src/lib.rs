//! Cross-platform native desktop window shell shared by `tofu-desktop` and `tofu-node`.
//!
//! Centralizing Chromium `--app=` window launching, DPI-aware centered geometry,
//! isolated shell profiles, Win32 DWM outer-frame styling, native OS dialogs,
//! URL protocol registration, and locale detection here guarantees that opening
//! Tofu from `Tofu.exe` and opening it from the system tray always produce
//! identical native desktop chrome.

pub mod browser;
pub mod dialog;
pub mod geometry;
pub mod locale;
pub mod window;
#[cfg(windows)]
pub mod windows;

pub use browser::{
    build_chromium_app_args, configured_window_mode, decorate_desktop_app_url,
    discover_chromium_app_browser, is_loopback_http_url, open_default_browser_url,
    open_desktop_surface, open_desktop_surface_with_options, prepare_isolated_shell_profile,
    resolved_surface_geometry, DesktopSurfaceOptions, OpenedSurface, WindowMode,
};
pub use dialog::{open_path_native, show_native_error_dialog};
pub use geometry::{
    compute_surface_geometry, work_area_from_rect_and_dpi, SurfaceKind, WindowGeometry, WorkArea,
};
pub use locale::{detect_lang, lang_of, DesktopLang};
pub use window::{
    configure_background_command, ensure_url_protocol_registered, primary_work_area_dip,
    rgb_to_win32_colorref, set_app_user_model_id, show_error_dialog, style_app_window_for_pid,
    user_locale_name, WindowFrameStyle, CREATE_NO_WINDOW, WINDOWS_APP_USER_MODEL_ID,
};

#[cfg(test)]
mod tests;
