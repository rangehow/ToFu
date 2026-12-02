//! Error message formatting for typed translation failures (`lib/translate/errors.py`).

use crate::error::{StudioError, StudioResult};
use crate::translate::text_ratios::value_to_py_str;
use crate::util::{opt_str, py_fmt_fixed, req_str};
use serde_json::{json, Value};

pub const CONTENT_GUARD_REFUSAL: &str = "translation refused by content guard";
pub const CONTENT_GUARD_REFUSAL_KIND: &str = "content_refused";

pub fn format_content_refused(
    verdict: &str,
    reason: &str,
    attempts: i64,
    content_fails: i64,
) -> String {
    format!(
        "{CONTENT_GUARD_REFUSAL}: verdict={verdict} after {content_fails} content fails ({attempts} attempts) — {reason}"
    )
}

pub fn format_deadline_exhausted(
    deadline_seconds: f64,
    dispatched_attempts: i64,
    dispatch_fails: i64,
    content_fails: i64,
    elapsed_seconds: f64,
    last_err: &str,
    chunk_label: &str,
) -> String {
    let deadline_str = py_fmt_fixed(deadline_seconds, 0);
    if dispatched_attempts != 0 {
        let elapsed_str = py_fmt_fixed(elapsed_seconds, 0);
        format!(
            "Translation deadline ({deadline_str}s) expired for chunk{chunk_label} \
             after {dispatched_attempts} dispatched attempt(s) ({dispatch_fails} dispatch fails, \
             {content_fails} content fails, elapsed={elapsed_str}s, last_err={last_err})"
        )
    } else {
        format!(
            "Translation not dispatched for chunk{chunk_label}: its {deadline_str}s \
             overall deadline was exhausted before dispatch"
        )
    }
}

pub fn format_no_admissible_provider() -> &'static str {
    "No slot is currently admissible for optional translation; check Keys / Providers or wait for quota reset"
}

pub fn op_format_error_message(payload: &Value) -> StudioResult<Value> {
    let kind = req_str(payload, "kind")?;
    let msg = match kind {
        "content_refused" => {
            let verdict = payload
                .get("verdict")
                .map(value_to_py_str)
                .unwrap_or_default();
            let reason = payload
                .get("reason")
                .map(value_to_py_str)
                .unwrap_or_default();
            let attempts = payload.get("attempts").and_then(Value::as_i64).unwrap_or(0);
            let content_fails = payload
                .get("content_fails")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            format_content_refused(&verdict, &reason, attempts, content_fails)
        }
        "deadline_exhausted" => {
            let deadline_seconds = payload
                .get("deadline_seconds")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let dispatched_attempts = payload
                .get("dispatched_attempts")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let dispatch_fails = payload
                .get("dispatch_fails")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let content_fails = payload
                .get("content_fails")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let elapsed_seconds = payload
                .get("elapsed_seconds")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let last_err = payload
                .get("last_err")
                .map(value_to_py_str)
                .unwrap_or_else(|| "None".to_string());
            let chunk_label = opt_str(payload, "chunk_label").unwrap_or("");
            format_deadline_exhausted(
                deadline_seconds,
                dispatched_attempts,
                dispatch_fails,
                content_fails,
                elapsed_seconds,
                &last_err,
                chunk_label,
            )
        }
        "no_admissible_provider" => format_no_admissible_provider().to_string(),
        _ => {
            return Err(StudioError::value_error(format!(
                "unknown translate error kind: {kind}"
            )))
        }
    };
    Ok(json!(msg))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_error_messages() {
        assert_eq!(
            format_content_refused("noop", "echoed", 3, 3),
            "translation refused by content guard: verdict=noop after 3 content fails (3 attempts) — echoed"
        );
        assert_eq!(
            format_deadline_exhausted(0.0, 0, 0, 0, 0.0, "None", ""),
            "Translation not dispatched for chunk: its 0s overall deadline was exhausted before dispatch"
        );
        assert_eq!(
            format_deadline_exhausted(90.0, 2, 1, 0, 12.5, "timeout", ":0"),
            "Translation deadline (90s) expired for chunk:0 after 2 dispatched attempt(s) (1 dispatch fails, 0 content fails, elapsed=12s, last_err=timeout)"
        );
    }
}
