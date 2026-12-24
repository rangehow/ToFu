//! Native OS Accessibility Tree & foreground window introspection for
//! Skydive-style hybrid grounding (`desktop_ax_tree`).
//!
//! Combines semantic control names/roles/bounding boxes with visual pixels so
//! computer-use agents can target UI elements reliably without pure pixel guessing.

use serde_json::{json, Value};

/// Maximum accessibility nodes returned in one bounded snapshot.
const MAX_AX_NODES: usize = 200;

/// Inspect the current foreground window and its accessible UI controls.
pub(crate) fn inspect(params: &Value) -> Value {
    let max_nodes = params
        .get("max_nodes")
        .and_then(Value::as_u64)
        .unwrap_or(MAX_AX_NODES as u64)
        .clamp(1, MAX_AX_NODES as u64) as usize;
    match inspect_platform(max_nodes) {
        Ok(val) => val,
        Err(err) => json!({ "error": err }),
    }
}

#[cfg(target_os = "linux")]
fn inspect_platform(max_nodes: usize) -> Result<Value, String> {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _, Window};

    let display = super::x11::session()?;
    let (conn, screen_idx) = x11rb::connect(Some(&display))
        .map_err(|e| format!("gui_unavailable: cannot connect to X display {display}: {e}"))?;
    let root = conn
        .setup()
        .roots
        .get(screen_idx)
        .ok_or("gui_unavailable: invalid X11 screen index")?
        .root;

    let atom_active = conn
        .intern_atom(false, b"_NET_ACTIVE_WINDOW")
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| r.atom)
        .unwrap_or(0);
    let atom_wm_name = conn
        .intern_atom(false, b"_NET_WM_NAME")
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| r.atom)
        .unwrap_or(0);
    let atom_utf8 = conn
        .intern_atom(false, b"UTF8_STRING")
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| r.atom)
        .unwrap_or(0);

    let active_win: Window = if atom_active != 0 {
        conn.get_property(false, root, atom_active, AtomEnum::WINDOW, 0, 1)
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().and_then(|mut it| it.next()))
            .filter(|&w| w != 0)
            .unwrap_or(root)
    } else {
        root
    };

    let title = read_window_title(&conn, active_win, atom_wm_name, atom_utf8);
    let wm_class = read_window_class(&conn, active_win);
    let rect = read_window_rect(&conn, root, active_win);

    // Collect top-level visible child windows of the active frame as baseline structural nodes.
    let mut nodes: Vec<Value> = Vec::new();
    if let Ok(cookie) = conn.query_tree(active_win) {
        if let Ok(tree) = cookie.reply() {
            for &child in tree.children.iter().take(max_nodes) {
                let Ok(attr_c) = conn.get_window_attributes(child) else {
                    continue;
                };
                let Ok(attr) = attr_c.reply() else {
                    continue;
                };
                if attr.map_state != x11rb::protocol::xproto::MapState::VIEWABLE {
                    continue;
                }
                let child_rect = read_window_rect(&conn, root, child);
                let w = child_rect["width"].as_i64().unwrap_or(0);
                let h = child_rect["height"].as_i64().unwrap_or(0);
                if w <= 0 || h <= 0 {
                    continue;
                }
                let child_title = read_window_title(&conn, child, atom_wm_name, atom_utf8);
                let child_class = read_window_class(&conn, child);
                let x = child_rect["x"].as_i64().unwrap_or(0);
                let y = child_rect["y"].as_i64().unwrap_or(0);
                nodes.push(json!({
                    "role": "window",
                    "name": if child_title.is_empty() { child_class } else { child_title },
                    "rect": child_rect,
                    "cx": x.saturating_add(w / 2),
                    "cy": y.saturating_add(h / 2),
                }));
            }
        }
    }

    Ok(json!({
        "ok": true,
        "backend": "x11_window",
        "window": {
            "id": active_win,
            "title": title,
            "class": wm_class,
            "rect": rect,
        },
        "count": nodes.len(),
        "nodes": nodes,
    }))
}

#[cfg(target_os = "linux")]
fn read_window_title(
    conn: &x11rb::rust_connection::RustConnection,
    win: x11rb::protocol::xproto::Window,
    atom_wm_name: u32,
    atom_utf8: u32,
) -> String {
    use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _};
    if atom_wm_name != 0 && atom_utf8 != 0 {
        if let Ok(c) = conn.get_property(false, win, atom_wm_name, atom_utf8, 0, 256) {
            if let Ok(r) = c.reply() {
                if !r.value.is_empty() {
                    return String::from_utf8_lossy(&r.value)
                        .trim_end_matches('\0')
                        .chars()
                        .take(200)
                        .collect();
                }
            }
        }
    }
    if let Ok(c) = conn.get_property(false, win, AtomEnum::WM_NAME, AtomEnum::STRING, 0, 256) {
        if let Ok(r) = c.reply() {
            if !r.value.is_empty() {
                return String::from_utf8_lossy(&r.value)
                    .trim_end_matches('\0')
                    .chars()
                    .take(200)
                    .collect();
            }
        }
    }
    String::new()
}

#[cfg(target_os = "linux")]
fn read_window_class(
    conn: &x11rb::rust_connection::RustConnection,
    win: x11rb::protocol::xproto::Window,
) -> String {
    use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _};
    if let Ok(c) = conn.get_property(false, win, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 128) {
        if let Ok(r) = c.reply() {
            if !r.value.is_empty() {
                return String::from_utf8_lossy(&r.value)
                    .split('\0')
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join(".");
            }
        }
    }
    String::new()
}

#[cfg(target_os = "linux")]
fn read_window_rect(
    conn: &x11rb::rust_connection::RustConnection,
    root: x11rb::protocol::xproto::Window,
    win: x11rb::protocol::xproto::Window,
) -> Value {
    use x11rb::protocol::xproto::ConnectionExt as _;
    let Ok(geo_c) = conn.get_geometry(win) else {
        return json!({"x": 0, "y": 0, "width": 0, "height": 0});
    };
    let Ok(geo) = geo_c.reply() else {
        return json!({"x": 0, "y": 0, "width": 0, "height": 0});
    };
    let (abs_x, abs_y) = conn
        .translate_coordinates(win, root, 0, 0)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|t| (i64::from(t.dst_x), i64::from(t.dst_y)))
        .unwrap_or((i64::from(geo.x), i64::from(geo.y)));
    json!({
        "x": abs_x,
        "y": abs_y,
        "width": geo.width,
        "height": geo.height,
    })
}

#[cfg(target_os = "macos")]
fn inspect_platform(max_nodes: usize) -> Result<Value, String> {
    let script = format!(
        r#"tell application "System Events"
            set frontApp to first application process whose frontmost is true
            set appName to name of frontApp
            set outList to {{}}
            try
                set win to front window of frontApp
                set winTitle to name of win
                set uiElems to entire contents of win
                set n to 0
                repeat with e in uiElems
                    if n >= {max_nodes} then exit repeat
                    try
                        set r to role of e
                        set t to ""
                        try
                            set t to name of e
                        end try
                        if t is "" then
                            try
                                set t to description of e
                            end try
                        end if
                        set p to position of e
                        set s to size of e
                        set end of outList to r & tab & t & tab & (item 1 of p) & "," & (item 2 of p) & "," & (item 1 of s) & "," & (item 2 of s)
                        set n to n + 1
                    end try
                end repeat
            on error
                set winTitle to ""
            end try
            return appName & linefeed & winTitle & linefeed & (my joinList(outList, linefeed))
        end tell
        on joinList(lst, delim)
            set AppleScript's text item delimiters to delim
            set txt to lst as text
            set AppleScript's text item delimiters to ""
            return txt
        end joinList"#
    );
    let mut cmd = std::process::Command::new("osascript");
    cmd.arg("-e").arg(&script);
    let out =
        crate::util::run_short_probe(cmd).map_err(|e| format!("macOS AX probe failed: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut lines = stdout.lines();
    let app_name = lines.next().unwrap_or("").to_owned();
    let win_title = lines.next().unwrap_or("").to_owned();
    let mut nodes = Vec::new();
    for line in lines.take(max_nodes) {
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() < 3 {
            continue;
        }
        let coords: Vec<i64> = parts[2]
            .split(',')
            .filter_map(|s| s.trim().parse::<i64>().ok())
            .collect();
        if coords.len() != 4 || coords[2] <= 0 || coords[3] <= 0 {
            continue;
        }
        nodes.push(json!({
            "role": parts[0],
            "name": parts[1],
            "rect": { "x": coords[0], "y": coords[1], "width": coords[2], "height": coords[3] },
            "cx": coords[0].saturating_add(coords[2] / 2),
            "cy": coords[1].saturating_add(coords[3] / 2),
        }));
    }
    Ok(json!({
        "ok": true,
        "backend": "macos_ax",
        "window": { "title": win_title, "class": app_name },
        "count": nodes.len(),
        "nodes": nodes,
    }))
}

#[cfg(windows)]
fn inspect_platform(_max_nodes: usize) -> Result<Value, String> {
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowRect, GetWindowTextW,
    };
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.is_null() {
        return Err("gui_unavailable: no foreground window".into());
    }
    let mut buf = [0u16; 256];
    let len = unsafe { GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
    let title = if len > 0 {
        String::from_utf16_lossy(&buf[..len as usize])
    } else {
        String::new()
    };
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    let _ = unsafe { GetWindowRect(hwnd, &mut rect) };
    Ok(json!({
        "ok": true,
        "backend": "win32_window",
        "window": {
            "title": title,
            "rect": {
                "x": rect.left,
                "y": rect.top,
                "width": rect.right.saturating_sub(rect.left).max(0),
                "height": rect.bottom.saturating_sub(rect.top).max(0),
            }
        },
        "count": 0,
        "nodes": [],
    }))
}
