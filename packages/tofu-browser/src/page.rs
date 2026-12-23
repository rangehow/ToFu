//! Pure-Rust command planner, frame-authority validator, and receipt helpers for `packages/tofu-browser/src`.

use serde_json::{json, Map, Value};

use crate::error::BrowserError;
use crate::network_evidence::redact_json_with_snapshot_elements;
use crate::url_util::val_to_str;

const SNAPSHOT_TOOL_TEXT_CHARS: usize = 60_000;

/// Sanitize a verified document receipt and describe the entries the tool
/// actually returns, including any losses to the tool's output budget.
pub fn snapshot_tool_output(mut snapshot: Value, max_elements: usize) -> Value {
    let compact = snapshot["format"] == "compact";
    let observed_count = if compact {
        match snapshot.get_mut("text") {
            Some(Value::String(text)) => {
                let count = text.lines().count();
                if let Some((offset, character)) = text.char_indices().nth(SNAPSHOT_TOOL_TEXT_CHARS)
                {
                    let last_line_end = if character == '\n' {
                        offset
                    } else {
                        text[..offset].rfind('\n').unwrap_or(0)
                    };
                    text.truncate(last_line_end);
                }
                Some(count)
            }
            _ => None,
        }
    } else {
        snapshot["elements"].as_array().map(Vec::len)
    };

    let mut output = redact_json_with_snapshot_elements(
        &snapshot,
        SNAPSHOT_TOOL_TEXT_CHARS,
        (!compact).then_some(max_elements),
    );
    if let Some(observed_count) = observed_count {
        let returned_count = if compact {
            output["text"]
                .as_str()
                .map_or(0, |text| text.lines().count())
        } else {
            output["elements"].as_array().map_or(0, Vec::len)
        };
        output["count"] = json!(returned_count);
        output["truncated"] = json!(
            snapshot["truncated"] == true
                || observed_count > returned_count
                || snapshot["count"]
                    .as_u64()
                    .is_some_and(|reported| reported > returned_count as u64)
        );
    }
    output
}

fn is_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0) != 0.0,
        Some(Value::Bool(true)) => true,
    }
}

fn target_params(args: &Value, required: bool) -> Result<Map<String, Value>, BrowserError> {
    let mut out = Map::new();
    let ref_val = args.get("ref").and_then(Value::as_str).unwrap_or("");
    let sel_val = args.get("selector").and_then(Value::as_str).unwrap_or("");
    if !ref_val.is_empty() {
        out.insert("ref".into(), Value::String(ref_val.to_owned()));
    } else if !sel_val.is_empty() {
        out.insert("selector".into(), Value::String(sel_val.to_owned()));
    } else if required {
        return Err(BrowserError::value_error("selector or ref is required"));
    }
    Ok(out)
}

fn maybe_add_frame_id(params: &mut Map<String, Value>, args: &Value) {
    if let Some(fid) = args.get("frame_id").and_then(Value::as_i64) {
        params.insert("frameId".into(), json!(fid));
    }
}

pub fn validate_frame_state(state: &Value, frame_id: i64) -> Result<Value, BrowserError> {
    let fail = || BrowserError::command_error("Cannot verify target frame document");
    let Some(smap) = state.as_object() else {
        return Err(fail());
    };
    if is_truthy(smap.get("stateError")) {
        return Err(fail());
    }
    let Some(frame) = smap.get("frame").and_then(Value::as_object) else {
        return Err(fail());
    };
    let fid_ok =
        matches!(frame.get("frameId"), Some(Value::Number(n)) if n.as_i64() == Some(frame_id));
    let url_ok = frame
        .get("url")
        .and_then(Value::as_str)
        .is_some_and(|u| u.starts_with("https://") || u.starts_with("http://"));
    let doc_ok = frame
        .get("documentId")
        .and_then(Value::as_str)
        .is_some_and(|d| !d.is_empty());
    if !(fid_ok && url_ok && doc_ok) {
        return Err(fail());
    }
    Ok(Value::Object(frame.clone()))
}

pub fn pick_active_tab(tabs: &Value) -> Result<Value, BrowserError> {
    let Some(arr) = tabs.as_array() else {
        return Err(BrowserError::command_error(
            "Browser has no active page tab",
        ));
    };
    for row in arr {
        if is_truthy(row.get("active")) {
            if let Some(id) = row.get("id").and_then(Value::as_i64) {
                return Ok(json!({
                    "id": id,
                    "url": val_to_str(row.get("url")),
                }));
            }
        }
    }
    Err(BrowserError::command_error(
        "Browser has no active page tab",
    ))
}

pub fn validate_research_result(result: &Value) -> Result<Value, BrowserError> {
    if let Some(m) = result.as_object() {
        let stop_reason = m
            .get("research")
            .and_then(Value::as_object)
            .and_then(|r| r.get("stopReason"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if stop_reason == "cross_origin_redirect" {
            return Err(BrowserError::adapter_execution(
                "access_denied",
                "Browser research crossed its requested origin",
                false,
                None,
            ));
        }
        if is_truthy(m.get("url")) {
            return Ok(json!({
                "url": val_to_str(m.get("url")),
                "title": val_to_str(m.get("title")),
            }));
        }
    }
    Err(BrowserError::command_error(
        "Browser did not return a valid deep-research result",
    ))
}

pub fn build_page_command(method: &str, args: &Value) -> Result<Value, BrowserError> {
    let mut params = Map::new();
    let (command, capability, access, timeout, receipt) = match method {
        "switch" => {
            params.insert("active".into(), Value::Bool(true));
            ("update_tab", Some("tabs"), Some("read"), 25i64, true)
        }
        "navigate" => {
            params.insert("url".into(), json!(val_to_str(args.get("url"))));
            params.insert(
                "waitForLoad".into(),
                Value::Bool(args.get("wait").and_then(Value::as_bool).unwrap_or(true)),
            );
            ("navigate", Some("navigate"), Some("read"), 35, true)
        }
        "snapshot" => {
            let max_el = args
                .get("max_elements")
                .and_then(Value::as_i64)
                .unwrap_or(250)
                .clamp(1, 1000);
            params.insert("maxElements".into(), json!(max_el));
            for (key, choices) in [
                ("format", ["compact", "detailed"]),
                ("scope", ["viewport", "document"]),
            ] {
                if let Some(value) = args.get(key).filter(|value| !value.is_null()) {
                    match value.as_str() {
                        Some(option) if choices.contains(&option) => {
                            params.insert(key.into(), value.clone());
                        }
                        _ => {
                            return Err(BrowserError::value_error(format!(
                                "Invalid snapshot {key}"
                            )));
                        }
                    }
                }
            }
            if args.get("include_values").and_then(Value::as_bool) == Some(true) {
                params.insert("includeValues".into(), Value::Bool(true));
            }
            maybe_add_frame_id(&mut params, args);
            ("page_snapshot", Some("snapshot"), Some("read"), 25, true)
        }
        "read" => {
            let sel = val_to_str(args.get("selector"));
            params.insert(
                "selector".into(),
                if sel.is_empty() {
                    Value::Null
                } else {
                    Value::String(sel)
                },
            );
            params.insert(
                "maxChars".into(),
                json!(args
                    .get("max_chars")
                    .and_then(Value::as_i64)
                    .unwrap_or(60_000)),
            );
            maybe_add_frame_id(&mut params, args);
            ("read_tab", Some("read"), Some("read"), 30, true)
        }
        "click" => {
            let valid_coords = match (
                args.get("x").and_then(Value::as_f64),
                args.get("y").and_then(Value::as_f64),
            ) {
                (Some(x), Some(y)) if x.is_finite() && y.is_finite() && x >= 0.0 && y >= 0.0 => {
                    Some((x, y))
                }
                _ => None,
            };
            params = target_params(args, valid_coords.is_none())?;
            if let Some((x, y)) = valid_coords {
                params.insert("x".into(), json!(x));
                params.insert("y".into(), json!(y));
            }
            if let Some(btn) = args
                .get("button")
                .and_then(Value::as_str)
                .filter(|b| matches!(*b, "left" | "right" | "middle"))
            {
                params.insert("button".into(), Value::String(btn.to_owned()));
                if btn == "right" {
                    params.insert("rightClick".into(), Value::Bool(true));
                }
            }
            if let Some(cc) = args.get("click_count").and_then(Value::as_u64) {
                params.insert("clickCount".into(), json!(cc.clamp(1, 3)));
            }
            maybe_add_frame_id(&mut params, args);
            ("page_click", Some("click"), Some("write"), 25, true)
        }
        "drag" => {
            let coords = ["from_x", "from_y", "to_x", "to_y"]
                .iter()
                .map(|k| {
                    args.get(*k)
                        .and_then(Value::as_f64)
                        .filter(|v| v.is_finite() && *v >= 0.0)
                })
                .collect::<Option<Vec<f64>>>()
                .ok_or_else(|| {
                    BrowserError::value_error(
                        "from_x, from_y, to_x and to_y must be non-negative finite coordinates",
                    )
                })?;
            params.insert("fromX".into(), json!(coords[0]));
            params.insert("fromY".into(), json!(coords[1]));
            params.insert("toX".into(), json!(coords[2]));
            params.insert("toY".into(), json!(coords[3]));
            let steps = args
                .get("steps")
                .and_then(Value::as_i64)
                .unwrap_or(10)
                .clamp(1, 30);
            params.insert("steps".into(), json!(steps));
            maybe_add_frame_id(&mut params, args);
            ("page_drag", Some("drag"), Some("write"), 25, true)
        }
        "som_overlay" => {
            let show = args.get("show").and_then(Value::as_bool).unwrap_or(true);
            let max_el = args
                .get("max_elements")
                .and_then(Value::as_i64)
                .unwrap_or(100)
                .clamp(1, 250);
            params.insert("show".into(), Value::Bool(show));
            params.insert("maxElements".into(), json!(max_el));
            maybe_add_frame_id(&mut params, args);
            (
                "page_som_overlay",
                Some("som_overlay"),
                Some("read"),
                20,
                true,
            )
        }
        "fill" => {
            params = target_params(args, true)?;
            params.insert("value".into(), Value::String(val_to_str(args.get("value"))));
            if let Some(append) = args.get("append").and_then(Value::as_bool) {
                params.insert("append".into(), Value::Bool(append));
            }
            if let Some(enter) = args
                .get("press_enter")
                .or_else(|| args.get("pressEnter"))
                .and_then(Value::as_bool)
            {
                params.insert("pressEnter".into(), Value::Bool(enter));
            }
            maybe_add_frame_id(&mut params, args);
            ("page_fill", Some("fill"), Some("write"), 25, true)
        }
        "press" => {
            params.insert("keys".into(), Value::String(val_to_str(args.get("keys"))));
            for (k, v) in target_params(args, false)? {
                params.insert(k, v);
            }
            maybe_add_frame_id(&mut params, args);
            ("page_press", Some("press"), Some("write"), 25, true)
        }
        "select" => {
            params = target_params(args, true)?;
            params.insert(
                "value".into(),
                args.get("value").cloned().unwrap_or(Value::Null),
            );
            if let Some(st) = args
                .get("search_text")
                .or_else(|| args.get("searchText"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                params.insert("searchText".into(), Value::String(st.to_owned()));
            }
            if let Some(ex) = args.get("exact").and_then(Value::as_bool) {
                params.insert("exact".into(), Value::Bool(ex));
            }
            maybe_add_frame_id(&mut params, args);
            ("page_select", Some("select"), Some("write"), 25, true)
        }
        "scroll" => {
            params.insert(
                "direction".into(),
                Value::String(
                    args.get("direction")
                        .and_then(Value::as_str)
                        .unwrap_or("down")
                        .to_owned(),
                ),
            );
            params.insert(
                "amount".into(),
                json!(args.get("amount").and_then(Value::as_i64).unwrap_or(700)),
            );
            let sel = val_to_str(args.get("selector"));
            params.insert(
                "selector".into(),
                if sel.is_empty() {
                    Value::Null
                } else {
                    Value::String(sel)
                },
            );
            maybe_add_frame_id(&mut params, args);
            ("scroll_page", Some("scroll"), Some("write"), 25, true)
        }
        "wait" => {
            let t_sec = bounded_timeout_secs(args, 10.0);
            let sel = val_to_str(args.get("selector"));
            if !sel.is_empty() {
                params.insert("selector".into(), Value::String(sel));
            } else {
                params.insert("selector".into(), Value::String(String::new()));
            }
            let r = val_to_str(args.get("ref"));
            if !r.is_empty() {
                params.insert("ref".into(), Value::String(r));
            }
            let text_needle = val_to_str(args.get("text"));
            if !text_needle.is_empty() {
                params.insert("text".into(), Value::String(text_needle));
            }
            let url_needle = val_to_str(args.get("url_contains"));
            if !url_needle.is_empty() {
                params.insert("urlContains".into(), Value::String(url_needle));
            }
            let default_cond = if !val_to_str(args.get("text")).is_empty() {
                "text_present"
            } else if !val_to_str(args.get("url_contains")).is_empty() {
                "url_contains"
            } else {
                "visible"
            };
            params.insert(
                "condition".into(),
                Value::String(
                    args.get("condition")
                        .and_then(Value::as_str)
                        .unwrap_or(default_cond)
                        .to_owned(),
                ),
            );
            params.insert("timeout".into(), json!((t_sec * 1000.0) as i64));
            maybe_add_frame_id(&mut params, args);
            (
                "wait_for_element",
                Some("wait"),
                Some("read"),
                (t_sec as i64).saturating_add(3).clamp(5, 65),
                true,
            )
        }
        "execute" => {
            let code_str = args
                .get("code")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    args.get("expression")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                })
                .ok_or_else(|| BrowserError::value_error("code or expression is required"))?;
            params.insert("expression".into(), Value::String(code_str.to_owned()));
            params.insert("code".into(), Value::String(code_str.to_owned()));
            let js_args = match args.get("args") {
                Some(v) if !v.is_null() => v.clone(),
                _ => json!({}),
            };
            params.insert("args".into(), js_args);
            maybe_add_frame_id(&mut params, args);
            ("page_execute", Some("execute"), Some("write"), 100, true)
        }
        "upload" => {
            params = target_params(args, true)?;
            params.insert(
                "data".into(),
                Value::String(val_to_str(args.get("data_base64"))),
            );
            params.insert(
                "filename".into(),
                Value::String(val_to_str(args.get("filename"))),
            );
            params.insert(
                "mimeType".into(),
                Value::String(
                    args.get("mime_type")
                        .and_then(Value::as_str)
                        .unwrap_or("application/octet-stream")
                        .to_owned(),
                ),
            );
            ("page_upload", Some("upload"), Some("write"), 40, true)
        }
        "wait_download" => {
            let t_sec = bounded_timeout_secs(args, 60.0);
            params.insert(
                "downloadId".into(),
                json!(args.get("download_id").and_then(Value::as_i64).unwrap_or(0)),
            );
            params.insert("timeoutMs".into(), json!((t_sec * 1000.0) as i64));
            (
                "wait_download",
                Some("downloads"),
                None,
                (t_sec as i64).saturating_add(3).max(5),
                false,
            )
        }
        "screenshot" => {
            params.insert(
                "fullPage".into(),
                Value::Bool(
                    args.get("full_page")
                        .and_then(Value::as_bool)
                        .unwrap_or(true),
                ),
            );
            params.insert(
                "format".into(),
                Value::String(
                    args.get("format")
                        .and_then(Value::as_str)
                        .unwrap_or("png")
                        .to_owned(),
                ),
            );
            params.insert(
                "quality".into(),
                json!(args.get("quality").and_then(Value::as_i64).unwrap_or(90)),
            );
            (
                "screenshot_tab",
                Some("screenshot"),
                Some("read"),
                60,
                false,
            )
        }
        "research" => {
            params.insert("url".into(), Value::String(val_to_str(args.get("url"))));
            params.insert(
                "maxChars".into(),
                json!(args
                    .get("max_chars")
                    .and_then(Value::as_i64)
                    .unwrap_or(60_000)
                    .clamp(1_000, 80_000)),
            );
            params.insert(
                "maxScrolls".into(),
                json!(args
                    .get("max_scrolls")
                    .and_then(Value::as_i64)
                    .unwrap_or(4)
                    .clamp(0, 8)),
            );
            params.insert(
                "maxPages".into(),
                json!(args
                    .get("max_pages")
                    .and_then(Value::as_i64)
                    .unwrap_or(3)
                    .clamp(1, 5)),
            );
            params.insert(
                "pagination".into(),
                Value::String(
                    args.get("pagination")
                        .and_then(Value::as_str)
                        .unwrap_or("auto")
                        .to_owned(),
                ),
            );
            params.insert("timeoutMs".into(), json!(65_000));
            ("research_url", None, Some("read"), 80, false)
        }
        _ => {
            return Err(BrowserError::value_error(format!(
                "Unknown page method: {method}"
            )))
        }
    };
    Ok(json!({
        "command": command,
        "params": Value::Object(params),
        "capability": capability,
        "access": access,
        "timeout": timeout,
        "receipt": receipt,
    }))
}

pub fn prepare_page_run(
    command: &str,
    params: &Value,
    tab_id: Option<i64>,
    access: Option<&str>,
    trusted_read: bool,
    current_url: &str,
) -> Result<Value, BrowserError> {
    let mut payload = params.as_object().cloned().unwrap_or_default();
    let frame_id = payload.get("frameId").and_then(Value::as_i64);
    let has_frame_id = payload.get("frameId").is_some_and(|v| !v.is_null());
    if has_frame_id && tab_id.is_none() {
        return Err(BrowserError::command_error(
            "A frame action requires a bound tab",
        ));
    }
    let actual_access: Option<&str> = if trusted_read { Some("read") } else { access };
    let need_before_state = actual_access.is_some() && tab_id.is_some() && command != "navigate";
    let page_authorize = actual_access.map(|a| if has_frame_id { "read" } else { a });
    if actual_access.is_some() && command != "navigate" && !current_url.is_empty() {
        let dom = crate::url_util::normalize_domain(current_url);
        if !dom.is_empty() {
            payload.insert("expectedDomain".into(), Value::String(dom));
        }
    }
    if let Some(tid) = tab_id {
        if !payload.contains_key("tabId") {
            payload.insert("tabId".into(), json!(tid));
        }
    }
    Ok(json!({
        "payload": Value::Object(payload),
        "has_frame_id": has_frame_id,
        "frame_id": frame_id,
        "actual_access": actual_access,
        "need_before_state": need_before_state,
        "page_authorize": page_authorize,
    }))
}

pub fn validate_created_tab(result: &Value, fallback_url: &str) -> Result<Value, BrowserError> {
    let Some(m) = result.as_object() else {
        return Err(BrowserError::command_error(
            "Browser did not return the created tab id",
        ));
    };
    let Some(id) = m.get("id").and_then(Value::as_i64) else {
        return Err(BrowserError::command_error(
            "Browser did not return the created tab id",
        ));
    };
    let url = m
        .get("url")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback_url);
    Ok(json!({"id": id, "url": url}))
}

fn bounded_timeout_secs(args: &Value, default_secs: f64) -> f64 {
    // IEEE-754 f64 exact-integer ceiling divided by ms/s so `t_sec * 1000.0`
    // stays finite, exact, and safely representable in `i64`.
    const MAX_SAFE_TIMEOUT_SECS: f64 = ((1_u64 << 53) / 1_000) as f64;
    match args.get("timeout").and_then(Value::as_f64) {
        Some(v) if v.is_finite() => v.clamp(0.0, MAX_SAFE_TIMEOUT_SECS),
        _ => default_secs,
    }
}

#[cfg(test)]
#[path = "page_tests.rs"]
mod tests;
