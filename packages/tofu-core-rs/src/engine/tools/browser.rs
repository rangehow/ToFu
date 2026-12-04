//! Browser tools execute against the live browser owner, with engine-owned
//! cancellation and exact owner, device, tab and Chrome document targeting.
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tofu_browser::bridge::{BridgePort, BrowserBridge, CommandAccess, CommandError, Device};
use tofu_browser::network_evidence::{redact_json, redact_text, redact_url_str};

use super::super::{cancel::CancelToken, types::ToolRun};

pub struct BrowserTools {
    pub bridge: Arc<BrowserBridge>,
    pub preferred_device: Option<String>,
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
        ("browser_get_text", "Read visible text in the paired browser, including pages in the current logged-in session.", json!({
            "selector":{"type":"string"},"frame_id":{"type":"integer","minimum":0}
        }), json!([])),
        ("browser_navigate", "Open an HTTP(S) page in an automation tab, or navigate the explicitly given tab.", json!({"url":{"type":"string"}}), json!(["url"])),
        ("browser_click", "Click a snapshot reference or CSS selector on an explicitly identified page. Requires a browser write grant.", json!({
            "ref":{"type":"string"},"selector":{"type":"string"},"frame_id":{"type":"integer","minimum":0}
        }), json!([])),
        ("browser_type", "Replace a field's text by snapshot reference or CSS selector. Requires a browser write grant.", json!({
            "ref":{"type":"string"},"selector":{"type":"string"},"text":{"type":"string"},"frame_id":{"type":"integer","minimum":0}
        }), json!(["text"])),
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
        let window = if matches!(command, "navigate" | "create_tab" | "read_tab") {
            35
        } else {
            25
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
            "execute" => ("page_execute", "execute"),
            _ => unreachable!(),
        };
        let write = plan["access"].as_str() == Some("write");
        let access = CommandAccess {
            read_urls: vec![parent_url.to_owned(), frame_url.to_owned()],
            write_url: write.then(|| frame_url.to_owned()),
        };
        let result = self.command(device, command, capability, params, access, cancel)?;
        if !self.bridge.read_allowed(owner, parent_url)
            || !self.bridge.read_allowed(owner, frame_url)
        {
            return Err(refusal(
                "Browser read access was revoked before the result was accepted.",
            ));
        }
        if write {
            let value = &result["value"];
            if value["error"].is_string() {
                return Err(CommandError::Extension);
            }
            return Ok(match method {
                "fill" => json!({"success":value["success"].as_bool().unwrap_or(false)}),
                "click" => json!({"clicked":value["clicked"].as_bool().unwrap_or(false)}),
                _ => redact_json(value, 10_000),
            });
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
            return Ok(redact_json(observed, 60_000));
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
        Ok(
            json!({"url":redact_url_str(actual),"title":redact_text(observed["title"].as_str().unwrap_or_default()),
            "text":redact_text(&text.chars().take(60_000).collect::<String>()),
            "truncated":observed["contentSnapshot"]["truncated"].as_bool().unwrap_or(false)}),
        )
    }

    fn perform(
        &self,
        owner: u64,
        name: &str,
        args: &Value,
        cancel: &CancelToken,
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
        self.observe_or_act(owner, &device, name, tab_id, args, cancel)
    }

    pub fn run(&self, owner: u64, name: &str, args: &Value, cancel: &CancelToken) -> ToolRun {
        match self.perform(owner, name, args, cancel) {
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
