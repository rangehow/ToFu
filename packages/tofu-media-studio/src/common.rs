//! Shared pure-Rust utilities for `tofu-media-studio`:
//! HTML escaping/unescaping, East Asian width, exact decimal equality/formatting
//! matching Python `decimal.Decimal`, regex/token helpers, and structured RPC errors.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};

use serde_json::{json, Map, Value};

/// Structured error returned over the JSON-lines RPC boundary.
#[derive(Debug, Clone)]
pub struct RpcError {
    pub message: String,
    pub error_type: String,
    pub code: String,
    pub field: Option<String>,
}

impl RpcError {
    pub fn new(error_type: impl Into<String>, msg: impl Into<String>) -> Self {
        Self {
            message: msg.into(),
            error_type: error_type.into(),
            code: String::new(),
            field: None,
        }
    }

    pub fn value_error(msg: impl Into<String>) -> Self {
        Self {
            message: msg.into(),
            error_type: "ValueError".to_owned(),
            code: String::new(),
            field: None,
        }
    }

    pub fn bad_request(msg: impl Into<String>, field: impl Into<String>) -> Self {
        Self {
            message: msg.into(),
            error_type: "BadRequest".to_owned(),
            code: "bad_request".to_owned(),
            field: Some(field.into()),
        }
    }

    pub fn pptd_error(msg: impl Into<String>) -> Self {
        Self {
            message: msg.into(),
            error_type: "PPTDError".to_owned(),
            code: "pptd_error".to_owned(),
            field: None,
        }
    }

    pub fn asset_error(msg: impl Into<String>) -> Self {
        Self {
            message: msg.into(),
            error_type: "AssetError".to_owned(),
            code: "asset_error".to_owned(),
            field: None,
        }
    }

    pub fn runtime_error(msg: impl Into<String>) -> Self {
        Self {
            message: msg.into(),
            error_type: "RuntimeError".to_owned(),
            code: String::new(),
            field: None,
        }
    }

    pub fn type_error(msg: impl Into<String>) -> Self {
        Self {
            message: msg.into(),
            error_type: "TypeError".to_owned(),
            code: String::new(),
            field: None,
        }
    }

    pub fn to_response_map(&self) -> Map<String, Value> {
        let mut obj = Map::new();
        obj.insert("ok".into(), Value::Bool(false));
        obj.insert("error".into(), Value::String(self.message.clone()));
        obj.insert("error_type".into(), Value::String(self.error_type.clone()));
        if !self.code.is_empty() {
            obj.insert("code".into(), Value::String(self.code.clone()));
        }
        if let Some(ref f) = self.field {
            obj.insert("field".into(), Value::String(f.clone()));
        }
        obj
    }

    pub fn to_json_string(&self) -> String {
        Value::Object(self.to_response_map()).to_string()
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

pub type RpcResult<T> = Result<T, RpcError>;

/// Python-equivalent `html.escape(s, quote=quote)`.
pub fn html_escape(s: &str, quote: bool) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' if quote => out.push_str("&quot;"),
            '\'' if quote => out.push_str("&#x27;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Unescape common HTML5 named and numeric character references (`&amp;`, `&#123;`, `&#x1f;`).
pub fn html_unescape(s: &str) -> String {
    if !s.contains('&') {
        return s.to_owned();
    }
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'&' {
            if let Some(rel_semi) = s[i + 1..].find(';') {
                let entity = &s[i + 1..i + 1 + rel_semi];
                if let Some(decoded) = decode_html_entity(entity) {
                    out.push_str(&decoded);
                    i += rel_semi + 2;
                    continue;
                }
            }
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

pub fn decode_html_entity(entity: &str) -> Option<String> {
    if let Some(hex_str) = entity
        .strip_prefix("#x")
        .or_else(|| entity.strip_prefix("#X"))
    {
        let code = u32::from_str_radix(hex_str, 16).ok()?;
        let ch = char::from_u32(code).unwrap_or('\u{FFFD}');
        return Some(ch.to_string());
    }
    if let Some(dec_str) = entity.strip_prefix('#') {
        let code = dec_str.parse::<u32>().ok()?;
        let ch = char::from_u32(code).unwrap_or('\u{FFFD}');
        return Some(ch.to_string());
    }
    let named = match entity {
        "amp" | "AMP" => "&",
        "lt" | "LT" => "<",
        "gt" | "GT" => ">",
        "quot" | "QUOT" => "\"",
        "apos" => "'",
        "nbsp" => "\u{00A0}",
        "middot" => "·",
        "bull" => "•",
        "ndash" => "–",
        "mdash" => "—",
        "hellip" => "…",
        "lsquo" => "‘",
        "rsquo" => "’",
        "ldquo" => "“",
        "rdquo" => "”",
        "times" => "×",
        "divide" => "÷",
        "plusmn" => "±",
        "minus" => "−",
        "le" => "≤",
        "ge" => "≥",
        "ne" => "≠",
        "approx" => "≈",
        "rarr" => "→",
        "larr" => "←",
        "uarr" => "↑",
        "darr" => "↓",
        "harr" => "↔",
        "copy" => "©",
        "reg" => "®",
        "trade" => "™",
        "deg" => "°",
        "para" => "¶",
        "sect" => "§",
        "euro" => "€",
        "yen" => "¥",
        "pound" => "£",
        "ensp" => "\u{2002}",
        "emsp" => "\u{2003}",
        "thinsp" => "\u{2009}",
        _ => return None,
    };
    Some(named.to_owned())
}

/// Collapse runs of whitespace to single spaces, strip ends, and truncate to `limit` Unicode chars.
pub fn compact_ws(text: &str, limit: usize) -> String {
    let mut out = String::with_capacity(text.len().min(limit));
    let mut prev_space = true;
    for ch in text.chars() {
        if ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    let trimmed = out.trim();
    if trimmed.chars().count() <= limit {
        trimmed.to_owned()
    } else {
        trimmed.chars().take(limit).collect()
    }
}

/// Truncate to `limit` Unicode characters with trailing `…` when longer.
pub fn ellipsize(text: &str, limit: usize) -> String {
    let count = text.chars().count();
    if count <= limit {
        return text.to_owned();
    }
    if limit == 0 {
        return String::new();
    }
    let mut s: String = text.chars().take(limit - 1).collect();
    s.push('…');
    s
}

/// Convert any JSON value into Python's `str(value or '')` semantics.
pub fn py_str_or_empty(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => {
            if *b {
                "True".to_owned()
            } else {
                String::new()
            }
        }
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                if i == 0 {
                    String::new()
                } else {
                    i.to_string()
                }
            } else if let Some(u) = n.as_u64() {
                if u == 0 {
                    String::new()
                } else {
                    u.to_string()
                }
            } else if let Some(f) = n.as_f64() {
                if f == 0.0 {
                    String::new()
                } else {
                    py_float_str(f)
                }
            } else {
                n.to_string()
            }
        }
        Some(Value::Array(a)) if a.is_empty() => String::new(),
        Some(Value::Object(m)) if m.is_empty() => String::new(),
        Some(other) => other.to_string(),
    }
}

/// Convert JSON value into Python's `str(value)` (keeping falsy values like `0`, `False`).
pub fn py_str(v: &Value) -> String {
    match v {
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::String(s) => s.clone(),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i.to_string()
            } else if let Some(u) = n.as_u64() {
                u.to_string()
            } else if let Some(f) = n.as_f64() {
                py_float_str(f)
            } else {
                n.to_string()
            }
        }
        other => other.to_string(),
    }
}

/// Format float matching Python `str(float(x))` for whole numbers (`1.0` instead of `1`).
pub fn py_float_str(f: f64) -> String {
    if f.fract() == 0.0 && f.abs() < 1e16 {
        format!("{f:.1}")
    } else {
        format!("{f}")
    }
}

/// Python-style `{v:g}` formatting (6 significant digits, strip trailing zeros/decimal).
pub fn fmt_g(v: f64) -> String {
    if !v.is_finite() {
        return format!("{v}");
    }
    if v == 0.0 {
        return "0".to_owned();
    }
    let abs = v.abs();
    let exp = abs.log10().floor() as i32;
    if (-4..6).contains(&exp) {
        let dec = (5 - exp).max(0) as usize;
        let s = format!("{v:.dec$}");
        if s.contains('.') {
            s.trim_end_matches('0').trim_end_matches('.').to_owned()
        } else {
            s
        }
    } else {
        let s = format!("{v:.5e}");
        if let Some((mant, ex)) = s.split_once('e') {
            let clean_mant = if mant.contains('.') {
                mant.trim_end_matches('0').trim_end_matches('.')
            } else {
                mant
            };
            let exp_val: i32 = ex.parse().unwrap_or(0);
            if exp_val >= 0 {
                format!("{clean_mant}e+{exp_val:02}")
            } else {
                format!("{clean_mant}e-{:02}", -exp_val)
            }
        } else {
            s
        }
    }
}

/// Python `round(v, ndigits)` using round-half-to-even (`f64::round_ties_even`).
pub fn py_round(v: f64, ndigits: i32) -> f64 {
    if !v.is_finite() {
        return v;
    }
    if ndigits == 0 {
        let r = v.round_ties_even();
        return if r == 0.0 { 0.0 } else { r };
    }
    let factor = 10_f64.powi(ndigits);
    let r = (v * factor).round_ties_even() / factor;
    if r == 0.0 {
        0.0
    } else {
        r
    }
}

/// Python `round(v)` to `i64` using round-half-to-even.
pub fn py_round_i64(v: f64) -> i64 {
    v.round_ties_even() as i64
}

/// Python `isinstance(v, (int, float)) and not isinstance(v, bool)`.
pub fn as_finite_f64(v: Option<&Value>) -> Option<f64> {
    match v {
        Some(Value::Number(n)) => n.as_f64().filter(|f| f.is_finite()),
        _ => None,
    }
}

/// Coerce numeric or numeric string to f64 (like Python `float(v)`).
pub fn coerce_f64(v: Option<&Value>) -> Option<f64> {
    match v {
        Some(Value::Number(n)) => n.as_f64().filter(|f| f.is_finite()),
        Some(Value::Bool(b)) => Some(if *b { 1.0 } else { 0.0 }),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok().filter(|f| f.is_finite()),
        _ => None,
    }
}

/// True for Unicode East Asian Width 'W' (Wide) or 'F' (Fullwidth), matching
/// `unicodedata.east_asian_width(c) in ('W', 'F')`.
pub fn is_east_asian_wide(ch: char) -> bool {
    let cp = ch as u32;
    matches!(
        cp,
        0x1100..=0x115F
            | 0x231A..=0x231B
            | 0x2329..=0x232A
            | 0x23E9..=0x23EC
            | 0x23F0
            | 0x23F3
            | 0x25FD..=0x25FE
            | 0x2614..=0x2615
            | 0x2648..=0x2653
            | 0x267F
            | 0x2693
            | 0x26A1
            | 0x26AA..=0x26AB
            | 0x26BD..=0x26BE
            | 0x26C4..=0x26C5
            | 0x26CE
            | 0x26D4
            | 0x26EA
            | 0x26F2..=0x26F3
            | 0x26F5
            | 0x26FA
            | 0x26FD
            | 0x2705
            | 0x270A..=0x270B
            | 0x2728
            | 0x274C
            | 0x274E
            | 0x2753..=0x2755
            | 0x2757
            | 0x2795..=0x2797
            | 0x27B0
            | 0x27BF
            | 0x2B1B..=0x2B1C
            | 0x2B50
            | 0x2B55
            | 0x2E80..=0x2EFF
            | 0x2F00..=0x2FDF
            | 0x2FF0..=0x2FFF
            | 0x3000..=0x303E
            | 0x3040..=0x309F
            | 0x30A0..=0x30FF
            | 0x3100..=0x312F
            | 0x3130..=0x318F
            | 0x3190..=0x31EF
            | 0x31F0..=0x32FF
            | 0x3300..=0x4DBF
            | 0x4E00..=0xA4CF
            | 0xA960..=0xA97F
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE19
            | 0xFE30..=0xFE6F
            | 0xFF01..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x16FE0..=0x16FFF
            | 0x17000..=0x187F7
            | 0x18800..=0x18CD5
            | 0x18D00..=0x18D08
            | 0x1AFF0..=0x1B2FF
            | 0x1F004
            | 0x1F0CF
            | 0x1F18E
            | 0x1F191..=0x1F19A
            | 0x1F200..=0x1F2FF
            | 0x1F300..=0x1F64F
            | 0x1F680..=0x1F6FF
            | 0x1F900..=0x1F9FF
            | 0x1FA70..=0x1FAFF
            | 0x20000..=0x3FFFD
    )
}

/// True if character is a CJK Unified Ideograph (`\u4e00-\u9fff`).
pub fn is_cjk_ideograph(ch: char) -> bool {
    ('\u{4E00}'..='\u{9FFF}').contains(&ch)
}

/// Exact decimal representation matching Python `decimal.Decimal` equality, ordering,
/// and canonical display string.
#[derive(Debug, Clone)]
pub struct ExactDecimal {
    /// Original Python `str(Decimal(raw))`-style display string.
    pub display: String,
    /// Canonical value for Eq/Ord/Hash: sign (-1, 0, 1), normalized digit string
    /// without leading/trailing zeros, and base-10 exponent of the least-significant digit.
    neg: bool,
    digits: String, // "" when zero
    exp: i32,
}

impl ExactDecimal {
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim().replace(',', "");
        if trimmed.is_empty() {
            return None;
        }
        let mut s = trimmed.as_str();
        let mut neg = false;
        if let Some(rest) = s.strip_prefix('-') {
            neg = true;
            s = rest;
        } else if let Some(rest) = s.strip_prefix('+') {
            s = rest;
        }
        let (mantissa, exp_part) = if let Some(pos) = s.find(['e', 'E']) {
            let e: i32 = s[pos + 1..].parse().ok()?;
            (&s[..pos], e)
        } else {
            (s, 0)
        };
        if mantissa.is_empty() {
            return None;
        }
        let (int_part, frac_part) = match mantissa.split_once('.') {
            Some((a, b)) => (a, b),
            None => (mantissa, ""),
        };
        if int_part.is_empty() && frac_part.is_empty() {
            return None;
        }
        if !int_part.bytes().all(|b| b.is_ascii_digit())
            || !frac_part.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let raw_exp = exp_part - (frac_part.len() as i32);
        let mut combined = String::with_capacity(int_part.len() + frac_part.len());
        combined.push_str(int_part);
        combined.push_str(frac_part);

        // Compute Python `str(Decimal(trimmed))` representation
        let display = format_python_decimal(neg, &combined, raw_exp);

        // Canonical value (strip leading and trailing zeros)
        let no_lead = combined.trim_start_matches('0');
        if no_lead.is_empty() {
            return Some(Self {
                display,
                neg: false,
                digits: String::new(),
                exp: 0,
            });
        }
        let trimmed_trail = no_lead.trim_end_matches('0');
        let trail_zeros = (no_lead.len() - trimmed_trail.len()) as i32;
        Some(Self {
            display,
            neg,
            digits: trimmed_trail.to_owned(),
            exp: raw_exp + trail_zeros,
        })
    }

    pub fn is_zero(&self) -> bool {
        self.digits.is_empty()
    }

    pub fn is_integral(&self) -> bool {
        self.is_zero() || self.exp >= 0
    }

    pub fn to_i64_if_integral(&self) -> Option<i64> {
        if !self.is_integral() {
            return None;
        }
        if self.is_zero() {
            return Some(0);
        }
        if self.exp > 18 || self.digits.len() + (self.exp as usize) > 19 {
            return None;
        }
        let mut full = self.digits.clone();
        for _ in 0..self.exp {
            full.push('0');
        }
        let mag: i64 = full.parse().ok()?;
        Some(if self.neg { -mag } else { mag })
    }
}

fn format_python_decimal(neg: bool, combined: &str, exp: i32) -> String {
    let digits = combined.trim_start_matches('0');
    let digits = if digits.is_empty() { "0" } else { digits };
    let sign = if neg { "-" } else { "" };
    let adj = exp + (digits.len() as i32) - 1;
    if exp <= 0 && adj >= -6 {
        if exp == 0 {
            return format!("{sign}{digits}");
        }
        let frac_len = (-exp) as usize;
        if digits.len() > frac_len {
            let split = digits.len() - frac_len;
            return format!("{sign}{}.{}", &digits[..split], &digits[split..]);
        }
        let zeros = "0".repeat(frac_len - digits.len());
        return format!("{sign}0.{zeros}{digits}");
    }
    // Scientific notation matching Python Decimal
    let mut out = String::new();
    out.push_str(sign);
    if digits.len() == 1 {
        out.push_str(digits);
    } else {
        out.push_str(&digits[..1]);
        out.push('.');
        out.push_str(&digits[1..]);
    }
    if adj >= 0 {
        out.push_str(&format!("E+{adj}"));
    } else {
        out.push_str(&format!("E{adj}"));
    }
    out
}

impl PartialEq for ExactDecimal {
    fn eq(&self, other: &Self) -> bool {
        self.neg == other.neg && self.digits == other.digits && self.exp == other.exp
    }
}

impl Eq for ExactDecimal {}

impl Hash for ExactDecimal {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.neg.hash(state);
        self.digits.hash(state);
        self.exp.hash(state);
    }
}

impl PartialOrd for ExactDecimal {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ExactDecimal {
    fn cmp(&self, other: &Self) -> Ordering {
        if self == other {
            return Ordering::Equal;
        }
        match (self.is_zero(), other.is_zero()) {
            (true, true) => return Ordering::Equal,
            (true, false) => {
                return if other.neg {
                    Ordering::Greater
                } else {
                    Ordering::Less
                }
            }
            (false, true) => {
                return if self.neg {
                    Ordering::Less
                } else {
                    Ordering::Greater
                }
            }
            (false, false) => {}
        }
        if self.neg != other.neg {
            return if self.neg {
                Ordering::Less
            } else {
                Ordering::Greater
            };
        }
        let mag_a_order = self.exp + (self.digits.len() as i32);
        let mag_b_order = other.exp + (other.digits.len() as i32);
        let mag_cmp = match mag_a_order.cmp(&mag_b_order) {
            Ordering::Equal => self.digits.cmp(&other.digits),
            ord => ord,
        };
        if self.neg {
            mag_cmp.reverse()
        } else {
            mag_cmp
        }
    }
}

/// Strip HTML5 tags matching Python `_TAG_RE = r'<(?:[A-Za-z]|/[A-Za-z]|[!?])[^>]*>'`.
pub fn replace_html_tags(text: &str, replacement: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'<' && is_html_tag_start(bytes, i) {
            if let Some(rel_end) = text[i + 1..].find('>') {
                out.push_str(replacement);
                i += rel_end + 2;
                continue;
            }
        }
        let ch = text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Find all HTML5 tags matching `<(?:[A-Za-z]|/[A-Za-z]|[!?])[^>]*>`.
pub fn find_html_tags(text: &str) -> Vec<&str> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'<' && is_html_tag_start(bytes, i) {
            if let Some(rel_end) = text[i + 1..].find('>') {
                out.push(&text[i..i + rel_end + 2]);
                i += rel_end + 2;
                continue;
            }
        }
        let ch = text[i..].chars().next().unwrap();
        i += ch.len_utf8();
    }
    out
}

fn is_html_tag_start(bytes: &[u8], i: usize) -> bool {
    if i + 1 >= bytes.len() {
        return false;
    }
    let b1 = bytes[i + 1];
    if b1.is_ascii_alphabetic() || b1 == b'!' || b1 == b'?' {
        return true;
    }
    b1 == b'/' && i + 2 < bytes.len() && bytes[i + 2].is_ascii_alphabetic()
}

/// Sort JSON object keys recursively (matching Python `json.dumps(..., sort_keys=True)`).
pub fn sort_json_value(val: &Value) -> Value {
    match val {
        Value::Object(map) => {
            let mut sorted: BTreeMap<String, Value> = BTreeMap::new();
            for (k, v) in map {
                sorted.insert(k.clone(), sort_json_value(v));
            }
            let mut out = Map::new();
            for (k, v) in sorted {
                out.insert(k, v);
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(sort_json_value).collect()),
        other => other.clone(),
    }
}

/// Build standard health/version JSON payload.
pub fn crate_version_payload() -> Value {
    json!({
        "crate": "tofu-media-studio",
        "version": crate::VERSION,
        "pure_rust": true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_exact_decimal_eq_and_display() {
        let a = ExactDecimal::parse("1.50").unwrap();
        let b = ExactDecimal::parse("1.5").unwrap();
        assert_eq!(a, b);
        assert_eq!(a.display, "1.50");
        assert_eq!(b.display, "1.5");

        let c = ExactDecimal::parse(".5").unwrap();
        let d = ExactDecimal::parse("0.5").unwrap();
        assert_eq!(c, d);
        assert_eq!(c.display, "0.5");

        let e = ExactDecimal::parse("17,303").unwrap();
        assert_eq!(e.display, "17303");
        assert_eq!(e.to_i64_if_integral(), Some(17303));
    }

    #[test]
    fn test_html_escape_and_unescape() {
        assert_eq!(
            html_escape("<a>\"b\"'c'&", true),
            "&lt;a&gt;&quot;b&quot;&#x27;c&#x27;&amp;"
        );
        assert_eq!(
            html_unescape("&lt;ctx&gt; &amp; &#65; &#x42;"),
            "<ctx> & A B"
        );
    }
}
