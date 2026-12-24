//! Pure-Rust `artifacts` domain module.
//!
//! Owns artifact metadata decoding/validation/sanitization/format detection,
//! response-file contract/ZIP/office validation & receipt/download shaping,
//! descriptor-snapshot path & stat verification, PDF print-HTML assembly &
//! script stripping, and presentation preview manifest/link sanitization.

mod core;
mod file_snapshot;
mod pdf_export;
mod preview;
mod response_assets;
mod response_files;

use serde_json::Value;

pub use file_snapshot::op_resolve_snapshot_path as resolve_snapshot_path;
pub use pdf_export::{op_build_print_html as build_print_html, strip_scripts};
pub use preview::op_page_payload as preview_page_payload;
pub use response_assets::{decode_published_image, validate_jpeg};
pub use response_files::{
    compute_file_info as response_file_info, decode_response_file_row,
    op_build_publish_receipt as build_publish_receipt, op_download_metadata as download_metadata,
    op_envelope as response_file_envelope, op_public_file_info as public_file_info,
    op_validate_publish_title as validate_publish_title,
};

pub(crate) fn opt_str<'a>(payload: &'a Value, key: &str) -> Option<&'a str> {
    payload.get(key).and_then(Value::as_str)
}

pub(crate) fn opt_i64(payload: &Value, key: &str) -> Option<i64> {
    payload.get(key).and_then(Value::as_i64)
}

pub(crate) fn opt_bool(payload: &Value, key: &str) -> Option<bool> {
    payload.get(key).and_then(Value::as_bool)
}

/// Escape `&`, `<`, `>`, `"`, `'` identically to Python's `html.escape(s, quote=True)`.
pub(crate) fn html_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Exact equivalent of Python's `lib.identity.require_user_id(value)`.
///
/// Accepts a positive JSON integer (`>= 1`) or a base-10 integer string parsing
/// to a positive integer (`>= 1`). Rejects booleans, floats, zero, negatives,
/// and non-numeric values.
#[cfg(test)]
pub(crate) fn parse_positive_user_id(value: Option<&Value>) -> Option<i64> {
    let v = value?;
    match v {
        Value::Number(n) => {
            let id = n.as_i64()?;
            if id > 0 {
                Some(id)
            } else {
                None
            }
        }
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return None;
            }
            let digits = trimmed.strip_prefix('+').unwrap_or(trimmed);
            if digits.is_empty()
                || digits.starts_with('_')
                || digits.ends_with('_')
                || digits.contains("__")
            {
                return None;
            }
            let mut clean = String::with_capacity(digits.len());
            for ch in digits.chars() {
                if ch.is_ascii_digit() {
                    clean.push(ch);
                } else if ch == '_' {
                    continue;
                } else {
                    return None;
                }
            }
            let id = clean.parse::<i64>().ok()?;
            if id > 0 {
                Some(id)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// POSIX `os.path.splitext` extension extraction (returns leading-dot extension or `""`).
#[cfg(test)]
pub(crate) fn posix_splitext_ext(path: &str) -> &str {
    let base = match path.rfind('/') {
        Some(idx) => &path[idx + 1..],
        None => path,
    };
    let Some(first_non_dot) = base.find(|c| c != '.') else {
        return "";
    };
    match base[first_non_dot..].rfind('.') {
        Some(rel_dot) => &base[first_non_dot + rel_dot..],
        None => "",
    }
}

/// Exact equivalent of Python's `pathlib.PurePosixPath(name).suffix`.
pub(crate) fn pathlib_suffix(path: &str) -> &str {
    let base = path.rsplit('/').next().unwrap_or(path);
    let Some(dot) = base.rfind('.') else {
        return "";
    };
    if dot == base.len() - 1 {
        return "";
    }
    let Some(first_non_dot) = base.find(|c| c != '.') else {
        return "";
    };
    if dot < first_non_dot {
        return "";
    }
    &base[dot..]
}

pub(crate) fn is_valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub(crate) fn is_lower_hex_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn helpers_match_python_semantics() {
        assert_eq!(
            html_escape("<a & \"b\" 'c'>"),
            "&lt;a &amp; &quot;b&quot; &#x27;c&#x27;&gt;"
        );
        assert_eq!(posix_splitext_ext("a/b/REPORT.MD"), ".MD");
        assert_eq!(posix_splitext_ext(".md"), "");
        assert_eq!(posix_splitext_ext(".hidden.md"), ".md");
        assert_eq!(pathlib_suffix("a."), "");
        assert_eq!(pathlib_suffix(".hidden"), "");
        assert_eq!(pathlib_suffix(".hidden.md"), ".md");
        assert_eq!(pathlib_suffix("a..b"), ".b");
        assert_eq!(pathlib_suffix("..."), "");
        assert_eq!(parse_positive_user_id(Some(&json!(7))), Some(7));
        assert_eq!(parse_positive_user_id(Some(&json!("42"))), Some(42));
        assert_eq!(parse_positive_user_id(Some(&json!(true))), None);
        assert_eq!(parse_positive_user_id(Some(&json!(0))), None);
        assert_eq!(parse_positive_user_id(Some(&json!(-1))), None);
        assert_eq!(parse_positive_user_id(Some(&json!(1.5))), None);
    }
}
