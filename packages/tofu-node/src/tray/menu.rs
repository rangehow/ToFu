//! Pure platform-neutral tray menu model (`Action`, `Item`, `View`, `menu`).

use super::i18n::{fill, t, Lang};
use crate::autostart;
use crate::companion::{self, ServerHealthState};
use crate::links::LinkRow;
use crate::permissions::Permissions;
use crate::poll::Status;

/// The tier toggles the tray offers, in the contract's order.
pub const TIERS: &[(&str, &str)] = &[
    ("write", "desktop.tray.permWrite"),
    ("exec", "desktop.tray.permExec"),
    ("gui", "desktop.tray.permGui"),
    ("egress", "desktop.tray.permEgress"),
    ("codex_login", "desktop.tray.permCodexLogin"),
];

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

/// Status verdict string for one joined server link row.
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

/// Build the platform-neutral tray menu tree for `view`.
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
