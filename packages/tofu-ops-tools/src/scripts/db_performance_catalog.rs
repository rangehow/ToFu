#![forbid(unsafe_code)]
//! Pure-Rust offline database performance catalog: strict JSON parser, schema validator,
//! canonical serializer, evidence normalizer, comparator, rich/Markdown/SVG renderers,
//! and bounded run selection.

use crate::error::{RpcError, RpcResult};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use indexmap::IndexMap;
use serde_json::{json, Map, Number, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, BinaryHeap, HashMap, HashSet};
use std::fs;
use std::path::Path;

pub const FORMAT: &str = "db-performance-catalog/v1";
const MAX_JSON_DEPTH: usize = 512;

fn catalog_error(msg: impl Into<String>) -> RpcError {
    RpcError::custom("CatalogError", msg)
}

pub fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hex::encode(hasher.finalize())
}

fn is_truthy(val: &Value) -> bool {
    match val {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_i64().map_or_else(
            || {
                n.as_u64()
                    .map_or_else(|| n.as_f64().is_some_and(|f| f != 0.0), |u| u != 0)
            },
            |i| i != 0,
        ),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

fn strict_i128(val: &Value) -> Option<i128> {
    match val {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(i128::from(i))
            } else {
                n.as_u64().map(i128::from)
            }
        }
        _ => None,
    }
}

fn finite_f64(val: &Value) -> Option<f64> {
    match val {
        Value::Number(n) => n.as_f64().filter(|f| f.is_finite()),
        _ => None,
    }
}

pub fn validate_name(value: &str) -> RpcResult<String> {
    let bytes = value.as_bytes();
    let valid = !bytes.is_empty()
        && bytes.len() <= 128
        && bytes[0].is_ascii_alphanumeric()
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'));
    if !valid {
        return Err(catalog_error(format!("unsafe name: {value}")));
    }
    Ok(value.to_owned())
}

pub fn validate_identifier(value: &str) -> RpcResult<String> {
    let bytes = value.as_bytes();
    let valid = bytes.len() == 64 && bytes.iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    if !valid {
        return Err(catalog_error("ID must be a lowercase SHA256 digest"));
    }
    Ok(value.to_owned())
}

fn write_json_string_ascii(s: &str, out: &mut String) {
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
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c if (c as u32) <= 0x7E => out.push(c),
            c if (c as u32) <= 0xFFFF => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => {
                let cp = (c as u32) - 0x10000;
                let high = 0xD800 + (cp >> 10);
                let low = 0xDC00 + (cp & 0x3FF);
                out.push_str(&format!("\\u{high:04x}\\u{low:04x}"));
            }
        }
    }
    out.push('"');
}

fn write_json_number(n: &Number, out: &mut String) -> RpcResult<()> {
    if let Some(i) = n.as_i64() {
        out.push_str(&i.to_string());
        return Ok(());
    }
    if let Some(u) = n.as_u64() {
        out.push_str(&u.to_string());
        return Ok(());
    }
    let f = n
        .as_f64()
        .filter(|v| v.is_finite())
        .ok_or_else(|| RpcError::value_error("Out of range float values are not JSON compliant"))?;
    let s = serde_json::to_string(&Value::from(f))
        .map_err(|e| RpcError::value_error(format!("number serialize error: {e}")))?;
    out.push_str(&s);
    Ok(())
}

fn write_canonical_value(val: &Value, out: &mut String) -> RpcResult<()> {
    match val {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(n) => write_json_number(n, out)?,
        Value::String(s) => write_json_string_ascii(s, out),
        Value::Array(arr) => {
            out.push('[');
            for (i, item) in arr.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canonical_value(item, out)?;
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for (i, key) in keys.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_json_string_ascii(key, out);
                out.push(':');
                write_canonical_value(&map[*key], out)?;
            }
            out.push('}');
        }
    }
    Ok(())
}

/// Deterministic canonical JSON (sorted keys, ASCII-only, compact separators, trailing newline).
pub fn canonical_json(value: &Value) -> RpcResult<String> {
    let mut out = String::new();
    write_canonical_value(value, &mut out)?;
    out.push('\n');
    Ok(out)
}

fn write_ascii_json(
    val: &Value,
    out: &mut String,
    sort_keys: bool,
    indent: Option<usize>,
    depth: usize,
) -> RpcResult<()> {
    match val {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(n) => write_json_number(n, out)?,
        Value::String(s) => write_json_string_ascii(s, out),
        Value::Array(arr) => {
            if arr.is_empty() {
                out.push_str("[]");
                return Ok(());
            }
            out.push('[');
            for (i, item) in arr.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                if let Some(ind) = indent {
                    out.push('\n');
                    for _ in 0..((depth + 1) * ind) {
                        out.push(' ');
                    }
                } else if i > 0 {
                    out.push(' ');
                }
                write_ascii_json(item, out, sort_keys, indent, depth + 1)?;
            }
            if let Some(ind) = indent {
                out.push('\n');
                for _ in 0..(depth * ind) {
                    out.push(' ');
                }
            }
            out.push(']');
        }
        Value::Object(map) => {
            if map.is_empty() {
                out.push_str("{}");
                return Ok(());
            }
            let mut keys: Vec<&String> = map.keys().collect();
            if sort_keys {
                keys.sort();
            }
            out.push('{');
            for (i, key) in keys.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                if let Some(ind) = indent {
                    out.push('\n');
                    for _ in 0..((depth + 1) * ind) {
                        out.push(' ');
                    }
                } else if i > 0 {
                    out.push(' ');
                }
                write_json_string_ascii(key, out);
                out.push_str(": ");
                write_ascii_json(&map[*key], out, sort_keys, indent, depth + 1)?;
            }
            if let Some(ind) = indent {
                out.push('\n');
                for _ in 0..(depth * ind) {
                    out.push(' ');
                }
            }
            out.push('}');
        }
    }
    Ok(())
}

// ── Strict JSON parser (rejects duplicate keys, non-finite numbers, lone surrogates) ──

struct StrictJsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> StrictJsonParser<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            bytes: input.as_bytes(),
            pos: 0,
        }
    }

    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len()
            && matches!(self.bytes[self.pos], b' ' | b'\t' | b'\n' | b'\r')
        {
            self.pos += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn rest_str(&self) -> &'a str {
        std::str::from_utf8(&self.bytes[self.pos..]).unwrap_or("")
    }

    fn parse_root(&mut self) -> RpcResult<Value> {
        self.skip_ws();
        let val = self.parse_value(0)?;
        self.skip_ws();
        if self.pos != self.bytes.len() {
            return Err(RpcError::value_error("Extra data after JSON value"));
        }
        Ok(val)
    }

    fn parse_value(&mut self, depth: usize) -> RpcResult<Value> {
        if depth > MAX_JSON_DEPTH {
            return Err(catalog_error("JSON nesting depth exceeded"));
        }
        self.skip_ws();
        let b = self
            .peek()
            .ok_or_else(|| RpcError::value_error("Expecting value"))?;
        match b {
            b'{' => self.parse_object(depth + 1),
            b'[' => self.parse_array(depth + 1),
            b'"' => self.parse_string().map(Value::String),
            b't' => self.parse_literal("true", Value::Bool(true)),
            b'f' => self.parse_literal("false", Value::Bool(false)),
            b'n' => self.parse_literal("null", Value::Null),
            b'N' if self.rest_str().starts_with("NaN") => {
                Err(catalog_error("non-finite JSON number: NaN"))
            }
            b'I' if self.rest_str().starts_with("Infinity") => {
                Err(catalog_error("non-finite JSON number: Infinity"))
            }
            b'-' if self.rest_str().starts_with("-Infinity") => {
                Err(catalog_error("non-finite JSON number: -Infinity"))
            }
            b'-' | b'0'..=b'9' => self.parse_number(),
            _ => Err(RpcError::value_error(format!(
                "Unexpected character at byte {}",
                self.pos
            ))),
        }
    }

    fn parse_literal(&mut self, lit: &str, value: Value) -> RpcResult<Value> {
        if self.rest_str().starts_with(lit) {
            self.pos += lit.len();
            Ok(value)
        } else {
            Err(RpcError::value_error(format!(
                "Invalid JSON literal at byte {}",
                self.pos
            )))
        }
    }

    fn parse_hex4(&mut self) -> RpcResult<u16> {
        if self.pos + 4 > self.bytes.len() {
            return Err(RpcError::value_error("Truncated \\uXXXX escape"));
        }
        let hex_str = std::str::from_utf8(&self.bytes[self.pos..self.pos + 4])
            .map_err(|_| RpcError::value_error("Invalid \\uXXXX escape"))?;
        let val = u16::from_str_radix(hex_str, 16)
            .map_err(|_| RpcError::value_error("Invalid hex in \\uXXXX escape"))?;
        self.pos += 4;
        Ok(val)
    }

    fn parse_string(&mut self) -> RpcResult<String> {
        self.pos += 1; // consume opening '"'
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b'"' {
                self.pos += 1;
                return Ok(out);
            }
            if b == b'\\' {
                self.pos += 1;
                let esc = *self
                    .bytes
                    .get(self.pos)
                    .ok_or_else(|| RpcError::value_error("Unterminated escape"))?;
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
                            if self.pos + 6 <= self.bytes.len()
                                && self.bytes[self.pos] == b'\\'
                                && self.bytes[self.pos + 1] == b'u'
                            {
                                let saved = self.pos;
                                self.pos += 2;
                                let low = self.parse_hex4()?;
                                if (0xDC00..=0xDFFF).contains(&low) {
                                    let cp = 0x10000
                                        + ((u32::from(code) - 0xD800) << 10)
                                        + (u32::from(low) - 0xDC00);
                                    if let Some(ch) = char::from_u32(cp) {
                                        out.push(ch);
                                        continue;
                                    }
                                }
                                self.pos = saved;
                            }
                            return Err(catalog_error("XML-forbidden codepoint in evidence"));
                        }
                        if (0xDC00..=0xDFFF).contains(&code) {
                            return Err(catalog_error("XML-forbidden codepoint in evidence"));
                        }
                        let ch = char::from_u32(u32::from(code))
                            .ok_or_else(|| RpcError::value_error("Invalid Unicode code point"))?;
                        out.push(ch);
                    }
                    _ => {
                        return Err(RpcError::value_error(format!(
                            "Invalid escape character at byte {}",
                            self.pos
                        )));
                    }
                }
            } else if b < 0x20 {
                return Err(RpcError::value_error(
                    "Invalid control character in JSON string",
                ));
            } else {
                // Copy UTF-8 chunk until next '"' or '\\' or control byte.
                let start = self.pos;
                while self.pos < self.bytes.len() {
                    let c = self.bytes[self.pos];
                    if c == b'"' || c == b'\\' || c < 0x20 {
                        break;
                    }
                    self.pos += 1;
                }
                let slice = std::str::from_utf8(&self.bytes[start..self.pos])
                    .map_err(|_| RpcError::value_error("Invalid UTF-8 in JSON string"))?;
                out.push_str(slice);
            }
        }
        Err(RpcError::value_error("Unterminated JSON string"))
    }

    fn parse_number(&mut self) -> RpcResult<Value> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => self.pos += 1,
            Some(b'1'..=b'9') => {
                while self.peek().is_some_and(|c| c.is_ascii_digit()) {
                    self.pos += 1;
                }
            }
            _ => return Err(RpcError::value_error("Invalid JSON number")),
        }
        let mut is_float = false;
        if self.peek() == Some(b'.') {
            is_float = true;
            self.pos += 1;
            if !self.peek().is_some_and(|c| c.is_ascii_digit()) {
                return Err(RpcError::value_error("Invalid JSON number fraction"));
            }
            while self.peek().is_some_and(|c| c.is_ascii_digit()) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            is_float = true;
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !self.peek().is_some_and(|c| c.is_ascii_digit()) {
                return Err(RpcError::value_error("Invalid JSON number exponent"));
            }
            while self.peek().is_some_and(|c| c.is_ascii_digit()) {
                self.pos += 1;
            }
        }
        let tok = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| RpcError::value_error("Invalid number bytes"))?;
        if !is_float {
            if let Ok(i) = tok.parse::<i64>() {
                return Ok(Value::Number(Number::from(i)));
            }
            if let Ok(u) = tok.parse::<u64>() {
                return Ok(Value::Number(Number::from(u)));
            }
        }
        let f = tok
            .parse::<f64>()
            .map_err(|_| RpcError::value_error(format!("Invalid JSON number: {tok}")))?;
        if !f.is_finite() {
            return Err(catalog_error(format!("non-finite JSON number: {tok}")));
        }
        let num = Number::from_f64(f)
            .ok_or_else(|| catalog_error(format!("non-finite JSON number: {tok}")))?;
        Ok(Value::Number(num))
    }

    fn parse_array(&mut self, depth: usize) -> RpcResult<Value> {
        self.pos += 1; // '['
        self.skip_ws();
        let mut items = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(Value::Array(items));
        }
        loop {
            items.push(self.parse_value(depth)?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b']') => {
                    self.pos += 1;
                    return Ok(Value::Array(items));
                }
                _ => return Err(RpcError::value_error("Expected ',' or ']' in array")),
            }
        }
    }

    fn parse_object(&mut self, depth: usize) -> RpcResult<Value> {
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
                return Err(RpcError::value_error("Expected string key in JSON object"));
            }
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(RpcError::value_error("Expected ':' after JSON object key"));
            }
            self.pos += 1;
            let value = self.parse_value(depth)?;
            if map.contains_key(&key) {
                return Err(catalog_error(format!("duplicate JSON key: {key}")));
            }
            map.insert(key, value);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(Value::Object(map));
                }
                _ => return Err(RpcError::value_error("Expected ',' or '}' in object")),
            }
        }
    }
}

pub fn parse_strict_json(raw: &[u8]) -> RpcResult<Value> {
    let text = std::str::from_utf8(raw)
        .map_err(|e| RpcError::value_error(format!("invalid UTF-8 JSON: {e}")))?;
    // Strip UTF-8 BOM if present, matching Python json.loads on bytes.
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    let mut parser = StrictJsonParser::new(text);
    parser.parse_root()
}

// ── Schema validation (contracts/db_performance_catalog_v1.json) ──

fn check_xml_strings(value: &Value) -> RpcResult<()> {
    match value {
        Value::String(s) => {
            for ch in s.chars() {
                let u = ch as u32;
                let ok = matches!(ch, '\t' | '\n' | '\r')
                    || (0x20..=0xD7FF).contains(&u)
                    || (0xE000..=0xFFFD).contains(&u)
                    || (0x10000..=0x10FFFF).contains(&u);
                if !ok {
                    return Err(catalog_error("XML-forbidden codepoint in evidence"));
                }
            }
        }
        Value::Array(arr) => {
            for item in arr {
                check_xml_strings(item)?;
            }
        }
        Value::Object(map) => {
            for (k, v) in map {
                for ch in k.chars() {
                    let u = ch as u32;
                    let ok = matches!(ch, '\t' | '\n' | '\r')
                        || (0x20..=0xD7FF).contains(&u)
                        || (0xE000..=0xFFFD).contains(&u)
                        || (0x10000..=0x10FFFF).contains(&u);
                    if !ok {
                        return Err(catalog_error("XML-forbidden codepoint in evidence"));
                    }
                }
                check_xml_strings(v)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn inv_ev(msg: impl AsRef<str>) -> RpcError {
    catalog_error(format!("invalid evidence: {}", msg.as_ref()))
}

fn check_string_len<'a>(val: &'a Value, field: &str, min: usize, max: usize) -> RpcResult<&'a str> {
    let s = val
        .as_str()
        .ok_or_else(|| inv_ev(format!("{field} must be a string")))?;
    let len = s.chars().count();
    if len < min || len > max {
        return Err(inv_ev(format!(
            "{field} length {len} outside [{min}, {max}]"
        )));
    }
    Ok(s)
}

fn is_valid_backend_name(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= 128
        && b[0].is_ascii_alphanumeric()
        && b[1..]
            .iter()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b'-'))
}

pub fn validate(payload: &Value) -> RpcResult<Value> {
    let obj = payload
        .as_object()
        .ok_or_else(|| inv_ev("evidence must be an object"))?;

    let allowed_top = [
        "format",
        "scenario",
        "environment",
        "scope",
        "limits",
        "source_metadata",
        "results",
    ];
    for key in obj.keys() {
        if !allowed_top.contains(&key.as_str()) {
            return Err(inv_ev(format!(
                "Additional properties are not allowed ('{key}' was unexpected)"
            )));
        }
    }
    for req in [
        "format",
        "scenario",
        "environment",
        "scope",
        "limits",
        "results",
    ] {
        if !obj.contains_key(req) {
            return Err(inv_ev(format!("'{req}' is a required property")));
        }
    }

    if obj["format"].as_str() != Some(FORMAT) {
        return Err(inv_ev(format!("'{FORMAT}' was expected for format")));
    }
    for field in ["scenario", "environment"] {
        let m = obj[field]
            .as_object()
            .ok_or_else(|| inv_ev(format!("{field} must be an object")))?;
        if m.is_empty() {
            return Err(inv_ev(format!("{field} must have at least 1 property")));
        }
    }
    check_string_len(&obj["scope"], "scope", 1, 4096)?;

    let limits = obj["limits"]
        .as_array()
        .ok_or_else(|| inv_ev("limits must be an array"))?;
    if limits.len() > 100 {
        return Err(inv_ev("limits has more than 100 items"));
    }
    for item in limits {
        check_string_len(item, "limits item", 0, 2048)?;
    }

    if let Some(meta) = obj.get("source_metadata") {
        if !meta.is_object() {
            return Err(inv_ev("source_metadata must be an object"));
        }
    }

    let results = obj["results"]
        .as_array()
        .ok_or_else(|| inv_ev("results must be an array"))?;
    if results.is_empty() || results.len() > 1000 {
        return Err(inv_ev("results must have 1..=1000 items"));
    }

    let allowed_result = [
        "backend",
        "backend_version",
        "metric",
        "unit",
        "direction",
        "aggregation",
        "windows",
    ];
    let allowed_window = ["label", "value", "gates", "raw"];

    let mut total_windows: usize = 0;
    for res_val in results {
        let res = res_val
            .as_object()
            .ok_or_else(|| inv_ev("result must be an object"))?;
        for key in res.keys() {
            if !allowed_result.contains(&key.as_str()) {
                return Err(inv_ev(format!(
                    "Additional properties are not allowed ('{key}' was unexpected)"
                )));
            }
        }
        for req in allowed_result {
            if !res.contains_key(req) {
                return Err(inv_ev(format!("'{req}' is a required property")));
            }
        }
        let backend = res["backend"]
            .as_str()
            .ok_or_else(|| inv_ev("backend must be a string"))?;
        if !is_valid_backend_name(backend) {
            return Err(inv_ev("backend does not match required pattern"));
        }
        check_string_len(&res["backend_version"], "backend_version", 1, 256)?;
        check_string_len(&res["metric"], "metric", 1, 128)?;
        check_string_len(&res["unit"], "unit", 1, 128)?;
        if !matches!(res["direction"].as_str(), Some("lower" | "higher")) {
            return Err(inv_ev("direction must be 'lower' or 'higher'"));
        }
        if res["aggregation"].as_str() != Some("median_windows") {
            return Err(inv_ev("'median_windows' was expected for aggregation"));
        }
        let windows = res["windows"]
            .as_array()
            .ok_or_else(|| inv_ev("windows must be an array"))?;
        if windows.is_empty() || windows.len() > 10000 {
            return Err(inv_ev("windows must have 1..=10000 items"));
        }
        total_windows = total_windows.saturating_add(windows.len());
        for win_val in windows {
            let win = win_val
                .as_object()
                .ok_or_else(|| inv_ev("window must be an object"))?;
            for key in win.keys() {
                if !allowed_window.contains(&key.as_str()) {
                    return Err(inv_ev(format!(
                        "Additional properties are not allowed ('{key}' was unexpected)"
                    )));
                }
            }
            for req in allowed_window {
                if !win.contains_key(req) {
                    return Err(inv_ev(format!("'{req}' is a required property")));
                }
            }
            check_string_len(&win["label"], "window.label", 1, 128)?;
            let v = match &win["value"] {
                Value::Number(n) => n.as_f64().ok_or_else(|| inv_ev("invalid window value"))?,
                _ => return Err(inv_ev("window.value must be a number")),
            };
            if v < 0.0 {
                return Err(inv_ev("window.value must be >= 0"));
            }
            let gates = win["gates"]
                .as_object()
                .ok_or_else(|| inv_ev("window.gates must be an object"))?;
            for gate in ["correctness", "coverage", "budget"] {
                let gv = gates
                    .get(gate)
                    .ok_or_else(|| inv_ev(format!("'{gate}' is a required property")))?;
                if !gv.is_boolean() && !gv.is_null() {
                    return Err(inv_ev(format!("gate '{gate}' must be boolean or null")));
                }
            }
            if !win["raw"].is_object() {
                return Err(inv_ev("window.raw must be an object"));
            }
        }
    }

    check_xml_strings(payload)?;
    if total_windows > 10000 {
        return Err(catalog_error("too many total windows (maximum 10000)"));
    }
    canonical_json(payload)?;

    let mut seen_keys: HashSet<(&str, &str)> = HashSet::new();
    for res_val in results {
        let res = res_val.as_object().unwrap();
        let key = (
            res["backend"].as_str().unwrap(),
            res["metric"].as_str().unwrap(),
        );
        if !seen_keys.insert(key) {
            return Err(catalog_error("duplicate backend/metric"));
        }
        let mut labels: HashSet<&str> = HashSet::new();
        for win_val in res["windows"].as_array().unwrap() {
            let win = win_val.as_object().unwrap();
            let v = win["value"].as_f64().unwrap_or(f64::NAN);
            if !v.is_finite() {
                return Err(catalog_error("non-finite measurement"));
            }
            let label = win["label"].as_str().unwrap();
            if !labels.insert(label) {
                return Err(catalog_error("duplicate window label"));
            }
        }
    }

    Ok(payload.clone())
}

// ── Normalizer ──

pub fn budget_gate(acceptance: &Value, metric: &str, value: &Value) -> RpcResult<Value> {
    let empty = Map::new();
    let recorded = acceptance
        .as_object()
        .and_then(|a| a.get("metrics"))
        .and_then(Value::as_object)
        .and_then(|m| m.get(metric))
        .and_then(Value::as_object)
        .unwrap_or(&empty);

    let passed = recorded.get("passed");
    if passed == Some(&Value::Bool(false)) {
        return Ok(Value::Bool(false));
    }
    if let Some(p) = passed {
        if !p.is_null() && *p != Value::Bool(true) {
            return Err(catalog_error("invalid budget gate"));
        }
    }
    for field in ["p99_ms", "budget_ms", "samples", "expected_samples"] {
        if !recorded.contains_key(field) {
            return Ok(Value::Null);
        }
    }
    let budget = finite_f64(&recorded["budget_ms"]);
    let samples = strict_i128(&recorded["samples"]);
    let expected = strict_i128(&recorded["expected_samples"]);
    let p99 = finite_f64(&recorded["p99_ms"]);
    let val_f = finite_f64(value);

    match (budget, samples, expected, p99, val_f) {
        (Some(b), Some(s), Some(e), Some(p), Some(v))
            if b > 0.0 && e > 0 && s == e && p == v && v <= b =>
        {
            Ok(passed.cloned().unwrap_or(Value::Null))
        }
        _ => Ok(Value::Bool(false)),
    }
}

fn normalize_payload_inner(source: &Value) -> RpcResult<Value> {
    let src = source
        .as_object()
        .ok_or_else(|| catalog_error("source must be a JSON object"))?;
    if src.get("format").and_then(Value::as_str) == Some(FORMAT) {
        return validate(source);
    }

    let results: Vec<Value>;
    let scenario: Value;
    let scope: Value;
    let mut limits: Vec<Value> = Vec::new();

    if src
        .get("report")
        .and_then(Value::as_object)
        .is_some_and(|r| r.contains_key("timings"))
    {
        let report = src["report"].as_object().unwrap();
        scope = report
            .get("scope")
            .ok_or_else(|| RpcError::key_error("scope"))?
            .clone();
        let timings = report["timings"]
            .as_array()
            .ok_or_else(|| RpcError::type_error("timings must be a list"))?;
        let mut backend_set: BTreeSet<String> = BTreeSet::new();
        for row_val in timings {
            let row = row_val
                .as_object()
                .ok_or_else(|| RpcError::type_error("timing row must be an object"))?;
            let b = row
                .get("backend")
                .ok_or_else(|| RpcError::key_error("backend"))?
                .as_str()
                .ok_or_else(|| RpcError::type_error("backend must be a string"))?;
            backend_set.insert(b.to_owned());
        }
        let expected_backends: BTreeSet<String> = ["native".to_owned(), "sqlite".to_owned()]
            .into_iter()
            .collect();
        if timings.is_empty() || backend_set != expected_backends {
            return Err(catalog_error(
                "hydration requires native/sqlite backend identities",
            ));
        }

        let mut native_rounds: BTreeSet<i128> = BTreeSet::new();
        let mut sqlite_rounds: BTreeSet<i128> = BTreeSet::new();
        let mut native_calls: HashMap<i128, i128> = HashMap::new();
        let mut sqlite_calls: HashMap<i128, i128> = HashMap::new();

        for row_val in timings {
            let row = row_val.as_object().unwrap();
            let round = row
                .get("round")
                .ok_or_else(|| RpcError::key_error("round"))
                .map(strict_i128)?;
            let calls = row
                .get("calls")
                .ok_or_else(|| RpcError::key_error("calls"))
                .map(strict_i128)?;
            let (Some(r), Some(c)) = (round, calls) else {
                return Err(catalog_error("invalid hydration window"));
            };
            if r < 0 || c <= 0 {
                return Err(catalog_error("invalid hydration window"));
            }
            if row["backend"].as_str() == Some("native") {
                native_rounds.insert(r);
                native_calls.insert(r, c);
            } else {
                sqlite_rounds.insert(r);
                sqlite_calls.insert(r, c);
            }
        }
        if native_rounds != sqlite_rounds {
            return Err(catalog_error("unmatched hydration windows"));
        }
        if native_calls != sqlite_calls {
            return Err(catalog_error("hydration call-count mismatch"));
        }

        let mut correctness = report
            .get("exact_response_equal")
            .cloned()
            .unwrap_or(Value::Null);
        let bytes_map = match report.get("bytes") {
            Some(v) => Some(
                v.as_object()
                    .ok_or_else(|| RpcError::type_error("bytes must be an object"))?,
            ),
            None => None,
        };
        let distinct_bytes = bytes_map.map_or(0, |m| {
            let mut vals: Vec<&Value> = Vec::new();
            for v in m.values() {
                if !vals.iter().any(|existing| json_val_eq(existing, v)) {
                    vals.push(v);
                }
            }
            vals.len()
        });
        let bytes_keys: BTreeSet<String> = bytes_map
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default();
        if report.get("difference_paths").is_some_and(is_truthy) || distinct_bytes > 1 {
            correctness = Value::Bool(false);
        } else if !report.contains_key("difference_paths") || bytes_keys != expected_backends {
            correctness = Value::Null;
        }

        let mut res_list = Vec::new();
        for backend in backend_set {
            let backend_version = if backend == "native" {
                src.get("native_source")
                    .cloned()
                    .unwrap_or_else(|| Value::String("unknown".to_owned()))
            } else {
                Value::String("unknown".to_owned())
            };
            let mut windows = Vec::new();
            for row_val in timings {
                let row = row_val.as_object().unwrap();
                if row["backend"].as_str() == Some(backend.as_str()) {
                    let round = strict_i128(&row["round"]).unwrap();
                    let mean_ms = row
                        .get("mean_ms")
                        .ok_or_else(|| RpcError::key_error("mean_ms"))?
                        .clone();
                    windows.push(json!({
                        "label": round.to_string(),
                        "value": mean_ms,
                        "gates": {
                            "correctness": correctness,
                            "coverage": Value::Null,
                            "budget": Value::Null,
                        },
                        "raw": row_val,
                    }));
                }
            }
            res_list.push(json!({
                "backend": backend,
                "backend_version": backend_version,
                "metric": "hydration_mean",
                "unit": "ms",
                "direction": "lower",
                "aggregation": "median_windows",
                "windows": windows,
            }));
        }
        results = res_list;
        scenario = json!({
            "kind": "exact-semantic-hydration",
            "conversations": report.get("conversations").ok_or_else(|| RpcError::key_error("conversations"))?,
            "turns": report.get("turns").ok_or_else(|| RpcError::key_error("turns"))?,
            "scope": scope,
        });
        if let Some(lim) = src.get("limits") {
            let arr = lim
                .as_array()
                .ok_or_else(|| RpcError::type_error("limits must be a list"))?;
            limits.extend(arr.iter().cloned());
        }
        limits.push(
            src.get("correction")
                .cloned()
                .unwrap_or_else(|| Value::String(String::new())),
        );
    } else if src.contains_key("rows") && src.contains_key("scope") {
        scope = src["scope"].clone();
        let rows = src["rows"]
            .as_array()
            .ok_or_else(|| RpcError::type_error("rows must be a list"))?;
        if rows.is_empty() {
            return Err(catalog_error(
                "direct pair requires tofu/tofudb and sqlite backend identities",
            ));
        }

        let mut backends: HashSet<String> = HashSet::new();
        for row_val in rows {
            let row = row_val
                .as_object()
                .ok_or_else(|| RpcError::type_error("row must be an object"))?;
            let auth = row
                .get("authority")
                .ok_or_else(|| RpcError::key_error("authority"))?
                .as_object()
                .ok_or_else(|| RpcError::type_error("authority must be an object"))?;
            let b = auth
                .get("backend")
                .ok_or_else(|| RpcError::key_error("backend"))?
                .as_str()
                .ok_or_else(|| RpcError::type_error("backend must be a string"))?;
            backends.insert(b.to_owned());
        }
        let has_sqlite = backends.contains("sqlite");
        let has_tofu = backends.contains("tofu") || backends.contains("tofudb");
        let all_allowed = backends
            .iter()
            .all(|b| matches!(b.as_str(), "sqlite" | "tofu" | "tofudb"));
        if !has_sqlite || !has_tofu || !all_allowed {
            return Err(catalog_error(
                "direct pair requires tofu/tofudb and sqlite backend identities",
            ));
        }

        let first_p99 = rows[0]
            .as_object()
            .unwrap()
            .get("p99_ms")
            .ok_or_else(|| RpcError::key_error("p99_ms"))?
            .as_object()
            .ok_or_else(|| RpcError::type_error("p99_ms must be an object"))?;
        let metric_names: BTreeSet<String> = first_p99.keys().cloned().collect();
        let supported_metrics = ["submit_to_running", "stream_scheduled", "settle"];
        if metric_names.is_empty()
            || !metric_names
                .iter()
                .all(|m| supported_metrics.contains(&m.as_str()))
        {
            return Err(catalog_error("unsupported direct pair metrics"));
        }

        let mut grouped: IndexMap<(String, String), Value> = IndexMap::new();
        let empty_obj = Value::Object(Map::new());
        for row_val in rows {
            let row = row_val.as_object().unwrap();
            let auth = row["authority"].as_object().unwrap();
            let raw_backend = auth["backend"].as_str().unwrap();
            let p99_map = row
                .get("p99_ms")
                .ok_or_else(|| RpcError::key_error("p99_ms"))?
                .as_object()
                .ok_or_else(|| RpcError::type_error("p99_ms must be an object"))?;
            let row_metrics: BTreeSet<String> = p99_map.keys().cloned().collect();
            if row_metrics != metric_names {
                return Err(catalog_error("direct pair metric mismatch"));
            }
            let backend = if matches!(raw_backend, "tofu" | "tofudb") {
                "native".to_owned()
            } else {
                raw_backend.to_owned()
            };
            let base_ver = auth
                .get("build_identity")
                .and_then(Value::as_object)
                .and_then(|bi| bi.get("version"))
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let version = if backend == "native" {
                let ns = row
                    .get("source_scope")
                    .and_then(Value::as_object)
                    .and_then(|ss| ss.get("native_source"))
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                format!("{base_ver}:{ns}")
            } else {
                base_ver.to_owned()
            };
            let label = row
                .get("label")
                .ok_or_else(|| RpcError::key_error("label"))?
                .clone();
            let acceptance = row.get("acceptance").unwrap_or(&empty_obj);
            let acc_obj = acceptance
                .as_object()
                .ok_or_else(|| RpcError::type_error("acceptance must be an object"))?;

            for (metric, value) in p99_map {
                let key = (backend.clone(), metric.clone());
                let entry = grouped.entry(key).or_insert_with(|| {
                    json!({
                        "backend": backend,
                        "backend_version": version,
                        "metric": format!("{metric}_p99"),
                        "unit": "ms",
                        "direction": "lower",
                        "aggregation": "median_windows",
                        "windows": [],
                    })
                });
                if entry["backend_version"].as_str() != Some(version.as_str()) {
                    return Err(catalog_error("mixed backend versions in evidence"));
                }

                let errors_nonzero = match row.get("errors") {
                    None => false,
                    Some(v) => strict_i128(v) != Some(0) && v.as_f64() != Some(0.0),
                };
                let errors_strict_zero = row.get("errors").and_then(strict_i128) == Some(0);
                let correctness = if row.get("correctness") == Some(&Value::Bool(false))
                    || acc_obj.get("correctness_passed") == Some(&Value::Bool(false))
                    || errors_nonzero
                {
                    Value::Bool(false)
                } else if row.get("correctness") == Some(&Value::Bool(true))
                    && acc_obj.get("correctness_passed") == Some(&Value::Bool(true))
                    && errors_strict_zero
                {
                    Value::Bool(true)
                } else {
                    Value::Null
                };

                let mut coverage = acc_obj
                    .get("coverage_passed")
                    .cloned()
                    .unwrap_or(Value::Null);
                if coverage == Value::Bool(true)
                    && (acc_obj.get("coverage_gaps").is_some_and(is_truthy)
                        || acc_obj.get("uncovered").is_some_and(is_truthy))
                {
                    coverage = Value::Bool(false);
                }

                let budget = budget_gate(acceptance, metric, value)?;
                entry["windows"].as_array_mut().unwrap().push(json!({
                    "label": label,
                    "value": value,
                    "gates": {
                        "correctness": correctness,
                        "coverage": coverage,
                        "budget": budget,
                    },
                    "raw": row_val,
                }));
            }
        }
        results = grouped.into_values().collect();
        scenario = json!({"kind": "direct-semantic-concurrency", "scope": scope});
        if let Some(lim) = src.get("limitations") {
            let arr = lim
                .as_array()
                .ok_or_else(|| RpcError::type_error("limitations must be a list"))?;
            limits.extend(arr.iter().cloned());
        }
        limits.push(
            src.get("decision")
                .cloned()
                .unwrap_or_else(|| Value::String(String::new())),
        );
    } else {
        return Err(catalog_error("unsupported source format"));
    }

    limits.push(Value::String(
        "Environment identity is limited to the recorded scope; hardware equivalence is not independently certified.".to_owned(),
    ));
    let mut source_metadata = Map::new();
    for (k, v) in src {
        if k != "rows" && k != "report" {
            source_metadata.insert(k.clone(), v.clone());
        }
    }

    let normalized = json!({
        "format": FORMAT,
        "scenario": scenario,
        "environment": {
            "recorded_scope": scope,
            "independent_environment_identity": "unknown",
        },
        "scope": scope,
        "limits": limits,
        "source_metadata": Value::Object(source_metadata),
        "results": results,
    });
    validate(&normalized)
}

pub fn normalize_payload(source: &Value) -> RpcResult<Value> {
    normalize_payload_inner(source)
}

pub fn normalize(source: &Value) -> RpcResult<Value> {
    match normalize_payload_inner(source) {
        Ok(v) => Ok(v),
        Err(err) if err.error_type == "CatalogError" => Err(err),
        Err(err) => Err(catalog_error(format!(
            "malformed evidence: {}",
            err.message
        ))),
    }
}

fn json_val_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(na), Value::Number(nb)) => {
            if let (Some(ia), Some(ib)) = (na.as_i64(), nb.as_i64()) {
                ia == ib
            } else if let (Some(ua), Some(ub)) = (na.as_u64(), nb.as_u64()) {
                ua == ub
            } else {
                na.as_f64() == nb.as_f64()
            }
        }
        (Value::Array(aa), Value::Array(ab)) => {
            aa.len() == ab.len() && aa.iter().zip(ab.iter()).all(|(x, y)| json_val_eq(x, y))
        }
        (Value::Object(oa), Value::Object(ob)) => {
            oa.len() == ob.len()
                && oa
                    .iter()
                    .all(|(k, v)| ob.get(k).is_some_and(|bv| json_val_eq(v, bv)))
        }
        _ => a == b,
    }
}

// ── Comparator ──

fn median_f64(values: &[f64]) -> f64 {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let n = sorted.len();
    if n % 2 == 1 {
        sorted[n / 2]
    } else {
        // Match Python statistics.median: (a + b) / 2 overflows for [1e308, 1e308].
        (sorted[n / 2 - 1] + sorted[n / 2]) / 2.0
    }
}

pub fn compare(
    baseline_run: &Value,
    candidate_run: &Value,
    baseline: &str,
    candidate: &str,
) -> RpcResult<Value> {
    let left = baseline_run
        .get("evidence")
        .and_then(Value::as_object)
        .ok_or_else(|| catalog_error("baseline run missing evidence"))?;
    let right = candidate_run
        .get("evidence")
        .and_then(Value::as_object)
        .ok_or_else(|| catalog_error("candidate run missing evidence"))?;

    let left_unknown = left["environment"]
        .as_object()
        .and_then(|e| e.get("independent_environment_identity"))
        .and_then(Value::as_str)
        == Some("unknown");
    let right_unknown = right["environment"]
        .as_object()
        .and_then(|e| e.get("independent_environment_identity"))
        .and_then(Value::as_str)
        == Some("unknown");
    if (left_unknown || right_unknown)
        && baseline_run.get("source_sha256") != candidate_run.get("source_sha256")
    {
        return Err(catalog_error(
            "unknown environment: historical comparisons require the same source pair",
        ));
    }

    for identity in ["scenario", "environment", "scope"] {
        if !json_val_eq(&left[identity], &right[identity]) {
            return Err(catalog_error(format!(
                "{identity} mismatch; comparison refused"
            )));
        }
    }

    let mut a_map: HashMap<&str, &Value> = HashMap::new();
    for r in left["results"].as_array().unwrap() {
        if r["backend"].as_str() == Some(baseline) {
            if let Some(m) = r["metric"].as_str() {
                a_map.insert(m, r);
            }
        }
    }
    let mut b_map: HashMap<&str, &Value> = HashMap::new();
    for r in right["results"].as_array().unwrap() {
        if r["backend"].as_str() == Some(candidate) {
            if let Some(m) = r["metric"].as_str() {
                b_map.insert(m, r);
            }
        }
    }
    let a_keys: BTreeSet<&str> = a_map.keys().copied().collect();
    let b_keys: BTreeSet<&str> = b_map.keys().copied().collect();
    if a_keys.is_empty() || a_keys != b_keys {
        return Err(catalog_error("missing backend or metric mismatch"));
    }

    let mut rows = Vec::new();
    for metric in a_keys {
        let ar = a_map[metric];
        let br = b_map[metric];
        for field in ["unit", "direction", "aggregation"] {
            if ar[field] != br[field] {
                return Err(catalog_error(format!("{field} mismatch")));
            }
        }
        for res in [ar, br] {
            for w in res["windows"].as_array().unwrap() {
                if w["gates"]["correctness"] != Value::Bool(true) {
                    return Err(catalog_error(
                        "failed/unknown correctness; invalid comparison denominator",
                    ));
                }
            }
        }
        let a_vals: Vec<f64> = ar["windows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|w| w["value"].as_f64().unwrap_or(f64::NAN))
            .collect();
        let b_vals: Vec<f64> = br["windows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|w| w["value"].as_f64().unwrap_or(f64::NAN))
            .collect();
        let av = median_f64(&a_vals);
        let bv = median_f64(&b_vals);
        if !av.is_finite() || !bv.is_finite() {
            return Err(catalog_error("non-finite aggregate; comparison refused"));
        }
        if av <= 0.0 {
            return Err(catalog_error("zero baseline; normalized ratio undefined"));
        }
        let ratio = bv / av;
        if !ratio.is_finite() {
            return Err(catalog_error("normalized ratio is non-finite"));
        }
        rows.push(json!({
            "metric": metric,
            "unit": ar["unit"],
            "direction": ar["direction"],
            "aggregation": "median_windows",
            "baseline_value": av,
            "candidate_value": bv,
            "baseline_normalized": 1,
            "candidate_normalized": ratio,
            "baseline": ar,
            "candidate": br,
        }));
    }

    let mut limits: Vec<String> = Vec::new();
    let mut seen_limits: HashSet<String> = HashSet::new();
    for side in [&left["limits"], &right["limits"]] {
        if let Some(arr) = side.as_array() {
            for item in arr {
                if let Some(s) = item.as_str() {
                    if seen_limits.insert(s.to_owned()) {
                        limits.push(s.to_owned());
                    }
                }
            }
        }
    }
    for fixed in [
        "Bars show candidate/baseline in original units; baseline = 1. Direction determines which is better.",
        "Median of recorded window statistics, not a pooled request statistic or confidence interval. Raw windows and gates remain binding.",
        "Unknown coverage is not a pass; faster measurements do not erase failed budgets. No overall aggregate.",
    ] {
        if seen_limits.insert(fixed.to_owned()) {
            limits.push(fixed.to_owned());
        }
    }

    Ok(json!({
        "format": "db-performance-report/v1",
        "baseline": baseline,
        "candidate": candidate,
        "scenario": left["scenario"],
        "environment": left["environment"],
        "scope": left["scope"],
        "limits": limits,
        "metrics": rows,
    }))
}

// ── Rich response renderer & validator (contracts/rich_response_v1.schema.json) ──

fn valid_rich_id(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= 64
        && b.iter()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
}

fn validate_rich_response(payload: &Value) -> RpcResult<()> {
    let err = |m: &str| catalog_error(format!("rich response cannot represent this report: {m}"));
    let obj = payload
        .as_object()
        .ok_or_else(|| err("payload must be object"))?;
    if obj.get("version").and_then(Value::as_i64) != Some(1) {
        return Err(err("version must be 1"));
    }
    let title = obj
        .get("title")
        .and_then(Value::as_str)
        .ok_or_else(|| err("title must be string"))?;
    if title.is_empty() || title.chars().count() > 200 {
        return Err(err("title length invalid"));
    }
    if let Some(summary) = obj.get("summary") {
        let s = summary
            .as_str()
            .ok_or_else(|| err("summary must be string"))?;
        if s.chars().count() > 2000 {
            return Err(err("summary exceeds 2000 chars"));
        }
    }
    let blocks = obj
        .get("blocks")
        .and_then(Value::as_array)
        .ok_or_else(|| err("blocks must be array"))?;
    if blocks.is_empty() {
        return Err(err("blocks must be non-empty"));
    }
    for block_val in blocks {
        let block = block_val
            .as_object()
            .ok_or_else(|| err("block must be object"))?;
        let btype = block
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| err("block.type missing"))?;
        let id = block
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| err("block.id missing"))?;
        if !valid_rich_id(id) {
            return Err(err("invalid block id"));
        }
        let btitle = block
            .get("title")
            .and_then(Value::as_str)
            .ok_or_else(|| err("block.title missing"))?;
        if btitle.chars().count() > 1000 {
            return Err(err("block.title exceeds 1000 chars"));
        }
        match btype {
            "comparison" => {
                for field in ["baselineLabel", "candidateLabel"] {
                    let s = block
                        .get(field)
                        .and_then(Value::as_str)
                        .ok_or_else(|| err("comparison label missing"))?;
                    if s.chars().count() > 1000 {
                        return Err(err("comparison label exceeds 1000 chars"));
                    }
                }
                let metrics = block
                    .get("metrics")
                    .and_then(Value::as_array)
                    .ok_or_else(|| err("comparison metrics missing"))?;
                if metrics.is_empty() {
                    return Err(err("comparison metrics empty"));
                }
                for m_val in metrics {
                    let m = m_val
                        .as_object()
                        .ok_or_else(|| err("metric must be object"))?;
                    let label = m
                        .get("label")
                        .and_then(Value::as_str)
                        .ok_or_else(|| err("metric.label missing"))?;
                    if label.chars().count() > 1000 {
                        return Err(err("metric.label exceeds 1000 chars"));
                    }
                    for nf in ["baseline", "candidate"] {
                        let v = m
                            .get(nf)
                            .and_then(finite_f64)
                            .ok_or_else(|| err("metric value must be finite number"))?;
                        if !(0.0..=1e100).contains(&v) {
                            return Err(err("metric value out of [0, 1e100]"));
                        }
                    }
                    if let Some(bv) = m.get("budget") {
                        let b = finite_f64(bv)
                            .ok_or_else(|| err("metric.budget must be finite number"))?;
                        if !(0.0..=1e100).contains(&b) {
                            return Err(err("metric.budget out of [0, 1e100]"));
                        }
                    }
                    let unit = m
                        .get("unit")
                        .and_then(Value::as_str)
                        .ok_or_else(|| err("metric.unit missing"))?;
                    if unit.chars().count() > 32 {
                        return Err(err("metric.unit exceeds 32 chars"));
                    }
                    if !matches!(
                        m.get("direction").and_then(Value::as_str),
                        Some("lower" | "higher")
                    ) {
                        return Err(err("invalid metric direction"));
                    }
                    if !matches!(
                        m.get("status").and_then(Value::as_str),
                        Some("passed" | "failed" | "unknown")
                    ) {
                        return Err(err("invalid metric status"));
                    }
                    if let Some(note) = m.get("note") {
                        let ns = note
                            .as_str()
                            .ok_or_else(|| err("metric.note must be string"))?;
                        if ns.chars().count() > 1000 {
                            return Err(err("metric.note exceeds 1000 chars"));
                        }
                    }
                }
            }
            "evidence" => {
                let items = block
                    .get("items")
                    .and_then(Value::as_array)
                    .ok_or_else(|| err("evidence items missing"))?;
                for item_val in items {
                    let item = item_val
                        .as_object()
                        .ok_or_else(|| err("evidence item must be object"))?;
                    for f in ["label", "value"] {
                        let s = item
                            .get(f)
                            .and_then(Value::as_str)
                            .ok_or_else(|| err("evidence item field missing"))?;
                        if s.chars().count() > 1000 {
                            return Err(err("evidence item exceeds 1000 chars"));
                        }
                    }
                }
            }
            _ => return Err(err("unexpected block type")),
        }
    }
    Ok(())
}

pub fn render_rich_response(report: &Value) -> RpcResult<Value> {
    let rep = report
        .as_object()
        .ok_or_else(|| catalog_error("report must be an object"))?;
    let metrics_arr = rep
        .get("metrics")
        .and_then(Value::as_array)
        .ok_or_else(|| catalog_error("report missing metrics"))?;
    let mut rows: Vec<Value> = Vec::with_capacity(metrics_arr.len());

    for row_val in metrics_arr {
        let row = row_val
            .as_object()
            .ok_or_else(|| catalog_error("metric row must be an object"))?;
        let windows = row
            .get("candidate")
            .and_then(Value::as_object)
            .and_then(|c| c.get("windows"))
            .and_then(Value::as_array)
            .ok_or_else(|| catalog_error("candidate windows missing"))?;

        let mut gates: Vec<&Value> = Vec::new();
        for w in windows {
            if let Some(gmap) = w.get("gates").and_then(Value::as_object) {
                for (k, v) in gmap {
                    if matches!(k.as_str(), "correctness" | "coverage" | "budget") {
                        gates.push(v);
                    }
                }
            }
        }
        let mut status = if gates.iter().any(|v| **v == Value::Bool(false)) {
            "failed"
        } else if !gates.is_empty() && gates.iter().all(|v| **v == Value::Bool(true)) {
            "passed"
        } else {
            "unknown"
        };

        let metric_label = row
            .get("metric")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let metric_name = metric_label.strip_suffix("_p99").unwrap_or(metric_label);
        let note =
            format!("Median of window statistics; not pooled P99. Candidate gates: {status}");

        let mut distinct_budgets: Vec<Option<Value>> = Vec::new();
        for w in windows {
            let raw = w.get("raw").and_then(Value::as_object);
            let b = raw
                .and_then(|r| {
                    if let Some(v) = r.get("budget_ms") {
                        Some(v.clone())
                    } else {
                        r.get("acceptance")
                            .and_then(Value::as_object)
                            .and_then(|a| a.get("metrics"))
                            .and_then(Value::as_object)
                            .and_then(|m| m.get(metric_name))
                            .and_then(Value::as_object)
                            .and_then(|mm| mm.get("budget_ms"))
                            .cloned()
                    }
                })
                .filter(|v| !v.is_null());
            if !distinct_budgets.iter().any(|ex| match (ex, &b) {
                (None, None) => true,
                (Some(a), Some(bv)) => json_val_eq(a, bv),
                _ => false,
            }) {
                distinct_budgets.push(b);
            }
        }

        let mut metric_obj = Map::new();
        metric_obj.insert("label".to_owned(), row["metric"].clone());
        metric_obj.insert("baseline".to_owned(), row["baseline_value"].clone());
        metric_obj.insert("candidate".to_owned(), row["candidate_value"].clone());
        metric_obj.insert("unit".to_owned(), row["unit"].clone());
        metric_obj.insert("direction".to_owned(), row["direction"].clone());
        metric_obj.insert("status".to_owned(), Value::String(status.to_owned()));
        metric_obj.insert("note".to_owned(), Value::String(note));

        if distinct_budgets.len() == 1 {
            if let Some(budget_val) = distinct_budgets.pop().flatten() {
                let dir = row.get("direction").and_then(Value::as_str).unwrap_or("");
                if let (Some(cand_f), Some(bud_f)) =
                    (finite_f64(&row["candidate_value"]), finite_f64(&budget_val))
                {
                    if (dir == "lower" && cand_f > bud_f) || (dir == "higher" && cand_f < bud_f) {
                        status = "failed";
                        metric_obj.insert("status".to_owned(), Value::String(status.to_owned()));
                    }
                }
                metric_obj.insert("budget".to_owned(), budget_val);
            }
        }
        rows.push(Value::Object(metric_obj));
    }

    let mut blocks: Vec<Value> = Vec::new();
    for offset in (0..rows.len()).step_by(32) {
        let end = (offset + 32).min(rows.len());
        blocks.push(json!({
            "type": "comparison",
            "id": format!("metrics-{offset}"),
            "title": "Measured performance comparison",
            "baselineLabel": rep.get("baseline").cloned().unwrap_or(Value::Null),
            "candidateLabel": rep.get("candidate").cloned().unwrap_or(Value::Null),
            "metrics": rows[offset..end],
        }));
    }
    if blocks.len() > 22 {
        return Err(catalog_error(
            "rich response exceeds block limit; select a smaller measured cohort",
        ));
    }

    let scope_trunc: String = rep
        .get("scope")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .chars()
        .take(1000)
        .collect();
    let mut scope_items = vec![json!({"label": "Scope", "value": scope_trunc})];
    if let Some(lim_arr) = rep.get("limits").and_then(Value::as_array) {
        for lim in lim_arr.iter().take(31) {
            let l_trunc: String = lim
                .as_str()
                .unwrap_or_default()
                .chars()
                .take(1000)
                .collect();
            scope_items.push(json!({"label": "Limit", "value": l_trunc}));
        }
    }
    blocks.push(json!({
        "type": "evidence",
        "id": "measurement-scope",
        "title": "Scope and limitations",
        "items": scope_items,
    }));

    if let Some(prov) = rep.get("provenance").and_then(Value::as_object) {
        if !prov.is_empty() {
            let mut items = Vec::new();
            for (side, value) in prov {
                let id = value.get("id").and_then(Value::as_str).unwrap_or_default();
                let sha = value
                    .get("source_sha256")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let ver = value
                    .get("version")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                items.push(json!({
                    "label": side,
                    "value": format!("Run {id}; source SHA256 {sha}; version {ver}"),
                }));
            }
            blocks.push(json!({
                "type": "evidence",
                "id": "measurement-provenance",
                "title": "Recorded builds and sources",
                "items": items,
            }));
        }
    }

    let payload = json!({
        "version": 1,
        "title": "Database performance comparison",
        "summary": "Historical measured cohort. Relative improvement does not imply release acceptance.",
        "blocks": blocks,
    });
    validate_rich_response(&payload)?;
    Ok(payload)
}

// ── Markdown & SVG renderers ──

fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            c => out.push(c),
        }
    }
    out
}

fn value_to_py_str(val: &Value) -> String {
    match val {
        Value::String(s) => s.clone(),
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

fn escape_md_text(val: &Value) -> String {
    let raw = value_to_py_str(val);
    let escaped = html_escape(&raw).replace(['\n', '\r'], " ");
    let mut out = String::with_capacity(escaped.len());
    for ch in escaped.chars() {
        if matches!(
            ch,
            '\\' | '`'
                | '|'
                | '['
                | ']'
                | '('
                | ')'
                | '!'
                | '*'
                | '_'
                | '#'
                | '+'
                | '~'
                | '.'
                | '-'
        ) {
            out.push_str(&format!("&#{};", ch as u32));
        } else {
            out.push(ch);
        }
    }
    out
}

pub fn render_markdown(report: &Value) -> RpcResult<String> {
    let rep = report
        .as_object()
        .ok_or_else(|| catalog_error("report must be an object"))?;
    let mut lines = vec![
        "# Offline database performance comparison".to_owned(),
        String::new(),
        escape_md_text(rep.get("scope").unwrap_or(&Value::Null)),
        String::new(),
        "| Metric | Unit | Direction | Baseline median | Candidate median | Candidate / baseline |"
            .to_owned(),
        "|---|---|---|---:|---:|---:|".to_owned(),
    ];
    if let Some(metrics) = rep.get("metrics").and_then(Value::as_array) {
        for row in metrics {
            let cells: Vec<String> = [
                "metric",
                "unit",
                "direction",
                "baseline_value",
                "candidate_value",
                "candidate_normalized",
            ]
            .iter()
            .map(|k| escape_md_text(row.get(*k).unwrap_or(&Value::Null)))
            .collect();
            lines.push(format!("| {} |", cells.join(" | ")));
        }
    }
    lines.push(String::new());
    lines.push("## Limits".to_owned());
    if let Some(limits) = rep.get("limits").and_then(Value::as_array) {
        for lim in limits {
            lines.push(format!("- {}", escape_md_text(lim)));
        }
    }
    lines.push(String::new());
    lines.push("## Raw windows, gates and provenance".to_owned());
    lines.push(String::new());
    lines.push("```json".to_owned());
    let mut pretty = String::new();
    write_ascii_json(report, &mut pretty, false, Some(2), 0)?;
    lines.push(pretty.replace('`', "\\u0060"));
    lines.push("```".to_owned());
    lines.push(String::new());
    Ok(lines.join("\n"))
}

fn format_g(value: f64, sig: usize) -> String {
    if value == 0.0 {
        return "0".to_owned();
    }
    let abs = value.abs();
    let exp = abs.log10().floor() as i32;
    let sig_i = sig.max(1) as i32;
    if exp < -4 || exp >= sig_i {
        let prec = sig.saturating_sub(1);
        let raw = format!("{value:.prec$e}");
        if let Some((mant, exp_str)) = raw.split_once('e') {
            let trimmed_mant = if mant.contains('.') {
                mant.trim_end_matches('0').trim_end_matches('.')
            } else {
                mant
            };
            let exp_num: i32 = exp_str.parse().unwrap_or(0);
            if exp_num >= 0 {
                format!("{trimmed_mant}e+{exp_num:02}")
            } else {
                format!("{trimmed_mant}e-{:02}", -exp_num)
            }
        } else {
            raw
        }
    } else {
        let decimals = (sig_i - 1 - exp).max(0) as usize;
        let raw = format!("{value:.decimals$}");
        if raw.contains('.') {
            raw.trim_end_matches('0').trim_end_matches('.').to_owned()
        } else {
            raw
        }
    }
}

fn textwrap_lines(text: &str, width: usize) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut cur_len: usize = 0;

    for word in text.split_whitespace() {
        let wlen = word.chars().count();
        if cur_len == 0 {
            if wlen <= width {
                current.push_str(word);
                cur_len = wlen;
            } else {
                let chars: Vec<char> = word.chars().collect();
                for chunk in chars.chunks(width) {
                    let s: String = chunk.iter().collect();
                    if chunk.len() == width {
                        lines.push(s);
                    } else {
                        current = s;
                        cur_len = chunk.len();
                    }
                }
            }
        } else if cur_len + 1 + wlen <= width {
            current.push(' ');
            current.push_str(word);
            cur_len += 1 + wlen;
        } else {
            lines.push(std::mem::take(&mut current));
            cur_len = 0;
            if wlen <= width {
                current.push_str(word);
                cur_len = wlen;
            } else {
                let chars: Vec<char> = word.chars().collect();
                for chunk in chars.chunks(width) {
                    let s: String = chunk.iter().collect();
                    if chunk.len() == width {
                        lines.push(s);
                    } else {
                        current = s;
                        cur_len = chunk.len();
                    }
                }
            }
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

fn push_svg_label(elements: &mut Vec<String>, y: &mut i64, text: &str) {
    for line in textwrap_lines(text, 120) {
        elements.push(format!(
            "<text x=\"20\" y=\"{}\" font-family=\"monospace\" font-size=\"12\">{}</text>",
            *y,
            html_escape(&line)
        ));
        *y += 18;
    }
}

pub fn render_svg(report: &Value) -> RpcResult<String> {
    let rep = report
        .as_object()
        .ok_or_else(|| catalog_error("report must be an object"))?;
    let mut desc_json = String::new();
    write_ascii_json(report, &mut desc_json, false, None, 0)?;

    let mut elements = vec![
        "<title>Offline performance comparison; baseline = 1; no overall aggregate</title>"
            .to_owned(),
        "<rect width=\"100%\" height=\"100%\" fill=\"white\"/>".to_owned(),
        format!("<desc>{}</desc>", html_escape(&desc_json)),
    ];
    let mut y: i64 = 25;

    let baseline = rep
        .get("baseline")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let candidate = rep
        .get("candidate")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let scope = rep.get("scope").and_then(Value::as_str).unwrap_or_default();
    push_svg_label(
        &mut elements,
        &mut y,
        &format!("{baseline} baseline = 1; {candidate} candidate/baseline; median windows"),
    );
    push_svg_label(&mut elements, &mut y, scope);

    let metrics = rep
        .get("metrics")
        .and_then(Value::as_array)
        .ok_or_else(|| catalog_error("report missing metrics"))?;
    let mut max_ratio: f64 = 1.0;
    for r in metrics {
        if let Some(cn) = r.get("candidate_normalized").and_then(Value::as_f64) {
            if cn > max_ratio {
                max_ratio = cn;
            }
        }
    }
    let scale = 800.0 / max_ratio;

    for row in metrics {
        y += 15;
        let mname = row
            .get("metric")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let unit = row.get("unit").and_then(Value::as_str).unwrap_or_default();
        let dir = row
            .get("direction")
            .and_then(Value::as_str)
            .unwrap_or_default();
        push_svg_label(
            &mut elements,
            &mut y,
            &format!("{mname} ({unit}, {dir} is better)"),
        );
        for (key, color) in [("baseline", "#627d98"), ("candidate", "#267b73")] {
            let val = row
                .get(format!("{key}_value"))
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let ratio = row
                .get(format!("{key}_normalized"))
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let bver = row
                .get(key)
                .and_then(|v| v.get("backend_version"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            push_svg_label(
                &mut elements,
                &mut y,
                &format!(
                    "{key}: {} {unit}; normalized = {}; backend version = {bver}",
                    format_g(val, 12),
                    format_g(ratio, 6)
                ),
            );
            elements.push(format!(
                "<rect x=\"20\" y=\"{y}\" width=\"{:.4}\" height=\"18\" fill=\"{color}\"/>",
                ratio * scale
            ));
            y += 38;
            if let Some(windows) = row
                .get(key)
                .and_then(|v| v.get("windows"))
                .and_then(Value::as_array)
            {
                for window in windows {
                    let wlabel = window
                        .get("label")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let wval = value_to_py_str(window.get("value").unwrap_or(&Value::Null));
                    let mut gates_str = String::new();
                    write_ascii_json(
                        window.get("gates").unwrap_or(&Value::Null),
                        &mut gates_str,
                        true,
                        None,
                        0,
                    )?;
                    push_svg_label(
                        &mut elements,
                        &mut y,
                        &format!("window {wlabel}: {wval} {unit}; gates = {gates_str}"),
                    );
                }
            }
        }
    }

    y += 15;
    push_svg_label(
        &mut elements,
        &mut y,
        "Limits (complete raw records are also in SVG description, Markdown and JSON):",
    );
    if let Some(limits) = rep.get("limits").and_then(Value::as_array) {
        for lim in limits {
            if let Some(s) = lim.as_str() {
                push_svg_label(&mut elements, &mut y, &format!("- {s}"));
            }
        }
    }
    if let Some(prov) = rep.get("provenance").and_then(Value::as_object) {
        for (key, run) in prov {
            let owner = run.get("owner").and_then(Value::as_str).unwrap_or_default();
            let ver = run
                .get("version")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let id = run.get("id").and_then(Value::as_str).unwrap_or_default();
            let sha = run
                .get("source_sha256")
                .and_then(Value::as_str)
                .unwrap_or_default();
            push_svg_label(
                &mut elements,
                &mut y,
                &format!("{key}: owner={owner}; version={ver}; run ID={id}"),
            );
            push_svg_label(&mut elements, &mut y, &format!("source SHA256={sha}"));
        }
    }

    let height = y + 10;
    elements.insert(
        0,
        format!(
            "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"1000\" height=\"{height}\" viewBox=\"0 0 1000 {height}\" role=\"img\">"
        ),
    );
    elements.push("</svg>".to_owned());
    Ok(elements.join("\n"))
}

// ── Catalog compound operations ──

fn decode_b64(val: &Value, field: &str) -> RpcResult<Vec<u8>> {
    let s = val
        .as_str()
        .ok_or_else(|| RpcError::type_error(format!("{field} must be a base64 string")))?;
    BASE64
        .decode(s)
        .map_err(|e| RpcError::value_error(format!("invalid base64 in {field}: {e}")))
}

fn list_run_ids(runs_dir: &Path, limit: i64, offset: i64) -> RpcResult<Vec<String>> {
    if !(1..=1000).contains(&limit) || !(0..=10000).contains(&offset) {
        return Err(catalog_error(
            "list limit must be 1..1000; offset must be 0..10000",
        ));
    }
    if !runs_dir.exists() {
        return Ok(Vec::new());
    }
    let cap = (offset + limit) as usize;
    let mut heap: BinaryHeap<String> = BinaryHeap::with_capacity(cap + 1);
    let entries = fs::read_dir(runs_dir)
        .map_err(|e| RpcError::os_error(format!("failed to read runs dir: {e}")))?;
    for entry_res in entries {
        let entry = entry_res.map_err(|e| RpcError::os_error(e.to_string()))?;
        let fname = entry.file_name().to_string_lossy().into_owned();
        if !fname.ends_with(".json") {
            continue;
        }
        if heap.len() < cap {
            heap.push(fname);
        } else if let Some(top) = heap.peek() {
            if fname < *top {
                heap.pop();
                heap.push(fname);
            }
        }
    }
    let mut names = heap.into_sorted_vec();
    let skip = (offset as usize).min(names.len());
    names.drain(0..skip);
    Ok(names
        .into_iter()
        .filter_map(|n| n.strip_suffix(".json").map(str::to_owned))
        .collect())
}

fn summarize_run(run_id: &str, run: &Value) -> RpcResult<Value> {
    let dims: Vec<Value> = run
        .get("evidence")
        .and_then(|e| e.get("results"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|r| {
                    json!({
                        "backend": r["backend"],
                        "backend_version": r["backend_version"],
                        "metric": r["metric"],
                        "unit": r["unit"],
                        "direction": r["direction"],
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(json!({
        "id": run_id,
        "owner": run["owner"],
        "version": run["version"],
        "source_sha256": run["source_sha256"],
        "scope": run["evidence"]["scope"],
        "dimensions": dims,
    }))
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    let obj = payload
        .as_object()
        .ok_or_else(|| RpcError::type_error("payload must be an object"))?;
    match op {
        "canonical" => {
            let val = obj
                .get("value")
                .ok_or_else(|| RpcError::key_error("value"))?;
            Ok(Value::String(canonical_json(val)?))
        }
        "digest" => {
            let raw = decode_b64(
                obj.get("data_b64")
                    .ok_or_else(|| RpcError::key_error("data_b64"))?,
                "data_b64",
            )?;
            Ok(Value::String(sha256_hex(&raw)))
        }
        "name" => {
            let v = obj
                .get("value")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::type_error("name value must be string"))?;
            Ok(Value::String(validate_name(v)?))
        }
        "identifier" => {
            let v = obj
                .get("value")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::type_error("identifier value must be string"))?;
            Ok(Value::String(validate_identifier(v)?))
        }
        "parse" => {
            let raw = decode_b64(
                obj.get("data_b64")
                    .ok_or_else(|| RpcError::key_error("data_b64"))?,
                "data_b64",
            )?;
            parse_strict_json(&raw)
        }
        "validate" => validate(
            obj.get("payload")
                .ok_or_else(|| RpcError::key_error("payload"))?,
        ),
        "normalize" => normalize(
            obj.get("source")
                .ok_or_else(|| RpcError::key_error("source"))?,
        ),
        "normalize_payload" => normalize_payload(
            obj.get("source")
                .ok_or_else(|| RpcError::key_error("source"))?,
        ),
        "budget_gate" => budget_gate(
            obj.get("acceptance")
                .ok_or_else(|| RpcError::key_error("acceptance"))?,
            obj.get("metric")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::type_error("metric must be string"))?,
            obj.get("value")
                .ok_or_else(|| RpcError::key_error("value"))?,
        ),
        "compare" => compare(
            obj.get("baseline_run")
                .ok_or_else(|| RpcError::key_error("baseline_run"))?,
            obj.get("candidate_run")
                .ok_or_else(|| RpcError::key_error("candidate_run"))?,
            obj.get("baseline")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::type_error("baseline must be string"))?,
            obj.get("candidate")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::type_error("candidate must be string"))?,
        ),
        "render_rich_response" => render_rich_response(
            obj.get("report")
                .ok_or_else(|| RpcError::key_error("report"))?,
        ),
        "render_markdown" => Ok(Value::String(render_markdown(
            obj.get("report")
                .ok_or_else(|| RpcError::key_error("report"))?,
        )?)),
        "render_svg" => Ok(Value::String(render_svg(
            obj.get("report")
                .ok_or_else(|| RpcError::key_error("report"))?,
        )?)),
        "prepare_import" => {
            let raw = decode_b64(
                obj.get("raw_b64")
                    .ok_or_else(|| RpcError::key_error("raw_b64"))?,
                "raw_b64",
            )?;
            let owner = obj
                .get("owner")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::type_error("owner must be string"))?;
            let version = obj
                .get("version")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::type_error("version must be string"))?;
            let max_bytes = obj
                .get("max_source_bytes")
                .and_then(Value::as_u64)
                .ok_or_else(|| RpcError::type_error("max_source_bytes must be integer"))?
                as usize;
            let parsed = parse_strict_json(&raw)?;
            let evidence = normalize(&parsed)?;
            let source_sha = sha256_hex(&raw);
            let run = json!({
                "owner": owner,
                "version": version,
                "source_sha256": source_sha,
                "evidence": evidence,
            });
            let encoded = canonical_json(&run)?;
            if encoded.len() > max_bytes {
                return Err(catalog_error("normalized run exceeds 16 MiB"));
            }
            let run_id = sha256_hex(encoded.as_bytes());
            Ok(json!({
                "source_sha256": source_sha,
                "run_id": run_id,
                "encoded_b64": BASE64.encode(encoded.as_bytes()),
            }))
        }
        "verify_run_bytes" => {
            let raw = decode_b64(
                obj.get("raw_b64")
                    .ok_or_else(|| RpcError::key_error("raw_b64"))?,
                "raw_b64",
            )?;
            let run_id = obj
                .get("run_id")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::type_error("run_id must be string"))?;
            let owner = obj
                .get("owner")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::type_error("owner must be string"))?;
            let version = obj
                .get("version")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::type_error("version must be string"))?;
            if sha256_hex(&raw) != run_id {
                return Err(catalog_error("normalized run SHA256 integrity failure"));
            }
            let run = parse_strict_json(&raw)?;
            let run_obj = run
                .as_object()
                .ok_or_else(|| catalog_error("owner/version mismatch"))?;
            if run_obj.get("owner").and_then(Value::as_str) != Some(owner)
                || run_obj.get("version").and_then(Value::as_str) != Some(version)
            {
                return Err(catalog_error("owner/version mismatch"));
            }
            let source_sha = validate_identifier(
                run_obj
                    .get("source_sha256")
                    .and_then(Value::as_str)
                    .ok_or_else(|| catalog_error("ID must be a lowercase SHA256 digest"))?,
            )?;
            Ok(json!({
                "run": run,
                "source_sha256": source_sha,
            }))
        }
        "verify_source_provenance" => {
            let source_raw = decode_b64(
                obj.get("source_b64")
                    .ok_or_else(|| RpcError::key_error("source_b64"))?,
                "source_b64",
            )?;
            let source_sha = obj
                .get("source_sha256")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::type_error("source_sha256 must be string"))?;
            let expected = obj
                .get("expected_evidence")
                .ok_or_else(|| RpcError::key_error("expected_evidence"))?;
            if sha256_hex(&source_raw) != source_sha {
                return Err(catalog_error("source SHA256 integrity failure"));
            }
            let normalized = normalize(&parse_strict_json(&source_raw)?)?;
            if !json_val_eq(&normalized, expected) {
                return Err(catalog_error("normalization provenance mismatch"));
            }
            Ok(Value::Bool(true))
        }
        "list_run_ids" => {
            let runs_dir = obj
                .get("runs_dir")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::type_error("runs_dir must be string"))?;
            let limit = obj
                .get("limit")
                .and_then(Value::as_i64)
                .ok_or_else(|| RpcError::type_error("limit must be integer"))?;
            let offset = obj
                .get("offset")
                .and_then(Value::as_i64)
                .ok_or_else(|| RpcError::type_error("offset must be integer"))?;
            Ok(json!(list_run_ids(Path::new(runs_dir), limit, offset)?))
        }
        "summarize_run" => {
            let run_id = obj
                .get("run_id")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::type_error("run_id must be string"))?;
            let run = obj.get("run").ok_or_else(|| RpcError::key_error("run"))?;
            summarize_run(run_id, run)
        }
        "build_report_bundle" => {
            let baseline_run = obj
                .get("baseline_run")
                .ok_or_else(|| RpcError::key_error("baseline_run"))?;
            let candidate_run = obj
                .get("candidate_run")
                .ok_or_else(|| RpcError::key_error("candidate_run"))?;
            let baseline = validate_name(
                obj.get("baseline")
                    .and_then(Value::as_str)
                    .ok_or_else(|| RpcError::type_error("baseline must be string"))?,
            )?;
            let candidate = validate_name(
                obj.get("candidate")
                    .and_then(Value::as_str)
                    .ok_or_else(|| RpcError::type_error("candidate must be string"))?,
            )?;
            let run_id = obj
                .get("run_id")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::type_error("run_id must be string"))?;
            let baseline_id = obj
                .get("baseline_id")
                .and_then(Value::as_str)
                .unwrap_or(run_id);
            let max_output_bytes = obj
                .get("max_output_bytes")
                .and_then(Value::as_u64)
                .ok_or_else(|| RpcError::type_error("max_output_bytes must be integer"))?
                as usize;

            let mut report = compare(baseline_run, candidate_run, &baseline, &candidate)?;
            let mut base_prov = baseline_run.as_object().cloned().unwrap_or_default();
            base_prov.insert("id".to_owned(), Value::String(baseline_id.to_owned()));
            let mut cand_prov = candidate_run.as_object().cloned().unwrap_or_default();
            cand_prov.insert("id".to_owned(), Value::String(run_id.to_owned()));
            report.as_object_mut().unwrap().insert(
                "provenance".to_owned(),
                json!({
                    "baseline": Value::Object(base_prov),
                    "candidate": Value::Object(cand_prov),
                }),
            );

            let encoded = canonical_json(&report)?;
            let report_id = sha256_hex(encoded.as_bytes());
            let svg = render_svg(&report)?;
            let md = render_markdown(&report)?;
            let rich = canonical_json(&render_rich_response(&report)?)?;

            if [svg.len(), md.len(), encoded.len(), rich.len()]
                .iter()
                .any(|&n| n > max_output_bytes)
            {
                return Err(catalog_error("report output exceeds 16 MiB"));
            }

            Ok(json!({
                "report_id": report_id,
                "comparison": report,
                "outputs_b64": {
                    "svg": BASE64.encode(svg.as_bytes()),
                    "md": BASE64.encode(md.as_bytes()),
                    "json": BASE64.encode(encoded.as_bytes()),
                    "rich.json": BASE64.encode(rich.as_bytes()),
                },
            }))
        }
        _ => Err(RpcError::value_error(format!(
            "unknown scripts.db_performance_catalog op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn generic_evidence() -> Value {
        json!({
            "format": FORMAT,
            "scenario": {"fixture": "fixed"},
            "environment": {"machine": "synthetic", "durability": "strict"},
            "scope": "synthetic window statistics only",
            "limits": ["No crash coverage"],
            "results": [
                {
                    "backend": "sqlite",
                    "backend_version": "engine-1",
                    "metric": "latency_p99",
                    "unit": "ms",
                    "direction": "lower",
                    "aggregation": "median_windows",
                    "windows": [
                        {"label": "0", "value": 8, "gates": {"correctness": true, "coverage": null, "budget": false}, "raw": {"budget_ms": 1}},
                        {"label": "1", "value": 12, "gates": {"correctness": true, "coverage": null, "budget": false}, "raw": {"budget_ms": 1}}
                    ]
                },
                {
                    "backend": "native",
                    "backend_version": "engine-1",
                    "metric": "latency_p99",
                    "unit": "ms",
                    "direction": "lower",
                    "aggregation": "median_windows",
                    "windows": [
                        {"label": "0", "value": 2, "gates": {"correctness": true, "coverage": null, "budget": false}, "raw": {"budget_ms": 1}},
                        {"label": "1", "value": 4, "gates": {"correctness": true, "coverage": null, "budget": false}, "raw": {"budget_ms": 1}}
                    ]
                }
            ]
        })
    }

    #[test]
    fn strict_json_rejects_duplicates_nonfinite_and_surrogates() {
        assert_eq!(
            parse_strict_json(br#"{"a":1,"a":2}"#)
                .unwrap_err()
                .error_type,
            "CatalogError"
        );
        assert_eq!(
            parse_strict_json(br#"{"x":1e999}"#).unwrap_err().error_type,
            "CatalogError"
        );
        assert_eq!(
            parse_strict_json(br#"{"x":NaN}"#).unwrap_err().error_type,
            "CatalogError"
        );
        let err = parse_strict_json(br#"{"scope":"bad\ud800text"}"#).unwrap_err();
        assert!(err.message.contains("XML-forbidden"));
    }

    #[test]
    fn compare_median_overflow_is_refused() {
        let mut ev = generic_evidence();
        ev["results"][0]["windows"][0]["value"] = json!(1e308);
        ev["results"][0]["windows"][1]["value"] = json!(1e308);
        let run = json!({"source_sha256": "a".repeat(64), "evidence": ev});
        let err = compare(&run, &run, "sqlite", "native").unwrap_err();
        assert!(err.message.contains("non-finite aggregate"));
    }

    #[test]
    fn markdown_escapes_links_and_scripts() {
        let ev = generic_evidence();
        let run = json!({"source_sha256": "a".repeat(64), "evidence": ev});
        let mut rep = compare(&run, &run, "sqlite", "native").unwrap();
        rep["scope"] = json!("![image](https://example.invalid/pixel) <script>bad</script>");
        let md = render_markdown(&rep).unwrap();
        let prose = md.split("```json").next().unwrap();
        assert!(!prose.contains("<script>"));
        assert!(!prose.contains("![image]"));
        assert!(prose.contains("&#91;image&#93;"));
    }

    #[test]
    fn rich_response_and_svg_render_cleanly() {
        let ev = generic_evidence();
        let run = json!({"source_sha256": "a".repeat(64), "evidence": ev});
        let rep = compare(&run, &run, "sqlite", "native").unwrap();
        let rich = render_rich_response(&rep).unwrap();
        assert_eq!(rich["blocks"][0]["metrics"][0]["status"], "failed");
        let svg = render_svg(&rep).unwrap();
        assert!(svg.starts_with("<svg ") && svg.ends_with("</svg>"));
        assert!(svg.contains("baseline = 1"));
    }
}
