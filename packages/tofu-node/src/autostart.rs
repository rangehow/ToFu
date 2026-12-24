//! Per-user login startup of the Tofu desktop app across Linux, macOS, and Windows.
//!
//! Single Rust authority replacing `desktop/autostart`'s OS-specific code:
//! - Linux: XDG autostart `.desktop` entry (`$XDG_CONFIG_HOME/autostart/tofu-agent.desktop`
//!   or `$HOME/.config/autostart/tofu-agent.desktop`), written atomically with mode `0600`.
//! - macOS: LaunchAgent plist (`$HOME/Library/LaunchAgents/com.tofu.agent.plist`),
//!   written atomically with mode `0600`.
//! - Windows: `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` value `TofuAgent`.

use crate::config;
use serde_json::{json, Value};
use std::fmt;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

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

/// Platform-neutral login-startup backend trait (enables deterministic testing
/// across Linux `.desktop`, Linux systemd user units, macOS LaunchAgents, and
/// Windows Registry Run keys without mutating the live user home).
pub trait AutostartBackend {
    fn kind(&self) -> AutostartKind;
    fn status(&self) -> Result<AutostartStatus, AutostartError>;
    fn enable(&self, argv: &[String], cwd: &str) -> Result<AutostartStatus, AutostartError>;
    fn disable(&self) -> Result<AutostartStatus, AutostartError>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutostartError {
    /// Input or environment validation failure (maps to Python `ValueError`).
    Value(String),
    /// Filesystem or OS registry failure (maps to Python `OSError`).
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

/// Resolve the Linux XDG `.desktop` entry path, refusing relative `XDG_CONFIG_HOME`.
pub fn linux_entry_path(
    home: &Path,
    xdg_config_home: Option<&str>,
) -> Result<PathBuf, AutostartError> {
    let config_root = match xdg_config_home.filter(|v| !v.is_empty()) {
        Some(raw) => {
            let path = PathBuf::from(raw);
            if !path.is_absolute() {
                return Err(AutostartError::Value(
                    "XDG_CONFIG_HOME must be absolute".into(),
                ));
            }
            path
        }
        None => home.join(".config"),
    };
    Ok(config_root.join("autostart").join("tofu-agent.desktop"))
}

/// Resolve the Linux systemd user unit path (`$XDG_CONFIG_HOME/systemd/user/tofu-companion.service`).
pub fn linux_systemd_unit_path(
    home: &Path,
    xdg_config_home: Option<&str>,
) -> Result<PathBuf, AutostartError> {
    let config_root = match xdg_config_home.filter(|v| !v.is_empty()) {
        Some(raw) => {
            let path = PathBuf::from(raw);
            if !path.is_absolute() {
                return Err(AutostartError::Value(
                    "XDG_CONFIG_HOME must be absolute".into(),
                ));
            }
            path
        }
        None => home.join(".config"),
    };
    Ok(config_root
        .join("systemd")
        .join("user")
        .join(SYSTEMD_UNIT_NAME))
}

/// Systemd `ExecStart=` quoting (double-quoted with backslash, quote, and `%` escaping).
pub fn systemd_quote(value: &str) -> Result<String, AutostartError> {
    if value.contains('\n') || value.contains('\r') || value.contains('\0') {
        return Err(AutostartError::Value(
            "Autostart argument contains a forbidden control character".into(),
        ));
    }
    let escaped = value
        .replace('\\', r"\\")
        .replace('"', r#"\""#)
        .replace('%', "%%");
    Ok(format!("\"{escaped}\""))
}

/// Render a Linux `systemd --user` service unit for login autostart.
pub fn render_systemd_user_unit(argv: &[String], cwd: &str) -> Result<String, AutostartError> {
    if argv.is_empty() || argv[0].is_empty() {
        return Err(AutostartError::Value(
            "Autostart app path must not be empty".into(),
        ));
    }
    if cwd.contains('\n') || cwd.contains('\r') || cwd.contains('\0') {
        return Err(AutostartError::Value(
            "Autostart working directory contains a newline".into(),
        ));
    }
    let quoted: Result<Vec<String>, _> = argv.iter().map(|a| systemd_quote(a)).collect();
    let exec_start = quoted?.join(" ");
    let mut unit = format!(
        "[Unit]\n\
         Description=Tofu Desktop Companion\n\
         After=graphical-session.target network-online.target\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart={exec_start}\n"
    );
    if !cwd.is_empty() {
        unit.push_str(&format!("WorkingDirectory={}\n", systemd_quote(cwd)?));
    }
    unit.push_str(
        "Restart=on-failure\n\
         RestartSec=5\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n",
    );
    Ok(unit)
}

/// Resolve the macOS LaunchAgent plist path.
pub fn macos_entry_path(home: &Path) -> PathBuf {
    home.join("Library")
        .join("LaunchAgents")
        .join(format!("{LABEL}.plist"))
}

/// Double-layer XDG `.desktop` `Exec=` argument quoting matching `desktop/autostart`.
pub fn desktop_quote(value: &str) -> Result<String, AutostartError> {
    if value.contains('\n') || value.contains('\r') {
        return Err(AutostartError::Value(
            "Autostart path contains a newline".into(),
        ));
    }
    let escaped = value
        .replace('\\', r"\\\\")
        .replace('"', r#"\\""#)
        .replace('`', r"\\`")
        .replace('$', r"\\$")
        .replace('%', "%%");
    Ok(format!("\"{escaped}\""))
}

/// Render a Linux XDG `.desktop` autostart entry.
pub fn render_desktop_entry(argv: &[String], cwd: &str) -> Result<String, AutostartError> {
    if argv.is_empty() || argv[0].is_empty() {
        return Err(AutostartError::Value(
            "Autostart app path must not be empty".into(),
        ));
    }
    if cwd.contains('\n') || cwd.contains('\r') {
        return Err(AutostartError::Value(
            "Autostart working directory contains a newline".into(),
        ));
    }
    let quoted: Result<Vec<String>, _> = argv.iter().map(|arg| desktop_quote(arg)).collect();
    let command = quoted?.join(" ");
    let escaped_cwd = cwd.replace('\\', r"\\");
    Ok(format!(
        "[Desktop Entry]\nType=Application\nName=Tofu\nExec={command}\nPath={escaped_cwd}\nTerminal=false\nX-GNOME-Autostart-enabled=true\n"
    ))
}

fn xml_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Render a macOS LaunchAgent XML `.plist` entry compatible with `plistlib.loads`.
pub fn render_launchagent_plist(argv: &[String], cwd: &str) -> Result<String, AutostartError> {
    if argv.is_empty() || argv[0].is_empty() {
        return Err(AutostartError::Value(
            "Autostart app path must not be empty".into(),
        ));
    }
    let mut out = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n\
         <dict>\n\
         \t<key>Label</key>\n\
         \t<string>",
    );
    out.push_str(&xml_escape(LABEL));
    out.push_str("</string>\n\t<key>ProgramArguments</key>\n\t<array>\n");
    for arg in argv {
        out.push_str("\t\t<string>");
        out.push_str(&xml_escape(arg));
        out.push_str("</string>\n");
    }
    out.push_str("\t</array>\n\t<key>RunAtLoad</key>\n\t<true/>\n");
    if !cwd.is_empty() {
        out.push_str("\t<key>WorkingDirectory</key>\n\t<string>");
        out.push_str(&xml_escape(cwd));
        out.push_str("</string>\n");
    }
    out.push_str("</dict>\n</plist>\n");
    Ok(out)
}

/// Windows command-line quoting matching CPython `subprocess.list2cmdline`.
pub fn windows_cmdline(argv: &[String]) -> String {
    let mut result = String::new();
    for (idx, arg) in argv.iter().enumerate() {
        if idx > 0 {
            result.push(' ');
        }
        let needquote = arg.is_empty() || arg.contains(' ') || arg.contains('\t');
        if needquote {
            result.push('"');
        }
        let mut backslashes = 0usize;
        for ch in arg.chars() {
            if ch == '\\' {
                backslashes += 1;
            } else if ch == '"' {
                for _ in 0..(backslashes * 2) {
                    result.push('\\');
                }
                backslashes = 0;
                result.push_str("\\\"");
            } else {
                for _ in 0..backslashes {
                    result.push('\\');
                }
                backslashes = 0;
                result.push(ch);
            }
        }
        if backslashes > 0 {
            for _ in 0..backslashes {
                result.push('\\');
            }
        }
        if needquote {
            if backslashes > 0 {
                for _ in 0..backslashes {
                    result.push('\\');
                }
            }
            result.push('"');
        }
    }
    result
}

/// Publish or remove a file-backed autostart entry atomically (refusing symlinks).
pub fn apply_file_entry(
    target: &Path,
    enable: bool,
    content: Option<&[u8]>,
) -> Result<(), AutostartError> {
    if let Ok(meta) = fs::symlink_metadata(target) {
        if meta.file_type().is_symlink() {
            return Err(AutostartError::Value(
                "Autostart entry must not be a symlink".into(),
            ));
        }
    }
    if !enable {
        return match fs::remove_file(target) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
            Err(err) => Err(AutostartError::Io(format!(
                "remove {}: {err}",
                target.display()
            ))),
        };
    }
    let bytes = content.ok_or_else(|| AutostartError::Value("missing autostart payload".into()))?;
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| AutostartError::Io(format!("create {}: {err}", parent.display())))?;
    }
    config::write_atomic(target, bytes)
        .map_err(|err| AutostartError::Io(format!("write {}: {err}", target.display())))
}

/// File-backed autostart backend covering Linux XDG `.desktop`, Linux systemd
/// user units, and macOS LaunchAgents inside an explicitly supplied home root.
#[derive(Debug, Clone)]
pub struct FileAutostartBackend {
    kind: AutostartKind,
    home: PathBuf,
    xdg_config_home: Option<String>,
}

impl FileAutostartBackend {
    pub fn linux_desktop(home: PathBuf, xdg_config_home: Option<String>) -> Self {
        Self {
            kind: AutostartKind::LinuxDesktop,
            home,
            xdg_config_home,
        }
    }

    pub fn linux_systemd(home: PathBuf, xdg_config_home: Option<String>) -> Self {
        Self {
            kind: AutostartKind::LinuxSystemdUser,
            home,
            xdg_config_home,
        }
    }

    pub fn macos_launchagent(home: PathBuf) -> Self {
        Self {
            kind: AutostartKind::MacosLaunchAgent,
            home,
            xdg_config_home: None,
        }
    }

    pub fn entry_path(&self) -> Result<PathBuf, AutostartError> {
        match self.kind {
            AutostartKind::LinuxDesktop => {
                linux_entry_path(&self.home, self.xdg_config_home.as_deref())
            }
            AutostartKind::LinuxSystemdUser => {
                linux_systemd_unit_path(&self.home, self.xdg_config_home.as_deref())
            }
            AutostartKind::MacosLaunchAgent => Ok(macos_entry_path(&self.home)),
            AutostartKind::WindowsRegistry => Err(AutostartError::Value(
                "WindowsRegistry is not file-backed".into(),
            )),
        }
    }

    fn systemd_wants_link_path(unit_path: &Path) -> Option<PathBuf> {
        Some(
            unit_path
                .parent()?
                .join("default.target.wants")
                .join(SYSTEMD_UNIT_NAME),
        )
    }

    fn platform_label(&self) -> &'static str {
        match self.kind {
            AutostartKind::LinuxDesktop | AutostartKind::LinuxSystemdUser => "linux",
            AutostartKind::MacosLaunchAgent => "macos",
            AutostartKind::WindowsRegistry => "windows",
        }
    }
}

#[cfg(unix)]
fn apply_systemd_wants_symlink(unit_path: &Path, enable: bool) -> Result<(), AutostartError> {
    let Some(wants_link) = FileAutostartBackend::systemd_wants_link_path(unit_path) else {
        return Err(AutostartError::Value(
            "systemd unit path has no parent directory".into(),
        ));
    };
    if !enable {
        return match fs::symlink_metadata(&wants_link) {
            Ok(meta) if meta.file_type().is_symlink() => {
                fs::remove_file(&wants_link).map_err(|err| {
                    AutostartError::Io(format!("remove {}: {err}", wants_link.display()))
                })
            }
            Ok(_) => Err(AutostartError::Value(format!(
                "refusing to remove non-symlink wants entry {}",
                wants_link.display()
            ))),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
            Err(err) => Err(AutostartError::Io(format!(
                "stat {}: {err}",
                wants_link.display()
            ))),
        };
    }
    if let Some(wants_dir) = wants_link.parent() {
        fs::create_dir_all(wants_dir)
            .map_err(|err| AutostartError::Io(format!("create {}: {err}", wants_dir.display())))?;
    }
    match fs::symlink_metadata(&wants_link) {
        Ok(meta) if meta.file_type().is_symlink() => {
            fs::remove_file(&wants_link).map_err(|err| {
                AutostartError::Io(format!("replace {}: {err}", wants_link.display()))
            })?;
        }
        Ok(_) => {
            return Err(AutostartError::Value(format!(
                "refusing to overwrite non-symlink wants entry {}",
                wants_link.display()
            )));
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => {
            return Err(AutostartError::Io(format!(
                "stat {}: {err}",
                wants_link.display()
            )));
        }
    }
    let rel_target = format!("../{SYSTEMD_UNIT_NAME}");
    std::os::unix::fs::symlink(&rel_target, &wants_link).map_err(|err| {
        AutostartError::Io(format!(
            "symlink {} -> {rel_target}: {err}",
            wants_link.display()
        ))
    })
}

#[cfg(not(unix))]
fn apply_systemd_wants_symlink(_unit_path: &Path, _enable: bool) -> Result<(), AutostartError> {
    Ok(())
}

impl AutostartBackend for FileAutostartBackend {
    fn kind(&self) -> AutostartKind {
        self.kind
    }

    fn status(&self) -> Result<AutostartStatus, AutostartError> {
        let target = self.entry_path()?;
        let enabled = match self.kind {
            AutostartKind::LinuxSystemdUser => {
                #[cfg(unix)]
                {
                    let has_wants = Self::systemd_wants_link_path(&target).is_some_and(|link| {
                        fs::symlink_metadata(&link).is_ok_and(|meta| meta.file_type().is_symlink())
                    });
                    target.is_file() && has_wants
                }
                #[cfg(not(unix))]
                {
                    target.is_file()
                }
            }
            _ => target.is_file(),
        };
        Ok(AutostartStatus {
            supported: true,
            enabled,
            platform: self.platform_label(),
            entry: Some(target.display().to_string()),
        })
    }

    fn enable(&self, argv: &[String], cwd: &str) -> Result<AutostartStatus, AutostartError> {
        let target = self.entry_path()?;
        let payload = match self.kind {
            AutostartKind::LinuxDesktop => render_desktop_entry(argv, cwd)?,
            AutostartKind::LinuxSystemdUser => render_systemd_user_unit(argv, cwd)?,
            AutostartKind::MacosLaunchAgent => render_launchagent_plist(argv, cwd)?,
            AutostartKind::WindowsRegistry => {
                return Err(AutostartError::Value(
                    "WindowsRegistry is not file-backed".into(),
                ))
            }
        };
        apply_file_entry(&target, true, Some(payload.as_bytes()))?;
        if self.kind == AutostartKind::LinuxSystemdUser {
            apply_systemd_wants_symlink(&target, true)?;
        }
        Ok(AutostartStatus {
            supported: true,
            enabled: true,
            platform: self.platform_label(),
            entry: Some(target.display().to_string()),
        })
    }

    fn disable(&self) -> Result<AutostartStatus, AutostartError> {
        let target = self.entry_path()?;
        if self.kind == AutostartKind::LinuxSystemdUser {
            apply_systemd_wants_symlink(&target, false)?;
        }
        apply_file_entry(&target, false, None)?;
        Ok(AutostartStatus {
            supported: true,
            enabled: false,
            platform: self.platform_label(),
            entry: Some(target.display().to_string()),
        })
    }
}

/// Abstract Windows `HKCU` Registry store so Run-key management is cleanly
/// unit-testable on every OS without mutating real registry hives.
pub trait WindowsRegistryStore {
    fn get_string(&self, key: &str, value: &str) -> Result<Option<String>, AutostartError>;
    fn set_string(&self, key: &str, value: &str, data: &str) -> Result<(), AutostartError>;
    fn delete_value(&self, key: &str, value: &str) -> Result<(), AutostartError>;
}

/// Windows `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` autostart backend.
pub struct WindowsRegistryAutostartBackend<S: WindowsRegistryStore> {
    store: S,
    run_key: String,
    run_value: String,
}

impl<S: WindowsRegistryStore> WindowsRegistryAutostartBackend<S> {
    pub fn new(store: S) -> Self {
        Self {
            store,
            run_key: RUN_KEY.to_owned(),
            run_value: RUN_VALUE.to_owned(),
        }
    }

    pub fn entry_label(&self) -> String {
        format!(r"HKCU\{}\{}", self.run_key, self.run_value)
    }

    pub fn store(&self) -> &S {
        &self.store
    }
}

impl<S: WindowsRegistryStore> AutostartBackend for WindowsRegistryAutostartBackend<S> {
    fn kind(&self) -> AutostartKind {
        AutostartKind::WindowsRegistry
    }

    fn status(&self) -> Result<AutostartStatus, AutostartError> {
        let existing = self.store.get_string(&self.run_key, &self.run_value)?;
        Ok(AutostartStatus {
            supported: true,
            enabled: existing.is_some(),
            platform: "windows",
            entry: Some(self.entry_label()),
        })
    }

    fn enable(&self, argv: &[String], _cwd: &str) -> Result<AutostartStatus, AutostartError> {
        if argv.is_empty() || argv[0].is_empty() {
            return Err(AutostartError::Value(
                "Autostart app path must not be empty".into(),
            ));
        }
        let cmdline = windows_cmdline(argv);
        self.store
            .set_string(&self.run_key, &self.run_value, &cmdline)?;
        Ok(AutostartStatus {
            supported: true,
            enabled: true,
            platform: "windows",
            entry: Some(self.entry_label()),
        })
    }

    fn disable(&self) -> Result<AutostartStatus, AutostartError> {
        self.store.delete_value(&self.run_key, &self.run_value)?;
        Ok(AutostartStatus {
            supported: true,
            enabled: false,
            platform: "windows",
            entry: Some(self.entry_label()),
        })
    }
}

/// Linux systemd user unit entrypoints (optional alternative to `.desktop` autostart).
#[cfg(target_os = "linux")]
pub fn status_systemd() -> Result<AutostartStatus, AutostartError> {
    let xdg = std::env::var("XDG_CONFIG_HOME").ok();
    FileAutostartBackend::linux_systemd(config::home_dir(), xdg).status()
}

#[cfg(target_os = "linux")]
pub fn enable_systemd(argv: &[String], cwd: &str) -> Result<AutostartStatus, AutostartError> {
    let xdg = std::env::var("XDG_CONFIG_HOME").ok();
    FileAutostartBackend::linux_systemd(config::home_dir(), xdg).enable(argv, cwd)
}

#[cfg(target_os = "linux")]
pub fn disable_systemd() -> Result<AutostartStatus, AutostartError> {
    let xdg = std::env::var("XDG_CONFIG_HOME").ok();
    FileAutostartBackend::linux_systemd(config::home_dir(), xdg).disable()
}

#[cfg(not(target_os = "linux"))]
pub fn status_systemd() -> Result<AutostartStatus, AutostartError> {
    Err(AutostartError::Value(
        "systemd user units are only supported on Linux".into(),
    ))
}

#[cfg(not(target_os = "linux"))]
pub fn enable_systemd(_argv: &[String], _cwd: &str) -> Result<AutostartStatus, AutostartError> {
    Err(AutostartError::Value(
        "systemd user units are only supported on Linux".into(),
    ))
}

#[cfg(not(target_os = "linux"))]
pub fn disable_systemd() -> Result<AutostartStatus, AutostartError> {
    Err(AutostartError::Value(
        "systemd user units are only supported on Linux".into(),
    ))
}

#[cfg(target_os = "linux")]
fn platform_entry_path() -> Result<PathBuf, AutostartError> {
    let xdg = std::env::var("XDG_CONFIG_HOME").ok();
    linux_entry_path(&config::home_dir(), xdg.as_deref())
}

#[cfg(target_os = "macos")]
fn platform_entry_path() -> Result<PathBuf, AutostartError> {
    Ok(macos_entry_path(&config::home_dir()))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn status() -> Result<AutostartStatus, AutostartError> {
    let target = platform_entry_path()?;
    let enabled = target.is_file();
    Ok(AutostartStatus {
        supported: true,
        enabled,
        platform: platform_name(),
        entry: Some(target.display().to_string()),
    })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn enable(argv: &[String], cwd: &str) -> Result<AutostartStatus, AutostartError> {
    let target = platform_entry_path()?;
    let payload = if cfg!(target_os = "macos") {
        render_launchagent_plist(argv, cwd)?
    } else {
        render_desktop_entry(argv, cwd)?
    };
    apply_file_entry(&target, true, Some(payload.as_bytes()))?;
    Ok(AutostartStatus {
        supported: true,
        enabled: true,
        platform: platform_name(),
        entry: Some(target.display().to_string()),
    })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn disable() -> Result<AutostartStatus, AutostartError> {
    let target = platform_entry_path()?;
    apply_file_entry(&target, false, None)?;
    Ok(AutostartStatus {
        supported: true,
        enabled: false,
        platform: platform_name(),
        entry: Some(target.display().to_string()),
    })
}

#[cfg(windows)]
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
fn windows_entry_label() -> String {
    format!(r"HKCU\{RUN_KEY}\{RUN_VALUE}")
}

#[cfg(windows)]
pub fn status() -> Result<AutostartStatus, AutostartError> {
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_SZ};
    let key = wide(RUN_KEY);
    let value = wide(RUN_VALUE);
    let mut size: u32 = 0;
    // SAFETY: valid NUL-terminated UTF-16 strings; null data pointer queries existence/size only.
    let rc = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut size,
        )
    };
    Ok(AutostartStatus {
        supported: true,
        enabled: rc == 0,
        platform: platform_name(),
        entry: Some(windows_entry_label()),
    })
}

#[cfg(windows)]
pub fn enable(argv: &[String], _cwd: &str) -> Result<AutostartStatus, AutostartError> {
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE,
        REG_OPTION_NON_VOLATILE, REG_SZ,
    };
    if argv.is_empty() || argv[0].is_empty() {
        return Err(AutostartError::Value(
            "Autostart app path must not be empty".into(),
        ));
    }
    let cmdline = windows_cmdline(argv);
    let key = wide(RUN_KEY);
    let value = wide(RUN_VALUE);
    let data = wide(&cmdline);
    let mut hkey: HKEY = std::ptr::null_mut();
    // SAFETY: valid NUL-terminated UTF-16 key path and valid output HKEY pointer.
    let rc = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            0,
            std::ptr::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            std::ptr::null(),
            &mut hkey,
            std::ptr::null_mut(),
        )
    };
    if rc != 0 {
        return Err(AutostartError::Io(format!(
            "RegCreateKeyExW({RUN_KEY}) failed with code {rc}"
        )));
    }
    let byte_len = (data.len() * std::mem::size_of::<u16>()) as u32;
    // SAFETY: `hkey` is open for KEY_SET_VALUE; `data` is NUL-terminated UTF-16 of `byte_len` bytes.
    let set_rc = unsafe {
        RegSetValueExW(
            hkey,
            value.as_ptr(),
            0,
            REG_SZ,
            data.as_ptr() as *const u8,
            byte_len,
        )
    };
    // SAFETY: `hkey` was returned by RegCreateKeyExW.
    unsafe { RegCloseKey(hkey) };
    if set_rc != 0 {
        return Err(AutostartError::Io(format!(
            "RegSetValueExW({RUN_VALUE}) failed with code {set_rc}"
        )));
    }
    Ok(AutostartStatus {
        supported: true,
        enabled: true,
        platform: platform_name(),
        entry: Some(windows_entry_label()),
    })
}

#[cfg(windows)]
pub fn disable() -> Result<AutostartStatus, AutostartError> {
    use windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND;
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegDeleteValueW, HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE,
        REG_OPTION_NON_VOLATILE,
    };
    let key = wide(RUN_KEY);
    let value = wide(RUN_VALUE);
    let mut hkey: HKEY = std::ptr::null_mut();
    // SAFETY: valid NUL-terminated UTF-16 key path and valid output HKEY pointer.
    let rc = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            0,
            std::ptr::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            std::ptr::null(),
            &mut hkey,
            std::ptr::null_mut(),
        )
    };
    if rc != 0 {
        return Err(AutostartError::Io(format!(
            "RegCreateKeyExW({RUN_KEY}) failed with code {rc}"
        )));
    }
    // SAFETY: `hkey` is open for KEY_SET_VALUE; `value` is NUL-terminated UTF-16.
    let del_rc = unsafe { RegDeleteValueW(hkey, value.as_ptr()) };
    // SAFETY: `hkey` was returned by RegCreateKeyExW.
    unsafe { RegCloseKey(hkey) };
    if del_rc != 0 && del_rc != ERROR_FILE_NOT_FOUND {
        return Err(AutostartError::Io(format!(
            "RegDeleteValueW({RUN_VALUE}) failed with code {del_rc}"
        )));
    }
    Ok(AutostartStatus {
        supported: true,
        enabled: false,
        platform: platform_name(),
        entry: Some(windows_entry_label()),
    })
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
mod tests {
    use super::*;

    #[test]
    fn linux_desktop_entry_escapes_both_layers_and_rejects_newlines() {
        let entry =
            render_desktop_entry(&[r#"/opt/a$`"%\b/TofuRemote"#.into()], r"/work\dir").unwrap();
        assert!(entry.contains(r"\\$"), "{entry}");
        assert!(entry.contains(r"\\`"), "{entry}");
        assert!(entry.contains(r#"\\""#), "{entry}");
        assert!(entry.contains("%%"), "{entry}");
        assert!(entry.contains(r"\\\\b"), "{entry}");
        assert!(entry.contains(r"Path=/work\\dir"), "{entry}");
        assert!(entry.contains("Terminal=false\n"));
        assert!(entry.contains("X-GNOME-Autostart-enabled=true\n"));

        let err = render_desktop_entry(&["/opt/invalid\npath".into()], "/tmp").unwrap_err();
        assert_eq!(err.kind(), "value");
        assert!(err.message().contains("newline"));

        let cwd_err = render_desktop_entry(&["/opt/tofu".into()], "/bad\rcwd").unwrap_err();
        assert_eq!(cwd_err.kind(), "value");
        assert!(cwd_err.message().contains("newline"));
    }

    #[test]
    fn linux_source_and_frozen_argv_render_cleanly() {
        let frozen = render_desktop_entry(&["/opt/Tofu space/TofuRemote".into()], "/opt").unwrap();
        assert!(frozen.contains("Exec=\"/opt/Tofu space/TofuRemote\"\n"));

        let source = render_desktop_entry(
            &[
                "/usr/bin/python3".into(),
                "-m".into(),
                "desktop.launcher".into(),
            ],
            "/repo",
        )
        .unwrap();
        assert!(source.contains("Exec=\"/usr/bin/python3\" \"-m\" \"desktop.launcher\"\n"));
    }

    #[test]
    fn linux_entry_path_requires_absolute_xdg_config_home() {
        let home = Path::new("/home/tester");
        assert_eq!(
            linux_entry_path(home, None).unwrap(),
            PathBuf::from("/home/tester/.config/autostart/tofu-agent.desktop")
        );
        assert_eq!(
            linux_entry_path(home, Some("/tmp/cfg")).unwrap(),
            PathBuf::from("/tmp/cfg/autostart/tofu-agent.desktop")
        );
        let err = linux_entry_path(home, Some("relative")).unwrap_err();
        assert_eq!(err.kind(), "value");
        assert!(err.message().contains("absolute"));
    }

    #[test]
    fn macos_launchagent_plist_renders_exact_argv_and_escapes_xml() {
        let plist = render_launchagent_plist(
            &[
                "/opt/Tofu & <Co>/Tofu".into(),
                "-m".into(),
                "desktop.launcher".into(),
            ],
            "/Users/alice/ToFu",
        )
        .unwrap();
        assert!(plist.contains("<key>Label</key>\n\t<string>com.tofu.agent</string>"));
        assert!(plist.contains("<string>/opt/Tofu &amp; &lt;Co&gt;/Tofu</string>"));
        assert!(plist.contains("<string>-m</string>"));
        assert!(plist.contains("<string>desktop.launcher</string>"));
        assert!(plist.contains("<key>RunAtLoad</key>\n\t<true/>"));
        assert!(plist.contains("<key>WorkingDirectory</key>\n\t<string>/Users/alice/ToFu</string>"));
        assert_eq!(
            macos_entry_path(Path::new("/Users/alice")),
            PathBuf::from("/Users/alice/Library/LaunchAgents/com.tofu.agent.plist")
        );
    }

    #[test]
    fn windows_cmdline_matches_python_list2cmdline() {
        assert_eq!(
            windows_cmdline(&[r"C:\Program Files\Tofu\TofuRemote.exe".into()]),
            r#""C:\Program Files\Tofu\TofuRemote.exe""#
        );
        assert_eq!(
            windows_cmdline(&[
                r"C:\Program Files\Python\python.exe".into(),
                "-m".into(),
                "desktop.launcher".into(),
            ]),
            r#""C:\Program Files\Python\python.exe" -m desktop.launcher"#
        );
        assert_eq!(
            windows_cmdline(&[r"C:\dir with space\".into()]),
            r#""C:\dir with space\\""#
        );
        assert_eq!(windows_cmdline(&[r#"a"b"#.into()]), r#"a\"b"#);
        assert_eq!(windows_cmdline(&["".into()]), r#""""#);
    }

    #[test]
    fn file_entry_publish_reinstall_disable_and_refuse_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("autostart").join("tofu-agent.desktop");
        let body = render_desktop_entry(&["/opt/Tofu space/TofuRemote".into()], "/opt").unwrap();

        apply_file_entry(&target, true, Some(body.as_bytes())).unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), body);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&target).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }

        // Reinstall is idempotent.
        apply_file_entry(&target, true, Some(body.as_bytes())).unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), body);

        // Disable is idempotent.
        apply_file_entry(&target, false, None).unwrap();
        apply_file_entry(&target, false, None).unwrap();
        assert!(!target.exists());

        // Symlink refused for both enable and disable without touching target.
        #[cfg(unix)]
        {
            let other = dir.path().join("unrelated");
            fs::write(&other, "keep").unwrap();
            std::os::unix::fs::symlink(&other, &target).unwrap();
            let err_enable = apply_file_entry(&target, true, Some(body.as_bytes())).unwrap_err();
            assert_eq!(err_enable.kind(), "value");
            assert!(err_enable.message().contains("symlink"));
            let err_disable = apply_file_entry(&target, false, None).unwrap_err();
            assert_eq!(err_disable.kind(), "value");
            assert!(err_disable.message().contains("symlink"));
            assert_eq!(fs::read_to_string(&other).unwrap(), "keep");
        }
    }

    #[test]
    fn linux_systemd_unit_and_file_backends_operate_strictly_inside_temp_home() {
        let fake_home = tempfile::tempdir().unwrap();
        let argv = vec![
            "/opt/Tofu App/tofu".to_owned(),
            "desktop".to_owned(),
            "--no-browser".to_owned(),
        ];

        // 1. Linux .desktop backend inside temp home
        let desktop = FileAutostartBackend::linux_desktop(fake_home.path().to_path_buf(), None);
        assert_eq!(desktop.kind(), AutostartKind::LinuxDesktop);
        assert!(!desktop.status().unwrap().enabled);
        let enabled = desktop.enable(&argv, "/work/dir").unwrap();
        assert!(enabled.enabled);
        assert!(desktop.entry_path().unwrap().is_file());
        assert!(desktop.status().unwrap().enabled);
        let disabled = desktop.disable().unwrap();
        assert!(!disabled.enabled);
        assert!(!desktop.entry_path().unwrap().exists());

        // 2. Linux systemd user unit backend inside temp home
        let systemd = FileAutostartBackend::linux_systemd(fake_home.path().to_path_buf(), None);
        assert_eq!(systemd.kind(), AutostartKind::LinuxSystemdUser);
        assert!(!systemd.status().unwrap().enabled);
        let st = systemd.enable(&argv, "/work/dir").unwrap();
        assert!(st.enabled);
        let unit_path = systemd.entry_path().unwrap();
        let unit_text = fs::read_to_string(&unit_path).unwrap();
        assert!(unit_text.contains("[Unit]\nDescription=Tofu Desktop Companion\n"));
        assert!(
            unit_text.contains("ExecStart=\"/opt/Tofu App/tofu\" \"desktop\" \"--no-browser\"\n")
        );
        assert!(unit_text.contains("WorkingDirectory=\"/work/dir\"\n"));
        assert!(unit_text.contains("WantedBy=default.target\n"));
        #[cfg(unix)]
        {
            let wants_link = unit_path
                .parent()
                .unwrap()
                .join("default.target.wants")
                .join(SYSTEMD_UNIT_NAME);
            assert!(
                fs::symlink_metadata(&wants_link)
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                "enable must create default.target.wants symlink"
            );
            assert_eq!(
                fs::read_link(&wants_link).unwrap(),
                PathBuf::from(format!("../{SYSTEMD_UNIT_NAME}"))
            );
            assert!(systemd.status().unwrap().enabled);
            // Idempotent re-enable replaces wants symlink cleanly.
            assert!(systemd.enable(&argv, "/work/dir").unwrap().enabled);
        }
        assert!(!systemd.disable().unwrap().enabled);
        #[cfg(unix)]
        {
            let wants_link = unit_path
                .parent()
                .unwrap()
                .join("default.target.wants")
                .join(SYSTEMD_UNIT_NAME);
            assert!(fs::symlink_metadata(&wants_link).is_err());
            assert!(!systemd.status().unwrap().enabled);
        }

        // 3. macOS LaunchAgent backend inside temp home
        let macos = FileAutostartBackend::macos_launchagent(fake_home.path().to_path_buf());
        assert_eq!(macos.kind(), AutostartKind::MacosLaunchAgent);
        assert!(!macos.status().unwrap().enabled);
        let mac_st = macos.enable(&argv, "/Users/demo").unwrap();
        assert!(mac_st.enabled);
        assert_eq!(mac_st.platform, "macos");
        let plist = fs::read_to_string(macos.entry_path().unwrap()).unwrap();
        assert!(plist.contains("<string>/opt/Tofu App/tofu</string>"));
        assert!(!macos.disable().unwrap().enabled);
    }

    #[test]
    fn windows_registry_backend_round_trips_with_in_memory_store() {
        use std::collections::HashMap;
        use std::sync::Mutex;

        #[derive(Default)]
        struct MemRegistry(Mutex<HashMap<(String, String), String>>);

        impl WindowsRegistryStore for MemRegistry {
            fn get_string(&self, key: &str, value: &str) -> Result<Option<String>, AutostartError> {
                Ok(self
                    .0
                    .lock()
                    .unwrap()
                    .get(&(key.to_owned(), value.to_owned()))
                    .cloned())
            }
            fn set_string(&self, key: &str, value: &str, data: &str) -> Result<(), AutostartError> {
                self.0
                    .lock()
                    .unwrap()
                    .insert((key.to_owned(), value.to_owned()), data.to_owned());
                Ok(())
            }
            fn delete_value(&self, key: &str, value: &str) -> Result<(), AutostartError> {
                self.0
                    .lock()
                    .unwrap()
                    .remove(&(key.to_owned(), value.to_owned()));
                Ok(())
            }
        }

        let backend = WindowsRegistryAutostartBackend::new(MemRegistry::default());
        assert_eq!(backend.kind(), AutostartKind::WindowsRegistry);
        assert!(!backend.status().unwrap().enabled);

        let st = backend
            .enable(
                &[
                    r"C:\Program Files\Tofu\tofu.exe".into(),
                    "desktop".into(),
                    "--no-browser".into(),
                ],
                r"C:\Program Files\Tofu",
            )
            .unwrap();
        assert!(st.enabled);
        assert_eq!(st.platform, "windows");
        assert_eq!(
            backend
                .store()
                .get_string(RUN_KEY, RUN_VALUE)
                .unwrap()
                .as_deref(),
            Some(r#""C:\Program Files\Tofu\tofu.exe" desktop --no-browser"#)
        );
        assert!(backend.status().unwrap().enabled);

        assert!(!backend.disable().unwrap().enabled);
        assert!(!backend.status().unwrap().enabled);

        let err = backend.enable(&[], "").unwrap_err();
        assert_eq!(err.kind(), "value");
    }
}
