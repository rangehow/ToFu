//! Per-user login startup of the Tofu desktop app across Linux, macOS, and Windows.
//!
//! Single Rust authority replacing `desktop/autostart.py`'s OS-specific code:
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

/// Resolve the macOS LaunchAgent plist path.
pub fn macos_entry_path(home: &Path) -> PathBuf {
    home.join("Library")
        .join("LaunchAgents")
        .join(format!("{LABEL}.plist"))
}

/// Double-layer XDG `.desktop` `Exec=` argument quoting matching `desktop/autostart.py`.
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
}
