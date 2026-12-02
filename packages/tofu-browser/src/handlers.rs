//! Pure-Rust formatting, validation, and payload shaping for browser tool handlers
//! (`lib/browser/handlers/{_interact,_page,_tabs,_capture}.py`).

use serde_json::{json, Map, Value};

use crate::url_util::{char_len, char_slice, py_json_dumps_pretty, val_to_str};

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
