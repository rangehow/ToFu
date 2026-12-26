//! Lossless exact JSON parser & serializer preserving raw numeric tokens.
//!
//! Mirrors `packages/tofu-core-rs/src/tools_catalog` plus canonical sorted/ASCII
//! JSON rendering (`ensure_ascii=True, sort_keys=True, separators=(',', ':')`
//! and `ensure_ascii=False, sort_keys=True, separators=(',', ':')`).
//!
//! - Numbers retain their exact RFC 8259 lexical token (`1e10`, `-0.0`,
//!   100-digit integers, etc.) without float rounding or `i64` overflow.
//! - Duplicate object keys and non-finite constants (`NaN`, `Infinity`) are
//!   rejected fail-closed.
//! - Recursion depth is explicitly bounded to match Python's recursion guard.

use std::collections::HashSet;

use serde_json::{Map, Value};

const MAX_PARSE_DEPTH: usize = 512;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExactJson {
    Null,
    Bool(bool),
    Number(String),
    String(String),
    Array(Vec<ExactJson>),
    Object(Vec<(String, ExactJson)>),
}

impl ExactJson {
    pub fn as_object(&self) -> Option<&[(String, ExactJson)]> {
        match self {
            ExactJson::Object(entries) => Some(entries),
            _ => None,
        }
    }

    pub fn as_object_mut(&mut self) -> Option<&mut Vec<(String, ExactJson)>> {
        match self {
            ExactJson::Object(entries) => Some(entries),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[ExactJson]> {
        match self {
            ExactJson::Array(items) => Some(items),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            ExactJson::String(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            ExactJson::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn as_number_token(&self) -> Option<&str> {
        match self {
            ExactJson::Number(n) => Some(n),
            _ => None,
        }
    }

    pub fn is_nonneg_int_token(&self) -> bool {
        match self {
            ExactJson::Number(s) => !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()),
            _ => false,
        }
    }

    pub fn get(&self, key: &str) -> Option<&ExactJson> {
        self.as_object()?
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v)
    }

    pub fn contains_key(&self, key: &str) -> bool {
        self.get(key).is_some()
    }

    pub fn dump_compact(&self) -> String {
        let mut out = String::new();
        self.write_compact(&mut out, false);
        out
    }

    pub fn dump_compact_ascii(&self) -> String {
        let mut out = String::new();
        self.write_compact(&mut out, true);
        out
    }

    fn write_compact(&self, out: &mut String, ensure_ascii: bool) {
        match self {
            ExactJson::Null => out.push_str("null"),
            ExactJson::Bool(true) => out.push_str("true"),
            ExactJson::Bool(false) => out.push_str("false"),
            ExactJson::Number(tok) => out.push_str(tok),
            ExactJson::String(s) => write_python_json_string(out, s, ensure_ascii),
            ExactJson::Array(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    item.write_compact(out, ensure_ascii);
                }
                out.push(']');
            }
            ExactJson::Object(entries) => {
                out.push('{');
                for (i, (k, v)) in entries.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write_python_json_string(out, k, ensure_ascii);
                    out.push(':');
                    v.write_compact(out, ensure_ascii);
                }
                out.push('}');
            }
        }
    }

    /// Convert to `serde_json::Value` (lossy only for out-of-range numbers, which become strings/f64).
    pub fn to_serde_value(&self) -> Value {
        match self {
            ExactJson::Null => Value::Null,
            ExactJson::Bool(b) => Value::Bool(*b),
            ExactJson::Number(tok) => {
                if let Ok(n) = serde_json::from_str::<serde_json::Number>(tok) {
                    Value::Number(n)
                } else {
                    Value::String(tok.clone())
                }
            }
            ExactJson::String(s) => Value::String(s.clone()),
            ExactJson::Array(items) => {
                Value::Array(items.iter().map(ExactJson::to_serde_value).collect())
            }
            ExactJson::Object(entries) => {
                let mut m = Map::new();
                for (k, v) in entries {
                    m.insert(k.clone(), v.to_serde_value());
                }
                Value::Object(m)
            }
        }
    }

    pub fn from_serde_value(val: &Value) -> Self {
        match val {
            Value::Null => ExactJson::Null,
            Value::Bool(b) => ExactJson::Bool(*b),
            Value::Number(n) => ExactJson::Number(n.to_string()),
            Value::String(s) => ExactJson::String(s.clone()),
            Value::Array(items) => {
                ExactJson::Array(items.iter().map(ExactJson::from_serde_value).collect())
            }
            Value::Object(map) => ExactJson::Object(
                map.iter()
                    .map(|(k, v)| (k.clone(), ExactJson::from_serde_value(v)))
                    .collect(),
            ),
        }
    }
}

/// Write a JSON string with exact Python `json.dumps` escaping parity.
pub fn write_python_json_string(out: &mut String, s: &str, ensure_ascii: bool) {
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
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c if ensure_ascii && (c as u32) >= 0x80 => {
                use std::fmt::Write as _;
                let code = c as u32;
                if code <= 0xFFFF {
                    let _ = write!(out, "\\u{:04x}", code);
                } else {
                    let adj = code - 0x10000;
                    let high = 0xD800 + ((adj >> 10) & 0x3FF);
                    let low = 0xDC00 + (adj & 0x3FF);
                    let _ = write!(out, "\\u{:04x}\\u{:04x}", high, low);
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Serialize a `serde_json::Value` matching Python's
/// `json.dumps(val, ensure_ascii=..., sort_keys=..., separators=(',', ':'))`.
pub fn dump_python_json(value: &Value, ensure_ascii: bool, sort_keys: bool) -> String {
    let mut out = String::new();
    write_serde_python_json(&mut out, value, ensure_ascii, sort_keys);
    out
}

fn write_serde_python_json(out: &mut String, value: &Value, ensure_ascii: bool, sort_keys: bool) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => write_python_json_string(out, s, ensure_ascii),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_serde_python_json(out, item, ensure_ascii, sort_keys);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            if sort_keys {
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                for (i, key) in keys.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write_python_json_string(out, key, ensure_ascii);
                    out.push(':');
                    write_serde_python_json(out, &map[*key], ensure_ascii, sort_keys);
                }
            } else {
                for (i, (key, val)) in map.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write_python_json_string(out, key, ensure_ascii);
                    out.push(':');
                    write_serde_python_json(out, val, ensure_ascii, sort_keys);
                }
            }
            out.push('}');
        }
    }
}

struct Parser<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            pos: 0,
        }
    }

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

    fn parse_value(&mut self, depth: usize) -> Result<ExactJson, String> {
        if depth > MAX_PARSE_DEPTH {
            return Err("maximum JSON recursion depth exceeded".into());
        }
        self.skip_ws();
        let Some(b) = self.peek() else {
            return Err("unexpected end of JSON input".into());
        };
        match b {
            b'{' => self.parse_object(depth + 1),
            b'[' => self.parse_array(depth + 1),
            b'"' => self.parse_string().map(ExactJson::String),
            b't' => self.parse_literal(b"true", ExactJson::Bool(true)),
            b'f' => self.parse_literal(b"false", ExactJson::Bool(false)),
            b'n' => self.parse_literal(b"null", ExactJson::Null),
            b'-' | b'0'..=b'9' => self.parse_number().map(ExactJson::Number),
            b'N' | b'I' => Err("non-JSON numeric constant".into()),
            _ => Err(format!(
                "unexpected byte 0x{b:02x} at position {}",
                self.pos
            )),
        }
    }

    fn parse_literal(&mut self, expected: &[u8], out: ExactJson) -> Result<ExactJson, String> {
        if self.bytes.get(self.pos..self.pos + expected.len()) == Some(expected) {
            self.pos += expected.len();
            Ok(out)
        } else {
            Err(format!("invalid literal at position {}", self.pos))
        }
    }

    fn parse_object(&mut self, depth: usize) -> Result<ExactJson, String> {
        self.pos += 1; // '{'
        self.skip_ws();
        let mut entries: Vec<(String, ExactJson)> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(ExactJson::Object(entries));
        }
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return Err(format!("expected string key at position {}", self.pos));
            }
            let key = self.parse_string()?;
            if !seen.insert(key.clone()) {
                return Err("duplicate JSON key".into());
            }
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(format!("expected ':' at position {}", self.pos));
            }
            self.pos += 1;
            let value = self.parse_value(depth)?;
            entries.push((key, value));
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(ExactJson::Object(entries));
                }
                _ => return Err(format!("expected ',' or '}}' at position {}", self.pos)),
            }
        }
    }

    fn parse_array(&mut self, depth: usize) -> Result<ExactJson, String> {
        self.pos += 1; // '['
        self.skip_ws();
        let mut items = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(ExactJson::Array(items));
        }
        loop {
            let item = self.parse_value(depth)?;
            items.push(item);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b']') => {
                    self.pos += 1;
                    return Ok(ExactJson::Array(items));
                }
                _ => return Err(format!("expected ',' or ']' at position {}", self.pos)),
            }
        }
    }

    fn parse_hex4(&mut self) -> Result<u16, String> {
        let Some(hex_bytes) = self.bytes.get(self.pos..self.pos.saturating_add(4)) else {
            return Err("incomplete \\u escape".into());
        };
        if !hex_bytes.iter().all(u8::is_ascii_hexdigit) {
            return Err(format!("invalid \\u escape at position {}", self.pos));
        }
        let mut val = 0u16;
        for &b in hex_bytes {
            let digit = match b {
                b'0'..=b'9' => (b - b'0') as u16,
                b'a'..=b'f' => (b - b'a' + 10) as u16,
                b'A'..=b'F' => (b - b'A' + 10) as u16,
                _ => return Err(format!("invalid \\u escape at position {}", self.pos)),
            };
            val = (val << 4) | digit;
        }
        self.pos += 4;
        Ok(val)
    }

    fn parse_string(&mut self) -> Result<String, String> {
        self.pos += 1; // opening '"'
        let mut out = String::new();
        let mut chunk_start = self.pos;
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b'"' {
                out.push_str(&self.src[chunk_start..self.pos]);
                self.pos += 1;
                return Ok(out);
            }
            if b == b'\\' {
                out.push_str(&self.src[chunk_start..self.pos]);
                self.pos += 1;
                let Some(esc) = self.peek() else {
                    return Err("unterminated escape sequence".into());
                };
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\x08'),
                    b'f' => out.push('\x0c'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let code = self.parse_hex4()?;
                        if (0xD800..=0xDBFF).contains(&code) {
                            // Must be followed by low surrogate \uXXXX
                            if self.bytes.get(self.pos..self.pos + 2) != Some(b"\\u") {
                                return Err("unpaired high surrogate in JSON string".into());
                            }
                            self.pos += 2;
                            let low = self.parse_hex4()?;
                            if !(0xDC00..=0xDFFF).contains(&low) {
                                return Err("invalid low surrogate in JSON string".into());
                            }
                            let combined =
                                0x10000 + (((code as u32 - 0xD800) << 10) | (low as u32 - 0xDC00));
                            let ch = char::from_u32(combined)
                                .ok_or_else(|| "invalid unicode scalar".to_string())?;
                            out.push(ch);
                        } else if (0xDC00..=0xDFFF).contains(&code) {
                            return Err("unpaired low surrogate in JSON string".into());
                        } else {
                            let ch = char::from_u32(code as u32)
                                .ok_or_else(|| "invalid unicode scalar".to_string())?;
                            out.push(ch);
                        }
                    }
                    _ => return Err(format!("invalid escape \\{}", esc as char)),
                }
                chunk_start = self.pos;
            } else if b < 0x20 {
                return Err(format!(
                    "unescaped control character 0x{b:02x} at position {}",
                    self.pos
                ));
            } else {
                self.pos += 1;
            }
        }
        Err("unterminated JSON string".into())
    }

    fn parse_number(&mut self) -> Result<String, String> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
            if self.bytes.get(self.pos..self.pos + 8) == Some(b"Infinity") {
                return Err("non-JSON numeric constant".into());
            }
        }
        match self.peek() {
            Some(b'0') => {
                self.pos += 1;
                if matches!(self.peek(), Some(b'0'..=b'9')) {
                    return Err("leading zeros not allowed in JSON number".into());
                }
            }
            Some(b'1'..=b'9') => {
                self.pos += 1;
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return Err(format!("invalid JSON number at position {start}")),
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(format!(
                    "invalid fractional number at position {}",
                    self.pos
                ));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(format!("invalid exponent at position {}", self.pos));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        Ok(self.src[start..self.pos].to_string())
    }
}

/// Parse strict RFC 8259 JSON preserving exact numeric tokens and rejecting duplicate keys.
pub fn parse_exact_json(text: &str) -> Result<ExactJson, String> {
    let mut parser = Parser::new(text);
    let value = parser.parse_value(0)?;
    parser.skip_ws();
    if parser.pos != parser.bytes.len() {
        return Err(format!("trailing characters at position {}", parser.pos));
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_exotic_numbers_and_rejects_duplicates() {
        let raw = r#"{"a":123456789012345678901234567890,"b":-0.0,"c":1e+20}"#;
        let parsed = parse_exact_json(raw).unwrap();
        assert_eq!(parsed.dump_compact(), raw);
        let dup_err = parse_exact_json(r#"{"a":1,"a":2}"#).unwrap_err();
        assert!(
            dup_err.contains("duplicate"),
            "expected duplicate key error, got: {dup_err}"
        );
        let nan_err = parse_exact_json(r#"{"a":NaN}"#).unwrap_err();
        assert!(
            !nan_err.is_empty(),
            "expected non-empty NaN rejection error"
        );
        let inf_err = parse_exact_json(r#"{"a":-Infinity}"#).unwrap_err();
        assert!(
            !inf_err.is_empty(),
            "expected non-empty -Infinity rejection error"
        );
    }

    #[test]
    fn python_json_string_ascii_surrogate_pair() {
        let mut out = String::new();
        write_python_json_string(&mut out, "hi 😀 中", true);
        assert_eq!(out, r#""hi \ud83d\ude00 \u4e2d""#);
    }

    #[test]
    fn rejects_multibyte_utf8_in_unicode_escape_without_panicking() {
        for raw in [
            "\"\\u000é\"",
            "\"\\ué000\"",
            "\"\\u00😀\"",
            "\"\\uD83D\\uDE0é\"",
        ] {
            let err = parse_exact_json(raw).unwrap_err();
            assert!(
                err.contains("invalid \\u escape"),
                "expected invalid \\u escape error for {raw:?}, got: {err}"
            );
        }
        let short_err = parse_exact_json("\"\\u00\"").unwrap_err();
        assert!(
            short_err.contains("incomplete \\u escape"),
            "expected incomplete \\u escape error, got: {short_err}"
        );
        let valid = parse_exact_json(r#""\u0041\u00e9\uD83D\uDE00""#).unwrap();
        assert_eq!(valid, ExactJson::String("Aé😀".into()));
    }
}
