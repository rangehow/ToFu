//! Status-event formatting for the translation poll UI (`lib/translate/status.py`).

use crate::error::StudioResult;
use crate::translate::text_ratios::value_to_py_str;
use serde_json::{json, Value};

pub fn format_status_message(event: &Value) -> String {
    let kind = event.get("kind").and_then(Value::as_str).unwrap_or("");
    let attempt = match event.get("attempt") {
        Some(v) => value_to_py_str(v),
        None => "0".to_string(),
    };
    let elapsed_f = event
        .get("elapsed")
        .and_then(|v| {
            v.as_f64()
                .or_else(|| v.as_i64().map(|n| n as f64))
                .or_else(|| v.as_u64().map(|n| n as f64))
        })
        .unwrap_or(0.0);
    let elapsed_int = elapsed_f as i64;

    let label = match kind {
        "started" => Some("Translating, please wait"),
        "in_progress" => Some("Still translating"),
        "rate_limited" => Some("All keys rate-limited, retrying"),
        "dispatch_error" => Some("Provider error, retrying"),
        "dispatch_failed_final" => Some("Provider errors exhausted"),
        "empty_output" => Some("Empty response, retrying with another model"),
        "empty_final" => Some("Empty response after retries"),
        "truncated" => Some("Output truncated, retrying"),
        "truncated_final" => Some("Output truncated after retries"),
        "noop_output" => Some("Model echoed input, retrying with another model"),
        "noop_final" => Some("Model echoed input after retries"),
        "wrong_language" => Some("Output in wrong language, retrying with another model"),
        "wrong_language_final" => Some("Output in wrong language after retries"),
        "dropped_identifier" => Some("Output dropped an identifier, retrying with another model"),
        "dropped_identifier_final" => Some("Output dropped an identifier after retries"),
        "mt_fallback" => Some("MT provider failed, using LLM"),
        "server_busy" => Some("Translation queue is busy, sending original text"),
        "timed_out" => Some("Translation timed out, sending original text"),
        _ => None,
    };

    let base_owned;
    let base = match label {
        Some(s) => s,
        None => {
            base_owned = kind.replace('_', " ");
            &base_owned
        }
    };
    format!("{base} (attempt {attempt}, {elapsed_int}s)")
}

pub fn op_format_status_message(payload: &Value) -> StudioResult<Value> {
    let event = payload.get("event").unwrap_or(payload);
    Ok(json!(format_status_message(event)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_known_and_unknown_status_labels() {
        assert_eq!(
            format_status_message(&json!({"kind": "started", "attempt": 1, "elapsed": 0})),
            "Translating, please wait (attempt 1, 0s)"
        );
        assert_eq!(
            format_status_message(&json!({"kind": "rate_limited", "attempt": 3, "elapsed": 12.9})),
            "All keys rate-limited, retrying (attempt 3, 12s)"
        );
        assert_eq!(
            format_status_message(&json!({"kind": "custom_kind", "attempt": 2, "elapsed": null})),
            "custom kind (attempt 2, 0s)"
        );
        assert_eq!(format_status_message(&json!({})), " (attempt 0, 0s)");
    }
}
