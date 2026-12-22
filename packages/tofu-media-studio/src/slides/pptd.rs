use crate::common::{py_round_i64, py_str, py_str_or_empty, RpcError, RpcResult};
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

use super::motion::validate_page_motion;

pub const DEFAULT_WIDTH: i64 = 1280;
pub const DEFAULT_HEIGHT: i64 = 720;

pub const ELEMENT_TYPES: &[&str] = &["text", "shape", "line", "image", "icon", "table", "chart"];

pub const CHART_TYPES: &[&str] = &["bar", "column", "line", "pie", "area", "doughnut", "radar"];

pub const SHAPES_KNOWN: &[&str] = &[
    "rect",
    "roundRect",
    "ellipse",
    "triangle",
    "diamond",
    "homePlate",
    "chevron",
    "donut",
    "star5",
    "rightArrow",
    "leftArrow",
    "upArrow",
    "downArrow",
    "leftRightArrow",
    "pentagon",
    "hexagon",
    "parallelogram",
    "trapezoid",
    "cross",
    "ring",
    "heart",
    "lightningBolt",
    "cloud",
    "bracePair",
    "bracketPair",
    "wedgeRectCallout",
    "wedgeRoundRectCallout",
    "round1Rect",
    "round2SameRect",
    "custom",
];

pub const WCAG_TEXT_CONTRAST: f64 = 4.5;
pub const WCAG_NON_TEXT_CONTRAST: f64 = 3.0;

pub const CHART_PALETTE_TOKENS: &[(&str, &str)] = &[
    ("$primary", "#16283C"),
    ("$accent", "#C0652B"),
    ("$muted", "#6B7280"),
    ("$ink", "#1B2430"),
];

pub fn hex_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^#(?:[0-9a-fA-F]{6}|[0-9a-fA-F]{8})$").expect("valid regex"))
}

pub fn token_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\$([A-Za-z0-9_-]+)$").expect("valid regex"))
}

fn drive_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z]:/").expect("valid regex"))
}

fn remote_url_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(?:https?://|data:)").expect("valid regex"))
}

fn icon_name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(?:fas|far|fab):[a-z0-9-]+$").expect("valid regex"))
}

pub fn default_text_style() -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("color".to_string(), json!("#000000"));
    m.insert("fontSize".to_string(), json!(18));
    m.insert("fontFamily".to_string(), json!("MiSans"));
    m.insert("bold".to_string(), json!(false));
    m.insert("italic".to_string(), json!(false));
    m.insert("lineHeight".to_string(), json!(1.0));
    m.insert("letterSpacing".to_string(), json!(0));
    m.insert("marginTop".to_string(), json!(0));
    m
}

/// Lexical + canonicalize-prefix realpath approximation matching Python's os.path.realpath
/// even when the trailing path does not exist yet.
pub fn realpath_like(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(path)
    };
    // First lexically normalize . and ..
    let mut normalized = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::Prefix(p) => normalized.push(p.as_os_str()),
            Component::RootDir => normalized.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            Component::Normal(s) => normalized.push(s),
        }
    }
    if let Ok(c) = std::fs::canonicalize(&normalized) {
        return c;
    }
    // Walk up until an existing ancestor is found, canonicalize it, and append suffix.
    let mut suffix: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = normalized.as_path();
    while let Some(parent) = cur.parent() {
        if let Some(name) = cur.file_name() {
            suffix.push(name.to_os_string());
        }
        if parent.exists() {
            let mut base = std::fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
            for seg in suffix.into_iter().rev() {
                base.push(seg);
            }
            return base;
        }
        cur = parent;
    }
    normalized
}

pub fn safe_rel(root: &str, rel: &Value) -> Result<String, RpcError> {
    let rel_str = match rel {
        Value::String(s) if !s.trim().is_empty() => s.trim().replace('\\', "/"),
        _ => {
            return Err(RpcError::new(
                "PPTDError",
                "page/media path must be a non-empty string",
            ))
        }
    };
    if rel_str.starts_with('/') || drive_re().is_match(&rel_str) {
        return Err(RpcError::new(
            "PPTDError",
            format!("absolute paths are not allowed in a deck: {rel_str}"),
        ));
    }
    let root_real = realpath_like(Path::new(root));
    let candidate = realpath_like(&root_real.join(&rel_str));
    let root_s = root_real.to_string_lossy();
    let cand_s = candidate.to_string_lossy();
    let sep = std::path::MAIN_SEPARATOR;
    let prefix = if root_s.ends_with(sep) {
        root_s.to_string()
    } else {
        format!("{root_s}{sep}")
    };
    if !(cand_s == root_s || cand_s.starts_with(&prefix)) {
        return Err(RpcError::new(
            "PPTDError",
            format!("path escapes the deck directory: {rel_str}"),
        ));
    }
    Ok(cand_s.into_owned())
}

pub fn resolve_media(deck_root: &str, src: &Value) -> Result<String, RpcError> {
    let s = src.as_str().unwrap_or_default();
    if remote_url_re().is_match(s) {
        return Ok(s.to_string());
    }
    safe_rel(deck_root, src)
}

/// The editor's bounded display projection of the page's editable elements.
pub fn page_element_inventory(page: &Value) -> RpcResult<Vec<Value>> {
    static MARKUP: OnceLock<Regex> = OnceLock::new();
    let markup = MARKUP.get_or_init(|| Regex::new(r"<[^>]+>").expect("valid markup pattern"));
    let elements = super::components::expand_page_components(page)?;
    Ok(elements
        .iter()
        .filter_map(Value::as_object)
        .map(|element| {
            let content = element.get("content").and_then(Value::as_object);
            let field = |key| content.and_then(|content| content.get(key));
            let text = py_str_or_empty(field("text"));
            let text: String = markup
                .replace_all(&text, "")
                .trim()
                .chars()
                .take(120)
                .collect();
            let style: Map<String, Value> =
                ["fontSize", "color", "bold", "italic", "fontFamily", "align"]
                    .into_iter()
                    .filter_map(|key| {
                        field(key)
                            .filter(|value| !value.is_null())
                            .map(|value| (key.to_owned(), value.clone()))
                    })
                    .collect();
            let source: String = py_str_or_empty(element.get("src"))
                .chars()
                .take(200)
                .collect();
            json!({
                "elementId": py_str_or_empty(element.get("elementId")),
                "elementType": py_str_or_empty(element.get("elementType")),
                "bounds": element.get("bounds"),
                "text": text,
                "style": style,
                "src": (!source.is_empty()).then_some(source),
            })
        })
        .collect())
}

pub fn table_rows(element: &Value) -> Vec<Vec<Value>> {
    let Some(rows) = element.get("rows").and_then(Value::as_array) else {
        return Vec::new();
    };
    rows.iter()
        .map(|row| {
            let Some(arr) = row.as_array() else {
                return Vec::new();
            };
            arr.iter()
                .map(|cell| {
                    if cell.is_object() {
                        cell.clone()
                    } else if cell.is_null() {
                        json!({"text": ""})
                    } else {
                        json!({"text": py_str(cell)})
                    }
                })
                .collect()
        })
        .collect()
}

pub fn resolve_color(value: &Value, theme: &Value, default: &str) -> String {
    let Some(s) = value.as_str() else {
        return default.to_string();
    };
    if s.is_empty() {
        return default.to_string();
    }
    let trimmed = s.trim();
    if let Some(cap) = token_re().captures(trimmed) {
        if let Some(hit) = theme
            .get("colors")
            .and_then(|c| c.get(&cap[1]))
            .and_then(Value::as_str)
        {
            if !hit.is_empty() {
                return hit.to_string();
            }
        }
        return default.to_string();
    }
    trimmed.to_string()
}

pub fn text_style(content: &Value, theme: &Value) -> Map<String, Value> {
    let mut out = default_text_style();
    let content_obj = content.as_object();
    if let Some(ref_str) = content_obj
        .and_then(|c| c.get("style"))
        .and_then(Value::as_str)
    {
        let key = token_re()
            .captures(ref_str.trim())
            .map(|c| c[1].to_string())
            .unwrap_or_else(|| ref_str.to_string());
        if let Some(named) = theme
            .get("textStyles")
            .and_then(|ts| ts.get(&key))
            .and_then(Value::as_object)
        {
            for (k, v) in named {
                if !v.is_null() {
                    out.insert(k.clone(), v.clone());
                }
            }
        }
    }
    if let Some(c) = content_obj {
        for key in [
            "color",
            "fontSize",
            "fontFamily",
            "bold",
            "italic",
            "backgroundColor",
            "lineHeight",
            "lineHeightPx",
            "letterSpacing",
            "marginTop",
        ] {
            if let Some(v) = c.get(key) {
                if !v.is_null() {
                    out.insert(key.to_string(), v.clone());
                }
            }
        }
    }
    let color_val = out.get("color").cloned().unwrap_or(Value::Null);
    out.insert(
        "color".to_string(),
        Value::String(resolve_color(&color_val, theme, "#000000")),
    );
    if let Some(bg) = out.get("backgroundColor").cloned() {
        let truthy = match &bg {
            Value::Null => false,
            Value::String(s) => !s.is_empty(),
            _ => true,
        };
        if truthy {
            out.insert(
                "backgroundColor".to_string(),
                Value::String(resolve_color(&bg, theme, "")),
            );
        }
    }
    out
}

pub fn relative_luminance(color: &str) -> f64 {
    let trimmed = color.trim().trim_start_matches('#');
    let hex6 = if trimmed
        .as_bytes()
        .get(..6)
        .is_some_and(|p| p.iter().all(u8::is_ascii_hexdigit))
    {
        &trimmed[..6]
    } else {
        "000000"
    };
    let mut linear = [0.0f64; 3];
    for (idx, start) in [0usize, 2, 4].iter().enumerate() {
        let ch = u8::from_str_radix(&hex6[*start..*start + 2], 16).unwrap_or(0) as f64 / 255.0;
        linear[idx] = if ch <= 0.04045 {
            ch / 12.92
        } else {
            ((ch + 0.055) / 1.055).powf(2.4)
        };
    }
    0.2126 * linear[0] + 0.7152 * linear[1] + 0.0722 * linear[2]
}

pub fn contrast_ratio(first: &str, second: &str) -> f64 {
    let l1 = relative_luminance(first);
    let l2 = relative_luminance(second);
    let (high, low) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
    (high + 0.05) / (low + 0.05)
}

pub fn fill_color(fill: &Value, theme: &Value) -> String {
    let Some(obj) = fill.as_object() else {
        return String::new();
    };
    match obj.get("type").and_then(Value::as_str) {
        Some("solid") => {
            let color = resolve_color(obj.get("color").unwrap_or(&Value::Null), theme, "");
            if hex_re().is_match(&color) {
                color
            } else {
                String::new()
            }
        }
        Some("gradient") => {
            let stops: Vec<String> = obj
                .get("stops")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|s| {
                            let c =
                                resolve_color(s.get("color").unwrap_or(&Value::Null), theme, "");
                            if hex_re().is_match(&c) {
                                Some(c)
                            } else {
                                None
                            }
                        })
                        .collect()
                })
                .unwrap_or_default();
            if stops.is_empty() {
                return String::new();
            }
            let n = stops.len() as f64;
            let mut mean = [0u8; 3];
            for (idx, start) in [0usize, 2, 4].iter().enumerate() {
                let sum: f64 = stops
                    .iter()
                    .map(|s| {
                        let h = s.trim_start_matches('#');
                        u8::from_str_radix(&h[*start..*start + 2], 16).unwrap_or(0) as f64
                    })
                    .sum();
                mean[idx] = py_round_i64(sum / n).clamp(0, 255) as u8;
            }
            format!("#{:02X}{:02X}{:02X}", mean[0], mean[1], mean[2])
        }
        _ => String::new(),
    }
}

fn bounds_4(v: &Value) -> [f64; 4] {
    if let Some(arr) = v.get("bounds").and_then(Value::as_array) {
        if arr.len() >= 4 {
            return [
                arr[0].as_f64().unwrap_or(0.0),
                arr[1].as_f64().unwrap_or(0.0),
                arr[2].as_f64().unwrap_or(0.0),
                arr[3].as_f64().unwrap_or(0.0),
            ];
        }
    }
    [0.0, 0.0, 0.0, 0.0]
}

pub fn element_backdrop_color(
    page_background: &Value,
    page_elements: &[Value],
    element: &Value,
    theme: &Value,
) -> String {
    let [x, y, w, h] = bounds_4(element);
    let cx = x + w / 2.0;
    let cy = y + h / 2.0;
    let limit = page_elements
        .iter()
        .position(|e| e == element)
        .unwrap_or(page_elements.len());
    for other in page_elements[..limit].iter().rev() {
        if other.get("elementType").and_then(Value::as_str) != Some("shape") {
            continue;
        }
        let [ox, oy, ow, oh] = bounds_4(other);
        let color = fill_color(other.get("fill").unwrap_or(&Value::Null), theme);
        if !color.is_empty() && ox <= cx && cx <= ox + ow && oy <= cy && cy <= oy + oh {
            return color;
        }
    }
    let bg = fill_color(page_background, theme);
    if !bg.is_empty() {
        return bg;
    }
    let tok = resolve_color(&Value::String("$bg".to_string()), theme, "");
    if !tok.is_empty() {
        tok
    } else {
        "#FFFFFF".to_string()
    }
}

pub fn readable_text_colors(theme: &Value, backdrop: &str) -> (String, String) {
    let mut text = String::new();
    for tok in ["$ink", "$bg"] {
        let c = resolve_color(&Value::String(tok.to_string()), theme, "");
        if hex_re().is_match(&c) && contrast_ratio(&c, backdrop) >= WCAG_TEXT_CONTRAST {
            text = c;
            break;
        }
    }
    if text.is_empty() {
        let cb = contrast_ratio("#000000", backdrop);
        let cw = contrast_ratio("#FFFFFF", backdrop);
        text = if cb >= cw {
            "#000000".to_string()
        } else {
            "#FFFFFF".to_string()
        };
    }
    let mut muted = resolve_color(&Value::String("$muted".to_string()), theme, "");
    if !(hex_re().is_match(&muted) && contrast_ratio(&muted, backdrop) >= WCAG_TEXT_CONTRAST) {
        muted = text.clone();
    }
    let t7 = text.chars().take(7).collect();
    let m7 = muted.chars().take(7).collect();
    (t7, m7)
}

pub fn chart_series_palette(theme: &Value, backdrop: &str) -> Vec<String> {
    let mut colors: Vec<String> = CHART_PALETTE_TOKENS
        .iter()
        .map(|(tok, fb)| resolve_color(&Value::String((*tok).to_string()), theme, fb))
        .collect();
    if !hex_re().is_match(backdrop) {
        return colors;
    }
    colors.sort_by_key(|c| {
        !(hex_re().is_match(c) && contrast_ratio(c, backdrop) >= WCAG_NON_TEXT_CONTRAST)
    });
    colors
}

pub fn shared_value_max(page_elements: &[Value], element: &Value) -> Option<f64> {
    fn chart_key(chart: &Value) -> Option<Vec<String>> {
        let ctype = chart
            .get("chartType")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("column");
        if ctype == "pie" || ctype == "doughnut" {
            return None;
        }
        let series = chart.get("data")?.get("series")?.as_array()?;
        let mut names: HashSet<String> = HashSet::new();
        for s in series {
            if s.is_object() {
                let n = py_str_or_empty(s.get("name"));
                names.insert(n);
            }
        }
        if names.is_empty() || names.contains("") {
            return None;
        }
        let mut sorted: Vec<String> = names.into_iter().collect();
        sorted.sort();
        Some(sorted)
    }

    let own = chart_key(element)?;
    let peers: Vec<&Value> = page_elements
        .iter()
        .filter(|c| {
            c.is_object()
                && c.get("elementType").and_then(Value::as_str) == Some("chart")
                && chart_key(c).as_ref() == Some(&own)
        })
        .collect();
    if peers.len() < 2 {
        return None;
    }
    let mut values: Vec<f64> = Vec::new();
    for chart in peers {
        if let Some(series) = chart
            .get("data")
            .and_then(|d| d.get("series"))
            .and_then(Value::as_array)
        {
            for s in series {
                if let Some(vals) = s.get("values").and_then(Value::as_array) {
                    for v in vals {
                        let f = match v {
                            Value::Number(n) => n.as_f64()?,
                            Value::String(s) => s.trim().parse::<f64>().ok()?,
                            Value::Bool(b) => {
                                if *b {
                                    1.0
                                } else {
                                    0.0
                                }
                            }
                            _ => return None,
                        };
                        values.push(f);
                    }
                }
            }
        }
    }
    if values.is_empty() {
        return None;
    }
    let min_v = values.iter().copied().fold(f64::INFINITY, f64::min);
    let max_v = values.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    if min_v < 0.0 || max_v <= 0.0 {
        return None;
    }
    Some(max_v)
}

pub fn cell_content(cell: &Value) -> Map<String, Value> {
    let Some(obj) = cell.as_object() else {
        return Map::new();
    };
    if let Some(content) = obj.get("content").and_then(Value::as_object) {
        let mut merged = content.clone();
        for (k, v) in obj {
            if k != "content" {
                merged.insert(k.clone(), v.clone());
            }
        }
        return merged;
    }
    obj.clone()
}

pub fn table_style(style_ref: &Value, theme: &Value) -> Map<String, Value> {
    let raw: Map<String, Value> = if let Some(obj) = style_ref.as_object() {
        obj.clone()
    } else if let Some(s) = style_ref.as_str() {
        let key = token_re()
            .captures(s.trim())
            .map(|c| c[1].to_string())
            .unwrap_or_else(|| s.to_string());
        theme
            .get("tableStyles")
            .and_then(|ts| ts.get(&key))
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default()
    } else {
        return Map::new();
    };
    if raw.is_empty() {
        return Map::new();
    }
    let flat_keys = [
        "fontSize",
        "bodyColor",
        "headerBold",
        "headerColor",
        "headerFill",
        "firstColumnColor",
        "border",
    ];
    if !flat_keys.iter().any(|k| raw.contains_key(*k)) {
        return raw;
    }
    let mut out: Map<String, Value> = raw
        .iter()
        .filter(|(k, _)| !flat_keys.contains(&k.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let mut cell_style = out
        .get("cellStyle")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if let Some(v) = raw.get("fontSize").filter(|v| !v.is_null()) {
        cell_style
            .entry("fontSize".to_string())
            .or_insert_with(|| v.clone());
    }
    if let Some(v) = raw.get("bodyColor").filter(|v| !v.is_null()) {
        cell_style
            .entry("color".to_string())
            .or_insert_with(|| v.clone());
    }
    if let Some(v) = raw.get("border").filter(|v| !v.is_null()) {
        cell_style
            .entry("border".to_string())
            .or_insert_with(|| v.clone());
    }
    if !cell_style.is_empty() {
        out.insert("cellStyle".to_string(), Value::Object(cell_style));
    }
    let mut first_row = out
        .get("firstRowStyle")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if let Some(v) = raw.get("headerBold").filter(|v| !v.is_null()) {
        let b = match v {
            Value::Bool(b) => *b,
            Value::Number(n) => n.as_f64().unwrap_or(0.0) != 0.0,
            Value::String(s) => !s.is_empty(),
            _ => true,
        };
        first_row
            .entry("bold".to_string())
            .or_insert(Value::Bool(b));
    }
    if let Some(v) = raw.get("headerColor").filter(|v| !v.is_null()) {
        first_row
            .entry("color".to_string())
            .or_insert_with(|| v.clone());
    }
    if let Some(v) = raw.get("headerFill").filter(|v| !v.is_null()) {
        first_row
            .entry("fill".to_string())
            .or_insert_with(|| v.clone());
    }
    if !first_row.is_empty() {
        out.insert("firstRowStyle".to_string(), Value::Object(first_row));
    }
    if let Some(v) = raw.get("firstColumnColor").filter(|v| !v.is_null()) {
        let mut fc = out
            .get("firstColumnStyle")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        fc.entry("color".to_string()).or_insert_with(|| v.clone());
        out.insert("firstColumnStyle".to_string(), Value::Object(fc));
    }
    out
}

pub fn valid_color(v: &Value) -> bool {
    let Some(s) = v.as_str() else {
        return false;
    };
    let t = s.trim();
    hex_re().is_match(t) || token_re().is_match(t)
}

pub fn py_repr_str(s: &str) -> String {
    let escaped = s.replace('\\', "\\\\").replace('\'', "\\'");
    format!("'{escaped}'")
}

pub fn py_repr(v: &Value) -> String {
    match v {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => py_repr_str(s),
        Value::Array(arr) => {
            let items: Vec<String> = arr.iter().map(py_repr).collect();
            format!("[{}]", items.join(", "))
        }
        Value::Object(map) => {
            let items: Vec<String> = map
                .iter()
                .map(|(k, val)| format!("{}: {}", py_repr_str(k), py_repr(val)))
                .collect();
            format!("{{{}}}", items.join(", "))
        }
    }
}

fn check_fill(fill: &Value, where_s: &str, out: &mut Vec<String>) {
    let Some(obj) = fill.as_object() else {
        out.push(format!("{where_s}: fill must be an object"));
        return;
    };
    let ftype = obj.get("type").unwrap_or(&Value::Null);
    match ftype.as_str() {
        Some("solid") => {
            if !valid_color(obj.get("color").unwrap_or(&Value::Null)) {
                out.push(format!("{where_s}: solid fill needs a valid color"));
            }
        }
        Some("gradient") => {
            let stops = obj.get("stops").and_then(Value::as_array);
            match stops {
                Some(arr) if arr.len() >= 2 => {
                    for (i, s) in arr.iter().enumerate() {
                        if !s.is_object() || !valid_color(s.get("color").unwrap_or(&Value::Null)) {
                            out.push(format!("{where_s}: gradient stop {i} invalid"));
                        } else if !is_py_number(s.get("position").unwrap_or(&Value::Null)) {
                            out.push(format!("{where_s}: gradient stop {i} needs position"));
                        }
                    }
                }
                _ => out.push(format!("{where_s}: gradient needs ≥2 stops")),
            }
        }
        Some("image") => {
            let has_src = match obj.get("src") {
                Some(Value::String(s)) => !s.is_empty(),
                Some(Value::Null) | None => false,
                Some(_) => true,
            };
            if !has_src {
                out.push(format!("{where_s}: image fill needs src"));
            }
        }
        _ => out.push(format!("{where_s}: unknown fill type {}", py_repr(ftype))),
    }
}

fn is_py_number(v: &Value) -> bool {
    matches!(v, Value::Number(_) | Value::Bool(_))
}

fn py_number_f64(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::Bool(true) => Some(1.0),
        Value::Bool(false) => Some(0.0),
        _ => None,
    }
}

pub fn validate_deck(deck: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let theme = deck.get("theme").unwrap_or(&Value::Null);
    if let Some(colors) = theme.get("colors").and_then(Value::as_object) {
        for (name, value) in colors {
            if !valid_color(value) {
                out.push(format!(
                    "theme.colors.{name}: invalid color {}",
                    py_repr(value)
                ));
            }
        }
    }
    let width = deck
        .get("size")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(Value::as_f64)
        .unwrap_or(DEFAULT_WIDTH as f64);
    let height = deck
        .get("size")
        .and_then(Value::as_array)
        .and_then(|a| a.get(1))
        .and_then(Value::as_f64)
        .unwrap_or(DEFAULT_HEIGHT as f64);
    let root = deck.get("root").and_then(Value::as_str).unwrap_or_default();

    let pages = deck
        .get("pages")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    for (pi_zero, page) in pages.iter().enumerate() {
        let pi = pi_zero + 1;
        let path = page.get("path").and_then(Value::as_str).unwrap_or_default();
        let where_s = format!("page {pi} ({path})");
        check_fill(
            page.get("background").unwrap_or(&Value::Null),
            &format!("{where_s} background"),
            &mut out,
        );
        let elements = page
            .get("elements")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        out.extend(validate_page_motion(
            page.get("motion").unwrap_or(&Value::Null),
            elements,
            &where_s,
        ));
        let mut seen_ids: HashSet<String> = HashSet::new();
        for (ei, el) in elements.iter().enumerate() {
            let ewhere = format!("{where_s} element {ei}");
            let Some(el_obj) = el.as_object() else {
                out.push(format!("{ewhere}: not an object"));
                continue;
            };
            let eid = py_str_or_empty(el_obj.get("elementId"));
            let etype = py_str_or_empty(el_obj.get("elementType"));
            if eid.is_empty() {
                out.push(format!("{ewhere}: missing elementId"));
            } else if seen_ids.contains(&eid) {
                out.push(format!(
                    "{ewhere}: duplicate elementId {}",
                    py_repr_str(&eid)
                ));
            }
            seen_ids.insert(eid.clone());
            if !ELEMENT_TYPES.contains(&etype.as_str()) {
                out.push(format!(
                    "{ewhere} ({eid}): unknown elementType {}",
                    py_repr_str(&etype)
                ));
                continue;
            }
            let Some(b_arr) = el_obj.get("bounds").and_then(Value::as_array) else {
                out.push(format!(
                    "{ewhere} ({eid}): bounds must be [x,y,w,h] numbers"
                ));
                continue;
            };
            if b_arr.len() != 4 || !b_arr.iter().all(is_py_number) {
                out.push(format!(
                    "{ewhere} ({eid}): bounds must be [x,y,w,h] numbers"
                ));
                continue;
            }
            let b = [
                py_number_f64(&b_arr[0]).unwrap_or(0.0),
                py_number_f64(&b_arr[1]).unwrap_or(0.0),
                py_number_f64(&b_arr[2]).unwrap_or(0.0),
                py_number_f64(&b_arr[3]).unwrap_or(0.0),
            ];
            if b[2] <= 0.0 || b[3] <= 0.0 {
                out.push(format!("{ewhere} ({eid}): bounds w/h must be positive"));
            }
            if let Some(ao) = el_obj.get("allowOverlap") {
                if !ao.is_boolean() {
                    out.push(format!("{ewhere} ({eid}): allowOverlap must be boolean"));
                }
            }
            if b[0] + b[2] < 0.0 || b[1] + b[3] < 0.0 || b[0] > width || b[1] > height {
                out.push(format!("{ewhere} ({eid}): element fully outside the page"));
            }

            match etype.as_str() {
                "text" => {
                    let Some(content) = el_obj.get("content").and_then(Value::as_object) else {
                        out.push(format!("{ewhere} ({eid}): text needs a content object"));
                        continue;
                    };
                    let txt = py_str_or_empty(content.get("text"));
                    if txt.trim().is_empty() {
                        out.push(format!("{ewhere} ({eid}): empty text"));
                    }
                    if let Some(fs) = content.get("fontSize") {
                        if !fs.is_null() {
                            let bad = match py_number_f64(fs) {
                                Some(v) => v <= 0.0 || v > 400.0,
                                None => true,
                            };
                            if bad {
                                out.push(format!(
                                    "{ewhere} ({eid}): fontSize {} out of range",
                                    py_repr(fs)
                                ));
                            }
                        }
                    }
                    if let Some(fit) = content.get("fit") {
                        if !fit.is_null() {
                            let ok = matches!(
                                fit.as_str(),
                                Some("shrink") | Some("none") | Some("resize")
                            );
                            if !ok {
                                out.push(format!(
                                    "{ewhere} ({eid}): text fit must be shrink|none|resize, got {}",
                                    py_repr(fit)
                                ));
                            }
                        }
                    }
                    if let Some(ref_s) = content.get("style").and_then(Value::as_str) {
                        if let Some(tok) = ref_s.strip_prefix('$') {
                            let has_tok = theme
                                .get("textStyles")
                                .and_then(Value::as_object)
                                .is_some_and(|m| m.contains_key(tok));
                            if !has_tok {
                                out.push(format!(
                                    "{ewhere} ({eid}): unknown textStyle token {ref_s}"
                                ));
                            }
                        }
                    }
                }
                "shape" => {
                    let name = py_str_or_empty(el_obj.get("shapeName"));
                    if name.is_empty() {
                        out.push(format!("{ewhere} ({eid}): shape needs shapeName"));
                    } else if !SHAPES_KNOWN.contains(&name.as_str()) {
                        out.push(format!(
                            "{ewhere} ({eid}): unsupported shape {} (v1 set: see SHAPES_KNOWN)",
                            py_repr_str(&name)
                        ));
                    }
                    if name == "custom" {
                        let has_vb = match el_obj.get("viewBox") {
                            Some(Value::Null) | None => false,
                            Some(Value::String(s)) => !s.is_empty(),
                            Some(Value::Array(a)) => !a.is_empty(),
                            _ => true,
                        };
                        let has_path = match el_obj.get("path") {
                            Some(Value::Null) | None => false,
                            Some(Value::String(s)) => !s.is_empty(),
                            _ => true,
                        };
                        if !(has_vb && has_path) {
                            out.push(format!(
                                "{ewhere} ({eid}): custom shape needs viewBox + path"
                            ));
                        }
                    }
                    if let Some(fill) = el_obj.get("fill") {
                        if !fill.is_null() {
                            check_fill(fill, &format!("{ewhere} ({eid}) fill"), &mut out);
                        }
                    }
                }
                "line" => {
                    let pts_str = py_str_or_empty(el_obj.get("points"));
                    if pts_str.split_whitespace().count() < 2 {
                        out.push(format!("{ewhere} ({eid}): line needs ≥2 points"));
                    }
                    let has_vb = match el_obj.get("viewBox") {
                        Some(Value::Null) | None => false,
                        Some(Value::String(s)) => !s.is_empty(),
                        Some(Value::Array(a)) => !a.is_empty(),
                        _ => true,
                    };
                    if !has_vb {
                        out.push(format!("{ewhere} ({eid}): line needs viewBox"));
                    }
                }
                "image" => {
                    let src = py_str_or_empty(el_obj.get("src"));
                    if src.is_empty() {
                        out.push(format!("{ewhere} ({eid}): image needs src"));
                    } else if !remote_url_re().is_match(&src) {
                        match resolve_media(root, &Value::String(src.clone())) {
                            Ok(local) => {
                                if !Path::new(&local).is_file() {
                                    out.push(format!(
                                        "{ewhere} ({eid}): media file missing: {src}"
                                    ));
                                }
                            }
                            Err(e) => {
                                out.push(format!("{ewhere} ({eid}): {}", e.message));
                            }
                        }
                    }
                }
                "icon" => {
                    let name = py_str_or_empty(el_obj.get("iconName"));
                    if !icon_name_re().is_match(&name) {
                        out.push(format!(
                            "{ewhere} ({eid}): iconName must be \"style:name\" (fas:/far:/fab:), got {}",
                            py_repr_str(&name)
                        ));
                    }
                }
                "chart" => {
                    let ctype = py_str_or_empty(el_obj.get("chartType"));
                    if !CHART_TYPES.contains(&ctype.as_str()) {
                        let types_tuple = format!(
                            "({})",
                            CHART_TYPES
                                .iter()
                                .map(|s| format!("'{s}'"))
                                .collect::<Vec<_>>()
                                .join(", ")
                        );
                        out.push(format!(
                            "{ewhere} ({eid}): chartType must be one of {types_tuple}, got {}",
                            py_repr_str(&ctype)
                        ));
                    }
                    let data = el_obj.get("data").unwrap_or(&Value::Null);
                    let cats = data.get("categories").and_then(Value::as_array);
                    let series = data.get("series").and_then(Value::as_array);
                    if cats.is_none_or(|c| c.is_empty()) {
                        out.push(format!("{ewhere} ({eid}): chart needs categories"));
                    }
                    match series {
                        None => out.push(format!("{ewhere} ({eid}): chart needs series")),
                        Some(s_arr) if s_arr.is_empty() => {
                            out.push(format!("{ewhere} ({eid}): chart needs series"));
                        }
                        Some(s_arr) => {
                            for (si, s) in s_arr.iter().enumerate() {
                                let vals = s.get("values").and_then(Value::as_array);
                                if vals.is_none_or(|v| v.is_empty()) {
                                    out.push(format!("{ewhere} ({eid}): series {si} needs values"));
                                } else if let (Some(v_arr), Some(c_arr)) = (vals, cats) {
                                    if v_arr.len() != c_arr.len() {
                                        out.push(format!(
                                            "{ewhere} ({eid}): series {si} has {} values for {} categories",
                                            v_arr.len(),
                                            c_arr.len()
                                        ));
                                    }
                                }
                            }
                        }
                    }
                }
                "table" => {
                    let cw = el_obj.get("columnWidths").and_then(Value::as_array);
                    let rh = el_obj.get("rowHeights").and_then(Value::as_array);
                    let rows = el_obj.get("rows").and_then(Value::as_array);
                    let Some(rows_arr) = rows.filter(|r| !r.is_empty()) else {
                        out.push(format!("{ewhere} ({eid}): table needs rows"));
                        continue;
                    };
                    let cw_ok = cw.is_some_and(|arr| {
                        !arr.is_empty()
                            && arr.iter().all(is_py_number)
                            && (arr.iter().filter_map(py_number_f64).sum::<f64>() - 1.0).abs()
                                <= 0.02
                    });
                    if !cw_ok {
                        out.push(format!("{ewhere} ({eid}): columnWidths must sum to 1"));
                    }
                    let rh_ok = rh.is_some_and(|arr| {
                        arr.len() == rows_arr.len()
                            && arr.iter().all(is_py_number)
                            && (arr.iter().filter_map(py_number_f64).sum::<f64>() - 1.0).abs()
                                <= 0.02
                    });
                    if !rh_ok {
                        out.push(format!(
                            "{ewhere} ({eid}): rowHeights must match rows and sum to 1"
                        ));
                    }
                    if let Some(sref) = el_obj.get("style").and_then(Value::as_str) {
                        if let Some(tok) = sref.strip_prefix('$') {
                            let has_tok = theme
                                .get("tableStyles")
                                .and_then(Value::as_object)
                                .is_some_and(|m| m.contains_key(tok));
                            if !has_tok {
                                out.push(format!(
                                    "{ewhere} ({eid}): unknown tableStyle token {sref}"
                                ));
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "tofu-media-pptd-{tag}-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn safe_rel_and_resolve_media_enforce_deck_confinement_and_allow_remote_urls() {
        let dir = temp_dir("safe-rel");
        let root = dir.to_string_lossy().to_string();
        let media = dir.join("media");
        std::fs::create_dir_all(&media).expect("media dir");
        let img = media.join("hero.png");
        std::fs::write(&img, b"png").expect("write media");

        // Valid relative path resolves inside canonical deck root.
        let resolved = safe_rel(&root, &json!("media/hero.png")).expect("valid relative");
        assert!(resolved.ends_with("media/hero.png"), "{resolved}");

        // Remote URLs pass through resolve_media unchanged.
        assert_eq!(
            resolve_media(&root, &json!("https://example.com/chart.png")).expect("https"),
            "https://example.com/chart.png"
        );
        assert_eq!(
            resolve_media(&root, &json!("data:image/png;base64,AAAA")).expect("data url"),
            "data:image/png;base64,AAAA"
        );

        // Traversal, absolute, drive-letter, empty, and non-string inputs are refused with PPTDError.
        let esc = safe_rel(&root, &json!("../outside.png")).unwrap_err();
        assert_eq!(esc.error_type, "PPTDError");
        assert!(
            esc.message.contains("escapes the deck directory"),
            "{}",
            esc.message
        );

        let abs = safe_rel(&root, &json!("/etc/passwd")).unwrap_err();
        assert_eq!(abs.error_type, "PPTDError");
        assert!(
            abs.message.contains("absolute paths are not allowed"),
            "{}",
            abs.message
        );

        let drive = safe_rel(&root, &json!(r"C:\Windows\win.ini")).unwrap_err();
        assert_eq!(drive.error_type, "PPTDError");
        assert!(
            drive.message.contains("absolute paths are not allowed"),
            "{}",
            drive.message
        );

        let empty = safe_rel(&root, &json!("   ")).unwrap_err();
        assert_eq!(empty.error_type, "PPTDError");
        assert_eq!(empty.message, "page/media path must be a non-empty string");

        // Symlink pointing outside the deck root is refused by canonicalization.
        #[cfg(unix)]
        {
            let outside = temp_dir("outside");
            let secret = outside.join("secret.png");
            std::fs::write(&secret, b"secret").expect("secret");
            let link = media.join("escape.png");
            std::os::unix::fs::symlink(&secret, &link).expect("symlink");
            let sym_err = resolve_media(&root, &json!("media/escape.png")).unwrap_err();
            assert_eq!(sym_err.error_type, "PPTDError");
            assert!(
                sym_err.message.contains("escapes the deck directory"),
                "{}",
                sym_err.message
            );
            std::fs::remove_dir_all(&outside).expect("cleanup outside");
        }

        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn color_resolution_contrast_and_style_inheritance_behave_deterministically() {
        let theme = json!({
            "colors": {
                "bg": "#FFFFFF",
                "ink": "#111827",
                "primary": "#16283C",
                "accent": "#C0652B",
                "muted": "#6B7280"
            },
            "textStyles": {
                "title": {
                    "fontSize": 36,
                    "color": "$primary",
                    "bold": true,
                    "fontFamily": "Inter"
                }
            },
            "tableStyles": {
                "compact": {
                    "fontSize": 14,
                    "bodyColor": "$ink",
                    "headerBold": true,
                    "headerColor": "#FFFFFF",
                    "headerFill": {"type": "solid", "color": "$primary"}
                }
            }
        });

        assert_eq!(resolve_color(&json!("$primary"), &theme, "#000"), "#16283C");
        assert_eq!(
            resolve_color(&json!("$missing"), &theme, "#ABCDEF"),
            "#ABCDEF"
        );
        assert_eq!(
            resolve_color(&json!("  #123456 "), &theme, "#000"),
            "#123456"
        );

        // Black on white is exact 21:1; identical colors are 1:1.
        assert!((contrast_ratio("#000000", "#FFFFFF") - 21.0).abs() < 1e-6);
        assert!((contrast_ratio("#445566", "#445566") - 1.0).abs() < 1e-6);

        // Light backdrop picks dark $ink; dark backdrop flips to light $bg and promotes low-contrast muted.
        let (light_text, light_muted) = readable_text_colors(&theme, "#FFFFFF");
        assert_eq!(light_text, "#111827");
        assert_eq!(light_muted, "#6B7280");
        let (dark_text, dark_muted) = readable_text_colors(&theme, "#111827");
        assert_eq!(dark_text, "#FFFFFF");
        assert_eq!(dark_muted, "#FFFFFF");

        let st = text_style(&json!({"style": "$title", "italic": true}), &theme);
        assert_eq!(st["fontSize"], json!(36));
        assert_eq!(st["color"], json!("#16283C"));
        assert_eq!(st["bold"], json!(true));
        assert_eq!(st["italic"], json!(true));
        assert_eq!(st["fontFamily"], json!("Inter"));

        let ts = table_style(&json!("$compact"), &theme);
        assert_eq!(ts["cellStyle"]["fontSize"], json!(14));
        assert_eq!(ts["cellStyle"]["color"], json!("$ink"));
        assert_eq!(ts["firstRowStyle"]["bold"], json!(true));
        assert_eq!(ts["firstRowStyle"]["color"], json!("#FFFFFF"));
    }

    #[test]
    fn validate_deck_reports_specific_schema_and_media_violations() {
        let dir = temp_dir("validate");
        let bad_deck = json!({
            "size": [1280, 720],
            "root": dir.to_string_lossy(),
            "theme": {"colors": {"bad": "not-a-hex"}},
            "pages": [{
                "path": "pages/01.page",
                "background": {"type": "solid", "color": "#FFFFFF"},
                "elements": [
                    {
                        "elementId": "dup",
                        "elementType": "text",
                        "bounds": [40, 40, 400, 80],
                        "content": {"text": "   ", "fontSize": 500, "fit": "warp", "style": "$ghost"}
                    },
                    {
                        "elementId": "dup",
                        "elementType": "shape",
                        "bounds": [40, 40, -10, 50],
                        "shapeName": "custom"
                    },
                    {
                        "elementId": "missing-img",
                        "elementType": "image",
                        "bounds": [100, 100, 200, 200],
                        "src": "media/absent.png"
                    },
                    {
                        "elementId": "bad-chart",
                        "elementType": "chart",
                        "bounds": [100, 100, 300, 200],
                        "chartType": "bar",
                        "data": {"categories": ["A", "B"], "series": [{"name": "s1", "values": [1]}]}
                    },
                    {
                        "elementId": "bad-table",
                        "elementType": "table",
                        "bounds": [100, 100, 300, 200],
                        "columnWidths": [0.4, 0.4],
                        "rowHeights": [1.0],
                        "rows": [[{"text": "A"}], [{"text": "B"}]]
                    }
                ]
            }]
        });
        let findings = validate_deck(&bad_deck);
        let joined = findings.join("\n");
        for expected in [
            "theme.colors.bad: invalid color",
            "duplicate elementId 'dup'",
            "empty text",
            "fontSize 500 out of range",
            "text fit must be shrink|none|resize",
            "unknown textStyle token $ghost",
            "bounds w/h must be positive",
            "custom shape needs viewBox + path",
            "media file missing: media/absent.png",
            "series 0 has 1 values for 2 categories",
            "columnWidths must sum to 1",
            "rowHeights must match rows and sum to 1",
        ] {
            assert!(
                joined.contains(expected),
                "missing `{expected}` in:\n{joined}"
            );
        }
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }
}
