//! Unified bilingual desktop UI locale detection (`TOFU_LANG` -> OS locale -> POSIX -> EN).

#[cfg(target_os = "macos")]
use std::process::{Command, Stdio};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DesktopLang {
    En,
    Zh,
}

impl DesktopLang {
    pub fn is_zh(self) -> bool {
        self == DesktopLang::Zh
    }

    pub fn html_lang(self) -> &'static str {
        match self {
            DesktopLang::Zh => "zh-CN",
            DesktopLang::En => "en",
        }
    }
}

pub fn lang_of(raw: &str) -> Option<DesktopLang> {
    let norm = raw.trim().to_ascii_lowercase().replace(['-', ' '], "_");
    if norm.is_empty() {
        None
    } else if norm.starts_with("zh") || norm.starts_with("chinese") {
        Some(DesktopLang::Zh)
    } else {
        Some(DesktopLang::En)
    }
}

/// Detect the desktop UI language using one shared precedence across the
/// launcher, splash/join dialogs, and system tray:
/// `TOFU_LANG`, then OS user locale, then `LC_ALL`/`LC_MESSAGES`/`LANG`, else EN.
pub fn detect_lang() -> DesktopLang {
    if let Ok(explicit) = std::env::var("TOFU_LANG") {
        if let Some(lang) = lang_of(&explicit) {
            return lang;
        }
    }
    if let Some(os) = os_locale().as_deref().and_then(lang_of) {
        return os;
    }
    for key in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(raw) = std::env::var(key) {
            if let Some(lang) = lang_of(&raw) {
                return lang;
            }
        }
    }
    DesktopLang::En
}

#[cfg(windows)]
fn os_locale() -> Option<String> {
    crate::windows::user_locale_name()
}

#[cfg(target_os = "macos")]
fn os_locale() -> Option<String> {
    let output = Command::new("defaults")
        .args(["read", "-g", "AppleLocale"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!text.is_empty()).then_some(text)
}

#[cfg(not(any(windows, target_os = "macos")))]
fn os_locale() -> Option<String> {
    None
}
