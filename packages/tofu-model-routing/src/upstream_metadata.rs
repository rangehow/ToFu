//! Real upstream metadata extraction for provider `/models` discovery payloads
//! (OpenRouter, OpenAI, Codex `codex_models_cache.json`, Anthropic, Google
//! Gemini `/v1beta/models`, and local CLI runtimes).
//!
//! Strictly follows `docs/MODEL_REGISTRATION.md`: never fabricates missing
//! pricing, context windows, or capabilities. Every extracted field is grounded
//! in the upstream payload and carries explicit provenance (`upstream_reported`
//! vs `unverified`).

use std::collections::BTreeSet;

use serde_json::{json, Map, Value};

use crate::json_util::{as_exact_i64, as_finite_f64, as_plain_object};
use crate::providers::infer_non_chat_capability;

/// Official capability vocabulary published by `/api/v4/capabilities`.
const OFFICIAL_CAPABILITY_VOCAB: &[&str] = &[
    "text",
    "vision",
    "video",
    "thinking",
    "cheap",
    "image_gen",
    "video_gen",
    "embedding",
    "reranking",
    "transcription",
    "tts",
    "audio_gen",
    "audio_chat",
];

#[derive(Clone, Debug, PartialEq)]
pub struct UpstreamModelMetadata {
    pub raw_id: String,
    pub display_name: Option<String>,
    pub context_window: Option<i64>,
    pub max_output_tokens: Option<i64>,
    pub capabilities: Vec<String>,
    pub actual_pricing: Option<Value>,
    pub inference_profile: Option<Value>,
    pub free_tier: bool,
    pub has_real_metadata: bool,
}

impl UpstreamModelMetadata {
    pub fn provenance(&self) -> &'static str {
        if self.has_real_metadata {
            "upstream_reported"
        } else {
            "unverified"
        }
    }
}

fn parse_positive_int(val: Option<&Value>) -> Option<i64> {
    let v = val?;
    if let Some(n) = as_exact_i64(v).filter(|&n| n > 0) {
        return Some(n);
    }
    v.as_str()
        .and_then(|s| s.trim().parse::<i64>().ok())
        .filter(|&n| n > 0)
}

fn parse_nonneg_number(val: Option<&Value>) -> Option<f64> {
    let v = val?;
    if let Some(f) = as_finite_f64(v).filter(|&f| f >= 0.0) {
        return Some(f);
    }
    v.as_str()
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|&f| f.is_finite() && f >= 0.0)
}

fn round6(value: f64) -> f64 {
    (value * 1_000_000.0).round() / 1_000_000.0
}

fn extract_context_window(obj: &Map<String, Value>) -> Option<i64> {
    for key in [
        "context_window",
        "context_length",
        "max_context_length",
        "max_input_tokens",
        "inputTokenLimit",
        "input_token_limit",
    ] {
        if let Some(n) = parse_positive_int(obj.get(key)) {
            return Some(n);
        }
    }
    if let Some(tp) = obj.get("top_provider").and_then(as_plain_object) {
        for key in ["context_length", "context_window"] {
            if let Some(n) = parse_positive_int(tp.get(key)) {
                return Some(n);
            }
        }
    }
    if let Some(limits) = obj
        .get("limits")
        .or_else(|| obj.get("limit"))
        .and_then(as_plain_object)
    {
        for key in ["context_window", "context", "input_tokens", "input"] {
            if let Some(n) = parse_positive_int(limits.get(key)) {
                return Some(n);
            }
        }
    }
    None
}

fn extract_max_output_tokens(obj: &Map<String, Value>) -> Option<i64> {
    for key in [
        "max_output_tokens",
        "max_completion_tokens",
        "outputTokenLimit",
        "output_token_limit",
        "max_tokens",
    ] {
        if let Some(n) = parse_positive_int(obj.get(key)) {
            return Some(n);
        }
    }
    if let Some(tp) = obj.get("top_provider").and_then(as_plain_object) {
        for key in ["max_completion_tokens", "max_output_tokens"] {
            if let Some(n) = parse_positive_int(tp.get(key)) {
                return Some(n);
            }
        }
    }
    if let Some(limits) = obj
        .get("limits")
        .or_else(|| obj.get("limit"))
        .and_then(as_plain_object)
    {
        for key in ["output", "max_output_tokens", "output_tokens"] {
            if let Some(n) = parse_positive_int(limits.get(key)) {
                return Some(n);
            }
        }
    }
    None
}

fn map_modality_token(token: &str) -> Option<&'static str> {
    match token.trim().to_ascii_lowercase().as_str() {
        "text" => Some("text"),
        "image" | "images" | "vision" => Some("vision"),
        "audio" | "audio_chat" => Some("audio_chat"),
        "video" => Some("video"),
        "thinking" | "reasoning" => Some("thinking"),
        "image_gen" | "image_generation" => Some("image_gen"),
        "video_gen" | "video_generation" => Some("video_gen"),
        "audio_gen" | "audio_generation" => Some("audio_gen"),
        "tts" | "speech_synthesis" => Some("tts"),
        "transcription" | "asr" | "speech_recognition" => Some("transcription"),
        "embedding" | "embeddings" => Some("embedding"),
        "reranking" | "rerank" => Some("reranking"),
        _ => None,
    }
}

fn extract_pricing(obj: &Map<String, Value>) -> Option<Value> {
    let p = obj
        .get("pricing")
        .or_else(|| obj.get("cost"))
        .and_then(as_plain_object)?;

    // Case 1: Already structured per_million_tokens `{input, output, currency?, unit?}`.
    if let (Some(inp), Some(out)) = (
        parse_nonneg_number(p.get("input")),
        parse_nonneg_number(p.get("output")),
    ) {
        if inp > 0.0 || out > 0.0 {
            let currency = p
                .get("currency")
                .and_then(Value::as_str)
                .filter(|c| matches!(*c, "USD" | "CNY"))
                .unwrap_or("USD");
            let mut out_map = Map::new();
            out_map.insert("input".into(), json!(round6(inp)));
            out_map.insert("output".into(), json!(round6(out)));
            out_map.insert("currency".into(), Value::String(currency.to_owned()));
            out_map.insert("unit".into(), Value::String("per_million_tokens".into()));
            if let Some(cr) = parse_nonneg_number(p.get("cache_read")) {
                out_map.insert("cache_read".into(), json!(round6(cr)));
            }
            if let Some(cw) = parse_nonneg_number(p.get("cache_write")) {
                out_map.insert("cache_write".into(), json!(round6(cw)));
            }
            return Some(Value::Object(out_map));
        }
    }

    // Case 2: OpenRouter per-token USD strings `{prompt, completion, input_cache_read?, input_cache_write?}`.
    if let (Some(prompt), Some(completion)) = (
        parse_nonneg_number(p.get("prompt")),
        parse_nonneg_number(p.get("completion")),
    ) {
        let inp_m = prompt * 1_000_000.0;
        let out_m = completion * 1_000_000.0;
        if inp_m.is_finite() && out_m.is_finite() && (prompt > 0.0 || completion > 0.0) {
            let mut out_map = Map::new();
            out_map.insert("input".into(), json!(round6(inp_m)));
            out_map.insert("output".into(), json!(round6(out_m)));
            out_map.insert("currency".into(), Value::String("USD".into()));
            out_map.insert("unit".into(), Value::String("per_million_tokens".into()));
            if let Some(cr) = parse_nonneg_number(p.get("input_cache_read"))
                .map(|v| v * 1_000_000.0)
                .filter(|v| v.is_finite())
            {
                out_map.insert("cache_read".into(), json!(round6(cr)));
            }
            if let Some(cw) = parse_nonneg_number(p.get("input_cache_write"))
                .map(|v| v * 1_000_000.0)
                .filter(|v| v.is_finite())
            {
                out_map.insert("cache_write".into(), json!(round6(cw)));
            }
            return Some(Value::Object(out_map));
        }
    }

    None
}

fn is_free_pricing_payload(obj: &Map<String, Value>) -> bool {
    let Some(p) = obj.get("pricing").and_then(as_plain_object) else {
        return false;
    };
    if let (Some(prompt), Some(completion)) = (
        parse_nonneg_number(p.get("prompt")),
        parse_nonneg_number(p.get("completion")),
    ) {
        return prompt == 0.0 && completion == 0.0;
    }
    false
}

fn extract_reasoning_profile(obj: &Map<String, Value>) -> Option<Value> {
    let levels = obj
        .get("supported_reasoning_levels")
        .and_then(Value::as_array)?;
    let mut efforts: Vec<String> = Vec::new();
    for lvl in levels {
        let Some(raw) = lvl
            .get("effort")
            .and_then(Value::as_str)
            .or_else(|| lvl.as_str())
            .map(str::trim)
            .filter(|s| {
                !s.is_empty()
                    && s.len() <= 64
                    && s.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            })
        else {
            continue;
        };
        if !efforts.iter().any(|e| e == raw) {
            efforts.push(raw.to_owned());
        }
    }
    if efforts.is_empty() {
        return None;
    }
    let can_disable = efforts.iter().any(|e| e == "none");
    let default_effort = obj
        .get("default_reasoning_level")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && efforts.iter().any(|e| e == s))
        .map(str::to_owned)
        .or_else(|| {
            efforts
                .iter()
                .find(|e| e.as_str() != "none")
                .or_else(|| efforts.first())
                .cloned()
        });
    let mut reasoning = Map::new();
    reasoning.insert("support".into(), Value::String("supported".into()));
    reasoning.insert(
        "wire_format".into(),
        Value::String("reasoning_effort".into()),
    );
    reasoning.insert("can_disable".into(), Value::Bool(can_disable));
    reasoning.insert(
        "supported_efforts".into(),
        Value::Array(efforts.into_iter().map(Value::String).collect()),
    );
    if let Some(def) = default_effort {
        reasoning.insert("default_effort".into(), Value::String(def));
    }
    if can_disable {
        reasoning.insert("disabled_effort".into(), Value::String("none".into()));
    }
    Some(json!({
        "reasoning": Value::Object(reasoning),
        "source": "upstream_reported",
    }))
}

/// Extract real upstream-declared metadata from one `/models` listing item
/// (OpenRouter, OpenAI, Codex cache, Anthropic, Google Gemini, or local CLI).
pub fn extract_upstream_model_metadata(row: &Value) -> Option<UpstreamModelMetadata> {
    if let Some(raw_str) = row.as_str() {
        let raw_id = raw_str.trim().to_owned();
        if raw_id.is_empty() {
            return None;
        }
        let lower = raw_id.to_ascii_lowercase();
        let free_tier = lower.ends_with(":free") || lower.ends_with("-free");
        let caps = match infer_non_chat_capability(&raw_id) {
            Some(cap) => vec![cap.to_owned()],
            None => vec!["text".to_owned()],
        };
        return Some(UpstreamModelMetadata {
            raw_id,
            display_name: None,
            context_window: None,
            max_output_tokens: None,
            capabilities: caps,
            actual_pricing: None,
            inference_profile: None,
            free_tier,
            has_real_metadata: false,
        });
    }

    let obj = as_plain_object(row)?;
    let raw_id = obj
        .get("id")
        .and_then(Value::as_str)
        .or_else(|| obj.get("slug").and_then(Value::as_str))
        .or_else(|| obj.get("model_id").and_then(Value::as_str))
        .or_else(|| obj.get("model").and_then(Value::as_str))
        .or_else(|| obj.get("name").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_owned();

    let display_name = obj
        .get("display_name")
        .or_else(|| obj.get("displayName"))
        .or_else(|| {
            // OpenRouter puts human-readable name in `name` while `id` holds the wire id.
            if obj.get("id").is_some() || obj.get("slug").is_some() {
                obj.get("name")
            } else {
                None
            }
        })
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != raw_id && s.chars().count() <= 256)
        .map(str::to_owned);

    let context_window = extract_context_window(obj);
    let max_output_tokens = extract_max_output_tokens(obj);
    let actual_pricing = extract_pricing(obj);
    let inference_profile = extract_reasoning_profile(obj);

    let mut caps: BTreeSet<String> = BTreeSet::new();
    let mut saw_declared_caps = false;

    // 1. Explicit `capabilities` array or object (Anthropic / OpenCode / generic).
    if let Some(arr) = obj.get("capabilities").and_then(Value::as_array) {
        for item in arr {
            if let Some(s) = item.as_str() {
                let trimmed = s.trim();
                if OFFICIAL_CAPABILITY_VOCAB.contains(&trimmed) {
                    caps.insert(trimmed.to_owned());
                    saw_declared_caps = true;
                } else if let Some(mapped) = map_modality_token(trimmed) {
                    caps.insert(mapped.to_owned());
                    saw_declared_caps = true;
                }
            }
        }
    } else if let Some(cobj) = obj.get("capabilities").and_then(as_plain_object) {
        for (k, v) in cobj {
            let enabled = v.as_bool() == Some(true)
                || v.as_object()
                    .and_then(|sub| sub.get("supported"))
                    .and_then(Value::as_bool)
                    == Some(true);
            if enabled {
                if let Some(mapped) = map_modality_token(k) {
                    caps.insert(mapped.to_owned());
                    saw_declared_caps = true;
                }
            }
        }
    }

    // 2. Direct `input_modalities` (Codex cache / OpenAI-compatible) or `modalities.input` (models.dev).
    if let Some(mods) = obj.get("input_modalities").and_then(Value::as_array) {
        for m in mods {
            if let Some(s) = m.as_str().and_then(map_modality_token) {
                caps.insert(s.to_owned());
                saw_declared_caps = true;
            }
        }
    }
    if let Some(mods) = obj
        .get("modalities")
        .and_then(as_plain_object)
        .and_then(|m| m.get("input"))
        .and_then(Value::as_array)
    {
        for m in mods {
            if let Some(s) = m.as_str().and_then(map_modality_token) {
                caps.insert(s.to_owned());
                saw_declared_caps = true;
            }
        }
    }

    // 3. OpenRouter `architecture.input_modalities` / `architecture.modality`.
    if let Some(arch) = obj.get("architecture").and_then(as_plain_object) {
        if let Some(mods) = arch.get("input_modalities").and_then(Value::as_array) {
            for m in mods {
                if let Some(s) = m.as_str().and_then(map_modality_token) {
                    caps.insert(s.to_owned());
                    saw_declared_caps = true;
                }
            }
        } else if let Some(mod_str) = arch.get("modality").and_then(Value::as_str) {
            let input_part = mod_str.split("->").next().unwrap_or(mod_str);
            for part in input_part.split('+') {
                if let Some(s) = map_modality_token(part) {
                    caps.insert(s.to_owned());
                    saw_declared_caps = true;
                }
            }
        }
    }

    // 4. OpenRouter `supported_parameters` (reasoning / include_reasoning).
    if let Some(params) = obj.get("supported_parameters").and_then(Value::as_array) {
        if params.iter().any(|p| {
            matches!(
                p.as_str(),
                Some("reasoning" | "include_reasoning" | "reasoning_effort")
            )
        }) {
            caps.insert("thinking".to_owned());
            saw_declared_caps = true;
        }
    }

    // 5. Google Gemini `/v1beta/models` (`thinking: true`, `supportedGenerationMethods`)
    //    and `models.dev` (`reasoning: true`).
    if obj.get("thinking").and_then(Value::as_bool) == Some(true)
        || obj.get("reasoning").and_then(Value::as_bool) == Some(true)
        || inference_profile.is_some()
    {
        caps.insert("thinking".to_owned());
        saw_declared_caps = true;
    }
    if let Some(methods) = obj
        .get("supportedGenerationMethods")
        .and_then(Value::as_array)
    {
        if methods.iter().any(|m| m.as_str() == Some("embedContent"))
            && !methods
                .iter()
                .any(|m| m.as_str() == Some("generateContent"))
        {
            caps.insert("embedding".to_owned());
            saw_declared_caps = true;
        } else if methods
            .iter()
            .any(|m| m.as_str() == Some("generateContent"))
        {
            caps.insert("text".to_owned());
            saw_declared_caps = true;
        }
    }

    if caps.is_empty() {
        if let Some(non_chat) = infer_non_chat_capability(&raw_id) {
            caps.insert(non_chat.to_owned());
        } else {
            caps.insert("text".to_owned());
        }
    } else if caps.len() == 1 && caps.contains("text") {
        if let Some(non_chat) = infer_non_chat_capability(&raw_id) {
            caps.clear();
            caps.insert(non_chat.to_owned());
        }
    } else if !caps.contains("text")
        && (caps.contains("vision")
            || caps.contains("thinking")
            || caps.contains("audio_chat")
            || caps.contains("video"))
    {
        caps.insert("text".to_owned());
    }

    let lower = raw_id.to_ascii_lowercase();
    let free_tier = lower.ends_with(":free")
        || lower.ends_with("-free")
        || obj.get("free").and_then(Value::as_bool) == Some(true)
        || is_free_pricing_payload(obj);

    let has_real_metadata = context_window.is_some()
        || max_output_tokens.is_some()
        || actual_pricing.is_some()
        || inference_profile.is_some()
        || (saw_declared_caps && caps.len() > 1);

    Some(UpstreamModelMetadata {
        raw_id,
        display_name,
        context_window,
        max_output_tokens,
        capabilities: caps.into_iter().collect(),
        actual_pricing,
        inference_profile,
        free_tier,
        has_real_metadata,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_openrouter_context_modalities_pricing_and_reasoning() {
        let row = json!({
            "id": "openai/gpt-6.3-astra",
            "name": "OpenAI: GPT-6.3 Astra",
            "context_length": 1050000,
            "top_provider": {
                "context_length": 1050000,
                "max_completion_tokens": 128000
            },
            "architecture": {
                "input_modalities": ["text", "image", "audio", "video"],
                "output_modalities": ["text"]
            },
            "pricing": {
                "prompt": "0.000008",
                "completion": "0.00004",
                "input_cache_read": "0.0000004",
                "input_cache_write": "0.00001"
            },
            "supported_parameters": ["tools", "reasoning", "reasoning_effort"]
        });
        let meta = extract_upstream_model_metadata(&row).expect("extracted");
        assert_eq!(meta.raw_id, "openai/gpt-6.3-astra");
        assert_eq!(meta.context_window, Some(1_050_000));
        assert_eq!(meta.max_output_tokens, Some(128_000));
        assert!(meta.has_real_metadata);
        assert_eq!(meta.provenance(), "upstream_reported");
        assert_eq!(
            meta.capabilities,
            vec!["audio_chat", "text", "thinking", "video", "vision"]
        );
        let pricing = meta.actual_pricing.expect("pricing");
        assert_eq!(pricing["input"], json!(8.0));
        assert_eq!(pricing["output"], json!(40.0));
        assert_eq!(pricing["cache_read"], json!(0.4));
        assert_eq!(pricing["cache_write"], json!(10.0));
        assert_eq!(pricing["currency"], json!("USD"));
        assert_eq!(pricing["unit"], json!("per_million_tokens"));
    }

    #[test]
    fn extracts_google_gemini_and_codex_cache_and_marks_bare_ids_unverified() {
        let gemini = json!({
            "name": "models/gemini-4-neon",
            "displayName": "Gemini 4 Neon",
            "inputTokenLimit": 1048576,
            "outputTokenLimit": 65536,
            "supportedGenerationMethods": ["generateContent"],
            "thinking": true
        });
        let gmeta = extract_upstream_model_metadata(&gemini).expect("gemini");
        assert_eq!(gmeta.context_window, Some(1_048_576));
        assert_eq!(gmeta.max_output_tokens, Some(65_536));
        assert_eq!(gmeta.display_name.as_deref(), Some("Gemini 4 Neon"));
        assert_eq!(gmeta.capabilities, vec!["text", "thinking"]);
        assert_eq!(gmeta.provenance(), "upstream_reported");

        let codex = json!({
            "slug": "gpt-6.3-astra",
            "display_name": "GPT-6.3 Astra",
            "context_window": 1050000,
            "input_modalities": ["text", "image"],
            "default_reasoning_level": "medium",
            "supported_reasoning_levels": [
                {"effort": "low"}, {"effort": "medium"}, {"effort": "high"}, {"effort": "xhigh"}, {"effort": "max"}
            ]
        });
        let cmeta = extract_upstream_model_metadata(&codex).expect("codex");
        assert_eq!(cmeta.context_window, Some(1_050_000));
        assert!(cmeta.inference_profile.is_some());
        assert_eq!(
            cmeta.inference_profile.as_ref().unwrap()["reasoning"]["can_disable"],
            json!(false)
        );
        assert_eq!(cmeta.provenance(), "upstream_reported");

        let bare = json!({"id": "day0-mystery-model"});
        let bmeta = extract_upstream_model_metadata(&bare).expect("bare");
        assert_eq!(bmeta.context_window, None);
        assert_eq!(bmeta.actual_pricing, None);
        assert!(!bmeta.has_real_metadata);
        assert_eq!(bmeta.provenance(), "unverified");
    }
}
