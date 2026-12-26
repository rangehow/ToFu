//! System tray runtime state machine, action dispatch, config hot-reload, and event loop entry.

use super::dialogs::{alert, notify_info, open_url, open_url_in_browser, pick_folder, prompt};
use super::i18n::{detect_lang, join_error_text, t, Lang};
use super::menu::{Action, CompanionTrayState, View};
use super::permissions::{
    load_computer_control, parse_share_roots_pairs, restore_permissions, save_computer_control,
    suggest_unique_root_name,
};
use crate::autostart;
use crate::companion::{
    self, CompanionUpdateRequest, CompanionUpdateService, HotkeySpec, LocalServerConfig,
    LocalServerController, QuickAskBridge,
};
use crate::config;
use crate::links::NodeLinks;
use crate::log;
use crate::permissions::SharedPermissions;
use crate::util::Stop;
use serde_json::{Map, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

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

    /// Join a server; joining also turns the node on.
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

    /// Detect external updates to `~/.tofu/desktop_agent.json` and hot-reload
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
                    if tick.is_multiple_of(2)
                        && probe_tray.sync_external_config(&mut last_config_stamp)
                    {
                        dirty = true;
                    }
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
            super::sni::run(tray)
        }
        #[cfg(any(target_os = "macos", windows))]
        {
            super::native::run(tray)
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
