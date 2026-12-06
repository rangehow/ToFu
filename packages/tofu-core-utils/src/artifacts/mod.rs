//! Pure-Rust `artifacts` domain module (`art_*` RPC operations).
//!
//! Owns artifact metadata decoding/validation/sanitization/format detection,
//! inline markdown/HTML/SVG block scanning & code-region masking, response-file
//! contract/ZIP/office validation & receipt/download shaping, descriptor-snapshot
//! path & stat verification, PDF print-HTML assembly & script stripping,
//! presentation preview manifest/link sanitization, review lineage/command/view
//! validation, image worker metadata/envelope formatting, and SSE event shaping.

mod core;
mod events;
mod file_snapshot;
mod image_worker;
mod pdf_export;
mod preview;
mod response_assets;
mod response_files;
mod review;
mod scanner;

use serde_json::Value;

use crate::error::{CoreUtilsError, CoreUtilsResult};
use crate::rpc::RpcState;
pub use response_assets::decode_published_image;
pub use response_files::{compute_file_info as response_file_info, decode_response_file_row};

pub const OP_NAMES: &[&str] = &[
    // core
    "art_is_renderable_path",
    "art_detect_format",
    "art_row_to_meta",
    "art_presentation_format",
    "art_public_meta",
    "art_prepare_create",
    "art_finalize_create",
    "art_clamp_library_limit",
    // events
    "art_event_fields",
    // scanner
    "art_scan_lang_to_format",
    "art_scan_extract_title",
    "art_scan_detect_fenced_blocks",
    "art_scan_all_fence_spans",
    "art_scan_all_inline_code_spans",
    "art_scan_mask_code_regions",
    "art_scan_detect_bare_html_docs",
    "art_scan_extract_candidates",
    // response_files
    "art_response_file_contract",
    "art_safe_filename",
    "art_response_file_info",
    "art_public_file_info",
    "art_response_file_envelope",
    "art_validate_publish_title",
    "art_build_publish_receipt",
    "art_check_delivery_args",
    "art_decode_file_row",
    "art_download_metadata",
    // file_snapshot
    "art_resolve_snapshot_path",
    "art_verify_snapshot_stats",
    // pdf_export & markdown_view
    "art_markdown_fallback_html",
    "art_pdf_wrap_html",
    "art_pdf_strip_scripts",
    "art_pdf_build_print_html",
    "art_pdf_validate_result",
    // presentation_preview
    "art_preview_check_mime",
    "art_preview_pages_manifest",
    "art_preview_check_index",
    "art_preview_page_payload",
    // review
    "art_review_check_lineage_step",
    "art_review_build_view",
    "art_review_check_command",
    // image_validation_worker
    "art_image_build_info",
    "art_image_worker_envelope",
];

pub fn dispatch(_state: &mut RpcState, op: &str, payload: &Value) -> CoreUtilsResult<Value> {
    match op {
        // core
        "art_is_renderable_path" => core::op_is_renderable_path(payload),
        "art_detect_format" => core::op_detect_format(payload),
        "art_row_to_meta" => core::op_row_to_meta(payload),
        "art_presentation_format" => core::op_presentation_format(payload),
        "art_public_meta" => core::op_public_meta(payload),
        "art_prepare_create" => core::op_prepare_create(payload),
        "art_finalize_create" => core::op_finalize_create(payload),
        "art_clamp_library_limit" => core::op_clamp_library_limit(payload),
        // events
        "art_event_fields" => events::op_event_fields(payload),
        // scanner
        "art_scan_lang_to_format" => scanner::op_lang_to_format(payload),
        "art_scan_extract_title" => scanner::op_extract_title(payload),
        "art_scan_detect_fenced_blocks" => scanner::op_detect_fenced_blocks(payload),
        "art_scan_all_fence_spans" => scanner::op_all_fence_spans(payload),
        "art_scan_all_inline_code_spans" => scanner::op_all_inline_code_spans(payload),
        "art_scan_mask_code_regions" => scanner::op_mask_code_regions(payload),
        "art_scan_detect_bare_html_docs" => scanner::op_detect_bare_html_docs(payload),
        "art_scan_extract_candidates" => scanner::op_extract_candidates(payload),
        // response_files
        "art_response_file_contract" => response_files::op_contract(payload),
        "art_safe_filename" => response_files::op_safe_filename(payload),
        "art_response_file_info" => response_files::op_file_info(payload),
        "art_public_file_info" => response_files::op_public_file_info(payload),
        "art_response_file_envelope" => response_files::op_envelope(payload),
        "art_validate_publish_title" => response_files::op_validate_publish_title(payload),
        "art_build_publish_receipt" => response_files::op_build_publish_receipt(payload),
        "art_check_delivery_args" => response_files::op_check_delivery_args(payload),
        "art_decode_file_row" => response_files::op_decode_file_row(payload),
        "art_download_metadata" => response_files::op_download_metadata(payload),
        // file_snapshot
        "art_resolve_snapshot_path" => file_snapshot::op_resolve_snapshot_path(payload),
        "art_verify_snapshot_stats" => file_snapshot::op_verify_snapshot_stats(payload),
        // pdf_export & markdown_view
        "art_markdown_fallback_html" => pdf_export::op_markdown_fallback_html(payload),
        "art_pdf_wrap_html" => pdf_export::op_wrap_html(payload),
        "art_pdf_strip_scripts" => pdf_export::op_strip_scripts(payload),
        "art_pdf_build_print_html" => pdf_export::op_build_print_html(payload),
        "art_pdf_validate_result" => pdf_export::op_validate_result(payload),
        // presentation_preview
        "art_preview_check_mime" => preview::op_check_mime(payload),
        "art_preview_pages_manifest" => preview::op_pages_manifest(payload),
        "art_preview_check_index" => preview::op_check_index(payload),
        "art_preview_page_payload" => preview::op_page_payload(payload),
        // review
        "art_review_check_lineage_step" => review::op_check_lineage_step(payload),
        "art_review_build_view" => review::op_build_view(payload),
        "art_review_check_command" => review::op_check_command(payload),
        // image_validation_worker
        "art_image_build_info" => image_worker::op_build_info(payload),
        "art_image_worker_envelope" => image_worker::op_worker_envelope(payload),
        _ => Err(CoreUtilsError::value_error(format!(
            "unknown artifacts op: {op}"
        ))),
    }
}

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
    fn op_names_all_start_with_art_and_dispatch() {
        let mut state = RpcState::new();
        for &op in OP_NAMES {
            assert!(op.starts_with("art_"), "op must start with art_: {op}");
            // Unknown-op error must never trigger for registered op names.
            if let Err(err) = dispatch(&mut state, op, &json!({})) {
                assert!(
                    !err.message.starts_with("unknown artifacts op:"),
                    "registered op {op} fell through to unknown"
                );
            }
        }
    }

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
