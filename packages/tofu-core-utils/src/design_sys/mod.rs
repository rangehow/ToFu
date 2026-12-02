//! Pure-Rust `design_sys` domain module.

pub mod contact_sheet;
pub mod fonts;
pub mod store;
pub mod temporal_qa;
pub mod themes;
pub mod visual_qa;

use serde_json::Value;

use crate::error::{CoreUtilsError, CoreUtilsResult};
use crate::rpc::RpcState;

pub const OP_NAMES: &[&str] = &[
    // store
    "ds_store_constants",
    "ds_store_validate_ext",
    "ds_store_bytes",
    "ds_store_materialise",
    // contact sheet
    "ds_contact_sheet_layout",
    // fonts
    "ds_fonts_catalog",
    "ds_fonts_resolve",
    "ds_fonts_canonical_family",
    "ds_fonts_list",
    "ds_fonts_pairing",
    "ds_fonts_select_weight",
    "ds_fonts_install_alias",
    "ds_fonts_face_block",
    "ds_fonts_registry_summary",
    // themes
    "ds_themes_catalog",
    "ds_themes_classify_scenario",
    "ds_themes_default_id",
    "ds_themes_list",
    "ds_themes_bible_index",
    "ds_themes_design_bible_text",
    "ds_themes_prompt_block",
    "ds_themes_wcag_contrast",
    // temporal QA
    "ds_tqa_constants",
    "ds_tqa_prepare_plan",
    "ds_tqa_check_readiness",
    // visual QA
    "ds_vqa_constants",
    "ds_vqa_build_qa_prompt",
    "ds_vqa_input_sha256",
    "ds_vqa_prepare_frame",
    "ds_vqa_parse_findings",
    "ds_vqa_finalize_frame",
    "ds_vqa_prepare_compare",
    "ds_vqa_parse_compare",
    "ds_vqa_cache_load",
    "ds_vqa_cache_lookup",
    "ds_vqa_cache_remember",
    "ds_vqa_findings_text",
    "ds_vqa_composition_geometry",
];

pub fn dispatch(_state: &mut RpcState, op: &str, payload: &Value) -> CoreUtilsResult<Value> {
    match op {
        "ds_store_constants" => store::op_constants(),
        "ds_store_validate_ext" => store::op_validate_ext(payload),
        "ds_store_bytes" => store::op_store_bytes(payload),
        "ds_store_materialise" => store::op_materialise(payload),
        "ds_contact_sheet_layout" => contact_sheet::op_layout(payload),
        "ds_fonts_catalog" => fonts::op_catalog(),
        "ds_fonts_resolve" => fonts::op_resolve(payload),
        "ds_fonts_canonical_family" => fonts::op_canonical_family(payload),
        "ds_fonts_list" => fonts::op_list(payload),
        "ds_fonts_pairing" => fonts::op_pairing(payload),
        "ds_fonts_select_weight" => fonts::op_select_weight(payload),
        "ds_fonts_install_alias" => fonts::op_install_alias(payload),
        "ds_fonts_face_block" => fonts::op_face_block(payload),
        "ds_fonts_registry_summary" => fonts::op_registry_summary(),
        "ds_themes_catalog" => themes::op_catalog(),
        "ds_themes_classify_scenario" => themes::op_classify_scenario(payload),
        "ds_themes_default_id" => themes::op_default_id(payload),
        "ds_themes_list" => themes::op_list(payload),
        "ds_themes_bible_index" => themes::op_bible_index(payload),
        "ds_themes_design_bible_text" => themes::op_design_bible_text(payload),
        "ds_themes_prompt_block" => themes::op_prompt_block(payload),
        "ds_themes_wcag_contrast" => themes::op_wcag_contrast(payload),
        "ds_tqa_constants" => temporal_qa::op_constants(),
        "ds_tqa_prepare_plan" => temporal_qa::op_prepare_plan(payload),
        "ds_tqa_check_readiness" => temporal_qa::op_check_readiness(payload),
        "ds_vqa_constants" => visual_qa::op_constants(),
        "ds_vqa_build_qa_prompt" => visual_qa::op_build_qa_prompt(payload),
        "ds_vqa_input_sha256" => visual_qa::op_input_sha256(payload),
        "ds_vqa_prepare_frame" => visual_qa::op_prepare_frame(payload),
        "ds_vqa_parse_findings" => visual_qa::op_parse_findings(payload),
        "ds_vqa_finalize_frame" => visual_qa::op_finalize_frame(payload),
        "ds_vqa_prepare_compare" => visual_qa::op_prepare_compare(payload),
        "ds_vqa_parse_compare" => visual_qa::op_parse_compare(payload),
        "ds_vqa_cache_load" => visual_qa::op_cache_load(payload),
        "ds_vqa_cache_lookup" => visual_qa::op_cache_lookup(payload),
        "ds_vqa_cache_remember" => visual_qa::op_cache_remember(payload),
        "ds_vqa_findings_text" => visual_qa::op_findings_text(payload),
        "ds_vqa_composition_geometry" => visual_qa::op_composition_geometry(payload),
        _ => Err(CoreUtilsError::value_error(format!(
            "unknown design_sys op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_all_op_names_start_with_ds_and_dispatch() {
        let mut state = RpcState::new();
        for op in OP_NAMES {
            assert!(op.starts_with("ds_"), "op {op} must start with ds_");
        }
        assert!(dispatch(&mut state, "ds_fonts_catalog", &json!({})).is_ok());
        assert!(dispatch(&mut state, "ds_themes_catalog", &json!({})).is_ok());
        assert!(dispatch(&mut state, "ds_vqa_constants", &json!({})).is_ok());
        assert!(dispatch(&mut state, "ds_tqa_constants", &json!({})).is_ok());
        assert!(dispatch(&mut state, "ds_store_constants", &json!({})).is_ok());
        assert!(dispatch(&mut state, "ds_nonexistent", &json!({})).is_err());
    }
}
