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
        "page_upload" => cmd_page_upload(owner, params, deadline, cancel),
        "page_batch" => cmd_page_batch(owner, params, deadline, cancel),
        "form_inspect" => cmd_form_inspect(owner, params, deadline, cancel),
        "page_dialog" => cmd_page_dialog(owner, params, deadline, cancel),
        "site_capability" => cmd_site_capability(owner, executable, params, deadline, cancel),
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
            if let Some(next_active) = rt.active_tab {
                if let Some(t) = rt.tabs.get_mut(&next_active) {
                    t.active = true;
                }
            }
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
    let current_index = hist["currentIndex"].as_i64().unwrap_or(0);
    let entries = hist["entries"].as_array().cloned().unwrap_or_default();
    let Some(target_idx) = checked_history_target_index(current_index, delta, entries.len()) else {
        return Ok(json!({
            "id": handle.tab_id,
            "tabId": handle.tab_id,
            "navigated": false,
            "url": handle.url,
            "title": handle.page_summary["title"],
        }));
    };
    let entry_id = entries[target_idx]["id"].as_i64().unwrap_or(0);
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

    let include_values = params
        .get("includeValues")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let format_json = serde_json::to_string(format).unwrap_or_else(|_| "\"\"".to_owned());
    let scope_json = serde_json::to_string(scope).unwrap_or_else(|_| "\"\"".to_owned());

    // Zero-DOM-pollution ref registry with open Shadow DOM traversal & iframe inventory,
    // matching `browser_extension/background.js::_snapshotPage`.
    let script = format!(
        r#"(() => {{
            const maxElements = {max_elements};
            const format = {format_json};
            const scope = {scope_json};
            const includeValues = {include_values};
            const compact = format === 'compact';
            const viewport = scope === 'viewport';
            const source = {{ url: location.href, title: document.title || '' }};
            const selector = [
                'a[href]', 'button', 'input', 'textarea', 'select',
                '[role="button"]', '[role="link"]', '[contenteditable="true"]', '[contenteditable=""]',
                '[tabindex]:not([tabindex="-1"])',
            ];
            const semanticRoles = new Set([
                'heading', 'button', 'link', 'tab', 'menuitem', 'menuitemcheckbox', 'menuitemradio',
                'option', 'checkbox', 'radio', 'switch', 'combobox', 'textbox', 'searchbox', 'slider', 'spinbutton',
            ]);
            if (compact) {{
                selector.push('h1,h2,h3,h4,h5,h6,summary', ...Array.from(semanticRoles, r => '[role~="' + r + '"]'));
            }}
            const combinedSelector = selector.join(',');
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
            const isSensitiveField = (el) => {{
                const t = String(el.type || '').toLowerCase();
                if (t === 'password') return true;
                const ac = String(el.getAttribute('autocomplete') || '').toLowerCase();
                if (ac.includes('password') || ac.includes('cc-') || ac.includes('one-time-code')) return true;
                const nm = String(el.getAttribute('name') || el.id || '').toLowerCase();
                return /(password|passwd|secret|token|cvv|cvc|ssn|credit.?card)/.test(nm);
            }};
            function label(el, tag, role, rootNode) {{
                const lookupRoot = (rootNode && typeof rootNode.getElementById === 'function') ? rootNode : document;
                const labelledBy = (el.getAttribute('aria-labelledby') || '').match(/\S+/g) || [];
                const references = labelledBy.map(id => lookupRoot.getElementById(id) || document.getElementById(id))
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
            const collected = [];
            const seen = new Set();
            const iframes = [];
            let shadowRootCount = 0;
            function walkRoot(rootNode, inShadow) {{
                if (!rootNode) return;
                try {{
                    for (const el of rootNode.querySelectorAll(combinedSelector)) {{
                        if (!seen.has(el)) {{ seen.add(el); collected.push({{ el, inShadow, rootNode }}); }}
                    }}
                }} catch (_) {{}}
                try {{
                    for (const fr of rootNode.querySelectorAll('iframe')) {{
                        if (iframes.length >= 25) break;
                        const frRect = fr.getBoundingClientRect();
                        let sameOrigin = false;
                        try {{ sameOrigin = !!(fr.contentDocument && fr.contentDocument.URL); }} catch (_) {{}}
                        iframes.push({{
                            index: iframes.length,
                            src: String(fr.getAttribute('src') || fr.src || '').slice(0, 400),
                            name: String(fr.getAttribute('name') || ''),
                            title: String(fr.getAttribute('title') || ''),
                            id: String(fr.id || ''),
                            sameOrigin,
                            visible: frRect.width > 0 && frRect.height > 0,
                            rect: {{ x: Math.round(frRect.x), y: Math.round(frRect.y), width: Math.round(frRect.width), height: Math.round(frRect.height) }},
                        }});
                    }}
                }} catch (_) {{}}
                try {{
                    for (const host of rootNode.querySelectorAll('*')) {{
                        if (host.shadowRoot && shadowRootCount < 256) {{
                            shadowRootCount += 1;
                            walkRoot(host.shadowRoot, true);
                        }}
                    }}
                }} catch (_) {{}}
            }}
            walkRoot(document, false);

            const elements = [];
            const lines = [];
            let prefix = null;
            let next = 1;
            let truncated = false;
            for (const {{ el, inShadow, rootNode }} of collected) {{
                const rect = el.getBoundingClientRect();
                const tag = el.tagName.toLowerCase();
                const isFileInput = tag === 'input' && String(el.type || '').toLowerCase() === 'file';
                if (!isFileInput) {{
                    if (!rect.width || !rect.height) continue;
                    if (viewport && (rect.right <= 0 || rect.bottom <= 0 || rect.left >= innerWidth || rect.top >= innerHeight)) continue;
                    const style = getComputedStyle(el);
                    if (style.visibility === 'hidden' || style.visibility === 'collapse' ||
                        style.display === 'none' || style.opacity === '0') continue;
                }} else if (viewport) {{
                    continue;
                }}
                if (lines.length + elements.length >= maxElements) {{
                    truncated = true;
                    break;
                }}
                const explicitRole = el.getAttribute('role') || '';
                const declaredRole = explicitRole.trim().split(/\s+/).find(r => semanticRoles.has(r));
                const role = declaredRole || (
                    /^h[1-6]$/.test(tag) ? 'heading' :
                    tag === 'input' ? (inputRoles[el.type] || 'textbox') :
                    tag === 'select' ? ((el.multiple || el.size > 1) ? 'listbox' : 'combobox') :
                    el.isContentEditable ? 'textbox' :
                    Object.prototype.hasOwnProperty.call(nativeRoles, tag) ? nativeRoles[tag] : 'control'
                );
                const name = label(el, tag, role, rootNode);
                const disabled = (typeof el.matches === 'function' && el.matches(':disabled')) || el.getAttribute('aria-disabled') === 'true';
                const required = !!(el.required || el.getAttribute('aria-required') === 'true');
                const invalid = el.getAttribute('aria-invalid') === 'true' || !!(el.validity && !el.validity.valid && el.value);
                const validationMsg = invalid ? String(el.validationMessage || '').slice(0, 120) : '';
                let safeValue;
                if (includeValues && !isSensitiveField(el)) {{
                    if (tag === 'input' || tag === 'textarea') safeValue = String(el.value || '').slice(0, 200);
                    else if (tag === 'select') safeValue = Array.from(el.selectedOptions || [], o => o.text || o.value).join(', ').slice(0, 200);
                    else if (el.isContentEditable) safeValue = String(el.innerText || el.textContent || '').trim().slice(0, 200);
                }}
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
                        (required ? ' required' : '') +
                        (invalid ? ' invalid' : '') +
                        (inShadow ? ' shadow' : '') +
                        (isFileInput ? ' file' : '') +
                        (['true', 'false', 'mixed'].includes(checked) ? (' checked=' + checked) : '') +
                        (['true', 'false'].includes(expanded) ? (' expanded=' + expanded) : '') +
                        (safeValue !== undefined && safeValue !== '' ? (' value=' + JSON.stringify(safeValue)) : ''));
                }} else {{
                    const item = {{
                        ref,
                        tag,
                        role: explicitRole || role,
                        text: name,
                        type: el.getAttribute('type') || '',
                        href: el.href || '',
                        name: el.getAttribute('name') || '',
                        selector: cssPath(el),
                        visible: !isFileInput,
                        disabled,
                        required,
                        invalid,
                        shadow: inShadow,
                        rect: {{
                            x: Math.round(rect.x),
                            y: Math.round(rect.y),
                            width: Math.round(rect.width),
                            height: Math.round(rect.height),
                        }},
                    }};
                    if (validationMsg) item.validationMessage = validationMsg;
                    if (safeValue !== undefined) item.value = safeValue;
                    elements.push(item);
                }}
            }}
            const extras = {{}};
            if (iframes.length) extras.iframes = iframes;
            if (shadowRootCount > 0) extras.shadowRootCount = shadowRootCount;
            if (compact) {{
                return {{ ...source, format, scope, text: lines.join('\n'), count: lines.length, truncated, ...extras }};
            }}
            return {{ ...source, elements, count: elements.length, ...(viewport ? {{ scope }} : {{}}), truncated, ...extras }};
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
            const selector = 'a[href],button,input,textarea,select,[role="button"],[role="link"],[role="tab"],[role="combobox"],[contenteditable="true"],[tabindex]:not([tabindex="-1"])';
            const allEls = [];
            const seenSom = new Set();
            const walkSom = (rootNode, budget) => {{
                if (!rootNode || budget.n > 256) return;
                try {{
                    for (const el of rootNode.querySelectorAll(selector)) {{
                        if (!seenSom.has(el)) {{ seenSom.add(el); allEls.push(el); }}
                    }}
                    for (const host of rootNode.querySelectorAll('*')) {{
                        if (host.shadowRoot) {{ budget.n += 1; walkSom(host.shadowRoot, budget); }}
                    }}
                }} catch (_) {{}}
            }};
            walkSom(document, {{ n: 0 }});
            const marks = [];
            let idx = 1;
            let prefix = null;
            for (const el of allEls) {{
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
            const deepQuery = (sel) => {{
                if (!sel) return null;
                const raw = String(sel).trim();
                if (raw.includes('>>>')) {{
                    const parts = raw.split('>>>').map(s => s.trim()).filter(Boolean);
                    let cur = document;
                    for (let i = 0; i < parts.length; i++) {{
                        if (!cur) return null;
                        let hit = null;
                        try {{ hit = cur.querySelector(parts[i]); }} catch (_) {{}}
                        if (!hit) return null;
                        cur = (i < parts.length - 1 && hit.shadowRoot) ? hit.shadowRoot : hit;
                    }}
                    return cur;
                }}
                try {{ const d = document.querySelector(raw); if (d) return d; }} catch (_) {{ return null; }}
                const q = [document];
                let shadows = 0;
                while (q.length && shadows < 256) {{
                    const sc = q.shift();
                    for (const n of sc.querySelectorAll('*')) {{
                        if (n.shadowRoot) {{
                            shadows += 1;
                            try {{ const h = n.shadowRoot.querySelector(raw); if (h) return h; }} catch (_) {{}}
                            q.push(n.shadowRoot);
                        }}
                    }}
                }}
                return null;
            }};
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
                el = deepQuery(selector);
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
    button: &str,
    click_count: u64,
    deadline: Instant,
    cancel: &CancelSignal,
) -> Result<(), CdpError> {
    let buttons = match button {
        "right" => 2,
        "middle" => 4,
        _ => 1,
    };
    let count = click_count.clamp(1, 3);
    client.call(
        Some(session_id),
        "Input.dispatchMouseEvent",
        json!({ "type": "mouseMoved", "x": x, "y": y }),
        deadline,
        cancel,
    )?;
    for c in 1..=count {
        client.call(
            Some(session_id),
            "Input.dispatchMouseEvent",
            json!({
                "type": "mousePressed",
                "x": x,
                "y": y,
                "button": button,
                "buttons": buttons,
                "clickCount": c,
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
                "clickCount": c,
            }),
            deadline,
            cancel,
        )?;
    }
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
    let button = params
        .get("button")
        .and_then(Value::as_str)
        .filter(|b| matches!(*b, "left" | "right" | "middle"))
        .unwrap_or(if right_click { "right" } else { "left" });
    let click_count = params
        .get("clickCount")
        .and_then(Value::as_u64)
        .unwrap_or(1)
        .clamp(1, 3);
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
        button,
        click_count,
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
    let clear_first = if params.get("append").and_then(Value::as_bool) == Some(true) {
        false
    } else {
        params
            .get("clearFirst")
            .and_then(Value::as_bool)
            .unwrap_or(kind == "page_fill")
    };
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
            const deepQuery = (sel) => {{
                if (!sel) return null;
                const raw = String(sel).trim();
                if (raw.includes('>>>')) {{
                    const parts = raw.split('>>>').map(s => s.trim()).filter(Boolean);
                    let cur = document;
                    for (let i = 0; i < parts.length; i++) {{
                        if (!cur) return null;
                        let hit = null;
                        try {{ hit = cur.querySelector(parts[i]); }} catch (_) {{}}
                        if (!hit) return null;
                        cur = (i < parts.length - 1 && hit.shadowRoot) ? hit.shadowRoot : hit;
                    }}
                    return cur;
                }}
                try {{ const d = document.querySelector(raw); if (d) return d; }} catch (_) {{ return null; }}
                const q = [document];
                let shadows = 0;
                while (q.length && shadows < 256) {{
                    const sc = q.shift();
                    for (const n of sc.querySelectorAll('*')) {{
                        if (n.shadowRoot) {{
                            shadows += 1;
                            try {{ const h = n.shadowRoot.querySelector(raw); if (h) return h; }} catch (_) {{}}
                            q.push(n.shadowRoot);
                        }}
                    }}
                }}
                return null;
            }};
            let el = null;
            if (ref) {{
                const reg = document[Symbol.for('tofu.pageRefRegistry')];
                const entry = reg && reg.byRef ? reg.byRef.get(ref) : null;
                const resolved = entry && typeof entry.deref === 'function' ? entry.deref() : entry;
                if (resolved && resolved.isConnected !== false) el = resolved;
                else return {{ error: 'Element ref "' + ref + '" is no longer in the document. Take a fresh browser_snapshot.', targetCode: 'TARGET_DETACHED' }};
            }} else if (selector) {{
                el = deepQuery(selector);
                if (!el) return {{ error: 'Element not found: ' + selector, targetCode: 'TARGET_NOT_FOUND' }};
            }} else {{
                return {{ error: 'selector or ref is required', targetCode: 'TARGET_NOT_FOUND' }};
            }}
            const tag0 = el.tagName ? el.tagName.toLowerCase() : '';
            if (tag0 !== 'input' && tag0 !== 'textarea' && !el.isContentEditable && el.querySelector) {{
                const inner = el.querySelector('input:not([type="hidden"]),textarea,[contenteditable="true"],[contenteditable=""]');
                if (inner) el = inner;
            }}
            const tag = el.tagName ? el.tagName.toLowerCase() : '';
            const editable = tag === 'input' || tag === 'textarea' || el.isContentEditable ||
                el.getAttribute('role') === 'textbox' || el.getAttribute('role') === 'searchbox';
            if (!editable) return {{ error: 'Target element is not editable', targetCode: 'TARGET_NOT_EDITABLE' }};
            if (el.disabled || el.readOnly || el.getAttribute('aria-disabled') === 'true') {{
                return {{ error: 'Target element is disabled or read-only', targetCode: 'TARGET_DISABLED' }};
            }}
            if (typeof el.scrollIntoView === 'function') el.scrollIntoView({{ behavior: 'instant', block: 'center' }});
            el.focus();
            if (clearFirst) {{
                if (el.isContentEditable) {{
                    const sel = window.getSelection && window.getSelection();
                    if (sel) {{
                        const range = document.createRange();
                        range.selectNodeContents(el);
                        sel.removeAllRanges();
                        sel.addRange(range);
                    }}
                    try {{ document.execCommand('delete', false); }} catch (_) {{ el.textContent = ''; }}
                    if (el.textContent) el.textContent = '';
                }} else {{
                    const proto = tag === 'textarea' ? HTMLTextAreaElement.prototype : HTMLInputElement.prototype;
                    const setter = Object.getOwnPropertyDescriptor(proto, 'value')?.set;
                    if (setter) setter.call(el, '');
                    else el.value = '';
                }}
                el.dispatchEvent(new Event('input', {{ bubbles: true }}));
            }} else if (!el.isContentEditable && typeof el.setSelectionRange === 'function') {{
                try {{ const len = String(el.value || '').length; el.setSelectionRange(len, len); }} catch (_) {{}}
            }} else if (el.isContentEditable) {{
                const sel = window.getSelection && window.getSelection();
                if (sel) {{
                    const range = document.createRange();
                    range.selectNodeContents(el);
                    range.collapse(false);
                    sel.removeAllRanges();
                    sel.addRange(range);
                }}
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
        "+" => ("+", "Equal", 187, None),
        other => (other, other, 0, None),
    }
}

fn parse_key_chord(keys: &str) -> Option<(i64, &str)> {
    if keys == " " {
        return Some((0, " "));
    }
    let trimmed = keys.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (mod_slice, main_key) = if trimmed == "+" {
        ("", "+")
    } else if let Some(before_plus) = trimmed.strip_suffix('+') {
        let before_trimmed = before_plus.trim_end();
        if let Some(mods_part) = before_trimmed.strip_suffix('+') {
            (mods_part, "+")
        } else {
            let parts: Vec<&str> = trimmed
                .split('+')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            let (&last, mods) = parts.split_last()?;
            let mut modifiers = 0i64;
            for &mod_key in mods {
                modifiers |= modifier_flag(mod_key);
            }
            return Some((modifiers, last));
        }
    } else {
        let parts: Vec<&str> = trimmed
            .split('+')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        let (&last, mods) = parts.split_last()?;
        let mut modifiers = 0i64;
        for &mod_key in mods {
            modifiers |= modifier_flag(mod_key);
        }
        return Some((modifiers, last));
    };
    let mut modifiers = 0i64;
    for mod_key in mod_slice
        .split('+')
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        modifiers |= modifier_flag(mod_key);
    }
    Some((modifiers, main_key))
}

fn modifier_flag(mod_key: &str) -> i64 {
    match mod_key.to_ascii_lowercase().as_str() {
        "alt" => 1,
        "control" | "ctrl" => 2,
        "meta" | "cmd" | "command" => 4,
        "shift" => 8,
        _ => 0,
    }
}

fn dispatch_key_chord(
    client: &Arc<CdpPipeClient>,
    session_id: &str,
    keys: &str,
    deadline: Instant,
    cancel: &CancelSignal,
) -> Result<(), CdpError> {
    let Some((modifiers, main_key)) = parse_key_chord(keys) else {
        return Ok(());
    };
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
            "left",
            1,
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
    let option_val = params
        .get("value")
        .or_else(|| params.get("label"))
        .or_else(|| params.get("option"))
        .or_else(|| params.get("optionText"))
        .cloned()
        .unwrap_or(Value::Null);
    let exact = params
        .get("exact")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let search_text = params.get("searchText").and_then(Value::as_str);
    let timeout_ms = params
        .get("timeoutMs")
        .and_then(Value::as_u64)
        .unwrap_or(4000)
        .clamp(500, 10_000);
    let ref_json = serde_json::to_string(&ref_val).unwrap_or_else(|_| "null".to_owned());
    let sel_json = serde_json::to_string(&selector).unwrap_or_else(|_| "null".to_owned());
    let val_json = serde_json::to_string(&option_val).unwrap_or_else(|_| "null".to_owned());
    let search_json = serde_json::to_string(&search_text).unwrap_or_else(|_| "null".to_owned());

    let script = format!(
        r#"(async () => {{
            const ref = {ref_json};
            const selector = {sel_json};
            const value = {val_json};
            const exact = {exact};
            const searchText = {search_json};
            const timeoutMs = {timeout_ms};
            const norm = (s) => String(s || '').replace(/\s+/g, ' ').trim();
            const rendered = (el) => {{
                if (!el || !el.getBoundingClientRect) return false;
                const r = el.getBoundingClientRect();
                if (!r.width || !r.height) return false;
                const st = getComputedStyle(el);
                return st.display !== 'none' && st.visibility !== 'hidden' && st.opacity !== '0';
            }};
            const deepQuery = (sel) => {{
                if (!sel) return null;
                try {{ const d = document.querySelector(sel); if (d) return d; }} catch (_) {{ return null; }}
                const q = [document];
                let sh = 0;
                while (q.length && sh < 256) {{
                    const sc = q.shift();
                    for (const n of sc.querySelectorAll('*')) {{
                        if (n.shadowRoot) {{
                            sh += 1;
                            try {{ const h = n.shadowRoot.querySelector(sel); if (h) return h; }} catch (_) {{}}
                            q.push(n.shadowRoot);
                        }}
                    }}
                }}
                return null;
            }};
            const deepQueryAll = (sel) => {{
                const out = [], seen = new Set(), q = [document];
                let sh = 0;
                while (q.length && sh < 256) {{
                    const sc = q.shift();
                    try {{ for (const e of sc.querySelectorAll(sel)) {{ if (!seen.has(e)) {{ seen.add(e); out.push(e); }} }} }} catch (_) {{}}
                    for (const n of sc.querySelectorAll('*')) {{
                        if (n.shadowRoot) {{ sh += 1; q.push(n.shadowRoot); }}
                    }}
                }}
                return out;
            }};
            let el = null;
            if (ref) {{
                const reg = document[Symbol.for('tofu.pageRefRegistry')];
                const entry = reg && reg.byRef ? reg.byRef.get(ref) : null;
                const resolved = entry && typeof entry.deref === 'function' ? entry.deref() : entry;
                if (resolved && resolved.isConnected !== false) el = resolved;
                else return {{ error: 'Element ref "' + ref + '" is no longer in the document.', targetCode: 'TARGET_DETACHED' }};
            }} else {{
                el = deepQuery(selector);
                if (!el) return {{ error: 'Element not found: ' + selector, targetCode: 'TARGET_NOT_FOUND' }};
            }}

            const nativeSelect = el.tagName === 'SELECT' ? el
                : (el.closest && el.closest('select')) || (el.querySelector && el.querySelector('select'));
            if (nativeSelect) {{
                const wantedRaw = Array.isArray(value) ? value.map(String) : [String(value)];
                const wantedLower = wantedRaw.map(w => norm(w).toLowerCase());
                const matched = [];
                for (const opt of nativeSelect.options) {{
                    const ov = norm(opt.value).toLowerCase();
                    const ot = norm(opt.textContent || opt.text).toLowerCase();
                    const hit = wantedLower.some(w => exact ? (ov === w || ot === w) : (ov === w || ot === w || ot.includes(w) || ov.includes(w)));
                    if (nativeSelect.multiple) {{
                        opt.selected = hit;
                        if (hit) matched.push(opt);
                    }} else if (hit && matched.length === 0) {{
                        matched.push(opt);
                    }}
                }}
                if (!matched.length) {{
                    return {{
                        error: 'No matching option for value: ' + wantedRaw.join(', '),
                        targetCode: 'TARGET_NOT_SELECTABLE',
                        options: Array.from(nativeSelect.options).slice(0, 20).map(o => ({{ value: o.value, text: norm(o.text) }})),
                    }};
                }}
                if (!nativeSelect.multiple) {{
                    nativeSelect.value = matched[0].value;
                    matched[0].selected = true;
                }}
                nativeSelect.dispatchEvent(new Event('input', {{ bubbles: true }}));
                nativeSelect.dispatchEvent(new Event('change', {{ bubbles: true }}));
                return {{ selected: matched.map(o => o.value), native: true, value: matched[0].value, text: norm(matched[0].text) }};
            }}

            // Custom combobox / React-Select / AntD / ElementUI / MUI / Workday dropdown path.
            if (el.disabled || el.getAttribute('aria-disabled') === 'true') {{
                return {{ error: 'Select is disabled', targetCode: 'TARGET_DISABLED' }};
            }}
            if (typeof el.scrollIntoView === 'function') el.scrollIntoView({{ behavior: 'instant', block: 'center' }});
            const OPTION_SEL = '[role="option"],[role="menuitem"],[role="menuitemradio"],[role="menuitemcheckbox"],[data-automation-id*="promptOption"],[data-automation-id*="menuItem"],[id*="-option-"],.Select-option,.select__option,.ant-select-item-option,.el-select-dropdown__item,.MuiMenuItem-root,.MuiAutocomplete-option,[class*="select"][class*="option"],[class*="dropdown"][class*="item"]';
            const visibleOptions = () => deepQueryAll(OPTION_SEL).filter(rendered);
            const openTrigger = () => {{
                const r = el.getBoundingClientRect();
                const x = r.left + r.width / 2, y = r.top + r.height / 2;
                for (const tp of ['pointerdown', 'mousedown', 'pointerup', 'mouseup', 'click']) {{
                    const Ev = tp.startsWith('pointer') ? PointerEvent : MouseEvent;
                    el.dispatchEvent(new Ev(tp, {{ bubbles: true, cancelable: true, view: window, clientX: x, clientY: y, button: 0 }}));
                }}
                try {{ el.click(); }} catch (_) {{}}
                const inner = (el.tagName === 'INPUT' || el.tagName === 'TEXTAREA') ? el : (el.querySelector && el.querySelector('input'));
                if (inner) {{
                    try {{ inner.focus(); inner.click(); }} catch (_) {{}}
                    if (searchText) {{
                        const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')?.set;
                        if (setter) setter.call(inner, searchText);
                        else inner.value = searchText;
                        inner.dispatchEvent(new InputEvent('input', {{ bubbles: true, inputType: 'insertText', data: searchText }}));
                    }}
                }}
            }};
            const waitOpts = () => new Promise((resolve) => {{
                const init = visibleOptions();
                if (init.length) {{ resolve(init); return; }}
                let done = false, obs = null;
                const finish = (list) => {{ if (done) return; done = true; if (obs) obs.disconnect(); clearTimeout(t); resolve(list); }};
                obs = new MutationObserver(() => {{ const list = visibleOptions(); if (list.length) finish(list); }});
                obs.observe(document.documentElement || document, {{ childList: true, subtree: true, attributes: true }});
                const t = setTimeout(() => finish(visibleOptions()), timeoutMs);
            }});
            let options = visibleOptions();
            if (!options.length || searchText) {{
                openTrigger();
                options = await waitOpts();
            }}
            if (!options.length) {{
                return {{ error: 'Dropdown did not open (no options became visible)', targetCode: 'TARGET_NOT_SELECTABLE' }};
            }}
            const wanted = norm(Array.isArray(value) ? value[0] : value).toLowerCase();
            const scored = options.map(o => {{
                const t = norm(o.innerText || o.textContent || o.getAttribute('aria-label') || o.getAttribute('data-value')).toLowerCase();
                let s = 0;
                if (t === wanted) s = 100;
                else if (!exact && wanted && t.startsWith(wanted)) s = 75;
                else if (!exact && wanted && t.includes(wanted)) s = 60;
                else if (!exact && t && wanted.includes(t)) s = 40;
                return {{ s, o, t }};
            }}).filter(x => x.s > 0).sort((a, b) => b.s - a.s);
            if (!scored.length) {{
                return {{
                    error: 'No visible option matches "' + value + '"',
                    targetCode: 'TARGET_NOT_SELECTABLE',
                    options: options.slice(0, 15).map(o => norm(o.innerText || o.textContent)),
                }};
            }}
            const chosen = scored[0].o;
            if (chosen.scrollIntoView) chosen.scrollIntoView({{ behavior: 'instant', block: 'nearest' }});
            const r = chosen.getBoundingClientRect();
            const x = r.left + r.width / 2, y = r.top + r.height / 2;
            for (const tp of ['pointerdown', 'mousedown', 'pointerup', 'mouseup', 'click']) {{
                const Ev = tp.startsWith('pointer') ? PointerEvent : MouseEvent;
                chosen.dispatchEvent(new Ev(tp, {{ bubbles: true, cancelable: true, view: window, clientX: x, clientY: y, button: 0 }}));
            }}
            try {{ chosen.click(); }} catch (_) {{}}
            const chosenText = norm(chosen.innerText || chosen.textContent);
            return {{ selected: [chosenText], native: false, text: chosenText, matched: scored[0].t, optionsShown: options.length }};
        }})()"#
    );
    let reply = eval_in_handle(&handle, &script, true, deadline, cancel)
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
    let text_needle = params
        .get("text")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let url_needle = params
        .get("urlContains")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let default_cond = if text_needle.is_some() {
        "text_present"
    } else if url_needle.is_some() {
        "url_contains"
    } else {
        "visible"
    };
    let condition = params
        .get("condition")
        .and_then(Value::as_str)
        .unwrap_or(default_cond)
        .to_ascii_lowercase();
    if !matches!(
        condition.as_str(),
        "present"
            | "attached"
            | "visible"
            | "hidden"
            | "detached"
            | "clickable"
            | "text_present"
            | "url_contains"
            | "network_idle"
    ) {
        return Err(precheck_error(
            format!("Invalid wait condition: {condition}"),
            "invalid_condition",
            Some(handle.page_summary),
        ));
    }

    let needs_target = !matches!(
        condition.as_str(),
        "text_present" | "url_contains" | "network_idle"
    );
    // Time-only wait: event-driven Condvar wait on CancelSignal (zero sleep loop).
    if needs_target && selector.is_none() && ref_val.is_none() {
        if let Some(secs) = params.get("time").and_then(Value::as_f64) {
            if !secs.is_finite() || secs < 0.0 {
                return Err(precheck_error(
                    "Wait time must be a finite non-negative number",
                    "invalid_wait_time",
                    Some(handle.page_summary),
                ));
            }
            let ms = (secs * 1000.0).clamp(0.0, 60_000.0) as u64;
            let until = (Instant::now() + Duration::from_millis(ms)).min(deadline);
            if cancel.wait_until(until) {
                return Err(CommandError::Cancelled { entered: true });
            }
            return Ok(json!({ "found": true, "waited": ms, "reason": "time_elapsed" }));
        }
        return Err(precheck_error(
            "Either selector, ref, text, urlContains, condition=network_idle, or time must be specified",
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
    let txt_json = serde_json::to_string(&text_needle).unwrap_or_else(|_| "null".to_owned());
    let url_json = serde_json::to_string(&url_needle).unwrap_or_else(|_| "null".to_owned());

    // Event-driven in-page MutationObserver Promise (piercing open shadow roots).
    let script = format!(
        r#"new Promise((resolve) => {{
            const selector = {sel_json};
            const ref = {ref_json};
            const condition = {cond_json};
            const textNeedle = {txt_json};
            const urlNeedle = {url_json};
            const timeoutMs = {timeout_ms};
            const start = Date.now();
            const deepQuery = (sel) => {{
                if (!sel) return null;
                try {{ const d = document.querySelector(sel); if (d) return d; }} catch (_) {{ return null; }}
                const q = [document]; let sh = 0;
                while (q.length && sh < 256) {{
                    const sc = q.shift();
                    for (const n of sc.querySelectorAll('*')) {{
                        if (n.shadowRoot) {{
                            sh += 1;
                            try {{ const h = n.shadowRoot.querySelector(sel); if (h) return h; }} catch (_) {{}}
                            q.push(n.shadowRoot);
                        }}
                    }}
                }}
                return null;
            }};
            const find = () => {{
                if (ref) {{
                    const reg = document[Symbol.for('tofu.pageRefRegistry')];
                    const entry = reg && reg.byRef ? reg.byRef.get(ref) : null;
                    const resolved = entry && typeof entry.deref === 'function' ? entry.deref() : entry;
                    return (resolved && resolved.isConnected !== false) ? resolved : null;
                }}
                return selector ? deepQuery(selector) : null;
            }};
            const isVisible = (el) => {{
                if (!el || !el.isConnected) return false;
                const r = el.getBoundingClientRect();
                if (!r.width || !r.height) return false;
                const st = getComputedStyle(el);
                return st.visibility !== 'hidden' && st.display !== 'none' && st.opacity !== '0';
            }};
            const allText = () => {{
                let out = (document.body && (document.body.innerText || document.body.textContent)) || '';
                const q = [document]; let sh = 0;
                while (q.length && sh < 128) {{
                    const sc = q.shift();
                    for (const n of sc.querySelectorAll('*')) {{
                        if (n.shadowRoot) {{ sh += 1; out += '\n' + (n.shadowRoot.textContent || ''); q.push(n.shadowRoot); }}
                    }}
                }}
                return out;
            }};
            if (condition === 'network_idle') {{
                let done = false, qTimer = null, obs = null;
                const finish = (found) => {{
                    if (done) return; done = true;
                    if (obs) obs.disconnect(); clearTimeout(qTimer); clearTimeout(hard);
                    resolve({{ found, condition, waited: Date.now() - start, readyState: document.readyState }});
                }};
                const arm = () => {{
                    clearTimeout(qTimer);
                    if (document.readyState === 'complete') qTimer = setTimeout(() => finish(true), 400);
                }};
                obs = new MutationObserver(() => arm());
                obs.observe(document.documentElement || document, {{ childList: true, subtree: true, attributes: true }});
                window.addEventListener('load', arm, {{ once: true }});
                const hard = setTimeout(() => finish(document.readyState === 'complete'), timeoutMs);
                arm();
                return;
            }}
            const check = () => {{
                if (condition === 'url_contains') return !!urlNeedle && location.href.includes(urlNeedle);
                if (condition === 'text_present') return !!textNeedle && allText().toLowerCase().includes(textNeedle.toLowerCase());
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
            let urlInt = null;
            const finish = (found) => {{
                if (done) return;
                done = true;
                if (observer) observer.disconnect();
                if (urlInt) clearInterval(urlInt);
                clearTimeout(timer);
                resolve({{ found, condition, waited: Date.now() - start }});
            }};
            observer = new MutationObserver(() => {{
                if (check()) finish(true);
            }});
            observer.observe(document.documentElement || document, {{
                childList: true, subtree: true, attributes: true, characterData: true,
            }});
            const q = [document]; let sh = 0;
            while (q.length && sh < 128) {{
                const sc = q.shift();
                for (const n of sc.querySelectorAll('*')) {{
                    if (n.shadowRoot) {{
                        sh += 1;
                        try {{ observer.observe(n.shadowRoot, {{ childList: true, subtree: true, attributes: true, characterData: true }}); }} catch (_) {{}}
                        q.push(n.shadowRoot);
                    }}
                }}
            }}
            if (condition === 'url_contains') {{
                urlInt = setInterval(() => {{ if (check()) finish(true); }}, 150);
            }}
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

    let finite_dim = |v: &Value, default: u32| -> f64 {
        v.as_f64()
            .filter(|n| n.is_finite() && *n > 0.0)
            .unwrap_or(f64::from(default))
            .max(1.0)
    };
    let (width, height) = if full_page {
        let cs = &metrics["cssContentSize"];
        (
            finite_dim(&cs["width"], DEFAULT_VIEWPORT_WIDTH),
            finite_dim(&cs["height"], DEFAULT_VIEWPORT_HEIGHT),
        )
    } else {
        let vp = &metrics["cssLayoutViewport"];
        (
            finite_dim(&vp["clientWidth"], DEFAULT_VIEWPORT_WIDTH),
            finite_dim(&vp["clientHeight"], DEFAULT_VIEWPORT_HEIGHT),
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

// ═══════════════════════════════════════════════════════
//  File Upload, Form Inspection, Atomic Batch, Dialogs & Site Capabilities
// ═══════════════════════════════════════════════════════

fn cmd_page_upload(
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

    // Fast path: direct local file paths via CDP `DOM.setFileInputFiles` (zero base64 bloat).
    let mut local_paths: Vec<String> = Vec::new();
    if let Some(p) = params
        .get("filePath")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        local_paths.push(p.to_owned());
    }
    if let Some(arr) = params.get("filePaths").and_then(Value::as_array) {
        for item in arr {
            if let Some(p) = item.as_str().filter(|s| !s.is_empty()) {
                local_paths.push(p.to_owned());
            }
        }
    }
    if !local_paths.is_empty() {
        let mut canonical_paths = Vec::with_capacity(local_paths.len());
        let mut file_meta = Vec::with_capacity(local_paths.len());
        for raw in &local_paths {
            let path = Path::new(raw);
            let meta = std::fs::metadata(path).map_err(|e| {
                precheck_error(
                    format!("Upload file '{}' cannot be read: {e}", path.display()),
                    "invalid_upload",
                    Some(handle.page_summary.clone()),
                )
            })?;
            if !meta.is_file() {
                return Err(precheck_error(
                    format!("Upload path '{}' is not a regular file", path.display()),
                    "invalid_upload",
                    Some(handle.page_summary),
                ));
            }
            let canon = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
            let name = canon
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("upload.bin")
                .to_owned();
            file_meta.push(json!({ "filename": name, "size": meta.len() }));
            canonical_paths.push(canon.to_string_lossy().into_owned());
        }

        let ref_json = serde_json::to_string(&ref_val).unwrap_or_else(|_| "null".to_owned());
        let sel_json = serde_json::to_string(&selector).unwrap_or_else(|_| "null".to_owned());
        let resolve_expr = format!(
            r#"(() => {{
                const ref = {ref_json};
                const selector = {sel_json};
                const deepQuery = (sel) => {{
                    if (!sel) return null;
                    try {{ const d = document.querySelector(sel); if (d) return d; }} catch (_) {{ return null; }}
                    const q = [document]; let sh = 0;
                    while (q.length && sh < 256) {{
                        const sc = q.shift();
                        for (const n of sc.querySelectorAll('*')) {{
                            if (n.shadowRoot) {{
                                sh += 1;
                                try {{ const h = n.shadowRoot.querySelector(sel); if (h) return h; }} catch (_) {{}}
                                q.push(n.shadowRoot);
                            }}
                        }}
                    }}
                    return null;
                }};
                let target = null;
                if (ref) {{
                    const reg = document[Symbol.for('tofu.pageRefRegistry')];
                    const entry = reg && reg.byRef ? reg.byRef.get(ref) : null;
                    const resolved = entry && typeof entry.deref === 'function' ? entry.deref() : entry;
                    if (resolved && resolved.isConnected !== false) target = resolved;
                }} else if (selector) {{
                    target = deepQuery(selector);
                }}
                if (!target) return null;
                if (target instanceof HTMLInputElement && target.type === 'file') return target;
                if (target.querySelector) {{
                    const inner = target.querySelector('input[type="file"]');
                    if (inner) return inner;
                }}
                if (target.tagName === 'LABEL' && target.control && target.control.type === 'file') return target.control;
                if (target.parentElement) {{
                    const sib = target.parentElement.querySelector('input[type="file"]');
                    if (sib) return sib;
                }}
                const scope = target.closest && target.closest('form,section,[data-automation-id],[class*="upload"],[class*="dropzone"]');
                if (scope) {{
                    const inputs = scope.querySelectorAll('input[type="file"]');
                    if (inputs.length === 1) return inputs[0];
                }}
                return null;
            }})()"#
        );
        let mut eval_params = json!({
            "expression": resolve_expr,
            "returnByValue": false,
            "awaitPromise": false,
        });
        if let Some(ctx_id) = handle.execution_context_id {
            eval_params["contextId"] = json!(ctx_id);
        }
        let eval_res = handle
            .client
            .call(
                Some(&handle.session_id),
                "Runtime.evaluate",
                eval_params,
                deadline,
                cancel,
            )
            .map_err(|e| cdp_err_to_command_err(e, false))?;
        let object_id = eval_res["result"]["objectId"]
            .as_str()
            .filter(|s| !s.is_empty());
        if let Some(oid) = object_id {
            let _ = handle.client.call(
                Some(&handle.session_id),
                "DOM.enable",
                json!({}),
                deadline,
                cancel,
            );
            handle
                .client
                .call(
                    Some(&handle.session_id),
                    "DOM.setFileInputFiles",
                    json!({
                        "files": canonical_paths,
                        "objectId": oid,
                    }),
                    deadline,
                    cancel,
                )
                .map_err(|e| cdp_err_to_command_err(e, true))?;
            let first = file_meta.first().cloned().unwrap_or_else(|| json!({}));
            return Ok(json!({
                "value": {
                    "uploaded": true,
                    "applied": true,
                    "count": file_meta.len(),
                    "method": "cdp_file_input",
                    "filename": first["filename"],
                    "size": first["size"],
                    "files": file_meta,
                },
                "page": handle.page_summary,
            }));
        }
        return Err(precheck_error(
            "Target is not a file input (and no associated <input type=\"file\"> was found)",
            "TARGET_NOT_EDITABLE",
            Some(handle.page_summary),
        ));
    }

    // Wire-compatible base64 upload path (`data` or `files`).
    let files_payload = if let Some(arr) = params.get("files").and_then(Value::as_array) {
        if arr.is_empty() {
            return Err(precheck_error(
                "Upload files array is empty",
                "invalid_upload",
                Some(handle.page_summary),
            ));
        }
        Value::Array(arr.clone())
    } else if let Some(data) = params.get("data").and_then(Value::as_str) {
        if data.is_empty() || data.len() > 28 * 1024 * 1024 {
            return Err(precheck_error(
                "Upload data is missing or exceeds the 20 MB decoded limit",
                "invalid_upload",
                Some(handle.page_summary),
            ));
        }
        json!([{
            "data": data,
            "filename": params.get("filename").and_then(Value::as_str).unwrap_or("upload.bin"),
            "mimeType": params.get("mimeType").and_then(Value::as_str).unwrap_or("application/octet-stream"),
        }])
    } else {
        return Err(precheck_error(
            "filePath, filePaths, files, or base64 data is required for page_upload",
            "invalid_upload",
            Some(handle.page_summary),
        ));
    };

    let ref_json = serde_json::to_string(&ref_val).unwrap_or_else(|_| "null".to_owned());
    let sel_json = serde_json::to_string(&selector).unwrap_or_else(|_| "null".to_owned());
    let files_json = serde_json::to_string(&files_payload).unwrap_or_else(|_| "[]".to_owned());
    let script = format!(
        r#"(() => {{
            const ref = {ref_json};
            const selector = {sel_json};
            const filesPayload = {files_json};
            const deepQuery = (sel) => {{
                if (!sel) return null;
                try {{ const d = document.querySelector(sel); if (d) return d; }} catch (_) {{ return null; }}
                const q = [document]; let sh = 0;
                while (q.length && sh < 256) {{
                    const sc = q.shift();
                    for (const n of sc.querySelectorAll('*')) {{
                        if (n.shadowRoot) {{
                            sh += 1;
                            try {{ const h = n.shadowRoot.querySelector(sel); if (h) return h; }} catch (_) {{}}
                            q.push(n.shadowRoot);
                        }}
                    }}
                }}
                return null;
            }};
            let target = null;
            if (ref) {{
                const reg = document[Symbol.for('tofu.pageRefRegistry')];
                const entry = reg && reg.byRef ? reg.byRef.get(ref) : null;
                const resolved = entry && typeof entry.deref === 'function' ? entry.deref() : entry;
                if (resolved && resolved.isConnected !== false) target = resolved;
            }} else if (selector) {{
                target = deepQuery(selector);
            }}
            if (!target) return {{ error: ref ? ('Element ref "' + ref + '" detached') : ('Element not found: ' + selector), targetCode: ref ? 'TARGET_DETACHED' : 'TARGET_NOT_FOUND' }};
            let input = (target instanceof HTMLInputElement && target.type === 'file') ? target : null;
            if (!input && target.querySelector) input = target.querySelector('input[type="file"]');
            if (!input && target.tagName === 'LABEL' && target.control && target.control.type === 'file') input = target.control;
            if (!input && target.parentElement) input = target.parentElement.querySelector('input[type="file"]');
            if (!input && target.closest) {{
                const scope = target.closest('form,section,[data-automation-id],[class*="upload"],[class*="dropzone"]');
                if (scope) {{
                    const all = scope.querySelectorAll('input[type="file"]');
                    if (all.length === 1) input = all[0];
                }}
            }}
            const transfer = new DataTransfer();
            const uploaded = [];
            for (const item of filesPayload) {{
                const bin = atob(String(item.data || ''));
                const bytes = new Uint8Array(bin.length);
                for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
                const fname = String(item.filename || 'upload.bin');
                const mime = String(item.mimeType || 'application/octet-stream');
                transfer.items.add(new File([bytes], fname, {{ type: mime }}));
                uploaded.push({{ filename: fname, size: bytes.length, type: mime }});
            }}
            const first = uploaded[0] || {{}};
            if (input) {{
                input.files = transfer.files;
                input.dispatchEvent(new Event('input', {{ bubbles: true }}));
                input.dispatchEvent(new Event('change', {{ bubbles: true }}));
                return {{ uploaded: true, method: 'file_input', filename: first.filename, size: first.size, type: first.type, files: uploaded }};
            }}
            for (const evType of ['dragenter', 'dragover', 'drop']) {{
                target.dispatchEvent(new DragEvent(evType, {{ bubbles: true, cancelable: true, dataTransfer: transfer }}));
            }}
            return {{ uploaded: true, method: 'dropzone_event', filename: first.filename, size: first.size, type: first.type, files: uploaded }};
        }})()"#
    );
    let reply = eval_in_handle(&handle, &script, false, deadline, cancel)
        .map_err(|e| cdp_err_to_command_err(e, true))?;
    let val = reply["result"]["value"].clone();
    if let Some(err) = val["error"].as_str() {
        return Err(precheck_error(
            err,
            val["targetCode"].as_str().unwrap_or("upload_failed"),
            Some(handle.page_summary),
        ));
    }
    Ok(json!({ "value": val, "page": handle.page_summary }))
}

fn cmd_form_inspect(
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
    let sel_json = serde_json::to_string(&selector).unwrap_or_else(|_| "null".to_owned());
    let script = format!(
        r#"(() => {{
            const scopeSelector = {sel_json};
            const REG_KEY = Symbol.for('tofu.pageRefRegistry');
            let registry = document[REG_KEY];
            if (!registry || !registry.byRef || !registry.byEl) {{
                registry = {{ byRef: new Map(), byEl: new WeakMap() }};
                try {{ document[REG_KEY] = registry; }} catch (_) {{}}
            }}
            let prefix = null, next = 1;
            const refFor = (el) => {{
                let ref = registry.byEl.get(el) || '';
                if (!ref) {{
                    prefix = prefix || ('f' + Date.now().toString(36) + '-' + Math.floor(Math.random() * 1e9).toString(36));
                    ref = prefix + '-' + (next++);
                }}
                registry.byEl.set(el, ref);
                registry.byRef.set(ref, typeof WeakRef === 'function' ? new WeakRef(el) : el);
                return ref;
            }};
            const isSensitive = (el) => {{
                const t = String(el.type || '').toLowerCase();
                if (t === 'password') return true;
                const ac = String(el.getAttribute('autocomplete') || '').toLowerCase();
                if (ac.includes('password') || ac.includes('cc-') || ac.includes('one-time-code')) return true;
                const nm = String(el.getAttribute('name') || el.id || '').toLowerCase();
                return /(password|passwd|secret|token|cvv|cvc|ssn|credit.?card)/.test(nm);
            }};
            const labelFor = (el, rootNode) => {{
                const lookup = (rootNode && typeof rootNode.getElementById === 'function') ? rootNode : document;
                const lb = (el.getAttribute('aria-labelledby') || '').match(/\S+/g) || [];
                const byId = lb.map(id => lookup.getElementById(id) || document.getElementById(id))
                    .filter(Boolean).map(n => n.innerText || n.textContent || '').join(' ').trim();
                const aria = String(el.getAttribute('aria-label') || '').trim();
                const native = Array.from(el.labels || [], l => l.innerText || '').join(' ').trim();
                const wrap = el.closest && el.closest('label');
                const wrapText = wrap ? String(wrap.innerText || '').trim() : '';
                const ph = String(el.getAttribute('placeholder') || '').trim();
                return (byId || aria || native || wrapText || ph || el.getAttribute('name') || el.id || '').replace(/\s+/g, ' ').trim().slice(0, 240);
            }};
            const FIELD_SEL = 'input:not([type="hidden"]),textarea,select,[contenteditable="true"],[contenteditable=""],[role="textbox"],[role="combobox"],[role="listbox"],[role="checkbox"],[role="radio"],[role="switch"],[role="spinbutton"],[role="slider"]';
            const SUBMIT_SEL = 'button[type="submit"],input[type="submit"],button:not([type])';
            const rootStart = scopeSelector ? (document.querySelector(scopeSelector) || document) : document;
            const fields = [], submits = [], iframes = [], seen = new Set();
            let shadows = 0;
            const walk = (rootNode, inShadow) => {{
                if (!rootNode || shadows > 256) return;
                let els = [];
                try {{ els = rootNode.querySelectorAll(FIELD_SEL); }} catch (_) {{}}
                for (const el of els) {{
                    if (seen.has(el) || fields.length >= 250) continue;
                    seen.add(el);
                    const tag = el.tagName.toLowerCase();
                    const type = String(el.getAttribute('type') || (tag === 'input' ? 'text' : '')).toLowerCase();
                    const isFile = tag === 'input' && type === 'file';
                    const rect = el.getBoundingClientRect();
                    const st = getComputedStyle(el);
                    const visible = rect.width > 0 && rect.height > 0 && st.display !== 'none' && st.visibility !== 'hidden';
                    if (!visible && !isFile && type !== 'radio' && type !== 'checkbox') continue;
                    const sensitive = isSensitive(el);
                    const entry = {{
                        ref: refFor(el), tag, type, role: el.getAttribute('role') || '',
                        name: el.getAttribute('name') || '', id: el.id || '',
                        label: labelFor(el, rootNode), placeholder: el.getAttribute('placeholder') || '',
                        required: !!(el.required || el.getAttribute('aria-required') === 'true'),
                        disabled: !!(el.disabled || el.getAttribute('aria-disabled') === 'true'),
                        readOnly: !!el.readOnly,
                        invalid: el.getAttribute('aria-invalid') === 'true' || !!(el.validity && !el.validity.valid && el.value),
                        visible, shadow: inShadow,
                    }};
                    if (entry.invalid && el.validationMessage) entry.validationMessage = String(el.validationMessage).slice(0, 160);
                    if (sensitive) entry.sensitive = true;
                    else if (tag === 'select') {{
                        entry.value = el.value || '';
                        entry.multiple = !!el.multiple;
                        entry.options = Array.from(el.options || []).slice(0, 40).map(o => ({{
                            value: o.value, text: String(o.text || '').trim().slice(0, 120), selected: !!o.selected,
                        }}));
                    }} else if (tag === 'input' && (type === 'checkbox' || type === 'radio')) {{
                        entry.checked = !!el.checked;
                        entry.value = el.value || '';
                    }} else if (el.getAttribute('aria-checked') != null) {{
                        entry.checked = el.getAttribute('aria-checked') === 'true';
                    }} else if (isFile) {{
                        entry.accept = el.getAttribute('accept') || '';
                        entry.multiple = !!el.multiple;
                    }} else if (el.isContentEditable) {{
                        entry.contentEditable = true;
                        entry.value = String(el.innerText || el.textContent || '').trim().slice(0, 240);
                    }} else {{
                        entry.value = String(el.value || '').slice(0, 240);
                    }}
                    fields.push(entry);
                }}
                try {{
                    for (const btn of rootNode.querySelectorAll(SUBMIT_SEL)) {{
                        if (submits.length >= 20) break;
                        const r = btn.getBoundingClientRect();
                        if (!r.width || !r.height) continue;
                        submits.push({{
                            ref: refFor(btn), tag: btn.tagName.toLowerCase(),
                            type: btn.getAttribute('type') || '',
                            text: String(btn.innerText || btn.value || btn.getAttribute('aria-label') || '').replace(/\s+/g, ' ').trim().slice(0, 120),
                            disabled: !!btn.disabled, shadow: inShadow,
                        }});
                    }}
                }} catch (_) {{}}
                try {{
                    for (const fr of rootNode.querySelectorAll('iframe')) {{
                        if (iframes.length >= 25) break;
                        const r = fr.getBoundingClientRect();
                        iframes.push({{ src: String(fr.getAttribute('src') || fr.src || '').slice(0, 400), name: fr.getAttribute('name') || '', title: fr.getAttribute('title') || '', visible: r.width > 0 && r.height > 0 }});
                    }}
                }} catch (_) {{}}
                try {{
                    for (const host of rootNode.querySelectorAll('*')) {{
                        if (host.shadowRoot && shadows < 256) {{ shadows += 1; walk(host.shadowRoot, true); }}
                    }}
                }} catch (_) {{}}
            }};
            walk(rootStart, false);
            return {{ url: location.href, title: document.title || '', fieldCount: fields.length, fields, submitButtons: submits, iframes, shadowRootCount: shadows }};
        }})()"#
    );
    let reply = eval_in_handle(&handle, &script, false, deadline, cancel)
        .map_err(|e| cdp_err_to_command_err(e, false))?;
    let val = reply["result"]["value"].clone();
    Ok(json!({ "value": val, "page": handle.page_summary }))
}

fn cmd_page_batch(
    owner: &Arc<OwnerHeadlessState>,
    params: &Value,
    deadline: Instant,
    cancel: &CancelSignal,
) -> Result<Value, CommandError> {
    let handle = resolve_tab(owner, params, true)?;
    let Some(steps) = params.get("steps").and_then(Value::as_array) else {
        return Err(precheck_error(
            "page_batch requires a 'steps' array of 1..40 actions",
            "invalid_batch_steps",
            Some(handle.page_summary),
        ));
    };
    if steps.is_empty() || steps.len() > 40 {
        return Err(precheck_error(
            "page_batch requires 1..40 steps",
            "invalid_batch_steps",
            Some(handle.page_summary),
        ));
    }
    let stop_on_error = params
        .get("stopOnError")
        .and_then(Value::as_bool)
        .unwrap_or(true);

    let mut base = serde_json::Map::new();
    base.insert("tabId".into(), json!(handle.tab_id));
    if let Some(fid) = params.get("frameId") {
        base.insert("frameId".into(), fid.clone());
    }
    if let Some(ed) = params.get("expectedDomain") {
        base.insert("expectedDomain".into(), ed.clone());
    }
    if let Some(doc) = params.get("expectedDocumentId") {
        base.insert("expectedDocumentId".into(), doc.clone());
    }

    let mut results = Vec::with_capacity(steps.len());
    let mut completed = 0usize;
    let mut failed_step: Option<Value> = None;

    for (idx, step) in steps.iter().enumerate() {
        if cancel.is_cancelled() {
            return Err(CommandError::Cancelled { entered: idx > 0 });
        }
        let op = step
            .get("action")
            .or_else(|| step.get("op"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let step_params = merge_batch_step_params(&base, step);
        let outcome = match op.as_str() {
            "fill" | "type" => cmd_page_fill(owner, "page_fill", &step_params, deadline, cancel),
            "select" => cmd_page_select(owner, &step_params, deadline, cancel),
            "check" => cmd_page_check(owner, &step_params, deadline, cancel),
            "click" => cmd_page_click(owner, &step_params, deadline, cancel),
            "hover" => cmd_hover_element(owner, &step_params, deadline, cancel),
            "press" => cmd_page_press(owner, &step_params, deadline, cancel),
            "scroll" => cmd_scroll_page(owner, &step_params, deadline, cancel),
            "wait" => cmd_wait_for_element(owner, &step_params, deadline, cancel),
            "upload" => cmd_page_upload(owner, &step_params, deadline, cancel),
            other => Err(precheck_error(
                format!("Unsupported batch step action: {other}"),
                "invalid_batch_action",
                None,
            )),
        };
        match outcome {
            Ok(out) => {
                let val = out.get("value").cloned().unwrap_or(out);
                let step_failed = val.get("error").is_some_and(Value::is_string)
                    || val.get("clicked") == Some(&Value::Bool(false))
                    || val.get("success") == Some(&Value::Bool(false))
                    || val.get("applied") == Some(&Value::Bool(false))
                    || val.get("selected") == Some(&Value::Bool(false))
                    || val.get("found") == Some(&Value::Bool(false));
                results.push(json!({
                    "index": idx,
                    "action": op,
                    "ok": !step_failed,
                    "result": val,
                }));
                if step_failed {
                    failed_step = Some(json!({
                        "index": idx,
                        "action": op,
                        "error": val["error"].as_str().unwrap_or("step returned failure"),
                    }));
                    if stop_on_error {
                        break;
                    }
                } else {
                    completed += 1;
                }
            }
            Err(err) => {
                let msg = format!("{err:?}");
                results.push(json!({
                    "index": idx,
                    "action": op,
                    "ok": false,
                    "error": msg,
                }));
                failed_step = Some(json!({
                    "index": idx,
                    "action": op,
                    "error": msg,
                }));
                if stop_on_error {
                    break;
                }
            }
        }
    }

    let mut response = json!({
        "ok": failed_step.is_none(),
        "total": steps.len(),
        "completed": completed,
        "failedStep": failed_step,
        "results": results,
    });
    let base_val = Value::Object(base.clone());
    if params.get("snapshotAfter").and_then(Value::as_bool) == Some(true) {
        let mut snap_params = base.clone();
        snap_params.insert("format".into(), json!("compact"));
        snap_params.insert(
            "scope".into(),
            json!(params
                .get("snapshotScope")
                .and_then(Value::as_str)
                .unwrap_or("viewport")),
        );
        if params.get("includeValues").and_then(Value::as_bool) == Some(true) {
            snap_params.insert("includeValues".into(), json!(true));
        }
        if let Ok(snap) = cmd_page_snapshot(
            owner,
            "page_snapshot",
            &Value::Object(snap_params),
            deadline,
            cancel,
        ) {
            response["snapshot"] = snap["value"].clone();
        }
    }
    if params.get("inspectFormAfter").and_then(Value::as_bool) == Some(true) {
        if let Ok(form) = cmd_form_inspect(owner, &base_val, deadline, cancel) {
            response["form"] = form["value"].clone();
        }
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
    Ok(json!({ "value": response, "page": page }))
}

fn cmd_page_dialog(
    owner: &Arc<OwnerHeadlessState>,
    params: &Value,
    deadline: Instant,
    cancel: &CancelSignal,
) -> Result<Value, CommandError> {
    let handle = resolve_tab(owner, params, true)?;
    let action = params
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("handle");
    let (active_dlg, last_dlg) = {
        let rt = owner.runtime.lock().unwrap_or_else(|e| e.into_inner());
        rt.tabs
            .get(&handle.tab_id)
            .map(|t| (t.active_dialog.clone(), t.last_dialog.clone()))
            .unwrap_or((None, None))
    };
    if action == "status" {
        return Ok(json!({
            "value": {
                "activeDialog": active_dlg,
                "lastDialog": last_dlg,
            },
            "page": handle.page_summary,
        }));
    }
    let accept = params
        .get("accept")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let mut cdp_params = json!({ "accept": accept });
    if let Some(pt) = params.get("promptText").and_then(Value::as_str) {
        cdp_params["promptText"] = json!(pt);
    }
    handle
        .client
        .call(
            Some(&handle.session_id),
            "Page.handleJavaScriptDialog",
            cdp_params,
            deadline,
            cancel,
        )
        .map_err(|e| cdp_err_to_command_err(e, true))?;
    Ok(json!({
        "value": {
            "handled": true,
            "accept": accept,
            "dialog": active_dlg.or(last_dlg),
        },
        "page": handle.page_summary,
    }))
}

fn cmd_site_capability(
    owner: &Arc<OwnerHeadlessState>,
    executable: &Path,
    params: &Value,
    deadline: Instant,
    cancel: &CancelSignal,
) -> Result<Value, CommandError> {
    let site = params
        .get("site")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let operation = params
        .get("operation")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    if site.is_empty() || operation.is_empty() {
        return Err(precheck_error(
            "site_capability requires both site and operation",
            "missing_site_or_operation",
            None,
        ));
    }
    let p = params.get("params").cloned().unwrap_or_else(|| json!({}));
    let explicit_url = p
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let enc = |s: &str| url::form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>();

    let (primary_url, v1_url, fallback_url, prefer_json, openreview_forum) = if let Some(u) =
        explicit_url
    {
        let prefer = u.contains("://api.") || u.contains("://api2.");
        (u.clone(), None, u, prefer, None)
    } else {
        match site.as_str() {
            "openreview" => {
                let forum = p
                    .get("forum")
                    .or_else(|| p.get("forumId"))
                    .or_else(|| p.get("forum_id"))
                    .or_else(|| p.get("id"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                let query = p
                    .get("query")
                    .or_else(|| p.get("q"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                let limit = p
                    .get("limit")
                    .and_then(Value::as_u64)
                    .unwrap_or(25)
                    .clamp(1, 100);
                let offset = p.get("offset").and_then(Value::as_u64).unwrap_or(0);
                match operation.as_str() {
                        "read_forum" | "list_reviews" if !forum.is_empty() => (
                            format!("https://api2.openreview.net/notes?forum={}&limit=100", enc(&forum)),
                            Some(format!("https://api.openreview.net/notes?forum={}&limit=100", enc(&forum))),
                            format!("https://openreview.net/forum?id={}", enc(&forum)),
                            true,
                            Some(forum),
                        ),
                        "search_notes" if !query.is_empty() => (
                            format!(
                                "https://api2.openreview.net/notes/search?query={}&limit={limit}&offset={offset}",
                                enc(&query)
                            ),
                            None,
                            format!("https://openreview.net/search?term={}", enc(&query)),
                            true,
                            None,
                        ),
                        "list_venue_submissions" => {
                            let venue = p
                                .get("venue")
                                .or_else(|| p.get("venueid"))
                                .or_else(|| p.get("invitation"))
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .trim();
                            if venue.is_empty() {
                                return Err(precheck_error(
                                    "openreview.list_venue_submissions requires 'venue'",
                                    "missing_site_params",
                                    None,
                                ));
                            }
                            (
                                format!(
                                    "https://api2.openreview.net/notes?content.venueid={}&limit={limit}&offset={offset}",
                                    enc(venue)
                                ),
                                None,
                                format!("https://openreview.net/group?id={}", enc(venue)),
                                true,
                                None,
                            )
                        }
                        "my_tasks" => (
                            "https://openreview.net/tasks".to_owned(),
                            None,
                            "https://openreview.net/tasks".to_owned(),
                            false,
                            None,
                        ),
                        _ => {
                            return Err(precheck_error(
                                format!("openreview.{operation} requires 'url', 'forum'/'id', 'query', or 'venue'"),
                                "missing_site_params",
                                None,
                            ));
                        }
                    }
            }
            "github" => {
                let owner_org = p
                    .get("owner")
                    .or_else(|| p.get("org"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                let repo = p.get("repo").and_then(Value::as_str).unwrap_or("").trim();
                let num = p
                    .get("number")
                    .map(|v| v.to_string().trim_matches('"').to_owned())
                    .unwrap_or_default();
                let q = p
                    .get("query")
                    .or_else(|| p.get("q"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                match operation.as_str() {
                    "read_issue"
                        if !owner_org.is_empty() && !repo.is_empty() && !num.is_empty() =>
                    {
                        (
                            format!(
                                "https://api.github.com/repos/{}/{}/issues/{}",
                                enc(owner_org),
                                enc(repo),
                                enc(&num)
                            ),
                            None,
                            format!(
                                "https://github.com/{}/{}/issues/{}",
                                enc(owner_org),
                                enc(repo),
                                enc(&num)
                            ),
                            true,
                            None,
                        )
                    }
                    "read_pr" if !owner_org.is_empty() && !repo.is_empty() && !num.is_empty() => (
                        format!(
                            "https://api.github.com/repos/{}/{}/pulls/{}",
                            enc(owner_org),
                            enc(repo),
                            enc(&num)
                        ),
                        None,
                        format!(
                            "https://github.com/{}/{}/pull/{}",
                            enc(owner_org),
                            enc(repo),
                            enc(&num)
                        ),
                        true,
                        None,
                    ),
                    "list_notifications" => (
                        "https://github.com/notifications".to_owned(),
                        None,
                        "https://github.com/notifications".to_owned(),
                        false,
                        None,
                    ),
                    "search_code" if !q.is_empty() => (
                        format!("https://github.com/search?q={}&type=code", enc(q)),
                        None,
                        format!("https://github.com/search?q={}&type=code", enc(q)),
                        false,
                        None,
                    ),
                    _ => {
                        return Err(precheck_error(
                            format!("github.{operation} missing required params"),
                            "missing_site_params",
                            None,
                        ));
                    }
                }
            }
            "arxiv" => {
                let id = p
                    .get("id")
                    .or_else(|| p.get("paperId"))
                    .or_else(|| p.get("arxivId"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                let cat = p
                    .get("category")
                    .and_then(Value::as_str)
                    .unwrap_or("cs.AI")
                    .trim();
                match operation.as_str() {
                    "read_abs" if !id.is_empty() => {
                        let u = format!("https://arxiv.org/abs/{}", enc(id));
                        (u.clone(), None, u, false, None)
                    }
                    "list_recent" => {
                        let u = format!("https://arxiv.org/list/{}/recent", enc(cat));
                        (u.clone(), None, u, false, None)
                    }
                    _ => {
                        return Err(precheck_error(
                            format!("arxiv.{operation} missing required params"),
                            "missing_site_params",
                            None,
                        ));
                    }
                }
            }
            _ => {
                return Err(precheck_error(
                        format!("site_capability {site}.{operation} requires explicit 'url' in headless mode"),
                        "missing_site_params",
                        None,
                    ));
            }
        }
    };

    // Execute via a temporary tab so browser cookies & origin apply cleanly.
    let target_url = if prefer_json {
        primary_url.clone()
    } else {
        fallback_url.clone()
    };
    let created = cmd_create_tab(
        owner,
        executable,
        &json!({ "url": target_url, "active": false, "waitForLoad": true }),
        deadline,
        cancel,
    )?;
    let tab_id = created["id"].as_u64().unwrap_or(0);
    let outcome = (|| -> Result<Value, CommandError> {
        let handle = resolve_tab(owner, &json!({ "tabId": tab_id }), true)?;
        if prefer_json {
            let mut urls = vec![primary_url.clone()];
            if let Some(v1) = v1_url.clone() {
                urls.push(v1);
            }
            let urls_json = serde_json::to_string(&urls).unwrap_or_else(|_| "[]".into());
            let forum_json =
                serde_json::to_string(&openreview_forum).unwrap_or_else(|_| "null".into());
            let op_json = serde_json::to_string(&operation).unwrap_or_else(|_| "\"\"".into());
            let site_json = serde_json::to_string(&site).unwrap_or_else(|_| "\"\"".into());
            let script = format!(
                r#"(async () => {{
                    const urls = {urls_json};
                    const forum = {forum_json};
                    const op = {op_json};
                    const site = {site_json};
                    for (let i = 0; i < urls.length; i++) {{
                        try {{
                            const resp = await fetch(urls[i], {{ credentials: 'include', headers: {{ Accept: 'application/json' }} }});
                            if (!resp.ok) continue;
                            const raw = await resp.json();
                            if (i === 0 && urls.length > 1 && Array.isArray(raw && raw.notes) && raw.notes.length === 0) continue;
                            let data = raw;
                            if (site === 'openreview' && Array.isArray(raw && raw.notes) && (op === 'read_forum' || op === 'list_reviews')) {{
                                const valOf = (v) => (v && typeof v === 'object' && Object.prototype.hasOwnProperty.call(v, 'value')) ? v.value : v;
                                const unwrap = (c) => {{ const o = {{}}; if (c && typeof c === 'object') for (const [k, v] of Object.entries(c)) o[k] = valOf(v); return o; }};
                                const notes = raw.notes;
                                const paperNote = notes.find(n => n.id === (forum || n.forum) || n.id === n.forum) || notes[0] || null;
                                const reviews = [], meta_reviews = [], rebuttals = [], comments = [];
                                for (const n of notes) {{
                                    if (paperNote && n.id === paperNote.id) continue;
                                    const inv = (Array.isArray(n.invitations) ? n.invitations.join(' ') : String(n.invitation || '')).toLowerCase();
                                    const row = {{ id: n.id, replyto: n.replyto, signatures: n.signatures || [], cdate: n.cdate, mdate: n.mdate, content: unwrap(n.content) }};
                                    if (inv.includes('meta_review') || inv.includes('decision')) meta_reviews.push(row);
                                    else if (inv.includes('official_review') || inv.includes('/review')) reviews.push(row);
                                    else if (inv.includes('rebuttal') || inv.includes('response')) rebuttals.push(row);
                                    else comments.push(row);
                                }}
                                const pc = paperNote ? unwrap(paperNote.content) : {{}};
                                const pdf_url = pc.pdf ? (String(pc.pdf).startsWith('http') ? pc.pdf : ('https://openreview.net' + pc.pdf)) : (forum ? ('https://openreview.net/pdf?id=' + encodeURIComponent(forum)) : '');
                                data = op === 'list_reviews'
                                    ? {{ forum, title: pc.title || '', pdf_url, review_count: reviews.length, reviews, meta_reviews }}
                                    : {{ forum, paper: paperNote ? {{ id: paperNote.id, signatures: paperNote.signatures || [], content: pc, pdf_url }} : null, total_notes: notes.length, reviews, meta_reviews, rebuttals, comments }};
                            }}
                            return {{ ok: true, transport: 'json_api', url: resp.url || urls[i], data }};
                        }} catch (_) {{}}
                    }}
                    return {{ ok: false }};
                }})()"#
            );
            if let Ok(reply) = eval_in_handle(&handle, &script, true, deadline, cancel) {
                let v = &reply["result"]["value"];
                if v["ok"] == true {
                    return Ok(json!({
                        "ok": true,
                        "site": site,
                        "operation": operation,
                        "transport": "json_api",
                        "url": v["url"],
                        "data": v["data"],
                        "observation": { "site": site, "operation": operation, "url": v["url"], "transport": "json_api", "ok": true },
                    }));
                }
            }
            // Fallback to rendered web page if JSON API failed.
            if fallback_url != target_url {
                let _ = cmd_navigate(
                    owner,
                    executable,
                    &json!({ "tabId": tab_id, "url": fallback_url }),
                    deadline,
                    cancel,
                );
            }
        }
        let read = cmd_read_tab(
            owner,
            &json!({ "tabId": tab_id, "maxChars": 40_000 }),
            deadline,
            cancel,
        )?;
        let observed_url = read["url"].as_str().unwrap_or(&fallback_url).to_owned();
        Ok(json!({
            "ok": true,
            "site": site,
            "operation": operation,
            "transport": "browser_fetch",
            "url": observed_url,
            "title": read["title"],
            "text": read["text"],
            "observation": { "site": site, "operation": operation, "url": observed_url, "transport": "browser_fetch", "ok": true },
        }))
    })();
    let _ = cmd_close_tab(
        owner,
        &json!({ "tabId": tab_id }),
        Instant::now() + Duration::from_secs(5),
        &CancelSignal::new(),
    );
    outcome
}

fn checked_history_target_index(current_index: i64, delta: isize, len: usize) -> Option<usize> {
    let target = current_index.checked_add(delta as i64)?;
    let idx = usize::try_from(target).ok()?;
    (idx < len).then_some(idx)
}

const BATCH_AUTHORITY_FIELDS: &[&str] =
    &["tabId", "frameId", "expectedDomain", "expectedDocumentId"];

fn merge_batch_step_params(base: &serde_json::Map<String, Value>, step: &Value) -> Value {
    let mut merged = serde_json::Map::new();
    if let Some(obj) = step.as_object() {
        for (k, v) in obj {
            if !BATCH_AUTHORITY_FIELDS.contains(&k.as_str()) {
                merged.insert(k.clone(), v.clone());
            }
        }
    }
    for (k, v) in base {
        merged.insert(k.clone(), v.clone());
    }
    Value::Object(merged)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_batch_step_cannot_override_outer_authority_fields() {
        let mut base = serde_json::Map::new();
        base.insert("tabId".into(), json!(42));
        base.insert("expectedDomain".into(), json!("allowed.example"));
        base.insert("expectedDocumentId".into(), json!("doc-1"));

        let step = json!({
            "action": "click",
            "selector": "#submit",
            "tabId": 999,
            "frameId": 7,
            "expectedDomain": "evil.example",
            "expectedDocumentId": "doc-evil"
        });
        let merged = merge_batch_step_params(&base, &step);
        assert_eq!(merged["tabId"], json!(42));
        assert_eq!(merged["expectedDomain"], json!("allowed.example"));
        assert_eq!(merged["expectedDocumentId"], json!("doc-1"));
        assert!(merged.get("frameId").is_none());
        assert_eq!(merged["selector"], json!("#submit"));

        // When outer sets frameId, inner cannot overwrite it either.
        base.insert("frameId".into(), json!(3));
        let merged_frame = merge_batch_step_params(&base, &step);
        assert_eq!(merged_frame["frameId"], json!(3));
    }

    #[test]
    fn parse_key_chord_handles_literal_plus_and_modifiers() {
        assert_eq!(parse_key_chord("+"), Some((0, "+")));
        assert_eq!(parse_key_chord("Ctrl++"), Some((2, "+")));
        assert_eq!(parse_key_chord("Ctrl+Shift++"), Some((10, "+")));
        assert_eq!(parse_key_chord("Ctrl + +"), Some((2, "+")));
        assert_eq!(parse_key_chord("Ctrl+a"), Some((2, "a")));
        assert_eq!(parse_key_chord("Alt+Meta+Enter"), Some((5, "Enter")));
        assert_eq!(parse_key_chord(" "), Some((0, " ")));
        assert_eq!(parse_key_chord(""), None);
        assert_eq!(parse_key_chord("   "), None);
    }

    #[test]
    fn checked_history_target_index_avoids_overflow() {
        assert_eq!(checked_history_target_index(1, -1, 3), Some(0));
        assert_eq!(checked_history_target_index(0, -1, 3), None);
        assert_eq!(checked_history_target_index(2, 1, 3), None);
        assert_eq!(checked_history_target_index(i64::MAX, 1, 10), None);
        assert_eq!(checked_history_target_index(i64::MIN, -1, 10), None);
    }
}
