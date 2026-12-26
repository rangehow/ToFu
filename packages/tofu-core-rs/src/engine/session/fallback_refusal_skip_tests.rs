use super::*;
use crate::engine::types::{Message, Role, ToolCall};

fn tool_round(id: &str) -> [Message; 2] {
    [
        Message {
            retained_user_history: Vec::new(),
            images: Vec::new(),
            videos: Vec::new(),
            role: Role::Assistant,
            content: String::new(),
            tool_calls: vec![ToolCall {
                id: id.into(),
                name: "read_files".into(),
                arguments: "{}".into(),
            }],
            tool_call_id: None,
            ..Message::default()
        },
        Message::tool_result(id, "ok"),
    ]
}

/// Row "Fallback: a refusal applies to one request; the next returns to
/// the primary" with the bounded exemption of 115576397b
/// (docs/contracts/TURN_SETTLEMENT.md "Content-filter outcomes"): only
/// the single request repeating the refused payload plus the fallback's
/// tool rows stays on the fallback; every later tool round returns.
#[test]
fn only_the_first_tool_round_after_a_refusal_stays_on_the_fallback() {
    let mut state = FallbackState::new("primary", "fallback");
    let refused = vec![Message::text(Role::User, "q")];
    state.record_refused_history(&refused);
    let mut history = refused.clone();
    history.extend(tool_round("a"));
    assert!(state.take_refused_tool_loop(&history));
    history.extend(tool_round("b"));
    assert!(!state.take_refused_tool_loop(&history));
}

#[test]
fn http_429_insufficient_quota_classifies_as_quota_and_walks_fallback_chain_without_looping() {
    let bailian_err = ProviderOutcome::HttpError {
        status: 429,
        partial_text: String::new(),
        detail: r#"{"error":{"message":"Your token-plan 1-month quota has been exhausted. The quota will reset at 12-24 16:00:00 UTC.","type":"insufficient_quota","code":"insufficient_quota"}}"#.into(),
    };

    // Without any fallback, 429 insufficient_quota settles as "quota" (NOT "ratelimit",
    // so Session::turn_retry does NOT loop in AUTO_RETRY_KINDS!).
    let mut solo = FallbackState::new("deepseek-v4.1-flash-1017", "");
    solo.begin_request(false);
    assert_eq!(
        solo.on_outcome(0, &bailian_err),
        FallbackDecision::Fail {
            kind: FailureKind::ProviderError {
                kind: "quota".into()
            }
        }
    );
    assert!(auto_retry_turn("quota", 0, false, false).is_none());

    // With a multi-model failover chain, primary -> fb1 -> fb2 seamlessly without
    // burning fallback_429_max retries on exhausted fb1.
    let chain = vec!["gemini-3-flash".to_owned(), "gpt-6-luna".to_owned()];
    let mut multi =
        FallbackState::with_fallback_chain("deepseek-v4.1-flash-1017", &chain, false, None);
    assert_eq!(multi.begin_request(false), "deepseek-v4.1-flash-1017");
    match multi.on_outcome(0, &bailian_err) {
        FallbackDecision::RetryOnFallback { event, .. } => {
            assert_eq!(event.fallback_from, "deepseek-v4.1-flash-1017");
            assert_eq!(event.fallback_model, "gemini-3-flash");
            assert_eq!(event.fallback_kind, "quota");
        }
        other => panic!("expected failover to gemini-3-flash, got {other:?}"),
    }
    assert_eq!(multi.begin_request(false), "gemini-3-flash");
    match multi.on_outcome(0, &bailian_err) {
        FallbackDecision::RetryOnFallback { event, .. } => {
            assert_eq!(event.fallback_from, "gemini-3-flash");
            assert_eq!(event.fallback_model, "gpt-6-luna");
            assert_eq!(event.fallback_kind, "quota");
        }
        other => panic!("expected failover to gpt-6-luna, got {other:?}"),
    }
    assert_eq!(multi.begin_request(false), "gpt-6-luna");
    assert_eq!(
        multi.on_outcome(0, &bailian_err),
        FallbackDecision::Fail {
            kind: FailureKind::ProviderError {
                kind: "quota".into()
            }
        }
    );
}

#[test]
fn fallback_receipt_with_sources_records_provider_transitions_and_availability_notice() {
    let rows = vec![LedgerRow {
        round: 1,
        model: "deepseek-v4.1-flash".into(),
        tag: "R1".into(),
        response_authoring: true,
    }];
    let transitions = vec![FallbackTransition {
        from_model: "deepseek-v4.1-flash".into(),
        from_provider: "bailian_token_plan".into(),
        to_model: "deepseek-v4.1-flash".into(),
        to_provider: "opencode_go".into(),
        reason: "quota".into(),
    }];
    let receipt = model_fallback_receipt_with_sources(&rows, "deepseek-v4.1-flash", &transitions);
    assert_eq!(receipt["transitions"].as_array().unwrap().len(), 1);
    assert_eq!(
        receipt["transitions"][0]["fromProvider"],
        "bailian_token_plan"
    );
    assert_eq!(receipt["transitions"][0]["toProvider"], "opencode_go");
    assert_eq!(receipt["transitions"][0]["reason"], "quota");
    let notice = receipt["notice"].as_str().unwrap();
    assert!(
        notice.contains("bailian_token_plan") && notice.contains("opencode_go"),
        "{notice}"
    );
    assert!(!notice.contains("content_filter"), "{notice}");
}

#[test]
fn http_error_kind_classifies_4xx_envelopes_accurately_and_avoids_blind_bad_request_hops() {
    assert_eq!(
        http_error_kind(
            400,
            r#"{"error":{"code":"model_not_found","message":"The model does not exist"}}"#
        ),
        "not_found"
    );
    assert_eq!(
        http_error_kind(
            404,
            r#"[{"error":{"code":404,"status":"NOT_FOUND","message":"models/missing not found"}}]"#
        ),
        "not_found"
    );
    // A 400 message-only capability boundary (no symbolic code) still
    // classifies as model not_found rather than a transient/bad-request hop.
    assert_eq!(
        http_error_kind(
            400,
            r#"{"detail":"The 'gpt-6.3-astra' model is not supported when using Codex with a ChatGPT account."}"#
        ),
        "not_found"
    );
    assert_eq!(
        http_error_kind(401, r#"{"error":{"message":"unauthorized"}}"#),
        "oauth_reauth"
    );
    assert_eq!(
        http_error_kind(
            401,
            r#"{"error":{"code":"invalid_api_key","message":"Incorrect API key provided"}}"#
        ),
        "permission"
    );
    assert_eq!(
        http_error_kind(403, r#"{"error":{"message":"forbidden"}}"#),
        "permission"
    );
    assert_eq!(http_error_kind(451, "legal restriction"), "permission");
    assert_eq!(
        http_error_kind(403, r#"{"error":{"code":"Arrearage"}}"#),
        "quota"
    );
    assert_eq!(
        http_error_kind(
            400,
            r#"[{"error":{"code":400,"status":"INVALID_ARGUMENT","message":"Invalid field"}}]"#
        ),
        "bad_request"
    );
    assert_eq!(http_error_kind(422, "unprocessable"), "bad_request");
    assert_eq!(
        http_error_kind(
            429,
            r#"[{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"Quota exceeded"}}]"#
        ),
        "quota"
    );
    assert_eq!(http_error_kind(429, "rate limit"), "ratelimit");
    assert_eq!(http_error_kind(408, "timeout"), "timeout");
    assert_eq!(http_error_kind(504, "gateway timeout"), "timeout");
    assert_eq!(http_error_kind(502, "bad gateway"), "upstream_error");

    // 400 INVALID_ARGUMENT must NOT blindly hop to the fallback model.
    let mut state = FallbackState::new("primary-model", "fallback-model");
    state.begin_request(false);
    let bad = ProviderOutcome::HttpError {
        status: 400,
        partial_text: String::new(),
        detail: r#"[{"error":{"code":400,"status":"INVALID_ARGUMENT","message":"bad arg"}}]"#
            .into(),
    };
    assert_eq!(
        state.on_outcome(0, &bad),
        FallbackDecision::Fail {
            kind: FailureKind::ProviderError {
                kind: "bad_request".into()
            }
        }
    );

    // Codex 400 model_not_found classifies as "not_found" and still honors disableModelFallback.
    let mut disabled = FallbackState::with_config("primary-model", "fallback-model", true, None);
    disabled.begin_request(false);
    let mnf = ProviderOutcome::HttpError {
        status: 400,
        partial_text: String::new(),
        detail: r#"{"error":{"code":"model_not_found","message":"missing"}}"#.into(),
    };
    assert_eq!(
        disabled.on_outcome(0, &mnf),
        FallbackDecision::Fail {
            kind: FailureKind::ProviderError {
                kind: "not_found".into()
            }
        }
    );
    assert!(auto_retry_turn("bad_request", 0, false, false).is_none());
    assert!(auto_retry_turn("not_found", 0, false, false).is_none());
    assert!(auto_retry_turn("oauth_reauth", 0, false, false).is_none());
    assert!(auto_retry_turn("permission", 0, false, false).is_none());
}

#[test]
fn route_contract_incompatibility_advances_fallback_chain_without_masking_other_internal_errors() {
    let mut state = FallbackState::with_fallback_chain(
        "gemini-4-neon",
        &["qwen2.5-7b-instruct".into(), "claude-opus-4-6".into()],
        false,
        None,
    );
    // Primary hits quota -> switches to first fallback.
    state.begin_request(false);
    let quota = ProviderOutcome::HttpError {
        status: 429,
        partial_text: String::new(),
        detail: r#"{"error":{"code":"insufficient_quota"}}"#.into(),
    };
    assert!(matches!(
        state.on_outcome(0, &quota),
        FallbackDecision::RetryOnFallback { ref event, .. } if event.fallback_model == "qwen2.5-7b-instruct"
    ));

    // First fallback hits pre-flight ReasoningContractError -> advances to claude-opus-4-6.
    assert_eq!(state.begin_request(false), "qwen2.5-7b-instruct");
    let contract_err = ProviderOutcome::Internal {
        detail: "ReasoningContractError: unsupported_reasoning: destination reasoning support is not declared".into(),
    };
    match state.on_outcome(0, &contract_err) {
        FallbackDecision::RetryOnFallback {
            event,
            discard_partial,
            ..
        } => {
            assert_eq!(event.fallback_from, "qwen2.5-7b-instruct");
            assert_eq!(event.fallback_model, "claude-opus-4-6");
            assert_eq!(event.fallback_kind, "route_incompatible");
            assert!(discard_partial);
        }
        other => panic!("expected failover to claude-opus-4-6, got {other:?}"),
    }

    // Unrelated internal error (e.g. replay metadata refusal) must still fail immediately.
    let mut bug_state = FallbackState::new("primary-m", "fallback-m");
    bug_state.begin_request(false);
    let replay_err = ProviderOutcome::Internal {
        detail: "unsupported engine replay metadata: finish_reason=weird".into(),
    };
    assert_eq!(
        bug_state.on_outcome(0, &replay_err),
        FallbackDecision::Fail {
            kind: FailureKind::ProviderError {
                kind: "internal".into()
            }
        }
    );
}

#[test]
fn sensitive_word_5xx_sets_active_kind_and_content_filter_routes_through_pick_next() {
    let mut state = FallbackState::with_fallback_chain(
        "primary-m",
        &["unhealthy-fb".into(), "healthy-fb".into()],
        false,
        None,
    );
    // 1. ContentFilter routes through `pick_next` (skipping index 0) instead of hardcoding [0].
    let dec = state.on_outcome_with_selector(
        0,
        &ProviderOutcome::ContentFilter {
            detail: "blocked".into(),
            partial_text: String::new(),
        },
        |remaining, _cur, kind| {
            assert_eq!(kind, CONTENT_FILTER_KIND);
            remaining.iter().position(|m| m == "healthy-fb")
        },
    );
    match dec {
        FallbackDecision::RetryOnFallback { event, .. } => {
            assert_eq!(event.fallback_model, "healthy-fb");
        }
        other => panic!("expected RetryOnFallback to healthy-fb, got {other:?}"),
    }

    // 2. Sensitive-word 5xx sets `active_kind == Some("content_filter")` so the next
    //    non-refused round probes the primary instead of staying stuck on fallback.
    let mut sw =
        FallbackState::with_fallback_chain("primary-m", &["healthy-fb".into()], false, None);
    sw.begin_request(false);
    let sw_dec = sw.on_outcome(
        0,
        &ProviderOutcome::HttpError {
            status: 500,
            detail: "user sensitive words detected: policy".into(),
            partial_text: String::new(),
        },
    );
    assert!(matches!(sw_dec, FallbackDecision::RetryOnFallback { .. }));
    assert_eq!(sw.active_kind.as_deref(), Some(CONTENT_FILTER_KIND));
    assert_eq!(sw.model_for_request(false), "primary-m");
}

#[test]
fn auto_retry_turn_with_limit_honors_caller_max_above_3() {
    assert!(auto_retry_turn_with_limit("ratelimit", 3, 5, false, false).is_some());
    assert!(auto_retry_turn_with_limit("ratelimit", 4, 5, false, false).is_some());
    assert!(auto_retry_turn_with_limit("ratelimit", 5, 5, false, false).is_none());
}
