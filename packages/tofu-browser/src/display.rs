//! Stateless timeline labels for the canonical browser tool catalogue (`lib/browser/display.py`).

use serde_json::{Map, Value};

use crate::url_util::{char_len, char_slice, val_to_str};

pub const DISPLAY_TOOL_NAMES: &[&str] = &[
    "browser_site",
    "browser_list_tabs",
    "browser_read_page",
    "browser_research_page",
    "browser_devtools",
    "browser_execute_js",
    "browser_screenshot",
    "browser_get_cookies",
    "browser_get_history",
    "browser_close_tab",
    "browser_navigate",
    "browser_click",
    "browser_type",
    "browser_press_key",
    "browser_scroll",
    "browser_check",
    "browser_select_option",
    "browser_menu_click",
    "browser_fill_form",
    "browser_preview_page",
];

pub fn tab_label(tab_id: Option<&Value>, title: Option<&Value>) -> String {
    let t = val_to_str(title);
    let trimmed = t.trim();
    if !trimmed.is_empty() {
        if char_len(trimmed) <= 60 {
            return format!("\"{trimmed}\"");
        }
        return format!("\"{}…\"", char_slice(trimmed, 59));
    }
    if tab_id.is_none_or(Value::is_null) {
        "current tab".to_owned()
    } else {
        "tab".to_owned()
    }
}

fn non_empty_str(map: &Map<String, Value>, key: &str) -> String {
    match map.get(key) {
        None | Some(Value::Null) => String::new(),
        Some(v) => val_to_str(Some(v)),
    }
}

fn first_nonempty(map: &Map<String, Value>, k1: &str, k2: &str) -> String {
    let a = non_empty_str(map, k1);
    if !a.is_empty() {
        a
    } else {
        non_empty_str(map, k2)
    }
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0) != 0.0,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

/// Format a browser tool label given already-normalized (wire-named) and presentation-projected args.
pub fn format_display_handler(fn_name: &str, args: &Value) -> Option<String> {
    let empty = Map::new();
    let m = args.as_object().unwrap_or(&empty);
    let tid = m.get("tabId");
    let ttitle = m.get("_tab_title");
    let lbl = || tab_label(tid, ttitle);

    let out = match fn_name {
        "browser_site" => {
            let site = non_empty_str(m, "site");
            if site.is_empty() {
                "Discover site capabilities".to_owned()
            } else {
                let op = non_empty_str(m, "operation");
                let op_s = if op.is_empty() {
                    "inspect"
                } else {
                    op.as_str()
                };
                format!("Site {} — {}", char_slice(&site, 64), char_slice(op_s, 64))
            }
        }
        "browser_list_tabs" => "List browser tabs".to_owned(),
        "browser_read_page" => {
            let mode = m.get("mode");
            let suffix = match mode {
                None | Some(Value::Null) => String::new(),
                Some(Value::String(s)) if s == "auto" => String::new(),
                Some(v) => format!(" [{}]", val_to_str(Some(v))),
            };
            format!("Read {}{suffix}", lbl())
        }
        "browser_research_page" => format!("Research website → {}", non_empty_str(m, "url")),
        "browser_devtools" => {
            let act = non_empty_str(m, "action");
            let act_s = if act.is_empty() {
                "console_read".to_owned()
            } else {
                act
            };
            format!("DevTools {} ({})", act_s.replace('_', " "), lbl())
        }
        "browser_execute_js" => format!("Execute JS in {}", lbl()),
        "browser_screenshot" => {
            if m.get("fullPage").and_then(Value::as_bool) == Some(false) {
                format!("Screenshot (viewport) {}", lbl())
            } else {
                format!("Screenshot (full page) {}", lbl())
            }
        }
        "browser_get_cookies" => {
            let scope = first_nonempty(m, "domain", "url");
            let shown = if scope.is_empty() {
                "all"
            } else {
                scope.as_str()
            };
            format!("Get cookies [{shown}]")
        }
        "browser_get_history" => {
            let q = non_empty_str(m, "query");
            let shown = if q.is_empty() { "all" } else { q.as_str() };
            format!("Search history [{shown}]")
        }
        "browser_close_tab" => {
            if tid.is_some_and(|v| !v.is_null()) {
                format!("Close {}", lbl())
            } else if let Some(Value::Array(ids)) = m.get("tabIds") {
                if !ids.is_empty() {
                    format!("Close {} tabs", ids.len())
                } else {
                    format!("Close {}", tab_label(None, ttitle))
                }
            } else {
                format!("Close {}", tab_label(None, ttitle))
            }
        }
        "browser_navigate" => {
            let url = non_empty_str(m, "url");
            if truthy(m.get("newTab")) {
                format!("Open new tab → {url}")
            } else {
                format!("Navigate {} → {url}", lbl())
            }
        }
        "browser_click" => {
            let verb = if truthy(m.get("rightClick")) {
                "Right-click"
            } else {
                "Click"
            };
            let target = first_nonempty(m, "text", "selector");
            let suffix = if target.is_empty() {
                String::new()
            } else {
                format!(": {target}")
            };
            format!("{verb} {}{suffix}", lbl())
        }
        "browser_type" => {
            let target = first_nonempty(m, "text", "selector");
            let suffix = if target.is_empty() {
                String::new()
            } else {
                format!(": {target}")
            };
            format!("Type into {}{suffix}", lbl())
        }
        "browser_press_key" => format!("Press {} ({})", non_empty_str(m, "keys"), lbl()),
        "browser_scroll" => {
            let dir = non_empty_str(m, "direction");
            let dir_s = if dir.is_empty() { "down" } else { dir.as_str() };
            let sel = non_empty_str(m, "selector");
            let suffix = if sel.is_empty() {
                String::new()
            } else {
                format!(": {sel}")
            };
            format!("Scroll {dir_s} ({}){suffix}", lbl())
        }
        "browser_check" => {
            let checked = match m.get("checked") {
                None => true,
                Some(v) => truthy(Some(v)),
            };
            let verb = if checked { "Check" } else { "Uncheck" };
            let target = first_nonempty(m, "text", "selector");
            let suffix = if target.is_empty() {
                String::new()
            } else {
                format!(": {target}")
            };
            format!("{verb} {}{suffix}", lbl())
        }
        "browser_select_option" => {
            let opt = non_empty_str(m, "option");
            let suffix = if opt.is_empty() {
                String::new()
            } else {
                format!(": {opt}")
            };
            format!("Select option {}{suffix}", lbl())
        }
        "browser_menu_click" => {
            let item = non_empty_str(m, "item_text");
            let suffix = if item.is_empty() {
                String::new()
            } else {
                format!(": {item}")
            };
            format!("Menu click ({}){suffix}", lbl())
        }
        "browser_fill_form" => {
            let count = m
                .get("fields")
                .and_then(Value::as_array)
                .map(Vec::len)
                .unwrap_or(0);
            format!("Fill form {}: {count} fields", lbl())
        }
        "browser_preview_page" => {
            let target = first_nonempty(m, "path", "url");
            if target.is_empty() {
                "Render page preview".to_owned()
            } else {
                format!("Render page preview: {target}")
            }
        }
        _ => return None,
    };
    Some(out)
}
