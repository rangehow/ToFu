//! `tofu node --tray`: the node's system-tray surface.
//!
//! Decomposed by domain and OS boundary:
//! - `i18n.rs`: embedded `contracts/desktop_ui_strings_v1.json` lookups & locale.
//! - `menu.rs`: pure platform-neutral menu view model (`Action`, `Item`, `View`, `menu`).
//! - `permissions.rs`: persisted `computer_control` & shared-folder helpers.
//! - `dialogs.rs` + `dialogs_windows.rs` / `dialogs_unix.rs`: URL opening
//!   (delegated to `tofu-desktop-shell`) and native OS prompt/alert/folder dialogs.
//! - `runtime.rs`: `Tray` state machine, action dispatcher, config hot-reload, and `run`.
//! - `native.rs` / `sni.rs` / `icon.rs`: OS tray backends & compile-time icon decoder.

mod dialogs;
#[cfg(not(windows))]
mod dialogs_unix;
#[cfg(windows)]
mod dialogs_windows;
mod i18n;
mod icon;
mod menu;
#[cfg(any(target_os = "macos", windows))]
mod native;
mod permissions;
mod runtime;
#[cfg(target_os = "linux")]
mod sni;

pub use dialogs::{alert, notify_info, open_url, open_url_in_browser, prompt};
pub use i18n::{detect_lang, join_error_text, t, Lang};
pub use menu::{menu, status_text, Action, CompanionTrayState, Item, View, TIERS};
pub use permissions::{load_computer_control, restore_permissions, save_computer_control};
pub use runtime::{run, Refresh, Tray};

#[cfg(test)]
mod tests;
