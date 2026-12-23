//! JSON bytes compatible with the Python authority's `orjson` encodings.
//!
//! Receipts, request digests and stored documents are orjson bytes, so the
//! port reproduces orjson's layout exactly: compact separators, raw UTF-8,
//! serde-identical string escapes and orjson's float notation (shortest
//! round-trip digits; fixed notation for decimal exponents -5..=15, otherwise
//! `d.ddde+N` / `d.ddde-N`). `canonical_json` is `OPT_SORT_KEYS`; the plain
//! encoder keeps object insertion order like `orjson.dumps(dict)`.

use serde_json::{Map, Number, Value};

use crate::error::StorageError;

pub use tofu_contracts::legacy_json::{orjson_float, python_float_repr};

const BB: u8 = b'b'; // \x08
const TT: u8 = b't'; // \x09
const NN: u8 = b'n'; // \x0A
const FF: u8 = b'f'; // \x0C
const RR: u8 = b'r'; // \x0D
const QU: u8 = b'"'; // \x22
const BS: u8 = b'\\'; // \x5C
const UU: u8 = b'u'; // \x00..\x1F except the ones above

// Lookup table of escape sequences matching serde_json / orjson string escaping.
static ESCAPE: [u8; 256] = [
    //   1   2   3   4   5   6   7   8   9   A   B   C   D   E   F
    UU, UU, UU, UU, UU, UU, UU, UU, BB, TT, NN, UU, FF, RR, UU, UU, // 0
    UU, UU, UU, UU, UU, UU, UU, UU, UU, UU, UU, UU, UU, UU, UU, UU, // 1
    0, 0, QU, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // 2
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // 3
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // 4
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, BS, 0, 0, 0, // 5
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // 6
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // 7
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // 8
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // 9
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // A
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // B
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // C
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // D
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // E
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // F
];

static DEC_DIGITS_LUT: &[u8; 200] = b"\
    0001020304050607080910111213141516171819\
    2021222324252627282930313233343536373839\
    4041424344454647484950515253545556575859\
    6061626364656667686970717273747576777879\
    8081828384858687888990919293949596979899";

#[inline]
fn write_string(out: &mut Vec<u8>, text: &str) {
    out.push(b'"');
    let bytes = text.as_bytes();
    let mut start = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        let escape = ESCAPE[b as usize];
        if escape == 0 {
            continue;
        }
        if start < i {
            out.extend_from_slice(&bytes[start..i]);
        }
        if escape == UU {
            const HEX: &[u8; 16] = b"0123456789abcdef";
            out.extend_from_slice(&[b'\\', b'u', b'0', b'0', HEX[(b >> 4) as usize], HEX[(b & 0x0f) as usize]]);
        } else {
            out.extend_from_slice(&[b'\\', escape]);
        }
        start = i + 1;
    }
    if start < bytes.len() {
        out.extend_from_slice(&bytes[start..]);
    }
    out.push(b'"');
}

#[inline]
fn write_u64(out: &mut Vec<u8>, mut value: u64) {
    let mut buf = [0u8; 24];
    let mut pos = buf.len();
    while value >= 100 {
        let idx = ((value % 100) as usize) * 2;
        value /= 100;
        pos -= 2;
        buf[pos] = DEC_DIGITS_LUT[idx];
        buf[pos + 1] = DEC_DIGITS_LUT[idx + 1];
    }
    if value < 10 {
        pos -= 1;
        buf[pos] = b'0' + value as u8;
    } else {
        let idx = (value as usize) * 2;
        pos -= 2;
        buf[pos] = DEC_DIGITS_LUT[idx];
        buf[pos + 1] = DEC_DIGITS_LUT[idx + 1];
    }
    out.extend_from_slice(&buf[pos..]);
}

#[inline]
fn write_i64(out: &mut Vec<u8>, value: i64) {
    if value < 0 {
        out.push(b'-');
    }
    write_u64(out, value.unsigned_abs());
}

fn write_number(out: &mut Vec<u8>, number: &Number) {
    if let Some(integer) = number.as_i64() {
        write_i64(out, integer);
    } else if let Some(integer) = number.as_u64() {
        write_u64(out, integer);
    } else if let Some(value) = number.as_f64() {
        out.extend_from_slice(orjson_float(value).as_bytes());
    } else {
        out.extend_from_slice(number.to_string().as_bytes());
    }
}

fn write_map<'a>(
    out: &mut Vec<u8>,
    map: &'a Map<String, Value>,
    sort_keys: bool,
    sort_buf: &mut Vec<(&'a str, &'a Value)>,
) {
    out.push(b'{');
    if !sort_keys || map.len() <= 1 {
        for (index, (key, item)) in map.iter().enumerate() {
            if index > 0 {
                out.push(b',');
            }
            write_string(out, key);
            out.push(b':');
            write_value(out, item, sort_keys, sort_buf);
        }
        out.push(b'}');
        return;
    }
    let base = sort_buf.len();
    sort_buf.extend(map.iter().map(|(k, v)| (k.as_str(), v)));
    // Python sorts str keys by code point; UTF-8 byte order agrees.
    sort_buf[base..].sort_unstable_by(|left, right| left.0.as_bytes().cmp(right.0.as_bytes()));
    let end = sort_buf.len();
    for idx in base..end {
        if idx > base {
            out.push(b',');
        }
        let (key, item) = sort_buf[idx];
        write_string(out, key);
        out.push(b':');
        write_value(out, item, sort_keys, sort_buf);
    }
    sort_buf.truncate(base);
    out.push(b'}');
}

fn write_value<'a>(out: &mut Vec<u8>, value: &'a Value, sort_keys: bool, sort_buf: &mut Vec<(&'a str, &'a Value)>) {
    match value {
        Value::Null => out.extend_from_slice(b"null"),
        Value::Bool(true) => out.extend_from_slice(b"true"),
        Value::Bool(false) => out.extend_from_slice(b"false"),
        Value::Number(number) => write_number(out, number),
        Value::String(text) => write_string(out, text),
        Value::Array(items) => {
            out.push(b'[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(b',');
                }
                write_value(out, item, sort_keys, sort_buf);
            }
            out.push(b']');
        }
        Value::Object(map) => write_map(out, map, sort_keys, sort_buf),
    }
}

/// `orjson.dumps(value)`.
pub fn dumps(value: &Value) -> Vec<u8> {
    let mut out = Vec::new();
    let mut sort_buf = Vec::new();
    write_value(&mut out, value, false, &mut sort_buf);
    out
}

/// `orjson.dumps(value, option=orjson.OPT_SORT_KEYS)`; also
/// `packages/tofu-storage-client/src`.
pub fn dumps_sorted(value: &Value) -> Vec<u8> {
    let mut out = Vec::new();
    let mut sort_buf = Vec::new();
    write_value(&mut out, value, true, &mut sort_buf);
    out
}

/// `orjson.dumps(map)` without cloning `Map` into a temporary `Value::Object`.
pub fn dumps_map(map: &Map<String, Value>) -> Vec<u8> {
    let mut out = Vec::new();
    let mut sort_buf = Vec::new();
    write_map(&mut out, map, false, &mut sort_buf);
    out
}

/// `orjson.dumps(map, option=orjson.OPT_SORT_KEYS)` without cloning `Map`.
pub fn dumps_map_sorted(map: &Map<String, Value>) -> Vec<u8> {
    let mut out = Vec::new();
    let mut sort_buf = Vec::new();
    write_map(&mut out, map, true, &mut sort_buf);
    out
}

pub fn canonical_json(value: &Value) -> Vec<u8> {
    dumps_sorted(value)
}

/// `orjson.loads(bytes)`; malformed input maps to the caller's error.
pub fn loads(bytes: &[u8]) -> Result<Value, serde_json::Error> {
    serde_json::from_slice(bytes)
}

/// Python `str(value)` for JSON-decoded payload values.
pub fn python_str(value: &Value) -> String {
    match value {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(number) => match (number.as_i64(), number.as_u64()) {
            (Some(integer), _) => integer.to_string(),
            (None, Some(integer)) => integer.to_string(),
            _ => python_float_repr(number.as_f64().unwrap_or(0.0)),
        },
        Value::String(text) => text.clone(),
        other => python_repr(other),
    }
}

/// Python `repr()` of JSON-decoded containers (dict/list/str literals).
pub fn python_repr(value: &Value) -> String {
    match value {
        Value::String(text) => python_str_repr(text),
        Value::Array(items) => {
            let inner: Vec<String> = items.iter().map(python_repr).collect();
            format!("[{}]", inner.join(", "))
        }
        Value::Object(map) => {
            let inner: Vec<String> =
                map.iter().map(|(key, item)| format!("{}: {}", python_str_repr(key), python_repr(item))).collect();
            format!("{{{}}}", inner.join(", "))
        }
        other => python_str(other),
    }
}

fn python_str_repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') { '"' } else { '\'' };
    let mut out = String::with_capacity(text.len() + 2);
    out.push(quote);
    for character in text.chars() {
        match character {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || c as u32 == 0x7f => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// Python truthiness of a JSON value (`if value:`).
pub fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().map(|v| v != 0.0).unwrap_or(true),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

/// Python `isinstance(value, int)` (bool included, as in Python).
pub fn is_python_int(value: &Value) -> bool {
    matches!(value, Value::Bool(_)) || value.as_i64().is_some() || value.as_u64().is_some()
}

/// `isinstance(value, int) and not isinstance(value, bool)`.
pub fn as_strict_int(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => number.as_i64(),
        _ => None,
    }
}

/// A float JSON value (Python `float`).
pub fn float_value(value: f64) -> Value {
    Number::from_f64(value).map(Value::Number).unwrap_or(Value::Null)
}

pub fn object(entries: Vec<(&str, Value)>) -> Value {
    let mut map = Map::new();
    for (key, value) in entries {
        map.insert(key.to_owned(), value);
    }
    Value::Object(map)
}

/// `validate_finite_json_numbers`: serde_json cannot hold NaN/Inf, so decoded
/// values are finite by construction; kept as an explicit seam for callers
/// that build floats from arithmetic.
pub fn finite(value: f64) -> Result<f64, StorageError> {
    if value.is_finite() {
        Ok(value)
    } else {
        Err(StorageError::protocol("Storage values must be finite JSON numbers"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn floats_match_orjson_notation() {
        let cases = [
            (1e16, "1e+16"),
            (1e-7, "1e-7"),
            (0.1, "0.1"),
            (1.0, "1.0"),
            (1.5e300, "1.5e+300"),
            (-0.0, "-0.0"),
            (123456789012345678.0, "1.2345678901234568e+17"),
            (5e-324, "5e-324"),
            (1e15, "1000000000000000.0"),
            (12345.678, "12345.678"),
            (1e-5, "0.00001"),
            (1.5e-5, "0.000015"),
            (1.23e-8, "1.23e-8"),
            (9999999999999998.0, "9999999999999998.0"),
            (2.5e16, "2.5e+16"),
            (1e-6, "1e-6"),
            (100.0, "100.0"),
            (0.0003, "0.0003"),
            (1.7976931348623157e308, "1.7976931348623157e+308"),
        ];
        for (value, expected) in cases {
            assert_eq!(orjson_float(value), expected, "{value:e}");
        }
    }

    #[test]
    fn python_repr_matches_cpython() {
        assert_eq!(python_float_repr(1e16), "1e+16");
        assert_eq!(python_float_repr(1e-5), "1e-05");
        assert_eq!(python_float_repr(0.0001), "0.0001");
        assert_eq!(python_float_repr(1e15), "1000000000000000.0");
        assert_eq!(python_str(&json!(true)), "True");
        assert_eq!(python_repr(&json!({"a": [1, "b'"]})), "{'a': [1, \"b'\"]}");
    }

    #[test]
    fn sorted_and_insertion_order_encodings() {
        let value = json!({"b": 1, "a": {"é": "\u{0}\u{1f}\u{2028}\"\\/"}, "c": []});
        assert_eq!(
            String::from_utf8(dumps_sorted(&value)).unwrap(),
            "{\"a\":{\"é\":\"\\u0000\\u001f\u{2028}\\\"\\\\/\"},\"b\":1,\"c\":[]}"
        );
        assert_eq!(String::from_utf8(dumps(&value)).unwrap().chars().nth(2), Some('b'));
    }

    #[test]
    #[ignore = "perf benchmark"]
    fn bench_json_dumps_large() {
        use std::time::Instant;

        let items: Vec<Value> = (0..4000i64)
            .map(|i| {
                json!({
                    "id": format!("item-{i:05}"),
                    "sequence": i,
                    "timestamp": 1760000000000i64 + i * 17,
                    "status": if i % 2 == 0 { "completed" } else { "active" },
                    "metrics": {"tokens": i * 31, "latencyMs": i % 997, "ratio": 0.75},
                    "tags": ["rust", "sqlite", "postgres", "perf"],
                    "summary": format!("Summary text for record {i} describing deterministic storage projection state."),
                })
            })
            .collect();
        let doc = json!({
            "version": 1,
            "ownerUserId": 42,
            "items": items,
        });

        let iters = 30usize;
        let start = Instant::now();
        let mut raw_len = 0usize;
        let mut last_raw = Vec::new();
        for _ in 0..iters {
            last_raw = dumps(&doc);
            raw_len += last_raw.len();
        }
        let dumps_ms = start.elapsed().as_secs_f64() * 1000.0 / iters as f64;

        let start2 = Instant::now();
        let mut last_sorted = Vec::new();
        for _ in 0..iters {
            last_sorted = dumps_sorted(&doc);
        }
        let sorted_ms = start2.elapsed().as_secs_f64() * 1000.0 / iters as f64;

        let mut h1: u64 = 0xcbf29ce484222325;
        for &b in &last_raw {
            h1 ^= b as u64;
            h1 = h1.wrapping_mul(0x100000001b3);
        }
        let mut h2: u64 = 0xcbf29ce484222325;
        for &b in &last_sorted {
            h2 ^= b as u64;
            h2 = h2.wrapping_mul(0x100000001b3);
        }
        eprintln!(
            "[BENCH] tofu-sql-authority::json::dumps ({}B doc): {:.3} ms/call (fnv64={:016x}); dumps_sorted: {:.3} ms/call (fnv64={:016x}, total={})",
            last_raw.len(),
            dumps_ms,
            h1,
            sorted_ms,
            h2,
            raw_len
        );
    }
}
