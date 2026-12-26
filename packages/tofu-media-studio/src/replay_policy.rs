//! Single-authority media generation replay/non-replay, delivery-uncertainty,
//! unknown-cost preservation, and speech-input precheck policy shared by both
//! `tofu-front-host` (`media_generations.rs`) and `tofu-core-rs`
//! (`media_provider_exec.rs`).
//!
//! Standing invariants:
//! - Single authorized media generation requests NEVER replay another provider
//!   candidate after HTTP `429`, HTTP `5xx`, or any ambiguous post-POST
//!   transport failure (EOF, timeout, or response-body failure).
//! - Only provably pre-send transport errors (`pre_send == true`) or provably
//!   unbilled HTTP `401` / `402` / quota-or-billing `403` rejections may
//!   overflow to the next candidate — and never after a partial multi-asset
//!   batch has already delivered an asset.
//! - Ambiguous failures keep actual cost unknown (`None`, no estimate or
//!   fallback cost, no spend-ledger write) and carry `delivery_unknown:`.
//! - Multi-segment or scalar `generate_speech` requests reject blank inputs
//!   upfront as `media_provider_not_delivered:` before candidate resolution,
//!   provider HTTP requests, output writes, or job creation.

use serde_json::Value;

/// Prefix for errors proven to have failed before any billable upstream
/// delivery occurred.
pub const MEDIA_NOT_DELIVERED_PREFIX: &str = "media_provider_not_delivered:";

/// Prefix for errors whose upstream delivery / billing outcome is uncertain
/// (fail-closed: callers must not replay or invent a settled cost).
pub const DELIVERY_UNKNOWN_PREFIX: &str = "delivery_unknown:";

const ERROR_BODY_PREVIEW_CHARS: usize = 240;

/// Format an error proven to have failed before any billable provider delivery.
pub fn media_not_delivered_error(detail: impl AsRef<str>) -> String {
    let trimmed = detail.as_ref().trim();
    if trimmed.starts_with(MEDIA_NOT_DELIVERED_PREFIX) {
        trimmed.to_owned()
    } else {
        format!("{MEDIA_NOT_DELIVERED_PREFIX} {trimmed}")
    }
}

/// Format an error whose upstream delivery / billing outcome is unknown.
pub fn delivery_unknown_error(detail: impl AsRef<str>) -> String {
    let trimmed = detail.as_ref().trim();
    if trimmed.starts_with(DELIVERY_UNKNOWN_PREFIX) {
        trimmed.to_owned()
    } else {
        format!("{DELIVERY_UNKNOWN_PREFIX} {trimmed}")
    }
}

/// Only error codes proven to have failed before any billable delivery are
/// classified as `media_provider_not_delivered:`; all other failures default
/// fail-closed to `delivery_unknown:`.
pub fn is_provably_not_delivered_error_code(code: Option<&str>) -> bool {
    matches!(
        code,
        Some(
            "missing_provider_credentials"
                | "adapter_prepare_failed"
                | "credential_rejected"
                | "payment_required"
                | "subscription_quota_exhausted"
                | "credential_deployment_forbidden"
                | "provider_unbilled_rejection"
        )
    )
}

/// Format a settled failure message using the single delivery-certainty rule.
pub fn format_settled_failure(error_code: Option<&str>, detail: impl AsRef<str>) -> String {
    if is_provably_not_delivered_error_code(error_code) {
        media_not_delivered_error(detail)
    } else {
        delivery_unknown_error(detail)
    }
}

/// Classify whether an HTTP status + response body from a media submit POST is
/// a provably unbilled credential/payment/billing-quota rejection eligible to
/// overflow to the next candidate.
///
/// HTTP `429` and `5xx` NEVER overflow under a single authorization, nor do
/// `403` safety-policy, permission, or rate-limit rejections.
pub fn overflowable_http_status_kind(status: u16, body: &[u8]) -> Option<&'static str> {
    match status {
        401 => Some("credential_rejected"),
        402 => Some("payment_required"),
        403 => {
            let low = String::from_utf8_lossy(body).to_ascii_lowercase();
            if low.contains("quota")
                || low.contains("credit")
                || low.contains("balance")
                || low.contains("billing")
            {
                Some("credential_deployment_forbidden")
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Decision for a transport error encountered during media submit POST.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubmitTransportDecision {
    /// Provably pre-send transport error on a clean attempt: safe to overflow.
    Overflow { kind: &'static str, detail: String },
    /// Fatal without candidate replay (`partial_batch_failed` or ambiguous
    /// post-POST transport failure such as EOF/timeout/body read error).
    Fatal {
        code: &'static str,
        detail: String,
        provably_not_delivered: bool,
    },
}

/// Decide whether a media submit transport failure may overflow to the next
/// candidate or must fail closed without replay.
pub fn decide_submit_transport_error(
    pre_send: bool,
    partial_already_delivered: bool,
    detail: impl Into<String>,
) -> SubmitTransportDecision {
    let detail = detail.into();
    if partial_already_delivered {
        return SubmitTransportDecision::Fatal {
            code: "partial_batch_failed",
            detail,
            provably_not_delivered: false,
        };
    }
    if pre_send {
        return SubmitTransportDecision::Overflow {
            kind: "network",
            detail,
        };
    }
    SubmitTransportDecision::Fatal {
        code: "provider_transport_failed",
        detail,
        provably_not_delivered: false,
    }
}

/// Decision for an HTTP response status received from a media submit POST
/// before invoking the provider adapter's body parser.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubmitHttpDecision {
    /// Not an overflow or hard-stop status; proceed to adapter response parsing.
    Proceed,
    /// Provably unbilled credential/payment/billing-quota rejection on a clean
    /// attempt: safe to overflow to the next candidate.
    Overflow {
        status: u16,
        kind: &'static str,
        detail: String,
    },
    /// Fatal without candidate replay (HTTP `429` or partial-batch failure).
    Fatal {
        code: &'static str,
        detail: String,
        provably_not_delivered: bool,
    },
}

fn bounded_body_preview(body: &[u8]) -> String {
    let preview: String = String::from_utf8_lossy(body)
        .chars()
        .take(ERROR_BODY_PREVIEW_CHARS)
        .collect();
    preview.trim().to_owned()
}

/// Decide whether a media submit HTTP status overflows, hard-stops without
/// replay (`429`, partial batch), or proceeds to adapter parsing.
pub fn decide_submit_http_status(
    status: u16,
    body: &[u8],
    provider_label: Option<&str>,
    partial_already_delivered: bool,
) -> SubmitHttpDecision {
    if let Some(kind) = overflowable_http_status_kind(status, body) {
        let preview = bounded_body_preview(body);
        let detail = match provider_label {
            Some(provider) => format!("provider '{provider}' returned HTTP {status}: {preview}"),
            None => format!("HTTP {status}: {preview}"),
        };
        if partial_already_delivered {
            return SubmitHttpDecision::Fatal {
                code: "partial_batch_failed",
                detail,
                provably_not_delivered: false,
            };
        }
        return SubmitHttpDecision::Overflow {
            status,
            kind,
            detail,
        };
    }

    if status == 429 {
        let preview = bounded_body_preview(body);
        let detail = format!("HTTP 429 without fallback/replay: {preview}");
        if partial_already_delivered {
            return SubmitHttpDecision::Fatal {
                code: "partial_batch_failed",
                detail,
                provably_not_delivered: false,
            };
        }
        return SubmitHttpDecision::Fatal {
            code: "provider_unbilled_rejection",
            detail,
            provably_not_delivered: true,
        };
    }

    SubmitHttpDecision::Proceed
}

/// Keep only finite, non-negative provider-reported costs.
pub fn sanitize_provider_cost(provider_cost: Option<f64>) -> Option<f64> {
    provider_cost.filter(|v| v.is_finite() && *v >= 0.0)
}

/// Preserve unknown actual cost on non-succeeded attempts: failed, cancelled,
/// or delivery-unknown attempts NEVER receive an estimated or fallback cost.
/// On succeeded attempts, prefer a finite non-negative provider-reported cost,
/// otherwise evaluate the fallback estimator.
pub fn settled_actual_cost(
    succeeded: bool,
    provider_cost: Option<f64>,
    fallback_estimate: impl FnOnce() -> Option<f64>,
) -> Option<f64> {
    if !succeeded {
        return None;
    }
    sanitize_provider_cost(provider_cost).or_else(|| sanitize_provider_cost(fallback_estimate()))
}

/// Format a pre-send error for a blank `generate_speech` segment (0-based `idx`).
pub fn blank_speech_segment_error(idx: usize) -> String {
    media_not_delivered_error(format!(
        "generate_speech segment {} has empty text; refusing before send",
        idx + 1
    ))
}

/// Format a pre-send error when `generate_speech` receives no usable text or segments.
pub fn speech_input_required_error() -> String {
    media_not_delivered_error("generate_speech requires non-empty 'text' or 'segments'")
}

/// Whole-batch speech input precheck.
///
/// Every request shape must carry non-empty trimmed text (including non-empty
/// `segments` where every item has non-empty `text`/`input`, or non-empty
/// scalar `text`/`prompt`/`input`) before candidate or OAuth resolution,
/// provider HTTP requests, output writes, or job creation.
pub fn precheck_speech_request(args: &Value) -> Result<(), String> {
    if let Some(arr) = args.get("segments").and_then(Value::as_array) {
        if arr.is_empty() {
            return Err(speech_input_required_error());
        }
        for (idx, item) in arr.iter().enumerate() {
            let text = item
                .get("text")
                .or_else(|| item.get("input"))
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if text.is_empty() {
                return Err(blank_speech_segment_error(idx));
            }
        }
        return Ok(());
    }
    let scalar = args
        .get("text")
        .or_else(|| args.get("prompt"))
        .or_else(|| args.get("input"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if scalar.is_empty() {
        return Err(speech_input_required_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn http_429_and_5xx_never_overflow_and_429_is_provably_unbilled() {
        assert_eq!(overflowable_http_status_kind(429, b"rate limited"), None);
        assert_eq!(overflowable_http_status_kind(500, b"internal"), None);
        assert_eq!(overflowable_http_status_kind(502, b"bad gateway"), None);
        assert_eq!(
            overflowable_http_status_kind(503, b"service unavailable"),
            None
        );
        assert_eq!(overflowable_http_status_kind(504, b"gateway timeout"), None);

        let d429 = decide_submit_http_status(429, b"too many requests", None, false);
        assert_eq!(
            d429,
            SubmitHttpDecision::Fatal {
                code: "provider_unbilled_rejection",
                detail: "HTTP 429 without fallback/replay: too many requests".to_owned(),
                provably_not_delivered: true,
            }
        );
        assert!(is_provably_not_delivered_error_code(Some(
            "provider_unbilled_rejection"
        )));
        assert_eq!(
            format_settled_failure(Some("provider_unbilled_rejection"), "429"),
            "media_provider_not_delivered: 429"
        );

        assert_eq!(
            decide_submit_http_status(503, b"upstream down", None, false),
            SubmitHttpDecision::Proceed
        );
    }

    #[test]
    fn overflowable_401_402_and_billing_403_overflow_unless_partial_delivered() {
        assert_eq!(
            overflowable_http_status_kind(401, b"expired token"),
            Some("credential_rejected")
        );
        assert_eq!(
            overflowable_http_status_kind(402, b"insufficient credits"),
            Some("payment_required")
        );
        assert_eq!(
            overflowable_http_status_kind(403, br#"{"error":"quota exceeded"}"#),
            Some("credential_deployment_forbidden")
        );
        assert_eq!(
            overflowable_http_status_kind(403, br#"{"error":"billing balance exhausted"}"#),
            Some("credential_deployment_forbidden")
        );
        // Non-billing 403s must never replay another candidate.
        assert_eq!(
            overflowable_http_status_kind(403, br#"{"error":"safety policy violation"}"#),
            None
        );
        assert_eq!(
            overflowable_http_status_kind(403, br#"{"error":"insufficient permissions"}"#),
            None
        );
        assert_eq!(
            overflowable_http_status_kind(403, br#"{"error":"rate limit exceeded"}"#),
            None
        );

        let clean = decide_submit_http_status(402, b"no credits", Some("p1"), false);
        assert!(matches!(
            clean,
            SubmitHttpDecision::Overflow {
                status: 402,
                kind: "payment_required",
                ref detail,
            } if detail == "provider 'p1' returned HTTP 402: no credits"
        ));

        let partial = decide_submit_http_status(402, b"no credits", None, true);
        assert_eq!(
            partial,
            SubmitHttpDecision::Fatal {
                code: "partial_batch_failed",
                detail: "HTTP 402: no credits".to_owned(),
                provably_not_delivered: false,
            }
        );
    }

    #[test]
    fn post_post_eof_is_fatal_delivery_unknown_while_pre_send_overflows() {
        let eof = decide_submit_transport_error(false, false, "unexpected EOF reading response");
        assert_eq!(
            eof,
            SubmitTransportDecision::Fatal {
                code: "provider_transport_failed",
                detail: "unexpected EOF reading response".to_owned(),
                provably_not_delivered: false,
            }
        );
        assert!(!is_provably_not_delivered_error_code(Some(
            "provider_transport_failed"
        )));
        assert_eq!(
            format_settled_failure(Some("provider_transport_failed"), "eof"),
            "delivery_unknown: eof"
        );

        let pre_send = decide_submit_transport_error(true, false, "connection refused");
        assert_eq!(
            pre_send,
            SubmitTransportDecision::Overflow {
                kind: "network",
                detail: "connection refused".to_owned(),
            }
        );

        let partial_pre_send = decide_submit_transport_error(true, true, "connection refused");
        assert_eq!(
            partial_pre_send,
            SubmitTransportDecision::Fatal {
                code: "partial_batch_failed",
                detail: "connection refused".to_owned(),
                provably_not_delivered: false,
            }
        );
    }

    #[test]
    fn unknown_cost_is_preserved_on_failed_or_ambiguous_attempts() {
        let mut fallback_called = false;
        let failed_cost = settled_actual_cost(false, Some(0.04), || {
            fallback_called = true;
            Some(0.02)
        });
        assert_eq!(failed_cost, None);
        assert!(
            !fallback_called,
            "failed attempts must never consult fallback cost estimators"
        );

        assert_eq!(
            settled_actual_cost(true, Some(0.05), || Some(0.02)),
            Some(0.05)
        );
        assert_eq!(
            settled_actual_cost(true, Some(f64::NAN), || Some(0.02)),
            Some(0.02)
        );
        assert_eq!(
            settled_actual_cost(true, Some(-1.0), || Some(0.03)),
            Some(0.03)
        );
        assert_eq!(settled_actual_cost(true, None, || Some(-0.5)), None);
        assert_eq!(settled_actual_cost(true, None, || None), None);
    }

    #[test]
    fn precheck_speech_request_rejects_all_blank_shapes_before_send() {
        for (label, args, expected_substr) in [
            ("empty_object", json!({}), "requires non-empty"),
            (
                "whitespace_text",
                json!({"text": "   \n\t "}),
                "requires non-empty",
            ),
            (
                "whitespace_prompt",
                json!({"prompt": ""}),
                "requires non-empty",
            ),
            (
                "empty_segments",
                json!({"segments": []}),
                "requires non-empty",
            ),
            (
                "first_segment_blank",
                json!({"segments": [{"text": "   "}, {"text": "valid"}]}),
                "segment 1 has empty text",
            ),
            (
                "later_segment_blank",
                json!({"segments": [{"text": "valid"}, {"input": "\t"}]}),
                "segment 2 has empty text",
            ),
            (
                "segment_missing_text",
                json!({"segments": [{"text": "ok"}, {"id": "s2"}]}),
                "segment 2 has empty text",
            ),
        ] {
            let err = precheck_speech_request(&args)
                .expect_err(&format!("case {label} must fail precheck"));
            assert!(
                err.starts_with(MEDIA_NOT_DELIVERED_PREFIX),
                "case {label}: expected not-delivered prefix, got {err}"
            );
            assert!(
                err.contains(expected_substr),
                "case {label}: expected {expected_substr:?} in {err:?}"
            );
        }

        assert!(precheck_speech_request(&json!({"text": "hello"})).is_ok());
        assert!(precheck_speech_request(&json!({"prompt": "narrate this"})).is_ok());
        assert!(precheck_speech_request(&json!({"input": "line one"})).is_ok());
        assert!(precheck_speech_request(&json!({
            "segments": [{"text": "first"}, {"input": "second"}]
        }))
        .is_ok());
    }

    #[test]
    fn prefix_formatters_are_idempotent() {
        assert_eq!(
            media_not_delivered_error("media_provider_not_delivered: already tagged"),
            "media_provider_not_delivered: already tagged"
        );
        assert_eq!(
            delivery_unknown_error("delivery_unknown: already tagged"),
            "delivery_unknown: already tagged"
        );
    }
}
