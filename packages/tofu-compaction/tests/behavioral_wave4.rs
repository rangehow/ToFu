//! Fourth-wave behavioral contracts: Layer-2 archive/witness checks and
//! cost projection, orchestration summary-cost/routing helpers, summary
//! cost validation/aggregation, prompt assembly helpers, evidence ledger
//! construction, L1 pruning family selection, and shared JSON helpers.

use std::collections::HashSet;

use serde_json::{json, Map, Value};
use tofu_compaction::{
    anchor, common, continuity, evidence, handoff, layer2_helpers, methods, orchestration_helpers,
    prompt, summary_cost, tokens,
};

fn user(text: &str) -> Value {
    json!({"role": "user", "content": text})
}
fn assistant(text: &str) -> Value {
    json!({"role": "assistant", "content": text})
}
fn call(id: &str, name: &str) -> Value {
    json!({"id": id, "type": "function", "function": {"name": name, "arguments": "{}"}})
}
fn tool_result(id: &str, name: &str, text: &str) -> Value {
    json!({"role": "tool", "name": name, "tool_call_id": id, "content": text})
}

// ── Layer2: task-state bounding & coverage ───────────────────────────

#[test]
fn bounded_task_state_text_bounds_scalars_and_sequences() {
    let raw = json!({
        "goal": "g".repeat(9_000),
        "note": "n".repeat(5_000),
        "count": 3,
        "items": (0..30).map(|i| format!("item-{i}-{}", "x".repeat(200))).collect::<Vec<_>>(),
    });
    let out = layer2_helpers::bounded_task_state_text(&raw, 2_000);
    assert!(
        out.chars().count() <= 2_000,
        "bounded output: {}",
        out.chars().count()
    );
    let parsed: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(parsed["count"], json!(3), "non-string scalars preserved");
    assert!(parsed["goal"].as_str().unwrap().len() <= 4_000);
    for item in parsed["items"].as_array().unwrap() {
        assert!(
            item.as_str().unwrap().chars().count() <= 600,
            "sequence items clipped"
        );
    }
    // Non-objects pass through canonical rendering untouched.
    assert_eq!(
        layer2_helpers::bounded_task_state_text(&json!([3, 1]), 10),
        common::canonical_json_compact(&json!([3, 1]))
    );
}

#[test]
fn summary_covers_state_value_requires_term_evidence_apart_from_substring() {
    assert!(layer2_helpers::summary_covers_state_value("anything", ""));
    assert!(layer2_helpers::summary_covers_state_value(
        "The Parse Failed Badly",
        "parse failed badly"
    ));
    // One of many terms is not enough (needs len/4 clamped to 2..4 hits).
    let many_terms = "alpha bravo charlie delta echo foxtrot golf hotel";
    assert!(!layer2_helpers::summary_covers_state_value(
        "only alpha here",
        many_terms
    ));
    // Two hits of eight terms still short of the quarter quota (2 required
    // at exactly 8 terms: 8/4=2 -> reaches it; use twelve terms instead).
    let twelve = "alpha bravo charlie delta echo foxtrot golf hotel india juliet kilo lima";
    assert!(
        layer2_helpers::summary_covers_state_value("alpha bravo charlie", twelve),
        "3 of 12 terms reach the quarter quota"
    );
    assert!(
        !layer2_helpers::summary_covers_state_value("alpha bravo", twelve),
        "2 of 12 terms is below quota"
    );
    assert!(!layer2_helpers::summary_covers_state_value(
        "alpha only",
        twelve
    ));
    // Symbol-only values have no terms.
    assert!(
        !layer2_helpers::summary_covers_state_value("clean summary", "!! ??"),
        "symbol-only values have no terms"
    );
    // Case/whitespace normalization applies on both sides.
    assert!(layer2_helpers::summary_covers_state_value(
        "KEY   VALUE\nstored",
        "key value stored"
    ));
}

#[test]
fn proactive_retry_growth_never_below_base_and_proves_deficits() {
    let base = |total: i64, reason: &str, econ: Option<&Value>| {
        layer2_helpers::proactive_retry_growth_tokens(total, reason, econ, 0.1, 6.0)
    };
    assert_eq!(base(10_000, "other", None), 8_192);
    assert_eq!(base(1_000_000, "other", None), 50_000);
    assert_eq!(
        base(-5, "other", None),
        8_192,
        "negative totals clamp to the floor"
    );
    // low_yield: dropped already above target -> floor only.
    let rich = json!({"dropped_tokens": 5_000});
    assert_eq!(base(10_000, "low_yield", Some(&rich)), 8_192);
    // low_yield: deficit/(1-target) exceeds the floor when dropped is tiny:
    // deficit = 0.1*100000 - 0 = 10000; /0.9 = 11112.
    assert_eq!(
        base(100_000, "low_yield", Some(&json!({"dropped_tokens": 0}))),
        11_112
    );
    // cache_negative with zero marginal savings cannot prove growth.
    let dead = json!({"dropped_tokens": 0, "marginal_savings_per_dropped_token": 0.0, "rewrite_cost_tokens": 1_000.0});
    assert_eq!(base(10_000, "cache_negative", Some(&dead)), 8_192);
    // cache_negative: required dropped = cost/(savings*rounds) = 600/(0.5*6)=200.
    let econ = json!({
        "dropped_tokens": 0, "marginal_savings_per_dropped_token": 0.5,
        "rewrite_cost_tokens": 600.0, "summary_cost_tokens": 0.0, "payback_limit_rounds": 6.0,
    });
    assert_eq!(
        base(10_000, "cache_negative", Some(&econ)),
        8_192,
        "floor still dominates"
    );
    let econ2 = json!({
        "dropped_tokens": 0, "marginal_savings_per_dropped_token": 0.5,
        "rewrite_cost_tokens": 600_000.0, "summary_cost_tokens": 0.0, "payback_limit_rounds": 6.0,
    });
    assert_eq!(base(10_000, "cache_negative", Some(&econ2)), 200_000);
}

#[test]
fn decorate_and_dispatch_helpers_bound_decorations_and_calls() {
    // Fallback over budget: extras dropped, recent-files re-added only if it fits.
    let dropped = layer2_helpers::decorate_accepted_summary("sum", true, "FILES", "DIFF", true, 3);
    assert_eq!(dropped["droppedExtras"], json!(true));
    assert_eq!(dropped["turnDiffIncluded"], json!(false));
    assert_eq!(
        dropped["text"],
        json!("sum"),
        "3+5 > 3 budget keeps summary alone"
    );
    let kept_files =
        layer2_helpers::decorate_accepted_summary("sum", true, "FILES", "DIFF", true, 100);
    assert_eq!(kept_files["text"], json!("sumFILES\n\nDIFF"));
    assert_eq!(kept_files["droppedExtras"], json!(false));
    let plain = layer2_helpers::decorate_accepted_summary("sum", false, "", "", false, 0);
    assert_eq!(plain["text"], json!("sum"));
    // strip_analysis removes analysis blocks incl. trailing whitespace.
    assert_eq!(
        layer2_helpers::strip_analysis("keep <analysis>secret</analysis>\n  keep2"),
        "keep keep2"
    );
    assert_eq!(layer2_helpers::strip_analysis("no tags"), "no tags");
    // Dispatch calls: capped at 16, model/provider truncated to 160 chars.
    let call_rows: Vec<Value> = (0..20)
        .map(|_| json!({"usage": {"_dispatch": {"model": "m".repeat(200), "provider_id": "p"}}}))
        .collect();
    let usage = json!({"_summaryCalls": call_rows});
    let calls = layer2_helpers::summary_dispatch_calls(Some(&usage));
    assert_eq!(calls.len(), 16);
    assert_eq!(calls[0]["model"].as_str().unwrap().chars().count(), 160);
    assert_eq!(calls[0]["providerId"], json!("p"));
    assert!(layer2_helpers::summary_dispatch_calls(None).is_empty());
    assert_eq!(
        layer2_helpers::summary_dispatch_calls(Some(&json!({}))),
        vec![json!({})]
    );
    // Archive boundary notice carries exact metadata and comma numbers.
    let notice = layer2_helpers::archive_boundary_notice(1_234, 1_000, 234, 9_876, 12_345, 2_048);
    assert_eq!(
        notice["_compactionArchiveBoundary"]["totalMessages"],
        json!(1_234)
    );
    assert!(notice["content"]
        .as_str()
        .unwrap()
        .contains("1,234 messages (12,345 bytes)"));
    assert!(notice["content"]
        .as_str()
        .unwrap()
        .contains("at most 2,048 bytes"));
}

// ── Layer2: witness & archive record checks ──────────────────────────

fn witness() -> Value {
    json!({
        "policyDigest": "pol", "historyDigest": "hist",
        "backgroundDigest": "bg", "executionDigest": "exec",
        "toolRoundCount": 2, "toolPrefixDigest": "prefix",
    })
}
fn accepted_receipt() -> Value {
    json!({"summary": {"accepted": true, "complete": true}, "status": "completed"})
}

#[test]
fn witness_mismatch_names_first_divergence_in_precedence() {
    let check = |w: &Value, r: &Value| {
        layer2_helpers::witness_mismatch(
            w,
            r,
            "pol",
            "hist",
            "bg",
            Some(&json!("exec")),
            5,
            Some("prefix"),
        )
    };
    assert_eq!(check(&witness(), &accepted_receipt()), None);
    // Non-object witness fails closed (regression guard).
    assert_eq!(
        check(&json!("garbage"), &accepted_receipt()),
        Some("unavailable")
    );
    assert_eq!(check(&json!([]), &accepted_receipt()), Some("unavailable"));
    let mut w = witness();
    w["policyDigest"] = json!("other");
    assert_eq!(check(&w, &accepted_receipt()), Some("settings_changed"));
    let mut w = witness();
    w["historyDigest"] = json!("other");
    w["policyDigest"] = json!("also-other");
    assert_eq!(
        check(&w, &accepted_receipt()),
        Some("settings_changed"),
        "policy checked first"
    );
    let mut w = witness();
    w["historyDigest"] = json!("other");
    assert_eq!(check(&w, &accepted_receipt()), Some("history_changed"));
    // Unaccepted/incomplete receipts are unavailable even with matching witness.
    let refused = json!({"summary": {"accepted": false, "complete": true}});
    assert_eq!(check(&witness(), &refused), Some("unavailable"));
    let incomplete = json!({"summary": {"accepted": true, "complete": false}});
    assert_eq!(check(&witness(), &incomplete), Some("unavailable"));
    let mut w = witness();
    w["backgroundDigest"] = json!("other");
    assert_eq!(check(&w, &accepted_receipt()), Some("progress_changed"));
    let mut w = witness();
    w["executionDigest"] = json!("other");
    assert_eq!(check(&w, &accepted_receipt()), Some("progress_changed"));
    let mut w = witness();
    w["executionDigest"] = Value::Null;
    assert_eq!(
        check(&w, &accepted_receipt()),
        None,
        "null exec digest skips"
    );
    let mut w = witness();
    w.as_object_mut().unwrap().remove("executionDigest");
    assert_eq!(
        check(&w, &accepted_receipt()),
        None,
        "missing exec digest skips"
    );
    for bad_count in [json!(-1), json!(6), json!("2"), json!(2.0)] {
        let mut w = witness();
        w["toolRoundCount"] = bad_count;
        assert_eq!(check(&w, &accepted_receipt()), Some("progress_changed"));
    }
    let mut w = witness();
    w["toolPrefixDigest"] = json!("other");
    assert_eq!(check(&w, &accepted_receipt()), Some("progress_changed"));
}

#[test]
fn archive_record_checks_require_receipt_post_and_order() {
    let handoff_msg = handoff::make_compaction_handoff("s", "pre_turn", None, "", "").unwrap();
    let receipt = accepted_receipt();
    let item = json!({
        "archive": {"receipt": receipt},
        "postMessages": [handoff_msg],
    });
    assert!(layer2_helpers::validated_archive_post_messages_check(
        &item, &receipt, 10, 100_000
    ));
    // Receipt drift (even one field) invalidates.
    let mut drifted = receipt.clone();
    drifted["summary"]["accepted"] = json!(false);
    assert!(!layer2_helpers::validated_archive_post_messages_check(
        &item, &drifted, 10, 100_000
    ));
    // Empty post, oversized post, non-object post entries, missing handoff.
    for post in [json!([]), json!([user("x")]), json!(["junk"])] {
        let bad = json!({"archive": {"receipt": receipt}, "postMessages": post});
        assert!(!layer2_helpers::validated_archive_post_messages_check(
            &bad, &receipt, 10, 100_000
        ));
    }
    let fat = json!({"archive": {"receipt": receipt}, "postMessages": [handoff::make_compaction_handoff(&"s".repeat(5_000), "pre_turn", None, "", "").unwrap()]});
    assert!(!layer2_helpers::validated_archive_post_messages_check(
        &fat, &receipt, 10, 100
    ));
    assert!(!layer2_helpers::validated_archive_post_messages_check(
        &item,
        &Value::Null,
        10,
        100_000
    ));

    // Detached records: newest-first order, exact two keys, completed rows.
    let record = |id: &str, created: i64| {
        json!({
            "archive": {"id": id, "createdAt": created, "convId": "conv-1", "resultStatus": "completed",
                        "receipt": {"status": "completed"}},
            "postMessages": [],
        })
    };
    let records = json!([record("b", 20), record("a", 10)]);
    let parsed = layer2_helpers::detached_archive_records_check(&records, "conv-1", 8, 100_000)
        .expect("ordered records");
    assert_eq!(parsed.len(), 2);
    let reversed = json!([record("a", 10), record("b", 20)]);
    assert!(
        layer2_helpers::detached_archive_records_check(&reversed, "conv-1", 8, 100_000).is_none(),
        "oldest-first is rejected"
    );
    let dup = json!([record("x", 2), record("x", 1)]);
    assert!(
        layer2_helpers::detached_archive_records_check(&dup, "conv-1", 8, 100_000).is_none(),
        "duplicate ids rejected"
    );
    let wrong_conv = json!([record("x", 1)]);
    let mut wrong = wrong_conv.clone();
    wrong[0]["archive"]["convId"] = json!("conv-2");
    assert!(layer2_helpers::detached_archive_records_check(&wrong, "conv-1", 8, 100_000).is_none());
    let mut extra_key = record("x", 1);
    extra_key["surprise"] = json!(true);
    assert!(layer2_helpers::detached_archive_records_check(
        &json!([extra_key]),
        "conv-1",
        8,
        100_000
    )
    .is_none());
    assert!(
        layer2_helpers::detached_archive_records_check(&records, "conv-1", 1, 100_000).is_none(),
        "candidate cap"
    );
    assert!(
        layer2_helpers::detached_archive_records_check(&records, "conv-1", 8, 10).is_none(),
        "byte cap"
    );
}

#[test]
fn coverage_base_and_bucket_aa_follow_weakest_link_semantics() {
    let msgs = vec![
        json!({"role": "user", "_turnId": "t1", "content": "first"}),
        json!({"role": "assistant", "_turnId": "t2", "content": "reply"}),
        json!({"role": "assistant", "content": "live tail"}),
    ];
    let base =
        layer2_helpers::compute_summary_coverage_base(&msgs, &[0, 1], "conv-1").expect("coverage");
    assert_eq!(base["coverage"]["firstTurnId"], json!("t1"));
    assert_eq!(base["coverage"]["lastTurnId"], json!("t2"));
    assert_eq!(base["coverage"]["throughReply"], json!(false));
    // Live (unidentified) execution after the anchor counts as through-reply.
    let base2 = layer2_helpers::compute_summary_coverage_base(&msgs, &[0, 1, 2], "conv-1")
        .expect("coverage");
    assert_eq!(base2["coverage"]["throughReply"], json!(true));
    assert!(layer2_helpers::compute_summary_coverage_base(&msgs, &[], "conv-1").is_none());
    assert!(
        layer2_helpers::compute_summary_coverage_base(&msgs, &[99], "conv-1").is_none(),
        "out-of-range fold cannot cover"
    );
    assert!(layer2_helpers::compute_summary_coverage_base(&[user("no ids")], &[0], "c").is_none());

    let profile = |score: f64, fetched: f64, slug: &str| {
        json!({
            "aaScores": {"source": "Artificial Analysis", "match": "exact",
                         "intelligence": score, "fetched_at": fetched, "aa_slug": slug},
        })
    };
    let best =
        layer2_helpers::bucket_aa(&[profile(50.0, 10.0, "b"), profile(30.0, 20.0, "a")]).unwrap();
    assert_eq!(best["score"], json!(30.0), "weakest offering governs");
    // Tie on score: earliest fetch, then smallest slug.
    let tied =
        layer2_helpers::bucket_aa(&[profile(30.0, 20.0, "zeta"), profile(30.0, 10.0, "alpha")])
            .unwrap();
    assert_eq!(tied["scores"]["aa_slug"], json!("alpha"));
    // Any unrated/mismatched member voids the whole bucket.
    assert!(layer2_helpers::bucket_aa(&[
        profile(30.0, 1.0, "a"),
        json!({"aaScores": {"source": "Other", "match": "exact", "intelligence": 1.0}})
    ])
    .is_none());
    assert!(layer2_helpers::bucket_aa(&[json!({})]).is_none());
    assert!(layer2_helpers::bucket_aa(&[]).is_none());
    // Activity timestamps: only positive strict ints in safe range survive.
    assert_eq!(
        layer2_helpers::activity_timestamp_ms(Some(&json!(123))),
        123
    );
    assert_eq!(layer2_helpers::activity_timestamp_ms(Some(&json!(0))), 0);
    assert_eq!(layer2_helpers::activity_timestamp_ms(Some(&json!(-5))), 0);
    assert_eq!(layer2_helpers::activity_timestamp_ms(Some(&json!(1.5))), 0);
    assert_eq!(layer2_helpers::activity_timestamp_ms(None), 0);
}

// ── Layer2: project cost ─────────────────────────────────────────────

#[test]
fn project_cost_rejects_unqualified_pricing_and_projects_cold_upper_bound() {
    let raw =
        json!({"unit": "per_million_tokens", "currency": "USD", "input": 3.0, "output": 15.0});
    let cost = layer2_helpers::project_cost_compute(
        "prov", &raw, 3.0, 15.0, "USD", None, 1_000_000, 100_000, None, None,
    )
    .expect("plain pricing projects");
    // 1M input @3 + 100k output @15 = 3 + 1.5 USD.
    assert_eq!(cost["cost"], json!(4.5));
    assert_eq!(cost["basis"]["uncachedInputTokens"], json!(1_000_000));
    // Negative token counts never project a negative cost.
    assert!(layer2_helpers::project_cost_compute(
        "prov", &raw, 3.0, 15.0, "USD", None, -1, 0, None, None
    )
    .is_none());
    assert!(layer2_helpers::project_cost_compute(
        "prov", &raw, 3.0, 15.0, "USD", None, 0, -1, None, None
    )
    .is_none());
    // Peak-priced, wrong-unit, and empty pricing are unqualified.
    for bad in [
        json!({}),
        json!({"unit": "per_token", "input": 3.0, "output": 15.0, "currency": "USD"}),
        json!({"unit": "per_million_tokens", "currency": "USD", "input": 3.0, "output": 15.0, "peak": true}),
        json!({"unit": "per_million_tokens", "currency": "EUR", "input": 3.0, "output": 15.0}),
        json!({"unit": "per_million_tokens", "currency": "USD", "input": -1.0, "output": 15.0}),
        json!({"unit": "per_million_tokens", "currency": "USD", "output": 15.0}),
    ] {
        assert!(
            layer2_helpers::project_cost_compute(
                "prov", &bad, 3.0, 15.0, "USD", None, 10, 10, None, None
            )
            .is_none(),
            "must reject {bad}"
        );
    }
    // Tiered pricing: input beyond every tier, duplicate limits rejected.
    let tiered = json!({
        "unit": "per_million_tokens", "currency": "USD", "input": 3.0, "output": 15.0,
        "contextTiers": [
            {"maxPromptTokens": 100_000, "input": 3.0, "output": 15.0, "currency": "USD"},
            {"maxPromptTokens": 200_000, "input": 6.0, "output": 20.0, "currency": "USD"},
        ],
    });
    assert!(
        layer2_helpers::project_cost_compute(
            "prov", &tiered, 3.0, 15.0, "USD", None, 300_000, 0, None, None
        )
        .is_none(),
        "beyond tiers"
    );
    let dup = json!({
        "unit": "per_million_tokens", "currency": "USD", "input": 3.0, "output": 15.0,
        "contextTiers": [
            {"maxPromptTokens": 100_000, "input": 3.0, "output": 15.0, "currency": "USD"},
            {"maxPromptTokens": 100_000, "input": 3.0, "output": 15.0, "currency": "USD"},
        ],
    });
    assert!(
        layer2_helpers::project_cost_compute(
            "prov", &dup, 3.0, 15.0, "USD", None, 10, 0, None, None
        )
        .is_none(),
        "duplicate tier limits"
    );
    // CNY without a positive exchange rate cannot project.
    let cny =
        json!({"unit": "per_million_tokens", "currency": "CNY", "input": 21.0, "output": 105.0});
    assert!(layer2_helpers::project_cost_compute(
        "prov", &cny, 21.0, 105.0, "CNY", None, 1_000_000, 0, None, None
    )
    .is_none());
    let converted = layer2_helpers::project_cost_compute(
        "prov",
        &cny,
        21.0,
        105.0,
        "CNY",
        None,
        1_000_000,
        0,
        Some(&json!(7.0)),
        Some("api"),
    )
    .unwrap();
    assert_eq!(converted["cost"], json!(3.0), "21 CNY / 7 = 3 USD");
    assert_eq!(converted["basis"]["currencyRateSource"], "pricing_api");
    // Cache-write rate above input rate: cold-cache assumption prices all
    // input at the write rate.
    let cached = json!({"unit": "per_million_tokens", "currency": "USD", "input": 3.0, "output": 15.0, "cacheWriteMul": 2.0});
    let cold = layer2_helpers::project_cost_compute(
        "prov", &cached, 3.0, 15.0, "USD", None, 1_000_000, 0, None, None,
    )
    .unwrap();
    assert_eq!(cold["cost"], json!(6.0));
    assert_eq!(cold["basis"]["cacheWriteTokens"], json!(1_000_000));
    assert_eq!(cold["basis"]["uncachedInputTokens"], json!(0));
}

#[test]
fn usage_store_accumulates_caps_calls_and_tracks_timing() {
    let mut store = layer2_helpers::CompactionUsageStore::default();
    store.record("", &json!({"x": 1}), &json!({}), "summary");
    assert_eq!(store.len(), 0, "empty conversation never records");
    store.record("conv", &json!("not-object"), &json!({}), "summary");
    assert_eq!(store.len(), 0, "non-object usage never records");
    let dispatch = json!({"_dispatch": {"logical_model": "m1", "provider_id": "p1",
        "latency_ms": 100.0, "queue_wait_ms": 5.0, "queue_wait_measurement": "uniform",
        "first_content_at_unix_ns": 500, "ttft_ms": 42.0}});
    store.record(
        "conv",
        &dispatch,
        &json!({"input_tokens": 10, "n_calls": 99, "calls": "evil"}),
        "",
    );
    let got = store.get("conv");
    assert_eq!(
        got["n_calls"],
        json!(1),
        "merged totals cannot overwrite the counter"
    );
    assert_eq!(got["input_tokens"], json!(10));
    assert_eq!(
        got["calls"][0]["kind"],
        json!("summary"),
        "empty kind defaults to summary"
    );
    assert_eq!(got["calls"][0]["model"], json!("m1"));
    assert_eq!(got["timing"]["modelWallMs"], json!(100.0));
    assert_eq!(got["timing"]["queueMeasurement"], json!("uniform"));
    assert_eq!(got["timing"]["firstModelOutputAtUnixNs"], json!(500));
    // Second call: queue measurement conflicts -> mixed; first output keeps min.
    let dispatch2 = json!({"_dispatch": {"latency_ms": 50.0, "queue_wait_measurement": "reference",
        "first_content_at_unix_ns": 900}});
    store.record("conv", &dispatch2, &json!({"input_tokens": 20}), "repair");
    let got = store.get("conv");
    assert_eq!(got["n_calls"], json!(2));
    assert_eq!(
        got["input_tokens"],
        json!(20),
        "totals replace, not accumulate"
    );
    assert_eq!(got["timing"]["modelWallMs"], json!(150.0));
    assert_eq!(got["timing"]["queueMeasurement"], json!("mixed"));
    assert_eq!(got["timing"]["firstModelOutputAtUnixNs"], json!(500));
    assert_eq!(got["calls"].as_array().unwrap().len(), 2);
    // Calls cap at the newest 16 rows while the counter keeps counting.
    for _ in 0..20 {
        store.record("conv", &json!({"_dispatch": {}}), &json!({}), "summary");
    }
    let got = store.get("conv");
    assert_eq!(got["n_calls"], json!(22));
    assert_eq!(got["calls"].as_array().unwrap().len(), 16);
    // Pop returns and clears; reset clears without returning.
    assert_eq!(store.pop("conv")["n_calls"], json!(22));
    assert_eq!(store.get("conv"), json!({}));
    store.record("conv", &json!({}), &json!({}), "summary");
    store.reset("conv");
    assert_eq!(store.len(), 0);
    assert_eq!(store.get(""), json!({}));
}

// ── Orchestration helpers ────────────────────────────────────────────

#[test]
fn summary_cost_usage_check_and_price_finalization_fail_closed() {
    let aliases: Map<String, Value> = [
        ("input".into(), json!(["input_tokens"])),
        ("output".into(), json!(["output_tokens"])),
    ]
    .into_iter()
    .collect();
    let nested: Map<String, Value> = Map::new();
    let check = |u: &Value, split: i64, cache: i64| {
        orchestration_helpers::summary_cost_complete_usage_check(u, &aliases, &nested, split, cache)
    };
    assert!(check(
        &json!({"input_tokens": 100, "output_tokens": 10}),
        100,
        0
    ));
    assert!(
        !check(&json!({"input_tokens": 100}), 100, 0),
        "output or thinking required"
    );
    assert!(!check(
        &json!({"input_tokens": 100, "thinking_tokens": 0}),
        100,
        0
    ));
    assert!(!check(
        &json!({"input_tokens": "abc", "output_tokens": 1}),
        100,
        0
    ));
    assert!(
        !check(&json!({"input_tokens": 1.5, "output_tokens": 1}), 100, 0),
        "fractional counts rejected"
    );
    assert!(
        !check(&json!({"input_tokens": 100, "output_tokens": 1}), 10, 50),
        "split below cache sum rejected"
    );
    assert!(!check(&json!({}), 100, 0));
    assert!(!check(&json!("junk"), 100, 0));

    // Zero-usage snapshot prices at exactly zero with snapshot provenance.
    let snap = orchestration_helpers::summary_cost_zero_usage_snapshot(
        "m",
        "p",
        1_000,
        &json!({"source": "model_table", "currency": "USD", "input": 3.0}),
        Some(&json!({"id": "tier-1"})),
    );
    assert_eq!(snap["costUsd"], json!(0.0));
    assert_eq!(snap["pricingSnapshot"]["tierId"], json!("tier-1"));

    // Estimated-source pricing is never known money.
    let estimated = orchestration_helpers::summary_cost_finalize_price(
        Some(&json!({"pricingSource": "default_estimate",
            "inputCostUsd": 0.1, "outputCostUsd": 0.1, "cacheWriteCostUsd": 0.0, "cacheReadCostUsd": 0.0,
            "pricingSnapshot": {"model": "m", "provider": "p", "currency": "USD", "rates": {"input": 3.0, "output": 15.0}}})),
        "m",
        "p",
        &json!({}),
        false,
        100,
        None,
    );
    assert_eq!(estimated["known"], json!(false));
    assert_eq!(estimated["reason"], "pricing_unavailable");
    // Route mismatch in the snapshot is its own refusal.
    let wrong_route = orchestration_helpers::summary_cost_finalize_price(
        Some(&json!({"pricingSource": "model_table",
            "inputCostUsd": 0.1, "outputCostUsd": 0.0, "cacheWriteCostUsd": 0.0, "cacheReadCostUsd": 0.0,
            "pricingSnapshot": {"model": "other", "provider": "p", "currency": "USD", "rates": {"input": 3.0, "output": 15.0}}})),
        "m",
        "p",
        &json!({}),
        false,
        100,
        None,
    );
    assert_eq!(wrong_route["reason"], "route_unavailable");
    // Valid cost sums components and rounds at 1e-9.
    let valid = orchestration_helpers::summary_cost_finalize_price(
        Some(&json!({"pricingSource": "model_table",
            "inputCostUsd": 0.12345678919, "outputCostUsd": 0.0, "cacheWriteCostUsd": 0.0, "cacheReadCostUsd": 0.0,
            "pricingSnapshot": {"model": "m", "provider": "p", "currency": "USD", "rates": {"input": 3.0, "output": 15.0}}})),
        "m",
        "p",
        &json!({}),
        false,
        100,
        None,
    );
    assert_eq!(valid["known"], json!(true));
    assert_eq!(valid["costUsd"], json!(0.123456789));
}

#[test]
fn routing_helpers_require_every_member_to_fit_and_identify() {
    let member = |window: i64, slot: i64, limit: i64| json!({"window": window, "slotWindow": slot, "outputLimit": limit});
    assert!(orchestration_helpers::routing_fits_bucket(
        &[member(1000, 900, 100)],
        800,
        100
    ));
    assert!(
        !orchestration_helpers::routing_fits_bucket(&[member(1000, 900, 100)], 801, 100),
        "slot window is the binding cap"
    );
    assert!(
        !orchestration_helpers::routing_fits_bucket(&[member(1000, 900, 100)], 0, 101),
        "output limit binds"
    );
    assert!(
        !orchestration_helpers::routing_fits_bucket(&[member(1000, 900, 100)], i64::MAX, 1),
        "overflow cannot wrap into a fit"
    );
    assert!(
        !orchestration_helpers::routing_fits_bucket(&[json!({"window": 1000})], 0, 0),
        "missing caps never fit"
    );
    assert!(!orchestration_helpers::routing_fits_bucket(
        &[json!("junk")],
        0,
        0
    ));
    // Parent identities: one incomplete member voids the whole identity set.
    let full = json!({"revision": 3, "providerId": "p", "providerAccessId": "pa",
                     "offeringId": "o", "deploymentId": "d", "connectionId": "c", "credentialId": "k"});
    assert_eq!(
        orchestration_helpers::routing_parent_identities(std::slice::from_ref(&full)).len(),
        1
    );
    let mut incomplete = full.clone();
    incomplete["credentialId"] = json!("");
    assert!(orchestration_helpers::routing_parent_identities(&[full, incomplete]).is_empty());
    assert!(
        orchestration_helpers::routing_parent_identities(&[json!({"providerId": "p"})]).is_empty(),
        "missing revision voids"
    );
}

#[test]
fn orchestration_transport_and_settlement_helpers_are_consistent() {
    for ok in ["stop", "STOP", "end_turn", "stop_sequence", "completed"] {
        assert_eq!(
            orchestration_helpers::summary_transport_validate_finish(Some(ok))["ok"],
            json!(true),
            "{ok}"
        );
    }
    for bad in ["length", "tool_calls", "content_filter"] {
        let verdict = orchestration_helpers::summary_transport_validate_finish(Some(bad));
        assert_eq!(verdict["ok"], json!(false));
        assert_eq!(
            verdict["error"],
            json!(format!("summary_not_complete:{bad}"))
        );
    }
    assert_eq!(
        orchestration_helpers::summary_transport_validate_finish(None)["error"],
        json!("summary_not_complete:missing_terminal")
    );
    // Step grants: existence, then kind, then llm — in that precedence.
    assert_eq!(
        orchestration_helpers::steps_check_grant(false, "x", true, &[], false),
        "unknown"
    );
    assert_eq!(
        orchestration_helpers::steps_check_grant(true, "x", true, &["y".into()], false),
        "disallowed_kind"
    );
    assert_eq!(
        orchestration_helpers::steps_check_grant(true, "x", true, &["x".into()], false),
        "disallowed_llm"
    );
    assert_eq!(
        orchestration_helpers::steps_check_grant(true, "x", true, &["x".into()], true),
        "run"
    );
    // Persist prep: economics beats manual beats safety; fallback beats rejected.
    let prep =
        orchestration_helpers::compact_persist_meta_prep(None, None, true, "manual", true, true);
    assert_eq!(prep["implementation"], "deterministic_recovery_receipt");
    assert_eq!(prep["contextBudget"]["decisionKind"], "economic");
    let prep = orchestration_helpers::compact_persist_meta_prep(
        None,
        Some(&json!({"a": 1})),
        false,
        "manual",
        false,
        true,
    );
    assert_eq!(
        prep["implementation"],
        "deterministic_task_state_projection"
    );
    assert_eq!(prep["contextBudget"]["decisionKind"], "manual");
    assert_eq!(prep["contextBudget"]["a"], json!(1));
    let prep =
        orchestration_helpers::compact_persist_meta_prep(None, None, false, "window", false, false);
    assert_eq!(prep["contextBudget"]["decisionKind"], "safety");
    assert_eq!(prep["implementation"], "model_summary");
    // Settlement rounds skip usage-less calls and upper-case the kind tag.
    let rounds = orchestration_helpers::settlement_build_rounds(
        &[
            json!({"usage": {"prompt_tokens": 3}}),
            json!({"model": "junk"}),
            json!({"usage": {"prompt_tokens": 4}, "kind": "repair", "model": "m2", "provider_id": "p2"}),
        ],
        5,
        "def-model",
        "def-prov",
    );
    assert_eq!(rounds.len(), 2);
    assert_eq!(rounds[0]["model"], json!("def-model"));
    assert_eq!(rounds[0]["tag"], json!("COMPACTION-SUMMARY"));
    assert_eq!(rounds[1]["tag"], json!("COMPACTION-REPAIR"));
    assert_eq!(rounds[1]["round"], json!("compaction-8"));
    // Source-plan budget steps: fit, shrink-halving, fold-or-refuse at the floor.
    let fit = orchestration_helpers::source_plan_budget_step(100, 50, 1_000, 10, 500, false);
    assert_eq!(fit["action"], "fit");
    let shrink = orchestration_helpers::source_plan_budget_step(900, 500, 1_000, 10, 500, false);
    assert_eq!(shrink["action"], "shrink");
    assert_eq!(shrink["nextBudget"], json!(5));
    let fold = orchestration_helpers::source_plan_budget_step(900, 500, 1_000, 1, 500, false);
    assert_eq!(fold["action"], "try_fold_continuity");
    let refuse = orchestration_helpers::source_plan_budget_step(900, 500, 1_000, 1, 500, true);
    assert_eq!(refuse["action"], "refuse");
    let squeezed = orchestration_helpers::source_plan_budget_step(900, 500, 1_000, 1, 50, false);
    assert_eq!(
        squeezed["action"], "fit",
        "output budget shrinks into the remaining dispatch room"
    );
    assert!(squeezed["reservedTokens"].as_i64().unwrap() <= 1_000);
    // Overflow-shaped inputs saturate instead of wrapping into a fit.
    let huge =
        orchestration_helpers::source_plan_budget_step(i64::MAX, i64::MAX, 1_000, 10, 500, false);
    assert_eq!(huge["action"], "shrink");
}

#[test]
fn codex_resolution_and_request_keys_bind_identity() {
    let providers: HashSet<String> = ["codex-main".into()].into_iter().collect();
    assert_eq!(
        orchestration_helpers::summary_codex_resolve("codex-main", &[], &providers),
        "codex-main"
    );
    assert_eq!(
        orchestration_helpers::summary_codex_resolve("oauth_codex", &[], &providers),
        "oauth_codex"
    );
    assert_eq!(
        orchestration_helpers::summary_codex_resolve(
            "api-prov",
            &["codex-main".into()],
            &providers
        ),
        "",
        "pinned non-codex wins (no codex route)"
    );
    assert_eq!(
        orchestration_helpers::summary_codex_resolve(
            "",
            &["api".into(), "codex-main".into()],
            &providers
        ),
        "codex-main"
    );
    assert_eq!(
        orchestration_helpers::summary_codex_resolve("", &["api".into()], &providers),
        ""
    );
    // Full resolve: sticky affinity candidate, then unanimous-model providers.
    let slots = vec![
        json!({"providerId": "codex-a", "oauth": "codex", "affinityKey": "conv-1", "model": "m"}),
        json!({"providerId": "api-b", "oauth": "", "model": "m"}),
    ];
    assert_eq!(
        orchestration_helpers::summary_codex_resolve_full("", &[], "conv-1", "", &slots),
        "codex-a"
    );
    assert_eq!(
        orchestration_helpers::summary_codex_resolve_full("", &[], "", "m", &slots),
        "",
        "mixed-oauth model slots yield no codex route"
    );
    // Request keys: deterministic, message/model/output sensitive.
    let key = |msgs: &[Value], model: &str, out: i64| {
        orchestration_helpers::summary_build_request_key(
            msgs,
            Some(&json!(7)),
            &json!({"modelId": model, "providerId": "p"}),
            None,
            None,
            "",
            None,
            None,
            Some(&json!(out)),
        )
    };
    let msgs = vec![user("hi")];
    assert_eq!(key(&msgs, "m", 100), key(&msgs, "m", 100));
    assert_ne!(key(&msgs, "m", 100), key(&msgs, "other", 100));
    assert_ne!(key(&msgs, "m", 100), key(&msgs, "m", 200));
    assert_ne!(key(&msgs, "m", 100), key(&[user("bye")], "m", 100));
    // Request-owned routes bind route identity + pricing + capacity.
    let owned = |rev: i64, cap: i64| {
        json!({"modelId": "m", "providerId": "p", "requestOwned": true,
        "routeIdentity": {"revision": rev}, "declaredPricing": {"input": 1.0}, "capacityOutputTokens": cap})
    };
    let k1 = orchestration_helpers::summary_build_request_key(
        &msgs,
        None,
        &owned(1, 100),
        None,
        None,
        "",
        None,
        None,
        None,
    );
    let k2 = orchestration_helpers::summary_build_request_key(
        &msgs,
        None,
        &owned(2, 100),
        None,
        None,
        "",
        None,
        None,
        None,
    );
    let k3 = orchestration_helpers::summary_build_request_key(
        &msgs,
        None,
        &owned(1, 200),
        None,
        None,
        "",
        None,
        None,
        None,
    );
    assert_ne!(k1, k2);
    assert_ne!(k1, k3);
}

#[test]
fn openclaw_plan_and_turn_blob_follow_thresholds() {
    let under = orchestration_helpers::faithful_openclaw_plan(100_000, 10_000, 90_000);
    assert_eq!(
        under["trigger"],
        json!(false),
        "at threshold does not trigger"
    );
    assert!(under["skipLog"]
        .as_str()
        .unwrap()
        .contains("under threshold"));
    assert!(under.get("turns").is_none());
    let over = orchestration_helpers::faithful_openclaw_plan(100_000, 10_000, 90_001);
    assert_eq!(over["trigger"], json!(true));
    // Negative widths saturate at a zero threshold instead of overflowing.
    let degenerate = orchestration_helpers::faithful_openclaw_plan(i64::MIN, 10, 0);
    assert_eq!(degenerate["threshold"], json!(0));
    // Turn blob excludes already-compacted texts and needs >=400 chars.
    let msgs = vec![
        user("short"),
        assistant(&"x".repeat(500)),
        json!({"role": "assistant", "content": "[read_file result compacted — was 9,999 chars]"}),
    ];
    let blob = orchestration_helpers::methods_summarize_turn_blob(&msgs, &[0, 1, 2, 99]);
    assert_eq!(blob["usable"], json!(true));
    assert!(
        !blob["blob"].as_str().unwrap().contains("compacted — was"),
        "placeholders excluded"
    );
    let thin = orchestration_helpers::methods_summarize_turn_blob(&msgs, &[0]);
    assert_eq!(thin["usable"], json!(false));
}

// ── Summary cost validation & aggregation ────────────────────────────

#[test]
fn verified_rates_and_raw_pricing_validation_matrix() {
    let rates = summary_cost::verified_rates(&json!({"input": 3.0, "output": 15.0}), None).unwrap();
    assert_eq!(
        rates["cacheReadMul"],
        json!(0.1),
        "default cache-read multiplier"
    );
    assert_eq!(
        rates["cacheWriteMul"],
        json!(1.25),
        "default cache-write multiplier"
    );
    assert_eq!(rates["currency"], "USD");
    assert_eq!(rates["source"], "resolved_price");
    for bad in [
        json!({}),
        json!("junk"),
        json!({"input": 3.0, "output": 15.0, "_pricingSource": "default_estimate"}),
        json!({"input": 3.0, "output": 15.0, "currency": "EUR"}),
        json!({"input": 3.0, "output": 15.0, "unit": "per_token"}),
        json!({"input": -1.0, "output": 15.0}),
        json!({"input": 3.0}),
        json!({"input": 3.0, "output": 15.0, "cacheReadMul": "high"}),
    ] {
        assert_eq!(
            summary_cost::verified_rates(&bad, None),
            Err("pricing_unavailable".to_owned()),
            "must reject {bad} as pricing_unavailable"
        );
    }
    // CNY requires a positive exchange rate and records it.
    assert_eq!(
        summary_cost::verified_rates(
            &json!({"input": 3.0, "output": 15.0, "currency": "CNY"}),
            None
        )
        .unwrap_err(),
        "exchange_rate_unavailable"
    );
    let cny = summary_cost::verified_rates(
        &json!({"input": 3.0, "output": 15.0, "currency": "CNY"}),
        Some(&json!(7.0)),
    )
    .unwrap();
    assert_eq!(cny["usdToCny"], json!(7.0));

    // Raw pricing: tiers must be unique, cover the prompt, and agree on cache math.
    let raw_plain = json!({"currency": "USD", "input": 3.0, "output": 15.0});
    assert_eq!(
        summary_cost::validate_raw_pricing(&raw_plain, 10_000),
        Ok(())
    );
    let tiered = json!({
        "currency": "USD", "input": 3.0, "output": 15.0,
        "contextTiers": [
            {"maxPromptTokens": 100_000, "input": 3.0, "output": 15.0},
            {"maxPromptTokens": 200_000, "input": 6.0, "output": 20.0},
        ],
    });
    assert_eq!(summary_cost::validate_raw_pricing(&tiered, 150_000), Ok(()));
    assert_eq!(
        summary_cost::validate_raw_pricing(&tiered, 300_000).unwrap_err(),
        "unqualified_context_tier"
    );
    let dup_tiers = json!({
        "currency": "USD", "input": 3.0, "output": 15.0,
        "contextTiers": [
            {"maxPromptTokens": 100_000, "input": 3.0, "output": 15.0},
            {"maxPromptTokens": 100_000, "input": 3.0, "output": 15.0},
        ],
    });
    assert_eq!(
        summary_cost::validate_raw_pricing(&dup_tiers, 10),
        Err("unqualified_context_tier".to_owned())
    );
    let nonpos_tier = json!({
        "currency": "USD", "input": 3.0, "output": 15.0,
        "contextTiers": [{"maxPromptTokens": 0, "input": 3.0, "output": 15.0}],
    });
    assert_eq!(
        summary_cost::validate_raw_pricing(&nonpos_tier, 10),
        Err("invalid_context_tiers".to_owned())
    );
    let bad_cache = json!({"currency": "USD", "input": 3.0, "output": 15.0, "cache_read": 99.0, "cacheReadMul": 0.1});
    assert_eq!(
        summary_cost::validate_raw_pricing(&bad_cache, 10).unwrap_err(),
        "unresolved_cache_rate"
    );
    let ok_cache = json!({"currency": "USD", "input": 3.0, "output": 15.0, "cache_read": 0.3, "cacheReadMul": 0.1});
    assert_eq!(summary_cost::validate_raw_pricing(&ok_cache, 10), Ok(()));
}

#[test]
fn recorded_cost_validation_and_aggregation_are_exact() {
    let valid = json!({
        "costUsd": 0.25, "known": true, "costBasis": "metered_api_equivalent",
        "pricingSource": "model_table",
        "pricingSnapshot": {"model": "m", "provider": "p", "source": "model_table",
            "currency": "USD", "selectedPromptTokens": 1000,
            "rates": {"input": 3.0, "output": 15.0}},
    });
    let ok = summary_cost::validate_recorded_cost(&valid, "m", "p", 1000, 0);
    assert_eq!(ok["known"], json!(true));
    assert_eq!(ok["costUsd"], json!(0.25));
    // Every identity drift degrades to unknown, never a guessed price.
    let drift = |patch: &dyn Fn(&mut Value)| {
        let mut v = valid.clone();
        patch(&mut v);
        summary_cost::validate_recorded_cost(&v, "m", "p", 1000, 0)
    };
    assert_eq!(drift(&|v| v["known"] = json!(false))["known"], json!(false));
    assert_eq!(
        drift(&|v| v["costBasis"] = json!("other"))["known"],
        json!(false)
    );
    assert_eq!(
        drift(&|v| v["pricingSource"] = json!("default_estimate"))["known"],
        json!(false)
    );
    assert_eq!(
        drift(&|v| v["pricingSnapshot"]["model"] = json!("other"))["known"],
        json!(false)
    );
    assert_eq!(
        drift(&|v| v["pricingSnapshot"]["provider"] = json!("other"))["known"],
        json!(false)
    );
    assert_eq!(
        drift(&|v| v["pricingSnapshot"]["selectedPromptTokens"] = json!(999))["known"],
        json!(false)
    );
    assert_eq!(
        drift(&|v| v["pricingSnapshot"]["source"] = json!("other"))["known"],
        json!(false)
    );
    assert_eq!(
        summary_cost::validate_recorded_cost(&valid, "m", "", 1000, 0)["known"],
        json!(false),
        "empty provider never validates"
    );
    assert_eq!(
        summary_cost::validate_recorded_cost(&valid, "", "p", 1000, 0)["known"],
        json!(false)
    );
    assert_eq!(
        summary_cost::validate_recorded_cost(
            &json!({"costUsd": Value::Null, "reason": "pricing_unavailable"}),
            "m",
            "p",
            1,
            0
        )["reason"],
        "pricing_unavailable"
    );
    // 1h cache tokens must match expectation when present and nonzero.
    let mut with_1h = valid.clone();
    with_1h["cacheWrite1hTokens"] = json!(50);
    assert_eq!(
        summary_cost::validate_recorded_cost(&with_1h, "m", "p", 1000, 50)["cacheWrite1hTokens"],
        json!(50)
    );
    assert_eq!(
        summary_cost::validate_recorded_cost(&with_1h, "m", "p", 1000, 51)["known"],
        json!(false)
    );

    // Aggregation: all-known sums; any unknown voids `known` but keeps the
    // known subtotal; identities cap at 16.
    let priced =
        |amount: Option<f64>| json!({"model": "m", "providerId": "p", "cost": {"costUsd": amount}});
    let mut rows: Vec<Value> = (0..3).map(|_| priced(Some(0.1))).collect();
    let agg = summary_cost::aggregate_summary_cost_calls(&rows);
    assert_eq!(agg["known"], json!(true));
    assert_eq!(agg["costUsd"], json!(0.3));
    assert_eq!(agg["callCount"], json!(3));
    rows.push(priced(None));
    let agg = summary_cost::aggregate_summary_cost_calls(&rows);
    assert_eq!(agg["known"], json!(false));
    assert_eq!(agg["costUsd"], Value::Null);
    assert_eq!(
        agg["knownCostUsd"],
        json!(0.3),
        "partial subtotal stays auditable"
    );
    assert_eq!(agg["unknownCallCount"], json!(1));
    let many: Vec<Value> = (0..20).map(|_| priced(Some(1.0))).collect();
    let agg = summary_cost::aggregate_summary_cost_calls(&many);
    assert_eq!(agg["calls"].as_array().unwrap().len(), 16);
    assert_eq!(agg["costUsd"], json!(20.0));
    let empty = summary_cost::aggregate_summary_cost_calls(&[]);
    assert_eq!(
        empty["known"],
        json!(true),
        "vacuously known zero-call total"
    );
    assert_eq!(empty["costUsd"], json!(0.0));
    assert_eq!(
        empty["knownCostUsd"],
        Value::Null,
        "no amounts, no known subtotal"
    );
}

// ── Prompt assembly helpers ──────────────────────────────────────────

#[test]
fn summary_user_content_includes_only_present_sections() {
    let full = prompt::build_summary_user_content(
        "ANCHOR-TEXT",
        "LATEST-USER",
        "HISTORY",
        "LEDGER",
        "PRIOR",
        "CONCLUSIONS",
    );
    for needle in [
        "ANCHOR-TEXT",
        "LATEST-USER",
        "HISTORY",
        "LEDGER",
        "PRIOR",
        "CONCLUSIONS",
    ] {
        assert!(full.contains(needle), "section {needle} missing");
    }
    let minimal = prompt::build_summary_user_content("", "", "ONLY-HISTORY", "", "", "");
    assert!(minimal.contains("ONLY-HISTORY"));
    assert!(!minimal.contains("Earliest User Request"));
    assert!(!minimal.contains("Previous Working-State"));
    assert!(!minimal.contains("Latest Completed"));
    // Receipt body starts at the first section heading.
    assert_eq!(
        prompt::receipt_body_from_text("preamble\n### Objective\nBody"),
        "### Objective\nBody"
    );
    assert_eq!(prompt::receipt_body_from_text("no headings"), "");
}

#[test]
fn prior_receipt_and_latest_conclusions_follow_precedence() {
    let handoff_msg = handoff::make_compaction_handoff(
        "noise\n### Objective\nCarried objective\n### Completed\ndone",
        "pre_turn",
        None,
        "",
        "",
    )
    .unwrap();
    let msgs = vec![handoff_msg];
    let prior = prompt::extract_prior_receipt(&msgs).unwrap();
    assert!(
        prior.starts_with("### Objective"),
        "receipt body extracted: {prior}"
    );
    assert!(prior.contains("Carried objective"));
    // A later summary assistant message supersedes the handoff body.
    let mut msgs2 = msgs.clone();
    msgs2.push(json!({"role": "assistant", "content": "### Objective\nNewer objective", "_isCompactionSummary": true}));
    let prior2 = prompt::extract_prior_receipt(&msgs2).unwrap();
    assert!(prior2.contains("Newer objective"), "{prior2}");
    // Plain transcripts have no prior receipt.
    assert_eq!(
        prompt::extract_prior_receipt(&[user("hi"), assistant("hello")]).unwrap(),
        ""
    );

    // Latest conclusions: plain assistant wrap-ups only, bounded at 8000.
    let transcript = vec![
        assistant("older conclusion"),
        json!({"role": "assistant", "content": "", "tool_calls": [call("c1", "read_file")]}),
        assistant("latest wrap-up summary"),
    ];
    assert_eq!(
        prompt::extract_latest_assistant_conclusions(&transcript),
        "latest wrap-up summary"
    );
    let long = vec![assistant(&format!("HEAD{}TAIL", "x".repeat(10_000)))];
    let clipped = prompt::extract_latest_assistant_conclusions(&long);
    assert_eq!(clipped.chars().count(), 8_000);
    assert!(clipped.starts_with("HEAD") && clipped.ends_with("TAIL"));
    // Summary/meta assistants are skipped even when last.
    let skipped = vec![
        assistant("real conclusion"),
        json!({"role": "assistant", "content": "summary text", "_isCompactionSummary": true}),
    ];
    assert_eq!(
        prompt::extract_latest_assistant_conclusions(&skipped),
        "real conclusion"
    );
    assert_eq!(
        prompt::extract_latest_assistant_conclusions(&[user("hi")]),
        ""
    );
}

// ── Continuity folded rendering & evidence ledger ────────────────────

#[test]
fn folded_observations_render_and_accumulate_counts() {
    let state = json!({
        "version": continuity::VERSION, "ownerKey": "c", "taskId": "t",
        "checklist": [],
        "observations": [
            {"id": "o1", "type": "test_result", "source": "s", "value": "v1"},
            {"id": "o2", "type": "test_result", "source": "s", "value": "v2"},
        ],
    });
    let folded = continuity::fold_continuity(&state, &HashSet::from(["o1".to_owned()]));
    assert_eq!(folded["observations"].as_array().unwrap().len(), 1);
    assert_eq!(folded[continuity::FOLDED_FIELD], json!(1));
    // Folding again accumulates rather than resetting the count.
    let folded2 = continuity::fold_continuity(&folded, &HashSet::from(["o2".to_owned()]));
    assert_eq!(folded2[continuity::FOLDED_FIELD], json!(2));
    assert_eq!(folded2["observations"], json!([]));
    // Unknown keys fold nothing and leave state untouched.
    let untouched = continuity::fold_continuity(&state, &HashSet::from(["nope".to_owned()]));
    assert_eq!(untouched, state);
    let rendered =
        continuity::render_folded_observations(folded["observations"].as_array().unwrap());
    assert!(rendered.contains(
        continuity::FOLDED_GUIDANCE
            .trim_start_matches('#')
            .trim_start()
    ));
    assert!(rendered.contains("v2"));
    // Rendered continuity round-trips through digest extraction.
    let text = continuity::render_continuity(&state);
    let digest = continuity::continuity_digest_from_text(&text).unwrap();
    assert_eq!(digest, continuity::state_digest(&state));
    let (packet, _pos) = continuity::extract_packet(&text, &digest).unwrap();
    assert_eq!(packet["observations"].as_array().unwrap().len(), 2);
}

#[test]
fn evidence_ledger_dedupes_modified_files_and_formats_ids() {
    let msgs = vec![
        json!({"role": "assistant", "tool_calls": [call("c1", "read_file")]}),
        tool_result("c1", "read_file", "File: src/main.rs\nfn main() {}"),
    ];
    let task = json!({"modifiedFiles": ["src/main.rs", "src/main.rs", "src/lib.rs"]});
    let ledger = evidence::build_evidence_ledger(&msgs, Some(&task), "conv-1").unwrap();
    let entries = ledger["entries"].as_array().unwrap();
    assert_eq!(
        entries.len(),
        2,
        "two distinct modified files emit two entries: {entries:?}"
    );
    for entry in entries {
        let id = entry["id"].as_str().unwrap();
        assert!(
            id.starts_with("ev-") && id.len() == 15,
            "entry id shape: {id}"
        );
        assert_eq!(entry["sourceDigest"].as_str().unwrap().len(), 64);
    }
    // Duplicate modified-file entries collapse to one per distinct value.
    let modified: Vec<&Value> = entries
        .iter()
        .filter(|e| e["type"] == "modified_file")
        .collect();
    assert_eq!(
        modified.len(),
        2,
        "deduped by content identity: {modified:?}"
    );
    let formatted = evidence::format_evidence_ledger(&ledger);
    assert!(formatted.contains("[EVIDENCE "));
    assert!(formatted.contains("src/main.rs"));
    // Empty everything: empty ledger formats to empty string.
    let empty = evidence::build_evidence_ledger(&[], None, "conv-1").unwrap();
    assert_eq!(evidence::format_evidence_ledger(&empty), "");
    assert_eq!(empty["entries"], json!([]));
}

// ── Methods family selection ─────────────────────────────────────────

#[test]
fn middle_and_superseded_turn_selection_protect_boundaries() {
    let mut msgs = vec![json!({"role": "system", "content": "policy"})];
    for i in 0..6 {
        msgs.push(user(&format!("ask {i}")));
        msgs.push(assistant(&format!("answer {i} {}", "a".repeat(300))));
    }
    // Middle selection: first and last turns always protected; a small
    // keep-recent budget leaves the middle turns selectable.
    let sel = methods::select_middle_turns(&msgs, 200, 1, 1, 0, false);
    let turns: Vec<(usize, usize)> = sel["turns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| {
            (
                t[0].as_u64().unwrap() as usize,
                t[1].as_u64().unwrap() as usize,
            )
        })
        .collect();
    let all = methods::compute_turns(&msgs);
    assert!(turns.iter().all(|t| all.contains(t)));
    assert!(!turns.contains(&all[0]), "first turn protected");
    assert!(!turns.contains(all.last().unwrap()), "last turn protected");
    assert!(sel["renderedText"].as_str().unwrap().contains("ask"));
    // Cache-prefix turns are never middle candidates.
    let cached = methods::select_middle_turns(&msgs, 200, 0, 1, 3, false);
    let cached_turns: Vec<(usize, usize)> = cached["turns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| {
            (
                t[0].as_u64().unwrap() as usize,
                t[1].as_u64().unwrap() as usize,
            )
        })
        .collect();
    assert!(
        cached_turns.iter().all(|t| t.0 >= 3),
        "cache prefix excluded: {cached_turns:?}"
    );
    // Superseded turns need a tool round and no assistant prose.
    let with_tools = vec![
        user("go"),
        json!({"role": "assistant", "content": "", "tool_calls": [call("c1", "read_file")]}),
        tool_result("c1", "read_file", "body"),
        user("next"),
        assistant("plain answer"),
        user("last"),
    ];
    let superseded = methods::select_superseded_turns(&with_tools, 0, false);
    assert_eq!(
        superseded,
        vec![(0, 3)],
        "turns anchor at their user request"
    );
    // Hermes prune: hot tail protected, stub idempotent under gate.
    let mut hmsgs = vec![user("go")];
    for i in 0..4 {
        hmsgs.push(assistant("step"));
        hmsgs.push(tool_result(
            &format!("c{i}"),
            "read_file",
            &format!("result {i} {}", "h".repeat(500)),
        ));
    }
    hmsgs.push(tool_result(
        "hot",
        "read_file",
        &format!("hot {}", "h".repeat(500)),
    ));
    let plan = methods::plan_prune_hermes(&hmsgs, 10, 0, false);
    let muts = plan["mutations"].as_array().unwrap();
    let mutated_idxs: Vec<usize> = muts
        .iter()
        .map(|m| m["idx"].as_u64().unwrap() as usize)
        .collect();
    assert_eq!(
        mutated_idxs,
        vec![2, 4, 6, 8],
        "all 4 cold tool results prune while latest hot result at idx 9 stays verbatim"
    );
    for m in muts {
        hmsgs[m["idx"].as_u64().unwrap() as usize]["content"] = m["newContent"].clone();
    }
    let again = methods::plan_prune_hermes(&hmsgs, 10, 0, false);
    assert!(
        again["mutations"]
            .as_array()
            .unwrap()
            .iter()
            .all(|m| !m["newContent"].as_str().unwrap().contains("output cleared")),
        "stubs not re-cleared"
    );
}

// ── Common helpers ───────────────────────────────────────────────────

#[test]
fn common_numeric_and_text_helpers_follow_python_coercions() {
    // strict_int: JSON ints only (bool/float/string rejected).
    assert_eq!(common::strict_int(&json!(5)), Some(5));
    assert_eq!(common::strict_int(&json!(5.0)), None);
    assert_eq!(common::strict_int(&json!(true)), None);
    assert_eq!(common::strict_int(&json!("5")), None);
    // nonneg_finite accepts numeric strings; strict variant does not.
    assert_eq!(common::nonneg_finite(Some(&json!("12.5"))), Some(12.5));
    assert_eq!(common::strict_nonneg_finite(Some(&json!("12.5"))), None);
    assert_eq!(common::nonneg_finite(Some(&json!(-1))), None);
    assert_eq!(common::nonneg_finite(Some(&json!(true))), None);
    assert_eq!(common::nonneg_finite(None), None);
    // coerce_count mirrors int(value or 0) clamped at zero.
    assert_eq!(common::coerce_count(Some(&json!(-3))), 0);
    assert_eq!(common::coerce_count(Some(&json!(7.9))), 7);
    assert_eq!(common::coerce_count(Some(&json!("42"))), 42);
    assert_eq!(
        common::coerce_count(Some(&json!("4.2"))),
        0,
        "float strings do not parse as ints"
    );
    assert_eq!(common::coerce_count(Some(&json!(true))), 1);
    assert_eq!(common::coerce_count(None), 0);
    // short_text mirrors str(value or "").strip()[:max].
    assert_eq!(common::short_text(Some(&json!(false)), 10), "");
    assert_eq!(common::short_text(Some(&json!(0)), 10), "");
    assert_eq!(
        common::short_text(Some(&json!("  hello world ")), 5),
        "hello"
    );
    assert_eq!(common::short_text(Some(&json!(12345)), 3), "123");
    // Canonical dumps sort keys; spaced/insertion variants keep order.
    let obj = json!({"b": 1, "a": 2});
    assert_eq!(common::canonical_json_compact(&obj), "{\"a\":2,\"b\":1}");
    assert_eq!(common::canonical_json_spaced(&obj), "{\"a\": 2, \"b\": 1}");
    assert_eq!(common::json_dumps_compact(&obj), "{\"b\":1,\"a\":2}");
    // Distinct strings: dedupe preserving order, capped by items and chars.
    let distinct = common::extract_distinct_strings(
        &[json!("x"), json!("y"), json!("x"), json!("toolongvalue")],
        2,
        4,
    );
    assert_eq!(distinct, vec!["x".to_owned(), "y".to_owned()]);
    let truncated = common::extract_distinct_strings(&[json!("abcdefghij")], 5, 3);
    assert_eq!(truncated, vec!["abc".to_owned()]);
}

#[test]
fn initiator_and_request_message_precedence_matrix() {
    let msg = |extra: Value| {
        let mut m = json!({"role": "user", "content": "hi"});
        m.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        m
    };
    assert_eq!(common::resolve_initiator(&msg(json!({}))), "human");
    assert_eq!(
        common::resolve_initiator(&msg(json!({"_initiator": "timer"}))),
        "timer"
    );
    assert_eq!(
        common::resolve_initiator(&msg(json!({"_initiator": "bogus"}))),
        "unknown"
    );
    assert_eq!(
        common::resolve_initiator(&msg(json!({"_initiator": 7}))),
        "unknown"
    );
    assert_eq!(
        common::resolve_initiator(&msg(json!({"origin": {"initiator": "swarm"}}))),
        "swarm"
    );
    assert_eq!(
        common::resolve_initiator(&msg(json!({"origin": {"initiator": "bogus"}}))),
        "unknown"
    );
    assert_eq!(
        common::resolve_initiator(&msg(json!({"origin": "text"}))),
        "unknown",
        "non-object origin is unknown, not human"
    );
    assert_eq!(common::resolve_initiator(&json!("junk")), "human");
    // Request-message precedence: meta flags beat steer; steer beats inbox.
    assert!(common::is_request_message(&msg(json!({}))));
    assert!(!common::is_request_message(&msg(json!({"_isMeta": true}))));
    assert!(!common::is_request_message(&msg(
        json!({"_isMeta": true, "_containsHumanSteer": true})
    )));
    assert!(common::is_request_message(&msg(
        json!({"_containsHumanSteer": true, "_isInboxInject": true})
    )));
    assert!(!common::is_request_message(&msg(
        json!({"_isInboxInject": true})
    )));
    assert!(!common::is_request_message(&msg(
        json!({"_sourceActor": "critic"})
    )));
    assert!(
        !common::is_request_message(&msg(json!({"_sourceActor": "critic", "_turnId": "t1"}))),
        "source actor gate precedes turn id"
    );
    assert!(common::is_request_message(&msg(
        json!({"_turnId": "t1", "_initiator": "timer"})
    )));
    assert!(!common::is_request_message(
        &json!({"role": "assistant", "content": "x"})
    ));
    // user_text joins text blocks only, ignoring other block types.
    let blocks = json!({"role": "user", "content": [
        {"type": "text", "text": "one"},
        {"type": "image_url", "image_url": {"url": "data:x"}},
        {"type": "text", "text": "two"},
        "junk",
    ]});
    assert_eq!(common::user_text(&blocks), "one\ntwo");
    assert_eq!(common::user_text(&json!({"content": 42})), "");
    assert!(!common::has_tool_calls(
        &json!({"role": "assistant", "content": "x"})
    ));
    assert!(common::has_tool_calls(
        &json!({"role": "assistant", "tool_calls": [call("c", "read_file")]})
    ));
    assert_eq!(tokens::usable_context(100, 10, 10), 80);
    assert_eq!(anchor::posix_normpath("/a//b/./c/"), "/a/b/c");
}
