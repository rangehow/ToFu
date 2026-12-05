//! Pure-Rust knowledge domain module.

pub mod assets;
pub mod chunking;
pub mod enrichment;
pub mod indexed_document;
pub mod ingest;
pub mod ocr;
pub mod repository;
pub mod resource_policy;
#[cfg(unix)]
pub mod source_files;
pub mod search;
pub mod store_domain;
pub mod tables;
pub mod tokenize;
pub mod tool;
pub mod xml_lite;

use crate::error::{StudioError, StudioResult};
use base64::Engine as _;
use serde_json::Value;
use std::fs::File;
use std::io::{self, Cursor, Read, Seek, SeekFrom};

/// Streaming binary source backed either by an open temp file (`call_with_bytes`
/// handoff above 1 MiB) or an in-memory decoded slice. Keeps 200+ MiB archives
/// O(CD) in memory when used with `crate::zip_util::ZipReader`.
pub enum ByteSource {
    File(File),
    Mem(Cursor<Vec<u8>>),
}

impl ByteSource {
    /// Read up to `max_len` bytes starting from offset 0.
    pub fn read_prefix(&mut self, max_len: usize) -> io::Result<Vec<u8>> {
        self.seek(SeekFrom::Start(0))?;
        let mut buf = Vec::with_capacity(max_len.min(8192));
        self.take(max_len as u64).read_to_end(&mut buf)?;
        Ok(buf)
    }
}

impl Read for ByteSource {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            ByteSource::File(f) => f.read(buf),
            ByteSource::Mem(c) => c.read(buf),
        }
    }
}

impl Seek for ByteSource {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        match self {
            ByteSource::File(f) => f.seek(pos),
            ByteSource::Mem(c) => c.seek(pos),
        }
    }
}

/// Open a binary RPC payload from either a temp-file path or inline base64
/// without copying large temp files into RAM.
pub fn open_payload_source(
    payload: &Value,
    path_key: &str,
    b64_key: &str,
) -> StudioResult<ByteSource> {
    if let Some(p) = payload.get(path_key).and_then(Value::as_str) {
        if !p.is_empty() {
            let file = File::open(p)
                .map_err(|e| StudioError::os_error(format!("failed to open {p}: {e}")))?;
            return Ok(ByteSource::File(file));
        }
    }
    if let Some(b64) = payload.get(b64_key).and_then(Value::as_str) {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .map_err(|e| StudioError::value_error(format!("invalid base64 in {b64_key}: {e}")))?;
        return Ok(ByteSource::Mem(Cursor::new(bytes)));
    }
    Err(StudioError::value_error(format!(
        "missing required {path_key} or {b64_key}"
    )))
}

#[derive(Default)]
pub struct KnowledgeState;

pub const OPS: &[&str] = &[
    "knowledge_chunk_document",
    "knowledge_search_tokens",
    "knowledge_index_text",
    "knowledge_indexed_chunks",
    "knowledge_search_prepare_query",
    "knowledge_search_rank_and_select",
    "knowledge_detect_kind",
    "knowledge_extract_rtf",
    "knowledge_open_document_text",
    "knowledge_delimited_text",
    "knowledge_strip_repeated_pdf_margins",
    "knowledge_epub_extract_chapters",
    "knowledge_html_fallback_text",
    "knowledge_pdf_is_scanned",
    "knowledge_pdf_ocr_sections",
    "knowledge_ingest_finalize_doc_parser",
    "knowledge_row_to_document",
    "knowledge_public_document",
    "knowledge_rows_to_documents",
    "knowledge_public_documents",
    "knowledge_safe_source_name",
    "knowledge_merged_document_scope",
    "knowledge_sanitize_display_name",
    "knowledge_decode_document_assets",
    "knowledge_patch_media_metadata",
    "knowledge_plan_media_assets",
    "knowledge_finalize_media_evidence",
    "knowledge_filter_safe_basenames",
    "knowledge_verify_portable_original",
    "knowledge_validate_portable_receipt",
    "knowledge_build_visual_asset_row",
    "knowledge_build_portable_document",
    "knowledge_detect_image_mime",
    "knowledge_validate_image_header",
    "knowledge_validate_image_dimensions",
    "knowledge_proxy_text",
    "knowledge_pdf_check_embedded_rects",
    "knowledge_filter_ooxml_media_names",
    "knowledge_normalize_asset_record",
    "knowledge_tool_format_results",
    "knowledge_tool_build_display",
    "knowledge_tool_multimodal_envelope",
    "knowledge_enrichment_vision_prompt",
    "knowledge_enrichment_parse_stream_result",
    "knowledge_enrichment_build_asset_update",
    "knowledge_enrichment_validate_owner_page",
    "knowledge_lane_format_snapshot",
    "knowledge_repo_required_command_id",
    "knowledge_repo_validate_owner_query",
    "knowledge_repo_validate_owner_page",
    "knowledge_bounded_env_int",
    "knowledge_resolve_visual_budget",
    "knowledge_ocr_build_args",
    "knowledge_ocr_parse_completion",
];

pub fn dispatch(_state: &mut KnowledgeState, op: &str, payload: &Value) -> StudioResult<Value> {
    match op {
        "knowledge_chunk_document" => chunking::op_chunk_document(payload),
        "knowledge_search_tokens" => tokenize::op_search_tokens(payload),
        "knowledge_index_text" => tokenize::op_index_text(payload),
        "knowledge_indexed_chunks" => tokenize::op_indexed_chunks(payload),
        "knowledge_search_prepare_query" => search::op_prepare_query(payload),
        "knowledge_search_rank_and_select" => search::op_rank_and_select(payload),
        "knowledge_detect_kind" => ingest::op_detect_kind(payload),
        "knowledge_extract_rtf" => ingest::op_extract_rtf(payload),
        "knowledge_open_document_text" => ingest::op_open_document_text(payload),
        "knowledge_delimited_text" => ingest::op_delimited_text(payload),
        "knowledge_strip_repeated_pdf_margins" => ingest::op_strip_repeated_pdf_margins(payload),
        "knowledge_epub_extract_chapters" => ingest::op_epub_extract_chapters(payload),
        "knowledge_html_fallback_text" => ingest::op_html_fallback_text(payload),
        "knowledge_pdf_is_scanned" => ingest::op_pdf_is_scanned(payload),
        "knowledge_pdf_ocr_sections" => ingest::op_pdf_ocr_sections(payload),
        "knowledge_ingest_finalize_doc_parser" => ingest::op_finalize_doc_parser(payload),
        "knowledge_row_to_document" => store_domain::op_row_to_document(payload),
        "knowledge_public_document" => store_domain::op_public_document(payload),
        "knowledge_rows_to_documents" => store_domain::op_rows_to_documents(payload),
        "knowledge_public_documents" => store_domain::op_public_documents(payload),
        "knowledge_safe_source_name" => store_domain::op_safe_source_name(payload),
        "knowledge_merged_document_scope" => store_domain::op_merged_document_scope(payload),
        "knowledge_sanitize_display_name" => store_domain::op_sanitize_display_name(payload),
        "knowledge_decode_document_assets" => store_domain::op_decode_document_assets(payload),
        "knowledge_patch_media_metadata" => store_domain::op_patch_media_metadata(payload),
        "knowledge_plan_media_assets" => store_domain::op_plan_media_assets(payload),
        "knowledge_finalize_media_evidence" => store_domain::op_finalize_media_evidence(payload),
        "knowledge_filter_safe_basenames" => store_domain::op_filter_safe_basenames(payload),
        "knowledge_verify_portable_original" => store_domain::op_verify_portable_original(payload),
        "knowledge_validate_portable_receipt" => {
            store_domain::op_validate_portable_receipt(payload)
        }
        "knowledge_build_visual_asset_row" => store_domain::op_build_visual_asset_row(payload),
        "knowledge_build_portable_document" => store_domain::op_build_portable_document(payload),
        "knowledge_detect_image_mime" => assets::op_detect_image_mime(payload),
        "knowledge_validate_image_header" => assets::op_validate_image_header(payload),
        "knowledge_validate_image_dimensions" => assets::op_validate_image_dimensions(payload),
        "knowledge_proxy_text" => assets::op_proxy_text(payload),
        "knowledge_pdf_check_embedded_rects" => assets::op_pdf_check_embedded_rects(payload),
        "knowledge_filter_ooxml_media_names" => assets::op_filter_ooxml_media_names(payload),
        "knowledge_normalize_asset_record" => assets::op_normalize_asset_record(payload),
        "knowledge_tool_format_results" => tool::op_format_results(payload),
        "knowledge_tool_build_display" => tool::op_build_display(payload),
        "knowledge_tool_multimodal_envelope" => tool::op_multimodal_envelope(payload),
        "knowledge_enrichment_vision_prompt" => enrichment::op_vision_prompt(payload),
        "knowledge_enrichment_parse_stream_result" => enrichment::op_parse_stream_result(payload),
        "knowledge_enrichment_build_asset_update" => enrichment::op_build_asset_update(payload),
        "knowledge_enrichment_validate_owner_page" => enrichment::op_validate_owner_page(payload),
        "knowledge_lane_format_snapshot" => enrichment::op_lane_format_snapshot(payload),
        "knowledge_repo_required_command_id" => repository::op_required_command_id(payload),
        "knowledge_repo_validate_owner_query" => repository::op_validate_owner_query(payload),
        "knowledge_repo_validate_owner_page" => repository::op_validate_owner_page(payload),
        "knowledge_bounded_env_int" => resource_policy::op_bounded_env_int(payload),
        "knowledge_resolve_visual_budget" => resource_policy::op_resolve_visual_budget(payload),
        "knowledge_ocr_build_args" => ocr::op_build_args(payload),
        "knowledge_ocr_parse_completion" => ocr::op_parse_completion(payload),
        _ => Err(StudioError::value_error(format!(
            "unknown knowledge op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_all_ops_dispatched_and_prefixed() {
        let mut state = KnowledgeState;
        for &op in OPS {
            assert!(op.starts_with("knowledge_"), "op missing prefix: {op}");
            let res = dispatch(&mut state, op, &json!({}));
            if let Err(err) = res {
                assert!(
                    !err.message.contains("unknown knowledge op"),
                    "op in OPS not dispatched: {op}"
                );
            }
        }
    }
}
