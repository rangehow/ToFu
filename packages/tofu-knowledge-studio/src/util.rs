//! Shared pure-Rust helpers (Python-exact banker's rounding, path realpath,
//! byte payload decoding, Unicode scalar slicing, SHA-256 hex).

use crate::error::{StudioError, StudioResult};
use base64::Engine as _;
use serde_json::Value;
use std::fs;
use std::path::{Component, Path, PathBuf};

/// Python-exact round-half-to-even (`round(x, ndigits)`).
pub fn py_round(value: f64, ndigits: i32) -> f64 {
    if !value.is_finite() {
        return value;
    }
    let factor = 10f64.powi(ndigits);
    let scaled = value * factor;
    if !scaled.is_finite() {
        return value;
    }
    let rounded = scaled.round_ties_even();
    let out = rounded / factor;
    if out == 0.0 {
        0.0
    } else {
        out
    }
}

/// Python-exact fixed-precision decimal string (`f"{value:.{digits}f}"`)
/// using round-half-to-even.
pub fn py_fmt_fixed(value: f64, digits: usize) -> String {
    let r = py_round(value, digits as i32);
    format!("{r:.digits$}")
}

/// Compute lowercase hex SHA-256 of bytes (shared implementation).
pub use tofu_bytes_util::sha256_hex;

/// Slice a string by Unicode scalar indices (like Python `s[start:end]`).
pub fn char_slice(s: &str, start: usize, end: Option<usize>) -> &str {
    let mut byte_start = s.len();
    let mut byte_end = s.len();
    let mut seen_start = false;
    for (idx, (bpos, _)) in s.char_indices().enumerate() {
        if idx == start {
            byte_start = bpos;
            seen_start = true;
        }
        if let Some(e) = end {
            if idx == e {
                byte_end = bpos;
                break;
            }
        }
    }
    if !seen_start {
        return "";
    }
    if end.is_none() {
        byte_end = s.len();
    }
    if byte_start >= byte_end {
        ""
    } else {
        &s[byte_start..byte_end]
    }
}

/// Take up to `n` Unicode scalars from the start of `s` (like Python `s[:n]`).
pub fn char_prefix(s: &str, n: usize) -> &str {
    if n == 0 {
        return "";
    }
    match s.char_indices().nth(n) {
        Some((idx, _)) => &s[..idx],
        None => s,
    }
}

/// Take up to `n` Unicode scalars from the end of `s` (like Python `s[-n:]`).
pub fn char_suffix(s: &str, n: usize) -> &str {
    if n == 0 {
        return "";
    }
    let total = s.chars().count();
    if total <= n {
        return s;
    }
    match s.char_indices().nth(total - n) {
        Some((idx, _)) => &s[idx..],
        None => s,
    }
}

/// Python-equivalent `os.path.realpath` that resolves existing symlinks along
/// each component and lexically resolves non-existent trailing segments.
pub fn realpath_lenient(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(path)
    };
    if let Ok(canon) = fs::canonicalize(&abs) {
        return canon;
    }
    let mut cur = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::Prefix(p) => cur.push(p.as_os_str()),
            Component::RootDir => cur.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if let Ok(canon) = fs::canonicalize(&cur) {
                    cur = canon;
                }
                cur.pop();
            }
            Component::Normal(part) => {
                cur.push(part);
                if let Ok(canon) = fs::canonicalize(&cur) {
                    cur = canon;
                }
            }
        }
    }
    normalize_lexical(&cur)
}

/// Pure lexical path normalization (resolves `.` and `..` without hitting disk).
pub fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                None | Some(Component::ParentDir | Component::CurDir) => {
                    out.push("..");
                }
            },
            Component::Normal(part) => out.push(part),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

/// Load binary input from either a `"path"` (temp file handoff for large payloads)
/// or `"bytes_b64"` field in an RPC payload.
pub fn load_payload_bytes(payload: &Value, path_key: &str, b64_key: &str) -> StudioResult<Vec<u8>> {
    if let Some(p) = payload.get(path_key).and_then(Value::as_str) {
        if !p.is_empty() {
            return fs::read(p)
                .map_err(|e| StudioError::os_error(format!("failed to read {p}: {e}")));
        }
    }
    if let Some(b64) = payload.get(b64_key).and_then(Value::as_str) {
        return base64::engine::general_purpose::STANDARD
            .decode(b64)
            .map_err(|e| StudioError::value_error(format!("invalid base64 in {b64_key}: {e}")));
    }
    Err(StudioError::value_error(format!(
        "missing required {path_key} or {b64_key}"
    )))
}

/// Helper to read a required string field from JSON payload.
pub fn req_str<'a>(payload: &'a Value, key: &str) -> StudioResult<&'a str> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| StudioError::value_error(format!("missing string field '{key}'")))
}

/// Helper to read an optional string field from JSON payload.
pub fn opt_str<'a>(payload: &'a Value, key: &str) -> Option<&'a str> {
    payload.get(key).and_then(Value::as_str)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_py_round_half_to_even_and_non_finite() {
        assert_eq!(py_round(0.5, 0), 0.0);
        assert_eq!(py_round(1.5, 0), 2.0);
        assert_eq!(py_round(2.5, 0), 2.0);
        assert_eq!(py_round(3.5, 0), 4.0);
        assert_eq!(py_round(-0.5, 0).to_bits(), 0.0f64.to_bits());
        assert_eq!(py_round(125.0, -1), 120.0);
        assert_eq!(py_round(135.0, -1), 140.0);
        assert!(py_round(f64::NAN, 2).is_nan());
        assert_eq!(py_round(f64::INFINITY, 2), f64::INFINITY);
        assert_eq!(py_fmt_fixed(2.5, 0), "2");
        assert_eq!(py_fmt_fixed(3.5, 0), "4");
        assert_eq!(py_fmt_fixed(1.235, 2), "1.24");
    }

    #[test]
    fn test_char_slice_prefix_and_suffix_boundaries() {
        let s = "你好世界abc";
        assert_eq!(char_prefix(s, 0), "");
        assert_eq!(char_prefix(s, 2), "你好");
        assert_eq!(char_prefix(s, 99), s);
        assert_eq!(char_suffix(s, 0), "");
        assert_eq!(char_suffix(s, 4), "界abc");
        assert_eq!(char_suffix(s, 99), s);
        assert_eq!(char_slice(s, 1, Some(5)), "好世界a");
        assert_eq!(char_slice(s, 4, None), "abc");
        assert_eq!(char_slice(s, 5, Some(2)), "");
        assert_eq!(char_slice(s, 20, None), "");
    }

    #[test]
    fn test_normalize_lexical_and_realpath_lenient_resolve_parent_and_symlinks() {
        assert_eq!(normalize_lexical(Path::new("")), PathBuf::from("."));
        assert_eq!(
            normalize_lexical(Path::new("./a/./b/../c")),
            PathBuf::from("a/c")
        );
        // Regression: repeated leading `..` must preserve both parent hops instead of popping `..`.
        assert_eq!(
            normalize_lexical(Path::new("../../a")),
            PathBuf::from("../../a")
        );
        assert_eq!(
            normalize_lexical(Path::new("a/../../b")),
            PathBuf::from("../b")
        );
        // Regression: `..` at filesystem root must clamp at `/`, never emit `/..`.
        assert_eq!(
            normalize_lexical(Path::new("/a/../../b")),
            PathBuf::from("/b")
        );
        assert_eq!(normalize_lexical(Path::new("/..")), PathBuf::from("/"));

        let p = realpath_lenient(Path::new("/nonexistent_xyz_root/a/b/../c"));
        assert_eq!(p, PathBuf::from("/nonexistent_xyz_root/a/c"));

        #[cfg(unix)]
        {
            let tmp = std::env::temp_dir()
                .canonicalize()
                .unwrap()
                .join(format!("tofu-util-test-{}", uuid::Uuid::new_v4().simple()));
            let real_dir = tmp.join("real");
            let link_dir = tmp.join("link");
            fs::create_dir_all(&real_dir).unwrap();
            std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();
            let resolved = realpath_lenient(&link_dir.join("future/sub/../file.txt"));
            assert_eq!(resolved, real_dir.join("future/file.txt"));
            fs::remove_dir_all(&tmp).unwrap();
        }
    }

    #[test]
    fn test_load_payload_bytes_and_req_str_error_contracts() {
        let b64 = base64::engine::general_purpose::STANDARD.encode(b"payload-bytes");
        let loaded =
            load_payload_bytes(&serde_json::json!({"bytes_b64": b64}), "path", "bytes_b64")
                .expect("decode valid base64");
        assert_eq!(loaded, b"payload-bytes");

        let bad_b64 = load_payload_bytes(
            &serde_json::json!({"bytes_b64": "%%%"}),
            "path",
            "bytes_b64",
        )
        .unwrap_err();
        assert_eq!(bad_b64.error_type, "ValueError");
        assert!(bad_b64.message.contains("invalid base64 in bytes_b64"));

        let missing = load_payload_bytes(&serde_json::json!({}), "path", "bytes_b64").unwrap_err();
        assert_eq!(missing.error_type, "ValueError");
        assert_eq!(missing.message, "missing required path or bytes_b64");

        let missing_file = load_payload_bytes(
            &serde_json::json!({"path": "/nonexistent_tofu_util_payload_xyz.bin"}),
            "path",
            "bytes_b64",
        )
        .unwrap_err();
        assert_eq!(missing_file.error_type, "OSError");
        assert!(missing_file
            .message
            .contains("failed to read /nonexistent_tofu_util_payload_xyz.bin"));

        let obj_str = serde_json::json!({"k": "v"});
        assert_eq!(req_str(&obj_str, "k").unwrap(), "v");
        let obj_num = serde_json::json!({"k": 42});
        let req_err = req_str(&obj_num, "k").unwrap_err();
        assert_eq!(req_err.error_type, "ValueError");
        assert_eq!(req_err.message, "missing string field 'k'");
        assert_eq!(opt_str(&obj_str, "k"), Some("v"));
        assert_eq!(opt_str(&obj_num, "k"), None);
    }
}
