//! Pure-Rust formatting, validation, and payload shaping for browser tool handlers
//! (`lib/browser/handlers/{_interact,_page,_tabs,_capture}.py`).

use regex::Regex;
use serde_json::{json, Map, Value};
use std::sync::LazyLock;

use crate::url_util::{char_len, char_slice, py_json_dumps, py_json_dumps_pretty, val_to_str};

static TAB_GONE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"element discovery failed: Tab \d+ not found").expect("tab gone re")
});

pub const NO_AUTOMATION_TAB_NOTE: &str = " There is no automation tab to continue in either; call browser_navigate (it opens a background tab) or pass the id of a tab the user has open.";
pub const NO_ACT_TAB_ERR: &str = "Error: no tab to act on. Pass tab_id, or call browser_navigate first (it opens an automation tab), or pass the id of a tab the user already has open.";

pub fn trusted_suffix(result: &Value) -> String {
    match result.get("trusted") {
        Some(Value::Bool(true)) => " [trusted CDP input]".to_owned(),
        Some(Value::Bool(false)) => {
            let reason = result
                .get("fallbackReason")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("CDP unavailable");
            format!(" [synthetic fallback: {reason}]")
        }
        _ => String::new(),
    }
}

pub fn format_interactive_elements(
    title: &str,
    url: &str,
    total: i64,
    elements: &[Value],
) -> String {
    let mut lines = vec![
        format!("Tab: {title}"),
        format!("URL: {url}"),
        format!(
            "Interactive elements ({} shown, {total} total):\n",
            elements.len()
        ),
    ];
    for (i, el) in elements.iter().enumerate() {
        let tag = el
            .get("tag")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("?");
        let text = val_to_str(el.get("text"));
        let selector = val_to_str(el.get("selector"));
        let mut extra_parts: Vec<String> = Vec::new();
        let role = val_to_str(el.get("role"));
        if !role.is_empty() {
            extra_parts.push(format!("role={role}"));
        }
        let href = val_to_str(el.get("href"));
        if !href.is_empty() {
            extra_parts.push(format!("href={}", char_slice(&href, 80)));
        }
        let typ = val_to_str(el.get("type"));
        if !typ.is_empty() {
            extra_parts.push(format!("type={typ}"));
        }
        let aria = val_to_str(el.get("ariaLabel"));
        if !aria.is_empty() {
            extra_parts.push(format!("aria-label=\"{aria}\""));
        }
        let etitle = val_to_str(el.get("title"));
        if !etitle.is_empty() {
            extra_parts.push(format!("title=\"{etitle}\""));
        }
        let ph = val_to_str(el.get("placeholder"));
        if !ph.is_empty() {
            extra_parts.push(format!("placeholder=\"{ph}\""));
        }
        if el.get("pointer").and_then(Value::as_bool).unwrap_or(false) {
            extra_parts.push("cursor-pointer".to_owned());
        }
        if el.get("disabled").and_then(Value::as_bool).unwrap_or(false) {
            extra_parts.push("DISABLED".to_owned());
        }
        let extra = if extra_parts.is_empty() {
            String::new()
        } else {
            format!(" ({})", extra_parts.join(", "))
        };
        let display_text = if text.is_empty() {
            String::new()
        } else {
            format!(" \"{}\"", char_slice(&text, 60))
        };
        lines.push(format!("  [{}] <{tag}>{display_text}{extra}", i + 1));
        lines.push(format!("       selector: {selector}"));
    }
    lines.join("\n")
}

pub fn format_scroll_result(result: &Value, selector: Option<&str>, direction: &str) -> String {
    let Some(map) = result.as_object() else {
        return "Scroll failed: unknown error".to_owned();
    };
    if !map
        .get("scrolled")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        let reason = map
            .get("error")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("unknown error");
        return format!("Scroll failed: {reason}");
    }
    let scroll_y = val_to_str(map.get("scrollY"));
    let scroll_pct = val_to_str(map.get("scrollPercent"));
    if map.get("method").and_then(Value::as_str) == Some("scrollIntoView") {
        let sel = selector.unwrap_or("");
        return format!(
            "Scrolled \"{sel}\" into view (scrollY {scroll_y}, {scroll_pct}% down the page)."
        );
    }
    let dir = map
        .get("direction")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(direction);
    let moved = map.get("pixelsMoved").and_then(Value::as_i64).unwrap_or(0);
    let boundary = if map
        .get("atBottom")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        " — reached the bottom of the page"
    } else if map.get("atTop").and_then(Value::as_bool).unwrap_or(false) {
        " — reached the top of the page"
    } else {
        ""
    };
    format!("Scrolled {dir} {moved}px (scrollY {scroll_y}, {scroll_pct}% down the page){boundary}.")
}

pub fn format_check_result(result: &Value, selector: &str, receipt: &str) -> String {
    let Some(map) = result.as_object() else {
        return py_json_dumps_pretty(result);
    };
    if map.get("applied").and_then(Value::as_bool).unwrap_or(false) {
        let state = map.get("checked").and_then(Value::as_bool).unwrap_or(false);
        let role = map
            .get("role")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("checkbox");
        let already = if map.get("already").and_then(Value::as_bool).unwrap_or(false) {
            " (already in that state)"
        } else {
            ""
        };
        let state_str = if state { "checked" } else { "unchecked" };
        return format!("Set {role} to {state_str} (selector: {selector}){already}{receipt}");
    }
    let code = val_to_str(map.get("targetCode"));
    let code_note = if code.is_empty() {
        String::new()
    } else {
        format!(" [{code}]")
    };
    let err = map
        .get("error")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown error");
    format!("Check failed: {err}{code_note}")
}

pub fn format_page_summary(projected: &Value) -> String {
    let empty = Map::new();
    let m = projected.as_object().unwrap_or(&empty);
    let title = m.get("title").and_then(Value::as_str).unwrap_or("Untitled");
    let url = val_to_str(m.get("url"));
    let framework = m
        .get("framework")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("Unknown");
    let canvas_count = m.get("canvasCount").and_then(Value::as_i64).unwrap_or(0);
    let svg_count = m.get("svgCount").and_then(Value::as_i64).unwrap_or(0);
    let dom_count = m
        .get("domElementCount")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let mut lines = vec![
        format!("Page Summary: {title}"),
        format!("   URL: {url}"),
        format!("   Framework: {framework}"),
        format!(
            "   Canvas: {canvas_count}, SVG: {svg_count}, DOM elements: {}",
            format_thousands(dom_count)
        ),
    ];
    if let Some(buttons) = m.get("mainButtons").and_then(Value::as_array) {
        if !buttons.is_empty() {
            lines.push(format!("\n   Buttons ({}):", buttons.len()));
            for b in buttons.iter().take(10) {
                let txt = b.get("text").and_then(Value::as_str).unwrap_or("(no text)");
                let sel = val_to_str(b.get("selector"));
                lines.push(format!("      - {txt} -> {}", char_slice(&sel, 512)));
            }
        }
    }
    if let Some(links) = m.get("mainLinks").and_then(Value::as_array) {
        if !links.is_empty() {
            lines.push(format!("\n   Links ({}):", links.len()));
            for l in links.iter().take(10) {
                let href = val_to_str(l.get("href"));
                let txt = l.get("text").and_then(Value::as_str).unwrap_or("(no text)");
                lines.push(format!("      - {txt} -> {}", char_slice(&href, 80)));
            }
        }
    }
    if let Some(forms) = m.get("forms").and_then(Value::as_array) {
        if !forms.is_empty() {
            lines.push(format!("\n   Forms ({}):", forms.len()));
            for f in forms {
                let method = f
                    .get("method")
                    .and_then(Value::as_str)
                    .unwrap_or("GET")
                    .to_ascii_uppercase();
                let action = val_to_str(f.get("action"));
                let inputs = f.get("inputCount").and_then(Value::as_i64).unwrap_or(0);
                lines.push(format!("      - {method} {action} ({inputs} inputs)"));
            }
        }
    }
    if let Some(tables) = m.get("tables").and_then(Value::as_array) {
        if !tables.is_empty() {
            lines.push(format!("\n   Tables ({}):", tables.len()));
            for t in tables {
                let r = t.get("rows").and_then(Value::as_i64).unwrap_or(0);
                let c = t.get("cols").and_then(Value::as_i64).unwrap_or(0);
                lines.push(format!("      - {r} rows x {c} cols"));
            }
        }
    }
    if m.get("hasModal").and_then(Value::as_bool).unwrap_or(false) {
        lines.push("\n   Modal/Dialog detected on page".to_owned());
    }
    if canvas_count > 0 {
        lines.push(
            "\n   TIP: This page uses Canvas rendering. For interaction, use browser_screenshot to see the layout, then browser_execute_js to access app data or simulate clicks.".to_owned(),
        );
    }
    lines.join("\n")
}

fn format_thousands(n: i64) -> String {
    let neg = n < 0;
    let digits = n.unsigned_abs().to_string();
    let mut out = String::new();
    for (i, ch) in digits.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    let formatted: String = out.chars().rev().collect();
    if neg {
        format!("-{formatted}")
    } else {
        formatted
    }
}

pub fn format_app_state(projected: &Value) -> String {
    let empty = Map::new();
    let m = projected.as_object().unwrap_or(&empty);
    let fw = m
        .get("framework")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("Unknown");
    let mut lines = vec![format!("App State (Framework: {fw})")];
    if let Some(vue) = m.get("vueInstance").and_then(Value::as_object) {
        lines.push("\n   Vue detected:".to_owned());
        lines.push(format!(
            "      Router: {}",
            if vue
                .get("hasRouter")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                "Yes"
            } else {
                "No"
            }
        ));
        lines.push(format!(
            "      Store: {}",
            if vue
                .get("hasStore")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                "Yes"
            } else {
                "No"
            }
        ));
        if let Some(tree) = vue.get("componentTree").and_then(Value::as_array) {
            if !tree.is_empty() {
                lines.push("      Component tree:".to_owned());
                for c in tree.iter().take(10) {
                    let name = c.get("name").and_then(Value::as_str).unwrap_or("Anonymous");
                    let hc = if c
                        .get("hasChildren")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                    {
                        "(has children)"
                    } else {
                        ""
                    };
                    lines.push(format!("         - {name} {hc}"));
                }
            }
        }
    }
    if let Some(chart_lib) = m.get("chartLib").and_then(Value::as_str) {
        if !chart_lib.is_empty() {
            lines.push(format!("\n   Chart Library: {chart_lib}"));
            if let Some(cd) = m.get("chartData").and_then(Value::as_object) {
                if let Some(nodes) = cd.get("nodes").and_then(Value::as_array) {
                    if !nodes.is_empty() {
                        lines.push(format!("      Nodes: {}", nodes.len()));
                        for n in nodes.iter().take(5) {
                            let id = n
                                .get("id")
                                .map(|v| val_to_str(Some(v)))
                                .filter(|s| !s.is_empty())
                                .unwrap_or_else(|| "?".to_owned());
                            let lbl = val_to_str(n.get("label"));
                            lines.push(format!("         - {id}: {lbl}"));
                        }
                    }
                }
                if let Some(edges) = cd.get("edges").and_then(Value::as_array) {
                    if !edges.is_empty() {
                        lines.push(format!("      Edges: {}", edges.len()));
                    }
                }
            }
        }
    }
    if let Some(gvars) = m.get("globalVars").and_then(Value::as_object) {
        if !gvars.is_empty() {
            let keys: Vec<String> = m
                .get("globalVarKeys")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .filter(|v: &Vec<String>| !v.is_empty())
                .unwrap_or_else(|| gvars.keys().cloned().collect());
            lines.push(format!("\n   Global variables found: {}", keys.join(", ")));
            for (k, v) in gvars.iter().take(5) {
                let disp = val_to_str(Some(v));
                lines.push(format!("      {k} = {}", char_slice(&disp, 200)));
            }
        }
    }
    if let Some(ve) = m.get("vueError").and_then(Value::as_str) {
        if !ve.is_empty() {
            lines.push(format!("\n   Vue extraction error: {ve}"));
        }
    }
    if let Some(ce) = m.get("chartError").and_then(Value::as_str) {
        if !ce.is_empty() {
            lines.push(format!("\n   Chart extraction error: {ce}"));
        }
    }
    lines.join("\n")
}

pub fn validate_tab_list_shape(result: &Value) -> bool {
    let Some(arr) = result.as_array() else {
        return false;
    };
    arr.iter().all(|t| {
        let Some(m) = t.as_object() else { return false };
        let id_ok = matches!(m.get("id"), Some(Value::Number(n)) if n.is_i64());
        let url_ok = m.get("url").is_some_and(Value::is_string);
        let title_ok = m.get("title").is_none_or(Value::is_string);
        id_ok && url_ok && title_ok
    })
}

pub fn format_tab_list(visible: &[Value], total_raw: usize, withheld: usize) -> Value {
    let header = if total_raw == 0 {
        "Open tabs (0 total):\n".to_owned()
    } else if withheld > 0 {
        format!(
            "Open tabs ({} shown, {withheld} withheld):\n",
            visible.len()
        )
    } else {
        format!("Open tabs ({} total):\n", visible.len())
    };
    let mut lines = vec![header];
    let mut selected_tab_id: Option<i64> = None;
    for t in visible {
        let id = t.get("id").and_then(Value::as_i64).unwrap_or(0);
        let active = t.get("active").and_then(Value::as_bool).unwrap_or(false);
        let automation = t
            .get("automation")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let is_client = t.get("isClient").and_then(Value::as_bool).unwrap_or(false);
        if selected_tab_id.is_none() && automation && !is_client {
            selected_tab_id = Some(id);
        }
        let active_mark = if active { " * (active)" } else { "" };
        let auto_mark = if automation {
            " [automation tab — implicit actions land here]"
        } else {
            ""
        };
        let client_mark = if is_client {
            " [Tofu client — never navigated]"
        } else {
            ""
        };
        let title = t
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("(no title)");
        let url = t.get("url").and_then(Value::as_str).unwrap_or("");
        lines.push(format!(
            "  Tab {id}: {title}{active_mark}{auto_mark}{client_mark}"
        ));
        lines.push(format!("    URL: {url}"));
    }
    json!({
        "text": lines.join("\n"),
        "selected_work_tab": selected_tab_id,
    })
}

pub fn format_cookies_list(cookies: &[Value]) -> String {
    let mut lines = vec![format!(
        "{} cookies found (values redacted):\n",
        cookies.len()
    )];
    for c in cookies {
        let name = c
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("?");
        lines.push(format!("  {name} = <redacted>"));
        lines.push(format!(
            "    domain={} path={} secure={} httpOnly={} sameSite={}",
            val_to_str(c.get("domain")),
            val_to_str(c.get("path")),
            val_to_str(c.get("secure")),
            val_to_str(c.get("httpOnly")),
            val_to_str(c.get("sameSite")),
        ));
    }
    lines.push(String::new());
    lines.push(
        "Cookie values stay in the browser and cannot be replayed by shell commands.".to_owned(),
    );
    lines.push("For an authenticated server file, call browser_download_url_to_server({\"url\":\"<exact file URL>\"}); it selects server HTTP or the logged-in browser automatically.".to_owned());
    lines.join("\n")
}

pub fn format_history_list(rows: &[Value]) -> String {
    let mut lines = vec![format!("History ({} entries):\n", rows.len())];
    for h in rows {
        let title = h
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("(no title)");
        let url = val_to_str(h.get("url"));
        let visits = h.get("visitCount").and_then(Value::as_i64).unwrap_or(0);
        let last = val_to_str(h.get("lastVisitTime"));
        lines.push(format!("  {title}"));
        lines.push(format!("    URL: {url}"));
        lines.push(format!("    Visits: {visits}, Last: {last}"));
    }
    lines.join("\n")
}

pub fn format_execute_js_result(result: &Value) -> String {
    if result.is_null() {
        return "Executed successfully (no return value)".to_owned();
    }
    if let Some(m) = result.as_object() {
        if m.get("__error")
            .is_some_and(|v| !v.is_null() && v != &json!(false))
        {
            let msg = m
                .get("message")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("unknown error");
            return format!("JS Error: {msg}");
        }
    }
    if result.is_object() || result.is_array() {
        return py_json_dumps_pretty(result);
    }
    val_to_str(Some(result))
}

pub fn format_render_read_elements(
    title: &str,
    url: &str,
    elements: &[Value],
    budget: usize,
    total_count: Option<usize>,
) -> String {
    let url_b = char_slice(url, budget);
    let total = total_count.unwrap_or(elements.len());
    let head = format!("Tab: {title}\nURL: {url_b}\nFound {total} element(s):\n");
    let mut output = char_slice(&head, budget).to_owned();
    let mut out_len = char_len(&output);
    for (i, el) in elements.iter().take(budget).enumerate() {
        if out_len >= budget {
            break;
        }
        let Some(em) = el.as_object() else { continue };
        let text = val_to_str(em.get("text"));
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            let tag_raw = val_to_str(em.get("tag"));
            let tag = if tag_raw.is_empty() {
                "?"
            } else {
                tag_raw.as_str()
            };
            let piece = format!("\n[{}] <{tag}> {trimmed}", i + 1);
            let rem = budget.saturating_sub(out_len);
            let clipped = char_slice(&piece, rem);
            output.push_str(clipped);
            out_len += char_len(clipped);
        }
    }
    output
}

pub fn tab_gone_matches(note: &str) -> bool {
    TAB_GONE_RE.is_match(note)
}

pub fn format_no_match(
    kind: &str,
    query: &str,
    note: &str,
    candidates: &[String],
    add_no_auto_note: bool,
) -> String {
    let full_note = if add_no_auto_note {
        format!("{note}{NO_AUTOMATION_TAB_NOTE}")
    } else {
        note.to_owned()
    };
    let mut lines = Vec::new();
    match kind {
        "click" => {
            lines.push(format!(
                "No clear match for text=\"{query}\" ({full_note})."
            ));
            if !candidates.is_empty() {
                lines.push("Closest elements:".to_owned());
                lines.extend(candidates.iter().cloned());
            }
            lines.push("Retry with a more specific text=, or take a selector from browser_read_page(mode=\"elements\").".to_owned());
        }
        "type" => {
            lines.push(format!(
                "No input field matches text=\"{query}\" ({full_note})."
            ));
            if !candidates.is_empty() {
                lines.push("Closest fields:".to_owned());
                lines.extend(candidates.iter().cloned());
            }
        }
        _ => {
            lines.push(format!("No match for text=\"{query}\" ({full_note})."));
            if !candidates.is_empty() {
                lines.push("Closest elements:".to_owned());
                lines.extend(candidates.iter().cloned());
            }
        }
    }
    lines.join("\n")
}

pub fn format_click_result(
    result: &Value,
    selector: &str,
    matched_note: &str,
    wait_note: &str,
    receipt: &str,
    presented: &Value,
) -> String {
    let Some(map) = result.as_object() else {
        return py_json_dumps_pretty(result);
    };
    if !map.get("clicked").and_then(Value::as_bool).unwrap_or(false) {
        let code = val_to_str(presented.get("targetCode"));
        let code_note = if code.is_empty() {
            String::new()
        } else {
            format!(" [{code}]")
        };
        let extra = if map.get("targetCode").and_then(Value::as_str) == Some("TARGET_OBSCURED")
            && map
                .get("obscuring")
                .is_some_and(|v| !v.is_null() && v != &json!(""))
        {
            format!(" (obscuring: {})", val_to_str(presented.get("obscuring")))
        } else {
            String::new()
        };
        let err = val_to_str(presented.get("error"));
        return format!("Click failed: {err}{code_note}{extra}");
    }
    let click_type = if map
        .get("rightClick")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        "Right-clicked"
    } else {
        "Clicked"
    };
    let tag_raw = val_to_str(presented.get("tag"));
    let tag = char_slice(&tag_raw, 80);
    let text = val_to_str(presented.get("text"));
    let text_display = if text.is_empty() {
        String::new()
    } else {
        format!(" \"{}\"", char_slice(&text, 60))
    };
    format!(
        "{click_type} <{tag}>{text_display} (selector: {selector}){matched_note}{}{wait_note}{receipt}",
        trusted_suffix(result)
    )
}

pub fn format_press_result(result: &Value, keys: &str, receipt: &str) -> String {
    let Some(map) = result.as_object() else {
        return py_json_dumps_pretty(result);
    };
    if map.get("success").and_then(Value::as_bool).unwrap_or(false) {
        let target = val_to_str(map.get("target"));
        let target_display = if target.is_empty() {
            String::new()
        } else {
            format!(" on <{target}>")
        };
        return format!(
            "Sent keys \"{keys}\"{target_display}{}{receipt}",
            trusted_suffix(result)
        );
    }
    let err = map
        .get("error")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown error");
    format!("Keyboard input failed: {err}")
}

pub fn format_select_result(
    result: &Value,
    selector: &str,
    receipt: &str,
    presented: &Value,
) -> String {
    let Some(map) = result.as_object() else {
        return py_json_dumps_pretty(result);
    };
    if map
        .get("selected")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        let text = val_to_str(presented.get("text"));
        return format!("Selected option \"{text}\" in {selector}{receipt}");
    }
    let code = val_to_str(map.get("targetCode"));
    let code_note = if code.is_empty() {
        String::new()
    } else {
        format!(" [{code}]")
    };
    let opts_note = match presented.get("options").and_then(Value::as_array) {
        Some(opts) => {
            let shown: Vec<String> = opts
                .iter()
                .take(8)
                .map(|o| char_slice(&val_to_str(Some(o)), 40).to_owned())
                .collect();
            format!(" Available options: [\"{}\"]", shown.join("\", \""))
        }
        None => String::new(),
    };
    let err = val_to_str(presented.get("error"));
    format!("Select failed: {err}{code_note}{opts_note}")
}

pub fn handler_error_spec(kind: &str) -> Value {
    match kind {
        "list_tabs_failed" => json!({
            "code": "browser_list_tabs_failed", "retryable": true,
            "message": "Error listing tabs: browser transport failed; details withheld.",
            "next_action": "Report the failed browser read. Check the selected extension connection and bridge diagnostics, then retry after recovery. Do not infer that there are no tabs from this failed read.",
        }),
        "list_tabs_invalid" => json!({
            "code": "browser_list_tabs_invalid_result", "retryable": true,
            "message": "The browser returned an invalid tab list; details were withheld.",
            "next_action": "Reconnect the selected browser and retry the tab listing.",
        }),
        "presentation_unavailable" => json!({
            "code": "browser_presentation_unavailable", "retryable": true,
            "message": "Tab details withheld because display protection is unavailable.",
            "next_action": "Retry after the credential display authority is available.",
        }),
        "tab_policy_unavailable" => json!({
            "code": "browser_tab_policy_unavailable", "retryable": true,
            "message": "Tab access policy could not be verified; details withheld.",
            "next_action": "Retry after the browser access policy is available.",
        }),
        "close_tab_invalid" => json!({
            "code": "browser_close_tab_invalid_result", "retryable": true,
            "message": "The browser returned an invalid close result; details were withheld.",
            "next_action": "Check the browser connection and tab state before retrying.",
        }),
        _ => json!({
            "code": "browser_navigation_invalid_result", "retryable": true,
            "message": "The browser returned an invalid navigation result; details were withheld.",
            "next_action": "Check the browser connection and tab state before retrying.",
        }),
    }
}

pub fn prepare_screenshot_request(fn_args: &Value, tab_id: i64) -> Value {
    let mut params = Map::new();
    params.insert("tabId".into(), json!(tab_id));
    if let Some(fmt) = fn_args
        .get("format")
        .filter(|v| !v.is_null() && **v != json!(""))
    {
        params.insert("format".into(), fmt.clone());
    }
    let full_page_opt_out = fn_args.get("fullPage") == Some(&Value::Bool(false));
    if full_page_opt_out {
        params.insert("fullPage".into(), Value::Bool(false));
    }
    let timeout = if full_page_opt_out { 30 } else { 60 };
    json!({"params": Value::Object(params), "timeout": timeout})
}

pub fn build_screenshot_envelope(
    result: &Value,
    compressed_url: &str,
    fmt: &str,
    original_size: usize,
    compression_applied: bool,
) -> Value {
    let mut out = Map::new();
    out.insert("__screenshot__".into(), Value::Bool(true));
    out.insert("dataUrl".into(), Value::String(compressed_url.to_owned()));
    out.insert("format".into(), Value::String(fmt.to_owned()));
    out.insert("originalSize".into(), json!(original_size));
    out.insert(
        "compressedSize".into(),
        json!(compressed_url.chars().count()),
    );
    out.insert(
        "compressionApplied".into(),
        Value::Bool(compression_applied),
    );
    out.insert(
        "fullPage".into(),
        Value::Bool(
            result
                .get("fullPage")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        ),
    );
    for key in ["width", "height", "contentHeight"] {
        if let Some(v) = result.get(key).filter(|v| !v.is_null()) {
            out.insert(key.into(), v.clone());
        }
    }
    if result
        .get("truncatedHeight")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        out.insert("truncatedHeight".into(), Value::Bool(true));
    }
    if let Some(reason) = result
        .get("fallbackReason")
        .filter(|v| !v.is_null() && **v != json!(""))
    {
        out.insert("fallbackReason".into(), reason.clone());
    }
    Value::Object(out)
}

pub fn clip_utf16_title(title: &str, max_bytes: usize) -> String {
    let max_units = max_bytes / 2;
    let mut out = String::new();
    let mut units = 0usize;
    for ch in title.chars() {
        let len = ch.len_utf16();
        if units + len > max_units {
            break;
        }
        out.push(ch);
        units += len;
    }
    out
}

pub fn format_target_miss(
    body: &str,
    target_kind: &str,
    target_query: &str,
    page_text_len: usize,
    islands_report: &str,
) -> String {
    if !target_query.is_empty() {
        let q = py_json_dumps(&Value::String(target_query.to_owned()));
        return format!(
            "{body}\n\nNo content matched the requested target query {q}: the page has {page_text_len} chars of accepted text, but the query does not occur verbatim (case-insensitive) in that text or in any record.\nNext step: retry browser_read_page without target.query, or with a shorter or different keyword.{islands_report}"
        );
    }
    format!(
        "{body}\n\nNo content matched the requested target kind \"{target_kind}\": the page has {page_text_len} chars of accepted text, but none of it is content of that kind.\nNext step: retry browser_read_page with target.kind=\"auto\", or without target.{islands_report}"
    )
}

pub fn format_sparse_diagnostic(
    body: &str,
    summary: &str,
    original_url: &str,
    shown_url: &str,
    page_text_len: usize,
    islands_report: &str,
) -> String {
    let research_hint = if shown_url == original_url {
        format!(
            "browser_research_page(url={})",
            py_json_dumps(&Value::String(original_url.to_owned()))
        )
    } else {
        "browser_research_page with an authorized original URL".to_owned()
    };
    format!(
        "Text extraction is sparse ({page_text_len} chars of page text accepted) — the page is likely Canvas/SVG/SPA-rendered.\nNext steps: {research_hint} for automatic network/state/scroll extraction, browser_screenshot to SEE the layout, or mode=\"app_state\" for framework/chart data.\n\n--- Structural summary ---\n{summary}\n\n--- Extracted text (sparse) ---\n{body}{islands_report}"
    )
}

pub fn build_interact_command(
    kind: &str,
    fn_args: &Value,
    tab_id: Option<i64>,
    selector: &str,
    forward_target: &str,
) -> Value {
    let args = fn_args.as_object();
    let mut params = Map::new();
    let tid = tab_id.unwrap_or(0);
    let (cmd, timeout): (&str, i64) = match kind {
        "click" => {
            params.insert("tabId".into(), json!(tid));
            params.insert("selector".into(), Value::String(selector.to_owned()));
            params.insert(
                "rightClick".into(),
                args.and_then(|m| m.get("rightClick"))
                    .cloned()
                    .unwrap_or(Value::Bool(false)),
            );
            params.insert(
                "scrollTo".into(),
                args.and_then(|m| m.get("scrollTo"))
                    .cloned()
                    .unwrap_or(Value::Bool(true)),
            );
            if !forward_target.is_empty() {
                params.insert(
                    "forwardTarget".into(),
                    Value::String(forward_target.to_owned()),
                );
            }
            ("click_element", 15)
        }
        "type" => {
            params.insert("tabId".into(), json!(tid));
            params.insert("selector".into(), Value::String(selector.to_owned()));
            params.insert(
                "text".into(),
                Value::String(val_to_str(args.and_then(|m| m.get("value")))),
            );
            params.insert(
                "clearFirst".into(),
                args.and_then(|m| m.get("clearFirst"))
                    .cloned()
                    .unwrap_or(Value::Bool(true)),
            );
            ("type_text", 10)
        }
        "press" => {
            let keys = val_to_str(args.and_then(|m| m.get("keys")));
            if keys.is_empty() {
                return json!({"ok": false, "error": "Error: keys is required."});
            }
            params.insert("tabId".into(), json!(tid));
            params.insert("keys".into(), Value::String(keys));
            if let Some(sel) = args
                .and_then(|m| m.get("selector"))
                .filter(|v| !v.is_null() && **v != json!(""))
            {
                params.insert("selector".into(), sel.clone());
            }
            ("keyboard_input", 10)
        }
        "check" => {
            params.insert("tabId".into(), json!(tid));
            params.insert("selector".into(), Value::String(selector.to_owned()));
            params.insert(
                "checked".into(),
                Value::Bool(
                    args.and_then(|m| m.get("checked"))
                        .map(|v| !matches!(v, Value::Null | Value::Bool(false)))
                        .unwrap_or(true),
                ),
            );
            params.insert(
                "scrollTo".into(),
                args.and_then(|m| m.get("scrollTo"))
                    .cloned()
                    .unwrap_or(Value::Bool(true)),
            );
            if !forward_target.is_empty() {
                params.insert(
                    "forwardTarget".into(),
                    Value::String(forward_target.to_owned()),
                );
            }
            ("set_checked", 15)
        }
        "select" => {
            params.insert("tabId".into(), json!(tid));
            params.insert("selector".into(), Value::String(selector.to_owned()));
            params.insert(
                "option".into(),
                Value::String(val_to_str(args.and_then(|m| m.get("option")))),
            );
            params.insert(
                "exact".into(),
                args.and_then(|m| m.get("exact"))
                    .cloned()
                    .unwrap_or(Value::Bool(true)),
            );
            params.insert(
                "timeoutMs".into(),
                json!(args
                    .and_then(|m| m.get("timeoutMs"))
                    .and_then(Value::as_i64)
                    .unwrap_or(3000)),
            );
            if !forward_target.is_empty() {
                params.insert(
                    "forwardTarget".into(),
                    Value::String(forward_target.to_owned()),
                );
            }
            ("select_option", 20)
        }
        "scroll" => {
            params.insert("tabId".into(), json!(tid));
            let sel = args
                .and_then(|m| m.get("selector"))
                .filter(|v| !v.is_null() && **v != json!(""));
            if let Some(s) = sel {
                params.insert("selector".into(), s.clone());
            } else {
                params.insert(
                    "direction".into(),
                    args.and_then(|m| m.get("direction"))
                        .cloned()
                        .unwrap_or_else(|| Value::String("down".to_owned())),
                );
                if let Some(amt) = args.and_then(|m| m.get("amount")).and_then(Value::as_i64) {
                    params.insert("amount".into(), json!(amt));
                }
            }
            ("scroll_page", 10)
        }
        "close_tab" => {
            if let Some(t) = args.and_then(|m| m.get("tabId")).and_then(Value::as_i64) {
                params.insert("tabId".into(), json!(t));
            }
            if let Some(arr) = args
                .and_then(|m| m.get("tabIds"))
                .and_then(Value::as_array)
                .filter(|a| !a.is_empty())
            {
                let ids: Vec<Value> = arr
                    .iter()
                    .filter_map(Value::as_i64)
                    .map(|v| json!(v))
                    .collect();
                params.insert("tabIds".into(), Value::Array(ids));
            }
            ("close_tab", 10)
        }
        _ => return json!({"ok": false, "error": format!("Unknown interact kind: {kind}")}),
    };
    json!({"ok": true, "command": cmd, "params": Value::Object(params), "timeout": timeout})
}

pub fn format_type_result(
    result: &Value,
    value_len: usize,
    selector: &str,
    clear_first: bool,
    matched_note: &str,
    receipt: &str,
) -> String {
    if let Some(err) = result
        .as_object()
        .and_then(|m| m.get("error"))
        .filter(|v| !v.is_null() && **v != json!("") && **v != json!(false))
    {
        return format!("Type failed: {}", val_to_str(Some(err)));
    }
    let mode = if clear_first {
        "replaced"
    } else {
        "appended to"
    };
    format!(
        "Typed {value_len} chars into {selector} ({mode} existing content){matched_note}{receipt}"
    )
}

pub fn format_navigate_result(
    is_create: bool,
    tab_id: Option<i64>,
    result: &Value,
    dest: &str,
) -> String {
    let m = result.as_object();
    if is_create {
        let new_id = m
            .and_then(|o| o.get("id"))
            .map(|v| val_to_str(Some(v)))
            .unwrap_or_else(|| "None".to_owned());
        return format!("Opened new tab #{new_id} -> {dest} (now the working tab)");
    }
    let fallback_id = tab_id.map(|t| t.to_string()).unwrap_or_default();
    let res_id = m
        .and_then(|o| o.get("id"))
        .filter(|v| !v.is_null())
        .map(|v| val_to_str(Some(v)))
        .unwrap_or_else(|| fallback_id.clone());
    if m.and_then(|o| o.get("redirectedToNewTab"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return format!(
            "Tab #{fallback_id} is the Tofu client tab and is never navigated; opened new tab #{res_id} -> {dest} instead (now the working tab)"
        );
    }
    let status = m
        .and_then(|o| o.get("status"))
        .filter(|v| !v.is_null())
        .map(|v| val_to_str(Some(v)))
        .unwrap_or_else(|| "?".to_owned());
    format!("Navigated tab #{res_id} -> {dest} (status: {status})")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_handler_formatters_and_utf16_clip() {
        assert!(tab_gone_matches(
            "element discovery failed: Tab 42 not found"
        ));
        assert!(!tab_gone_matches("element not found"));
        let msg = format_no_match(
            "click",
            "Login",
            "ambiguous",
            &["  <button> Login".into()],
            false,
        );
        assert!(msg.contains("No clear match for text=\"Login\""));
        let clicked = format_click_result(
            &json!({"clicked": true, "trusted": true}),
            "#go",
            "",
            "",
            "",
            &json!({"tag": "button", "text": "Go"}),
        );
        assert!(clicked.contains("Clicked <button> \"Go\" (selector: #go) [trusted CDP input]"));
        // Astral char (😀 = 2 UTF-16 units = 4 bytes) must not be split
        let astral = format!("{}😀", "a".repeat(239));
        assert_eq!(clip_utf16_title(&astral, 480).chars().count(), 239);
        let spec = handler_error_spec("list_tabs_failed");
        assert_eq!(spec["code"], "browser_list_tabs_failed");
        let cmd = build_interact_command(
            "click",
            &json!({"rightClick": true}),
            Some(5),
            "#btn",
            "#inner",
        );
        assert_eq!(cmd["command"], "click_element");
        assert_eq!(cmd["params"]["forwardTarget"], "#inner");
        assert!(format_type_result(&json!({}), 4, "#in", true, "", "").contains("Typed 4 chars"));
        assert!(format_navigate_result(
            false,
            Some(3),
            &json!({"id": 9, "redirectedToNewTab": true}),
            "https://a.test"
        )
        .contains("Tofu client tab"));
    }
}
