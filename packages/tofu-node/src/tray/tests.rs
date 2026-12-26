use super::i18n::lang_of;
use super::*;
use crate::companion::ServerHealthState;
use crate::config;
use crate::links::LinkRow;
use crate::permissions::Permissions;
use crate::poll::Status;
use serde_json::{json, Map, Value};
use std::sync::Arc;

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
    std::env::set_var("TOFU_DESKTOP_CONFIG", &path);
    save_computer_control(false, &permissions).unwrap();
    let written: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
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
    assert!(!tray.sync_external_config(&mut stamp));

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
            hotkey: String::new(),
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
