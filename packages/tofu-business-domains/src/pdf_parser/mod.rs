//! Pure-Rust PDF parser domain: structure extraction, layout adaptation,
//! page render planning, figure/table clip detection, math/markdown postprocessing,
//! page source classification, OCR TSV parsing, policy bounds, core metadata, and VLM helpers.

pub mod images_detect;
pub mod layout;
pub mod render;
pub mod structure;
pub mod text_and_misc;

use serde_json::Value;

use crate::error::RpcResult;

#[derive(Default)]
pub struct PdfParserState;

pub const OPS: &[&str] = &[
    // structure
    "pdf_extract_structure",
    // layout
    "pdf_page_layout_from_structure",
    "pdf_page_layouts_from_structure",
    // render
    "pdf_render_plan_page",
    "pdf_render_family_key",
    // images_detect
    "pdf_images_merge_rects",
    "pdf_images_parse_page_blocks",
    "pdf_images_is_body_text",
    "pdf_images_plan_clips",
    "pdf_images_check_continuation_top",
    "pdf_images_plan_continuation",
    // text, math, postprocess, page_source, ocr, core, policy, vlm, common
    "pdf_postprocess_math_blocks",
    "pdf_strip_manuscript_line_numbers",
    "pdf_cleanup_markdown",
    "pdf_text_truncate_with_marker",
    "pdf_text_clean_page",
    "pdf_text_assemble",
    "pdf_classify_page_text",
    "pdf_classify_page_blocks",
    "pdf_classify_structure",
    "pdf_route_pages",
    "pdf_routing_report",
    "pdf_require_translation_text",
    "pdf_ocr_validate_language",
    "pdf_ocr_parse_inventory",
    "pdf_ocr_parse_tsv",
    "pdf_core_compute_metadata",
    "pdf_policy_parse_timeout",
    "pdf_policy_bounds",
    "pdf_vlm_system_prompt",
    "pdf_vlm_parse_env_int",
    "pdf_vlm_plan_batches",
    "pdf_vlm_strip_fences",
    "pdf_vlm_call_timeout",
    "pdf_vlm_find_tasks",
    "pdf_vlm_expired_task_ids",
    "pdf_common_diagnose_failure",
    "pdf_common_parser_version",
    "pdf_resize_sniff_media_type",
];

pub fn dispatch(_state: &mut PdfParserState, op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "pdf_extract_structure" => structure::extract_structure(payload),
        "pdf_page_layout_from_structure" => layout::page_layout_from_structure(payload),
        "pdf_page_layouts_from_structure" => layout::page_layouts_from_structure(payload),
        "pdf_render_plan_page" => render::plan_page_render(payload),
        "pdf_render_family_key" => render::family_key_op(payload),
        _ if op.starts_with("pdf_images_") => images_detect::dispatch(op, payload),
        _ => text_and_misc::dispatch(op, payload),
    }
}
