//! Local-file `fetch_url` predicate and `read_files` dispatch redirect.

use std::path::Path;

use percent_encoding::percent_decode_str;
use serde_json::{json, Value};

use crate::error::RpcResult;

const MAX_NOTE_TARGET: usize = 160;

fn is_printable(s: &str) -> bool {
    !s.chars().any(|c| (c as u32) < 32 || (c as u32) == 127)
}

fn existing_file(candidate: &str) -> bool {
    Path::new(candidate).is_file()
}

fn py_repr_str(s: &str) -> String {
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
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// Minimal RFC-3986 split matching Python's `urllib.parse.urlsplit`.
fn split_uri(raw: &str) -> Option<(String, String, String, String, String)> {
    let mut rest = raw;
    let mut scheme = String::new();
    if let Some(colon) = rest.find(':') {
        let cand = &rest[..colon];
        let valid_scheme = !cand.is_empty()
            && cand.as_bytes()[0].is_ascii_alphabetic()
            && cand
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'));
        if valid_scheme {
            scheme = cand.to_ascii_lowercase();
            rest = &rest[colon + 1..];
        }
    }
    let mut fragment = String::new();
    if let Some(hash) = rest.find('#') {
        fragment = rest[hash + 1..].to_owned();
        rest = &rest[..hash];
    }
    let mut query = String::new();
    if let Some(q) = rest.find('?') {
        query = rest[q + 1..].to_owned();
        rest = &rest[..q];
    }
    let (netloc, path) = if let Some(after) = rest.strip_prefix("//") {
        let delim = after.find('/').unwrap_or(after.len());
        (after[..delim].to_owned(), after[delim..].to_owned())
    } else {
        (String::new(), rest.to_owned())
    };
    Some((scheme, netloc, path, query, fragment))
}

fn local_file_path(value: &str, home_dir: Option<&str>) -> Option<String> {
    let raw = value.trim();
    if raw.is_empty() || !is_printable(raw) {
        return None;
    }
    let (scheme, netloc, path, query, fragment) = split_uri(raw)?;
    if scheme == "file" {
        if !netloc.is_empty() && !netloc.eq_ignore_ascii_case("localhost") {
            return None;
        }
        if !query.is_empty() || !fragment.is_empty() {
            return None;
        }
        let decoded = percent_decode_str(&path).decode_utf8_lossy().into_owned();
        if !decoded.starts_with('/') || !is_printable(&decoded) {
            return None;
        }
        return Some(decoded);
    }
    if !scheme.is_empty() {
        return None;
    }
    if raw.starts_with("//") {
        return None;
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        let expanded = match home_dir {
            Some(h) if !h.is_empty() => format!("{}/{rest}", h.trim_end_matches('/')),
            _ => return None,
        };
        return if existing_file(&expanded) {
            Some(raw.to_owned())
        } else {
            None
        };
    }
    if !raw.starts_with('/') {
        return None;
    }
    if existing_file(raw) {
        Some(raw.to_owned())
    } else {
        None
    }
}

pub fn local_file_fetch_paths(fn_args: &Value, home_dir: Option<&str>) -> Option<Vec<String>> {
    let obj = fn_args.as_object()?;
    let urls = obj.get("urls");
    let targets: Vec<&str> = match urls {
        Some(Value::Array(arr)) if !arr.is_empty() => {
            let mut out = Vec::with_capacity(arr.len());
            for spec in arr {
                let t = match spec {
                    Value::Object(m) => m.get("url").and_then(Value::as_str)?,
                    Value::String(s) => s.as_str(),
                    _ => return None,
                };
                out.push(t);
            }
            out
        }
        Some(v)
            if !v.is_null()
                && !matches!(v, Value::Array(a) if a.is_empty())
                && !matches!(v, Value::String(s) if s.is_empty())
                && !matches!(v, Value::Bool(false)) =>
        {
            return None;
        }
        _ => {
            let single = obj.get("url").and_then(Value::as_str)?;
            vec![single]
        }
    };
    let mut paths = Vec::with_capacity(targets.len());
    for target in targets {
        paths.push(local_file_path(target, home_dir)?);
    }
    if paths.is_empty() {
        None
    } else {
        Some(paths)
    }
}

pub fn op_local_file_fetch_paths(payload: &Value) -> RpcResult<Value> {
    let fn_args = payload.get("fn_args").unwrap_or(&Value::Null);
    let home = payload.get("home_dir").and_then(Value::as_str);
    Ok(match local_file_fetch_paths(fn_args, home) {
        Some(paths) => json!(paths),
        None => Value::Null,
    })
}

pub fn op_redirect_local_file_fetch(payload: &Value) -> RpcResult<Value> {
    let fn_name = payload.get("fn_name").and_then(Value::as_str).unwrap_or("");
    let admitted = payload
        .get("read_files_admitted")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if fn_name != "fetch_url" || !admitted {
        return Ok(Value::Null);
    }
    let fn_args = payload.get("fn_args").unwrap_or(&Value::Null);
    let home = payload.get("home_dir").and_then(Value::as_str);
    let Some(paths) = local_file_fetch_paths(fn_args, home) else {
        return Ok(Value::Null);
    };
    let count = paths.len();
    let (args, dispatched) = if count == 1 {
        (
            json!({"path": paths[0]}),
            format!("read_files(path={})", py_repr_str(&paths[0])),
        )
    } else {
        let reads: Vec<Value> = paths.iter().map(|p| json!({"path": p})).collect();
        (
            json!({"reads": reads}),
            format!("read_files(reads=[{count} files])"),
        )
    };
    let obj = fn_args.as_object();
    let first = obj
        .and_then(|o| o.get("urls"))
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(|item| match item {
            Value::Object(m) => m.get("url").and_then(Value::as_str),
            Value::String(s) => Some(s.as_str()),
            _ => None,
        })
        .or_else(|| obj.and_then(|o| o.get("url")).and_then(Value::as_str))
        .unwrap_or("");
    let shown = if first.chars().count() > MAX_NOTE_TARGET {
        let prefix: String = first.chars().take(MAX_NOTE_TARGET - 3).collect();
        format!("{prefix}...")
    } else {
        first.to_owned()
    };
    let plural = if count > 1 { "s" } else { "" };
    let mut note = format!(
        "fetch_url with {count} local-file target{plural} \
         (first: {}) was dispatched as {dispatched}. \
         Local files are read from the workspace, not fetched over HTTP.",
        py_repr_str(&shown)
    );
    let has_extract = obj
        .and_then(|o| o.get("extract"))
        .map(|v| match v {
            Value::Null | Value::Bool(false) => false,
            Value::String(s) => !s.is_empty(),
            Value::Array(a) => !a.is_empty(),
            Value::Object(m) => !m.is_empty(),
            Value::Number(n) => n.as_f64().unwrap_or(0.0) != 0.0,
            Value::Bool(true) => true,
        })
        .unwrap_or(false);
    if has_extract {
        note.push_str(
            " `extract` does not apply to a local read; resend \
             read_files with a range to narrow the content.",
        );
    }
    Ok(json!(["read_files", args, note]))
}
