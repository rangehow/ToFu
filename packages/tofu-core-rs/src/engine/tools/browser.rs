//! Browser tools execute against the live browser owner, with engine-owned
//! cancellation and exact owner, device, tab and Chrome document targeting.
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tofu_browser::bridge::{BridgePort, BrowserBridge, CommandAccess, CommandError, Device};
use tofu_browser::content::observed_url_str_with_policy;
use tofu_browser::network_evidence::{redact_json, redact_text, redact_url_str};

use super::super::{
    cancel::CancelToken,
    types::{MessageImage, ToolRun},
};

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
        let _ = self
            .tools
            .run(owner, "browser_close", &json!({"tab_id": tab_id}), cancel);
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

pub(crate) fn specifications() -> Vec<(&'static str, Value)> {
    let mut tools = Vec::new();
    for (name, description, extra, required) in [
        ("browser_list_tabs", "List authorized tabs on the selected paired browser. Use a returned tab ID to identify a specific page.", json!({}), json!([])),
        ("browser_snapshot", "Read a compact viewport snapshot with actionable references. Use scope document for controls outside the viewport.", json!({
            "scope":{"type":"string","enum":["viewport","document"]},
            "format":{"type":"string","enum":["compact","detailed"]},
            "frame_id":{"type":"integer","minimum":0}
        }), json!([])),
        ("browser_get_text", "Read visible text in the paired browser, including pages in the current logged-in session. Request include_records to discover candidate detail pages from a rendered list.", json!({
            "selector":{"type":"string"},"frame_id":{"type":"integer","minimum":0},
            "include_records":{"type":"boolean","description":"Include candidate titles, URLs and snippets from the current document or the first element matching selector. Read the detail pages to verify the candidates."}
        }), json!([])),
        ("browser_navigate", "Open an HTTP(S) page in an automation tab, or navigate the explicitly given tab.", json!({"url":{"type":"string"}}), json!(["url"])),
        ("browser_click", "Click a snapshot reference, CSS selector, or viewport (x, y) coordinate on an explicitly identified page. Requires a browser write grant.", json!({
            "ref":{"type":"string"},"selector":{"type":"string"},
            "x":{"type":"number","minimum":0},"y":{"type":"number","minimum":0},
            "frame_id":{"type":"integer","minimum":0}
        }), json!([])),
        ("browser_type", "Replace a field's text by snapshot reference or CSS selector. Requires a browser write grant.", json!({
            "ref":{"type":"string"},"selector":{"type":"string"},"text":{"type":"string"},"frame_id":{"type":"integer","minimum":0}
        }), json!(["text"])),
        ("browser_scroll", "Scroll the page or bring a selector into view on an authorized tab. Requires a browser write grant.", json!({
            "direction":{"type":"string","enum":["up","down","top","bottom","left","right"]},
            "amount":{"type":"integer","minimum":1},
            "selector":{"type":"string"},
            "frame_id":{"type":"integer","minimum":0}
        }), json!([])),
        ("browser_screenshot", "Capture a background CDP screenshot (viewport or full-page) of an authorized tab without stealing focus.", json!({
            "full_page":{"type":"boolean"},
            "format":{"type":"string","enum":["png","jpeg","webp"]},
            "quality":{"type":"integer","minimum":1,"maximum":100}
        }), json!([])),
        ("browser_press_key", "Send a keyboard key or shortcut (e.g. Enter, Escape, Tab, Control+a) to the page or target element. Requires a browser write grant.", json!({
            "keys":{"type":"string"},"ref":{"type":"string"},"selector":{"type":"string"},"frame_id":{"type":"integer","minimum":0}
        }), json!(["keys"])),
        ("browser_select_option", "Select an option on a <select> dropdown by snapshot reference or CSS selector. Requires a browser write grant.", json!({
            "ref":{"type":"string"},"selector":{"type":"string"},"value":{"type":"string"},"frame_id":{"type":"integer","minimum":0}
        }), json!(["value"])),
        ("browser_wait", "Wait for a CSS selector on the target page to become visible, hidden, attached, or detached.", json!({
            "selector":{"type":"string"},
            "condition":{"type":"string","enum":["visible","hidden","attached","detached"]},
            "timeout":{"type":"number","minimum":0.5,"maximum":60},
            "frame_id":{"type":"integer","minimum":0}
        }), json!(["selector"])),
        ("browser_execute_js", "Evaluate a scoped JavaScript expression in the target frame with structured args. Requires a browser write grant.", json!({
            "expression":{"type":"string"},
            "args":{"type":"object"},
            "frame_id":{"type":"integer","minimum":0}
        }), json!(["expression"])),
        ("browser_drag", "Drag pointer from (from_x, from_y) to (to_x, to_y) in viewport coordinates (e.g. sliders, canvas, kanban cards). Requires a browser write grant.", json!({
            "from_x":{"type":"number","minimum":0},"from_y":{"type":"number","minimum":0},
            "to_x":{"type":"number","minimum":0},"to_y":{"type":"number","minimum":0},
            "steps":{"type":"integer","minimum":1,"maximum":30},
            "frame_id":{"type":"integer","minimum":0}
        }), json!(["from_x","from_y","to_x","to_y"])),
        ("browser_som_overlay", "Toggle high-contrast numbered Set-of-Mark (SoM) visual badges over interactive elements so screenshots map directly to data-tofu-ref IDs and coordinates.", json!({
            "show":{"type":"boolean"},
            "max_elements":{"type":"integer","minimum":1,"maximum":250},
            "frame_id":{"type":"integer","minimum":0}
        }), json!([])),
        ("browser_close", "Close a tab created for automation on this browser.", json!({}), json!(["tab_id"])),
    ] {
        let mut properties = extra.as_object().expect("browser schema properties").clone();
        properties.insert("client_id".into(), json!({"type":"string"}));
        if name != "browser_list_tabs" {
            properties.insert("tab_id".into(), json!({"type":"integer","minimum":1}));
        }
        tools.push((name, json!({"type":"function","function":{
            "name":name,"description":description,
            "parameters":{"type":"object","properties":properties,"required":required}
        }})));
    }
    tools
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
            self.bridge
                .status(owner)
                .ok()
                .and_then(|status| {
                    status["clients"]
                        .as_array()
                        .map(|clients| !clients.is_empty())
                })
                .unwrap_or(false)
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
        let token = cancel.clone();
        let window = if matches!(
            command,
            "navigate" | "create_tab" | "read_tab" | "screenshot_tab"
        ) {
            60
        } else {
            30
        };
        let ticket = self.bridge.enqueue(
            device,
            command,
            capability,
            params,
            access,
            Duration::from_secs(window),
            Arc::new(move || token.is_cancelled()),
        )?;
        let _guard = cancel.on_cancel(ticket.cancellation());
        ticket.wait()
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
            "browser_snapshot" => "snapshot",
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
            "browser_type" => "fill",
            "browser_scroll" => "scroll",
            "browser_screenshot" => "screenshot",
            "browser_press_key" => "press",
            "browser_select_option" => "select",
            "browser_wait" => "wait",
            "browser_drag" => "drag",
            "browser_som_overlay" => "som_overlay",
            "browser_execute_js" | "browser_eval" => "execute",
            _ => return Err(refusal("Browser tool has no live command.")),
        };
        let mut args = args.clone();
        if method == "snapshot" && args["format"].is_null() {
            args["format"] = json!("compact");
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
            "drag" => ("page_drag", "click"),
            "som_overlay" => ("page_som_overlay", "snapshot"),
            "execute" => ("page_execute", "execute"),
            _ => unreachable!(),
        };
        let write = plan["access"].as_str() == Some("write");
        let access = CommandAccess {
            read_urls: vec![parent_url.to_owned(), frame_url.to_owned()],
            write_url: write.then(|| frame_url.to_owned()),
        };
        let mut result = self.command(device, command, capability, params, access, cancel)?;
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
                return Err(CommandError::Extension);
            }
            return Ok(match method {
                "fill" => json!({"success":value["success"].as_bool().unwrap_or(false)}),
                "click" => json!({"clicked":value["clicked"].as_bool().unwrap_or(false)}),
                "scroll" => redact_json(value, 4_000),
                "drag" => redact_json(value, 4_000),
                _ => redact_json(value, 10_000),
            });
        }
        if method == "screenshot" {
            let data_url = result["dataUrl"]
                .as_str()
                .or_else(|| result["data_url"].as_str())
                .unwrap_or_default();
            let format = result["format"].as_str().unwrap_or("png");
            let redacted_url = redact_url_str(frame_url);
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
                "url": redacted_url,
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
            return Ok(redact_json(payload, 32_000));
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
            if identity["tabId"] != json!(tab_id)
                || identity["frameId"] != json!(frame)
                || identity["documentId"] != frame_state["documentId"]
            {
                return Err(refusal(
                    "The snapshot did not come from the authorized document.",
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
        let explicit_device = args["client_id"].as_str();
        if !args["client_id"].is_null() && explicit_device.is_none_or(str::is_empty) {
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
            return Ok(json!({"client_id":device.id,"profile":device.profile,"tabs":tabs}));
        }

        if matches!(name, "browser_navigate" | "browser_open") {
            let url = http_url(&args["url"])?;
            let mut access = CommandAccess {
                read_urls: vec![url.to_owned()],
                write_url: None,
            };
            let (command, capability, params) = if let Some(tab_id) = tab {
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
                    json!({"tabId":tab_id,"url":url,"waitForLoad":true}),
                )
            } else {
                (
                    "create_tab",
                    "tabs",
                    json!({"url":url,"active":false,"waitForLoad":true}),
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

        let tab_id = match tab {
            Some(value) => value,
            None => {
                let tabs = self.tabs(&device, cancel)?;
                let mut owned = tabs
                    .iter()
                    .filter(|row| row["automation"] == true && row["isClient"] != true);
                match (owned.next(), owned.next()) {
                    (Some(row), None) => {
                        id(&row["id"])?.ok_or_else(|| refusal("Invalid browser tab ID."))?
                    }
                    _ => {
                        return Err(refusal(
                            "Run browser_list_tabs and pass the intended tab_id.",
                        ))
                    }
                }
            }
        };
        if name == "browser_close" {
            if !self.tabs(&device, cancel)?.iter().any(|row| {
                row["id"] == json!(tab_id) && row["automation"] == true && row["isClient"] != true
            }) {
                return Err(refusal("Only automation tabs may be closed by this tool."));
            }
            return self.command(
                &device,
                "close_tab",
                "tabs",
                json!({"tabId":tab_id}),
                CommandAccess::default(),
                cancel,
            );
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
            Ok(result) => ToolRun::Finished { output: result.to_string(), is_error: false },
            Err(CommandError::Refused(reason)) => ToolRun::RefusedBeforeEntry { reason },
            Err(CommandError::Cancelled { entered }) => ToolRun::Cancelled { entered },
            Err(CommandError::Lost(detail)) => ToolRun::LostAfterEntry { detail },
            Err(CommandError::RejectedResult(output)) => ToolRun::Finished {output, is_error:true},
            Err(CommandError::Extension) => ToolRun::LostAfterEntry {
                detail: "The extension did not confirm the browser command. Inspect the page before retrying.".into(),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{ports::ToolPort, tools::ProductionToolPort, types::ToolCall};
    use std::{fs, thread, time::Instant};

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
}
