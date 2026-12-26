//! Linux (XDG `.desktop` / systemd user unit) and macOS (LaunchAgent `.plist`) autostart backends.

#[cfg(any(target_os = "linux", target_os = "macos"))]
use super::platform_name;
use super::{
    AutostartBackend, AutostartError, AutostartKind, AutostartStatus, LABEL, SYSTEMD_UNIT_NAME,
};
use crate::config;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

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

/// Double-layer XDG `.desktop` `Exec=` argument quoting.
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

    #[cfg(unix)]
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
pub(super) fn status() -> Result<AutostartStatus, AutostartError> {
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
pub(super) fn enable(argv: &[String], cwd: &str) -> Result<AutostartStatus, AutostartError> {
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
pub(super) fn disable() -> Result<AutostartStatus, AutostartError> {
    let target = platform_entry_path()?;
    apply_file_entry(&target, false, None)?;
    Ok(AutostartStatus {
        supported: true,
        enabled: false,
        platform: platform_name(),
        entry: Some(target.display().to_string()),
    })
}
