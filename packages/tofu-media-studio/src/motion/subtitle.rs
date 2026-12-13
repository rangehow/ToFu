use crate::common::{is_east_asian_wide, py_round_i64, py_str_or_empty, RpcError};
use crate::slides::pptd::py_repr_str;
use regex::Regex;
use serde_json::{json, Value};
use std::sync::OnceLock;

const SIDE_MARGIN_SHARE: f64 = 1.0 / 15.0;
const BOTTOM_MARGIN_SHARE: f64 = 0.055;
const FONT_SHARE: f64 = 0.0306;
const OUTLINE_SHARE: f64 = 1.0 / 14.0;
pub const MAX_LINES_PER_CUE: usize = 3;

const SUBTITLE_STYLE_KEYS: &[&str] = &["font_name", "font_px", "font_scale", "margin_v", "outline"];

fn token_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[A-Za-z0-9][A-Za-z0-9._+\-]*|\s+|.").expect("valid regex"))
}

pub fn style_geometry(width: i64, height: i64, font_name: &str, font_file: &str) -> Value {
    let font_px = py_round_i64((height as f64) * FONT_SHARE).max(18);
    let margin_x = py_round_i64((width as f64) * SIDE_MARGIN_SHARE).max(24);
    let margin_v = py_round_i64((height as f64) * BOTTOM_MARGIN_SHARE).max(16);
    let outline = py_round_i64((font_px as f64) * OUTLINE_SHARE).max(2);
    let fname = if font_name.is_empty() {
        "Sans"
    } else {
        font_name
    };
    json!({
        "width": width,
        "height": height,
        "font_px": font_px,
        "margin_x": margin_x,
        "margin_v": margin_v,
        "outline": outline,
        "font_name": fname,
        "font_file": font_file,
        "usable_px": width - 2 * margin_x,
    })
}

pub fn safe_box(width: i64, _height: i64) -> (i64, i64) {
    let margin_x = py_round_i64((width as f64) * SIDE_MARGIN_SHARE).max(24);
    (margin_x, width - margin_x)
}

fn is_strict_int(v: &Value) -> Option<i64> {
    if let Value::Number(n) = v {
        n.as_i64()
    } else {
        None
    }
}

pub fn apply_style_overrides(style: &Value, overrides: &Value) -> Result<Value, RpcError> {
    let Some(ov) = overrides.as_object() else {
        return Err(RpcError::value_error(
            "subtitle style overrides must be an object",
        ));
    };
    let mut unknown: Vec<String> = ov
        .keys()
        .filter(|k| !SUBTITLE_STYLE_KEYS.contains(&k.as_str()))
        .cloned()
        .collect();
    unknown.sort();
    if !unknown.is_empty() {
        let u_s = format!(
            "[{}]",
            unknown
                .iter()
                .map(|k| py_repr_str(k))
                .collect::<Vec<_>>()
                .join(", ")
        );
        let a_s = format!(
            "[{}]",
            SUBTITLE_STYLE_KEYS
                .iter()
                .map(|k| format!("'{k}'"))
                .collect::<Vec<_>>()
                .join(", ")
        );
        return Err(RpcError::value_error(format!(
            "unknown subtitle style keys {u_s}; allowed: {a_s}"
        )));
    }
    let width = style.get("width").and_then(Value::as_i64).unwrap_or(1080);
    let height = style.get("height").and_then(Value::as_i64).unwrap_or(1440);
    let mut font_px = style.get("font_px").and_then(Value::as_i64).unwrap_or(44);
    let margin_x = style.get("margin_x").and_then(Value::as_i64).unwrap_or(72);
    let mut margin_v = style.get("margin_v").and_then(Value::as_i64).unwrap_or(79);
    let mut outline = style.get("outline").and_then(Value::as_i64).unwrap_or(3);
    let mut font_name = py_str_or_empty(style.get("font_name"));
    let mut font_file = py_str_or_empty(style.get("font_file"));

    if let Some(scale) = ov.get("font_scale").filter(|v| !v.is_null()) {
        let s = match scale {
            Value::Number(n) => n.as_f64(),
            _ => None,
        };
        let Some(sf) = s.filter(|&v| (0.6..=1.8).contains(&v)) else {
            return Err(RpcError::value_error(
                "font_scale must be a number in 0.6..1.8",
            ));
        };
        let orig_fp = style.get("font_px").and_then(Value::as_i64).unwrap_or(44);
        font_px = py_round_i64((orig_fp as f64) * sf).max(10);
    }
    if let Some(fp) = ov.get("font_px").filter(|v| !v.is_null()) {
        let Some(v) = is_strict_int(fp).filter(|&v| (10..=200).contains(&v)) else {
            return Err(RpcError::value_error(
                "font_px must be an integer in 10..200",
            ));
        };
        font_px = v;
    }
    if let Some(mv) = ov.get("margin_v").filter(|v| !v.is_null()) {
        let cap = height / 3;
        let Some(v) = is_strict_int(mv).filter(|&v| (0..=cap).contains(&v)) else {
            return Err(RpcError::value_error(format!(
                "margin_v must be an integer in 0..{cap}"
            )));
        };
        margin_v = v;
    }
    if let Some(ol) = ov.get("outline").filter(|v| !v.is_null()) {
        let Some(v) = is_strict_int(ol).filter(|&v| (0..=12).contains(&v)) else {
            return Err(RpcError::value_error("outline must be an integer in 0..12"));
        };
        outline = v;
    }
    if let Some(fn_v) = ov.get("font_name").filter(|v| !v.is_null()) {
        let trimmed = py_str_or_empty(Some(fn_v)).trim().to_string();
        if trimmed.is_empty() || trimmed.chars().count() > 80 {
            return Err(RpcError::value_error("font_name must be 1..80 chars"));
        }
        font_name = trimmed;
        font_file.clear();
    }

    Ok(json!({
        "width": width,
        "height": height,
        "font_px": font_px,
        "margin_x": margin_x,
        "margin_v": margin_v,
        "outline": outline,
        "font_name": font_name,
        "font_file": font_file,
        "usable_px": width - 2 * margin_x,
    }))
}

pub fn fallback_display_width(text: &str, font_px: i64) -> f64 {
    let units: f64 = text
        .chars()
        .map(|c| if is_east_asian_wide(c) { 1.0 } else { 0.77 })
        .sum();
    units * (font_px as f64)
}

fn break_oversized_fallback(token: &str, budget: f64, font_px: i64) -> Vec<String> {
    let mut chunks = Vec::new();
    let mut chars: Vec<char> = token.chars().collect();
    while fallback_display_width(&chars.iter().collect::<String>(), font_px) > budget
        && chars.len() > 1
    {
        let mut lo = 1usize;
        let mut hi = chars.len();
        while lo < hi {
            let mid = (lo + hi).div_ceil(2);
            let pref: String = chars[..mid].iter().collect();
            if fallback_display_width(&pref, font_px) <= budget {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        chunks.push(chars[..lo].iter().collect());
        chars = chars.split_off(lo);
    }
    chunks.push(chars.into_iter().collect());
    chunks
}

pub fn wrap_line_fallback(text: &str, font_px: i64, usable_px: f64) -> Vec<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let mut lines: Vec<String> = Vec::new();
    let mut cur = String::new();
    for m in token_re().find_iter(trimmed) {
        let tok = m.as_str();
        if tok.chars().all(char::is_whitespace) {
            if !cur.is_empty() {
                cur.push(' ');
            }
            continue;
        }
        if fallback_display_width(tok, font_px) > usable_px {
            if !cur.trim().is_empty() {
                lines.push(cur.trim_end().to_string());
                cur.clear();
            }
            let pieces = break_oversized_fallback(tok, usable_px, font_px);
            if pieces.len() > 1 {
                lines.extend(pieces[..pieces.len() - 1].iter().cloned());
            }
            cur = pieces.last().cloned().unwrap_or_default();
            continue;
        }
        let cand = format!("{cur}{tok}");
        if !cur.is_empty() && fallback_display_width(&cand, font_px) > usable_px {
            lines.push(cur.trim_end().to_string());
            cur = tok.to_string();
        } else {
            cur = cand;
        }
    }
    if !cur.trim().is_empty() {
        lines.push(cur.trim_end().to_string());
    }
    lines
}

pub fn ass_escape(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('{', "\\{")
        .replace('}', "\\}")
        .replace('\r', "")
        .replace('\n', " ")
}

pub fn ass_time(seconds: f64) -> String {
    let clamped = if seconds < 0.0 { 0.0 } else { seconds };
    let cs_total = py_round_i64(clamped * 100.0).max(0);
    let h = cs_total / 360_000;
    let rem = cs_total % 360_000;
    let m = rem / 6_000;
    let rem = rem % 6_000;
    let s = rem / 100;
    let cs = rem % 100;
    format!("{h}:{m:02}:{s:02}.{cs:02}")
}

/// Render an ASS document from pre-wrapped cue records:
/// `cues`: `[{start, end, text, lines?: [str]}]`.
/// When `lines` is omitted, uses `wrap_line_fallback`.
pub fn build_ass_from_cues(cues: &[Value], style: &Value) -> Value {
    let width = style.get("width").and_then(Value::as_i64).unwrap_or(1080);
    let height = style.get("height").and_then(Value::as_i64).unwrap_or(1440);
    let font_px = style.get("font_px").and_then(Value::as_i64).unwrap_or(44);
    let margin_x = style.get("margin_x").and_then(Value::as_i64).unwrap_or(72);
    let margin_v = style.get("margin_v").and_then(Value::as_i64).unwrap_or(79);
    let outline = style.get("outline").and_then(Value::as_i64).unwrap_or(3);
    let font_name_raw = py_str_or_empty(style.get("font_name"));
    let font_name = if font_name_raw.is_empty() {
        "Sans"
    } else {
        &font_name_raw
    };
    let usable_px = (width - 2 * margin_x) as f64;

    let mut warnings = Vec::new();
    let mut events = Vec::new();

    for (idx_zero, cue) in cues.iter().enumerate() {
        let idx = idx_zero + 1;
        let start = cue.get("start").and_then(Value::as_f64).unwrap_or(0.0);
        let end = cue.get("end").and_then(Value::as_f64).unwrap_or(0.0);
        let text = py_str_or_empty(cue.get("text"));
        let lines: Vec<String> = match cue.get("lines").and_then(Value::as_array) {
            Some(arr) => arr.iter().map(|v| py_str_or_empty(Some(v))).collect(),
            None => wrap_line_fallback(&text, font_px, usable_px),
        };
        if lines.is_empty() {
            continue;
        }
        if lines.len() > MAX_LINES_PER_CUE {
            warnings.push(format!(
                "cue {idx} needs {} lines at {font_px}px ({} chars) — over the {MAX_LINES_PER_CUE}-line budget, so it covers the frame it captions; shorten the narration for that scene",
                lines.len(),
                text.chars().count()
            ));
        }
        let body = lines
            .iter()
            .map(|ln| ass_escape(ln))
            .collect::<Vec<_>>()
            .join("\\N");
        events.push(format!(
            "Dialogue: 0,{},{},Default,,0,0,0,,{body}",
            ass_time(start),
            ass_time(end)
        ));
    }

    let head = format!(
        "[Script Info]\n\
ScriptType: v4.00+\n\
PlayResX: {width}\n\
PlayResY: {height}\n\
WrapStyle: 2\n\
ScaledBorderAndShadow: yes\n\
YCbCr Matrix: TV.709\n\
\n\
[V4+ Styles]\n\
Format: Name, Fontname, Fontsize, PrimaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
Style: Default,{font_name},{font_px},&H00FFFFFF,&H00000000,&HA0000000,0,0,0,0,100,100,0,0,1,{outline},0,2,{margin_x},{margin_x},{margin_v},1\n\
\n\
[Events]\n\
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n"
    );
    let ass = format!("{head}{}\n", events.join("\n"));
    json!({
        "ass": ass,
        "warnings": warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn style_geometry_safe_box_and_overrides_validate_bounds_and_reject_unknown_keys() {
        let style = style_geometry(1080, 1440, "", "");
        assert_eq!(style["font_name"], json!("Sans"));
        assert_eq!(style["margin_x"], json!(72));
        assert_eq!(style["usable_px"], json!(936));
        assert_eq!(safe_box(1080, 1440), (72, 1008));

        let updated = apply_style_overrides(
            &style,
            &json!({"font_scale": 1.25, "margin_v": 100, "outline": 4, "font_name": "Noto Sans"}),
        )
        .expect("valid overrides");
        assert_eq!(updated["font_px"], json!(55));
        assert_eq!(updated["margin_v"], json!(100));
        assert_eq!(updated["outline"], json!(4));
        assert_eq!(updated["font_name"], json!("Noto Sans"));
        assert_eq!(updated["font_file"], json!(""));

        let bad_key = apply_style_overrides(&style, &json!({"shadow_blur": 5})).unwrap_err();
        assert_eq!(bad_key.error_type, "ValueError");
        assert!(
            bad_key
                .message
                .contains("unknown subtitle style keys ['shadow_blur']"),
            "{}",
            bad_key.message
        );

        let bad_scale = apply_style_overrides(&style, &json!({"font_scale": 2.5})).unwrap_err();
        assert_eq!(bad_scale.error_type, "ValueError");
        assert_eq!(bad_scale.message, "font_scale must be a number in 0.6..1.8");

        let bad_margin = apply_style_overrides(&style, &json!({"margin_v": 999})).unwrap_err();
        assert_eq!(bad_margin.error_type, "ValueError");
        assert_eq!(bad_margin.message, "margin_v must be an integer in 0..480");
    }

    #[test]
    fn ass_escaping_wrapping_timing_and_cue_budget_warnings_behave_deterministically() {
        assert_eq!(ass_escape("a\\b {tag}\r\nline2"), "a\\\\b \\{tag\\} line2");
        assert_eq!(ass_time(-1.0), "0:00:00.00");
        assert_eq!(ass_time(65.432), "0:01:05.43");

        // CJK wide glyphs count as 1.0em vs ASCII 0.77em.
        assert!((fallback_display_width("中文", 40) - 80.0).abs() < 1e-9);
        assert!((fallback_display_width("AB", 40) - 61.6).abs() < 1e-9);

        let wrapped = wrap_line_fallback("alpha beta gamma supercalifragilistic", 40, 220.0);
        assert!(wrapped.len() >= 3, "{wrapped:?}");
        for line in &wrapped {
            assert!(
                fallback_display_width(line, 40) <= 220.0 + 1e-6,
                "line exceeded usable_px: {line}"
            );
        }

        let style = style_geometry(400, 720, "Inter", "");
        let built = build_ass_from_cues(
            &[json!({
                "start": 1.0,
                "end": 4.5,
                "text": "Line with {brace} and a very long explanation that wraps across four lines cleanly here"
            })],
            &style,
        );
        let ass = built["ass"].as_str().expect("ass");
        assert!(ass.contains("PlayResX: 400"), "{ass}");
        assert!(
            ass.contains("Dialogue: 0,0:00:01.00,0:00:04.50,Default,,0,0,0,,"),
            "{ass}"
        );
        assert!(ass.contains("\\{brace\\}"), "{ass}");
        assert!(ass.contains("\\N"), "{ass}");
        let warnings = built["warnings"].as_array().expect("warnings");
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0]
            .as_str()
            .unwrap()
            .contains("over the 3-line budget"));
    }
}
