//! Translation engine budget arithmetic, 8-way dispatch-error transition table,
//! provenance trace builder, fast-path/refusal/unaccepted planners, and combined
//! post-processing finalizer (`lib/translate/engine/_engine.py`).

use crate::error::{StudioError, StudioResult};
use crate::translate::dedup::dedup_repetition_loop;
use crate::translate::text_ratios::{py_strip, value_to_py_str};
use crate::util::{char_prefix, opt_str, py_fmt_fixed, py_round, req_str};
use serde_json::{json, Value};

pub const ATTEMPT_FIRST_BYTE_SECONDS: f64 = 20.0;
pub const FIRST_BYTE_REMAINING_BUDGET_SHARE: f64 = 0.5;
pub const TRANSLATION_TOTAL_DEADLINE_FLOOR_SECONDS: f64 = 90.0;
pub const TRANSLATION_TOTAL_DEADLINE_ATTEMPT_ALLOWANCE: f64 = 2.0;
pub const BACKOFF_MIN: f64 = 1.0;
pub const BACKOFF_MAX: f64 = 30.0;

pub fn chunk_attempt_limits(clen: usize) -> (i64, i64, i64) {
    if clen > 6000 {
        (16000, 180, 12)
    } else if clen > 3000 {
        (12000, 120, 10)
    } else {
        (8000, 60, 8)
    }
}

pub fn attempt_timeout_seconds(chars: usize) -> f64 {
    let (_mt, dispatch_timeout, _retries) = chunk_attempt_limits(chars);
    dispatch_timeout as f64
}

pub fn first_byte_timeout_from_attempt(
    attempt_timeout: f64,
    remaining_seconds: Option<f64>,
) -> f64 {
    let bound = ATTEMPT_FIRST_BYTE_SECONDS.min(attempt_timeout);
    match remaining_seconds {
        None => bound,
        Some(rem) => bound.min(rem.max(0.0) * FIRST_BYTE_REMAINING_BUDGET_SHARE),
    }
}

pub fn first_byte_timeout_seconds(chars: usize, remaining_seconds: Option<f64>) -> f64 {
    first_byte_timeout_from_attempt(attempt_timeout_seconds(chars), remaining_seconds)
}

pub fn total_deadline_from_attempt(attempt_timeout: f64) -> f64 {
    TRANSLATION_TOTAL_DEADLINE_FLOOR_SECONDS
        .max(attempt_timeout * TRANSLATION_TOTAL_DEADLINE_ATTEMPT_ALLOWANCE)
}

pub fn total_deadline_seconds(chars: usize) -> f64 {
    total_deadline_from_attempt(attempt_timeout_seconds(chars))
}

#[allow(clippy::too_many_arguments)]
pub fn build_trace(
    path: &str,
    model: &str,
    in_chars: usize,
    out_chars: usize,
    attempts: usize,
    content_fails: usize,
    dispatch_fails: usize,
    elapsed: f64,
    verdict: &str,
    target: &str,
) -> Value {
    let ratio = if in_chars > 0 {
        py_round(out_chars as f64 / in_chars as f64, 3)
    } else {
        0.0
    };
    json!({
        "path": path,
        "model": model,
        "in_chars": in_chars,
        "out_chars": out_chars,
        "ratio": ratio,
        "attempts": attempts,
        "content_fails": content_fails,
        "dispatch_fails": dispatch_fails,
        "elapsed": py_round(elapsed, 1),
        "verdict": verdict,
        "target": target,
    })
}

fn compute_backoff(dispatch_fails: usize) -> f64 {
    let exp = dispatch_fails.saturating_sub(1).min(5) as u32;
    BACKOFF_MAX.min(BACKOFF_MIN * (2_u64.pow(exp) as f64))
}

pub fn op_chunk_attempt_limits(payload: &Value) -> StudioResult<Value> {
    let clen = payload.get("clen").and_then(Value::as_u64).unwrap_or(0) as usize;
    let (mt, timeout, retries) = chunk_attempt_limits(clen);
    Ok(json!([mt, timeout, retries]))
}

pub fn op_budget_timeouts(payload: &Value) -> StudioResult<Value> {
    let attempt_timeout = payload
        .get("attempt_timeout")
        .and_then(Value::as_f64)
        .unwrap_or_else(|| {
            let chars = payload.get("chars").and_then(Value::as_u64).unwrap_or(0) as usize;
            attempt_timeout_seconds(chars)
        });
    let remaining = payload.get("remaining_seconds").and_then(Value::as_f64);
    let first_byte = first_byte_timeout_from_attempt(attempt_timeout, remaining);
    let total_deadline = total_deadline_from_attempt(attempt_timeout);
    let clamped_attempt = remaining.map(|rem| attempt_timeout.min(rem.max(1.0)));
    Ok(json!({
        "attempt_timeout": attempt_timeout,
        "first_byte_timeout": first_byte,
        "total_deadline": total_deadline,
        "clamped_attempt_timeout": clamped_attempt,
    }))
}

pub fn op_build_trace(payload: &Value) -> StudioResult<Value> {
    let path = opt_str(payload, "path").unwrap_or("");
    let model = opt_str(payload, "model").unwrap_or("");
    let in_chars = payload.get("in_chars").and_then(Value::as_u64).unwrap_or(0) as usize;
    let out_chars = payload
        .get("out_chars")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let attempts = payload.get("attempts").and_then(Value::as_u64).unwrap_or(1) as usize;
    let content_fails = payload
        .get("content_fails")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let dispatch_fails = payload
        .get("dispatch_fails")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let elapsed = payload
        .get("elapsed")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let verdict = opt_str(payload, "verdict").unwrap_or("ok");
    let target = opt_str(payload, "target").unwrap_or("");
    Ok(build_trace(
        path,
        model,
        in_chars,
        out_chars,
        attempts,
        content_fails,
        dispatch_fails,
        elapsed,
        verdict,
        target,
    ))
}

pub fn op_engine_fast_path_result(payload: &Value) -> StudioResult<Value> {
    let kind = req_str(payload, "kind")?;
    let chunk_label = opt_str(payload, "chunk_label").unwrap_or("");
    let in_chars = payload.get("in_chars").and_then(Value::as_u64).unwrap_or(0) as usize;
    let out_text = opt_str(payload, "text").unwrap_or("");
    let out_chars = out_text.chars().count();
    let target = opt_str(payload, "target").unwrap_or("");

    match kind {
        "cache" => {
            let raw_model = opt_str(payload, "model").unwrap_or("");
            let model = if raw_model.is_empty() {
                "cache"
            } else {
                raw_model
            };
            let trace = build_trace(
                "cache", model, in_chars, out_chars, 1, 0, 0, 0.0, "cache", target,
            );
            Ok(json!({
                "usage": {
                    "model": model,
                    "_dispatch": {"model": model},
                    "_cache_hit": true,
                    "_translate_trace": trace,
                },
                "log_message": format!(
                    "[Translate{chunk_label}] Cache hit: {in_chars}→{out_chars} chars model={model}"
                ),
            }))
        }
        "identity" => {
            let reason = opt_str(payload, "reason").unwrap_or("");
            let trace = build_trace(
                "identity", "identity", in_chars, out_chars, 1, 0, 0, 0.0, "identity", target,
            );
            Ok(json!({
                "usage": {
                    "model": "identity",
                    "_dispatch": {"model": "identity"},
                    "_identity_invariant": true,
                    "_translate_trace": trace,
                },
                "log_message": format!(
                    "[Translate{chunk_label}] Identity-invariant content accepted verbatim ({out_chars} chars, reason={reason}) — skipping translation"
                ),
            }))
        }
        "mt" => {
            let elapsed = payload
                .get("elapsed")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let trace = build_trace(
                "mt",
                "mt:niutrans",
                in_chars,
                out_chars,
                1,
                0,
                0,
                elapsed,
                "mt",
                target,
            );
            Ok(json!({
                "usage": {
                    "model": "mt:niutrans",
                    "_dispatch": {"model": "mt:niutrans"},
                    "_translate_trace": trace,
                },
                "log_message": format!(
                    "[Translate{chunk_label}] MT provider: {in_chars}→{out_chars} chars in {}s",
                    py_fmt_fixed(elapsed, 1)
                ),
            }))
        }
        _ => Err(StudioError::value_error(format!(
            "unknown fast path kind: {kind}"
        ))),
    }
}

pub fn op_engine_cached_refusal_plan(payload: &Value) -> StudioResult<Value> {
    let refusal = payload.get("refusal").unwrap_or(&Value::Null);
    let chunk_label = opt_str(payload, "chunk_label").unwrap_or("");
    let max_content_retries = payload
        .get("max_content_retries")
        .and_then(Value::as_i64)
        .unwrap_or(5);

    let verdict = refusal
        .get("verdict")
        .map(value_to_py_str)
        .unwrap_or_default();
    let model = refusal
        .get("model")
        .map(value_to_py_str)
        .unwrap_or_else(|| "None".to_string());
    let raw_reason = refusal.get("reason").and_then(Value::as_str).unwrap_or("");
    let content_fails = refusal
        .get("content_fails")
        .and_then(Value::as_i64)
        .filter(|&v| v != 0)
        .unwrap_or(max_content_retries);

    Ok(json!({
        "verdict": verdict,
        "reason": format!("{raw_reason} (cached refusal, 0 dispatches)"),
        "content_fails": content_fails,
        "log_message": format!(
            "[Translate{chunk_label}] Refusal marker hit: verdict={verdict} model={model} — replaying cached refusal with zero dispatches"
        ),
    }))
}

pub fn op_engine_pre_attempt_plan(payload: &Value) -> StudioResult<Value> {
    let abort_requested = payload
        .get("abort_requested")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let deadline_exceeded = payload
        .get("deadline_exceeded")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let attempt = payload.get("attempt").and_then(Value::as_u64).unwrap_or(0) as usize;
    let elapsed = payload
        .get("elapsed")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let dispatched_attempts = payload
        .get("dispatched_attempts")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let content_fails = payload
        .get("content_fails")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let dispatch_fails = payload
        .get("dispatch_fails")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let chunk_label = opt_str(payload, "chunk_label").unwrap_or("");

    if abort_requested {
        return Ok(json!({
            "action": "abort",
            "notify": {
                "kind": "aborted",
                "attempt": attempt,
                "elapsed": elapsed,
                "detail": "translation cancelled by owner",
            },
        }));
    }
    if deadline_exceeded {
        let last_err = payload
            .get("last_err")
            .and_then(Value::as_str)
            .unwrap_or("overall deadline exhausted before dispatch")
            .to_string();
        let level = if content_fails > 0 || dispatch_fails > 0 {
            "error"
        } else {
            "warning"
        };
        let elapsed_str = py_fmt_fixed(elapsed, 0);
        return Ok(json!({
            "action": "deadline_break",
            "last_err": last_err,
            "log_level": level,
            "log_message": format!(
                "[Translate{chunk_label}] Giving up after {elapsed_str}s \
                 (attempts={dispatched_attempts}, content_fails={content_fails}, \
                 dispatch_fails={dispatch_fails}, last_err={last_err})"
            ),
        }));
    }
    Ok(json!({"action": "dispatch"}))
}

pub fn op_classify_dispatch_error(payload: &Value) -> StudioResult<Value> {
    let category = req_str(payload, "error_category")?;
    let is_retryable_api_error = payload
        .get("is_retryable_api_error")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let abort_requested = payload
        .get("abort_requested")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let deadline_exceeded = payload
        .get("deadline_exceeded")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let defer_on_shared_contention = payload
        .get("defer_on_shared_contention")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let is_shared_contention = payload
        .get("is_shared_contention")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let budget_attempts = payload
        .get("budget_attempts")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let budget_limit = payload
        .get("budget_limit")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let exc_type = opt_str(payload, "exc_type").unwrap_or("Exception");
    let exc_str = opt_str(payload, "exc_str").unwrap_or("");
    let attempt = payload.get("attempt").and_then(Value::as_u64).unwrap_or(0) as usize;
    let elapsed = payload
        .get("elapsed")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let mut dispatch_fails = payload
        .get("dispatch_fails")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let max_content_retries = payload
        .get("max_content_retries")
        .and_then(Value::as_u64)
        .unwrap_or(5) as usize;
    let overall_deadline_sec = payload
        .get("overall_deadline_sec")
        .and_then(Value::as_f64)
        .unwrap_or(600.0);
    let remaining_seconds = payload
        .get("remaining_seconds")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let chunk_label = opt_str(payload, "chunk_label").unwrap_or("");

    let action: &str;
    let mut deadline_expired = false;
    let mut last_err: Option<String> = None;
    let mut set_terminal_dispatch_error = false;
    let mut log_level: Option<&'static str> = None;
    let mut log_exc_info = false;
    let mut log_message: Option<String> = None;
    let mut notify_val = Value::Null;
    let mut sleep_seconds: Option<f64> = None;

    match category {
        "model_budget_denied" => {
            action = "reraise";
        }
        "aborted" => {
            if abort_requested {
                notify_val = json!({
                    "kind": "aborted",
                    "attempt": attempt,
                    "elapsed": elapsed,
                    "detail": "translation cancelled by owner",
                });
                action = "reraise";
            } else {
                deadline_expired = true;
                last_err = Some(format!("{exc_type}: {exc_str}"));
                notify_val = json!({
                    "kind": "deadline_exceeded",
                    "attempt": attempt,
                    "elapsed": elapsed,
                    "detail": "translation deadline expired during dispatch",
                });
                action = "break";
            }
        }
        "shared_contention" => {
            dispatch_fails += 1;
            last_err = Some(exc_type.to_string());
            log_level = Some("info");
            log_message = Some(format!(
                "[Translate{chunk_label}] Optional work yielded to active shared contention before transport"
            ));
            notify_val = json!({
                "kind": "shared_contention_deferred",
                "attempt": attempt,
                "elapsed": elapsed,
                "detail": "translation preview yielded to active model contention",
            });
            action = "reraise";
        }
        "no_admissible_slot" => {
            dispatch_fails += 1;
            last_err = Some(exc_type.to_string());
            log_level = Some("warning");
            log_message = Some(format!(
                "[Translate{chunk_label}] No billing-healthy slot is admissible; ending optional translation without outer backoff"
            ));
            notify_val = json!({
                "kind": "no_admissible_slot",
                "attempt": attempt,
                "elapsed": elapsed,
                "detail": "no billing-healthy translation slot is available",
            });
            action = "raise_no_admissible_provider";
        }
        "rate_limit_budget" => {
            dispatch_fails += 1;
            last_err = Some(exc_type.to_string());
            log_level = Some(if defer_on_shared_contention && is_shared_contention {
                "info"
            } else {
                "warning"
            });
            log_message = Some(format!(
                "[Translate{chunk_label}] Rate-limit API budget exhausted after {budget_attempts}/{budget_limit} upstream attempts; ending optional translation"
            ));
            notify_val = json!({
                "kind": "rate_limit_budget_exhausted",
                "attempt": attempt,
                "elapsed": elapsed,
                "detail": format!("upstream rate-limit budget exhausted ({budget_attempts}/{budget_limit})"),
            });
            action = "reraise";
        }
        "deterministic" => {
            dispatch_fails += 1;
            last_err = Some(format!("{exc_type}: {exc_str}"));
            if is_retryable_api_error {
                if deadline_exceeded {
                    deadline_expired = true;
                    notify_val = json!({
                        "kind": "deadline_exceeded",
                        "attempt": attempt,
                        "elapsed": elapsed,
                        "detail": "translation deadline expired during dispatch",
                    });
                    action = "break";
                } else if dispatch_fails > max_content_retries {
                    log_level = Some("error");
                    log_exc_info = true;
                    log_message = Some(format!(
                        "[Translate{chunk_label}] Too many transport failures ({dispatch_fails}): {exc_str}"
                    ));
                    set_terminal_dispatch_error = true;
                    notify_val = json!({
                        "kind": "dispatch_failed_final",
                        "attempt": attempt,
                        "elapsed": elapsed,
                        "detail": char_prefix(exc_str, 160),
                    });
                    action = "break";
                } else {
                    let sleep = compute_backoff(dispatch_fails);
                    log_level = Some("warning");
                    log_message = Some(format!(
                        "[Translate{chunk_label}] Retryable transport failure (attempt {attempt}, fails={dispatch_fails}): {exc_str} — sleeping {}s and retrying",
                        py_fmt_fixed(sleep, 1)
                    ));
                    notify_val = json!({
                        "kind": "dispatch_error",
                        "attempt": attempt,
                        "elapsed": elapsed,
                        "detail": format!("{exc_type}: {}", char_prefix(exc_str, 120)),
                    });
                    sleep_seconds = Some(sleep.min(remaining_seconds));
                    action = "retry";
                }
            } else {
                set_terminal_dispatch_error = true;
                log_level = Some("warning");
                log_message = Some(format!(
                    "[Translate{chunk_label}] Deterministic dispatch rejection; ending translation without outer retry: {exc_str}"
                ));
                notify_val = json!({
                    "kind": "dispatch_failed_final",
                    "attempt": attempt,
                    "elapsed": elapsed,
                    "detail": char_prefix(exc_str, 160),
                });
                action = "break";
            }
        }
        "rate_limit" => {
            dispatch_fails += 1;
            last_err = Some(format!("RateLimitError: {exc_str}"));
            if deadline_exceeded {
                deadline_expired = true;
                notify_val = json!({
                    "kind": "deadline_exceeded",
                    "attempt": attempt,
                    "elapsed": elapsed,
                    "detail": "translation deadline expired during dispatch",
                });
                action = "break";
            } else {
                let sleep = compute_backoff(dispatch_fails);
                log_level = Some("warning");
                log_message = Some(format!(
                    "[Translate{chunk_label}] All keys rate-limited (attempt {attempt}, total_rl_fails={dispatch_fails}, elapsed={}s) — sleeping {}s and retrying",
                    py_fmt_fixed(elapsed, 0),
                    py_fmt_fixed(sleep, 1)
                ));
                notify_val = json!({
                    "kind": "rate_limited",
                    "attempt": attempt,
                    "elapsed": elapsed,
                    "detail": format!(
                        "all keys busy (fails={dispatch_fails}, retry in {}s)",
                        py_fmt_fixed(sleep, 0)
                    ),
                });
                sleep_seconds = Some(sleep.min(remaining_seconds));
                action = "retry";
            }
        }
        "generic" => {
            if deadline_exceeded {
                deadline_expired = true;
                last_err = Some(format!("stopped at the caller deadline: {exc_str}"));
                log_level = Some("warning");
                log_message = Some(format!(
                    "[Translate{chunk_label}] Dispatch stopped at the {}s caller deadline: {exc_str}",
                    py_fmt_fixed(overall_deadline_sec, 0)
                ));
                notify_val = json!({
                    "kind": "deadline_exceeded",
                    "attempt": attempt,
                    "elapsed": elapsed,
                    "detail": "translation deadline expired during dispatch",
                });
                action = "break";
            } else {
                dispatch_fails += 1;
                last_err = Some(format!("dispatch error: {exc_str}"));
                if dispatch_fails > max_content_retries {
                    log_level = Some("error");
                    log_exc_info = true;
                    log_message = Some(format!(
                        "[Translate{chunk_label}] Too many dispatch failures ({dispatch_fails}): {exc_str}"
                    ));
                    notify_val = json!({
                        "kind": "dispatch_failed_final",
                        "attempt": attempt,
                        "elapsed": elapsed,
                        "detail": char_prefix(exc_str, 160),
                    });
                    action = "break";
                } else {
                    let sleep = compute_backoff(dispatch_fails);
                    log_level = Some("warning");
                    log_message = Some(format!(
                        "[Translate{chunk_label}] smart_chat raised (attempt {attempt}, fails={dispatch_fails}): {exc_str} — sleeping {}s and retrying",
                        py_fmt_fixed(sleep, 1)
                    ));
                    notify_val = json!({
                        "kind": "dispatch_error",
                        "attempt": attempt,
                        "elapsed": elapsed,
                        "detail": format!("{exc_type}: {}", char_prefix(exc_str, 120)),
                    });
                    sleep_seconds = Some(sleep.min(remaining_seconds));
                    action = "retry";
                }
            }
        }
        _ => {
            return Err(StudioError::value_error(format!(
                "unknown dispatch error category: {category}"
            )))
        }
    }

    Ok(json!({
        "action": action,
        "dispatch_fails": dispatch_fails,
        "deadline_expired": deadline_expired,
        "last_err": last_err,
        "set_terminal_dispatch_error": set_terminal_dispatch_error,
        "log_level": log_level,
        "log_exc_info": log_exc_info,
        "log_message": log_message,
        "notify": notify_val,
        "sleep_seconds": sleep_seconds,
    }))
}

pub fn op_engine_unaccepted_plan(payload: &Value) -> StudioResult<Value> {
    let has_terminal_error = payload
        .get("has_terminal_error")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let abort_requested = payload
        .get("abort_requested")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let deadline_expired = payload
        .get("deadline_expired")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let attempts = payload.get("attempts").and_then(Value::as_u64).unwrap_or(0);
    let dispatch_fails = payload
        .get("dispatch_fails")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let content_fails = payload
        .get("content_fails")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let elapsed_wall = payload
        .get("elapsed_wall")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let last_err = payload
        .get("last_err")
        .map(value_to_py_str)
        .unwrap_or_else(|| "None".to_string());
    let chunk_label = opt_str(payload, "chunk_label").unwrap_or("");

    if has_terminal_error {
        return Ok(json!({"action": "reraise_terminal"}));
    }
    if abort_requested {
        return Ok(json!({
            "action": "raise_aborted",
            "message": "Translation aborted by owner",
        }));
    }
    if deadline_expired {
        return Ok(json!({"action": "raise_deadline"}));
    }
    Ok(json!({
        "action": "raise_empty_value_error",
        "message": format!(
            "Empty translation result for chunk{chunk_label} after {attempts} attempts \
             ({dispatch_fails} dispatch fails, {content_fails} content fails, \
             elapsed={}s, last_err={last_err})",
            py_fmt_fixed(elapsed_wall, 0)
        ),
    }))
}

pub fn op_engine_finalize_accepted(payload: &Value) -> StudioResult<Value> {
    let candidate = opt_str(payload, "candidate").unwrap_or("");
    let clen = payload.get("clen").and_then(Value::as_u64).unwrap_or(0) as usize;
    let target = opt_str(payload, "target").unwrap_or("");
    let target_is_chinese = payload
        .get("target_is_chinese")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let chunk_label = opt_str(payload, "chunk_label").unwrap_or("");
    let terminal_verdict = opt_str(payload, "terminal_verdict").unwrap_or("ok");
    let attempts = payload.get("attempts").and_then(Value::as_u64).unwrap_or(1) as usize;
    let content_fails = payload
        .get("content_fails")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let dispatch_fails = payload
        .get("dispatch_fails")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let elapsed = payload
        .get("elapsed")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let skip_dedup = payload
        .get("skip_dedup")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut dedup_warnings: Vec<String> = Vec::new();
    let (cleaned, was_truncated) = if skip_dedup {
        (candidate.to_string(), false)
    } else {
        let (c, cut, warns) = dedup_repetition_loop(candidate, 3);
        dedup_warnings = warns;
        (c, cut)
    };

    let final_text = py_strip(&cleaned).to_string();
    let final_len = final_text.chars().count();

    let model_for_cache = payload
        .get("usage")
        .and_then(Value::as_object)
        .and_then(|u| {
            u.get("_dispatch")
                .and_then(Value::as_object)
                .and_then(|d| d.get("model"))
                .and_then(Value::as_str)
                .or_else(|| u.get("model").and_then(Value::as_str))
        })
        .unwrap_or("")
        .to_string();

    let should_cache = terminal_verdict != "truncated";

    let ratio = if clen > 0 {
        final_len as f64 / clen as f64
    } else {
        0.0
    };
    let soft_floor = if target_is_chinese { 0.40 } else { 0.30 };
    let suspicious = clen > 500 && ratio < soft_floor && terminal_verdict == "ok";

    let trace_model = if model_for_cache.is_empty() {
        "?"
    } else {
        &model_for_cache
    };
    let mut trace = build_trace(
        "llm",
        trace_model,
        clen,
        final_len,
        attempts,
        content_fails,
        dispatch_fails,
        elapsed,
        terminal_verdict,
        target,
    );
    if let Some(obj) = trace.as_object_mut() {
        obj.insert("suspicious".to_string(), Value::Bool(suspicious));
    }

    let mut post_logs: Vec<Value> = Vec::new();
    if was_truncated {
        post_logs.push(json!({
            "level": "info",
            "message": format!(
                "[Translate{chunk_label}] Repetition loop cleaned: {} chars after dedup",
                cleaned.chars().count()
            ),
        }));
    }

    let not_cache_warn = if !should_cache {
        Some(format!(
            "[Translate{chunk_label}] NOT caching truncated result ({final_len}/{clen} chars) so a later request can re-translate"
        ))
    } else {
        None
    };

    let suspicious_tag = if suspicious { " SUSPICIOUS-SHORT" } else { "" };
    let trace_elapsed = trace["elapsed"].as_f64().unwrap_or(0.0);
    let trace_log = format!(
        "[Translate:trace{chunk_label}] verdict={terminal_verdict}{suspicious_tag} path=llm \
         model={trace_model} in={clen} out={final_len} ratio={} attempts={attempts} \
         cfail={content_fails} dfail={dispatch_fails} elapsed={}s",
        py_fmt_fixed(ratio, 2),
        py_fmt_fixed(trace_elapsed, 1)
    );

    Ok(json!({
        "final": final_text,
        "was_truncated": was_truncated,
        "dedup_warnings": dedup_warnings,
        "post_logs": post_logs,
        "model_for_cache": model_for_cache,
        "should_cache": should_cache,
        "not_cache_warning": not_cache_warn,
        "trace": trace,
        "trace_log": trace_log,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_budget_arithmetic() {
        for chars in [0, 120, 2783, 3000, 3001, 6000, 6001, 40_000] {
            let attempt = attempt_timeout_seconds(chars);
            let total = total_deadline_seconds(chars);
            let fb = first_byte_timeout_seconds(chars, None);
            assert!(attempt < total);
            assert!(total >= 2.0 * attempt);
            assert!(fb <= attempt);
            assert!(fb <= 20.0);
        }
        assert_eq!(first_byte_timeout_seconds(700, Some(30.0)), 15.0);
        assert_eq!(first_byte_timeout_seconds(700, Some(600.0)), 20.0);
    }

    #[test]
    fn test_classify_dispatch_errors() {
        let r = op_classify_dispatch_error(&json!({
            "error_category": "deterministic",
            "is_retryable_api_error": true,
            "deadline_exceeded": false,
            "exc_type": "ResponseReadTimeoutError",
            "exc_str": "read timeout",
            "attempt": 1,
            "elapsed": 14.0,
            "dispatch_fails": 0,
            "max_content_retries": 5,
            "remaining_seconds": 60.0,
            "chunk_label": "",
        }))
        .unwrap();
        assert_eq!(r["action"], "retry");
        assert_eq!(r["dispatch_fails"], 1);
        assert_eq!(r["sleep_seconds"], 1.0);

        let r2 = op_classify_dispatch_error(&json!({
            "error_category": "deterministic",
            "is_retryable_api_error": false,
            "exc_type": "BadRequestError",
            "exc_str": "bad",
            "attempt": 1,
            "elapsed": 1.0,
            "dispatch_fails": 0,
        }))
        .unwrap();
        assert_eq!(r2["action"], "break");
        assert_eq!(r2["set_terminal_dispatch_error"], true);
    }
}
