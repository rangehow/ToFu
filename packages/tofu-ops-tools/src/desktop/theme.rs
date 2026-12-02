#![forbid(unsafe_code)]
//! Pure-Rust desktop theme palettes, ttk styles, i18n lookup, font stack, geometry, dark-mode probe, and DPI helpers.

use crate::error::{RpcError, RpcResult};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::sync::{Arc, Mutex, OnceLock};

type StringsMap = Arc<Map<String, Value>>;
static STRINGS_CACHE: OnceLock<Mutex<HashMap<String, StringsMap>>> = OnceLock::new();

pub const REASON_KEYS: &[(&str, &str)] = &[
    ("unreachable", "desktop.reason.unreachable"),
    ("timeout", "desktop.reason.timeout"),
    ("error", "desktop.reason.error"),
    ("not_tofu", "desktop.reason.notTofu"),
    ("bad_response", "desktop.reason.badResponse"),
];

pub const JOIN_ERROR_KEYS: &[(&str, &str)] = &[
    ("not_a_pairing_link", "desktop.join.errNotALink"),
    ("bad_secret", "desktop.join.errNotALink"),
    ("missing_parts", "desktop.join.errMissingParts"),
    ("too_many_parts", "desktop.join.errNotALink"),
    ("bad_url", "desktop.join.errBadUrl"),
    ("invalid_code", "desktop.join.errInvalidCode"),
    ("rate_limited", "desktop.join.errRateLimited"),
    ("browser_unavailable", "desktop.join.errBrowserUnavailable"),
];

pub const COMP_MSG_KEYS: &[(&str, &str)] = &[
    ("chromium_ok", "desktop.compmsg.chromiumOk"),
    ("chromium_timeout", "desktop.compmsg.chromiumTimeout"),
    ("chromium_no_module", "desktop.compmsg.chromiumNoModule"),
    (
        "chromium_downloading",
        "desktop.compmsg.chromiumDownloading",
    ),
];

const FONT_WIN: &[&str] = &["Segoe UI", "Microsoft YaHei UI", "Tahoma", "Arial"];
const FONT_WIN_ZH: &[&str] = &["Microsoft YaHei UI", "Segoe UI", "Tahoma", "Arial"];
const FONT_DARWIN: &[&str] = &["Helvetica Neue", "PingFang SC", "Lucida Grande", "Arial"];
const FONT_DARWIN_ZH: &[&str] = &["PingFang SC", "Helvetica Neue", "Lucida Grande", "Arial"];
const FONT_LINUX: &[&str] = &["Noto Sans", "DejaVu Sans", "Liberation Sans", "Arial"];
const FONT_LINUX_ZH: &[&str] = &[
    "Noto Sans CJK SC",
    "WenQuanYi Micro Hei",
    "Noto Sans",
    "DejaVu Sans",
    "Arial",
];

pub fn dark_palette() -> Value {
    json!({
        "bg": "#131316",
        "bg2": "#1a1a1f",
        "bg3": "#232329",
        "hover": "#2a2a31",
        "active": "#32323a",
        "border": "#2d2d35",
        "border_light": "#3b3b45",
        "text": "#e8e8ec",
        "text2": "#a0a0ab",
        "text3": "#6e6e78",
        "accent": "#6e56cf",
        "accent_hover": "#7f68da",
        "accent_fg": "#ffffff",
        "success": "#10b981",
        "error": "#e06060",
    })
}

pub fn light_palette() -> Value {
    json!({
        "bg": "#f5f5f7",
        "bg2": "#ffffff",
        "bg3": "#f0f0f4",
        "hover": "#e6e6ec",
        "active": "#dcdce4",
        "border": "#e0e0e6",
        "border_light": "#cfcfd8",
        "text": "#1c1c21",
        "text2": "#565661",
        "text3": "#8a8a95",
        "accent": "#6366f1",
        "accent_hover": "#4f46e5",
        "accent_fg": "#ffffff",
        "success": "#15803d",
        "error": "#c0392b",
    })
}

pub fn op_theme_palettes(_payload: &Value) -> RpcResult<Value> {
    Ok(json!({
        "dark": dark_palette(),
        "light": light_palette(),
    }))
}

pub fn op_i18n_tables(_payload: &Value) -> RpcResult<Value> {
    let reason: Map<String, Value> = REASON_KEYS
        .iter()
        .map(|(k, v)| ((*k).to_string(), Value::String((*v).to_string())))
        .collect();
    let join_err: Map<String, Value> = JOIN_ERROR_KEYS
        .iter()
        .map(|(k, v)| ((*k).to_string(), Value::String((*v).to_string())))
        .collect();
    let comp_msg: Map<String, Value> = COMP_MSG_KEYS
        .iter()
        .map(|(k, v)| ((*k).to_string(), Value::String((*v).to_string())))
        .collect();
    Ok(json!({
        "font_stacks": {
            "win": FONT_WIN,
            "win_zh": FONT_WIN_ZH,
            "darwin": FONT_DARWIN,
            "darwin_zh": FONT_DARWIN_ZH,
            "linux": FONT_LINUX,
            "linux_zh": FONT_LINUX_ZH,
        },
        "reason_keys": reason,
        "join_error_keys": join_err,
        "comp_msg_keys": comp_msg,
    }))
}

fn pal_str<'a>(palette: &'a Map<String, Value>, key: &str) -> RpcResult<&'a str> {
    palette
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::key_error(format!("missing palette token: {key}")))
}

fn font_tuple(family: &str, size: i64, weight: &str) -> Value {
    json!([family, size, weight])
}

pub fn op_ttk_style_spec(payload: &Value) -> RpcResult<Value> {
    let p = payload
        .get("palette")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("palette must be an object"))?;
    let family = payload.get("family").and_then(Value::as_str).unwrap_or("");

    let bg = pal_str(p, "bg")?;
    let bg2 = pal_str(p, "bg2")?;
    let bg3 = pal_str(p, "bg3")?;
    let hover = pal_str(p, "hover")?;
    let border = pal_str(p, "border")?;
    let border_light = pal_str(p, "border_light")?;
    let text = pal_str(p, "text")?;
    let text2 = pal_str(p, "text2")?;
    let text3 = pal_str(p, "text3")?;
    let accent = pal_str(p, "accent")?;
    let accent_hover = pal_str(p, "accent_hover")?;
    let accent_fg = pal_str(p, "accent_fg")?;
    let success = pal_str(p, "success")?;
    let error = pal_str(p, "error")?;

    let f = |size: i64, weight: &str| font_tuple(family, size, weight);
    let base_font = f(10, "normal");

    let configure = json!([
        ["Tofu.TFrame", { "background": bg }],
        ["Card.TFrame", { "background": bg2 }],
        ["Tofu.TLabel", { "background": bg, "foreground": text, "font": base_font }],
        ["Tofu.Title.TLabel", { "background": bg, "foreground": text, "font": f(16, "bold") }],
        ["Tofu.Sub.TLabel", { "background": bg, "foreground": text2, "font": f(10, "normal") }],
        ["Tofu.Err.TLabel", { "background": bg, "foreground": error, "font": f(9, "normal") }],
        ["Card.TLabel", { "background": bg2, "foreground": text, "font": base_font }],
        ["CardName.TLabel", { "background": bg2, "foreground": text, "font": f(11, "bold") }],
        ["CardSub.TLabel", { "background": bg2, "foreground": text2, "font": f(9, "normal") }],
        ["TileSub.TLabel", { "background": bg3, "foreground": text2, "font": f(9, "normal") }],
        ["CardHead.TLabel", { "background": bg2, "foreground": text3, "font": f(8, "bold") }],
        ["Status.Ok.TLabel", { "background": bg2, "foreground": success, "font": f(9, "normal") }],
        ["Status.Err.TLabel", { "background": bg2, "foreground": error, "font": f(9, "normal") }],
        ["Tofu.TCheckbutton", { "background": bg2, "foreground": text, "font": base_font }],
        ["Tier.TCheckbutton", { "background": bg2, "foreground": text, "font": base_font, "padding": [2, 2] }],
        ["Tile.TCheckbutton", { "background": bg3, "foreground": text, "font": base_font, "padding": [2, 2] }],
        ["Bg.TCheckbutton", { "background": bg, "foreground": text, "font": base_font }],
        ["Tofu.TButton", {
            "padding": [14, 7],
            "background": bg3,
            "foreground": text,
            "borderwidth": 1,
            "bordercolor": border_light,
            "lightcolor": bg3,
            "darkcolor": bg3,
            "focuscolor": accent,
            "font": base_font,
        }],
        ["Tofu.Accent.TButton", {
            "padding": [14, 7],
            "background": accent,
            "foreground": accent_fg,
            "borderwidth": 1,
            "bordercolor": accent,
            "lightcolor": accent,
            "darkcolor": accent,
            "focuscolor": accent_hover,
            "font": f(10, "bold"),
        }],
        ["Tofu.Horizontal.TProgressbar", {
            "background": accent,
            "troughcolor": bg3,
            "bordercolor": border,
            "lightcolor": accent,
            "darkcolor": accent,
        }],
        ["Tofu.TEntry", {
            "fieldbackground": bg3,
            "foreground": text,
            "insertcolor": text,
            "bordercolor": border_light,
            "lightcolor": bg3,
            "darkcolor": bg3,
            "padding": 5,
        }],
        ["CardTitle.TLabel", { "background": bg2, "foreground": text, "font": f(12, "bold") }],
        ["CardUrl.TLabel", { "background": bg2, "foreground": text2, "font": f(10, "normal") }],
        ["Status.Muted.TLabel", { "background": bg2, "foreground": text2, "font": f(9, "normal") }],
        ["TileName.TLabel", { "background": bg3, "foreground": text, "font": f(10, "bold") }],
        ["TileName.Off.TLabel", { "background": bg3, "foreground": text3, "font": f(10, "bold") }],
        ["TileSub.Off.TLabel", { "background": bg3, "foreground": text3, "font": f(9, "normal") }],
        ["Bg.TLabel", { "background": bg, "foreground": text2, "font": f(9, "normal") }],
        ["Tofu.Small.TButton", {
            "padding": [10, 4],
            "background": bg2,
            "foreground": text,
            "borderwidth": 1,
            "bordercolor": border_light,
            "lightcolor": bg2,
            "darkcolor": bg2,
            "focuscolor": accent,
            "font": f(9, "normal"),
        }],
    ]);

    let map = json!([
        ["Tofu.TCheckbutton", {
            "background": [["active", bg2]],
            "foreground": [["disabled", text3]],
        }],
        ["Tier.TCheckbutton", {
            "background": [["active", bg2]],
            "foreground": [["disabled", text3]],
        }],
        ["Tile.TCheckbutton", {
            "background": [["active", bg3]],
            "foreground": [["disabled", text3]],
        }],
        ["Bg.TCheckbutton", {
            "background": [["active", bg]],
            "foreground": [["disabled", text3]],
        }],
        ["Tofu.TButton", {
            "background": [["active", hover], ["disabled", bg3]],
            "foreground": [["disabled", text3]],
            "bordercolor": [["focus", accent]],
        }],
        ["Tofu.Accent.TButton", {
            "background": [["active", accent_hover], ["disabled", bg3]],
            "foreground": [["disabled", text3]],
            "bordercolor": [["active", accent_hover], ["disabled", bg3]],
        }],
        ["Tofu.TEntry", {
            "bordercolor": [["focus", accent]],
        }],
        ["Tofu.Small.TButton", {
            "background": [["active", hover]],
            "bordercolor": [["focus", accent]],
        }],
    ]);

    Ok(json!({
        "configure": configure,
        "map": map,
    }))
}

pub fn op_pick_font_family(payload: &Value) -> RpcResult<Value> {
    let platform = payload
        .get("platform")
        .and_then(Value::as_str)
        .unwrap_or("linux");
    let lang = payload.get("lang").and_then(Value::as_str).unwrap_or("en");
    let is_zh = lang == "zh";

    let stack = if platform.starts_with("win") {
        if is_zh {
            FONT_WIN_ZH
        } else {
            FONT_WIN
        }
    } else if platform == "darwin" {
        if is_zh {
            FONT_DARWIN_ZH
        } else {
            FONT_DARWIN
        }
    } else if is_zh {
        FONT_LINUX_ZH
    } else {
        FONT_LINUX
    };

    let avail: HashSet<String> = payload
        .get("available")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|v| match v {
                    Value::String(s) => s.to_lowercase(),
                    other => other.to_string().to_lowercase(),
                })
                .collect()
        })
        .unwrap_or_default();

    for family in stack {
        if avail.contains(&family.to_lowercase()) {
            return Ok(json!({ "family": family }));
        }
    }
    Ok(json!({ "family": "" }))
}

pub fn op_center_geometry(payload: &Value) -> RpcResult<Value> {
    let read_i64 = |key: &str| -> RpcResult<i64> {
        payload
            .get(key)
            .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
            .ok_or_else(|| RpcError::value_error(format!("missing integer field {key}")))
    };
    let screen_w = read_i64("screen_w")?;
    let screen_h = read_i64("screen_h")?;
    let win_w = read_i64("win_w")?;
    let win_h = read_i64("win_h")?;

    let x = (screen_w - win_w).div_euclid(2).max(0);
    let y = (((screen_h - win_h) as f64 * 0.38) as i64).max(0);
    Ok(json!({
        "geometry": format!("+{x}+{y}"),
        "x": x,
        "y": y,
    }))
}

pub fn op_detect_lang(payload: &Value) -> RpcResult<Value> {
    let tofu_lang = payload
        .get("tofu_lang")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_lowercase();
    if tofu_lang.starts_with("zh") {
        return Ok(json!({ "lang": "zh" }));
    }
    if tofu_lang.starts_with("en") {
        return Ok(json!({ "lang": "en" }));
    }

    let loc = payload
        .get("locale_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let norm = loc.trim().to_lowercase().replace(['-', ' '], "_");
    if norm.starts_with("zh") || norm.starts_with("chinese") {
        return Ok(json!({ "lang": "zh" }));
    }
    if !loc.is_empty() {
        return Ok(json!({ "lang": "en" }));
    }

    if let Some(env_langs) = payload.get("env_langs").and_then(Value::as_array) {
        for item in env_langs {
            let v = item.as_str().unwrap_or("").trim().to_lowercase();
            if !v.is_empty() {
                return Ok(json!({ "lang": if v.starts_with("zh") { "zh" } else { "en" } }));
            }
        }
    }

    Ok(json!({ "lang": "en" }))
}

pub fn load_strings_map(path: &str) -> RpcResult<Arc<Map<String, Value>>> {
    let cache = STRINGS_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock() {
        if let Some(existing) = guard.get(path) {
            return Ok(Arc::clone(existing));
        }
    }

    let raw = fs::read_to_string(path).map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            RpcError::file_not_found(format!("strings contract not found: {path}"))
        } else {
            RpcError::os_error(format!("failed to read strings contract {path}: {err}"))
        }
    })?;
    let parsed: Value = serde_json::from_str(&raw)
        .map_err(|err| RpcError::value_error(format!("invalid JSON in {path}: {err}")))?;
    let strings = parsed
        .get("strings")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::key_error("strings"))?
        .clone();
    let arc = Arc::new(strings);
    if let Ok(mut guard) = cache.lock() {
        guard.insert(path.to_string(), Arc::clone(&arc));
    }
    Ok(arc)
}

pub fn resolve_strings_for_payload(payload: &Value) -> RpcResult<Arc<Map<String, Value>>> {
    if let Some(inline) = payload.get("strings").and_then(Value::as_object) {
        return Ok(Arc::new(inline.clone()));
    }
    let path = payload
        .get("strings_path")
        .or_else(|| payload.get("path"))
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error("missing strings_path or inline strings"))?;
    load_strings_map(path)
}

pub fn translate_from_map(strings: &Map<String, Value>, key: &str, lang: &str) -> String {
    let Some(pair) = strings.get(key).and_then(Value::as_object) else {
        return key.to_string();
    };
    if let Some(text) = pair
        .get(lang)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return text.to_string();
    }
    if let Some(text) = pair
        .get("en")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return text.to_string();
    }
    key.to_string()
}

pub fn apply_placeholders(mut text: String, fill: Option<&Map<String, Value>>) -> String {
    if let Some(map) = fill {
        for (k, v) in map {
            let replacement = match v {
                Value::String(s) => s.clone(),
                Value::Null => "None".to_string(),
                other => other.to_string(),
            };
            text = text.replace(&format!("{{{k}}}"), &replacement);
        }
    }
    text
}

pub fn op_load_strings(payload: &Value) -> RpcResult<Value> {
    let path = payload
        .get("path")
        .or_else(|| payload.get("strings_path"))
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error("missing path"))?;
    let strings = load_strings_map(path)?;
    Ok(json!({ "strings": Value::Object((*strings).clone()) }))
}

pub fn op_translate_key(payload: &Value) -> RpcResult<Value> {
    let key = payload
        .get("key")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error("missing key"))?;
    let lang = payload.get("lang").and_then(Value::as_str).unwrap_or("en");
    let strings = resolve_strings_for_payload(payload)?;
    let base = translate_from_map(&strings, key, lang);
    let text = apply_placeholders(base, payload.get("fill").and_then(Value::as_object));
    Ok(json!({ "text": text }))
}

fn reason_text_inner(strings: &Map<String, Value>, token: &str, lang: &str) -> String {
    if let Some(code) = token.strip_prefix("http_") {
        return translate_from_map(strings, "desktop.reason.http", lang).replace("{code}", code);
    }
    if let Some((_, key)) = REASON_KEYS.iter().find(|(k, _)| *k == token) {
        return translate_from_map(strings, key, lang);
    }
    token.to_string()
}

pub fn op_reason_text(payload: &Value) -> RpcResult<Value> {
    let token = payload.get("token").and_then(Value::as_str).unwrap_or("");
    let lang = payload.get("lang").and_then(Value::as_str).unwrap_or("en");
    let strings = resolve_strings_for_payload(payload)?;
    Ok(json!({ "text": reason_text_inner(&strings, token, lang) }))
}

pub fn op_join_error_text(payload: &Value) -> RpcResult<Value> {
    let code = payload.get("code").and_then(Value::as_str).unwrap_or("");
    let fallback = payload
        .get("fallback_text")
        .and_then(Value::as_str)
        .unwrap_or("");
    let lang = payload.get("lang").and_then(Value::as_str).unwrap_or("en");
    let strings = resolve_strings_for_payload(payload)?;

    let text = if let Some((_, key)) = JOIN_ERROR_KEYS.iter().find(|(k, _)| *k == code) {
        translate_from_map(&strings, key, lang)
    } else if !code.is_empty() {
        let reason = reason_text_inner(&strings, code, lang);
        translate_from_map(&strings, "desktop.join.errUnreachable", lang)
            .replace("{reason}", &reason)
    } else {
        fallback.to_string()
    };
    Ok(json!({ "text": text }))
}

pub fn op_component_msg(payload: &Value) -> RpcResult<Value> {
    let msg = payload.get("msg").and_then(Value::as_str).unwrap_or("");
    let lang = payload.get("lang").and_then(Value::as_str).unwrap_or("en");
    let strings = resolve_strings_for_payload(payload)?;

    let text = if let Some(tail) = msg.strip_prefix("detail:") {
        let prefix = translate_from_map(&strings, "desktop.components.failedDetail", lang);
        format!("{prefix}: {}", tail.trim())
    } else if let Some((_, key)) = COMP_MSG_KEYS.iter().find(|(k, _)| *k == msg) {
        translate_from_map(&strings, key, lang)
    } else {
        msg.to_string()
    };
    Ok(json!({ "text": text }))
}

pub fn op_parse_dark_mode_probe(payload: &Value) -> RpcResult<Value> {
    let override_val = payload
        .get("override")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_lowercase();
    if override_val == "dark" {
        return Ok(json!({ "decided": true, "dark": true }));
    }
    if override_val == "light" {
        return Ok(json!({ "decided": true, "dark": false }));
    }
    if payload.get("stage").and_then(Value::as_str) == Some("override") {
        return Ok(json!({ "decided": false, "dark": false }));
    }

    let platform = payload
        .get("platform")
        .and_then(Value::as_str)
        .unwrap_or("");
    let dark = if platform.starts_with("win") {
        payload.get("win_reg_value").and_then(Value::as_i64) == Some(0)
    } else if platform == "darwin" {
        let rc = payload.get("returncode").and_then(Value::as_i64);
        let out = payload
            .get("stdout")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_lowercase();
        rc == Some(0) && out.contains("dark")
    } else if platform.starts_with("linux") {
        payload
            .get("stdout")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_lowercase()
            .contains("dark")
    } else {
        false
    };
    Ok(json!({ "decided": true, "dark": dark }))
}

pub fn op_classify_dpi_awareness(payload: &Value) -> RpcResult<Value> {
    let has_api = payload
        .get("has_windows_api")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !has_api {
        return Ok(json!({ "awareness": "n/a" }));
    }

    if let Some(name) = payload.get("equal_match").and_then(Value::as_str) {
        if matches!(
            name,
            "per-monitor-v2" | "per-monitor" | "system" | "unaware"
        ) {
            return Ok(json!({ "awareness": name }));
        }
    }

    if let Some(raw_val) = payload.get("raw_context").filter(|v| !v.is_null()) {
        let raw_i64 = raw_val
            .as_i64()
            .or_else(|| raw_val.as_u64().map(|u| u as i64));
        if let Some(raw) = raw_i64 {
            let bits = payload
                .get("pointer_bits")
                .and_then(Value::as_u64)
                .unwrap_or(64);
            let signed = if bits == 32 {
                (raw as u32) as i32 as i64
            } else {
                raw
            };
            let matched = match signed {
                -4 => Some("per-monitor-v2"),
                -3 => Some("per-monitor"),
                -2 => Some("system"),
                -1 => Some("unaware"),
                _ => None,
            };
            if let Some(label) = matched {
                return Ok(json!({ "awareness": label }));
            }
        }
    }

    if let Some(level) = payload.get("process_level").and_then(Value::as_i64) {
        let label = match level {
            0 => "unaware",
            1 => "system",
            2 => "per-monitor",
            _ => "unknown",
        };
        return Ok(json!({ "awareness": label }));
    }

    if let Some(legacy) = payload.get("legacy_aware").and_then(Value::as_bool) {
        return Ok(json!({ "awareness": if legacy { "system" } else { "unaware" } }));
    }

    Ok(json!({ "awareness": "unknown" }))
}

pub fn op_format_dpi_log(payload: &Value) -> RpcResult<Value> {
    let awareness = payload
        .get("awareness")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let monitor_dpi = payload
        .get("monitor_dpi")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let tk_dpi_before = payload
        .get("tk_dpi_before")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let tk_dpi = payload.get("tk_dpi").and_then(Value::as_i64).unwrap_or(0);
    let scale = payload.get("scale").and_then(Value::as_f64).unwrap_or(1.0);
    let line = format!(
        "dpi: awareness={awareness} monitor_dpi={monitor_dpi} tk_dpi_before={tk_dpi_before} tk_dpi={tk_dpi} scale={scale:.2}"
    );
    Ok(json!({ "line": line }))
}

pub fn op_switch_spec(payload: &Value) -> RpcResult<Value> {
    let p = payload
        .get("palette")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("palette must be an object"))?;
    let scale = payload.get("scale").and_then(Value::as_f64).unwrap_or(1.0);
    let factor = payload.get("factor").and_then(Value::as_i64).unwrap_or(4);

    let accent = pal_str(p, "accent")?;
    let border_light = pal_str(p, "border_light")?;
    let border = pal_str(p, "border")?;
    let bg3 = pal_str(p, "bg3")?;

    let width = (40.0 * scale).round_ties_even() as i64;
    let height = (22.0 * scale).round_ties_even() as i64;
    let w = width * factor;
    let h = height * factor;
    let pad = (2.5 * scale * factor as f64).round_ties_even() as i64;
    let radius = h / 2;

    let mut variants = Vec::with_capacity(4);
    for on in [true, false] {
        for enabled in [true, false] {
            let track = if on {
                if enabled {
                    accent
                } else {
                    border_light
                }
            } else if enabled {
                border_light
            } else {
                border
            };
            let knob = if enabled { "#ffffff" } else { bg3 };
            let left = if on { w - h + pad } else { pad };
            variants.push(json!({
                "on": on,
                "enabled": enabled,
                "track": track,
                "knob": knob,
                "rect": [0, 0, w - 1, h - 1],
                "radius": radius,
                "ellipse": [left, pad, left + h - 2 * pad, h - pad],
            }));
        }
    }

    Ok(json!({
        "width": width,
        "height": height,
        "factor": factor,
        "variants": variants,
    }))
}

pub fn op_card_label_style(payload: &Value) -> RpcResult<Value> {
    let p = payload
        .get("palette")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("palette must be an object"))?;
    let style = payload.get("style").and_then(Value::as_str).unwrap_or("");
    let bg2 = pal_str(p, "bg2")?;
    let bg = pal_str(p, "bg")?;
    let resolved = if bg2 == bg { "CardSub.TLabel" } else { style };
    Ok(json!({ "style": resolved }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn palettes_have_identical_keys_and_hex_colors() {
        let pals = op_theme_palettes(&json!({})).unwrap();
        let dark = pals["dark"].as_object().unwrap();
        let light = pals["light"].as_object().unwrap();
        let dkeys: HashSet<&String> = dark.keys().collect();
        let lkeys: HashSet<&String> = light.keys().collect();
        assert_eq!(dkeys, lkeys);
        for val in dark.values().chain(light.values()) {
            let s = val.as_str().unwrap();
            assert_eq!(s.len(), 7);
            assert!(s.starts_with('#'));
            assert!(s[1..].bytes().all(|b| b.is_ascii_hexdigit()));
        }
    }

    #[test]
    fn pick_font_family_and_center_geometry() {
        let fam = op_pick_font_family(&json!({
            "available": ["Segoe UI", "Microsoft YaHei UI"],
            "platform": "win32",
            "lang": "zh",
        }))
        .unwrap();
        assert_eq!(fam["family"], "Microsoft YaHei UI");

        let geo = op_center_geometry(&json!({
            "screen_w": 1920,
            "screen_h": 1080,
            "win_w": 500,
            "win_h": 600,
        }))
        .unwrap();
        assert_eq!(geo["geometry"], "+710+182");

        let clamped = op_center_geometry(&json!({
            "screen_w": 800,
            "screen_h": 600,
            "win_w": 2000,
            "win_h": 1200,
        }))
        .unwrap();
        assert_eq!(clamped["geometry"], "+0+0");
    }

    #[test]
    fn detect_lang_handles_windows_display_names_and_overrides() {
        assert_eq!(
            op_detect_lang(&json!({
                "tofu_lang": "",
                "locale_name": "Chinese (Simplified)_China",
                "env_langs": [],
            }))
            .unwrap()["lang"],
            "zh"
        );
        assert_eq!(
            op_detect_lang(&json!({
                "tofu_lang": "en",
                "locale_name": "zh_CN",
                "env_langs": ["zh_CN.UTF-8"],
            }))
            .unwrap()["lang"],
            "en"
        );
        assert_eq!(
            op_detect_lang(&json!({
                "tofu_lang": "",
                "locale_name": "",
                "env_langs": ["", "", "zh_CN.UTF-8"],
            }))
            .unwrap()["lang"],
            "zh"
        );
    }

    #[test]
    fn dark_mode_probe_and_dpi_classification() {
        assert_eq!(
            op_parse_dark_mode_probe(&json!({ "override": "dark", "stage": "override" })).unwrap(),
            json!({ "decided": true, "dark": true })
        );
        assert_eq!(
            op_parse_dark_mode_probe(&json!({ "override": "banana", "stage": "override" }))
                .unwrap(),
            json!({ "decided": false, "dark": false })
        );
        assert_eq!(
            op_parse_dark_mode_probe(
                &json!({ "platform": "darwin", "returncode": 0, "stdout": "Dark\n" })
            )
            .unwrap()["dark"],
            true
        );
        assert_eq!(
            op_classify_dpi_awareness(&json!({ "has_windows_api": false })).unwrap()["awareness"],
            "n/a"
        );
        assert_eq!(
            op_classify_dpi_awareness(&json!({
                "has_windows_api": true,
                "raw_context": u64::MAX - 3,
                "pointer_bits": 64,
            }))
            .unwrap()["awareness"],
            "per-monitor-v2"
        );
        assert_eq!(
            op_format_dpi_log(&json!({
                "awareness": "per-monitor-v2",
                "monitor_dpi": 144,
                "tk_dpi_before": 96,
                "tk_dpi": 144,
                "scale": 1.5,
            }))
            .unwrap()["line"],
            "dpi: awareness=per-monitor-v2 monitor_dpi=144 tk_dpi_before=96 tk_dpi=144 scale=1.50"
        );
    }

    #[test]
    fn i18n_helpers_translate_and_interpolate() {
        let strings = json!({
            "desktop.reason.http": { "en": "HTTP {code}", "zh": "HTTP 错误 {code}" },
            "desktop.reason.unreachable": { "en": "no answer from the server", "zh": "服务器无响应" },
            "desktop.join.errUnreachable": { "en": "Cannot reach: {reason}", "zh": "连不上：{reason}" },
            "desktop.components.failedDetail": { "en": "Installation failed", "zh": "安装失败" },
        });
        assert_eq!(
            op_reason_text(&json!({ "token": "http_404", "lang": "zh", "strings": strings }))
                .unwrap()["text"],
            "HTTP 错误 404"
        );
        assert_eq!(
            op_join_error_text(&json!({
                "code": "unreachable",
                "fallback_text": "raw",
                "lang": "zh",
                "strings": strings,
            }))
            .unwrap()["text"],
            "连不上：服务器无响应"
        );
        assert_eq!(
            op_component_msg(&json!({
                "msg": "detail: stderr text ",
                "lang": "zh",
                "strings": strings,
            }))
            .unwrap()["text"],
            "安装失败: stderr text"
        );
    }
}
