//! Browser tools execute against the live browser owner, with engine-owned
//! cancellation and exact owner, device, tab and Chrome document targeting.
use std::collections::BTreeSet;
use std::io::Write as _;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tofu_browser::access::{
    browser_tool_requires_write, check_site_scope, devtools_source_url, plan_tool_access_precheck,
};
use tofu_browser::bridge::{
    BridgePort, BrowserBridge, CommandAccess, CommandError, Device, ExtensionCommandError,
    ExtensionErrorPhase,
};
use tofu_browser::content::observed_url_str_with_policy;
use tofu_browser::dispatch::normalize_browser_args;
use tofu_browser::generated_command_timeouts::{bridge_wait_timeout, BRIDGE_POLL_WAIT_MS};
use tofu_browser::network_evidence::{redact_json, redact_text, redact_url_str};
use tofu_browser::pdf_print::{managed_chromium, pdf_print};
use tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;
use tofu_core_utils::json_store::{
    read_regular_nofollow_to_string_bounded, write_private_bytes_atomic,
};
use tofu_storage_client::StorageV2Client;

use super::super::{
    cancel::CancelToken,
    types::{MessageImage, ToolRun},
};
use super::fs_ops::resolve_confined_path;
use super::web::{self, WebToolConfig};

#[derive(Clone)]
pub struct BrowserTools {
    pub bridge: Arc<BrowserBridge>,
    pub preferred_device: Option<String>,
}

/// Last-resort page reader for sources that block the public HTTP reader.
/// Implementations must use the same owner, read grants and cancellation
/// boundary as the browser tools.
pub trait BrowserPageReader: Send + Sync {
    fn read_page(&self, owner: u64, url: &str, cancel: &CancelToken) -> Result<String, String>;
}

/// Paired-extension implementation: open the URL in an automation tab, read
/// its visible text, and close that tab. Navigation, read grants and redaction
/// stay in [`BrowserTools`].
pub struct ExtensionBrowserReader {
    tools: BrowserTools,
}

impl ExtensionBrowserReader {
    pub fn new(tools: BrowserTools) -> Self {
        Self { tools }
    }
}

impl BrowserPageReader for ExtensionBrowserReader {
    fn read_page(&self, owner: u64, url: &str, cancel: &CancelToken) -> Result<String, String> {
        let navigate = self
            .tools
            .run(owner, "browser_navigate", &json!({"url": url}), cancel);
        let value = browser_json(navigate)?;
        let tab_id = tab_id(&value)
            .ok_or_else(|| "browser navigation did not return a tab id".to_string())?;
        let read = self.tools.run(
            owner,
            "browser_get_text",
            &json!({"tab_id": tab_id}),
            cancel,
        );
        let value = browser_json(read)?;
        let text = value["text"].as_str().unwrap_or_default().to_string();
        let _ = self.tools.run(
            owner,
            "browser_close_tab",
            &json!({"tab_id": tab_id}),
            cancel,
        );
        if text.trim().is_empty() {
            Err("browser returned no text".into())
        } else {
            Ok(text)
        }
    }
}

fn tab_id(value: &Value) -> Option<u64> {
    value["tabId"]
        .as_u64()
        .or_else(|| value["tab_id"].as_u64())
        .or_else(|| value["id"].as_u64())
        .or_else(|| {
            ["tab", "result", "value"]
                .iter()
                .find_map(|key| value.get(*key).and_then(tab_id))
        })
}

fn browser_json(run: ToolRun) -> Result<Value, String> {
    match run {
        ToolRun::Finished {
            output,
            is_error: false,
        } => serde_json::from_str(&output).map_err(|_| "invalid browser result".to_string()),
        ToolRun::Finished {
            output,
            is_error: true,
        } => Err(output),
        ToolRun::RefusedBeforeEntry { reason } => Err(reason),
        ToolRun::Cancelled { .. } => Err("cancelled".into()),
        ToolRun::LostAfterEntry { detail } => Err(detail),
        ToolRun::Raised { detail, .. } => Err(detail),
    }
}

const STATIC_BROWSER_SPECS_JSON: &str = include_str!("browser_specifications.json");

pub(crate) fn specifications() -> Vec<(&'static str, Value)> {
    static SPECS: std::sync::OnceLock<Vec<(String, Value)>> = std::sync::OnceLock::new();
    SPECS
        .get_or_init(|| {
            let entries: Vec<Value> = serde_json::from_str(STATIC_BROWSER_SPECS_JSON)
                .expect("valid static browser_specifications.json");
            entries
                .into_iter()
                .map(|spec| {
                    let name = spec["function"]["name"]
                        .as_str()
                        .expect("browser tool spec must declare function.name")
                        .to_owned();
                    (name, spec)
                })
                .collect()
        })
        .iter()
        .map(|(name, spec)| (name.as_str(), spec.clone()))
        .collect()
}

const DEVTOOLS_ACTIONS: &[&str] = &[
    "console_read",
    "console_clear",
    "network_requests",
    "network_clear",
    "context_list",
    "evaluate",
    "inspect",
    "debug_start",
    "debug_state",
    "debug_stop",
    "breakpoint_set",
    "breakpoint_remove",
    "pause",
    "resume",
    "step_over",
    "step_into",
    "step_out",
    "frame_evaluate",
    "script_source",
];

fn redact_cookie_entry(entry: &Value) -> Value {
    let Some(obj) = entry.as_object() else {
        return Value::Null;
    };
    let mut out = Map::new();
    for key in [
        "name",
        "domain",
        "path",
        "secure",
        "httpOnly",
        "sameSite",
        "session",
        "hostOnly",
        "expirationDate",
        "storeId",
    ] {
        if let Some(v) = obj.get(key) {
            out.insert(key.to_owned(), v.clone());
        }
    }
    out.insert("value_redacted".into(), Value::Bool(true));
    Value::Object(out)
}

fn collect_close_tab_ids(args: &Value) -> Result<Vec<u64>, CommandError> {
    let mut ids = Vec::new();
    let mut seen = BTreeSet::new();
    if let Some(single) = id(&args["tab_id"])? {
        if seen.insert(single) {
            ids.push(single);
        }
    }
    if let Some(arr) = args.get("tab_ids").filter(|v| !v.is_null()) {
        let Some(items) = arr.as_array() else {
            return Err(refusal(
                "tab_ids must be an array of positive Chrome tab IDs.",
            ));
        };
        for item in items {
            let tid = id(item)?
                .ok_or_else(|| refusal("tab_ids entries must be positive Chrome tab IDs."))?;
            if seen.insert(tid) {
                ids.push(tid);
            }
        }
    }
    Ok(ids)
}

fn site_catalog() -> Vec<Value> {
    vec![
        json!({
            "site": "github",
            "domains": ["github.com", "api.github.com"],
            "origin": "https://github.com",
            "operations": ["read_issue", "read_pr", "list_notifications", "search_code"],
        }),
        json!({
            "site": "arxiv",
            "domains": ["arxiv.org", "export.arxiv.org"],
            "origin": "https://arxiv.org",
            "operations": ["read_abs", "list_recent"],
        }),
        json!({
            "site": "openreview",
            "domains": ["openreview.net", "api2.openreview.net", "api.openreview.net"],
            "origin": "https://openreview.net",
            "operations": ["read_forum", "list_reviews", "search_notes", "list_venue_submissions", "my_tasks"],
        }),
        json!({
            "site": "linear",
            "domains": ["linear.app"],
            "origin": "https://linear.app",
            "operations": ["read_issue", "list_issues"],
        }),
        json!({
            "site": "notion",
            "domains": ["notion.so", "www.notion.so"],
            "origin": "https://www.notion.so",
            "operations": ["read_page", "search_pages"],
        }),
        json!({
            "site": "jira",
            "domains": ["atlassian.net"],
            "origin": "https://atlassian.net",
            "operations": ["read_issue", "search_issues"],
        }),
    ]
}

fn find_site_spec(site: &str) -> Option<Value> {
    let needle = site.trim().to_ascii_lowercase();
    site_catalog()
        .into_iter()
        .find(|s| s["site"].as_str() == Some(needle.as_str()))
}

fn now_unix_ms_i64() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Server-side `browser_preview_page` rendered in isolated headless Chromium via `tofu_browser::pdf_print`.
/// Does NOT require a paired user browser extension.
pub(crate) fn run_browser_preview_page(
    workspace: &Path,
    web_config: &WebToolConfig,
    args: &Value,
    cancel: &CancelToken,
    mut stage_image: impl FnMut(String, MessageImage),
) -> ToolRun {
    let refuse = |reason: String| ToolRun::RefusedBeforeEntry { reason };
    let path_arg = args
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let url_arg = args
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if path_arg.is_some() == url_arg.is_some() {
        return refuse(
            "browser_preview_page requires exactly one of 'path' (project-relative .html) or 'url' (HTTP(S)).".into(),
        );
    }
    let width = args
        .get("width")
        .and_then(Value::as_u64)
        .unwrap_or(1280)
        .clamp(320, 3840) as u32;
    let height = args
        .get("height")
        .and_then(Value::as_u64)
        .unwrap_or(800)
        .clamp(240, 2160) as u32;
    let full_page = args
        .get("full_page")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let (source_label, html) = if let Some(rel) = path_arg {
        let resolved = match resolve_confined_path(workspace, rel) {
            Ok(p) => p,
            Err(err) => return refuse(err),
        };
        let ext = resolved
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if !matches!(ext.as_str(), "html" | "htm") {
            return refuse(
                "browser_preview_page 'path' must point to a .html or .htm file.".into(),
            );
        }
        match read_regular_nofollow_to_string_bounded(&resolved, MAX_FRAME_BODY_BYTES) {
            Ok(text) => (resolved.to_string_lossy().into_owned(), text),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return ToolRun::Finished {
                    output: format!(
                        "browser_preview_page file not found: {}",
                        resolved.display()
                    ),
                    is_error: true,
                };
            }
            Err(err) => {
                return ToolRun::Finished {
                    output: format!("failed reading {}: {err}", resolved.display()),
                    is_error: true,
                };
            }
        }
    } else if let Some(raw_url) = url_arg {
        let valid_url = match http_url(&Value::String(raw_url.to_owned())) {
            Ok(u) => u.to_owned(),
            Err(CommandError::Refused(r)) => return refuse(r),
            Err(_) => return refuse("Invalid HTTP(S) URL.".into()),
        };
        if let Some(settings_path) = web_config.fetch_quality_settings.as_ref() {
            if let Ok(src) =
                read_regular_nofollow_to_string_bounded(settings_path, MAX_FRAME_BODY_BYTES)
            {
                if let Ok(parsed) = tofu_search_native::json_lite::parse(&src) {
                    let skips = tofu_search_native::host_search::saved_fetch_skip_domains(
                        parsed.get("search"),
                    );
                    if let Some(rule) = tofu_search_native::safety::blocked_url(&valid_url, &skips)
                    {
                        return refuse(format!(
                            "browser_preview_page refused URL matching blocked source rule '{rule}'"
                        ));
                    }
                }
            }
        }
        let mut buf = Vec::new();
        let mut cursor = std::io::Cursor::new(&mut buf);
        match web::download_to(web_config, &valid_url, &mut cursor, cancel) {
            Ok(_) => (
                redact_url_str(&valid_url),
                String::from_utf8_lossy(&buf).into_owned(),
            ),
            Err(web::HttpFetchError::Cancelled) => return ToolRun::Cancelled { entered: true },
            Err(err) => {
                return ToolRun::Finished {
                    output: format!("browser_preview_page failed fetching {valid_url}: {err}"),
                    is_error: true,
                }
            }
        }
    } else {
        return refuse(
            "browser_preview_page requires exactly one of 'path' (project-relative .html) or 'url' (HTTP(S)).".into(),
        );
    };

    if cancel.is_cancelled() {
        return ToolRun::Cancelled { entered: false };
    }
    let Some(chromium) = managed_chromium(workspace) else {
        return ToolRun::Finished {
            output: json!({
                "ok": false,
                "error_code": "headless_browser_unavailable",
                "error": "No Chromium or Chrome binary was found on the server; install Chromium or set PLAYWRIGHT_BROWSERS_PATH.",
                "source": source_label,
                "width": width,
                "height": height,
            })
            .to_string(),
            is_error: true,
        };
    };

    let (printer, cancel_handle) = pdf_print();
    let _guard = cancel.on_cancel(move || drop(cancel_handle));
    match printer.capture_slide(&chromium, html, width, height) {
        Ok(capture) => {
            let data_url = format!("data:image/png;base64,{}", capture.png_base64);
            let (visually_staged, bytes) = if let Some((img, _mime, len)) =
                super::media_inspect::decode_data_url_image(&data_url, "png")
            {
                stage_image(
                    format!("browser_preview_page({source_label}) {width}x{height}"),
                    img,
                );
                (true, len)
            } else {
                (false, 0)
            };
            ToolRun::Finished {
                output: json!({
                    "ok": true,
                    "source": source_label,
                    "width": width,
                    "height": height,
                    "full_page": full_page,
                    "bytes": bytes,
                    "visually_staged": visually_staged,
                    "links": capture.links,
                    "console": [],
                    "uncaught_errors": [],
                    "failed_requests": [],
                })
                .to_string(),
                is_error: false,
            }
        }
        Err(_) if cancel.is_cancelled() => ToolRun::Cancelled { entered: true },
        Err(err) => ToolRun::Finished {
            output: format!("browser_preview_page headless render failed: {err}"),
            is_error: true,
        },
    }
}

/// Native site capability discovery, inspection, and execution (`browser_site`) backed by
/// `tofu_browser::access`, `browser.site_observation.*` storage, and the paired `BrowserBridge`.
pub(crate) fn run_browser_site(
    owner: u64,
    browser: Option<&BrowserTools>,
    storage: Option<&Arc<StorageV2Client>>,
    args: &Value,
    cancel: &CancelToken,
) -> ToolRun {
    let refuse = |reason: String| ToolRun::RefusedBeforeEntry { reason };
    if let Err(err) =
        plan_tool_access_precheck("browser_site", Some(args), &owner.to_string(), "", "")
    {
        return refuse(err.0.message);
    }
    let site_opt = args
        .get("site")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let op_opt = args
        .get("operation")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let Some(site_name) = site_opt else {
        if op_opt.is_some() {
            return refuse("browser_site requires 'site' when 'operation' is specified.".into());
        }
        return ToolRun::Finished {
            output: json!({
                "ok": true,
                "mode": "discover",
                "connected": browser.is_some(),
                "sites": site_catalog(),
            })
            .to_string(),
            is_error: false,
        };
    };

    if site_name.chars().count() > 64 {
        return refuse("browser_site 'site' exceeds 64 characters.".into());
    }
    let Some(spec) = find_site_spec(site_name) else {
        let catalog = site_catalog();
        let available: Vec<&str> = catalog.iter().filter_map(|s| s["site"].as_str()).collect();
        return ToolRun::Finished {
            output: format!(
                "unknown browser_site '{site_name}'; available sites: {}",
                available.join(", ")
            ),
            is_error: true,
        };
    };

    let origin = spec["origin"].as_str().unwrap_or("");
    let domains: Vec<String> = spec["domains"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();

    let Some(operation) = op_opt else {
        let mut observations = Map::new();
        if let Some(client) = storage {
            if let Some(ops) = spec["operations"].as_array() {
                let now_ms = now_unix_ms_i64();
                for op in ops.iter().filter_map(Value::as_str) {
                    let q = json!({
                        "owner_user_id": owner,
                        "origin": origin,
                        "route_family": format!("/{site_name}"),
                        "operation": op,
                        "now_ms": now_ms,
                    });
                    if let Ok(obs) =
                        client.query("browser.site_observation.get", q.as_object(), None, None)
                    {
                        if !obs.is_null() {
                            observations.insert(op.to_owned(), obs);
                        }
                    }
                }
            }
        }
        return ToolRun::Finished {
            output: json!({
                "ok": true,
                "mode": "inspect",
                "connected": browser.is_some(),
                "site": spec,
                "observations": Value::Object(observations),
            })
            .to_string(),
            is_error: false,
        };
    };

    if operation.chars().count() > 64 {
        return refuse("browser_site 'operation' exceeds 64 characters.".into());
    }
    let allowed_ops: Vec<&str> = spec["operations"]
        .as_array()
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    if !allowed_ops.contains(&operation) {
        return ToolRun::Finished {
            output: format!(
                "unsupported operation '{operation}' for site '{site_name}'; allowed: {}",
                allowed_ops.join(", ")
            ),
            is_error: true,
        };
    }

    let params_val = args.get("params").cloned().unwrap_or_else(|| json!({}));
    if !params_val.is_object() {
        return refuse("browser_site 'params' must be an object.".into());
    }
    if let Some(target_url) = params_val.get("url").and_then(Value::as_str) {
        if let Err(err) = check_site_scope(target_url, &domains, site_name, origin, false) {
            return refuse(format!("{}: {}", err.error_type, err.message));
        }
    }

    let Some(bt) = browser else {
        return refuse(format!(
            "browser_disconnected: browser_site({site_name}.{operation}) requires a connected paired browser extension."
        ));
    };

    let normalized_params = match normalize_browser_args(&params_val) {
        Ok(v) => v,
        Err(err) => return refuse(err.0.message),
    };
    let explicit_device = args.get("client_id").and_then(Value::as_str);
    let device = match bt
        .bridge
        .select_device(owner, bt.preferred_device.as_deref().or(explicit_device))
    {
        Ok(d) => d,
        Err(CommandError::Refused(r)) => return refuse(r),
        Err(err) => return refuse(format!("browser device unavailable: {err:?}")),
    };
    if !bt.bridge.read_allowed(owner, origin) {
        return refuse(format!(
            "access_denied: browser read access is denied for site origin '{origin}'."
        ));
    }

    let wire_params = json!({
        "site": site_name,
        "operation": operation,
        "params": normalized_params,
    });
    let access = CommandAccess {
        read_urls: vec![origin.to_owned()],
        write_url: None,
    };
    match bt.command(
        &device,
        "site_capability",
        "read",
        wire_params,
        access,
        cancel,
    ) {
        Ok(result) => {
            if let (Some(client), Some(obs)) =
                (storage, result.get("observation").filter(|v| v.is_object()))
            {
                let rec_payload = json!({
                    "owner_user_id": owner,
                    "origin": origin,
                    "route_family": format!("/{site_name}"),
                    "operation": operation,
                    "now_ms": now_unix_ms_i64(),
                    "observation": obs,
                });
                let _ = client.command(
                    "browser.site_observation.record",
                    rec_payload.as_object(),
                    None,
                    None,
                );
            }
            ToolRun::Finished {
                output: redact_json(&result, 60_000).to_string(),
                is_error: false,
            }
        }
        Err(CommandError::Refused(reason)) => ToolRun::RefusedBeforeEntry { reason },
        Err(CommandError::Cancelled { entered }) => ToolRun::Cancelled { entered },
        Err(CommandError::Lost(detail)) => ToolRun::LostAfterEntry { detail },
        Err(CommandError::RejectedResult(output)) => ToolRun::Finished {
            output,
            is_error: true,
        },
        Err(CommandError::Extension(ext_err)) => ToolRun::Finished {
            output: format_extension_error_json("browser_site", &ext_err),
            is_error: true,
        },
    }
}

/// Upload one or more workspace-confined files into a page file input / dropzone (`browser_upload`).
pub(crate) fn run_browser_upload(
    workspace: &Path,
    owner: u64,
    browser: Option<&BrowserTools>,
    args: &Value,
    cancel: &CancelToken,
) -> ToolRun {
    let refuse = |reason: String| ToolRun::RefusedBeforeEntry { reason };
    let Some(bt) = browser else {
        return refuse(
            "browser_disconnected: browser_upload requires a connected browser extension or headless browser."
                .into(),
        );
    };
    let ref_val = args
        .get("ref")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let selector = args
        .get("selector")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if ref_val.is_none() && selector.is_none() {
        return refuse("browser_upload requires 'ref' or 'selector'.".into());
    }

    let mut rel_paths: Vec<String> = Vec::new();
    if let Some(p) = args
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        rel_paths.push(p.to_owned());
    }
    if let Some(arr) = args.get("paths").and_then(Value::as_array) {
        for item in arr {
            if let Some(p) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                rel_paths.push(p.to_owned());
            }
        }
    }
    if rel_paths.is_empty() {
        return refuse("browser_upload requires 'path' or non-empty 'paths'.".into());
    }

    let mut resolved_files = Vec::with_capacity(rel_paths.len());
    let mut total_bytes: u64 = 0;
    const MAX_UPLOAD_BYTES: u64 = 20 * 1024 * 1024;
    for rel in &rel_paths {
        let resolved = match resolve_confined_path(workspace, rel) {
            Ok(p) => p,
            Err(err) => return refuse(err),
        };
        let meta = match std::fs::metadata(&resolved) {
            Ok(m) if m.is_file() => m,
            Ok(_) => {
                return refuse(format!(
                    "browser_upload target '{}' is not a regular file.",
                    resolved.display()
                ))
            }
            Err(err) => {
                return ToolRun::Finished {
                    output: format!("browser_upload cannot read '{}': {err}", resolved.display()),
                    is_error: true,
                }
            }
        };
        total_bytes = total_bytes.saturating_add(meta.len());
        if total_bytes > MAX_UPLOAD_BYTES {
            return refuse("browser_upload total size exceeds the 20 MB upload limit.".into());
        }
        resolved_files.push(resolved);
    }

    let explicit_device = args.get("client_id").and_then(Value::as_str);
    let device = match bt
        .bridge
        .select_device(owner, bt.preferred_device.as_deref().or(explicit_device))
    {
        Ok(d) => d,
        Err(CommandError::Refused(r)) => return refuse(r),
        Err(err) => return refuse(format!("browser device unavailable: {err:?}")),
    };
    let tab_id = match bt.resolve_target_tab(&device, &args["tab_id"], cancel) {
        Ok(tid) => tid,
        Err(CommandError::Refused(r)) => return refuse(r),
        Err(CommandError::Cancelled { entered }) => return ToolRun::Cancelled { entered },
        Err(err) => return refuse(format!("unable to select target tab: {err:?}")),
    };
    let frame = match args
        .get("frame_id")
        .map_or(Some(0), Value::as_i64)
        .filter(|f| *f >= 0)
    {
        Some(f) => f,
        None => return refuse("Invalid frame_id.".into()),
    };
    let state = match bt.command(
        &device,
        "page_state",
        "frame_authority",
        json!({"tabId": tab_id, "frameId": frame}),
        CommandAccess::default(),
        cancel,
    ) {
        Ok(s) => s,
        Err(CommandError::Refused(r)) => return refuse(r),
        Err(CommandError::Cancelled { entered }) => return ToolRun::Cancelled { entered },
        Err(err) => return refuse(format!("unable to inspect tab state: {err:?}")),
    };
    let frame_state = match tofu_browser::page::validate_frame_state(&state, frame) {
        Ok(fs) => fs,
        Err(_) => return refuse("Cannot verify the target frame document.".into()),
    };
    let (Ok(parent_url), Ok(frame_url)) = (http_url(&state["url"]), http_url(&frame_state["url"]))
    else {
        return refuse("Current tab has no HTTP(S) URL.".into());
    };

    let mut params = Map::new();
    params.insert("tabId".into(), json!(tab_id));
    params.insert("frameId".into(), json!(frame));
    params.insert(
        "expectedDocumentId".into(),
        frame_state["documentId"].clone(),
    );
    if let Some(r) = ref_val {
        params.insert("ref".into(), json!(r));
    }
    if let Some(s) = selector {
        params.insert("selector".into(), json!(s));
    }
    if device.is_headless() {
        // Headless CDP fast path: pass canonical local paths directly to DOM.setFileInputFiles.
        let paths: Vec<Value> = resolved_files
            .iter()
            .map(|p| json!(p.to_string_lossy()))
            .collect();
        params.insert("filePaths".into(), Value::Array(paths));
    } else {
        let mut encoded = Vec::with_capacity(resolved_files.len());
        for p in &resolved_files {
            let bytes = match std::fs::read(p) {
                Ok(b) => b,
                Err(err) => {
                    return ToolRun::Finished {
                        output: format!("failed reading upload file '{}': {err}", p.display()),
                        is_error: true,
                    }
                }
            };
            let filename = p
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("upload.bin");
            let mime = match p
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase()
                .as_str()
            {
                "pdf" => "application/pdf",
                "png" => "image/png",
                "jpg" | "jpeg" => "image/jpeg",
                "webp" => "image/webp",
                "zip" => "application/zip",
                "txt" | "md" => "text/plain",
                "json" => "application/json",
                "csv" => "text/csv",
                "doc" => "application/msword",
                "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
                _ => "application/octet-stream",
            };
            encoded.push(json!({
                "filename": filename,
                "mimeType": mime,
                "data": base64::engine::general_purpose::STANDARD.encode(&bytes),
            }));
        }
        params.insert("files".into(), Value::Array(encoded));
    }

    let access = CommandAccess {
        read_urls: vec![parent_url.to_owned(), frame_url.to_owned()],
        write_url: Some(frame_url.to_owned()),
    };
    match bt.command(
        &device,
        "page_upload",
        "upload",
        Value::Object(params),
        access,
        cancel,
    ) {
        Ok(res) => ToolRun::Finished {
            output: redact_json(&res, 8_000).to_string(),
            is_error: false,
        },
        Err(CommandError::Refused(reason)) => ToolRun::RefusedBeforeEntry { reason },
        Err(CommandError::Cancelled { entered }) => ToolRun::Cancelled { entered },
        Err(CommandError::Lost(detail)) => ToolRun::LostAfterEntry { detail },
        Err(CommandError::RejectedResult(output)) => ToolRun::Finished {
            output,
            is_error: true,
        },
        Err(CommandError::Extension(ext_err)) => ToolRun::Finished {
            output: format_extension_error_json("browser_upload", &ext_err),
            is_error: true,
        },
    }
}

/// Stage one remote file onto server staging (`browser_download_url_to_server`):
/// tries bounded server HTTP first, then falls back to the selected logged-in browser.
pub(crate) fn run_browser_download_url_to_server(
    workspace: &Path,
    owner: u64,
    web_config: &WebToolConfig,
    browser: Option<&BrowserTools>,
    args: &Value,
    cancel: &CancelToken,
) -> ToolRun {
    let refuse = |reason: String| ToolRun::RefusedBeforeEntry { reason };
    let raw_url = args
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let selector = args
        .get("selector")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let text = args
        .get("text")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if raw_url.is_none() && selector.is_none() && text.is_none() {
        return refuse(
            "browser_download_url_to_server requires 'url' or 'selector'/'text' to recover a link from an open tab."
                .into(),
        );
    }

    let resolved_url = if let Some(u) = raw_url {
        match http_url(&Value::String(u.clone())) {
            Ok(_) => u,
            Err(CommandError::Refused(r)) => return refuse(r),
            Err(_) => return refuse("An HTTP(S) file URL is required.".into()),
        }
    } else {
        let Some(bt) = browser else {
            return refuse(
                "browser_disconnected: recovering a link via selector/text requires a connected paired browser extension."
                    .into(),
            );
        };
        let explicit_device = args.get("client_id").and_then(Value::as_str);
        let device = match bt
            .bridge
            .select_device(owner, bt.preferred_device.as_deref().or(explicit_device))
        {
            Ok(d) => d,
            Err(CommandError::Refused(r)) => return refuse(r),
            Err(err) => return refuse(format!("browser device unavailable: {err:?}")),
        };
        let tab_id = match bt.resolve_target_tab(&device, &args["tab_id"], cancel) {
            Ok(tid) => tid,
            Err(CommandError::Refused(r)) => return refuse(r),
            Err(CommandError::Cancelled { entered }) => return ToolRun::Cancelled { entered },
            Err(err) => return refuse(format!("unable to select target tab: {err:?}")),
        };
        let state = match bt.command(
            &device,
            "page_state",
            "frame_authority",
            json!({"tabId": tab_id, "frameId": 0}),
            CommandAccess::default(),
            cancel,
        ) {
            Ok(s) => s,
            Err(CommandError::Refused(r)) => return refuse(r),
            Err(CommandError::Cancelled { entered }) => return ToolRun::Cancelled { entered },
            Err(err) => return refuse(format!("unable to inspect tab state: {err:?}")),
        };
        let page_url = match http_url(&state["url"]) {
            Ok(u) => u.to_owned(),
            Err(CommandError::Refused(r)) => return refuse(r),
            Err(_) => return refuse("Current tab has no HTTP(S) URL.".into()),
        };
        if !bt.bridge.read_allowed(owner, &page_url) {
            return refuse(
                "access_denied: browser read access is denied for the target tab.".into(),
            );
        }
        let lookup_res = match bt.command(
            &device,
            "resolve_download_url",
            "read",
            json!({
                "tabId": tab_id,
                "selector": selector,
                "text": text,
            }),
            CommandAccess {
                read_urls: vec![page_url.clone()],
                write_url: None,
            },
            cancel,
        ) {
            Ok(v) => v,
            Err(CommandError::Refused(r)) => return refuse(r),
            Err(CommandError::Cancelled { entered }) => return ToolRun::Cancelled { entered },
            Err(err) => {
                return ToolRun::Finished {
                    output: format!("failed to recover download link from tab {tab_id}: {err:?}"),
                    is_error: true,
                }
            }
        };
        let recovered = lookup_res
            .get("url")
            .or_else(|| lookup_res.get("href"))
            .and_then(Value::as_str)
            .unwrap_or("");
        match http_url(&Value::String(recovered.to_owned())) {
            Ok(u) => u.to_owned(),
            Err(_) => {
                return ToolRun::Finished {
                    output: "target element has no recoverable HTTP(S) download URL".into(),
                    is_error: true,
                }
            }
        }
    };

    // Enforce operator blocklist before any server or browser download.
    if let Some(settings_path) = web_config.fetch_quality_settings.as_ref() {
        if let Ok(src) =
            read_regular_nofollow_to_string_bounded(settings_path, MAX_FRAME_BODY_BYTES)
        {
            if let Ok(parsed) = tofu_search_native::json_lite::parse(&src) {
                let skips =
                    tofu_search_native::host_search::saved_fetch_skip_domains(parsed.get("search"));
                if let Some(rule) = tofu_search_native::safety::blocked_url(&resolved_url, &skips) {
                    return refuse(format!(
                        "browser_download_url_to_server refused URL matching blocked source rule '{rule}'"
                    ));
                }
            }
        }
    }

    let staging_dir = workspace.join(".tofu-staging");
    if let Err(err) = std::fs::create_dir_all(&staging_dir) {
        return refuse(format!("cannot create server staging dir: {err}"));
    }
    let parsed_url = url::Url::parse(&resolved_url).ok();
    let base_name = parsed_url
        .as_ref()
        .and_then(|u| u.path_segments().and_then(|mut s| s.next_back()))
        .filter(|s| !s.is_empty())
        .map(|s| {
            s.chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                        c
                    } else {
                        '_'
                    }
                })
                .take(80)
                .collect::<String>()
        })
        .unwrap_or_else(|| "download.bin".to_owned());
    let url_hash = hex::encode(Sha256::digest(resolved_url.as_bytes()));
    let staged_path = staging_dir.join(format!("{}-{base_name}", &url_hash[..12]));

    enum ServerDownloadErr {
        Cancelled,
        Failed(String),
    }

    struct Sha256Writer<W> {
        inner: W,
        hasher: Sha256,
    }

    impl<W: std::io::Write> std::io::Write for Sha256Writer<W> {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let n = self.inner.write(buf)?;
            self.hasher.update(&buf[..n]);
            Ok(n)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            self.inner.flush()
        }
    }

    fn reject_symlink_path(path: &Path) -> std::io::Result<()> {
        match std::fs::symlink_metadata(path) {
            Ok(meta) if meta.file_type().is_symlink() => Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "refusing to replace symlink at target file path",
            )),
            Ok(_) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        }
    }

    // 1. Bounded server HTTP first.
    let http_attempt = (|| -> Result<(u64, String), ServerDownloadErr> {
        reject_symlink_path(&staged_path).map_err(|e| ServerDownloadErr::Failed(e.to_string()))?;
        let temp = tempfile::Builder::new()
            .prefix(&format!(".{}-", &url_hash[..12]))
            .suffix(".tmp")
            .tempfile_in(&staging_dir)
            .map_err(|e| ServerDownloadErr::Failed(e.to_string()))?;
        let mut writer = Sha256Writer {
            inner: temp,
            hasher: Sha256::new(),
        };
        let (_, written) = web::download_to(web_config, &resolved_url, &mut writer, cancel)
            .map_err(|e| match e {
                web::HttpFetchError::Cancelled => ServerDownloadErr::Cancelled,
                other => ServerDownloadErr::Failed(other.to_string()),
            })?;
        writer
            .flush()
            .map_err(|e| ServerDownloadErr::Failed(e.to_string()))?;
        let digest = hex::encode(writer.hasher.finalize());
        let temp = writer.inner;
        temp.as_file()
            .sync_all()
            .map_err(|e| ServerDownloadErr::Failed(e.to_string()))?;
        reject_symlink_path(&staged_path).map_err(|e| ServerDownloadErr::Failed(e.to_string()))?;
        temp.persist(&staged_path)
            .map_err(|e| ServerDownloadErr::Failed(e.error.to_string()))?;
        Ok((written, digest))
    })();

    match http_attempt {
        Ok((bytes, sha256)) => ToolRun::Finished {
            output: json!({
                "ok": true,
                "location": "server_staging",
                "path": staged_path.to_string_lossy(),
                "bytes": bytes,
                "sha256": sha256,
                "transport": "server_http",
                "url": redact_url_str(&resolved_url),
            })
            .to_string(),
            is_error: false,
        },
        Err(ServerDownloadErr::Cancelled) => ToolRun::Cancelled { entered: true },
        Err(ServerDownloadErr::Failed(server_err)) => {
            // 2. Fallback to the selected logged-in browser bridge if connected.
            let Some(bt) = browser else {
                return ToolRun::Finished {
                    output: format!(
                        "browser_download_url_to_server failed via server HTTP ({server_err}) and no paired browser extension is connected for logged-in fallback."
                    ),
                    is_error: true,
                };
            };
            if !bt.bridge.read_allowed(owner, &resolved_url) {
                return refuse(
                    "access_denied: browser read access is denied for the requested download URL."
                        .into(),
                );
            }
            let explicit_device = args.get("client_id").and_then(Value::as_str);
            let device = match bt
                .bridge
                .select_device(owner, bt.preferred_device.as_deref().or(explicit_device))
            {
                Ok(d) => d,
                Err(err) => {
                    return ToolRun::Finished {
                        output: format!(
                            "browser_download_url_to_server failed via server HTTP ({server_err}) and browser device is unavailable ({err:?})."
                        ),
                        is_error: true,
                    }
                }
            };
            match bt.command(
                &device,
                "download_url",
                "downloads",
                json!({"url": resolved_url}),
                CommandAccess {
                    read_urls: vec![resolved_url.clone()],
                    write_url: None,
                },
                cancel,
            ) {
                Ok(resp) => {
                    if let Some(final_url) = resp
                        .get("finalUrl")
                        .or_else(|| resp.get("final_url"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        if !bt.bridge.read_allowed(owner, final_url) {
                            return refuse(
                                "access_denied: browser read access is denied for the redirected download URL."
                                    .into(),
                            );
                        }
                    }
                    let Some(b64) = resp
                        .get("dataBase64")
                        .or_else(|| resp.get("data_base64"))
                        .and_then(Value::as_str)
                    else {
                        return ToolRun::Finished {
                            output: "browser download fallback returned no binary payload".into(),
                            is_error: true,
                        };
                    };
                    let decoded = match base64::engine::general_purpose::STANDARD.decode(b64) {
                        Ok(b) => b,
                        Err(e) => {
                            return ToolRun::Finished {
                                output: format!("invalid base64 payload from browser download: {e}"),
                                is_error: true,
                            }
                        }
                    };
                    let digest = hex::encode(Sha256::digest(&decoded));
                    if let Err(e) = write_private_bytes_atomic(&staged_path, &decoded) {
                        return ToolRun::Finished {
                            output: format!("failed writing staged download: {e}"),
                            is_error: true,
                        };
                    }
                    ToolRun::Finished {
                        output: json!({
                            "ok": true,
                            "location": "server_staging",
                            "path": staged_path.to_string_lossy(),
                            "bytes": decoded.len(),
                            "sha256": digest,
                            "transport": if device.is_headless() {
                                "headless_cdp"
                            } else {
                                "browser_extension"
                            },
                            "url": redact_url_str(&resolved_url),
                        })
                        .to_string(),
                        is_error: false,
                    }
                }
                Err(CommandError::Refused(reason)) => ToolRun::RefusedBeforeEntry { reason },
                Err(CommandError::Cancelled { entered }) => ToolRun::Cancelled { entered },
                Err(err) => ToolRun::Finished {
                    output: format!(
                        "browser_download_url_to_server failed via server HTTP ({server_err}) and browser fallback ({err:?})."
                    ),
                    is_error: true,
                },
            }
        }
    }
}

fn refusal(message: &str) -> CommandError {
    CommandError::Refused(message.into())
}

fn id(value: &Value) -> Result<Option<u64>, CommandError> {
    if value.is_null() {
        return Ok(None);
    }
    value
        .as_u64()
        .filter(|id| *id > 0)
        .map(Some)
        .ok_or_else(|| refusal("tab_id must be a positive Chrome tab ID."))
}

fn http_url(value: &Value) -> Result<&str, CommandError> {
    value
        .as_str()
        .filter(|raw| {
            url::Url::parse(raw).is_ok_and(|url| {
                matches!(url.scheme(), "http" | "https")
                    && url.host().is_some()
                    && url.username().is_empty()
                    && url.password().is_none()
            })
        })
        .ok_or_else(|| refusal("An HTTP(S) page URL is required."))
}

fn rendered_records(
    snapshot: &Value,
    page_url: &str,
    read_allowed: impl Fn(&str) -> bool,
) -> Value {
    if snapshot["blocked"] == true {
        return json!({"status":"blocked"});
    }
    let Some(records) = snapshot["records"].as_array() else {
        return json!({"status":"unavailable"});
    };
    let allowed =
        |url: &str| redact_url_str(url) == url && redact_text(url) == url && read_allowed(url);
    let items = records
        .iter()
        .filter_map(|record| {
            let title = record["title"].as_str()?;
            let url = observed_url_str_with_policy(record["url"].as_str()?, page_url, &allowed);
            if title.trim().is_empty() || url.is_empty() {
                return None;
            }
            let snippet = record["snippet"].as_str().unwrap_or_default();
            Some(json!({"title":title,"url":url,"snippet":snippet}))
        })
        .collect();
    json!({"status":"captured","items":redact_json(&Value::Array(items), 60_000)})
}

fn format_extension_error_json(tool_name: &str, err: &ExtensionCommandError) -> String {
    let mut payload = Map::new();
    payload.insert("ok".into(), Value::Bool(false));
    payload.insert("tool".into(), Value::String(tool_name.to_owned()));
    payload.insert("phase".into(), Value::String(err.phase.as_str().to_owned()));
    payload.insert("error".into(), Value::String(err.message.clone()));
    if let Some(code) = err.code.as_deref().filter(|s| !s.is_empty()) {
        payload.insert("code".into(), Value::String(code.to_owned()));
    }
    if let Some(stack) = err.stack.as_deref().filter(|s| !s.is_empty()) {
        payload.insert("stack".into(), Value::String(stack.to_owned()));
    }
    if let Some(page) = err.page.as_ref() {
        payload.insert("page".into(), page.clone());
    }
    Value::Object(payload).to_string()
}

fn redacted_page_summary(raw: Option<&Value>) -> Option<Value> {
    let obj = raw?.as_object()?;
    let mut out = Map::new();
    if let Some(tid) = obj
        .get("tabId")
        .or_else(|| obj.get("tab_id"))
        .and_then(Value::as_u64)
    {
        out.insert("tab_id".into(), json!(tid));
    }
    if let Some(u) = obj
        .get("url")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        out.insert("url".into(), json!(redact_url_str(u)));
    }
    if let Some(t) = obj
        .get("title")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        out.insert("title".into(), json!(redact_text(t)));
    }
    (!out.is_empty()).then_some(Value::Object(out))
}

fn target_code_is_precheck(code: Option<&str>) -> bool {
    matches!(
        code,
        Some(
            "TARGET_NOT_FOUND"
                | "TARGET_DETACHED"
                | "TARGET_NOT_VISIBLE"
                | "TARGET_DISABLED"
                | "TARGET_OBSCURED"
                | "TARGET_NOT_EDITABLE"
                | "TARGET_NOT_CHECKABLE"
                | "TARGET_NOT_SELECTABLE"
        )
    )
}

fn value_error_to_extension_error(result: &Value, value: &Value) -> ExtensionCommandError {
    let raw_msg = value["error"].as_str().unwrap_or("Browser action failed");
    let code = value["targetCode"]
        .as_str()
        .or_else(|| value["code"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let mut message = redact_text(raw_msg);
    if let Some(obscuring) = value["obscuring"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        message.push_str(&format!(" (obscured by {})", redact_text(obscuring)));
    }
    let phase = if target_code_is_precheck(code.as_deref()) {
        ExtensionErrorPhase::Precheck
    } else {
        ExtensionErrorPhase::Runtime
    };
    ExtensionCommandError {
        message,
        phase,
        code,
        stack: None,
        page: redacted_page_summary(result.get("page")),
    }
}

impl BrowserTools {
    pub fn for_turn(bridge: &Arc<BrowserBridge>, context: &Value) -> Option<Self> {
        if !super::ProductionToolPort::permits_conversation_input(context.as_object())
            || context
                .get("browserEnabled")
                .or_else(|| context.get("browser_enabled"))
                .and_then(Value::as_bool)
                == Some(false)
        {
            return None;
        }
        let preferred_device = context
            .get("browserClientId")
            .or_else(|| context.get("browser_client_id"))
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_owned);
        Some(Self {
            bridge: Arc::clone(bridge),
            preferred_device,
        })
    }

    pub fn advertise(&self, owner: u64, specs: &mut Vec<Value>) {
        let available = if let Some(device) = self.preferred_device.as_deref() {
            self.bridge.select_device(owner, Some(device)).is_ok()
        } else {
            self.bridge.status(owner).ok().is_some_and(|status| {
                status["clients"]
                    .as_array()
                    .is_some_and(|clients| !clients.is_empty())
                    || status["headlessAvailable"].as_bool().unwrap_or(false)
            })
        };
        if !available {
            return;
        }
        for (name, spec) in specifications() {
            if !specs
                .iter()
                .any(|existing| existing["function"]["name"] == name || existing["name"] == name)
            {
                specs.push(spec);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn command(
        &self,
        device: &Device,
        command: &'static str,
        capability: &'static str,
        params: Value,
        access: CommandAccess,
        cancel: &CancelToken,
    ) -> Result<Value, CommandError> {
        self.command_with_window(
            device,
            command,
            capability,
            params,
            access,
            bridge_wait_timeout(command),
            cancel,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn command_with_window(
        &self,
        device: &Device,
        command: &'static str,
        capability: &'static str,
        params: Value,
        access: CommandAccess,
        window: Duration,
        cancel: &CancelToken,
    ) -> Result<Value, CommandError> {
        let token = cancel.clone();
        let ticket = self.bridge.enqueue(
            device,
            command,
            capability,
            params,
            access,
            window,
            Arc::new(move || token.is_cancelled()),
        )?;
        let _guard = cancel.on_cancel(ticket.cancellation());
        ticket.wait()
    }

    fn probe_post_loss_page_state(
        &self,
        owner: u64,
        device: &Device,
        tab_id: u64,
        frame: i64,
        before_url: &str,
        before_doc_id: &str,
        cancel: &CancelToken,
    ) -> Option<String> {
        if cancel.is_cancelled() {
            return None;
        }
        let state = self
            .command_with_window(
                device,
                "page_state",
                "frame_authority",
                json!({"tabId": tab_id, "frameId": frame}),
                CommandAccess::default(),
                Duration::from_millis(BRIDGE_POLL_WAIT_MS),
                cancel,
            )
            .ok()?;
        let observed_url = http_url(&state["url"]).ok()?;
        if !self.bridge.read_allowed(owner, observed_url) {
            return None;
        }
        let title = redact_text(state["title"].as_str().unwrap_or_default());
        let after_doc_id = state["frame"]["documentId"].as_str().unwrap_or_default();
        let navigated = observed_url != before_url
            || (!before_doc_id.is_empty()
                && !after_doc_id.is_empty()
                && after_doc_id != before_doc_id);
        let nav_note = if navigated {
            "page navigated or reloaded during command"
        } else {
            "page stayed on the same document"
        };
        Some(format!(
            " Post-timeout reconciliation ({nav_note}): url=\"{}\", title=\"{title}\".",
            redact_url_str(observed_url)
        ))
    }

    fn tabs(&self, device: &Device, cancel: &CancelToken) -> Result<Vec<Value>, CommandError> {
        self.command(
            device,
            "list_tabs",
            "tabs",
            json!({}),
            CommandAccess::default(),
            cancel,
        )?
        .as_array()
        .cloned()
        .ok_or_else(|| refusal("Invalid browser tab list."))
    }

    pub(crate) fn resolve_target_tab(
        &self,
        device: &Device,
        raw_tab_id: &Value,
        cancel: &CancelToken,
    ) -> Result<u64, CommandError> {
        match id(raw_tab_id)? {
            Some(value) => Ok(value),
            None => {
                let tabs = self.tabs(device, cancel)?;
                let mut owned = tabs
                    .iter()
                    .filter(|row| row["automation"] == true && row["isClient"] != true);
                match (owned.next(), owned.next()) {
                    (Some(row), None) => {
                        id(&row["id"])?.ok_or_else(|| refusal("Invalid browser tab ID."))
                    }
                    _ => Err(refusal(
                        "Run browser_list_tabs and pass the intended tab_id.",
                    )),
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn observe_or_act(
        &self,
        owner: u64,
        device: &Device,
        name: &str,
        tab_id: u64,
        args: &Value,
        cancel: &CancelToken,
        stage_image: &mut dyn FnMut(String, MessageImage),
    ) -> Result<Value, CommandError> {
        let frame = args
            .get("frame_id")
            .map_or(Some(0), Value::as_i64)
            .filter(|frame| *frame >= 0)
            .ok_or_else(|| refusal("Invalid frame_id."))?;
        let state = self.command(
            device,
            "page_state",
            "frame_authority",
            json!({"tabId":tab_id,"frameId":frame}),
            CommandAccess::default(),
            cancel,
        )?;
        let frame_state = tofu_browser::page::validate_frame_state(&state, frame)
            .map_err(|_| refusal("Cannot verify the target frame document."))?;
        let parent_url = http_url(&state["url"])?;
        let frame_url = http_url(&frame_state["url"])?;
        let method = match name {
            "browser_snapshot" | "browser_get_elements" => "snapshot",
            "browser_read_page" if args["mode"] == "elements" => "snapshot",
            "browser_read_page"
                if !args["mode"].is_null()
                    && !matches!(args["mode"].as_str(), Some("auto" | "text")) =>
            {
                return Err(refusal(
                    "This browser read supports auto, text and elements modes.",
                ))
            }
            "browser_get_text" | "browser_read_page" => "read",
            "browser_click" => "click",
            "browser_type" | "browser_fill" => "fill",
            "browser_scroll" => "scroll",
            "browser_screenshot" => "screenshot",
            "browser_press_key" => "press",
            "browser_select_option" => "select",
            "browser_wait" | "browser_wait_for_selector" => "wait",
            "browser_drag" => "drag",
            "browser_som_overlay" => "som_overlay",
            "browser_execute_js" | "browser_eval" => "execute",
            _ => return Err(refusal("Browser tool has no live command.")),
        };
        let mut args = args.clone();
        if method == "snapshot" && args["format"].is_null() {
            args["format"] = if name == "browser_get_elements" {
                json!("detailed")
            } else {
                json!("compact")
            };
        }
        if method == "fill" {
            let text = args["text"]
                .as_str()
                .or_else(|| args["value"].as_str())
                .ok_or_else(|| refusal("A text value is required."))?;
            args["value"] = json!(text);
        }
        let plan = tofu_browser::page::build_page_command(method, &args)
            .map_err(|_| refusal("Invalid browser command arguments."))?;
        let mut params = plan["params"].clone();
        if method == "fill" {
            if let Some(clear_first) = args
                .get("clear_first")
                .or_else(|| args.get("clearFirst"))
                .and_then(Value::as_bool)
            {
                params["clearFirst"] = Value::Bool(clear_first);
            }
        }
        params["tabId"] = json!(tab_id);
        params["frameId"] = json!(frame);
        params["expectedDocumentId"] = frame_state["documentId"].clone();
        let (command, capability) = match method {
            "snapshot" => ("page_snapshot", "snapshot"),
            "read" => ("read_tab", "read"),
            "click" => ("page_click", "click"),
            "fill" => ("page_fill", "fill"),
            "scroll" => ("scroll_page", "scroll"),
            "screenshot" => ("screenshot_tab", "screenshot"),
            "press" => ("page_press", "press"),
            "select" => ("page_select", "select"),
            "wait" => ("wait_for_element", "wait"),
            "drag" => ("page_drag", "drag"),
            "som_overlay" => ("page_som_overlay", "som_overlay"),
            "execute" => ("page_execute", "execute"),
            _ => return Err(refusal("Browser tool has no live command.")),
        };
        let write = plan["access"].as_str() == Some("write");
        let access = CommandAccess {
            read_urls: vec![parent_url.to_owned(), frame_url.to_owned()],
            write_url: write.then(|| frame_url.to_owned()),
        };
        let before_doc_id = frame_state["documentId"].as_str().unwrap_or_default();
        let mut result = match self.command(device, command, capability, params, access, cancel) {
            Ok(res) => res,
            Err(CommandError::Lost(mut detail)) if write => {
                if let Some(obs) = self.probe_post_loss_page_state(
                    owner,
                    device,
                    tab_id,
                    frame,
                    parent_url,
                    before_doc_id,
                    cancel,
                ) {
                    detail.push_str(&obs);
                }
                return Err(CommandError::Lost(detail));
            }
            Err(CommandError::Extension(ext_err))
                if write && ext_err.phase == ExtensionErrorPhase::Timeout =>
            {
                let mut detail = ext_err.message;
                if let Some(obs) = self.probe_post_loss_page_state(
                    owner,
                    device,
                    tab_id,
                    frame,
                    parent_url,
                    before_doc_id,
                    cancel,
                ) {
                    detail.push_str(&obs);
                }
                return Err(CommandError::Lost(detail));
            }
            Err(err) => return Err(err),
        };
        if !self.bridge.read_allowed(owner, parent_url)
            || !self.bridge.read_allowed(owner, frame_url)
        {
            return Err(refusal(
                "Browser read access was revoked before the result was accepted.",
            ));
        }
        if write {
            let value = if result.get("value").is_some() {
                &result["value"]
            } else {
                &result
            };
            if value["error"].is_string() {
                return Err(CommandError::Extension(value_error_to_extension_error(
                    &result, value,
                )));
            }
            let page_summary = redacted_page_summary(result.get("page"))
                .or_else(|| redacted_page_summary(Some(&state)));
            return Ok(match method {
                "fill" => {
                    let mut out = json!({"success": value["success"].as_bool().unwrap_or(false)});
                    if let Some(page) = page_summary {
                        out["page"] = page;
                    }
                    out
                }
                "click" => {
                    let mut out = json!({"clicked": value["clicked"].as_bool().unwrap_or(false)});
                    if let Some(page) = page_summary {
                        out["page"] = page;
                    }
                    out
                }
                "execute" => {
                    let mut out = json!({
                        "ok": true,
                        "value": redact_json(value, 10_000),
                    });
                    if let Some(world) = result.get("world").and_then(Value::as_str) {
                        out["world"] = Value::String(world.to_owned());
                    }
                    if let Some(page) = page_summary {
                        out["page"] = page;
                    }
                    out
                }
                "scroll" | "drag" => {
                    let mut out = redact_json(value, 4_000);
                    if let (Some(obj), Some(page)) = (out.as_object_mut(), page_summary) {
                        obj.entry("page").or_insert(page);
                    }
                    out
                }
                _ => {
                    let mut out = redact_json(value, 10_000);
                    if let (Some(obj), Some(page)) = (out.as_object_mut(), page_summary) {
                        obj.entry("page").or_insert(page);
                    }
                    out
                }
            });
        }
        if method == "screenshot" {
            let data_url = result["dataUrl"]
                .as_str()
                .or_else(|| result["data_url"].as_str())
                .unwrap_or_default();
            let format = result["format"].as_str().unwrap_or("png");
            let redacted_url = redact_url_str(frame_url);
            let title = redact_text(state["title"].as_str().unwrap_or_default());
            let width = result["width"].clone();
            let height = result["height"].clone();
            let (visually_staged, decoded_bytes) = if let Some((img, _mime, bytes)) =
                super::media_inspect::decode_data_url_image(data_url, format)
            {
                let dims = match (width.as_u64(), height.as_u64()) {
                    (Some(w), Some(h)) => format!(" {w}x{h}"),
                    _ => String::new(),
                };
                stage_image(format!("browser_screenshot({redacted_url}){dims}"), img);
                (true, bytes)
            } else {
                (false, 0)
            };
            return Ok(json!({
                "ok": visually_staged,
                "tab_id": tab_id,
                "url": redacted_url,
                "title": title,
                "format": format,
                "full_page": result["fullPage"].as_bool().unwrap_or(false),
                "width": width,
                "height": height,
                "bytes": decoded_bytes,
                "visually_staged": visually_staged,
                "fallback_reason": result["fallbackReason"],
            }));
        }
        if method == "wait" {
            return Ok(redact_json(&result, 4_000));
        }
        if method == "som_overlay" {
            let payload = if result.get("value").is_some() {
                &result["value"]
            } else {
                &result
            };
            let mut out = redact_json(payload, 32_000);
            if let (Some(obj), Some(page)) = (
                out.as_object_mut(),
                redacted_page_summary(result.get("page"))
                    .or_else(|| redacted_page_summary(Some(&state))),
            ) {
                obj.entry("page").or_insert(page);
            }
            return Ok(out);
        }
        let observed = if method == "snapshot" {
            &result["value"]
        } else {
            &result
        };
        let actual = http_url(&observed["url"])?;
        if !self.bridge.read_allowed(owner, actual) {
            return Err(refusal("Browser read access denied for the observed page."));
        }
        if method == "snapshot" {
            let identity = &observed["documentIdentity"];
            if identity.is_null() {
                let ver_note = self
                    .bridge
                    .device_ext_version(device)
                    .map(|v| format!(" (v{v})"))
                    .unwrap_or_default();
                return Err(CommandError::RejectedResult(format!(
                    "The connected Tofu Browser Bridge extension{ver_note} did not return documentIdentity for browser_snapshot. Reload or update the Chrome extension to v5.9.5+ (Settings → Browser Bridge) so snapshots carry verified frame identity."
                )));
            }
            if identity["tabId"] != json!(tab_id)
                || identity["frameId"] != json!(frame)
                || identity["documentId"] != frame_state["documentId"]
            {
                return Err(CommandError::RejectedResult(
                    "The page navigated or reloaded while capturing the snapshot. Run browser_snapshot again on the current page.".into(),
                ));
            }
            let limit = plan["params"]["maxElements"]
                .as_u64()
                .expect("snapshot planner supplies an element limit")
                as usize;
            return Ok(tofu_browser::page::snapshot_tool_output(
                result["value"].take(),
                limit,
            ));
        }
        let picked;
        let text = if let Some(rows) = observed["elements"].as_array() {
            picked = rows
                .iter()
                .filter_map(|row| row["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n");
            &picked
        } else {
            observed["contentSnapshot"]["text"]
                .as_str()
                .or_else(|| observed["text"].as_str())
                .unwrap_or_default()
        };
        let snapshot = &observed["contentSnapshot"];
        let mut output = json!({"url":redact_url_str(actual),"title":redact_text(observed["title"].as_str().unwrap_or_default()),
            "text":redact_text(&text.chars().take(60_000).collect::<String>()),
            "truncated":snapshot["truncated"].as_bool().unwrap_or(false)});
        if name == "browser_get_text" && args["include_records"] == true {
            output["record_observation"] =
                rendered_records(snapshot, actual, |url| self.bridge.read_allowed(owner, url));
        }
        Ok(output)
    }

    fn perform(
        &self,
        owner: u64,
        name: &str,
        args: &Value,
        cancel: &CancelToken,
        stage_image: &mut dyn FnMut(String, MessageImage),
    ) -> Result<Value, CommandError> {
        let raw_device = if !args["client_id"].is_null() {
            &args["client_id"]
        } else {
            &args["device"]
        };
        let explicit_device = raw_device.as_str();
        if !raw_device.is_null() && explicit_device.is_none_or(str::is_empty) {
            return Err(refusal("client_id must be a browser device ID."));
        }
        if let (Some(pinned), Some(requested)) = (self.preferred_device.as_deref(), explicit_device)
        {
            if pinned != requested {
                return Err(refusal("This Turn is bound to a different browser device."));
            }
        }
        if matches!(name, "browser_list_tabs" | "browser_tabs")
            && self.preferred_device.is_none()
            && explicit_device.is_none()
        {
            if let Ok(status) = self.bridge.status(owner) {
                if let Some(clients) = status["clients"]
                    .as_array()
                    .filter(|clients| clients.len() > 1)
                {
                    let devices = clients.iter().map(|client| json!({"client_id":client["client_id"],"profile":client["profile"]})).collect::<Vec<_>>();
                    return Ok(
                        json!({"devices":devices,"detail":"Choose a client_id to list that browser's tabs."}),
                    );
                }
            }
        }
        let device = self
            .bridge
            .select_device(owner, self.preferred_device.as_deref().or(explicit_device))?;
        let tab = id(&args["tab_id"])?;
        if name == "browser_list_tabs" || name == "browser_tabs" {
            let tabs = self
                .tabs(&device, cancel)?
                .into_iter()
                .filter(|row| {
                    !row["isClient"].as_bool().unwrap_or(false)
                        && http_url(&row["url"])
                            .is_ok_and(|url| self.bridge.read_allowed(owner, url))
                })
                .map(|row| redact_json(&row, 1000))
                .collect::<Vec<_>>();
            let automation_tab_ids: Vec<u64> = tabs
                .iter()
                .filter(|row| row["automation"] == true)
                .filter_map(|row| row["id"].as_u64())
                .collect();
            return Ok(json!({
                "client_id": device.id,
                "profile": device.profile,
                "tabs": tabs,
                "automation_tab_ids": automation_tab_ids,
            }));
        }

        if matches!(name, "browser_navigate" | "browser_open") {
            let url = http_url(&args["url"])?;
            let new_tab = args
                .get("new_tab")
                .or_else(|| args.get("newTab"))
                .and_then(Value::as_bool)
                .unwrap_or(tab.is_none());
            let wait_for_load = args
                .get("wait_for_load")
                .or_else(|| args.get("waitForLoad"))
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let mut access = CommandAccess {
                read_urls: vec![url.to_owned()],
                write_url: None,
            };
            let (command, capability, params) = if let Some(tab_id) = tab.filter(|_| !new_tab) {
                let state = self.command(
                    &device,
                    "page_state",
                    "tabs",
                    json!({"tabId":tab_id}),
                    CommandAccess::default(),
                    cancel,
                )?;
                access.read_urls.push(http_url(&state["url"])?.to_owned());
                (
                    "navigate",
                    "navigate",
                    json!({"tabId":tab_id,"url":url,"waitForLoad":wait_for_load}),
                )
            } else {
                (
                    "create_tab",
                    "tabs",
                    json!({"url":url,"active":false,"waitForLoad":wait_for_load}),
                )
            };
            let result = self.command(&device, command, capability, params, access, cancel)?;
            if !self.bridge.read_allowed(owner, http_url(&result["url"])?) {
                return Err(CommandError::RejectedResult(
                    "Browser read access denied after navigation.".into(),
                ));
            }
            return Ok(redact_json(&result, 1000));
        }

        if matches!(name, "browser_switch_tab" | "browser_activate_tab") {
            let target_tab = tab.ok_or_else(|| refusal("tab_id is required to switch tabs."))?;
            let state = self.command(
                &device,
                "page_state",
                "tabs",
                json!({"tabId": target_tab}),
                CommandAccess::default(),
                cancel,
            )?;
            let current_url = http_url(&state["url"])?.to_owned();
            let result = self.command(
                &device,
                "update_tab",
                "tabs",
                json!({"tabId": target_tab, "active": true}),
                CommandAccess {
                    read_urls: vec![current_url],
                    write_url: None,
                },
                cancel,
            )?;
            return Ok(redact_json(&result, 1000));
        }

        if matches!(
            name,
            "browser_go_back" | "browser_go_forward" | "browser_reload"
        ) {
            let target_tab = self.resolve_target_tab(&device, &args["tab_id"], cancel)?;
            let state = self.command(
                &device,
                "page_state",
                "tabs",
                json!({"tabId": target_tab}),
                CommandAccess::default(),
                cancel,
            )?;
            let current_url = http_url(&state["url"])?.to_owned();
            let cmd_name = match name {
                "browser_go_back" => "go_back",
                "browser_go_forward" => "go_forward",
                _ => "reload",
            };
            let mut params = json!({"tabId": target_tab});
            if cmd_name == "reload" {
                if let Some(ignore_cache) = args
                    .get("ignore_cache")
                    .or_else(|| args.get("ignoreCache"))
                    .and_then(Value::as_bool)
                {
                    params["ignoreCache"] = Value::Bool(ignore_cache);
                }
            }
            let result = self.command(
                &device,
                cmd_name,
                "navigate",
                params,
                CommandAccess {
                    read_urls: vec![current_url],
                    write_url: None,
                },
                cancel,
            )?;
            if let Some(after_url) = result.get("url").and_then(Value::as_str) {
                if !after_url.is_empty()
                    && !self.bridge.read_allowed(owner, http_url(&result["url"])?)
                {
                    return Err(CommandError::RejectedResult(
                        "Browser read access denied after navigation.".into(),
                    ));
                }
            }
            return Ok(redact_json(&result, 1000));
        }

        if name == "browser_get_cookies" {
            let mut params = Map::new();
            let mut read_urls = Vec::new();
            if args
                .get("url")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
            {
                let valid = http_url(&args["url"])?;
                if !self.bridge.read_allowed(owner, valid) {
                    return Err(refusal("Browser read access denied for cookie URL."));
                }
                read_urls.push(valid.to_owned());
                params.insert("url".into(), json!(valid));
            }
            if let Some(d) = args
                .get("domain")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let probe_url = format!("https://{}/", d.trim_start_matches('.'));
                if !self.bridge.read_allowed(owner, &probe_url) {
                    return Err(refusal("Browser read access denied for cookie domain."));
                }
                read_urls.push(probe_url);
                params.insert("domain".into(), json!(d));
            }
            if let Some(n) = args
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                params.insert("name".into(), json!(n));
            }
            let result = self.command(
                &device,
                "get_cookies",
                "cookie_match",
                Value::Object(params),
                CommandAccess {
                    read_urls,
                    write_url: None,
                },
                cancel,
            )?;
            let raw_cookies = result
                .as_array()
                .or_else(|| result.get("cookies").and_then(Value::as_array))
                .cloned()
                .unwrap_or_default();
            let redacted: Vec<Value> = raw_cookies
                .iter()
                .map(redact_cookie_entry)
                .filter(|v| !v.is_null())
                .collect();
            return Ok(json!({
                "ok": true,
                "count": redacted.len(),
                "values_redacted": true,
                "cookies": redacted,
            }));
        }

        if name == "browser_get_history" {
            let query = args.get("query").and_then(Value::as_str).unwrap_or("");
            let max_results = args
                .get("max_results")
                .and_then(Value::as_u64)
                .unwrap_or(100)
                .clamp(1, 500);
            let result = self.command(
                &device,
                "get_history",
                "read",
                json!({"query": query, "maxResults": max_results}),
                CommandAccess::default(),
                cancel,
            )?;
            let raw_rows = result
                .as_array()
                .or_else(|| result.get("items").and_then(Value::as_array))
                .or_else(|| result.get("history").and_then(Value::as_array))
                .cloned()
                .unwrap_or_default();
            let filtered: Vec<Value> = raw_rows
                .into_iter()
                .filter(|row| {
                    http_url(&row["url"]).is_ok_and(|u| self.bridge.read_allowed(owner, u))
                })
                .map(|row| redact_json(&row, 2_000))
                .collect();
            return Ok(json!({
                "ok": true,
                "query": query,
                "count": filtered.len(),
                "items": filtered,
            }));
        }

        if name == "browser_research_page" {
            let url = http_url(&args["url"])?;
            if !self.bridge.read_allowed(owner, url) {
                return Err(refusal("Browser read access denied for research URL."));
            }
            let plan = tofu_browser::page::build_page_command("research", args)
                .map_err(|e| refusal(&e.message))?;
            let mut params = plan["params"].clone();
            if let Some(target) = args.get("target").filter(|v| v.is_object()) {
                params["target"] = target.clone();
            }
            if let Some(mode) = args.get("mode").and_then(Value::as_str) {
                if !matches!(mode, "both" | "content" | "analysis") {
                    return Err(refusal(
                        "browser_research_page mode must be both, content, or analysis.",
                    ));
                }
                params["mode"] = json!(mode);
            }
            let result = self.command(
                &device,
                "research_url",
                "read",
                params,
                CommandAccess {
                    read_urls: vec![url.to_owned()],
                    write_url: None,
                },
                cancel,
            )?;
            if !self.bridge.read_allowed(owner, url) {
                return Err(refusal(
                    "Browser read access was revoked before the research result was accepted.",
                ));
            }
            if result.get("url").and_then(Value::as_str).is_some() {
                let valid_obs = http_url(&result["url"])?;
                if !self.bridge.read_allowed(owner, valid_obs) {
                    return Err(CommandError::RejectedResult(
                        "Browser read access denied for observed research page.".into(),
                    ));
                }
            }
            if let Err(err) = tofu_browser::page::validate_research_result(&result) {
                return Err(CommandError::RejectedResult(format!(
                    "{}: {}",
                    err.error_type, err.message
                )));
            }
            return Ok(redact_json(&result, 60_000));
        }

        if matches!(name, "browser_close" | "browser_close_tab") {
            let mut targets = collect_close_tab_ids(args)?;
            let tabs = self.tabs(&device, cancel)?;
            let closable_summary = || -> String {
                let items: Vec<String> = tabs
                    .iter()
                    .filter(|row| {
                        row["automation"] == true
                            && row["isClient"] != true
                            && http_url(&row["url"])
                                .is_ok_and(|u| self.bridge.read_allowed(owner, u))
                    })
                    .filter_map(|row| {
                        let tid = row["id"].as_u64()?;
                        let title = redact_text(row["title"].as_str().unwrap_or_default());
                        let title = title.trim();
                        if title.is_empty() {
                            Some(format!("tab_id={tid}"))
                        } else {
                            let short: String = title.chars().take(48).collect();
                            Some(format!("tab_id={tid} (\"{short}\")"))
                        }
                    })
                    .collect();
                if items.is_empty() {
                    "There are currently no open automation tabs to close.".into()
                } else {
                    format!("Closable automation tabs: [{}].", items.join(", "))
                }
            };
            if targets.is_empty() {
                let mut owned = tabs
                    .iter()
                    .filter(|row| row["automation"] == true && row["isClient"] != true);
                match (owned.next(), owned.next()) {
                    (Some(row), None) => {
                        targets.push(
                            id(&row["id"])?.ok_or_else(|| refusal("Invalid browser tab ID."))?,
                        );
                    }
                    _ => {
                        return Err(refusal(&format!(
                            "Specify tab_id or tab_ids to close. {}",
                            closable_summary()
                        )))
                    }
                }
            }
            for &tid in &targets {
                if !tabs.iter().any(|row| {
                    row["id"] == json!(tid) && row["automation"] == true && row["isClient"] != true
                }) {
                    let why = match tabs.iter().find(|row| row["id"] == json!(tid)) {
                        Some(row) if row["isClient"] == true => {
                            format!(
                                "Tab {tid} is the Tofu client tab. Only automation tabs may be closed by this tool."
                            )
                        }
                        Some(row) => {
                            let title = redact_text(row["title"].as_str().unwrap_or_default());
                            let title_note = if title.trim().is_empty() {
                                String::new()
                            } else {
                                let short: String = title.trim().chars().take(60).collect();
                                format!(" (\"{short}\")")
                            };
                            format!(
                                "Tab {tid}{title_note} was opened by the user rather than created for automation. Only automation tabs may be closed by this tool to protect unsaved user work."
                            )
                        }
                        None => {
                            format!(
                                "Tab {tid} was not found among open tabs. Only automation tabs may be closed by this tool."
                            )
                        }
                    };
                    return Err(refusal(&format!("{why} {}", closable_summary())));
                }
            }
            if targets.len() == 1 && args.get("tab_ids").is_none() {
                return self.command(
                    &device,
                    "close_tab",
                    "tabs",
                    json!({"tabId": targets[0]}),
                    CommandAccess::default(),
                    cancel,
                );
            }
            let mut closed = Vec::with_capacity(targets.len());
            for tid in targets {
                let res = self.command(
                    &device,
                    "close_tab",
                    "tabs",
                    json!({"tabId": tid}),
                    CommandAccess::default(),
                    cancel,
                )?;
                closed.push(json!({"tab_id": tid, "result": res}));
            }
            return Ok(json!({"ok": true, "closed": closed}));
        }

        let tab_id = self.resolve_target_tab(&device, &args["tab_id"], cancel)?;

        if name == "browser_check" {
            let has_text = args
                .get("text")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
            let has_sel = args
                .get("selector")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
            let has_ref = args
                .get("ref")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
            if !has_text && !has_sel && !has_ref {
                return Err(refusal(
                    "browser_check requires 'text' (label), 'ref', or 'selector'.",
                ));
            }
            let frame = args
                .get("frame_id")
                .map_or(Some(0), Value::as_i64)
                .filter(|f| *f >= 0)
                .ok_or_else(|| refusal("Invalid frame_id."))?;
            let state = self.command(
                &device,
                "page_state",
                "frame_authority",
                json!({"tabId": tab_id, "frameId": frame}),
                CommandAccess::default(),
                cancel,
            )?;
            let frame_state = tofu_browser::page::validate_frame_state(&state, frame)
                .map_err(|_| refusal("Cannot verify the target frame document."))?;
            let parent_url = http_url(&state["url"])?;
            let frame_url = http_url(&frame_state["url"])?;
            let requires_write = browser_tool_requires_write("browser_check", Some(args));
            let mut params = normalize_browser_args(args).map_err(|e| refusal(&e.message))?;
            params["tabId"] = json!(tab_id);
            params["frameId"] = json!(frame);
            params["expectedDocumentId"] = frame_state["documentId"].clone();
            if params.get("checked").is_none() {
                params["checked"] = Value::Bool(true);
            }
            if params.get("scrollTo").is_none() {
                params["scrollTo"] = Value::Bool(true);
            }
            let access = CommandAccess {
                read_urls: vec![parent_url.to_owned(), frame_url.to_owned()],
                write_url: requires_write.then(|| frame_url.to_owned()),
            };
            let result = self.command(&device, "page_check", "click", params, access, cancel)?;
            let value = if result.get("value").is_some() {
                &result["value"]
            } else {
                &result
            };
            if value["error"].is_string() {
                return Err(CommandError::Extension(value_error_to_extension_error(
                    &result, value,
                )));
            }
            return Ok(redact_json(&result, 8_000));
        }

        if name == "browser_inspect_form" {
            let frame = args
                .get("frame_id")
                .map_or(Some(0), Value::as_i64)
                .filter(|f| *f >= 0)
                .ok_or_else(|| refusal("Invalid frame_id."))?;
            let state = self.command(
                &device,
                "page_state",
                "frame_authority",
                json!({"tabId": tab_id, "frameId": frame}),
                CommandAccess::default(),
                cancel,
            )?;
            let frame_state = tofu_browser::page::validate_frame_state(&state, frame)
                .map_err(|_| refusal("Cannot verify the target frame document."))?;
            let parent_url = http_url(&state["url"])?;
            let frame_url = http_url(&frame_state["url"])?;
            let mut params = json!({
                "tabId": tab_id,
                "frameId": frame,
                "expectedDocumentId": frame_state["documentId"],
            });
            if let Some(sel) = args
                .get("selector")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                params["selector"] = json!(sel);
            }
            let result = self.command(
                &device,
                "form_inspect",
                "form_inspect",
                params,
                CommandAccess {
                    read_urls: vec![parent_url.to_owned(), frame_url.to_owned()],
                    write_url: None,
                },
                cancel,
            )?;
            let value = result.get("value").unwrap_or(&result);
            return Ok(redact_json(value, 60_000));
        }

        if matches!(name, "browser_batch" | "browser_fill_form") {
            let steps = args
                .get("steps")
                .or_else(|| args.get("fields"))
                .and_then(Value::as_array)
                .filter(|arr| !arr.is_empty() && arr.len() <= 40)
                .ok_or_else(|| refusal("browser_batch requires 1..40 steps."))?;
            let frame = args
                .get("frame_id")
                .map_or(Some(0), Value::as_i64)
                .filter(|f| *f >= 0)
                .ok_or_else(|| refusal("Invalid frame_id."))?;
            let state = self.command(
                &device,
                "page_state",
                "frame_authority",
                json!({"tabId": tab_id, "frameId": frame}),
                CommandAccess::default(),
                cancel,
            )?;
            let frame_state = tofu_browser::page::validate_frame_state(&state, frame)
                .map_err(|_| refusal("Cannot verify the target frame document."))?;
            let parent_url = http_url(&state["url"])?;
            let frame_url = http_url(&frame_state["url"])?;
            // Normalize snake_case step keys (`search_text`, `press_enter`, `clear_first`) to camelCase wire keys.
            let norm_steps: Vec<Value> = steps
                .iter()
                .map(|step| {
                    let mut m = step.as_object().cloned().unwrap_or_default();
                    if !m.contains_key("action") && !m.contains_key("op") {
                        m.insert("action".into(), json!("fill"));
                    }
                    if let Some(v) = m.remove("search_text") {
                        m.insert("searchText".into(), v);
                    }
                    if let Some(v) = m.remove("press_enter") {
                        m.insert("pressEnter".into(), v);
                    }
                    if let Some(v) = m.remove("clear_first") {
                        m.insert("clearFirst".into(), v);
                    }
                    if let Some(v) = m.remove("url_contains") {
                        m.insert("urlContains".into(), v);
                    }
                    if let Some(t) = m.get("timeout").and_then(Value::as_f64) {
                        if t <= 60.0 {
                            m.insert("timeout".into(), json!((t * 1000.0) as i64));
                        }
                    }
                    Value::Object(m)
                })
                .collect();
            let params = json!({
                "tabId": tab_id,
                "frameId": frame,
                "expectedDocumentId": frame_state["documentId"],
                "steps": norm_steps,
                "stopOnError": args.get("stop_on_error").and_then(Value::as_bool).unwrap_or(true),
                "snapshotAfter": args.get("snapshot_after").and_then(Value::as_bool).unwrap_or(false),
                "inspectFormAfter": args.get("inspect_form_after").and_then(Value::as_bool).unwrap_or(false),
            });
            let result = self.command(
                &device,
                "page_batch",
                "batch",
                params,
                CommandAccess {
                    read_urls: vec![parent_url.to_owned(), frame_url.to_owned()],
                    write_url: Some(frame_url.to_owned()),
                },
                cancel,
            )?;
            let value = result.get("value").unwrap_or(&result);
            return Ok(redact_json(value, 60_000));
        }

        if name == "browser_dialog" {
            let state = self.command(
                &device,
                "page_state",
                "frame_authority",
                json!({"tabId": tab_id, "frameId": 0}),
                CommandAccess::default(),
                cancel,
            )?;
            let parent_url = http_url(&state["url"])?;
            let action = args
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or("handle");
            let mut params = json!({
                "tabId": tab_id,
                "action": action,
                "accept": args.get("accept").and_then(Value::as_bool).unwrap_or(true),
            });
            if let Some(pt) = args
                .get("prompt_text")
                .or_else(|| args.get("promptText"))
                .and_then(Value::as_str)
            {
                params["promptText"] = json!(pt);
            }
            let result = self.command(
                &device,
                "page_dialog",
                "dialog",
                params,
                CommandAccess {
                    read_urls: vec![parent_url.to_owned()],
                    write_url: (action != "status").then(|| parent_url.to_owned()),
                },
                cancel,
            )?;
            let value = result.get("value").unwrap_or(&result);
            return Ok(redact_json(value, 4_000));
        }

        if name == "browser_hover" {
            let frame = args
                .get("frame_id")
                .map_or(Some(0), Value::as_i64)
                .filter(|f| *f >= 0)
                .ok_or_else(|| refusal("Invalid frame_id."))?;
            let state = self.command(
                &device,
                "page_state",
                "frame_authority",
                json!({"tabId": tab_id, "frameId": frame}),
                CommandAccess::default(),
                cancel,
            )?;
            let frame_state = tofu_browser::page::validate_frame_state(&state, frame)
                .map_err(|_| refusal("Cannot verify the target frame document."))?;
            let parent_url = http_url(&state["url"])?;
            let frame_url = http_url(&frame_state["url"])?;
            let mut params = normalize_browser_args(args).map_err(|e| refusal(&e.message))?;
            params["tabId"] = json!(tab_id);
            params["frameId"] = json!(frame);
            params["expectedDocumentId"] = frame_state["documentId"].clone();
            let result = self.command(
                &device,
                "hover_element",
                "click",
                params,
                CommandAccess {
                    read_urls: vec![parent_url.to_owned(), frame_url.to_owned()],
                    write_url: Some(frame_url.to_owned()),
                },
                cancel,
            )?;
            let value = if result.get("value").is_some() {
                &result["value"]
            } else {
                &result
            };
            if value["error"].is_string() {
                return Err(CommandError::Extension(value_error_to_extension_error(
                    &result, value,
                )));
            }
            return Ok(redact_json(value, 4_000));
        }

        if matches!(
            name,
            "browser_get_console_logs" | "browser_get_network_requests"
        ) {
            let frame = args
                .get("frame_id")
                .map_or(Some(0), Value::as_i64)
                .filter(|f| *f >= 0)
                .ok_or_else(|| refusal("Invalid frame_id."))?;
            let state = self.command(
                &device,
                "page_state",
                "frame_authority",
                json!({"tabId": tab_id, "frameId": frame}),
                CommandAccess::default(),
                cancel,
            )?;
            let frame_state = tofu_browser::page::validate_frame_state(&state, frame)
                .map_err(|_| refusal("Cannot verify the target frame document."))?;
            let parent_url = http_url(&state["url"])?;
            let frame_url = http_url(&frame_state["url"])?;
            let (action, capability) = if name == "browser_get_console_logs" {
                ("console_read", "devtools_console")
            } else {
                ("network_requests", "network_capture")
            };
            let mut params = normalize_browser_args(args).map_err(|e| refusal(&e.message))?;
            params["action"] = json!(action);
            params["tabId"] = json!(tab_id);
            params["frameId"] = json!(frame);
            params["expectedDocumentId"] = frame_state["documentId"].clone();
            let result = self.command(
                &device,
                "devtools",
                capability,
                params,
                CommandAccess {
                    read_urls: vec![parent_url.to_owned(), frame_url.to_owned()],
                    write_url: None,
                },
                cancel,
            )?;
            return Ok(redact_json(&result, 32_000));
        }

        if name == "browser_devtools" {
            let action = args
                .get("action")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| DEVTOOLS_ACTIONS.contains(s))
                .ok_or_else(|| refusal("browser_devtools requires a valid 'action'."))?;
            let frame = args
                .get("frame_id")
                .map_or(Some(0), Value::as_i64)
                .filter(|f| *f >= 0)
                .ok_or_else(|| refusal("Invalid frame_id."))?;
            let state = self.command(
                &device,
                "page_state",
                "frame_authority",
                json!({"tabId": tab_id, "frameId": frame}),
                CommandAccess::default(),
                cancel,
            )?;
            let frame_state = tofu_browser::page::validate_frame_state(&state, frame)
                .map_err(|_| refusal("Cannot verify the target frame document."))?;
            let parent_url = http_url(&state["url"])?;
            let frame_url = http_url(&frame_state["url"])?;
            let mut read_urls = vec![parent_url.to_owned(), frame_url.to_owned()];
            if let Some(src_url) = devtools_source_url("browser_devtools", Some(args)) {
                if !self.bridge.read_allowed(owner, &src_url) {
                    return Err(refusal(
                        "Browser read access denied for devtools source_url.",
                    ));
                }
                read_urls.push(src_url);
            }
            let requires_write = browser_tool_requires_write("browser_devtools", Some(args));
            let mut params = normalize_browser_args(args).map_err(|e| refusal(&e.message))?;
            params["action"] = json!(action);
            params["tabId"] = json!(tab_id);
            params["frameId"] = json!(frame);
            params["expectedDocumentId"] = frame_state["documentId"].clone();
            let access = CommandAccess {
                read_urls,
                write_url: requires_write.then(|| frame_url.to_owned()),
            };
            let devtools_capability = match action {
                "network_get_body" => "network_body",
                a if a.starts_with("network_") => "network_capture",
                a if a.starts_with("debugger_") => "js_debugger",
                _ => "devtools_console",
            };
            let result = self.command(
                &device,
                "devtools",
                devtools_capability,
                params,
                access,
                cancel,
            )?;
            return Ok(redact_json(&result, 32_000));
        }

        self.observe_or_act(owner, &device, name, tab_id, args, cancel, stage_image)
    }

    pub fn run(&self, owner: u64, name: &str, args: &Value, cancel: &CancelToken) -> ToolRun {
        self.run_with_image_sink(owner, name, args, cancel, |_, _| {})
    }

    pub(in crate::engine) fn run_with_image_sink(
        &self,
        owner: u64,
        name: &str,
        args: &Value,
        cancel: &CancelToken,
        mut stage_image: impl FnMut(String, MessageImage),
    ) -> ToolRun {
        match self.perform(owner, name, args, cancel, &mut stage_image) {
            Ok(result) => ToolRun::Finished {
                output: result.to_string(),
                is_error: false,
            },
            Err(CommandError::Refused(reason)) => ToolRun::RefusedBeforeEntry { reason },
            Err(CommandError::Cancelled { entered }) => ToolRun::Cancelled { entered },
            Err(CommandError::Lost(detail)) => ToolRun::LostAfterEntry { detail },
            Err(CommandError::RejectedResult(output)) => ToolRun::Finished {
                output,
                is_error: true,
            },
            Err(CommandError::Extension(ext_err)) => {
                if ext_err.phase == ExtensionErrorPhase::Timeout
                    && browser_tool_requires_write(name, Some(args))
                {
                    ToolRun::LostAfterEntry {
                        detail: format!("{} Inspect the page before retrying.", ext_err.message),
                    }
                } else {
                    ToolRun::Finished {
                        output: format_extension_error_json(name, &ext_err),
                        is_error: true,
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{ports::ToolPort, tools::ProductionToolPort, types::ToolCall};
    use std::{fs, io::Read as _, thread, time::Instant};

    #[test]
    fn reads_candidate_records_from_the_authorized_browser_document() {
        const PAGE: &str = "https://careers.example/internships";
        let workspace =
            std::env::temp_dir().join(format!("tofu-browser-records-{}", std::process::id()));
        fs::create_dir(&workspace).unwrap();
        fs::write(
            workspace.join("browser_access.json"),
            json!({"users":{"7":{"read_denied_domains":["denied.example"]}}}).to_string(),
        )
        .unwrap();
        let bridge = BrowserBridge::new(workspace.clone());
        let extension = {
            let bridge = Arc::clone(&bridge);
            thread::spawn(move || {
                let mut poll = json!({"clientId":"laptop","profile":"work","protocolVersion":2,
                    "capabilities":["read","frame_authority"],"results":[]});
                for snapshot in [
                    json!({"text":"Summer internships","truncated":true,"records":[
                        {"title":"Systems Intern","url":"https://careers.example/jobs/17","snippet":"Rust, Shanghai; token=private-value"},
                        {"title":"Denied","url":"https://denied.example/jobs/18","snippet":"private job"},
                        {"title":"Signed","url":"https://careers.example/jobs/19?code=private-code","snippet":"private code"},
                        {"title":"Untrusted","url":"javascript:alert(0)","snippet":"ignore"}
                    ]}),
                    json!({"text":"Please log in to view","blocked":true,"records":[]}),
                    Value::Null,
                    json!({"text":"Summer internships","records":[]}),
                    json!({"text":"Summer internships","records":[]}),
                ] {
                    let state = bridge.poll(7, &poll).unwrap();
                    let command = &state["commands"][0];
                    assert_eq!(command["type"], "page_state");
                    assert_eq!(command["params"]["tabId"], 11);
                    poll["results"] = json!([{"id":command["id"],"error":null,"result":{
                        "url":PAGE,"frame":{"frameId":0,"url":PAGE,"documentId":"document-1"}
                    }}]);
                    let read = bridge.poll(7, &poll).unwrap();
                    let command = &read["commands"][0];
                    assert_eq!(command["type"], "read_tab");
                    assert_eq!(command["params"]["expectedDocumentId"], "document-1");
                    let mut receipt = json!({"url":PAGE,"title":"Careers","text":"Fallback text",
                        "network":{"url":"https://careers.example/internal"}});
                    if !snapshot.is_null() {
                        receipt["contentSnapshot"] = snapshot;
                    }
                    poll["results"] = json!([{"id":command["id"],"result":receipt,"error":null}]);
                }
                let _ = bridge.poll(7, &poll);
            })
        };

        let ready = Instant::now() + Duration::from_secs(5);
        while bridge.select_device(7, Some("laptop")).is_err() {
            assert!(Instant::now() < ready, "fixture browser did not register");
            thread::yield_now();
        }
        let browser = BrowserTools::for_turn(&bridge, &json!({})).unwrap();
        let mut advertised = Vec::new();
        browser.advertise(7, &mut advertised);
        let mut port = ProductionToolPort::new(workspace.clone(), 7, "research", None, None);
        port.browser = Some(browser);
        let read = |include_records| {
            let mut args = json!({"tab_id":11});
            if include_records {
                args["include_records"] = json!(true);
            }
            let call = ToolCall {
                id: "read-careers".into(),
                name: "browser_get_text".into(),
                arguments: args.to_string(),
            };
            let ToolRun::Finished {
                output,
                is_error: false,
            } = port.run(&call, &CancelToken::new())
            else {
                panic!("browser read failed")
            };
            serde_json::from_str::<Value>(&output).unwrap()
        };
        let captured = read(true);
        let blocked = read(true);
        let unavailable = read(true);
        let empty = read(true);
        let legacy = read(false);
        bridge.close();
        extension.join().unwrap();
        fs::remove_dir_all(workspace).unwrap();

        let spec = advertised
            .iter()
            .find(|spec| spec["function"]["name"] == "browser_get_text")
            .unwrap();
        assert_eq!(
            spec["function"]["parameters"]["properties"]["include_records"]["type"],
            "boolean"
        );
        assert_eq!(captured["url"], PAGE);
        assert_eq!(captured["text"], "Summer internships");
        assert_eq!(captured["truncated"], true);
        assert_eq!(
            captured["record_observation"],
            json!({"status":"captured","items":[{
                "title":"Systems Intern","url":"https://careers.example/jobs/17","snippet":"Rust, Shanghai; token=[redacted]"
            }]})
        );
        assert!(captured.get("network").is_none());
        assert_eq!(blocked["record_observation"], json!({"status":"blocked"}));
        assert_eq!(
            unavailable["record_observation"],
            json!({"status":"unavailable"})
        );
        assert_eq!(unavailable["text"], "Fallback text");
        assert_eq!(
            empty["record_observation"],
            json!({"status":"captured","items":[]})
        );
        assert!(legacy.get("record_observation").is_none());
    }

    #[test]
    fn browser_screenshot_stages_large_png_over_512kb_for_vision_with_compact_output() {
        use base64::{engine::general_purpose::STANDARD, Engine as _};

        const PAGE: &str = "https://dashboard.example/metrics";
        let workspace =
            std::env::temp_dir().join(format!("tofu-browser-shot-{}", std::process::id()));
        let _ = fs::remove_dir_all(&workspace);
        fs::create_dir(&workspace).unwrap();
        let bridge = BrowserBridge::new(workspace.clone());

        // Construct a >512 KB valid PNG-prefixed payload (well above the old 512KB deletion cliff).
        let mut big_png = Vec::with_capacity(600_000);
        big_png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        big_png.extend_from_slice(&13u32.to_be_bytes());
        big_png.extend_from_slice(b"IHDR");
        big_png.extend_from_slice(&1280u32.to_be_bytes());
        big_png.extend_from_slice(&720u32.to_be_bytes());
        big_png.extend_from_slice(&[8, 2, 0, 0, 0]);
        big_png.resize(600_000, 0x42);
        let data_url = format!("data:image/png;base64,{}", STANDARD.encode(&big_png));
        assert!(data_url.len() > 512_000);

        let data_url_for_ext = data_url.clone();
        let extension = {
            let bridge = Arc::clone(&bridge);
            thread::spawn(move || {
                let mut poll = json!({
                    "clientId": "laptop",
                    "profile": "work",
                    "protocolVersion": 2,
                    "capabilities": ["screenshot", "frame_authority"],
                    "results": []
                });
                let state = bridge.poll(7, &poll).unwrap();
                let cmd = &state["commands"][0];
                assert_eq!(cmd["type"], "page_state");
                poll["results"] = json!([{
                    "id": cmd["id"],
                    "error": null,
                    "result": {
                        "url": PAGE,
                        "frame": {"frameId": 0, "url": PAGE, "documentId": "doc-shot-1"}
                    }
                }]);
                let shot = bridge.poll(7, &poll).unwrap();
                let cmd = &shot["commands"][0];
                assert_eq!(cmd["type"], "screenshot_tab");
                poll["results"] = json!([{
                    "id": cmd["id"],
                    "error": null,
                    "result": {
                        "dataUrl": data_url_for_ext,
                        "format": "png",
                        "fullPage": true,
                        "width": 1280,
                        "height": 720
                    }
                }]);
                let _ = bridge.poll(7, &poll);
            })
        };

        let ready = Instant::now() + Duration::from_secs(5);
        while bridge.select_device(7, Some("laptop")).is_err() {
            assert!(Instant::now() < ready, "fixture browser did not register");
            thread::yield_now();
        }
        let browser = BrowserTools::for_turn(&bridge, &json!({})).unwrap();
        let mut port = ProductionToolPort::new(workspace.clone(), 7, "shot-task", None, None);
        port.browser = Some(browser);
        let call = ToolCall {
            id: "shot-1".into(),
            name: "browser_screenshot".into(),
            arguments: json!({"tab_id": 11, "full_page": true}).to_string(),
        };
        let ToolRun::Finished {
            output,
            is_error: false,
        } = port.run(&call, &CancelToken::new())
        else {
            panic!("browser_screenshot failed");
        };
        let staged = port.drain_pending_tool_images();
        bridge.close();
        extension.join().unwrap();
        let _ = fs::remove_dir_all(&workspace);

        assert_eq!(staged.len(), 1, "screenshot must be visually staged");
        assert!(staged[0].0.contains("browser_screenshot"));
        assert_eq!(staged[0].1.bytes().map(<[u8]>::len), Some(600_000));

        // Tool text output stays compact metadata (no raw base64 stuffed into text!).
        assert!(
            output.len() < 2_048,
            "screenshot tool output should be compact metadata, got {} bytes",
            output.len()
        );
        assert!(output.contains("\"visually_staged\":true"), "{output}");
        assert!(!output.contains("data:image/png;base64,"), "{output}");
    }

    #[test]
    fn every_browser_command_sent_by_rust_exists_in_extension_router_and_timeout_budget() {
        use std::collections::HashSet;
        use tofu_browser::generated_command_timeouts::{
            bridge_wait_timeout, extension_command_timeout,
        };

        let bg_path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../browser_extension/background.js");
        let bg_src = fs::read_to_string(&bg_path).expect("read browser_extension/background.js");
        let start = bg_src
            .find("async function executeCommand(")
            .expect("executeCommand present");
        let end = bg_src[start..]
            .find("default:")
            .map(|o| start + o)
            .expect("executeCommand default branch");
        let switch_src = &bg_src[start..end];
        let mut handled = HashSet::new();
        for line in switch_src.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("case '") {
                if let Some(cmd) = rest.split('\'').next() {
                    handled.insert(cmd.to_owned());
                }
            }
        }

        let required_commands = [
            "list_tabs",
            "page_state",
            "page_snapshot",
            "read_tab",
            "page_click",
            "page_check",
            "page_drag",
            "page_fill",
            "page_press",
            "page_select",
            "page_execute",
            "page_som_overlay",
            "scroll_page",
            "screenshot_tab",
            "wait_for_element",
            "navigate",
            "create_tab",
            "close_tab",
            "get_cookies",
            "get_history",
            "research_url",
            "site_capability",
            "resolve_download_url",
            "download_url",
            "devtools",
        ];
        for cmd in required_commands {
            assert!(
                handled.contains(cmd),
                "Rust browser tool sends '{cmd}' which is missing from background.js executeCommand()"
            );
            assert!(
                bridge_wait_timeout(cmd) > extension_command_timeout(cmd),
                "bridge_wait_timeout({cmd}) must strictly exceed extension_command_timeout({cmd})"
            );
        }

        // Duplicate `browser_close` must not be advertised alongside `browser_close_tab`.
        let specs = specifications();
        assert!(specs.iter().any(|(n, _)| *n == "browser_close_tab"));
        assert!(!specs.iter().any(|(n, _)| *n == "browser_close"));
    }

    #[test]
    fn extension_structured_errors_and_post_loss_reconciliation_are_truthful() {
        const PAGE: &str = "https://app.example/form";
        let workspace = std::env::temp_dir().join(format!(
            "tofu-browser-errors-{}-{}",
            std::process::id(),
            now_unix_ms_i64()
        ));
        let _ = fs::remove_dir_all(&workspace);
        fs::create_dir(&workspace).unwrap();
        fs::write(
            workspace.join("browser_access.json"),
            json!({
                "users": {
                    "7": {
                        "write_grants": [{
                            "domain": "app.example",
                            "client_id": "laptop",
                            "profile": "work",
                            "expires_at": 4_102_444_800.0
                        }]
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let bridge = BrowserBridge::new(workspace.clone());
        let extension = {
            let bridge = Arc::clone(&bridge);
            thread::spawn(move || {
                let mut poll = json!({
                    "clientId": "laptop",
                    "profile": "work",
                    "extVersion": "5.9.5",
                    "protocolVersion": 2,
                    "capabilities": ["execute", "click", "snapshot", "tabs", "read", "frame_authority"],
                    "results": []
                });
                let respond = |poll: &mut Value,
                               id: &Value,
                               result: Value,
                               error: Value,
                               meta: Option<Value>| {
                    let mut entry = json!({"id": id, "result": result, "error": error});
                    if let Some(m) = meta {
                        entry["errorMeta"] = m;
                    }
                    poll["results"] = json!([entry]);
                };

                // 1. browser_execute_js compile error -> Finished(is_error: true), NOT LostAfterEntry
                let s1 = bridge.poll(7, &poll).unwrap();
                respond(
                    &mut poll,
                    &s1["commands"][0]["id"],
                    json!({
                        "url": PAGE, "title": "Form Page",
                        "frame": {"frameId": 0, "url": PAGE, "documentId": "doc-1"}
                    }),
                    Value::Null,
                    None,
                );
                let c1 = bridge.poll(7, &poll).unwrap();
                assert_eq!(c1["commands"][0]["type"], "page_execute");
                assert_eq!(c1["commands"][0]["params"]["code"], "const broken = ;");
                respond(
                    &mut poll,
                    &c1["commands"][0]["id"],
                    Value::Null,
                    json!("Unexpected token ';'"),
                    Some(
                        json!({"phase": "compile", "code": "SyntaxError", "page": {"tabId": 11, "url": PAGE, "title": "Form Page"}}),
                    ),
                );

                // 2. browser_click value["error"] (TARGET_DISABLED) -> Finished(is_error: true), NOT LostAfterEntry
                let s2 = bridge.poll(7, &poll).unwrap();
                respond(
                    &mut poll,
                    &s2["commands"][0]["id"],
                    json!({
                        "url": PAGE, "title": "Form Page",
                        "frame": {"frameId": 0, "url": PAGE, "documentId": "doc-1"}
                    }),
                    Value::Null,
                    None,
                );
                let c2 = bridge.poll(7, &poll).unwrap();
                assert_eq!(c2["commands"][0]["type"], "page_click");
                respond(
                    &mut poll,
                    &c2["commands"][0]["id"],
                    json!({
                        "value": {"clicked": false, "error": "Element is disabled", "targetCode": "TARGET_DISABLED"},
                        "page": {"tabId": 11, "url": PAGE, "title": "Form Page"}
                    }),
                    Value::Null,
                    None,
                );

                // 3. browser_execute_js write timeout -> probes page_state and returns LostAfterEntry with reconciliation
                let s3 = bridge.poll(7, &poll).unwrap();
                respond(
                    &mut poll,
                    &s3["commands"][0]["id"],
                    json!({
                        "url": PAGE, "title": "Form Page",
                        "frame": {"frameId": 0, "url": PAGE, "documentId": "doc-1"}
                    }),
                    Value::Null,
                    None,
                );
                let c3 = bridge.poll(7, &poll).unwrap();
                assert_eq!(c3["commands"][0]["type"], "page_execute");
                respond(
                    &mut poll,
                    &c3["commands"][0]["id"],
                    Value::Null,
                    json!("Command 'page_execute' timed out after 100s"),
                    Some(json!({"phase": "timeout", "code": "extension_command_timeout"})),
                );
                // Reconciliation page_state probe!
                let s3_rec = bridge.poll(7, &poll).unwrap();
                assert_eq!(s3_rec["commands"][0]["type"], "page_state");
                respond(
                    &mut poll,
                    &s3_rec["commands"][0]["id"],
                    json!({
                        "url": "https://app.example/submitted", "title": "Order Confirmed",
                        "frame": {"frameId": 0, "url": "https://app.example/submitted", "documentId": "doc-2"}
                    }),
                    Value::Null,
                    None,
                );

                // 4. browser_snapshot missing documentIdentity -> RejectedResult with v5.9.5 upgrade guidance
                let s4 = bridge.poll(7, &poll).unwrap();
                respond(
                    &mut poll,
                    &s4["commands"][0]["id"],
                    json!({
                        "url": PAGE, "title": "Form Page",
                        "frame": {"frameId": 0, "url": PAGE, "documentId": "doc-1"}
                    }),
                    Value::Null,
                    None,
                );
                let c4 = bridge.poll(7, &poll).unwrap();
                assert_eq!(c4["commands"][0]["type"], "page_snapshot");
                respond(
                    &mut poll,
                    &c4["commands"][0]["id"],
                    json!({
                        "value": {"url": PAGE, "title": "Form Page", "text": "old extension"}
                    }),
                    Value::Null,
                    None,
                );

                // 5. browser_close_tab refusal lists closable automation tabs
                let c5 = bridge.poll(7, &poll).unwrap();
                assert_eq!(c5["commands"][0]["type"], "list_tabs");
                respond(
                    &mut poll,
                    &c5["commands"][0]["id"],
                    json!([
                        {"id": 11, "title": "Research Tab", "url": PAGE, "automation": true, "isClient": false},
                        {"id": 99, "title": "My Bank", "url": "https://bank.example/", "automation": false, "isClient": false}
                    ]),
                    Value::Null,
                    None,
                );

                // 6. browser_research_page preserves full body and rejects cross_origin_redirect
                let c6 = bridge.poll(7, &poll).unwrap();
                assert_eq!(c6["commands"][0]["type"], "research_url");
                respond(
                    &mut poll,
                    &c6["commands"][0]["id"],
                    json!({
                        "url": PAGE,
                        "title": "Form Page",
                        "collectedText": "Full deep research body",
                        "research": {"stopReason": "complete", "pagesVisited": 2}
                    }),
                    Value::Null,
                    None,
                );

                let c7 = bridge.poll(7, &poll).unwrap();
                assert_eq!(c7["commands"][0]["type"], "research_url");
                respond(
                    &mut poll,
                    &c7["commands"][0]["id"],
                    json!({
                        "url": PAGE,
                        "title": "Redirected",
                        "research": {"stopReason": "cross_origin_redirect"}
                    }),
                    Value::Null,
                    None,
                );

                let _ = bridge.poll(7, &poll);
            })
        };

        let ready = Instant::now() + Duration::from_secs(5);
        while bridge.select_device(7, Some("laptop")).is_err() {
            assert!(Instant::now() < ready, "fixture browser did not register");
            thread::yield_now();
        }
        let browser = BrowserTools::for_turn(&bridge, &json!({})).unwrap();
        let cancel = CancelToken::new();

        // 1. Compile error -> Finished(is_error: true)
        let r1 = browser.run(
            7,
            "browser_execute_js",
            &json!({"tab_id": 11, "code": "const broken = ;"}),
            &cancel,
        );
        match r1 {
            ToolRun::Finished {
                output,
                is_error: true,
            } => {
                let v: Value = serde_json::from_str(&output).unwrap();
                assert_eq!(v["ok"], false);
                assert_eq!(v["phase"], "compile");
                assert_eq!(v["code"], "SyntaxError");
                assert_eq!(v["page"]["title"], "Form Page");
            }
            other => panic!("expected Finished(is_error: true) for compile error, got {other:?}"),
        }

        // 2. TARGET_DISABLED -> Finished(is_error: true, phase: precheck)
        let r2 = browser.run(
            7,
            "browser_click",
            &json!({"tab_id": 11, "selector": "#btn"}),
            &cancel,
        );
        match r2 {
            ToolRun::Finished {
                output,
                is_error: true,
            } => {
                let v: Value = serde_json::from_str(&output).unwrap();
                assert_eq!(v["phase"], "precheck");
                assert_eq!(v["code"], "TARGET_DISABLED");
                assert!(v["error"].as_str().unwrap().contains("disabled"));
            }
            other => panic!("expected Finished(is_error: true) for TARGET_DISABLED, got {other:?}"),
        }

        // 3. Write timeout -> LostAfterEntry WITH post-timeout page_state reconciliation!
        let r3 = browser.run(
            7,
            "browser_execute_js",
            &json!({"tab_id": 11, "expression": "submitForm()"}),
            &cancel,
        );
        match r3 {
            ToolRun::LostAfterEntry { detail } => {
                assert!(detail.contains("Post-timeout reconciliation"), "{detail}");
                assert!(detail.contains("Order Confirmed"), "{detail}");
                assert!(detail.contains("https://app.example/submitted"), "{detail}");
            }
            other => panic!("expected LostAfterEntry with reconciliation, got {other:?}"),
        }

        // 4. Snapshot missing documentIdentity -> Finished(is_error: true) with upgrade note
        let r4 = browser.run(7, "browser_snapshot", &json!({"tab_id": 11}), &cancel);
        match r4 {
            ToolRun::Finished {
                output,
                is_error: true,
            } => {
                assert!(output.contains("documentIdentity"), "{output}");
                assert!(output.contains("v5.9.5"), "{output}");
            }
            other => panic!(
                "expected Finished(is_error: true) for missing documentIdentity, got {other:?}"
            ),
        }

        // 5. Close user tab 99 -> RefusedBeforeEntry naming user tab & listing closable tab 11
        let r5 = browser.run(7, "browser_close_tab", &json!({"tab_id": 99}), &cancel);
        match r5 {
            ToolRun::RefusedBeforeEntry { reason } => {
                assert!(reason.contains("Only automation tabs"), "{reason}");
                assert!(reason.contains("My Bank"), "{reason}");
                assert!(reason.contains("tab_id=11"), "{reason}");
            }
            other => panic!("expected RefusedBeforeEntry for user tab, got {other:?}"),
        }

        // 6. Research preserves full body
        let r6 = browser.run(7, "browser_research_page", &json!({"url": PAGE}), &cancel);
        match r6 {
            ToolRun::Finished {
                output,
                is_error: false,
            } => {
                let v: Value = serde_json::from_str(&output).unwrap();
                assert_eq!(v["collectedText"], "Full deep research body");
                assert_eq!(v["research"]["pagesVisited"], 2);
            }
            other => panic!("expected full research result, got {other:?}"),
        }

        // 7. Research cross_origin_redirect fails closed
        let r7 = browser.run(7, "browser_research_page", &json!({"url": PAGE}), &cancel);
        match r7 {
            ToolRun::Finished {
                output,
                is_error: true,
            } => {
                assert!(output.contains("crossed its requested origin"), "{output}");
            }
            other => panic!("expected cross_origin_redirect to fail closed, got {other:?}"),
        }

        bridge.close();
        extension.join().unwrap();
        let _ = fs::remove_dir_all(&workspace);
    }

    #[test]
    fn live_headless_chromium_full_browser_tools_e2e_policy_cancel_and_reader() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicBool, Ordering};
        use tofu_browser::bridge::{CookiePresenceRequest, HEADLESS_DEVICE_ID};

        let Some(chromium) = managed_chromium(Path::new(".")) else {
            eprintln!(
                "SKIPPING live_headless_chromium_full_browser_tools_e2e: no managed Chromium"
            );
            return;
        };

        // Start a real local loopback HTTP fixture server serving:
        // - `/` : interactive HTML form + select + checkbox + JS submit handler + console.log + /api/ping fetch + Set-Cookie
        // - `/page2` : second page for navigation history (go_back / go_forward / reload)
        // - `/api/ping` : JSON response captured by CDP Network.*
        // - `/slow` : intentionally holds connection open to certify CancelToken cancellation
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let server = thread::spawn(move || {
            let mut slow_holders = Vec::new();
            while !stop_srv.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = [0u8; 4096];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let path = req
                            .lines()
                            .next()
                            .and_then(|l| l.split_whitespace().nth(1))
                            .unwrap_or("/");
                        if path == "/slow" {
                            // Hold socket open without sending headers until test stops.
                            slow_holders.push(stream);
                            continue;
                        }
                        let (content_type, extra_hdr, body) = match path {
                            "/api/ping" => (
                                "application/json",
                                "",
                                r#"{"ok":true,"pong":42}"#.to_owned(),
                            ),
                            "/page2" => (
                                "text/html; charset=utf-8",
                                "",
                                "<!doctype html><html><head><title>Page Two</title></head><body><h1>Second Fixture Page</h1><p>Navigation history works.</p></body></html>".to_owned(),
                            ),
                            _ => (
                                "text/html; charset=utf-8",
                                "Set-Cookie: tofu_e2e_sid=cookie_secret_999; Path=/\r\n",
                                format!(
                                    r#"<!doctype html>
<html>
<head><title>Tofu Headless E2E</title></head>
<body style="font-family:sans-serif;padding:24px;">
  <h1>Interactive Headless Fixture</h1>
  <p id="intro">Welcome to the extensionless Chromium CDP test.</p>
  <form id="demo-form">
    <label for="name-input">Full Name</label>
    <input id="name-input" name="fullName" type="text" placeholder="Enter name" />
    <label for="role-select">Role</label>
    <select id="role-select" name="role">
      <option value="viewer">Viewer</option>
      <option value="engineer">Engineer</option>
    </select>
    <label><input id="agree-cb" type="checkbox" /> Accept Terms</label>
    <button id="submit-btn" type="submit">Submit Form</button>
  </form>
  <a id="page2-link" href="http://{addr}/page2">Go to Page Two</a>
  <div id="result-banner" style="display:none;margin-top:12px;"></div>
  <script>
    console.log('fixture page booted');
    document.getElementById('demo-form').addEventListener('submit', async (ev) => {{
      ev.preventDefault();
      const name = document.getElementById('name-input').value;
      const role = document.getElementById('role-select').value;
      const agreed = document.getElementById('agree-cb').checked;
      const ping = await fetch('/api/ping').then(r => r.json());
      const banner = document.getElementById('result-banner');
      banner.style.display = 'block';
      banner.textContent = 'Submitted: ' + name + ' | ' + role + ' | agreed=' + agreed + ' | pong=' + ping.pong;
      console.log('form submitted: ' + name + ' (' + role + ')');
    }});
  </script>
</body>
</html>"#
                                ),
                            ),
                        };
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\n{extra_hdr}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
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
            drop(slow_holders);
        });

        let workspace = std::env::temp_dir().join(format!(
            "tofu-headless-e2e-{}-{}",
            std::process::id(),
            now_unix_ms_i64()
        ));
        let _ = fs::remove_dir_all(&workspace);
        fs::create_dir_all(&workspace).unwrap();

        // Start with read denial on `localhost` and NO write grant for `127.0.0.1` yet!
        let write_policy = |with_write_grant: bool| {
            let grants = if with_write_grant {
                json!([{
                    "domain": "127.0.0.1",
                    "client_id": "headless",
                    "profile": "headless",
                    "granted_by": "7",
                    "granted_at": 1.0,
                    "last_used_at": 1.0,
                }])
            } else {
                json!([])
            };
            fs::write(
                workspace.join("browser_access.json"),
                json!({
                    "users": {
                        "7": {
                            "read_denied_domains": ["localhost"],
                            "write_grants": grants
                        }
                    }
                })
                .to_string(),
            )
            .unwrap();
        };
        write_policy(false);

        let bridge = BrowserBridge::with_headless_executable(workspace.clone(), Some(chromium));
        let browser = BrowserTools::for_turn(&bridge, &json!({})).unwrap();
        let cancel = CancelToken::new();

        // Verify browser tools are advertised with ZERO Chrome extension installed!
        let mut advertised = Vec::new();
        browser.advertise(7, &mut advertised);
        assert!(
            advertised
                .iter()
                .any(|s| s["function"]["name"] == "browser_navigate"),
            "headless Chromium must advertise browser tools without an extension"
        );
        // Lazy loading: advertise NEVER spawns Chromium.
        assert!(!bridge.headless_active(7));

        // 0. Access-policy read denial enforced identically on headless CDP!
        let denied_nav = browser.run(
            7,
            "browser_navigate",
            &json!({"url": format!("http://localhost:{}/", addr.port())}),
            &cancel,
        );
        match denied_nav {
            ToolRun::RefusedBeforeEntry { reason } => {
                assert!(reason.contains("read access denied"), "{reason}");
            }
            other => panic!("expected read refusal on denied domain, got {other:?}"),
        }
        assert!(
            !bridge.headless_active(7),
            "refused navigate must never spawn Chromium"
        );

        // 1. Cold launch + browser_navigate
        let t0 = Instant::now();
        let nav_json = browser_json(browser.run(
            7,
            "browser_navigate",
            &json!({"url": format!("http://{addr}/")}),
            &cancel,
        ))
        .expect("browser_navigate succeeded");
        let cold_nav_ms = t0.elapsed().as_millis();
        let tab_id = nav_json["id"].as_u64().expect("tab id");
        assert_eq!(nav_json["title"], "Tofu Headless E2E");
        assert!(bridge.headless_active(7));
        let profile_path = bridge.headless_profile_path(7).expect("profile path");

        // 2. browser_list_tabs
        let tabs_json =
            browser_json(browser.run(7, "browser_list_tabs", &json!({}), &cancel)).unwrap();
        assert_eq!(tabs_json["client_id"], HEADLESS_DEVICE_ID);
        assert_eq!(tabs_json["profile"], HEADLESS_DEVICE_ID);
        assert_eq!(tabs_json["automation_tab_ids"], json!([tab_id]));

        // 3. browser_get_text (+ include_records)
        let text_json = browser_json(browser.run(
            7,
            "browser_get_text",
            &json!({"tab_id": tab_id, "include_records": true}),
            &cancel,
        ))
        .unwrap();
        assert!(
            text_json["text"]
                .as_str()
                .unwrap()
                .contains("Interactive Headless Fixture"),
            "{text_json}"
        );
        assert_eq!(text_json["record_observation"]["status"], "captured");
        assert!(text_json["record_observation"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["url"].as_str().unwrap_or("").ends_with("/page2")));

        // 4. browser_snapshot (compact SoM) & browser_get_elements (detailed)
        let t_snap = Instant::now();
        let snap_compact =
            browser_json(browser.run(7, "browser_snapshot", &json!({"tab_id": tab_id}), &cancel))
                .unwrap();
        let snap_ms = t_snap.elapsed().as_millis();
        assert_eq!(snap_compact["format"], "compact");
        assert!(snap_compact["text"]
            .as_str()
            .unwrap()
            .contains("Submit Form"));
        assert!(snap_compact["documentIdentity"]["documentId"]
            .as_str()
            .is_some_and(|s| !s.is_empty()));

        let detailed = browser_json(browser.run(
            7,
            "browser_get_elements",
            &json!({"tab_id": tab_id}),
            &cancel,
        ))
        .unwrap();
        let elems = detailed["elements"].as_array().unwrap();
        let input_ref = elems
            .iter()
            .find(|e| e["name"] == "fullName")
            .and_then(|e| e["ref"].as_str())
            .expect("fullName input ref")
            .to_owned();
        let submit_ref = elems
            .iter()
            .find(|e| e["tag"] == "button")
            .and_then(|e| e["ref"].as_str())
            .expect("submit button ref")
            .to_owned();

        // 5. Write-grant enforcement: WITHOUT grant, browser_type & browser_click are REFUSED!
        let write_refused = browser.run(
            7,
            "browser_type",
            &json!({"tab_id": tab_id, "ref": input_ref, "text": "Ada Lovelace"}),
            &cancel,
        );
        match write_refused {
            ToolRun::RefusedBeforeEntry { reason } => {
                assert!(reason.contains("write access requires a grant"), "{reason}");
            }
            other => panic!("expected write refusal without grant, got {other:?}"),
        }

        // Now grant write access for ("127.0.0.1", "headless", "headless")!
        write_policy(true);

        // 6. browser_type (by ref) + browser_select_option + browser_check + browser_click (by ref)
        let typed = browser_json(browser.run(
            7,
            "browser_type",
            &json!({"tab_id": tab_id, "ref": input_ref, "text": "Ada Lovelace"}),
            &cancel,
        ))
        .unwrap();
        assert_eq!(typed["success"], true);

        let selected = browser_json(browser.run(
            7,
            "browser_select_option",
            &json!({"tab_id": tab_id, "selector": "#role-select", "value": "engineer"}),
            &cancel,
        ))
        .unwrap();
        assert_eq!(selected["selected"], json!(["engineer"]));

        let checked = browser_json(browser.run(
            7,
            "browser_check",
            &json!({"tab_id": tab_id, "text": "Accept Terms", "checked": true}),
            &cancel,
        ))
        .unwrap();
        assert_eq!(checked["value"]["checked"], true);

        let clicked = browser_json(browser.run(
            7,
            "browser_click",
            &json!({"tab_id": tab_id, "ref": submit_ref}),
            &cancel,
        ))
        .unwrap();
        assert_eq!(clicked["clicked"], true);

        // 7. browser_wait_for_selector (MutationObserver waits for async fetch + DOM banner reveal)
        let waited = browser_json(browser.run(
            7,
            "browser_wait_for_selector",
            &json!({"tab_id": tab_id, "selector": "#result-banner", "condition": "visible", "timeout": 5}),
            &cancel,
        ))
        .unwrap();
        assert_eq!(waited["found"], true);

        // Verify DOM mutation from form submission!
        let banner_text = browser_json(browser.run(
            7,
            "browser_get_text",
            &json!({"tab_id": tab_id, "selector": "#result-banner"}),
            &cancel,
        ))
        .unwrap();
        assert_eq!(
            banner_text["text"],
            "Submitted: Ada Lovelace | engineer | agreed=true | pong=42"
        );

        // 8. browser_screenshot -> valid PNG bytes staged into vision image sink!
        let t_shot = Instant::now();
        let mut staged_images: Vec<(String, MessageImage)> = Vec::new();
        let shot_run = browser.run_with_image_sink(
            7,
            "browser_screenshot",
            &json!({"tab_id": tab_id, "full_page": true}),
            &cancel,
            |label, img| staged_images.push((label, img)),
        );
        let shot_ms = t_shot.elapsed().as_millis();
        let shot_json = browser_json(shot_run).unwrap();
        assert_eq!(shot_json["ok"], true);
        assert_eq!(shot_json["visually_staged"], true);
        assert!(shot_json["bytes"].as_u64().unwrap() > 100);
        assert_eq!(staged_images.len(), 1);
        let png_bytes = staged_images[0].1.bytes().expect("raw png bytes");
        assert!(
            png_bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
            "screenshot must carry valid PNG signature"
        );

        // 9. browser_execute_js (async Promise + returnByValue)
        let js_res = browser_json(browser.run(
            7,
            "browser_execute_js",
            &json!({"tab_id": tab_id, "code": "await Promise.resolve({title: document.title, count: document.querySelectorAll('input').length})"}),
            &cancel,
        ))
        .unwrap();
        assert_eq!(js_res["ok"], true);
        assert_eq!(js_res["value"]["title"], "Tofu Headless E2E");
        assert_eq!(js_res["value"]["count"], 2);

        // 10. browser_get_console_logs & browser_get_network_requests
        let logs = browser_json(browser.run(
            7,
            "browser_get_console_logs",
            &json!({"tab_id": tab_id}),
            &cancel,
        ))
        .unwrap();
        let log_entries = logs["entries"].as_array().unwrap();
        assert!(
            log_entries.iter().any(|e| e["text"]
                .as_str()
                .unwrap_or("")
                .contains("form submitted: Ada Lovelace")),
            "expected live console log entry: {logs}"
        );

        let net = browser_json(browser.run(
            7,
            "browser_get_network_requests",
            &json!({"tab_id": tab_id}),
            &cancel,
        ))
        .unwrap();
        assert!(
            net["requests"].as_array().unwrap().iter().any(|r| r["url"]
                .as_str()
                .unwrap_or("")
                .ends_with("/api/ping")
                && r["status"] == 200),
            "expected live network request for /api/ping: {net}"
        );

        // 11. browser_get_cookies (values redacted) & bridge.cookie_presence
        let cookies = browser_json(browser.run(
            7,
            "browser_get_cookies",
            &json!({"domain": "127.0.0.1"}),
            &cancel,
        ))
        .unwrap();
        assert_eq!(cookies["values_redacted"], true);
        assert!(cookies["cookies"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["name"] == "tofu_e2e_sid" && c.get("value").is_none()));

        let presence = Arc::clone(&bridge)
            .cookie_presence(
                7,
                CookiePresenceRequest {
                    domain: "127.0.0.1".into(),
                    names: vec!["tofu_e2e_sid".into(), "absent_cookie".into()],
                    client_id: None,
                },
            )
            .unwrap();
        assert!(presence.has_cookies);
        assert_eq!(presence.matched, vec!["tofu_e2e_sid"]);

        // 12. History navigation: navigate -> /page2 -> go_back -> go_forward -> reload
        let nav2 = browser_json(browser.run(
            7,
            "browser_navigate",
            &json!({"tab_id": tab_id, "url": format!("http://{addr}/page2")}),
            &cancel,
        ))
        .unwrap();
        assert_eq!(nav2["title"], "Page Two");

        let back =
            browser_json(browser.run(7, "browser_go_back", &json!({"tab_id": tab_id}), &cancel))
                .unwrap();
        assert_eq!(back["title"], "Tofu Headless E2E");

        let fwd =
            browser_json(browser.run(7, "browser_go_forward", &json!({"tab_id": tab_id}), &cancel))
                .unwrap();
        assert_eq!(fwd["title"], "Page Two");

        let rel =
            browser_json(browser.run(7, "browser_reload", &json!({"tab_id": tab_id}), &cancel))
                .unwrap();
        assert_eq!(rel["reloaded"], true);

        // 13. CancelToken cancels an in-flight hanging navigation cleanly!
        let slow_cancel = CancelToken::new();
        let trigger_cancel = slow_cancel.clone();
        let browser_for_slow = browser.clone();
        let slow_url = format!("http://{addr}/slow");
        let slow_handle = thread::spawn(move || {
            browser_for_slow.run(
                7,
                "browser_navigate",
                &json!({"url": slow_url, "new_tab": true}),
                &slow_cancel,
            )
        });
        thread::sleep(Duration::from_millis(120));
        let t_cancel = Instant::now();
        trigger_cancel.cancel("test_cancel");
        let slow_res = slow_handle.join().unwrap();
        let cancel_ms = t_cancel.elapsed().as_millis();
        assert!(
            matches!(slow_res, ToolRun::Cancelled { entered: true }),
            "expected Cancelled for slow navigation, got {slow_res:?}"
        );
        assert!(
            cancel_ms < 2_000,
            "CancelToken wakeup took too long: {cancel_ms}ms"
        );

        // 14. Close the tab -> Chromium exits cleanly with zero leaked child processes!
        let closed =
            browser_json(browser.run(7, "browser_close_tab", &json!({"tab_id": tab_id}), &cancel))
                .unwrap();
        assert_eq!(closed["closed"], json!([tab_id]));
        assert!(
            !bridge.headless_active(7),
            "closing last tab must shut down headless Chromium"
        );

        // 15. ExtensionBrowserReader works out-of-the-box with zero Chrome extension!
        let reader = ExtensionBrowserReader::new(browser.clone());
        let page_text = reader
            .read_page(7, &format!("http://{addr}/page2"), &cancel)
            .expect("ExtensionBrowserReader succeeded via headless CDP");
        assert!(page_text.contains("Second Fixture Page"), "{page_text}");
        assert!(
            !bridge.headless_active(7),
            "ExtensionBrowserReader must leave zero running Chromium processes"
        );

        bridge.close();
        assert!(
            !profile_path.exists(),
            "disposable profile dir must be removed on bridge.close()"
        );

        #[cfg(target_os = "linux")]
        {
            let needle = format!("--user-data-dir={}", profile_path.display());
            let leaked: Vec<_> = fs::read_dir("/proc")
                .unwrap()
                .filter_map(Result::ok)
                .filter(|entry| {
                    fs::read(entry.path().join("cmdline"))
                        .ok()
                        .is_some_and(|raw| String::from_utf8_lossy(&raw).contains(&needle))
                })
                .collect();
            assert!(
                leaked.is_empty(),
                "zero leaked Chromium processes allowed, found {leaked:?}"
            );
        }

        eprintln!(
            "[LIVE HEADLESS CDP E2E METRICS] cold_launch_and_navigate={}ms snapshot={}ms screenshot={}ms ({} PNG bytes) cancel_wakeup={}ms",
            cold_nav_ms,
            snap_ms,
            shot_ms,
            png_bytes.len(),
            cancel_ms
        );

        stop.store(true, Ordering::Relaxed);
        let _ = server.join();
        let _ = fs::remove_dir_all(&workspace);
    }

    #[cfg(unix)]
    fn w32_run_nonblocking<T: Send + 'static>(
        fifo: &Path,
        label: &str,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        use std::os::unix::fs::OpenOptionsExt;
        let (tx, rx) = std::sync::mpsc::channel();
        thread::spawn(move || {
            let _ = tx.send(f());
        });
        match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(v) => v,
            Err(_) => {
                let _ = fs::OpenOptions::new()
                    .write(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(fifo);
                panic!("{label} blocked on FIFO");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn w32_browser_preview_and_settings_reject_symlink_fifo_and_oversize() {
        use std::os::unix::fs::symlink;
        use tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;

        let dir = tempfile::tempdir().expect("tempdir");
        let ws = dir.path().join("ws");
        fs::create_dir(&ws).unwrap();
        let cancel = CancelToken::new();
        let cfg = WebToolConfig::default();

        match run_browser_preview_page(
            &ws,
            &cfg,
            &json!({"path": "missing.html"}),
            &cancel,
            |_, _| {},
        ) {
            ToolRun::Finished {
                is_error: true,
                output,
            } => {
                assert!(
                    output.contains("browser_preview_page file not found"),
                    "{output}"
                );
            }
            other => panic!("expected not found, got {other:?}"),
        }

        let pipe_html = ws.join("pipe.html");
        assert!(std::process::Command::new("mkfifo")
            .arg(&pipe_html)
            .status()
            .unwrap()
            .success());
        let ws_bg = ws.clone();
        let pipe_res = w32_run_nonblocking(&pipe_html, "browser_preview_page fifo", move || {
            run_browser_preview_page(
                &ws_bg,
                &WebToolConfig::default(),
                &json!({"path": "pipe.html"}),
                &CancelToken::new(),
                |_, _| {},
            )
        });
        match pipe_res {
            ToolRun::Finished {
                is_error: true,
                output,
            } => {
                assert!(output.contains("failed reading"), "{output}");
            }
            other => panic!("expected read error for FIFO html, got {other:?}"),
        }

        let big_html = ws.join("big.html");
        fs::File::create(&big_html)
            .unwrap()
            .set_len((MAX_FRAME_BODY_BYTES + 1) as u64)
            .unwrap();
        match run_browser_preview_page(&ws, &cfg, &json!({"path": "big.html"}), &cancel, |_, _| {})
        {
            ToolRun::Finished {
                is_error: true,
                output,
            } => {
                assert!(output.contains("exceeds maximum size"), "{output}");
            }
            other => panic!("expected oversize html error, got {other:?}"),
        }

        let settings_real = dir.path().join("settings-real.json");
        fs::write(
            &settings_real,
            r#"{"search":{"fetch_skip_domains":["blocked.example"]}}"#,
        )
        .unwrap();
        let settings_link = dir.path().join("settings-link.json");
        symlink(&settings_real, &settings_link).unwrap();
        let settings_fifo = dir.path().join("settings.fifo");
        assert!(std::process::Command::new("mkfifo")
            .arg(&settings_fifo)
            .status()
            .unwrap()
            .success());
        let settings_big = dir.path().join("settings-big.json");
        let prefix = br#"{"search":{"fetch_skip_domains":["blocked.example"]}"#;
        let mut big_json = Vec::with_capacity(MAX_FRAME_BODY_BYTES + 1);
        big_json.extend_from_slice(prefix);
        big_json.resize(MAX_FRAME_BODY_BYTES, b' ');
        big_json.push(b'}');
        fs::write(&settings_big, &big_json).unwrap();

        let cancelled = CancelToken::new();
        cancelled.cancel("test");
        let url_args = json!({"url": "https://blocked.example/file.bin"});
        let real_cfg = WebToolConfig {
            fetch_quality_settings: Some(settings_real),
            ..WebToolConfig::default()
        };
        assert!(matches!(
            run_browser_preview_page(&ws, &real_cfg, &url_args, &cancelled, |_, _| {}),
            ToolRun::RefusedBeforeEntry { .. }
        ));
        assert!(matches!(
            run_browser_download_url_to_server(&ws, 7, &real_cfg, None, &url_args, &cancelled),
            ToolRun::RefusedBeforeEntry { .. }
        ));

        for (label, path) in [("symlink", settings_link), ("oversize", settings_big)] {
            let c = WebToolConfig {
                fetch_quality_settings: Some(path),
                ..WebToolConfig::default()
            };
            assert!(
                matches!(
                    run_browser_preview_page(&ws, &c, &url_args, &cancelled, |_, _| {}),
                    ToolRun::Cancelled { entered: true }
                ),
                "preview must ignore {label} settings"
            );
            assert!(
                matches!(
                    run_browser_download_url_to_server(&ws, 7, &c, None, &url_args, &cancelled),
                    ToolRun::Cancelled { entered: true }
                ),
                "download must ignore {label} settings"
            );
        }

        for mode in ["preview", "download"] {
            let ws_bg = ws.clone();
            let fifo_bg = settings_fifo.clone();
            let args_bg = url_args.clone();
            let res = w32_run_nonblocking(&settings_fifo, mode, move || {
                let c = WebToolConfig {
                    fetch_quality_settings: Some(fifo_bg),
                    ..WebToolConfig::default()
                };
                let tok = CancelToken::new();
                tok.cancel("test");
                if mode == "preview" {
                    run_browser_preview_page(&ws_bg, &c, &args_bg, &tok, |_, _| {})
                } else {
                    run_browser_download_url_to_server(&ws_bg, 7, &c, None, &args_bg, &tok)
                }
            });
            assert!(
                matches!(res, ToolRun::Cancelled { entered: true }),
                "{mode}: {res:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn w32_browser_download_stages_atomically_hashes_and_refuses_symlinks() {
        use std::io::Write as _;
        use std::net::{TcpListener, TcpStream};
        use std::os::unix::fs::{symlink, PermissionsExt};

        let dir = tempfile::tempdir().expect("tempdir");
        let ws = dir.path().join("ws");
        fs::create_dir(&ws).unwrap();
        let payload = b"hello browser download";
        let expected_sha = hex::encode(Sha256::digest(payload));

        let spawn_once = || {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let handle = thread::spawn(move || {
                if let Ok((mut s, _)) = listener.accept() {
                    let mut req = [0u8; 2048];
                    let _ = s.read(&mut req);
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        payload.len()
                    );
                    let _ = s.write_all(hdr.as_bytes());
                    let _ = s.write_all(payload);
                    let _ = s.flush();
                }
            });
            (addr, handle)
        };

        let cancel = CancelToken::new();
        let cfg = WebToolConfig {
            allow_private_ips: true,
            ..WebToolConfig::default()
        };

        let (addr1, srv1) = spawn_once();
        let ok_url = format!("http://{addr1}/ok.bin");
        let res = run_browser_download_url_to_server(
            &ws,
            7,
            &cfg,
            None,
            &json!({"url": ok_url}),
            &cancel,
        );
        let _ = srv1.join();
        let ToolRun::Finished {
            is_error: false,
            output,
        } = res
        else {
            panic!("expected successful download, got {res:?}");
        };
        let doc: Value = serde_json::from_str(&output).unwrap();
        assert_eq!(doc["bytes"], payload.len());
        assert_eq!(doc["sha256"], expected_sha);
        let staged_ok = std::path::PathBuf::from(doc["path"].as_str().unwrap());
        assert_eq!(fs::read(&staged_ok).unwrap(), payload);
        assert_eq!(
            fs::metadata(&staged_ok).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let (addr2, srv2) = spawn_once();
        let link_url = format!("http://{addr2}/link.bin");
        let link_hash = hex::encode(Sha256::digest(link_url.as_bytes()));
        let staging_dir = ws.join(".tofu-staging");
        let victim = dir.path().join("victim.bin");
        fs::write(&victim, b"keep").unwrap();
        let staged_link = staging_dir.join(format!("{}-link.bin", &link_hash[..12]));
        symlink(&victim, &staged_link).unwrap();
        let res = run_browser_download_url_to_server(
            &ws,
            7,
            &cfg,
            None,
            &json!({"url": link_url}),
            &cancel,
        );
        let _ = TcpStream::connect(addr2);
        let _ = srv2.join();
        assert!(
            matches!(res, ToolRun::Finished { is_error: true, .. }),
            "{res:?}"
        );
        assert!(fs::symlink_metadata(&staged_link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read(&victim).unwrap(), b"keep");

        // Fallback path uses write_private_bytes_atomic (refuses symlink, sets 0o600).
        let fb_link_url = "http://127.0.0.1:1/fb-link.bin";
        let fb_hash = hex::encode(Sha256::digest(fb_link_url.as_bytes()));
        let victim2 = dir.path().join("victim2.bin");
        fs::write(&victim2, b"keep2").unwrap();
        let fb_staged_link = staging_dir.join(format!("{}-fb-link.bin", &fb_hash[..12]));
        symlink(&victim2, &fb_staged_link).unwrap();

        let bridge = BrowserBridge::new(ws.clone());
        let b_bg = Arc::clone(&bridge);
        let ext = thread::spawn(move || {
            let mut poll = json!({"clientId":"dl","profile":"work","protocolVersion":2,
                "capabilities":["read","downloads"],"results":[]});
            for _ in 0..2 {
                let Ok(resp) = b_bg.poll(7, &poll) else {
                    break;
                };
                let Some(cmd) = resp["commands"].as_array().and_then(|a| a.first()) else {
                    break;
                };
                poll["results"] =
                    json!([{"id": cmd["id"], "error": null, "result": {"dataBase64": "YWJj"}}]);
            }
            let _ = b_bg.poll(7, &poll);
        });
        let ready = Instant::now() + Duration::from_secs(5);
        while bridge.select_device(7, Some("dl")).is_err() {
            assert!(Instant::now() < ready, "fixture browser did not register");
            thread::yield_now();
        }
        let bt = BrowserTools::for_turn(&bridge, &json!({})).unwrap();
        let deny_cfg = WebToolConfig {
            allow_private_ips: false,
            ..WebToolConfig::default()
        };

        let fb_err = run_browser_download_url_to_server(
            &ws,
            7,
            &deny_cfg,
            Some(&bt),
            &json!({"url": fb_link_url}),
            &cancel,
        );
        let fb_ok = run_browser_download_url_to_server(
            &ws,
            7,
            &deny_cfg,
            Some(&bt),
            &json!({"url": "http://127.0.0.1:1/fb-ok.bin"}),
            &cancel,
        );
        bridge.close();
        let _ = ext.join();

        assert!(
            matches!(fb_err, ToolRun::Finished { is_error: true, .. }),
            "{fb_err:?}"
        );
        assert!(fs::symlink_metadata(&fb_staged_link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read(&victim2).unwrap(), b"keep2");
        let ToolRun::Finished {
            is_error: false,
            output,
        } = fb_ok
        else {
            panic!("expected fallback download ok, got {fb_ok:?}");
        };
        let doc: Value = serde_json::from_str(&output).unwrap();
        let fb_ok_path = std::path::PathBuf::from(doc["path"].as_str().unwrap());
        assert_eq!(fs::read(&fb_ok_path).unwrap(), b"abc");
        assert_eq!(
            fs::metadata(&fb_ok_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let tmps: Vec<_> = fs::read_dir(&staging_dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(tmps.is_empty(), "leftover temps: {tmps:?}");
    }
}
