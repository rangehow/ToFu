//! Capability taxonomy, catalog supply verdicts, media facts admission, and token units.

use std::collections::{BTreeMap, HashSet};

use chrono::NaiveDate;
use serde_json::{json, Map, Value};
use url::Url;

use crate::error::{RpcError, RpcResult};
use crate::model_info::family::{
    is_claude, is_deepseek, is_doubao, is_gemini, is_glm, is_gpt, is_grok, is_kimi, is_longcat,
    is_minimax, is_qwen,
};

const MEDIA_PRICE_UNITS: &[&str] = &[
    "per_image",
    "per_second",
    "per_request",
    "per_minute",
    "per_million_characters",
];

struct KindSpec {
    id: &'static str,
    capabilities: &'static [&'static str],
    output_modality: &'static str,
    endpoint: &'static str,
    media_price_units: &'static [&'static str],
}

const MODEL_KINDS: &[KindSpec] = &[
    KindSpec {
        id: "chat",
        capabilities: &[],
        output_modality: "text",
        endpoint: "chat_completions",
        media_price_units: &[],
    },
    KindSpec {
        id: "image_generation",
        capabilities: &["image_gen"],
        output_modality: "image",
        endpoint: "images_generations",
        media_price_units: &["per_image"],
    },
    KindSpec {
        id: "video_generation",
        capabilities: &["video_gen"],
        output_modality: "video",
        endpoint: "video_generations",
        media_price_units: &["per_second", "per_request"],
    },
    KindSpec {
        id: "audio_generation",
        capabilities: &["audio_gen"],
        output_modality: "audio",
        endpoint: "audio_generations",
        media_price_units: &["per_second", "per_request"],
    },
    KindSpec {
        id: "speech_synthesis",
        capabilities: &["tts"],
        output_modality: "audio",
        endpoint: "audio_speech",
        media_price_units: &["per_million_characters", "per_second"],
    },
    KindSpec {
        id: "speech_recognition",
        capabilities: &["transcription"],
        output_modality: "text",
        endpoint: "audio_transcriptions",
        media_price_units: &["per_minute"],
    },
    KindSpec {
        id: "embedding",
        capabilities: &["embedding"],
        output_modality: "vector",
        endpoint: "embeddings",
        media_price_units: &[],
    },
    KindSpec {
        id: "reranking",
        capabilities: &["reranking"],
        output_modality: "score",
        endpoint: "rerank",
        media_price_units: &[],
    },
];

const KNOWN_CAPABILITIES: &[&str] = &[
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

fn default_chat_excluded_caps() -> Vec<String> {
    let mut out: Vec<String> = MODEL_KINDS
        .iter()
        .filter(|k| k.id != "chat")
        .flat_map(|k| k.capabilities.iter().copied())
        .map(str::to_owned)
        .collect();
    out.sort();
    out.dedup();
    out
}

fn default_model_kinds_json() -> Vec<Value> {
    MODEL_KINDS
        .iter()
        .map(|k| {
            json!({
                "id": k.id,
                "capabilities": k.capabilities,
                "output_modality": k.output_modality,
                "endpoint": k.endpoint,
                "media_price_units": k.media_price_units,
            })
        })
        .collect()
}

fn default_capability_semantics_json() -> Value {
    json!({
        "text": {"role": "chat", "endpoint": "chat_completions", "in_chat_picker": true, "is_dispatch_chat": true},
        "vision": {"role": "multimodal-input", "endpoint": "chat_completions", "in_chat_picker": true, "is_dispatch_chat": true},
        "video": {"role": "multimodal-input", "endpoint": "chat_completions", "in_chat_picker": true, "is_dispatch_chat": true},
        "thinking": {"role": "chat", "endpoint": "chat_completions", "in_chat_picker": true, "is_dispatch_chat": true},
        "cheap": {"role": "chat", "endpoint": "chat_completions", "in_chat_picker": true, "is_dispatch_chat": true},
        "audio_chat": {"role": "multimodal-input", "endpoint": "chat_completions", "in_chat_picker": true, "is_dispatch_chat": true},
        "image_gen": {"role": "non-chat", "endpoint": "images_generations", "in_chat_picker": false, "is_dispatch_chat": false},
        "video_gen": {"role": "non-chat", "endpoint": "video_generations", "in_chat_picker": false, "is_dispatch_chat": false},
        "audio_gen": {"role": "non-chat", "endpoint": "audio_generations", "in_chat_picker": false, "is_dispatch_chat": false},
        "embedding": {"role": "non-chat", "endpoint": "embeddings", "in_chat_picker": false, "is_dispatch_chat": false},
        "reranking": {"role": "non-chat", "endpoint": "rerank", "in_chat_picker": false, "is_dispatch_chat": false},
        "transcription": {"role": "non-chat", "endpoint": "audio_transcriptions", "in_chat_picker": false, "is_dispatch_chat": false},
        "tts": {"role": "non-chat", "endpoint": "audio_speech", "in_chat_picker": false, "is_dispatch_chat": false},
    })
}

pub fn op_taxonomy_constants() -> RpcResult<Value> {
    let chat_excluded = default_chat_excluded_caps();
    let mut dispatcher_non_chat = chat_excluded.clone();
    dispatcher_non_chat.push("audio_chat".to_owned());
    dispatcher_non_chat.sort();
    dispatcher_non_chat.dedup();
    Ok(json!({
        "media_price_units": MEDIA_PRICE_UNITS,
        "model_kinds": default_model_kinds_json(),
        "chat_kind": "chat",
        "chat_excluded_caps": chat_excluded,
        "dispatcher_non_chat_caps": dispatcher_non_chat,
        "known_capabilities": KNOWN_CAPABILITIES,
        "capability_semantics": default_capability_semantics_json(),
    }))
}

pub fn op_is_chat_model(payload: &Value) -> RpcResult<Value> {
    let Some(caps) = payload.get("caps").and_then(Value::as_array) else {
        return Ok(Value::Bool(true));
    };
    if caps.is_empty() {
        return Ok(Value::Bool(true));
    }
    let excluded: HashSet<String> = payload
        .get("chat_excluded_caps")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_else(|| default_chat_excluded_caps().into_iter().collect());
    for cap in caps {
        if let Some(s) = cap.as_str() {
            if excluded.contains(s) {
                return Ok(Value::Bool(false));
            }
        }
    }
    Ok(Value::Bool(true))
}

pub fn op_model_kind(payload: &Value) -> RpcResult<Value> {
    let present: HashSet<String> = payload
        .get("caps")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|v| {
                    v.as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| v.to_string())
                })
                .collect()
        })
        .unwrap_or_default();
    if let Some(kinds) = payload.get("model_kinds").and_then(Value::as_array) {
        for kind in kinds {
            if let Some(kobj) = kind.as_object() {
                if let Some(kcaps) = kobj.get("capabilities").and_then(Value::as_array) {
                    if kcaps
                        .iter()
                        .filter_map(Value::as_str)
                        .any(|c| present.contains(c))
                    {
                        let id = kobj.get("id").and_then(Value::as_str).unwrap_or("chat");
                        return Ok(Value::String(id.to_owned()));
                    }
                }
            }
        }
        return Ok(Value::String("chat".to_owned()));
    }
    for kind in MODEL_KINDS {
        if kind.capabilities.iter().any(|&c| present.contains(c)) {
            return Ok(Value::String(kind.id.to_owned()));
        }
    }
    Ok(Value::String("chat".to_owned()))
}

pub fn is_media_kind_default(kind_id: &str) -> bool {
    MODEL_KINDS
        .iter()
        .find(|k| k.id == kind_id)
        .map(|k| !k.media_price_units.is_empty())
        .unwrap_or(false)
}

pub fn op_is_media_kind(payload: &Value) -> RpcResult<Value> {
    let kind_id = payload.get("kind_id").and_then(Value::as_str).unwrap_or("");
    Ok(Value::Bool(is_media_kind_default(kind_id)))
}

pub fn media_price_units_for_caps(caps: &HashSet<String>) -> Vec<String> {
    let mut units: HashSet<String> = HashSet::new();
    for kind in MODEL_KINDS {
        if kind.capabilities.iter().any(|&c| caps.contains(c)) {
            for &u in kind.media_price_units {
                units.insert(u.to_owned());
            }
        }
    }
    let mut out: Vec<String> = units.into_iter().collect();
    out.sort();
    out
}

pub fn op_media_price_units_for(payload: &Value) -> RpcResult<Value> {
    let present: HashSet<String> = payload
        .get("caps")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|v| {
                    v.as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| v.to_string())
                })
                .collect()
        })
        .unwrap_or_default();
    if let Some(kinds) = payload.get("model_kinds").and_then(Value::as_array) {
        let mut units: HashSet<String> = HashSet::new();
        for kind in kinds {
            if let Some(kobj) = kind.as_object() {
                let matches_cap = kobj
                    .get("capabilities")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .any(|c| present.contains(c))
                    })
                    .unwrap_or(false);
                if matches_cap {
                    if let Some(uarr) = kobj.get("media_price_units").and_then(Value::as_array) {
                        for u in uarr.iter().filter_map(Value::as_str) {
                            units.insert(u.to_owned());
                        }
                    }
                }
            }
        }
        let mut out: Vec<String> = units.into_iter().collect();
        out.sort();
        return Ok(json!(out));
    }
    Ok(json!(media_price_units_for_caps(&present)))
}

pub fn op_taxonomy_payload(payload: &Value) -> RpcResult<Value> {
    let mut chat_excluded: Vec<String> = payload
        .get("chat_excluded_caps")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_else(default_chat_excluded_caps);
    chat_excluded.sort();
    let mut disp_non_chat: Vec<String> = payload
        .get("dispatcher_non_chat_caps")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_else(|| {
            let mut v = default_chat_excluded_caps();
            v.push("audio_chat".to_owned());
            v
        });
    disp_non_chat.sort();
    let known = payload
        .get("known_capabilities")
        .cloned()
        .unwrap_or_else(|| json!(KNOWN_CAPABILITIES));
    let semantics = payload
        .get("capability_semantics")
        .cloned()
        .unwrap_or_else(default_capability_semantics_json);
    let kinds = payload
        .get("model_kinds")
        .cloned()
        .unwrap_or_else(|| Value::Array(default_model_kinds_json()));
    let units = payload
        .get("media_price_units")
        .cloned()
        .unwrap_or_else(|| json!(MEDIA_PRICE_UNITS));
    Ok(json!({
        "chat_excluded_caps": chat_excluded,
        "dispatcher_non_chat_caps": disp_non_chat,
        "known_capabilities": known,
        "capability_semantics": semantics,
        "model_kinds": kinds,
        "media_price_units": units,
    }))
}

// ── catalog_supply ───────────────────────────────────────────────────────

fn is_chat_face(face: &str) -> bool {
    matches!(
        face,
        "chat-completions"
            | "chat_completions"
            | "chat.completions"
            | "completions"
            | "responses"
            | "messages"
    )
}

fn is_non_chat_face(face: &str) -> bool {
    matches!(
        face,
        "systemone"
            | "embeddings"
            | "embedding"
            | "images"
            | "image-generations"
            | "images-generations"
            | "image_generation"
            | "audio"
            | "speech"
            | "transcriptions"
            | "rerank"
            | "reranking"
            | "moderations"
    )
}

fn is_non_chat_type(dt: &str) -> bool {
    matches!(
        dt,
        "embedding"
            | "embeddings"
            | "rerank"
            | "reranking"
            | "decision"
            | "image"
            | "image_generation"
            | "video"
            | "audio"
            | "transcription"
            | "tts"
    )
}

fn declared_type(obj: &Map<String, Value>) -> String {
    obj.get("declared_type")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_lowercase())
        .unwrap_or_default()
}

fn faces_list(obj: &Map<String, Value>) -> Vec<String> {
    obj.get("api_faces")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(|s| s.trim().to_lowercase())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

pub fn row_is_chat_supply(row: &Value) -> bool {
    let Some(obj) = row.as_object() else {
        return false;
    };
    let Some(mid) = obj.get("model_id").and_then(Value::as_str) else {
        return false;
    };
    if mid.trim().is_empty() {
        return false;
    }
    let dt = declared_type(obj);
    if is_non_chat_type(&dt) {
        return false;
    }
    let faces = faces_list(obj);
    if !faces.is_empty()
        && !faces.iter().any(|f| is_chat_face(f))
        && faces.iter().all(|f| is_non_chat_face(f))
    {
        return false;
    }
    if let Some(plans) = obj.get("included_in_plans").and_then(Value::as_array) {
        if plans.is_empty() {
            return false;
        }
    }
    true
}

pub fn declares_chat_supply(row: &Value) -> bool {
    if !row_is_chat_supply(row) {
        return false;
    }
    let Some(obj) = row.as_object() else {
        return false;
    };
    if !declared_type(obj).is_empty() {
        return true;
    }
    if faces_list(obj).iter().any(|f| is_chat_face(f)) {
        return true;
    }
    obj.get("included_in_plans")
        .and_then(Value::as_array)
        .map(|a| !a.is_empty())
        .unwrap_or(false)
}

pub fn op_row_is_chat_supply(payload: &Value) -> RpcResult<Value> {
    Ok(Value::Bool(row_is_chat_supply(
        payload.get("row").unwrap_or(&Value::Null),
    )))
}

pub fn op_eligible_catalog_rows(payload: &Value) -> RpcResult<Value> {
    let rows = payload
        .get("rows")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let out: Vec<Value> = rows
        .iter()
        .filter(|r| row_is_chat_supply(r))
        .cloned()
        .collect();
    Ok(Value::Array(out))
}

pub fn op_declares_chat_supply(payload: &Value) -> RpcResult<Value> {
    Ok(Value::Bool(declares_chat_supply(
        payload.get("row").unwrap_or(&Value::Null),
    )))
}

// ── media_facts ──────────────────────────────────────────────────────────

pub fn media_pricing_unit_issues(pricing: &Value, caps: &HashSet<String>) -> Vec<String> {
    let Some(pobj) = pricing.as_object() else {
        return Vec::new();
    };
    if pobj.is_empty() {
        return Vec::new();
    }
    let allowed: HashSet<String> = media_price_units_for_caps(caps).into_iter().collect();
    let mut stray: HashSet<String> = HashSet::new();
    if let Some(rates) = pobj.get("rates").and_then(Value::as_array) {
        for rate in rates {
            if let Some(u) = rate
                .as_object()
                .and_then(|r| r.get("unit"))
                .and_then(Value::as_str)
            {
                if !allowed.contains(u) {
                    stray.insert(u.to_owned());
                }
            }
        }
    }
    let mut out: Vec<String> = stray.into_iter().collect();
    out.sort();
    out
}

pub fn op_media_pricing_unit_issues(payload: &Value) -> RpcResult<Value> {
    let pricing = payload.get("pricing").unwrap_or(&Value::Null);
    let caps: HashSet<String> = payload
        .get("capabilities")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|v| {
                    v.as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| v.to_string())
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(json!(media_pricing_unit_issues(pricing, &caps)))
}

pub fn op_admit_media_fact_catalog(payload: &Value) -> RpcResult<Value> {
    const CONTRACT: &str = "tofu.media-model-facts/v1";
    let err = |msg: String, field: String| RpcError::field_error("MediaFactError", msg, field);
    let raw = payload.get("raw").unwrap_or(&Value::Null);
    let Some(doc) = raw.as_object() else {
        return Err(err(
            format!("contract_version must be '{CONTRACT}'"),
            "contract_version".to_owned(),
        ));
    };
    if doc.get("contract_version").and_then(Value::as_str) != Some(CONTRACT) {
        return Err(err(
            format!("contract_version must be '{CONTRACT}'"),
            "contract_version".to_owned(),
        ));
    }
    let Some(rows) = doc.get("models").and_then(Value::as_array) else {
        return Err(err("models must be a list".to_owned(), "models".to_owned()));
    };
    let allowed_fields: HashSet<&str> = HashSet::from([
        "creator_id",
        "model_id",
        "kind",
        "media_pricing",
        "media_profile",
        "checked_at",
        "source_urls",
        "notes",
    ]);
    let mut seen: HashSet<(String, String)> = HashSet::new();
    let mut entries: Vec<Value> = Vec::with_capacity(rows.len());

    for (index, row) in rows.iter().enumerate() {
        let field = format!("models[{index}]");
        let Some(robj) = row.as_object() else {
            return Err(err(format!("{field}: unknown or malformed entry"), field));
        };
        if robj.keys().any(|k| !allowed_fields.contains(k.as_str())) {
            return Err(err(format!("{field}: unknown or malformed entry"), field));
        }
        let creator_id = robj.get("creator_id").and_then(Value::as_str);
        let model_id = robj.get("model_id").and_then(Value::as_str);
        let kind = robj.get("kind").and_then(Value::as_str);
        let (Some(cid), Some(mid), Some(k)) = (creator_id, model_id, kind) else {
            return Err(err(
                format!("{field}: creator_id, model_id and kind are required"),
                field,
            ));
        };
        if cid.is_empty()
            || cid != cid.trim()
            || mid.is_empty()
            || mid != mid.trim()
            || k.is_empty()
            || k != k.trim()
        {
            return Err(err(
                format!("{field}: creator_id, model_id and kind are required"),
                field,
            ));
        }
        if !is_media_kind_default(k) {
            return Err(err(
                format!("{field}.kind must be a media kind"),
                format!("{field}.kind"),
            ));
        }
        let kind_caps: HashSet<String> = MODEL_KINDS
            .iter()
            .find(|ks| ks.id == k)
            .map(|ks| ks.capabilities.iter().map(|s| (*s).to_owned()).collect())
            .unwrap_or_default();

        let mut entry = Map::new();
        entry.insert("kind".to_owned(), Value::String(k.to_owned()));
        if let Some(mp) = robj.get("media_pricing") {
            let stray = media_pricing_unit_issues(mp, &kind_caps);
            if !stray.is_empty() {
                let formatted: Vec<String> = stray.iter().map(|s| format!("'{s}'")).collect();
                return Err(err(
                    format!(
                        "{field}.media_pricing units [{}] are not {k} units",
                        formatted.join(", ")
                    ),
                    format!("{field}.media_pricing"),
                ));
            }
            entry.insert("media_pricing".to_owned(), mp.clone());
        }
        if let Some(mprof) = robj.get("media_profile") {
            entry.insert("media_profile".to_owned(), mprof.clone());
        }
        if entry.len() == 1 {
            return Err(err(format!("{field}: declares no media fact"), field));
        }

        let checked_ok = robj
            .get("checked_at")
            .and_then(Value::as_str)
            .filter(|s| s.len() == 10)
            .and_then(|s| NaiveDate::parse_from_str(s, "%Y-%m-%d").ok())
            .is_some();
        let urls_ok = robj
            .get("source_urls")
            .and_then(Value::as_array)
            .map(|arr| {
                if arr.is_empty() || arr.len() > 8 {
                    return false;
                }
                let mut uniq = HashSet::new();
                for u in arr {
                    let Some(us) = u.as_str() else {
                        return false;
                    };
                    if !uniq.insert(us) {
                        return false;
                    }
                    let Ok(parsed) = Url::parse(us) else {
                        return false;
                    };
                    if parsed.scheme() != "https" || parsed.host_str().is_none() {
                        return false;
                    }
                }
                true
            })
            .unwrap_or(false);
        if !checked_ok || !urls_ok {
            return Err(err(
                format!("{field}: requires checked_at and 1-8 unique HTTPS source_urls"),
                field,
            ));
        }
        if let Some(notes) = robj.get("notes") {
            let valid_notes = notes
                .as_str()
                .map(|s| s.chars().count() <= 512)
                .unwrap_or(false);
            if !valid_notes {
                return Err(err(
                    format!("{field}.notes must be a short string"),
                    format!("{field}.notes"),
                ));
            }
        }
        let key = (cid.to_owned(), mid.to_owned());
        if !seen.insert(key.clone()) {
            return Err(err(format!("duplicate media facts for {cid}/{mid}"), field));
        }
        entries.push(json!([cid, mid, Value::Object(entry)]));
    }
    Ok(Value::Array(entries))
}

// ── token_units ──────────────────────────────────────────────────────────

pub fn token_unit_family(model: &str) -> Option<&'static str> {
    if is_claude(model) {
        Some("claude")
    } else if is_kimi(model) {
        Some("kimi")
    } else if is_deepseek(model) {
        Some("deepseek")
    } else if is_glm(model) {
        Some("glm")
    } else if is_gemini(model) {
        Some("gemini")
    } else if is_qwen(model) {
        Some("qwen")
    } else if is_minimax(model) {
        Some("minimax")
    } else if is_doubao(model) {
        Some("doubao")
    } else if is_longcat(model) {
        Some("longcat")
    } else if is_grok(model) {
        Some("grok")
    } else if is_gpt(model) {
        Some("gpt")
    } else {
        None
    }
}

pub fn op_token_unit_family(payload: &Value) -> RpcResult<Value> {
    let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
    Ok(match token_unit_family(model) {
        Some(f) => Value::String(f.to_owned()),
        None => Value::Null,
    })
}

fn positive_int(v: Option<&Value>, field: &str) -> RpcResult<i64> {
    let Some(val) = v else {
        return Err(RpcError::field_error(
            "TokenUnitFactError",
            format!("{field} must be a positive integer"),
            field,
        ));
    };
    if val.is_boolean() {
        return Err(RpcError::field_error(
            "TokenUnitFactError",
            format!("{field} must be a positive integer"),
            field,
        ));
    }
    let Some(n) = val.as_i64() else {
        return Err(RpcError::field_error(
            "TokenUnitFactError",
            format!("{field} must be a positive integer"),
            field,
        ));
    };
    if n < 1 {
        return Err(RpcError::field_error(
            "TokenUnitFactError",
            format!("{field} must be a positive integer"),
            field,
        ));
    }
    Ok(n)
}

fn iso_day(v: Option<&Value>, field: &str) -> RpcResult<String> {
    let Some(s) = v.and_then(Value::as_str) else {
        return Err(RpcError::field_error(
            "TokenUnitFactError",
            format!("{field} must be an ISO date"),
            field,
        ));
    };
    if NaiveDate::parse_from_str(s, "%Y-%m-%d").is_err() {
        return Err(RpcError::field_error(
            "TokenUnitFactError",
            format!("{field} must be an ISO date"),
            field,
        ));
    }
    Ok(s.to_owned())
}

pub fn op_validate_token_unit_catalog(payload: &Value) -> RpcResult<Value> {
    const CONTRACT: &str = "tofu.token-unit-facts/v1";
    const KNOWN_FAMILIES: &[&str] = &[
        "claude", "kimi", "deepseek", "glm", "gemini", "qwen", "minimax", "doubao", "longcat",
        "grok", "gpt",
    ];
    let doc_fields = HashSet::from(["contract", "definition", "generator", "families"]);
    let fact_fields = HashSet::from([
        "local_encoding",
        "provider_per_local",
        "samples",
        "members",
        "conversations",
        "measured_from",
        "measured_to",
    ]);

    let doc = payload.get("document").unwrap_or(&Value::Null);
    let Some(dobj) = doc.as_object() else {
        return Err(RpcError::field_error(
            "TokenUnitFactError",
            format!("token-unit catalog must be {CONTRACT} with ['contract', 'definition', 'families', 'generator']"),
            "contract",
        ));
    };
    let dkeys: HashSet<&str> = dobj.keys().map(String::as_str).collect();
    if dkeys != doc_fields || dobj.get("contract").and_then(Value::as_str) != Some(CONTRACT) {
        return Err(RpcError::field_error(
            "TokenUnitFactError",
            format!("token-unit catalog must be {CONTRACT} with ['contract', 'definition', 'families', 'generator']"),
            "contract",
        ));
    }
    let Some(families) = dobj.get("families").and_then(Value::as_object) else {
        return Err(RpcError::field_error(
            "TokenUnitFactError",
            "families must be an object",
            "families",
        ));
    };

    let mut out = Map::new();
    for (family, raw) in families {
        let field = format!("families.{family}");
        if !KNOWN_FAMILIES.contains(&family.as_str()) {
            return Err(RpcError::field_error(
                "TokenUnitFactError",
                format!("{field}: unknown token-unit family"),
                field,
            ));
        }
        let Some(fobj) = raw.as_object() else {
            return Err(RpcError::field_error(
                "TokenUnitFactError",
                format!("{field} requires exact fields"),
                field,
            ));
        };
        let fkeys: HashSet<&str> = fobj.keys().map(String::as_str).collect();
        if fkeys != fact_fields {
            return Err(RpcError::field_error(
                "TokenUnitFactError",
                format!("{field} requires exact fields"),
                field,
            ));
        }
        let enc = fobj
            .get("local_encoding")
            .and_then(Value::as_str)
            .unwrap_or("");
        if !matches!(enc, "cl100k_base" | "o200k_base") {
            return Err(RpcError::field_error(
                "TokenUnitFactError",
                format!("{field}.local_encoding is not a local encoding"),
                format!("{field}.local_encoding"),
            ));
        }
        let bound_err = || {
            RpcError::field_error(
                "TokenUnitFactError",
                format!("{field}.provider_per_local requires finite 0 < min <= max"),
                format!("{field}.provider_per_local"),
            )
        };
        let bound = fobj
            .get("provider_per_local")
            .and_then(Value::as_object)
            .ok_or_else(bound_err)?;
        if bound.len() != 2 || !bound.contains_key("min") || !bound.contains_key("max") {
            return Err(bound_err());
        }
        let min_v = bound.get("min").ok_or_else(bound_err)?;
        let max_v = bound.get("max").ok_or_else(bound_err)?;
        if min_v.is_boolean() || max_v.is_boolean() {
            return Err(bound_err());
        }
        let (Some(minimum), Some(maximum)) = (min_v.as_f64(), max_v.as_f64()) else {
            return Err(bound_err());
        };
        if !minimum.is_finite() || !maximum.is_finite() || !(minimum > 0.0 && minimum <= maximum) {
            return Err(bound_err());
        }
        let samples = positive_int(fobj.get("samples"), &format!("{field}.samples"))?;
        let Some(members) = fobj.get("members").and_then(Value::as_object) else {
            return Err(RpcError::field_error(
                "TokenUnitFactError",
                format!("{field}.members must name the measured models"),
                format!("{field}.members"),
            ));
        };
        if members.is_empty() {
            return Err(RpcError::field_error(
                "TokenUnitFactError",
                format!("{field}.members must name the measured models"),
                format!("{field}.members"),
            ));
        }
        let mut sorted_members: BTreeMap<String, i64> = BTreeMap::new();
        let mut member_sum = 0i64;
        for (model, count_val) in members {
            let cnt = positive_int(Some(count_val), &format!("{field}.members.{model}"))?;
            if token_unit_family(model) != Some(family.as_str()) {
                return Err(RpcError::field_error(
                    "TokenUnitFactError",
                    format!("{field}.members.{model} belongs to another family"),
                    format!("{field}.members"),
                ));
            }
            member_sum += cnt;
            sorted_members.insert(model.clone(), cnt);
        }
        if member_sum != samples {
            return Err(RpcError::field_error(
                "TokenUnitFactError",
                format!("{field}.members must account for every sample"),
                format!("{field}.members"),
            ));
        }
        let measured_from = iso_day(fobj.get("measured_from"), &format!("{field}.measured_from"))?;
        let measured_to = iso_day(fobj.get("measured_to"), &format!("{field}.measured_to"))?;
        if measured_from > measured_to {
            return Err(RpcError::field_error(
                "TokenUnitFactError",
                format!("{field} measurement window is reversed"),
                format!("{field}.measured_from"),
            ));
        }
        let conversations =
            positive_int(fobj.get("conversations"), &format!("{field}.conversations"))?;
        let member_pairs: Vec<Value> = sorted_members
            .into_iter()
            .map(|(m, c)| json!([m, c]))
            .collect();
        out.insert(
            family.clone(),
            json!({
                "family": family,
                "local_encoding": enc,
                "minimum": minimum,
                "maximum": maximum,
                "samples": samples,
                "members": member_pairs,
                "conversations": conversations,
                "measured_from": measured_from,
                "measured_to": measured_to,
            }),
        );
    }
    Ok(Value::Object(out))
}
