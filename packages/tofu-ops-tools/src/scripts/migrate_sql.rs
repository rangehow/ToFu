#![forbid(unsafe_code)]
//! Pure-Rust domain engine for `scripts/migrate_pg_to_sqlite.py` and
//! `scripts/migrate_sqlite_to_postgres.py`.

use crate::error::{RpcError, RpcResult};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use chrono::{SecondsFormat, Utc};
use regex::Regex;
use serde_json::{json, Map, Value};
use sha1::Sha1;
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::Write as _;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;
use url::Url;

const MAX_SECRET_BYTES: u64 = 16 * 1024;
const MAX_BATCH_ROWS: i64 = 100_000;
const META_TABLE: &str = "storage_meta";
const TAG_KEY: &str = "__tofu_t";

const PG_TYPE_MAP: &[(&str, &str)] = &[
    ("int2", "INTEGER"),
    ("int4", "INTEGER"),
    ("int8", "INTEGER"),
    ("bool", "INTEGER"),
    ("float4", "REAL"),
    ("float8", "REAL"),
    ("bytea", "BLOB"),
    ("json", "TEXT"),
    ("jsonb", "TEXT"),
    ("text", "TEXT"),
    ("varchar", "TEXT"),
    ("bpchar", "TEXT"),
    ("timestamptz", "TEXT"),
    ("timestamp", "TEXT"),
    ("date", "TEXT"),
    ("uuid", "TEXT"),
];

const DERIVED_PG_TYPES: &[&str] = &["tsvector"];

/// Big-endian 256-bit unsigned integer (`[hi3, hi2, hi1, lo0]`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct U256([u64; 4]);

impl U256 {
    fn from_be_bytes(bytes: [u8; 32]) -> Self {
        let mut limbs = [0u64; 4];
        for (idx, chunk) in bytes.chunks_exact(8).enumerate() {
            let mut arr = [0u8; 8];
            arr.copy_from_slice(chunk);
            limbs[idx] = u64::from_be_bytes(arr);
        }
        Self(limbs)
    }

    fn from_hex(raw: &str) -> RpcResult<Self> {
        let trimmed = raw.trim();
        let padded = if trimmed.len() < 64 {
            format!("{trimmed:0>64}")
        } else {
            trimmed.to_string()
        };
        if padded.len() != 64 {
            return Err(RpcError::value_error("256-bit hex digest must be 64 chars"));
        }
        let decoded = hex::decode(&padded)
            .map_err(|e| RpcError::value_error(format!("invalid hex digest: {e}")))?;
        let mut bytes = [0u8; 32];
        bytes.copy_from_slice(&decoded);
        Ok(Self::from_be_bytes(bytes))
    }

    fn to_hex(self) -> String {
        format!(
            "{:016x}{:016x}{:016x}{:016x}",
            self.0[0], self.0[1], self.0[2], self.0[3]
        )
    }

    fn bitxor_assign(&mut self, rhs: Self) {
        for i in 0..4 {
            self.0[i] ^= rhs.0[i];
        }
    }

    fn wrapping_add_assign(&mut self, rhs: Self) {
        let mut carry = 0u64;
        for i in (0..4).rev() {
            let (s1, c1) = self.0[i].overflowing_add(rhs.0[i]);
            let (s2, c2) = s1.overflowing_add(carry);
            self.0[i] = s2;
            carry = u64::from(c1) + u64::from(c2);
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct DigestState {
    rows: u64,
    xor256: U256,
    sum256: U256,
    canonical_bytes: u64,
}

impl DigestState {
    fn from_value(value: Option<&Value>) -> RpcResult<Self> {
        let Some(v) = value else {
            return Ok(Self::default());
        };
        if v.is_null() {
            return Ok(Self::default());
        }
        let obj = v
            .as_object()
            .ok_or_else(|| RpcError::type_error("digest state must be an object"))?;
        let rows = obj.get("rows").and_then(Value::as_u64).unwrap_or(0);
        let xor256 = match obj.get("xor_sha256").and_then(Value::as_str) {
            Some(h) => U256::from_hex(h)?,
            None => U256::default(),
        };
        let sum256 = match obj.get("sum_sha256").and_then(Value::as_str) {
            Some(h) => U256::from_hex(h)?,
            None => U256::default(),
        };
        let canonical_bytes = obj
            .get("canonical_bytes")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        Ok(Self {
            rows,
            xor256,
            sum256,
            canonical_bytes,
        })
    }

    fn add_encoded(&mut self, encoded: &[u8]) {
        let hash: [u8; 32] = Sha256::digest(encoded).into();
        let num = U256::from_be_bytes(hash);
        self.rows += 1;
        self.xor256.bitxor_assign(num);
        self.sum256.wrapping_add_assign(num);
        self.canonical_bytes += encoded.len() as u64;
    }

    fn to_value(self) -> Value {
        json!({
            "rows": self.rows,
            "xor_sha256": self.xor256.to_hex(),
            "sum_sha256": self.sum256.to_hex(),
            "canonical_bytes": self.canonical_bytes,
        })
    }
}

fn utc_now_iso() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Micros, false)
}

fn make_error(error_type: &str, message: impl Into<String>) -> RpcError {
    RpcError::custom(error_type, message)
}

fn req_str<'a>(payload: &'a Value, key: &str) -> RpcResult<&'a str> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error(format!("missing string field '{key}'")))
}

fn req_i64(payload: &Value, key: &str) -> RpcResult<i64> {
    payload
        .get(key)
        .and_then(Value::as_i64)
        .ok_or_else(|| RpcError::value_error(format!("missing integer field '{key}'")))
}

fn req_bool(payload: &Value, key: &str) -> RpcResult<bool> {
    payload
        .get(key)
        .and_then(Value::as_bool)
        .ok_or_else(|| RpcError::value_error(format!("missing boolean field '{key}'")))
}

/// Format a finite f64 identically to Python's `json.dumps` / `repr(float)`.
pub(crate) fn format_python_float(f: f64) -> RpcResult<String> {
    if !f.is_finite() {
        return Err(RpcError::value_error(
            "Out of range float values are not JSON compliant",
        ));
    }
    let mut out = String::new();
    if f.is_sign_negative() {
        out.push('-');
    }
    let abs = f.abs();
    if abs == 0.0 {
        out.push_str("0.0");
        return Ok(out);
    }
    let sci = format!("{abs:e}");
    let (mantissa, exp_str) = sci
        .split_once('e')
        .ok_or_else(|| RpcError::runtime_error("unexpected float representation"))?;
    let exp: i32 = exp_str
        .parse()
        .map_err(|_| RpcError::runtime_error("unexpected float exponent"))?;
    let sig: String = mantissa.chars().filter(|&c| c != '.').collect();
    if (-4..16).contains(&exp) {
        if exp >= 0 {
            let int_digits = (exp + 1) as usize;
            if sig.len() <= int_digits {
                out.push_str(&sig);
                for _ in 0..(int_digits - sig.len()) {
                    out.push('0');
                }
                out.push_str(".0");
            } else {
                out.push_str(&sig[..int_digits]);
                out.push('.');
                out.push_str(&sig[int_digits..]);
            }
        } else {
            out.push_str("0.");
            let leading_zeros = (-exp - 1) as usize;
            for _ in 0..leading_zeros {
                out.push('0');
            }
            out.push_str(&sig);
        }
    } else {
        out.push_str(&sig[..1]);
        if sig.len() > 1 {
            out.push('.');
            out.push_str(&sig[1..]);
        }
        out.push('e');
        if exp >= 0 {
            let _ = write!(&mut out, "+{exp:02}");
        } else {
            let _ = write!(&mut out, "-{:02}", -exp);
        }
    }
    Ok(out)
}

fn write_json_string(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Write compact sorted-key JSON matching Python `json.dumps(..., ensure_ascii=False, sort_keys=True, separators=(',', ':'))`.
pub(crate) fn write_canonical_json(out: &mut String, val: &Value) -> RpcResult<()> {
    match val {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => {
            if n.is_i64() || n.is_u64() {
                out.push_str(&n.to_string());
            } else if let Some(f) = n.as_f64() {
                out.push_str(&format_python_float(f)?);
            } else {
                out.push_str(&n.to_string());
            }
        }
        Value::String(s) => write_json_string(out, s),
        Value::Array(arr) => {
            out.push('[');
            for (i, item) in arr.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canonical_json(out, item)?;
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            for (i, k) in keys.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_json_string(out, k);
                out.push(':');
                write_canonical_json(out, &map[*k])?;
            }
            out.push('}');
        }
    }
    Ok(())
}

/// Write pretty sorted-key JSON matching Python `json.dumps(..., ensure_ascii=False, indent=2, sort_keys=True)`.
pub(crate) fn write_pretty_sorted_json(
    out: &mut String,
    val: &Value,
    indent: usize,
) -> RpcResult<()> {
    match val {
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {
            write_canonical_json(out, val)?;
        }
        Value::Array(arr) => {
            if arr.is_empty() {
                out.push_str("[]");
            } else {
                out.push_str("[\n");
                let child = indent + 2;
                for (i, item) in arr.iter().enumerate() {
                    if i > 0 {
                        out.push_str(",\n");
                    }
                    for _ in 0..child {
                        out.push(' ');
                    }
                    write_pretty_sorted_json(out, item, child)?;
                }
                out.push('\n');
                for _ in 0..indent {
                    out.push(' ');
                }
                out.push(']');
            }
        }
        Value::Object(map) => {
            if map.is_empty() {
                out.push_str("{}");
            } else {
                out.push_str("{\n");
                let child = indent + 2;
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                for (i, k) in keys.iter().enumerate() {
                    if i > 0 {
                        out.push_str(",\n");
                    }
                    for _ in 0..child {
                        out.push(' ');
                    }
                    write_json_string(out, k);
                    out.push_str(": ");
                    write_pretty_sorted_json(out, &map[*k], child)?;
                }
                out.push('\n');
                for _ in 0..indent {
                    out.push(' ');
                }
                out.push('}');
            }
        }
    }
    Ok(())
}

pub(crate) fn canonical_json_string(val: &Value) -> RpcResult<String> {
    let mut out = String::new();
    write_canonical_json(&mut out, val)?;
    Ok(out)
}

/// Resolve a filesystem path like Python `Path.resolve(strict=False)`,
/// resolving symlinks on existing segments and normalizing `.`/`..` even when
/// trailing segments do not yet exist.
fn resolve_path_like_python(input: &Path) -> RpcResult<PathBuf> {
    let abs = if input.is_absolute() {
        input.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| RpcError::os_error(format!("cannot read cwd: {e}")))?
            .join(input)
    };

    let mut resolved = PathBuf::new();
    let mut queue: VecDeque<std::ffi::OsString> = VecDeque::new();
    for comp in abs.components() {
        match comp {
            Component::RootDir => {
                resolved = PathBuf::from("/");
            }
            Component::Prefix(p) => {
                resolved.push(p.as_os_str());
            }
            Component::CurDir => {}
            Component::ParentDir => {
                queue.push_back(std::ffi::OsString::from(".."));
            }
            Component::Normal(s) => {
                queue.push_back(s.to_os_string());
            }
        }
    }

    let mut symlink_hops = 0u32;
    while let Some(seg) = queue.pop_front() {
        if seg == "." {
            continue;
        }
        if seg == ".." {
            resolved.pop();
            continue;
        }
        resolved.push(&seg);
        if let Ok(meta) = fs::symlink_metadata(&resolved) {
            if meta.file_type().is_symlink() {
                symlink_hops += 1;
                if symlink_hops > 40 {
                    return Err(RpcError::os_error("symlink loop while resolving path"));
                }
                if let Ok(target) = fs::read_link(&resolved) {
                    resolved.pop();
                    let mut target_segs: Vec<std::ffi::OsString> = Vec::new();
                    if target.is_absolute() {
                        resolved = PathBuf::from("/");
                    }
                    for comp in target.components() {
                        match comp {
                            Component::RootDir | Component::CurDir => {}
                            Component::Prefix(p) => {
                                resolved.push(p.as_os_str());
                            }
                            Component::ParentDir => {
                                target_segs.push(std::ffi::OsString::from(".."));
                            }
                            Component::Normal(s) => {
                                target_segs.push(s.to_os_string());
                            }
                        }
                    }
                    for item in target_segs.into_iter().rev() {
                        queue.push_front(item);
                    }
                }
            }
        }
    }

    Ok(resolved)
}

fn pg_sqlite_type(udt_name: &str) -> RpcResult<&'static str> {
    for &(pg, sqlite) in PG_TYPE_MAP {
        if pg == udt_name {
            return Ok(sqlite);
        }
    }
    Err(RpcError::runtime_error(format!(
        "unsupported PostgreSQL type '{udt_name}'; refusing a lossy copy"
    )))
}

fn quote_ident(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\"\""))
}

fn sslmode_kv_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"(?i)(?:^|\s)sslmode\s*=\s*["']?([^\s"']+)"#).expect("valid regex")
    })
}

fn dsn_uses_verified_tls(dsn: &str) -> bool {
    if dsn.starts_with("postgres://") || dsn.starts_with("postgresql://") {
        let mut last_sslmode: Option<String> = None;
        if let Ok(parsed) = Url::parse(dsn) {
            for (k, v) in parsed.query_pairs() {
                if k == "sslmode" {
                    last_sslmode = Some(v.into_owned());
                }
            }
        } else if let Some((_, rest)) = dsn.split_once('?') {
            let query = rest.split_once('#').map_or(rest, |(q, _)| q);
            for (k, v) in url::form_urlencoded::parse(query.as_bytes()) {
                if k == "sslmode" {
                    last_sslmode = Some(v.into_owned());
                }
            }
        }
        return last_sslmode
            .as_deref()
            .is_some_and(|v| v.eq_ignore_ascii_case("verify-full"));
    }
    sslmode_kv_regex()
        .captures(dsn)
        .and_then(|c| c.get(1))
        .is_some_and(|m| m.as_str().eq_ignore_ascii_case("verify-full"))
}

fn validate_dsn_secret(path_str: &str, error_type: &str) -> RpcResult<String> {
    let secret_path = Path::new(path_str);
    if !secret_path.is_absolute() {
        let msg = if error_type == "MigrationRefused" {
            "PostgreSQL DSN secret file must be absolute"
        } else {
            "PostgreSQL DSN secret file must be an absolute path"
        };
        return Err(make_error(error_type, msg));
    }
    let metadata = fs::metadata(secret_path)
        .map_err(|_| make_error(error_type, "PostgreSQL DSN secret file is unreadable"))?;
    if !metadata.is_file() || metadata.len() == 0 || metadata.len() > MAX_SECRET_BYTES {
        return Err(make_error(
            error_type,
            "PostgreSQL DSN secret file must contain 1..16384 bytes",
        ));
    }
    let raw = fs::read_to_string(secret_path).map_err(|_| {
        make_error(
            error_type,
            "PostgreSQL DSN secret file is not readable UTF-8",
        )
    })?;
    let value = raw.trim();
    if value.is_empty() || value.contains('\0') {
        return Err(make_error(
            error_type,
            "PostgreSQL DSN secret file is invalid",
        ));
    }
    if !dsn_uses_verified_tls(value) {
        return Err(make_error(
            error_type,
            "external PostgreSQL DSN requires sslmode=verify-full",
        ));
    }
    Ok(value.to_string())
}

fn tagged_cell(value: &Value) -> Option<(&str, &str)> {
    let obj = value.as_object()?;
    let tag = obj.get(TAG_KEY)?.as_str()?;
    let v = obj.get("v")?.as_str()?;
    Some((tag, v))
}

fn make_tagged(tag: &str, v: String) -> Value {
    let mut map = Map::new();
    map.insert(TAG_KEY.to_string(), Value::String(tag.to_string()));
    map.insert("v".to_string(), Value::String(v));
    Value::Object(map)
}

fn append_tagged_bytes(buf: &mut Vec<u8>, tag: u8, payload: &[u8]) {
    buf.push(tag);
    buf.extend_from_slice(&(payload.len() as u64).to_be_bytes());
    buf.extend_from_slice(payload);
}

fn encode_digest_cell(buf: &mut Vec<u8>, value: &Value) -> RpcResult<()> {
    if value.is_null() {
        buf.push(b'N');
        return Ok(());
    }
    if let Some((tag, raw)) = tagged_cell(value) {
        match tag {
            "I" => append_tagged_bytes(buf, b'I', raw.as_bytes()),
            "F" => {
                let decoded = BASE64
                    .decode(raw)
                    .map_err(|e| RpcError::value_error(format!("invalid base64 float: {e}")))?;
                if decoded.len() != 8 {
                    return Err(RpcError::value_error(
                        "encoded IEEE-754 float must be 8 bytes",
                    ));
                }
                append_tagged_bytes(buf, b'F', &decoded);
            }
            "B" => {
                let decoded = BASE64
                    .decode(raw)
                    .map_err(|e| RpcError::value_error(format!("invalid base64 bytes: {e}")))?;
                append_tagged_bytes(buf, b'B', &decoded);
            }
            "T" => {
                let decoded = BASE64
                    .decode(raw)
                    .map_err(|e| RpcError::value_error(format!("invalid base64 text: {e}")))?;
                append_tagged_bytes(buf, b'T', &decoded);
            }
            "DT" | "D" | "O" => append_tagged_bytes(buf, b'T', raw.as_bytes()),
            _ => {
                return Err(RpcError::value_error(format!("unknown cell tag '{tag}'")));
            }
        }
        return Ok(());
    }
    match value {
        Value::Bool(b) => {
            append_tagged_bytes(buf, b'I', if *b { b"1" } else { b"0" });
        }
        Value::Number(n) => {
            if n.is_i64() || n.is_u64() {
                let s = n.to_string();
                append_tagged_bytes(buf, b'I', s.as_bytes());
            } else if let Some(f) = n.as_f64() {
                append_tagged_bytes(buf, b'F', &f.to_be_bytes());
            } else {
                let s = n.to_string();
                append_tagged_bytes(buf, b'T', s.as_bytes());
            }
        }
        Value::String(s) => {
            append_tagged_bytes(buf, b'T', s.as_bytes());
        }
        _ => {
            let s = value.to_string();
            append_tagged_bytes(buf, b'T', s.as_bytes());
        }
    }
    Ok(())
}

fn encode_digest_row(row: &[Value]) -> RpcResult<Vec<u8>> {
    let mut buf = Vec::with_capacity(row.len() * 16);
    for cell in row {
        encode_digest_cell(&mut buf, cell)?;
    }
    Ok(buf)
}

fn parse_decimal_int_str(raw: &str) -> RpcResult<Value> {
    let trimmed = raw.trim();
    if let Ok(n) = trimmed.parse::<i64>() {
        return Ok(Value::Number(n.into()));
    }
    if let Ok(n) = trimmed.parse::<u64>() {
        return Ok(Value::Number(n.into()));
    }
    // Validate arbitrary-size Python decimal integer string
    let digits = trimmed
        .strip_prefix('+')
        .or_else(|| trimmed.strip_prefix('-'))
        .unwrap_or(trimmed);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(RpcError::value_error(format!(
            "invalid literal for int(): '{raw}'"
        )));
    }
    let sign = if trimmed.starts_with('-') { "-" } else { "" };
    let normalized = digits.trim_start_matches('0');
    let canonical = if normalized.is_empty() {
        "0".to_string()
    } else {
        format!("{sign}{normalized}")
    };
    Ok(make_tagged("I", canonical))
}

fn float_to_value(f: f64) -> Value {
    if f.is_finite() {
        if let Some(n) = serde_json::Number::from_f64(f) {
            return Value::Number(n);
        }
    }
    make_tagged("F", BASE64.encode(f.to_be_bytes()))
}

fn parse_float_str(raw: &str) -> RpcResult<f64> {
    let lower = raw.trim().to_ascii_lowercase();
    match lower.as_str() {
        "nan" | "+nan" => Ok(f64::NAN),
        "-nan" => Ok(-f64::NAN),
        "inf" | "+inf" | "infinity" | "+infinity" => Ok(f64::INFINITY),
        "-inf" | "-infinity" => Ok(f64::NEG_INFINITY),
        _ => lower.parse::<f64>().map_err(|_| {
            RpcError::value_error(format!("could not convert string to float: '{raw}'"))
        }),
    }
}

fn convert_pg_value(value: &Value, udt_name: &str) -> RpcResult<Value> {
    if value.is_null() {
        return Ok(Value::Null);
    }
    let affinity = pg_sqlite_type(udt_name)?;
    match affinity {
        "INTEGER" => {
            if let Some((tag, raw)) = tagged_cell(value) {
                match tag {
                    "I" | "O" => parse_decimal_int_str(raw),
                    "F" => {
                        let decoded = BASE64.decode(raw).map_err(|e| {
                            RpcError::value_error(format!("invalid float bytes: {e}"))
                        })?;
                        if decoded.len() != 8 {
                            return Err(RpcError::value_error("invalid float bytes"));
                        }
                        let mut arr = [0u8; 8];
                        arr.copy_from_slice(&decoded);
                        let f = f64::from_be_bytes(arr);
                        if !f.is_finite() {
                            return Err(RpcError::overflow_error(
                                "cannot convert non-finite float to integer",
                            ));
                        }
                        Ok(Value::Number((f.trunc() as i64).into()))
                    }
                    "B" => {
                        let decoded = BASE64
                            .decode(raw)
                            .map_err(|e| RpcError::value_error(format!("invalid bytes: {e}")))?;
                        let s = std::str::from_utf8(&decoded)
                            .map_err(|e| RpcError::value_error(format!("invalid utf8 int: {e}")))?;
                        parse_decimal_int_str(s)
                    }
                    _ => Err(RpcError::type_error("cannot convert value to INTEGER")),
                }
            } else {
                match value {
                    Value::Bool(b) => Ok(Value::Number(i64::from(*b).into())),
                    Value::Number(n) => {
                        if let Some(i) = n.as_i64() {
                            Ok(Value::Number(i.into()))
                        } else if let Some(u) = n.as_u64() {
                            Ok(Value::Number(u.into()))
                        } else if let Some(f) = n.as_f64() {
                            Ok(Value::Number((f.trunc() as i64).into()))
                        } else {
                            Err(RpcError::value_error("invalid numeric value for INTEGER"))
                        }
                    }
                    Value::String(s) => parse_decimal_int_str(s),
                    _ => Err(RpcError::type_error("cannot convert value to INTEGER")),
                }
            }
        }
        "REAL" => {
            if let Some((tag, raw)) = tagged_cell(value) {
                match tag {
                    "F" => Ok(make_tagged("F", raw.to_string())),
                    "I" | "O" => Ok(float_to_value(parse_float_str(raw)?)),
                    "B" => {
                        let decoded = BASE64
                            .decode(raw)
                            .map_err(|e| RpcError::value_error(format!("invalid bytes: {e}")))?;
                        let s = std::str::from_utf8(&decoded).map_err(|e| {
                            RpcError::value_error(format!("invalid utf8 float: {e}"))
                        })?;
                        Ok(float_to_value(parse_float_str(s)?))
                    }
                    _ => Err(RpcError::type_error("cannot convert value to REAL")),
                }
            } else {
                match value {
                    Value::Bool(b) => Ok(float_to_value(if *b { 1.0 } else { 0.0 })),
                    Value::Number(n) => {
                        let f = n
                            .as_f64()
                            .ok_or_else(|| RpcError::value_error("invalid number for REAL"))?;
                        Ok(float_to_value(f))
                    }
                    Value::String(s) => Ok(float_to_value(parse_float_str(s)?)),
                    _ => Err(RpcError::type_error("cannot convert value to REAL")),
                }
            }
        }
        "BLOB" => {
            if let Some((tag, raw)) = tagged_cell(value) {
                if tag == "B" {
                    return Ok(make_tagged("B", raw.to_string()));
                }
                return Err(RpcError::type_error("cannot convert tagged value to BLOB"));
            }
            if let Some(arr) = value.as_array() {
                let mut bytes = Vec::with_capacity(arr.len());
                for item in arr {
                    let b = item
                        .as_u64()
                        .and_then(|v| u8::try_from(v).ok())
                        .ok_or_else(|| RpcError::value_error("bytes must be in range(0, 256)"))?;
                    bytes.push(b);
                }
                return Ok(make_tagged("B", BASE64.encode(&bytes)));
            }
            Err(RpcError::type_error("cannot convert value to BLOB"))
        }
        "TEXT" => {
            if let Some((tag, raw)) = tagged_cell(value) {
                match tag {
                    "DT" | "D" | "O" | "I" => Ok(Value::String(raw.to_string())),
                    "F" => {
                        let decoded = BASE64.decode(raw).map_err(|e| {
                            RpcError::value_error(format!("invalid float bytes: {e}"))
                        })?;
                        if decoded.len() != 8 {
                            return Err(RpcError::value_error("invalid float bytes"));
                        }
                        let mut arr = [0u8; 8];
                        arr.copy_from_slice(&decoded);
                        let f = f64::from_be_bytes(arr);
                        let s = if f.is_nan() {
                            "nan".to_string()
                        } else if f.is_infinite() {
                            if f.is_sign_negative() {
                                "-inf".to_string()
                            } else {
                                "inf".to_string()
                            }
                        } else {
                            format_python_float(f)?
                        };
                        Ok(Value::String(s))
                    }
                    "B" => {
                        let decoded = BASE64
                            .decode(raw)
                            .map_err(|e| RpcError::value_error(format!("invalid bytes: {e}")))?;
                        Ok(Value::String(
                            String::from_utf8_lossy(&decoded).into_owned(),
                        ))
                    }
                    _ => Ok(Value::String(raw.to_string())),
                }
            } else {
                match value {
                    Value::String(s) => Ok(Value::String(s.clone())),
                    Value::Array(_) | Value::Object(_) => {
                        Ok(Value::String(canonical_json_string(value)?))
                    }
                    Value::Bool(b) => {
                        Ok(Value::String(if *b { "True" } else { "False" }.to_string()))
                    }
                    Value::Number(n) => {
                        if n.is_i64() || n.is_u64() {
                            Ok(Value::String(n.to_string()))
                        } else if let Some(f) = n.as_f64() {
                            Ok(Value::String(format_python_float(f)?))
                        } else {
                            Ok(Value::String(n.to_string()))
                        }
                    }
                    Value::Null => Ok(Value::Null),
                }
            }
        }
        _ => Err(RpcError::runtime_error(format!(
            "unexpected SQLite affinity '{affinity}'"
        ))),
    }
}

fn canonical_json_input(value: &Value) -> RpcResult<String> {
    if let Some((tag, raw)) = tagged_cell(value) {
        if tag == "B" {
            let decoded = BASE64
                .decode(raw)
                .map_err(|e| RpcError::value_error(format!("invalid base64 JSON bytes: {e}")))?;
            let text = String::from_utf8(decoded)
                .map_err(|e| RpcError::value_error(format!("invalid UTF-8 JSON bytes: {e}")))?;
            let parsed: Value = serde_json::from_str(&text)
                .map_err(|e| RpcError::value_error(format!("invalid JSON string: {e}")))?;
            return canonical_json_string(&parsed);
        }
    }
    if let Some(s) = value.as_str() {
        let parsed: Value = serde_json::from_str(s)
            .map_err(|e| RpcError::value_error(format!("invalid JSON string: {e}")))?;
        return canonical_json_string(&parsed);
    }
    canonical_json_string(value)
}

#[derive(Debug)]
struct ColumnContract {
    name: String,
    postgres_type: String,
}

fn parse_column_contracts(value: &Value) -> RpcResult<Vec<ColumnContract>> {
    let arr = value
        .as_array()
        .ok_or_else(|| RpcError::type_error("columns must be a list"))?;
    let mut cols = Vec::with_capacity(arr.len());
    for item in arr {
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::value_error("column spec missing 'name'"))?;
        let pg_type = item
            .get("postgres_type")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::value_error("column spec missing 'postgres_type'"))?;
        cols.push(ColumnContract {
            name: name.to_string(),
            postgres_type: pg_type.to_ascii_lowercase(),
        });
    }
    Ok(cols)
}

fn canonicalize_row_impl(row: &[Value], columns: &[ColumnContract]) -> RpcResult<Vec<Value>> {
    if row.len() != columns.len() {
        return Err(RpcError::custom(
            "MigrationRefused",
            "row width does not match target column contract",
        ));
    }
    let mut out = Vec::with_capacity(row.len());
    for (val, col) in row.iter().zip(columns.iter()) {
        if val.is_null() {
            out.push(Value::Null);
            continue;
        }
        match col.postgres_type.as_str() {
            "json" | "jsonb" => {
                out.push(Value::String(canonical_json_input(val)?));
            }
            "bool" | "boolean" => {
                let b_int = match val {
                    Value::Bool(b) => i64::from(*b),
                    Value::Number(n) => {
                        if let Some(i) = n.as_i64() {
                            if i == 0 || i == 1 {
                                i
                            } else {
                                return Err(RpcError::custom(
                                    "MigrationRefused",
                                    format!(
                                        "SQLite boolean value is invalid for column {}",
                                        col.name
                                    ),
                                ));
                            }
                        } else if let Some(f) = n.as_f64() {
                            if f == 0.0 {
                                0
                            } else if f == 1.0 {
                                1
                            } else {
                                return Err(RpcError::custom(
                                    "MigrationRefused",
                                    format!(
                                        "SQLite boolean value is invalid for column {}",
                                        col.name
                                    ),
                                ));
                            }
                        } else {
                            return Err(RpcError::custom(
                                "MigrationRefused",
                                format!("SQLite boolean value is invalid for column {}", col.name),
                            ));
                        }
                    }
                    _ => {
                        return Err(RpcError::custom(
                            "MigrationRefused",
                            format!("SQLite boolean value is invalid for column {}", col.name),
                        ));
                    }
                };
                out.push(Value::Number(b_int.into()));
            }
            "bytea" => {
                if let Some((tag, raw)) = tagged_cell(val) {
                    if tag == "B" {
                        out.push(make_tagged("B", raw.to_string()));
                        continue;
                    }
                }
                if let Some(arr) = val.as_array() {
                    let mut bytes = Vec::with_capacity(arr.len());
                    for item in arr {
                        let b = item
                            .as_u64()
                            .and_then(|v| u8::try_from(v).ok())
                            .ok_or_else(|| RpcError::value_error("invalid bytea element"))?;
                        bytes.push(b);
                    }
                    out.push(make_tagged("B", BASE64.encode(&bytes)));
                } else {
                    return Err(RpcError::type_error("bytea column expects bytes"));
                }
            }
            _ => out.push(val.clone()),
        }
    }
    Ok(out)
}

fn value_to_python_str(val: &Value) -> String {
    match val {
        Value::Null => "None".to_string(),
        Value::Bool(b) => if *b { "True" } else { "False" }.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        _ => val.to_string(),
    }
}

fn report_contains_secret(val: &Value, secret: &str) -> bool {
    if secret.is_empty() {
        return false;
    }
    match val {
        Value::Object(map) => map.values().any(|v| report_contains_secret(v, secret)),
        Value::Array(arr) => arr.iter().any(|v| report_contains_secret(v, secret)),
        _ => value_to_python_str(val).contains(secret),
    }
}

fn fsync_dir_best_effort(dir: &Path) {
    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
}

fn atomic_write_report(path_str: &str, report: &Value, secret: Option<&str>) -> RpcResult<()> {
    if let Some(sec) = secret {
        if report_contains_secret(report, sec) {
            return Err(RpcError::runtime_error(
                "refusing to write a migration report containing a DSN",
            ));
        }
    }
    let path = Path::new(path_str);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| RpcError::os_error(format!("failed to create report directory: {e}")))?;
    }
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| RpcError::value_error("invalid report path"))?;
    let tmp = path.with_file_name(format!("{file_name}.tmp-{}", std::process::id()));
    let mut rendered = String::new();
    write_pretty_sorted_json(&mut rendered, report, 0)?;
    {
        let mut handle = File::create(&tmp)
            .map_err(|e| RpcError::os_error(format!("failed to create temp report: {e}")))?;
        handle
            .write_all(rendered.as_bytes())
            .map_err(|e| RpcError::os_error(format!("failed to write temp report: {e}")))?;
        handle
            .flush()
            .map_err(|e| RpcError::os_error(format!("failed to flush temp report: {e}")))?;
        handle
            .sync_all()
            .map_err(|e| RpcError::os_error(format!("failed to fsync temp report: {e}")))?;
    }
    fs::rename(&tmp, path)
        .map_err(|e| RpcError::os_error(format!("failed to rename report into place: {e}")))?;
    if let Some(parent) = path.parent() {
        fsync_dir_best_effort(parent);
    }
    Ok(())
}

fn fsync_database_file(path_str: &str) -> RpcResult<()> {
    let path = Path::new(path_str);
    let handle = File::open(path)
        .map_err(|e| RpcError::os_error(format!("failed to open database for fsync: {e}")))?;
    handle
        .sync_all()
        .map_err(|e| RpcError::os_error(format!("failed to fsync database: {e}")))?;
    if let Some(parent) = path.parent() {
        fsync_dir_best_effort(parent);
    }
    Ok(())
}

fn remove_closed_sqlite_sidecars(path_str: &str) -> RpcResult<Vec<String>> {
    let wal = PathBuf::from(format!("{path_str}-wal"));
    let shm = PathBuf::from(format!("{path_str}-shm"));
    if let Ok(meta) = fs::metadata(&wal) {
        if meta.len() > 0 {
            return Err(RpcError::runtime_error(format!(
                "candidate retains a non-empty WAL after close: {}",
                wal.display()
            )));
        }
    }
    let mut removed = Vec::new();
    for sidecar in [&wal, &shm] {
        match fs::remove_file(sidecar) {
            Ok(()) => {
                if let Some(name) = sidecar.file_name().and_then(|n| n.to_str()) {
                    removed.push(name.to_string());
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(RpcError::os_error(format!(
                    "failed to remove sidecar {}: {e}",
                    sidecar.display()
                )));
            }
        }
    }
    if !removed.is_empty() {
        if let Some(parent) = Path::new(path_str).parent() {
            fsync_dir_best_effort(parent);
        }
    }
    Ok(removed)
}

fn recommended_fetch_rows(
    bytes: Option<i64>,
    rows: Option<i64>,
    requested: i64,
    batch_bytes: i64,
    fallback_cap: Option<i64>,
) -> i64 {
    let average = match (bytes, rows) {
        (Some(b), Some(r)) if r > 0 && (b > 0 || fallback_cap.is_none()) => Some((b / r).max(1)),
        _ => None,
    };
    let Some(avg) = average else {
        return match fallback_cap {
            Some(cap) => requested.min(cap).max(1),
            None => requested,
        };
    };
    let wide_cap = if avg >= 512 * 1024 {
        8
    } else if avg >= 64 * 1024 {
        64
    } else {
        requested
    };
    requested.min(wide_cap).min(batch_bytes / avg).max(1)
}

fn migration_verdict(
    is_full: bool,
    source_quiesced: bool,
    read_only_at_start: bool,
    read_only_at_end: bool,
    peer_sessions_at_start: i64,
    peer_sessions_at_end: i64,
) -> RpcResult<(&'static str, bool, &'static str)> {
    if !is_full {
        return Ok((
            "partial_verified",
            false,
            "only_selected_tables_were_copied",
        ));
    }
    if !source_quiesced {
        return Ok((
            "snapshot_verified",
            false,
            "source_writes_were_not_declared_quiesced",
        ));
    }
    if !read_only_at_start || !read_only_at_end {
        return Err(RpcError::runtime_error(
            "--source-quiesced requires PostgreSQL default_transaction_read_only=on for fresh sessions at both the start and end of migration",
        ));
    }
    if peer_sessions_at_start != 0 || peer_sessions_at_end != 0 {
        return Err(RpcError::runtime_error(format!(
            "--source-quiesced requires zero other PostgreSQL client sessions at both migration boundaries; observed start={peer_sessions_at_start}, end={peer_sessions_at_end}"
        )));
    }
    Ok((
        "verified",
        true,
        "source_quiesced_and_server_default_read_only",
    ))
}

fn ordered_tables(tables: &[String]) -> Vec<String> {
    let mut set: BTreeSet<String> = tables.iter().cloned().collect();
    let has_meta = set.remove(META_TABLE);
    let mut out = Vec::with_capacity(set.len() + usize::from(has_meta));
    if has_meta {
        out.push(META_TABLE.to_string());
    }
    out.extend(set);
    out
}

fn parse_str_list(payload: &Value, key: &str) -> RpcResult<Vec<String>> {
    let arr = payload
        .get(key)
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::value_error(format!("missing string list '{key}'")))?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let s = item
            .as_str()
            .ok_or_else(|| RpcError::type_error(format!("elements of '{key}' must be strings")))?;
        out.push(s.to_string());
    }
    Ok(out)
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "pg_sqlite_type" => {
            let udt = req_str(payload, "udt_name")?;
            Ok(Value::String(pg_sqlite_type(udt)?.to_string()))
        }
        "type_metadata" => {
            let mut map = Map::new();
            for &(pg, sqlite) in PG_TYPE_MAP {
                map.insert(pg.to_string(), Value::String(sqlite.to_string()));
            }
            Ok(json!({
                "type_map": Value::Object(map),
                "derived_pg_types": DERIVED_PG_TYPES,
            }))
        }
        "quote_ident" => {
            let val = req_str(payload, "value")?;
            Ok(Value::String(quote_ident(val)))
        }
        "require_project_data_path" => {
            let path_str = req_str(payload, "path")?;
            let project_root = req_str(payload, "project_root")?;
            let label = req_str(payload, "label")?;
            let error_type = payload
                .get("error_type")
                .and_then(Value::as_str)
                .unwrap_or("ValueError");
            let data_root = resolve_path_like_python(&Path::new(project_root).join("data"))?;
            let resolved = resolve_path_like_python(Path::new(path_str))?;
            if resolved.strip_prefix(&data_root).is_err() {
                let msg = if error_type == "MigrationRefused" {
                    format!("{label} must stay inside project data directory")
                } else {
                    format!(
                        "{label} must stay inside the project data directory {}: {}",
                        data_root.display(),
                        path_str
                    )
                };
                return Err(make_error(error_type, msg));
            }
            Ok(json!({
                "ok": true,
                "resolved_path": resolved.to_string_lossy(),
                "data_root": data_root.to_string_lossy(),
            }))
        }
        "validate_source_file" => {
            let path_str = req_str(payload, "path")?;
            let meta = fs::symlink_metadata(path_str).map_err(|_| {
                RpcError::custom("MigrationRefused", "SQLite source is unavailable")
            })?;
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                return Err(RpcError::custom(
                    "MigrationRefused",
                    "SQLite source must be a regular non-symlink file",
                ));
            }
            if meta.len() == 0 {
                return Err(RpcError::custom(
                    "MigrationRefused",
                    "SQLite source is empty",
                ));
            }
            Ok(json!({"ok": true, "size": meta.len()}))
        }
        "dsn_uses_verified_tls" => {
            let dsn = req_str(payload, "dsn")?;
            Ok(Value::Bool(dsn_uses_verified_tls(dsn)))
        }
        "validate_dsn_secret" => {
            let path_str = req_str(payload, "path")?;
            let error_type = payload
                .get("error_type")
                .and_then(Value::as_str)
                .unwrap_or("RuntimeError");
            let dsn = validate_dsn_secret(path_str, error_type)?;
            Ok(Value::String(dsn))
        }
        "convert_value" => {
            let value = payload.get("value").unwrap_or(&Value::Null);
            let udt = req_str(payload, "udt_name")?;
            convert_pg_value(value, udt)
        }
        "digest_rows_batch" => {
            let rows = payload
                .get("rows")
                .and_then(Value::as_array)
                .ok_or_else(|| RpcError::type_error("rows must be a list"))?;
            let mut state = DigestState::default();
            for row_val in rows {
                let row = row_val
                    .as_array()
                    .ok_or_else(|| RpcError::type_error("each row must be a sequence"))?;
                let encoded = encode_digest_row(row)?;
                state.add_encoded(&encoded);
            }
            Ok(state.to_value())
        }
        "digest_rows_update" => {
            let mut state = DigestState::from_value(payload.get("state"))?;
            let rows = payload
                .get("rows")
                .and_then(Value::as_array)
                .ok_or_else(|| RpcError::type_error("rows must be a list"))?;
            for row_val in rows {
                let row = row_val
                    .as_array()
                    .ok_or_else(|| RpcError::type_error("each row must be a sequence"))?;
                let encoded = encode_digest_row(row)?;
                state.add_encoded(&encoded);
            }
            Ok(state.to_value())
        }
        "digest_signature" => {
            let state = DigestState::from_value(payload.get("state"))?;
            Ok(json!([
                state.rows,
                state.xor256.to_hex(),
                state.sum256.to_hex(),
            ]))
        }
        "convert_and_digest_batch" => {
            let mut state = DigestState::from_value(payload.get("state"))?;
            let udt_names = parse_str_list(payload, "udt_names")?;
            let rows = payload
                .get("rows")
                .and_then(Value::as_array)
                .ok_or_else(|| RpcError::type_error("rows must be a list"))?;
            let mut converted_rows = Vec::with_capacity(rows.len());
            for row_val in rows {
                let row = row_val
                    .as_array()
                    .ok_or_else(|| RpcError::type_error("each row must be a sequence"))?;
                let mut conv_row = Vec::with_capacity(udt_names.len());
                for (cell, udt) in row.iter().zip(udt_names.iter()) {
                    conv_row.push(convert_pg_value(cell, udt)?);
                }
                let encoded = encode_digest_row(&conv_row)?;
                state.add_encoded(&encoded);
                converted_rows.push(Value::Array(conv_row));
            }
            Ok(json!({
                "state": state.to_value(),
                "rows": converted_rows,
            }))
        }
        "canonical_json" => {
            let value = payload.get("value").unwrap_or(&Value::Null);
            Ok(Value::String(canonical_json_input(value)?))
        }
        "canonicalize_row" => {
            let row = payload
                .get("row")
                .and_then(Value::as_array)
                .ok_or_else(|| RpcError::type_error("row must be a sequence"))?;
            let columns = parse_column_contracts(
                payload
                    .get("columns")
                    .ok_or_else(|| RpcError::value_error("missing columns"))?,
            )?;
            let out = canonicalize_row_impl(row, &columns)?;
            Ok(Value::Array(out))
        }
        "canonicalize_and_digest_batch" => {
            let mut state = DigestState::from_value(payload.get("state"))?;
            let columns = parse_column_contracts(
                payload
                    .get("columns")
                    .ok_or_else(|| RpcError::value_error("missing columns"))?,
            )?;
            let rows = payload
                .get("rows")
                .and_then(Value::as_array)
                .ok_or_else(|| RpcError::type_error("rows must be a list"))?;
            for row_val in rows {
                let row = row_val
                    .as_array()
                    .ok_or_else(|| RpcError::type_error("each row must be a sequence"))?;
                let canon = canonicalize_row_impl(row, &columns)?;
                let encoded = encode_digest_row(&canon)?;
                state.add_encoded(&encoded);
            }
            Ok(state.to_value())
        }
        "recommended_fetch_rows" => {
            let bytes = payload.get("bytes").and_then(Value::as_i64);
            let rows = payload.get("rows").and_then(Value::as_i64);
            let requested = req_i64(payload, "requested")?;
            let batch_bytes = req_i64(payload, "batch_bytes")?;
            let fallback_cap = payload.get("fallback_cap").and_then(Value::as_i64);
            Ok(Value::Number(
                recommended_fetch_rows(bytes, rows, requested, batch_bytes, fallback_cap).into(),
            ))
        }
        "migration_verdict" => {
            let is_full = req_bool(payload, "is_full")?;
            let source_quiesced = req_bool(payload, "source_quiesced")?;
            let read_only_at_start = payload
                .get("read_only_at_start")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let read_only_at_end = payload
                .get("read_only_at_end")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let peer_start = payload
                .get("peer_sessions_at_start")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let peer_end = payload
                .get("peer_sessions_at_end")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let (status, ready, reason) = migration_verdict(
                is_full,
                source_quiesced,
                read_only_at_start,
                read_only_at_end,
                peer_start,
                peer_end,
            )?;
            Ok(json!({
                "status": status,
                "cutover_ready": ready,
                "cutover_reason": reason,
            }))
        }
        "build_table_sql" => {
            let table = req_str(payload, "table")?;
            let columns = parse_str_list(payload, "columns")?;
            let quoted_table = quote_ident(table);
            let quoted_cols: Vec<String> = columns.iter().map(|c| quote_ident(c)).collect();
            let col_list = quoted_cols.join(", ");
            let placeholders = vec!["?"; columns.len()].join(",");
            let select_sql = format!("SELECT {col_list} FROM {quoted_table}");
            let insert_sql =
                format!("INSERT INTO {quoted_table} ({col_list}) VALUES ({placeholders})");
            let delete_sql = format!("DELETE FROM {quoted_table}");
            let sha1_hex = hex::encode(Sha1::digest(table.as_bytes()));
            let cursor_name = format!("tofu_migrate_{}", &sha1_hex[..16]);
            Ok(json!({
                "sqlite_select": select_sql,
                "sqlite_insert": insert_sql,
                "sqlite_delete": delete_sql,
                "pg_cursor_name": cursor_name,
            }))
        }
        "remove_closed_sqlite_sidecars" => {
            let path_str = req_str(payload, "path")?;
            let removed = remove_closed_sqlite_sidecars(path_str)?;
            Ok(json!(removed))
        }
        "fsync_database" => {
            let path_str = req_str(payload, "path")?;
            fsync_database_file(path_str)?;
            Ok(json!({"ok": true}))
        }
        "report_contains_secret" => {
            let value = payload.get("value").unwrap_or(&Value::Null);
            let secret = req_str(payload, "secret")?;
            Ok(Value::Bool(report_contains_secret(value, secret)))
        }
        "write_report" => {
            let path_str = req_str(payload, "path")?;
            let report = payload
                .get("report")
                .ok_or_else(|| RpcError::value_error("missing 'report'"))?;
            let secret = payload.get("secret").and_then(Value::as_str);
            atomic_write_report(path_str, report, secret)?;
            Ok(json!({"ok": true}))
        }
        "ordered_tables" => {
            let tables = parse_str_list(payload, "tables")?;
            Ok(json!(ordered_tables(&tables)))
        }
        "preflight_tables" => {
            let src: BTreeSet<String> = parse_str_list(payload, "source_tables")?
                .into_iter()
                .collect();
            let dst: BTreeSet<String> = parse_str_list(payload, "target_tables")?
                .into_iter()
                .collect();
            let requested = parse_str_list(payload, "requested")?;
            let source_only: Vec<String> = src.difference(&dst).cloned().collect();
            let target_only: Vec<String> = dst.difference(&src).cloned().collect();
            let mut mapping = json!({
                "source_only": source_only,
                "target_only": target_only,
            });
            if !requested.is_empty() {
                let selected_set: BTreeSet<String> = requested.into_iter().collect();
                let missing_source: Vec<String> = selected_set.difference(&src).cloned().collect();
                let missing_target: Vec<String> = selected_set.difference(&dst).cloned().collect();
                if !missing_source.is_empty() || !missing_target.is_empty() {
                    if let Some(obj) = mapping.as_object_mut() {
                        obj.insert("selected_missing_source".into(), json!(missing_source));
                        obj.insert("selected_missing_target".into(), json!(missing_target));
                    }
                    return Ok(json!({
                        "table_mapping": mapping,
                        "error": "selected migration table is unavailable",
                    }));
                }
                let sel_vec: Vec<String> = selected_set.into_iter().collect();
                return Ok(json!({
                    "table_mapping": mapping,
                    "selected": ordered_tables(&sel_vec),
                    "is_full": false,
                    "error": Value::Null,
                }));
            }
            if !source_only.is_empty() || !target_only.is_empty() {
                return Ok(json!({
                    "table_mapping": mapping,
                    "error": "full migration requires identical source and target table sets",
                }));
            }
            let all_vec: Vec<String> = src.into_iter().collect();
            Ok(json!({
                "table_mapping": mapping,
                "selected": ordered_tables(&all_vec),
                "is_full": true,
                "error": Value::Null,
            }))
        }
        "validate_empty_target" => {
            let expected_version = req_i64(payload, "expected_schema_version")?;
            let metadata_val = payload
                .get("metadata")
                .and_then(Value::as_array)
                .ok_or_else(|| RpcError::type_error("metadata must be a list"))?;
            let expected_str = expected_version.to_string();
            let mut metadata_ok = metadata_val.len() == 1;
            if metadata_ok {
                if let Some(pair) = metadata_val[0].as_array() {
                    metadata_ok = pair.len() == 2
                        && pair[0].as_str() == Some("schema_version")
                        && pair[1].as_str() == Some(expected_str.as_str());
                } else {
                    metadata_ok = false;
                }
            }
            if !metadata_ok {
                return Err(RpcError::custom(
                    "MigrationRefused",
                    "target storage_meta must contain only the current schema version",
                ));
            }
            let nonempty = payload
                .get("nonempty")
                .and_then(Value::as_object)
                .ok_or_else(|| RpcError::type_error("nonempty must be a mapping"))?;
            if !nonempty.is_empty() {
                return Err(RpcError::custom(
                    "MigrationRefused",
                    "target PostgreSQL business tables are not empty",
                ));
            }
            Ok(json!({"ok": true}))
        }
        "sequence_setval_state" => {
            let max_opt = match payload.get("maximum") {
                None | Some(Value::Null) => None,
                Some(Value::Number(n)) => n.as_i64(),
                Some(Value::String(s)) => Some(
                    s.trim()
                        .parse::<i64>()
                        .map_err(|e| RpcError::value_error(format!("invalid maximum: {e}")))?,
                ),
                Some(_) => {
                    return Err(RpcError::type_error("maximum must be an integer or null"));
                }
            };
            let (next_val, is_called) = match max_opt {
                Some(v) if v >= 1 => (v, true),
                _ => (1, false),
            };
            Ok(json!([next_val, is_called]))
        }
        "pg_to_sqlite_build_initial_report" => {
            let target = req_str(payload, "target")?;
            let source_quiesced = req_bool(payload, "source_quiesced")?;
            let read_only_at_start = req_bool(payload, "read_only_at_start")?;
            let other_sessions = req_i64(payload, "other_client_sessions_at_start")?;
            let peer_sample = payload
                .get("peer_sample_at_start")
                .cloned()
                .unwrap_or_else(|| json!([]));
            let source_label = payload
                .get("source_label")
                .cloned()
                .unwrap_or_else(|| json!({"dsn": "[redacted]"}));
            let selected_tables = match payload.get("tables").and_then(Value::as_array) {
                Some(arr) if !arr.is_empty() => Value::Array(arr.clone()),
                _ => Value::String("all".to_string()),
            };
            if source_quiesced && (!read_only_at_start || other_sessions != 0) {
                return Err(RpcError::runtime_error(
                    "--source-quiesced was requested but PostgreSQL is not isolated: fresh sessions must be default_transaction_read_only=on and there must be zero other client sessions; refusing to create a misleading cutover report",
                ));
            }
            Ok(json!({
                "version": 1,
                "status": "running",
                "started_at": utc_now_iso(),
                "source": source_label,
                "source_quiescence": {
                    "operator_declared": source_quiesced,
                    "default_transaction_read_only_at_start": read_only_at_start,
                    "other_client_sessions_at_start": other_sessions,
                    "peer_sample_at_start": peer_sample,
                },
                "target": target,
                "selected_tables": selected_tables,
                "tables": {},
            }))
        }
        "pg_to_sqlite_finalize_report" => {
            let mut report = payload
                .get("report")
                .cloned()
                .ok_or_else(|| RpcError::value_error("missing report"))?;
            let is_full = req_bool(payload, "is_full")?;
            let source_quiesced = req_bool(payload, "source_quiesced")?;
            let read_only_at_start = payload
                .get("read_only_at_start")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let read_only_at_end_val = payload
                .get("read_only_at_end")
                .cloned()
                .unwrap_or(Value::Null);
            let read_only_at_end = read_only_at_end_val.as_bool().unwrap_or(false);
            let peer_start = payload
                .get("peer_sessions_at_start")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let peer_end_val = payload
                .get("peer_sessions_at_end")
                .cloned()
                .unwrap_or(Value::Null);
            let peer_end = peer_end_val.as_i64().unwrap_or(0);
            let (status, cutover_ready, cutover_reason) = migration_verdict(
                is_full,
                source_quiesced,
                read_only_at_start,
                read_only_at_end,
                peer_start,
                peer_end,
            )?;
            let fk_errors = payload
                .get("foreign_key_errors")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let fk_field = if fk_errors.is_empty() {
                Value::String("ok".to_string())
            } else {
                let sample: Vec<Value> = fk_errors.iter().take(20).cloned().collect();
                json!({
                    "status": "not_enforced_for_partial_migration",
                    "violations": fk_errors.len(),
                    "sample": sample,
                })
            };
            let removed_sidecars = payload
                .get("removed_sidecars")
                .cloned()
                .unwrap_or_else(|| json!([]));
            let target_size_bytes = req_i64(payload, "target_size_bytes")?;
            let target_mtime_ns = req_i64(payload, "target_mtime_ns")?;
            let peer_sample_end = payload
                .get("peer_sample_at_end")
                .cloned()
                .unwrap_or_else(|| json!([]));
            let probe_error = payload
                .get("end_probe_error")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());

            let obj = report
                .as_object_mut()
                .ok_or_else(|| RpcError::type_error("report must be an object"))?;
            obj.insert("status".into(), Value::String(status.to_string()));
            obj.insert("cutover_ready".into(), Value::Bool(cutover_ready));
            obj.insert(
                "cutover_reason".into(),
                Value::String(cutover_reason.to_string()),
            );
            if let Some(sq) = obj
                .get_mut("source_quiescence")
                .and_then(Value::as_object_mut)
            {
                sq.insert(
                    "default_transaction_read_only_at_end".into(),
                    read_only_at_end_val,
                );
                sq.insert("other_client_sessions_at_end".into(), peer_end_val);
                sq.insert("peer_sample_at_end".into(), peer_sample_end);
                if let Some(err_str) = probe_error {
                    sq.insert("end_probe_error".into(), Value::String(err_str.to_string()));
                }
            }
            obj.insert("completed_at".into(), Value::String(utc_now_iso()));
            obj.insert("foreign_key_check".into(), fk_field);
            obj.insert("integrity_check".into(), Value::String("ok".into()));
            obj.insert("cross_reopen_check".into(), Value::String("ok".into()));
            obj.insert("sidecar_check".into(), Value::String("ok".into()));
            obj.insert("removed_sidecars".into(), removed_sidecars);
            obj.insert("target_size_bytes".into(), json!(target_size_bytes));
            obj.insert("target_mtime_ns".into(), json!(target_mtime_ns));
            Ok(report)
        }
        "sqlite_to_pg_base_report" => {
            let source = req_str(payload, "source")?;
            let dsn_secret_file = req_str(payload, "dsn_secret_file")?;
            let schema_version = req_i64(payload, "schema_version")?;
            let batch_rows = req_i64(payload, "batch_rows")?;
            let source_quiesced = req_bool(payload, "source_quiesced")?;
            let tables = payload
                .get("tables")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let selected_tables = if tables.is_empty() {
                Value::String("all".to_string())
            } else {
                Value::Array(tables)
            };
            let planned = payload
                .get("planned")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let (status, cutover_reason) = if planned {
                ("planned", "execution_confirmation_missing")
            } else {
                ("running", "migration_not_complete")
            };
            Ok(json!({
                "version": 1,
                "status": status,
                "cutover_ready": false,
                "cutover_reason": cutover_reason,
                "started_at": utc_now_iso(),
                "source": {
                    "backend": "sqlite",
                    "path": source,
                    "operator_declared_quiesced": source_quiesced,
                },
                "target": {
                    "backend": "postgres",
                    "dsn_secret_file": dsn_secret_file,
                    "expected_schema_version": schema_version,
                },
                "selected_tables": selected_tables,
                "batch_rows": batch_rows,
                "tables": {},
            }))
        }
        "sqlite_to_pg_finalize_report" => {
            let mut report = payload
                .get("report")
                .cloned()
                .ok_or_else(|| RpcError::value_error("missing report"))?;
            let is_full = req_bool(payload, "is_full")?;
            let now = utc_now_iso();
            let obj = report
                .as_object_mut()
                .ok_or_else(|| RpcError::type_error("report must be an object"))?;
            obj.insert("target_committed_at".into(), Value::String(now.clone()));
            obj.insert("completed_at".into(), Value::String(now));
            if is_full {
                obj.insert("status".into(), Value::String("verified".into()));
                obj.insert("cutover_ready".into(), Value::Bool(true));
                obj.insert(
                    "cutover_reason".into(),
                    Value::String(
                        "full_copy_committed_with_schema_count_digest_and_sequence_parity".into(),
                    ),
                );
            } else {
                obj.insert("status".into(), Value::String("partial_verified".into()));
                obj.insert("cutover_ready".into(), Value::Bool(false));
                obj.insert(
                    "cutover_reason".into(),
                    Value::String("selected_tables_are_never_cutover_ready".into()),
                );
            }
            Ok(report)
        }
        "sqlite_to_pg_validate_cli" => {
            let source_candidate = req_str(payload, "source_candidate")?;
            let report_path = req_str(payload, "report_path")?;
            let project_root = req_str(payload, "project_root")?;
            let batch_rows = req_i64(payload, "batch_rows")?;
            let connect_timeout = req_i64(payload, "connect_timeout")?;
            let execute = req_bool(payload, "execute")?;
            let source_quiesced = req_bool(payload, "source_quiesced")?;
            let confirm_empty_target = req_bool(payload, "confirm_empty_target")?;
            let dsn_file = req_str(payload, "dsn_file")?;

            // Validate caller-provided path before resolve() hides a symlink.
            let meta = fs::symlink_metadata(source_candidate).map_err(|_| {
                RpcError::custom("MigrationRefused", "SQLite source is unavailable")
            })?;
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                return Err(RpcError::custom(
                    "MigrationRefused",
                    "SQLite source must be a regular non-symlink file",
                ));
            }
            if meta.len() == 0 {
                return Err(RpcError::custom(
                    "MigrationRefused",
                    "SQLite source is empty",
                ));
            }
            let data_root = resolve_path_like_python(&Path::new(project_root).join("data"))?;
            let source_resolved = resolve_path_like_python(Path::new(source_candidate))?;
            let report_resolved = resolve_path_like_python(Path::new(report_path))?;
            if source_resolved.strip_prefix(&data_root).is_err() {
                return Err(RpcError::custom(
                    "MigrationRefused",
                    "source must stay inside project data directory",
                ));
            }
            if report_resolved.strip_prefix(&data_root).is_err() {
                return Err(RpcError::custom(
                    "MigrationRefused",
                    "report must stay inside project data directory",
                ));
            }
            let canonical_source =
                resolve_path_like_python(&Path::new(project_root).join("data").join("tofu.db"))?;
            if source_resolved != canonical_source {
                return Err(RpcError::custom(
                    "MigrationRefused",
                    "source must be the canonical stopped SQLite authority",
                ));
            }
            if source_resolved == report_resolved {
                return Err(RpcError::custom(
                    "MigrationRefused",
                    "report path must differ from SQLite source",
                ));
            }
            if !(1..=MAX_BATCH_ROWS).contains(&batch_rows) || !(1..=120).contains(&connect_timeout)
            {
                return Err(RpcError::custom(
                    "MigrationRefused",
                    "batch/connect bounds are invalid",
                ));
            }
            let dsn = validate_dsn_secret(dsn_file, "MigrationRefused")?;
            let dsn_resolved = resolve_path_like_python(Path::new(dsn_file))?;
            if execute && (!source_quiesced || !confirm_empty_target) {
                return Err(RpcError::custom(
                    "MigrationRefused",
                    "execution requires --source-quiesced and --confirm-empty-target",
                ));
            }
            Ok(json!({
                "source": source_resolved.to_string_lossy(),
                "report": report_resolved.to_string_lossy(),
                "dsn_secret_file": dsn_resolved.to_string_lossy(),
                "dsn": dsn,
            }))
        }
        "sqlite_to_pg_safe_summary" => {
            let report = payload
                .get("report")
                .and_then(Value::as_object)
                .ok_or_else(|| RpcError::type_error("report must be an object"))?;
            let report_path = req_str(payload, "report_path")?;
            let status = report
                .get("status")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::key_error("status"))?;
            let cutover_ready = report
                .get("cutover_ready")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let tables = report
                .get("tables")
                .and_then(Value::as_object)
                .map_or(0, Map::len);
            let mut summary = BTreeMap::new();
            summary.insert("status", Value::String(status.to_string()));
            summary.insert("cutoverReady", Value::Bool(cutover_ready));
            summary.insert("tables", json!(tables));
            summary.insert("report", Value::String(report_path.to_string()));
            Ok(json!(summary))
        }
        "pg_to_sqlite_bulk_load_plan" => {
            let suspended = payload
                .get("suspended_indexes")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let batch_rows = req_i64(payload, "batch_rows")?;
            let batch_bytes_mib = req_i64(payload, "batch_bytes_mib")?;
            let sqlite_tmpdir = req_str(payload, "sqlite_tmpdir")?;
            Ok(json!({
                "pragmas": [
                    "PRAGMA foreign_keys=OFF",
                    "PRAGMA journal_mode=WAL",
                    "PRAGMA synchronous=OFF",
                    "PRAGMA wal_autocheckpoint=0",
                    "PRAGMA busy_timeout=1000",
                    "PRAGMA locking_mode=EXCLUSIVE",
                    "PRAGMA temp_store=FILE",
                    "PRAGMA cache_size=-262144",
                    "PRAGMA mmap_size=0",
                    "PRAGMA threads=1",
                ],
                "bulk_load": {
                    "suspended_nonunique_indexes": suspended,
                    "batch_rows_cap": batch_rows,
                    "batch_bytes_mib": batch_bytes_mib,
                    "temp_store": "FILE",
                    "mmap_size": 0,
                    "sqlite_threads": 1,
                    "sqlite_tmpdir": sqlite_tmpdir,
                },
            }))
        }
        "pg_to_sqlite_plan_portable_columns" => {
            let src_cols = payload
                .get("source_columns")
                .and_then(Value::as_array)
                .ok_or_else(|| RpcError::type_error("source_columns must be a list"))?;
            let target_cols: BTreeSet<String> = parse_str_list(payload, "target_columns")?
                .into_iter()
                .collect();
            let create_archive = target_cols.is_empty();
            let mut add_columns = Vec::new();
            let mut portable = Vec::new();
            let mut skipped = Vec::new();
            for col in src_cols {
                let name = col
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| RpcError::value_error("column missing 'name'"))?;
                let udt = col
                    .get("udt_name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| RpcError::value_error("column missing 'udt_name'"))?;
                if DERIVED_PG_TYPES.contains(&udt) {
                    skipped.push(Value::String(name.to_string()));
                    continue;
                }
                if !create_archive && !target_cols.contains(name) {
                    add_columns.push(col.clone());
                }
                portable.push(col.clone());
            }
            let mut type_map = Map::new();
            for &(pg, sqlite) in PG_TYPE_MAP {
                type_map.insert(pg.to_string(), Value::String(sqlite.to_string()));
            }
            Ok(json!({
                "create_archive": create_archive,
                "add_columns": add_columns,
                "portable": portable,
                "skipped": skipped,
                "type_map": Value::Object(type_map),
                "derived_pg_types": DERIVED_PG_TYPES,
            }))
        }
        "pg_to_sqlite_select_tables" => {
            let all_tables = parse_str_list(payload, "all_tables")?;
            let requested = parse_str_list(payload, "requested")?;
            if requested.is_empty() {
                return Ok(json!(all_tables));
            }
            let all_set: BTreeSet<String> = all_tables.into_iter().collect();
            let sel_set: BTreeSet<String> = requested.into_iter().collect();
            let missing: Vec<String> = sel_set.difference(&all_set).cloned().collect();
            if !missing.is_empty() {
                let formatted = missing
                    .iter()
                    .map(|m| format!("'{m}'"))
                    .collect::<Vec<_>>()
                    .join(", ");
                return Err(RpcError::runtime_error(format!(
                    "source tables do not exist: [{formatted}]"
                )));
            }
            Ok(json!(sel_set.into_iter().collect::<Vec<_>>()))
        }
        "pg_to_sqlite_table_report" => {
            let table = req_str(payload, "table")?;
            let portable_names = parse_str_list(payload, "portable_names")?;
            let skipped = parse_str_list(payload, "skipped")?;
            let src = DigestState::from_value(payload.get("source_digest"))?;
            let dst = DigestState::from_value(payload.get("target_digest"))?;
            let equal =
                src.rows == dst.rows && src.xor256 == dst.xor256 && src.sum256 == dst.sum256;
            let mut entry = Map::new();
            entry.insert(
                "status".into(),
                Value::String(if equal { "verified" } else { "mismatch" }.into()),
            );
            entry.insert("columns".into(), json!(portable_names));
            entry.insert("skipped_derived_columns".into(), json!(skipped));
            entry.insert("source".into(), src.to_value());
            entry.insert("target".into(), dst.to_value());
            if let Some(metrics) = payload.get("metrics").and_then(Value::as_object) {
                for (k, v) in metrics {
                    entry.insert(k.clone(), v.clone());
                }
            }
            Ok(json!({
                "equal": equal,
                "table": table,
                "table_report": Value::Object(entry),
            }))
        }
        "pg_to_sqlite_verify_table" => {
            let table = req_str(payload, "table")?;
            let expected = DigestState::from_value(payload.get("expected"))?;
            let got = DigestState::from_value(payload.get("got"))?;
            if got.rows != expected.rows
                || got.xor256 != expected.xor256
                || got.sum256 != expected.sum256
            {
                return Err(RpcError::runtime_error(format!(
                    "cross-reopen verification failed for table {table}"
                )));
            }
            Ok(json!({"ok": true}))
        }
        "pg_to_sqlite_build_quiescence" => {
            let ro_raw = req_str(payload, "read_only_raw")?;
            let own_pid = req_i64(payload, "own_pid")?;
            let mut excluded: BTreeSet<i64> = BTreeSet::new();
            excluded.insert(own_pid);
            if let Some(arr) = payload.get("exclude_pids").and_then(Value::as_array) {
                for item in arr {
                    if let Some(pid) = item.as_i64() {
                        excluded.insert(pid);
                    }
                }
            }
            let mut peers: Vec<Value> = Vec::new();
            if let Some(rows) = payload.get("activity_rows").and_then(Value::as_array) {
                for row in rows {
                    if let Some(arr) = row.as_array() {
                        if let Some(pid) = arr.first().and_then(Value::as_i64) {
                            if !excluded.contains(&pid) {
                                peers.push(Value::Array(arr.clone()));
                            }
                        }
                    }
                }
            }
            let sample: Vec<Value> = peers.iter().take(10).cloned().collect();
            Ok(json!({
                "default_transaction_read_only": ro_raw.trim().eq_ignore_ascii_case("on"),
                "backend_pid": own_pid,
                "other_client_sessions": peers.len(),
                "peer_sample": sample,
            }))
        }
        "pg_to_sqlite_format_probe_error" => {
            let exc_type = req_str(payload, "exc_type")?;
            let exc_msg = payload
                .get("exc_msg")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let first_line = exc_msg.lines().next().unwrap_or_default();
            Ok(json!({
                "default_transaction_read_only": Value::Null,
                "backend_pid": Value::Null,
                "other_client_sessions": Value::Null,
                "peer_sample": [],
                "probe_error": format!("{exc_type}: {first_line}"),
            }))
        }
        "pg_to_sqlite_fail_report" => {
            let mut report = payload
                .get("report")
                .cloned()
                .ok_or_else(|| RpcError::value_error("missing report"))?;
            let exc_type = req_str(payload, "exc_type")?;
            let exc_msg = payload
                .get("exc_msg")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if let Some(obj) = report.as_object_mut() {
                obj.insert("status".into(), Value::String("failed".into()));
                obj.insert(
                    "error".into(),
                    Value::String(format!("{exc_type}: {exc_msg}")),
                );
                obj.insert("failed_at".into(), Value::String(utc_now_iso()));
            }
            Ok(report)
        }
        "pg_to_sqlite_validate_cli" => {
            let batch_rows = req_i64(payload, "batch_rows")?;
            let batch_bytes_mib = req_i64(payload, "batch_bytes_mib")?;
            let dsn_file = payload
                .get("postgres_dsn_file")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if batch_rows < 1 || batch_bytes_mib < 1 {
                return Err(RpcError::value_error("batch sizes must be positive"));
            }
            if dsn_file.is_empty() {
                return Err(RpcError::value_error(
                    "--postgres-dsn-file or TOFU_POSTGRES_DSN_FILE is required",
                ));
            }
            Ok(json!({"ok": true}))
        }
        "validate_schema_version" => {
            let backend = req_str(payload, "backend")?;
            let label = if backend == "postgres" {
                "PostgreSQL"
            } else {
                "SQLite"
            };
            let raw = payload.get("raw_value");
            let version = match raw {
                None | Some(Value::Null) => {
                    return Err(RpcError::custom(
                        "MigrationRefused",
                        format!("{label} storage schema version is missing"),
                    ));
                }
                Some(Value::Number(n)) => n.as_i64().ok_or_else(|| {
                    RpcError::custom(
                        "MigrationRefused",
                        format!("{label} storage schema version is invalid"),
                    )
                })?,
                Some(Value::String(s)) => s.trim().parse::<i64>().map_err(|_| {
                    RpcError::custom(
                        "MigrationRefused",
                        format!("{label} storage schema version is invalid"),
                    )
                })?,
                Some(_) => {
                    return Err(RpcError::custom(
                        "MigrationRefused",
                        format!("{label} storage schema version is invalid"),
                    ));
                }
            };
            if let Some(expected) = payload.get("expected").and_then(Value::as_i64) {
                if version != expected {
                    let msg = if backend == "postgres" {
                        format!(
                            "PostgreSQL schema version {version} does not match expected {expected}"
                        )
                    } else {
                        "SQLite source schema does not match the current version".to_string()
                    };
                    return Err(RpcError::custom("MigrationRefused", msg));
                }
            }
            Ok(json!(version))
        }
        "sqlite_to_pg_validate_table_columns" => {
            let table = req_str(payload, "table")?;
            let source_names = parse_str_list(payload, "source_names")?;
            let target_names = parse_str_list(payload, "target_names")?;
            let src_set: BTreeSet<&str> = source_names.iter().map(String::as_str).collect();
            let dst_set: BTreeSet<&str> = target_names.iter().map(String::as_str).collect();
            if src_set != dst_set {
                return Ok(json!({
                    "ok": false,
                    "mismatch_report": {
                        "status": "column_mismatch",
                        "source_columns": source_names,
                        "target_columns": target_names,
                    },
                    "error": "source and target columns differ for migration table",
                }));
            }
            let prepare_metadata = table == META_TABLE;
            if prepare_metadata
                && (target_names.len() != 2
                    || target_names[0] != "meta_key"
                    || target_names[1] != "meta_value")
            {
                return Err(RpcError::custom(
                    "MigrationRefused",
                    "storage_meta column contract is unexpected",
                ));
            }
            Ok(json!({
                "ok": true,
                "prepare_metadata": prepare_metadata,
            }))
        }
        "sqlite_to_pg_table_report" => {
            let columns = parse_str_list(payload, "columns")?;
            let src = DigestState::from_value(payload.get("source_digest"))?;
            let dst = DigestState::from_value(payload.get("target_digest"))?;
            let batches = payload.get("batches").and_then(Value::as_u64).unwrap_or(0);
            let rows_inserted = payload
                .get("rows_inserted")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let equal =
                src.rows == dst.rows && src.xor256 == dst.xor256 && src.sum256 == dst.sum256;
            Ok(json!({
                "equal": equal,
                "table_report": {
                    "status": if equal { "verified" } else { "mismatch" },
                    "columns": columns,
                    "source": src.to_value(),
                    "target": dst.to_value(),
                    "batches": batches,
                    "rows_inserted": rows_inserted,
                },
            }))
        }
        "sqlite_to_pg_fail_report" => {
            let mut report = payload
                .get("report")
                .cloned()
                .ok_or_else(|| RpcError::value_error("missing report"))?;
            let exc_type = req_str(payload, "exc_type")?;
            if let Some(obj) = report.as_object_mut() {
                obj.insert("status".into(), Value::String("failed".into()));
                obj.insert("cutover_ready".into(), Value::Bool(false));
                obj.insert(
                    "cutover_reason".into(),
                    Value::String("migration_failed".into()),
                );
                obj.insert("failed_at".into(), Value::String(utc_now_iso()));
                obj.insert("error".into(), json!({"type": exc_type}));
            }
            Ok(report)
        }
        "sqlite_to_pg_pg_lock_spec" => Ok(json!({
            "session_sql": [
                "SET LOCAL statement_timeout = 0",
                "SET LOCAL idle_in_transaction_session_timeout = 0",
                "SET LOCAL lock_timeout = 5000",
            ],
            "advisory_locks": [
                ["tofu.storage", "schema-migration"],
                ["tofu.storage", "sqlite-to-postgres"],
            ],
            "advisory_lock_labels": [
                "tofu.storage:schema-migration",
                "tofu.storage:sqlite-to-postgres",
            ],
        })),
        "sql_catalog" => Ok(json!({
            "pg_to_sqlite": {
                "show_read_only": "SHOW default_transaction_read_only",
                "backend_pid": "SELECT pg_backend_pid()",
                "peer_activity": "SELECT pid, application_name, state FROM pg_stat_activity WHERE datname=current_database() AND backend_type='client backend' ORDER BY pid",
                "session_timeouts": [
                    "SET LOCAL idle_in_transaction_session_timeout = 0",
                    "SET LOCAL statement_timeout = 0",
                ],
                "source_tables": "SELECT table_name FROM information_schema.tables WHERE table_schema='public' AND table_type='BASE TABLE' ORDER BY table_name",
                "source_columns": "SELECT column_name, data_type, udt_name, is_nullable, column_default, ordinal_position FROM information_schema.columns WHERE table_schema='public' AND table_name=%s ORDER BY ordinal_position",
                "source_pks": "SELECT kcu.column_name FROM information_schema.table_constraints tc JOIN information_schema.key_column_usage kcu ON kcu.constraint_name=tc.constraint_name AND kcu.constraint_schema=tc.constraint_schema WHERE tc.table_schema='public' AND tc.table_name=%s AND tc.constraint_type='PRIMARY KEY' ORDER BY kcu.ordinal_position",
                "relation_size": "SELECT pg_total_relation_size(c.oid), GREATEST(c.reltuples::bigint, 1) FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace WHERE n.nspname='public' AND c.relname=%s",
                "snapshot_version": "SELECT txid_current_snapshot(), version()",
                "sqlite_quick_check": "PRAGMA quick_check",
                "sqlite_table_count": "SELECT COUNT(*) FROM sqlite_master WHERE type='table'",
                "sqlite_table_names": "SELECT name FROM sqlite_master WHERE type='table'",
                "sqlite_wal_truncate": "PRAGMA wal_checkpoint(TRUNCATE)",
                "sqlite_shrink_memory": "PRAGMA shrink_memory",
                "sqlite_fk_check": "PRAGMA foreign_key_check",
                "sqlite_integrity_check": "PRAGMA integrity_check",
                "sqlite_dbstat": "SELECT COALESCE(SUM(pgsize), 0) FROM dbstat WHERE name=?",
                "sqlite_rebuild_fts": [
                    "DELETE FROM conversations_fts",
                    "INSERT INTO conversations_fts(rowid, search_text) SELECT rowid, search_text FROM conversations WHERE search_text IS NOT NULL AND search_text <> ''",
                ],
            },
            "sqlite_to_pg": {
                "sqlite_data_version": "PRAGMA data_version",
                "sqlite_query_only": "PRAGMA query_only",
                "sqlite_begin": "BEGIN",
                "sqlite_schema_version": "SELECT meta_value FROM storage_meta WHERE meta_key=?",
                "sqlite_user_tables": "SELECT name FROM sqlite_schema WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
                "sqlite_all_tables": "SELECT name FROM sqlite_schema WHERE type='table' ORDER BY name",
                "pg_schema_version": "SELECT meta_value FROM storage_meta WHERE meta_key=%s",
                "pg_advisory_lock": "SELECT pg_advisory_xact_lock(hashtext(%s), hashtext(%s)) AS locked",
                "pg_tables": "SELECT tablename AS name FROM pg_tables WHERE schemaname='public' ORDER BY tablename",
                "pg_columns": "SELECT column_name, udt_name FROM information_schema.columns WHERE table_schema=%s AND table_name=%s ORDER BY ordinal_position",
                "pg_meta_rows": "SELECT meta_key, meta_value FROM storage_meta ORDER BY meta_key",
                "pg_delete_meta": "DELETE FROM storage_meta",
                "pg_owned_sequences": "SELECT table_name, column_name, pg_get_serial_sequence(format('%%I.%%I', table_schema, table_name), column_name) AS sequence_name FROM information_schema.columns WHERE table_schema='public' AND table_name=ANY(%s) ORDER BY table_name, ordinal_position",
                "pg_setval": "SELECT setval(%s::regclass, %s, %s)",
            },
        })),
        _ => Err(RpcError::value_error(format!(
            "unknown scripts.migrate_sql op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pg_type_mapping_matches_contract() {
        assert_eq!(pg_sqlite_type("int8").unwrap(), "INTEGER");
        assert_eq!(pg_sqlite_type("bool").unwrap(), "INTEGER");
        assert_eq!(pg_sqlite_type("float4").unwrap(), "REAL");
        assert_eq!(pg_sqlite_type("jsonb").unwrap(), "TEXT");
        assert_eq!(pg_sqlite_type("timestamptz").unwrap(), "TEXT");
        assert_eq!(pg_sqlite_type("bytea").unwrap(), "BLOB");
        let err = pg_sqlite_type("numeric").unwrap_err();
        assert_eq!(err.error_type, "RuntimeError");
        assert!(err.message.contains("unsupported PostgreSQL type"));
    }

    #[test]
    fn python_float_formatting_matches_cpython() {
        assert_eq!(format_python_float(0.0).unwrap(), "0.0");
        assert_eq!(format_python_float(-0.0).unwrap(), "-0.0");
        assert_eq!(format_python_float(1.0).unwrap(), "1.0");
        assert_eq!(format_python_float(100.5).unwrap(), "100.5");
        assert_eq!(format_python_float(250.0).unwrap(), "250.0");
        assert_eq!(
            format_python_float(30_000_000_000.0).unwrap(),
            "30000000000.0"
        );
        assert_eq!(format_python_float(1e15).unwrap(), "1000000000000000.0");
        assert_eq!(format_python_float(1e16).unwrap(), "1e+16");
        assert_eq!(format_python_float(0.0001).unwrap(), "0.0001");
        assert_eq!(format_python_float(1e-5).unwrap(), "1e-05");
        assert_eq!(format_python_float(1.5e-5).unwrap(), "1.5e-05");
    }

    #[test]
    fn digest_is_order_independent_and_duplicate_sensitive() {
        let left = dispatch(
            "digest_rows_batch",
            &json!({"rows": [[1, "a"], [2, "b"], [1, "a"]]}),
        )
        .unwrap();
        let right = dispatch(
            "digest_rows_batch",
            &json!({"rows": [[1, "a"], [1, "a"], [2, "b"]]}),
        )
        .unwrap();
        assert_eq!(left, right);

        let missing_dup =
            dispatch("digest_rows_batch", &json!({"rows": [[1, "a"], [2, "b"]]})).unwrap();
        assert_ne!(left["rows"], missing_dup["rows"]);
        assert_ne!(left["sum_sha256"], missing_dup["sum_sha256"]);
    }

    #[test]
    fn digest_matches_exact_wire_encoding_for_all_types() {
        // Verify float 1.0 vs int 1 produce distinct encodings
        let int_row: Value = serde_json::from_str(r#"{"rows": [[1]]}"#).unwrap();
        let float_row: Value = serde_json::from_str(r#"{"rows": [[1.0]]}"#).unwrap();
        let d_int = dispatch("digest_rows_batch", &int_row).unwrap();
        let d_flt = dispatch("digest_rows_batch", &float_row).unwrap();
        assert_ne!(d_int["xor_sha256"], d_flt["xor_sha256"]);

        // Verify -0.0 preserves sign bit
        let pos_zero: Value = serde_json::from_str(r#"{"rows": [[0.0]]}"#).unwrap();
        let neg_zero: Value = serde_json::from_str(r#"{"rows": [[-0.0]]}"#).unwrap();
        assert_ne!(
            dispatch("digest_rows_batch", &pos_zero).unwrap()["xor_sha256"],
            dispatch("digest_rows_batch", &neg_zero).unwrap()["xor_sha256"]
        );

        // Verify None is 1 byte ('N')
        let null_row = dispatch("digest_rows_batch", &json!({"rows": [[null]]})).unwrap();
        assert_eq!(null_row["canonical_bytes"], 1);
    }

    #[test]
    fn u256_wrapping_addition_carries_and_wraps() {
        let mut a = U256([u64::MAX, u64::MAX, u64::MAX, u64::MAX]);
        a.wrapping_add_assign(U256([0, 0, 0, 1]));
        assert_eq!(a, U256([0, 0, 0, 0]));
        a.wrapping_add_assign(U256([0, 0, 0, u64::MAX]));
        a.wrapping_add_assign(U256([0, 0, 0, 2]));
        assert_eq!(a, U256([0, 0, 1, 1]));
    }

    #[test]
    fn dsn_tls_validation_handles_uri_and_kv() {
        assert!(dsn_uses_verified_tls(
            "postgresql://db.example/tofu?sslmode=verify-full"
        ));
        assert!(dsn_uses_verified_tls(
            "postgres://db.example/tofu?sslmode=require&sslmode=VERIFY-FULL"
        ));
        assert!(!dsn_uses_verified_tls(
            "postgresql://db.example/tofu?sslmode=require"
        ));
        assert!(dsn_uses_verified_tls(
            "host=db.example dbname=tofu sslmode='verify-full'"
        ));
        assert!(!dsn_uses_verified_tls("host=db.example sslmode=disable"));
    }

    #[test]
    fn recommended_fetch_rows_caps_wide_relations() {
        assert_eq!(
            recommended_fetch_rows(
                Some(10 * 1024 * 1024),
                Some(10_000),
                10_000,
                64 * 1024 * 1024,
                None
            ),
            10_000
        );
        assert_eq!(
            recommended_fetch_rows(
                Some(2 * 1024 * 1024 * 1024),
                Some(20_000),
                10_000,
                64 * 1024 * 1024,
                None
            ),
            64
        );
        assert_eq!(
            recommended_fetch_rows(
                Some(4 * 1024 * 1024 * 1024),
                Some(4_000),
                10_000,
                64 * 1024 * 1024,
                None
            ),
            8
        );
        assert_eq!(
            recommended_fetch_rows(None, Some(1), 10_000, 64 * 1024 * 1024, Some(64)),
            64
        );
    }

    #[test]
    fn verdict_and_sequence_setval_match_contract() {
        assert_eq!(
            migration_verdict(false, true, true, true, 0, 0).unwrap(),
            (
                "partial_verified",
                false,
                "only_selected_tables_were_copied"
            )
        );
        assert_eq!(
            migration_verdict(true, false, false, false, 0, 0).unwrap(),
            (
                "snapshot_verified",
                false,
                "source_writes_were_not_declared_quiesced"
            )
        );
        assert!(migration_verdict(true, true, true, false, 0, 0).is_err());
        assert!(migration_verdict(true, true, true, true, 1, 0).is_err());
        assert_eq!(
            migration_verdict(true, true, true, true, 0, 0).unwrap(),
            (
                "verified",
                true,
                "source_quiesced_and_server_default_read_only"
            )
        );

        assert_eq!(
            dispatch("sequence_setval_state", &json!({"maximum": null})).unwrap(),
            json!([1, false])
        );
        assert_eq!(
            dispatch("sequence_setval_state", &json!({"maximum": 0})).unwrap(),
            json!([1, false])
        );
        assert_eq!(
            dispatch("sequence_setval_state", &json!({"maximum": 42})).unwrap(),
            json!([42, true])
        );
    }

    #[test]
    fn canonicalize_row_and_ordered_tables() {
        let cols = json!([
            {"name": "payload", "postgres_type": "jsonb"},
            {"name": "active", "postgres_type": "bool"}
        ]);
        let res = dispatch(
            "canonicalize_row",
            &json!({"row": ["{\"b\": 2, \"a\": 1}", true], "columns": cols}),
        )
        .unwrap();
        assert_eq!(res, json!(["{\"a\":1,\"b\":2}", 1]));

        let bad = dispatch(
            "canonicalize_row",
            &json!({"row": ["{}", 2], "columns": cols}),
        )
        .unwrap_err();
        assert_eq!(bad.error_type, "MigrationRefused");

        assert_eq!(
            ordered_tables(&["users".into(), "storage_meta".into(), "alpha".into()]),
            vec!["storage_meta", "alpha", "users"]
        );
    }

    #[test]
    fn secret_detection_blocks_dsn_leak() {
        let report = json!({"nested": [{"detail": "secret-dsn-123"}]});
        assert!(report_contains_secret(&report, "secret-dsn-123"));
        assert!(!report_contains_secret(&report, "other-dsn"));
    }
}
