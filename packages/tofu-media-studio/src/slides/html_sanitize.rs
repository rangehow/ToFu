//! Strict HTML/CSS/URL sanitizer for slide HTML rendering and Visual QA.
//!
//! Single authority for:
//! - Strict CSS color validation (`#RGB`/`#RGBA`/`#RRGGBB`/`#RRGGBBAA`, `rgb`/`rgba`,
//!   `hsl`/`hsla`, and CSS Color 4 named keywords).
//! - Safe media/link URL validation rejecting `javascript:`, `vbscript:`, unsafe
//!   `data:` payloads, and CSS/HTML attribute quote or parenthesis injection.
//! - Allowlist-based inline rich-text HTML parsing and canonical serialization
//!   (no raw passthrough of arbitrary tags, event handlers, or unescaped text).

use crate::common::{html_escape, html_unescape};
use regex::Regex;
use serde_json::Value;
use std::path::Path;
use std::sync::OnceLock;

use super::pptd::resolve_color;
use super::richtext::{has_rich_markup, plain_paragraphs};

fn hex3468_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^#(?:[0-9a-fA-F]{3}|[0-9a-fA-F]{4}|[0-9a-fA-F]{6}|[0-9a-fA-F]{8})$")
            .expect("valid regex")
    })
}

fn hex8_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^#[0-9a-fA-F]{8}$").expect("valid regex"))
}

fn rgb_color_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)^rgba?\(\s*\d{1,3}(?:\.\d+)?%?\s*[,\s]\s*\d{1,3}(?:\.\d+)?%?\s*[,\s]\s*\d{1,3}(?:\.\d+)?%?(?:\s*[,/]\s*(?:0?\.\d+|1(?:\.0+)?|0|\d{1,3}(?:\.\d+)?%))?\s*\)$",
        )
        .expect("valid regex")
    })
}

fn hsl_color_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)^hsla?\(\s*\d{1,3}(?:\.\d+)?(?:deg|rad|grad|turn)?\s*[,\s]\s*\d{1,3}(?:\.\d+)?%\s*[,\s]\s*\d{1,3}(?:\.\d+)?%(?:\s*[,/]\s*(?:0?\.\d+|1(?:\.0+)?|0|\d{1,3}(?:\.\d+)?%))?\s*\)$",
        )
        .expect("valid regex")
    })
}

fn safe_font_name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9 _-]+$").expect("valid regex"))
}

fn safe_class_token_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_-]*$").expect("valid regex"))
}

fn css_length_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^-?(?:\d+(?:\.\d+)?|\.\d+)(?:px|em|rem|%|pt)$|^0$").expect("valid regex")
    })
}

fn css_positive_length_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(?:\d+(?:\.\d+)?|\.\d+)(?:px|em|rem|%|pt)$").expect("valid regex")
    })
}

fn css_line_height_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(?:normal|\d+(?:\.\d+)?(?:px|em|rem|%)?)$").expect("valid regex")
    })
}

fn safe_data_image_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)^data:image/(?:png|jpeg|jpg|gif|webp|avif|svg\+xml);base64,[A-Za-z0-9+/=]+$",
        )
        .expect("valid regex")
    })
}

fn rich_tag_with_code_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)</?code\b").expect("valid regex"))
}

fn is_safe_css_named_color(lower: &str) -> bool {
    matches!(
        lower,
        "transparent"
            | "currentcolor"
            | "inherit"
            | "aliceblue"
            | "antiquewhite"
            | "aqua"
            | "aquamarine"
            | "azure"
            | "beige"
            | "bisque"
            | "black"
            | "blanchedalmond"
            | "blue"
            | "blueviolet"
            | "brown"
            | "burlywood"
            | "cadetblue"
            | "chartreuse"
            | "chocolate"
            | "coral"
            | "cornflowerblue"
            | "cornsilk"
            | "crimson"
            | "cyan"
            | "darkblue"
            | "darkcyan"
            | "darkgoldenrod"
            | "darkgray"
            | "darkgreen"
            | "darkgrey"
            | "darkkhaki"
            | "darkmagenta"
            | "darkolivegreen"
            | "darkorange"
            | "darkorchid"
            | "darkred"
            | "darksalmon"
            | "darkseagreen"
            | "darkslateblue"
            | "darkslategray"
            | "darkslategrey"
            | "darkturquoise"
            | "darkviolet"
            | "deeppink"
            | "deepskyblue"
            | "dimgray"
            | "dimgrey"
            | "dodgerblue"
            | "firebrick"
            | "floralwhite"
            | "forestgreen"
            | "fuchsia"
            | "gainsboro"
            | "ghostwhite"
            | "gold"
            | "goldenrod"
            | "gray"
            | "green"
            | "greenyellow"
            | "grey"
            | "honeydew"
            | "hotpink"
            | "indianred"
            | "indigo"
            | "ivory"
            | "khaki"
            | "lavender"
            | "lavenderblush"
            | "lawngreen"
            | "lemonchiffon"
            | "lightblue"
            | "lightcoral"
            | "lightcyan"
            | "lightgoldenrodyellow"
            | "lightgray"
            | "lightgreen"
            | "lightgrey"
            | "lightpink"
            | "lightsalmon"
            | "lightseagreen"
            | "lightskyblue"
            | "lightslategray"
            | "lightslategrey"
            | "lightsteelblue"
            | "lightyellow"
            | "lime"
            | "limegreen"
            | "linen"
            | "magenta"
            | "maroon"
            | "mediumaquamarine"
            | "mediumblue"
            | "mediumorchid"
            | "mediumpurple"
            | "mediumseagreen"
            | "mediumslateblue"
            | "mediumspringgreen"
            | "mediumturquoise"
            | "mediumvioletred"
            | "midnightblue"
            | "mintcream"
            | "mistyrose"
            | "moccasin"
            | "navajowhite"
            | "navy"
            | "oldlace"
            | "olive"
            | "olivedrab"
            | "orange"
            | "orangered"
            | "orchid"
            | "palegoldenrod"
            | "palegreen"
            | "paleturquoise"
            | "palevioletred"
            | "papayawhip"
            | "peachpuff"
            | "peru"
            | "pink"
            | "plum"
            | "powderblue"
            | "purple"
            | "rebeccapurple"
            | "red"
            | "rosybrown"
            | "royalblue"
            | "saddlebrown"
            | "salmon"
            | "sandybrown"
            | "seagreen"
            | "seashell"
            | "sienna"
            | "silver"
            | "skyblue"
            | "slateblue"
            | "slategray"
            | "slategrey"
            | "snow"
            | "springgreen"
            | "steelblue"
            | "tan"
            | "teal"
            | "thistle"
            | "tomato"
            | "turquoise"
            | "violet"
            | "wheat"
            | "white"
            | "whitesmoke"
            | "yellow"
            | "yellowgreen"
    )
}

fn validate_css_color_opt(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || !trimmed.is_ascii() {
        return None;
    }
    if hex8_re().is_match(trimmed) {
        let r = u8::from_str_radix(&trimmed[1..3], 16).ok()?;
        let g = u8::from_str_radix(&trimmed[3..5], 16).ok()?;
        let b = u8::from_str_radix(&trimmed[5..7], 16).ok()?;
        let a = u8::from_str_radix(&trimmed[7..9], 16).ok()? as f64 / 255.0;
        return Some(format!("rgba({r},{g},{b},{a:.3})"));
    }
    if hex3468_re().is_match(trimmed)
        || rgb_color_re().is_match(trimmed)
        || hsl_color_re().is_match(trimmed)
    {
        return Some(trimmed.to_string());
    }
    let lower = trimmed.to_ascii_lowercase();
    if is_safe_css_named_color(&lower) {
        return Some(lower);
    }
    None
}

/// Strictly validate a CSS color string, returning `fallback` (itself validated,
/// defaulting to `"transparent"`) if `raw` does not match the strict CSS color grammar.
pub(crate) fn sanitize_css_color(raw: &str, fallback: &str) -> String {
    if let Some(valid) = validate_css_color_opt(raw) {
        return valid;
    }
    validate_css_color_opt(fallback).unwrap_or_else(|| "transparent".to_string())
}

/// Strictly validate a hex color (`#RGB`, `#RGBA`, `#RRGGBB`, `#RRGGBBAA`) for
/// CSS custom properties and palette tokens.
pub(crate) fn sanitize_hex_color_strict(raw: &str, fallback: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_ascii() && hex3468_re().is_match(trimmed) {
        return trimmed.to_string();
    }
    let fb = fallback.trim();
    if fb.is_ascii() && hex3468_re().is_match(fb) {
        fb.to_string()
    } else {
        "#000000".to_string()
    }
}

pub(crate) fn sanitize_css_border_style(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "solid" => "solid",
        "dash" | "dashed" => "dashed",
        "dot" | "dotted" => "dotted",
        "double" => "double",
        "none" => "none",
        _ => "solid",
    }
}

pub(crate) fn sanitize_css_text_align(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "left" => "left",
        "right" => "right",
        "center" => "center",
        "justify" | "distributed" => "justify",
        "start" => "start",
        "end" => "end",
        _ => "left",
    }
}

pub(crate) fn sanitize_css_object_fit(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "cover" => "cover",
        "contain" => "contain",
        "fill" => "fill",
        "none" => "none",
        "scale-down" => "scale-down",
        _ => "cover",
    }
}

fn has_unsafe_url_syntax_chars(s: &str) -> bool {
    s.bytes().any(|b| {
        b < 0x20
            || b == 0x7f
            || matches!(
                b,
                b'"' | b'\'' | b'(' | b')' | b'\\' | b'<' | b'>' | b' ' | b'\t'
            )
    })
}

fn percent_encode_css_url_delimiters(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        match b {
            b'"' => out.push_str("%22"),
            b'\'' => out.push_str("%27"),
            b'(' => out.push_str("%28"),
            b')' => out.push_str("%29"),
            b'\\' => out.push_str("%5C"),
            b'<' => out.push_str("%3C"),
            b'>' => out.push_str("%3E"),
            b' ' => out.push_str("%20"),
            _ => out.push(b as char),
        }
    }
    out
}

/// Validate a resolved media URL/path for safe interpolation inside HTML `src="..."`,
/// SVG `href="..."`, or CSS `url("...")`.
///
/// Accepts:
/// - `https://...` and `http://...` (parsed via `url::Url`, rejecting quotes/parens/control chars)
/// - `data:image/(png|jpeg|jpg|gif|webp|avif|svg+xml);base64,<base64>`
/// - Absolute local filesystem paths (encoded to RFC 8089 `file://` URLs)
/// - Safe relative paths without scheme prefixes or control/injection characters
pub(crate) fn sanitize_css_media_url(src: &str) -> Result<String, String> {
    let trimmed = src.trim();
    if trimmed.is_empty() {
        return Err("media url must not be empty".to_string());
    }
    if trimmed.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err("media url contains control characters".to_string());
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        let parsed =
            url::Url::parse(trimmed).map_err(|e| format!("invalid media url '{trimmed}': {e}"))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(format!("unsupported media url scheme: {}", parsed.scheme()));
        }
        let encoded = percent_encode_css_url_delimiters(parsed.as_str());
        if has_unsafe_url_syntax_chars(&encoded) {
            return Err("media url contains unsafe CSS characters".to_string());
        }
        return Ok(encoded);
    }
    if lower.starts_with("data:") {
        if safe_data_image_re().is_match(trimmed) && !has_unsafe_url_syntax_chars(trimmed) {
            return Ok(trimmed.to_string());
        }
        return Err("unsupported or unsafe data: media url".to_string());
    }
    // Check if it looks like an arbitrary scheme (e.g. javascript:, vbscript:, file:, blob:)
    if let Some(colon) = trimmed.find(':') {
        let before_colon = &trimmed[..colon];
        let is_windows_drive = colon == 1
            && trimmed
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphabetic);
        if !is_windows_drive
            && !before_colon.is_empty()
            && !before_colon.contains('/')
            && !before_colon.contains('\\')
        {
            return Err(format!(
                "disallowed media url scheme: {}",
                before_colon.to_ascii_lowercase()
            ));
        }
    }
    let path = Path::new(trimmed);
    if path.is_absolute() {
        let file_url = url::Url::from_file_path(path)
            .map_err(|_| format!("invalid local media path: {trimmed}"))?;
        let encoded = percent_encode_css_url_delimiters(file_url.as_str());
        if has_unsafe_url_syntax_chars(&encoded) {
            return Err("local media path produced unsafe url characters".to_string());
        }
        return Ok(encoded);
    }
    // Relative path fallback
    if trimmed.starts_with("//") || has_unsafe_url_syntax_chars(trimmed) {
        return Err("unsafe relative media path".to_string());
    }
    Ok(trimmed.to_string())
}

/// Validate an `<a href="...">` URL for safe inline rich text.
/// Allows only `https:`, `http:`, `mailto:`, `#fragment`, or safe relative paths.
pub(crate) fn sanitize_href_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return None;
    }
    if trimmed.starts_with('#') {
        if trimmed.bytes().any(|b| {
            matches!(
                b,
                b' ' | b'\t' | b'"' | b'\'' | b'<' | b'>' | b'\\' | b'(' | b')'
            )
        }) {
            return None;
        }
        return Some(trimmed.to_string());
    }
    if trimmed.starts_with("//") {
        return None;
    }
    let first_delim = trimmed.find(['/', '?', '#']).unwrap_or(trimmed.len());
    if trimmed[..first_delim].contains(':') {
        let parsed = url::Url::parse(trimmed).ok()?;
        return match parsed.scheme() {
            "http" | "https" | "mailto" => Some(parsed.as_str().to_string()),
            _ => None,
        };
    }
    if trimmed
        .bytes()
        .any(|b| matches!(b, b' ' | b'\t' | b'"' | b'\'' | b'<' | b'>' | b'\\'))
    {
        return None;
    }
    Some(trimmed.to_string())
}

fn is_allowed_rich_tag(tag: &str) -> bool {
    matches!(
        tag,
        "p" | "span"
            | "strong"
            | "b"
            | "em"
            | "i"
            | "u"
            | "s"
            | "sup"
            | "sub"
            | "code"
            | "a"
            | "ul"
            | "ol"
            | "li"
            | "br"
    )
}

fn is_raw_drop_tag(tag: &str) -> bool {
    matches!(
        tag,
        "script"
            | "style"
            | "iframe"
            | "object"
            | "embed"
            | "noscript"
            | "template"
            | "textarea"
            | "title"
    )
}

fn sanitize_inline_style(style_raw: &str, theme: &Value) -> String {
    let mut decls: Vec<String> = Vec::new();
    for part in style_raw.split(';') {
        let Some((raw_prop, raw_val)) = part.split_once(':') else {
            continue;
        };
        let prop = raw_prop.trim().to_ascii_lowercase();
        let val = raw_val.trim();
        if val.is_empty() {
            continue;
        }
        // Reject CSS comments, url(), expression(), backslash escapes, or quotes/angle brackets
        // outside controlled font-family parsing.
        let val_lower = val.to_ascii_lowercase();
        if val_lower.contains("url(")
            || val_lower.contains("expression(")
            || val_lower.contains("javascript:")
            || val.contains("/*")
            || val.contains("*/")
            || val.contains('\\')
            || val.contains('<')
            || val.contains('>')
            || val.bytes().any(|b| b < 0x20 || b == 0x7f)
        {
            continue;
        }
        match prop.as_str() {
            "color" | "background-color" => {
                let resolved = resolve_color(&Value::String(val.to_string()), theme, val);
                if let Some(clean) = validate_css_color_opt(&resolved) {
                    decls.push(format!("{prop}:{clean}"));
                }
            }
            "font-size" => {
                if css_positive_length_re().is_match(val) {
                    decls.push(format!("font-size:{val}"));
                }
            }
            "font-family" => {
                let mut fams = Vec::new();
                for piece in val.split(',') {
                    let unquoted = piece.trim().trim_matches(|c| c == '\'' || c == '"').trim();
                    if !unquoted.is_empty() && safe_font_name_re().is_match(unquoted) {
                        if unquoted.contains(' ') {
                            fams.push(format!("'{unquoted}'"));
                        } else {
                            fams.push(unquoted.to_string());
                        }
                    }
                }
                if !fams.is_empty() {
                    decls.push(format!("font-family:{}", fams.join(",")));
                }
            }
            "font-weight" => {
                let clean = match val_lower.as_str() {
                    "normal" => Some("normal"),
                    "bold" => Some("bold"),
                    "bolder" => Some("bolder"),
                    "lighter" => Some("lighter"),
                    "100" => Some("100"),
                    "200" => Some("200"),
                    "300" => Some("300"),
                    "400" => Some("400"),
                    "500" => Some("500"),
                    "600" => Some("600"),
                    "700" => Some("700"),
                    "800" => Some("800"),
                    "900" => Some("900"),
                    _ => None,
                };
                if let Some(w) = clean {
                    decls.push(format!("font-weight:{w}"));
                }
            }
            "font-style" => {
                let clean = match val_lower.as_str() {
                    "normal" => Some("normal"),
                    "italic" => Some("italic"),
                    "oblique" => Some("oblique"),
                    _ => None,
                };
                if let Some(s) = clean {
                    decls.push(format!("font-style:{s}"));
                }
            }
            "text-align" => {
                let clean = match val_lower.as_str() {
                    "left" => Some("left"),
                    "right" => Some("right"),
                    "center" => Some("center"),
                    "justify" => Some("justify"),
                    "start" => Some("start"),
                    "end" => Some("end"),
                    _ => None,
                };
                if let Some(a) = clean {
                    decls.push(format!("text-align:{a}"));
                }
            }
            "text-decoration" => {
                let clean = match val_lower.as_str() {
                    "none" => Some("none"),
                    "underline" => Some("underline"),
                    "line-through" => Some("line-through"),
                    "overline" => Some("overline"),
                    _ => None,
                };
                if let Some(d) = clean {
                    decls.push(format!("text-decoration:{d}"));
                }
            }
            "line-height" => {
                if css_line_height_re().is_match(&val_lower) {
                    decls.push(format!("line-height:{val_lower}"));
                }
            }
            "margin-top" | "margin-bottom" | "margin-left" | "margin-right" | "padding-left"
            | "letter-spacing" => {
                if css_length_re().is_match(&val_lower) {
                    decls.push(format!("{prop}:{val_lower}"));
                }
            }
            "opacity" => {
                if let Ok(v) = val.parse::<f64>() {
                    if v.is_finite() && (0.0..=1.0).contains(&v) {
                        decls.push(format!("opacity:{v}"));
                    }
                }
            }
            "white-space" => {
                let clean = match val_lower.as_str() {
                    "normal" => Some("normal"),
                    "nowrap" => Some("nowrap"),
                    "pre-wrap" => Some("pre-wrap"),
                    _ => None,
                };
                if let Some(ws) = clean {
                    decls.push(format!("white-space:{ws}"));
                }
            }
            _ => {}
        }
    }
    decls.join(";")
}

fn sanitize_class_attr(raw: &str) -> String {
    raw.split_ascii_whitespace()
        .filter(|tok| safe_class_token_re().is_match(tok))
        .collect::<Vec<_>>()
        .join(" ")
}

fn emit_escaped_text(out: &mut String, raw_slice: &str) {
    if raw_slice.is_empty() {
        return;
    }
    let decoded = html_unescape(raw_slice);
    out.push_str(&html_escape(&decoded, true));
}

fn find_closing_raw_tag(raw: &str, start: usize, tag: &str) -> usize {
    let lower = raw[start..].to_ascii_lowercase();
    let needle = format!("</{tag}");
    let mut search = 0usize;
    while let Some(rel) = lower[search..].find(&needle) {
        let pos = search + rel + needle.len();
        let rest = &lower[pos..];
        let trimmed_len = rest.len()
            - rest
                .trim_start_matches(|c: char| c.is_ascii_whitespace())
                .len();
        if rest[trimmed_len..].starts_with('>') {
            return start + pos + trimmed_len + 1;
        }
        search = pos;
    }
    raw.len()
}

/// Sanitize slide text into safe HTML:
/// - Plain text (without allowed rich markup tags) is split into `<p>` lines with full HTML escaping.
/// - Rich markup is parsed token-by-token through a strict closed tag/attribute/CSS allowlist,
///   stripping disallowed tags (and raw-text dangerous elements like `<script>`/`<style>`),
///   sanitizing inline styles and link URLs, balancing unclosed tags, and HTML-escaping all text
///   nodes and attribute values.
pub(crate) fn sanitize_rich_html(raw: &str, theme: &Value) -> String {
    if !has_rich_markup(raw) && !rich_tag_with_code_re().is_match(raw) {
        return plain_paragraphs(raw)
            .map(|line| format!("<p>{}</p>", html_escape(line, true)))
            .collect();
    }

    let bytes = raw.as_bytes();
    let n = bytes.len();
    let mut out = String::with_capacity(raw.len());
    let mut open_stack: Vec<&'static str> = Vec::new();
    let mut i = 0usize;
    let mut text_start = 0usize;

    while i < n {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }

        // Comment <!-- ... -->: drop cleanly.
        if raw[i..].starts_with("<!--") {
            emit_escaped_text(&mut out, &raw[text_start..i]);
            i = match raw[i + 4..].find("-->") {
                Some(end) => i + 4 + end + 3,
                None => n,
            };
            text_start = i;
            continue;
        }

        // Declaration or PI <! ... > / <? ... >: drop cleanly.
        if i + 1 < n && (bytes[i + 1] == b'!' || bytes[i + 1] == b'?') {
            emit_escaped_text(&mut out, &raw[text_start..i]);
            i = match raw[i + 2..].find('>') {
                Some(end) => i + 2 + end + 1,
                None => n,
            };
            text_start = i;
            continue;
        }

        // End tag </tag>
        if i + 1 < n && bytes[i + 1] == b'/' {
            let mut j = i + 2;
            while j < n && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            let name_start = j;
            while j < n
                && (bytes[j].is_ascii_alphanumeric()
                    || bytes[j] == b'-'
                    || bytes[j] == b'_'
                    || bytes[j] == b':')
            {
                j += 1;
            }
            if j > name_start {
                if let Some(gt_rel) = raw[j..].find('>') {
                    emit_escaped_text(&mut out, &raw[text_start..i]);
                    let tag = raw[name_start..j].to_ascii_lowercase();
                    if is_allowed_rich_tag(&tag) && tag != "br" {
                        if let Some(pos) = open_stack.iter().rposition(|&open| open == tag) {
                            while open_stack.len() > pos {
                                if let Some(closed_tag) = open_stack.pop() {
                                    out.push_str("</");
                                    out.push_str(closed_tag);
                                    out.push('>');
                                }
                            }
                        }
                    }
                    i = j + gt_rel + 1;
                    text_start = i;
                    continue;
                }
            }
            i += 1;
            continue;
        }

        // Start tag <tag ...>
        if i + 1 < n && bytes[i + 1].is_ascii_alphabetic() {
            let name_start = i + 1;
            let mut j = name_start;
            while j < n
                && (bytes[j].is_ascii_alphanumeric()
                    || bytes[j] == b'-'
                    || bytes[j] == b'_'
                    || bytes[j] == b':')
            {
                j += 1;
            }
            let tag_name = raw[name_start..j].to_ascii_lowercase();
            let mut attrs: Vec<(String, String)> = Vec::new();
            let mut self_closing = false;
            let mut closed = false;
            let mut k = j;
            while k < n {
                while k < n && bytes[k].is_ascii_whitespace() {
                    k += 1;
                }
                if k >= n {
                    break;
                }
                if bytes[k] == b'>' {
                    k += 1;
                    closed = true;
                    break;
                }
                if bytes[k] == b'/' {
                    if k + 1 < n && bytes[k + 1] == b'>' {
                        self_closing = true;
                        k += 2;
                        closed = true;
                        break;
                    }
                    k += 1;
                    continue;
                }
                let astart = k;
                while k < n
                    && !bytes[k].is_ascii_whitespace()
                    && bytes[k] != b'='
                    && bytes[k] != b'>'
                    && bytes[k] != b'/'
                {
                    k += 1;
                }
                if k == astart {
                    k += 1;
                    continue;
                }
                let aname = raw[astart..k].to_ascii_lowercase();
                while k < n && bytes[k].is_ascii_whitespace() {
                    k += 1;
                }
                let mut aval = String::new();
                if k < n && bytes[k] == b'=' {
                    k += 1;
                    while k < n && bytes[k].is_ascii_whitespace() {
                        k += 1;
                    }
                    if k < n && (bytes[k] == b'"' || bytes[k] == b'\'') {
                        let q = bytes[k];
                        k += 1;
                        let vstart = k;
                        while k < n && bytes[k] != q {
                            k += 1;
                        }
                        aval = html_unescape(&raw[vstart..k]);
                        if k < n && bytes[k] == q {
                            k += 1;
                        }
                    } else {
                        let vstart = k;
                        while k < n && !bytes[k].is_ascii_whitespace() && bytes[k] != b'>' {
                            k += 1;
                        }
                        aval = html_unescape(&raw[vstart..k]);
                    }
                }
                attrs.push((aname, aval));
            }
            if closed {
                emit_escaped_text(&mut out, &raw[text_start..i]);
                if is_raw_drop_tag(&tag_name) {
                    i = if self_closing {
                        k
                    } else {
                        find_closing_raw_tag(raw, k, &tag_name)
                    };
                    text_start = i;
                    continue;
                }
                if let Some(canonical_tag) = canonical_allowed_tag(&tag_name) {
                    if canonical_tag == "br" {
                        out.push_str("<br/>");
                    } else {
                        let mut rendered_attrs = String::new();
                        let mut emitted_href = false;
                        let mut emitted_style = false;
                        let mut emitted_class = false;
                        for (aname, aval) in &attrs {
                            match aname.as_str() {
                                "href" if canonical_tag == "a" && !emitted_href => {
                                    if let Some(safe_href) = sanitize_href_url(aval) {
                                        rendered_attrs.push_str(" href=\"");
                                        rendered_attrs.push_str(&html_escape(&safe_href, true));
                                        rendered_attrs.push('"');
                                        emitted_href = true;
                                    }
                                }
                                "style" if !emitted_style => {
                                    let safe_style = sanitize_inline_style(aval, theme);
                                    if !safe_style.is_empty() {
                                        rendered_attrs.push_str(" style=\"");
                                        rendered_attrs.push_str(&html_escape(&safe_style, true));
                                        rendered_attrs.push('"');
                                        emitted_style = true;
                                    }
                                }
                                "class" if !emitted_class => {
                                    let safe_cls = sanitize_class_attr(aval);
                                    if !safe_cls.is_empty() {
                                        rendered_attrs.push_str(" class=\"");
                                        rendered_attrs.push_str(&html_escape(&safe_cls, true));
                                        rendered_attrs.push('"');
                                        emitted_class = true;
                                    }
                                }
                                _ => {}
                            }
                        }
                        out.push('<');
                        out.push_str(canonical_tag);
                        out.push_str(&rendered_attrs);
                        out.push('>');
                        if self_closing {
                            out.push_str("</");
                            out.push_str(canonical_tag);
                            out.push('>');
                        } else {
                            open_stack.push(canonical_tag);
                        }
                    }
                }
                i = k;
                text_start = i;
                continue;
            }
        }
        i += 1;
    }

    if text_start < n {
        emit_escaped_text(&mut out, &raw[text_start..n]);
    }
    while let Some(closed_tag) = open_stack.pop() {
        out.push_str("</");
        out.push_str(closed_tag);
        out.push('>');
    }
    out
}

fn canonical_allowed_tag(tag: &str) -> Option<&'static str> {
    match tag {
        "p" => Some("p"),
        "span" => Some("span"),
        "strong" => Some("strong"),
        "b" => Some("b"),
        "em" => Some("em"),
        "i" => Some("i"),
        "u" => Some("u"),
        "s" => Some("s"),
        "sup" => Some("sup"),
        "sub" => Some("sub"),
        "code" => Some("code"),
        "a" => Some("a"),
        "ul" => Some("ul"),
        "ol" => Some("ol"),
        "li" => Some("li"),
        "br" => Some("br"),
        _ => None,
    }
}
