//! Per-user login startup of the Tofu desktop app across Linux, macOS, and Windows.
//!
//! Decomposed by platform so Windows HKCU Run registry changes live exclusively
//! in `windows.rs` without touching Linux/macOS file backends (`unix.rs`):
//! - Linux: XDG `.desktop` entry or systemd user unit (`unix.rs`).
//! - macOS: LaunchAgent `.plist` (`unix.rs`).
//! - Windows: `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` value `TofuAgent` (`windows.rs`).

mod unix;
mod windows;

pub use unix::{
    apply_file_entry, desktop_quote, disable_systemd, enable_systemd, linux_entry_path,
    linux_systemd_unit_path, macos_entry_path, render_desktop_entry, render_launchagent_plist,
    render_systemd_user_unit, status_systemd, systemd_quote, FileAutostartBackend,
};
pub use windows::{windows_cmdline, WindowsRegistryAutostartBackend, WindowsRegistryStore};

use serde_json::{json, Value};
use std::fmt;

pub const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
/// Stable registry identity: replaces any entry written by the retired agent-only app in place.
pub const RUN_VALUE: &str = "TofuAgent";
pub const LABEL: &str = "com.tofu.agent";
pub const SYSTEMD_UNIT_NAME: &str = "tofu-companion.service";

/// Concrete OS login-startup mechanism.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutostartKind {
    LinuxDesktop,
    LinuxSystemdUser,
    MacosLaunchAgent,
    WindowsRegistry,
}

impl AutostartKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            AutostartKind::LinuxDesktop => "linux-desktop",
            AutostartKind::LinuxSystemdUser => "linux-systemd-user",
            AutostartKind::MacosLaunchAgent => "macos-launchagent",
            AutostartKind::WindowsRegistry => "windows-registry",
        }
    }

    pub fn parse_linux_selector(raw: &str) -> Result<Self, AutostartError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" | "desktop" | "xdg" | "linux-desktop" => Ok(AutostartKind::LinuxDesktop),
            "systemd" | "systemd-user" | "linux-systemd-user" => {
                Ok(AutostartKind::LinuxSystemdUser)
            }
            other => Err(AutostartError::Value(format!(
                "unknown autostart backend {other:?} (expected desktop or systemd)"
            ))),
        }
    }
}

/// Platform-neutral login-startup backend trait.
pub trait AutostartBackend {
    fn kind(&self) -> AutostartKind;
    fn status(&self) -> Result<AutostartStatus, AutostartError>;
    fn enable(&self, argv: &[String], cwd: &str) -> Result<AutostartStatus, AutostartError>;
    fn disable(&self) -> Result<AutostartStatus, AutostartError>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutostartError {
    /// Input or environment validation failure.
    Value(String),
    /// Filesystem or OS registry failure.
    Io(String),
}

impl AutostartError {
    pub fn kind(&self) -> &'static str {
        match self {
            AutostartError::Value(_) => "value",
            AutostartError::Io(_) => "io",
        }
    }

    pub fn message(&self) -> &str {
        match self {
            AutostartError::Value(msg) | AutostartError::Io(msg) => msg,
        }
    }
}

impl fmt::Display for AutostartError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutostartStatus {
    pub supported: bool,
    pub enabled: bool,
    pub platform: &'static str,
    pub entry: Option<String>,
}

impl AutostartStatus {
    pub fn to_json(&self) -> Value {
        json!({
            "supported": self.supported,
            "enabled": self.enabled,
            "platform": self.platform,
            "entry": self.entry,
        })
    }
}

pub fn supported() -> bool {
    cfg!(any(target_os = "linux", target_os = "macos", windows))
}

pub fn platform_name() -> &'static str {
    if cfg!(target_os = "linux") {
        "linux"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(windows) {
        "windows"
    } else {
        "unsupported"
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn status() -> Result<AutostartStatus, AutostartError> {
    unix::status()
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn enable(argv: &[String], cwd: &str) -> Result<AutostartStatus, AutostartError> {
    unix::enable(argv, cwd)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn disable() -> Result<AutostartStatus, AutostartError> {
    unix::disable()
}

#[cfg(windows)]
pub fn status() -> Result<AutostartStatus, AutostartError> {
    windows::status()
}

#[cfg(windows)]
pub fn enable(argv: &[String], cwd: &str) -> Result<AutostartStatus, AutostartError> {
    windows::enable(argv, cwd)
}

#[cfg(windows)]
pub fn disable() -> Result<AutostartStatus, AutostartError> {
    windows::disable()
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub fn status() -> Result<AutostartStatus, AutostartError> {
    Ok(AutostartStatus {
        supported: false,
        enabled: false,
        platform: "unsupported",
        entry: None,
    })
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub fn enable(_argv: &[String], _cwd: &str) -> Result<AutostartStatus, AutostartError> {
    Err(AutostartError::Value(
        "Login startup is unsupported on this platform".into(),
    ))
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub fn disable() -> Result<AutostartStatus, AutostartError> {
    Err(AutostartError::Value(
        "Login startup is unsupported on this platform".into(),
    ))
}

#[cfg(test)]
mod tests;
