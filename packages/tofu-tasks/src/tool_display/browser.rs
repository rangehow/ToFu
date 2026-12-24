//! Stateless timeline labels for the canonical browser tool catalogue
//! (ported from `packages/tofu-browser/src/display.rs` + extended read actions).

use serde_json::{Map, Value};

use crate::util::{is_truthy, opt_val_to_py_str, truncate_chars};

fn tab_label(tab_id: Option<&Value>, title: Option<&Value>) -> String {
    let t = opt_val_to_py_str(title);
    let trimmed = t.trim();
    if !trimmed.is_empty() {
        if trimmed.chars().count() <= 60 {
            return format!("\"{trimmed}\"");
        }
        return format!("\"{}…\"", truncate_chars(trimmed, 59));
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
        Some(v) => opt_val_to_py_str(Some(v)),
    }
}

fn first_nonempty_str(map: &Map<String, Value>, keys: &[&str]) -> String {
    for k in keys {
        let s = non_empty_str(map, k);
        if !s.is_empty() {
            return s;
        }
    }
    String::new()
}

/// Format a `browser_*` tool label from normalized args.
pub(crate) fn format_browser_start(tool_name: &str, m: &Map<String, Value>) -> Option<String> {
    let tid = m.get("tabId").or_else(|| m.get("tab_id"));
    let ttitle = m.get("_tab_title");
    let lbl = || tab_label(tid, ttitle);

    let out = match tool_name {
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
                format!(
                    "Site {} — {}",
                    truncate_chars(&site, 64),
                    truncate_chars(op_s, 64)
                )
            }
        }
        "browser_list_tabs" | "browser_tabs" => "List browser tabs".to_owned(),
        "browser_read_page" => {
            let mode = m.get("mode");
            let suffix = match mode {
                None | Some(Value::Null) => String::new(),
                Some(Value::String(s)) if s == "auto" => String::new(),
                Some(v) => format!(" [{}]", opt_val_to_py_str(Some(v))),
            };
            format!("Read {}{suffix}", lbl())
        }
        "browser_snapshot" => format!("Snapshot {}", lbl()),
        "browser_get_text" => format!("Extract text from {}", lbl()),
        "browser_wait" => {
            let sel = first_nonempty_str(m, &["selector", "text"]);
            if sel.is_empty() {
                format!("Wait on {}", lbl())
            } else {
                format!("Wait on {}: {sel}", lbl())
            }
        }
        "browser_som_overlay" => format!("Mark interactive elements in {}", lbl()),
        "browser_research_page" => {
            let url = non_empty_str(m, "url");
            if url.is_empty() {
                "Research website".to_owned()
            } else {
                format!("Research website → {url}")
            }
        }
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
            if m.get("fullPage")
                .or_else(|| m.get("full_page"))
                .and_then(Value::as_bool)
                == Some(false)
            {
                format!("Screenshot (viewport) {}", lbl())
            } else {
                format!("Screenshot (full page) {}", lbl())
            }
        }
        "browser_get_cookies" => {
            let scope = first_nonempty_str(m, &["domain", "url"]);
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
        "browser_close_tab" | "browser_close" => {
            if tid.is_some_and(|v| !v.is_null()) {
                format!("Close {}", lbl())
            } else if let Some(Value::Array(ids)) = m.get("tabIds").or_else(|| m.get("tab_ids")) {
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
            if is_truthy(m.get("newTab").or_else(|| m.get("new_tab"))) {
                format!("Open new tab → {url}")
            } else {
                format!("Navigate {} → {url}", lbl())
            }
        }
        "browser_click" => {
            let verb = if is_truthy(m.get("rightClick").or_else(|| m.get("right_click"))) {
                "Right-click"
            } else {
                "Click"
            };
            let target = first_nonempty_str(m, &["text", "selector"]);
            let suffix = if target.is_empty() {
                String::new()
            } else {
                format!(": {target}")
            };
            format!("{verb} {}{suffix}", lbl())
        }
        "browser_type" => {
            let target = first_nonempty_str(m, &["text", "selector"]);
            let suffix = if target.is_empty() {
                String::new()
            } else {
                format!(": {target}")
            };
            format!("Type into {}{suffix}", lbl())
        }
        "browser_press_key" => {
            let keys = first_nonempty_str(m, &["keys", "key"]);
            if keys.is_empty() {
                format!("Press key ({})", lbl())
            } else {
                format!("Press {keys} ({})", lbl())
            }
        }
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
                Some(v) => is_truthy(Some(v)),
            };
            let verb = if checked { "Check" } else { "Uncheck" };
            let target = first_nonempty_str(m, &["text", "selector"]);
            let suffix = if target.is_empty() {
                String::new()
            } else {
                format!(": {target}")
            };
            format!("{verb} {}{suffix}", lbl())
        }
        "browser_select_option" => {
            let opt = first_nonempty_str(m, &["option", "value"]);
            let suffix = if opt.is_empty() {
                String::new()
            } else {
                format!(": {opt}")
            };
            format!("Select option {}{suffix}", lbl())
        }
        "browser_menu_click" => {
            let item = first_nonempty_str(m, &["item_text", "text"]);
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
            let target = first_nonempty_str(m, &["path", "url"]);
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
