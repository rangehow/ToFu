//! Motion-video RPC operation handlers.

use std::collections::HashMap;

use serde_json::{json, Map, Value};

use crate::common::RpcResult;
use crate::motion::{
    assets, audio, audio_cues, concat, continuity, craft, creative_plan, engine_helpers, fill,
    fonts, gates, quality, recipe, render, runtime_assets, scene_author, shot_recipes, srt,
    storyboard, subtitle, template, timeline,
};
use crate::rpc::{
    arr_slice, bool_field, f64_field, i64_field, str_field, str_field_or, string_vec, usize_field,
};

fn empty_obj() -> Value {
    Value::Object(Map::new())
}

pub(super) fn dispatch(op: &str, payload: &Value) -> Option<RpcResult<Value>> {
    let res: RpcResult<Value> = match op {
        // ── srt ──
        "motion_srt_parse_timestamp" => {
            srt::parse_timestamp(str_field(payload, "ts")).map(|v| json!(v))
        }
        "motion_srt_format_timestamp" => Ok(Value::String(srt::format_timestamp(f64_field(
            payload, "seconds", 0.0,
        )))),
        "motion_srt_parse" => {
            let (entries, dropped) = srt::parse_srt(str_field(payload, "text"));
            let vals: Vec<Value> = entries.iter().map(|e| e.to_value()).collect();
            Ok(json!({"entries": vals, "dropped": dropped}))
        }
        "motion_srt_total_span" => {
            let (s, e) = srt::total_span(arr_slice(payload, "entries"));
            Ok(json!([s, e]))
        }

        // ── storyboard ──
        "motion_storyboard_build" => Ok(Value::Array(storyboard::build_storyboard(
            arr_slice(payload, "entries"),
            f64_field(payload, "min_scene", 3.5),
            f64_field(payload, "target_scene", 6.0),
            f64_field(payload, "max_scene", 10.0),
        ))),

        // ── timeline ──
        "motion_timeline_transition_plan" => Ok(Value::Array(timeline::transition_plan(
            arr_slice(payload, "scenes"),
        ))),
        "motion_timeline_normalise" => {
            let durations_opt: Option<HashMap<String, f64>> = payload
                .get("durations")
                .and_then(Value::as_object)
                .map(|m| {
                    m.iter()
                        .filter_map(|(k, v)| v.as_f64().map(|f| (k.clone(), f)))
                        .collect()
                });
            let (scenes, summary) = timeline::normalise_timeline_contract(
                arr_slice(payload, "scenes"),
                durations_opt.as_ref(),
                f64_field(payload, "fps", 30.0),
            );
            Ok(json!({"scenes": scenes, "summary": summary}))
        }
        "motion_timeline_errors" => {
            let empty_arr = Value::Array(Vec::new());
            Ok(json!(timeline::timeline_contract_errors(
                payload.get("scenes").unwrap_or(&empty_arr)
            )))
        }

        // ── shot_recipes ──
        "motion_shot_choose_recipe" => {
            let empty = empty_obj();
            Ok(Value::String(shot_recipes::choose_shot_recipe(
                payload.get("scene").unwrap_or(&empty),
                str_field(payload, "role"),
                i64_field(payload, "index", 1),
                str_field(payload, "previous_recipe"),
                str_field(payload, "previous_family"),
            )))
        }
        "motion_shot_normalise_contract" => {
            let empty = empty_obj();
            Ok(shot_recipes::normalise_shot_contract(
                payload.get("scene").unwrap_or(&empty),
                str_field(payload, "role"),
                i64_field(payload, "index", 1),
                str_field(payload, "previous_recipe"),
                str_field(payload, "previous_family"),
            ))
        }
        "motion_shot_contract_errors" => {
            let empty_arr = Value::Array(Vec::new());
            Ok(json!(shot_recipes::shot_contract_errors(
                payload.get("scenes").unwrap_or(&empty_arr)
            )))
        }
        "motion_shot_plan_findings" => Ok(Value::Array(shot_recipes::shot_plan_findings(
            arr_slice(payload, "scenes"),
        ))),
        "motion_shot_recipe_catalog" => Ok(Value::Array(shot_recipes::shot_recipe_catalog())),

        // ── creative_plan ──
        "motion_creative_plan_normalise_scene" => {
            let empty = empty_obj();
            Ok(creative_plan::normalise_scene_plan(
                payload.get("scene").unwrap_or(&empty),
                usize_field(payload, "index", 1),
                usize_field(payload, "total", 1),
                str_field(payload, "previous_blueprint"),
                str_field(payload, "previous_motion_family"),
            ))
        }
        "motion_creative_plan_normalise_film" => Ok(Value::Array(
            creative_plan::normalise_film_plan(arr_slice(payload, "scenes")),
        )),
        "motion_creative_plan_frame_packet" => {
            let empty = empty_obj();
            let ref_body = payload.get("reference_body").and_then(Value::as_str);
            Ok(Value::String(creative_plan::frame_packet(
                payload.get("scene").unwrap_or(&empty),
                ref_body,
            )))
        }

        // ── template ──
        "motion_template_is_template" => Ok(json!(template::is_template_composition(str_field(
            payload, "html"
        )))),
        "motion_template_normalise_for_compare" => Ok(Value::String(
            template::normalise_for_compare(str_field(payload, "html")),
        )),
        "motion_template_on_screen_capacity" => Ok(json!(template::on_screen_capacity(
            i64_field(payload, "width", 1080),
            i64_field(payload, "height", 1440),
            i64_field(payload, "font_px", 56),
        ))),
        "motion_template_fit_font_px" => Ok(json!(template::fit_font_px(
            str_field(payload, "text"),
            i64_field(payload, "width", 1080),
            i64_field(payload, "height", 1440),
        ))),
        "motion_template_scene_on_screen" => {
            let empty = empty_obj();
            Ok(Value::String(template::scene_on_screen(
                payload.get("scene").unwrap_or(&empty),
            )))
        }
        "motion_template_render_scene_html" => {
            let empty = empty_obj();
            let duration = payload.get("duration").and_then(Value::as_f64);
            let theme_colors = payload.get("theme_colors").filter(|v| !v.is_null());
            Ok(Value::String(template::render_scene_html(
                payload.get("scene").unwrap_or(&empty),
                i64_field(payload, "width", 1080),
                i64_field(payload, "height", 1440),
                duration,
                usize_field(payload, "scene_index", 1),
                usize_field(payload, "total_scenes", 1),
                theme_colors,
            )))
        }
        "motion_template_matches_template" => {
            let empty = empty_obj();
            let duration = payload.get("duration").and_then(Value::as_f64);
            let theme_colors = payload.get("theme_colors").filter(|v| !v.is_null());
            Ok(json!(template::matches_template(
                str_field(payload, "html"),
                payload.get("scene").unwrap_or(&empty),
                i64_field(payload, "width", 1080),
                i64_field(payload, "height", 1440),
                duration,
                usize_field(payload, "scene_index", 1),
                usize_field(payload, "total_scenes", 1),
                theme_colors,
            )))
        }

        // ── gates ──
        "motion_gates_check_scene_budget" => {
            let empty_arr = Value::Array(Vec::new());
            Ok(json!(gates::check_scene_budget(
                payload.get("scenes").unwrap_or(&empty_arr),
                i64_field(payload, "width", 1080),
                i64_field(payload, "height", 1440),
                f64_field(payload, "max_scene_s", 15.0),
                f64_field(
                    payload,
                    "chars_per_second",
                    gates::NARRATION_CHARS_PER_SECOND
                ),
                bool_field(payload, "narration", false),
            )))
        }
        "motion_gates_check_storyboard" => {
            let empty_arr = Value::Array(Vec::new());
            let span = payload
                .get("span")
                .and_then(Value::as_array)
                .filter(|a| a.len() == 2)
                .map(|a| [a[0].as_f64().unwrap_or(0.0), a[1].as_f64().unwrap_or(0.0)])
                .unwrap_or([0.0, 0.0]);
            Ok(json!(gates::check_storyboard(
                payload.get("scenes").unwrap_or(&empty_arr),
                span,
                f64_field(payload, "tol", 0.05),
            )))
        }
        "motion_gates_check_composition_html" => Ok(json!(gates::check_composition_html(
            str_field(payload, "html")
        ))),
        "motion_gates_visible_text" => Ok(json!(gates::visible_text(str_field(payload, "html")))),
        "motion_gates_check_text_fidelity" => {
            let empty = empty_obj();
            Ok(json!(gates::check_text_fidelity(
                str_field(payload, "html"),
                payload.get("scene").unwrap_or(&empty),
            )))
        }
        "motion_gates_parse_ffprobe_json" => Ok(gates::parse_ffprobe_json(
            str_field(payload, "stdout"),
            bool_field(payload, "allow_audio_only", false),
        )
        .unwrap_or(Value::Null)),
        "motion_gates_parse_ffmpeg_probe_output" => Ok(gates::parse_ffmpeg_probe_output(
            str_field(payload, "blob"),
            bool_field(payload, "allow_audio_only", false),
        )
        .unwrap_or(Value::Null)),
        "motion_gates_verify_spec" => {
            let empty = empty_obj();
            Ok(json!(gates::verify_spec(
                payload.get("probe").unwrap_or(&empty),
                i64_field(payload, "width", 1080),
                i64_field(payload, "height", 1440),
                f64_field(payload, "fps", 30.0),
                f64_field(payload, "duration", 0.0),
                f64_field(payload, "tol", 0.25),
                bool_field(payload, "require_silent", false),
            )))
        }

        // ── quality ──
        "motion_quality_is_text_only_exempt" => {
            let empty = empty_obj();
            let (exempt, reason) =
                quality::is_text_only_exempt(payload.get("scene").unwrap_or(&empty));
            Ok(json!([exempt, reason]))
        }
        "motion_quality_count_scene_graphics" => Ok(quality::count_scene_graphics(
            str_field(payload, "html"),
            str_field(payload, "scene_dir"),
        )),
        "motion_quality_required_asset_roles" => {
            let empty = empty_obj();
            Ok(json!(quality::required_asset_roles(
                payload.get("scene").unwrap_or(&empty)
            )))
        }
        "motion_quality_asset_floor_findings" => {
            let empty = empty_obj();
            Ok(json!(quality::asset_floor_findings(
                payload.get("scene").unwrap_or(&empty),
                str_field(payload, "html"),
                str_field(payload, "scene_dir"),
                str_field_or(payload, "mode", "authored"),
            )))
        }
        "motion_quality_scene_telemetry" => {
            let empty = empty_obj();
            let craft_reads = string_vec(payload, "craft_reads");
            Ok(quality::scene_telemetry(
                payload.get("scene").unwrap_or(&empty),
                str_field(payload, "html"),
                str_field(payload, "scene_dir"),
                str_field_or(payload, "mode", "authored"),
                payload.get("fill").filter(|v| !v.is_null()),
                i64_field(payload, "rounds", 0),
                i64_field(payload, "tokens", 0),
                usize_field(payload, "gate_findings_len", 0),
                &craft_reads,
            ))
        }
        "motion_quality_scene_grade" => Ok(Value::String(
            quality::scene_grade(
                str_field(payload, "html"),
                str_field(payload, "scene_dir"),
                str_field_or(payload, "mode", "authored"),
            )
            .to_string(),
        )),
        "motion_quality_is_regression" => Ok(json!(quality::is_regression(
            str_field(payload, "old_grade"),
            str_field(payload, "new_grade"),
        ))),
        "motion_quality_film_summary" => {
            Ok(quality::film_quality_summary(arr_slice(payload, "records")))
        }

        // ── subtitle ──
        "motion_subtitle_style_geometry" => Ok(subtitle::style_geometry(
            i64_field(payload, "width", 1080),
            i64_field(payload, "height", 1440),
            str_field(payload, "font_name"),
            str_field(payload, "font_file"),
        )),
        "motion_subtitle_safe_box" => {
            let (m, u) = subtitle::safe_box(
                i64_field(payload, "width", 1080),
                i64_field(payload, "height", 1440),
            );
            Ok(json!([m, u]))
        }
        "motion_subtitle_apply_style_overrides" => {
            let empty = empty_obj();
            subtitle::apply_style_overrides(
                payload.get("style").unwrap_or(&empty),
                payload.get("overrides").unwrap_or(&Value::Null),
            )
        }
        "motion_subtitle_fallback_display_width" => Ok(json!(subtitle::fallback_display_width(
            str_field(payload, "text"),
            i64_field(payload, "font_px", 44),
        ))),
        "motion_subtitle_wrap_line_fallback" => Ok(json!(subtitle::wrap_line_fallback(
            str_field(payload, "text"),
            i64_field(payload, "font_px", 44),
            f64_field(payload, "usable_px", 900.0),
        ))),
        "motion_subtitle_ass_escape" => Ok(Value::String(subtitle::ass_escape(str_field(
            payload, "text",
        )))),
        "motion_subtitle_ass_time" => Ok(Value::String(subtitle::ass_time(f64_field(
            payload, "seconds", 0.0,
        )))),
        "motion_subtitle_build_ass_from_cues" => {
            let empty = empty_obj();
            Ok(subtitle::build_ass_from_cues(
                arr_slice(payload, "cues"),
                payload.get("style").unwrap_or(&empty),
            ))
        }

        // ── fonts ──
        "motion_fonts_parse_fc_list" => Ok(json!(fonts::parse_fc_list_families(str_field(
            payload, "stdout"
        )))),
        "motion_fonts_has_cjk_sans_in_families" => {
            let fams = string_vec(payload, "families");
            Ok(json!(fonts::has_cjk_sans_in_families(&fams)))
        }
        "motion_fonts_font_face_css" => Ok(Value::String(fonts::font_face_css(
            str_field(payload, "rel_path"),
            str_field_or(payload, "family", fonts::CJK_SANS_FAMILY),
        ))),
        "motion_fonts_declared_families" => Ok(json!(fonts::declared_font_families(str_field(
            payload, "html"
        )))),
        "motion_fonts_undeclared_families" => Ok(json!(fonts::undeclared_font_families(
            str_field(payload, "html")
        ))),
        "motion_fonts_has_cjk_text" => Ok(json!(fonts::has_cjk_text(str_field(payload, "html")))),
        "motion_fonts_self_supplied_cjk" => Ok(json!(fonts::self_supplied_cjk_families(
            str_field(payload, "html")
        ))),
        "motion_fonts_cjk_fallback_findings" => Ok(json!(fonts::cjk_fallback_findings(str_field(
            payload, "html"
        )))),

        // ── assets ──
        "motion_assets_ext_of" => assets::ext_of(str_field(payload, "name")).map(Value::String),
        "motion_assets_extract_local_refs" => Ok(json!(assets::extract_local_refs(str_field(
            payload, "html"
        )))),
        "motion_assets_verify_refs" => Ok(json!(assets::verify_asset_refs(
            str_field(payload, "html"),
            str_field(payload, "scene_dir"),
        ))),

        // ── fill ──
        "motion_fill_measure_js" => Ok(Value::String(fill::MEASURE_JS.to_string())),
        "motion_fill_frame_size" => {
            let (w, h) = fill::frame_size(str_field(payload, "html"));
            Ok(json!([w, h]))
        }
        "motion_fill_compute_metrics" => {
            let empty = empty_obj();
            Ok(
                fill::compute_fill_metrics(payload.get("raw").unwrap_or(&empty))
                    .unwrap_or(Value::Null),
            )
        }
        "motion_fill_findings" => Ok(json!(fill::findings_for_fill(
            payload.get("metrics").filter(|v| !v.is_null())
        ))),

        // ── continuity ──
        "motion_continuity_probe_js" => Ok(Value::String(continuity::PROBE_JS.to_string())),
        "motion_continuity_validate_plan" => {
            let empty = empty_obj();
            Ok(json!(continuity::validate_continuity_plan(
                payload.get("plan").unwrap_or(&empty)
            )))
        }
        "motion_continuity_boundary_errors" => Ok(json!(continuity::boundary_errors(
            arr_slice(payload, "samples"),
            str_field(payload, "kind"),
        ))),
        "motion_continuity_sample_times" => Ok(json!(continuity::sample_times(
            f64_field(payload, "prev_start", 0.0),
            f64_field(payload, "at", 0.0),
            f64_field(payload, "beat_end", 0.0),
        ))),
        "motion_continuity_assemble_report" => Ok(continuity::assemble_report(arr_slice(
            payload,
            "boundaries",
        ))),

        // ── audio_cues ──
        "motion_audio_cues_beat_grid" => audio_cues::beat_grid(payload.get("raw")),
        "motion_audio_cues_beat_alignment" => {
            let empty = empty_obj();
            Ok(audio_cues::beat_alignment(
                payload.get("beat").unwrap_or(&empty),
                arr_slice(payload, "scenes"),
                str_field_or(payload, "mode", "report"),
                f64_field(payload, "fps", 30.0),
            ))
        }
        "motion_audio_cues_normalise_plan" => {
            let empty = empty_obj();
            audio_cues::normalise_audio_plan(
                payload.get("plan").unwrap_or(&empty),
                arr_slice(payload, "scenes"),
                str_field(payload, "base_dir"),
                str_field(payload, "stage_dir"),
                f64_field(payload, "program_duration", 0.0),
            )
        }
        "motion_audio_cues_plan_errors" => Ok(json!(audio_cues::audio_plan_errors(
            payload.get("plan").filter(|v| !v.is_null())
        ))),
        "motion_audio_cues_plan_summary" => Ok(audio_cues::audio_plan_summary(
            payload.get("plan").filter(|v| !v.is_null()),
        )),
        "motion_audio_cues_plan_template" => Ok(audio_cues::audio_plan_template()),
        "motion_audio_cues_format_attribution" => {
            let empty = empty_obj();
            Ok(Value::String(audio_cues::format_audio_attribution(
                payload.get("plan").unwrap_or(&empty),
            )))
        }
        "motion_audio_cues_mix_args" => {
            let empty = empty_obj();
            audio_cues::mix_args(
                str_field(payload, "ffmpeg"),
                str_field(payload, "video_path"),
                str_field(payload, "narration_path"),
                payload.get("plan").unwrap_or(&empty),
                str_field(payload, "output"),
            )
            .map(|(args, filter_complex)| json!({"args": args, "filter_complex": filter_complex}))
        }

        // ── concat ──
        "motion_concat_uniform_spec" => {
            Ok(json!(concat::uniform_spec(arr_slice(payload, "probes"))))
        }
        "motion_concat_normalise_transitions" => concat::normalise_transitions(
            payload.get("transitions").filter(|v| !v.is_null()),
            usize_field(payload, "count", 0),
        )
        .map(Value::Array),
        "motion_concat_transition_args" => {
            let inputs = string_vec(payload, "inputs");
            concat::transition_args(
                str_field(payload, "ffmpeg"),
                &inputs,
                arr_slice(payload, "probes"),
                arr_slice(payload, "transitions"),
                str_field(payload, "tmp_out"),
            )
            .map(|(args, expected_dur)| json!({"args": args, "expected_duration": expected_dur}))
        }
        "motion_concat_escape_filter_path" => Ok(Value::String(concat::escape_filter_path(
            str_field(payload, "path"),
        ))),
        "motion_concat_font_burn_failed" => Ok(json!(concat::font_burn_failed(str_field(
            payload, "stderr"
        )))),

        // ── render ──
        "motion_render_is_infra_category" => Ok(json!(render::is_infra_category(str_field(
            payload, "category"
        )))),
        "motion_render_classify_failure" => Ok(Value::String(render::classify_failure(
            str_field(payload, "category"),
            str_field(payload, "err"),
            str_field(payload, "out"),
        ))),
        "motion_render_collect_findings" => {
            let empty = empty_obj();
            let (findings, ok) = render::collect_findings(payload.get("data").unwrap_or(&empty));
            Ok(json!({"findings": findings, "ok": ok}))
        }
        "motion_render_evaluate_gate_output" => {
            let rc = payload.get("rc").and_then(Value::as_i64);
            let override_saw = payload.get("override_saw_report").and_then(Value::as_bool);
            Ok(render::evaluate_gate_output_with(
                str_field(payload, "subcmd"),
                rc,
                str_field(payload, "out"),
                str_field(payload, "err"),
                f64_field(payload, "elapsed", 0.0),
                str_field(payload, "pre_category"),
                override_saw,
            ))
        }
        "motion_render_parse_elapsed" => Ok(json!(render::parse_render_elapsed(str_field(
            payload, "stdout"
        )))),

        // ── audio ──
        "motion_audio_manifest_request_contract" => {
            let null_v = Value::Null;
            audio::manifest_request_contract(
                payload.get("voice").unwrap_or(&null_v),
                payload.get("speed").unwrap_or(&null_v),
                str_field_or(payload, "alignment", "loose"),
                payload.get("tail_pad").unwrap_or(&null_v),
            )
        }
        "motion_audio_scene_text_sha256" => Ok(Value::String(audio::scene_text_sha256(str_field(
            payload, "text",
        )))),
        "motion_audio_chunk_text" => Ok(json!(audio::chunk_text(
            str_field(payload, "text"),
            usize_field(payload, "max_chars", 220),
        ))),
        "motion_audio_plan_scenes" => Ok(audio::plan_narration_scenes(
            arr_slice(payload, "scenes"),
            usize_field(payload, "max_chars", 220),
        )),

        // ── runtime_assets ──
        "motion_runtime_assets_verify_gsap" => {
            let expected = str_field_or(payload, "expected_sha256", runtime_assets::GSAP_SHA256);
            let min_bytes = payload
                .get("min_bytes")
                .and_then(Value::as_u64)
                .unwrap_or(runtime_assets::MIN_GSAP_BYTES);
            Ok(json!(runtime_assets::verify_gsap_file_with(
                str_field(payload, "path"),
                expected,
                min_bytes,
            )))
        }
        "motion_runtime_assets_localise_gsap_html" => {
            Ok(Value::String(runtime_assets::localise_gsap_html_rewrite(
                str_field(payload, "html"),
                str_field(payload, "rel"),
            )))
        }

        // ── craft ──
        "motion_craft_available" => Ok(json!(craft::craft_available(str_field(
            payload,
            "craft_root"
        )))),
        "motion_craft_drop_dead_entries" => Ok(Value::String(craft::drop_dead_entries(
            str_field(payload, "body"),
            str_field(payload, "pack_dir"),
        ))),
        "motion_craft_design_index" => Ok(Value::String(craft::design_index(str_field(
            payload,
            "craft_root",
        )))),
        "motion_craft_index" => Ok(Value::String(craft::craft_index(
            str_field(payload, "craft_root"),
            usize_field(payload, "max_bytes", craft::MAX_INDEX_BYTES),
        ))),
        "motion_craft_resolve" => Ok(Value::String(craft::resolve_reference(
            str_field(payload, "craft_root"),
            str_field(payload, "name"),
        ))),
        "motion_craft_reference" => Ok(Value::String(craft::craft_reference(
            str_field(payload, "craft_root"),
            str_field(payload, "name"),
            usize_field(payload, "max_bytes", craft::MAX_REFERENCE_BYTES),
        ))),

        // ── recipe ──
        "motion_recipe_normalise_assets" => {
            Ok(Value::Array(recipe::normalise_assets(payload.get("raw"))))
        }
        "motion_recipe_cards_from_results" => Ok(Value::Array(recipe::cards_from_results(
            arr_slice(payload, "results"),
        ))),
        "motion_recipe_build_script_prompt" => {
            let empty = empty_obj();
            let feedback = string_vec(payload, "gate_feedback");
            Ok(Value::String(recipe::build_script_prompt(
                str_field(payload, "topic"),
                str_field(payload, "numbered"),
                payload.get("signals").unwrap_or(&empty),
                str_field(payload, "today"),
                str_field_or(payload, "lang", "zh"),
                i64_field(payload, "max_scenes", recipe::DEFAULT_MAX_SCENES as i64),
                &feedback,
            )))
        }
        "motion_recipe_parse_script" => recipe::parse_script(str_field(payload, "content")),
        "motion_recipe_sources_line" => Ok(Value::String(recipe::sources_line(
            arr_slice(payload, "cards"),
            str_field_or(payload, "lang", "zh"),
        ))),
        "motion_recipe_normalise_visual_modality" => {
            Ok(Value::String(recipe::normalise_visual_modality(
                payload.get("value"),
                arr_slice(payload, "assets"),
                arr_slice(payload, "media"),
            )))
        }
        "motion_recipe_script_candidate" => {
            let empty = empty_obj();
            Ok(recipe::script_candidate(
                payload.get("raw").unwrap_or(&empty),
                str_field(payload, "topic"),
                str_field_or(payload, "lang", "zh"),
                payload.get("research").unwrap_or(&empty),
                usize_field(payload, "max_scenes", recipe::DEFAULT_MAX_SCENES),
                payload.get("usage").unwrap_or(&empty),
            ))
        }
        "motion_recipe_script_score" => {
            let empty = empty_obj();
            Ok(json!(recipe::script_score(
                payload.get("candidate").unwrap_or(&empty)
            )))
        }
        "motion_recipe_script_digest" => {
            let empty = empty_obj();
            Ok(recipe::script_digest(
                payload.get("candidate").unwrap_or(&empty),
            ))
        }
        "motion_recipe_build_source_beat_prompt" => {
            Ok(Value::String(recipe::build_source_beat_prompt(
                str_field(payload, "source_text"),
                str_field_or(payload, "lang", "zh"),
                i64_field(payload, "max_scenes", recipe::DEFAULT_MAX_SCENES as i64),
                i64_field(payload, "char_budget", 58),
                i64_field(payload, "caption_capacity", 88),
            )))
        }
        "motion_recipe_parse_source_beats_reply" => recipe::parse_source_beats_reply(
            str_field(payload, "content"),
            usize_field(payload, "max_scenes", recipe::DEFAULT_MAX_SCENES),
        )
        .map(Value::Array),
        "motion_recipe_provisional_scenes" => {
            let segments = string_vec(payload, "segments");
            Ok(Value::Array(recipe::provisional_scenes(
                &segments,
                str_field(payload, "sources_line"),
                arr_slice(payload, "beats"),
            )))
        }
        "motion_recipe_rescore_from_manifest" => {
            let empty = empty_obj();
            Ok(Value::Array(recipe::rescore_from_manifest(
                arr_slice(payload, "scenes"),
                payload.get("manifest").unwrap_or(&empty),
            )))
        }

        // ── scene_author ──
        "motion_scene_author_is_transient_fault" => {
            let mro = string_vec(payload, "mro_names");
            Ok(json!(scene_author::is_transient_fault(
                str_field(payload, "exc_type_name"),
                &mro,
                str_field(payload, "exc_str"),
            )))
        }
        "motion_scene_author_tools" => Ok(scene_author::scene_author_tools()),
        "motion_scene_author_aspect_ratio_for" => Ok(Value::String(
            scene_author::aspect_ratio_for(
                i64_field(payload, "width", 1024),
                i64_field(payload, "height", 1024),
            )
            .to_string(),
        )),
        "motion_scene_author_check_draft_duration" => {
            Ok(json!(scene_author::check_draft_duration(
                str_field(payload, "html"),
                f64_field(payload, "duration", 0.0),
            )))
        }
        "motion_scene_author_shared_prompt_prefix" => {
            Ok(Value::String(scene_author::shared_scene_prompt_prefix(
                i64_field(payload, "width", 1080),
                i64_field(payload, "height", 1440),
                i64_field(payload, "total_scenes", 1),
                str_field(payload, "contract"),
                str_field(payload, "craft"),
                str_field(payload, "skeleton"),
            )))
        }
        "motion_scene_author_build_prompt" => {
            let empty = empty_obj();
            let theme_block = payload
                .get("theme_block")
                .and_then(Value::as_object)
                .map(|m| {
                    (
                        m.get("theme_css").and_then(Value::as_str).unwrap_or(""),
                        m.get("font_css").and_then(Value::as_str).unwrap_or(""),
                        m.get("body_family").and_then(Value::as_str).unwrap_or(""),
                    )
                });
            let ref_body = payload.get("reference_body").and_then(Value::as_str);
            let (norm_scene, prompt) = scene_author::build_scene_prompt(
                payload.get("scene").unwrap_or(&empty),
                str_field(payload, "shared_prefix"),
                f64_field(payload, "duration", 0.0),
                usize_field(payload, "scene_index", 1),
                usize_field(payload, "total_scenes", 1),
                str_field(payload, "font_rel"),
                theme_block,
                str_field(payload, "craft_index"),
                ref_body,
            );
            Ok(json!({"scene": norm_scene, "prompt": prompt}))
        }
        "motion_scene_author_append_seed_and_qa" => {
            let pending = string_vec(payload, "pending");
            let extra = string_vec(payload, "extra_findings");
            Ok(Value::String(scene_author::append_seed_and_qa_prompt(
                str_field(payload, "base_prompt"),
                str_field(payload, "seed_html"),
                &pending,
                &extra,
                str_field(payload, "edit_instruction"),
            )))
        }

        // ── engine_helpers ──
        "motion_engine_plan_phases" => {
            let empty = empty_obj();
            Ok(json!(engine_helpers::plan_phases(
                payload.get("task").unwrap_or(&empty)
            )))
        }
        "motion_engine_quality_verdict" => {
            let empty_map = Map::new();
            let issues = payload
                .get("scene_gate_issues")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map);
            Ok(engine_helpers::quality_verdict(
                bool_field(payload, "degraded_narration", false),
                issues,
                bool_field(payload, "authoring", false),
                usize_field(payload, "authored", 0),
                usize_field(payload, "total", 0),
                arr_slice(payload, "scene_records"),
            ))
        }
        "motion_engine_verify_reusable_manifest" => {
            let empty = empty_obj();
            let tail_pad = payload.get("tail_pad").and_then(Value::as_f64);
            Ok(engine_helpers::verify_reusable_manifest(
                str_field(payload, "audio_dir"),
                payload.get("manifest").unwrap_or(&empty),
                arr_slice(payload, "scenes"),
                payload.get("voice"),
                payload.get("speed"),
                str_field_or(payload, "alignment", "loose"),
                tail_pad,
            )
            .unwrap_or(Value::Null))
        }
        "motion_engine_scene_media_refs" => Ok(json!(engine_helpers::scene_media_refs(str_field(
            payload, "html"
        )))),
        "motion_engine_build_sidecar_srt" => Ok(Value::String(engine_helpers::build_sidecar_srt(
            arr_slice(payload, "scenes"),
        ))),
        "motion_engine_revise_storyboard_prompt" => Ok(Value::String(
            engine_helpers::build_revise_storyboard_prompt(
                arr_slice(payload, "scenes"),
                str_field(payload, "topic"),
                str_field(payload, "feedback"),
            ),
        )),
        "motion_engine_parse_revised_storyboard" => engine_helpers::parse_revised_storyboard(
            str_field(payload, "content"),
            f64_field(payload, "span_start", 0.0),
            f64_field(payload, "span_end", 0.0),
        )
        .map(Value::Array),

        _ => return None,
    };
    Some(res)
}
