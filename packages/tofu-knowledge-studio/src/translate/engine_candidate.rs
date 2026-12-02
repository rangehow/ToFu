//! Translation candidate normalization, verdict assessment, and structured effect
//! planner (`lib/translate/engine/_candidate.py`).

use crate::error::StudioResult;
use crate::translate::engine_quality::{
    strip_model_thinking, translation_candidate_verdict, OvergenSpec,
};
use crate::translate::text_ratios::{py_strip, value_to_py_str};
use crate::util::{opt_str, py_round};
use regex::Regex;
use serde_json::{json, Value};
use std::sync::OnceLock;

fn translate_tag_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"</?translate>").expect("valid regex"))
}

pub fn normalize_content(raw: &Value, chunk_label: &str) -> (String, Vec<String>) {
    let mut warnings = Vec::new();
    let extracted = match raw {
        Value::Array(items) => {
            let mut acc = String::new();
            let mut failed = false;
            for item in items {
                if let Some(obj) = item.as_object() {
                    if obj.get("type").and_then(Value::as_str) == Some("text") {
                        match obj.get("text") {
                            None => {}
                            Some(Value::String(s)) => acc.push_str(s),
                            Some(other) => {
                                warnings.push(format!(
                                    "[Translate{chunk_label}] Failed to flatten list content: \
                                     sequence item expected str instance, got {other}"
                                ));
                                failed = true;
                                break;
                            }
                        }
                    }
                }
            }
            if failed {
                String::new()
            } else {
                acc
            }
        }
        Value::Object(map) => {
            let t = map.get("text").and_then(|v| {
                if v.is_null() {
                    None
                } else {
                    let s = value_to_py_str(v);
                    if s.is_empty() {
                        None
                    } else {
                        Some(s)
                    }
                }
            });
            match t {
                Some(s) => s,
                None => map
                    .get("content")
                    .and_then(|v| {
                        if v.is_null() {
                            None
                        } else {
                            let s = value_to_py_str(v);
                            if s.is_empty() {
                                None
                            } else {
                                Some(s)
                            }
                        }
                    })
                    .unwrap_or_default(),
            }
        }
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        other => value_to_py_str(other),
    };

    let stripped_think = strip_model_thinking(&extracted);
    let stripped_tag = translate_tag_re().replace_all(&stripped_think, "");
    (py_strip(&stripped_tag).to_string(), warnings)
}

fn extract_usage_fields(usage: Option<&Value>) -> (String, String, String) {
    let Some(obj) = usage.and_then(Value::as_object) else {
        return (String::new(), String::new(), String::new());
    };
    let dispatch = obj.get("_dispatch").and_then(Value::as_object);
    let used_key = dispatch
        .and_then(|d| d.get("key"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let model = dispatch
        .and_then(|d| d.get("model"))
        .and_then(Value::as_str)
        .or_else(|| obj.get("model").and_then(Value::as_str))
        .unwrap_or("")
        .to_string();
    let finish = obj
        .get("finish_reason")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    (used_key, model, finish)
}

pub fn op_normalize_candidate_content(payload: &Value) -> StudioResult<Value> {
    let raw = payload.get("text").unwrap_or(&Value::Null);
    let chunk_label = opt_str(payload, "chunk_label").unwrap_or("");
    let (text, warnings) = normalize_content(raw, chunk_label);
    Ok(json!({
        "text": text,
        "warnings": warnings,
    }))
}

pub fn op_assess_candidate(payload: &Value) -> StudioResult<Value> {
    let chunk = opt_str(payload, "chunk").unwrap_or("");
    let target = opt_str(payload, "target").unwrap_or("");
    let chunk_label = opt_str(payload, "chunk_label").unwrap_or("");
    let clen = payload.get("clen").and_then(Value::as_u64).unwrap_or(0) as usize;
    let target_is_chinese = payload
        .get("target_is_chinese")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let strict_model = payload
        .get("strict_model")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let accept_truncated = payload
        .get("accept_truncated")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let attempt = payload.get("attempt").and_then(Value::as_u64).unwrap_or(0) as usize;
    let elapsed = payload
        .get("elapsed")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let mut content_fails = payload
        .get("content_fails")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let last_error_in = payload
        .get("last_error")
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let max_content_retries = payload
        .get("max_content_retries")
        .and_then(Value::as_u64)
        .unwrap_or(5) as usize;

    let (mut text, norm_warnings) = match payload.get("normalized_text").and_then(Value::as_str) {
        Some(already) => (already.to_string(), Vec::new()),
        None => normalize_content(payload.get("raw_text").unwrap_or(&Value::Null), chunk_label),
    };
    let mut logs: Vec<Value> = norm_warnings
        .into_iter()
        .map(|m| json!({"level": "warning", "message": m}))
        .collect();

    let (used_key, model, finish) = extract_usage_fields(payload.get("usage"));

    let stop_before_overgen = payload
        .get("stop_before_overgen")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let (verdict, reason) = if text.is_empty() {
        (
            "empty",
            format!("empty result (len={})", chunk.chars().count()),
        )
    } else {
        let overgen = if stop_before_overgen {
            OvergenSpec::Skip
        } else if let Some(arr) = payload
            .get("custom_overgen_result")
            .and_then(Value::as_array)
        {
            let rej = arr.first().and_then(Value::as_bool).unwrap_or(false);
            let rsn = arr.get(1).and_then(Value::as_str).unwrap_or("").to_string();
            OvergenSpec::Precomputed(rej, rsn)
        } else {
            let ratio = payload
                .get("overgen_ratio")
                .and_then(Value::as_f64)
                .unwrap_or(8.0);
            let absolute = payload
                .get("overgen_abs")
                .and_then(Value::as_f64)
                .unwrap_or(800.0);
            let minimum_input = payload
                .get("overgen_min_input")
                .and_then(Value::as_u64)
                .unwrap_or(20) as usize;
            OvergenSpec::Params {
                ratio,
                absolute,
                minimum_input,
            }
        };
        translation_candidate_verdict(
            &text,
            py_strip(chunk),
            clen,
            target,
            target_is_chinese,
            &finish,
            &model,
            overgen,
        )
    };

    if stop_before_overgen && verdict == "ok" {
        return Ok(json!({
            "need_custom_overgen": true,
            "normalized_text": text,
            "model": model,
            "logs": logs,
        }));
    }

    if verdict == "ok" {
        return Ok(json!({
            "need_custom_overgen": false,
            "action": "accept",
            "text": text,
            "content_fails": content_fails,
            "last_error": last_error_in,
            "verdict": "ok",
            "reason": "",
            "model": model,
            "record_truncation": Value::Null,
            "exclude_model": Value::Null,
            "logs": logs,
            "notify": Value::Null,
            "audit": Value::Null,
            "put_refusal": false,
            "raise_refused": Value::Null,
        }));
    }

    content_fails += 1;
    let last_error = Some(reason.clone());
    let record_truncation = if !used_key.is_empty() && !model.is_empty() {
        let err_msg = if verdict == "empty" {
            "empty translation output"
        } else {
            &reason
        };
        json!({
            "key": used_key,
            "model": model,
            "error": err_msg,
        })
    } else {
        Value::Null
    };
    let exclude_model = if !used_key.is_empty() && !model.is_empty() && !strict_model {
        Value::String(model.clone())
    } else {
        Value::Null
    };

    let out_chars = text.chars().count();
    let ratio = py_round(out_chars as f64 / clen.max(1) as f64, 3);
    let make_audit = |event: &str| {
        json!({
            "event": event,
            "kwargs": {
                "chunk_label": chunk_label,
                "model": model,
                "in_chars": clen,
                "out_chars": out_chars,
                "ratio": ratio,
                "content_fails": content_fails,
                "reason": reason,
                "target": target,
            }
        })
    };

    let exhausted = content_fails >= max_content_retries;
    let mut action = "retry";
    let mut decision_verdict = "ok";
    let mut notify_val = Value::Null;
    let mut audit_val = Value::Null;
    let mut put_refusal = false;
    let mut raise_refused = Value::Null;

    match verdict {
        "empty" => {
            if exhausted {
                logs.push(json!({
                    "level": "error",
                    "message": format!(
                        "[Translate{chunk_label}] Still empty after {content_fails} content retries — giving up"
                    ),
                }));
                notify_val = json!({
                    "kind": "empty_final",
                    "attempt": attempt,
                    "elapsed": elapsed,
                    "detail": format!("empty after {content_fails} retries"),
                });
                action = "exhausted";
            } else {
                let model_disp = if model.is_empty() { "?" } else { &model };
                logs.push(json!({
                    "level": "warning",
                    "message": format!(
                        "[Translate{chunk_label}] Empty translation from {model_disp} (attempt {attempt}, content_fails={content_fails}) — excluding model and retrying"
                    ),
                }));
                notify_val = json!({
                    "kind": "empty_output",
                    "attempt": attempt,
                    "elapsed": elapsed,
                    "detail": format!("empty result, retrying (fails={content_fails})"),
                });
                text.clear();
                action = "retry";
            }
        }
        "truncated" => {
            if exhausted {
                let action_word = if accept_truncated {
                    "accepting"
                } else {
                    "rejecting"
                };
                logs.push(json!({
                    "level": "warning",
                    "message": format!(
                        "[Translate{chunk_label}] Still truncated after {content_fails} content retries: {reason} — {action_word} partial result ({out_chars} chars)"
                    ),
                }));
                notify_val = json!({
                    "kind": "truncated_final",
                    "attempt": attempt,
                    "elapsed": elapsed,
                    "detail": format!("truncated after {content_fails} retries"),
                });
                audit_val = make_audit("translate_truncated_accept");
                if !accept_truncated {
                    action = "raise_refused";
                    raise_refused = json!({
                        "verdict": "truncated",
                        "reason": reason,
                        "attempts": attempt,
                        "content_fails": content_fails,
                    });
                } else {
                    action = "accept";
                    decision_verdict = "truncated";
                }
            } else {
                logs.push(json!({
                    "level": "warning",
                    "message": format!(
                        "[Translate{chunk_label}] Truncated translation (attempt {attempt}, content_fails={content_fails}): {reason} — excluding model and retrying"
                    ),
                }));
                notify_val = json!({
                    "kind": "truncated",
                    "attempt": attempt,
                    "elapsed": elapsed,
                    "detail": format!("output truncated, retrying (fails={content_fails})"),
                });
            }
        }
        "noop" => {
            if exhausted {
                logs.push(json!({
                    "level": "error",
                    "message": format!(
                        "[Translate{chunk_label}] Still no-op after {content_fails} content retries: {reason} — giving up, will surface error"
                    ),
                }));
                notify_val = json!({
                    "kind": "noop_final",
                    "attempt": attempt,
                    "elapsed": elapsed,
                    "detail": format!("no-op output after {content_fails} retries"),
                });
            } else {
                logs.push(json!({
                    "level": "warning",
                    "message": format!(
                        "[Translate{chunk_label}] No-op translation (attempt {attempt}, content_fails={content_fails}): {reason} — excluding model and retrying"
                    ),
                }));
                notify_val = json!({
                    "kind": "noop_output",
                    "attempt": attempt,
                    "elapsed": elapsed,
                    "detail": format!("output identical to input, retrying (fails={content_fails})"),
                });
            }
        }
        "wrong_language" => {
            if exhausted {
                logs.push(json!({
                    "level": "error",
                    "message": format!(
                        "[Translate{chunk_label}] Still wrong-language after {content_fails} content retries: {reason} — giving up, will surface error"
                    ),
                }));
                notify_val = json!({
                    "kind": "wrong_language_final",
                    "attempt": attempt,
                    "elapsed": elapsed,
                    "detail": format!("output flipped language after {content_fails} retries"),
                });
            } else {
                logs.push(json!({
                    "level": "warning",
                    "message": format!(
                        "[Translate{chunk_label}] Wrong-language flip (attempt {attempt}, content_fails={content_fails}): {reason} — excluding model and retrying"
                    ),
                }));
                notify_val = json!({
                    "kind": "wrong_language",
                    "attempt": attempt,
                    "elapsed": elapsed,
                    "detail": format!("output flipped to wrong language, retrying (fails={content_fails})"),
                });
            }
        }
        "over_generated" => {
            if exhausted {
                logs.push(json!({
                    "level": "error",
                    "message": format!(
                        "[Translate{chunk_label}] Still over-generated after {content_fails} content retries: {reason} — giving up, will surface error"
                    ),
                }));
                notify_val = json!({
                    "kind": "over_generated_final",
                    "attempt": attempt,
                    "elapsed": elapsed,
                    "detail": format!("over-generated after {content_fails} retries"),
                });
                audit_val = make_audit("translate_over_generated_reject");
            } else {
                logs.push(json!({
                    "level": "warning",
                    "message": format!(
                        "[Translate{chunk_label}] Over-generated translation (attempt {attempt}, content_fails={content_fails}): {reason} — excluding model and retrying"
                    ),
                }));
                notify_val = json!({
                    "kind": "over_generated",
                    "attempt": attempt,
                    "elapsed": elapsed,
                    "detail": format!("output over-generated, retrying (fails={content_fails})"),
                });
            }
        }
        "dropped_identifier" => {
            if exhausted {
                logs.push(json!({
                    "level": "error",
                    "message": format!(
                        "[Translate{chunk_label}] Still dropping source identifiers after {content_fails} content retries: {reason} — giving up, will surface error"
                    ),
                }));
                notify_val = json!({
                    "kind": "dropped_identifier_final",
                    "attempt": attempt,
                    "elapsed": elapsed,
                    "detail": format!("dropped source identifiers after {content_fails} retries"),
                });
            } else {
                logs.push(json!({
                    "level": "warning",
                    "message": format!(
                        "[Translate{chunk_label}] Dropped source identifier (attempt {attempt}, content_fails={content_fails}): {reason} — excluding model and retrying"
                    ),
                }));
                notify_val = json!({
                    "kind": "dropped_identifier",
                    "attempt": attempt,
                    "elapsed": elapsed,
                    "detail": format!("output dropped source identifiers, retrying (fails={content_fails})"),
                });
            }
        }
        _ => {}
    }

    if exhausted && !matches!(verdict, "empty" | "truncated") {
        put_refusal = true;
        action = "raise_refused";
        raise_refused = json!({
            "verdict": verdict,
            "reason": reason,
            "attempts": attempt,
            "content_fails": content_fails,
        });
    }

    Ok(json!({
        "need_custom_overgen": false,
        "action": action,
        "text": text,
        "content_fails": content_fails,
        "last_error": last_error,
        "verdict": decision_verdict,
        "refusal_verdict": verdict,
        "reason": reason,
        "model": model,
        "record_truncation": record_truncation,
        "exclude_model": exclude_model,
        "logs": logs,
        "notify": notify_val,
        "audit": audit_val,
        "put_refusal": put_refusal,
        "raise_refused": raise_refused,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalize_and_assess_truncated() {
        let (norm, warns) = normalize_content(
            &json!([{"type": "text", "text": "<think>x</think><translate>你好。</translate>"}, {"type": "image", "text": "skip"}]),
            "",
        );
        assert_eq!(norm, "你好。");
        assert!(warns.is_empty());

        let plan = op_assess_candidate(&json!({
            "raw_text": "忠实的翻译。",
            "usage": {"finish_reason": "length", "_dispatch": {"key": "k0", "model": "m0"}},
            "chunk": "A faithful translation.",
            "target": "Chinese",
            "chunk_label": "",
            "clen": 23,
            "target_is_chinese": true,
            "strict_model": false,
            "accept_truncated": false,
            "attempt": 3,
            "elapsed": 1.0,
            "content_fails": 2,
            "last_error": null,
            "max_content_retries": 3,
        }))
        .unwrap();
        assert_eq!(plan["action"], "raise_refused");
        assert_eq!(plan["put_refusal"], false);
        assert_eq!(plan["audit"]["event"], "translate_truncated_accept");
        assert_eq!(plan["raise_refused"]["verdict"], "truncated");
    }
}
