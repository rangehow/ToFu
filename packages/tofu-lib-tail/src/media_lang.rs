//! Cluster 4: `image_gen`, `transcription`, `text_lang`, `mt_provider`, `tts`.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, HashSet};
use std::sync::OnceLock;

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use regex::Regex;
use serde_json::{json, Map, Value};

use crate::error::{TailError, TailResult};
use crate::pycompat::{
    as_f64_loose, as_i64_loose, chars_prefix, get_bool, get_str, opt_arr, opt_f64, opt_i64,
    opt_obj, opt_str, py_isspace, py_str, py_strip, py_truthy, strict_int,
};

#[derive(Default)]
pub struct State {
    pub retry_sessions_started: u64,
}

pub const OP_NAMES: &[&str] = &[
    // image_gen (23 ops)
    "image_gen.size_for_openai",
    "image_gen.is_openai_model",
    "image_gen.friday_base_from_url",
    "image_gen.api_base_from_url",
    "image_gen.resolve_download_mime",
    "image_gen.validate_declared_length",
    "image_gen.build_multiturn_contents",
    "image_gen.build_openai_generate_request",
    "image_gen.build_openai_edit_request",
    "image_gen.parse_openai_response",
    "image_gen.build_gemini_request",
    "image_gen.parse_gemini_submit",
    "image_gen.parse_gemini_poll",
    "image_gen.extract_gemini_result",
    "image_gen.build_chat_request",
    "image_gen.parse_chat_response",
    "image_gen.retry_init",
    "image_gen.retry_plan_route",
    "image_gen.retry_on_no_slot",
    "image_gen.retry_on_result",
    "image_gen.retry_on_429",
    "image_gen.retry_on_http_error",
    "image_gen.retry_on_exception",
    // transcription (18 ops)
    "transcription.resolve_limit",
    "transcription.slot_audio_mode",
    "transcription.filter_sort_slots",
    "transcription.dedupe_models",
    "transcription.allowed_audio_upload",
    "transcription.audio_format_token",
    "transcription.probe_duration_s",
    "transcription.probe_wav_level",
    "transcription.is_silent_wav",
    "transcription.suspect_hallucination",
    "transcription.zh_variant_target",
    "transcription.has_cjk",
    "transcription.build_correction_messages",
    "transcription.build_endpoint_request",
    "transcription.parse_endpoint_response",
    "transcription.build_chat_messages",
    "transcription.validate_upload",
    "transcription.check_slot_cap",
    // text_lang (16 ops)
    "text_lang.cjk_ratio",
    "text_lang.latin_ratio",
    "text_lang.is_predominantly_chinese",
    "text_lang.is_predominantly_english",
    "text_lang.is_stale_partial_translation",
    "text_lang.guess_language",
    "text_lang.detect_script",
    "text_lang.heuristic_result",
    "text_lang.heuristic_en_is_unreliable",
    "text_lang.needs_llm_correction",
    "text_lang.detect_language_policy",
    "text_lang.stale_translation_policy",
    "text_lang.prepare_fasttext_sample",
    "text_lang.parse_fasttext_candidates",
    "text_lang.cascade_tier0",
    "text_lang.cascade_no_fasttext",
    // mt_provider (15 ops)
    "mt_provider.normalize_lang",
    "mt_provider.resolve_config",
    "mt_provider.is_configured",
    "mt_provider.extract_code_blocks",
    "mt_provider.restore_code_blocks",
    "mt_provider.extract_md_structure",
    "mt_provider.restore_md_structure",
    "mt_provider.niutrans_plan",
    "mt_provider.build_niutrans_v1_request",
    "mt_provider.parse_niutrans_v1_response",
    "mt_provider.build_niutrans_v2_request",
    "mt_provider.parse_niutrans_v2_response",
    "mt_provider.prepare_translate",
    "mt_provider.finalize_translate",
    "mt_provider.split_chunks",
    // tts (13 ops)
    "tts.resolve_config",
    "tts.filter_sort_slots",
    "tts.dedupe_models",
    "tts.wav_params",
    "tts.wav_duration",
    "tts.silence_wav_bytes",
    "tts.concat_wavs",
    "tts.estimate_mp3_duration",
    "tts.sniff_container",
    "tts.resolve_mime",
    "tts.build_speech_request",
    "tts.validate_speech_response",
    "tts.validate_synthesis_input",
];

pub fn dispatch(state: &mut State, op: &str, payload: &Value) -> Option<TailResult<Value>> {
    match op {
        // ── image_gen ─────────────────────────────────────────────────────
        "image_gen.size_for_openai" => Some(ig_size_for_openai(payload)),
        "image_gen.is_openai_model" => Some(ig_is_openai_model(payload)),
        "image_gen.friday_base_from_url" => Some(ig_friday_base_from_url(payload)),
        "image_gen.api_base_from_url" => Some(ig_api_base_from_url(payload)),
        "image_gen.resolve_download_mime" => Some(ig_resolve_download_mime(payload)),
        "image_gen.validate_declared_length" => Some(ig_validate_declared_length(payload)),
        "image_gen.build_multiturn_contents" => Some(ig_build_multiturn_contents(payload)),
        "image_gen.build_openai_generate_request" => {
            Some(ig_build_openai_generate_request(payload))
        }
        "image_gen.build_openai_edit_request" => Some(ig_build_openai_edit_request(payload)),
        "image_gen.parse_openai_response" => Some(ig_parse_openai_response(payload)),
        "image_gen.build_gemini_request" => Some(ig_build_gemini_request(payload)),
        "image_gen.parse_gemini_submit" => Some(ig_parse_gemini_submit(payload)),
        "image_gen.parse_gemini_poll" => Some(ig_parse_gemini_poll(payload)),
        "image_gen.extract_gemini_result" => Some(ig_extract_gemini_result(payload)),
        "image_gen.build_chat_request" => Some(ig_build_chat_request(payload)),
        "image_gen.parse_chat_response" => Some(ig_parse_chat_response(payload)),
        "image_gen.retry_init" => Some(ig_retry_init(state, payload)),
        "image_gen.retry_plan_route" => Some(ig_retry_plan_route(payload)),
        "image_gen.retry_on_no_slot" => Some(ig_retry_on_no_slot(payload)),
        "image_gen.retry_on_result" => Some(ig_retry_on_result(payload)),
        "image_gen.retry_on_429" => Some(ig_retry_on_429(payload)),
        "image_gen.retry_on_http_error" => Some(ig_retry_on_http_error(payload)),
        "image_gen.retry_on_exception" => Some(ig_retry_on_exception(payload)),

        // ── transcription ─────────────────────────────────────────────────
        "transcription.resolve_limit" => Some(tr_resolve_limit(payload)),
        "transcription.slot_audio_mode" => Some(tr_slot_audio_mode(payload)),
        "transcription.filter_sort_slots" => Some(tr_filter_sort_slots(payload)),
        "transcription.dedupe_models" => Some(tr_dedupe_models(payload)),
        "transcription.allowed_audio_upload" => Some(tr_allowed_audio_upload(payload)),
        "transcription.audio_format_token" => Some(tr_audio_format_token(payload)),
        "transcription.probe_duration_s" => Some(tr_probe_duration_s(payload)),
        "transcription.probe_wav_level" => Some(tr_probe_wav_level(payload)),
        "transcription.is_silent_wav" => Some(tr_is_silent_wav(payload)),
        "transcription.suspect_hallucination" => Some(tr_suspect_hallucination(payload)),
        "transcription.zh_variant_target" => Some(tr_zh_variant_target(payload)),
        "transcription.has_cjk" => Some(tr_has_cjk(payload)),
        "transcription.build_correction_messages" => Some(tr_build_correction_messages(payload)),
        "transcription.build_endpoint_request" => Some(tr_build_endpoint_request(payload)),
        "transcription.parse_endpoint_response" => Some(tr_parse_endpoint_response(payload)),
        "transcription.build_chat_messages" => Some(tr_build_chat_messages(payload)),
        "transcription.validate_upload" => Some(tr_validate_upload(payload)),
        "transcription.check_slot_cap" => Some(tr_check_slot_cap(payload)),

        // ── text_lang ─────────────────────────────────────────────────────
        "text_lang.cjk_ratio" => Some(tl_cjk_ratio(payload)),
        "text_lang.latin_ratio" => Some(tl_latin_ratio(payload)),
        "text_lang.is_predominantly_chinese" => Some(tl_is_predominantly_chinese(payload)),
        "text_lang.is_predominantly_english" => Some(tl_is_predominantly_english(payload)),
        "text_lang.is_stale_partial_translation" => Some(tl_is_stale_partial_translation(payload)),
        "text_lang.guess_language" => Some(tl_guess_language(payload)),
        "text_lang.detect_script" => Some(tl_detect_script(payload)),
        "text_lang.heuristic_result" => Some(tl_heuristic_result(payload)),
        "text_lang.heuristic_en_is_unreliable" => Some(tl_heuristic_en_is_unreliable(payload)),
        "text_lang.needs_llm_correction" => Some(tl_needs_llm_correction(payload)),
        "text_lang.detect_language_policy" => Some(tl_detect_language_policy(payload)),
        "text_lang.stale_translation_policy" => Some(tl_stale_translation_policy()),
        "text_lang.prepare_fasttext_sample" => Some(tl_prepare_fasttext_sample(payload)),
        "text_lang.parse_fasttext_candidates" => Some(tl_parse_fasttext_candidates(payload)),
        "text_lang.cascade_tier0" => Some(tl_cascade_tier0(payload)),
        "text_lang.cascade_no_fasttext" => Some(tl_cascade_no_fasttext(payload)),

        // ── mt_provider ───────────────────────────────────────────────────
        "mt_provider.normalize_lang" => Some(mt_normalize_lang(payload)),
        "mt_provider.resolve_config" => Some(mt_resolve_config(payload)),
        "mt_provider.is_configured" => Some(mt_is_configured(payload)),
        "mt_provider.extract_code_blocks" => Some(mt_extract_code_blocks(payload)),
        "mt_provider.restore_code_blocks" => Some(mt_restore_code_blocks(payload)),
        "mt_provider.extract_md_structure" => Some(mt_extract_md_structure(payload)),
        "mt_provider.restore_md_structure" => Some(mt_restore_md_structure(payload)),
        "mt_provider.niutrans_plan" => Some(mt_niutrans_plan(payload)),
        "mt_provider.build_niutrans_v1_request" => Some(mt_build_niutrans_v1_request(payload)),
        "mt_provider.parse_niutrans_v1_response" => Some(mt_parse_niutrans_v1_response(payload)),
        "mt_provider.build_niutrans_v2_request" => Some(mt_build_niutrans_v2_request(payload)),
        "mt_provider.parse_niutrans_v2_response" => Some(mt_parse_niutrans_v2_response(payload)),
        "mt_provider.prepare_translate" => Some(mt_prepare_translate(payload)),
        "mt_provider.finalize_translate" => Some(mt_finalize_translate(payload)),
        "mt_provider.split_chunks" => Some(mt_split_chunks(payload)),

        // ── tts ───────────────────────────────────────────────────────────
        "tts.resolve_config" => Some(tts_resolve_config(payload)),
        "tts.filter_sort_slots" => Some(tts_filter_sort_slots(payload)),
        "tts.dedupe_models" => Some(tts_dedupe_models(payload)),
        "tts.wav_params" => Some(tts_wav_params(payload)),
        "tts.wav_duration" => Some(tts_wav_duration(payload)),
        "tts.silence_wav_bytes" => Some(tts_silence_wav_bytes(payload)),
        "tts.concat_wavs" => Some(tts_concat_wavs(payload)),
        "tts.estimate_mp3_duration" => Some(tts_estimate_mp3_duration(payload)),
        "tts.sniff_container" => Some(tts_sniff_container(payload)),
        "tts.resolve_mime" => Some(tts_resolve_mime(payload)),
        "tts.build_speech_request" => Some(tts_build_speech_request(payload)),
        "tts.validate_speech_response" => Some(tts_validate_speech_response(payload)),
        "tts.validate_synthesis_input" => Some(tts_validate_synthesis_input(payload)),

        _ => None,
    }
}

// ═══════════════════════════════════════════════════════════════════════════
//  Shared helpers
// ═══════════════════════════════════════════════════════════════════════════

fn merge_extra_headers(headers: &mut Map<String, Value>, payload: &Value) {
    if let Some(extra) = opt_obj(payload, "extra_headers") {
        for (k, v) in extra {
            headers.insert(k.clone(), v.clone());
        }
    }
}

fn decode_b64(s: &str) -> TailResult<Vec<u8>> {
    B64.decode(s)
        .map_err(|e| TailError::value(format!("invalid base64 payload: {e}")))
}

fn non_empty_str<'a>(primary: &'a str, fallback: &'a str) -> &'a str {
    if !primary.is_empty() {
        primary
    } else {
        fallback
    }
}

// ═══════════════════════════════════════════════════════════════════════════
//  Domain 1: image_gen
// ═══════════════════════════════════════════════════════════════════════════

fn is_openai_model_inner(model: &str) -> bool {
    let lower = model.to_lowercase();
    matches!(
        lower.as_str(),
        "gpt-image-2.5-sunburst"
            | "gpt-image-2"
            | "gpt-image-1.5"
            | "gpt-image-1"
            | "gpt-image-1-mini"
            | "dall-e-3"
    )
}

fn is_openai_25_model(model: &str) -> bool {
    let lower = model.to_lowercase();
    matches!(
        lower.as_str(),
        "gpt-image-2.5-sunburst" | "gpt-image-2.5-flare"
    )
}

fn size_for_openai_inner(model: &str, aspect_ratio: &str, resolution: &str) -> &'static str {
    if resolution.to_uppercase() == "2K" && is_openai_25_model(model) {
        match aspect_ratio {
            "1:1" => "2048x2048",
            "16:9" => "2560x1440",
            "9:16" => "1440x2560",
            "4:3" => "2048x1536",
            "3:4" => "1536x2048",
            _ => "2048x2048",
        }
    } else {
        match aspect_ratio {
            "1:1" => "1024x1024",
            "16:9" => "1536x1024",
            "9:16" => "1024x1536",
            "4:3" => "1536x1024",
            "3:4" => "1024x1536",
            _ => "1024x1024",
        }
    }
}

fn friday_base_from_url_inner(base_url: &str, default_base: &str) -> String {
    if base_url.is_empty() {
        return default_base.to_owned();
    }
    if let Some((scheme, rest)) = base_url.split_once("://") {
        let netloc = rest.split(['/', '?', '#']).next().unwrap_or("");
        format!("{}://{}", scheme.to_ascii_lowercase(), netloc)
    } else {
        "://".to_owned()
    }
}

fn api_base_from_url_inner(base_url: &str, default_base: &str) -> String {
    let raw = non_empty_str(base_url, default_base);
    raw.trim_end_matches('/').to_owned()
}

fn ig_size_for_openai(payload: &Value) -> TailResult<Value> {
    let model = get_str(payload, "model");
    let aspect_ratio = get_str(payload, "aspect_ratio");
    let resolution = get_str(payload, "resolution");
    Ok(Value::String(
        size_for_openai_inner(model, aspect_ratio, resolution).to_owned(),
    ))
}

fn ig_is_openai_model(payload: &Value) -> TailResult<Value> {
    Ok(Value::Bool(is_openai_model_inner(get_str(
        payload, "model",
    ))))
}

fn ig_friday_base_from_url(payload: &Value) -> TailResult<Value> {
    let base_url = get_str(payload, "base_url");
    let default_base = get_str(payload, "default_base");
    Ok(Value::String(friday_base_from_url_inner(
        base_url,
        default_base,
    )))
}

fn ig_api_base_from_url(payload: &Value) -> TailResult<Value> {
    let base_url = get_str(payload, "base_url");
    let default_base = get_str(payload, "default_base");
    Ok(Value::String(api_base_from_url_inner(
        base_url,
        default_base,
    )))
}

fn ig_resolve_download_mime(payload: &Value) -> TailResult<Value> {
    let ct = get_str(payload, "content_type");
    let url = get_str(payload, "url");
    let default_mime = non_empty_str(get_str(payload, "default_mime"), "image/png");
    let mime = if ct.starts_with("image/") {
        py_strip(ct.split(';').next().unwrap_or("")).to_owned()
    } else if url.ends_with(".jpg") || url.ends_with(".jpeg") {
        "image/jpeg".to_owned()
    } else if url.ends_with(".webp") {
        "image/webp".to_owned()
    } else {
        default_mime.to_owned()
    };
    Ok(Value::String(mime))
}

fn ig_validate_declared_length(payload: &Value) -> TailResult<Value> {
    let limit = opt_i64(payload, "limit").unwrap_or(32 * 1024 * 1024);
    let declared = match payload.get("declared") {
        Some(Value::String(s)) => py_strip(s).parse::<i64>().ok(),
        Some(Value::Number(n)) => n.as_i64(),
        _ => None,
    };
    if let Some(val) = declared {
        if val > limit {
            return Err(TailError::value(format!(
                "generated image declares {val} bytes; limit is {limit}"
            )));
        }
    }
    Ok(json!({ "ok": true, "declared": declared }))
}

fn build_multiturn_contents_inner(
    prompt: &str,
    history: Option<&[Value]>,
    source_images: Option<&[Value]>,
) -> Vec<Value> {
    let mut current_parts = vec![json!({ "text": prompt })];
    if let Some(imgs) = source_images {
        for img in imgs {
            let b64 = get_str(img, "image_b64");
            let mime = non_empty_str(get_str(img, "mime_type"), "image/png");
            if !b64.is_empty() {
                current_parts.push(json!({
                    "inlineData": { "mimeType": mime, "data": b64 }
                }));
            }
        }
    }
    let Some(hist) = history.filter(|h| !h.is_empty()) else {
        return vec![json!({ "parts": current_parts })];
    };
    let mut contents = Vec::new();
    for turn in hist {
        let h_prompt = get_str(turn, "prompt");
        let h_image_b64 = get_str(turn, "image_b64");
        let h_text = get_str(turn, "text");
        let h_mime = non_empty_str(get_str(turn, "mime_type"), "image/png");
        contents.push(json!({
            "role": "user",
            "parts": [{ "text": h_prompt }]
        }));
        let mut model_parts = Vec::new();
        if !h_text.is_empty() {
            model_parts.push(json!({ "text": h_text }));
        }
        if !h_image_b64.is_empty() {
            model_parts.push(json!({
                "inlineData": { "mimeType": h_mime, "data": h_image_b64 }
            }));
        }
        if !model_parts.is_empty() {
            contents.push(json!({
                "role": "model",
                "parts": model_parts
            }));
        }
    }
    contents.push(json!({
        "role": "user",
        "parts": current_parts
    }));
    contents
}

fn ig_build_multiturn_contents(payload: &Value) -> TailResult<Value> {
    let prompt = get_str(payload, "prompt");
    let history = opt_arr(payload, "history");
    let source_images = opt_arr(payload, "source_images");
    Ok(Value::Array(build_multiturn_contents_inner(
        prompt,
        history,
        source_images,
    )))
}

fn build_bearer_json_headers(api_key: &str, payload: &Value) -> Map<String, Value> {
    let mut headers = Map::new();
    headers.insert(
        "Content-Type".into(),
        Value::String("application/json".into()),
    );
    headers.insert(
        "Authorization".into(),
        Value::String(format!("Bearer {api_key}")),
    );
    merge_extra_headers(&mut headers, payload);
    headers
}

fn ig_build_openai_generate_request(payload: &Value) -> TailResult<Value> {
    let prompt = get_str(payload, "prompt");
    let model = get_str(payload, "model");
    let api_key = get_str(payload, "api_key");
    let aspect_ratio = get_str(payload, "aspect_ratio");
    let resolution = get_str(payload, "resolution");
    let base = non_empty_str(
        get_str(payload, "friday_base"),
        get_str(payload, "default_base"),
    );
    let url = format!("{base}/v1/openai/native/images/generations");
    let headers = build_bearer_json_headers(api_key, payload);
    let size = size_for_openai_inner(model, aspect_ratio, resolution);
    let body = json!({
        "model": model,
        "prompt": prompt,
        "n": 1,
        "size": size,
        "quality": "auto",
    });
    Ok(json!({ "url": url, "headers": headers, "body": body }))
}

fn ig_build_openai_edit_request(payload: &Value) -> TailResult<Value> {
    let prompt = get_str(payload, "prompt");
    let model = get_str(payload, "model");
    let api_key = get_str(payload, "api_key");
    let aspect_ratio = get_str(payload, "aspect_ratio");
    let resolution = get_str(payload, "resolution");
    let base = non_empty_str(
        get_str(payload, "friday_base"),
        get_str(payload, "default_base"),
    );
    let url = format!("{base}/v1/openai/native/images/edits");
    let headers = build_bearer_json_headers(api_key, payload);

    let mut images_b64: Vec<String> = Vec::new();
    if let Some(imgs) = opt_arr(payload, "source_images") {
        for img in imgs {
            let mut b64 = py_strip(get_str(img, "image_b64"));
            if b64.starts_with("data:") {
                if let Some((_, rhs)) = b64.split_once(',') {
                    b64 = rhs;
                }
            }
            if !b64.is_empty() {
                images_b64.push(b64.to_owned());
            }
        }
    }
    if images_b64.is_empty() {
        return Ok(json!({
            "ok": false,
            "error": "No source image data for OpenAI edit",
        }));
    }
    let size = size_for_openai_inner(model, aspect_ratio, resolution);
    let image_field = if images_b64.len() > 1 {
        Value::Array(images_b64.iter().cloned().map(Value::String).collect())
    } else {
        Value::String(images_b64[0].clone())
    };
    let body = json!({
        "model": model,
        "prompt": prompt,
        "image": image_field,
        "n": 1,
        "size": size,
        "quality": "auto",
    });
    Ok(json!({
        "ok": true,
        "url": url,
        "headers": headers,
        "body": body,
        "n_src": images_b64.len(),
    }))
}

fn ig_parse_openai_response(payload: &Value) -> TailResult<Value> {
    let is_edit = get_bool(payload, "is_edit", false);
    let data = payload.get("data").unwrap_or(&Value::Null);
    let items = opt_arr(data, "data").unwrap_or(&[]);
    if items.is_empty() {
        let msg = if is_edit {
            "Empty response from OpenAI image edit API"
        } else {
            "Empty response from OpenAI image API"
        };
        return Ok(json!({ "status": "empty", "error": msg }));
    }
    let item = &items[0];
    let image_b64 = get_str(item, "b64_json");
    let image_url = get_str(item, "url");
    let revised = get_str(item, "revised_prompt");
    if !image_b64.is_empty() {
        Ok(json!({
            "status": "ok",
            "image_b64": image_b64,
            "image_url": image_url,
            "mime_type": "image/png",
            "text": revised,
        }))
    } else if !image_url.is_empty() {
        Ok(json!({
            "status": "need_download",
            "image_url": image_url,
            "mime_type": "image/png",
            "text": revised,
        }))
    } else {
        let msg = if is_edit {
            "No image data in OpenAI edit response"
        } else {
            "No image data in OpenAI response"
        };
        Ok(json!({ "status": "no_image", "error": msg }))
    }
}

fn ig_build_gemini_request(payload: &Value) -> TailResult<Value> {
    let prompt = get_str(payload, "prompt");
    let model = get_str(payload, "model");
    let api_key = get_str(payload, "api_key");
    let aspect_ratio = get_str(payload, "aspect_ratio");
    let resolution = get_str(payload, "resolution");
    let base = non_empty_str(
        get_str(payload, "friday_base"),
        get_str(payload, "default_base"),
    );
    let submit_url = format!("{base}/v1/google/models/{model}:imageGenerate");
    let headers = build_bearer_json_headers(api_key, payload);
    let contents = build_multiturn_contents_inner(
        prompt,
        opt_arr(payload, "history"),
        opt_arr(payload, "source_images"),
    );
    let mut gen_cfg = Map::new();
    gen_cfg.insert("responseModalities".into(), json!(["Text", "Image"]));
    let mut img_cfg = Map::new();
    let res_up = resolution.to_uppercase();
    if matches!(res_up.as_str(), "1K" | "2K" | "4K") {
        img_cfg.insert("imageSize".into(), Value::String(res_up));
    }
    if !aspect_ratio.is_empty() {
        img_cfg.insert("aspectRatio".into(), Value::String(aspect_ratio.to_owned()));
    }
    if !img_cfg.is_empty() {
        gen_cfg.insert("imageConfig".into(), Value::Object(img_cfg));
    }
    let body = json!({
        "contents": contents,
        "generationConfig": gen_cfg,
    });
    Ok(json!({
        "base": base,
        "submit_url": submit_url,
        "headers": headers,
        "body": body,
    }))
}

fn ig_parse_gemini_submit(payload: &Value) -> TailResult<Value> {
    let raw = get_str(payload, "raw_text");
    let base = get_str(payload, "base");
    let task_id = py_strip(raw).trim_matches('"');
    if task_id.is_empty() {
        return Ok(json!({
            "ok": false,
            "error": "Empty task ID from Gemini submit",
        }));
    }
    let poll_url = format!("{base}/v1/google/models/{task_id}:imageGenerateQuery");
    Ok(json!({
        "ok": true,
        "task_id": task_id,
        "poll_url": poll_url,
    }))
}

fn ig_parse_gemini_poll(payload: &Value) -> TailResult<Value> {
    let poll_data = payload.get("poll_data").unwrap_or(&Value::Null);
    let status = opt_i64(poll_data, "status").unwrap_or(0);
    if status == 1 {
        let data = poll_data.get("data").cloned().unwrap_or_else(|| json!({}));
        return Ok(json!({ "state": "done", "data": data }));
    }
    if status == -1 {
        let fail_data = poll_data.get("data");
        let fail_msg = match fail_data {
            Some(v) if py_truthy(v) => chars_prefix(&py_str(v), 500),
            _ => "Unknown generation failure".to_owned(),
        };
        return Ok(json!({ "state": "failed", "fail_msg": fail_msg }));
    }
    Ok(json!({ "state": "pending" }))
}

fn ig_extract_gemini_result(payload: &Value) -> TailResult<Value> {
    let result_data = payload.get("result_data").unwrap_or(&Value::Null);
    let mut image_b64: Option<String> = None;
    let mut image_url: Option<String> = None;
    let mut mime_type = "image/png".to_owned();
    let mut text_content = String::new();
    let mut block_reason = String::new();

    if let Some(pf) = opt_obj(result_data, "promptFeedback") {
        if let Some(br) = pf.get("blockReason").and_then(Value::as_str) {
            if !br.is_empty() {
                block_reason = br.to_owned();
            }
        }
    }

    let candidates = opt_arr(result_data, "candidates").unwrap_or(&[]);
    if let Some(cand) = candidates.first() {
        let finish_reason = get_str(cand, "finishReason");
        if !finish_reason.is_empty()
            && finish_reason != "STOP"
            && finish_reason != "MAX_TOKENS"
            && block_reason.is_empty()
        {
            block_reason = finish_reason.to_owned();
        }
        if let Some(parts) = cand.get("content").and_then(|c| opt_arr(c, "parts")) {
            for part in parts {
                let Some(obj) = part.as_object() else {
                    continue;
                };
                if let Some(text_val) = obj.get("text") {
                    if obj.get("thought").is_some_and(py_truthy) {
                        continue;
                    }
                    if let Some(s) = text_val.as_str() {
                        text_content.push_str(s);
                    }
                } else if let Some(inline) = obj.get("inlineData").and_then(Value::as_object) {
                    let raw_data = inline.get("data").and_then(Value::as_str).unwrap_or("");
                    mime_type = inline
                        .get("mimeType")
                        .and_then(Value::as_str)
                        .unwrap_or("image/png")
                        .to_owned();
                    if raw_data.starts_with("http://") || raw_data.starts_with("https://") {
                        image_url = Some(raw_data.to_owned());
                    } else {
                        image_b64 = Some(raw_data.to_owned());
                    }
                } else if let Some(img_u) = obj.get("image_url") {
                    let uri = match img_u {
                        Value::Object(m) => m
                            .get("uri")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                        other => py_str(other),
                    };
                    if !uri.is_empty() {
                        image_url = Some(uri);
                    }
                }
            }
        }
    }

    let trimmed_text = py_strip(&text_content).to_owned();
    let has_b64 = image_b64.as_deref().is_some_and(|s| !s.is_empty());
    let has_url = image_url.as_deref().is_some_and(|s| !s.is_empty());

    if has_b64 || has_url {
        return Ok(json!({
            "status": if has_url && !has_b64 { "need_download" } else { "ok" },
            "image_b64": image_b64.unwrap_or_default(),
            "image_url": image_url.unwrap_or_default(),
            "mime_type": mime_type,
            "text": trimmed_text,
            "block_reason": block_reason,
        }));
    }

    let error_msg = if !block_reason.is_empty() {
        if !trimmed_text.is_empty() {
            format!(
                "Image generation blocked ({block_reason}): {}",
                chars_prefix(&trimmed_text, 200)
            )
        } else {
            format!("Image generation blocked ({block_reason})")
        }
    } else if !trimmed_text.is_empty() {
        format!(
            "No image in response (text only): {}",
            chars_prefix(&trimmed_text, 200)
        )
    } else if candidates.is_empty() {
        "No image in response (empty candidates — likely content policy block)".to_owned()
    } else {
        "No image in response (unknown reason)".to_owned()
    };

    let mut result = Map::new();
    result.insert("ok".into(), Value::Bool(false));
    result.insert("error".into(), Value::String(error_msg));
    result.insert("text".into(), Value::String(trimmed_text));
    if !block_reason.is_empty() {
        result.insert("block_reason".into(), Value::String(block_reason));
    }
    Ok(json!({
        "status": "error",
        "result": Value::Object(result),
    }))
}

fn ig_build_chat_request(payload: &Value) -> TailResult<Value> {
    let prompt = get_str(payload, "prompt");
    let model = get_str(payload, "model");
    let api_key = get_str(payload, "api_key");
    let base = non_empty_str(
        get_str(payload, "api_base"),
        get_str(payload, "default_base"),
    );
    let url = format!("{base}/chat/completions");
    let headers = build_bearer_json_headers(api_key, payload);

    let mut messages = Vec::new();
    if let Some(hist) = opt_arr(payload, "history") {
        for turn in hist {
            let h_prompt = get_str(turn, "prompt");
            let h_image_b64 = get_str(turn, "image_b64");
            let h_text = get_str(turn, "text");
            let h_mime = non_empty_str(get_str(turn, "mime_type"), "image/png");
            messages.push(json!({ "role": "user", "content": h_prompt }));
            let mut assistant_parts = Vec::new();
            if !h_text.is_empty() {
                assistant_parts.push(json!({ "type": "text", "text": h_text }));
            }
            if !h_image_b64.is_empty() {
                let data_uri = format!("data:{h_mime};base64,{h_image_b64}");
                assistant_parts.push(json!({
                    "type": "image_url",
                    "image_url": { "url": data_uri }
                }));
            }
            if !assistant_parts.is_empty() {
                messages.push(json!({ "role": "assistant", "content": assistant_parts }));
            }
        }
    }

    let mut user_content = Vec::new();
    if let Some(imgs) = opt_arr(payload, "source_images") {
        for img in imgs {
            let b64 = get_str(img, "image_b64");
            let mime = non_empty_str(get_str(img, "mime_type"), "image/png");
            if !b64.is_empty() {
                let data_uri = format!("data:{mime};base64,{b64}");
                user_content.push(json!({
                    "type": "image_url",
                    "image_url": { "url": data_uri }
                }));
            }
        }
    }
    user_content.push(json!({ "type": "text", "text": prompt }));
    messages.push(json!({ "role": "user", "content": user_content }));

    let body = json!({
        "model": model,
        "messages": messages,
        "stream": false,
        "modalities": ["text", "image"],
    });
    Ok(json!({ "url": url, "headers": headers, "body": body }))
}

fn data_uri_full_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?s)^data:(image/[^;]+);base64,(.*)").unwrap())
}

fn data_uri_embed_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"data:(image/[^;]+);base64,([A-Za-z0-9+/=]+)").unwrap())
}

fn ig_parse_chat_response(payload: &Value) -> TailResult<Value> {
    let data = payload.get("data").unwrap_or(&Value::Null);
    let choices = opt_arr(data, "choices").unwrap_or(&[]);
    if choices.is_empty() {
        return Ok(json!({
            "ok": false,
            "error": "Empty choices in chat completions response",
        }));
    }
    let message = choices[0].get("message").unwrap_or(&Value::Null);
    let content = message.get("content");
    let images_field = opt_arr(message, "images");

    let mut image_b64: Option<String> = None;
    let mut mime_type = "image/png".to_owned();
    let mut text_content = String::new();

    if let Some(images) = images_field {
        for img_entry in images {
            let img_data_url = match img_entry.get("image_url") {
                Some(Value::Object(m)) => m
                    .get("url")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                Some(other) => py_str(other),
                None => String::new(),
            };
            if img_data_url.starts_with("data:image/") {
                if let Some(caps) = data_uri_full_re().captures(&img_data_url) {
                    mime_type = caps[1].to_owned();
                    image_b64 = Some(caps[2].to_owned());
                    break;
                }
            }
        }
    }

    if image_b64.as_deref().is_none_or(str::is_empty) {
        match content {
            Some(Value::Array(parts)) => {
                for part in parts {
                    let Some(obj) = part.as_object() else {
                        continue;
                    };
                    let ptype = obj.get("type").and_then(Value::as_str).unwrap_or("");
                    if ptype == "text" {
                        if let Some(s) = obj.get("text").and_then(Value::as_str) {
                            text_content.push_str(s);
                        }
                    } else if ptype == "image_url" {
                        let url_val = match obj.get("image_url") {
                            Some(Value::Object(m)) => m
                                .get("url")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned(),
                            Some(other) => py_str(other),
                            None => String::new(),
                        };
                        if url_val.starts_with("data:image/") {
                            if let Some(caps) = data_uri_full_re().captures(&url_val) {
                                mime_type = caps[1].to_owned();
                                image_b64 = Some(caps[2].to_owned());
                            }
                        }
                    } else if ptype == "inline_data" {
                        if let Some(inline) = obj.get("inline_data").and_then(Value::as_object) {
                            let raw = inline.get("data").and_then(Value::as_str).unwrap_or("");
                            if !raw.is_empty()
                                && !raw.starts_with("http://")
                                && !raw.starts_with("https://")
                            {
                                image_b64 = Some(raw.to_owned());
                                mime_type = inline
                                    .get("mimeType")
                                    .and_then(Value::as_str)
                                    .unwrap_or("image/png")
                                    .to_owned();
                            }
                        }
                    }
                }
            }
            Some(Value::String(s)) if !s.is_empty() => {
                if let Some(caps) = data_uri_embed_re().captures(s) {
                    let full = caps.get(0).unwrap();
                    mime_type = caps[1].to_owned();
                    image_b64 = Some(caps[2].to_owned());
                    text_content = py_strip(&s[..full.start()]).to_owned();
                } else {
                    text_content = s.clone();
                }
            }
            _ => {}
        }
    }

    let trimmed = py_strip(&text_content).to_owned();
    if let Some(b64) = image_b64.filter(|s| !s.is_empty()) {
        return Ok(json!({
            "ok": true,
            "image_b64": b64,
            "mime_type": mime_type,
            "text": trimmed,
        }));
    }

    let error_msg = if !trimmed.is_empty() {
        format!(
            "No image in response (text only): {}",
            chars_prefix(&trimmed, 200)
        )
    } else {
        "No image data in chat completions response".to_owned()
    };
    Ok(json!({
        "ok": false,
        "error": error_msg,
        "text": trimmed,
    }))
}

fn ig_retry_init(state: &mut State, payload: &Value) -> TailResult<Value> {
    let max_retries = opt_i64(payload, "max_retries").unwrap_or(3);
    let max_429 = match payload.get("max_429_attempts") {
        None | Some(Value::Null) => 120,
        Some(v) => match strict_int(v) {
            Some(n) if n > 0 => n.min(120),
            _ => {
                return Err(TailError::value(
                    "max_429_attempts must be a positive integer",
                ))
            }
        },
    };
    state.retry_sessions_started = state.retry_sessions_started.saturating_add(1);
    Ok(json!({
        "hard_attempts": 0,
        "max_retries": max_retries,
        "rate_limit_count": 0,
        "max_429": max_429,
        "last_error": "No image_gen slot available",
        "first_real_error": "",
        "first_real_text": "",
    }))
}

fn ig_retry_plan_route(payload: &Value) -> TailResult<Value> {
    let req_model = get_str(payload, "model");
    let slot_model = get_str(payload, "slot_model");
    let use_model = non_empty_str(req_model, slot_model);
    let is_friday = get_bool(payload, "is_friday", false);
    let is_edit = get_bool(payload, "is_edit", false);
    let base_url = get_str(payload, "base_url");
    let default_base = get_str(payload, "default_base");

    let (route, friday_base, api_base) = if is_friday {
        let fb = friday_base_from_url_inner(base_url, default_base);
        let r = if is_openai_model_inner(use_model) {
            if is_edit {
                "openai_edit"
            } else {
                "openai_generate"
            }
        } else {
            "gemini"
        };
        (r, fb, String::new())
    } else {
        (
            "chat",
            String::new(),
            api_base_from_url_inner(base_url, default_base),
        )
    };

    Ok(json!({
        "use_model": use_model,
        "route": route,
        "friday_base": friday_base,
        "api_base": api_base,
    }))
}

fn ig_retry_on_no_slot(payload: &Value) -> TailResult<Value> {
    let mut st = payload.get("state").cloned().unwrap_or_else(|| json!({}));
    let hard = opt_i64(&st, "hard_attempts").unwrap_or(0) + 1;
    let max_retries = opt_i64(&st, "max_retries").unwrap_or(3);
    st["hard_attempts"] = json!(hard);
    if hard <= max_retries {
        Ok(json!({ "action": "sleep_retry", "sleep_s": 0.5, "state": st }))
    } else {
        Ok(json!({
            "action": "return",
            "state": st,
            "result": {
                "ok": false,
                "error": "No image generation model available — check dispatch config",
            },
        }))
    }
}

fn ig_retry_on_result(payload: &Value) -> TailResult<Value> {
    let mut st = payload.get("state").cloned().unwrap_or_else(|| json!({}));
    let mut result = payload.get("result").cloned().unwrap_or_else(|| json!({}));
    let use_model = get_str(payload, "use_model");
    let provider_id = non_empty_str(get_str(payload, "provider_id"), "?");
    let aspect_ratio = get_str(payload, "aspect_ratio");
    let resolution = get_str(payload, "resolution");

    if result.get("ok").is_some_and(py_truthy) {
        let count_429 = opt_i64(&st, "rate_limit_count").unwrap_or(0);
        if let Some(obj) = result.as_object_mut() {
            obj.insert("model".into(), Value::String(use_model.to_owned()));
            obj.insert("provider_id".into(), Value::String(provider_id.to_owned()));
            obj.insert(
                "aspect_ratio".into(),
                Value::String(aspect_ratio.to_owned()),
            );
            obj.insert("resolution".into(), Value::String(resolution.to_owned()));
            if count_429 > 0 {
                obj.insert("_429_count".into(), json!(count_429));
            }
        }
        return Ok(json!({
            "action": "return",
            "record_success": true,
            "record_error": false,
            "result": result,
            "state": st,
        }));
    }

    let last_error = non_empty_str(get_str(&result, "error"), "Unknown error").to_owned();
    st["last_error"] = Value::String(last_error.clone());
    if get_str(&st, "first_real_error").is_empty() {
        st["first_real_error"] = Value::String(last_error);
        st["first_real_text"] = Value::String(get_str(&result, "text").to_owned());
    }
    let hard = opt_i64(&st, "hard_attempts").unwrap_or(0) + 1;
    let max_retries = opt_i64(&st, "max_retries").unwrap_or(3);
    st["hard_attempts"] = json!(hard);
    if hard <= max_retries {
        Ok(json!({
            "action": "sleep_retry",
            "sleep_s": 0.5,
            "record_success": false,
            "record_error": true,
            "state": st,
        }))
    } else {
        if let Some(obj) = result.as_object_mut() {
            obj.insert("model".into(), Value::String(use_model.to_owned()));
        }
        Ok(json!({
            "action": "return",
            "record_success": false,
            "record_error": true,
            "result": result,
            "state": st,
        }))
    }
}

fn ig_retry_on_429(payload: &Value) -> TailResult<Value> {
    let mut st = payload.get("state").cloned().unwrap_or_else(|| json!({}));
    let use_model = get_str(payload, "use_model");
    let count = opt_i64(&st, "rate_limit_count").unwrap_or(0) + 1;
    let max_429 = opt_i64(&st, "max_429").unwrap_or(120);
    st["rate_limit_count"] = json!(count);

    if count >= max_429 {
        let first_err = get_str(&st, "first_real_error");
        let first_text = get_str(&st, "first_real_text");
        let error_msg = if !first_err.is_empty() {
            format!("{first_err} (then rate limited after {count} retries)")
        } else {
            format!("Rate limited (429) after {count} retries — all slots RPM exhausted")
        };
        return Ok(json!({
            "action": "return",
            "count": count,
            "state": st,
            "result": {
                "ok": false,
                "error": error_msg,
                "text": first_text,
                "model": use_model,
                "rate_limited": true,
            },
        }));
    }
    Ok(json!({
        "action": "sleep_retry",
        "sleep_s": 0.3,
        "count": count,
        "state": st,
    }))
}

fn ig_retry_on_http_error(payload: &Value) -> TailResult<Value> {
    let mut st = payload.get("state").cloned().unwrap_or_else(|| json!({}));
    let status_code = opt_i64(payload, "status_code").unwrap_or(500);
    let body = get_str(payload, "body");
    let use_model = get_str(payload, "use_model");

    let body_lc = body.to_lowercase();
    let is_client_4xx = (400..500).contains(&status_code) && status_code != 429;
    let is_deterministic_400 = status_code == 400
        && (body_lc.contains("safety")
            || body_lc.contains("safety_violations")
            || body_lc.contains("content policy")
            || body_lc.contains("invalid_request")
            || body_lc.contains("image_generation_user_error"));

    let slot_penalty = if status_code == 401 || status_code == 403 {
        2
    } else if is_client_4xx {
        0
    } else {
        1
    };

    let last_error = format!("HTTP {status_code}: {body}");
    st["last_error"] = Value::String(last_error.clone());
    if get_str(&st, "first_real_error").is_empty() {
        st["first_real_error"] = Value::String(last_error.clone());
    }

    if is_client_4xx {
        let safety_blocked = is_deterministic_400
            && (body_lc.contains("safety") || body_lc.contains("image_generation_user_error"));
        return Ok(json!({
            "action": "return",
            "slot_penalty": slot_penalty,
            "state": st,
            "result": {
                "ok": false,
                "error": last_error,
                "model": use_model,
                "status_code": status_code,
                "client_error": true,
                "safety_blocked": safety_blocked,
            },
        }));
    }

    let hard = opt_i64(&st, "hard_attempts").unwrap_or(0) + 1;
    let max_retries = opt_i64(&st, "max_retries").unwrap_or(3);
    st["hard_attempts"] = json!(hard);
    if hard <= max_retries {
        Ok(json!({
            "action": "sleep_retry",
            "sleep_s": 1.0,
            "slot_penalty": slot_penalty,
            "state": st,
        }))
    } else {
        Ok(json!({
            "action": "return",
            "slot_penalty": slot_penalty,
            "state": st,
            "result": {
                "ok": false,
                "error": last_error,
                "model": use_model,
            },
        }))
    }
}

fn ig_retry_on_exception(payload: &Value) -> TailResult<Value> {
    let mut st = payload.get("state").cloned().unwrap_or_else(|| json!({}));
    let use_model = get_str(payload, "use_model");
    let error = get_str(payload, "error");
    st["last_error"] = Value::String(error.to_owned());
    if get_str(&st, "first_real_error").is_empty() {
        st["first_real_error"] = Value::String(error.to_owned());
    }
    let hard = opt_i64(&st, "hard_attempts").unwrap_or(0) + 1;
    let max_retries = opt_i64(&st, "max_retries").unwrap_or(3);
    st["hard_attempts"] = json!(hard);
    if hard <= max_retries {
        Ok(json!({ "action": "retry", "state": st }))
    } else {
        Ok(json!({
            "action": "return",
            "state": st,
            "result": {
                "ok": false,
                "error": error,
                "model": use_model,
            },
        }))
    }
}

// ═══════════════════════════════════════════════════════════════════════════
//  Domain 2: transcription
// ═══════════════════════════════════════════════════════════════════════════

const ALLOWED_AUDIO_EXTENSIONS: &[(&str, &str)] = &[
    ("flac", "audio/flac"),
    ("m4a", "audio/mp4"),
    ("mp3", "audio/mpeg"),
    ("mp4", "audio/mp4"),
    ("mpeg", "audio/mpeg"),
    ("mpga", "audio/mpeg"),
    ("oga", "audio/ogg"),
    ("ogg", "audio/ogg"),
    ("wav", "audio/wav"),
    ("webm", "audio/webm"),
];

const AUDIO_CHAT_INSTRUCTION: &str =
    "Transcribe the audio to text verbatim. Output ONLY the transcript with no \
commentary, no preamble, no translation, and no answer to its content. \
If the audio contains no discernible speech — it is silence, music, \
noise, or otherwise has nothing spoken — output an empty response and \
nothing else. Never invent or guess words that were not clearly spoken.";

fn parse_pos_int(raw: &str, default: i64) -> i64 {
    let trimmed = py_strip(raw);
    if trimmed.is_empty() {
        return default;
    }
    match trimmed.parse::<i64>() {
        Ok(v) if v > 0 => v,
        _ => default,
    }
}

fn parse_pos_float(raw: &str, default: f64) -> f64 {
    let trimmed = py_strip(raw);
    if trimmed.is_empty() {
        return default;
    }
    match trimmed.parse::<f64>() {
        Ok(v) if v.is_finite() && v > 0.0 => v,
        _ => default,
    }
}

fn tr_resolve_limit(payload: &Value) -> TailResult<Value> {
    let kind = get_str(payload, "kind");
    let raw = get_str(payload, "raw");
    match kind {
        "audio_byte_cap" => Ok(json!(parse_pos_int(raw, 25 * 1024 * 1024))),
        "inline_audio_byte_cap" => Ok(json!(parse_pos_int(raw, 20 * 1024 * 1024))),
        "max_audio_duration_s" => Ok(json!(parse_pos_float(raw, 600.0))),
        "silence_rms_floor" => Ok(json!(parse_pos_float(raw, 0.006))),
        "silence_peak_floor" => Ok(json!(parse_pos_float(raw, 0.03))),
        "max_chars_per_second" => Ok(json!(parse_pos_float(raw, 25.0))),
        "correction_enabled" => {
            let v = py_strip(raw).to_lowercase();
            Ok(Value::Bool(matches!(
                v.as_str(),
                "1" | "true" | "yes" | "on"
            )))
        }
        other => Err(TailError::value(format!(
            "unknown transcription limit kind: {other}"
        ))),
    }
}

fn slot_audio_mode_inner(caps: &[Value]) -> &'static str {
    if caps.iter().any(|c| c.as_str() == Some("transcription")) {
        "endpoint"
    } else {
        "chat"
    }
}

fn tr_slot_audio_mode(payload: &Value) -> TailResult<Value> {
    let caps = opt_arr(payload, "capabilities").unwrap_or(&[]);
    Ok(Value::String(slot_audio_mode_inner(caps).to_owned()))
}

fn tr_filter_sort_slots(payload: &Value) -> TailResult<Value> {
    let pinned = get_str(payload, "pinned_provider");
    let slots = opt_arr(payload, "slots").unwrap_or(&[]);
    let mut matched: Vec<(usize, f64)> = Vec::new();
    for (idx, slot) in slots.iter().enumerate() {
        let oauth = slot.get("oauth").is_some_and(py_truthy);
        if oauth {
            continue;
        }
        let provider_id = get_str(slot, "provider_id");
        if !pinned.is_empty() && provider_id != pinned {
            continue;
        }
        let caps = opt_arr(slot, "capabilities").unwrap_or(&[]);
        let has_cap = caps
            .iter()
            .any(|c| matches!(c.as_str(), Some("transcription" | "audio_chat")));
        if !has_cap {
            continue;
        }
        let score = opt_f64(slot, "score").unwrap_or(0.0);
        matched.push((idx, score));
    }
    matched.sort_by(|a, b| a.1.total_cmp(&b.1));
    let indices: Vec<Value> = matched.into_iter().map(|(i, _)| json!(i)).collect();
    Ok(Value::Array(indices))
}

fn tr_dedupe_models(payload: &Value) -> TailResult<Value> {
    let rows = opt_arr(payload, "rows").unwrap_or(&[]);
    let mut seen: HashSet<(String, String)> = HashSet::new();
    let mut out = Vec::new();
    for row in rows {
        let model = get_str(row, "model").to_owned();
        let provider_id = non_empty_str(get_str(row, "provider_id"), "default").to_owned();
        let mode = get_str(row, "mode").to_owned();
        let dedupe_key = opt_str(row, "dedupe_key")
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| model.clone());
        if seen.insert((provider_id.clone(), dedupe_key)) {
            out.push(json!({
                "model": model,
                "provider_id": provider_id,
                "mode": mode,
            }));
        }
    }
    Ok(Value::Array(out))
}

fn allowed_audio_upload_inner(filename: &str) -> Option<&'static str> {
    if filename.is_empty() {
        return None;
    }
    let ext = filename.rsplit_once('.').map(|(_, e)| e.to_lowercase())?;
    ALLOWED_AUDIO_EXTENSIONS
        .iter()
        .find(|(k, _)| *k == ext)
        .map(|(_, mime)| *mime)
}

fn tr_allowed_audio_upload(payload: &Value) -> TailResult<Value> {
    let filename = get_str(payload, "filename");
    match allowed_audio_upload_inner(filename) {
        Some(mime) => Ok(Value::String(mime.to_owned())),
        None => Ok(Value::Null),
    }
}

fn audio_format_token_inner(mime: &str) -> &'static str {
    match mime {
        "audio/webm" => "webm",
        "audio/ogg" => "ogg",
        "audio/wav" => "wav",
        "audio/mpeg" => "mp3",
        "audio/mp4" => "m4a",
        "audio/flac" => "flac",
        _ => "wav",
    }
}

fn tr_audio_format_token(payload: &Value) -> TailResult<Value> {
    Ok(Value::String(
        audio_format_token_inner(get_str(payload, "mime")).to_owned(),
    ))
}

fn probe_duration_s_bytes(bytes: &[u8]) -> Option<f64> {
    if bytes.len() < 44 || &bytes[..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return None;
    }
    let mut byte_rate: Option<u32> = None;
    let mut data_size: Option<u32> = None;
    let mut pos: usize = 12;
    let n = bytes.len();
    while pos.checked_add(8).is_some_and(|end| end <= n) {
        let chunk_id = &bytes[pos..pos + 4];
        let chunk_size = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().ok()?) as usize;
        let body = pos + 8;
        if chunk_id == b"fmt " && body.checked_add(16).is_some_and(|end| end <= n) {
            byte_rate = Some(u32::from_le_bytes(
                bytes[body + 8..body + 12].try_into().ok()?,
            ));
        } else if chunk_id == b"data" {
            data_size = Some(chunk_size as u32);
            break;
        }
        let pad = chunk_size & 1;
        pos = body.checked_add(chunk_size)?.checked_add(pad)?;
    }
    let br = byte_rate?;
    let ds = data_size?;
    if br > 0 && ds > 0 {
        Some(f64::from(ds) / f64::from(br))
    } else {
        None
    }
}

fn tr_probe_duration_s(payload: &Value) -> TailResult<Value> {
    let b64 = get_str(payload, "audio_b64");
    if b64.is_empty() {
        return Ok(Value::Null);
    }
    let bytes = decode_b64(b64)?;
    match probe_duration_s_bytes(&bytes) {
        Some(d) => Ok(json!(d)),
        None => Ok(Value::Null),
    }
}

fn probe_wav_level_bytes(bytes: &[u8]) -> Option<(f64, f64)> {
    if bytes.len() < 44 || &bytes[..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return None;
    }
    let mut bits: Option<u16> = None;
    let mut audio_format: Option<u16> = None;
    let mut data_slice: Option<&[u8]> = None;
    let mut pos: usize = 12;
    let n = bytes.len();
    while pos.checked_add(8).is_some_and(|end| end <= n) {
        let chunk_id = &bytes[pos..pos + 4];
        let chunk_size = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().ok()?) as usize;
        let body = pos + 8;
        if chunk_id == b"fmt " && body.checked_add(16).is_some_and(|end| end <= n) {
            audio_format = Some(u16::from_le_bytes(bytes[body..body + 2].try_into().ok()?));
            bits = Some(u16::from_le_bytes(
                bytes[body + 14..body + 16].try_into().ok()?,
            ));
        } else if chunk_id == b"data" {
            let end = body.saturating_add(chunk_size).min(n);
            data_slice = Some(&bytes[body..end]);
            break;
        }
        let pad = chunk_size & 1;
        pos = body.checked_add(chunk_size)?.checked_add(pad)?;
    }
    let data = data_slice?;
    if bits != Some(16) || !matches!(audio_format, None | Some(1)) {
        return None;
    }
    let usable = data.len() - (data.len() % 2);
    if usable < 2 {
        return Some((0.0, 0.0));
    }
    let count = usable / 2;
    let mut peak: i32 = 0;
    let mut sq_sum: f64 = 0.0;
    for chunk in data[..usable].chunks_exact(2) {
        let s = i16::from_le_bytes([chunk[0], chunk[1]]);
        let a = (s as i32).abs();
        if a > peak {
            peak = a;
        }
        let sf = f64::from(s);
        sq_sum += sf * sf;
    }
    let norm = 32768.0;
    let rms = (sq_sum / count as f64).sqrt() / norm;
    Some((rms, f64::from(peak) / norm))
}

fn tr_probe_wav_level(payload: &Value) -> TailResult<Value> {
    let b64 = get_str(payload, "audio_b64");
    if b64.is_empty() {
        return Ok(Value::Null);
    }
    let bytes = decode_b64(b64)?;
    match probe_wav_level_bytes(&bytes) {
        Some((rms, peak)) => Ok(json!([rms, peak])),
        None => Ok(Value::Null),
    }
}

fn tr_is_silent_wav(payload: &Value) -> TailResult<Value> {
    let b64 = get_str(payload, "audio_b64");
    if b64.is_empty() {
        return Ok(Value::Bool(false));
    }
    let rms_floor = opt_f64(payload, "rms_floor").unwrap_or(0.006);
    let peak_floor = opt_f64(payload, "peak_floor").unwrap_or(0.03);
    let bytes = decode_b64(b64)?;
    match probe_wav_level_bytes(&bytes) {
        Some((rms, peak)) => Ok(Value::Bool(rms < rms_floor && peak < peak_floor)),
        None => Ok(Value::Bool(false)),
    }
}

fn tr_suspect_hallucination(payload: &Value) -> TailResult<Value> {
    let text = get_str(payload, "text");
    let duration_s = opt_f64(payload, "duration_s");
    let max_cps = opt_f64(payload, "max_cps").unwrap_or(25.0);
    let Some(dur) = duration_s.filter(|d| d.is_finite() && *d > 0.0) else {
        return Ok(Value::Bool(false));
    };
    if text.is_empty() {
        return Ok(Value::Bool(false));
    }
    let cps = (text.chars().count() as f64) / dur;
    Ok(Value::Bool(cps > max_cps))
}

fn tr_zh_variant_target(payload: &Value) -> TailResult<Value> {
    let Some(raw) = opt_str(payload, "raw") else {
        return Ok(json!({ "target": "zh-cn", "warn": Value::Null }));
    };
    let val = py_strip(raw).to_lowercase();
    if matches!(
        val.as_str(),
        "" | "off" | "no" | "none" | "0" | "false" | "raw"
    ) {
        return Ok(json!({ "target": Value::Null, "warn": Value::Null }));
    }
    if matches!(
        val.as_str(),
        "zh-cn" | "zh-hans" | "zh-sg" | "zh-my" | "zh-tw" | "zh-hant" | "zh-hk" | "zh-mo"
    ) {
        return Ok(json!({ "target": val, "warn": Value::Null }));
    }
    let locales = "zh-cn, zh-hans, zh-hant, zh-hk, zh-mo, zh-my, zh-sg, zh-tw";
    Ok(json!({
        "target": Value::Null,
        "warn": format!("TOFU_ASR_ZH_VARIANT={raw:?} is not a recognized zhconv locale ({locales}) — variant conversion disabled"),
    }))
}

fn tr_has_cjk(payload: &Value) -> TailResult<Value> {
    let text = get_str(payload, "text");
    let has = text
        .chars()
        .any(|ch| ('\u{4e00}'..='\u{9fff}').contains(&ch));
    Ok(Value::Bool(has))
}

fn tr_build_correction_messages(payload: &Value) -> TailResult<Value> {
    let text = get_str(payload, "text");
    let context = opt_str(payload, "context").filter(|s| !s.is_empty());
    let sys_prompt = "You correct raw speech-to-text transcripts. Fix homophones, \
punctuation, casing, and obvious proper-noun mis-hearings. Do NOT \
add, remove, summarize, translate, or answer content. Return ONLY \
the corrected transcript text.";
    let user = match context {
        Some(ctx) => format!("Context: {ctx}\n\nTranscript:\n{text}"),
        None => text.to_owned(),
    };
    Ok(json!({
        "messages": [
            { "role": "system", "content": sys_prompt },
            { "role": "user", "content": user },
        ]
    }))
}

fn tr_build_endpoint_request(payload: &Value) -> TailResult<Value> {
    let base = get_str(payload, "base_url").trim_end_matches('/');
    if base.is_empty() {
        return Ok(json!({
            "ok": false,
            "status": 503,
            "detail": "No base URL configured for transcription slot",
        }));
    }
    let url = format!("{base}/audio/transcriptions");
    let mut headers = Map::new();
    let api_key = get_str(payload, "api_key");
    if !api_key.is_empty() {
        headers.insert(
            "Authorization".into(),
            Value::String(format!("Bearer {api_key}")),
        );
    }
    merge_extra_headers(&mut headers, payload);
    let mut data = Map::new();
    data.insert(
        "model".into(),
        Value::String(get_str(payload, "model").to_owned()),
    );
    data.insert("response_format".into(), Value::String("json".into()));
    if let Some(lang) = opt_str(payload, "language").filter(|s| !s.is_empty()) {
        data.insert("language".into(), Value::String(lang.to_owned()));
    }
    if let Some(prompt) = opt_str(payload, "prompt").filter(|s| !s.is_empty()) {
        data.insert("prompt".into(), Value::String(prompt.to_owned()));
    }
    Ok(json!({
        "ok": true,
        "url": url,
        "headers": headers,
        "data": data,
    }))
}

fn tr_parse_endpoint_response(payload: &Value) -> TailResult<Value> {
    let status_code = opt_i64(payload, "status_code").unwrap_or(0);
    if status_code != 200 {
        let body = chars_prefix(get_str(payload, "raw_text"), 300);
        return Ok(json!({
            "ok": false,
            "status": 502,
            "detail": format!("Transcription provider returned HTTP {status_code}: {body}"),
        }));
    }
    if let Some(err) = opt_str(payload, "json_error").filter(|s| !s.is_empty()) {
        return Ok(json!({
            "ok": false,
            "status": 502,
            "detail": format!("Transcription response was not JSON: {err}"),
        }));
    }
    let body = payload.get("json_body").unwrap_or(&Value::Null);
    let text_raw = match body.get("text") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => py_str(other),
    };
    Ok(json!({
        "ok": true,
        "text": py_strip(&text_raw),
    }))
}

fn tr_build_chat_messages(payload: &Value) -> TailResult<Value> {
    let audio_b64 = get_str(payload, "audio_b64");
    let mime = get_str(payload, "mime");
    let fmt = audio_format_token_inner(mime);
    let base_instruction = non_empty_str(get_str(payload, "instruction"), AUDIO_CHAT_INSTRUCTION);
    let mut instruction = base_instruction.to_owned();
    if let Some(lang) = opt_str(payload, "language").filter(|s| !s.is_empty()) {
        instruction.push_str(&format!(" The spoken language is {lang}."));
    }
    if let Some(prompt) = opt_str(payload, "prompt").filter(|s| !s.is_empty()) {
        instruction.push_str(&format!(" Context terms: {prompt}"));
    }
    Ok(json!({
        "messages": [{
            "role": "user",
            "content": [
                {
                    "type": "input_audio",
                    "input_audio": { "data": audio_b64, "format": fmt }
                },
                {
                    "type": "text",
                    "text": instruction
                }
            ]
        }]
    }))
}

fn tr_validate_upload(payload: &Value) -> TailResult<Value> {
    let filename = get_str(payload, "filename");
    let mime = opt_str(payload, "mime").filter(|s| !s.is_empty());
    let byte_len = opt_i64(payload, "byte_len").unwrap_or(0);
    let endpoint_cap = opt_i64(payload, "endpoint_cap").unwrap_or(25 * 1024 * 1024);
    let inline_cap = opt_i64(payload, "inline_cap").unwrap_or(20 * 1024 * 1024);
    let duration_s = opt_f64(payload, "duration_s");
    let max_dur = opt_f64(payload, "max_duration_s").unwrap_or(600.0);

    if mime.is_none() {
        let accepted: Vec<&str> = ALLOWED_AUDIO_EXTENSIONS.iter().map(|(k, _)| *k).collect();
        return Ok(json!({
            "ok": false,
            "status": 400,
            "detail": format!(
                "Unsupported audio format: '{}'. Accepted: {}",
                filename,
                accepted.join(", ")
            ),
        }));
    }
    if byte_len <= 0 {
        return Ok(json!({
            "ok": false,
            "status": 400,
            "detail": "Empty audio upload",
        }));
    }
    let max_cap = endpoint_cap.max(inline_cap);
    if byte_len > max_cap {
        return Ok(json!({
            "ok": false,
            "status": 400,
            "detail": format!("Audio too large (max {} MB)", max_cap / (1024 * 1024)),
        }));
    }
    if let Some(dur) = duration_s {
        if dur > max_dur {
            return Ok(json!({
                "ok": false,
                "status": 400,
                "detail": format!("Audio too long ({dur:.0}s, max {max_dur:.0}s)"),
            }));
        }
    }
    Ok(json!({ "ok": true }))
}

fn tr_check_slot_cap(payload: &Value) -> TailResult<Value> {
    let mode = get_str(payload, "mode");
    let byte_len = opt_i64(payload, "byte_len").unwrap_or(0);
    let endpoint_cap = opt_i64(payload, "endpoint_cap").unwrap_or(25 * 1024 * 1024);
    let inline_cap = opt_i64(payload, "inline_cap").unwrap_or(20 * 1024 * 1024);

    if mode == "chat" && byte_len > inline_cap {
        return Ok(json!({
            "ok": false,
            "status": 400,
            "detail": format!(
                "Audio too large for inline transcription (max {} MB)",
                inline_cap / (1024 * 1024)
            ),
        }));
    }
    if mode == "endpoint" && byte_len > endpoint_cap {
        return Ok(json!({
            "ok": false,
            "status": 400,
            "detail": format!("Audio too large (max {} MB)", endpoint_cap / (1024 * 1024)),
        }));
    }
    Ok(json!({ "ok": true }))
}

// ═══════════════════════════════════════════════════════════════════════════
//  Domain 3: text_lang
// ═══════════════════════════════════════════════════════════════════════════

const CHINESE_RATIO_THRESHOLD: f64 = 0.30;
const ENGLISH_RATIO_THRESHOLD: f64 = 0.55;
const MIN_CHARS_FOR_DETECTION: usize = 8;
const STALE_TRANSLATION_FRAC: f64 = 0.15;
const STALE_TRANSLATION_MIN_SOURCE_CHARS: usize = 500;
const SCRIPT_FASTPATH_RATIO: f64 = 0.50;
const LANG_CONFIDENCE_THRESHOLD: f64 = 0.70;
const LANG_HIGH_CONFIDENCE: f64 = 0.90;
const LANG_SHORT_TEXT_CHARS: usize = 20;
const LANG_THIN_LATIN_MARGIN: f64 = 0.15;

fn is_cjk_char(c: char) -> bool {
    ('\u{4e00}'..='\u{9fff}').contains(&c) || ('\u{3400}'..='\u{4dbf}').contains(&c)
}

fn is_latin_char(c: char) -> bool {
    c.is_ascii_alphabetic() || ('\u{00c0}'..='\u{024f}').contains(&c)
}

fn strip_all_whitespace(text: &str) -> String {
    text.chars().filter(|c| !py_isspace(*c)).collect()
}

fn cjk_ratio_inner(text: Option<&str>) -> f64 {
    let Some(t) = text.filter(|s| !s.is_empty()) else {
        return 0.0;
    };
    let mut total = 0usize;
    let mut cjk = 0usize;
    for ch in t.chars() {
        if py_isspace(ch) {
            continue;
        }
        total += 1;
        if is_cjk_char(ch) {
            cjk += 1;
        }
    }
    if total < MIN_CHARS_FOR_DETECTION || cjk == 0 {
        return 0.0;
    }
    cjk as f64 / total as f64
}

fn latin_ratio_inner(text: Option<&str>) -> f64 {
    let Some(t) = text.filter(|s| !s.is_empty()) else {
        return 0.0;
    };
    let mut total = 0usize;
    let mut latin = 0usize;
    for ch in t.chars() {
        if py_isspace(ch) {
            continue;
        }
        total += 1;
        if is_latin_char(ch) {
            latin += 1;
        }
    }
    if total < MIN_CHARS_FOR_DETECTION || latin == 0 {
        return 0.0;
    }
    latin as f64 / total as f64
}

fn guess_language_inner(text: Option<&str>) -> &'static str {
    let cjk = cjk_ratio_inner(text);
    let latin = latin_ratio_inner(text);
    if cjk == 0.0 && latin == 0.0 {
        return "unknown";
    }
    if cjk >= CHINESE_RATIO_THRESHOLD && latin >= 0.30 {
        return "mixed";
    }
    if cjk >= CHINESE_RATIO_THRESHOLD {
        return "zh";
    }
    if latin >= ENGLISH_RATIO_THRESHOLD {
        return "en";
    }
    "unknown"
}

fn default_script_matches(code: &str, ch: char) -> bool {
    match code {
        "ja" => ('\u{3040}'..='\u{309f}').contains(&ch) || ('\u{30a0}'..='\u{30ff}').contains(&ch),
        "ko" => ('\u{ac00}'..='\u{d7a3}').contains(&ch) || ('\u{1100}'..='\u{11ff}').contains(&ch),
        "zh" => is_cjk_char(ch),
        "ar" => ('\u{0600}'..='\u{06ff}').contains(&ch) || ('\u{0750}'..='\u{077f}').contains(&ch),
        "he" => ('\u{0590}'..='\u{05ff}').contains(&ch),
        "el" => ('\u{0370}'..='\u{03ff}').contains(&ch),
        "ru" => ('\u{0400}'..='\u{04ff}').contains(&ch),
        "th" => ('\u{0e00}'..='\u{0e7f}').contains(&ch),
        "hi" => ('\u{0900}'..='\u{097f}').contains(&ch),
        _ => false,
    }
}

const DEFAULT_SCRIPT_CODES: &[&str] = &["ja", "ko", "zh", "ar", "he", "el", "ru", "th", "hi"];

fn detect_script_inner(text: Option<&str>, custom_scripts: Option<&[Value]>) -> Option<String> {
    let t = text.filter(|s| !s.is_empty())?;
    let stripped = strip_all_whitespace(t);
    let total = stripped.chars().count();
    if total < MIN_CHARS_FOR_DETECTION {
        return None;
    }
    if let Some(custom) = custom_scripts {
        for entry in custom {
            let code = get_str(entry, "code");
            let pattern = get_str(entry, "pattern");
            if code.is_empty() || pattern.is_empty() {
                continue;
            }
            if let Ok(re) = Regex::new(pattern) {
                let n = re.find_iter(&stripped).count();
                if n > 0 && (n as f64) / (total as f64) >= SCRIPT_FASTPATH_RATIO {
                    return Some(code.to_owned());
                }
            }
        }
        return None;
    }
    for &code in DEFAULT_SCRIPT_CODES {
        let n = stripped
            .chars()
            .filter(|&c| default_script_matches(code, c))
            .count();
        if n > 0 && (n as f64) / (total as f64) >= SCRIPT_FASTPATH_RATIO {
            return Some(code.to_owned());
        }
    }
    None
}

fn heuristic_result_inner(text: Option<&str>) -> (&'static str, f64, &'static str) {
    match guess_language_inner(text) {
        "zh" => ("zh", cjk_ratio_inner(text).min(1.0), "heuristic"),
        "en" => ("en", latin_ratio_inner(text).min(1.0), "heuristic"),
        _ => ("unknown", 0.0, "heuristic"),
    }
}

fn multiword_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[^\W\d_]{2,}").unwrap())
}

fn heuristic_en_is_unreliable_inner(text: Option<&str>) -> bool {
    let Some(t) = text.filter(|s| !s.is_empty()) else {
        return false;
    };
    multiword_re().find_iter(t).take(2).count() >= 2
}

fn prepare_fasttext_sample_inner(text: &str) -> String {
    let mut out = String::new();
    let mut in_ws = false;
    for ch in text.chars() {
        if py_isspace(ch) {
            if !out.is_empty() {
                in_ws = true;
            }
        } else {
            if in_ws {
                out.push(' ');
                in_ws = false;
            }
            out.push(ch);
        }
    }
    chars_prefix(&out, 200)
}

fn tl_cjk_ratio(payload: &Value) -> TailResult<Value> {
    Ok(json!(cjk_ratio_inner(opt_str(payload, "text"))))
}

fn tl_latin_ratio(payload: &Value) -> TailResult<Value> {
    Ok(json!(latin_ratio_inner(opt_str(payload, "text"))))
}

fn tl_is_predominantly_chinese(payload: &Value) -> TailResult<Value> {
    Ok(Value::Bool(
        cjk_ratio_inner(opt_str(payload, "text")) >= CHINESE_RATIO_THRESHOLD,
    ))
}

fn tl_is_predominantly_english(payload: &Value) -> TailResult<Value> {
    Ok(Value::Bool(
        latin_ratio_inner(opt_str(payload, "text")) >= ENGLISH_RATIO_THRESHOLD,
    ))
}

fn tl_is_stale_partial_translation(payload: &Value) -> TailResult<Value> {
    let Some(source) = opt_str(payload, "source") else {
        return Ok(Value::Bool(false));
    };
    let Some(translated) = opt_str(payload, "translated") else {
        return Ok(Value::Bool(false));
    };
    let src_len = source.chars().count();
    let tr_len = translated.chars().count();
    if src_len <= STALE_TRANSLATION_MIN_SOURCE_CHARS || tr_len == 0 {
        return Ok(Value::Bool(false));
    }
    Ok(Value::Bool(
        (tr_len as f64) < (src_len as f64) * STALE_TRANSLATION_FRAC,
    ))
}

fn tl_guess_language(payload: &Value) -> TailResult<Value> {
    Ok(Value::String(
        guess_language_inner(opt_str(payload, "text")).to_owned(),
    ))
}

fn tl_detect_script(payload: &Value) -> TailResult<Value> {
    let custom = opt_arr(payload, "custom_scripts");
    match detect_script_inner(opt_str(payload, "text"), custom) {
        Some(code) => Ok(Value::String(code)),
        None => Ok(Value::Null),
    }
}

fn tl_heuristic_result(payload: &Value) -> TailResult<Value> {
    let (code, conf, src) = heuristic_result_inner(opt_str(payload, "text"));
    Ok(json!({ "code": code, "confidence": conf, "source": src }))
}

fn tl_heuristic_en_is_unreliable(payload: &Value) -> TailResult<Value> {
    Ok(Value::Bool(heuristic_en_is_unreliable_inner(opt_str(
        payload, "text",
    ))))
}

fn tl_needs_llm_correction(payload: &Value) -> TailResult<Value> {
    let confidence = opt_f64(payload, "confidence").unwrap_or(0.0);
    if confidence >= LANG_HIGH_CONFIDENCE {
        return Ok(Value::Bool(false));
    }
    if confidence < LANG_CONFIDENCE_THRESHOLD {
        return Ok(Value::Bool(true));
    }
    let text = opt_str(payload, "text").unwrap_or("");
    let non_ws = text.chars().filter(|c| !py_isspace(*c)).count();
    if non_ws < LANG_SHORT_TEXT_CHARS {
        return Ok(Value::Bool(true));
    }
    let custom = opt_arr(payload, "custom_scripts");
    if let Some(cands) = opt_arr(payload, "candidates") {
        if cands.len() >= 2 && detect_script_inner(Some(text), custom).is_none() {
            let s0 = cands[0].get("score").and_then(as_f64_loose).unwrap_or(0.0);
            let s1 = cands[1].get("score").and_then(as_f64_loose).unwrap_or(0.0);
            if (s0 - s1) < LANG_THIN_LATIN_MARGIN {
                return Ok(Value::Bool(true));
            }
        }
    }
    Ok(Value::Bool(false))
}

fn tl_detect_language_policy(payload: &Value) -> TailResult<Value> {
    let ft_avail = get_bool(payload, "fasttext_available", false);
    Ok(json!({
        "confidence_threshold": LANG_CONFIDENCE_THRESHOLD,
        "high_confidence": LANG_HIGH_CONFIDENCE,
        "short_text_chars": LANG_SHORT_TEXT_CHARS,
        "thin_latin_margin": LANG_THIN_LATIN_MARGIN,
        "fasttext_available": ft_avail,
    }))
}

fn tl_stale_translation_policy() -> TailResult<Value> {
    Ok(json!({
        "stale_frac": STALE_TRANSLATION_FRAC,
        "min_source_chars": STALE_TRANSLATION_MIN_SOURCE_CHARS,
    }))
}

fn tl_prepare_fasttext_sample(payload: &Value) -> TailResult<Value> {
    let text = get_str(payload, "text");
    Ok(Value::String(prepare_fasttext_sample_inner(text)))
}

fn tl_parse_fasttext_candidates(payload: &Value) -> TailResult<Value> {
    let Some(cands) = opt_arr(payload, "candidates").filter(|c| !c.is_empty()) else {
        return Ok(Value::Null);
    };
    let top = &cands[0];
    let raw_lang = get_str(top, "lang").to_lowercase();
    let code = if raw_lang.is_empty() {
        "unknown".to_owned()
    } else {
        raw_lang
    };
    let score = top.get("score").and_then(as_f64_loose).unwrap_or(0.0);
    Ok(json!({ "code": code, "confidence": score, "source": "fasttext" }))
}

fn tl_cascade_tier0(payload: &Value) -> TailResult<Value> {
    let Some(text) = opt_str(payload, "text") else {
        return Ok(json!({
            "resolved": true,
            "result": { "code": "unknown", "confidence": 0.0, "source": "unknown" },
        }));
    };
    if py_strip(text).is_empty() {
        return Ok(json!({
            "resolved": true,
            "result": { "code": "unknown", "confidence": 0.0, "source": "unknown" },
        }));
    }
    let custom = opt_arr(payload, "custom_scripts");
    if let Some(script) = detect_script_inner(Some(text), custom) {
        return Ok(json!({
            "resolved": true,
            "result": { "code": script, "confidence": 1.0, "source": "script" },
        }));
    }
    Ok(json!({
        "resolved": false,
        "sample": prepare_fasttext_sample_inner(text),
    }))
}

fn tl_cascade_no_fasttext(payload: &Value) -> TailResult<Value> {
    let text = opt_str(payload, "text");
    let allow_llm = get_bool(payload, "allow_llm", false);
    let has_corrector = get_bool(payload, "has_corrector", false);
    let (code, conf, src) = heuristic_result_inner(text);
    let should_escalate = allow_llm
        && has_corrector
        && (code == "unknown" || (code == "en" && heuristic_en_is_unreliable_inner(text)));
    Ok(json!({
        "result": { "code": code, "confidence": conf, "source": src },
        "should_escalate": should_escalate,
    }))
}

// ═══════════════════════════════════════════════════════════════════════════
//  Domain 4: mt_provider
// ═══════════════════════════════════════════════════════════════════════════

fn normalize_lang_inner(lang_name: &str) -> String {
    if lang_name.is_empty() {
        return "auto".to_owned();
    }
    let key = py_strip(lang_name).to_lowercase();
    let mapped = match key.as_str() {
        "中文" | "chinese" | "simplified chinese" | "简体中文" => "zh",
        "繁体中文" | "traditional chinese" => "cht",
        "english" | "英文" | "英语" => "en",
        "日文" | "日语" | "japanese" => "ja",
        "韩文" | "韩语" | "korean" => "ko",
        "french" | "法语" | "法文" => "fr",
        "german" | "德语" | "德文" => "de",
        "spanish" | "西班牙语" => "es",
        "russian" | "俄语" | "俄文" => "ru",
        "portuguese" | "葡萄牙语" => "pt",
        "italian" | "意大利语" => "it",
        "arabic" | "阿拉伯语" => "ar",
        "thai" | "泰语" => "th",
        "vietnamese" | "越南语" => "vi",
        "auto" | "" => "auto",
        other => other,
    };
    mapped.to_owned()
}

fn mt_normalize_lang(payload: &Value) -> TailResult<Value> {
    Ok(Value::String(normalize_lang_inner(get_str(
        payload, "lang",
    ))))
}

fn mt_resolve_config(payload: &Value) -> TailResult<Value> {
    let Some(cfg) = opt_obj(payload, "cfg") else {
        return Ok(json!({}));
    };
    if !cfg.get("enabled").is_some_and(py_truthy) {
        return Ok(json!({}));
    }
    Ok(Value::Object(cfg.clone()))
}

fn mt_is_configured(payload: &Value) -> TailResult<Value> {
    let Some(cfg) = opt_obj(payload, "cfg") else {
        return Ok(Value::Bool(false));
    };
    if !cfg.get("enabled").is_some_and(py_truthy) {
        return Ok(Value::Bool(false));
    }
    let has_provider = cfg.get("provider").is_some_and(py_truthy);
    let has_key = cfg.get("api_key").is_some_and(py_truthy);
    Ok(Value::Bool(has_provider && has_key))
}

fn code_block_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?s)```[\w]*\n.*?```").unwrap())
}

fn inline_code_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"`[^`\n]+`").unwrap())
}

fn md_prefix_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(#{1,6}\s+|[-*+]\s+|\d+\.\s+|>\s*)").unwrap())
}

fn md_structural_line_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(\s*[-*_]{3,}\s*|\s*\|[-:\s|]+\|\s*|\s*)$").unwrap())
}

fn extract_code_blocks_inner(text: &str) -> (String, Map<String, Value>) {
    let mut blocks = Map::new();
    let mut counter: usize = 0;

    let mut replace_pass = |input: &str, re: &Regex| -> String {
        let mut out = String::with_capacity(input.len());
        let mut last = 0usize;
        for m in re.find_iter(input) {
            out.push_str(&input[last..m.start()]);
            let key = format!("[CBLOCK_{counter}]");
            counter += 1;
            blocks.insert(key.clone(), Value::String(m.as_str().to_owned()));
            out.push_str(&key);
            last = m.end();
        }
        out.push_str(&input[last..]);
        out
    };

    let after_fenced = replace_pass(text, code_block_re());
    let after_inline = replace_pass(&after_fenced, inline_code_re());
    (after_inline, blocks)
}

fn restore_code_blocks_inner(text: &str, blocks: &Map<String, Value>) -> String {
    let mut out = text.to_owned();
    for (key, val) in blocks {
        if let Some(orig) = val.as_str() {
            out = out.replace(key, orig);
        }
    }
    out
}

fn extract_md_structure_inner(text: &str) -> (String, Vec<(String, String)>) {
    let mut prefixes = Vec::new();
    let mut cleaned = Vec::new();
    for line in text.split('\n') {
        if md_structural_line_re().is_match(line) || line.contains("[CBLOCK_") {
            prefixes.push((String::new(), String::new()));
            cleaned.push(line.to_owned());
            continue;
        }
        let stripped = line.trim_start_matches(py_isspace);
        let indent = &line[..line.len() - stripped.len()];
        if let Some(m) = md_prefix_re().find(stripped) {
            let prefix = m.as_str();
            let rest = &stripped[prefix.len()..];
            prefixes.push((prefix.to_owned(), indent.to_owned()));
            cleaned.push(format!("{indent}{rest}"));
        } else {
            prefixes.push((String::new(), indent.to_owned()));
            cleaned.push(line.to_owned());
        }
    }
    (cleaned.join("\n"), prefixes)
}

fn restore_md_structure_inner(text: &str, prefixes: &[(String, String)]) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut result = Vec::with_capacity(lines.len());
    if lines.len() == prefixes.len() {
        for (line, (prefix, indent)) in lines.iter().zip(prefixes.iter()) {
            if !prefix.is_empty() && !py_strip(line).is_empty() {
                let stripped = line.trim_start_matches(py_isspace);
                result.push(format!("{indent}{prefix}{stripped}"));
            } else {
                result.push((*line).to_owned());
            }
        }
    } else {
        let queue: Vec<(&str, &str)> = prefixes
            .iter()
            .filter(|(p, _)| !p.is_empty())
            .map(|(p, i)| (p.as_str(), i.as_str()))
            .collect();
        let mut qi = 0usize;
        for line in &lines {
            if qi < queue.len() && !py_strip(line).is_empty() {
                let (prefix, indent) = queue[qi];
                let stripped = line.trim_start_matches(py_isspace);
                if !md_prefix_re().is_match(stripped) {
                    result.push(format!("{indent}{prefix}{stripped}"));
                    qi += 1;
                } else {
                    result.push((*line).to_owned());
                }
            } else {
                result.push((*line).to_owned());
            }
        }
    }
    result.join("\n")
}

fn parse_prefix_pairs(val: Option<&[Value]>) -> Vec<(String, String)> {
    let Some(arr) = val else {
        return Vec::new();
    };
    arr.iter()
        .map(|item| {
            if let Some(pair) = item.as_array() {
                let p = pair
                    .first()
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let i = pair.get(1).and_then(Value::as_str).unwrap_or("").to_owned();
                (p, i)
            } else {
                (String::new(), String::new())
            }
        })
        .collect()
}

fn prefixes_to_json(prefixes: Vec<(String, String)>) -> Value {
    Value::Array(prefixes.into_iter().map(|(p, i)| json!([p, i])).collect())
}

fn mt_extract_code_blocks(payload: &Value) -> TailResult<Value> {
    let (cleaned, blocks) = extract_code_blocks_inner(get_str(payload, "text"));
    Ok(json!({ "text": cleaned, "blocks": blocks }))
}

fn mt_restore_code_blocks(payload: &Value) -> TailResult<Value> {
    let text = get_str(payload, "text");
    let empty = Map::new();
    let blocks = opt_obj(payload, "blocks").unwrap_or(&empty);
    Ok(Value::String(restore_code_blocks_inner(text, blocks)))
}

fn mt_extract_md_structure(payload: &Value) -> TailResult<Value> {
    let (cleaned, prefixes) = extract_md_structure_inner(get_str(payload, "text"));
    Ok(json!({ "text": cleaned, "prefixes": prefixes_to_json(prefixes) }))
}

fn mt_restore_md_structure(payload: &Value) -> TailResult<Value> {
    let text = get_str(payload, "text");
    let prefixes = parse_prefix_pairs(opt_arr(payload, "prefixes"));
    Ok(Value::String(restore_md_structure_inner(text, &prefixes)))
}

/// Pure-Rust RFC 1321 MD5 hex digest for NiuTrans v2 `authStr`.
fn md5_hex(input: &[u8]) -> String {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
        0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
        0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
        0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
        0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
        0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
        0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
        0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
        0xeb86d391,
    ];

    let bit_len = (input.len() as u64).wrapping_mul(8);
    let mut msg = input.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());

    let mut a0: u32 = 0x6745_2301;
    let mut b0: u32 = 0xefcd_ab89;
    let mut c0: u32 = 0x98ba_dcfe;
    let mut d0: u32 = 0x1032_5476;

    for chunk in msg.chunks_exact(64) {
        let mut m = [0u32; 16];
        for (i, word) in chunk.chunks_exact(4).enumerate() {
            m[i] = u32::from_le_bytes([word[0], word[1], word[2], word[3]]);
        }
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | ((!b) & d), i),
                16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | (!d)), (7 * i) % 16),
            };
            let f = f.wrapping_add(a).wrapping_add(K[i]).wrapping_add(m[g]);
            a = d;
            d = c;
            c = b;
            b = b.wrapping_add(f.rotate_left(S[i]));
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }

    let mut digest = [0u8; 16];
    digest[0..4].copy_from_slice(&a0.to_le_bytes());
    digest[4..8].copy_from_slice(&b0.to_le_bytes());
    digest[8..12].copy_from_slice(&c0.to_le_bytes());
    digest[12..16].copy_from_slice(&d0.to_le_bytes());
    hex::encode(digest)
}

fn mt_niutrans_plan(payload: &Value) -> TailResult<Value> {
    let cfg = payload.get("cfg").unwrap_or(&Value::Null);
    let api_key = get_str(cfg, "api_key");
    let app_id = get_str(cfg, "app_id");
    let api_url = py_strip(get_str(cfg, "api_url"));
    let src_lang = normalize_lang_inner(get_str(payload, "source"));
    let tgt_lang = normalize_lang_inner(get_str(payload, "target"));
    let version = if !app_id.is_empty() { "v2" } else { "v1" };
    Ok(json!({
        "version": version,
        "src_lang": src_lang,
        "tgt_lang": tgt_lang,
        "api_key": api_key,
        "app_id": app_id,
        "api_url": api_url,
    }))
}

fn mt_build_niutrans_v1_request(payload: &Value) -> TailResult<Value> {
    let text = get_str(payload, "text");
    let src_lang = get_str(payload, "src_lang");
    let tgt_lang = get_str(payload, "tgt_lang");
    let api_key = get_str(payload, "api_key");
    let api_url = get_str(payload, "api_url");
    let url = non_empty_str(
        api_url,
        "https://api.niutrans.com/NiuTransServer/translation",
    );
    Ok(json!({
        "url": url,
        "payload": {
            "src_text": text,
            "from": src_lang,
            "to": tgt_lang,
            "apikey": api_key,
        }
    }))
}

fn mt_parse_niutrans_v1_response(payload: &Value) -> TailResult<Value> {
    let Some(data) = opt_obj(payload, "data") else {
        return Ok(json!({
            "ok": false,
            "error": "NiuTrans API invalid response",
        }));
    };
    if data.contains_key("error_code") || data.contains_key("errorCode") {
        let err_code = data
            .get("error_code")
            .filter(|v| py_truthy(v))
            .or_else(|| data.get("errorCode"))
            .map(py_str)
            .unwrap_or_default();
        let err_msg = data
            .get("error_msg")
            .filter(|v| py_truthy(v))
            .or_else(|| data.get("errorMsg"))
            .map(py_str)
            .unwrap_or_default();
        return Ok(json!({
            "ok": false,
            "error": format!("NiuTrans API error {err_code}: {err_msg}"),
        }));
    }
    let result = data
        .get("tgt_text")
        .and_then(Value::as_str)
        .map(py_strip)
        .unwrap_or("");
    if result.is_empty() {
        return Ok(json!({
            "ok": false,
            "error": "NiuTrans returned empty translation",
        }));
    }
    Ok(json!({ "ok": true, "result": result }))
}

fn mt_build_niutrans_v2_request(payload: &Value) -> TailResult<Value> {
    let text = get_str(payload, "text");
    let src_lang = get_str(payload, "src_lang");
    let tgt_lang = get_str(payload, "tgt_lang");
    let api_key = get_str(payload, "api_key");
    let app_id = get_str(payload, "app_id");
    let api_url = get_str(payload, "api_url");
    let timestamp = get_str(payload, "timestamp");
    let url = non_empty_str(api_url, "https://api.niutrans.com/v2/text/translate");

    let mut auth_params = BTreeMap::new();
    auth_params.insert("appId", app_id);
    auth_params.insert("apikey", api_key);
    auth_params.insert("from", src_lang);
    auth_params.insert("srcText", text);
    auth_params.insert("timestamp", timestamp);
    auth_params.insert("to", tgt_lang);

    let param_str: String = auth_params
        .iter()
        .filter(|(_, v)| !v.is_empty())
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&");
    let auth_str = md5_hex(param_str.as_bytes());

    Ok(json!({
        "url": url,
        "payload": {
            "appId": app_id,
            "from": src_lang,
            "srcText": text,
            "timestamp": timestamp,
            "to": tgt_lang,
            "authStr": auth_str,
        }
    }))
}

fn mt_parse_niutrans_v2_response(payload: &Value) -> TailResult<Value> {
    let Some(data) = opt_obj(payload, "data") else {
        return Ok(json!({
            "ok": false,
            "error": "NiuTrans v2 API invalid response",
        }));
    };
    if data.contains_key("errorCode") {
        let err_code = data.get("errorCode").map(py_str).unwrap_or_default();
        let err_msg = data.get("errorMsg").map(py_str).unwrap_or_default();
        return Ok(json!({
            "ok": false,
            "error": format!("NiuTrans v2 API error {err_code}: {err_msg}"),
        }));
    }
    let result = data
        .get("tgtText")
        .and_then(Value::as_str)
        .map(py_strip)
        .unwrap_or("");
    if result.is_empty() {
        return Ok(json!({
            "ok": false,
            "error": "NiuTrans v2 returned empty translation",
        }));
    }
    Ok(json!({ "ok": true, "result": result }))
}

fn mt_prepare_translate(payload: &Value) -> TailResult<Value> {
    let cfg = opt_obj(payload, "cfg");
    let Some(cfg_map) = cfg.filter(|m| !m.is_empty()) else {
        return Err(TailError::value(
            "Machine translation provider not configured",
        ));
    };
    let text = get_str(payload, "text");
    let source = get_str(payload, "source");
    let target = non_empty_str(get_str(payload, "target"), "zh");
    let src_norm = normalize_lang_inner(source);
    let tgt_norm = normalize_lang_inner(target);
    if !src_norm.is_empty() && src_norm != "auto" && src_norm == tgt_norm {
        return Ok(json!({ "short_circuit": true, "text": text }));
    }
    let provider = cfg_map
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("niutrans");
    if provider != "niutrans" {
        return Err(TailError::value(format!("Unknown MT provider: {provider}")));
    }
    let (after_code, code_blocks) = extract_code_blocks_inner(text);
    let (clean_text, md_prefixes) = extract_md_structure_inner(&after_code);
    Ok(json!({
        "short_circuit": false,
        "provider": provider,
        "clean_text": clean_text,
        "code_blocks": code_blocks,
        "md_prefixes": prefixes_to_json(md_prefixes),
    }))
}

fn mt_finalize_translate(payload: &Value) -> TailResult<Value> {
    let translated = get_str(payload, "translated");
    let prefixes = parse_prefix_pairs(opt_arr(payload, "md_prefixes"));
    let restored_md = restore_md_structure_inner(translated, &prefixes);
    let restored = if let Some(blocks) = opt_obj(payload, "code_blocks").filter(|m| !m.is_empty()) {
        restore_code_blocks_inner(&restored_md, blocks)
    } else {
        restored_md
    };
    Ok(Value::String(restored))
}

fn mt_split_chunks(payload: &Value) -> TailResult<Value> {
    let text = get_str(payload, "text");
    let max_chunk = opt_i64(payload, "max_chunk").unwrap_or(4500).max(1) as usize;
    if text.chars().count() <= max_chunk {
        return Ok(json!([text]));
    }
    let mut chunks: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut cur_len: usize = 0;
    for para in text.split("\n\n") {
        let p_len = para.chars().count();
        if !current.is_empty() && cur_len + p_len + 2 > max_chunk {
            chunks.push(py_strip(&current).to_owned());
            current = para.to_owned();
            cur_len = p_len;
        } else if !current.is_empty() {
            current.push_str("\n\n");
            current.push_str(para);
            cur_len += 2 + p_len;
        } else {
            current = para.to_owned();
            cur_len = p_len;
        }
    }
    if !py_strip(&current).is_empty() {
        chunks.push(py_strip(&current).to_owned());
    }

    let mut final_chunks: Vec<String> = Vec::new();
    for chunk in chunks {
        if chunk.chars().count() <= max_chunk {
            final_chunks.push(chunk);
        } else {
            let mut cur = String::new();
            let mut c_len: usize = 0;
            for line in chunk.split('\n') {
                let l_len = line.chars().count();
                if !cur.is_empty() && c_len + l_len + 1 > max_chunk {
                    final_chunks.push(py_strip(&cur).to_owned());
                    cur = line.to_owned();
                    c_len = l_len;
                } else if !cur.is_empty() {
                    cur.push('\n');
                    cur.push_str(line);
                    c_len += 1 + l_len;
                } else {
                    cur = line.to_owned();
                    c_len = l_len;
                }
            }
            if !py_strip(&cur).is_empty() {
                final_chunks.push(py_strip(&cur).to_owned());
            }
        }
    }
    if final_chunks.is_empty() {
        final_chunks.push(text.to_owned());
    }
    Ok(Value::Array(
        final_chunks.into_iter().map(Value::String).collect(),
    ))
}

// ═══════════════════════════════════════════════════════════════════════════
//  Domain 5: tts
// ═══════════════════════════════════════════════════════════════════════════

const TTS_FALLBACK_VOICE: &str = "alloy";
const TTS_MIN_INPUT_CHARS: i64 = 200;
const TTS_MAX_INPUT_CHARS: i64 = 4096;

fn tts_resolve_config(payload: &Value) -> TailResult<Value> {
    let field = get_str(payload, "field");
    let cfg = payload.get("cfg").unwrap_or(&Value::Null);
    match field {
        "voice" => {
            let v = py_strip(get_str(cfg, "default_voice"));
            Ok(Value::String(
                if v.is_empty() { TTS_FALLBACK_VOICE } else { v }.to_owned(),
            ))
        }
        "format" => {
            let v = py_strip(get_str(cfg, "default_format")).to_lowercase();
            Ok(Value::String(if v.is_empty() {
                "wav".to_owned()
            } else {
                v
            }))
        }
        "speed" => Ok(json!(speech_speed(cfg.get("speed")))),
        "max_input_chars" => Ok(json!(speech_input_limit(
            cfg.get("max_input_chars"),
            get_str(payload, "env_max"),
        ))),
        other => Err(TailError::value(format!(
            "unknown tts config field: {other}"
        ))),
    }
}

/// Resolve the configured speech rate using the existing provider bounds.
pub fn speech_speed(configured: Option<&Value>) -> f64 {
    configured
        .filter(|value| py_truthy(value))
        .and_then(as_f64_loose)
        .filter(|value| (0.25..=4.0).contains(value))
        .unwrap_or(1.0)
}

/// The existing TTS configuration precedence and provider-facing text limit.
pub fn speech_input_limit(configured: Option<&Value>, env: &str) -> usize {
    configured
        .and_then(strict_int)
        .filter(|value| *value > 0)
        .or_else(|| py_strip(env).parse::<i64>().ok().filter(|value| *value > 0))
        .map_or(2000, |value| value.clamp(TTS_MIN_INPUT_CHARS, TTS_MAX_INPUT_CHARS) as usize)
}

fn tts_filter_sort_slots(payload: &Value) -> TailResult<Value> {
    let pinned = get_str(payload, "pinned_provider");
    let slots = opt_arr(payload, "slots").unwrap_or(&[]);
    let mut matched: Vec<(usize, f64)> = Vec::new();
    for (idx, slot) in slots.iter().enumerate() {
        let oauth = slot.get("oauth").is_some_and(py_truthy);
        if oauth {
            continue;
        }
        let provider_id = get_str(slot, "provider_id");
        if !pinned.is_empty() && provider_id != pinned {
            continue;
        }
        let caps = opt_arr(slot, "capabilities").unwrap_or(&[]);
        if !caps.iter().any(|c| c.as_str() == Some("tts")) {
            continue;
        }
        let score = opt_f64(slot, "score").unwrap_or(0.0);
        matched.push((idx, score));
    }
    matched.sort_by(|a, b| a.1.total_cmp(&b.1));
    Ok(Value::Array(
        matched.into_iter().map(|(i, _)| json!(i)).collect(),
    ))
}

fn tts_dedupe_models(payload: &Value) -> TailResult<Value> {
    let rows = opt_arr(payload, "rows").unwrap_or(&[]);
    let mut seen: HashSet<(String, String)> = HashSet::new();
    let mut out = Vec::new();
    for row in rows {
        let model = get_str(row, "model").to_owned();
        let provider_id = non_empty_str(get_str(row, "provider_id"), "default").to_owned();
        if seen.insert((model.clone(), provider_id.clone())) {
            out.push(json!({ "model": model, "provider_id": provider_id }));
        }
    }
    Ok(Value::Array(out))
}

struct ParsedWav<'a> {
    channels: u16,
    sampwidth: u16,
    framerate: u32,
    nframes: usize,
    pcm: &'a [u8],
}

fn parse_wav_blob(bytes: &[u8]) -> TailResult<ParsedWav<'_>> {
    parse_wav_blob_checked(bytes, false)
}

fn parse_wav_blob_checked(bytes: &[u8], strict: bool) -> TailResult<ParsedWav<'_>> {
    if bytes.len() < 12 || &bytes[..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err(TailError::value("file does not start with RIFF/WAVE id"));
    }
    if strict {
        let declared = u32::from_le_bytes(bytes[4..8].try_into().expect("RIFF header"));
        if u64::from(declared) + 8 != bytes.len() as u64 {
            return Err(TailError::value("invalid WAV RIFF size"));
        }
    }
    let mut channels: Option<u16> = None;
    let mut framerate: Option<u32> = None;
    let mut sampwidth: Option<u16> = None;
    let mut pcm: Option<&[u8]> = None;

    let mut pos: usize = 12;
    let n = bytes.len();
    while pos.checked_add(8).is_some_and(|end| end <= n) {
        let chunk_id = &bytes[pos..pos + 4];
        let chunk_size = u32::from_le_bytes(
            bytes[pos + 4..pos + 8]
                .try_into()
                .map_err(|_| TailError::value("truncated WAV chunk header"))?,
        ) as usize;
        let body = pos + 8;
        if chunk_id == b"fmt " {
            if (strict && chunk_size < 16) || body.checked_add(16).is_none_or(|end| end > n) {
                return Err(TailError::value("truncated WAV fmt chunk"));
            }
            let fmt_tag = u16::from_le_bytes([bytes[body], bytes[body + 1]]);
            if fmt_tag != 1 {
                return Err(TailError::value(format!(
                    "unsupported WAV format {fmt_tag}"
                )));
            }
            let ch = u16::from_le_bytes([bytes[body + 2], bytes[body + 3]]);
            let rate = u32::from_le_bytes([
                bytes[body + 4],
                bytes[body + 5],
                bytes[body + 6],
                bytes[body + 7],
            ]);
            let bits = u16::from_le_bytes([bytes[body + 14], bytes[body + 15]]);
            if ch == 0 || bits == 0 || bits % 8 != 0 {
                return Err(TailError::value("invalid WAV fmt parameters"));
            }
            if strict {
                let alignment = u16::from_le_bytes([bytes[body + 12], bytes[body + 13]]);
                let byte_rate = u32::from_le_bytes(bytes[body + 8..body + 12].try_into().expect("PCM format"));
                if ch.checked_mul(bits / 8) != Some(alignment)
                    || rate.checked_mul(u32::from(alignment)) != Some(byte_rate)
                {
                    return Err(TailError::value("invalid WAV byte rate or frame alignment"));
                }
            }
            channels = Some(ch);
            framerate = Some(rate);
            sampwidth = Some(bits / 8);
        } else if chunk_id == b"data" {
            let end = body.saturating_add(chunk_size).min(n);
            pcm = Some(&bytes[body..end]);
            break;
        }
        let pad = chunk_size & 1;
        pos = match body
            .checked_add(chunk_size)
            .and_then(|v| v.checked_add(pad))
        {
            Some(next) => next,
            None => break,
        };
    }

    let ch = channels.ok_or_else(|| TailError::value("WAV missing fmt chunk"))?;
    let sw = sampwidth.ok_or_else(|| TailError::value("WAV missing sample width"))?;
    let rate = framerate.ok_or_else(|| TailError::value("WAV missing framerate"))?;
    let data = pcm.ok_or_else(|| TailError::value("WAV missing data chunk"))?;
    let frame_size = usize::from(ch) * usize::from(sw);
    let nframes = data.len().checked_div(frame_size).unwrap_or(0);
    if strict && (rate == 0 || nframes == 0 || data.len() % frame_size != 0 || !matches!(sw, 1 | 2 | 3 | 4)) {
        return Err(TailError::value("invalid WAV PCM frames"));
    }
    Ok(ParsedWav {
        channels: ch,
        sampwidth: sw,
        framerate: rate,
        nframes,
        pcm: &data[..nframes * frame_size],
    })
}

fn encode_wav_blob(
    channels: u16,
    sampwidth: u16,
    framerate: u32,
    pcm: &[u8],
) -> TailResult<Vec<u8>> {
    let data_len = u32::try_from(pcm.len())
        .map_err(|_| TailError::overflow("WAV payload exceeds 4 GiB RIFF limit"))?;
    let riff_size = data_len
        .checked_add(36)
        .ok_or_else(|| TailError::overflow("WAV RIFF size overflow"))?;
    let block_align = channels
        .checked_mul(sampwidth)
        .ok_or_else(|| TailError::value("WAV block_align overflow"))?;
    let byte_rate = framerate
        .checked_mul(u32::from(block_align))
        .ok_or_else(|| TailError::value("WAV byte_rate overflow"))?;
    let bits_per_sample = sampwidth
        .checked_mul(8)
        .ok_or_else(|| TailError::value("WAV bits_per_sample overflow"))?;

    let mut out = Vec::with_capacity(44 + pcm.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&framerate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&bits_per_sample.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    out.extend_from_slice(pcm);
    Ok(out)
}

/// Inspect complete PCM WAV bytes as channels, sample width, sample rate and frame count.
pub fn pcm_wav_params(bytes: &[u8]) -> TailResult<[u64; 4]> {
    let wav = parse_wav_blob_checked(bytes, true)?;
    Ok([wav.channels.into(), wav.sampwidth.into(), wav.framerate.into(), wav.nframes as u64])
}

/// Assemble same-format PCM parts with the owner-supplied pauses.
pub fn join_pcm_wavs(parts: &[Vec<u8>], pause_ms: &[i64], byte_limit: usize) -> TailResult<Vec<u8>> {
    concat_pcm_parts(parts, pause_ms, Some(byte_limit)).map(|(wav, _)| wav)
}

fn tts_wav_params(payload: &Value) -> TailResult<Value> {
    let bytes = decode_b64(get_str(payload, "audio_b64"))?;
    let w = parse_wav_blob(&bytes)?;
    Ok(json!([w.channels, w.sampwidth, w.framerate, w.nframes]))
}

fn tts_wav_duration(payload: &Value) -> TailResult<Value> {
    let bytes = decode_b64(get_str(payload, "audio_b64"))?;
    let w = parse_wav_blob(&bytes)?;
    let dur = if w.framerate > 0 {
        w.nframes as f64 / f64::from(w.framerate)
    } else {
        0.0
    };
    Ok(json!(dur))
}

fn tts_silence_wav_bytes(payload: &Value) -> TailResult<Value> {
    let duration_s = opt_f64(payload, "duration_s").unwrap_or(0.0);
    let channels = opt_i64(payload, "channels").unwrap_or(1);
    let sampwidth = opt_i64(payload, "sampwidth").unwrap_or(2);
    let framerate = opt_i64(payload, "framerate").unwrap_or(24000);
    let ch = u16::try_from(channels).map_err(|_| TailError::value("invalid channels"))?;
    let sw = u16::try_from(sampwidth).map_err(|_| TailError::value("invalid sampwidth"))?;
    let rate = u32::try_from(framerate).map_err(|_| TailError::value("invalid framerate"))?;
    let frames = if duration_s > 0.0 && duration_s.is_finite() {
        (duration_s * f64::from(rate)) as usize
    } else {
        0
    };
    let pcm_len = frames
        .checked_mul(usize::from(ch))
        .and_then(|v| v.checked_mul(usize::from(sw)))
        .ok_or_else(|| TailError::overflow("silence WAV size overflow"))?;
    let pcm = vec![0u8; pcm_len];
    let wav = encode_wav_blob(ch, sw, rate, &pcm)?;
    Ok(Value::String(B64.encode(wav)))
}

fn tts_concat_wavs(payload: &Value) -> TailResult<Value> {
    let parts_b64 = opt_arr(payload, "parts_b64").unwrap_or(&[]);
    let pause_ms = opt_arr(payload, "pause_ms");

    let mut blobs: Vec<Vec<u8>> = Vec::new();
    for item in parts_b64 {
        if let Some(s) = item.as_str().filter(|s| !s.is_empty()) {
            let bytes = decode_b64(s)?;
            if !bytes.is_empty() {
                blobs.push(bytes);
            }
        }
    }
    let pauses = pause_ms
        .map(|values| values.iter().map(|value| as_i64_loose(value).unwrap_or(0)).collect::<Vec<_>>())
        .unwrap_or_default();
    let (wav, warnings) = concat_pcm_parts(&blobs, &pauses, None)?;
    Ok(json!({
        "audio_b64": B64.encode(wav),
        "warnings": warnings,
    }))
}

fn concat_pcm_parts(
    blobs: &[Vec<u8>],
    pause_ms: &[i64],
    byte_limit: Option<usize>,
) -> TailResult<(Vec<u8>, Vec<String>)> {
    let Some(first) = blobs.first() else {
        return Err(TailError::value("concat_wavs: no parts"));
    };
    let strict = byte_limit.is_some();
    let first = parse_wav_blob_checked(first, strict)?;
    let (channels, sampwidth, rate) = (first.channels, first.sampwidth, first.framerate);
    let frame_size = usize::from(channels) * usize::from(sampwidth);
    let mut pcm_out = Vec::new();
    let mut warnings = Vec::new();
    for (i, blob) in blobs.iter().enumerate() {
        let parsed = parse_wav_blob_checked(blob, strict)?;
        if (parsed.channels, parsed.sampwidth, parsed.framerate) != (channels, sampwidth, rate) {
            if strict {
                return Err(TailError::value("inconsistent WAV PCM format"));
            }
            warnings.push(format!(
                "part {i} params ({}, {}, {}) differ from first ({channels}, {sampwidth}, {rate}) — writing frames as-is",
                parsed.channels, parsed.sampwidth, parsed.framerate
            ));
        }
        let silence_frames = if i == 0 {
            0
        } else {
            let pause = pause_ms.get(i).copied().unwrap_or(0).max(0);
            ((f64::from(rate) * (pause as f64)) / 1000.0) as usize
        };
        let pause_end = silence_frames.checked_mul(frame_size)
            .and_then(|silence| pcm_out.len().checked_add(silence))
            .ok_or_else(|| TailError::overflow("WAV assembly size overflow"))?;
        let end = pause_end.checked_add(parsed.pcm.len())
            .ok_or_else(|| TailError::overflow("WAV assembly size overflow"))?;
        if byte_limit.is_some_and(|limit| end.checked_add(44).is_none_or(|total| total > limit)) {
            return Err(TailError::overflow("WAV assembly exceeds the byte limit"));
        }
        pcm_out.resize(pause_end, 0u8);
        pcm_out.extend_from_slice(parsed.pcm);
    }
    Ok((encode_wav_blob(channels, sampwidth, rate, &pcm_out)?, warnings))
}

fn tts_estimate_mp3_duration(payload: &Value) -> TailResult<Value> {
    let byte_len = opt_i64(payload, "byte_len").unwrap_or(0);
    let bitrate_kbps = opt_i64(payload, "bitrate_kbps").unwrap_or(128);
    if byte_len <= 0 || bitrate_kbps <= 0 {
        return Ok(json!(0.0));
    }
    Ok(json!(
        (byte_len as f64) * 8.0 / ((bitrate_kbps as f64) * 1000.0)
    ))
}

fn sniff_container_bytes(data: &[u8]) -> &'static str {
    if data.len() < 4 {
        return "unknown";
    }
    if data.len() >= 12 && &data[..4] == b"RIFF" && &data[8..12] == b"WAVE" {
        return "wav";
    }
    if &data[..3] == b"ID3" || (data[0] == 0xFF && (data[1] & 0xE0) == 0xE0) {
        return "mp3";
    }
    if &data[..4] == b"fLaC" {
        return "flac";
    }
    if &data[..4] == b"OggS" {
        return "ogg";
    }
    "unknown"
}

fn tts_sniff_container(payload: &Value) -> TailResult<Value> {
    let head = get_str(payload, "head_b64");
    if head.is_empty() {
        return Ok(Value::String("unknown".to_owned()));
    }
    let bytes = decode_b64(head)?;
    Ok(Value::String(sniff_container_bytes(&bytes).to_owned()))
}

fn tts_resolve_mime(payload: &Value) -> TailResult<Value> {
    let container = get_str(payload, "container");
    let mime = match container {
        "wav" => "audio/wav",
        "mp3" => "audio/mpeg",
        "flac" => "audio/flac",
        "ogg" => "audio/ogg",
        _ => match get_str(payload, "fmt").to_lowercase().as_str() {
            "wav" => "audio/wav",
            "mp3" => "audio/mpeg",
            "pcm" => "audio/pcm",
            "opus" => "audio/opus",
            "flac" => "audio/flac",
            "aac" => "audio/aac",
            _ => "application/octet-stream",
        },
    };
    Ok(Value::String(mime.to_owned()))
}

fn tts_build_speech_request(payload: &Value) -> TailResult<Value> {
    let base = get_str(payload, "base_url").trim_end_matches('/');
    if base.is_empty() {
        return Ok(json!({
            "ok": false,
            "status": 503,
            "detail": "No base URL configured for tts slot",
        }));
    }
    let url = format!("{base}/audio/speech");
    let mut headers = Map::new();
    let api_key = get_str(payload, "api_key");
    if !api_key.is_empty() {
        headers.insert(
            "Authorization".into(),
            Value::String(format!("Bearer {api_key}")),
        );
    }
    merge_extra_headers(&mut headers, payload);

    let mut body = Map::new();
    body.insert(
        "model".into(),
        Value::String(get_str(payload, "model").to_owned()),
    );
    body.insert(
        "input".into(),
        Value::String(get_str(payload, "text").to_owned()),
    );
    body.insert(
        "voice".into(),
        Value::String(get_str(payload, "voice").to_owned()),
    );
    let fmt = get_str(payload, "fmt");
    if !fmt.is_empty() {
        body.insert("response_format".into(), Value::String(fmt.to_owned()));
    }
    if let Some(speed) = opt_f64(payload, "speed") {
        if speed != 0.0 && (speed - 1.0).abs() > f64::EPSILON {
            body.insert("speed".into(), json!(speed));
        }
    }
    Ok(json!({
        "ok": true,
        "url": url,
        "headers": headers,
        "payload": body,
    }))
}

fn tts_validate_speech_response(payload: &Value) -> TailResult<Value> {
    let status_code = opt_i64(payload, "status_code").unwrap_or(0);
    if status_code != 200 {
        let body = chars_prefix(get_str(payload, "raw_text"), 300);
        return Ok(json!({
            "ok": false,
            "status": 502,
            "detail": format!("TTS provider returned HTTP {status_code}: {body}"),
        }));
    }
    let body_len = opt_i64(payload, "body_len").unwrap_or(0);
    if body_len <= 0 {
        return Ok(json!({
            "ok": false,
            "status": 502,
            "detail": "TTS provider returned an empty body",
        }));
    }
    Ok(json!({ "ok": true }))
}

fn tts_validate_synthesis_input(payload: &Value) -> TailResult<Value> {
    let text = py_strip(get_str(payload, "text"));
    if text.is_empty() {
        return Ok(json!({
            "ok": false,
            "status": 400,
            "detail": "Empty synthesis input",
        }));
    }
    Ok(json!({ "ok": true, "text": text }))
}

// ═══════════════════════════════════════════════════════════════════════════
//  Unit tests
// ═══════════════════════════════════════════════════════════════════════════

#[cfg(test)]
mod tests {
    use super::*;

    fn call(op: &str, payload: Value) -> Value {
        let mut st = State::default();
        dispatch(&mut st, op, &payload)
            .unwrap_or_else(|| panic!("op {op} not dispatched"))
            .unwrap_or_else(|e| panic!("op {op} failed: {e}"))
    }

    fn call_err(op: &str, payload: Value) -> TailError {
        let mut st = State::default();
        dispatch(&mut st, op, &payload)
            .unwrap_or_else(|| panic!("op {op} not dispatched"))
            .unwrap_err()
    }

    #[test]
    fn all_op_names_are_prefixed_unique_and_dispatched() {
        let mut seen = HashSet::new();
        let mut st = State::default();
        for &op in OP_NAMES {
            assert!(
                op.starts_with("image_gen.")
                    || op.starts_with("transcription.")
                    || op.starts_with("text_lang.")
                    || op.starts_with("mt_provider.")
                    || op.starts_with("tts."),
                "unexpected prefix: {op}"
            );
            assert!(seen.insert(op), "duplicate op: {op}");
            assert!(
                dispatch(&mut st, op, &json!({})).is_some(),
                "OP_NAMES entry not handled by dispatch: {op}"
            );
        }
        assert!(dispatch(&mut st, "other.unknown", &json!({})).is_none());
    }

    #[test]
    fn image_gen_models_sizes_and_urls() {
        assert_eq!(
            call(
                "image_gen.is_openai_model",
                json!({"model": "gpt-image-2.5-sunburst"})
            ),
            json!(true)
        );
        assert_eq!(
            call("image_gen.is_openai_model", json!({"model": "GPT-IMAGE-2"})),
            json!(true)
        );
        assert_eq!(
            call(
                "image_gen.is_openai_model",
                json!({"model": "gemini-3-pro-image-preview"})
            ),
            json!(false)
        );
        assert_eq!(
            call(
                "image_gen.size_for_openai",
                json!({"model": "gpt-image-2.5-sunburst", "aspect_ratio": "16:9", "resolution": "2K"})
            ),
            json!("2560x1440")
        );
        assert_eq!(
            call(
                "image_gen.size_for_openai",
                json!({"model": "gpt-image-2", "aspect_ratio": "1:1", "resolution": "2K"})
            ),
            json!("1024x1024")
        );
        assert_eq!(
            call(
                "image_gen.friday_base_from_url",
                json!({"base_url": "https://api.openai.com/v1/openai", "default_base": ""})
            ),
            json!("https://api.openai.com")
        );
        assert_eq!(
            call(
                "image_gen.api_base_from_url",
                json!({"base_url": "https://yeysai.com/v1/", "default_base": ""})
            ),
            json!("https://yeysai.com/v1")
        );
    }

    #[test]
    fn image_gen_openai_gemini_chat_and_retry() {
        let req = call(
            "image_gen.build_openai_edit_request",
            json!({
                "prompt": "make blue",
                "model": "gpt-image-1.5",
                "api_key": "k",
                "aspect_ratio": "1:1",
                "resolution": "1K",
                "source_images": [{"image_b64": "data:image/png;base64,QUJD"}],
                "friday_base": "https://gw.test",
            }),
        );
        assert_eq!(req["ok"], true);
        assert_eq!(req["body"]["image"], "QUJD");

        let parsed_chat = call(
            "image_gen.parse_chat_response",
            json!({
                "data": {
                    "choices": [{
                        "message": {
                            "content": "Here it is data:image/webp;base64,QUJDRA=="
                        }
                    }]
                }
            }),
        );
        assert_eq!(parsed_chat["ok"], true);
        assert_eq!(parsed_chat["mime_type"], "image/webp");
        assert_eq!(parsed_chat["image_b64"], "QUJDRA==");
        assert_eq!(parsed_chat["text"], "Here it is");

        let err = call_err("image_gen.retry_init", json!({"max_429_attempts": true}));
        assert_eq!(err.error_type, "ValueError");
        let err2 = call_err("image_gen.retry_init", json!({"max_429_attempts": 0}));
        assert_eq!(err2.error_type, "ValueError");

        let st = call(
            "image_gen.retry_init",
            json!({"max_retries": 2, "max_429_attempts": 3}),
        );
        let http_res = call(
            "image_gen.retry_on_http_error",
            json!({
                "state": st,
                "status_code": 400,
                "body": "blocked by safety_violations",
                "use_model": "m1",
            }),
        );
        assert_eq!(http_res["action"], "return");
        assert_eq!(http_res["slot_penalty"], 0);
        assert_eq!(http_res["result"]["client_error"], true);
        assert_eq!(http_res["result"]["safety_blocked"], true);
    }

    #[test]
    fn transcription_wav_probes_and_zh_target() {
        // 1s silent 8kHz mono 16-bit PCM WAV
        let silent_b64 = call(
            "tts.silence_wav_bytes",
            json!({"duration_s": 1.0, "channels": 1, "sampwidth": 2, "framerate": 8000}),
        );
        let dur = call(
            "transcription.probe_duration_s",
            json!({"audio_b64": silent_b64}),
        );
        assert!((dur.as_f64().unwrap() - 1.0).abs() < 0.01);
        assert_eq!(
            call(
                "transcription.is_silent_wav",
                json!({"audio_b64": silent_b64})
            ),
            json!(true)
        );

        // Non-silent PCM WAV
        let mut pcm = Vec::new();
        for i in 0..800 {
            let s = if i % 2 == 0 { 10000i16 } else { -10000i16 };
            pcm.extend_from_slice(&s.to_le_bytes());
        }
        let loud = encode_wav_blob(1, 2, 8000, &pcm).unwrap();
        let loud_b64 = B64.encode(&loud);
        assert_eq!(
            call(
                "transcription.is_silent_wav",
                json!({"audio_b64": loud_b64})
            ),
            json!(false)
        );

        assert_eq!(
            call(
                "transcription.allowed_audio_upload",
                json!({"filename": "clip.WEBM"})
            ),
            json!("audio/webm")
        );
        assert_eq!(
            call(
                "transcription.allowed_audio_upload",
                json!({"filename": "notes.txt"})
            ),
            Value::Null
        );
        assert_eq!(
            call("transcription.zh_variant_target", json!({}))["target"],
            json!("zh-cn")
        );
        assert_eq!(
            call("transcription.zh_variant_target", json!({"raw": "  OFF "}))["target"],
            Value::Null
        );
        assert_eq!(
            call("transcription.zh_variant_target", json!({"raw": " ZH-TW "}))["target"],
            json!("zh-tw")
        );
    }

    #[test]
    fn text_lang_ratios_scripts_and_cascade() {
        assert_eq!(
            call(
                "text_lang.guess_language",
                json!({"text": "你好世界，今天天气不错，我们去散步吧"})
            ),
            json!("zh")
        );
        assert_eq!(
            call(
                "text_lang.guess_language",
                json!({"text": "Hello world, today the weather is nice."})
            ),
            json!("en")
        );
        assert_eq!(
            call(
                "text_lang.guess_language",
                json!({"text": "今天的会议讨论了deep learning和transformer architecture的最新进展和应用"})
            ),
            json!("mixed")
        );
        assert_eq!(
            call(
                "text_lang.detect_script",
                json!({"text": "こんにちは、お元気ですか"})
            ),
            json!("ja")
        );
        assert_eq!(
            call(
                "text_lang.detect_script",
                json!({"text": "你好世界，今天天气很好啊", "custom_scripts": []})
            ),
            Value::Null
        );
        assert_eq!(
            call(
                "text_lang.heuristic_en_is_unreliable",
                json!({"text": "Guten Tag alle"})
            ),
            json!(true)
        );
        assert_eq!(
            call(
                "text_lang.heuristic_en_is_unreliable",
                json!({"text": "ok"})
            ),
            json!(false)
        );
        assert_eq!(
            call(
                "text_lang.needs_llm_correction",
                json!({
                    "confidence": 0.75,
                    "text": "this is a medium length latin sentence",
                    "candidates": [{"lang": "en", "score": 0.75}, {"lang": "de", "score": 0.70}],
                })
            ),
            json!(true)
        );
        assert_eq!(
            call(
                "text_lang.needs_llm_correction",
                json!({"confidence": 0.99, "text": "Ciao amico"})
            ),
            json!(false)
        );
    }

    #[test]
    fn rfc1321_md5_vectors_and_mt_markdown() {
        assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5_hex(b"a"), "0cc175b9c0f1b6a831c399e269772661");
        assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(
            md5_hex(b"message digest"),
            "f96b697d7cb7938d525a2f31aaf161d0"
        );
        assert_eq!(
            md5_hex(b"abcdefghijklmnopqrstuvwxyz"),
            "c3fcd3d76192e4007dfb496cca67e13b"
        );
        assert_eq!(
            md5_hex(b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789"),
            "d174ab98d277d9f5a5611c2c9f419d9f"
        );
        assert_eq!(
            md5_hex(
                b"12345678901234567890123456789012345678901234567890123456789012345678901234567890"
            ),
            "57edf4a22be3c955ac49da2e2107b67a"
        );

        let src = "### Title\n\n- item `code`\n```py\nx = 1\n```\n";
        let ext = call("mt_provider.extract_code_blocks", json!({"text": src}));
        let md = call(
            "mt_provider.extract_md_structure",
            json!({"text": ext["text"]}),
        );
        let restored_md = call(
            "mt_provider.restore_md_structure",
            json!({"text": md["text"], "prefixes": md["prefixes"]}),
        );
        let restored = call(
            "mt_provider.restore_code_blocks",
            json!({"text": restored_md, "blocks": ext["blocks"]}),
        );
        assert_eq!(restored, json!(src));

        let chunks = call(
            "mt_provider.split_chunks",
            json!({"text": "aaaa\n\nbbbb\n\ncccc", "max_chunk": 10}),
        );
        assert_eq!(chunks, json!(["aaaa\n\nbbbb", "cccc"]));
    }

    #[test]
    fn complete_pcm_audio_preserves_measured_samples_and_rejects_inconsistent_parts() {
        let first = encode_wav_blob(1, 2, 8000, &[1, 0, 2, 0]).unwrap();
        let second = encode_wav_blob(1, 2, 8000, &[3, 0, 4, 0]).unwrap();
        let mixed = encode_wav_blob(1, 2, 16000, &[3, 0, 4, 0]).unwrap();
        assert_eq!(pcm_wav_params(&first).unwrap(), [1, 2, 8000, 2]);
        let joined = join_pcm_wavs(&[first.clone(), second], &[0, 1], 128).unwrap();
        assert_eq!(pcm_wav_params(&joined).unwrap(), [1, 2, 8000, 12]);
        assert_eq!(&joined[44..48], &[1, 0, 2, 0]);
        assert_eq!(&joined[48..64], &[0; 16]);
        assert_eq!(&joined[64..], &[3, 0, 4, 0]);
        assert!(pcm_wav_params(&first[..first.len() - 1]).is_err());
        let mut bad_alignment = first.clone();
        bad_alignment[32] = 4;
        assert!(pcm_wav_params(&bad_alignment).is_err());
        assert!(join_pcm_wavs(&[first.clone(), mixed], &[0, 1], 128).is_err());
        assert!(join_pcm_wavs(&[first], &[0], 45).is_err());
    }

    #[test]
    fn tts_wav_concat_and_sniff() {
        let a = call(
            "tts.silence_wav_bytes",
            json!({"duration_s": 0.2, "channels": 1, "sampwidth": 2, "framerate": 8000}),
        );
        let b = call(
            "tts.silence_wav_bytes",
            json!({"duration_s": 0.3, "channels": 1, "sampwidth": 2, "framerate": 8000}),
        );
        let joined = call(
            "tts.concat_wavs",
            json!({"parts_b64": [a, b], "pause_ms": [0, 500]}),
        );
        let dur = call(
            "tts.wav_duration",
            json!({"audio_b64": joined["audio_b64"]}),
        );
        assert!((dur.as_f64().unwrap() - 1.0).abs() < 0.02);
        let params = call("tts.wav_params", json!({"audio_b64": joined["audio_b64"]}));
        assert_eq!(params, json!([1, 2, 8000, 8000]));

        let mp3_head = B64.encode(b"\xff\xfb\x00\x00");
        assert_eq!(
            call("tts.sniff_container", json!({"head_b64": mp3_head})),
            json!("mp3")
        );
        assert_eq!(
            call(
                "tts.estimate_mp3_duration",
                json!({"byte_len": 16000, "bitrate_kbps": 128})
            ),
            json!(1.0)
        );
    }

    #[test]
    fn image_gen_gemini_download_and_429_exhaustion() {
        let g_req = call(
            "image_gen.build_gemini_request",
            json!({
                "prompt": "draw a cat",
                "model": "gemini-3-pro-image-preview",
                "api_key": "sk-g",
                "aspect_ratio": "16:9",
                "resolution": "2k",
                "friday_base": "https://gw.test",
            }),
        );
        assert_eq!(
            g_req["submit_url"],
            "https://gw.test/v1/google/models/gemini-3-pro-image-preview:imageGenerate"
        );
        assert_eq!(
            g_req["body"]["generationConfig"]["imageConfig"]["imageSize"],
            "2K"
        );
        assert_eq!(
            g_req["body"]["generationConfig"]["imageConfig"]["aspectRatio"],
            "16:9"
        );

        let sub = call(
            "image_gen.parse_gemini_submit",
            json!({"raw_text": "  \"task-42\" \n", "base": "https://gw.test"}),
        );
        assert_eq!(sub["ok"], true);
        assert_eq!(sub["task_id"], "task-42");

        let blocked = call(
            "image_gen.extract_gemini_result",
            json!({"result_data": {"promptFeedback": {"blockReason": "SAFETY"}}}),
        );
        assert_eq!(blocked["status"], "error");
        assert_eq!(blocked["result"]["block_reason"], "SAFETY");

        let mime = call(
            "image_gen.resolve_download_mime",
            json!({"content_type": "image/jpeg; charset=binary", "url": "https://x/a", "default_mime": "image/png"}),
        );
        assert_eq!(mime, json!("image/jpeg"));
        assert!(
            call_err(
                "image_gen.validate_declared_length",
                json!({"declared": "200", "limit": 100})
            )
            .error_type
                == "ValueError"
        );

        let mut st = call(
            "image_gen.retry_init",
            json!({"max_retries": 0, "max_429_attempts": 2}),
        );
        let r1 = call(
            "image_gen.retry_on_429",
            json!({"state": st, "use_model": "m"}),
        );
        assert_eq!(r1["action"], "sleep_retry");
        st = r1["state"].clone();
        let r2 = call(
            "image_gen.retry_on_429",
            json!({"state": st, "use_model": "m"}),
        );
        assert_eq!(r2["action"], "return");
        assert_eq!(r2["result"]["rate_limited"], true);
    }

    #[test]
    fn transcription_slots_caps_and_wire_shapes() {
        let idx = call(
            "transcription.filter_sort_slots",
            json!({
                "pinned_provider": "",
                "slots": [
                    {"capabilities": ["text"], "oauth": false, "provider_id": "p0", "score": 0.1},
                    {"capabilities": ["transcription"], "oauth": true, "provider_id": "p1", "score": 0.2},
                    {"capabilities": ["audio_chat"], "oauth": false, "provider_id": "p2", "score": 5.0},
                    {"capabilities": ["transcription"], "oauth": false, "provider_id": "p3", "score": 1.0},
                ]
            }),
        );
        assert_eq!(idx, json!([3, 2]));
        assert_eq!(
            call(
                "transcription.slot_audio_mode",
                json!({"capabilities": ["transcription", "audio_chat"]})
            ),
            json!("endpoint")
        );
        assert_eq!(
            call(
                "transcription.slot_audio_mode",
                json!({"capabilities": ["audio_chat"]})
            ),
            json!("chat")
        );
        let cap_err = call(
            "transcription.check_slot_cap",
            json!({"mode": "chat", "byte_len": 2048, "endpoint_cap": 10000, "inline_cap": 1024}),
        );
        assert_eq!(cap_err["ok"], false);
        assert_eq!(cap_err["status"], 400);

        let ep = call(
            "transcription.build_endpoint_request",
            json!({"base_url": "https://stt.test/v1/", "api_key": "", "model": "whisper-1", "language": "zh"}),
        );
        assert_eq!(ep["ok"], true);
        assert_eq!(ep["url"], "https://stt.test/v1/audio/transcriptions");
        assert!(ep["headers"].get("Authorization").is_none());
        assert_eq!(ep["data"]["language"], "zh");

        assert_eq!(
            call(
                "transcription.suspect_hallucination",
                json!({"text": "x".repeat(100), "duration_s": 1.0, "max_cps": 25.0})
            ),
            json!(true)
        );
        assert_eq!(
            call(
                "transcription.suspect_hallucination",
                json!({"text": "x".repeat(100), "duration_s": Value::Null, "max_cps": 25.0})
            ),
            json!(false)
        );
    }

    #[test]
    fn text_lang_stale_policy_and_cascade_helpers() {
        let long_src = "a".repeat(600);
        assert_eq!(
            call(
                "text_lang.is_stale_partial_translation",
                json!({"source": long_src, "translated": "short"})
            ),
            json!(true)
        );
        assert_eq!(
            call(
                "text_lang.is_stale_partial_translation",
                json!({"source": "short", "translated": "s"})
            ),
            json!(false)
        );
        let pol = call(
            "text_lang.detect_language_policy",
            json!({"fasttext_available": true}),
        );
        assert_eq!(pol["confidence_threshold"], json!(0.7));
        assert_eq!(pol["fasttext_available"], json!(true));
        let st_pol = call("text_lang.stale_translation_policy", json!({}));
        assert_eq!(st_pol["min_source_chars"], json!(500));

        let t0 = call(
            "text_lang.cascade_tier0",
            json!({"text": "  hello   world\n\tfoo  "}),
        );
        assert_eq!(t0["resolved"], false);
        assert_eq!(t0["sample"], "hello world foo");

        let nf = call(
            "text_lang.cascade_no_fasttext",
            json!({"text": "Guten Tag, wie geht es dir?", "allow_llm": true, "has_corrector": true}),
        );
        assert_eq!(nf["result"]["code"], "en");
        assert_eq!(nf["should_escalate"], true);
    }

    #[test]
    fn mt_provider_niutrans_and_translate_pipeline() {
        assert_eq!(
            call("mt_provider.normalize_lang", json!({"lang": "繁体中文"})),
            json!("cht")
        );
        assert_eq!(
            call("mt_provider.normalize_lang", json!({"lang": ""})),
            json!("auto")
        );

        let v2 = call(
            "mt_provider.build_niutrans_v2_request",
            json!({
                "text": "hello",
                "src_lang": "en",
                "tgt_lang": "zh",
                "api_key": "secret",
                "app_id": "app1",
                "api_url": "",
                "timestamp": "1700000000000",
            }),
        );
        let expected_auth = md5_hex(
            b"apikey=secret&appId=app1&from=en&srcText=hello&timestamp=1700000000000&to=zh",
        );
        assert_eq!(v2["payload"]["authStr"], json!(expected_auth));

        let bad_v1 = call(
            "mt_provider.parse_niutrans_v1_response",
            json!({"data": ["not-obj"]}),
        );
        assert_eq!(bad_v1["ok"], false);
        let err_v2 = call(
            "mt_provider.parse_niutrans_v2_response",
            json!({"data": {"errorCode": "13001", "errorMsg": "bad key"}}),
        );
        assert_eq!(err_v2["ok"], false);

        let prep = call(
            "mt_provider.prepare_translate",
            json!({
                "text": "## Heading\nUse `foo()` now",
                "source": "en",
                "target": "zh",
                "cfg": {"enabled": true, "provider": "niutrans", "api_key": "k"},
            }),
        );
        assert_eq!(prep["short_circuit"], false);
        let fin = call(
            "mt_provider.finalize_translate",
            json!({
                "translated": "标题\n现在使用 [CBLOCK_0]",
                "md_prefixes": prep["md_prefixes"],
                "code_blocks": prep["code_blocks"],
            }),
        );
        assert_eq!(fin, json!("## 标题\n现在使用 `foo()`"));
    }

    #[test]
    fn tts_config_clamping_and_speech_wire() {
        assert_eq!(
            call(
                "tts.resolve_config",
                json!({"cfg": {"max_input_chars": 1}, "field": "max_input_chars"})
            ),
            json!(200)
        );
        assert_eq!(
            call(
                "tts.resolve_config",
                json!({"cfg": {"max_input_chars": 99999}, "field": "max_input_chars"})
            ),
            json!(4096)
        );
        assert_eq!(
            call(
                "tts.resolve_config",
                json!({"cfg": {}, "field": "max_input_chars", "env_max": "1500"})
            ),
            json!(1500)
        );
        let req = call(
            "tts.build_speech_request",
            json!({"base_url": "https://tts.test/v1/", "api_key": "", "model": "tts-1", "text": "hi", "voice": "alloy", "fmt": "wav", "speed": 1.0}),
        );
        assert_eq!(req["ok"], true);
        assert!(req["headers"].get("Authorization").is_none());
        assert!(req["payload"].get("speed").is_none());

        let empty_in = call("tts.validate_synthesis_input", json!({"text": "   "}));
        assert_eq!(empty_in["ok"], false);
        assert_eq!(empty_in["status"], 400);
    }
}
