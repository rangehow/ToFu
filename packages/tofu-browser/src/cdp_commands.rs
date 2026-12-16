//! Chrome DevTools Protocol (CDP) command handlers for `HeadlessCdpBackend`.
//!
//! Every handler mirrors the exact wire contract of `browser_extension/background.js`
//! so `BrowserTools` (`packages/tofu-core-rs/src/engine/tools/browser.rs`) and
//! `BrowserBridge` (`packages/tofu-browser/src/bridge.rs`) operate identically
//! whether backed by a paired Chrome Extension or the built-in Headless Chromium
//! CDP backend.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::bridge::CommandError;
use crate::cdp_backend::{
    cdp_err_to_command_err, compile_error, is_http_url, is_protected_url, precheck_error,
    runtime_error, OwnerHeadlessState, TabRecord,
};
use crate::cdp_pipe::{CancelSignal, CdpError, CdpPipeClient};
use crate::url_util::normalize_domain;

const DEFAULT_VIEWPORT_WIDTH: u32 = 1280;
const DEFAULT_VIEWPORT_HEIGHT: u32 = 800;

pub(crate) fn dispatch(
    owner: &Arc<OwnerHeadlessState>,
    executable: &Path,
    kind: &str,
    params: &Value,
    deadline: Instant,
    cancel: &CancelSignal,
) -> Result<Value, CommandError> {
    match kind {
        "list_tabs" => cmd_list_tabs(owner, params),
        "create_tab" => cmd_create_tab(owner, executable, params, deadline, cancel),
        "navigate" => cmd_navigate(owner, executable, params, deadline, cancel),
        "close_tab" => cmd_close_tab(owner, params, deadline, cancel),
        "update_tab" => cmd_update_tab(owner, executable, params, deadline, cancel),
        "go_back" => cmd_history_step(owner, params, -1, deadline, cancel),
        "go_forward" => cmd_history_step(owner, params, 1, deadline, cancel),
        "reload" => cmd_reload(owner, params, deadline, cancel),
        "page_state" => cmd_page_state(owner, params, deadline, cancel),
        "read_tab" => cmd_read_tab(owner, params, deadline, cancel),
        "page_snapshot" | "get_interactive_elements" => {
            cmd_page_snapshot(owner, kind, params, deadline, cancel)
        }
        "page_som_overlay" => cmd_page_som_overlay(owner, params, deadline, cancel),
        "page_click" | "click_element" => cmd_page_click(owner, params, deadline, cancel),
        "page_fill" | "type_text" => cmd_page_fill(owner, kind, params, deadline, cancel),
        "page_press" | "keyboard_input" => cmd_page_press(owner, params, deadline, cancel),
        "hover_element" => cmd_hover_element(owner, params, deadline, cancel),
        "scroll_page" => cmd_scroll_page(owner, params, deadline, cancel),
        "page_select" | "select_option" => cmd_page_select(owner, params, deadline, cancel),
        "page_check" => cmd_page_check(owner, params, deadline, cancel),
        "page_drag" => cmd_page_drag(owner, params, deadline, cancel),
        "wait_for_element" => cmd_wait_for_element(owner, params, deadline, cancel),
        "screenshot_tab" => cmd_screenshot_tab(owner, params, deadline, cancel),
        "page_execute" | "execute_js" => cmd_page_execute(owner, params, deadline, cancel),
        "devtools" => cmd_devtools(owner, params, deadline, cancel),
        "get_cookies" => cmd_get_cookies(owner, params, deadline, cancel),
        "cookie_presence" => cmd_cookie_presence(owner, params, deadline, cancel),
        "get_history" => cmd_get_history(owner, params),
        "research_url" => cmd_research_url(owner, executable, params, deadline, cancel),
        "resolve_download_url" => cmd_resolve_download_url(owner, params, deadline, cancel),
        "download_url" => cmd_download_url(owner, executable, params, deadline, cancel),
        _ => Err(precheck_error(
            format!("Unknown command: {kind}"),
            "unknown_command",
            None,
        )),
    }
}

// ═══════════════════════════════════════════════════════
//  Session & Frame Helpers
// ═══════════════════════════════════════════════════════

struct TabHandle {
    client: Arc<CdpPipeClient>,
    tab_id: u64,
    target_id: String,
    session_id: String,
    url: String,
    document_id: String,
    frame_id: i64,
    execution_context_id: Option<i64>,
    page_summary: Value,
}

fn resolve_tab(
    owner: &Arc<OwnerHeadlessState>,
    params: &Value,
    require_http_non_protected: bool,
) -> Result<TabHandle, CommandError> {
    let rt = owner.runtime.lock().unwrap_or_else(|e| e.into_inner());
    let Some(client) = rt.client.as_ref().filter(|c| !c.is_closed()).cloned() else {
        return Err(precheck_error(
            "No open headless browser tabs. Call browser_navigate first.",
            "tab_not_found",
            None,
        ));
    };
    let requested_tab = params.get("tabId").and_then(Value::as_u64);
    let tab_id = match requested_tab {
        Some(tid) => tid,
        None => rt
            .active_tab
            .or_else(|| rt.tabs.keys().copied().min())
            .ok_or_else(|| {
                precheck_error(
                    "No open headless browser tabs. Call browser_navigate first.",
                    "tab_not_found",
                    None,
                )
            })?,
    };
    let Some(tab) = rt.tabs.get(&tab_id) else {
        return Err(precheck_error(
            format!("Tab {tab_id} not found"),
            "tab_not_found",
            None,
        ));
    };
    if require_http_non_protected && is_protected_url(&tab.url) {
        return Err(precheck_error(
            format!("Cannot interact with protected page: {}", tab.url),
            "protected_url",
            Some(tab.page_summary()),
        ));
    }
    let frame_id = params.get("frameId").and_then(Value::as_i64).unwrap_or(0);
    let (frame_url, doc_id, exec_ctx) = if let Some(fr) = tab.frames.get(&frame_id) {
        (
            fr.url.clone(),
            fr.document_id.clone(),
            fr.execution_context_id,
        )
    } else if frame_id == 0 {
        (tab.url.clone(), tab.document_id.clone(), None)
    } else {
        return Err(precheck_error(
            format!("Frame {frame_id} not found in tab {tab_id}"),
            "frame_not_found",
            Some(tab.page_summary()),
        ));
    };

    if let Some(expected_domain) = params
        .get("expectedDomain")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        let current_domain = normalize_domain(&frame_url);
        if current_domain != normalize_domain(expected_domain) {
            return Err(precheck_error(
                format!(
                    "Page origin changed: expected domain '{expected_domain}', observed '{current_domain}'."
                ),
                "origin_changed",
                Some(tab.page_summary()),
            ));
        }
    }
    if let Some(expected_doc) = params
        .get("expectedDocumentId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        if doc_id != expected_doc {
            return Err(precheck_error(
                "Page document changed before command execution. Refresh page state and retry.",
                "document_changed",
                Some(tab.page_summary()),
            ));
        }
    }
    Ok(TabHandle {
        client,
        tab_id,
        target_id: tab.target_id.clone(),
        session_id: tab.session_id.clone(),
        url: tab.url.clone(),
        document_id: doc_id,
        frame_id,
        execution_context_id: exec_ctx,
        page_summary: tab.page_summary(),
    })
}

fn eval_in_handle(
    handle: &TabHandle,
    expression: &str,
    await_promise: bool,
    deadline: Instant,
    cancel: &CancelSignal,
) -> Result<Value, CdpError> {
    let mut args = json!({
        "expression": expression,
        "returnByValue": true,
        "awaitPromise": await_promise,
    });
    if handle.frame_id != 0 {
        if let Some(ctx_id) = handle.execution_context_id {
            args["contextId"] = json!(ctx_id);
        }
    }
    handle.client.call(
        Some(&handle.session_id),
        "Runtime.evaluate",
        args,
        deadline,
        cancel,
    )
}

fn refresh_tab_metadata(
    owner: &Arc<OwnerHeadlessState>,
    client: &Arc<CdpPipeClient>,
    tab_id: u64,
    session_id: &str,
    deadline: Instant,
    cancel: &CancelSignal,
) -> Result<Value, CommandError> {
    let tree = client
        .call(
            Some(session_id),
            "Page.getFrameTree",
            json!({}),
            deadline,
            cancel,
        )
        .map_err(|e| cdp_err_to_command_err(e, false))?;
    let meta = client
        .call(
            Some(session_id),
            "Runtime.evaluate",
            json!({
                "expression": "({url: location.href || '', title: document.title || '', readyState: document.readyState || 'complete'})",
                "returnByValue": true,
            }),
            deadline,
            cancel,
        )
        .ok();
    let eval_val = meta.as_ref().map(|m| &m["result"]["value"]);

    let mut rt = owner.runtime.lock().unwrap_or_else(|e| e.into_inner());
    let Some(tab) = rt.tabs.get_mut(&tab_id) else {
        return Err(precheck_error(
            format!("Tab {tab_id} closed during operation"),
            "tab_not_found",
            None,
        ));
    };

    if let Some(root) = tree.get("frameTree") {
        sync_frame_tree(tab, root, true);
    }
    if let Some(val) = eval_val {
        if let Some(u) = val["url"].as_str().filter(|s| !s.is_empty()) {
            tab.url = u.to_owned();
            if let Some(main) = tab.frames.get_mut(&0) {
                main.url = u.to_owned();
            }
        }
        if let Some(t) = val["title"].as_str() {
            tab.title = t.to_owned();
        }
        if val["readyState"].as_str() == Some("complete") {
            tab.status = "complete".to_owned();
        }
    }
    Ok(tab.page_summary())
}

fn sync_frame_tree(tab: &mut TabRecord, node: &Value, is_root: bool) {
    let frame = &node["frame"];
    let fid = frame["id"].as_str().unwrap_or("");
    let url = frame["url"].as_str().unwrap_or("");
    let loader_id = frame["loaderId"].as_str();
    tab.ensure_frame_mapping(fid, is_root, url, loader_id);
    if is_root && !url.is_empty() {
        tab.url = url.to_owned();
    }
    if let Some(children) = node["childFrames"].as_array() {
        for child in children {
            sync_frame_tree(tab, child, false);
        }
    }
}

fn wait_for_load_event(
    owner: &Arc<OwnerHeadlessState>,
    client: &Arc<CdpPipeClient>,
    tab_id: u64,
    session_id: &str,
    before_load_gen: u64,
    deadline: Instant,
    cancel: &CancelSignal,
) -> Result<(), CommandError> {
    if cancel.attach_condvar(Arc::clone(&owner.events_cv)) {
        client.send_best_effort(Some(session_id), "Page.stopLoading", json!({}));
        return Err(CommandError::Cancelled { entered: true });
    }
    let mut rt = owner.runtime.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        if cancel.is_cancelled() {
            drop(rt);
            client.send_best_effort(Some(session_id), "Page.stopLoading", json!({}));
            return Err(CommandError::Cancelled { entered: true });
        }
        if client.is_closed() {
            return Err(CommandError::Lost(
                "Headless Chromium disconnected during page navigation.".into(),
            ));
        }
        let Some(tab) = rt.tabs.get(&tab_id) else {
            return Err(precheck_error(
                format!("Tab {tab_id} closed during navigation"),
                "tab_not_found",
                None,
            ));
        };
        if tab.load_gen > before_load_gen {
            return Ok(());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            drop(rt);
            client.send_best_effort(Some(session_id), "Page.stopLoading", json!({}));
            return Err(cdp_err_to_command_err(CdpError::Timeout, true));
        }
        let (guard, _) = owner
            .events_cv
            .wait_timeout(rt, remaining)
            .unwrap_or_else(|e| e.into_inner());
        rt = guard;
    }
}

fn maybe_settle_triggered_navigation(
    owner: &Arc<OwnerHeadlessState>,
    client: &Arc<CdpPipeClient>,
    tab_id: u64,
    deadline: Instant,
    cancel: &CancelSignal,
) -> Result<(), CommandError> {
    let is_loading = {
        let rt = owner.runtime.lock().unwrap_or_else(|e| e.into_inner());
        rt.tabs.get(&tab_id).is_some_and(|t| t.status == "loading")
    };
    if !is_loading {
        return Ok(());
    }
    if cancel.attach_condvar(Arc::clone(&owner.events_cv)) {
        return Err(CommandError::Cancelled { entered: true });
    }
    let mut rt = owner.runtime.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        if cancel.is_cancelled() {
            return Err(CommandError::Cancelled { entered: true });
        }
        let Some(tab) = rt.tabs.get(&tab_id) else {
            return Ok(());
        };
        if tab.status == "complete" || client.is_closed() {
            return Ok(());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(());
        }
        let (guard, _) = owner
            .events_cv
            .wait_timeout(rt, remaining)
            .unwrap_or_else(|e| e.into_inner());
        rt = guard;
    }
}

// ═══════════════════════════════════════════════════════
//  Tab Lifecycle Commands
// ═══════════════════════════════════════════════════════

fn cmd_list_tabs(owner: &Arc<OwnerHeadlessState>, params: &Value) -> Result<Value, CommandError> {
    let rt = owner.runtime.lock().unwrap_or_else(|e| e.into_inner());
    let filter_active = params.get("active").and_then(Value::as_bool);
    let mut sorted: Vec<&TabRecord> = rt.tabs.values().collect();
    sorted.sort_by_key(|t| t.id);
    let out: Vec<Value> = sorted
        .into_iter()
        .enumerate()
        .filter(|(_, tab)| filter_active.is_none_or(|want| tab.active == want))
        .map(|(idx, tab)| tab.summary_json(idx))
        .collect();
    Ok(Value::Array(out))
}

fn cmd_create_tab(
    owner: &Arc<OwnerHeadlessState>,
    executable: &Path,
    params: &Value,
    deadline: Instant,
    cancel: &CancelSignal,
) -> Result<Value, CommandError> {
    let requested_url = params
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("about:blank");
    if requested_url != "about:blank"
        && (is_protected_url(requested_url) || !is_http_url(requested_url))
    {
        return Err(precheck_error(
            format!("Invalid or protected URL: {requested_url}"),
            "protected_url",
            None,
        ));
    }
    let want_active = params
        .get("active")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let wait_for_load = params
        .get("waitForLoad")
        .and_then(Value::as_bool)
        .unwrap_or(true);

    let client = owner.ensure_client(executable, deadline, cancel)?;

    // Create inert `about:blank` target first so Page/Runtime/Network domains are
    // enabled BEFORE the first application request fires (same invariant as background.js).
    let created = client
        .call(
            None,
            "Target.createTarget",
            json!({ "url": "about:blank" }),
            deadline,
            cancel,
        )
        .map_err(|e| cdp_err_to_command_err(e, true))?;
    let target_id = created["targetId"]
        .as_str()
        .ok_or_else(|| {
            runtime_error(
                "CDP Target.createTarget missing targetId",
                "cdp_error",
                None,
                None,
            )
        })?
        .to_owned();

    let attached = match client.call(
        None,
        "Target.attachToTarget",
        json!({ "targetId": target_id, "flatten": true }),
        deadline,
        cancel,
    ) {
        Ok(v) => v,
        Err(err) => {
            client.send_best_effort(None, "Target.closeTarget", json!({ "targetId": target_id }));
            return Err(cdp_err_to_command_err(err, true));
        }
    };
    let session_id = attached["sessionId"]
        .as_str()
        .ok_or_else(|| {
            runtime_error(
                "CDP Target.attachToTarget missing sessionId",
                "cdp_error",
                None,
                None,
            )
        })?
        .to_owned();

    // Enable core CDP domains + deterministic desktop viewport on the new tab.
    for (method, args) in [
        ("Page.enable", json!({})),
        ("Runtime.enable", json!({})),
        ("Network.enable", json!({})),
        ("DOM.enable", json!({})),
        (
            "Emulation.setDeviceMetricsOverride",
            json!({
                "width": DEFAULT_VIEWPORT_WIDTH,
                "height": DEFAULT_VIEWPORT_HEIGHT,
                "deviceScaleFactor": 1,
                "mobile": false,
            }),
        ),
    ] {
        if let Err(err) = client.call(Some(&session_id), method, args, deadline, cancel) {
            client.send_best_effort(None, "Target.closeTarget", json!({ "targetId": target_id }));
            return Err(cdp_err_to_command_err(err, true));
        }
    }

    let (tab_id, before_load_gen) = {
        let mut rt = owner.runtime.lock().unwrap_or_else(|e| e.into_inner());
        let id = rt.next_tab_id;
        rt.next_tab_id += 1;
        let is_first = rt.tabs.is_empty();
        let active = want_active || is_first;
        if active {
            for t in rt.tabs.values_mut() {
                t.active = false;
            }
            rt.active_tab = Some(id);
        }
        let rec = TabRecord::new(id, target_id.clone(), session_id.clone(), active);
        let gen = rec.load_gen;
        rt.target_to_tab.insert(target_id.clone(), id);
        rt.session_to_tab.insert(session_id.clone(), id);
        rt.tabs.insert(id, rec);
        (id, gen)
    };

    if requested_url != "about:blank" {
        let nav_res = client.call(
            Some(&session_id),
            "Page.navigate",
            json!({ "url": requested_url }),
            deadline,
            cancel,
        );
        let nav = match nav_res {
            Ok(v) => v,
            Err(err) => {
                cleanup_failed_new_tab(owner, &client, tab_id, &target_id);
                return Err(cdp_err_to_command_err(err, true));
            }
        };
        if let Some(error_text) = nav["errorText"].as_str().filter(|s| !s.is_empty()) {
            cleanup_failed_new_tab(owner, &client, tab_id, &target_id);
            return Err(runtime_error(
                format!("Navigation to {requested_url} failed: {error_text}"),
                "navigation_failed",
                None,
                None,
            ));
        }
        if wait_for_load && nav.get("loaderId").and_then(Value::as_str).is_some() {
            if let Err(err) = wait_for_load_event(
                owner,
                &client,
                tab_id,
                &session_id,
                before_load_gen,
                deadline,
                cancel,
            ) {
                cleanup_failed_new_tab(owner, &client, tab_id, &target_id);
                return Err(err);
            }
        }
    }

    let summary = refresh_tab_metadata(owner, &client, tab_id, &session_id, deadline, cancel)?;
    let final_url = summary["url"].as_str().unwrap_or(requested_url).to_owned();
    let final_title = summary["title"].as_str().unwrap_or("").to_owned();
    let status = summary["status"].as_str().unwrap_or("complete").to_owned();
    {
        let mut rt = owner.runtime.lock().unwrap_or_else(|e| e.into_inner());
        rt.record_history(&final_url, &final_title);
    }
    Ok(json!({
        "id": tab_id,
        "tabId": tab_id,
        "url": final_url,
        "title": final_title,
        "windowId": 1,
        "status": status,
    }))
}

fn cleanup_failed_new_tab(
    owner: &Arc<OwnerHeadlessState>,
    client: &Arc<CdpPipeClient>,
    tab_id: u64,
    target_id: &str,
) {
    client.send_best_effort(None, "Target.closeTarget", json!({ "targetId": target_id }));
    let empty_after = {
        let mut rt = owner.runtime.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(removed) = rt.tabs.remove(&tab_id) {
            rt.target_to_tab.remove(&removed.target_id);
            rt.session_to_tab.remove(&removed.session_id);
        }
        if rt.active_tab == Some(tab_id) {
            rt.active_tab = rt.tabs.keys().copied().min();
        }
        rt.tabs.is_empty()
    };
    if empty_after {
        owner.shutdown_process_only();
    }
}

fn cmd_navigate(
    owner: &Arc<OwnerHeadlessState>,
    executable: &Path,
    params: &Value,
    deadline: Instant,
    cancel: &CancelSignal,
) -> Result<Value, CommandError> {
    if params.get("newTab").and_then(Value::as_bool) == Some(true)
        || params.get("tabId").and_then(Value::as_u64).is_none()
    {
        let has_tabs = !owner
            .runtime
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .tabs
            .is_empty();
        if params.get("newTab").and_then(Value::as_bool) == Some(true) || !has_tabs {
            return cmd_create_tab(owner, executable, params, deadline, cancel);
        }
    }
    let url = params
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| precheck_error("url is required", "missing_url", None))?;
    if is_protected_url(url) || !is_http_url(url) {
        return Err(precheck_error(
            format!("Invalid or protected URL: {url}"),
            "protected_url",
            None,
        ));
    }
    let wait_for_load = params
        .get("waitForLoad")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let handle = resolve_tab(owner, params, false)?;
    let before_load_gen = {
        let rt = owner.runtime.lock().unwrap_or_else(|e| e.into_inner());
        rt.tabs.get(&handle.tab_id).map_or(0, |t| t.load_gen)
    };
    let nav = handle
        .client
        .call(
            Some(&handle.session_id),
            "Page.navigate",
            json!({ "url": url }),
            deadline,
            cancel,
        )
        .map_err(|e| {
            if matches!(e, CdpError::Cancelled | CdpError::Timeout) {
                handle.client.send_best_effort(
                    Some(&handle.session_id),
                    "Page.stopLoading",
                    json!({}),
                );
            }
            cdp_err_to_command_err(e, true)
        })?;
    if let Some(error_text) = nav["errorText"].as_str().filter(|s| !s.is_empty()) {
        return Err(runtime_error(
            format!("Navigation to {url} failed: {error_text}"),
            "navigation_failed",
            None,
            Some(handle.page_summary),
        ));
    }
    if wait_for_load && nav.get("loaderId").and_then(Value::as_str).is_some() {
        wait_for_load_event(
            owner,
            &handle.client,
            handle.tab_id,
            &handle.session_id,
            before_load_gen,
            deadline,
            cancel,
        )?;
    }
    let summary = refresh_tab_metadata(
        owner,
        &handle.client,
        handle.tab_id,
        &handle.session_id,
        deadline,
        cancel,
    )?;
    let final_url = summary["url"].as_str().unwrap_or(url).to_owned();
    let final_title = summary["title"].as_str().unwrap_or("").to_owned();
    let status = summary["status"].as_str().unwrap_or("complete").to_owned();
    {
        let mut rt = owner.runtime.lock().unwrap_or_else(|e| e.into_inner());
        rt.record_history(&final_url, &final_title);
    }
    Ok(json!({
        "id": handle.tab_id,
        "tabId": handle.tab_id,
        "url": final_url,
        "title": final_title,
        "status": status,
    }))
}

fn cmd_close_tab(
    owner: &Arc<OwnerHeadlessState>,
    params: &Value,
    deadline: Instant,
    cancel: &CancelSignal,
) -> Result<Value, CommandError> {
    let mut tab_ids = Vec::new();
    if let Some(arr) = params.get("tabIds").and_then(Value::as_array) {
        for item in arr {
            if let Some(id) = item.as_u64() {
                tab_ids.push(id);
            }
        }
    } else if let Some(id) = params.get("tabId").and_then(Value::as_u64) {
        tab_ids.push(id);
    }
    if tab_ids.is_empty() {
        return Err(precheck_error("tabId is required", "missing_tab_id", None));
    }

    let targets: Vec<(u64, String, Arc<CdpPipeClient>)> = {
        let rt = owner.runtime.lock().unwrap_or_else(|e| e.into_inner());
        let Some(client) = rt.client.as_ref().filter(|c| !c.is_closed()).cloned() else {
            return Ok(json!({ "closed": tab_ids }));
        };
        tab_ids
            .iter()
            .filter_map(|&tid| {
                rt.tabs
                    .get(&tid)
                    .map(|t| (tid, t.target_id.clone(), Arc::clone(&client)))
            })
            .collect()
    };

    let mut closed_ids = Vec::new();
    for (tid, target_id, client) in targets {
        let _ = client.call(
            None,
            "Target.closeTarget",
            json!({ "targetId": target_id }),
            deadline,
            cancel,
        );
        closed_ids.push(tid);
    }

    let empty_after = {
        let mut rt = owner.runtime.lock().unwrap_or_else(|e| e.into_inner());
        for &tid in &closed_ids {
            if let Some(removed) = rt.tabs.remove(&tid) {
                rt.target_to_tab.remove(&removed.target_id);
                rt.session_to_tab.remove(&removed.session_id);
            }
            if rt.active_tab == Some(tid) {
                rt.active_tab = rt.tabs.keys().copied().min();
                if let Some(next) = rt.active_tab {
                    if let Some(t) = rt.tabs.get_mut(&next) {
                        t.active = true;
                    }
                }
            }
        }
        rt.tabs.is_empty()
    };

    // Principle 3 lazy loading & zero leaked processes: when the owner's last
    // headless tab closes, cleanly exit and reap Chromium (keeping the owner's
    // profile dir intact for the lifetime of BrowserBridge).
    if empty_after {
        owner.shutdown_process_only();
    }

    Ok(json!({ "closed": closed_ids }))
}

fn cmd_update_tab(
    owner: &Arc<OwnerHeadlessState>,
    executable: &Path,
    params: &Value,
    deadline: Instant,
    cancel: &CancelSignal,
) -> Result<Value, CommandError> {
    let handle = resolve_tab(owner, params, false)?;
    if params.get("active").and_then(Value::as_bool) == Some(true) {
        let _ = handle.client.call(
            None,
            "Target.activateTarget",
            json!({ "targetId": handle.target_id }),
            deadline,
            cancel,
        );
        let mut rt = owner.runtime.lock().unwrap_or_else(|e| e.into_inner());
        for (id, t) in rt.tabs.iter_mut() {
            t.active = *id == handle.tab_id;
        }
        rt.active_tab = Some(handle.tab_id);
    }
    if params
        .get("url")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
    {
        return cmd_navigate(owner, executable, params, deadline, cancel);
    }
    let summary = refresh_tab_metadata(
        owner,
        &handle.client,
        handle.tab_id,
        &handle.session_id,
        deadline,
        cancel,
    )?;
    Ok(json!({
        "id": handle.tab_id,
        "tabId": handle.tab_id,
        "url": summary["url"],
        "title": summary["title"],
        "active": summary["active"],
    }))
}

fn cmd_history_step(
    owner: &Arc<OwnerHeadlessState>,
    params: &Value,
    delta: isize,
    deadline: Instant,
    cancel: &CancelSignal,
) -> Result<Value, CommandError> {
    let handle = resolve_tab(owner, params, false)?;
    let hist = handle
        .client
        .call(
            Some(&handle.session_id),
            "Page.getNavigationHistory",
            json!({}),
            deadline,
            cancel,
        )
        .map_err(|e| cdp_err_to_command_err(e, false))?;
    let current_index = hist["currentIndex"].as_i64().unwrap_or(0) as isize;
    let entries = hist["entries"].as_array().cloned().unwrap_or_default();
    let target_idx = current_index + delta;
    if target_idx < 0 || (target_idx as usize) >= entries.len() {
        return Ok(json!({
            "id": handle.tab_id,
            "tabId": handle.tab_id,
            "navigated": false,
            "url": handle.url,
            "title": handle.page_summary["title"],
        }));
    }
    let entry_id = entries[target_idx as usize]["id"].as_i64().unwrap_or(0);
    let before_gen = {
        let rt = owner.runtime.lock().unwrap_or_else(|e| e.into_inner());
        rt.tabs.get(&handle.tab_id).map_or(0, |t| t.load_gen)
    };
    handle
        .client
        .call(
            Some(&handle.session_id),
            "Page.navigateToHistoryEntry",
            json!({ "entryId": entry_id }),
            deadline,
            cancel,
        )
        .map_err(|e| cdp_err_to_command_err(e, true))?;
    let _ = wait_for_load_event(
        owner,
        &handle.client,
        handle.tab_id,
        &handle.session_id,
        before_gen,
        deadline,
        cancel,
    );
    let summary = refresh_tab_metadata(
        owner,
        &handle.client,
        handle.tab_id,
        &handle.session_id,
        deadline,
        cancel,
    )?;
    Ok(json!({
        "id": handle.tab_id,
        "tabId": handle.tab_id,
        "navigated": true,
        "url": summary["url"],
        "title": summary["title"],
    }))
}

fn cmd_reload(
    owner: &Arc<OwnerHeadlessState>,
    params: &Value,
    deadline: Instant,
    cancel: &CancelSignal,
) -> Result<Value, CommandError> {
    let handle = resolve_tab(owner, params, false)?;
    let ignore_cache = params
        .get("ignoreCache")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let before_gen = {
        let rt = owner.runtime.lock().unwrap_or_else(|e| e.into_inner());
        rt.tabs.get(&handle.tab_id).map_or(0, |t| t.load_gen)
    };
    handle
        .client
        .call(
            Some(&handle.session_id),
            "Page.reload",
            json!({ "ignoreCache": ignore_cache }),
            deadline,
            cancel,
        )
        .map_err(|e| cdp_err_to_command_err(e, true))?;
    wait_for_load_event(
        owner,
        &handle.client,
        handle.tab_id,
        &handle.session_id,
        before_gen,
        deadline,
        cancel,
    )?;
    let summary = refresh_tab_metadata(
        owner,
        &handle.client,
        handle.tab_id,
        &handle.session_id,
        deadline,
        cancel,
    )?;
    Ok(json!({
        "id": handle.tab_id,
        "tabId": handle.tab_id,
        "reloaded": true,
        "url": summary["url"],
        "title": summary["title"],
    }))
}

// ═══════════════════════════════════════════════════════
//  Frame Authority & Reading Commands
// ═══════════════════════════════════════════════════════

fn cmd_page_state(
    owner: &Arc<OwnerHeadlessState>,
    params: &Value,
    deadline: Instant,
    cancel: &CancelSignal,
) -> Result<Value, CommandError> {
    let handle = resolve_tab(owner, params, false)?;
    let mut summary = refresh_tab_metadata(
        owner,
        &handle.client,
        handle.tab_id,
        &handle.session_id,
        deadline,
        cancel,
    )?;
    if let Some(frame_id) = params.get("frameId").and_then(Value::as_i64) {
        let rt = owner.runtime.lock().unwrap_or_else(|e| e.into_inner());
        let frame_obj = rt
            .tabs
            .get(&handle.tab_id)
            .and_then(|t| t.frames.get(&frame_id))
            .map(|f| {
                json!({
                    "frameId": frame_id,
                    "url": f.url,
                    "documentId": f.document_id,
                })
            });
        if let Some(f) = frame_obj {
            summary["frame"] = f;
        }
    }
    Ok(summary)
}

fn cmd_read_tab(
    owner: &Arc<OwnerHeadlessState>,
    params: &Value,
    deadline: Instant,
    cancel: &CancelSignal,
) -> Result<Value, CommandError> {
    let handle = resolve_tab(owner, params, true)?;
    let selector = params
        .get("selector")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let max_chars = params
        .get("maxChars")
        .and_then(Value::as_u64)
        .unwrap_or(60_000)
        .clamp(100, 200_000);
    let sel_json = serde_json::to_string(&selector).unwrap_or_else(|_| "null".to_owned());

    let script = format!(
        r#"(() => {{
            const sel = {sel_json};
            const maxChars = {max_chars};
            const root = sel ? document.querySelector(sel) : (document.body || document.documentElement);
            if (!root) {{
                return {{ url: location.href, title: document.title || '', text: '', contentSnapshot: {{ text: '', truncated: false, blocked: false, records: [] }}, error: sel ? ('Selector not found: ' + sel) : 'Empty document' }};
            }}
            const rawText = String(root.innerText || root.textContent || '');
            const truncated = rawText.length > maxChars;
            const text = truncated ? rawText.slice(0, maxChars) : rawText;
            const records = [];
            const seen = new Set();
            for (const a of root.querySelectorAll('a[href]')) {{
                if (records.length >= 200) break;
                const href = a.href || '';
                if (!href || seen.has(href)) continue;
                const title = String(a.innerText || a.getAttribute('aria-label') || a.getAttribute('title') || '').replace(/\s+/g, ' ').trim().slice(0, 240);
                if (!title) continue;
                seen.add(href);
                const container = a.closest('li,article,tr,section,div') || a.parentElement;
                const snippet = container ? String(container.innerText || '').replace(/\s+/g, ' ').trim().slice(0, 320) : '';
                records.push({{ title, url: href, snippet }});
            }}
            return {{
                url: location.href,
                title: document.title || '',
                text,
                contentSnapshot: {{ text, truncated, blocked: false, records }},
            }};
        }})()"#
    );

    let reply = eval_in_handle(&handle, &script, false, deadline, cancel)
        .map_err(|e| cdp_err_to_command_err(e, false))?;
    let val = reply["result"]["value"].clone();
    if val.is_null() {
        return Err(runtime_error(
            "No content extracted from headless page",
            "empty_read",
            None,
            Some(handle.page_summary),
        ));
    }
    Ok(val)
}

fn cmd_page_snapshot(
    owner: &Arc<OwnerHeadlessState>,
    kind: &str,
    params: &Value,
    deadline: Instant,
    cancel: &CancelSignal,
) -> Result<Value, CommandError> {
    let handle = resolve_tab(owner, params, true)?;
    let format = params
        .get("format")
        .and_then(Value::as_str)
        .unwrap_or("detailed");
    let scope = params
        .get("scope")
        .and_then(Value::as_str)
        .unwrap_or(if format == "compact" {
            "viewport"
        } else {
            "document"
        });
    if !matches!(format, "compact" | "detailed") {
        return Err(precheck_error(
            "Invalid snapshot format",
            "invalid_format",
            Some(handle.page_summary),
        ));
    }
    if !matches!(scope, "viewport" | "document") {
        return Err(precheck_error(
            "Invalid snapshot scope",
            "invalid_scope",
            Some(handle.page_summary),
        ));
    }
    let max_elements = params
        .get("maxElements")
        .and_then(Value::as_u64)
        .unwrap_or(250)
        .clamp(1, 1000);

    let format_json = serde_json::to_string(format).unwrap_or_else(|_| "\"\"".to_owned());
    let scope_json = serde_json::to_string(scope).unwrap_or_else(|_| "\"\"".to_owned());

    // Zero-DOM-pollution ref registry matching `browser_extension/background.js::_snapshotPage`.
    let script = format!(
        r#"(() => {{
            const maxElements = {max_elements};
            const format = {format_json};
            const scope = {scope_json};
            const compact = format === 'compact';
            const viewport = scope === 'viewport';
            const source = {{ url: location.href, title: document.title || '' }};
            const selector = [
                'a[href]', 'button', 'input', 'textarea', 'select',
                '[role="button"]', '[role="link"]', '[contenteditable="true"]',
                '[tabindex]:not([tabindex="-1"])',
            ];
            const semanticRoles = new Set([
                'heading', 'button', 'link', 'tab', 'menuitem', 'menuitemcheckbox', 'menuitemradio',
                'option', 'checkbox', 'radio', 'switch', 'combobox', 'textbox', 'searchbox', 'slider', 'spinbutton',
            ]);
            if (compact) {{
                selector.push('h1,h2,h3,h4,h5,h6,summary', ...Array.from(semanticRoles, r => '[role~="' + r + '"]'));
            }}
            const nativeRoles = {{ a: 'link', button: 'button', summary: 'button', textarea: 'textbox' }};
            const inputRoles = {{
                button: 'button', submit: 'button', reset: 'button', image: 'button', file: 'button',
                checkbox: 'checkbox', radio: 'radio', range: 'slider', number: 'spinbutton', search: 'searchbox',
            }};
            const REG_KEY = Symbol.for('tofu.pageRefRegistry');
            let registry = document[REG_KEY];
            if (!registry || !registry.byRef || !registry.byEl) {{
                registry = {{ byRef: new Map(), byEl: new WeakMap() }};
                try {{ document[REG_KEY] = registry; }} catch (_) {{}}
            }}
            const esc = (s) => (typeof CSS !== 'undefined' && typeof CSS.escape === 'function')
                ? CSS.escape(s) : String(s).replace(/([^\w-])/g, '\\$1');
            const cssPath = (el) => {{
                if (el.id) {{
                    const idSel = '#' + esc(el.id);
                    try {{ if (document.querySelectorAll(idSel).length === 1) return idSel; }} catch (_) {{}}
                }}
                const parts = [];
                let node = el;
                while (node && node.nodeType === 1 && node !== document.documentElement) {{
                    const t = node.tagName.toLowerCase();
                    let idx = 1, sib = node.previousElementSibling;
                    while (sib) {{ if (sib.tagName === node.tagName) idx += 1; sib = sib.previousElementSibling; }}
                    parts.unshift(t + ':nth-of-type(' + idx + ')');
                    const cand = parts.join(' > ');
                    try {{ if (document.querySelectorAll(cand).length === 1) return cand; }} catch (_) {{}}
                    node = node.parentElement;
                }}
                return ['html', ...parts].join(' > ');
            }};
            function label(el, tag, role) {{
                const labelledBy = (el.getAttribute('aria-labelledby') || '').match(/\S+/g) || [];
                const references = labelledBy.map(id => document.getElementById(id))
                    .filter(Boolean).map(n => n.innerText || n.textContent || '').join(' ').trim();
                const ariaLabel = (el.getAttribute('aria-label') || '').trim();
                const nativeLabel = Array.from(el.labels || [], n => n.innerText || '').join(' ').trim();
                let visible = '';
                if (tag === 'input') {{
                    if (/^(button|submit|reset)$/.test(el.type)) visible = el.value;
                    if (el.type === 'image') visible = el.alt;
                }} else if (tag !== 'textarea' && tag !== 'select' && !el.isContentEditable &&
                    role !== 'textbox' && role !== 'searchbox') {{
                    visible = el.innerText || '';
                }}
                return (references || ariaLabel || nativeLabel || visible.trim() ||
                    el.getAttribute('placeholder') || el.getAttribute('title') || '').replace(/\s+/g, ' ').trim().slice(0, 300);
            }}
            const elements = [];
            const lines = [];
            let prefix = null;
            let next = 1;
            let truncated = false;
            for (const el of document.querySelectorAll(selector.join(','))) {{
                const rect = el.getBoundingClientRect();
                if (!rect.width || !rect.height) continue;
                if (viewport && (rect.right <= 0 || rect.bottom <= 0 || rect.left >= innerWidth || rect.top >= innerHeight)) continue;
                const style = getComputedStyle(el);
                if (style.visibility === 'hidden' || style.visibility === 'collapse' ||
                    style.display === 'none' || style.opacity === '0') continue;
                if (lines.length + elements.length >= maxElements) {{
                    truncated = true;
                    break;
                }}
                const tag = el.tagName.toLowerCase();
                const explicitRole = el.getAttribute('role') || '';
                const declaredRole = explicitRole.trim().split(/\s+/).find(r => semanticRoles.has(r));
                const role = declaredRole || (
                    /^h[1-6]$/.test(tag) ? 'heading' :
                    tag === 'input' ? (inputRoles[el.type] || 'textbox') :
                    tag === 'select' ? ((el.multiple || el.size > 1) ? 'listbox' : 'combobox') :
                    el.isContentEditable ? 'textbox' :
                    Object.prototype.hasOwnProperty.call(nativeRoles, tag) ? nativeRoles[tag] : 'control'
                );
                const name = label(el, tag, role);
                const disabled = el.matches(':disabled') || el.getAttribute('aria-disabled') === 'true';
                let ref = '';
                if (!compact || role !== 'heading') {{
                    ref = registry.byEl.get(el) || '';
                    if (!ref) {{
                        prefix = prefix || ('t' + Date.now().toString(36) + '-' + Math.floor(Math.random() * 1e9).toString(36));
                        ref = prefix + '-' + (next++);
                    }}
                    registry.byEl.set(el, ref);
                    registry.byRef.set(ref, typeof WeakRef === 'function' ? new WeakRef(el) : el);
                }}
                if (compact) {{
                    const control = ref ? (ref + ' [' + role + ']') : ('[' + role + ']');
                    const nativeCheck = tag === 'input' && /^(checkbox|radio)$/.test(el.type);
                    const checked = nativeCheck ? String(el.checked) : el.getAttribute('aria-checked');
                    const expanded = el.getAttribute('aria-expanded');
                    lines.push(control + (name ? ' ' + JSON.stringify(name) : '') +
                        (disabled ? ' disabled' : '') +
                        (['true', 'false', 'mixed'].includes(checked) ? (' checked=' + checked) : '') +
                        (['true', 'false'].includes(expanded) ? (' expanded=' + expanded) : ''));
                }} else {{
                    elements.push({{
                        ref,
                        tag,
                        role: explicitRole || role,
                        text: name,
                        type: el.getAttribute('type') || '',
                        href: el.href || '',
                        name: el.getAttribute('name') || '',
                        selector: cssPath(el),
                        visible: true,
                        disabled,
                        rect: {{
                            x: Math.round(rect.x),
                            y: Math.round(rect.y),
                            width: Math.round(rect.width),
                            height: Math.round(rect.height),
                        }},
                    }});
                }}
            }}
            if (compact) {{
                return {{ ...source, format, scope, text: lines.join('\n'), count: lines.length, truncated }};
            }}
            return {{ ...source, elements, count: elements.length, ...(viewport ? {{ scope }} : {{}}), truncated }};
        }})()"#
    );

    let reply = eval_in_handle(&handle, &script, false, deadline, cancel)
        .map_err(|e| cdp_err_to_command_err(e, false))?;
    let mut value = reply["result"]["value"].clone();
    if !value.is_object() {
        return Err(runtime_error(
            "Headless snapshot returned no document result",
            "snapshot_failed",
            None,
            Some(handle.page_summary),
        ));
    }
    value["documentIdentity"] = json!({
        "tabId": handle.tab_id,
        "frameId": handle.frame_id,
        "documentId": handle.document_id,
    });
    let mut page = handle.page_summary.clone();
    if handle.frame_id == 0 {
        if let Some(u) = value["url"].as_str() {
            page["url"] = json!(u);
        }
        if let Some(t) = value["title"].as_str() {
            page["title"] = json!(t);
        }
    }
    if kind == "get_interactive_elements" {
        return Ok(value);
    }
    Ok(json!({ "value": value, "page": page }))
}

fn cmd_page_som_overlay(
    owner: &Arc<OwnerHeadlessState>,
    params: &Value,
    deadline: Instant,
    cancel: &CancelSignal,
) -> Result<Value, CommandError> {
    let handle = resolve_tab(owner, params, true)?;
    let show = params.get("show").and_then(Value::as_bool).unwrap_or(true);
    let max_elements = params
        .get("maxElements")
        .and_then(Value::as_u64)
        .unwrap_or(100)
        .clamp(1, 250);
    let script = format!(
        r#"(() => {{
            const show = {show};
            const maxElements = {max_elements};
            const ROOT_ID = 'tofu-som-overlay-root';
            const existing = document.getElementById(ROOT_ID);
            if (existing) existing.remove();
            if (!show) return {{ shown: false, count: 0, marks: [] }};
            const REG_KEY = Symbol.for('tofu.pageRefRegistry');
            let registry = document[REG_KEY];
            if (!registry || !registry.byRef || !registry.byEl) {{
                registry = {{ byRef: new Map(), byEl: new WeakMap() }};
                try {{ document[REG_KEY] = registry; }} catch (_) {{}}
            }}
            const root = document.createElement('div');
            root.id = ROOT_ID;
            root.style.cssText = 'position:fixed;inset:0;pointer-events:none;z-index:2147483647;';
            const selector = 'a[href],button,input,textarea,select,[role="button"],[role="link"],[role="tab"],[contenteditable="true"],[tabindex]:not([tabindex="-1"])';
            const marks = [];
            let idx = 1;
            let prefix = null;
            for (const el of document.querySelectorAll(selector)) {{
                if (marks.length >= maxElements) break;
                const rect = el.getBoundingClientRect();
                if (rect.width < 4 || rect.height < 4) continue;
                if (rect.right <= 0 || rect.bottom <= 0 || rect.left >= innerWidth || rect.top >= innerHeight) continue;
                const st = getComputedStyle(el);
                if (st.visibility === 'hidden' || st.display === 'none' || st.opacity === '0') continue;
                let ref = registry.byEl.get(el) || '';
                if (!ref) {{
                    prefix = prefix || ('som' + Date.now().toString(36));
                    ref = prefix + '-' + idx;
                }}
                registry.byEl.set(el, ref);
                registry.byRef.set(ref, typeof WeakRef === 'function' ? new WeakRef(el) : el);
                const box = document.createElement('div');
                box.style.cssText = 'position:fixed;left:' + Math.round(rect.left) + 'px;top:' + Math.round(rect.top) + 'px;width:' + Math.round(rect.width) + 'px;height:' + Math.round(rect.height) + 'px;border:1.5px solid #ff3b30;box-sizing:border-box;pointer-events:none;';
                const badge = document.createElement('span');
                badge.textContent = String(idx);
                badge.style.cssText = 'position:absolute;left:-1px;top:-14px;background:#ff3b30;color:#fff;font:700 11px/13px monospace;padding:0 3px;border-radius:2px;';
                box.appendChild(badge);
                root.appendChild(box);
                marks.push({{
                    mark: idx, ref, tag: el.tagName.toLowerCase(),
                    text: (el.getAttribute('aria-label') || el.innerText || el.getAttribute('placeholder') || '').replace(/\s+/g, ' ').trim().slice(0, 80),
                    cx: Math.round(rect.left + rect.width / 2),
                    cy: Math.round(rect.top + rect.height / 2),
                }});
                idx += 1;
            }}
            document.documentElement.appendChild(root);
            return {{ shown: true, count: marks.length, marks }};
        }})()"#
    );
    let reply = eval_in_handle(&handle, &script, false, deadline, cancel)
        .map_err(|e| cdp_err_to_command_err(e, false))?;
    let val = reply["result"]["value"].clone();
    Ok(json!({ "value": val, "page": handle.page_summary }))
}

// ═══════════════════════════════════════════════════════
//  Interaction Commands (Real Trusted CDP Input Events)
// ═══════════════════════════════════════════════════════

/// Shared JS snippet to locate an element by ref or CSS selector, validate
/// visibility/enabled state, scroll into view, and return its viewport center.
fn js_locate_element(ref_val: Option<&str>, selector: Option<&str>, scroll_to: bool) -> String {
    let ref_json = serde_json::to_string(&ref_val).unwrap_or_else(|_| "null".to_owned());
    let sel_json = serde_json::to_string(&selector).unwrap_or_else(|_| "null".to_owned());
    format!(
        r#"(() => {{
            const ref = {ref_json};
            const selector = {sel_json};
            let el = null;
            if (ref) {{
                const reg = document[Symbol.for('tofu.pageRefRegistry')];
                const entry = reg && reg.byRef ? reg.byRef.get(ref) : null;
                const resolved = entry && typeof entry.deref === 'function' ? entry.deref() : entry;
                if (resolved && resolved.isConnected !== false) {{
                    el = resolved;
                }} else {{
                    return {{ error: 'Element ref "' + ref + '" is no longer in the document. Take a fresh browser_snapshot.', targetCode: 'TARGET_DETACHED' }};
                }}
            }} else if (selector) {{
                try {{ el = document.querySelector(selector); }}
                catch (e) {{ return {{ error: 'Invalid CSS selector: ' + selector, targetCode: 'TARGET_NOT_FOUND' }}; }}
                if (!el) return {{ error: 'Element not found: ' + selector, targetCode: 'TARGET_NOT_FOUND' }};
            }} else {{
                return {{ error: 'selector or ref is required', targetCode: 'TARGET_NOT_FOUND' }};
            }}
            const disabled = (typeof el.matches === 'function' && el.matches(':disabled')) || el.getAttribute('aria-disabled') === 'true';
            if (disabled) return {{ error: 'Target element is disabled', targetCode: 'TARGET_DISABLED' }};
            if ({scroll_to} && typeof el.scrollIntoView === 'function') {{
                el.scrollIntoView({{ behavior: 'instant', block: 'center', inline: 'center' }});
            }}
            const rect = el.getBoundingClientRect();
            const st = getComputedStyle(el);
            if (!rect.width || !rect.height || st.visibility === 'hidden' || st.display === 'none') {{
                return {{ error: 'Target element is not visible', targetCode: 'TARGET_NOT_VISIBLE' }};
            }}
            return {{
                ok: true,
                x: rect.left + rect.width / 2,
                y: rect.top + rect.height / 2,
                tag: el.tagName ? el.tagName.toLowerCase() : '',
                text: String(el.innerText || el.value || el.getAttribute('aria-label') || '').trim().slice(0, 120),
            }};
        }})()"#
    )
}

fn dispatch_mouse_click(
    client: &Arc<CdpPipeClient>,
    session_id: &str,
    x: f64,
    y: f64,
    right_click: bool,
    deadline: Instant,
    cancel: &CancelSignal,
) -> Result<(), CdpError> {
    let button = if right_click { "right" } else { "left" };
    let buttons = if right_click { 2 } else { 1 };
    client.call(
        Some(session_id),
        "Input.dispatchMouseEvent",
        json!({ "type": "mouseMoved", "x": x, "y": y }),
        deadline,
        cancel,
    )?;
    client.call(
        Some(session_id),
        "Input.dispatchMouseEvent",
        json!({
            "type": "mousePressed",
            "x": x,
            "y": y,
            "button": button,
            "buttons": buttons,
            "clickCount": 1,
        }),
        deadline,
        cancel,
    )?;
    client.call(
        Some(session_id),
        "Input.dispatchMouseEvent",
        json!({
            "type": "mouseReleased",
            "x": x,
            "y": y,
            "button": button,
            "buttons": 0,
            "clickCount": 1,
        }),
        deadline,
        cancel,
    )?;
    Ok(())
}

fn cmd_page_click(
    owner: &Arc<OwnerHeadlessState>,
    params: &Value,
    deadline: Instant,
    cancel: &CancelSignal,
) -> Result<Value, CommandError> {
    let handle = resolve_tab(owner, params, true)?;
    let ref_val = params
        .get("ref")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let selector = params
        .get("selector")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let right_click = params
        .get("rightClick")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let scroll_to = params
        .get("scrollTo")
        .and_then(Value::as_bool)
        .unwrap_or(true);

    let (cx, cy, tag, text) = if ref_val.is_none() && selector.is_none() {
        let Some(x) = params.get("x").and_then(Value::as_f64) else {
            return Err(precheck_error(
                "selector, ref, or (x, y) coordinates required",
                "missing_target",
                Some(handle.page_summary),
            ));
        };
        let Some(y) = params.get("y").and_then(Value::as_f64) else {
            return Err(precheck_error(
                "selector, ref, or (x, y) coordinates required",
                "missing_target",
                Some(handle.page_summary),
            ));
        };
        (x, y, String::new(), String::new())
    } else {
        let locate_js = js_locate_element(ref_val, selector, scroll_to);
        let reply = eval_in_handle(&handle, &locate_js, false, deadline, cancel)
            .map_err(|e| cdp_err_to_command_err(e, false))?;
        let located = &reply["result"]["value"];
        if located["error"].is_string() {
            return Ok(json!({
                "value": {
                    "clicked": false,
                    "error": located["error"],
                    "targetCode": located["targetCode"],
                },
                "page": handle.page_summary,
            }));
        }
        (
            located["x"].as_f64().unwrap_or(0.0),
            located["y"].as_f64().unwrap_or(0.0),
            located["tag"].as_str().unwrap_or("").to_owned(),
            located["text"].as_str().unwrap_or("").to_owned(),
        )
    };

    dispatch_mouse_click(
        &handle.client,
        &handle.session_id,
        cx,
        cy,
        right_click,
        deadline,
        cancel,
    )
    .map_err(|e| cdp_err_to_command_err(e, true))?;

    let _ =
        maybe_settle_triggered_navigation(owner, &handle.client, handle.tab_id, deadline, cancel);
    let page = refresh_tab_metadata(
        owner,
        &handle.client,
        handle.tab_id,
        &handle.session_id,
        deadline,
        cancel,
    )
    .unwrap_or(handle.page_summary);

    Ok(json!({
        "value": {
            "clicked": true,
            "x": cx.round(),
            "y": cy.round(),
            "tag": tag,
            "text": text,
        },
        "page": page,
    }))
}

fn cmd_page_fill(
    owner: &Arc<OwnerHeadlessState>,
    kind: &str,
    params: &Value,
    deadline: Instant,
    cancel: &CancelSignal,
) -> Result<Value, CommandError> {
    let handle = resolve_tab(owner, params, true)?;
    let ref_val = params
        .get("ref")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let selector = params
        .get("selector")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let text = params
        .get("value")
        .and_then(Value::as_str)
        .or_else(|| params.get("text").and_then(Value::as_str))
        .unwrap_or("");
    let clear_first = params
        .get("clearFirst")
        .and_then(Value::as_bool)
        .unwrap_or(kind == "page_fill");
    let press_enter = params
        .get("pressEnter")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let ref_json = serde_json::to_string(&ref_val).unwrap_or_else(|_| "null".to_owned());
    let sel_json = serde_json::to_string(&selector).unwrap_or_else(|_| "null".to_owned());
    let focus_script = format!(
        r#"(() => {{
            const ref = {ref_json};
            const selector = {sel_json};
            const clearFirst = {clear_first};
            let el = null;
            if (ref) {{
                const reg = document[Symbol.for('tofu.pageRefRegistry')];
                const entry = reg && reg.byRef ? reg.byRef.get(ref) : null;
                const resolved = entry && typeof entry.deref === 'function' ? entry.deref() : entry;
                if (resolved && resolved.isConnected !== false) el = resolved;
                else return {{ error: 'Element ref "' + ref + '" is no longer in the document. Take a fresh browser_snapshot.', targetCode: 'TARGET_DETACHED' }};
            }} else if (selector) {{
                try {{ el = document.querySelector(selector); }}
                catch (_) {{ return {{ error: 'Invalid CSS selector: ' + selector, targetCode: 'TARGET_NOT_FOUND' }}; }}
                if (!el) return {{ error: 'Element not found: ' + selector, targetCode: 'TARGET_NOT_FOUND' }};
            }} else {{
                return {{ error: 'selector or ref is required', targetCode: 'TARGET_NOT_FOUND' }};
            }}
            const tag = el.tagName ? el.tagName.toLowerCase() : '';
            const editable = tag === 'input' || tag === 'textarea' || el.isContentEditable;
            if (!editable) return {{ error: 'Target element is not editable', targetCode: 'TARGET_NOT_EDITABLE' }};
            if (el.disabled || el.readOnly || el.getAttribute('aria-disabled') === 'true') {{
                return {{ error: 'Target element is disabled or read-only', targetCode: 'TARGET_DISABLED' }};
            }}
            if (typeof el.scrollIntoView === 'function') el.scrollIntoView({{ behavior: 'instant', block: 'center' }});
            el.focus();
            if (clearFirst) {{
                if (el.isContentEditable) {{
                    el.textContent = '';
                }} else {{
                    const proto = tag === 'textarea' ? HTMLTextAreaElement.prototype : HTMLInputElement.prototype;
                    const setter = Object.getOwnPropertyDescriptor(proto, 'value')?.set;
                    if (setter) setter.call(el, '');
                    else el.value = '';
                }}
                el.dispatchEvent(new Event('input', {{ bubbles: true }}));
            }} else if (!el.isContentEditable && typeof el.setSelectionRange === 'function') {{
                try {{ const len = String(el.value || '').length; el.setSelectionRange(len, len); }} catch (_) {{}}
            }}
            return {{ ok: true, isContentEditable: !!el.isContentEditable }};
        }})()"#
    );

    let focus_res = eval_in_handle(&handle, &focus_script, false, deadline, cancel)
        .map_err(|e| cdp_err_to_command_err(e, false))?;
    let focused = &focus_res["result"]["value"];
    if focused["error"].is_string() {
        return Ok(json!({
            "value": {
                "success": false,
                "error": focused["error"],
                "targetCode": focused["targetCode"],
            },
            "page": handle.page_summary,
        }));
    }

    if !text.is_empty() {
        handle
            .client
            .call(
                Some(&handle.session_id),
                "Input.insertText",
                json!({ "text": text }),
                deadline,
                cancel,
            )
            .map_err(|e| cdp_err_to_command_err(e, true))?;
    }

    // Dispatch `change` event so listeners observing blur/change fire reliably.
    let finalize_script = r#"(() => {
            const el = document.activeElement;
            if (el) el.dispatchEvent(new Event('change', { bubbles: true }));
            return { success: true, length: el && !el.isContentEditable ? String(el.value || '').length : String((el && el.textContent) || '').length };
        })()"#;
    let _ = eval_in_handle(&handle, finalize_script, false, deadline, cancel);

    if press_enter {
        let _ = dispatch_key_chord(
            &handle.client,
            &handle.session_id,
            "Enter",
            deadline,
            cancel,
        );
    }

    let page = refresh_tab_metadata(
        owner,
        &handle.client,
        handle.tab_id,
        &handle.session_id,
        deadline,
        cancel,
    )
    .unwrap_or(handle.page_summary);

    Ok(json!({
        "value": { "success": true },
        "page": page,
    }))
}

fn key_definition(key: &str) -> (&str, &str, i64, Option<&str>) {
    match key {
        "Enter" | "Return" => ("Enter", "Enter", 13, Some("\r")),
        "Tab" => ("Tab", "Tab", 9, None),
        "Escape" | "Esc" => ("Escape", "Escape", 27, None),
        "Backspace" => ("Backspace", "Backspace", 8, None),
        "Delete" => ("Delete", "Delete", 46, None),
        "Space" | " " => (" ", "Space", 32, Some(" ")),
        "ArrowUp" => ("ArrowUp", "ArrowUp", 38, None),
        "ArrowDown" => ("ArrowDown", "ArrowDown", 40, None),
        "ArrowLeft" => ("ArrowLeft", "ArrowLeft", 37, None),
        "ArrowRight" => ("ArrowRight", "ArrowRight", 39, None),
        "Home" => ("Home", "Home", 36, None),
        "End" => ("End", "End", 35, None),
        "PageUp" => ("PageUp", "PageUp", 33, None),
        "PageDown" => ("PageDown", "PageDown", 34, None),
        other => (other, other, 0, None),
    }
}

fn dispatch_key_chord(
    client: &Arc<CdpPipeClient>,
    session_id: &str,
    keys: &str,
    deadline: Instant,
    cancel: &CancelSignal,
) -> Result<(), CdpError> {
    let mut modifiers = 0i64;
    let parts: Vec<&str> = keys
        .split('+')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let Some((&main_key, mod_keys)) = parts.split_last() else {
        return Ok(());
    };
    for &mod_key in mod_keys {
        match mod_key.to_ascii_lowercase().as_str() {
            "alt" => modifiers |= 1,
            "control" | "ctrl" => modifiers |= 2,
            "meta" | "cmd" | "command" => modifiers |= 4,
            "shift" => modifiers |= 8,
            _ => {}
        }
    }
    let (key_name, code, vk, default_text) = key_definition(main_key);
    let single_char_text =
        if default_text.is_none() && modifiers == 0 && main_key.chars().count() == 1 {
            Some(main_key)
        } else {
            default_text
        };
    let effective_vk = if vk != 0 {
        vk
    } else if main_key.len() == 1 {
        main_key.as_bytes()[0].to_ascii_uppercase() as i64
    } else {
        0
    };
    let mut down = json!({
        "type": if single_char_text.is_some() { "keyDown" } else { "rawKeyDown" },
        "modifiers": modifiers,
        "key": key_name,
        "code": code,
        "windowsVirtualKeyCode": effective_vk,
        "nativeVirtualKeyCode": effective_vk,
    });
    if let Some(txt) = single_char_text {
        down["text"] = json!(txt);
        down["unmodifiedText"] = json!(txt);
    }
    client.call(
        Some(session_id),
        "Input.dispatchKeyEvent",
        down,
        deadline,
        cancel,
    )?;
    client.call(
        Some(session_id),
        "Input.dispatchKeyEvent",
        json!({
            "type": "keyUp",
            "modifiers": modifiers,
            "key": key_name,
            "code": code,
            "windowsVirtualKeyCode": effective_vk,
            "nativeVirtualKeyCode": effective_vk,
        }),
        deadline,
        cancel,
    )?;
    Ok(())
}

fn cmd_page_press(
    owner: &Arc<OwnerHeadlessState>,
    params: &Value,
    deadline: Instant,
    cancel: &CancelSignal,
) -> Result<Value, CommandError> {
    let handle = resolve_tab(owner, params, true)?;
    let keys = params
        .get("keys")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            precheck_error(
                "keys is required",
                "missing_keys",
                Some(handle.page_summary.clone()),
            )
        })?;
    let ref_val = params
        .get("ref")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let selector = params
        .get("selector")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());

    if ref_val.is_some() || selector.is_some() {
        let locate = js_locate_element(ref_val, selector, true);
        let reply = eval_in_handle(&handle, &locate, false, deadline, cancel)
            .map_err(|e| cdp_err_to_command_err(e, false))?;
        let loc = &reply["result"]["value"];
        if loc["error"].is_string() {
            return Ok(json!({
                "value": { "success": false, "error": loc["error"], "targetCode": loc["targetCode"] },
                "page": handle.page_summary,
            }));
        }
        let cx = loc["x"].as_f64().unwrap_or(0.0);
        let cy = loc["y"].as_f64().unwrap_or(0.0);
        let _ = dispatch_mouse_click(
            &handle.client,
            &handle.session_id,
            cx,
            cy,
            false,
            deadline,
            cancel,
        );
    }

    dispatch_key_chord(&handle.client, &handle.session_id, keys, deadline, cancel)
        .map_err(|e| cdp_err_to_command_err(e, true))?;
    let _ =
        maybe_settle_triggered_navigation(owner, &handle.client, handle.tab_id, deadline, cancel);
    let page = refresh_tab_metadata(
        owner,
        &handle.client,
        handle.tab_id,
        &handle.session_id,
        deadline,
        cancel,
    )
    .unwrap_or(handle.page_summary);
    Ok(json!({ "value": { "success": true, "keys": keys }, "page": page }))
}

fn cmd_hover_element(
    owner: &Arc<OwnerHeadlessState>,
    params: &Value,
    deadline: Instant,
    cancel: &CancelSignal,
) -> Result<Value, CommandError> {
    let handle = resolve_tab(owner, params, true)?;
    let ref_val = params
        .get("ref")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let selector = params
        .get("selector")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let (cx, cy) = if ref_val.is_none() && selector.is_none() {
        match (
            params.get("x").and_then(Value::as_f64),
            params.get("y").and_then(Value::as_f64),
        ) {
            (Some(x), Some(y)) => (x, y),
            _ => {
                return Err(precheck_error(
                    "selector, ref, or (x, y) required for hover",
                    "missing_target",
                    Some(handle.page_summary),
                ))
            }
        }
    } else {
        let locate = js_locate_element(ref_val, selector, true);
        let reply = eval_in_handle(&handle, &locate, false, deadline, cancel)
            .map_err(|e| cdp_err_to_command_err(e, false))?;
        let loc = &reply["result"]["value"];
        if loc["error"].is_string() {
            return Ok(json!({
                "value": { "hovered": false, "error": loc["error"], "targetCode": loc["targetCode"] },
                "page": handle.page_summary,
            }));
        }
        (
            loc["x"].as_f64().unwrap_or(0.0),
            loc["y"].as_f64().unwrap_or(0.0),
        )
    };
    handle
        .client
        .call(
            Some(&handle.session_id),
            "Input.dispatchMouseEvent",
            json!({ "type": "mouseMoved", "x": cx, "y": cy }),
            deadline,
            cancel,
        )
        .map_err(|e| cdp_err_to_command_err(e, true))?;
    Ok(json!({
        "value": { "hovered": true, "x": cx.round(), "y": cy.round() },
        "page": handle.page_summary,
    }))
}

fn cmd_scroll_page(
    owner: &Arc<OwnerHeadlessState>,
    params: &Value,
    deadline: Instant,
    cancel: &CancelSignal,
) -> Result<Value, CommandError> {
    let handle = resolve_tab(owner, params, true)?;
    let direction = params
        .get("direction")
        .and_then(Value::as_str)
        .unwrap_or("down");
    let amount = params.get("amount").and_then(Value::as_i64);
    let selector = params
        .get("selector")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let dir_json = serde_json::to_string(direction).unwrap_or_else(|_| "\"down\"".to_owned());
    let amt_json = amount.map_or_else(|| "null".to_owned(), |v| v.to_string());
    let sel_json = serde_json::to_string(&selector).unwrap_or_else(|_| "null".to_owned());

    let script = format!(
        r#"(() => {{
            const direction = {dir_json};
            const amount = {amt_json};
            const selector = {sel_json};
            if (selector) {{
                const el = document.querySelector(selector);
                if (!el) return {{ scrolled: false, error: 'Element not found: ' + selector, targetCode: 'TARGET_NOT_FOUND' }};
                el.scrollIntoView({{ behavior: 'instant', block: 'center' }});
                const r = el.getBoundingClientRect();
                const maxScroll = Math.max(1, document.documentElement.scrollHeight - window.innerHeight);
                return {{
                    scrolled: true, method: 'scrollIntoView', selector,
                    elementPosition: {{ x: Math.round(r.x), y: Math.round(r.y) }},
                    scrollY: Math.round(window.scrollY),
                    scrollHeight: document.documentElement.scrollHeight,
                    viewportHeight: window.innerHeight,
                    scrollPercent: Math.round((window.scrollY / maxScroll) * 100),
                }};
            }}
            const pixels = amount || Math.round(window.innerHeight * 0.75);
            const beforeY = window.scrollY;
            switch (direction) {{
                case 'up': window.scrollBy(0, -pixels); break;
                case 'down': window.scrollBy(0, pixels); break;
                case 'top': window.scrollTo(0, 0); break;
                case 'bottom': window.scrollTo(0, document.documentElement.scrollHeight); break;
                case 'left': window.scrollBy(-pixels, 0); break;
                case 'right': window.scrollBy(pixels, 0); break;
                default: window.scrollBy(0, pixels); break;
            }}
            const afterY = window.scrollY;
            const maxScroll = document.documentElement.scrollHeight - window.innerHeight;
            return {{
                scrolled: true, direction,
                pixelsMoved: Math.round(Math.abs(afterY - beforeY)),
                scrollY: Math.round(afterY),
                scrollHeight: document.documentElement.scrollHeight,
                viewportHeight: window.innerHeight,
                scrollPercent: Math.round((afterY / Math.max(1, maxScroll)) * 100),
                atTop: afterY <= 0,
                atBottom: afterY >= maxScroll - 1,
            }};
        }})()"#
    );
    let reply = eval_in_handle(&handle, &script, false, deadline, cancel)
        .map_err(|e| cdp_err_to_command_err(e, true))?;
    let val = reply["result"]["value"].clone();
    Ok(json!({ "value": val, "page": handle.page_summary }))
}

fn cmd_page_select(
    owner: &Arc<OwnerHeadlessState>,
    params: &Value,
    deadline: Instant,
    cancel: &CancelSignal,
) -> Result<Value, CommandError> {
    let handle = resolve_tab(owner, params, true)?;
    let ref_val = params
        .get("ref")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let selector = params
        .get("selector")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    if ref_val.is_none() && selector.is_none() {
        return Err(precheck_error(
            "selector or ref is required",
            "missing_target",
            Some(handle.page_summary),
        ));
    }
    let ref_json = serde_json::to_string(&ref_val).unwrap_or_else(|_| "null".to_owned());
    let sel_json = serde_json::to_string(&selector).unwrap_or_else(|_| "null".to_owned());
    let val_json = serde_json::to_string(&params["value"]).unwrap_or_else(|_| "null".to_owned());
    let script = format!(
        r#"(() => {{
            const ref = {ref_json};
            const selector = {sel_json};
            const value = {val_json};
            let el = null;
            if (ref) {{
                const reg = document[Symbol.for('tofu.pageRefRegistry')];
                const entry = reg && reg.byRef ? reg.byRef.get(ref) : null;
                const resolved = entry && typeof entry.deref === 'function' ? entry.deref() : entry;
                if (resolved && resolved.isConnected !== false) el = resolved;
                else return {{ error: 'Element ref "' + ref + '" is no longer in the document.', targetCode: 'TARGET_DETACHED' }};
            }} else {{
                el = document.querySelector(selector);
                if (!el) return {{ error: 'Element not found: ' + selector, targetCode: 'TARGET_NOT_FOUND' }};
            }}
            if (!(el instanceof HTMLSelectElement)) return {{ error: 'Target is not a select element', targetCode: 'TARGET_NOT_SELECTABLE' }};
            const wanted = Array.isArray(value) ? value.map(String) : [String(value)];
            let matched = false;
            for (const opt of el.options) {{
                const hit = wanted.includes(opt.value) || wanted.includes((opt.textContent || '').trim());
                opt.selected = hit;
                if (hit) matched = true;
            }}
            if (!matched) return {{ error: 'No matching option for value: ' + wanted.join(', '), targetCode: 'TARGET_NOT_SELECTABLE' }};
            el.dispatchEvent(new Event('input', {{ bubbles: true }}));
            el.dispatchEvent(new Event('change', {{ bubbles: true }}));
            return {{ selected: Array.from(el.selectedOptions).map(o => o.value) }};
        }})()"#
    );
    let reply = eval_in_handle(&handle, &script, false, deadline, cancel)
        .map_err(|e| cdp_err_to_command_err(e, true))?;
    let val = reply["result"]["value"].clone();
    Ok(json!({ "value": val, "page": handle.page_summary }))
}

fn cmd_page_check(
    owner: &Arc<OwnerHeadlessState>,
    params: &Value,
    deadline: Instant,
    cancel: &CancelSignal,
) -> Result<Value, CommandError> {
    let handle = resolve_tab(owner, params, true)?;
    let ref_val = params
        .get("ref")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let selector = params
        .get("selector")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let text_query = params
        .get("text")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty());
    let desired = params
        .get("checked")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let scroll_to = params
        .get("scrollTo")
        .and_then(Value::as_bool)
        .unwrap_or(true);

    let ref_json = serde_json::to_string(&ref_val).unwrap_or_else(|_| "null".to_owned());
    let sel_json = serde_json::to_string(&selector).unwrap_or_else(|_| "null".to_owned());
    let text_json = serde_json::to_string(&text_query).unwrap_or_else(|_| "null".to_owned());

    let script = format!(
        r#"(() => {{
            const ref = {ref_json};
            const selector = {sel_json};
            const textQuery = {text_json};
            const desired = {desired};
            const scrollTo = {scroll_to};
            const norm = (s) => String(s || '').replace(/\s+/g, ' ').trim().toLowerCase();
            let el = null;
            if (ref) {{
                const reg = document[Symbol.for('tofu.pageRefRegistry')];
                const entry = reg && reg.byRef ? reg.byRef.get(ref) : null;
                const resolved = entry && typeof entry.deref === 'function' ? entry.deref() : entry;
                if (resolved && resolved.isConnected !== false) el = resolved;
                else return {{ applied: false, checked: false, error: 'Element ref detached', targetCode: 'TARGET_DETACHED' }};
            }} else if (selector) {{
                el = document.querySelector(selector);
                if (!el) return {{ applied: false, checked: false, error: 'Element not found: ' + selector, targetCode: 'TARGET_NOT_FOUND' }};
            }} else if (textQuery) {{
                const needle = norm(textQuery);
                const cands = Array.from(document.querySelectorAll('input[type="checkbox"],input[type="radio"],[role="checkbox"],[role="radio"],[role="switch"],label'));
                const labelFor = (node) => {{
                    const parts = [node.getAttribute('aria-label') || '', node.innerText || node.textContent || ''];
                    if (node.labels) for (const l of node.labels) parts.push(l.innerText || '');
                    const wrap = node.closest && node.closest('label');
                    if (wrap) parts.push(wrap.innerText || '');
                    return norm(parts.join(' '));
                }};
                let partial = null;
                for (const c of cands) {{
                    const t = labelFor(c);
                    if (!t) continue;
                    if (t === needle) {{ el = c; break; }}
                    if (!partial && t.includes(needle)) partial = c;
                }}
                if (!el) el = partial;
                if (!el) return {{ applied: false, checked: false, error: 'Checkable control not found matching text: ' + textQuery, targetCode: 'TARGET_NOT_FOUND' }};
                if (el.tagName.toLowerCase() === 'label' && el.control) el = el.control;
            }} else {{
                return {{ applied: false, checked: false, error: 'selector, ref, or text is required', targetCode: 'TARGET_NOT_FOUND' }};
            }}
            if (el.disabled || el.getAttribute('aria-disabled') === 'true') {{
                return {{ applied: false, checked: false, error: 'Target element is disabled', targetCode: 'TARGET_DISABLED' }};
            }}
            if (scrollTo && typeof el.scrollIntoView === 'function') el.scrollIntoView({{ behavior: 'instant', block: 'center' }});
            const isNative = el.tagName.toLowerCase() === 'input' && (el.type === 'checkbox' || el.type === 'radio');
            const before = isNative ? !!el.checked : el.getAttribute('aria-checked') === 'true';
            if (before !== desired) {{
                el.click();
            }}
            const after = isNative ? !!el.checked : el.getAttribute('aria-checked') === 'true';
            return {{ applied: true, checked: after, changed: before !== after }};
        }})()"#
    );
    let reply = eval_in_handle(&handle, &script, false, deadline, cancel)
        .map_err(|e| cdp_err_to_command_err(e, true))?;
    let val = reply["result"]["value"].clone();
    Ok(json!({ "value": val, "page": handle.page_summary }))
}

fn cmd_page_drag(
    owner: &Arc<OwnerHeadlessState>,
    params: &Value,
    deadline: Instant,
    cancel: &CancelSignal,
) -> Result<Value, CommandError> {
    let handle = resolve_tab(owner, params, true)?;
    let from_x = params["fromX"].as_f64().unwrap_or(0.0);
    let from_y = params["fromY"].as_f64().unwrap_or(0.0);
    let to_x = params["toX"].as_f64().unwrap_or(0.0);
    let to_y = params["toY"].as_f64().unwrap_or(0.0);
    let steps = params["steps"].as_u64().unwrap_or(10).clamp(1, 30);

    handle
        .client
        .call(
            Some(&handle.session_id),
            "Input.dispatchMouseEvent",
            json!({ "type": "mouseMoved", "x": from_x, "y": from_y }),
            deadline,
            cancel,
        )
        .map_err(|e| cdp_err_to_command_err(e, true))?;
    handle
        .client
        .call(
            Some(&handle.session_id),
            "Input.dispatchMouseEvent",
            json!({ "type": "mousePressed", "x": from_x, "y": from_y, "button": "left", "buttons": 1, "clickCount": 1 }),
            deadline,
            cancel,
        )
        .map_err(|e| cdp_err_to_command_err(e, true))?;
    for i in 1..=steps {
        let frac = i as f64 / steps as f64;
        let cx = from_x + (to_x - from_x) * frac;
        let cy = from_y + (to_y - from_y) * frac;
        handle
            .client
            .call(
                Some(&handle.session_id),
                "Input.dispatchMouseEvent",
                json!({ "type": "mouseMoved", "x": cx, "y": cy, "button": "left", "buttons": 1 }),
                deadline,
                cancel,
            )
            .map_err(|e| cdp_err_to_command_err(e, true))?;
    }
    handle
        .client
        .call(
            Some(&handle.session_id),
            "Input.dispatchMouseEvent",
            json!({ "type": "mouseReleased", "x": to_x, "y": to_y, "button": "left", "buttons": 0, "clickCount": 1 }),
            deadline,
            cancel,
        )
        .map_err(|e| cdp_err_to_command_err(e, true))?;

    Ok(json!({
        "value": {
            "dragged": true,
            "from": { "x": from_x, "y": from_y },
            "to": { "x": to_x, "y": to_y },
            "steps": steps,
        },
        "page": handle.page_summary,
    }))
}

fn cmd_wait_for_element(
    owner: &Arc<OwnerHeadlessState>,
    params: &Value,
    deadline: Instant,
    cancel: &CancelSignal,
) -> Result<Value, CommandError> {
    let handle = resolve_tab(owner, params, true)?;
    let selector = params
        .get("selector")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let ref_val = params
        .get("ref")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let condition = params
        .get("condition")
        .and_then(Value::as_str)
        .unwrap_or("visible")
        .to_ascii_lowercase();
    if !matches!(
        condition.as_str(),
        "present" | "attached" | "visible" | "hidden" | "detached" | "clickable"
    ) {
        return Err(precheck_error(
            format!("Invalid wait condition: {condition}"),
            "invalid_condition",
            Some(handle.page_summary),
        ));
    }

    // Time-only wait: event-driven Condvar wait on CancelSignal (zero sleep loop).
    if selector.is_none() && ref_val.is_none() {
        if let Some(secs) = params.get("time").and_then(Value::as_f64) {
            let ms = (secs * 1000.0).clamp(0.0, 60_000.0) as u64;
            let until = (Instant::now() + Duration::from_millis(ms)).min(deadline);
            if cancel.wait_until(until) {
                return Err(CommandError::Cancelled { entered: true });
            }
            return Ok(json!({ "found": true, "waited": ms, "reason": "time_elapsed" }));
        }
        return Err(precheck_error(
            "Either selector, ref, or time must be specified",
            "missing_wait_target",
            Some(handle.page_summary),
        ));
    }

    let timeout_ms = params
        .get("timeout")
        .and_then(Value::as_u64)
        .or_else(|| params.get("timeoutMs").and_then(Value::as_u64))
        .unwrap_or(10_000)
        .clamp(100, 60_000);
    let sel_json = serde_json::to_string(&selector).unwrap_or_else(|_| "null".to_owned());
    let ref_json = serde_json::to_string(&ref_val).unwrap_or_else(|_| "null".to_owned());
    let cond_json = serde_json::to_string(&condition).unwrap_or_else(|_| "\"visible\"".to_owned());

    // Event-driven in-page MutationObserver Promise: zero polling loop!
    let script = format!(
        r#"new Promise((resolve) => {{
            const selector = {sel_json};
            const ref = {ref_json};
            const condition = {cond_json};
            const timeoutMs = {timeout_ms};
            const start = Date.now();
            const find = () => {{
                if (ref) {{
                    const reg = document[Symbol.for('tofu.pageRefRegistry')];
                    const entry = reg && reg.byRef ? reg.byRef.get(ref) : null;
                    const resolved = entry && typeof entry.deref === 'function' ? entry.deref() : entry;
                    return (resolved && resolved.isConnected !== false) ? resolved : null;
                }}
                try {{ return document.querySelector(selector); }} catch (_) {{ return null; }}
            }};
            const isVisible = (el) => {{
                if (!el || !el.isConnected) return false;
                const r = el.getBoundingClientRect();
                if (!r.width || !r.height) return false;
                const st = getComputedStyle(el);
                return st.visibility !== 'hidden' && st.display !== 'none' && st.opacity !== '0';
            }};
            const check = () => {{
                const el = find();
                if (condition === 'detached') return !el;
                if (condition === 'hidden') return !el || !isVisible(el);
                if (condition === 'present' || condition === 'attached') return !!el;
                if (condition === 'visible') return isVisible(el);
                if (condition === 'clickable') return isVisible(el) && !el.disabled && el.getAttribute('aria-disabled') !== 'true';
                return false;
            }};
            if (check()) {{
                resolve({{ found: true, condition, waited: 0 }});
                return;
            }}
            let done = false;
            let observer = null;
            const finish = (found) => {{
                if (done) return;
                done = true;
                if (observer) observer.disconnect();
                clearTimeout(timer);
                resolve({{ found, condition, waited: Date.now() - start }});
            }};
            observer = new MutationObserver(() => {{
                if (check()) finish(true);
            }});
            observer.observe(document.documentElement || document, {{
                childList: true, subtree: true, attributes: true, characterData: true,
            }});
            const timer = setTimeout(() => finish(check()), timeoutMs);
        }})"#
    );

    let reply = eval_in_handle(&handle, &script, true, deadline, cancel)
        .map_err(|e| cdp_err_to_command_err(e, false))?;
    Ok(reply["result"]["value"].clone())
}

// ═══════════════════════════════════════════════════════
//  Visual & DevTools Commands
// ═══════════════════════════════════════════════════════

fn cmd_screenshot_tab(
    owner: &Arc<OwnerHeadlessState>,
    params: &Value,
    deadline: Instant,
    cancel: &CancelSignal,
) -> Result<Value, CommandError> {
    let handle = resolve_tab(owner, params, true)?;
    let full_page = params
        .get("fullPage")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let format = match params
        .get("format")
        .and_then(Value::as_str)
        .unwrap_or("png")
    {
        "jpeg" => "jpeg",
        "webp" => "webp",
        _ => "png",
    };
    let quality = params
        .get("quality")
        .and_then(Value::as_u64)
        .unwrap_or(90)
        .clamp(1, 100);
    let keep_overlay = params
        .get("keepOverlay")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let metrics = handle
        .client
        .call(
            Some(&handle.session_id),
            "Page.getLayoutMetrics",
            json!({}),
            deadline,
            cancel,
        )
        .map_err(|e| cdp_err_to_command_err(e, false))?;

    let (width, height) = if full_page {
        let cs = &metrics["cssContentSize"];
        (
            cs["width"]
                .as_f64()
                .unwrap_or(f64::from(DEFAULT_VIEWPORT_WIDTH))
                .max(1.0),
            cs["height"]
                .as_f64()
                .unwrap_or(f64::from(DEFAULT_VIEWPORT_HEIGHT))
                .max(1.0),
        )
    } else {
        let vp = &metrics["cssLayoutViewport"];
        (
            vp["clientWidth"]
                .as_f64()
                .unwrap_or(f64::from(DEFAULT_VIEWPORT_WIDTH))
                .max(1.0),
            vp["clientHeight"]
                .as_f64()
                .unwrap_or(f64::from(DEFAULT_VIEWPORT_HEIGHT))
                .max(1.0),
        )
    };

    let mut shot_params = json!({
        "format": format,
        "fromSurface": true,
    });
    if format != "png" {
        shot_params["quality"] = json!(quality);
    }
    if full_page {
        shot_params["captureBeyondViewport"] = Value::Bool(true);
        shot_params["clip"] = json!({
            "x": 0.0,
            "y": 0.0,
            "width": width,
            "height": height,
            "scale": 1.0,
        });
    }

    let captured = handle
        .client
        .call(
            Some(&handle.session_id),
            "Page.captureScreenshot",
            shot_params,
            deadline,
            cancel,
        )
        .map_err(|e| cdp_err_to_command_err(e, false));

    if !keep_overlay {
        let _ = eval_in_handle(
            &handle,
            "(() => { const n = document.getElementById('tofu-som-overlay-root'); if (n) n.remove(); })()",
            false,
            deadline,
            cancel,
        );
    }

    let captured = captured?;
    let data = captured["data"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            runtime_error(
                "Headless Chromium returned empty screenshot data",
                "screenshot_failed",
                None,
                Some(handle.page_summary),
            )
        })?;
    let mime = match format {
        "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        _ => "image/png",
    };

    Ok(json!({
        "dataUrl": format!("data:{mime};base64,{data}"),
        "format": format,
        "fullPage": full_page,
        "width": width.round() as u64,
        "height": height.round() as u64,
    }))
}

fn describe_cdp_exception(details: &Value) -> (bool, String, String, String) {
    let remote = &details["exception"];
    let desc = remote["description"]
        .as_str()
        .or_else(|| details["text"].as_str())
        .unwrap_or("Uncaught exception");
    let first_line = desc
        .lines()
        .next()
        .unwrap_or("Uncaught exception")
        .to_owned();
    let class_name = remote["className"].as_str().unwrap_or("");
    let is_syntax =
        class_name == "SyntaxError" || first_line.to_ascii_lowercase().contains("syntaxerror");
    let code = if !class_name.is_empty() {
        class_name.to_owned()
    } else if is_syntax {
        "SyntaxError".to_owned()
    } else {
        "Error".to_owned()
    };
    let stack: String = desc.chars().take(1_500).collect();
    (is_syntax, code, first_line, stack)
}

fn cmd_page_execute(
    owner: &Arc<OwnerHeadlessState>,
    params: &Value,
    deadline: Instant,
    cancel: &CancelSignal,
) -> Result<Value, CommandError> {
    let handle = resolve_tab(owner, params, true)?;
    let raw_script = params
        .get("code")
        .and_then(Value::as_str)
        .or_else(|| params.get("expression").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            precheck_error(
                "No code or expression specified",
                "missing_script",
                Some(handle.page_summary.clone()),
            )
        })?;
    let exec_args = params.get("args").cloned().unwrap_or_else(|| json!({}));
    let args_json =
        serde_json::to_string(&serde_json::to_string(&exec_args).unwrap_or_else(|_| "{}".into()))
            .unwrap_or_else(|_| "\"{}\"".into());

    // Exact serializer parity with `background.js::_cdpPageExecute`.
    let serializer = r#"((v)=>{const s=new WeakSet();const f=(x,d)=>{if(x===undefined)return null;if(x===null||typeof x==='boolean'||typeof x==='string')return typeof x==='string'&&x.length>200000?x.slice(0,200000)+'…[truncated]':x;if(typeof x==='number')return Number.isFinite(x)?x:String(x);if(typeof x==='bigint')return x.toString();if(typeof x==='function')return '[Function'+(x.name?' '+x.name:'')+']';if(x instanceof Error)return{name:x.name,message:x.message,stack:String(x.stack||'').slice(0,1200)};if(x instanceof Date)return x.toISOString();if(x instanceof RegExp)return String(x);if(typeof Node!=='undefined'&&x instanceof Node)return{__node:(x.tagName||x.nodeName||'node').toLowerCase(),id:x.id||undefined,text:String(x.innerText||x.textContent||'').trim().slice(0,200)};if(d>=8)return String(x);if(typeof x==='object'){if(s.has(x))return '[Circular]';s.add(x);if(Array.isArray(x))return x.slice(0,500).map(i=>f(i,d+1));if(x instanceof Set)return Array.from(x).slice(0,500).map(i=>f(i,d+1));if(x instanceof Map)return Object.fromEntries(Array.from(x.entries()).slice(0,200).map(([k,val])=>[String(k),f(val,d+1)]));const o={};let n=0;for(const k of Object.keys(x)){if(++n>200)break;try{o[k]=f(x[k],d+1);}catch{o[k]='[Unreadable]';}}return o;}return String(x);};return f(v,0);})"#;

    let expr_source = format!(
        "((async (args) => {{ \"use strict\"; const __r = await (\n{raw_script}\n); return {serializer}(__r); }})(JSON.parse({args_json})))"
    );
    let body_source = format!(
        "((async (args) => {{ \"use strict\"; const __r = await (async () => {{\n{raw_script}\n}})(); return {serializer}(__r); }})(JSON.parse({args_json})))"
    );

    let mut resp = eval_in_handle(&handle, &expr_source, true, deadline, cancel)
        .map_err(|e| cdp_err_to_command_err(e, true))?;
    if let Some(ex) = resp.get("exceptionDetails").filter(|v| !v.is_null()) {
        let (is_syntax, code, msg, stack) = describe_cdp_exception(ex);
        if is_syntax {
            resp = eval_in_handle(&handle, &body_source, true, deadline, cancel)
                .map_err(|e| cdp_err_to_command_err(e, true))?;
            if let Some(ex2) = resp.get("exceptionDetails").filter(|v| !v.is_null()) {
                let (is_syntax2, code2, msg2, stack2) = describe_cdp_exception(ex2);
                let page = refresh_tab_metadata(
                    owner,
                    &handle.client,
                    handle.tab_id,
                    &handle.session_id,
                    deadline,
                    cancel,
                )
                .ok();
                return Err(if is_syntax2 {
                    compile_error(msg2, &code2, Some(stack2), page)
                } else {
                    runtime_error(msg2, &code2, Some(stack2), page)
                });
            }
        } else {
            let page = refresh_tab_metadata(
                owner,
                &handle.client,
                handle.tab_id,
                &handle.session_id,
                deadline,
                cancel,
            )
            .ok();
            return Err(runtime_error(msg, &code, Some(stack), page));
        }
    }

    let r = &resp["result"];
    let val = if let Some(v) = r.get("value") {
        v.clone()
    } else if let Some(unser) = r.get("unserializableValue").and_then(Value::as_str) {
        Value::String(unser.to_owned())
    } else {
        Value::Null
    };
    let page = refresh_tab_metadata(
        owner,
        &handle.client,
        handle.tab_id,
        &handle.session_id,
        deadline,
        cancel,
    )
    .unwrap_or(handle.page_summary);

    Ok(json!({
        "value": val,
        "world": "MAIN_CDP",
        "page": page,
    }))
}

fn cmd_devtools(
    owner: &Arc<OwnerHeadlessState>,
    params: &Value,
    deadline: Instant,
    cancel: &CancelSignal,
) -> Result<Value, CommandError> {
    let handle = resolve_tab(owner, params, true)?;
    let action = params
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("console_read");
    let url = handle.url.clone();
    let title = handle.page_summary["title"]
        .as_str()
        .unwrap_or("")
        .to_owned();

    match action {
        "console_clear" => {
            let mut rt = owner.runtime.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(tab) = rt.tabs.get_mut(&handle.tab_id) {
                tab.console_entries.clear();
                tab.dropped_console_entries = 0;
            }
            Ok(json!({ "action": action, "url": url, "title": title, "cleared": true }))
        }
        "network_clear" => {
            let mut rt = owner.runtime.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(tab) = rt.tabs.get_mut(&handle.tab_id) {
                tab.network_requests.clear();
                tab.pending_requests.clear();
            }
            Ok(json!({ "action": action, "url": url, "title": title, "cleared": true }))
        }
        "console_read" => {
            if let Some(observe_ms) = params.get("observeMs").and_then(Value::as_u64) {
                let bounded = observe_ms.min(10_000);
                if bounded > 0 {
                    let until = (Instant::now() + Duration::from_millis(bounded)).min(deadline);
                    if cancel.wait_until(until) {
                        return Err(CommandError::Cancelled { entered: true });
                    }
                }
            }
            let rt = owner.runtime.lock().unwrap_or_else(|e| e.into_inner());
            let (entries, dropped) = rt
                .tabs
                .get(&handle.tab_id)
                .map(|t| {
                    (
                        t.console_entries.iter().cloned().collect::<Vec<_>>(),
                        t.dropped_console_entries,
                    )
                })
                .unwrap_or_default();
            Ok(json!({
                "action": action,
                "url": url,
                "title": title,
                "entries": entries,
                "droppedEntries": dropped,
                "observedMs": params.get("observeMs").and_then(Value::as_u64).unwrap_or(0),
            }))
        }
        "network_requests" => {
            let rt = owner.runtime.lock().unwrap_or_else(|e| e.into_inner());
            let requests: Vec<Value> = rt
                .tabs
                .get(&handle.tab_id)
                .map(|t| t.network_requests.iter().cloned().collect())
                .unwrap_or_default();
            Ok(json!({
                "action": action,
                "url": url,
                "title": title,
                "count": requests.len(),
                "requests": requests,
            }))
        }
        "context_list" => {
            let rt = owner.runtime.lock().unwrap_or_else(|e| e.into_inner());
            let contexts: Vec<Value> = rt
                .tabs
                .get(&handle.tab_id)
                .map(|t| t.execution_contexts.values().cloned().collect())
                .unwrap_or_default();
            Ok(json!({
                "action": action,
                "url": url,
                "title": title,
                "contexts": contexts,
            }))
        }
        "evaluate" | "inspect" => {
            let expr = params
                .get("expression")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty() && s.len() <= 50_000)
                .ok_or_else(|| {
                    precheck_error(
                        "expression is required and must not exceed 50,000 characters",
                        "invalid_expression",
                        Some(handle.page_summary.clone()),
                    )
                })?;
            let await_promise = params
                .get("awaitPromise")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let mut eval_params = json!({
                "expression": expr,
                "returnByValue": true,
                "awaitPromise": await_promise,
            });
            if let Some(ctx_id) = params.get("contextId").and_then(Value::as_i64) {
                eval_params["contextId"] = json!(ctx_id);
            }
            let reply = handle
                .client
                .call(
                    Some(&handle.session_id),
                    "Runtime.evaluate",
                    eval_params,
                    deadline,
                    cancel,
                )
                .map_err(|e| cdp_err_to_command_err(e, true))?;
            if let Some(ex) = reply.get("exceptionDetails").filter(|v| !v.is_null()) {
                let (is_syntax, code, msg, stack) = describe_cdp_exception(ex);
                return Err(if is_syntax {
                    compile_error(msg, &code, Some(stack), Some(handle.page_summary))
                } else {
                    runtime_error(msg, &code, Some(stack), Some(handle.page_summary))
                });
            }
            Ok(json!({
                "action": action,
                "url": url,
                "title": title,
                "result": reply["result"],
                "value": reply["result"].get("value").cloned().unwrap_or(Value::Null),
            }))
        }
        other => Err(precheck_error(
            format!("Unsupported headless devtools action: {other}"),
            "unsupported_action",
            Some(handle.page_summary),
        )),
    }
}

// ═══════════════════════════════════════════════════════
//  Cookies, History, Research & Download Helpers
// ═══════════════════════════════════════════════════════

fn fetch_all_cdp_cookies(
    owner: &Arc<OwnerHeadlessState>,
    deadline: Instant,
    cancel: &CancelSignal,
) -> Result<Vec<Value>, CommandError> {
    let Some(client) = owner.active_client() else {
        return Ok(Vec::new());
    };
    let reply = client
        .call(None, "Storage.getCookies", json!({}), deadline, cancel)
        .map_err(|e| cdp_err_to_command_err(e, false))?;
    Ok(reply["cookies"].as_array().cloned().unwrap_or_default())
}

fn cookie_matches_domain(cookie_domain: &str, filter_domain: &str) -> bool {
    let host = cookie_domain.trim_start_matches('.').to_ascii_lowercase();
    let target = filter_domain.trim_start_matches('.').to_ascii_lowercase();
    host == target
        || host
            .strip_suffix(&target)
            .is_some_and(|prefix| prefix.ends_with('.'))
}

fn cmd_get_cookies(
    owner: &Arc<OwnerHeadlessState>,
    params: &Value,
    deadline: Instant,
    cancel: &CancelSignal,
) -> Result<Value, CommandError> {
    let raw_cookies = fetch_all_cdp_cookies(owner, deadline, cancel)?;
    let filter_url = params
        .get("url")
        .and_then(Value::as_str)
        .and_then(|u| url::Url::parse(u).ok());
    let filter_domain = params
        .get("domain")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let filter_name = params
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let out: Vec<Value> = raw_cookies
        .into_iter()
        .filter(|c| {
            let cdom = c["domain"].as_str().unwrap_or("");
            let cname = c["name"].as_str().unwrap_or("");
            let cpath = c["path"].as_str().unwrap_or("/");
            if let Some(want_name) = filter_name {
                if cname != want_name {
                    return false;
                }
            }
            if let Some(want_dom) = filter_domain {
                if !cookie_matches_domain(cdom, want_dom) {
                    return false;
                }
            }
            if let Some(ref u) = filter_url {
                let uhost = u.host_str().unwrap_or("");
                if !cookie_matches_domain(uhost, cdom) && !cookie_matches_domain(cdom, uhost) {
                    return false;
                }
                if !u.path().starts_with(cpath) {
                    return false;
                }
            }
            true
        })
        .map(|c| {
            json!({
                "name": c["name"],
                "value": c["value"],
                "domain": c["domain"],
                "path": c["path"],
                "secure": c["secure"],
                "httpOnly": c["httpOnly"],
                "sameSite": c["sameSite"],
                "session": c["session"],
                "expirationDate": c["expires"],
            })
        })
        .collect();
    Ok(Value::Array(out))
}

fn cmd_cookie_presence(
    owner: &Arc<OwnerHeadlessState>,
    params: &Value,
    deadline: Instant,
    cancel: &CancelSignal,
) -> Result<Value, CommandError> {
    let domain = params
        .get("domain")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if domain.is_empty() {
        return Ok(json!([]));
    }
    let wanted: BTreeSet<String> = params
        .get("names")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let raw_cookies = fetch_all_cdp_cookies(owner, deadline, cancel)?;
    let mut matched: BTreeMap<(String, Option<String>), Value> = BTreeMap::new();
    for cookie in raw_cookies {
        let host = cookie["domain"]
            .as_str()
            .unwrap_or("")
            .trim_start_matches('.')
            .to_ascii_lowercase();
        if host.is_empty() || !cookie_matches_domain(&host, &domain) {
            continue;
        }
        let cname = cookie["name"].as_str().unwrap_or("").to_owned();
        if !wanted.is_empty() && !wanted.contains(&cname) {
            continue;
        }
        let reported_name = if wanted.is_empty() { None } else { Some(cname) };
        matched.insert(
            (host.clone(), reported_name.clone()),
            json!({
                "domain": host,
                "name": reported_name,
            }),
        );
    }
    Ok(Value::Array(matched.into_values().collect()))
}

fn cmd_get_history(owner: &Arc<OwnerHeadlessState>, params: &Value) -> Result<Value, CommandError> {
    let query = params
        .get("query")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let max_results = params
        .get("maxResults")
        .and_then(Value::as_u64)
        .unwrap_or(100)
        .clamp(1, 500) as usize;
    let rt = owner.runtime.lock().unwrap_or_else(|e| e.into_inner());
    let items: Vec<Value> = rt
        .history
        .iter()
        .rev()
        .filter(|row| {
            if query.is_empty() {
                return true;
            }
            let u = row["url"].as_str().unwrap_or("").to_ascii_lowercase();
            let t = row["title"].as_str().unwrap_or("").to_ascii_lowercase();
            u.contains(&query) || t.contains(&query)
        })
        .take(max_results)
        .cloned()
        .collect();
    Ok(Value::Array(items))
}

fn cmd_research_url(
    owner: &Arc<OwnerHeadlessState>,
    executable: &Path,
    params: &Value,
    deadline: Instant,
    cancel: &CancelSignal,
) -> Result<Value, CommandError> {
    let url = params
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| precheck_error("url is required", "missing_url", None))?;
    let expected_origin = url::Url::parse(url)
        .map(|u| u.origin().ascii_serialization())
        .map_err(|_| precheck_error("Invalid URL for research_url", "invalid_url", None))?;
    let max_chars = params
        .get("maxChars")
        .and_then(Value::as_u64)
        .unwrap_or(60_000)
        .clamp(1_000, 80_000);
    let max_scrolls = params
        .get("maxScrolls")
        .and_then(Value::as_u64)
        .unwrap_or(2)
        .clamp(0, 8);

    let created = cmd_create_tab(
        owner,
        executable,
        &json!({ "url": url, "active": false, "waitForLoad": true }),
        deadline,
        cancel,
    )?;
    let tab_id = created["id"].as_u64().unwrap_or(0);
    let result = (|| -> Result<Value, CommandError> {
        let final_url = created["url"].as_str().unwrap_or(url);
        let actual_origin = url::Url::parse(final_url)
            .map(|u| u.origin().ascii_serialization())
            .unwrap_or_default();
        if actual_origin != expected_origin {
            return Ok(json!({
                "url": final_url,
                "title": created["title"],
                "research": { "stopReason": "cross_origin_redirect", "pagesVisited": 1 },
            }));
        }
        for _ in 0..max_scrolls {
            let scroll = cmd_scroll_page(
                owner,
                &json!({ "tabId": tab_id, "direction": "down" }),
                deadline,
                cancel,
            )?;
            if scroll["value"]["atBottom"] == true {
                break;
            }
        }
        let read = cmd_read_tab(
            owner,
            &json!({ "tabId": tab_id, "maxChars": max_chars }),
            deadline,
            cancel,
        )?;
        let observed_url = read["url"].as_str().unwrap_or(final_url);
        let observed_origin = url::Url::parse(observed_url)
            .map(|u| u.origin().ascii_serialization())
            .unwrap_or_default();
        if observed_origin != expected_origin {
            return Ok(json!({
                "url": observed_url,
                "title": read["title"],
                "research": { "stopReason": "cross_origin_redirect", "pagesVisited": 1 },
            }));
        }
        let text = read["text"].as_str().unwrap_or("");
        Ok(json!({
            "url": observed_url,
            "title": read["title"],
            "text": text,
            "collectedText": text,
            "contentSnapshot": read["contentSnapshot"],
            "research": { "stopReason": "complete", "pagesVisited": 1 },
        }))
    })();

    // Always clean up temporary research tab (and retire Chromium if no other tabs remain).
    let _ = cmd_close_tab(
        owner,
        &json!({ "tabId": tab_id }),
        Instant::now() + Duration::from_secs(5),
        &CancelSignal::new(),
    );
    result
}

fn cmd_resolve_download_url(
    owner: &Arc<OwnerHeadlessState>,
    params: &Value,
    deadline: Instant,
    cancel: &CancelSignal,
) -> Result<Value, CommandError> {
    let handle = resolve_tab(owner, params, true)?;
    let selector = params
        .get("selector")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let text = params
        .get("text")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let sel_json = serde_json::to_string(&selector).unwrap_or_else(|_| "null".to_owned());
    let txt_json = serde_json::to_string(&text).unwrap_or_else(|_| "null".to_owned());
    let script = format!(
        r#"(() => {{
            const selector = {sel_json};
            const text = {txt_json};
            let el = selector ? document.querySelector(selector) : null;
            if (!el && text) {{
                const needle = text.trim().toLowerCase();
                for (const a of document.querySelectorAll('a[href],img[src],source[src]')) {{
                    const t = String(a.innerText || a.getAttribute('aria-label') || a.getAttribute('alt') || '').trim().toLowerCase();
                    if (t && t.includes(needle)) {{ el = a; break; }}
                }}
            }}
            if (!el) return {{ url: '' }};
            return {{ url: el.href || el.src || el.getAttribute('href') || el.getAttribute('src') || '' }};
        }})()"#
    );
    let reply = eval_in_handle(&handle, &script, false, deadline, cancel)
        .map_err(|e| cdp_err_to_command_err(e, false))?;
    Ok(reply["result"]["value"].clone())
}

fn cmd_download_url(
    owner: &Arc<OwnerHeadlessState>,
    executable: &Path,
    params: &Value,
    deadline: Instant,
    cancel: &CancelSignal,
) -> Result<Value, CommandError> {
    let url = params
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| precheck_error("url is required", "missing_url", None))?;
    if is_protected_url(url) || !is_http_url(url) {
        return Err(precheck_error(
            format!("Invalid download URL: {url}"),
            "protected_url",
            None,
        ));
    }
    let created = cmd_create_tab(
        owner,
        executable,
        &json!({ "url": "about:blank", "active": false, "waitForLoad": false }),
        deadline,
        cancel,
    )?;
    let tab_id = created["id"].as_u64().unwrap_or(0);
    let res = (|| -> Result<Value, CommandError> {
        let handle = resolve_tab(owner, &json!({ "tabId": tab_id }), false)?;
        let url_json = serde_json::to_string(url).unwrap_or_else(|_| "\"\"".to_owned());
        let script = format!(
            r#"(async () => {{
                const resp = await fetch({url_json}, {{ credentials: 'include' }});
                if (!resp.ok) throw new Error('HTTP ' + resp.status);
                const buf = new Uint8Array(await resp.arrayBuffer());
                let bin = '';
                const chunk = 0x8000;
                for (let i = 0; i < buf.length; i += chunk) {{
                    bin += String.fromCharCode.apply(null, buf.subarray(i, i + chunk));
                }}
                return {{ dataBase64: btoa(bin), finalUrl: resp.url || {url_json}, bytes: buf.length }};
            }})()"#
        );
        let reply = eval_in_handle(&handle, &script, true, deadline, cancel)
            .map_err(|e| cdp_err_to_command_err(e, true))?;
        if let Some(ex) = reply.get("exceptionDetails").filter(|v| !v.is_null()) {
            let (_, code, msg, stack) = describe_cdp_exception(ex);
            return Err(runtime_error(msg, &code, Some(stack), None));
        }
        Ok(reply["result"]["value"].clone())
    })();
    let _ = cmd_close_tab(
        owner,
        &json!({ "tabId": tab_id }),
        Instant::now() + Duration::from_secs(5),
        &CancelSignal::new(),
    );
    res
}
