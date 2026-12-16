//! Fifth-wave behavioral contracts: receipt builder branches (economics,
//! selection evidence, context budget, retention/recovery gating), the
//! L1 plan `*_with_log` wrappers, image-size probing across formats, and
//! routing bucket joining scope rules.

use std::collections::HashSet;

use serde_json::{json, Value};
use tofu_compaction::{
    context_ledger::{
        fallback_seal::{synthesize_deterministic_episode, synthesize_deterministic_era},
        l1_skeleton::build_l1_content_stub,
        ops::{parse as parse_op, LedgerOp},
        span_ledger::{
            ArchiveOrigin, EpisodeBlock, FrameId, LineageKey, SpanRecord, SpanRole, ToolCallSpec,
            TurnGroupId,
        },
        MemoryLedgerStore,
    },
    handoff, history, methods, orchestration_helpers, receipt, summary_policy, tokens,
    wave2_compact,
};

fn user(text: &str) -> Value {
    json!({"role": "user", "content": text})
}
fn assistant(text: &str) -> Value {
    json!({"role": "assistant", "content": text})
}
fn tool(name: &str, text: &str) -> Value {
    json!({"role": "tool", "name": name, "content": text})
}

// ── Receipt economics & selection details ────────────────────────────

#[test]
fn economics_details_normalizes_and_rounds() {
    assert_eq!(receipt::economics_details(None, 5), json!({}));
    assert_eq!(
        receipt::economics_details(Some(&json!("junk")), 5),
        json!({})
    );
    let details = receipt::economics_details(
        Some(&json!({
            "dropped_tokens": 1234, "cache_rewrite_tokens": 55,
            "summary_cost_tokens": 77, "payback_rounds": 2.34567,
            "payback_limit_rounds": 6.0, "pricing_source": "model_table",
            "pricing_known": true, "payback_policy": "warm",
            "rewrite_cost_usd": 0.1234567895, "summary_cost_usd": -1.0,
            "restored_context_reserve_tokens": 900,
            "candidate_measurement_scope": "compaction_result_plus_restore_reserve",
        })),
        -9,
    );
    assert_eq!(details["droppedTokens"], json!(1_234));
    assert_eq!(
        details["cacheReadTokens"],
        json!(0),
        "normalized cache read clamps at zero"
    );
    assert_eq!(details["cacheRewriteTokens"], json!(55));
    assert_eq!(details["summaryCostTokens"], json!(77));
    assert_eq!(
        details["paybackRounds"],
        json!(2.346),
        "rounded to 3dp ties-even"
    );
    assert_eq!(details["paybackLimitRounds"], json!(6.0));
    assert_eq!(details["pricingSource"], json!("model_table"));
    assert_eq!(details["pricingKnown"], json!(true));
    assert_eq!(details["paybackPolicy"], json!("warm"));
    assert_eq!(details["restoredContextReserveTokens"], json!(900));
    assert_eq!(
        details["cacheRewriteCostUsd"],
        json!(0.12345679),
        "usd rounded to 9dp ties-even"
    );
    assert_eq!(
        details["summaryCostUsd"],
        Value::Null,
        "negative money is unknown, never negative"
    );
    assert_eq!(details["costBasis"], json!("metered_api_equivalent"));
    // Infinite payback serializes as null, never a JSON-invalid infinity.
    let blind = receipt::economics_details(Some(&json!({"payback_rounds": "inf"})), 0);
    assert_eq!(blind["paybackRounds"], Value::Null);
    // Missing summary cost stays null (unknown, not zero).
    let bare = receipt::economics_details(Some(&json!({})), 0);
    assert_eq!(bare["summaryCostTokens"], Value::Null);
    assert_eq!(bare["droppedTokens"], json!(0));
}

#[test]
fn summary_selection_details_enforces_evidence_shapes_by_ranking() {
    let sel = |v: &Value| receipt::summary_selection_details(Some(v));
    // Resource-tier rankings require eligible>=1 and tier in 0..=5.
    let tiered = json!({
        "source": "Artificial Analysis", "metric": "intelligence", "match": "exact",
        "ranking": "subscription_resource_tier_then_cost_aa", "score": 42.5,
        "eligibleRoutes": 3, "resourceTier": 2, "qualityTier": "frontier",
    });
    let out = sel(&tiered);
    assert_eq!(out["score"], json!(42.5));
    assert_eq!(out["resourceTier"], json!(2));
    assert_eq!(out["eligibleRoutes"], json!(3));
    for drift in [
        json!({"source": "Artificial Analysis", "metric": "intelligence", "match": "exact",
               "ranking": "subscription_resource_tier_then_cost_aa", "score": 42.5,
               "eligibleRoutes": 0, "resourceTier": 2}),
        json!({"source": "Artificial Analysis", "metric": "intelligence", "match": "exact",
               "ranking": "subscription_resource_tier_then_cost_aa", "score": 42.5,
               "eligibleRoutes": 3, "resourceTier": 6}),
        json!({"source": "Wrong", "metric": "intelligence", "match": "exact",
               "ranking": "subscription_resource_tier_then_cost_aa", "score": 42.5,
               "eligibleRoutes": 3, "resourceTier": 2}),
        json!({"source": "Artificial Analysis", "metric": "intelligence", "match": "exact",
               "ranking": "subscription_resource_tier_then_cost_aa",
               "eligibleRoutes": 3, "resourceTier": 2}),
    ] {
        assert_eq!(
            sel(&drift),
            json!({}),
            "drifted selection evidence rejected: {drift}"
        );
    }
    // Admission-only evidence: routing_admission with no score is valid.
    let admission = json!({
        "source": "routing_admission", "metric": "text_capability", "match": "confirmed",
        "ranking": "authorized_resource_cost_then_aa", "eligibleRoutes": 1, "resourceTier": 0,
    });
    let out = sel(&admission);
    assert_eq!(out["score"], Value::Null);
    assert_eq!(out["eligibleRoutes"], json!(1));
    // Classic cost_asc_aa_desc requires exact AA evidence + fetchedAt gate.
    let classic = json!({
        "source": "Artificial Analysis", "metric": "intelligence", "match": "exact",
        "ranking": "cost_asc_aa_desc", "score": 55, "eligibleRoutes": 2,
        "fetchedAt": 123.0, "aaSlug": "fixture-model",
    });
    let out = sel(&classic);
    assert_eq!(out["score"], json!(55.0));
    assert_eq!(out["fetchedAt"], json!(123.0));
    let mut no_fetch = classic.clone();
    no_fetch["fetchedAt"] = json!("soon");
    let out = sel(&no_fetch);
    assert_eq!(
        out["fetchedAt"],
        Value::Null,
        "unparseable fetchedAt drops to null, not the string"
    );
    assert_eq!(sel(&json!("junk")), json!({}));
    assert_eq!(sel(&json!({})), json!({}));
}

#[test]
fn receipt_builder_gates_optional_sections_on_positive_evidence() {
    let bare = receipt::build_compaction_receipt(&json!({}));
    assert_eq!(bare["status"], "pending");
    assert_eq!(bare["trigger"], "force");
    assert_eq!(bare["continuation"]["format"], "none");
    assert!(
        bare.get("evidence").is_none(),
        "zero counts omit the evidence section"
    );
    assert!(bare.get("recovery").is_none());
    assert!(bare.get("execution").is_none());
    assert!(bare.get("contextBudget").is_none());

    let full = receipt::build_compaction_receipt(&json!({
        "status": "completed", "trigger": "window", "strategy": "turns",
        "summary_generated": true, "summary_text": "done",
        "summary_duration_ms": 12.6,
        "context_budget": {
            "contextWindowTokens": 200_000, "hardCeilingTokens": 150_000,
            "totalTokens": 160_000, "requestedOutputTokens": Value::Null,
            "decisionKind": "economic",
        },
        "summarized_messages": 7, "preserved_turns": 2, "folded_tool_rounds": 1,
        "retained_user_messages": 3,
        "recent_files": ["a.rs", "b.rs", "a.rs"],
        "evidence_retained_count": 4, "evidence_lost_count": 1,
        "reconcile_attempts": 2, "stripped_images": 1,
        "economics": {"dropped_tokens": 900, "pricing_known": true},
    }));
    assert_eq!(full["schemaVersion"], "tofu.compaction-receipt/v1");
    assert_eq!(
        full["summary"]["durationMs"],
        json!(13),
        "duration rounds ties-even, clamps >=0"
    );
    assert_eq!(
        full["contextBudget"]["reserveTokens"],
        json!(50_000),
        "window minus ceiling"
    );
    assert_eq!(
        full["contextBudget"]["renderedPromptTokens"],
        json!(160_000),
        "totalTokens alias"
    );
    assert_eq!(full["contextBudget"]["requestedOutputTokens"], Value::Null);
    assert_eq!(full["retention"]["summarizedMessages"], json!(7));
    assert_eq!(
        full["retention"]["recentFiles"],
        json!(["a.rs", "b.rs"]),
        "distinct, capped"
    );
    assert_eq!(full["evidence"]["retainedCount"], json!(4));
    assert_eq!(full["execution"]["reconcileAttempts"], json!(2));
    assert_eq!(full["recovery"]["strippedImages"], json!(1));
    assert_eq!(full["economics"]["droppedTokens"], json!(900));
    assert_eq!(full["economics"]["pricingKnown"], json!(true));
    // Empty economics object still attaches normalized defaults.
    let no_econ = receipt::build_compaction_receipt(&json!({"economics": {}}));
    assert_eq!(no_econ["economics"]["droppedTokens"], json!(0));
    assert_eq!(no_econ["economics"]["pricingKnown"], json!(false));
    // Duration coercion: garbage and negatives become 0, never negative;
    // bool true coerces through float(True)==1 like the Python original.
    for raw in [json!(-5), json!("abc")] {
        let r = receipt::build_compaction_receipt(&json!({"summary_duration_ms": raw}));
        assert_eq!(r["summary"]["durationMs"], json!(0));
    }
    let r = receipt::build_compaction_receipt(&json!({"summary_duration_ms": true}));
    assert_eq!(r["summary"]["durationMs"], json!(1));
}

// ── Methods with_log wrappers ────────────────────────────────────────

fn transcript_with_tools() -> Vec<Value> {
    vec![
        user("go"),
        assistant("step"),
        tool("read_file", &format!("old {}", "y".repeat(3_000))),
        assistant("step2"),
        tool("read_file", &format!("hot {}", "z".repeat(3_000))),
    ]
}

#[test]
fn with_log_wrappers_attach_level_only_when_they_act() {
    let msgs = transcript_with_tools();
    // drop_turns: no-op plan -> null log; real drop -> info.
    let noop = methods::plan_drop_turns_with_log(&msgs, &[], 0, false, "conv-123456789");
    assert_eq!(noop["logMessage"], Value::Null);
    assert_eq!(noop["logLevel"], Value::Null);
    let two_turns = vec![
        user("first"),
        assistant("a1"),
        user("second"),
        assistant("a2"),
    ];
    let dropped = methods::plan_drop_turns_with_log(&two_turns, &[(0, 2)], 0, false, "conv-1");
    assert_eq!(dropped["logLevel"], json!("info"));
    assert_eq!(dropped["droppedTurns"], json!(1));
    // hysteresis: below minimum -> debug skip message (never silent).
    let skipped =
        methods::plan_prune_with_hysteresis_with_log(&msgs, 10, 1_000_000, 10, 0, false, "conv-1");
    assert_eq!(skipped["logLevel"], json!("debug"));
    assert!(skipped["logMessage"].as_str().unwrap().contains("skipping"));
    let pruned =
        methods::plan_prune_with_hysteresis_with_log(&msgs, 10, 10, 10, 0, false, "conv-1");
    assert_eq!(pruned["logLevel"], json!("info"));
    // dedup/fold/adaptive/hermes: nulls when nothing mutates, info when they do.
    let dedup_msgs = vec![
        user("x"),
        assistant("r"),
        tool("read_file", "File: a.rs\nOLD"),
        assistant("r2"),
        tool("read_file", "File: a.rs\nNEW"),
    ];
    let dedup = methods::plan_latest_state_dedup_with_log(&dedup_msgs, 1, 0, false, "conv-1");
    assert_eq!(dedup["logLevel"], json!("info"));
    let fold_msgs = vec![
        user("s"),
        assistant("c"),
        tool("search_files", "File: a.rs:1 hit\nline\nline"),
        tool("search_files", "File: b.rs:2 latest"),
    ];
    let fold = methods::plan_fold_observations_with_log(&fold_msgs, 1, 10, 0, false, "conv-1");
    assert_eq!(fold["logLevel"], json!("info"));
    let adaptive = methods::plan_adaptive_hot_tail_with_log(&msgs, 10, 10, 0, false, "conv-1");
    assert_eq!(adaptive["logLevel"], json!("info"));
    let mut hermes_msgs = msgs.clone();
    hermes_msgs.push(assistant("step3"));
    hermes_msgs.push(tool("read_file", &format!("newest {}", "w".repeat(3_000))));
    let hermes = methods::plan_prune_hermes_with_log(&hermes_msgs, 10, 0, false, "conv-1");
    assert_eq!(hermes["logLevel"], json!("info"));
    // opencode below reclaim minimum -> debug; empty conv id logs as '?'.
    let oc = methods::plan_prune_opencode_with_log(&msgs, 0, false, "");
    assert_eq!(oc["logLevel"], json!("debug"));
    assert!(oc["logMessage"].as_str().unwrap().contains("conv=?"));
    // Empty transcript: wrappers that only log on action emit null logLevel;
    // opencode/hysteresis skip paths are verified explicitly.
    for (name, plan, expected_level) in [
        (
            "drop_turns",
            methods::plan_drop_turns_with_log(&[], &[], 0, false, "c"),
            Value::Null,
        ),
        (
            "hysteresis",
            methods::plan_prune_with_hysteresis_with_log(&[], 0, 0, 0, 0, false, "c"),
            json!("debug"),
        ),
        (
            "dedup",
            methods::plan_latest_state_dedup_with_log(&[], 1, 0, false, "c"),
            Value::Null,
        ),
        (
            "fold",
            methods::plan_fold_observations_with_log(&[], 1, 0, 0, false, "c"),
            Value::Null,
        ),
        (
            "adaptive",
            methods::plan_adaptive_hot_tail_with_log(&[], 0, 0, 0, false, "c"),
            Value::Null,
        ),
        (
            "hermes",
            methods::plan_prune_hermes_with_log(&[], 0, 0, false, "c"),
            Value::Null,
        ),
        (
            "opencode",
            methods::plan_prune_opencode_with_log(&[], 0, false, "c"),
            json!("debug"),
        ),
    ] {
        assert_eq!(
            plan["logLevel"], expected_level,
            "empty transcript {name} logLevel mismatch: {plan}"
        );
    }
}

#[test]
fn fold_fact_and_adaptive_tail_shapes() {
    // Search folds keep one sample match line; find/list compress to counts.
    let fact = methods::fold_fact(
        "grep_search",
        "src/a.rs:42:hit one\nsrc/b.rs:7:hit two\nsrc/c.rs:9:hit three",
    );
    assert!(fact.unwrap().contains("3 match line(s)"));
    let fact = methods::fold_fact("find_files", "a.rs\nb.rs\n").unwrap();
    assert!(fact.contains("2 path(s)"));
    assert_eq!(methods::fold_fact("run_command", "anything"), None);
    assert_eq!(
        methods::fold_fact("list_dir", ""),
        Some("[list_dir folded — 0 entr(y/ies) listed]".to_owned())
    );
    // Adaptive tail: everything inside the token budget stays verbatim.
    let msgs = transcript_with_tools();
    let plan = methods::plan_adaptive_hot_tail(&msgs, 1_000_000, 0, 0, false);
    assert!(
        plan["mutations"].as_array().unwrap().is_empty(),
        "huge budget protects all"
    );
    let tight = methods::plan_adaptive_hot_tail(&msgs, 1, 0, 0, false);
    let tight_muts = tight["mutations"].as_array().unwrap();
    let tight_idxs: Vec<usize> = tight_muts
        .iter()
        .map(|m| m["idx"].as_u64().unwrap() as usize)
        .collect();
    assert_eq!(
        tight_idxs,
        vec![2],
        "tight budget prunes cold tool result at idx 2 and preserves latest tool result at idx 4"
    );
    for m in tight_muts {
        assert!(
            m["newContent"].as_str().unwrap().contains("compacted"),
            "adaptive placeholders self-recognize"
        );
    }
}

// ── Image size probing ───────────────────────────────────────────────

fn data_url(raw: &[u8]) -> String {
    use base64::Engine as _;
    format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(raw)
    )
}

#[test]
fn data_url_image_size_parses_all_supported_formats_and_rejects_junk() {
    // GIF89a logical screen 320x200 little-endian.
    let mut gif = b"GIF89a".to_vec();
    gif.extend_from_slice(&320u16.to_le_bytes());
    gif.extend_from_slice(&200u16.to_le_bytes());
    gif.extend_from_slice(&[0xf0, 0, 0]);
    assert_eq!(
        tokens::data_url_image_size(&data_url(&gif)),
        Some((320, 200))
    );
    // WebP VP8X canvas 640x480 (stored minus one).
    let mut webp = b"RIFF".to_vec();
    webp.extend_from_slice(&30u32.to_le_bytes());
    webp.extend_from_slice(b"WEBPVP8X");
    webp.extend_from_slice(&10u32.to_le_bytes());
    webp.extend_from_slice(&[0, 0, 0, 0]);
    webp.extend_from_slice(&639u32.to_le_bytes()[..3]);
    webp.extend_from_slice(&479u32.to_le_bytes()[..3]);
    assert_eq!(
        tokens::data_url_image_size(&data_url(&webp)),
        Some((640, 480))
    );
    // WebP VP8L packed 14-bit dims minus one: (100-1) | (50-1)<<14.
    let mut vp8l = b"RIFF".to_vec();
    vp8l.extend_from_slice(&30u32.to_le_bytes());
    vp8l.extend_from_slice(b"WEBPVP8L");
    vp8l.extend_from_slice(&5u32.to_le_bytes());
    vp8l.push(0x2f);
    let packed = 99u32 | (49u32 << 14);
    vp8l.extend_from_slice(&packed.to_le_bytes());
    vp8l.extend_from_slice(&[0u8; 8]);
    assert_eq!(
        tokens::data_url_image_size(&data_url(&vp8l)),
        Some((100, 50))
    );
    // JPEG SOI + APP0 segment + SOF0 800x600.
    let mut jpg = vec![0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10];
    jpg.extend_from_slice(&[0u8; 14]);
    jpg.extend_from_slice(&[0xff, 0xc0, 0x00, 0x11, 0x08]);
    jpg.extend_from_slice(&600u16.to_be_bytes());
    jpg.extend_from_slice(&800u16.to_be_bytes());
    assert_eq!(
        tokens::data_url_image_size(&data_url(&jpg)),
        Some((800, 600))
    );
    // Truncated, zero-dimension, non-base64, and foreign payloads reject.
    assert_eq!(tokens::data_url_image_size(&data_url(b"\x89PNG")), None);
    let mut zero_png = b"\x89PNG\r\n\x1a\n".to_vec();
    zero_png.extend_from_slice(&13u32.to_be_bytes());
    zero_png.extend_from_slice(b"IHDR");
    zero_png.extend_from_slice(&0u32.to_be_bytes());
    zero_png.extend_from_slice(&10u32.to_be_bytes());
    assert_eq!(tokens::data_url_image_size(&data_url(&zero_png)), None);
    assert_eq!(tokens::data_url_image_size("data:text/plain,hello"), None);
    assert_eq!(
        tokens::data_url_image_size("https://example.com/x.png"),
        None
    );
    assert_eq!(tokens::data_url_image_size(""), None);
    // Build-context-policy passthrough shape.
    let policy = tokens::build_context_policy(1_000_000, 128_000, 8_000, 0.9);
    assert_eq!(policy["default_limit"], Value::Null);
    assert_eq!(policy["working_set_tokens"], json!(0));
    assert_eq!(policy["min_usable_ratio"], json!(0.7));
}

// ── Routing bucket joining ───────────────────────────────────────────

#[test]
fn routing_join_buckets_requires_exactly_one_identity_match_per_member() {
    let profile = |provider: &str, access: &str, offering: &str, model: &str| {
        json!({
            "enabled": true, "providerId": provider, "modelId": model,
            "provenance": {"source": "model_routing_v2", "identityState": "confirmed",
                           "ownerUserId": 7, "tenantId": "t1", "offeringId": offering,
                           "providerAccessId": access},
        })
    };
    let member = |slot: u64, provider: &str, offering: &str| {
        json!({
            "slotIdx": slot, "actualProvider": provider, "offeringId": offering,
            "ownerUserId": 7, "capabilities": ["text"], "billing": "token_api",
        })
    };
    let profiles = vec![
        profile("prov-a", "acc-a", "off-1", "model-x"),
        profile("prov-a", "acc-a", "off-2", "model-x"),
        profile("prov-b", "acc-b", "off-1", "model-x"),
    ];
    let groups = vec![
        json!({"pin": "prov-a", "model": "model-x", "members": [member(0, "prov-a", "off-1"), member(1, "prov-a", "off-2")]}),
        json!({"pin": "prov-b", "model": "model-x", "members": [member(0, "prov-b", "off-1")]}),
    ];
    let joined = orchestration_helpers::routing_join_buckets(
        &profiles,
        &groups,
        &json!(7),
        &json!("t1"),
        "",
        "",
        false,
        &HashSet::new(),
    );
    assert_eq!(joined.len(), 2);
    assert_eq!(joined[0]["scope"], json!(["prov-a", "acc-a", "token_api"]));
    assert_eq!(joined[0]["nativeOnly"], json!(false));
    assert_eq!(joined[0]["pairs"], json!([[0, 0], [1, 1]]));
    assert_eq!(joined[1]["scope"], json!(["prov-b", "acc-b", "token_api"]));

    // Mixed scopes: dropped by default, nativeOnly when explicitly allowed.
    let mixed_profiles = vec![
        profile("p1", "a1", "o1", "m"),
        profile("p2", "a2", "o1", "m"),
    ];
    let mixed_groups = vec![
        json!({"pin": "p1", "model": "m", "members": [member(0, "p1", "o1"), member(1, "p2", "o1")]}),
    ];
    assert!(orchestration_helpers::routing_join_buckets(
        &mixed_profiles,
        &mixed_groups,
        &json!(7),
        &json!("t1"),
        "",
        "",
        false,
        &HashSet::new()
    )
    .is_empty());
    let mixed = orchestration_helpers::routing_join_buckets(
        &mixed_profiles,
        &mixed_groups,
        &json!(7),
        &json!("t1"),
        "",
        "",
        true,
        &HashSet::new(),
    );
    assert_eq!(mixed.len(), 1);
    assert_eq!(mixed[0]["nativeOnly"], json!(true));

    // Ambiguous profile match (two profiles same identity) voids the group.
    let dup_profiles = vec![
        profile("p1", "a1", "o1", "m"),
        profile("p1", "a1", "o1", "m"),
    ];
    assert!(orchestration_helpers::routing_join_buckets(
        &dup_profiles,
        &mixed_groups[..1],
        &json!(7),
        &json!("t1"),
        "",
        "",
        true,
        &HashSet::new()
    )
    .is_empty());
    // Wrong owner and excluded capability void groups silently.
    assert!(orchestration_helpers::routing_join_buckets(
        &profiles,
        &groups,
        &json!(99),
        &json!("t1"),
        "",
        "",
        true,
        &HashSet::new()
    )
    .is_empty());
    let mut audio_member = member(0, "prov-a", "off-1");
    audio_member["capabilities"] = json!(["text", "audio"]);
    let audio_groups =
        vec![json!({"pin": "prov-a", "model": "model-x", "members": [audio_member]})];
    assert!(orchestration_helpers::routing_join_buckets(
        &profiles,
        &audio_groups,
        &json!(7),
        &json!("t1"),
        "",
        "",
        true,
        &HashSet::from(["audio".to_owned()])
    )
    .is_empty());
}

#[test]
fn structured_receipt_closed_taxonomy_covers_triggers_skips_fallbacks_and_failures() {
    // 1. Live context.rs shape: top-level summary_route + context_budget.hardCeiling/tokensBefore/tokensAfter.
    let native_auto = receipt::build_compaction_receipt(&json!({
        "trigger": "window",
        "status": "completed",
        "strategy": "turns",
        "implementation": "native",
        "mode": "turns",
        "summary_generated": true,
        "summary_text": "### Objective\nShip clean receipts",
        "summary_route": {
            "modelId": "claude-haiku",
            "providerId": "anthropic",
            "policy": "active_conversation_model",
            "reason": "auto_compaction",
        },
        "context_budget": {
            "tokensBefore": 120_000,
            "tokensAfter": 36_000,
            "hardCeiling": 150_000,
            "contextWindowTokens": 200_000,
        },
        "summarized_messages": 18,
        "preserved_turns": 3,
        "folded_tool_rounds": 4,
    }));
    assert_eq!(native_auto["reasonCode"], "window_threshold");
    assert_eq!(native_auto["phase"], "pre_turn");
    assert_eq!(native_auto["layer"], "L2");
    assert_eq!(native_auto["summary"]["route"]["modelId"], "claude-haiku");
    assert_eq!(native_auto["summary"]["route"]["providerId"], "anthropic");
    assert_eq!(native_auto["contextBudget"]["hardCeilingTokens"], 150_000);
    assert_eq!(native_auto["contextBudget"]["reserveTokens"], 50_000);
    assert_eq!(native_auto["tokenBreakdown"]["before"], 120_000);
    assert_eq!(native_auto["tokenBreakdown"]["after"], 36_000);
    assert_eq!(native_auto["tokenBreakdown"]["saved"], 84_000);
    assert_eq!(native_auto["tokenBreakdown"]["reductionPct"], 70.0);
    assert_eq!(native_auto["itemCounts"]["summarizedMessages"], 18);
    assert_eq!(native_auto["itemCounts"]["preservedTurns"], 3);
    assert_eq!(native_auto["itemCounts"]["foldedToolRounds"], 4);

    // 2. Skip / decline receipts map cleanly without leaking raw English phrases.
    let skipped = receipt::build_compaction_receipt(&json!({
        "trigger": "working_set",
        "status": "declined",
        "strategy": "unchanged",
        "outcome_reason": "Context compaction skipped — foldable history cannot repay the warm-cache rewrite.",
        "tokens_before": 90_000,
        "tokens_after": 90_000,
    }));
    assert_eq!(skipped["reasonCode"], "cache_negative");
    assert_eq!(skipped["layer"], "none");
    assert_eq!(skipped["tokenBreakdown"]["saved"], 0);

    // 3. Fallback & deterministic recovery receipts.
    let fallback = receipt::build_compaction_receipt(&json!({
        "trigger": "window",
        "status": "completed",
        "strategy": "selective_summary",
        "implementation": "deterministic_recovery_receipt",
        "summary_generated": false,
    }));
    assert_eq!(fallback["reasonCode"], "fallback_seal");

    let head_trunc = wave2_compact::compact_head_truncate_settlement(&json!({
        "adopted": true,
        "trigger": "dispatch_guard",
        "tokens_before": 180_000,
        "msgs_before": 24,
        "dropped_messages": 6,
        "meta_reason": "cache_negative",
        "messages": [{"role": "user", "content": "hi"}],
    }));
    assert_eq!(
        head_trunc["receipt"]["reasonCode"],
        "economic_declined_over_window"
    );
    assert_eq!(head_trunc["receipt"]["layer"], "recovery");
    assert_eq!(head_trunc["receipt"]["phase"], "mid_turn");
    assert_eq!(head_trunc["receipt"]["tokenBreakdown"]["before"], 180_000);
    assert_eq!(head_trunc["receipt"]["itemCounts"]["droppedMessages"], 6);

    // 4. Every failure code resolves deterministically from _summaryFailure or outcomeReason.
    let failed = receipt::build_compaction_receipt(&json!({
        "trigger": "manual",
        "status": "failed",
        "strategy": "unchanged",
        "summary_generated": false,
        "summary_usage": {
            "_summaryAttempts": [{
                "modelId": "m",
                "providerId": "p",
                "status": "failed",
                "providerReached": true
            }],
            "_summaryFailure": {
                "code": "summary_rate_limited",
                "statusCode": 429
            }
        }
    }));
    assert_eq!(failed["reasonCode"], "summary_rate_limited");
    assert_eq!(failed["phase"], "manual");

    // 5. Unknown free-form reason falls back cleanly to trigger or closed "unknown" code.
    let unknown_only = receipt::build_compaction_receipt(&json!({
        "trigger": "alien_future_trigger",
        "status": "pending",
        "strategy": "unknown_strategy",
        "outcome_reason": "some completely unmapped verbose error",
    }));
    assert!(receipt::CANONICAL_REASON_CODES
        .contains(&unknown_only["reasonCode"].as_str().unwrap_or("")));
    assert_eq!(unknown_only["reasonCode"], "unknown");
}

#[test]
fn summary_policy_emits_structured_reason_codes_across_all_branches() {
    let nothing = summary_policy::evaluate_preflight_full(
        50_000,
        0,
        &json!({}),
        2.0,
        &json!("cadence"),
        0,
        1_000,
        &json!({}),
        false,
        0.15,
        "",
        Some(false),
        "window",
        false,
        false,
    );
    assert_eq!(nothing["reasonCode"], "nothing_foldable");
    assert_eq!(nothing["resultMeta"]["reasonCode"], "nothing_foldable");

    let low_yield = summary_policy::evaluate_preflight(
        100_000,
        5_000,
        &json!({"dropped_tokens": 5_000, "payback_rounds": 1.0, "pricing_known": true}),
        2.0,
        &json!("cadence"),
        0,
        500,
        &json!({}),
        false,
        0.20,
    );
    assert_eq!(low_yield["reasonCode"], "low_yield");

    let unverified = summary_policy::evaluate_preflight(
        100_000,
        40_000,
        &json!({"dropped_tokens": 40_000, "payback_rounds": 1.0, "pricing_known": false}),
        2.0,
        &json!("cadence"),
        0,
        500,
        &json!({}),
        true,
        0.10,
    );
    assert_eq!(unverified["reason"], "cache_negative");
    assert_eq!(unverified["reasonCode"], "pricing_unverified");

    let force_plan = summary_policy::force_trigger_plan(
        None, None, false, 120_000, 180_000, 120_000, 125_000, None, 0.3,
    );
    assert_eq!(force_plan["trigger"], "working_set");
    assert_eq!(force_plan["reasonCode"], "working_set_budget");

    let init_deferred = wave2_compact::compact_init_context(
        &[json!({
            "role": "assistant",
            "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "read_file", "arguments": "{}"}}]
        })],
        "conv-1",
        "",
        200_000,
        16_000,
        8_000,
        0.3,
        16,
        None,
        None,
        None,
        "",
        8,
    );
    assert_eq!(init_deferred["deferred"], true);
    assert_eq!(init_deferred["reasonCode"], "open_tool_batch");
}

#[test]
fn ledger_mirror_episode_archive_emits_canonical_structured_receipt() {
    let mut store = MemoryLedgerStore::new("tenant-1");
    let append_payload = json!({
        "user_id": 7,
        "conversation_id": "conv-mirror",
        "created_at_ms": 1_000,
        "b_hist_tokens": 100_000,
        "spans": [
            {"role": "user", "content_text": "Audit packages/tofu-compaction/src/receipt.rs"},
            {"role": "assistant", "content_text": "Audited receipt builder and fixed top-level route handling."}
        ]
    });
    let append_op: LedgerOp = parse_op(
        "turn.ledger.append_group",
        append_payload.as_object().expect("obj"),
        7,
    )
    .expect("parse append")
    .expect("append op");
    append_op.execute_on(&mut store).expect("append ok");

    let seal_payload = json!({
        "user_id": 7,
        "conversation_id": "conv-mirror",
        "expected_prev_sealed_seq": 0,
        "covered_seq_range": [1, 2],
        "fallback_deterministic": true,
        "b_hist_tokens": 100_000
    });
    let seal_op: LedgerOp = parse_op(
        "turn.compaction.seal_episode",
        seal_payload.as_object().expect("obj"),
        7,
    )
    .expect("parse seal")
    .expect("seal op");
    seal_op.execute_on(&mut store).expect("seal ok");

    assert_eq!(store.archive_mirrors().len(), 1);
    let mirror = store.archive_mirrors().values().next().expect("mirror");
    let receipt_val: Value = serde_json::from_slice(&mirror.receipt_json).expect("receipt json");
    // Legacy keys remain intact.
    assert_eq!(receipt_val["schema_version"], "tofu.episode-seal/v1");
    assert_eq!(receipt_val["origin"], "deterministic_fallback");
    // Canonical structured fields are populated cleanly.
    assert_eq!(
        receipt_val["schemaVersion"],
        receipt::COMPACTION_RECEIPT_SCHEMA_VERSION
    );
    assert_eq!(receipt_val["status"], "completed");
    assert_eq!(receipt_val["trigger"], "episode_seal");
    assert_eq!(receipt_val["reasonCode"], "fallback_seal");
    assert_eq!(receipt_val["strategy"], "fallback_seal");
    assert_eq!(receipt_val["layer"], "L2");
    assert_eq!(receipt_val["phase"], "background");
    assert_eq!(receipt_val["itemCounts"]["archivedSpans"], 2);
    assert!(
        receipt_val["tokenBreakdown"]["before"]
            .as_u64()
            .unwrap_or(0)
            > 0
    );
}

#[test]
fn fallback_seal_and_l1_stub_and_history_dedup_eliminate_boilerplate_duplication() {
    // 1. Meta user spans do not pollute fallback episode narrative; duplicate tool calls/errors dedup.
    let meta_span = SpanRecord {
        owner_user_id: 1,
        seq_no: 1,
        frame_id: FrameId(0),
        turn_group_id: TurnGroupId(1),
        role: SpanRole::User,
        is_meta: true,
        reasoning_blocks: Vec::new(),
        content_text: "<system_turn_context>ephemeral noise</system_turn_context>".into(),
        content_bytes: None,
        images: Vec::new(),
        videos: Vec::new(),
        l0_recalled_attachment: None,
        content_sha256: [1; 32],
        tool_calls: Vec::new(),
        lineage_key: LineageKey::TurnContext,
        raw_token_cost: 20,
        l1_stub_text: "<system_turn_context>ephemeral noise</system_turn_context>".into(),
        l1_token_cost: 20,
        created_at_ms: 1,
    };
    let mut real_user = meta_span.clone();
    real_user.seq_no = 2;
    real_user.is_meta = false;
    real_user.lineage_key = LineageKey::None;
    real_user.content_text =
        "Redesign frontend/src/features/compaction-snapshot.ts and styles.css".into();
    real_user.l1_stub_text = real_user.content_text.clone();

    let mut asst = real_user.clone();
    asst.seq_no = 3;
    asst.role = SpanRole::Assistant;
    asst.content_text.clear();
    asst.l1_stub_text.clear();
    asst.tool_calls = vec![
        ToolCallSpec {
            id: "c1".into(),
            name: "edit_file".into(),
            arguments_json:
                r#"{"edits":[{"path":"frontend/src/features/compaction-snapshot.ts"}]}"#.into(),
            arguments_l1_json:
                r#"{"edits":[{"path":"frontend/src/features/compaction-snapshot.ts"}]}"#.into(),
        },
        ToolCallSpec {
            id: "c2".into(),
            name: "edit_file".into(),
            arguments_json:
                r#"{"edits":[{"path":"frontend/src/features/compaction-snapshot.ts"}]}"#.into(),
            arguments_l1_json:
                r#"{"edits":[{"path":"frontend/src/features/compaction-snapshot.ts"}]}"#.into(),
        },
    ];

    let mut err1 = real_user.clone();
    err1.seq_no = 4;
    err1.role = SpanRole::ToolResult {
        tool_call_id: "c1".into(),
        tool_name: "run_command".into(),
        is_error: true,
    };
    err1.l1_stub_text = "error: compilation failed".into();
    let mut err2 = err1.clone();
    err2.seq_no = 5;

    let ep = synthesize_deterministic_episode(
        1,
        FrameId(0),
        (1, 5),
        &[meta_span.clone(), real_user, asst, err1, err2],
    );
    assert!(!ep.objective_narrative.contains("ephemeral noise"));
    assert!(ep.objective_narrative.contains("compaction-snapshot.ts"));
    assert!(ep
        .touched_files_and_symbols
        .contains(&"styles.css".to_owned()));
    assert_eq!(
        ep.unresolved_threads.len(),
        1,
        "duplicate errors deduplicated"
    );

    // 2. Era milestone deduplication across episodes.
    let ep_dup = |id: u64| EpisodeBlock {
        episode_id: id,
        frame_id: FrameId(0),
        covered_seq_range: (id * 2, id * 2 + 1),
        objective_narrative: format!("ep {id}"),
        pinned_decisions: vec!["Keep Rust-only workspace".into()],
        rejected_alternatives: Vec::new(),
        touched_files_and_symbols: Vec::new(),
        unresolved_threads: Vec::new(),
        anchor_terms: Vec::new(),
        token_cost: 50,
        origin: ArchiveOrigin::AsyncModelSummary,
    };
    let era =
        synthesize_deterministic_era(1, FrameId(0), (1, 3), &[ep_dup(1), ep_dup(2), ep_dup(3)]);
    assert_eq!(era.global_milestones.len(), 1);

    // 3. L1 single-line oversized JSON takes non-overlapping head and tail; 5-line oversized omits duplicate tail.
    let role = SpanRole::ToolResult {
        tool_call_id: "c1".into(),
        tool_name: "fetch".into(),
        is_error: false,
    };
    let single_line = format!("START-{}-END", "a".repeat(2_000));
    let single_stub = build_l1_content_stub(1, &role, &single_line, &[0x22; 32]);
    assert!(single_stub.contains("START-"));
    assert!(single_stub.contains("--- TAIL ---"));
    assert!(single_stub.contains("-END"));

    let short_lines = (0..5)
        .map(|i| format!("line-{i}: {}", "b".repeat(180)))
        .collect::<Vec<_>>()
        .join("\n");
    let short_stub = build_l1_content_stub(2, &role, &short_lines, &[0x33; 32]);
    assert!(short_stub.contains("--- HEAD ---"));
    assert!(!short_stub.contains("--- TAIL ---"));

    // 4. History collector deduplicates repeated user requests while preserving opening_request first.
    let msgs = vec![
        json!({"role": "user", "content": "Ship Track 8"}),
        json!({"role": "user", "content": "Ship Track 8"}),
        json!({"role": "user", "content": "Fix i18n"}),
        json!({"role": "user", "content": "Fix i18n"}),
    ];
    let entries = history::collect_history_entries(&msgs, Some(0), 4096, 8);
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0]["kind"], "opening_request");
    assert_eq!(entries[0]["content"], "Ship Track 8");
    assert_eq!(entries[1]["content"], "Fix i18n");

    // 5. Handoff strips accidental nested <compaction_handoff> envelope.
    let wrapped = format!(
        "<compaction_handoff>\n{}\n\n### Objective\nClean handoff\n</compaction_handoff>",
        handoff::HANDOFF_GUIDANCE
    );
    let msg =
        handoff::make_compaction_handoff(&wrapped, "pre_turn", None, "", "").expect("handoff");
    let content = msg["content"].as_str().unwrap_or("");
    assert_eq!(content.matches("<compaction_handoff>").count(), 1);
    assert_eq!(content.matches("</compaction_handoff>").count(), 1);
    assert!(content.contains("### Objective\nClean handoff"));
}
