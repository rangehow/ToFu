//! Single authoritative `delivery_unknown` classification and non-replay fence.
//!
//! When an outbound provider HTTP request body was already delivered (or its
//! delivery state cannot be disproven after request bytes were flushed) and no
//! response head arrived, the upstream may have already processed and billed
//! the request. Every engine retry, cross-model failover, transport retry,
//! whole-turn auto-retry, and attended checkpoint-resume boundary MUST route
//! through this module so `delivery_unknown` outcomes can never be replayed
//! or misclassified as provably unbilled rejections.

use crate::engine::types::ProviderOutcome;

/// Structured prefix carried in [`ProviderOutcome::Dropped::detail`] when the
/// request was already delivered (or its response stream had begun) but the
/// provider outcome is unknown.
pub const DELIVERY_UNKNOWN_PREFIX: &str = "provider_delivery_unknown";

/// Canonical terminal error `kind` recorded on settled Turns when delivery is
/// unknown.
pub const DELIVERY_UNKNOWN_ERROR_KIND: &str = "delivery_unknown";

/// Canonical human-readable sentinel embedded inside wrapped delivery-unknown
/// outcome details so every layer surfaces identical semantics.
pub const DELIVERY_UNKNOWN_MESSAGE: &str =
    "Provider request delivery is unknown. Automatic replay stopped.";

/// Transport-level delivery classification for an interrupted HTTP request
/// before response headers arrive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryHeadClassification {
    /// Provably unprocessed by the peer (e.g., RFC 9113 remote GOAWAY or
    /// `RST_STREAM(REFUSED_STREAM)`, or stream closed before request body
    /// completed). Safe to evict and replay on a fresh connection.
    NotDelivered,
    /// Full request body was flushed/completed, yet no response head arrived.
    /// Upstream execution/billing state is unknown; automatic replay is
    /// forbidden.
    DeliveryUnknown,
}

/// Classify an HTTP/2 response-head failure according to RFC 9113 §6.8 / §8.1.4.
pub const fn classify_h2_response_head_failure(
    provably_unprocessed: bool,
    body_complete: bool,
) -> DeliveryHeadClassification {
    if provably_unprocessed || !body_complete {
        DeliveryHeadClassification::NotDelivered
    } else {
        DeliveryHeadClassification::DeliveryUnknown
    }
}

/// Whether a [`ProviderOutcome::Dropped`] detail carries the structured
/// delivery-unknown marker ([`DELIVERY_UNKNOWN_PREFIX`]).
pub fn is_delivery_unknown_detail(detail: &str) -> bool {
    detail.trim_start().starts_with(DELIVERY_UNKNOWN_PREFIX)
}

/// Wrap a delivery-unknown detail with the structured non-replayable marker and
/// canonical message (idempotent when already wrapped).
pub fn delivery_unknown_outcome_detail(detail: impl Into<String>) -> String {
    let detail = detail.into();
    let detail = detail.trim();
    if is_delivery_unknown_detail(detail) {
        return detail.to_owned();
    }
    format!("{DELIVERY_UNKNOWN_PREFIX}: {DELIVERY_UNKNOWN_MESSAGE} {detail}")
}

/// Construct a canonical non-replayable [`ProviderOutcome::Dropped`] for a
/// delivery-unknown transport failure.
pub fn dropped_outcome_delivery_unknown(
    partial_text: String,
    detail: impl Into<String>,
) -> ProviderOutcome {
    ProviderOutcome::Dropped {
        partial_text,
        detail: delivery_unknown_outcome_detail(detail),
    }
}

/// Whether `kind` names the canonical `delivery_unknown` error class.
pub fn is_delivery_unknown_error_kind(kind: &str) -> bool {
    kind.trim()
        .eq_ignore_ascii_case(DELIVERY_UNKNOWN_ERROR_KIND)
}

/// Whether a [`ProviderOutcome`] represents a non-replayable delivery-unknown
/// outcome.
pub fn is_delivery_unknown_outcome(outcome: &ProviderOutcome) -> bool {
    matches!(
        outcome,
        ProviderOutcome::Dropped { detail, .. } if is_delivery_unknown_detail(detail)
    )
}

/// Whether a [`ProviderOutcome::Dropped`] may safely be replayed or failed over
/// to another model/endpoint: requires zero partial output AND NOT delivery-unknown.
pub fn allows_dropped_replay(partial_text: &str, detail: &str) -> bool {
    partial_text.is_empty() && !is_delivery_unknown_detail(detail)
}

/// Single authoritative predicate for pre-first-token stream-abort retries
/// inside `ResilientStreamingProvider`: non-metered, response-retryable, zero
/// emitted output, not degenerate repetition, not delivery-unknown, and an
/// explicit `StreamAborted` transport failure (post-HTTP-200 headers).
#[allow(clippy::too_many_arguments)]
pub fn allows_pre_token_stream_abort_retry(
    is_metered: bool,
    allows_response_retry: bool,
    emitted_any: bool,
    partial_text: &str,
    detail: &str,
    degenerate_repetition_prefix: &str,
    is_stream_aborted: bool,
) -> bool {
    !is_metered
        && allows_response_retry
        && !emitted_any
        && allows_dropped_replay(partial_text, detail)
        && !detail.starts_with(degenerate_repetition_prefix)
        && is_stream_aborted
}

/// Whether a persisted terminal error `(kind, detail)` indicates delivery
/// ambiguity (either by kind, structured wire prefix, or unstructured marker).
pub fn is_delivery_unknown_error_record(kind: &str, detail: &str) -> bool {
    if is_delivery_unknown_error_kind(kind) || is_delivery_unknown_detail(detail) {
        return true;
    }
    let lower = detail.to_ascii_lowercase();
    lower.contains("delivery_unknown") || lower.contains("deliveryunknown")
}

/// Whether a terminal error `(kind, detail)` on an unproduced trailing round
/// proves the provider rejected the request before billing (safe for attended
/// checkpoint usage accounting to treat the trailing round as unbilled).
///
/// Any `delivery_unknown` error (by kind or detail) and any mid-stream/ambiguous
/// failure (`premature_close`, `timeout`, `abnormal_stop`, etc.) returns `false`.
pub fn is_provably_unbilled_terminal_error(kind: &str, detail: &str) -> bool {
    if !matches!(
        kind,
        "ratelimit"
            | "quota"
            | "permission"
            | "oauth_reauth"
            | "not_found"
            | "bad_request"
            | "context_limit"
            | "network"
            | "upstream_error"
    ) {
        return false;
    }
    !is_delivery_unknown_error_record(kind, detail)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detail_wrapping_is_structured_idempotent_and_distinct_from_not_delivered() {
        let wrapped = delivery_unknown_outcome_detail("h2 response head failed: unexpected EOF");
        assert!(is_delivery_unknown_detail(&wrapped));
        assert!(wrapped.starts_with(DELIVERY_UNKNOWN_PREFIX));
        assert!(wrapped.contains(DELIVERY_UNKNOWN_MESSAGE));
        assert_eq!(delivery_unknown_outcome_detail(&wrapped), wrapped);
        assert!(is_delivery_unknown_detail(&format!("   {wrapped}")));

        for not_unknown in [
            "",
            "connect failed: connection refused",
            "premature_close",
            "degenerate_stream_repetition: loop",
            "h2 body read aborted after headers",
        ] {
            assert!(!is_delivery_unknown_detail(not_unknown), "{not_unknown}");
        }
    }

    #[test]
    fn outcome_and_dropped_replay_predicates_block_delivery_unknown_and_partial_text() {
        let du = dropped_outcome_delivery_unknown(String::new(), "response head lost");
        assert!(is_delivery_unknown_outcome(&du));
        match &du {
            ProviderOutcome::Dropped {
                partial_text,
                detail,
            } => {
                assert!(!allows_dropped_replay(partial_text, detail));
            }
            other => panic!("expected Dropped, got {other:?}"),
        }

        assert!(allows_dropped_replay(
            "",
            "connect failed: connection refused"
        ));
        assert!(!allows_dropped_replay(
            "partial visible text",
            "connect failed: connection refused"
        ));
        assert!(!is_delivery_unknown_outcome(&ProviderOutcome::Dropped {
            partial_text: String::new(),
            detail: "premature_close".into(),
        }));
        assert!(!is_delivery_unknown_outcome(&ProviderOutcome::HttpError {
            status: 503,
            detail: "service unavailable".into(),
            partial_text: String::new(),
        }));
    }

    #[test]
    fn pre_token_stream_abort_retry_blocks_delivery_unknown_and_metered_and_emitted() {
        let deg = "degenerate_stream_repetition";
        // Eligible: non-metered, retryable, zero output, StreamAborted, clean detail.
        assert!(allows_pre_token_stream_abort_retry(
            false,
            true,
            false,
            "",
            "h2 stream reset",
            deg,
            true
        ));
        // Blocked by delivery_unknown detail.
        let du_detail = delivery_unknown_outcome_detail("head lost");
        assert!(!allows_pre_token_stream_abort_retry(
            false, true, false, "", &du_detail, deg, true
        ));
        // Blocked by metered protocol, disabled response retry, emitted tokens,
        // partial text, degenerate repetition, or non-StreamAborted failure.
        assert!(!allows_pre_token_stream_abort_retry(
            true, true, false, "", "h2 reset", deg, true
        ));
        assert!(!allows_pre_token_stream_abort_retry(
            false, false, false, "", "h2 reset", deg, true
        ));
        assert!(!allows_pre_token_stream_abort_retry(
            false, true, true, "", "h2 reset", deg, true
        ));
        assert!(!allows_pre_token_stream_abort_retry(
            false, true, false, "hi", "h2 reset", deg, true
        ));
        assert!(!allows_pre_token_stream_abort_retry(
            false,
            true,
            false,
            "",
            "degenerate_stream_repetition: loop",
            deg,
            true
        ));
        assert!(!allows_pre_token_stream_abort_retry(
            false, true, false, "", "h2 reset", deg, false
        ));
    }

    #[test]
    fn h2_response_head_classification_matches_rfc9113() {
        assert_eq!(
            classify_h2_response_head_failure(true, true),
            DeliveryHeadClassification::NotDelivered
        );
        assert_eq!(
            classify_h2_response_head_failure(true, false),
            DeliveryHeadClassification::NotDelivered
        );
        assert_eq!(
            classify_h2_response_head_failure(false, false),
            DeliveryHeadClassification::NotDelivered
        );
        assert_eq!(
            classify_h2_response_head_failure(false, true),
            DeliveryHeadClassification::DeliveryUnknown
        );
    }

    #[test]
    fn error_record_and_unbilled_terminal_error_fence_rejects_all_delivery_unknown_spellings() {
        for (kind, detail) in [
            ("delivery_unknown", "any detail"),
            ("DELIVERY_UNKNOWN", ""),
            ("network", "provider_delivery_unknown: response head lost"),
            ("network", "delivery_unknown: request body sent"),
            ("upstream_error", "DeliveryUnknown after upload"),
            ("premature_close", "eof"),
            ("timeout", "read timed out"),
            ("abnormal_stop", "dropped"),
        ] {
            assert!(
                !is_provably_unbilled_terminal_error(kind, detail),
                "({kind}, {detail}) must NOT be classified as provably unbilled"
            );
        }

        assert!(is_delivery_unknown_error_record("delivery_unknown", ""));
        assert!(is_delivery_unknown_error_record(
            "network",
            "provider_delivery_unknown: head lost"
        ));
        assert!(is_delivery_unknown_error_record(
            "network",
            "delivery_unknown: body flushed"
        ));
        assert!(is_delivery_unknown_error_record(
            "upstream_error",
            "DeliveryUnknown"
        ));
        assert!(!is_delivery_unknown_error_record(
            "ratelimit",
            "HTTP 429 Too Many Requests"
        ));

        for (kind, detail) in [
            ("ratelimit", "HTTP 429"),
            ("quota", "quota exhausted"),
            ("permission", "HTTP 403"),
            ("oauth_reauth", "refresh token expired"),
            ("not_found", "model not found"),
            ("bad_request", "invalid parameter"),
            ("context_limit", "context window exceeded"),
            ("network", "connect failed: connection refused"),
            ("upstream_error", "HTTP 502 bad gateway"),
        ] {
            assert!(
                is_provably_unbilled_terminal_error(kind, detail),
                "({kind}, {detail}) should be provably unbilled"
            );
        }
    }
}
