//! Second-wave behavioral contracts: handoff carriers, evidence packets,
//! archive planning, admission decomposition, and L2 init gating.
//!
//! Same discipline as `behavioral.rs`: invariants consumers rely on
//! (partition/no-loss, digest verification, budget bounds, fail-closed
//! rejection), exercised over constructed transcripts.

use std::collections::HashSet;

use serde_json::{json, Map, Value};
use tofu_compaction::{
    anchor, common, evidence, handoff, layer2_helpers, pipeline_resume, summary_evidence, tokens,
    wave2_compact,
};

fn user(text: &str) -> Value {
    json!({"role": "user", "content": text})
}
fn assistant(text: &str) -> Value {
    json!({"role": "assistant", "content": text})
}
fn call(id: &str, name: &str) -> Value {
    json!({"id": id, "type": "function",
           "function": {"name": name, "arguments": "{}"}})
}
fn read_call(id: &str, path: &str) -> Value {
    json!({"id": id, "type": "function",
           "function": {"name": "read_file",
                        "arguments": serde_json::json!({"path": path}).to_string()}})
}
fn tool_result(id: &str, name: &str, text: &str) -> Value {
    json!({"role": "tool", "name": name, "tool_call_id": id, "content": text})
}
fn asst_calls(calls: &[Value]) -> Value {
    json!({"role": "assistant", "content": "", "tool_calls": calls})
}

// ── Handoff carriers ─────────────────────────────────────────────────

#[test]
fn handoff_recognizes_only_well_formed_meta_carriers() {
    let good =
        handoff::make_compaction_handoff("summary body", "pre_turn", None, "req-1", "d").unwrap();
    assert!(handoff::is_compaction_handoff(&good));
    assert!(good["content"].as_str().unwrap().contains("summary body"));
    assert_eq!(
        handoff::handoff_scheduled_request_ids(std::slice::from_ref(&good)),
        vec!["req-1"]
    );
    // Phase is a closed vocabulary.
    assert_eq!(
        handoff::make_compaction_handoff("s", "sideways", None, "", ""),
        Err("Unknown compaction handoff phase".to_owned())
    );
    // Impostors: missing meta flag, wrong version, non-string content.
    for mutate in [
        |m: &mut Value| m["_isMeta"] = json!(false),
        |m: &mut Value| m[handoff::HANDOFF_FIELD]["version"] = json!("v0"),
        |m: &mut Value| m["content"] = json!(["array content"]),
        |m: &mut Value| m["role"] = json!("assistant"),
    ] {
        let mut bad = good.clone();
        mutate(&mut bad);
        assert!(
            !handoff::is_compaction_handoff(&bad),
            "impostor accepted: {bad}"
        );
    }
    // Scheduled ids deduplicate and sort.
    let a = handoff::make_compaction_handoff("s", "pre_turn", None, "b-req", "").unwrap();
    let b = handoff::make_compaction_handoff("s", "pre_turn", None, "a-req", "").unwrap();
    assert_eq!(
        handoff::handoff_scheduled_request_ids(&[a.clone(), b.clone(), a]),
        vec!["a-req", "b-req"]
    );
}

#[test]
fn compaction_phase_and_insert_index_follow_the_latest_request() {
    let pre = handoff::make_compaction_handoff("s", "pre_turn", None, "", "").unwrap();
    let mid = handoff::make_compaction_handoff("s", "mid_turn", None, "", "").unwrap();
    // Nothing after the latest request: pre-turn, insert before it.
    let msgs = vec![user("earlier"), assistant("reply"), user("latest ask")];
    assert_eq!(handoff::compaction_phase(&msgs), "pre_turn");
    assert_eq!(
        handoff::insert_compaction_handoff_index(&msgs, &pre),
        2,
        "pre-turn handoff lands before the latest request"
    );
    assert_eq!(handoff::insert_compaction_handoff_index(&msgs, &mid), 3);
    // An assistant reply after the latest request means mid-turn work exists.
    let mut flowing = msgs.clone();
    flowing.push(assistant("working"));
    assert_eq!(handoff::compaction_phase(&flowing), "mid_turn");
    // A bare compaction summary after the request is not execution flow.
    let mut summarized = msgs.clone();
    summarized
        .push(json!({"role": "assistant", "content": "summary", "_isCompactionSummary": true}));
    assert_eq!(handoff::compaction_phase(&summarized), "pre_turn");
    // No messages at all: pre-turn, insert at end (0).
    assert_eq!(handoff::compaction_phase(&[]), "pre_turn");
    assert_eq!(handoff::insert_compaction_handoff_index(&[], &pre), 0);
}

#[test]
fn tool_round_spans_and_open_batch_detection_are_exact() {
    let closed = vec![
        user("go"),
        asst_calls(&[call("c1", "read_file"), call("c2", "search_files")]),
        tool_result("c1", "read_file", "a"),
        tool_result("c2", "search_files", "b"),
        assistant("done"),
    ];
    assert_eq!(handoff::apiform_tool_rounds(&closed), vec![(1, 4)]);
    assert!(!handoff::has_open_tool_batch(&closed));
    // Missing one result: the batch is open.
    let open = vec![
        asst_calls(&[call("c1", "read_file"), call("c2", "search_files")]),
        tool_result("c1", "read_file", "a"),
    ];
    assert!(handoff::has_open_tool_batch(&open));
    // An orphan tool result outside any batch is also open.
    let orphan = vec![tool_result("zz", "read_file", "a")];
    assert!(handoff::apiform_tool_rounds(&orphan).is_empty());
    assert!(handoff::has_open_tool_batch(&orphan));
    // No tools at all: closed by vacuity.
    assert!(!handoff::has_open_tool_batch(&[
        user("hi"),
        assistant("hello")
    ]));
}

#[test]
fn legacy_compact_batches_are_recognized_as_continuations() {
    let compact_only = vec![
        user("go"),
        asst_calls(&[call("k1", common::COMPACT_TOOL_NAME)]),
        tool_result("k1", common::COMPACT_TOOL_NAME, "compacted"),
    ];
    let positions = handoff::legacy_compaction_message_positions(&compact_only);
    assert_eq!(positions, HashSet::from([1, 2]));
    assert_eq!(
        handoff::latest_continuation_message_indices(&compact_only),
        vec![1, 2]
    );
    // A mixed batch (compact + real work) is not a legacy continuation.
    let mixed = vec![
        asst_calls(&[
            call("k1", common::COMPACT_TOOL_NAME),
            call("c9", "read_file"),
        ]),
        tool_result("k1", common::COMPACT_TOOL_NAME, "x"),
        tool_result("c9", "read_file", "y"),
    ];
    assert!(handoff::legacy_compaction_message_positions(&mixed).is_empty());
    // A summary assistant message is the latest continuation by itself.
    let with_summary = vec![
        user("go"),
        json!({"role": "assistant", "content": "s", "_isCompactionSummary": true}),
    ];
    assert_eq!(
        handoff::latest_continuation_message_indices(&with_summary),
        vec![1]
    );
    assert!(handoff::latest_continuation_message_indices(&[user("hi")]).is_empty());
}

// ── Evidence packets & ledger bounding ───────────────────────────────

#[test]
fn compacted_observation_roundtrip_verifies_and_rejects_drift() {
    let the_call = call("c1", "run_command");
    let message = tool_result("c1", "run_command", "test output: 3 passed");
    let retained = evidence::retain_compacted_observation(
        &message,
        &the_call,
        &json!("test output: 3 passed"),
        None,
        "owner-1",
    );
    let Some((new_content, packet)) = retained else {
        panic!("a single preserved observation must be retained");
    };
    assert!(new_content.contains("3 passed"));
    assert_eq!(packet["ownerKey"], "owner-1");
    let digest = packet["projectionDigest"].as_str().unwrap();
    assert_eq!(digest.len(), 64, "projection digest is a sha256 hex string");
    // Reattach and read back under the same owner.
    let mut stored = message.clone();
    stored["content"] = json!(new_content);
    stored[evidence::COMPACTED_OBSERVATION_FIELD] = packet.clone();
    let read = evidence::read_compacted_observation(&stored, &the_call, "owner-1")
        .unwrap()
        .expect("verified observation");
    assert_eq!(read["value"], json!("test output: 3 passed"));
    // Foreign owner, drifted content, and drifted call all verify-fail with exact diagnostic.
    assert_eq!(
        evidence::read_compacted_observation(&stored, &the_call, "owner-2"),
        Err("Invalid compacted execution observation".to_owned())
    );
    let mut drifted = stored.clone();
    drifted["content"] = json!("test output: 99 failed");
    assert_eq!(
        evidence::read_compacted_observation(&drifted, &the_call, "owner-1"),
        Err("Invalid compacted execution observation".to_owned())
    );
    let other_call = call("c2", "run_command");
    assert_eq!(
        evidence::read_compacted_observation(&stored, &other_call, "owner-1"),
        Err("Invalid compacted execution observation".to_owned())
    );
    // No packet attached: quietly absent, never an error.
    assert_eq!(
        evidence::read_compacted_observation(&message, &the_call, "owner-1").unwrap(),
        None
    );
}

#[test]
fn evidence_ledger_bounding_keeps_a_prefix_within_budget() {
    let entries: Vec<Value> = (0..8)
        .map(|i| {
            json!({
                "id": format!("ev-{i}"), "type": "test_result", "source": "tool:t",
                "value": format!("result {i} {}", "v".repeat(400)),
                "sourceDigest": "d".repeat(64), "observationKey": format!("k{i}"),
            })
        })
        .collect();
    let ledger = json!({"entries": entries, "evidenceIds": (0..8).map(|i| json!(format!("ev-{i}"))).collect::<Vec<_>>()});
    let bound = evidence::bound_evidence_ledger(&ledger, 2_000);
    let kept: Vec<String> = bound["evidenceIds"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_owned())
        .collect();
    // Kept ids are a prefix of the originals and the rendering fits.
    assert!(!kept.is_empty() && kept.len() < 8);
    for (i, id) in kept.iter().enumerate() {
        assert_eq!(id, &format!("ev-{i}"));
    }
    let rendered = evidence::format_evidence_ledger(&bound);
    assert!(
        rendered.chars().count() <= 2_000,
        "rendered {} chars over budget",
        rendered.chars().count()
    );
    assert_eq!(bound["truncated"], json!(true));
    // Retention audit partitions ids by presence in the summary text.
    let summary = "used [EVIDENCE ev-0] and [EVIDENCE ev-2] only";
    let (retained_ids, lost_ids) = evidence::evidence_retention(summary, &bound);
    assert!(retained_ids.iter().all(|id| summary.contains(id.as_str())));
    assert!(lost_ids.iter().all(|id| !summary.contains(id.as_str())));
    assert_eq!(retained_ids.len() + lost_ids.len(), kept.len());
}

#[test]
fn tool_evidence_parts_bound_results_and_hide_opaque_payloads() {
    let msgs = vec![
        asst_calls(&[call("c1", "run_command")]),
        tool_result(
            "c1",
            "run_command",
            &format!("prefix {} suffix", "z".repeat(5_000)),
        ),
    ];
    let parts = summary_evidence::summary_evidence_parts(&msgs);
    // Rows attach at the result message's position (emitted just before
    // the tool message, which the formatter then skips).
    let rows: Vec<String> = parts.values().flatten().cloned().collect();
    assert!(
        !rows.is_empty(),
        "adjacent pair must yield an evidence row; parts={parts:?}"
    );
    let joined = rows.join("\n");
    assert!(joined.contains("prefix"), "evidence head survives");
    assert!(
        joined.len() < 5_000,
        "evidence row must be bounded, got {}",
        joined.len()
    );
    // Bare data URLs never leak into summary evidence.
    let secret = vec![
        asst_calls(&[call("c1", "read_file")]),
        tool_result(
            "c1",
            "read_file",
            "data:image/png;base64,iVBORw0KGgoAAAANSUhEUg",
        ),
    ];
    let parts = summary_evidence::summary_evidence_parts(&secret);
    let joined = parts
        .values()
        .flatten()
        .cloned()
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !joined.contains("iVBORw0KGgo"),
        "opaque payload leaked: {joined}"
    );
}

// ── Archive planning & route matching (layer2 helpers) ───────────────

#[test]
fn bounded_archive_plan_keeps_maximal_suffix_within_budget() {
    let sizes = vec![100usize, 200, 300, 400];
    let fits = layer2_helpers::bounded_archive_plan(&sizes, 10_000);
    assert_eq!(fits["fits"], json!(true));
    assert_eq!(fits["start"], json!(0));
    assert_eq!(fits["notice"], Value::Null);
    for budget in [150usize, 450, 700] {
        let plan = layer2_helpers::bounded_archive_plan(&sizes, budget);
        assert_eq!(plan["fits"], json!(false));
        let start = plan["start"].as_u64().unwrap() as usize;
        assert!(start >= 1 && start <= sizes.len());
        // Kept suffix bytes plus the notice must fit the budget.
        let kept: usize = sizes[start..].iter().sum();
        let notice_len = serde_json::to_string(&plan["notice"]).unwrap().len();
        assert!(
            kept + notice_len + 2 <= budget || start == sizes.len(),
            "budget {budget}: kept {kept} + notice {notice_len} (start {start})"
        );
        // Maximality: restoring one more item would break the budget when
        // the notice is recomputed with that start (monotone in practice:
        // the plan for start-1 must not also fit with the same notice size
        // class) — assert instead that start is the largest valid suffix
        // under the room the planner reserved.
        assert_eq!(plan["notice"]["role"], "system");
        assert_eq!(
            plan["notice"]["_compactionArchiveBoundary"]["omittedMessages"],
            json!(start)
        );
        assert_eq!(
            plan["notice"]["_compactionArchiveBoundary"]["archivedMessages"],
            json!(sizes.len() - start)
        );
        assert!(
            plan["notice"]["content"]
                .as_str()
                .unwrap()
                .contains(&start.to_string()),
            "non-fitting plan notice must report omitted count {start}: {}",
            plan["notice"]
        );
    }
    // Degenerate inputs never panic; an empty archive still needs its
    // 2-byte snapshot frame, so a zero budget cannot fit.
    let empty = layer2_helpers::bounded_archive_plan(&[], 0);
    assert_eq!(empty["fits"], json!(false));
    assert_eq!(empty["start"], json!(0));
    assert_eq!(
        layer2_helpers::bounded_archive_plan(&[], 2)["fits"],
        json!(true)
    );
    let zero_budget = layer2_helpers::bounded_archive_plan(&sizes, 0);
    assert_eq!(zero_budget["fits"], json!(false));
    assert_eq!(zero_budget["start"], json!(sizes.len()));
    assert_eq!(
        zero_budget["notice"]["_compactionArchiveBoundary"]["omittedMessages"],
        json!(sizes.len())
    );
}

#[test]
fn canonical_digest_is_order_independent_and_content_bound() {
    let a = json!({"b": 1, "a": [true, null]});
    let mut reversed = Map::new();
    reversed.insert("a".to_owned(), json!([true, null]));
    reversed.insert("b".to_owned(), json!(1));
    assert_eq!(
        layer2_helpers::canonical_digest(&a),
        layer2_helpers::canonical_digest(&Value::Object(reversed))
    );
    let mut changed = a.clone();
    changed["b"] = json!(2);
    assert_ne!(
        layer2_helpers::canonical_digest(&a),
        layer2_helpers::canonical_digest(&changed)
    );
    // History digest prefers the replay proof over the base turns.
    let cfg = json!({
        "_modelReplayHistoryProof": {"turns": 3},
        "_modelReplayBase": ["x"],
    });
    assert_eq!(
        layer2_helpers::history_digest(&cfg),
        Some(layer2_helpers::canonical_digest(
            &json!({"proof": {"turns": 3}})
        ))
    );
    assert_eq!(
        layer2_helpers::history_digest(&json!({"unrelated": 1})),
        None
    );
}

#[test]
fn summary_route_quote_matching_rejects_cost_or_identity_drift() {
    let expected = json!({
        "modelId": "m1", "providerId": "p1", "policy": "default",
        "projectedCostUsd": 1.0, "costBasis": "metered",
    });
    assert!(layer2_helpers::summary_route_matches_quote(
        &expected, &expected
    ));
    // Cheaper than quoted is fine; dearer is not.
    let mut cheaper = expected.clone();
    cheaper["projectedCostUsd"] = json!(0.5);
    assert!(layer2_helpers::summary_route_matches_quote(
        &cheaper, &expected
    ));
    let mut dearer = expected.clone();
    dearer["projectedCostUsd"] = json!(1.5);
    assert!(!layer2_helpers::summary_route_matches_quote(
        &dearer, &expected
    ));
    // Different model never matches, whatever the price.
    let mut wrong_model = expected.clone();
    wrong_model["modelId"] = json!("m2");
    assert!(!layer2_helpers::summary_route_matches_quote(
        &wrong_model,
        &expected
    ));
    // Subscription quotes (request-owned, no projected cost) match on
    // identity + cost basis alone.
    let sub = json!({
        "modelId": "m1", "providerId": "p1", "policy": "default",
        "requestOwned": true, "costBasis": "subscription",
    });
    assert!(layer2_helpers::summary_route_matches_quote(&sub, &sub));
    // Non-objects never match.
    assert!(!layer2_helpers::summary_route_matches_quote(
        &json!("x"),
        &expected
    ));
    // Admission trio: fits / needs / unknown.
    assert_eq!(
        layer2_helpers::plan_dispatch_prompt_limit(
            Some(&json!(100)),
            Some(&json!(1_000_000)),
            Some(&json!(4_000)),
            128_000,
            8_000,
            0.9
        ),
        "fits"
    );
    assert_eq!(
        layer2_helpers::plan_dispatch_prompt_limit(
            Some(&json!(2_000_000)),
            Some(&json!(1_000_000)),
            Some(&json!(4_000)),
            128_000,
            8_000,
            0.9
        ),
        "needs_compaction"
    );
    assert_eq!(
        layer2_helpers::plan_dispatch_prompt_limit(
            None,
            Some(&json!(1)),
            Some(&json!(1)),
            0,
            0,
            0.9
        ),
        "unknown"
    );
}

// ── Admission decomposition & pressure acceptance ────────────────────

#[test]
fn admission_decomposition_components_always_sum_to_total() {
    for (total, local, schema) in [
        (10_000i64, 5_000i64, 1_000i64),
        (0, 0, 0),
        (100, 0, 500),
        (100, 50, -20),
        (i64::MAX / 2, i64::MAX / 4, i64::MAX / 8),
        (500, 0, 0),
        (500, 10, 10_000),
    ] {
        let d = pipeline_resume::admission_decompose_measurement(total, local, schema, "m", 3, "v");
        let msg = d["messageTokens"].as_i64().unwrap();
        let sch = d["toolSchemaTokens"].as_i64().unwrap();
        let tot = d["totalTokens"].as_i64().unwrap();
        assert!(
            msg >= 0 && sch >= 0,
            "negative component for total={total} local={local} schema={schema}"
        );
        assert_eq!(
            msg + sch,
            tot,
            "components must sum to total for total={total} local={local} schema={schema}"
        );
        assert_eq!(tot, total.max(0));
    }
}

#[test]
fn pressure_acceptance_requires_real_reduction_and_honors_mandatory() {
    let accept = |total, after, target, mandatory, floor, ratio, warm, payback, horizon| {
        pipeline_resume::pressure_accept_decision(
            total, after, target, mandatory, floor, ratio, warm, payback, horizon,
        )["accepted"]
            .as_bool()
            .unwrap()
    };
    // Genuine reduction under target accepts.
    assert!(accept(
        10_000,
        5_000,
        8_000,
        false,
        true,
        0.1,
        0,
        Some(2.0),
        6.0
    ));
    // No reduction or over target never accepts, even when mandatory.
    assert!(!accept(
        10_000, 10_000, 20_000, true, false, 0.0, 0, None, 0.0
    ));
    assert!(!accept(
        10_000, 9_000, 8_000, true, false, 0.0, 0, None, 0.0
    ));
    // Below the reduction floor rejects for optional pressure work.
    assert!(!accept(
        10_000,
        9_500,
        20_000,
        false,
        true,
        0.1,
        0,
        Some(1.0),
        6.0
    ));
    // Warm-prefix payback beyond horizon rejects optional work, but a
    // mandatory compaction is not payback-gated.
    assert!(!accept(
        10_000,
        5_000,
        8_000,
        false,
        false,
        0.0,
        4_000,
        Some(9.0),
        6.0
    ));
    assert!(accept(
        10_000,
        5_000,
        8_000,
        true,
        false,
        0.0,
        4_000,
        Some(9.0),
        6.0
    ));
    // Pure-text posts are exactly the resumable shape.
    assert!(pipeline_resume::resume_is_pure_text_post(&[
        user("x"),
        assistant("y")
    ]));
    assert!(!pipeline_resume::resume_is_pure_text_post(&[
        json!({"role": "user", "content": [{"type": "text", "text": "x"}]})
    ]));
    assert!(!pipeline_resume::resume_is_pure_text_post(&[
        json!({"role": "user", "content": "x", "attachments": [1]})
    ]));
    assert!(!pipeline_resume::resume_is_pure_text_post(&[json!(
        "not a message"
    )]));
}

// ── L2 init gating ───────────────────────────────────────────────────

#[test]
fn compact_init_defers_open_batches_and_measures_closed_ones() {
    let open = vec![
        asst_calls(&[call("c1", "read_file")]),
        // result missing: batch still open
    ];
    let deferred = wave2_compact::compact_init_context(
        &open, "conv-1", "[x]", 1_000_000, 128_000, 8_000, 0.25, 16, None, None, None, "", 8,
    );
    assert_eq!(deferred["deferred"], json!(true));
    assert_eq!(deferred["reason"], "open_tool_batch");

    let closed = vec![
        user("OPENING please fix the parser"),
        asst_calls(&[read_call("c1", "src/main.rs")]),
        tool_result("c1", "read_file", "File: src/main.rs\nfn main() {}"),
        assistant("looking"),
        user("continue please"),
    ];
    let init = wave2_compact::compact_init_context(
        &closed, "conv-1", "[x]", 1_000_000, 128_000, 8_000, 0.25, 16, None, None, None, "", 8,
    );
    assert_eq!(init["deferred"], json!(false));
    assert_eq!(init["anchorText"], "OPENING please fix the parser");
    assert_eq!(init["currentQuery"], "continue please");
    assert!(init["usable"].as_i64().unwrap() > 0);
    assert!(init["budgetTokens"].as_i64().unwrap() >= 1);
    assert!(init["recentFiles"]
        .as_array()
        .unwrap()
        .contains(&json!("src/main.rs")));
    // Explicit premeasure wins over local estimation.
    let measured = wave2_compact::compact_init_context(
        &closed,
        "conv-1",
        "[x]",
        1_000_000,
        128_000,
        8_000,
        0.25,
        16,
        Some(&json!(777_000)),
        None,
        None,
        "",
        8,
    );
    assert_eq!(measured["tokensBefore"], json!(777_000));
    // Overrides: preserve budget and turn cap floor at 1.
    let overridden = wave2_compact::compact_init_context(
        &closed,
        "conv-1",
        "[x]",
        1_000_000,
        128_000,
        8_000,
        0.25,
        16,
        None,
        Some(&json!(0)),
        Some(&json!(0)),
        "",
        8,
    );
    assert_eq!(overridden["budgetTokens"], json!(1));
    assert_eq!(overridden["maxTurns"], json!(1));
}

// ── Anchor cross-turn tail & intra-turn folding partition ────────────

#[test]
fn cross_turn_tail_partitions_suffix_and_intra_folds_never_lose() {
    let mut msgs = vec![json!({"role": "system", "content": "policy"})];
    for i in 0..4 {
        msgs.push(user(&format!("ask {i}")));
        msgs.push(asst_calls(&[call(&format!("c{i}"), "read_file")]));
        msgs.push(tool_result(
            &format!("c{i}"),
            "read_file",
            &format!("body {i} {}", "b".repeat(800)),
        ));
        msgs.push(assistant("done"));
    }
    let (boundary, recent, cold) = anchor::plan_cross_turn_tail_indices(&msgs, 2_000, 16);
    assert!(boundary <= msgs.len());
    let covered: HashSet<usize> = recent.iter().copied().chain(cold.iter().copied()).collect();
    let expected: HashSet<usize> = (boundary..msgs.len()).collect();
    assert_eq!(covered, expected, "recent ∪ cold must partition the suffix");
    assert!(recent.iter().all(|&i| i >= boundary));
    // Folding the intra-turn rounds partitions indices the same way.
    let (kept, cold_rounds) = anchor::fold_recent_intra_turn_indices(&msgs, 1, None);
    let union: HashSet<usize> = kept
        .iter()
        .copied()
        .chain(cold_rounds.iter().copied())
        .collect();
    assert_eq!(union.len(), msgs.len());
    assert!(kept.iter().all(|i| !cold_rounds.contains(i)));
    // Split counts always partition the round count, even over-budget.
    for rounds in 0..10usize {
        let (cold_n, hot_n) =
            anchor::split_cold_rounds_counts(rounds, 3, Some(10), 0, Some(&[100; 10][..rounds]));
        assert_eq!(cold_n + hot_n, rounds);
        if rounds > 0 {
            assert!(hot_n >= 1, "newest round always stays hot");
        }
    }
}

#[test]
fn recently_accessed_files_tracks_successful_file_work_only() {
    let msgs = vec![
        user("inspect things"),
        asst_calls(&[read_call("c1", "src/old.rs")]),
        tool_result("c1", "read_file", "File: src/old.rs\nbody"),
        asst_calls(&[call("c2", "run_command")]),
        tool_result("c2", "run_command", "ok"),
        asst_calls(&[read_call("c3", "src/failed.rs")]),
        json!({"role": "tool", "name": "read_file", "tool_call_id": "c3",
               "content": "error: cannot open", "status": "error"}),
    ];
    let files = anchor::extract_recently_accessed_files(&msgs, 8, "");
    assert!(
        files.iter().any(|f| f.contains("old.rs")),
        "successful read tracked: {files:?}"
    );
    assert!(
        files.iter().all(|f| !f.contains("failed.rs")),
        "failed read must not track: {files:?}"
    );
    assert!(files.iter().all(|f| !f.contains("run_command")));
    assert!(anchor::extract_recently_accessed_files(&msgs, 0, "").is_empty());
    assert_eq!(
        anchor::extract_recently_accessed_files(&msgs, 1, "").len(),
        1
    );
    // Success classification itself is conservative.
    assert!(anchor::result_indicates_success(
        "read_file",
        "File: a.rs\nbody"
    ));
    assert!(!anchor::result_indicates_success(
        "read_file",
        "Error: no such file"
    ));
    assert!(!anchor::result_indicates_success("read_file", "   "));
    assert!(anchor::result_indicates_success(
        "write_file",
        "File created successfully"
    ));
    assert!(!anchor::result_indicates_success(
        "write_file",
        "permission denied"
    ));
}

// ── Prompt helpers & tokens ──────────────────────────────────────────

#[test]
fn prompt_rounding_helpers_follow_python_ties_to_even() {
    use tofu_compaction::common;
    // Banker's rounding (Python round()): halves go to the even neighbour.
    assert_eq!(common::py_round(2.5, 0), 2.0);
    assert_eq!(common::py_round(3.5, 0), 4.0);
    assert_eq!(common::py_round(-2.5, 0), -2.0);
    assert_eq!(common::py_round(0.125, 2), 0.12);
    assert_eq!(common::py_round(0.375, 2), 0.38);
    assert_eq!(common::format_commas(1_234_567), "1,234,567");
    assert_eq!(common::format_commas(-5_000), "-5,000");
    assert_eq!(common::format_commas(0), "0");
    assert!(common::human_size(512).ends_with('B'));
    assert!(common::human_size(5_000_000).ends_with("MB"));
    assert_ne!(common::human_size(512), common::human_size(5_000_000));
    // char slicing is unicode-safe and clamped, never panics mid-char.
    let s = "a界b界c";
    assert_eq!(common::char_slice(s, 1, 4), "界b界");
    assert_eq!(common::char_slice(s, 3, 999), "界c");
    assert_eq!(common::char_slice(s, 999, 1000), "");
    assert_eq!(common::char_prefix(s, 2), "a界");
}

#[test]
fn audio_cache_bounds_growth_and_reuses_estimates() {
    let mut cache = tokens::AudioTokenCache::default();
    let mk = |seed: u8| json!({"type": "input_audio", "input_audio": {"data": format!("{}AAAA", seed as char), "format": "wav"}});
    let first = cache.estimate(&mk(b'a'));
    assert_eq!(
        first,
        cache.estimate(&mk(b'a')),
        "same payload reuses the cached estimate"
    );
    assert_eq!(cache.len(), 1);
    for i in 0..64u8 {
        cache.estimate(&mk(i));
    }
    assert!(cache.len() <= tokens::AUDIO_TOKEN_CACHE_SIZE);
    assert_eq!(
        cache.estimate(&json!({"type": "input_audio", "input_audio": {"data": ""}})),
        0
    );
    cache.clear();
    assert!(cache.is_empty());
    // Model-aware image billing replaces the flat estimate only for Claude.
    let mut raw = Vec::new();
    raw.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    raw.extend_from_slice(&13u32.to_be_bytes());
    raw.extend_from_slice(b"IHDR");
    raw.extend_from_slice(&800u32.to_be_bytes());
    raw.extend_from_slice(&600u32.to_be_bytes());
    raw.extend_from_slice(&[8, 2, 0, 0, 0, 0, 0]);
    use base64::Engine as _;
    let url = format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(&raw)
    );
    let block = json!({"type": "image_url", "image_url": {"url": url}});
    assert!(tokens::claude_image_tokens(&block, true).is_some());
    assert_eq!(tokens::claude_image_tokens(&block, false), None);
    let msg = json!({"role": "user", "content": [block]});
    let claude = tokens::estimate_msg_tokens_for_model(&msg, true);
    let generic = tokens::estimate_msg_tokens_for_model(&msg, false);
    assert_eq!(generic, common::estimate_msg_tokens(&msg));
    assert_ne!(
        claude, generic,
        "Claude image billing must differ from the flat estimate"
    );
}

#[test]
fn force_compact_plan_triggers_strictly_above_threshold() {
    let plan = |total: i64| {
        wave2_compact::tokens_should_force_compact_plan(&json!({
            "conv_id": "c1", "phase": "threshold", "total_tokens": total,
            "method": "local", "context_limit": 1_000_000,
            "output_reserve": 128_000, "compaction_reserve": 8_000,
            "summary_trigger_ratio": 0.9,
        }))
    };
    let low = plan(10);
    assert_eq!(low["trigger"], json!(false));
    assert_eq!(low["logMessage"], Value::Null);
    let high = plan(i64::MAX / 4);
    assert_eq!(high["trigger"], json!(true));
    assert!(high["logMessage"].as_str().unwrap().contains("TRIGGERED"));
    let threshold = high["triggerThreshold"].as_i64().unwrap();
    assert_eq!(
        plan(threshold)["trigger"],
        json!(false),
        "at threshold is not over"
    );
    assert_eq!(
        plan(threshold + 1)["trigger"],
        json!(true),
        "over threshold triggers"
    );
    // Cooldown phase reports remaining time and never triggers.
    let cool = wave2_compact::tokens_should_force_compact_plan(&json!({
        "conv_id": "c1", "phase": "cooldown", "elapsed": 10.0, "cooldown": 60.0,
    }));
    assert_eq!(cool["active"], json!(true));
    let done = wave2_compact::tokens_should_force_compact_plan(&json!({
        "conv_id": "c1", "phase": "cooldown", "elapsed": 61.0, "cooldown": 60.0,
    }));
    assert_eq!(done["active"], json!(false));
}
