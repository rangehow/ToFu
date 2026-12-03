//! Slides RPC operation handlers.

use std::collections::HashMap;

use serde_json::{json, Map, Value};

use crate::common::{RpcError, RpcResult};
use crate::rpc::{
    arr_slice, bool_field, f64_field, i64_field, str_field, str_field_or, string_vec, usize_field,
};
use crate::slides::{
    author, components, contracts, coverage, creative_plan, export_helpers, export_pptx,
    import_pptx, layout_qa, material, motion, patch, pptd, pptx_qa, recipe, render_html,
    review_context, richtext, theme_ops,
};

fn string_map(payload: &Value, key: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    if let Some(obj) = payload.get(key).and_then(Value::as_object) {
        for (k, v) in obj {
            if let Some(s) = v.as_str() {
                out.insert(k.clone(), s.to_string());
            }
        }
    }
    out
}

fn empty_obj() -> Value {
    Value::Object(Map::new())
}

pub(super) fn dispatch(op: &str, payload: &Value) -> Option<RpcResult<Value>> {
    let res: RpcResult<Value> = match op {
        // ── contracts ──
        "slides_contracts_normalise_page_count" => Ok(json!(
            contracts::normalise_slide_page_count(payload.get("value"))
        )),
        "slides_contracts_normalise_size" => {
            contracts::normalise_slide_size(payload.get("value")).map(|(w, h)| json!([w, h]))
        }
        "slides_contracts_bounded_request_text" => contracts::bounded_request_text(
            payload.get("value"),
            str_field_or(payload, "name", "field"),
            usize_field(payload, "maximum", 0),
            bool_field(payload, "required", false),
        )
        .map(Value::String),
        "slides_contracts_normalise_topic" => {
            contracts::normalise_slide_topic(payload.get("value")).map(Value::String)
        }
        "slides_contracts_normalise_material" => Ok(Value::String(
            contracts::normalise_slide_material(payload.get("value")),
        )),
        "slides_contracts_normalise_style" => {
            contracts::normalise_slide_style(payload.get("value")).map(Value::String)
        }
        "slides_contracts_normalise_model" => {
            contracts::normalise_slide_model(payload.get("value")).map(Value::String)
        }
        "slides_contracts_normalise_briefs" => {
            let max = usize_field(payload, "maximum", contracts::MAX_SLIDE_PAGES as usize);
            Ok(Value::Array(contracts::normalise_slide_briefs(
                payload.get("values"),
                max,
            )))
        }
        "slides_contracts_normalise_image_references" => {
            contracts::normalise_image_refs_json(payload.get("values"))
        }

        // ── material ──
        "slides_material_cards" => Ok(Value::Array(material::material_cards(str_field(
            payload, "text",
        )))),
        "slides_material_format_cards" => Ok(Value::String(material::format_material_cards(
            arr_slice(payload, "cards"),
        ))),
        "slides_material_evidence_numbers" => {
            let texts = string_vec(payload, "texts");
            Ok(json!(material::evidence_number_strings(&texts)))
        }

        // ── coverage ──
        "slides_coverage_references" => {
            let refs: Vec<String> = coverage::references(str_field(payload, "text"))
                .into_iter()
                .collect();
            Ok(json!(refs))
        }
        "slides_coverage_measured_numbers" => {
            let nums = coverage::measured_number_strings(str_field(payload, "text"));
            Ok(json!(nums))
        }
        "slides_coverage_figure_index" => Ok(coverage::figure_index(arr_slice(payload, "cards"))),
        "slides_coverage_content_page_capacity" => Ok(json!(coverage::content_page_capacity(
            i64_field(payload, "max_pages", 10)
        ))),
        "slides_coverage_inventory_prompt" => {
            let empty_map = Map::new();
            let figures = payload
                .get("figures")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map);
            Ok(Value::String(coverage::inventory_prompt(
                str_field(payload, "material_listing"),
                figures,
                str_field_or(payload, "lang", "zh"),
                i64_field(payload, "capacity", 8),
            )))
        }
        "slides_coverage_parse_inventory" => {
            let empty_map = Map::new();
            let figures = payload
                .get("figures")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map);
            coverage::parse_inventory(
                str_field(payload, "content"),
                arr_slice(payload, "cards"),
                figures,
                usize_field(payload, "capacity", 8),
            )
            .map(Value::Array)
        }
        "slides_coverage_shows_entry" => {
            let empty = empty_obj();
            let entry = payload.get("entry").unwrap_or(&empty);
            let texts = string_vec(payload, "texts");
            Ok(json!(coverage::shows_entry(entry, &texts)))
        }
        "slides_coverage_assign" => {
            let (assigned, errors) =
                coverage::assign_coverage(payload.get("coverage"), arr_slice(payload, "pages"));
            Ok(json!({"assigned": assigned, "errors": errors}))
        }

        // ── creative_plan ──
        "slides_creative_plan_normalise_deck" => {
            let empty = empty_obj();
            let outline = payload.get("outline").unwrap_or(&empty);
            Ok(creative_plan::normalise_deck_plan(outline))
        }
        "slides_creative_plan_page_packet" => {
            let empty = empty_obj();
            let brief = payload.get("brief").unwrap_or(&empty);
            Ok(Value::String(creative_plan::page_packet(
                brief,
                usize_field(payload, "page_index", 1),
                usize_field(payload, "total", 1),
                str_field(payload, "deck_title"),
            )))
        }

        // ── components ──
        "slides_components_expand" => {
            let empty = empty_obj();
            let page = payload.get("page").unwrap_or(&empty);
            components::expand_page_components(page).map(Value::Array)
        }

        // ── richtext ──
        "slides_richtext_has_markup" => {
            Ok(json!(richtext::has_rich_markup(str_field(payload, "text"))))
        }
        "slides_richtext_parse" => {
            let null_v = Value::Null;
            let empty = empty_obj();
            let text = payload.get("text").unwrap_or(&null_v);
            let theme = payload.get("theme").unwrap_or(&empty);
            Ok(Value::Array(richtext::parse_rich_text_json(text, theme)))
        }

        // ── pptd ──
        "slides_pptd_safe_rel" => {
            let null_v = Value::Null;
            pptd::safe_rel(
                str_field(payload, "root"),
                payload.get("rel").unwrap_or(&null_v),
            )
            .map(Value::String)
        }
        "slides_pptd_resolve_media" => {
            let null_v = Value::Null;
            pptd::resolve_media(
                str_field(payload, "deck_root"),
                payload.get("src").unwrap_or(&null_v),
            )
            .map(Value::String)
        }
        "slides_pptd_table_rows" => {
            let empty = empty_obj();
            let rows = pptd::table_rows(payload.get("element").unwrap_or(&empty));
            Ok(json!(rows))
        }
        "slides_pptd_resolve_color" => {
            let null_v = Value::Null;
            let empty = empty_obj();
            Ok(Value::String(pptd::resolve_color(
                payload.get("value").unwrap_or(&null_v),
                payload.get("theme").unwrap_or(&empty),
                str_field_or(payload, "default", "#1E293B"),
            )))
        }
        "slides_pptd_text_style" => {
            let empty = empty_obj();
            let res = pptd::text_style(
                payload.get("content").unwrap_or(&empty),
                payload.get("theme").unwrap_or(&empty),
            );
            Ok(Value::Object(res))
        }
        "slides_pptd_contrast_ratio" => Ok(json!(pptd::contrast_ratio(
            str_field(payload, "first"),
            str_field(payload, "second"),
        ))),
        "slides_pptd_element_backdrop_color" => {
            let null_v = Value::Null;
            let empty = empty_obj();
            Ok(Value::String(pptd::element_backdrop_color(
                payload.get("page_background").unwrap_or(&null_v),
                arr_slice(payload, "page_elements"),
                payload.get("element").unwrap_or(&empty),
                payload.get("theme").unwrap_or(&empty),
            )))
        }
        "slides_pptd_readable_text_colors" => {
            let empty = empty_obj();
            let (fg, muted) = pptd::readable_text_colors(
                payload.get("theme").unwrap_or(&empty),
                str_field(payload, "backdrop"),
            );
            Ok(json!([fg, muted]))
        }
        "slides_pptd_chart_series_palette" => {
            let empty = empty_obj();
            Ok(json!(pptd::chart_series_palette(
                payload.get("theme").unwrap_or(&empty),
                str_field_or(payload, "backdrop", "#FFFFFF"),
            )))
        }
        "slides_pptd_shared_value_max" => {
            let empty = empty_obj();
            Ok(json!(pptd::shared_value_max(
                arr_slice(payload, "page_elements"),
                payload.get("element").unwrap_or(&empty),
            )))
        }
        "slides_pptd_cell_content" => {
            let null_v = Value::Null;
            Ok(Value::Object(pptd::cell_content(
                payload.get("cell").unwrap_or(&null_v),
            )))
        }
        "slides_pptd_table_style" => {
            let null_v = Value::Null;
            let empty = empty_obj();
            Ok(Value::Object(pptd::table_style(
                payload.get("style_ref").unwrap_or(&null_v),
                payload.get("theme").unwrap_or(&empty),
            )))
        }
        "slides_pptd_validate_deck" => {
            let empty = empty_obj();
            Ok(json!(pptd::validate_deck(
                payload.get("deck").unwrap_or(&empty)
            )))
        }

        // ── motion ──
        "slides_motion_targets" => Ok(json!(motion::motion_targets(
            arr_slice(payload, "elements"),
            str_field(payload, "target"),
            bool_field(payload, "emphasis", false),
        ))),
        "slides_motion_validate_page" => {
            let null_v = Value::Null;
            Ok(json!(motion::validate_page_motion(
                payload.get("motion").unwrap_or(&null_v),
                arr_slice(payload, "elements"),
                str_field_or(payload, "where", "page"),
            )))
        }
        "slides_motion_build_deck_plan" => Ok(motion::build_deck_motion_plan(
            arr_slice(payload, "slides"),
            bool_field(payload, "transitions", true),
        )),

        // ── patch ──
        "slides_patch_apply_ops" => {
            let empty = empty_obj();
            Ok(patch::apply_ops(
                str_field(payload, "deck_root"),
                payload.get("raw").unwrap_or(&empty),
                arr_slice(payload, "ops"),
            ))
        }

        // ── render_html ──
        "slides_render_html_gradient_css" => {
            let empty = empty_obj();
            Ok(Value::String(render_html::gradient_css(
                payload.get("fill").unwrap_or(&empty),
                payload.get("theme").unwrap_or(&empty),
            )))
        }
        "slides_render_html_rich_html" => {
            let empty = empty_obj();
            Ok(Value::String(render_html::rich_html(
                str_field(payload, "text"),
                payload.get("theme").unwrap_or(&empty),
            )))
        }
        "slides_render_html_cell_style" => {
            let null_v = Value::Null;
            let empty_map = Map::new();
            let empty = empty_obj();
            let tstyle = payload
                .get("tstyle")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map);
            Ok(Value::Object(render_html::cell_style(
                payload.get("cell").unwrap_or(&null_v),
                usize_field(payload, "row", 0),
                usize_field(payload, "col", 0),
                usize_field(payload, "rows", 0),
                usize_field(payload, "cols", 0),
                tstyle,
                payload.get("theme").unwrap_or(&empty),
            )))
        }
        "slides_render_html_collect_raw_families" => {
            let empty = empty_obj();
            Ok(json!(render_html::collect_raw_families(
                payload.get("deck").unwrap_or(&empty)
            )))
        }
        "slides_render_html_page" => {
            let empty = empty_obj();
            let font_map = string_map(payload, "font_family_map");
            Ok(render_html::render_page_html(
                i64_field(payload, "deck_width", pptd::DEFAULT_WIDTH),
                i64_field(payload, "deck_height", pptd::DEFAULT_HEIGHT),
                str_field(payload, "deck_root"),
                payload.get("theme").unwrap_or(&empty),
                payload.get("page").unwrap_or(&empty),
                &font_map,
                str_field(payload, "chart_font"),
                str_field(payload, "fonts_css"),
            ))
        }

        // ── layout_qa ──
        "slides_layout_measure_js" => Ok(Value::String(layout_qa::MEASURE_JS.to_string())),
        "slides_layout_page_findings" => Ok(Value::Array(layout_qa::page_findings(
            arr_slice(payload, "records"),
            usize_field(payload, "page_index", 1),
            f64_field(payload, "tolerance", 4.0),
            arr_slice(payload, "occluders"),
            arr_slice(payload, "shapes"),
            arr_slice(payload, "graphics"),
            arr_slice(payload, "charts"),
            str_field(payload, "page_background"),
            arr_slice(payload, "targets"),
        ))),
        "slides_layout_contrast_shortfall" => {
            let null_v = Value::Null;
            let got = layout_qa::contrast_shortfall(
                payload.get("colour").unwrap_or(&null_v),
                payload.get("background").unwrap_or(&null_v),
                f64_field(payload, "size", 16.0),
                bool_field(payload, "bold", false),
            );
            Ok(match got {
                Some((r, m)) => json!([r, m]),
                None => Value::Null,
            })
        }
        "slides_layout_cell_contrast" => Ok(Value::Array(layout_qa::cell_contrast(
            arr_slice(payload, "cells"),
            usize_field(payload, "page_index", 1),
        ))),
        "slides_layout_table_overflow" => Ok(Value::Array(layout_qa::table_overflow(
            arr_slice(payload, "tables"),
            usize_field(payload, "page_index", 1),
            f64_field(payload, "tolerance", 4.0),
        ))),
        "slides_layout_text_over_table" => Ok(Value::Array(layout_qa::text_over_table(
            arr_slice(payload, "records"),
            arr_slice(payload, "tables"),
            usize_field(payload, "page_index", 1),
            f64_field(payload, "tolerance", 4.0),
        ))),
        "slides_layout_sketched_plots" => {
            let empty = empty_obj();
            Ok(Value::Array(layout_qa::sketched_plots(
                payload.get("page_data").unwrap_or(&empty),
                usize_field(payload, "page_index", 1),
            )))
        }
        "slides_layout_page_line_breaks" => Ok(Value::Array(layout_qa::page_line_breaks(
            arr_slice(payload, "records"),
            usize_field(payload, "page_index", 1),
        ))),
        "slides_layout_analyze_measurement" => {
            let empty = empty_obj();
            Ok(layout_qa::analyze_page_measurement(
                payload.get("measurement").unwrap_or(&empty),
                payload.get("page_raw").unwrap_or(&empty),
                usize_field(payload, "page_index", 1),
                f64_field(payload, "tolerance", 4.0),
            ))
        }
        "slides_layout_heading_ids" => Ok(json!(layout_qa::heading_ids(arr_slice(
            payload, "elements"
        )))),
        "slides_layout_with_line_breaks" => {
            let counts: Vec<i64> = arr_slice(payload, "counts")
                .iter()
                .filter_map(Value::as_i64)
                .collect();
            Ok(Value::String(layout_qa::with_line_breaks(
                str_field(payload, "text"),
                &counts,
            )))
        }
        "slides_layout_line_break_repairs" => {
            let empty = empty_obj();
            Ok(Value::Object(layout_qa::line_break_repairs(
                payload.get("page_data").unwrap_or(&empty),
                arr_slice(payload, "breaks"),
            )))
        }
        "slides_layout_relayout_repairs" => {
            let empty = empty_obj();
            Ok(Value::Object(layout_qa::relayout_repairs(
                payload.get("page_data").unwrap_or(&empty),
                arr_slice(payload, "findings"),
                i64_field(payload, "page_height", pptd::DEFAULT_HEIGHT),
                str_field(payload, "move_dir"),
            )))
        }
        "slides_layout_apply_relayout" => {
            let empty = empty_obj();
            Ok(layout_qa::apply_relayout(
                payload.get("page_data").unwrap_or(&empty),
                payload.get("repairs").unwrap_or(&empty),
            ))
        }
        "slides_layout_findings_text" => Ok(Value::String(layout_qa::findings_text(
            arr_slice(payload, "findings"),
            payload.get("page_data").filter(|v| !v.is_null()),
        ))),

        // ── review_context ──
        "slides_review_context_build" => {
            let empty = empty_obj();
            let page_index = payload.get("page_index").and_then(Value::as_i64);
            let number_sources = payload.get("number_sources").and_then(Value::as_array);
            let page_texts: Option<Vec<String>> = payload
                .get("page_texts")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .map(|v| v.as_str().unwrap_or("").to_string())
                        .collect()
                });
            Ok(Value::String(review_context::build_review_context(
                payload.get("outline").unwrap_or(&empty),
                page_index,
                str_field(payload, "request"),
                number_sources.map(|v| v.as_slice()),
                page_texts.as_deref(),
            )))
        }

        // ── theme_ops ──
        "slides_theme_valid_palette_value" => {
            Ok(json!(theme_ops::valid_palette_value(payload.get("value"))))
        }
        "slides_theme_build_tokens" => {
            let empty_map = Map::new();
            let colors = payload
                .get("colors")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map);
            Ok(theme_ops::build_theme_tokens(
                colors,
                str_field(payload, "display_family"),
                str_field(payload, "body_family"),
                str_field(payload, "latin_family"),
            ))
        }
        "slides_theme_validate_palette_colors" => Ok(json!(theme_ops::validate_palette_colors(
            payload.get("colors"),
            bool_field(payload, "enforce_max", false),
        ))),
        "slides_theme_validate_font_roles" => Ok(json!(theme_ops::validate_font_roles(
            payload.get("fonts"),
            bool_field(payload, "require_non_empty", false),
        ))),
        "slides_theme_apply_manifest_mutation" => {
            let empty = empty_obj();
            let colors = payload.get("colors").and_then(Value::as_object);
            let resolved_fonts = payload.get("resolved_fonts").and_then(Value::as_object);
            Ok(theme_ops::apply_manifest_theme_mutation(
                payload.get("manifest").unwrap_or(&empty),
                payload.get("theme_tokens").filter(|v| !v.is_null()),
                colors,
                resolved_fonts,
            ))
        }

        // ── author ──
        "slides_author_visible_text_values" => {
            let empty = empty_obj();
            Ok(json!(author::visible_text_values(
                payload.get("data").unwrap_or(&empty)
            )))
        }
        "slides_author_brief_evidence_text" => {
            let empty = empty_obj();
            Ok(Value::String(author::brief_evidence_text(
                payload.get("brief").unwrap_or(&empty),
            )))
        }
        "slides_author_legibility_findings" => {
            let empty = empty_obj();
            Ok(json!(author::legibility_findings(
                i64_field(payload, "deck_width", pptd::DEFAULT_WIDTH),
                payload.get("theme").unwrap_or(&empty),
                arr_slice(payload, "elements"),
            )))
        }
        "slides_author_raise_to_legibility_floor" => {
            let empty = empty_obj();
            Ok(author::raise_to_legibility_floor_data(
                i64_field(payload, "deck_width", pptd::DEFAULT_WIDTH),
                payload.get("theme").unwrap_or(&empty),
                payload.get("data").unwrap_or(&empty),
            ))
        }
        "slides_author_validate_page_data" => {
            let empty = empty_obj();
            let size = payload
                .get("deck_size")
                .and_then(Value::as_array)
                .filter(|a| a.len() == 2)
                .map(|a| {
                    [
                        a[0].as_i64().unwrap_or(pptd::DEFAULT_WIDTH),
                        a[1].as_i64().unwrap_or(pptd::DEFAULT_HEIGHT),
                    ]
                })
                .unwrap_or([pptd::DEFAULT_WIDTH, pptd::DEFAULT_HEIGHT]);
            Ok(json!(author::validate_page_data(
                str_field(payload, "deck_title"),
                size,
                payload.get("deck_theme").unwrap_or(&empty),
                str_field(payload, "deck_root"),
                str_field(payload, "page_path"),
                payload.get("data").unwrap_or(&empty),
                payload.get("brief").filter(|v| !v.is_null()),
                str_field_or(payload, "lang", "zh"),
            )))
        }
        "slides_author_text_number_findings" => {
            let empty = empty_obj();
            Ok(json!(author::text_number_findings(
                payload.get("brief").unwrap_or(&empty),
                payload.get("data").unwrap_or(&empty),
                i64_field(payload, "total", 0),
            )))
        }
        "slides_author_coverage_findings" => {
            let empty = empty_obj();
            Ok(json!(author::coverage_findings(
                payload.get("brief").unwrap_or(&empty),
                payload.get("data").unwrap_or(&empty),
            )))
        }
        "slides_author_series_colour_findings" => {
            let empty = empty_obj();
            Ok(json!(author::series_colour_findings(
                payload.get("data").unwrap_or(&empty),
            )))
        }
        "slides_author_brief_fidelity_findings" => {
            let empty = empty_obj();
            Ok(json!(author::brief_fidelity_findings(
                payload.get("brief").unwrap_or(&empty),
                payload.get("data").unwrap_or(&empty),
                i64_field(payload, "total", 0),
            )))
        }
        "slides_author_claim_number_findings" => {
            let empty = empty_obj();
            Ok(json!(author::claim_number_findings(
                payload.get("seed").unwrap_or(&empty),
                payload.get("data").unwrap_or(&empty),
            )))
        }
        "slides_author_extract_yaml" => Ok(Value::String(author::extract_yaml(str_field(
            payload, "content",
        )))),
        "slides_author_shared_prompt_prefix" => {
            Ok(Value::String(author::shared_author_prompt_prefix(
                str_field(payload, "deck_title"),
                i64_field(payload, "deck_width", pptd::DEFAULT_WIDTH),
                i64_field(payload, "deck_height", pptd::DEFAULT_HEIGHT),
                i64_field(payload, "total", 1),
                str_field(payload, "theme_block"),
                str_field(payload, "bible_excerpt"),
                str_field(payload, "cheatsheet"),
                str_field_or(payload, "lang", "zh"),
            )))
        }
        "slides_author_build_prompt" => {
            let empty = empty_obj();
            let image_urls = string_vec(payload, "image_urls");
            let extra_vec: Option<Vec<String>> = payload
                .get("extra_findings")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .map(|v| v.as_str().unwrap_or("").to_string())
                        .collect()
                });
            let seed_yaml = payload.get("seed_yaml").and_then(Value::as_str);
            Ok(Value::String(author::build_prompt(
                str_field(payload, "deck_title"),
                i64_field(payload, "deck_width", pptd::DEFAULT_WIDTH),
                i64_field(payload, "deck_height", pptd::DEFAULT_HEIGHT),
                payload.get("brief").unwrap_or(&empty),
                usize_field(payload, "page_index", 1),
                usize_field(payload, "total", 1),
                str_field(payload, "theme_block"),
                str_field(payload, "bible_excerpt"),
                str_field(payload, "cheatsheet"),
                &image_urls,
                str_field_or(payload, "lang", "zh"),
                extra_vec.as_deref(),
                seed_yaml,
            )))
        }
        "slides_author_input_sha256" => Ok(Value::String(author::author_page_input_sha256(
            str_field(payload, "prompt"),
            str_field(payload, "model"),
            i64_field(payload, "max_rounds", author::MAX_ROUNDS),
        ))),
        "slides_author_edit_page_prompt" => Ok(Value::String(author::edit_page_prompt(
            str_field(payload, "deck_title"),
            i64_field(payload, "deck_width", pptd::DEFAULT_WIDTH),
            i64_field(payload, "deck_height", pptd::DEFAULT_HEIGHT),
            usize_field(payload, "page_index", 1),
            str_field(payload, "current_yaml"),
            str_field(payload, "instruction"),
            str_field(payload, "theme_block"),
            str_field(payload, "bible"),
            str_field(payload, "cheatsheet"),
            str_field_or(payload, "lang", "zh"),
        ))),
        "slides_author_fallback_page_data" => {
            let empty = empty_obj();
            Ok(author::fallback_page_data(
                str_field(payload, "deck_title"),
                i64_field(payload, "deck_width", pptd::DEFAULT_WIDTH),
                i64_field(payload, "deck_height", pptd::DEFAULT_HEIGHT),
                payload.get("brief").unwrap_or(&empty),
            ))
        }

        // ── recipe ──
        "slides_recipe_build_outline_prompt" => Ok(Value::String(recipe::build_outline_prompt(
            str_field(payload, "topic"),
            str_field_or(payload, "lang", "zh"),
            usize_field(payload, "max_pages", 10),
            str_field(payload, "scenarios_doc"),
            str_field(payload, "themes_doc"),
            str_field(payload, "audience_guidance"),
            str_field(payload, "style_hint"),
            str_field(payload, "research_doc"),
            str_field(payload, "research_as_of"),
            str_field(payload, "material"),
            str_field(payload, "coverage"),
        ))),
        "slides_recipe_outline_json" => {
            let empty = empty_obj();
            recipe::outline_json(
                str_field(payload, "content"),
                payload.get("usage").unwrap_or(&empty),
            )
        }
        "slides_recipe_outline_candidate" => {
            let empty = empty_obj();
            let known = string_vec(payload, "known_scenarios");
            recipe::outline_candidate(
                str_field(payload, "content"),
                str_field(payload, "topic"),
                payload.get("research").unwrap_or(&empty),
                usize_field(payload, "maximum", 10),
                payload.get("usage").unwrap_or(&empty),
                &known,
                str_field_or(payload, "fallback_scenario", "business"),
            )
        }
        "slides_recipe_outline_errors_core" => {
            let empty = empty_obj();
            Ok(recipe::outline_errors_core(
                payload.get("research").unwrap_or(&empty),
                payload.get("artifact").unwrap_or(&empty),
            ))
        }
        "slides_recipe_outline_score" => {
            let empty = empty_obj();
            Ok(json!(recipe::outline_score(
                payload.get("candidate").unwrap_or(&empty)
            )))
        }
        "slides_recipe_outline_digest" => {
            let empty = empty_obj();
            Ok(recipe::outline_digest(
                payload.get("candidate").unwrap_or(&empty),
            ))
        }
        "slides_recipe_coverage_prompt_block" => {
            let empty = empty_obj();
            Ok(Value::String(recipe::coverage_prompt_block(
                payload.get("coverage").unwrap_or(&empty),
            )))
        }
        "slides_recipe_slug" => {
            let null_v = Value::Null;
            Ok(Value::String(recipe::slug(
                payload.get("value").unwrap_or(&null_v),
            )))
        }
        "slides_recipe_author_page_name" => {
            let empty = empty_obj();
            Ok(Value::String(recipe::author_page_name(
                usize_field(payload, "index", 1),
                payload.get("brief").unwrap_or(&empty),
            )))
        }
        "slides_recipe_gate_author" => {
            let empty = empty_obj();
            Ok(json!(recipe::gate_author(
                payload.get("artifact").unwrap_or(&empty)
            )))
        }
        "slides_recipe_remote_asset_name" => Ok(Value::String(recipe::remote_asset_name(
            str_field(payload, "url"),
        ))),
        "slides_recipe_remote_paths_in_deck" => Ok(json!(recipe::remote_paths_in_deck(arr_slice(
            payload, "pages"
        )))),
        "slides_recipe_gate_render" => {
            let empty = empty_obj();
            Ok(json!(recipe::gate_render(
                usize_field(payload, "expected", 0),
                payload.get("artifact").unwrap_or(&empty),
            )))
        }
        "slides_recipe_gate_layout_qa" => {
            let empty = empty_obj();
            Ok(json!(recipe::gate_layout_qa(
                payload.get("artifact").unwrap_or(&empty)
            )))
        }
        "slides_recipe_page_review_evidence" => {
            let empty = empty_obj();
            Ok(recipe::page_review_evidence(
                payload.get("research").unwrap_or(&empty),
                payload.get("outline").unwrap_or(&empty),
                usize_field(payload, "page_index", 1),
                payload.get("page_data").unwrap_or(&empty),
                i64_field(payload, "total", 0),
            ))
        }
        "slides_recipe_page_numbers" => {
            let empty = empty_obj();
            Ok(json!(recipe::page_numbers(
                payload.get("page_data").unwrap_or(&empty)
            )))
        }
        "slides_recipe_dropped_numbers" => {
            let empty = empty_obj();
            Ok(json!(recipe::dropped_numbers(
                payload.get("seed_data").unwrap_or(&empty),
                payload.get("candidate_data").unwrap_or(&empty),
                str_field(payload, "feedback"),
            )))
        }
        "slides_recipe_actionable_visual_findings" => {
            let empty = empty_obj();
            Ok(Value::Array(recipe::actionable_visual_findings(
                payload.get("result").unwrap_or(&empty),
            )))
        }
        "slides_recipe_visual_score" => {
            let (b, m) = recipe::visual_score(arr_slice(payload, "findings"));
            Ok(json!([b, m]))
        }
        "slides_recipe_gate_visual_qa" => {
            let empty = empty_obj();
            Ok(json!(recipe::gate_visual_qa(
                payload.get("artifact").unwrap_or(&empty)
            )))
        }
        "slides_recipe_safe_name" => Ok(Value::String(recipe::safe_name(str_field(
            payload, "title",
        )))),
        "slides_recipe_build_deck_quality_summary" => {
            let empty = empty_obj();
            Ok(recipe::build_deck_quality_summary(
                payload.get("author").unwrap_or(&empty),
                payload.get("research").unwrap_or(&empty),
                payload.get("layout_qa").unwrap_or(&empty),
                payload.get("qa").unwrap_or(&empty),
            ))
        }

        // ── export_helpers ──
        "slides_export_sample_svg_path" => {
            let pts = export_helpers::sample_svg_path(
                str_field(payload, "d"),
                usize_field(payload, "per_curve", 8),
            );
            Ok(json!(pts))
        }
        "slides_export_sample_smooth_line" => {
            let mut pts: Vec<[f64; 2]> = Vec::new();
            for item in arr_slice(payload, "points") {
                if let Some(pair) = item.as_array() {
                    if pair.len() >= 2 {
                        if let (Some(x), Some(y)) = (pair[0].as_f64(), pair[1].as_f64()) {
                            pts.push([x, y]);
                            continue;
                        }
                    }
                }
                return Some(Err(RpcError::value_error(
                    "sample_smooth_line expects list of [x, y] pairs",
                )));
            }
            Ok(json!(export_helpers::sample_smooth_line(&pts)))
        }
        "slides_export_collect_font_usage" => {
            let empty = empty_obj();
            let font_map = string_map(payload, "font_map");
            Ok(export_helpers::collect_font_usage(
                payload.get("deck").unwrap_or(&empty),
                &font_map,
                str_field(payload, "chart_font"),
            ))
        }
        "slides_export_pptx" => export_pptx::write_pptx_package(payload),

        // ── pptx_qa ──
        "slides_pptx_qa_inspect" => {
            let expected = payload
                .get("expected_pages")
                .and_then(Value::as_u64)
                .map(|v| v as usize);
            Ok(pptx_qa::inspect_pptx_package(
                str_field(payload, "path"),
                expected,
            ))
        }

        // ── import_pptx ──
        "slides_pptx_geometry" => import_pptx::pptx_geometry(str_field(payload, "pptx_path")),
        "slides_import_pptx" => {
            let slide_nums: Option<Vec<usize>> = payload
                .get("slide_numbers")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_u64().map(|u| u as usize))
                        .collect()
                });
            import_pptx::import_pptx(
                str_field(payload, "pptx_path"),
                str_field(payload, "out_dir"),
                str_field(payload, "title"),
                slide_nums.as_deref(),
            )
        }

        _ => return None,
    };
    Some(res)
}
