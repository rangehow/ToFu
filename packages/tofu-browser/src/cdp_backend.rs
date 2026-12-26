//! Owner-isolated extensionless Headless Chromium CDP backend.
//!
//! Design invariants:
//! - Principle 1 (explicit `owner: u64` scoping): each owner receives an isolated
//!   Chromium OS process, isolated `0o700` `--user-data-dir` profile, isolated
//!   cookie jar, and isolated tab/event tables. Owners can never observe or
//!   mutate each other's headless browser state.
//! - Principle 3 (hardware never limits work + lazy loading): zero CPU/RAM/tab
//!   concurrency caps; Chromium is spawned lazily on the first tab/page command
//!   for an owner and retired cleanly when that owner's last tab closes or when
//!   the bridge closes/drops.
//! - Principle 4 (reuse existing authorities): binary discovery reuses
//!   `crate::pdf_print::managed_chromium`; access policy (`read_denied_domains`,
//!   `write_grants`, `search.skip_domains` operator ban) is enforced by
//!   `BrowserBridge::authorize` before commands reach this backend; timeouts come
//!   from `crate::generated_command_timeouts`.
//! - Principle 5 (zero tuning hyperparameters): event-driven CDP RPC replies,
//!   `Condvar` navigation/cancel waits, and in-page `MutationObserver` waits —
//!   zero sleep-polling loops.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::bridge::{CommandError, ExtensionCommandError, ExtensionErrorPhase};
use crate::cdp_commands;
use crate::cdp_pipe::{CancelSignal, CdpError, CdpEvent, CdpPipeClient, TempProfileDir};
use crate::network_evidence::redact_text;
use crate::pdf_print::managed_chromium;
use crate::protocol::PROTOCOL_VERSION;

pub const HEADLESS_DEVICE_ID: &str = "headless";
pub const HEADLESS_PROFILE: &str = "headless";

/// Sorted capability list supported by the built-in Headless Chromium CDP backend.
/// Every entry is verified against `crate::protocol::ALL_CAPABILITIES`.
pub const HEADLESS_CAPABILITIES: &[&str] = &[
    "batch",
    "click",
    "cookie_match",
    "cookie_presence",
    "devtools_console",
    "dialog",
    "downloads",
    "drag",
    "execute",
    "fill",
    "form_inspect",
    "frame_authority",
    "hover",
    "iframes",
    "navigate",
    "network_capture",
    "press",
    "read",
    "research_origin_guard",
    "screenshot",
    "scroll",
    "select",
    "shadow_dom",
    "snapshot",
    "snapshot_identity",
    "som_overlay",
    "tabs",
    "upload",
    "wait",
];

/// Profile persistence strategy for `HeadlessCdpBackend`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProfileMode {
    /// Ephemeral per-owner `0o700` temp directory deleted automatically on close.
    Ephemeral,
    /// Persistent `0o700` user-data-dir reused across sessions (preserves cookies,
    /// localStorage, and login state for sites like OpenReview or job portals).
    Persistent(PathBuf),
}

/// Evict-only retention bounds for in-memory per-tab diagnostic rings
/// (matches the extension's bounded console/network/history buffers).
const MAX_CONSOLE_ENTRIES: usize = 500;
const MAX_NETWORK_ENTRIES: usize = 500;
const MAX_HISTORY_ENTRIES: usize = 500;

#[derive(Debug, Clone)]
pub(crate) struct FrameRecord {
    pub(crate) cdp_frame_id: String,
    pub(crate) parent_cdp_frame_id: Option<String>,
    pub(crate) url: String,
    pub(crate) document_id: String,
    pub(crate) execution_context_id: Option<i64>,
}

#[derive(Debug, Clone)]
pub(crate) struct TabRecord {
    pub(crate) id: u64,
    pub(crate) target_id: String,
    pub(crate) session_id: String,
    pub(crate) url: String,
    pub(crate) title: String,
    pub(crate) status: String,
    pub(crate) active: bool,
    pub(crate) document_id: String,
    pub(crate) main_frame_id: String,
    pub(crate) frames: HashMap<i64, FrameRecord>,
    pub(crate) cdp_to_numeric_frame: HashMap<String, i64>,
    pub(crate) cdp_frame_default_context: HashMap<String, i64>,
    pub(crate) next_subframe_id: i64,
    pub(crate) load_gen: u64,
    pub(crate) console_entries: VecDeque<Value>,
    pub(crate) dropped_console_entries: u64,
    pub(crate) network_requests: VecDeque<Value>,
    pub(crate) pending_requests: HashMap<String, Value>,
    pub(crate) execution_contexts: HashMap<i64, Value>,
    pub(crate) active_dialog: Option<Value>,
    pub(crate) last_dialog: Option<Value>,
}

impl TabRecord {
    pub(crate) fn new(id: u64, target_id: String, session_id: String, active: bool) -> Self {
        let initial_doc = format!("headless-doc-{id}-0");
        let mut frames = HashMap::new();
        frames.insert(
            0,
            FrameRecord {
                cdp_frame_id: String::new(),
                parent_cdp_frame_id: None,
                url: "about:blank".to_owned(),
                document_id: initial_doc.clone(),
                execution_context_id: None,
            },
        );
        Self {
            id,
            target_id,
            session_id,
            url: "about:blank".to_owned(),
            title: String::new(),
            status: "complete".to_owned(),
            active,
            document_id: initial_doc,
            main_frame_id: String::new(),
            frames,
            cdp_to_numeric_frame: HashMap::new(),
            cdp_frame_default_context: HashMap::new(),
            next_subframe_id: 1,
            load_gen: 0,
            console_entries: VecDeque::new(),
            dropped_console_entries: 0,
            network_requests: VecDeque::new(),
            pending_requests: HashMap::new(),
            execution_contexts: HashMap::new(),
            active_dialog: None,
            last_dialog: None,
        }
    }

    pub(crate) fn summary_json(&self, index: usize) -> Value {
        json!({
            "id": self.id,
            "title": self.title,
            "url": self.url,
            "active": self.active,
            "windowId": 1,
            "index": index,
            "status": self.status,
            "pinned": false,
            "isClient": false,
            "automation": true,
        })
    }

    pub(crate) fn page_summary(&self) -> Value {
        json!({
            "tabId": self.id,
            "url": self.url,
            "title": self.title,
            "status": self.status,
            "active": self.active,
            "windowId": 1,
        })
    }

    pub(crate) fn ensure_frame_mapping(
        &mut self,
        cdp_frame_id: &str,
        parent_cdp_frame_id: Option<&str>,
        is_main: bool,
        url: &str,
        loader_id: Option<&str>,
    ) -> i64 {
        let num_id = if is_main {
            if !cdp_frame_id.is_empty() {
                self.main_frame_id = cdp_frame_id.to_owned();
                self.cdp_to_numeric_frame.insert(cdp_frame_id.to_owned(), 0);
            }
            0
        } else if let Some(&existing) = self.cdp_to_numeric_frame.get(cdp_frame_id) {
            existing
        } else {
            let next = self.next_subframe_id;
            self.next_subframe_id += 1;
            self.cdp_to_numeric_frame
                .insert(cdp_frame_id.to_owned(), next);
            next
        };
        let default_ctx = if cdp_frame_id.is_empty() {
            None
        } else {
            self.cdp_frame_default_context.get(cdp_frame_id).copied()
        };
        let normalized_parent = parent_cdp_frame_id
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let entry = self.frames.entry(num_id).or_insert_with(|| FrameRecord {
            cdp_frame_id: cdp_frame_id.to_owned(),
            parent_cdp_frame_id: if is_main {
                None
            } else {
                normalized_parent.clone()
            },
            url: url.to_owned(),
            document_id: loader_id
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("headless-doc-{}-{num_id}", self.id)),
            execution_context_id: default_ctx,
        });
        if !cdp_frame_id.is_empty() {
            entry.cdp_frame_id = cdp_frame_id.to_owned();
        }
        if is_main {
            entry.parent_cdp_frame_id = None;
        } else if normalized_parent.is_some() {
            entry.parent_cdp_frame_id = normalized_parent;
        }
        if !url.is_empty() {
            entry.url = url.to_owned();
        }
        if let Some(lid) = loader_id.filter(|s| !s.is_empty()) {
            entry.document_id = lid.to_owned();
        }
        if let Some(ctx_id) = default_ctx {
            entry.execution_context_id = Some(ctx_id);
        }
        if is_main {
            self.document_id = entry.document_id.clone();
        }
        num_id
    }
}

pub(crate) struct OwnerRuntime {
    pub(crate) client: Option<Arc<CdpPipeClient>>,
    pub(crate) next_tab_id: u64,
    pub(crate) tabs: HashMap<u64, TabRecord>,
    pub(crate) target_to_tab: HashMap<String, u64>,
    pub(crate) session_to_tab: HashMap<String, u64>,
    pub(crate) active_tab: Option<u64>,
    pub(crate) history: VecDeque<Value>,
}

impl Default for OwnerRuntime {
    fn default() -> Self {
        Self {
            client: None,
            next_tab_id: 1,
            tabs: HashMap::new(),
            target_to_tab: HashMap::new(),
            session_to_tab: HashMap::new(),
            active_tab: None,
            history: VecDeque::new(),
        }
    }
}

impl OwnerRuntime {
    pub(crate) fn record_history(&mut self, url: &str, title: &str) {
        if !is_http_url(url) {
            return;
        }
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as f64;
        if let Some(existing) = self
            .history
            .iter_mut()
            .find(|row| row["url"].as_str() == Some(url))
        {
            let visits = existing["visitCount"].as_u64().unwrap_or(0) + 1;
            existing["visitCount"] = json!(visits);
            existing["lastVisitTime"] = json!(now_ms);
            if !title.is_empty() {
                existing["title"] = json!(title);
            }
            return;
        }
        if self.history.len() >= MAX_HISTORY_ENTRIES {
            self.history.pop_front();
        }
        let id = format!("h-{}", self.history.len() + 1);
        self.history.push_back(json!({
            "id": id,
            "url": url,
            "title": title,
            "lastVisitTime": now_ms,
            "visitCount": 1,
        }));
    }
}

pub(crate) struct OwnerHeadlessState {
    pub(crate) owner: u64,
    persistent_profile: Option<PathBuf>,
    profile_dir: Mutex<Option<TempProfileDir>>,
    spawn_lock: Mutex<()>,
    pub(crate) runtime: Mutex<OwnerRuntime>,
    pub(crate) events_cv: Arc<Condvar>,
}

impl OwnerHeadlessState {
    fn new(owner: u64, persistent_profile: Option<PathBuf>) -> Self {
        Self {
            owner,
            persistent_profile,
            profile_dir: Mutex::new(None),
            spawn_lock: Mutex::new(()),
            runtime: Mutex::new(OwnerRuntime::default()),
            events_cv: Arc::new(Condvar::new()),
        }
    }

    fn ensure_profile_dir(&self) -> Result<PathBuf, CommandError> {
        if let Some(ref persistent) = self.persistent_profile {
            std::fs::create_dir_all(persistent).map_err(|e| {
                CommandError::Refused(format!(
                    "Failed to create persistent headless Chromium profile directory '{}': {e}",
                    persistent.display()
                ))
            })?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ =
                    std::fs::set_permissions(persistent, std::fs::Permissions::from_mode(0o700));
            }
            return Ok(persistent.clone());
        }
        let mut guard = self.profile_dir.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref dir) = *guard {
            return Ok(dir.path().to_path_buf());
        }
        let created = TempProfileDir::create(self.owner).map_err(|e| {
            CommandError::Refused(format!(
                "Failed to create isolated headless Chromium profile directory: {e}"
            ))
        })?;
        let path = created.path().to_path_buf();
        *guard = Some(created);
        Ok(path)
    }

    pub(crate) fn profile_path(&self) -> Option<PathBuf> {
        if let Some(ref persistent) = self.persistent_profile {
            return Some(persistent.clone());
        }
        self.profile_dir
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|d| d.path().to_path_buf())
    }

    pub(crate) fn active_client(&self) -> Option<Arc<CdpPipeClient>> {
        self.runtime
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .client
            .as_ref()
            .filter(|c| !c.is_closed())
            .cloned()
    }

    pub(crate) fn ensure_client(
        self: &Arc<Self>,
        executable: &Path,
        deadline: Instant,
        cancel: &CancelSignal,
    ) -> Result<Arc<CdpPipeClient>, CommandError> {
        if cancel.is_cancelled() {
            return Err(CommandError::Cancelled { entered: false });
        }
        if let Some(existing) = self.active_client() {
            return Ok(existing);
        }
        // Serialize cold spawn per owner with `spawn_lock` so concurrent first
        // commands never launch duplicate Chromium instances on the same
        // `--user-data-dir`, while NEVER holding `self.runtime` across
        // `CdpPipeClient::spawn`, `Browser.getVersion`, or `client.shutdown()`
        // (whose reader/disconnect callbacks lock `self.runtime`).
        let _spawn_guard = self.spawn_lock.lock().unwrap_or_else(|e| e.into_inner());
        if cancel.is_cancelled() {
            return Err(CommandError::Cancelled { entered: false });
        }
        if let Some(existing) = self.active_client() {
            return Ok(existing);
        }
        let profile = self.ensure_profile_dir()?;

        let weak_events = Arc::downgrade(self);
        let on_event = Arc::new(move |ev: CdpEvent| {
            if let Some(owner_state) = weak_events.upgrade() {
                owner_state.handle_cdp_event(ev);
            }
        });
        let weak_disc = Arc::downgrade(self);
        let on_disconnect = Arc::new(move || {
            if let Some(owner_state) = weak_disc.upgrade() {
                let dropped = {
                    let mut rt = owner_state
                        .runtime
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    rt.tabs.clear();
                    rt.target_to_tab.clear();
                    rt.session_to_tab.clear();
                    rt.active_tab = None;
                    rt.client.take()
                };
                owner_state.events_cv.notify_all();
                drop(dropped);
            }
        });

        let spawned =
            CdpPipeClient::spawn(executable, &profile, on_event, on_disconnect).map_err(|e| {
                CommandError::Refused(format!("Failed to launch Headless Chromium: {e}"))
            })?;
        let client = Arc::new(spawned);
        // Verify pipe handshake via Browser.getVersion before publishing client.
        if let Err(err) = client.call(None, "Browser.getVersion", json!({}), deadline, cancel) {
            client.shutdown();
            return Err(cdp_err_to_command_err(err, false));
        }
        if client.is_closed() {
            return Err(cdp_err_to_command_err(CdpError::Disconnected, false));
        }
        let replaced = {
            let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
            rt.client.replace(Arc::clone(&client))
        };
        drop(replaced);
        Ok(client)
    }

    pub(crate) fn shutdown_process_only(&self) {
        let client = {
            let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
            rt.tabs.clear();
            rt.target_to_tab.clear();
            rt.session_to_tab.clear();
            rt.active_tab = None;
            rt.client.take()
        };
        self.events_cv.notify_all();
        if let Some(c) = client {
            c.shutdown();
        }
    }

    pub(crate) fn shutdown_all(&self) {
        self.shutdown_process_only();
        // Drop disposable `--user-data-dir` only AFTER child process has exited.
        let _ = self
            .profile_dir
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
    }

    fn handle_cdp_event(&self, event: CdpEvent) {
        let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
        let mut should_notify = false;

        match event.method.as_str() {
            "Target.targetDestroyed" => {
                if let Some(tid) = event.params["targetId"].as_str() {
                    if let Some(tab_id) = rt.target_to_tab.remove(tid) {
                        if let Some(removed) = rt.tabs.remove(&tab_id) {
                            rt.session_to_tab.remove(&removed.session_id);
                        }
                        if rt.active_tab == Some(tab_id) {
                            rt.active_tab = rt.tabs.keys().copied().min();
                            if let Some(next_active) = rt.active_tab {
                                if let Some(t) = rt.tabs.get_mut(&next_active) {
                                    t.active = true;
                                }
                            }
                        }
                        should_notify = true;
                    }
                }
            }
            "Target.detachedFromTarget" => {
                if let Some(sid) = event.params["sessionId"].as_str() {
                    if let Some(tab_id) = rt.session_to_tab.remove(sid) {
                        if let Some(removed) = rt.tabs.remove(&tab_id) {
                            rt.target_to_tab.remove(&removed.target_id);
                        }
                        if rt.active_tab == Some(tab_id) {
                            rt.active_tab = rt.tabs.keys().copied().min();
                            if let Some(next_active) = rt.active_tab {
                                if let Some(t) = rt.tabs.get_mut(&next_active) {
                                    t.active = true;
                                }
                            }
                        }
                        should_notify = true;
                    }
                }
            }
            "Target.targetInfoChanged" => {
                let info = &event.params["targetInfo"];
                if let Some(tid) = info["targetId"].as_str() {
                    if let Some(&tab_id) = rt.target_to_tab.get(tid) {
                        if let Some(tab) = rt.tabs.get_mut(&tab_id) {
                            if let Some(title) = info["title"].as_str() {
                                tab.title = title.to_owned();
                            }
                            if let Some(url) = info["url"].as_str().filter(|s| !s.is_empty()) {
                                tab.url = url.to_owned();
                            }
                        }
                    }
                }
            }
            _ => {
                let Some(sid) = event.session_id.as_deref() else {
                    return;
                };
                let Some(&tab_id) = rt.session_to_tab.get(sid) else {
                    return;
                };
                let Some(tab) = rt.tabs.get_mut(&tab_id) else {
                    return;
                };
                match event.method.as_str() {
                    "Page.frameStartedLoading" => {
                        let fid = event.params["frameId"].as_str().unwrap_or("");
                        if tab.main_frame_id.is_empty() || fid == tab.main_frame_id {
                            tab.status = "loading".to_owned();
                            should_notify = true;
                        }
                    }
                    "Page.loadEventFired" => {
                        tab.load_gen = tab.load_gen.wrapping_add(1);
                        tab.status = "complete".to_owned();
                        should_notify = true;
                    }
                    "Page.frameStoppedLoading" => {
                        let fid = event.params["frameId"].as_str().unwrap_or("");
                        if tab.main_frame_id.is_empty() || fid == tab.main_frame_id {
                            tab.load_gen = tab.load_gen.wrapping_add(1);
                            tab.status = "complete".to_owned();
                            should_notify = true;
                        }
                    }
                    "Page.frameNavigated" => {
                        let frame = &event.params["frame"];
                        let fid = frame["id"].as_str().unwrap_or("");
                        let parent_id = frame["parentId"].as_str().filter(|s| !s.is_empty());
                        let is_main = parent_id.is_none();
                        let url = frame["url"].as_str().unwrap_or("");
                        let loader_id = frame["loaderId"].as_str();
                        tab.ensure_frame_mapping(fid, parent_id, is_main, url, loader_id);
                        if is_main && !url.is_empty() {
                            tab.url = url.to_owned();
                        }
                        should_notify = true;
                    }
                    "Page.navigatedWithinDocument" => {
                        let fid = event.params["frameId"].as_str().unwrap_or("");
                        let url = event.params["url"].as_str().unwrap_or("");
                        if !url.is_empty()
                            && (tab.main_frame_id.is_empty() || fid == tab.main_frame_id)
                        {
                            tab.url = url.to_owned();
                            if let Some(main) = tab.frames.get_mut(&0) {
                                main.url = url.to_owned();
                            }
                            should_notify = true;
                        }
                    }
                    "Runtime.consoleAPICalled" => {
                        let level = event.params["type"].as_str().unwrap_or("log");
                        let text = format_console_args(&event.params["args"]);
                        let timestamp = event.params["timestamp"].as_f64().unwrap_or(0.0);
                        if tab.console_entries.len() >= MAX_CONSOLE_ENTRIES {
                            tab.console_entries.pop_front();
                            tab.dropped_console_entries += 1;
                        }
                        tab.console_entries.push_back(json!({
                            "level": level,
                            "text": redact_text(&text),
                            "timestamp": timestamp,
                        }));
                        should_notify = true;
                    }
                    "Runtime.exceptionThrown" => {
                        let details = &event.params["exceptionDetails"];
                        let desc = details["exception"]["description"]
                            .as_str()
                            .or_else(|| details["text"].as_str())
                            .unwrap_or("Uncaught exception");
                        let timestamp = event.params["timestamp"].as_f64().unwrap_or(0.0);
                        if tab.console_entries.len() >= MAX_CONSOLE_ENTRIES {
                            tab.console_entries.pop_front();
                            tab.dropped_console_entries += 1;
                        }
                        tab.console_entries.push_back(json!({
                            "level": "error",
                            "text": redact_text(desc),
                            "timestamp": timestamp,
                            "exception": true,
                        }));
                        should_notify = true;
                    }
                    "Runtime.executionContextCreated" => {
                        let ctx = &event.params["context"];
                        if let Some(cid) = ctx["id"].as_i64() {
                            let aux = &ctx["auxData"];
                            let frame_id = aux["frameId"].as_str().unwrap_or("");
                            let is_default = aux["isDefault"].as_bool().unwrap_or(false);
                            tab.execution_contexts.insert(
                                cid,
                                json!({
                                    "id": cid,
                                    "origin": ctx["origin"].as_str().unwrap_or(""),
                                    "name": ctx["name"].as_str().unwrap_or(""),
                                    "frameId": frame_id,
                                    "isDefault": is_default,
                                }),
                            );
                            if is_default && !frame_id.is_empty() {
                                tab.cdp_frame_default_context
                                    .insert(frame_id.to_owned(), cid);
                                if let Some(&num_id) = tab.cdp_to_numeric_frame.get(frame_id) {
                                    if let Some(frame_rec) = tab.frames.get_mut(&num_id) {
                                        frame_rec.execution_context_id = Some(cid);
                                    }
                                } else if !tab.main_frame_id.is_empty()
                                    && frame_id == tab.main_frame_id
                                {
                                    if let Some(main) = tab.frames.get_mut(&0) {
                                        main.execution_context_id = Some(cid);
                                    }
                                }
                            }
                        }
                    }
                    "Runtime.executionContextDestroyed" => {
                        if let Some(cid) = event.params["executionContextId"].as_i64() {
                            tab.execution_contexts.remove(&cid);
                            tab.cdp_frame_default_context.retain(|_, v| *v != cid);
                            for frame in tab.frames.values_mut() {
                                if frame.execution_context_id == Some(cid) {
                                    frame.execution_context_id = None;
                                }
                            }
                        }
                    }
                    "Runtime.executionContextsCleared" => {
                        tab.execution_contexts.clear();
                        tab.cdp_frame_default_context.clear();
                        for frame in tab.frames.values_mut() {
                            frame.execution_context_id = None;
                        }
                    }
                    "Network.requestWillBeSent" => {
                        if let Some(req_id) = event.params["requestId"].as_str() {
                            let req = &event.params["request"];
                            let entry = json!({
                                "requestId": req_id,
                                "url": req["url"].as_str().unwrap_or(""),
                                "method": req["method"].as_str().unwrap_or("GET"),
                                "type": event.params["type"].as_str().unwrap_or("Other"),
                                "timestamp": event.params["timestamp"].as_f64().unwrap_or(0.0),
                            });
                            tab.pending_requests.insert(req_id.to_owned(), entry);
                            if tab.pending_requests.len() > MAX_NETWORK_ENTRIES * 2 {
                                tab.pending_requests.clear();
                            }
                        }
                    }
                    "Network.responseReceived" => {
                        if let Some(req_id) = event.params["requestId"].as_str() {
                            let resp = &event.params["response"];
                            let mut entry =
                                tab.pending_requests.remove(req_id).unwrap_or_else(|| {
                                    json!({
                                        "requestId": req_id,
                                        "url": resp["url"].as_str().unwrap_or(""),
                                        "method": "GET",
                                        "type": event.params["type"].as_str().unwrap_or("Other"),
                                    })
                                });
                            entry["status"] = resp["status"].clone();
                            entry["statusText"] = resp["statusText"].clone();
                            entry["mimeType"] = resp["mimeType"].clone();
                            entry["failed"] = Value::Bool(false);
                            if tab.network_requests.len() >= MAX_NETWORK_ENTRIES {
                                tab.network_requests.pop_front();
                            }
                            tab.network_requests.push_back(entry);
                            should_notify = true;
                        }
                    }
                    "Page.javascriptDialogOpening" => {
                        let dlg = json!({
                            "type": event.params["type"].as_str().unwrap_or("alert"),
                            "message": redact_text(event.params["message"].as_str().unwrap_or("")),
                            "defaultPrompt": event.params["defaultPrompt"].as_str().unwrap_or(""),
                            "url": event.params["url"].as_str().unwrap_or(""),
                        });
                        tab.active_dialog = Some(dlg.clone());
                        tab.last_dialog = Some(dlg);
                        should_notify = true;
                    }
                    "Page.javascriptDialogClosed" => {
                        tab.active_dialog = None;
                        should_notify = true;
                    }
                    "Network.loadingFailed" => {
                        if let Some(req_id) = event.params["requestId"].as_str() {
                            let mut entry =
                                tab.pending_requests.remove(req_id).unwrap_or_else(|| {
                                    json!({
                                        "requestId": req_id,
                                        "type": event.params["type"].as_str().unwrap_or("Other"),
                                    })
                                });
                            entry["failed"] = Value::Bool(true);
                            entry["errorText"] = event.params["errorText"].clone();
                            entry["canceled"] = event.params["canceled"].clone();
                            if tab.network_requests.len() >= MAX_NETWORK_ENTRIES {
                                tab.network_requests.pop_front();
                            }
                            tab.network_requests.push_back(entry);
                            should_notify = true;
                        }
                    }
                    _ => {}
                }
            }
        }

        if should_notify {
            self.events_cv.notify_all();
        }
    }
}

impl Drop for OwnerHeadlessState {
    fn drop(&mut self) {
        self.shutdown_all();
    }
}

fn format_console_args(args: &Value) -> String {
    let Some(items) = args.as_array() else {
        return String::new();
    };
    let mut parts = Vec::with_capacity(items.len());
    for arg in items {
        if let Some(val) = arg.get("value") {
            match val {
                Value::String(s) => parts.push(s.clone()),
                other => parts.push(other.to_string()),
            }
        } else if let Some(desc) = arg.get("description").and_then(Value::as_str) {
            parts.push(desc.to_owned());
        } else if let Some(unser) = arg.get("unserializableValue").and_then(Value::as_str) {
            parts.push(unser.to_owned());
        } else if let Some(ty) = arg.get("type").and_then(Value::as_str) {
            parts.push(ty.to_owned());
        }
    }
    parts.join(" ")
}

/// Manages lazily spawned, strictly owner-isolated Headless Chromium sessions.
pub struct HeadlessCdpBackend {
    project_root: PathBuf,
    executable_override: Option<Option<PathBuf>>,
    profile_mode: ProfileMode,
    discovered: OnceLock<Option<PathBuf>>,
    owners: Mutex<HashMap<u64, Arc<OwnerHeadlessState>>>,
    closed: AtomicBool,
}

impl HeadlessCdpBackend {
    pub fn new(project_root: PathBuf) -> Self {
        Self {
            project_root,
            executable_override: None,
            profile_mode: ProfileMode::Ephemeral,
            discovered: OnceLock::new(),
            owners: Mutex::new(HashMap::new()),
            closed: AtomicBool::new(false),
        }
    }

    /// Construct a backend with an explicit profile persistence strategy (e.g.,
    /// `ProfileMode::Persistent(path)` for `tofu browser` daily-driver sessions).
    pub fn with_profile_mode(project_root: PathBuf, profile_mode: ProfileMode) -> Self {
        Self {
            project_root,
            executable_override: None,
            profile_mode,
            discovered: OnceLock::new(),
            owners: Mutex::new(HashMap::new()),
            closed: AtomicBool::new(false),
        }
    }

    /// Construct a backend with an explicit Chromium executable override (`None`
    /// simulates a host with no Chromium installed).
    pub fn with_executable(executable: Option<PathBuf>) -> Self {
        Self {
            project_root: PathBuf::from("."),
            executable_override: Some(executable),
            profile_mode: ProfileMode::Ephemeral,
            discovered: OnceLock::new(),
            owners: Mutex::new(HashMap::new()),
            closed: AtomicBool::new(false),
        }
    }

    pub fn profile_mode(&self) -> &ProfileMode {
        &self.profile_mode
    }

    pub fn executable(&self) -> Option<&Path> {
        if let Some(ref forced) = self.executable_override {
            return forced.as_deref();
        }
        self.discovered
            .get_or_init(|| managed_chromium(&self.project_root))
            .as_deref()
    }

    pub fn is_available(&self) -> bool {
        !self.closed.load(Ordering::Acquire) && self.executable().is_some()
    }

    pub fn has_capability(capability: &str) -> bool {
        HEADLESS_CAPABILITIES.binary_search(&capability).is_ok()
    }

    pub fn has_active_session(&self, owner: u64) -> bool {
        self.owners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&owner)
            .is_some_and(|st| st.active_client().is_some())
    }

    pub fn active_pid(&self, owner: u64) -> Option<u32> {
        self.owners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&owner)
            .and_then(|st| st.active_client().map(|c| c.pid()))
    }

    pub fn profile_path(&self, owner: u64) -> Option<PathBuf> {
        self.owners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&owner)
            .and_then(|st| st.profile_path())
    }

    pub fn status_device(&self, owner: u64) -> Option<Value> {
        if !self.is_available() {
            return None;
        }
        Some(json!({
            "client_id": HEADLESS_DEVICE_ID,
            "profile": HEADLESS_PROFILE,
            "connected": true,
            "backend": "headless_cdp",
            "active": self.has_active_session(owner),
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": HEADLESS_CAPABILITIES,
            "extVersion": "headless-cdp",
        }))
    }

    fn owner_state(&self, owner: u64) -> Result<Arc<OwnerHeadlessState>, CommandError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(CommandError::Cancelled { entered: false });
        }
        let mut map = self.owners.lock().unwrap_or_else(|e| e.into_inner());
        let persistent = match &self.profile_mode {
            ProfileMode::Ephemeral => None,
            ProfileMode::Persistent(base) => {
                // Keep strict owner isolation even under persistent profile mode.
                if owner == 0 {
                    Some(base.clone())
                } else {
                    Some(base.join(format!("owner-{owner}")))
                }
            }
        };
        Ok(Arc::clone(map.entry(owner).or_insert_with(|| {
            Arc::new(OwnerHeadlessState::new(owner, persistent))
        })))
    }

    pub fn execute(
        &self,
        owner: u64,
        kind: &str,
        params: &Value,
        deadline: Instant,
        cancel: &CancelSignal,
    ) -> Result<Value, CommandError> {
        if cancel.is_cancelled() {
            return Err(CommandError::Cancelled { entered: false });
        }
        let Some(executable) = self.executable().map(Path::to_path_buf) else {
            return Err(CommandError::Refused(
                "Headless Chromium is not available on this host.".into(),
            ));
        };
        let state = self.owner_state(owner)?;
        cdp_commands::dispatch(&state, &executable, kind, params, deadline, cancel)
    }

    pub fn close_owner(&self, owner: u64) {
        let removed = self
            .owners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&owner);
        if let Some(st) = removed {
            st.shutdown_all();
        }
    }

    pub fn close_all(&self) {
        self.closed.store(true, Ordering::Release);
        let drained: Vec<_> = self
            .owners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
            .map(|(_, st)| st)
            .collect();
        for st in drained {
            st.shutdown_all();
        }
    }
}

impl Drop for HeadlessCdpBackend {
    fn drop(&mut self) {
        self.close_all();
    }
}

pub(crate) fn is_http_url(raw: &str) -> bool {
    url::Url::parse(raw).is_ok_and(|u| {
        matches!(u.scheme(), "http" | "https")
            && u.host().is_some()
            && u.username().is_empty()
            && u.password().is_none()
    })
}

pub(crate) fn is_protected_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    lower.starts_with("chrome://")
        || lower.starts_with("chrome-extension://")
        || lower.starts_with("devtools://")
        || lower.starts_with("edge://")
        || lower.starts_with("file://")
        || lower.starts_with("view-source:")
        || lower.starts_with("javascript:")
        || lower.starts_with("data:")
        || (lower.starts_with("about:") && lower != "about:blank")
}

pub(crate) fn cdp_err_to_command_err(err: CdpError, entered: bool) -> CommandError {
    match err {
        CdpError::Cancelled => CommandError::Cancelled { entered },
        CdpError::Timeout => CommandError::Extension(ExtensionCommandError {
            message: "Headless Chromium CDP command timed out".to_owned(),
            phase: ExtensionErrorPhase::Timeout,
            code: Some("cdp_command_timeout".to_owned()),
            stack: None,
            page: None,
        }),
        CdpError::Disconnected => {
            if entered {
                CommandError::Lost(
                    "Headless Chromium disconnected during command execution.".into(),
                )
            } else {
                CommandError::Refused("Headless Chromium is disconnected.".into())
            }
        }
        CdpError::Method { code, message } => CommandError::Extension(ExtensionCommandError {
            message: redact_text(&message),
            phase: ExtensionErrorPhase::Runtime,
            code: Some(format!("cdp_{code}")),
            stack: None,
            page: None,
        }),
        CdpError::Protocol(msg) => CommandError::Extension(ExtensionCommandError {
            message: redact_text(&msg),
            phase: ExtensionErrorPhase::Runtime,
            code: Some("cdp_protocol_error".to_owned()),
            stack: None,
            page: None,
        }),
    }
}

pub(crate) fn precheck_error(
    message: impl Into<String>,
    code: &str,
    page: Option<Value>,
) -> CommandError {
    CommandError::Extension(ExtensionCommandError {
        message: redact_text(&message.into()),
        phase: ExtensionErrorPhase::Precheck,
        code: Some(code.to_owned()),
        stack: None,
        page,
    })
}

pub(crate) fn runtime_error(
    message: impl Into<String>,
    code: &str,
    stack: Option<String>,
    page: Option<Value>,
) -> CommandError {
    CommandError::Extension(ExtensionCommandError {
        message: redact_text(&message.into()),
        phase: ExtensionErrorPhase::Runtime,
        code: Some(code.to_owned()),
        stack: stack.map(|s| redact_text(&s)),
        page,
    })
}

pub(crate) fn compile_error(
    message: impl Into<String>,
    code: &str,
    stack: Option<String>,
    page: Option<Value>,
) -> CommandError {
    CommandError::Extension(ExtensionCommandError {
        message: redact_text(&message.into()),
        phase: ExtensionErrorPhase::Compile,
        code: Some(code.to_owned()),
        stack: stack.map(|s| redact_text(&s)),
        page,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::is_known_capability;

    #[test]
    fn headless_capabilities_are_sorted_and_all_known_to_protocol() {
        assert!(HEADLESS_CAPABILITIES.windows(2).all(|w| w[0] < w[1]));
        for cap in HEADLESS_CAPABILITIES {
            assert!(
                is_known_capability(cap),
                "headless capability '{cap}' missing from protocol::ALL_CAPABILITIES"
            );
            assert!(HeadlessCdpBackend::has_capability(cap));
        }
        assert!(!HeadlessCdpBackend::has_capability("nonexistent_cap"));
    }

    #[test]
    fn protected_url_guard_blocks_privileged_and_local_file_schemes() {
        for blocked in [
            "chrome://settings",
            "chrome-extension://abc/bg.html",
            "devtools://devtools/bundled/inspector.html",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "data:text/html,<h1>hi</h1>",
            "about:config",
        ] {
            assert!(is_protected_url(blocked), "expected protected: {blocked}");
        }
        assert!(!is_protected_url("https://example.test/page"));
        assert!(!is_protected_url("http://127.0.0.1:8080/app"));
        assert!(!is_protected_url("about:blank"));
    }

    #[test]
    fn unavailable_backend_reports_false_and_refuses_without_spawning() {
        let backend = HeadlessCdpBackend::with_executable(None);
        assert!(!backend.is_available());
        assert!(backend.status_device(7).is_none());
        let cancel = CancelSignal::new();
        let err = backend
            .execute(
                7,
                "list_tabs",
                &json!({}),
                Instant::now() + std::time::Duration::from_secs(5),
                &cancel,
            )
            .unwrap_err();
        assert!(matches!(err, CommandError::Refused(_)));
    }

    #[test]
    fn bridge_device_selection_gives_paired_extension_strict_priority_over_headless() {
        use crate::bridge::{BridgePort, BrowserBridge};
        use std::fs;
        use std::thread;
        use std::time::Duration;

        let dir = std::env::temp_dir().join(format!("tofu-headless-prio-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        // Use a dummy path so headless reports available without spawning Chromium.
        let bridge =
            BrowserBridge::with_headless_executable(dir.clone(), Some(PathBuf::from("/bin/true")));

        // 1. No paired extension -> status["clients"] stays empty (extension not connected),
        //    headlessAvailable is true, and select_device(7, None) selects headless!
        let st = bridge.status(7).unwrap();
        assert!(st["clients"].as_array().unwrap().is_empty());
        assert_eq!(st["headlessAvailable"], true);
        assert_eq!(st["headlessDevice"]["client_id"], HEADLESS_DEVICE_ID);
        let dev = bridge.select_device(7, None).unwrap();
        assert!(dev.is_headless());
        assert_eq!(dev.owner(), 7);
        // Lazy loading: status + select_device NEVER spawn Chromium.
        assert!(!bridge.headless_active(7));

        // 2. Explicit non-headless pinned device must NOT silently fall back to headless.
        assert!(matches!(
            bridge.select_device(7, Some("missing-ext")),
            Err(CommandError::Refused(_))
        ));

        // 3. Connect a paired Chrome Extension -> it takes STRICT priority for select_device(7, None)!
        let b2 = Arc::clone(&bridge);
        let poller = thread::spawn(move || {
            let _ = b2.poll(
                7,
                &json!({
                    "clientId": "laptop-ext",
                    "profile": "work",
                    "protocolVersion": 2,
                    "capabilities": ["tabs", "read"],
                    "results": []
                }),
            );
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while bridge.select_device(7, Some("laptop-ext")).is_err() {
            assert!(Instant::now() < deadline);
            thread::yield_now();
        }
        let auto_selected = bridge.select_device(7, None).unwrap();
        assert!(!auto_selected.is_headless());
        assert_eq!(auto_selected.id, "laptop-ext");
        assert_eq!(auto_selected.profile, "work");

        // 4. Explicit `headless` targeting still selects headless even when extension is connected.
        let explicit_headless = bridge.select_device(7, Some(HEADLESS_DEVICE_ID)).unwrap();
        assert!(explicit_headless.is_headless());

        // 5. Foreign owner 8 does NOT see owner 7's extension, falls back to owner 8's own headless.
        let owner8 = bridge.select_device(8, None).unwrap();
        assert!(owner8.is_headless());
        assert_eq!(owner8.owner(), 8);

        bridge.close();
        let _ = poller.join();
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    fn chromium_procs_using_profile(profile_dir: &Path) -> Vec<PathBuf> {
        let needle = format!("--user-data-dir={}", profile_dir.display());
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return Vec::new();
        };
        entries
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let p = entry.path();
                let raw = std::fs::read(p.join("cmdline")).ok()?;
                let joined = String::from_utf8_lossy(&raw);
                joined.contains(&needle).then_some(p)
            })
            .collect()
    }

    #[test]
    fn live_headless_chromium_owner_isolation_and_zero_leaked_processes() {
        use crate::bridge::{BridgePort, BrowserBridge, CommandAccess, CookiePresenceRequest};
        use std::fs;
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::atomic::AtomicBool;
        use std::thread;
        use std::time::Duration;

        let Some(chromium) = managed_chromium(Path::new(".")) else {
            eprintln!("SKIPPING live_headless_chromium_owner_isolation: no managed Chromium found");
            return;
        };

        // Local loopback HTTP fixture server.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let server = thread::spawn(move || {
            while !stop_srv.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut req = [0u8; 4096];
                        let n = stream.read(&mut req).unwrap_or(0);
                        let req_str = String::from_utf8_lossy(&req[..n]);
                        let path = req_str
                            .lines()
                            .next()
                            .and_then(|l| l.split_whitespace().nth(1))
                            .unwrap_or("/");
                        let (body, extra_hdr) = if path == "/owner-a" {
                            (
                                "<!doctype html><html><head><title>Owner A</title></head><body><h1>Secret Owner A</h1></body></html>",
                                "Set-Cookie: owner_a_sid=valA; Path=/\r\n",
                            )
                        } else {
                            (
                                "<!doctype html><html><head><title>Owner B</title></head><body><h1>Owner B Page</h1></body></html>",
                                "Set-Cookie: owner_b_sid=valB; Path=/\r\n",
                            )
                        };
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\n{extra_hdr}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let cfg = std::env::temp_dir().join(format!("tofu-headless-iso-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&cfg).unwrap();
        let bridge = BrowserBridge::with_headless_executable(cfg.clone(), Some(chromium));

        let dev_a = bridge.select_device(101, None).unwrap();
        let dev_b = bridge.select_device(202, None).unwrap();
        assert!(dev_a.is_headless() && dev_b.is_headless());

        // Owner A opens /owner-a
        let tab_a = bridge
            .enqueue(
                &dev_a,
                "create_tab",
                "tabs",
                json!({"url": format!("http://{addr}/owner-a"), "waitForLoad": true}),
                CommandAccess {
                    read_urls: vec![format!("http://{addr}/owner-a")],
                    write_url: None,
                },
                Duration::from_secs(30),
                Arc::new(|| false),
            )
            .unwrap()
            .wait()
            .unwrap();
        let tab_a_id = tab_a["id"].as_u64().unwrap();
        let prof_a = bridge.headless_profile_path(101).unwrap();
        assert!(bridge.headless_active(101));
        assert!(!bridge.headless_active(202));

        // Owner B sees ZERO tabs before opening its own, and CANNOT read Owner A's tab!
        let tabs_b_empty = bridge
            .enqueue(
                &dev_b,
                "list_tabs",
                "tabs",
                json!({}),
                CommandAccess::default(),
                Duration::from_secs(10),
                Arc::new(|| false),
            )
            .unwrap()
            .wait()
            .unwrap();
        assert_eq!(tabs_b_empty, json!([]));

        let cross_read = bridge
            .enqueue(
                &dev_b,
                "read_tab",
                "read",
                json!({"tabId": tab_a_id}),
                CommandAccess::default(),
                Duration::from_secs(10),
                Arc::new(|| false),
            )
            .unwrap()
            .wait();
        assert!(
            matches!(cross_read, Err(CommandError::Extension(_))),
            "Owner B must never read Owner A's tab: {cross_read:?}"
        );

        // Owner A has owner_a_sid cookie; Owner B does NOT!
        let pres_a = Arc::clone(&bridge)
            .cookie_presence(
                101,
                CookiePresenceRequest {
                    domain: "127.0.0.1".into(),
                    names: vec!["owner_a_sid".into(), "owner_b_sid".into()],
                    client_id: None,
                },
            )
            .unwrap();
        assert!(pres_a.has_cookies);
        assert_eq!(pres_a.matched, vec!["owner_a_sid"]);

        // Owner B opens /owner-b -> separate profile & separate cookie jar.
        let tab_b = bridge
            .enqueue(
                &dev_b,
                "create_tab",
                "tabs",
                json!({"url": format!("http://{addr}/owner-b"), "waitForLoad": true}),
                CommandAccess {
                    read_urls: vec![format!("http://{addr}/owner-b")],
                    write_url: None,
                },
                Duration::from_secs(30),
                Arc::new(|| false),
            )
            .unwrap()
            .wait()
            .unwrap();
        let tab_b_id = tab_b["id"].as_u64().unwrap();
        let prof_b = bridge.headless_profile_path(202).unwrap();
        assert_ne!(prof_a, prof_b);
        assert_ne!(bridge.headless_pid(101), bridge.headless_pid(202));

        let pres_b = Arc::clone(&bridge)
            .cookie_presence(
                202,
                CookiePresenceRequest {
                    domain: "127.0.0.1".into(),
                    names: vec!["owner_a_sid".into(), "owner_b_sid".into()],
                    client_id: None,
                },
            )
            .unwrap();
        assert!(pres_b.has_cookies);
        assert_eq!(pres_b.matched, vec!["owner_b_sid"]);

        // Closing Owner A's last tab retires Owner A's Chromium immediately while Owner B stays alive!
        let _ = bridge
            .enqueue(
                &dev_a,
                "close_tab",
                "tabs",
                json!({"tabId": tab_a_id}),
                CommandAccess::default(),
                Duration::from_secs(10),
                Arc::new(|| false),
            )
            .unwrap()
            .wait()
            .unwrap();
        assert!(!bridge.headless_active(101));
        assert!(bridge.headless_active(202));
        #[cfg(target_os = "linux")]
        assert!(
            chromium_procs_using_profile(&prof_a).is_empty(),
            "Owner A Chromium leaked after closing last tab!"
        );

        // Close Owner B's tab & close bridge -> zero leaked Chromium processes & profiles cleaned up.
        let _ = bridge
            .enqueue(
                &dev_b,
                "close_tab",
                "tabs",
                json!({"tabId": tab_b_id}),
                CommandAccess::default(),
                Duration::from_secs(10),
                Arc::new(|| false),
            )
            .unwrap()
            .wait()
            .unwrap();
        assert!(!bridge.headless_active(202));

        bridge.close();
        #[cfg(target_os = "linux")]
        {
            assert!(chromium_procs_using_profile(&prof_a).is_empty());
            assert!(chromium_procs_using_profile(&prof_b).is_empty());
        }
        assert!(
            !prof_a.exists(),
            "profile A should be removed on bridge.close()"
        );
        assert!(
            !prof_b.exists(),
            "profile B should be removed on bridge.close()"
        );

        stop.store(true, Ordering::Relaxed);
        let _ = server.join();
        let _ = fs::remove_dir_all(&cfg);
    }

    #[test]
    fn live_headless_chromium_v5100_shadow_dom_combobox_richtext_upload_batch_and_persistent_profile(
    ) {
        use std::fs;
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::atomic::AtomicBool;
        use std::thread;
        use std::time::Duration;

        let Some(_chromium) = managed_chromium(Path::new(".")) else {
            eprintln!("SKIPPING live_headless_chromium_v5100: no managed Chromium found");
            return;
        };

        let html = r#"<!doctype html>
<html>
<head><title>Job Portal v5.10</title></head>
<body>
  <h1>Application Portal</h1>
  <form id="apply-form">
    <label for="cand-name">Full Name</label>
    <input id="cand-name" name="fullName" required placeholder="Your Name" />

    <label for="cand-pass">Portal Password</label>
    <input id="cand-pass" type="password" name="password" value="TOP_SECRET_999" />

    <div role="combobox" id="role-combo" aria-label="Target Role" aria-expanded="false" tabindex="0">Select role</div>
    <div id="role-list" role="listbox" style="display:none">
      <div role="option" data-val="swe">Staff Systems Engineer</div>
      <div role="option" data-val="mle">Research Scientist</div>
    </div>

    <div id="cover-editor" contenteditable="true" role="textbox" aria-label="Cover Note" style="min-height:40px;border:1px solid #888"></div>

    <div class="upload-box">
      <span>Resume PDF</span>
      <input id="resume-file" type="file" style="display:none" />
    </div>

    <div id="shadow-host"></div>
    <button type="button" id="submit-app">Submit Application</button>
  </form>
  <div id="result-banner"></div>
  <script>
    const combo = document.getElementById('role-combo');
    const list = document.getElementById('role-list');
    combo.addEventListener('click', () => {
      list.style.display = 'block';
      combo.setAttribute('aria-expanded', 'true');
    });
    list.querySelectorAll('[role="option"]').forEach(opt => {
      opt.addEventListener('click', () => {
        combo.textContent = opt.textContent;
        combo.dataset.selected = opt.dataset.val;
        list.style.display = 'none';
        combo.setAttribute('aria-expanded', 'false');
      });
    });

    const host = document.getElementById('shadow-host');
    const shadow = host.attachShadow({mode: 'open'});
    shadow.innerHTML = '<label for="sh-email">Shadow Email</label><input id="sh-email" placeholder="shadow@example.com" /><button id="sh-ping" type="button">Shadow Ping</button><span id="sh-out"></span>';
    shadow.getElementById('sh-ping').addEventListener('click', () => {
      shadow.getElementById('sh-out').textContent = 'pong:' + shadow.getElementById('sh-email').value;
    });

    document.getElementById('submit-app').addEventListener('click', () => {
      const files = document.getElementById('resume-file').files;
      document.getElementById('result-banner').textContent = JSON.stringify({
        name: document.getElementById('cand-name').value,
        role: combo.dataset.selected || '',
        cover: document.getElementById('cover-editor').innerText.trim(),
        file: files && files[0] ? files[0].name : '',
        shadow: shadow.getElementById('sh-out').textContent
      });
    });
  </script>
</body>
</html>"#;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let html_owned = html.to_string();
        let server = thread::spawn(move || {
            while !stop_srv.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut req = [0u8; 4096];
                        let n = stream.read(&mut req).unwrap_or(0);
                        let req_str = String::from_utf8_lossy(&req[..n]);
                        let path = req_str
                            .lines()
                            .next()
                            .and_then(|l| l.split_whitespace().nth(1))
                            .unwrap_or("/");
                        let (body, extra) = if path == "/set-cookie" {
                            (
                                "<!doctype html><html><head><title>Cookie Set</title></head><body>OK</body></html>".to_string(),
                                "Set-Cookie: persistent_token=saved_ok; Path=/; Max-Age=3600\r\n",
                            )
                        } else {
                            (html_owned.clone(), "")
                        };
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let tmp_root =
            std::env::temp_dir().join(format!("tofu-v5100-e2e-{}", uuid::Uuid::new_v4()));
        let profile_dir = tmp_root.join("persistent-profile");
        fs::create_dir_all(&profile_dir).unwrap();
        let resume_path = tmp_root.join("alice_resume.pdf");
        fs::write(&resume_path, b"%PDF-1.4\n%mock resume\n").unwrap();

        let cancel = CancelSignal::new();
        let deadline = || Instant::now() + Duration::from_secs(30);

        // Session 1: Exercise Shadow DOM, ARIA combobox, contenteditable, hidden file upload, form_inspect, batch, and persistent cookie!
        {
            let backend = HeadlessCdpBackend::with_profile_mode(
                PathBuf::from("."),
                ProfileMode::Persistent(profile_dir.clone()),
            );
            let tab = backend
                .execute(
                    0,
                    "create_tab",
                    &json!({"url": format!("http://{addr}/apply"), "waitForLoad": true}),
                    deadline(),
                    &cancel,
                )
                .unwrap();
            let tab_id = tab["id"].as_u64().unwrap();

            // 1. form_inspect finds light DOM + Shadow DOM fields and redacts password!
            let form = backend
                .execute(
                    0,
                    "form_inspect",
                    &json!({"tabId": tab_id}),
                    deadline(),
                    &cancel,
                )
                .unwrap();
            let form_json = form.to_string();
            assert!(
                !form_json.contains("TOP_SECRET_999"),
                "password leaked in form_inspect: {form_json}"
            );
            let fields = form["value"]["fields"].as_array().unwrap();
            assert!(
                fields.iter().any(|f| f["shadow"] == true),
                "expected Shadow DOM field in form_inspect: {fields:?}"
            );

            // 2. Shadow DOM piercing (`>>>`) + contenteditable + ARIA combobox + batch!
            let batch = backend
                .execute(
                    0,
                    "page_batch",
                    &json!({
                        "tabId": tab_id,
                        "snapshotAfter": true,
                        "steps": [
                            {"action": "fill", "selector": "#cand-name", "value": "Alice Researcher"},
                            {"action": "select", "selector": "#role-combo", "label": "Research Scientist"},
                            {"action": "fill", "selector": "#cover-editor", "value": "Excited to build systems!"},
                            {"action": "fill", "selector": "#shadow-host >>> #sh-email", "value": "alice@openreview.net"},
                            {"action": "click", "selector": "#shadow-host >>> #sh-ping"}
                        ]
                    }),
                    deadline(),
                    &cancel,
                )
                .unwrap();
            assert_eq!(batch["value"]["ok"], true, "batch failed: {batch}");
            assert_eq!(batch["value"]["completed"], 5);
            assert!(batch["value"]["snapshot"].is_object());

            // 3. Hidden `<input type="file">` upload via direct CDP `filePaths` + workspaceRoot confinement
            let uploaded = backend
                .execute(
                    0,
                    "page_upload",
                    &json!({
                        "tabId": tab_id,
                        "selector": ".upload-box",
                        "workspaceRoot": tmp_root.to_string_lossy(),
                        "filePaths": [resume_path.to_string_lossy()]
                    }),
                    deadline(),
                    &cancel,
                )
                .unwrap();
            assert_eq!(
                uploaded["value"]["applied"], true,
                "upload failed: {uploaded}"
            );
            assert_eq!(uploaded["value"]["count"], 1);

            // 4. Submit & verify every single field landed accurately!
            backend
                .execute(
                    0,
                    "page_click",
                    &json!({"tabId": tab_id, "selector": "#submit-app"}),
                    deadline(),
                    &cancel,
                )
                .unwrap();
            let banner = backend
                .execute(
                    0,
                    "page_execute",
                    &json!({"tabId": tab_id, "code": "JSON.parse(document.getElementById('result-banner').textContent)"}),
                    deadline(),
                    &cancel,
                )
                .unwrap();
            assert_eq!(banner["value"]["name"], "Alice Researcher");
            assert_eq!(banner["value"]["role"], "mle");
            assert_eq!(banner["value"]["cover"], "Excited to build systems!");
            assert_eq!(banner["value"]["file"], "alice_resume.pdf");
            assert_eq!(banner["value"]["shadow"], "pong:alice@openreview.net");

            // 5. Visit /set-cookie so Chromium persists cookie to `profile_dir`.
            backend
                .execute(
                    0,
                    "navigate",
                    &json!({"tabId": tab_id, "url": format!("http://{addr}/set-cookie"), "waitForLoad": true}),
                    deadline(),
                    &cancel,
                )
                .unwrap();
            backend.close_all();
        }

        // Persistent profile directory MUST still exist after shutdown!
        assert!(
            profile_dir.exists(),
            "persistent profile dir was wrongly deleted"
        );

        // Session 2: Relaunch a brand-new HeadlessCdpBackend on the same persistent profile
        // and verify the persistent cookie survived across restarts!
        {
            let backend2 = HeadlessCdpBackend::with_profile_mode(
                PathBuf::from("."),
                ProfileMode::Persistent(profile_dir.clone()),
            );
            let tab2 = backend2
                .execute(
                    0,
                    "create_tab",
                    &json!({"url": format!("http://{addr}/apply"), "waitForLoad": true}),
                    deadline(),
                    &cancel,
                )
                .unwrap();
            let _tab2_id = tab2["id"].as_u64().unwrap();
            let presence = backend2
                .execute(
                    0,
                    "cookie_presence",
                    &json!({"domain": "127.0.0.1", "names": ["persistent_token"]}),
                    deadline(),
                    &cancel,
                )
                .unwrap();
            let matches = presence.as_array().unwrap();
            assert!(
                matches.iter().any(|m| m["name"] == "persistent_token"),
                "persistent cookie did not survive Chromium restart: {presence}"
            );
            backend2.close_all();
        }

        stop.store(true, Ordering::Relaxed);
        let _ = server.join();
        let _ = fs::remove_dir_all(&tmp_root);
    }

    #[test]
    fn detached_target_promotes_fallback_tab_active_flag() {
        let state = OwnerHeadlessState::new(7, None);
        {
            let mut rt = state.runtime.lock().unwrap();
            rt.tabs
                .insert(1, TabRecord::new(1, "t1".into(), "s1".into(), true));
            rt.tabs
                .insert(2, TabRecord::new(2, "t2".into(), "s2".into(), false));
            rt.target_to_tab.insert("t1".into(), 1);
            rt.target_to_tab.insert("t2".into(), 2);
            rt.session_to_tab.insert("s1".into(), 1);
            rt.session_to_tab.insert("s2".into(), 2);
            rt.active_tab = Some(1);
        }
        state.handle_cdp_event(CdpEvent {
            session_id: None,
            method: "Target.detachedFromTarget".into(),
            params: json!({"sessionId": "s1"}),
        });
        let rt = state.runtime.lock().unwrap();
        assert_eq!(rt.active_tab, Some(2));
        assert!(rt.tabs[&2].active);
    }

    #[test]
    fn execution_context_created_before_frame_mapping_is_preserved_by_cdp_frame_id() {
        let state = OwnerHeadlessState::new(7, None);
        {
            let mut rt = state.runtime.lock().unwrap();
            rt.tabs
                .insert(1, TabRecord::new(1, "t1".into(), "s1".into(), true));
            rt.session_to_tab.insert("s1".into(), 1);
            rt.active_tab = Some(1);
        }
        // Subframe executionContextCreated arrives before main_frame_id or frame mapping exists:
        // must NOT overwrite frame 0 and must attach once frame mapping arrives.
        state.handle_cdp_event(CdpEvent {
            session_id: Some("s1".into()),
            method: "Runtime.executionContextCreated".into(),
            params: json!({
                "context": {
                    "id": 42,
                    "origin": "https://sub.example",
                    "name": "",
                    "auxData": { "frameId": "F-SUB", "isDefault": true }
                }
            }),
        });
        {
            let rt = state.runtime.lock().unwrap();
            let tab = &rt.tabs[&1];
            assert_eq!(tab.frames[&0].execution_context_id, None);
            assert_eq!(tab.cdp_frame_default_context.get("F-SUB"), Some(&42));
        }
        state.handle_cdp_event(CdpEvent {
            session_id: Some("s1".into()),
            method: "Page.frameNavigated".into(),
            params: json!({
                "frame": {
                    "id": "F-MAIN",
                    "url": "https://main.example/",
                    "loaderId": "L-MAIN"
                }
            }),
        });
        state.handle_cdp_event(CdpEvent {
            session_id: Some("s1".into()),
            method: "Page.frameNavigated".into(),
            params: json!({
                "frame": {
                    "id": "F-SUB",
                    "parentId": "F-MAIN",
                    "url": "https://sub.example/inner",
                    "loaderId": "L-SUB"
                }
            }),
        });
        {
            let rt = state.runtime.lock().unwrap();
            let tab = &rt.tabs[&1];
            assert_eq!(tab.frames[&0].execution_context_id, None);
            assert_eq!(tab.frames[&1].cdp_frame_id, "F-SUB");
            assert_eq!(
                tab.frames[&1].parent_cdp_frame_id.as_deref(),
                Some("F-MAIN")
            );
            assert_eq!(tab.frames[&1].execution_context_id, Some(42));
        }
        // Destroying context 42 clears both maps.
        state.handle_cdp_event(CdpEvent {
            session_id: Some("s1".into()),
            method: "Runtime.executionContextDestroyed".into(),
            params: json!({ "executionContextId": 42 }),
        });
        let rt = state.runtime.lock().unwrap();
        let tab = &rt.tabs[&1];
        assert_eq!(tab.frames[&1].execution_context_id, None);
        assert!(!tab.cdp_frame_default_context.contains_key("F-SUB"));
    }
}
