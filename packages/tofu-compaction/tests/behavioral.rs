//! Behavioral contracts for the compaction planning library.
//!
//! These tests assert invariants consumers rely on (production paths in
//! `tofu-core-rs` engine context/checkpoint/recovery and `tofu-server`
//! manual compaction), not literal outputs: partitions never overlap or
//! lose messages, boundaries never split a turn, verified packets reject
//! tampering/foreign owners, plans are idempotent, and malformed
//! transcript JSON never panics a pure planner.

use std::collections::{BTreeSet, HashSet};

use serde_json::{json, Value};
use tofu_compaction::{
    anchor, common, continuity, evidence, handoff, history, manual, methods, pipeline_resume,
    prompt, receipt, summary_evidence, summary_failure, tokens, wave2_compact,
};

fn user(text: &str) -> Value {
    json!({"role": "user", "content": text})
}
fn assistant(text: &str) -> Value {
    json!({"role": "assistant", "content": text})
}
fn system(text: &str) -> Value {
    json!({"role": "system", "content": text})
}
fn tool(name: &str, text: &str) -> Value {
    json!({"role": "tool", "name": name, "content": text})
}

/// A transcript of `turns` request/reply turns with distinct markers.
fn transcript(turns: usize, reply_chars: usize) -> Vec<Value> {
    let mut msgs = vec![system("system policy")];
    for i in 0..turns {
        msgs.push(user(&format!("request-{i}")));
        msgs.push(assistant(&format!("reply-{i}-{}", "x".repeat(reply_chars))));
    }
    msgs
}

fn indices(v: &Value) -> Vec<usize> {
    v.as_array()
        .expect("index array")
        .iter()
        .map(|x| x.as_u64().expect("index") as usize)
        .collect()
}

// ── Anchor & boundary ────────────────────────────────────────────────

#[test]
fn objective_anchor_is_first_real_request_and_skips_decoration() {
    // Whitespace-only user text and system messages are not requests;
    // meta carriers without an opening entry must not anchor either.
    let meta_no_opening = json!({
        "role": "user", "_isMeta": true,
        history::HISTORY_FIELD: [{"kind": "earlier_request", "content": "old"}],
        "content": "carrier"
    });
    let msgs = vec![
        system("policy"),
        user("   \n\t "),
        meta_no_opening,
        user("the real opening ask"),
        assistant("done"),
        user("follow up"),
    ];
    let anchor = anchor::objective_anchor_index(&msgs).expect("anchor exists");
    assert_eq!(msgs[anchor]["content"], json!("the real opening ask"));
    // Everything before the anchor carries no real request text.
    for m in &msgs[..anchor] {
        let text = common::user_text(m);
        assert!(
            m["role"] == "system" || text.trim().is_empty() || m.get("_isMeta").is_some(),
            "pre-anchor message carries a request: {m}"
        );
    }
    assert_eq!(
        anchor::extract_objective_anchor_text(&msgs),
        "the real opening ask"
    );
    // No request anywhere -> no anchor, empty objective (never a substitute).
    let silence = vec![system("only policy"), assistant("hi")];
    assert_eq!(anchor::objective_anchor_index(&silence), None);
    assert_eq!(anchor::extract_objective_anchor_text(&silence), "");
}

#[test]
fn turn_boundary_and_cost_planner_agree_and_never_split_turns() {
    let msgs = transcript(6, 300);
    let user_idx: Vec<usize> = msgs
        .iter()
        .enumerate()
        .filter(|(_, m)| common::is_request_message(m))
        .map(|(i, _)| i)
        .collect();
    let costs: Vec<i64> = user_idx
        .iter()
        .enumerate()
        .map(|(k, &start)| {
            let end = user_idx.get(k + 1).copied().unwrap_or(msgs.len());
            msgs[start..end]
                .iter()
                .map(|m| common::estimate_msg_tokens(m) as i64)
                .sum()
        })
        .collect();
    for budget in [0i64, 10, 250, 1_000, 100_000] {
        for max_turns in [0usize, 1, 2, 16] {
            let via_planner = manual::raw_turn_boundary_from_costs(
                &user_idx,
                &costs,
                msgs.len(),
                budget,
                max_turns,
            );
            let via_anchor = anchor::find_turn_boundary(&msgs, Some(budget as f64), max_turns);
            assert_eq!(
                via_planner, via_anchor,
                "duplicate boundary planners diverged (budget={budget}, max={max_turns})"
            );
            // Boundary is always a turn start (never mid-turn), and the
            // newest turn is always inside the preserved tail.
            assert!(user_idx.contains(&via_planner));
            assert!(via_planner <= *user_idx.last().unwrap());
            // Preserved turn count respects the cap whenever the cap >= 1,
            // except the always-preserved newest turn.
            let preserved = user_idx.iter().filter(|&&i| i >= via_planner).count();
            assert!(preserved <= max_turns.max(1), "preserved={preserved}");
            if preserved > 1 {
                let kept_cost: i64 = costs
                    [user_idx.iter().position(|&i| i == via_planner).unwrap()..]
                    .iter()
                    .sum();
                assert!(kept_cost <= budget, "kept {kept_cost} > budget {budget}");
            }
        }
    }
}

#[test]
fn boundary_planner_treats_missing_cost_as_unknown_not_free() {
    // Only the newest turn has a measured cost; older turns are unknown.
    // Preservation must stop instead of treating unknown as zero-cost.
    let user_idx = vec![1usize, 3, 5];
    let boundary = manual::raw_turn_boundary_from_costs(&user_idx, &[0], 6, 1_000_000, 16);
    assert_eq!(boundary, 5, "unknown older costs must not be preserved");
}

// ── History carriers (live via engine checkpoint/recovery/context) ───

#[test]
fn history_carrier_roundtrip_preserves_valid_entries_only() {
    let entries = vec![
        json!({"kind": "opening_request", "content": "initial ask"}),
        json!({"kind": "earlier_request", "content": ["part one", {"type": "text", "text": "part two"}]}),
        json!({"kind": "not_a_request_kind", "content": "must be filtered on read"}),
        json!({"kind": "earlier_request", "content": 42}),
    ];
    let carrier = history::make_history_carrier(&entries, true).expect("carrier");
    assert_eq!(carrier["_isObjectiveAnchor"], json!(true));
    assert_eq!(carrier["_isMeta"], json!(true));
    let read = history::history_entries(&carrier);
    // Only well-formed request entries survive the read filter, verbatim.
    assert_eq!(read.len(), 2);
    assert_eq!(read[0], entries[0]);
    assert_eq!(read[1], entries[1]);
    // A non-meta message never yields entries, even with the field present.
    let mut impostor = carrier.clone();
    impostor["role"] = json!("assistant");
    impostor["_isMeta"] = json!(false);
    assert!(history::history_entries(&impostor).is_empty());
    assert!(history::make_history_carrier(&[], true).is_none());
}

#[test]
fn coalescing_carriers_never_loses_or_duplicates_entries() {
    let c1 = history::make_history_carrier(
        &[json!({"kind": "opening_request", "content": "first"})],
        true,
    )
    .unwrap();
    let c2 = history::make_history_carrier(
        &[json!({"kind": "earlier_request", "content": "second"})],
        true,
    )
    .unwrap();
    let msgs = vec![c1, user("live request"), c2, assistant("live reply")];
    let once = history::coalesce_history_carriers(&msgs);
    // Live messages survive verbatim and in order; entries are gathered
    // into exactly one carrier on each side of the live request.
    assert_eq!(once.len(), 4);
    assert_eq!(once[1], user("live request"));
    assert_eq!(once[3], assistant("live reply"));
    let gathered: Vec<Value> = once.iter().flat_map(history::history_entries).collect();
    assert_eq!(gathered.len(), 2, "no entry lost or duplicated");
    // Coalescing is idempotent: a second pass changes nothing.
    let twice = history::coalesce_history_carriers(&once);
    assert_eq!(twice, once);
    // The plan form resolves to the same carriers around the same keeps.
    let plan = history::coalesce_history_plan(&msgs);
    let resolved: Vec<Value> = plan
        .iter()
        .map(|p| match p["kind"].as_str() {
            Some("carrier") => p["message"].clone(),
            _ => msgs[p["index"].as_u64().unwrap() as usize].clone(),
        })
        .collect();
    assert_eq!(resolved, once);
}

#[test]
fn collect_history_entries_keeps_opening_first_within_budgets() {
    let opening = user("OPENING-ASK");
    let cheap_old = user("old but small");
    let huge_new = user(&"n".repeat(30_000));
    let mid = user("a later small request");
    let msgs = vec![opening.clone(), cheap_old, huge_new, mid];
    let opening_idx = anchor::objective_anchor_index(&msgs);
    let got = history::collect_history_entries(&msgs, opening_idx, 50, 8);
    // Opening is always retained and first, even over the token budget:
    // the engine caller drops the whole carrier if it cannot afford it,
    // but the collector itself must never silently drop the opening ask.
    assert_eq!(got[0]["kind"], "opening_request");
    assert_eq!(got[0]["content"], json!("OPENING-ASK"));
    // Non-opening picks fit the budget in aggregate, respect the count
    // cap, and stay in source order.
    let rest_cost: usize = got[1..]
        .iter()
        .map(|e| {
            common::estimate_msg_tokens(&json!({
                "role": "user", "content": e["content"]
            }))
        })
        .sum();
    assert!(rest_cost <= 50, "rest cost {rest_cost} exceeds budget");
    assert!(got.len() <= 9);
    let texts: Vec<String> = got.iter().map(common::user_text).collect();
    let order: Vec<usize> = texts
        .iter()
        .zip(msgs.iter().enumerate())
        .filter_map(|(t, (i, m))| (common::user_text(m) == *t).then_some(i))
        .collect();
    assert!(
        order.windows(2).all(|w| w[0] < w[1]),
        "source order: {order:?}"
    );
}

// ── Manual plan assembly (live via tofu-server publish path) ─────────

#[test]
fn manual_plan_partitions_prefix_without_overlap_or_loss() {
    let msgs = transcript(5, 120);
    let boundary = 5usize; // start of third turn (system=0, turns at 1,3,5,..)
    let plan = manual::assemble_manual_plan_indices(&msgs, boundary, &HashSet::new());
    assert_eq!(plan["mode"], "turns");
    let system_idx = indices(&plan["system_indices"]);
    let old_idx = indices(&plan["old_indices"]);
    let retained_idx = indices(&plan["retained_user_indices"]);
    let anchor_idx = plan["anchor_idx"].as_u64().expect("anchor") as usize;
    // Partition: system ∪ old ∪ {anchor} covers [0, boundary) exactly.
    let mut covered: BTreeSet<usize> = system_idx.iter().copied().collect();
    covered.extend(old_idx.iter().copied());
    covered.insert(anchor_idx);
    let expected: BTreeSet<usize> = (0..boundary).collect();
    assert_eq!(covered, expected);
    assert_eq!(covered.len(), system_idx.len() + old_idx.len() + 1);
    // Retained user indices are a subset of old request indices.
    for &i in &retained_idx {
        assert!(old_idx.contains(&i));
        assert!(common::is_request_message(&msgs[i]));
    }
    // No retained index may fall inside the reserve (boundary..).
    assert!(retained_idx.iter().all(|&i| i < boundary));
}

#[test]
fn manual_plan_clamps_out_of_range_and_zero_boundaries_with_message_preservation() {
    // transcript(3, 10) layout: [0]=system, [1]=user0 (anchor), [2]=asst0,
    // [3]=user1, [4]=asst1, [5]=user2, [6]=asst2.
    let msgs = transcript(3, 10);
    // A stale boundary past the end clamps to msgs.len() and partitions every
    // message in [0, msgs.len()) across system_indices, anchor_idx, and old_indices.
    let plan = manual::assemble_manual_plan_indices(&msgs, usize::MAX, &HashSet::new());
    assert_eq!(plan["mode"], "turns");
    assert_eq!(plan["boundary"], json!(msgs.len()));
    assert_eq!(plan["system_end"], json!(1));
    assert_eq!(plan["system_indices"], json!([0]));
    assert_eq!(plan["anchor_idx"], json!(1));
    assert_eq!(plan["old_indices"], json!([2, 3, 4, 5, 6]));
    assert_eq!(plan["retained_user_indices"], json!([3, 5]));
    assert_eq!(plan["intra_folds"], json!([]));

    // Boundary at 0, 1 (system_end), or 2 (system + anchor only) leaves old_indices
    // empty; with no foldable reserve rounds, the planner returns Null (no-op).
    for boundary in [0usize, 1, 2] {
        assert_eq!(
            manual::assemble_manual_plan_indices(&msgs, boundary, &HashSet::new()),
            Value::Null,
            "boundary={boundary} with no old turns and no foldable rounds must be a no-op"
        );
    }

    // Boundary 0 WITH a foldable completed round in the reserve transitions cleanly
    // into intra_turn mode while keeping old_indices empty and preserving system/reserve.
    let with_round = vec![
        system("rules"),
        user("inspect"),
        json!({
            "role": "assistant",
            "content": "checked",
            "toolRounds": [
                {"toolCallId": "c1", "toolName": "read_file", "toolContent": "body", "status": "completed"}
            ]
        }),
    ];
    let intra = manual::assemble_manual_plan_indices(&with_round, 0, &HashSet::new());
    assert_eq!(intra["mode"], "intra_turn");
    assert_eq!(intra["boundary"], json!(0));
    assert_eq!(intra["system_end"], json!(1));
    assert_eq!(intra["anchor_idx"], Value::Null);
    assert_eq!(intra["old_indices"], json!([]));
    assert_eq!(intra["system_indices"], json!([]));
    let folds = intra["intra_folds"].as_array().unwrap();
    assert_eq!(folds.len(), 1);
    assert_eq!(folds[0]["asst_idx"], json!(2));
    assert_eq!(folds[0]["cold_rounds"].as_array().unwrap().len(), 1);
    assert_eq!(folds[0]["cold_rounds"][0]["toolCallId"], "c1");
    assert_eq!(folds[0]["hot_rounds"], json!([]));
}

#[test]
fn manual_apply_plan_places_summary_between_prefix_and_reserve() {
    // Mirrors the tofu-server publish shape: retained prefix indices,
    // reserve slice, summary inserted exactly once in between.
    let raw = transcript(5, 120);
    let boundary = 5usize;
    let payload = json!({
        "summary_text": "SUMMARY-TEXT",
        "archive_id": "arch-1",
        "raw_messages": raw,
        "reserve_raw": raw[boundary..],
        "retained_prefix_indices": [0, 1],
        "ts_sec": 10, "ts_ms": 999,
    });
    let out = wave2_compact::manual_apply_plan(&payload);
    let post = out["messages"].as_array().expect("post messages");
    assert_eq!(post.len(), 2 + 1 + (raw.len() - boundary));
    assert_eq!(post[0], raw[0]);
    assert_eq!(post[1], raw[1]);
    let summary = &post[2];
    assert_eq!(summary["_isCompactionSummary"], json!(true));
    assert_eq!(summary["_compactionArchiveId"], json!("arch-1"));
    assert!(summary["content"]
        .as_str()
        .unwrap()
        .contains("SUMMARY-TEXT"));
    // Reserve survives verbatim, in order, after the summary.
    assert_eq!(post[3..].to_vec(), raw[boundary..].to_vec());
    // tokens_after grows nothing: post is strictly shorter than raw.
    assert!(post.len() < raw.len());
}

#[test]
fn manual_apply_plan_intra_fold_replaces_only_selected_rounds() {
    let heavy = json!({
        "role": "assistant", "content": "working",
        "toolRounds": [
            {"toolCallId": "done", "toolContent": "old result", "status": "completed"},
            {"toolCallId": "live", "toolContent": null, "status": "running"}
        ]
    });
    let reserve = vec![user("go"), heavy];
    let payload = json!({
        "summary_text": "S",
        "reserve_raw": reserve,
        "intra_folds": [{"asst_idx": 1,
                          "cold_rounds": [{"toolCallId": "done"}],
                          "hot_rounds": [{"toolCallId": "live", "toolContent": null, "status": "running"}]}],
    });
    let out = wave2_compact::manual_apply_plan(&payload);
    let post = out["messages"].as_array().unwrap();
    let folded_asst = &post[post.len() - 1];
    assert_eq!(folded_asst["_intraTurnFolded"], json!(1));
    let rounds = folded_asst["toolRounds"].as_array().unwrap();
    assert_eq!(rounds.len(), 1);
    assert_eq!(rounds[0]["toolCallId"], json!("live"));
}

#[test]
fn summary_stats_reduction_is_bounded_and_sane() {
    let msgs =
        vec![json!({"role": "assistant", "_isCompactionSummary": true, "_compactions": [{}]})];
    let stamped = pipeline_resume::manual_stamp_summary_stats(&msgs, 0, 5000, 3, 2, 0);
    assert_eq!(
        stamped["reductionPct"],
        json!(0.0),
        "no baseline, no fake percent"
    );
    let stamped = pipeline_resume::manual_stamp_summary_stats(&msgs, 1000, 250, 3, 2, 0);
    assert_eq!(stamped["reductionPct"], json!(75.0));
    let stamped = pipeline_resume::manual_stamp_summary_stats(&msgs, 1000, 1500, 3, 2, 0);
    assert_eq!(
        stamped["reductionPct"],
        json!(-50.0),
        "growth is visible, not clamped away"
    );
    let stamped = pipeline_resume::manual_stamp_summary_stats(&msgs, 1000, -5, 3, 2, 0);
    assert!(stamped["reductionPct"].as_f64().unwrap() <= 100.0);
}

// ── Continuity + handoff (digest-verified evidence packet) ───────────

fn continuity_fixture() -> (String, String, Vec<Value>) {
    let msgs = vec![
        user("Run the tests"),
        json!({"role": "assistant", "tool_calls": [{
            "id": "call_1", "type": "function",
            "function": {"name": "run_command", "arguments": "{\"command\":\"pytest -q\"}"}
        }]}),
        json!({"role": "tool", "tool_call_id": "call_1", "content": "2 passed"}),
    ];
    let task = json!({"id": "task-1", "convId": "conv-1"});
    let (attached, digest) = continuity::attach_continuity(
        "### Objective\nRun tests",
        &msgs,
        None,
        Some(&task),
        "conv-1",
        &HashSet::new(),
    )
    .expect("attach");
    let handoff_msg =
        handoff::make_compaction_handoff(&attached, "mid_turn", None, "", &digest).unwrap();
    (attached, digest, vec![handoff_msg])
}

#[test]
fn continuity_packet_verifies_and_rejects_tamper_and_foreign_owner() {
    let (_attached, _digest, msgs) = continuity_fixture();
    let read = continuity::read_continuity(&msgs, "conv-1")
        .unwrap()
        .expect("verified packet");
    assert_eq!(read["observations"].as_array().unwrap().len(), 1);
    // Foreign owner key must be rejected with the exact owner-mismatch diagnostic.
    assert_eq!(
        continuity::read_continuity(&msgs, "someone-else"),
        Err("Compaction continuity owner mismatch".to_owned())
    );
    // Tampering with packet evidence breaks verification with the exact evidence diagnostic.
    let mut tampered = msgs.clone();
    let content = tampered[0]["content"].as_str().unwrap().to_owned();
    let tampered_content = content.replacen("2 passed", "99 failed", 1);
    assert_ne!(tampered_content, content);
    tampered[0]["content"] = json!(tampered_content);
    assert_eq!(
        continuity::read_continuity(&tampered, "conv-1"),
        Err("Invalid compaction continuity evidence".to_owned())
    );
    // Stripping the packet for narrative display leaves only the prose.
    let narrative =
        continuity::narrative_without_continuity(&msgs[0], msgs[0]["content"].as_str().unwrap())
            .unwrap();
    assert!(narrative.contains("Run tests"));
    assert!(!narrative.contains(continuity::OPEN));
}

#[test]
fn folding_all_observations_is_reachable_when_allowance_is_tiny() {
    let (_a, _d, msgs) = continuity_fixture();
    let read = continuity::read_continuity(&msgs, "conv-1")
        .unwrap()
        .unwrap();
    // With a near-zero allowance the search must still fold; returning an
    // empty set while observations remain would break the contract.
    let keys = continuity::observations_to_fold_by_tokens(&read, 1);
    assert!(
        !keys.is_empty(),
        "tiny allowance must fold everything foldable"
    );
    // Folding exactly those keys leaves no observations behind.
    let folded = continuity::fold_continuity(&read, &keys.iter().cloned().collect());
    assert_eq!(folded["observations"], json!([]));
    let orig = read["observations"].as_array().unwrap().len();
    assert_eq!(
        folded[continuity::FOLDED_FIELD].as_u64().unwrap() as usize,
        orig
    );
    // With a generous allowance nothing folds.
    assert!(continuity::observations_to_fold_by_tokens(&read, 1_000_000).is_empty());
}

// ── Prompt shaping ───────────────────────────────────────────────────

#[test]
fn summary_formatting_preserves_every_user_request_under_elision() {
    let mut msgs = vec![system("internal policy never summarized")];
    for i in 0..6 {
        msgs.push(user(&format!("USER-REQ-{i} keep me verbatim")));
        msgs.push(assistant(&format!(
            "assistant middle {i} {}",
            "a".repeat(400)
        )));
    }
    let (formatted, full, rendered) = prompt::format_messages_for_summary(&msgs, Some(600));
    assert!(full > rendered, "elision must shrink the rendering");
    assert_eq!(rendered, common::char_len(&formatted));
    for i in 0..6 {
        assert!(
            formatted.contains(&format!("USER-REQ-{i}")),
            "user request {i} elided away"
        );
    }
    assert!(
        !formatted.contains("internal policy"),
        "system must not leak in"
    );
    assert!(formatted.contains(prompt::ELISION_MARKER.trim()));
    // No budget: nothing is elided.
    let (whole, full2, _) = prompt::format_messages_for_summary(&msgs, None);
    assert!(whole.contains("assistant middle 0"));
    assert!(full2 >= rendered);
}

#[test]
fn summary_objective_extraction_bounds_to_its_section() {
    let text = "preamble\n### Objective\nDo the thing.\nMore detail.\n### Completed\nshipped";
    assert_eq!(
        prompt::extract_summary_objective(text),
        "Do the thing.\nMore detail."
    );
    assert_eq!(prompt::extract_summary_objective("no heading here"), "");
}

// ── Methods plans (L1 pruning family) ────────────────────────────────

fn apply_mutations(msgs: &mut [Value], plan: &Value) {
    if let Some(muts) = plan["mutations"].as_array() {
        for m in muts {
            let idx = m["idx"].as_u64().expect("mutation idx") as usize;
            msgs[idx]["content"] = m["newContent"].clone();
        }
    }
}

#[test]
fn drop_turns_never_drops_latest_or_cache_prefix_turns() {
    let msgs = transcript(5, 200);
    let turns = methods::compute_turns(&msgs);
    // Asking to drop every turn still keeps the latest turn and the
    // cache-prefix (system-adjacent first) turn.
    let plan = methods::plan_drop_turns(&msgs, &turns, 2, false);
    let kept = indices(&plan["keptIndices"]);
    assert_eq!(
        kept.len() + plan["removedMessages"].as_u64().unwrap() as usize,
        msgs.len()
    );
    assert!(kept.contains(&(turns[0].0)), "first turn is cache prefix");
    let last = turns.last().unwrap();
    assert!(kept.contains(&last.0), "latest turn must survive");
    for i in last.0..last.1 {
        assert!(kept.contains(&i));
    }
    assert!(plan["tokensSaved"].as_u64().unwrap() > 0);
    // Empty request is a no-op plan.
    let noop = methods::plan_drop_turns(&msgs, &[], 0, false);
    assert_eq!(indices(&noop["keptIndices"]).len(), msgs.len());
}

#[test]
fn evictable_turns_exclude_last_and_cache_prefix() {
    let msgs = transcript(5, 50);
    let turns = methods::compute_turns(&msgs);
    let evictable = methods::compute_evictable_turns(&msgs, 2, false);
    assert!(!evictable.contains(turns.last().unwrap()));
    assert!(!evictable.contains(&turns[0]));
    assert!(evictable.iter().all(|t| turns.contains(t)));
    // With a single turn there is nothing evictable.
    let single = vec![user("only ask"), assistant("only reply")];
    assert!(methods::compute_evictable_turns(&single, 0, false).is_empty());
}

#[test]
fn prune_plans_protect_hot_tail_and_are_idempotent() {
    let mut msgs = vec![user("do work")];
    for i in 0..5 {
        msgs.push(assistant(&format!("step {i}")));
        msgs.push(tool(
            "read_file",
            &format!("old result {i} {}", "y".repeat(3000)),
        ));
    }
    msgs.push(assistant("latest step"));
    msgs.push(tool(
        "read_file",
        &format!("hot result {}", "z".repeat(3000)),
    ));

    // Hysteresis: newest results protected; below minimum reclaimable no-op.
    let tiny = methods::plan_prune_with_hysteresis(&msgs, 500, 1_000_000, 100, 0, false);
    assert!(tiny["mutations"].as_array().unwrap().is_empty());
    assert!(tiny["reclaimable"].as_u64().unwrap() > 0);

    let plan = methods::plan_prune_with_hysteresis(&msgs, 500, 10, 100, 0, false);
    let mut idxs: Vec<usize> = plan["mutations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["idx"].as_u64().unwrap() as usize)
        .collect();
    idxs.sort_unstable();
    assert_eq!(
        idxs,
        vec![2, 4, 6, 8, 10],
        "all 5 cold tool results prune while hot tail at index 12 stays"
    );
    for m in plan["mutations"].as_array().unwrap() {
        let new_content = m["newContent"].as_str().unwrap();
        assert!(
            new_content.contains("output pruned") && methods::already_compacted(new_content),
            "pruned mutation carries self-recognizing pruned placeholder: {m}"
        );
    }
    apply_mutations(&mut msgs, &plan);
    // Idempotent: planning again over our own placeholders mutates nothing,
    // even with the size threshold lowered below the placeholder length
    // (idempotence must come from recognizing placeholders, not size luck).
    let again = methods::plan_prune_with_hysteresis(&msgs, 500, 10, 10, 0, false);
    assert!(
        again["mutations"].as_array().unwrap().is_empty(),
        "own placeholders were re-planned: {again}"
    );

    // Fold observations: search results fold once, then never again.
    let mut fold_msgs = vec![user("search")];
    for i in 0..4 {
        fold_msgs.push(assistant("calling"));
        fold_msgs.push(tool(
            "search_files",
            &format!("File: a{i}.rs:1 match line\n{}", "line\n".repeat(50)),
        ));
    }
    fold_msgs.push(tool("search_files", "File: hot.rs:9 latest match"));
    let fold_plan = methods::plan_fold_observations(&fold_msgs, 1, 10, 0, false);
    let fold_muts = fold_plan["mutations"].as_array().unwrap();
    let fold_idxs: Vec<usize> = fold_muts
        .iter()
        .map(|m| m["idx"].as_u64().unwrap() as usize)
        .collect();
    assert_eq!(
        fold_idxs,
        vec![2, 4, 6, 8],
        "4 older search results fold while latest search result stays verbatim"
    );
    for m in fold_muts {
        assert!(
            m["newContent"].as_str().unwrap().contains("folded"),
            "folded mutation carries folded marker: {m}"
        );
    }
    apply_mutations(&mut fold_msgs, &fold_plan);
    let fold_again = methods::plan_fold_observations(&fold_msgs, 1, 10, 0, false);
    assert!(
        fold_again["mutations"].as_array().unwrap().is_empty(),
        "folded facts were re-folded: {fold_again}"
    );
}

#[test]
fn latest_state_dedup_only_supersedes_old_reads_of_same_path() {
    let read = |path: &str, body: &str| tool("read_file", &format!("File: {path}\n{body}"));
    let mut msgs = vec![
        user("inspect"),
        assistant("reading"),
        read("src/a.rs", "OLD-A"),
        assistant("reading again"),
        read("src/a.rs", "NEW-A"),
        read("src/b.rs", "ONLY-B"),
    ];
    let plan = methods::plan_latest_state_dedup(&msgs, 1, 0, false);
    let muts = plan["mutations"].as_array().unwrap();
    assert_eq!(muts.len(), 1, "only the superseded read of a.rs folds");
    assert_eq!(muts[0]["idx"], json!(2));
    assert!(muts[0]["newContent"].as_str().unwrap().contains("src/a.rs"));
    apply_mutations(&mut msgs, &plan);
    let again = methods::plan_latest_state_dedup(&msgs, 1, 0, false);
    assert!(again["mutations"].as_array().unwrap().is_empty());
}

// ── Tokens / cadence / overflow ──────────────────────────────────────

#[test]
fn usable_context_is_monotone_and_never_negative_or_above_window() {
    let mut prev = -1i64;
    for window in [0i64, 1, 100, 1_000, 200_000, 1_000_000] {
        let usable = tokens::usable_context(window, 128_000, 8_000);
        assert!(usable >= 0, "window {window} usable {usable}");
        assert!(usable <= window.max(0), "usable above window");
        assert!(usable >= prev, "usable not monotone at window {window}");
        prev = usable;
        // Trigger threshold respects positive caps but ignores absurd ones.
        let (trigger, window_t, _wc) = tokens::compaction_trigger_threshold(
            window.max(1),
            128_000,
            8_000,
            tokens::SUMMARY_TRIGGER_RATIO,
            i64::MAX / 2,
            0,
        );
        assert_eq!(trigger, window_t);
        assert!(trigger <= usable.max(0) || window < 1_000);
    }
    // Overflow-shaped reserves cannot wrap negative.
    assert_eq!(tokens::usable_context(100, i64::MAX, i64::MAX), 70);
}

#[test]
fn cadence_gaps_are_capped_and_regressions_record_nothing() {
    let mut gaps: Option<Value> = None;
    let mut last: Option<Value> = None;
    for round in [
        0i64, 5, 9, 30, 31, 90, 91, 200, 400, 401, 900, 2000, 5000, 9000,
    ] {
        let (gap, new_last, new_gaps) = tokens::compute_compaction_cadence_update(
            last.as_ref(),
            gaps.as_ref(),
            Some(&json!(round)),
        )
        .expect("valid round");
        if let Some(g) = gap {
            assert!(g > 0);
        }
        if let Some(nl) = new_last {
            last = Some(json!(nl));
        }
        if let Some(ng) = new_gaps {
            gaps = Some(json!(ng));
        }
        let arr = gaps.as_ref().and_then(Value::as_array);
        if let Some(arr) = arr {
            assert!(arr.len() <= tokens::COMPACTION_CADENCE_MAX_GAPS);
        }
    }
    // A round regression records no gap and does not move the watermark back.
    let (gap, new_last, _) =
        tokens::compute_compaction_cadence_update(last.as_ref(), gaps.as_ref(), Some(&json!(1)))
            .expect("regression is still a measurement");
    assert_eq!(gap, None);
    assert_eq!(new_last, None);
    // Garbage rounds are rejected, never panicked on.
    assert!(tokens::compute_compaction_cadence_update(None, None, Some(&json!("soon"))).is_none());
    assert!(tokens::compute_compaction_cadence_update(None, None, Some(&json!(-3))).is_none());
}

#[test]
fn context_overflow_parsing_accepts_known_shapes_and_rejects_noise() {
    for noise in ["", "ok", "tokens tokens", "NaN tokens"] {
        let (req, max) = tokens::parse_context_overflow(noise);
        assert_eq!((req, max), (None, None), "noise parsed: {noise:?}");
    }
    // A real count with no stated limit still yields the requested side.
    assert_eq!(
        tokens::parse_context_overflow("12 tokens > maximum"),
        (Some(12), None)
    );
    let (req, max) = tokens::parse_context_overflow("request (210819 tokens) exceeds 200,000");
    assert!(req.is_some() || max.is_some(), "known shape must parse");
}

// ── Receipt & summary failure validation ─────────────────────────────

#[test]
fn receipt_always_carries_route_object_and_honest_acceptance() {
    // No summary usage at all: no route key invented (nothing reported).
    let bare = receipt::build_compaction_receipt(&json!({
        "status": "completed", "trigger": "manual",
        "summary_generated": true, "summary_text": "done"
    }));
    assert_eq!(bare["status"], "completed");
    assert_eq!(bare["summary"]["accepted"], json!(true));
    assert_eq!(bare["summary"]["chars"].as_u64().unwrap(), 4);
    // Usage reported but route invalid/missing: route degrades to {}.
    let routed = receipt::build_compaction_receipt(&json!({
        "summary_generated": true, "summary_text": "done",
        "summary_usage": {"_summaryRoute": "not-an-object"}
    }));
    assert_eq!(routed["summary"]["route"], json!({}));
    // A rejected summary is generated-but-not-accepted, with a reason.
    let rejected = receipt::build_compaction_receipt(&json!({
        "summary_generated": true, "summary_rejected": true,
        "summary_text": "done", "summary_rejection_reason": "over ceiling"
    }));
    assert_eq!(rejected["summary"]["accepted"], json!(false));
    assert_eq!(
        rejected["summary"]["rejectionReason"],
        json!("over ceiling")
    );
    // Failure evidence only attaches when it matches the attempts.
    let failed = receipt::build_compaction_receipt(&json!({
        "summary_generated": false,
        "summary_usage": {
            "_summaryAttempts": [{"modelId": "m", "providerId": "p", "status": "failed",
                                  "providerReached": false, "authIssue": "credential_unavailable",
                                  "credentialSource": "local"}],
            "_summaryFailure": {"code": "summary_credentials_unavailable",
                                "authIssue": "credential_unavailable",
                                "credentialSource": "local", "providerReached": false}
        }
    }));
    assert_eq!(failed["summary"]["attempts"].as_array().unwrap().len(), 1);
    assert_eq!(
        failed["summary"]["failure"]["code"],
        json!("summary_credentials_unavailable")
    );
}

#[test]
fn summary_failure_validation_rejects_inconsistent_shapes() {
    // Unknown code, bad status, attempts over limit: all rejected.
    assert!(summary_failure::validate_summary_failure(&json!({"code": "bogus"})).is_none());
    assert!(summary_failure::validate_summary_failure(
        &json!({"code": "summary_rate_limited", "statusCode": 99})
    )
    .is_none());
    assert!(summary_failure::validate_summary_failure(
        &json!({"code": "summary_rate_limited", "attempts": 5, "limit": 3})
    )
    .is_none());
    assert!(summary_failure::validate_summary_failure(
        &json!({"code": "summary_rate_limited", "limit": 3})
    )
    .is_none());
    let ok = summary_failure::validate_summary_failure(
        &json!({"code": "summary_rate_limited", "statusCode": 429, "attempts": 2, "limit": 3}),
    )
    .expect("well-formed failure");
    assert_eq!(ok["statusCode"], json!(429));
    // Credentials failure must prove the provider was never reached.
    assert!(summary_failure::validate_summary_failure(&json!({
        "code": "summary_credentials_unavailable", "authIssue": "credential_unavailable",
        "credentialSource": "local", "providerReached": true
    }))
    .is_none());
    // Attempts: a succeeded attempt that never reached a provider is invalid;
    // more attempts than the cap voids the whole list (fail-closed).
    assert!(summary_failure::validate_summary_attempts(&json!([
        {"modelId": "m", "providerId": "p", "status": "succeeded", "providerReached": false}
    ]))
    .is_empty());
    let many: Vec<Value> = (0..4)
        .map(|_| json!({"modelId": "m", "providerId": "p", "status": "failed"}))
        .collect();
    assert!(summary_failure::validate_summary_attempts(&Value::Array(many)).is_empty());
    // Classification stays inside the validated vocabulary.
    for (kind, completed) in [
        ("incomplete", false),
        ("no_capable_slot", false),
        ("mystery", true),
    ] {
        let classified = summary_failure::classify_summary_failure_facts(
            kind,
            completed,
            None,
            Some(503),
            false,
            false,
            false,
            Some(1),
            Some(3),
        );
        assert!(
            summary_failure::validate_summary_failure(&classified).is_some(),
            "classifier emitted invalid failure for {kind}: {classified}"
        );
    }
}

// ── Evidence head/tail byte bound ────────────────────────────────────

#[test]
fn evidence_preview_respects_byte_limit_for_multibyte_text() {
    let text = "界".repeat(500); // 1500 bytes, 500 chars
    let out = summary_evidence::evidence_head_tail(&text, 100);
    assert!(out.len() <= 100, "byte limit exceeded: {} bytes", out.len());
    assert!(out.contains("界"), "multibyte evidence must survive");
    // ASCII fits exactly the same bound.
    let ascii = summary_evidence::evidence_head_tail(&"a".repeat(500), 100);
    assert_eq!(ascii.len(), 100);
    // A limit below the marker length still respects the bound.
    let tiny = summary_evidence::evidence_head_tail(&"a".repeat(500), 5);
    assert!(tiny.len() <= 5);
    // Under-limit text (in bytes) is returned untouched.
    assert_eq!(
        summary_evidence::evidence_head_tail("short text", 100),
        "short text"
    );
    // Evidence ledger captures run_command tool output and emits structured empty/valid fields.
    let ledger = evidence::build_evidence_ledger(
        &[
            json!({"role": "assistant", "tool_calls": []}),
            json!({"role": "tool", "name": "run_command", "content": "exit code 0\npassed"}),
        ],
        None,
        "conv-1",
    )
    .expect("ledger builds");
    assert_eq!(ledger["entries"], json!([]));
    assert_eq!(ledger["evidenceIds"], json!([]));
    assert_eq!(ledger["truncated"], json!(false));
    assert_eq!(ledger["version"], json!(1));
}

// ── Estimation additivity (server manual gate units) ─────────────────

#[test]
fn token_estimation_is_additive_across_messages() {
    let msgs = transcript(4, 250);
    let total = common::estimate_total_tokens(&msgs);
    let summed: usize = msgs.iter().map(common::estimate_msg_tokens).sum();
    assert_eq!(total, summed);
    // Each message costs at least its plain text estimate; tool-call
    // arguments are never free.
    let with_call = json!({"role": "assistant", "content": "", "tool_calls": [{
        "function": {"name": "run_command", "arguments": "{\"command\": \"find . -name '*.rs'\"}"}
    }]});
    let bare = json!({"role": "assistant", "content": ""});
    assert!(common::estimate_msg_tokens(&with_call) > common::estimate_msg_tokens(&bare));
    // Non-object messages cost zero rather than panicking.
    for junk in [Value::Null, json!(42), json!("text"), json!([1, 2])] {
        assert_eq!(common::estimate_msg_tokens(&junk), 0);
    }
}

// ── Malformed-input robustness across pure planners ──────────────────

#[test]
fn pure_planners_enforce_safe_postconditions_on_malformed_transcripts() {
    let junk: Vec<Value> = vec![
        Value::Null,
        json!(42),
        json!("plain string"),
        json!([]),
        json!({}),
        json!({"role": 7, "content": {"nested": [true, null]}}),
        json!({"role": "user", "content": [null, {"type": 3}, {"text": "x"}]}),
        json!({"role": "assistant", "tool_calls": "not-an-array"}),
        json!({"role": "tool", "content": {"weird": true}}),
    ];
    let n = junk.len();

    // Anchor extraction: junk[6] is the only user-role message (with a non-text object
    // block {"type": 3}), so anchor resolves to index 6 with the non-text fallback marker.
    // A prefix with no valid user message (&junk[..6]) yields None / "".
    assert_eq!(anchor::objective_anchor_index(&junk), Some(6));
    assert_eq!(anchor::objective_anchor_index(&junk[..6]), None);
    assert_eq!(
        anchor::extract_objective_anchor_text(&junk),
        "[The primary request contains non-text attachment content.]"
    );
    assert_eq!(anchor::extract_objective_anchor_text(&junk[..6]), "");

    // Boundary & tail planners keep indices strictly in-bounds and isolate the lone turn at 6.
    assert_eq!(anchor::find_turn_boundary(&junk, Some(100.0), 16), 6);
    assert_eq!(anchor::find_turn_boundary(&junk[..6], Some(100.0), 16), 6);
    let (tail_boundary, recent_idxs, cold_idxs) =
        anchor::plan_cross_turn_tail_indices(&junk, 100, 16);
    assert_eq!(tail_boundary, 6);
    assert_eq!(recent_idxs, vec![6, 7, 8]);
    assert!(cold_idxs.is_empty());

    // History coalescing preserves junk rows unchanged (no silent drop or corruption)
    // and extracts zero history entries when no carriers/text requests exist.
    assert_eq!(history::coalesce_history_carriers(&junk), junk);
    assert_eq!(
        history::coalesce_history_plan(&junk),
        (0..n)
            .map(|i| json!({"kind": "keep", "index": i}))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        history::collect_history_entries(&junk, Some(0), 100, 8),
        vec![json!({
            "kind": "earlier_request",
            "content": [null, {"type": 3}, {"text": "x"}],
        })]
    );
    assert_eq!(
        history::collect_history_entries(&junk[..6], Some(0), 100, 8),
        Vec::<Value>::new()
    );

    // Manual planning: no leading system messages (system_end == 0); boundary=3 puts
    // indices 0..3 into old_indices with no anchor, no retained user, and no intra_folds.
    assert_eq!(manual::system_end(&junk), 0);
    let manual_plan = manual::assemble_manual_plan_indices(&junk, 3, &HashSet::new());
    assert_eq!(manual_plan["mode"], "turns");
    assert_eq!(manual_plan["boundary"], json!(3));
    assert_eq!(manual_plan["system_end"], json!(0));
    assert_eq!(manual_plan["anchor_idx"], Value::Null);
    assert_eq!(manual_plan["system_indices"], json!([]));
    assert_eq!(manual_plan["old_indices"], json!([0, 1, 2]));
    assert_eq!(manual_plan["retained_user_indices"], json!([]));
    assert_eq!(manual_plan["intra_folds"], json!([]));

    let hot = manual::prepare_global_hot_rounds(&junk);
    assert_eq!(hot["candidates"], json!([]));
    assert_eq!(hot["shells"].as_array().unwrap().len(), n);
    assert_eq!(hot["userStart"], json!(6));
    assert_eq!(hot["incompleteStart"], Value::Null);

    // Turn & L1 pruning planners: only one turn exists at (6, 9), so zero turns are
    // evictable; drop_turns accepts non-tail prefix ranges (0..3) while refusing the
    // active tail turn (6..9), and every tool-pruning planner emits empty mutations.
    assert_eq!(methods::compute_turns(&junk), vec![(6, n)]);
    assert_eq!(methods::compute_evictable_turns(&junk, 2, false), vec![]);

    let drop_plan = methods::plan_drop_turns(&junk, &[(0, 3)], 0, false);
    assert_eq!(drop_plan["droppedTurns"], json!(1));
    assert_eq!(drop_plan["removedMessages"], json!(3));
    assert_eq!(drop_plan["keptIndices"], json!([3, 4, 5, 6, 7, 8]));
    let drop_tail = methods::plan_drop_turns(&junk, &[(6, n)], 0, false);
    assert_eq!(drop_tail["droppedTurns"], json!(0));
    assert_eq!(drop_tail["removedMessages"], json!(0));
    assert_eq!(drop_tail["keptIndices"], json!((0..n).collect::<Vec<_>>()));

    let hyst = methods::plan_prune_with_hysteresis(&junk, 10, 0, 0, 0, false);
    assert_eq!(hyst["mutations"], json!([]));
    assert_eq!(hyst["tokensSaved"], json!(0));
    assert_eq!(hyst["reclaimable"], json!(0));

    let dedup = methods::plan_latest_state_dedup(&junk, 1, 0, false);
    assert_eq!(dedup["mutations"], json!([]));
    assert_eq!(dedup["tokensSaved"], json!(0));

    let fold = methods::plan_fold_observations(&junk, 1, 0, 0, false);
    assert_eq!(fold["mutations"], json!([]));
    assert_eq!(fold["tokensSaved"], json!(0));

    let adaptive = methods::plan_adaptive_hot_tail(&junk, 10, 0, 0, false);
    assert_eq!(adaptive["mutations"], json!([]));
    assert_eq!(adaptive["tokensSaved"], json!(0));

    let hermes = methods::plan_prune_hermes(&junk, 10, 0, false);
    assert_eq!(hermes["mutations"], json!([]));
    assert_eq!(hermes["tokensSaved"], json!(0));

    let opencode = methods::plan_prune_opencode(&junk, 0, false);
    assert_eq!(opencode["mutations"], json!([]));
    assert_eq!(opencode["tokensSaved"], json!(0));

    assert_eq!(
        methods::select_middle_turns(&junk, 10, 1, 1, 0, false),
        json!({"turns": [], "renderedText": ""})
    );
    assert_eq!(methods::select_superseded_turns(&junk, 0, false), vec![]);

    // Prompt formatter renders non-panicking bounded output without crashing on non-objects.
    let (formatted, _orig_chars, _out_chars) =
        prompt::format_messages_for_summary(&junk, Some(100));
    assert!(
        formatted.chars().count() <= 100,
        "formatted summary must stay within char budget: {formatted:?}"
    );

    // Handoff phase sees assistant row after user index 6 -> mid_turn; no legacy compact batches.
    assert_eq!(handoff::compaction_phase(&junk), "mid_turn");
    assert_eq!(
        handoff::legacy_compaction_message_positions(&junk),
        HashSet::new()
    );

    // Evidence ledger succeeds with zero entries on junk transcript.
    let ledger = evidence::build_evidence_ledger(&junk, None, "owner").expect("ledger builds");
    assert_eq!(ledger["entries"], json!([]));
    assert_eq!(ledger["evidenceIds"], json!([]));
    assert_eq!(ledger["truncated"], json!(false));

    // Receipt builder on empty object `{}` returns normalized pending/empty receipt shape.
    let empty_receipt = receipt::build_compaction_receipt(&junk[4]);
    assert_eq!(empty_receipt["schemaVersion"], "tofu.compaction-receipt/v1");
    assert_eq!(empty_receipt["status"], "pending");
    assert_eq!(empty_receipt["summary"]["accepted"], json!(false));

    // Manual apply plan on empty payload `{}` produces a single summary message and zero reserve.
    let applied = wave2_compact::manual_apply_plan(&junk[4]);
    let applied_msgs = applied["messages"].as_array().expect("messages array");
    assert_eq!(applied_msgs.len(), 1);
    assert_eq!(applied_msgs[0]["_isCompactionSummary"], json!(true));
    assert_eq!(applied["summaryMessage"], applied_msgs[0]);

    // Summary attempts validator rejects non-array object payload cleanly as empty vec.
    assert_eq!(
        summary_failure::validate_summary_attempts(&junk[5]),
        Vec::<Value>::new()
    );

    // Continuity read finds no handoff packet -> Ok(None).
    assert_eq!(continuity::read_continuity(&junk, "owner"), Ok(None));

    // Corrupt non-ASCII overflow text parses cleanly as (None, None).
    assert_eq!(
        tokens::parse_context_overflow("§� tokens > � maximum"),
        (None, None)
    );
}
