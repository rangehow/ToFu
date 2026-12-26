//! Windows `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` autostart backend.

#[cfg(windows)]
use super::platform_name;
use super::{AutostartBackend, AutostartError, AutostartKind, AutostartStatus, RUN_KEY, RUN_VALUE};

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

#[cfg(windows)]
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
fn windows_entry_label() -> String {
    format!(r"HKCU\{RUN_KEY}\{RUN_VALUE}")
}

#[cfg(windows)]
pub(super) fn status() -> Result<AutostartStatus, AutostartError> {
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
pub(super) fn enable(argv: &[String], _cwd: &str) -> Result<AutostartStatus, AutostartError> {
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
pub(super) fn disable() -> Result<AutostartStatus, AutostartError> {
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
