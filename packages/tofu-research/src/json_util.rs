//! Canonical JSON serialization, SHA-256 digests, Python-compatible formatting,
//! 256-bit modular arithmetic, and strict duplicate-key JSON decoding.

use crate::error::{ResearchError, ResearchResult};
use serde_json::{Map, Number, Value};
use sha2::{Digest, Sha256};

/// Compute lowercase hex SHA-256 of raw bytes.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

/// Recursively sort all JSON object keys (UTF-8 / Unicode codepoint order).
pub fn sort_json_value(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by(|a, b| a.0.cmp(b.0));
            let mut out = Map::with_capacity(entries.len());
            for (k, v) in entries {
                out.insert(k.clone(), sort_json_value(v));
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(sort_json_value).collect()),
        other => other.clone(),
    }
}

/// Format a finite f64 matching Python's `json.dumps` / `repr(float)` rules.
pub fn format_python_float(v: f64) -> String {
    if v == 0.0 {
        return if v.is_sign_negative() {
            "-0.0".to_string()
        } else {
            "0.0".to_string()
        };
    }
    let abs = v.abs();
    // Python uses fixed notation for 1e-4 <= |x| < 1e16, scientific notation otherwise.
    let s = serde_json::to_string(&v).unwrap_or_else(|_| format!("{v}"));
    // Normalize scientific notation exponent format: Rust writes `1e-5` / `1e20`,
    // Python writes `1e-05` / `1e+20`.
    if let Some(pos) = s.find(['e', 'E']) {
        let (mantissa, exp_part) = s.split_at(pos);
        let exp_str = &exp_part[1..];
        let (sign, digits) = if let Some(rest) = exp_str.strip_prefix('-') {
            ('-', rest)
        } else if let Some(rest) = exp_str.strip_prefix('+') {
            ('+', rest)
        } else {
            ('+', exp_str)
        };
        let exp_num: i32 = digits.parse().unwrap_or(0);
        let signed_exp = if sign == '-' { -exp_num } else { exp_num };
        // If Python would use fixed notation (1e-4 <= |v| < 1e16), expand it.
        if (1e-4..1e16).contains(&abs) {
            return expand_sci_to_fixed(mantissa, signed_exp);
        }
        let clean_mantissa = mantissa.strip_suffix(".0").unwrap_or(mantissa);
        return format!("{clean_mantissa}e{sign}{exp_num:02}");
    }
    // Check if serde_json printed fixed notation where Python prints scientific (|v| >= 1e16 or < 1e-4).
    if !(1e-4..1e16).contains(&abs) {
        let sci = format!("{v:e}");
        if let Some(pos) = sci.find('e') {
            let (m, e) = sci.split_at(pos);
            let exp_str = &e[1..];
            let (sign, digits) = if let Some(rest) = exp_str.strip_prefix('-') {
                ('-', rest)
            } else {
                ('+', exp_str)
            };
            let exp_num: i32 = digits.parse().unwrap_or(0);
            return format!("{m}e{sign}{exp_num:02}");
        }
    }
    if !s.contains('.') {
        format!("{s}.0")
    } else {
        s
    }
}

fn expand_sci_to_fixed(mantissa: &str, exp: i32) -> String {
    let (neg, unsigned) = if let Some(rest) = mantissa.strip_prefix('-') {
        (true, rest)
    } else {
        (false, mantissa)
    };
    let (int_part, frac_part) = match unsigned.find('.') {
        Some(idx) => (&unsigned[..idx], &unsigned[idx + 1..]),
        None => (unsigned, ""),
    };
    let digits = format!("{int_part}{frac_part}");
    let decimal_pos = (int_part.len() as i32) + exp;
    let body = if decimal_pos <= 0 {
        let zeros = "0".repeat((-decimal_pos) as usize);
        let trimmed = digits.trim_end_matches('0');
        if trimmed.is_empty() {
            "0.0".to_string()
        } else {
            format!("0.{zeros}{trimmed}")
        }
    } else if (decimal_pos as usize) >= digits.len() {
        let zeros = "0".repeat((decimal_pos as usize) - digits.len());
        format!("{digits}{zeros}.0")
    } else {
        let split = decimal_pos as usize;
        let left = &digits[..split];
        let right = digits[split..].trim_end_matches('0');
        if right.is_empty() {
            format!("{left}.0")
        } else {
            format!("{left}.{right}")
        }
    };
    if neg {
        format!("-{body}")
    } else {
        body
    }
}

/// Encode JSON string matching Python `json.dumps(s, ensure_ascii=False)`.
fn write_json_str(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn write_canonical_value(
    out: &mut String,
    value: &Value,
    sort_keys: bool,
    item_sep: &str,
    kv_sep: &str,
) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                out.push_str(&i.to_string());
            } else if let Some(u) = n.as_u64() {
                out.push_str(&u.to_string());
            } else if let Some(f) = n.as_f64() {
                out.push_str(&format_python_float(f));
            } else {
                out.push_str(&n.to_string());
            }
        }
        Value::String(s) => write_json_str(out, s),
        Value::Array(arr) => {
            out.push('[');
            for (i, item) in arr.iter().enumerate() {
                if i > 0 {
                    out.push_str(item_sep);
                }
                write_canonical_value(out, item, sort_keys, item_sep, kv_sep);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            if sort_keys {
                entries.sort_by(|a, b| a.0.cmp(b.0));
            }
            for (i, (k, v)) in entries.into_iter().enumerate() {
                if i > 0 {
                    out.push_str(item_sep);
                }
                write_json_str(out, k);
                out.push_str(kv_sep);
                write_canonical_value(out, v, sort_keys, item_sep, kv_sep);
            }
            out.push('}');
        }
    }
}

/// Exact equivalent of Python `json.dumps(val, ensure_ascii=False, sort_keys=True, separators=(',', ':'))`.
pub fn canonical_json_sorted(value: &Value) -> String {
    let mut out = String::new();
    write_canonical_value(&mut out, value, true, ",", ":");
    out
}

/// Exact equivalent of Python `json.dumps(val, ensure_ascii=False, separators=(',', ':'))`.
pub fn canonical_json_unsorted(value: &Value) -> String {
    let mut out = String::new();
    write_canonical_value(&mut out, value, false, ",", ":");
    out
}

/// Exact equivalent of Python `json.dumps(val, ensure_ascii=False)` (default separators `(", ", ": ")`).
pub fn python_json_dumps_default(value: &Value) -> String {
    let mut out = String::new();
    write_canonical_value(&mut out, value, false, ", ", ": ");
    out
}

/// Exact equivalent of Python `json.dumps(val, ensure_ascii=False, sort_keys=True)`
/// (default separators `(", ", ": ")`).
pub fn python_json_dumps_sorted(value: &Value) -> String {
    let mut out = String::new();
    write_canonical_value(&mut out, value, true, ", ", ": ");
    out
}

/// Exact equivalent of Python `json.dumps(val, sort_keys=True)` (ASCII-escaped, default separators).
pub fn python_json_dumps_ascii_sorted(value: &Value) -> String {
    let mut raw = String::new();
    write_canonical_value(&mut raw, value, true, ", ", ": ");
    // Escape non-ASCII chars as \uXXXX (with surrogate pairs for > 0xFFFF) matching ensure_ascii=True.
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if (ch as u32) < 0x80 {
            out.push(ch);
        } else {
            use std::fmt::Write;
            let code = ch as u32;
            if code <= 0xFFFF {
                let _ = write!(out, "\\u{code:04x}");
            } else {
                let adjusted = code - 0x10000;
                let high = 0xD800 + (adjusted >> 10);
                let low = 0xDC00 + (adjusted & 0x3FF);
                let _ = write!(out, "\\u{high:04x}\\u{low:04x}");
            }
        }
    }
    out
}

/// SHA-256 hex digest of `canonical_json_sorted(value)`.
pub fn canonical_digest(value: &Value) -> String {
    sha256_hex(canonical_json_sorted(value).as_bytes())
}

/// Add two 64-char lowercase hex 256-bit integers modulo 2^256, returning 64-char lowercase hex.
pub fn add_hex256_mod(a: &str, b: &str) -> ResearchResult<String> {
    let ba = parse_hex256(a)?;
    let bb = parse_hex256(b)?;
    let mut out = [0u8; 32];
    let mut carry: u16 = 0;
    for i in (0..32).rev() {
        let sum = (ba[i] as u16) + (bb[i] as u16) + carry;
        out[i] = (sum & 0xFF) as u8;
        carry = sum >> 8;
    }
    Ok(hex::encode(out))
}

fn parse_hex256(s: &str) -> ResearchResult<[u8; 32]> {
    if s.len() != 64 {
        return Err(ResearchError::value_error("expected 64-char hex digest"));
    }
    let bytes = hex::decode(s).map_err(|_| ResearchError::value_error("invalid hex digest"))?;
    let mut arr = [0u8; 32];
    arr.copy_from_slice(&bytes);
    Ok(arr)
}

/// Python-style `repr(str)` for exact error-message compatibility.
pub fn py_repr_str(s: &str) -> String {
    let has_single = s.contains('\'');
    let has_double = s.contains('"');
    let quote = if has_single && !has_double { '"' } else { '\'' };
    let mut out = String::with_capacity(s.len() + 2);
    out.push(quote);
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                use std::fmt::Write;
                let _ = write!(out, "\\x{:02x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// Python-style `repr(list[str])` e.g. `['a', 'b']`.
pub fn py_repr_str_list(items: &[String]) -> String {
    let inner: Vec<String> = items.iter().map(|s| py_repr_str(s)).collect();
    format!("[{}]", inner.join(", "))
}

/// Python-style `repr(Value)` for error messages (strings, ints, bools, None, lists).
pub fn py_repr_value(v: &Value) -> String {
    match v {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i.to_string()
            } else if let Some(u) = n.as_u64() {
                u.to_string()
            } else if let Some(f) = n.as_f64() {
                format_python_float(f)
            } else {
                n.to_string()
            }
        }
        Value::String(s) => py_repr_str(s),
        Value::Array(arr) => {
            let parts: Vec<String> = arr.iter().map(py_repr_value).collect();
            format!("[{}]", parts.join(", "))
        }
        Value::Object(map) => {
            let parts: Vec<String> = map
                .iter()
                .map(|(k, val)| format!("{}: {}", py_repr_str(k), py_repr_value(val)))
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
    }
}

/// Check if a JSON Value is a finite number (int or float, never bool).
pub fn is_finite_number(v: &Value) -> bool {
    match v {
        Value::Number(n) => {
            if n.is_i64() || n.is_u64() {
                true
            } else {
                n.as_f64().map(f64::is_finite).unwrap_or(false)
            }
        }
        _ => false,
    }
}

/// Return exact integer value only if the JSON number is an integer (not float or bool).
pub fn as_exact_i64(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => {
            if n.is_i64() {
                n.as_i64()
            } else if let Some(u) = n.as_u64() {
                i64::try_from(u).ok()
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Check if a string is exact lowercase 64-char hex.
pub fn is_hex64(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Check if a string is exact lowercase 32-char hex.
pub fn is_hex32(s: &str) -> bool {
    s.len() == 32
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Truncate a string to at most `max_chars` Unicode scalar values (matching Python `s[:max_chars]`).
pub fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

/// Strict JSON parser that rejects duplicate object keys and enforces nesting limit,
/// matching Python's `decode_observation_json` and `compute_backends._decode_result`.
#[derive(Debug, Clone, Copy)]
pub struct StrictJsonOptions {
    pub reject_duplicate_keys: bool,
    pub reject_nonfinite: bool,
    pub max_depth: usize,
    pub dup_key_error: &'static str,
    pub nonfinite_error: &'static str,
    pub depth_error: &'static str,
}

impl Default for StrictJsonOptions {
    fn default() -> Self {
        Self {
            reject_duplicate_keys: true,
            reject_nonfinite: false,
            max_depth: 500,
            dup_key_error: "duplicate scientific JSON key",
            nonfinite_error: "Nonfinite result JSON value",
            depth_error: "scientific JSON exceeds decoder nesting capacity",
        }
    }
}

pub fn decode_strict_json(text: &str, opts: StrictJsonOptions) -> ResearchResult<Value> {
    let mut parser = StrictJsonParser {
        bytes: text.as_bytes(),
        text,
        pos: 0,
        opts,
    };
    parser.skip_ws();
    let val = parser.parse_value(0)?;
    parser.skip_ws();
    if parser.pos != parser.bytes.len() {
        return Err(ResearchError::value_error("Extra data after JSON value"));
    }
    Ok(val)
}

struct StrictJsonParser<'a> {
    bytes: &'a [u8],
    text: &'a str,
    pos: usize,
    opts: StrictJsonOptions,
}

impl<'a> StrictJsonParser<'a> {
    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b' ' | b'\t' | b'\n' | b'\r' => self.pos += 1,
                _ => break,
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn parse_value(&mut self, depth: usize) -> ResearchResult<Value> {
        if depth > self.opts.max_depth {
            return Err(ResearchError::value_error(self.opts.depth_error));
        }
        self.skip_ws();
        let b = self
            .peek()
            .ok_or_else(|| ResearchError::value_error("Expecting value"))?;
        match b {
            b'{' => self.parse_object(depth + 1),
            b'[' => self.parse_array(depth + 1),
            b'"' => self.parse_string().map(Value::String),
            b't' => self.parse_literal(b"true", Value::Bool(true)),
            b'f' => self.parse_literal(b"false", Value::Bool(false)),
            b'n' => self.parse_literal(b"null", Value::Null),
            b'N' => {
                if self.bytes[self.pos..].starts_with(b"NaN") {
                    self.pos += 3;
                    if self.opts.reject_nonfinite {
                        return Err(ResearchError::value_error(self.opts.nonfinite_error));
                    }
                    // Preserve Python json.loads behavior when nonfinite is not rejected:
                    // encode marker or reject cleanly. Note JSON has no NaN Value; callers
                    // checking finite reject it, so store null-marker or fail if needed.
                    return Err(ResearchError::value_error(self.opts.nonfinite_error));
                }
                Err(ResearchError::value_error("Expecting value"))
            }
            b'I' => {
                if self.bytes[self.pos..].starts_with(b"Infinity") {
                    self.pos += 8;
                    return Err(ResearchError::value_error(self.opts.nonfinite_error));
                }
                Err(ResearchError::value_error("Expecting value"))
            }
            b'-' | b'0'..=b'9' => self.parse_number(),
            _ => Err(ResearchError::value_error("Expecting value")),
        }
    }

    fn parse_literal(&mut self, lit: &[u8], val: Value) -> ResearchResult<Value> {
        if self.bytes[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            Ok(val)
        } else {
            Err(ResearchError::value_error("Invalid JSON literal"))
        }
    }

    fn parse_object(&mut self, depth: usize) -> ResearchResult<Value> {
        if depth > self.opts.max_depth {
            return Err(ResearchError::value_error(self.opts.depth_error));
        }
        self.pos += 1; // '{'
        self.skip_ws();
        let mut map = Map::new();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(Value::Object(map));
        }
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return Err(ResearchError::value_error(
                    "Expecting property name enclosed in double quotes",
                ));
            }
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(ResearchError::value_error("Expecting ':' delimiter"));
            }
            self.pos += 1;
            let val = self.parse_value(depth)?;
            if self.opts.reject_duplicate_keys && map.contains_key(&key) {
                return Err(ResearchError::value_error(self.opts.dup_key_error));
            }
            map.insert(key, val);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(Value::Object(map));
                }
                _ => return Err(ResearchError::value_error("Expecting ',' delimiter")),
            }
        }
    }

    fn parse_array(&mut self, depth: usize) -> ResearchResult<Value> {
        if depth > self.opts.max_depth {
            return Err(ResearchError::value_error(self.opts.depth_error));
        }
        self.pos += 1; // '['
        self.skip_ws();
        let mut arr = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(Value::Array(arr));
        }
        loop {
            let val = self.parse_value(depth)?;
            arr.push(val);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b']') => {
                    self.pos += 1;
                    return Ok(Value::Array(arr));
                }
                _ => return Err(ResearchError::value_error("Expecting ',' delimiter")),
            }
        }
    }

    fn parse_string(&mut self) -> ResearchResult<String> {
        let start = self.pos;
        self.pos += 1; // opening '"'
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b'"' {
                self.pos += 1;
                let slice = &self.text[start..self.pos];
                return serde_json::from_str::<String>(slice)
                    .map_err(|e| ResearchError::value_error(format!("Invalid JSON string: {e}")));
            } else if b == b'\\' {
                self.pos += 2;
            } else if b < 0x20 {
                return Err(ResearchError::value_error(
                    "Invalid control character in JSON string",
                ));
            } else {
                self.pos += 1;
            }
        }
        Err(ResearchError::value_error("Unterminated string"))
    }

    fn parse_number(&mut self) -> ResearchResult<Value> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
            if self.bytes[self.pos..].starts_with(b"Infinity") {
                self.pos += 8;
                return Err(ResearchError::value_error(self.opts.nonfinite_error));
            }
        }
        match self.peek() {
            Some(b'0') => self.pos += 1,
            Some(b'1'..=b'9') => {
                self.pos += 1;
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return Err(ResearchError::value_error("Invalid JSON number")),
        }
        let mut is_float = false;
        if self.peek() == Some(b'.') {
            is_float = true;
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(ResearchError::value_error("Invalid JSON fraction"));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            is_float = true;
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(ResearchError::value_error("Invalid JSON exponent"));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        let slice = &self.text[start..self.pos];
        if !is_float {
            if let Ok(i) = slice.parse::<i64>() {
                return Ok(Value::Number(Number::from(i)));
            }
            if let Ok(u) = slice.parse::<u64>() {
                return Ok(Value::Number(Number::from(u)));
            }
        }
        let f: f64 = slice
            .parse()
            .map_err(|_| ResearchError::value_error("Invalid JSON float"))?;
        if !f.is_finite() {
            return Err(ResearchError::value_error(self.opts.nonfinite_error));
        }
        let num = Number::from_f64(f)
            .ok_or_else(|| ResearchError::value_error(self.opts.nonfinite_error))?;
        Ok(Value::Number(num))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_canonical_json_sorted() {
        let v = json!({"b": 1, "a": 0.0, "c": [true, null, "hello"]});
        assert_eq!(
            canonical_json_sorted(&v),
            r#"{"a":0.0,"b":1,"c":[true,null,"hello"]}"#
        );
    }

    #[test]
    fn test_add_hex256_mod() {
        let max = "f".repeat(64);
        let one = format!("{}1", "0".repeat(63));
        assert_eq!(add_hex256_mod(&max, &one).unwrap(), "0".repeat(64));
    }

    #[test]
    fn test_decode_strict_duplicate_key() {
        let err = decode_strict_json(r#"{"a":1,"a":2}"#, StrictJsonOptions::default()).unwrap_err();
        assert_eq!(err.message, "duplicate scientific JSON key");
    }

    #[test]
    fn test_py_repr_str() {
        assert_eq!(py_repr_str("hello"), "'hello'");
        assert_eq!(py_repr_str("it's"), "\"it's\"");
        assert_eq!(py_repr_str("it's \"ok\""), "'it\\'s \"ok\"'");
    }
}
