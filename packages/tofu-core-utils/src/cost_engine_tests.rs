use super::*;

#[test]
fn py_round_and_py_fsum_match_ieee_ties_to_even_and_shewchuk_precision() {
    assert_eq!(py_round(2.5, 0), 2.0);
    assert_eq!(py_round(3.5, 0), 4.0);
    assert_eq!(py_round(0.125, 2), 0.12);
    assert_eq!(py_round(0.135, 2), 0.14);
    assert!(!py_round(-0.0001, 2).is_sign_negative());

    // Catastrophic cancellation that naive f64 summation loses
    assert_eq!(py_fsum(&[1e16, 1.0, -1e16]), 1.0);
    assert_eq!(py_fsum(&[0.1; 10]), 1.0);
    assert!(py_fsum(&[1.0, f64::NAN]).is_nan());
    assert_eq!(py_fsum(&[1.0, f64::INFINITY]), f64::INFINITY);
}

#[test]
fn usage_accumulation_normalization_and_cache_convention_across_providers() {
    // Accumulation merges nested details and ignores private/negative/non-numeric fields
    let merged = merge_usage_totals(
        &json!({
            "prompt_tokens": 100,
            "completion_tokens": 20,
            "prompt_tokens_details": {"cached_tokens": 40},
        }),
        &json!({
            "prompt_tokens": 50,
            "completion_tokens": 10,
            "_private": 999,
            "bad_neg": -5,
            "prompt_tokens_details": {"cached_tokens": 30},
        }),
    );
    assert_eq!(merged["prompt_tokens"], 150);
    assert_eq!(merged["completion_tokens"], 30);
    assert_eq!(merged["prompt_tokens_details"]["cached_tokens"], 70);
    assert!(!merged.contains_key("_private"));
    assert!(!merged.contains_key("bad_neg"));

    // OpenAI nested prompt_tokens_details & completion_tokens_details
    let openai = json!({
        "prompt_tokens": 1000,
        "completion_tokens": 200,
        "prompt_tokens_details": {"cached_tokens": 600},
        "completion_tokens_details": {"reasoning_tokens": 80},
    });
    let norm_oai = normalize_usage(&openai);
    assert_eq!(norm_oai["input"], 1000);
    assert_eq!(norm_oai["output"], 200);
    assert_eq!(norm_oai["cache_read"], 600);
    assert_eq!(norm_oai["thinking"], 80);
    assert_eq!(usage_cache_convention(&openai), "openai");
    assert_eq!(split_input_tokens(&openai), (400, 1000));
    assert_eq!(observed_cache_read(&openai), Some(600));

    let canon = canonicalize_usage_cache_keys(&openai);
    assert_eq!(canon["cache_read_tokens"], 600);

    // Anthropic residual convention (input_tokens excludes cache read/write)
    let anthropic = json!({
        "input_tokens": 300,
        "output_tokens": 120,
        "cache_creation_input_tokens": 500,
        "cache_read_input_tokens": 2000,
    });
    assert_eq!(usage_cache_convention(&anthropic), "anthropic");
    assert_eq!(split_input_tokens(&anthropic), (300, 2800));
    assert_eq!(observed_cache_read(&anthropic), Some(2000));

    // OpenAI-keyed payload with impossible cache > prompt_tokens triggers anthropic residual convention
    let impossible_cache = json!({
        "prompt_tokens": 100,
        "completion_tokens": 50,
        "cache_read_tokens": 500,
    });
    assert_eq!(usage_cache_convention(&impossible_cache), "anthropic");
    assert_eq!(split_input_tokens(&impossible_cache), (100, 600));

    // Gemini alias (`cached_content_token_count`)
    let gemini = json!({
        "prompt_tokens": 800,
        "completion_tokens": 100,
        "cached_content_token_count": 300,
    });
    assert_eq!(normalize_usage(&gemini)["cache_read"], 300);

    // Synthesize chooses OpenAI vs Anthropic keys based on whether caches exceed input
    let syn_oai = synthesize_usage(1000, 100, 400, 200, 50);
    assert_eq!(syn_oai["prompt_tokens"], 1000);
    assert_eq!(syn_oai["cache_read_tokens"], 400);
    let syn_anth = synthesize_usage(100, 50, 400, 200, 10);
    assert_eq!(syn_anth["input_tokens"], 100);
    assert_eq!(syn_anth["cache_read_input_tokens"], 400);
}

#[test]
fn responses_evidence_observed_totals_and_counter_validation() {
    // Null response -> unavailable
    let unavail = responses_input_usage_evidence(&Value::Null);
    assert_eq!(unavail["status"]["input_tokens"], "unavailable");

    // Valid Responses payload
    let resp = json!({
        "usage": {
            "input_tokens": 1000,
            "input_tokens_details": {"cached_tokens": 700, "cache_write_tokens": 100},
        }
    });
    let ev = responses_input_usage_evidence(&resp);
    assert_eq!(ev["input_tokens"], 1000);
    assert_eq!(ev["cache_read"], 700);
    assert_eq!(ev["status"]["cache_read"], "observed");

    // Cached tokens > total -> invalid
    let bad_resp = json!({
        "usage": {
            "input_tokens": 100,
            "input_tokens_details": {"cached_tokens": 500},
        }
    });
    let bad_ev = responses_input_usage_evidence(&bad_resp);
    assert_eq!(bad_ev["cache_read"], Value::Null);
    assert_eq!(bad_ev["status"]["cache_read"], "invalid");

    // Missing input_tokens makes nested cached_tokens unverified
    let unverified = responses_input_usage_evidence(&json!({
        "usage": {"input_tokens_details": {"cached_tokens": 50}}
    }));
    assert_eq!(unverified["status"]["cache_read"], "unverified");

    // reported_responses_input_usage & observed_cache_read on Responses usage
    let usage_with_ev = json!({
        "_dispatch": {"protocol": "responses"},
        RESPONSES_INPUT_USAGE_KEY: Value::Object(ev),
    });
    assert!(is_responses_usage(&usage_with_ev));
    assert_eq!(observed_cache_read(&usage_with_ev), Some(700));

    // observed_usage_totals completeness rules
    assert_eq!(
        observed_usage_totals(
            &json!({"prompt_tokens": 500, "completion_tokens": 100}),
            false
        ),
        (600, true)
    );
    // Negative / invalid cache fails when require_valid_cache=true or anthropic convention
    assert_eq!(
        observed_usage_totals(
            &json!({"prompt_tokens": 500, "completion_tokens": 100, "cache_read_tokens": -1}),
            true,
        ),
        (600, false)
    );
    assert_eq!(
        observed_usage_totals(
            &json!({"input_tokens": 0, "output_tokens": 50, "cache_read_input_tokens": 400}),
            false,
        ),
        (450, false)
    );

    // validate_reported_usage_counters accepts valid counters and rejects bad shapes
    validate_reported_usage_counters(&json!({
        "prompt_tokens": 100,
        "completion_tokens": 20,
        "total_tokens": 120,
        "prompt_tokens_details": {"cached_tokens": 50},
    }))
    .unwrap();

    let err = validate_reported_usage_counters(&json!("not-object")).unwrap_err();
    assert_eq!(err.error_type, "ValueError");
    assert!(err.message.contains("must be an object"));

    let err = validate_reported_usage_counters(&json!({"prompt_tokens": 10})).unwrap_err();
    assert!(err.message.contains("missing output tokens"));

    let err = validate_reported_usage_counters(&json!({
        "prompt_tokens": -5,
        "completion_tokens": 10
    }))
    .unwrap_err();
    assert!(err
        .message
        .contains("prompt_tokens must be a non-negative integer"));

    let err = validate_reported_usage_counters(&json!({
        "prompt_tokens": 10,
        "completion_tokens": 5,
        "prompt_tokens_details": "bad"
    }))
    .unwrap_err();
    assert!(err
        .message
        .contains("prompt_tokens_details must be an object"));

    // billable_usage_evidence strips non-billing metadata
    let billable = billable_usage_evidence(&json!({
        "prompt_tokens": 100,
        "completion_tokens": 20,
        "prompt_tokens_details": {"cached_tokens": 40, "audio_tokens": 10},
        "_dispatch": {"model": "gpt-4o"},
    }));
    assert_eq!(billable["prompt_tokens"], 100);
    assert_eq!(
        billable["prompt_tokens_details"],
        json!({"cached_tokens": 40})
    );
    assert!(!billable.contains_key("_dispatch"));
}

#[test]
fn compute_cost_bills_usd_cny_1h_ephemeral_cache_thinking_fallback_and_savings() {
    let pricing_data = json!({
        "usdToCny": 7.0,
        "inputPrice": 2.0,
        "outputPrice": 8.0,
        "cacheWriteMul": 1.25,
        "cacheReadMul": 0.10,
    })
    .as_object()
    .unwrap()
    .clone();

    // Empty usage returns None
    assert_eq!(
        compute_cost(
            &json!({}),
            "claude-sonnet-4",
            None,
            None,
            &pricing_data,
            true,
            false
        ),
        None
    );

    // Claude model with 5m + 1h ephemeral cache writes (1h gets 2.0x official schedule)
    let resolved = json!({
        "input": 3.0,
        "output": 15.0,
        "cacheWriteMul": 1.25,
        "cacheReadMul": 0.10,
        "currency": "USD",
        "_pricingSource": "catalog",
        "peakMul": 1.5,
        "selectedTier": {"id": "base", "maxPromptTokens": 200000},
    })
    .as_object()
    .unwrap()
    .clone();
    let usage = json!({
        "input_tokens": 1_000_000,
        "output_tokens": 0,
        "reasoning_tokens": 200_000,
        "cache_creation_input_tokens": 1_000_000,
        "cache_read_input_tokens": 2_000_000,
        "cache_creation": {"ephemeral_1h_input_tokens": 400_000},
    });
    let cost = compute_cost(
        &usage,
        "claude-sonnet-4",
        Some("anthropic"),
        Some(&resolved),
        &pricing_data,
        true,
        false,
    )
    .expect("cost should compute");

    // input: 1M * $3 = $3
    // cache_write: 0.6M * $3 * 1.25 ($2.25) + 0.4M * $3 * 2.0 ($2.40) = $4.65
    // cache_read: 2M * $3 * 0.10 = $0.60
    // output (thinking fallback since output==0): 0.2M * $15 = $3.00
    // total USD = $11.25, total CNY (@7.0) = 78.75
    assert_eq!(cost["outputTokens"], 200_000);
    assert_eq!(cost["totalInputTokens"], 4_000_000);
    assert_eq!(cost["cacheWrite1hTokens"], 400_000);
    assert_eq!(cost["costUsd"], 11.25);
    assert_eq!(cost["costCny"], 78.75);
    assert_eq!(cost["pricingSource"], "catalog");
    assert_eq!(cost["peakMultiplier"], 1.5);
    assert_eq!(cost["pricingSnapshot"]["tierId"], "base");
    assert_eq!(cost["pricingSnapshot"]["rates"]["cacheWrite1hMul"], 2.0);
    // No-cache input = 4M * $3 = $12.00; actual input+cache = $8.25 -> savings = $3.75
    assert_eq!(cost["cacheSavingsUsd"], 3.75);
    assert_eq!(cost["cacheSavingsCny"], 26.25);

    // CNY-denominated pricing converts back to USD by dividing by rate
    let cny_price = json!({
        "input": 7.0,
        "output": 14.0,
        "currency": "CNY",
    })
    .as_object()
    .unwrap()
    .clone();
    let cny_cost = compute_cost(
        &json!({"prompt_tokens": 1_000_000, "completion_tokens": 500_000}),
        "qwen-max",
        Some("dashscope"),
        Some(&cny_price),
        &pricing_data,
        false,
        true,
    )
    .unwrap();
    assert_eq!(cny_cost["costCny"], 14.0);
    assert_eq!(cny_cost["costUsd"], 2.0);
}

#[test]
fn receipt_evidence_conflict_detection_and_fold_stored_quotes() {
    assert_eq!(
        receipt_identity(&json!({"usageReceiptId": "rcpt-1"})),
        Some(json!(["receipt", "rcpt-1"]))
    );
    assert_eq!(
        receipt_identity(&json!({"taskId": "task-9", "sourceRound": 2})),
        Some(json!(["native", "task-9", 2]))
    );
    assert_eq!(
        receipt_identity(&json!({"taskId": "task-9", "round": 0})),
        None
    );
    assert_eq!(receipt_identity(&json!({})), None);

    let complete_quote = json!({
        "inputCostUsd": 0.01,
        "outputCostUsd": 0.02,
        "cacheWriteCostUsd": 0.0,
        "cacheReadCostUsd": 0.005,
        "inputCostCny": 0.07,
        "outputCostCny": 0.14,
        "cacheWriteCostCny": 0.0,
        "cacheReadCostCny": 0.035,
        "pricingSource": "catalog",
        "inputTokens": 1000,
        "outputTokens": 500,
        "totalInputTokens": 1500,
        "cacheReadTokens": 500,
        "cacheWriteTokens": 0,
        "pricingSnapshot": {"model": "gpt-4o", "provider": "openai"},
    });
    assert!(has_complete_price(&complete_quote));
    assert!((component_amount(&complete_quote).unwrap() - 0.245).abs() < 1e-12);
    let err = component_amount(&json!({"inputCostCny": 1.0})).unwrap_err();
    assert_eq!(err.error_type, "KeyError");
    assert!(err.message.contains("missing or invalid component"));
    let err = component_amount(&json!("not-object")).unwrap_err();
    assert_eq!(err.error_type, "TypeError");
    assert!(err.message.contains("quote must be a dict"));

    let rounds = json!([
        {
            "usageReceiptId": "r-1",
            "model": "gpt-4o",
            "provider_id": "openai",
            "usage": {"prompt_tokens": 1500, "completion_tokens": 500, "cache_read_tokens": 500},
            "cost": complete_quote,
        },
        {
            "usageReceiptId": "r-2",
            "model": "gpt-4o",
            "provider_id": "openai",
            "usage": {"prompt_tokens": 1500, "completion_tokens": 500, "cache_read_tokens": 500},
            "cost": complete_quote,
        },
    ]);
    assert!(has_receipt_evidence(&rounds));

    // Taking an unobserved receipt returns KeyError
    let err = evidence_take(&json!({"records": {}, "seen": []}), &rounds, false).unwrap_err();
    assert_eq!(err.error_type, "KeyError");
    assert!(err.message.contains("unobserved receipt identity"));

    // Observe then fold across two clean receipt rounds
    let folded = fold_stored_quotes(&rounds, &json!({}), "gpt-4o", Some("openai")).unwrap();
    assert_eq!(folded["totalInputTokens"], 3000);
    assert_eq!(folded["outputTokens"], 1000);
    assert_eq!(folded["cacheReadTokens"], 1000);
    assert_eq!(folded["pricingSnapshot"]["kind"], "apiRoundAggregate");
    assert_eq!(folded["pricingSnapshot"]["rounds"], 2);
    assert_eq!(folded["pricingSnapshot"]["models"], json!(["gpt-4o"]));
    assert_eq!(folded["pricingSnapshot"]["providers"], json!(["openai"]));
    assert!(folded["pricingSnapshot"].get("partial").is_none());

    // Conflicting observations for the same receipt mark partial=true
    let conflicting = json!([
        {
            "usageReceiptId": "r-dup",
            "usage": {"prompt_tokens": 100, "completion_tokens": 20},
            "cost": complete_quote,
        },
        {
            "usageReceiptId": "r-dup",
            "usage": {"prompt_tokens": 999, "completion_tokens": 20},
            "cost": complete_quote,
        },
    ]);
    let st = Value::Object(evidence_observe(
        &json!({"records": {}, "seen": []}),
        &conflicting,
    ));
    let taken = evidence_take(&st, &conflicting, false).unwrap();
    assert_eq!(taken["partial"], true);
    assert_eq!(taken["allocated"].as_array().unwrap().len(), 1);
}

#[test]
fn usage_field_presence_distinguishes_missing_and_null_from_reported_zero() {
    // Absent keys and explicit null are unreported; a reported zero is reported.
    let missing = usage_field_presence(&json!({}));
    assert_eq!(missing, UsageFieldPresence::default());
    assert!(!missing.input && !missing.output && !missing.cache_read && !missing.cache_write);

    let nulls = usage_field_presence(&json!({
        "prompt_tokens": null,
        "completion_tokens": null,
        "cache_read_tokens": null,
        "cache_write_tokens": null,
        "prompt_tokens_details": { "cached_tokens": null, "cache_write_tokens": null },
        "input_tokens_details": { "cached_tokens": null, "cache_creation_input_tokens": null }
    }));
    assert_eq!(nulls, UsageFieldPresence::default());

    let zeros = usage_field_presence(&json!({
        "prompt_tokens": 0,
        "completion_tokens": 0,
        "cache_read_tokens": 0,
        "cache_write_tokens": 0
    }));
    assert_eq!(
        zeros,
        UsageFieldPresence {
            input: true,
            output: true,
            cache_read: true,
            cache_write: true,
        }
    );

    // Every shared flat alias and nested detail path reports presence the same way.
    for alias in [
        "prompt_tokens",
        "input_tokens",
        "inputTokens",
        "promptTokenCount",
    ] {
        let presence = usage_field_presence(&json!({ alias: 0 }));
        assert!(presence.input, "input alias {alias} must be reported");
        let presence = usage_field_presence(&json!({ alias: null }));
        assert!(
            !presence.input,
            "null input alias {alias} must stay unreported"
        );
    }
    for alias in [
        "completion_tokens",
        "output_tokens",
        "outputTokens",
        "candidatesTokenCount",
    ] {
        let presence = usage_field_presence(&json!({ alias: 0 }));
        assert!(presence.output, "output alias {alias} must be reported");
        let presence = usage_field_presence(&json!({ alias: null }));
        assert!(
            !presence.output,
            "null output alias {alias} must stay unreported"
        );
    }
    for alias in [
        "cache_read_tokens",
        "cache_read_input_tokens",
        "cached_tokens",
        "effectiveCachedTokens",
        "prompt_cache_hit_tokens",
        "cached_content_token_count",
        "cachedContentTokenCount",
        "cacheReadTokens",
    ] {
        let presence = usage_field_presence(&json!({ alias: 0 }));
        assert!(
            presence.cache_read,
            "cache_read alias {alias} must be reported"
        );
        let presence = usage_field_presence(&json!({ alias: null }));
        assert!(
            !presence.cache_read,
            "null cache_read alias {alias} must stay unreported"
        );
    }
    for alias in [
        "cache_write_tokens",
        "cache_creation_input_tokens",
        "cacheWriteTokens",
    ] {
        let presence = usage_field_presence(&json!({ alias: 0 }));
        assert!(
            presence.cache_write,
            "cache_write alias {alias} must be reported"
        );
        let presence = usage_field_presence(&json!({ alias: null }));
        assert!(
            !presence.cache_write,
            "null cache_write alias {alias} must stay unreported"
        );
    }
    for parent in ["prompt_tokens_details", "input_tokens_details"] {
        let reported = usage_field_presence(&json!({ parent: { "cached_tokens": 0 } }));
        assert!(
            reported.cache_read,
            "nested {parent}.cached_tokens=0 must be reported"
        );
        let nulled = usage_field_presence(&json!({ parent: { "cached_tokens": null } }));
        assert!(
            !nulled.cache_read,
            "nested {parent}.cached_tokens=null must stay unreported"
        );
        for child in ["cache_write_tokens", "cache_creation_input_tokens"] {
            let reported = usage_field_presence(&json!({ parent: { child: 0 } }));
            assert!(
                reported.cache_write,
                "nested {parent}.{child}=0 must be reported"
            );
            let nulled = usage_field_presence(&json!({ parent: { child: null } }));
            assert!(
                !nulled.cache_write,
                "nested {parent}.{child}=null must stay unreported"
            );
        }
    }
    // Non-object usage reports nothing.
    assert_eq!(
        usage_field_presence(&Value::Null),
        UsageFieldPresence::default()
    );
    assert_eq!(
        usage_field_presence(&json!([1, 2])),
        UsageFieldPresence::default()
    );
}

#[test]
fn usage_field_presence_names_match_normalized_metric_semantics() {
    // The canonical metric names (input/output/cache_read/cache_write) are shared by
    // normalize_usage and UsageFieldPresence; total_tokens is derived separately from
    // split_input_tokens (total input) + output and never adds cache twice.
    let norm = normalize_usage(&json!({
        "prompt_tokens": 1000,
        "completion_tokens": 50,
        "cache_write_tokens": 100,
        "prompt_tokens_details": { "cached_tokens": 600 }
    }));
    for key in ["input", "output", "cache_read", "cache_write"] {
        assert!(norm.contains_key(key), "normalize_usage must expose {key}");
    }
    assert_eq!(norm["input"], 1000);
    assert_eq!(norm["output"], 50);
    assert_eq!(norm["cache_read"], 600);
    assert_eq!(norm["cache_write"], 100);
    let (uncached, total_input) = split_input_tokens(&json!({
        "prompt_tokens": 1000,
        "completion_tokens": 50,
        "cache_write_tokens": 100,
        "prompt_tokens_details": { "cached_tokens": 600 }
    }));
    assert_eq!(uncached, 300);
    assert_eq!(total_input, 1000);
    assert_eq!(total_input + 50, 1050);
}

#[test]
fn compute_cost_preserves_zero_cache_multipliers_and_clamps_negative_tokens() {
    let usage = json!({
        "input_tokens": -500,
        "output_tokens": 100_000,
        "cache_read_input_tokens": 500_000,
        "cache_creation_input_tokens": 200_000,
    });
    let resolved: Map<String, Value> = serde_json::from_value(json!({
        "input": 10.0,
        "output": 20.0,
        "currency": "USD",
        "cacheWriteMul": 0.0,
        "cacheReadMul": 0.0,
        "source": "model_table",
    }))
    .unwrap();
    let pdata: Map<String, Value> = serde_json::from_value(json!({
        "usdToCny": 7.25,
    }))
    .unwrap();
    let cost = compute_cost(
        &usage,
        "test-model",
        None,
        Some(&resolved),
        &pdata,
        false,
        false,
    )
    .expect("compute_cost must succeed");
    assert_eq!(cost["inputTokens"], json!(0));
    assert_eq!(cost["cacheWriteCostUsd"], json!(0.0));
    assert_eq!(cost["cacheReadCostUsd"], json!(0.0));
    // Only output tokens (0.1M * $20 = $2.00) should be billed.
    assert_eq!(cost["costUsd"], json!(2.0));
}

#[test]
fn fold_stored_quotes_preserves_provider_reported_totals() {
    let rounds = json!([
        {
            "usageReceiptId": "rcpt-provider-reported-1",
            "model": "claude-opus-4.8",
            "provider_id": "claude_code",
            "usage": {"input_tokens": 1000, "output_tokens": 200},
            "cost": {
                "inputTokens": 1000,
                "outputTokens": 200,
                "totalInputTokens": 1000,
                "cacheWriteTokens": 0,
                "cacheReadTokens": 0,
                "thinkingTokens": 0,
                "costUsd": 0.0425,
                "costCny": 0.3081,
                "inputCostUsd": 0.0,
                "outputCostUsd": 0.0,
                "cacheWriteCostUsd": 0.0,
                "cacheReadCostUsd": 0.0,
                "inputCostCny": 0.0,
                "outputCostCny": 0.0,
                "cacheWriteCostCny": 0.0,
                "cacheReadCostCny": 0.0,
                "cacheSavingsUsd": 0.0,
                "cacheSavingsCny": 0.0,
                "pricingSource": "provider_reported",
            }
        }
    ]);
    let folded = fold_stored_quotes(
        &rounds,
        &json!({"input_tokens": 1000, "output_tokens": 200}),
        "claude-opus-4.8",
        Some("claude_code"),
    )
    .expect("fold_stored_quotes must succeed");
    assert!(
        folded["costUsd"].as_f64().unwrap() > 0.04,
        "provider_reported costUsd must not collapse to 0: {folded}"
    );
    assert!(
        folded["costCny"].as_f64().unwrap() > 0.30,
        "provider_reported costCny must not collapse to 0: {folded}"
    );
}
