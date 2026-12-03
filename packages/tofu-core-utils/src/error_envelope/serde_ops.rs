//! Persistence helpers (`to_json` and `from_json`) for typed error envelopes.

use serde_json::{Map, Value};

use crate::error::{CoreUtilsError, CoreUtilsResult};
use crate::error_envelope::build::{
    build_make_envelope, normalize_dict_envelope, normalize_other_envelope, normalize_str_envelope,
    py_slice_prefix, MakeEnvelopeParams,
};

const PERSIST_CONTEXT: &str = "error:persistence";
const PERSIST_SOURCE: &str = "lib.error_envelope";

pub fn op_to_json(payload: &Value) -> CoreUtilsResult<Value> {
    let value_type = payload
        .get("value_type")
        .and_then(Value::as_str)
        .unwrap_or("none");

    let normalized_map: Option<Map<String, Value>> = match value_type {
        "none" => None,
        "dict" => {
            let fallback_raw = payload
                .get("fallback_raw")
                .and_then(Value::as_str)
                .unwrap_or("");
            payload.get("value").and_then(Value::as_object).map(|dict| {
                normalize_dict_envelope(dict, fallback_raw, PERSIST_CONTEXT, PERSIST_SOURCE, false)
                    .unwrap_or_else(|| dict.clone())
            })
        }
        "str" => {
            let s = payload.get("value").and_then(Value::as_str).unwrap_or("");
            Some(normalize_str_envelope(s, PERSIST_CONTEXT, PERSIST_SOURCE))
        }
        "other" => {
            let s = payload.get("value").and_then(Value::as_str).unwrap_or("");
            Some(normalize_other_envelope(s, PERSIST_CONTEXT, PERSIST_SOURCE))
        }
        _ => None,
    };

    let Some(map) = normalized_map else {
        return Ok(Value::Null);
    };

    let serialized = serde_json::to_string(&Value::Object(map))
        .map_err(|e| CoreUtilsError::value_error(format!("Envelope serialise failed: {e}")))?;
    Ok(Value::String(serialized))
}

pub fn op_from_json(payload: &Value) -> CoreUtilsResult<Value> {
    let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
    let trimmed =
        text.trim_matches(|c: char| c.is_whitespace() || matches!(c, '\u{1c}'..='\u{1f}'));

    let mut out = Map::new();
    if trimmed.is_empty() {
        out.insert("envelope".into(), Value::Null);
        out.insert("decode_error".into(), Value::Null);
        return Ok(Value::Object(out));
    }

    let mut decode_error: Option<String> = None;

    if trimmed.starts_with('{') {
        match serde_json::from_str::<Value>(trimmed) {
            Ok(Value::Object(obj)) if obj.contains_key("kind") => {
                let env = normalize_dict_envelope(&obj, "", PERSIST_CONTEXT, PERSIST_SOURCE, false)
                    .unwrap_or(obj);
                out.insert("envelope".into(), Value::Object(env));
                out.insert("decode_error".into(), Value::Null);
                return Ok(Value::Object(out));
            }
            Ok(_) => {
                let detail = py_slice_prefix(trimmed, 200);
                let (env, _) = build_make_envelope(&MakeEnvelopeParams {
                    kind: Some("generic"),
                    detail: &detail,
                    raw: trimmed,
                    ..Default::default()
                });
                out.insert("envelope".into(), Value::Object(env));
                out.insert("decode_error".into(), Value::Null);
                return Ok(Value::Object(out));
            }
            Err(err) => {
                decode_error = Some(err.to_string());
            }
        }
    }

    let detail = py_slice_prefix(trimmed, 200);
    let (env, _) = build_make_envelope(&MakeEnvelopeParams {
        kind: Some("generic"),
        detail: &detail,
        raw: trimmed,
        ..Default::default()
    });
    out.insert("envelope".into(), Value::Object(env));
    out.insert(
        "decode_error".into(),
        decode_error.map_or(Value::Null, Value::String),
    );
    Ok(Value::Object(out))
}
