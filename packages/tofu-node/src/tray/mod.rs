//! `tofu node --tray`: the node's system-tray surface.
//!
//! Port of the node parts of `desktop/launcher::_run_tray`,
//! `desktop/role_window` (link verdicts) and `desktop/connect_ui` (the
//! join dialog): one row per joined server with its link status, "Join a
//! server…" (a native input dialog), leaving a server, the permission tiers,
//! Computer Control on/off, "Connect through browser" (opens the server's
//! `#tofu-agent-relay` page) and Quit. Strings come from the shared bilingual
//! UI strings contract (`contracts/desktop_ui_strings_v1.json`, embedded by
//! build.rs). Toggles change the shared permission set in place (every link
//! re-declares it on its next poll) and persist in the config file's
//! `computer_control` blob, the keys of the launcher's
//! `_persist_cc_state`/`_restore_cc_state`.
//!
//! The menu is a pure model ([`menu`]) rendered by a platform backend:
//! StatusNotifierItem + com.canonical.dbusmenu over D-Bus on Linux (`sni.rs`),
//! `tray-icon` on macOS and Windows (`native.rs`). Every action runs on its
//! own thread, never on the backend's event thread.

use crate::autostart;
use crate::companion::{
    self, CompanionUpdateRequest, CompanionUpdateService, HotkeySpec, LocalServerConfig,
    LocalServerController, QuickAskBridge, ServerHealthState,
};
use crate::config;
use crate::contract;
use crate::links::{LinkRow, NodeLinks};
use crate::log;
use crate::permissions::{Permissions, SharedPermissions};
use crate::poll::Status;
use crate::util::Stop;
use serde_json::{json, Map, Value};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

mod icon;
#[cfg(any(target_os = "macos", windows))]
mod native;
#[cfg(target_os = "linux")]
mod sni;

include!(concat!(env!("OUT_DIR"), "/tray_strings.rs"));

/// The tier toggles the tray offers, in the contract's order.
pub const TIERS: &[(&str, &str)] = &[
    ("write", "desktop.tray.permWrite"),
    ("exec", "desktop.tray.permExec"),
    ("gui", "desktop.tray.permGui"),
    ("egress", "desktop.tray.permEgress"),
    ("codex_login", "desktop.tray.permCodexLogin"),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lang {
    En,
    Zh,
}

/// `_tk_theme.t`: missing key → the key; missing translation → English.
pub fn t(key: &str, lang: Lang) -> String {
    match STRINGS.iter().find(|(k, _, _)| *k == key) {
        None => key.to_string(),
        Some((_, en, zh)) => match lang {
            Lang::Zh if !zh.is_empty() => zh.to_string(),
            _ => en.to_string(),
        },
    }
}

fn fill(key: &str, lang: Lang, fields: &[(&str, &str)]) -> String {
    let mut text = t(key, lang);
    for (name, value) in fields {
        text = text.replace(&format!("{{{name}}}"), value);
    }
    text
}

fn lang_of(value: &str) -> Option<Lang> {
    let value = value.trim().to_ascii_lowercase().replace(['-', ' '], "_");
    if value.is_empty() {
        None
    } else if value.starts_with("zh") || value.starts_with("chinese") {
        Some(Lang::Zh)
    } else {
        Some(Lang::En)
    }
}

/// `_tk_theme.detect_lang`: `TOFU_LANG`, then the OS locale, then English.
pub fn detect_lang() -> Lang {
    let env = |name: &str| std::env::var(name).unwrap_or_default();
    let tofu = env("TOFU_LANG").trim().to_ascii_lowercase();
    if tofu.starts_with("zh") {
        return Lang::Zh;
    }
    if tofu.starts_with("en") {
        return Lang::En;
    }
    if let Some(lang) = os_locale().as_deref().and_then(lang_of) {
        return lang;
    }
    ["LC_ALL", "LC_MESSAGES", "LANG"]
        .iter()
        .find_map(|name| lang_of(&env(name)))
        .unwrap_or(Lang::En)
}

#[cfg(windows)]
fn os_locale() -> Option<String> {
    use windows_sys::Win32::Globalization::GetUserDefaultLocaleName;
    let mut buffer = [0u16; 85];
    // SAFETY: the buffer outlives the call and its length is passed.
    let written = unsafe { GetUserDefaultLocaleName(buffer.as_mut_ptr(), buffer.len() as i32) };
    (written > 1).then(|| String::from_utf16_lossy(&buffer[..written as usize - 1]))
}

#[cfg(target_os = "macos")]
fn os_locale() -> Option<String> {
    let mut cmd = Command::new("defaults");
    cmd.args(["read", "-g", "AppleLocale"]);
    let out = crate::util::run_short_probe(cmd)
        .ok()
        .filter(|o| !o.timed_out)?;
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string()).filter(|s| !s.is_empty())
}

#[cfg(not(any(windows, target_os = "macos")))]
fn os_locale() -> Option<String> {
    None
}

/// What a menu entry does when chosen.
#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    Open(String),
    OpenInBrowser(String),
    CopyUrl(String),
    QuickAsk,
    ClipboardToChat,
    ScreenToChat,
    RestartLocalServer,
    OpenLogs,
    CheckUpdates,
    ApplyUpdate(String),
    ToggleAutostart,
    ToggleComputerControl,
    TogglePermission(&'static str),
    AddShareRoot,
    RemoveShareRoot(String),
    Join,
    BrowserRelay(String),
    Leave(String),
    Quit,
}

/// One entry of the platform-neutral menu model.
#[derive(Clone, Debug, PartialEq)]
pub enum Item {
    Button {
        label: String,
        enabled: bool,
        action: Option<Action>,
    },
    Check {
        label: String,
        enabled: bool,
        checked: bool,
        action: Action,
    },
    Submenu {
        label: String,
        children: Vec<Item>,
    },
    Separator,
}

/// Companion state surfaced in the system tray menu alongside paired node links.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompanionTrayState {
    pub hotkey: String,
    pub autostart_supported: bool,
    pub autostart_enabled: bool,
    pub server_health: Option<ServerHealthState>,
    pub available_update_tag: Option<String>,
}

impl Default for CompanionTrayState {
    fn default() -> Self {
        Self {
            hotkey: companion::default_quick_ask_hotkey().display(),
            autostart_supported: autostart::supported(),
            autostart_enabled: false,
            server_health: None,
            available_update_tag: None,
        }
    }
}

/// The facts the menu shows.
pub struct View {
    pub lang: Lang,
    pub computer_control: bool,
    pub permissions: Permissions,
    pub share_roots: Vec<(String, String)>,
    pub rows: Vec<LinkRow>,
    /// The page "Open Tofu" opens: the local server, else the first joined one.
    pub open_url: Option<String>,
    /// Daily-driver companion controls (Quick Ask, local server, updates, autostart).
    pub companion: Option<CompanionTrayState>,
}

/// `role_window._link_status_text` for one joined server, plus the pending
/// verdict with the fingerprint both ends show.
pub fn status_text(row: &LinkRow, lang: Lang) -> String {
    if row.state == "revoked" {
        return t("desktop.tray.stAuth", lang);
    }
    if row.state == "conflict" {
        return fill("desktop.tray.stError", lang, &[("detail", "conflict")]);
    }
    if !row.enabled {
        return t("desktop.tray.stOff", lang);
    }
    match &row.last_status {
        None => t("desktop.tray.stStarting", lang),
        Some(Status::Ok { via_browser: true }) => t("desktop.tray.stOkBrowser", lang),
        Some(Status::Ok { via_browser: false }) => t("desktop.tray.stOk", lang),
        Some(Status::Pending(fingerprint)) => {
            let print = if fingerprint.is_empty() {
                row.fingerprint.as_str()
            } else {
                fingerprint.as_str()
            };
            fill("desktop.tray.stPending", lang, &[("fingerprint", print)])
        }
        Some(Status::Auth) => t("desktop.tray.stAuth", lang),
        Some(Status::Proxy) => t("desktop.tray.stProxy", lang),
        Some(Status::Unreachable) => t("desktop.tray.stUnreachable", lang),
        Some(Status::Http(code)) => {
            fill("desktop.tray.stHttp", lang, &[("code", &code.to_string())])
        }
        Some(Status::Conflict { reason }) => {
            let detail = if reason.is_empty() {
                "conflict"
            } else {
                reason
            };
            fill("desktop.tray.stError", lang, &[("detail", detail)])
        }
    }
}

/// The tray menu for `view` (the launcher's order, node items only).
pub fn menu(view: &View) -> Vec<Item> {
    let lang = view.lang;
    let mut items = Vec::new();
    if let Some(url) = &view.open_url {
        items.push(Item::Button {
            label: t("desktop.tray.open", lang),
            enabled: true,
            action: Some(Action::Open(url.clone())),
        });
        if view.companion.is_some() {
            items.push(Item::Button {
                label: t("desktop.tray.openInBrowser", lang),
                enabled: true,
                action: Some(Action::OpenInBrowser(url.clone())),
            });
        }
        items.push(Item::Separator);
    }
    if let Some(comp) = &view.companion {
        let is_zh = lang == Lang::Zh;
        let quick_ask_label = if comp.hotkey.is_empty() {
            if is_zh {
                "快速提问…".to_owned()
            } else {
                "Quick Ask…".to_owned()
            }
        } else {
            fill("desktop.tray.quickAsk", lang, &[("hotkey", &comp.hotkey)])
        };
        items.push(Item::Button {
            label: quick_ask_label,
            enabled: true,
            action: Some(Action::QuickAsk),
        });
        items.push(Item::Button {
            label: t("desktop.tray.clipboardToChat", lang),
            enabled: true,
            action: Some(Action::ClipboardToChat),
        });
        items.push(Item::Button {
            label: t("desktop.tray.screenToChat", lang),
            enabled: true,
            action: Some(Action::ScreenToChat),
        });
        items.push(Item::Separator);
        let status_label = comp
            .server_health
            .unwrap_or(ServerHealthState::Stopped)
            .display_label(is_zh);
        let mut local_children = vec![Item::Button {
            label: fill(
                "desktop.tray.serverHealth",
                lang,
                &[("status", status_label)],
            ),
            enabled: false,
            action: None,
        }];
        if let Some(url) = &view.open_url {
            local_children.push(Item::Button {
                label: fill("desktop.tray.addressInfo", lang, &[("url", url)]),
                enabled: false,
                action: None,
            });
            local_children.push(Item::Button {
                label: t("desktop.tray.copyUrl", lang),
                enabled: true,
                action: Some(Action::CopyUrl(url.clone())),
            });
            local_children.push(Item::Separator);
        }
        local_children.push(Item::Button {
            label: t("desktop.tray.restartServer", lang),
            enabled: true,
            action: Some(Action::RestartLocalServer),
        });
        local_children.push(Item::Button {
            label: t("desktop.tray.openLogs", lang),
            enabled: true,
            action: Some(Action::OpenLogs),
        });
        items.push(Item::Submenu {
            label: t("desktop.tray.localServer", lang),
            children: local_children,
        });
        if let Some(tag) = &comp.available_update_tag {
            items.push(Item::Button {
                label: fill("desktop.tray.applyUpdate", lang, &[("tag", tag)]),
                enabled: true,
                action: Some(Action::ApplyUpdate(tag.clone())),
            });
        } else {
            items.push(Item::Button {
                label: t("desktop.tray.checkUpdates", lang),
                enabled: true,
                action: Some(Action::CheckUpdates),
            });
        }
        if comp.autostart_supported {
            items.push(Item::Check {
                label: t("desktop.tray.autostart", lang),
                enabled: true,
                checked: comp.autostart_enabled,
                action: Action::ToggleAutostart,
            });
        }
        items.push(Item::Separator);
    }
    items.push(Item::Check {
        label: t("desktop.tray.enableCC", lang),
        enabled: true,
        checked: view.computer_control,
        action: Action::ToggleComputerControl,
    });
    items.push(Item::Submenu {
        label: t("desktop.tray.permissions", lang),
        children: TIERS
            .iter()
            .map(|(tier, key)| Item::Check {
                label: t(key, lang),
                // Tier toggles mean something only while the node runs.
                enabled: view.computer_control,
                checked: view.permissions.allows(tier),
                action: Action::TogglePermission(tier),
            })
            .collect(),
    });
    let mut folder_children: Vec<Item> = view
        .share_roots
        .iter()
        .map(|(name, path)| {
            let remove_label = if lang == Lang::Zh {
                format!("移除 {name}")
            } else {
                format!("Remove {name}")
            };
            Item::Submenu {
                label: format!("{name} — {path}"),
                children: vec![Item::Button {
                    label: remove_label,
                    enabled: true,
                    action: Some(Action::RemoveShareRoot(name.clone())),
                }],
            }
        })
        .collect();
    if folder_children.is_empty() {
        folder_children.push(Item::Button {
            label: t("desktop.tray.noServers", lang),
            enabled: false,
            action: None,
        });
    }
    folder_children.push(Item::Separator);
    folder_children.push(Item::Button {
        label: if lang == Lang::Zh {
            "添加目录…".to_owned()
        } else {
            "Add folder…".to_owned()
        },
        enabled: true,
        action: Some(Action::AddShareRoot),
    });
    items.push(Item::Submenu {
        label: if lang == Lang::Zh {
            "共享目录".to_owned()
        } else {
            "Shared folders".to_owned()
        },
        children: folder_children,
    });
    items.push(Item::Button {
        label: t("desktop.tray.join", lang),
        enabled: true,
        action: Some(Action::Join),
    });
    let mut servers: Vec<Item> = Vec::new();
    for row in view.rows.iter().filter(|row| row.local) {
        let local_label = if lang == Lang::Zh {
            format!("本地桌面 ({})", row.label)
        } else {
            format!("Local desktop ({})", row.label)
        };
        servers.push(Item::Button {
            label: fill(
                "desktop.tray.serverRow",
                lang,
                &[("label", &local_label), ("status", &status_text(row, lang))],
            ),
            enabled: true,
            action: Some(Action::Open(row.url.clone())),
        });
    }
    for row in view.rows.iter().filter(|row| !row.local) {
        servers.push(Item::Submenu {
            label: fill(
                "desktop.tray.serverRow",
                lang,
                &[("label", &row.label), ("status", &status_text(row, lang))],
            ),
            children: vec![
                Item::Button {
                    label: t("desktop.tray.open", lang),
                    enabled: true,
                    action: Some(Action::Open(row.url.clone())),
                },
                Item::Button {
                    label: t("desktop.tray.browserRelay", lang),
                    enabled: true,
                    action: Some(Action::BrowserRelay(row.url.clone())),
                },
                Item::Button {
                    label: fill("desktop.tray.leave", lang, &[("label", &row.label)]),
                    enabled: true,
                    action: Some(Action::Leave(row.id.clone())),
                },
            ],
        });
    }
    items.push(Item::Submenu {
        label: t("desktop.tray.servers", lang),
        children: if servers.is_empty() {
            vec![Item::Button {
                label: t("desktop.tray.noServers", lang),
                enabled: false,
                action: None,
            }]
        } else {
            servers
        },
    });
    items.push(Item::Separator);
    items.push(Item::Button {
        label: t("desktop.tray.quit", lang),
        enabled: true,
        action: Some(Action::Quit),
    });
    items
}

/// `_tk_theme.reason_text`.
fn reason_text(token: &str, lang: Lang) -> String {
    if let Some(code) = token.strip_prefix("http_") {
        return fill("desktop.reason.http", lang, &[("code", code)]);
    }
    let key = match token {
        "unreachable" => "desktop.reason.unreachable",
        "timeout" => "desktop.reason.timeout",
        "error" => "desktop.reason.error",
        "not_tofu" => "desktop.reason.notTofu",
        "bad_response" => "desktop.reason.badResponse",
        other => return other.to_string(),
    };
    t(key, lang)
}

/// `_tk_theme.join_error_text` for a coded join refusal.
pub fn join_error_text(code: &str, lang: Lang) -> String {
    let key = match code {
        "not_a_pairing_link" | "bad_secret" | "too_many_parts" => "desktop.join.errNotALink",
        "missing_parts" => "desktop.join.errMissingParts",
        "bad_url" => "desktop.join.errBadUrl",
        "invalid_code" => "desktop.join.errInvalidCode",
        "rate_limited" => "desktop.join.errRateLimited",
        "browser_unavailable" => "desktop.join.errBrowserUnavailable",
        "" => return String::new(),
        other => {
            return fill(
                "desktop.join.errUnreachable",
                lang,
                &[("reason", &reason_text(other, lang))],
            )
        }
    };
    t(key, lang)
}

/// The persisted `computer_control` blob: `(enabled, allow_* map)`. A fresh
/// install (or a malformed blob) is `(false, {})`.
pub fn load_computer_control(cfg: &Map<String, Value>) -> (bool, Map<String, Value>) {
    let Some(cc) = cfg.get("computer_control").and_then(Value::as_object) else {
        return (false, Map::new());
    };
    let keys: Vec<&str> = contract::permission_keys()
        .values()
        .filter_map(Value::as_str)
        .collect();
    let perms = cc
        .get("perms")
        .and_then(Value::as_object)
        .map(|saved| {
            saved
                .iter()
                .filter(|(k, _)| keys.contains(&k.as_str()))
                .map(|(k, v)| (k.clone(), Value::Bool(v.as_bool().unwrap_or(false))))
                .collect()
        })
        .unwrap_or_default();
    (
        cc.get("enabled").and_then(Value::as_bool).unwrap_or(false),
        perms,
    )
}

/// Merge saved `allow_*` switches over `permissions`; unsaved tiers keep
/// their current (deny-by-default) value.
pub fn restore_permissions(permissions: &mut Permissions, saved: &Map<String, Value>) {
    for (tier, key) in contract::permission_keys() {
        if let Some(on) = key
            .as_str()
            .and_then(|k| saved.get(k))
            .and_then(Value::as_bool)
        {
            permissions.set(tier, on);
        }
    }
}

/// Persist the tray's state; called only from explicit user actions, never
/// from startup or quit, so neither can erase what the user chose.
pub fn save_computer_control(enabled: bool, permissions: &Permissions) -> Result<(), String> {
    let state = json!({"enabled": enabled, "perms": Value::Object(permissions.as_allow_map())});
    config::update(
        |cfg| {
            cfg.insert("computer_control".into(), state);
        },
        |_| true,
    )
}

#[cfg(windows)]
fn hide_console(command: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    command.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn hide_console(_command: &mut Command) {}

#[cfg(windows)]
fn wide_nul(text: &str) -> Vec<u16> {
    text.chars()
        .map(|ch| if ch == '\0' { ' ' } else { ch })
        .collect::<String>()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect()
}

#[cfg(windows)]
fn shell_execute_open(target: &str) -> bool {
    #[link(name = "shell32")]
    extern "system" {
        fn ShellExecuteW(
            hwnd: *mut std::ffi::c_void,
            operation: *const u16,
            file: *const u16,
            parameters: *const u16,
            directory: *const u16,
            show_cmd: i32,
        ) -> isize;
    }
    const SW_SHOWNORMAL: i32 = 1;
    let op_w = wide_nul("open");
    let target_w = wide_nul(target);
    // SAFETY: NUL-terminated UTF-16 strings alive across the Win32 call.
    let rc = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            op_w.as_ptr(),
            target_w.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    rc > 32
}

fn prefer_app_window() -> bool {
    !matches!(
        std::env::var("TOFU_DESKTOP_WINDOW_MODE")
            .ok()
            .map(|s| s.trim().to_ascii_lowercase())
            .as_deref(),
        Some("browser" | "tab" | "default")
    )
}

fn is_loopback_http_url(url: &str) -> bool {
    url.starts_with("http://127.0.0.1:")
        || url.starts_with("http://localhost:")
        || url.starts_with("http://[::1]:")
}

fn discover_chromium_browser() -> Option<std::path::PathBuf> {
    #[cfg(windows)]
    {
        let mut roots = Vec::new();
        for key in ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"] {
            if let Ok(val) = std::env::var(key) {
                let trimmed = val.trim();
                if !trimmed.is_empty() {
                    roots.push(std::path::PathBuf::from(trimmed));
                }
            }
        }
        for rel in [
            r"Google\Chrome\Application\chrome.exe",
            r"Microsoft\Edge\Application\msedge.exe",
            r"BraveSoftware\Brave-Browser\Application\brave.exe",
        ] {
            for root in &roots {
                let cand = root.join(rel);
                if cand.is_file() {
                    return Some(cand);
                }
            }
        }
        None
    }
    #[cfg(target_os = "macos")]
    {
        for path in [
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
            "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
            "/Applications/Chromium.app/Contents/MacOS/Chromium",
        ] {
            let p = std::path::PathBuf::from(path);
            if p.is_file() {
                return Some(p);
            }
        }
        None
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let path_var = std::env::var_os("PATH")?;
        for name in [
            "google-chrome",
            "google-chrome-stable",
            "microsoft-edge",
            "microsoft-edge-stable",
            "chromium",
            "chromium-browser",
            "brave-browser",
        ] {
            for dir in std::env::split_paths(&path_var) {
                let cand = dir.join(name);
                if cand.is_file() {
                    return Some(cand);
                }
            }
        }
        None
    }
}

fn decorate_desktop_app_url(url: &str) -> String {
    let (without_hash, hash) = match url.split_once('#') {
        Some((head, tail)) => (head, Some(tail)),
        None => (url, None),
    };
    let already_has_flag = without_hash
        .split_once('?')
        .is_some_and(|(_, q)| q.split('&').any(|pair| pair == "desktop=1"));
    if already_has_flag {
        return url.to_owned();
    }
    let sep = if without_hash.contains('?') { '&' } else { '?' };
    match hash {
        Some(h) => format!("{without_hash}{sep}desktop=1#{h}"),
        None => format!("{without_hash}{sep}desktop=1"),
    }
}

fn compute_tray_workspace_geometry() -> (i32, i32, i32, i32) {
    #[cfg(windows)]
    let (ax, ay, aw, ah) = {
        use windows_sys::Win32::Foundation::RECT;
        use windows_sys::Win32::Graphics::Gdi::{GetDC, GetDeviceCaps, ReleaseDC, LOGPIXELSX};
        use windows_sys::Win32::UI::WindowsAndMessaging::{SystemParametersInfoW, SPI_GETWORKAREA};
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        let ok = unsafe {
            SystemParametersInfoW(SPI_GETWORKAREA, 0, (&mut rect as *mut RECT).cast(), 0)
        };
        if ok != 0 && rect.right > rect.left && rect.bottom > rect.top {
            let dpi = unsafe {
                let dc = GetDC(std::ptr::null_mut());
                if dc.is_null() {
                    96
                } else {
                    let px = GetDeviceCaps(dc, LOGPIXELSX);
                    ReleaseDC(std::ptr::null_mut(), dc);
                    if (72..=480).contains(&px) {
                        px
                    } else {
                        96
                    }
                }
            };
            let s = |v: i32| ((i64::from(v) * 96) / i64::from(dpi)) as i32;
            (
                s(rect.left),
                s(rect.top),
                s(rect.right - rect.left),
                s(rect.bottom - rect.top),
            )
        } else {
            (0, 0, 1536, 864)
        }
    };
    #[cfg(not(windows))]
    let (ax, ay, aw, ah) = (0, 0, 1536, 864);

    let max_w = (aw - 32).max(760);
    let max_h = (ah - 28).max(540);
    let mut w = (((i64::from(aw) * 84) / 100) as i32).clamp(1040.min(max_w), 1480.min(max_w));
    let mut h = (((i64::from(ah) * 88) / 100) as i32).clamp(660.min(max_h), 920.min(max_h));
    let max_ratio_w = ((i64::from(h) * 172) / 100) as i32;
    if w > max_ratio_w {
        w = max_ratio_w.max(960.min(max_w));
    }
    let max_ratio_h = ((i64::from(w) * 100) / 142) as i32;
    if h > max_ratio_h && max_ratio_h >= 600.min(max_h) {
        h = max_ratio_h;
    }
    let x = (ax + (aw - w) / 2).max(ax);
    let y = (ay + ((ah - h) * 46) / 100).max(ay);
    (w, h, x, y)
}

/// Open `url` directly in the user's default browser tab (bypassing standalone
/// app-window mode so users can switch cleanly between Desktop App and Browser).
pub fn open_url_in_browser(url: &str) {
    #[cfg(windows)]
    {
        if (url.starts_with("http://") || url.starts_with("https://")) && shell_execute_open(url) {
            return;
        }
    }
    let mut command = if cfg!(windows) {
        let mut c = Command::new("rundll32");
        c.args(["url.dll,FileProtocolHandler", url]);
        hide_console(&mut c);
        c
    } else if cfg!(target_os = "macos") {
        let mut c = Command::new("open");
        c.arg(url);
        c
    } else {
        let mut c = Command::new("xdg-open");
        c.arg(url);
        c
    };
    if let Err(error) = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        log::warn(&format!("could not open {url}: {error}"));
    }
}

/// Open a URL with the unified desktop surface (standalone app window for the
/// local Tofu workspace when available, else the OS default browser).
pub fn open_url(url: &str) {
    if prefer_app_window() && is_loopback_http_url(url) {
        if let Some(browser) = discover_chromium_browser() {
            let launch_url = decorate_desktop_app_url(url);
            let (w, h, x, y) = compute_tray_workspace_geometry();
            let mut cmd = Command::new(browser);
            cmd.arg(format!("--app={launch_url}"))
                .arg(format!("--window-size={w},{h}"))
                .arg(format!("--window-position={x},{y}"))
                .arg("--new-window")
                .arg("--no-first-run")
                .arg("--no-default-browser-check")
                .arg("--disable-extensions")
                .arg("--disable-sync")
                .arg("--disable-default-apps")
                .arg("--disable-component-extensions-with-background-pages")
                .arg("--disable-features=Translate,msEdgeSidebarV2,EdgeDiscover,msEdgeMiniMenu,HubApps")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            if let Ok(profile) = std::env::var("TOFU_DESKTOP_SHELL_PROFILE") {
                let trimmed = profile.trim();
                if !trimmed.is_empty() {
                    let _ = std::fs::create_dir_all(std::path::Path::new(trimmed).join("Default"));
                    cmd.arg(format!("--user-data-dir={trimmed}"));
                }
            }
            #[cfg(target_os = "linux")]
            cmd.arg("--class=Tofu");
            hide_console(&mut cmd);
            if cmd.spawn().is_ok() {
                return;
            }
        }
    }
    open_url_in_browser(url);
}

fn found(program: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(program).is_file()))
}

/// Text answered by a dialog command; `None` when cancelled or unavailable.
fn answered(command: &mut Command) -> Option<String> {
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

/// A native one-line input dialog (zenity/kdialog, osascript, PowerShell).
pub fn prompt(title: &str, text: &str) -> Option<String> {
    if cfg!(windows) {
        let script = "Add-Type -AssemblyName Microsoft.VisualBasic; \
            [Console]::OutputEncoding = [Text.Encoding]::UTF8; \
            $r = [Microsoft.VisualBasic.Interaction]::InputBox($env:TOFU_DIALOG_TEXT, $env:TOFU_DIALOG_TITLE, ''); \
            if ($r -eq '') { exit 1 } else { Write-Output $r }";
        let mut c = Command::new("powershell");
        c.args(["-NoProfile", "-NonInteractive", "-Command", script])
            .env("TOFU_DIALOG_TEXT", text)
            .env("TOFU_DIALOG_TITLE", title);
        hide_console(&mut c);
        return answered(&mut c);
    }
    if cfg!(target_os = "macos") {
        return answered(Command::new("osascript").args([
            "-e",
            "on run argv",
            "-e",
            "text returned of (display dialog (item 1 of argv) default answer \"\" with title (item 2 of argv))",
            "-e",
            "end run",
            text,
            title,
        ]));
    }
    if found("zenity") {
        return answered(Command::new("zenity").args([
            "--entry",
            "--width=520",
            &format!("--title={title}"),
            &format!("--text={text}"),
        ]));
    }
    if found("kdialog") {
        return answered(Command::new("kdialog").args(["--title", title, "--inputbox", text]));
    }
    log::warn("no input dialog program (zenity or kdialog) is installed");
    None
}

/// A native message box for a refusal (instant Win32 `MessageBoxW` on Windows,
/// `osascript` on macOS, `zenity`/`kdialog` on Linux).
pub fn alert(title: &str, text: &str) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            MessageBoxW, MB_ICONWARNING, MB_OK, MB_SETFOREGROUND,
        };
        let title_w = wide_nul(title);
        let text_w = wide_nul(text);
        // SAFETY: NUL-terminated UTF-16 strings alive for the blocking call.
        unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                text_w.as_ptr(),
                title_w.as_ptr(),
                MB_OK | MB_ICONWARNING | MB_SETFOREGROUND,
            );
        }
    }
    #[cfg(not(windows))]
    {
        let mut command = if cfg!(target_os = "macos") {
            let mut c = Command::new("osascript");
            c.args([
                "-e",
                "on run argv",
                "-e",
                "display alert (item 2 of argv) message (item 1 of argv)",
                "-e",
                "end run",
                text,
                title,
            ]);
            c
        } else if found("zenity") {
            let mut c = Command::new("zenity");
            c.args([
                "--error",
                "--width=520",
                &format!("--title={title}"),
                &format!("--text={text}"),
            ]);
            c
        } else if found("kdialog") {
            let mut c = Command::new("kdialog");
            c.args(["--title", title, "--error", text]);
            c
        } else {
            log::warn(&format!("{title}: {text}"));
            return;
        };
        let _ = answered(&mut command);
    }
}

/// A native folder picker, falling back to a one-line path prompt.
fn pick_folder(title: &str, text: &str) -> Option<String> {
    if cfg!(windows) {
        let script = "Add-Type -AssemblyName System.Windows.Forms; \
            [Console]::OutputEncoding = [Text.Encoding]::UTF8; \
            $dlg = New-Object System.Windows.Forms.FolderBrowserDialog; \
            $dlg.Description = $env:TOFU_DIALOG_TEXT; \
            if ($dlg.ShowDialog() -eq [System.Windows.Forms.DialogResult]::OK) { Write-Output $dlg.SelectedPath } else { exit 1 }";
        let mut c = Command::new("powershell");
        c.args(["-NoProfile", "-NonInteractive", "-STA", "-Command", script])
            .env("TOFU_DIALOG_TEXT", text);
        hide_console(&mut c);
        if let Some(selected) = answered(&mut c).filter(|s| !s.is_empty()) {
            return Some(selected);
        }
        return prompt(title, text);
    }
    if cfg!(target_os = "macos") {
        if let Some(selected) = answered(Command::new("osascript").args([
            "-e",
            "on run argv",
            "-e",
            "POSIX path of (choose folder with prompt (item 1 of argv))",
            "-e",
            "end run",
            text,
        ]))
        .filter(|s| !s.is_empty())
        {
            return Some(selected);
        }
        return prompt(title, text);
    }
    if found("zenity") {
        return answered(Command::new("zenity").args([
            "--file-selection",
            "--directory",
            &format!("--title={title}"),
        ]));
    }
    if found("kdialog") {
        return answered(Command::new("kdialog").args([
            "--title",
            title,
            "--getexistingdirectory",
        ]));
    }
    prompt(title, text)
}

/// A native informational message box (e.g. "Already up to date").
pub fn notify_info(title: &str, text: &str) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            MessageBoxW, MB_ICONINFORMATION, MB_OK, MB_SETFOREGROUND,
        };
        let title_w = wide_nul(title);
        let text_w = wide_nul(text);
        // SAFETY: NUL-terminated UTF-16 strings alive for the blocking call.
        unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                text_w.as_ptr(),
                title_w.as_ptr(),
                MB_OK | MB_ICONINFORMATION | MB_SETFOREGROUND,
            );
        }
    }
    #[cfg(not(windows))]
    {
        let mut command = if cfg!(target_os = "macos") {
            let mut c = Command::new("osascript");
            c.args([
                "-e",
                "on run argv",
                "-e",
                "display dialog (item 1 of argv) with title (item 2 of argv) buttons {\"OK\"} default button \"OK\"",
                "-e",
                "end run",
                text,
                title,
            ]);
            c
        } else if found("zenity") {
            let mut c = Command::new("zenity");
            c.args([
                "--info",
                "--width=480",
                &format!("--title={title}"),
                &format!("--text={text}"),
            ]);
            c
        } else if found("kdialog") {
            let mut c = Command::new("kdialog");
            c.args(["--title", title, "--msgbox", text]);
            c
        } else {
            log::info(&format!("{title}: {text}"));
            return;
        };
        let _ = answered(&mut command);
    }
}

fn parse_share_roots_pairs(roots: &[Value]) -> Vec<(String, String)> {
    roots
        .iter()
        .filter_map(|entry| {
            let name = entry.get("name").and_then(Value::as_str)?.trim();
            let path = entry.get("path").and_then(Value::as_str)?.trim();
            (!name.is_empty() && !path.is_empty()).then(|| (name.to_owned(), path.to_owned()))
        })
        .collect()
}

fn suggest_unique_root_name(folder: &str, existing: &[(String, String)]) -> String {
    let raw = std::path::Path::new(folder)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("shared");
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '/' | '\\' | ':'))
        .take(96)
        .collect();
    let base = if cleaned.is_empty() || cleaned == "." || cleaned == ".." || cleaned.contains("..")
    {
        "shared".to_owned()
    } else {
        cleaned
    };
    if !existing.iter().any(|(name, _)| name == &base) {
        return base;
    }
    for n in 2..=999 {
        let candidate = format!("{base}-{n}");
        if !existing.iter().any(|(name, _)| name == &candidate) {
            return candidate;
        }
    }
    base
}

/// Re-render hook a backend installs; link threads call it on every change.
pub type Refresh = Arc<Mutex<Option<Box<dyn Fn() + Send + Sync>>>>;

/// The tray's state and actions, shared by every backend.
pub struct Tray {
    pub links: Arc<NodeLinks>,
    pub permissions: SharedPermissions,
    pub lang: Lang,
    computer_control: AtomicBool,
    local: Option<(String, String)>,
    companion_state: Mutex<CompanionTrayState>,
    last_share_roots: Mutex<Vec<(String, String)>>,
    refresh: Refresh,
    on_quit: Refresh,
}

impl Tray {
    /// `local`: the packaged app's own server and its process capability.
    pub fn new(
        agent_id: &str,
        permissions: SharedPermissions,
        poll_interval: f64,
        local: Option<(String, String)>,
    ) -> Arc<Self> {
        let refresh: Refresh = Arc::new(Mutex::new(None));
        let hook = refresh.clone();
        let links = Arc::new(NodeLinks::new(
            agent_id,
            permissions.clone(),
            poll_interval,
            Arc::new(move || {
                if let Some(refresh) = hook.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                    refresh();
                }
            }),
        ));
        let mut comp_state = CompanionTrayState::default();
        if let Ok(st) = autostart::status() {
            comp_state.autostart_supported = st.supported;
            comp_state.autostart_enabled = st.enabled;
        }
        let initial_roots = parse_share_roots_pairs(&config::share_roots());
        Arc::new(Self {
            links,
            permissions,
            lang: detect_lang(),
            computer_control: AtomicBool::new(false),
            local,
            companion_state: Mutex::new(comp_state),
            last_share_roots: Mutex::new(initial_roots),
            refresh,
            on_quit: Arc::new(Mutex::new(None)),
        })
    }

    pub fn set_refresh(&self, refresh: Box<dyn Fn() + Send + Sync>) {
        *self.refresh.lock().unwrap_or_else(|e| e.into_inner()) = Some(refresh);
    }

    pub fn set_quit(&self, quit: Box<dyn Fn() + Send + Sync>) {
        *self.on_quit.lock().unwrap_or_else(|e| e.into_inner()) = Some(quit);
    }

    fn refresh(&self) {
        if let Some(refresh) = self
            .refresh
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            refresh();
        }
    }

    pub fn computer_control(&self) -> bool {
        self.computer_control.load(Ordering::SeqCst)
    }

    fn persist(&self) {
        let permissions = self
            .permissions
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Err(error) = save_computer_control(self.computer_control(), &permissions) {
            log::warn(&format!(
                "Could not persist computer-control state: {error}"
            ));
        }
    }

    /// Start every link (Computer Control on); the caller decides persistence.
    pub fn enable(&self) {
        if self.computer_control.swap(true, Ordering::SeqCst) {
            return;
        }
        if let Err(error) = self.links.start(self.local.clone()) {
            log::error(&format!("Computer control failed to start: {error}"));
        }
        log::info(&format!(
            "Computer control ENABLED (perms={})",
            Value::Object(
                self.permissions
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .as_allow_map()
            )
        ));
    }

    fn disable(&self) {
        self.computer_control.store(false, Ordering::SeqCst);
        self.links.stop();
        log::info("Computer control DISABLED");
    }

    pub fn view(&self) -> View {
        let rows = self.links.statuses();
        let open_url = self
            .local
            .as_ref()
            .map(|(url, _)| url.clone())
            .or_else(|| rows.iter().find(|r| !r.local).map(|r| r.url.clone()));
        let companion = self
            .companion_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let share_roots = parse_share_roots_pairs(&config::share_roots());
        *self
            .last_share_roots
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = share_roots.clone();
        View {
            lang: self.lang,
            computer_control: self.computer_control(),
            permissions: self
                .permissions
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
            share_roots,
            rows,
            open_url,
            companion: Some(companion),
        }
    }

    fn local_server_controller(&self) -> LocalServerController {
        let explicit = self.local.as_ref().map(|(url, _)| url.as_str());
        LocalServerController::new(LocalServerConfig::from_env(explicit))
    }

    fn quick_ask_bridge(&self) -> QuickAskBridge {
        let explicit = self.local.as_ref().map(|(url, _)| url.as_str());
        QuickAskBridge::from_env(explicit, None)
    }

    pub fn refresh_local_health(&self) -> bool {
        let report = self.local_server_controller().probe_health();
        let mut guard = self
            .companion_state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let changed = guard.server_health != Some(report.state);
        guard.server_health = Some(report.state);
        changed
    }

    pub fn tooltip_text(&self) -> String {
        let is_zh = self.lang == Lang::Zh;
        let health = self
            .companion_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .server_health;
        let url = self.local.as_ref().map(|(u, _)| u.as_str());
        match (health, url) {
            (Some(state), Some(u)) => {
                format!("Tofu — {} ({u})", state.display_label(is_zh))
            }
            (Some(state), None) => format!("Tofu — {}", state.display_label(is_zh)),
            (None, Some(u)) => format!("Tofu ({u})"),
            (None, None) => "Tofu".to_owned(),
        }
    }

    #[cfg_attr(target_os = "macos", allow(dead_code))]
    pub fn open_primary(self: &Arc<Self>) {
        if let Some(url) = self.view().open_url {
            self.activate(Action::Open(url));
        }
    }

    /// Perform `action` on its own thread, then re-render.
    pub fn activate(self: &Arc<Self>, action: Action) {
        if action == Action::Quit {
            self.links.stop();
            if let Some(quit) = self
                .on_quit
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
            {
                quit();
                return;
            }
            std::process::exit(0);
        }
        let tray = self.clone();
        let spawned = std::thread::Builder::new()
            .name("tofu-node-tray-action".into())
            .spawn(move || {
                tray.perform(action);
                tray.refresh();
            });
        if let Err(error) = spawned {
            log::error(&format!("tray action not started: {error}"));
        }
    }

    fn perform(&self, action: Action) {
        match action {
            Action::Open(url) => open_url(&url),
            Action::OpenInBrowser(url) => open_url_in_browser(&url),
            Action::CopyUrl(url) => {
                match arboard::Clipboard::new().and_then(|mut cb| cb.set_text(url.clone())) {
                    Ok(()) => log::info(&format!("Copied local address to clipboard: {url}")),
                    Err(err) => {
                        let title = t("desktop.tray.copyUrl", self.lang);
                        alert(&title, &err.to_string());
                    }
                }
            }
            Action::QuickAsk => {
                let title = t("desktop.tray.quickAskTitle", self.lang);
                let text = t("desktop.tray.quickAskPrompt", self.lang);
                let Some(input) = prompt(&title, &text).filter(|s| !s.trim().is_empty()) else {
                    return;
                };
                match self.quick_ask_bridge().ask_prompt(&input, None) {
                    Ok(res) => open_url(&res.chat_url),
                    Err(err) => alert(&title, &err.to_string()),
                }
            }
            Action::ClipboardToChat => {
                let title = t("desktop.tray.clipboardToChat", self.lang);
                match self.quick_ask_bridge().clipboard_to_chat(None, None) {
                    Ok(res) => open_url(&res.chat_url),
                    Err(err) => alert(&title, &err.to_string()),
                }
            }
            Action::ScreenToChat => {
                let title = t("desktop.tray.screenToChat", self.lang);
                match self
                    .quick_ask_bridge()
                    .screen_to_chat(None, None, Some(1600))
                {
                    Ok(res) => open_url(&res.chat_url),
                    Err(err) => alert(&title, &err.to_string()),
                }
            }
            Action::RestartLocalServer => {
                let title = t("desktop.tray.restartServer", self.lang);
                match self.local_server_controller().restart_server() {
                    Ok(_) => {
                        let _ = self.refresh_local_health();
                    }
                    Err(err) => alert(&title, &err),
                }
            }
            Action::OpenLogs => {
                let title = t("desktop.tray.openLogs", self.lang);
                if let Err(err) = self
                    .local_server_controller()
                    .open_logs_with(companion::open_path_in_os)
                {
                    alert(&title, &err);
                }
            }
            Action::CheckUpdates => {
                let title = t("desktop.tray.checkUpdates", self.lang);
                let svc = CompanionUpdateService::new();
                match svc.check(&CompanionUpdateRequest::default()) {
                    Ok(report) => {
                        let tag = if report.update_available {
                            Some(report.tag.clone())
                        } else {
                            None
                        };
                        self.companion_state
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .available_update_tag = tag;
                        if !report.update_available {
                            log::info(&report.summary);
                            let msg = if report.summary.trim().is_empty() {
                                if self.lang == Lang::Zh {
                                    "当前已是最新版本。".to_owned()
                                } else {
                                    "You are already up to date.".to_owned()
                                }
                            } else {
                                report.summary.clone()
                            };
                            notify_info(&title, &msg);
                        }
                    }
                    Err(err) => alert(&title, &err),
                }
            }
            Action::ApplyUpdate(tag) => {
                let title = t("desktop.tray.checkUpdates", self.lang);
                let svc = CompanionUpdateService::new();
                let req = CompanionUpdateRequest {
                    version: Some(tag),
                    ..CompanionUpdateRequest::default()
                };
                match svc.apply(&req) {
                    Ok(applied) => {
                        self.companion_state
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .available_update_tag = None;
                        log::info(&applied.summary);
                        let _ = self.refresh_local_health();
                    }
                    Err(err) => alert(&title, &err),
                }
            }
            Action::ToggleAutostart => {
                let title = t("desktop.tray.autostart", self.lang);
                let currently_enabled = self
                    .companion_state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .autostart_enabled;
                let res = if currently_enabled {
                    autostart::disable()
                } else {
                    let cwd = std::env::current_dir()
                        .map(|p| p.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    let launcher = std::env::var("TOFU_DESKTOP_LAUNCHER_BIN")
                        .ok()
                        .map(|s| s.trim().to_owned())
                        .filter(|s| !s.is_empty() && std::path::Path::new(s).is_file());
                    if let Some(bin) = launcher {
                        autostart::enable(&[bin, "--no-browser".into()], &cwd)
                    } else {
                        let exe = std::env::current_exe()
                            .map(|p| p.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        autostart::enable(&[exe, "--tray".into()], &cwd)
                    }
                };
                match res {
                    Ok(st) => {
                        let mut guard = self
                            .companion_state
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        guard.autostart_supported = st.supported;
                        guard.autostart_enabled = st.enabled;
                    }
                    Err(err) => alert(&title, err.message()),
                }
            }
            Action::BrowserRelay(url) => {
                open_url(&format!("{}/#tofu-agent-relay", url.trim_end_matches('/')))
            }
            Action::ToggleComputerControl => {
                if self.computer_control() {
                    self.disable();
                } else {
                    self.enable();
                }
                self.persist();
            }
            Action::TogglePermission(tier) => {
                if !self.computer_control() {
                    return;
                }
                let on = {
                    let mut permissions =
                        self.permissions.write().unwrap_or_else(|e| e.into_inner());
                    let on = !permissions.allows(tier);
                    permissions.set(tier, on);
                    on
                };
                log::info(&format!("Computer control tier {tier} -> {on}"));
                self.persist();
            }
            Action::AddShareRoot => {
                let title = if self.lang == Lang::Zh {
                    "添加共享目录"
                } else {
                    "Add shared folder"
                };
                let text = if self.lang == Lang::Zh {
                    "选择或输入要共享给 Tofu 的本地目录路径："
                } else {
                    "Choose or enter a local folder path to share with Tofu:"
                };
                let Some(folder) = pick_folder(title, text).filter(|s| !s.trim().is_empty()) else {
                    return;
                };
                let existing = parse_share_roots_pairs(&config::share_roots());
                let name = suggest_unique_root_name(&folder, &existing);
                match config::add_share_root(&name, &folder) {
                    Ok(roots) => {
                        *self
                            .last_share_roots
                            .lock()
                            .unwrap_or_else(|e| e.into_inner()) = parse_share_roots_pairs(&roots);
                        log::info(&format!("Added shared folder {name} -> {folder}"));
                    }
                    Err(err) => alert(title, &err),
                }
            }
            Action::RemoveShareRoot(name) => {
                let title = if self.lang == Lang::Zh {
                    "移除共享目录"
                } else {
                    "Remove shared folder"
                };
                match config::remove_share_root(&name) {
                    Ok((_, roots)) => {
                        *self
                            .last_share_roots
                            .lock()
                            .unwrap_or_else(|e| e.into_inner()) = parse_share_roots_pairs(&roots);
                        log::info(&format!("Removed shared folder {name}"));
                    }
                    Err(err) => alert(title, &err),
                }
            }
            Action::Join => self.join_dialog(),
            Action::Leave(id) => {
                if let Err(error) = self.links.leave(&id) {
                    log::warn(&format!("could not leave {id}: {error}"));
                }
            }
            Action::Quit => {}
        }
    }

    fn join_dialog(&self) {
        let lang = self.lang;
        let title = t("desktop.join.title", lang);
        let text = format!(
            "{}\n\n{}",
            t("desktop.join.heading", lang),
            t("desktop.join.instructions", lang)
        );
        let Some(input) = prompt(&title, &text).filter(|s| !s.trim().is_empty()) else {
            return;
        };
        match self.join(&input, &Stop::new()) {
            Ok(_) => {}
            Err(code) => alert(&title, &join_error_text(&code, lang)),
        }
    }

    /// Join a server; joining also turns the node on (`_join_server`).
    pub fn join(&self, input: &str, stop: &Stop) -> Result<Map<String, Value>, String> {
        let record = self
            .links
            .join(input, "computer", stop)
            .map_err(|error| error.0)?;
        if !self.computer_control() {
            self.enable();
            self.persist();
        }
        Ok(record)
    }

    /// Detect external updates to `~/.tofu/desktop_agent.json` (for example from
    /// a `tofu://pair?...` one-click join or `tofu node attach`) and hot-reload
    /// permissions, shared folders, autostart status, and remote attachments.
    pub fn sync_external_config(
        &self,
        last_stamp: &mut Option<(std::time::SystemTime, u64)>,
    ) -> bool {
        let stamp = config::config_file_stamp();
        if stamp.is_none() || stamp == *last_stamp {
            return false;
        }
        *last_stamp = stamp;
        let cfg = config::load();
        let (enabled, saved_perms) = load_computer_control(&cfg);
        let mut changed = false;
        if !saved_perms.is_empty() {
            let mut perms = self.permissions.write().unwrap_or_else(|e| e.into_inner());
            let before = perms.as_allow_map();
            restore_permissions(&mut perms, &saved_perms);
            if perms.as_allow_map() != before {
                changed = true;
            }
        }
        let next_roots = parse_share_roots_pairs(&config::share_roots_from(&cfg));
        {
            let mut last_roots = self
                .last_share_roots
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if *last_roots != next_roots {
                *last_roots = next_roots;
                changed = true;
            }
        }
        if let Ok(st) = autostart::status() {
            let mut comp = self
                .companion_state
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if comp.autostart_supported != st.supported || comp.autostart_enabled != st.enabled {
                comp.autostart_supported = st.supported;
                comp.autostart_enabled = st.enabled;
                changed = true;
            }
        }
        if enabled && !self.computer_control() {
            self.enable();
            changed = true;
        } else if !enabled && self.computer_control() {
            self.disable();
            changed = true;
        } else if self.computer_control() {
            match self.links.sync_from_config() {
                Ok(true) => changed = true,
                Ok(false) => {}
                Err(err) => log::warn(&format!("Could not hot-reload joined servers: {err}")),
            }
        }
        if changed {
            log::info("Hot-reloaded external desktop_agent.json changes into tray");
        }
        changed
    }
}

/// Run the tray until Quit. `restored` is the persisted Computer Control
/// switch; a node that just joined turns it on.
pub fn run(tray: Arc<Tray>, restored: bool) -> Result<(), String> {
    let _ = tray.refresh_local_health();
    let health_stop = Arc::new(AtomicBool::new(false));
    let _bg_thread = {
        let stop_flag = Arc::clone(&health_stop);
        let probe_tray = Arc::clone(&tray);
        let has_local = tray.local.is_some();
        let mut last_config_stamp = config::config_file_stamp();
        std::thread::Builder::new()
            .name("tofu-tray-monitor".into())
            .spawn(move || {
                let mut tick: u32 = 0;
                while !stop_flag.load(Ordering::SeqCst) {
                    std::thread::sleep(std::time::Duration::from_millis(500));
                    if stop_flag.load(Ordering::SeqCst) {
                        return;
                    }
                    tick = tick.wrapping_add(1);
                    let mut dirty = false;
                    // Check for external join / permission updates every ~1s via stat().
                    if tick.is_multiple_of(2)
                        && probe_tray.sync_external_config(&mut last_config_stamp)
                    {
                        dirty = true;
                    }
                    // Refresh local server health every ~15s when managing a local server.
                    if has_local && tick.is_multiple_of(30) && probe_tray.refresh_local_health() {
                        dirty = true;
                    }
                    if dirty {
                        probe_tray.refresh();
                    }
                }
            })
            .ok()
    };
    let hotkey_spec: HotkeySpec = companion::default_quick_ask_hotkey();
    let hotkey_tray = tray.clone();
    let _hotkey_guard = companion::start_global_hotkey_listener(
        hotkey_spec,
        Arc::new(move || {
            hotkey_tray.activate(Action::QuickAsk);
        }),
    );
    match _hotkey_guard.status() {
        companion::HotkeyStatus::Active { hotkey, backend } => {
            tray.companion_state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .hotkey = hotkey.clone();
            log::info(&format!(
                "Global Quick-Ask hotkey active ({hotkey} via {backend})"
            ));
        }
        companion::HotkeyStatus::HeadlessFallback { hotkey, reason } => {
            tray.companion_state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .hotkey
                .clear();
            log::info(&format!(
                "Global Quick-Ask hotkey ({hotkey}) using fallback: {reason}"
            ));
        }
    }
    if restored {
        log::info("Computer control was enabled at last exit — restoring");
        tray.enable();
    }
    let result = {
        #[cfg(target_os = "linux")]
        {
            sni::run(tray)
        }
        #[cfg(any(target_os = "macos", windows))]
        {
            native::run(tray)
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        {
            let _ = tray;
            Err("no system tray on this platform".into())
        }
    };
    health_stop.store(true, Ordering::SeqCst);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(state: &str, enabled: bool, status: Option<Status>) -> LinkRow {
        LinkRow {
            id: "a1".into(),
            label: "https://home.example".into(),
            url: "https://home.example".into(),
            local: false,
            state: state.into(),
            fingerprint: "ABCD-1234".into(),
            enabled,
            last_status: status,
        }
    }

    fn labels(items: &[Item]) -> Vec<String> {
        items
            .iter()
            .filter_map(|item| match item {
                Item::Button { label, .. }
                | Item::Check { label, .. }
                | Item::Submenu { label, .. } => Some(label.clone()),
                Item::Separator => None,
            })
            .collect()
    }

    fn submenu<'a>(items: &'a [Item], label: &str) -> &'a [Item] {
        items
            .iter()
            .find_map(|item| match item {
                Item::Submenu { label: l, children } if l == label => Some(children.as_slice()),
                _ => None,
            })
            .expect(label)
    }

    #[test]
    fn strings_come_from_the_python_tray_source() {
        assert_eq!(t("desktop.tray.quit", Lang::En), "Quit");
        assert_eq!(t("desktop.tray.quit", Lang::Zh), "退出");
        assert_eq!(
            t("desktop.join.errBadUrl", Lang::En),
            "The link's server address must start with http:// or https://."
        );
        assert!(t("desktop.tray.stProxy", Lang::En).contains("\"Connect through browser\""));
        assert_eq!(t("desktop.nope", Lang::En), "desktop.nope");
        assert_eq!(lang_of("zh_CN.UTF-8"), Some(Lang::Zh));
        assert_eq!(lang_of("Chinese (Simplified)_China"), Some(Lang::Zh));
        assert_eq!(lang_of("en_US"), Some(Lang::En));
    }

    #[test]
    fn link_rows_show_each_verdict() {
        let en = Lang::En;
        assert_eq!(
            status_text(
                &row("active", true, Some(Status::Ok { via_browser: false })),
                en
            ),
            "connected"
        );
        assert_eq!(
            status_text(
                &row("active", true, Some(Status::Ok { via_browser: true })),
                en
            ),
            t("desktop.tray.stOkBrowser", en)
        );
        let pending = status_text(
            &row("active", true, Some(Status::Pending("FFFF-0000".into()))),
            en,
        );
        assert!(pending.contains("FFFF-0000"), "{pending}");
        assert!(status_text(
            &row("active", true, Some(Status::Pending(String::new()))),
            en
        )
        .contains("ABCD-1234"));
        assert_eq!(
            status_text(&row("revoked", false, None), en),
            t("desktop.tray.stAuth", en)
        );
        assert_eq!(
            status_text(&row("active", true, Some(Status::Unreachable)), en),
            t("desktop.tray.stUnreachable", en)
        );
        assert_eq!(
            status_text(&row("active", true, Some(Status::Proxy)), en),
            t("desktop.tray.stProxy", en)
        );
        assert_eq!(
            status_text(&row("active", true, Some(Status::Http(502))), en),
            "server answered HTTP 502"
        );
        assert_eq!(
            status_text(&row("active", false, None), en),
            t("desktop.tray.stOff", en)
        );
        assert_eq!(status_text(&row("active", true, None), en), "connecting…");
    }

    #[test]
    fn menu_model_has_every_node_control() {
        let view = View {
            lang: Lang::En,
            computer_control: true,
            permissions: Permissions::from_tiers(&["exec"]),
            share_roots: vec![("work".into(), "/srv/work".into())],
            rows: vec![row("active", true, Some(Status::Ok { via_browser: false }))],
            open_url: Some("http://127.0.0.1:1".into()),
            companion: None,
        };
        let items = menu(&view);
        assert_eq!(
            labels(&items),
            [
                "Open Tofu",
                "Enable Computer Control",
                "Permissions",
                "Shared folders",
                "Join a server…",
                "Joined servers",
                "Quit"
            ]
        );
        let folders = submenu(&items, "Shared folders");
        assert_eq!(labels(folders), ["work — /srv/work", "Add folder…"]);
        let work_actions = submenu(folders, "work — /srv/work");
        assert!(matches!(
            &work_actions[0],
            Item::Button {
                action: Some(Action::RemoveShareRoot(n)),
                ..
            } if n == "work"
        ));
        let tiers = submenu(&items, "Permissions");
        assert_eq!(tiers.len(), 5);
        let checked: Vec<(bool, bool)> = tiers
            .iter()
            .map(|item| match item {
                Item::Check {
                    checked, enabled, ..
                } => (*checked, *enabled),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(
            checked,
            [
                (false, true),
                (true, true),
                (false, true),
                (false, true),
                (false, true)
            ]
        );
        let servers = submenu(&items, "Joined servers");
        assert_eq!(labels(servers), ["https://home.example — connected"]);
        let actions = submenu(servers, "https://home.example — connected");
        assert!(
            matches!(&actions[0], Item::Button { action: Some(Action::Open(u)), .. } if u == "https://home.example")
        );
        assert!(
            matches!(&actions[1], Item::Button { action: Some(Action::BrowserRelay(u)), .. } if u == "https://home.example")
        );
        assert!(
            matches!(&actions[2], Item::Button { action: Some(Action::Leave(id)), label, .. } if id == "a1" && label == "Leave https://home.example")
        );

        // Off: tiers are shown but disabled; no servers is one disabled line.
        let off = menu(&View {
            computer_control: false,
            rows: vec![],
            open_url: None,
            ..view
        });
        assert!(submenu(&off, "Permissions")
            .iter()
            .all(|i| matches!(i, Item::Check { enabled: false, .. })));
        assert_eq!(
            submenu(&off, "Joined servers"),
            [Item::Button {
                label: "(none yet)".into(),
                enabled: false,
                action: None
            }]
        );
    }

    #[test]
    fn join_errors_map_like_the_python_dialog() {
        assert_eq!(
            join_error_text("invalid_code", Lang::En),
            t("desktop.join.errInvalidCode", Lang::En)
        );
        assert!(join_error_text("http_401", Lang::En).contains("the server answered HTTP 401"));
        assert!(join_error_text("unreachable", Lang::Zh).contains("服务器无响应"));
    }

    #[test]
    fn computer_control_round_trips_in_the_launchers_keys() {
        let _guard = config::TEST_CONFIG_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("desktop_agent.json");
        std::fs::write(&path, r#"{"computer_control": {"enabled": true, "perms": {"allow_write": true, "allow_bogus": true}}}"#).unwrap();
        let cfg: Map<String, Value> =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let (enabled, saved) = load_computer_control(&cfg);
        assert!(enabled);
        assert_eq!(Value::Object(saved.clone()), json!({"allow_write": true}));
        let mut permissions = Permissions::from_tiers(&["exec"]);
        restore_permissions(&mut permissions, &saved);
        assert!(
            permissions.allows("write") && permissions.allows("exec") && !permissions.allows("gui")
        );
        assert_eq!(load_computer_control(&Map::new()), (false, Map::new()));
        // The only in-process test that points the config at a file.
        std::env::set_var("TOFU_DESKTOP_CONFIG", &path);
        save_computer_control(false, &permissions).unwrap();
        let written: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        std::env::remove_var("TOFU_DESKTOP_CONFIG");
        assert_eq!(
            written["computer_control"],
            json!({"enabled": false, "perms": {"allow_write": true, "allow_exec": true, "allow_gui": false,
                                                "allow_egress": false, "allow_codex_login": false}})
        );
    }

    #[test]
    fn sync_external_config_hot_reloads_permissions_and_enables_node() {
        let _guard = config::TEST_CONFIG_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("desktop_agent.json");
        std::fs::write(
            &path,
            r#"{"computer_control": {"enabled": false, "perms": {"allow_write": false}}, "attachments": []}"#,
        )
        .unwrap();
        std::env::set_var("TOFU_DESKTOP_CONFIG", &path);
        let permissions = Arc::new(std::sync::RwLock::new(Permissions::safe_default()));
        let tray = Tray::new("node-hot-reload", permissions.clone(), 1.0, None);
        let mut stamp = config::config_file_stamp();
        assert!(!tray.sync_external_config(&mut stamp));
        assert!(!tray.computer_control());

        // Simulate an external `tofu://pair` join updating permissions and enabling computer_control.
        std::fs::write(
            &path,
            r#"{"computer_control": {"enabled": true, "perms": {"allow_write": true, "allow_exec": true}}, "share_roots": [{"name": "proj", "path": "/tmp"}], "attachments": []}"#,
        )
        .unwrap();
        assert!(tray.sync_external_config(&mut stamp));
        assert!(tray.computer_control());
        {
            let perms = permissions.read().unwrap();
            assert!(perms.allows("write"));
            assert!(perms.allows("exec"));
        }
        // Second call with unchanged file is a no-op.
        assert!(!tray.sync_external_config(&mut stamp));

        // External disable (`computer_control.enabled = false`) disables the running tray node.
        std::fs::write(
            &path,
            r#"{"computer_control": {"enabled": false, "perms": {"allow_write": false, "allow_exec": false}}, "share_roots": [], "attachments": []}"#,
        )
        .unwrap();
        assert!(tray.sync_external_config(&mut stamp));
        assert!(!tray.computer_control());
        assert!(!permissions.read().unwrap().allows("write"));

        tray.links.stop();
        std::env::remove_var("TOFU_DESKTOP_CONFIG");
    }

    #[test]
    fn menu_model_shows_local_link_and_suppresses_headless_hotkey_suffix() {
        let local_row = LinkRow {
            id: "local".into(),
            label: "http://127.0.0.1:15000".into(),
            url: "http://127.0.0.1:15000".into(),
            local: true,
            state: "active".into(),
            fingerprint: String::new(),
            enabled: true,
            last_status: Some(Status::Ok { via_browser: false }),
        };
        let view = View {
            lang: Lang::En,
            computer_control: true,
            permissions: Permissions::safe_default(),
            share_roots: vec![],
            rows: vec![local_row],
            open_url: Some("http://127.0.0.1:15000".into()),
            companion: Some(CompanionTrayState {
                hotkey: String::new(), // HeadlessFallback suppresses suffix
                autostart_supported: false,
                autostart_enabled: false,
                server_health: Some(ServerHealthState::Running),
                available_update_tag: None,
            }),
        };
        let items = menu(&view);
        let lbls = labels(&items);
        assert!(lbls.contains(&"Quick Ask…".to_owned()));
        assert!(!lbls.iter().any(|l| l.contains("Quick Ask… (")));
        let servers = submenu(&items, "Joined servers");
        assert_eq!(
            labels(servers),
            ["Local desktop (http://127.0.0.1:15000) — connected"]
        );
    }

    #[test]
    fn menu_model_renders_companion_quick_ask_local_server_updates_and_autostart() {
        let view = View {
            lang: Lang::En,
            computer_control: false,
            permissions: Permissions::default(),
            share_roots: vec![],
            rows: vec![],
            open_url: Some("http://127.0.0.1:15000".into()),
            companion: Some(CompanionTrayState {
                hotkey: "Ctrl+Shift+Space".into(),
                autostart_supported: true,
                autostart_enabled: true,
                server_health: Some(ServerHealthState::Running),
                available_update_tag: Some("v0.22.0".into()),
            }),
        };
        let items = menu(&view);
        let lbls = labels(&items);
        assert!(lbls.contains(&"Open Tofu".to_owned()));
        assert!(lbls.contains(&"Open in Browser".to_owned()));
        assert!(lbls.contains(&"Quick Ask… (Ctrl+Shift+Space)".to_owned()));
        assert!(lbls.contains(&"Send Clipboard to Chat".to_owned()));
        assert!(lbls.contains(&"Capture Screen to Chat".to_owned()));
        assert!(lbls.contains(&"Local Server".to_owned()));
        assert!(lbls.contains(&"Install Verified Update (v0.22.0)".to_owned()));
        assert!(lbls.contains(&"Start at login".to_owned()));

        let server_sub = submenu(&items, "Local Server");
        assert_eq!(
            labels(server_sub),
            [
                "Status: Running",
                "Address: http://127.0.0.1:15000",
                "Copy Local Address",
                "Restart Local Server",
                "Open Logs"
            ]
        );
        assert!(matches!(
            &server_sub[2],
            Item::Button {
                action: Some(Action::CopyUrl(u)),
                ..
            } if u == "http://127.0.0.1:15000"
        ));
        assert!(matches!(
            &server_sub[4],
            Item::Button {
                action: Some(Action::RestartLocalServer),
                ..
            }
        ));
        assert!(matches!(
            &server_sub[5],
            Item::Button {
                action: Some(Action::OpenLogs),
                ..
            }
        ));
    }
}
