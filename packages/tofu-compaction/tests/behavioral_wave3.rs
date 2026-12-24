//! Third-wave behavioral contracts: L2 compaction builders (adopted meta,
//! persist receipt, unadopted/head-truncate/done settlements, manual CAS
//! verdicts), summary policy admission economics, and pipeline resume /
//! pressure / admission helpers. Invariants only: counts that must
//! partition, receipts whose honesty fields must match the outcome,
//! verdicts that must fail closed, and budgets that must stay bounded.

use std::collections::HashSet;

use serde_json::{json, Value};
use tofu_compaction::{
    common, continuity, handoff, history, manual, pipeline_resume, summary_policy, wave2_compact,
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
fn call(id: &str, name: &str) -> Value {
    json!({"id": id, "type": "function", "function": {"name": name, "arguments": "{}"}})
}
fn tool_result(id: &str, name: &str, text: &str) -> Value {
    json!({"role": "tool", "name": name, "tool_call_id": id, "content": text})
}

// ── Shared reduction math ────────────────────────────────────────────

#[test]
fn reduction_pct_is_bounded_and_baseline_safe() {
    assert_eq!(
        common::reduction_pct(0, 5_000),
        0.0,
        "no baseline, no fake percent"
    );
    assert_eq!(common::reduction_pct(-10, 5_000), 0.0);
    assert_eq!(common::reduction_pct(1_000, 250), 75.0);
    assert_eq!(common::reduction_pct(1_000, 1_500), -50.0);
    assert_eq!(common::reduction_pct(1_000, 0), 100.0);
    assert_eq!(
        common::reduction_pct(1_000, -5),
        100.0,
        "negative after clamps to full saving"
    );
    // Ties-to-even at one decimal: 6.25 -> 6.2, 6.75 -> 6.8.
    assert_eq!(common::reduction_pct(16, 15), 6.2);
    assert_eq!(common::reduction_pct(400, 373), 6.8);
    for before in [1i64, 7, 999, 1_000_000] {
        for after in [-1i64, 0, 1, 7, 999, 1_000_000, 2_000_000] {
            let pct = common::reduction_pct(before, after);
            assert!(
                pct <= 100.0 && pct.is_finite(),
                "before={before} after={after} pct={pct}"
            );
        }
    }
}

// ── Adopted meta assembly ────────────────────────────────────────────

#[test]
fn adopted_meta_counts_partitions_and_clamps_protected_history() {
    let carrier = history::make_history_carrier(
        &[
            json!({"kind": "opening_request", "content": "first ask"}),
            json!({"kind": "earlier_request", "content": "second ask"}),
        ],
        true,
    )
    .unwrap();
    let payload = json!({
        "new_messages": [carrier.clone(), user("live")],
        "coalesce": false,
        "retained_entries_len": 99,
        "summary_input": [system("s"), user("u1"), assistant("a1"), json!({"role": "developer", "content": "d"})],
        "old_messages": [system("s"), user("u1")],
        "recent_messages": [user("u1"), assistant("a1"), user("u2")],
        "cold_round_msgs": [
            json!({"role": "assistant", "tool_calls": [call("c1", "read_file")]}),
            {"role": "assistant", "content": "plain"},
        ],
        "summary_text": "intro\n### Objective\nShip it\n### Done\nok",
        "tokens_before": 10_000,
        "msgs_before": 9,
        "archive_id": "arch-1",
        "trigger": "window",
        "round_num": 4,
    });
    let out = wave2_compact::compact_build_adopted_meta(&payload);
    let meta = &out["resultMeta"];
    assert_eq!(meta["compacted"], json!(true));
    // System/developer excluded from the compacted-message count.
    assert_eq!(out["compactedMessageCount"], json!(2));
    // Preserved turns default to request count in recent messages.
    assert_eq!(out["preservedTurns"], json!(2));
    assert_eq!(out["foldedToolRounds"], json!(1));
    assert_eq!(out["retainedHistoryCount"], json!(2));
    // Caller claimed more selected entries than carriers hold: clamp at 0.
    assert_eq!(out["protectedHistoryCount"], json!(0));
    assert_eq!(out["durableObjective"], json!("Ship it"));
    assert_eq!(meta["durable_objective_applied"], json!(true));
    assert_eq!(meta["mode"], json!("turns_and_intra_turn"));
    assert!(out["retainedHistoryEstimatedTokens"].as_i64().unwrap() > 0);
    assert!(
        out.get("messages").is_none(),
        "no coalesce, no messages payload"
    );
    // With coalesce the final messages ride along in the output.
    let mut coalescing = payload.clone();
    coalescing["coalesce"] = json!(true);
    let out2 = wave2_compact::compact_build_adopted_meta(&coalescing);
    assert!(out2["messages"].as_array().is_some());
}

// ── Persist receipt with continuity ──────────────────────────────────

fn continuity_handoff() -> (String, Vec<Value>, Vec<Value>) {
    let msgs = vec![
        user("Run the tests"),
        json!({"role": "assistant", "tool_calls": [{
            "id": "call_1", "type": "function",
            "function": {"name": "run_command", "arguments": "{\"command\":\"pytest -q\"}"}
        }]}),
        tool_result("call_1", "run_command", "2 passed"),
    ];
    let task = json!({"id": "task-1", "convId": "conv-1"});
    let (attached, digest) = continuity::attach_continuity(
        "### Objective\nRun tests\n### Completed\n2 passed",
        &msgs,
        None,
        Some(&task),
        "conv-1",
        &HashSet::new(),
    )
    .unwrap();
    let handoff_msg =
        handoff::make_compaction_handoff(&attached, "mid_turn", None, "", &digest).unwrap();
    (digest, vec![handoff_msg], msgs)
}

#[test]
fn persist_receipt_strips_packet_and_reports_retained_evidence() {
    let (digest, messages, _src) = continuity_handoff();
    let payload = json!({
        "messages": messages,
        "owner_key": "conv-1",
        "meta": {
            "summary_text": "short summary",
            "continuityDigest": digest,
            "trigger": "window",
            "handoff_phase": "mid_turn",
            "mode": "turns",
        },
    });
    let out = wave2_compact::compact_build_persist_receipt(&payload).expect("persist plan");
    let archive_text = out["archiveSummaryText"].as_str().unwrap();
    assert!(archive_text.contains("### Objective"), "narrative survives");
    assert!(
        !archive_text.contains(continuity::OPEN),
        "packet stripped from archive text"
    );
    assert_eq!(out["retainedIds"].as_array().unwrap().len(), 1);
    assert_eq!(out["msgsAfter"], json!(1));
    assert!(out["tokensAfter"].as_i64().unwrap() > 0);
    assert_eq!(out["summaryAccepted"], json!(true));
    assert_eq!(out["receipt"]["status"], "completed");
    assert_eq!(
        out["receipt"]["continuation"]["continuityDigest"],
        json!(digest)
    );
    // Fallback summaries are generated-but-not-accepted in the receipt.
    let mut fallback = payload.clone();
    fallback["meta"]["summaryFallback"] = json!(true);
    let out = wave2_compact::compact_build_persist_receipt(&fallback).unwrap();
    assert_eq!(out["summaryAccepted"], json!(false));
    assert_eq!(out["receipt"]["summary"]["generated"], json!(false));
    // Tampering INSIDE the digest-verified packet fails the whole persist
    // plan closed (narrative prose around it is not digest-covered).
    let mut tampered = payload.clone();
    let original = tampered["messages"][0]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    let packet_at = original.find(continuity::OPEN).expect("packet present");
    let (before, packet_and_after) = original.split_at(packet_at);
    let text = format!(
        "{}{}",
        before,
        packet_and_after.replacen("2 passed", "99 failed", 1)
    );
    tampered["messages"][0]["content"] = json!(text);
    assert_eq!(
        wave2_compact::compact_build_persist_receipt(&tampered),
        Err("Invalid compaction continuity evidence".to_owned())
    );
}

// ── Unadopted / head-truncate / done settlements ─────────────────────

#[test]
fn unadopted_and_head_truncate_settlements_report_honest_receipts() {
    let msgs = vec![user("hello"), assistant("world")];
    let unadopted = wave2_compact::compact_unadopted_event_plan(&json!({
        "messages": msgs, "tokens_before": 0, "msgs_before": 2,
        "trigger": "window", "round_num": 3, "task_id": "task-123456789",
    }));
    assert_eq!(unadopted["receipt"]["status"], "failed");
    assert_eq!(unadopted["receipt"]["summary"]["accepted"], json!(false));
    assert_eq!(
        unadopted["reductionPct"],
        json!(0.0),
        "zero baseline cannot go negative"
    );
    assert_eq!(unadopted["eventKwargs"]["msgsAfter"], json!(2));
    assert!(unadopted["bridgeId"]
        .as_str()
        .unwrap()
        .starts_with("summary-failed:"));

    let adopted = wave2_compact::compact_head_truncate_settlement(&json!({
        "messages": msgs, "adopted": true, "tokens_before": 1000, "msgs_before": 5,
        "dropped_messages": 3, "meta_reason": "cache_negative", "archive_id": "arch-9",
    }));
    assert_eq!(adopted["receipt"]["status"], "completed");
    assert_eq!(adopted["outcomeReason"], "economic_declined_over_window");
    assert_eq!(
        adopted["requestSizeEntry"],
        json!({"archiveId": "arch-9", "tokensBefore": 1000})
    );

    let refused = wave2_compact::compact_head_truncate_settlement(&json!({
        "messages": msgs, "adopted": false, "tokens_before": 1000, "msgs_before": 5,
        "dropped_messages": 3, "archive_id": "arch-9",
    }));
    assert_eq!(refused["receipt"]["status"], "failed");
    assert_eq!(refused["outcomeReason"], "no_safe_messages_to_drop");
    assert_eq!(refused["reductionPct"], json!(0.0));
    assert_eq!(refused["requestSizeEntry"], Value::Null);
}

#[test]
fn done_event_payload_gates_event_and_request_size_entry_on_archive() {
    let base = |archive: Option<&str>, request_before: i64| {
        let mut payload = json!({
            "messages": [user("after")],
            "request_tokens_before": request_before,
            "meta": {"tokens_before": 1000, "msgs_before": 4, "trigger": "window"},
        });
        if let Some(a) = archive {
            payload["meta"]["archive_id"] = json!(a);
        }
        wave2_compact::compact_done_event_payload(&payload)
    };
    let full = base(Some("arch-1"), 1200);
    assert_eq!(full["eventKwargs"]["archiveId"], json!("arch-1"));
    assert_eq!(full["eventKwargs"]["msgsBefore"], json!(4));
    assert_eq!(full["eventKwargs"]["msgsAfter"], json!(1));
    assert_eq!(full["eventKwargs"]["trigger"], json!("window"));
    assert_eq!(full["requestSizeEntry"]["tokensBefore"], json!(1200));
    assert_eq!(full["continuityError"], Value::Null);
    let no_request_before = base(Some("arch-1"), 0);
    assert_eq!(
        no_request_before["eventKwargs"]["archiveId"],
        json!("arch-1")
    );
    assert_eq!(no_request_before["eventKwargs"]["msgsAfter"], json!(1));
    assert_eq!(no_request_before["requestSizeEntry"], Value::Null);
    let no_archive = base(None, 1200);
    assert_eq!(no_archive["eventKwargs"], Value::Null);
    assert_eq!(no_archive["requestSizeEntry"], Value::Null);
}

#[test]
fn build_handoff_inherits_latest_scheduled_request_id() {
    let older = handoff::make_compaction_handoff("s", "pre_turn", None, "req-old", "").unwrap();
    let newer = handoff::make_compaction_handoff("s", "pre_turn", None, "req-new", "").unwrap();
    let input = vec![older, user("live"), newer];
    let built =
        wave2_compact::compact_build_handoff("summary", "mid_turn", None, &input, "", "d").unwrap();
    assert_eq!(
        built[handoff::HANDOFF_FIELD]["scheduledRequestId"],
        "req-new"
    );
    let explicit = wave2_compact::compact_build_handoff(
        "summary",
        "mid_turn",
        None,
        &input,
        "req-explicit",
        "",
    )
    .unwrap();
    assert_eq!(
        explicit[handoff::HANDOFF_FIELD]["scheduledRequestId"],
        "req-explicit"
    );
    let bare =
        wave2_compact::compact_build_handoff("summary", "pre_turn", None, &[], "", "").unwrap();
    assert!(built["content"].as_str().unwrap().contains("summary"));
    assert!(bare[handoff::HANDOFF_FIELD]
        .get("scheduledRequestId")
        .is_none());
}

// ── Manual fold context & CAS verdicts ───────────────────────────────

#[test]
fn manual_fold_context_fingerprints_and_fold_input_partition() {
    let raw = vec![
        json!({"role": "user", "_turnId": "t1", "content": "one"}),
        json!({"role": "assistant", "_turnId": "t2", "content": "two"}),
        json!({"role": "user", "_turnId": "t3", "content": "three"}),
    ];
    let payload = json!({
        "raw_messages": raw,
        "boundary": 1,
        "old_raw": [raw[0].clone()],
        "reserve_raw": [raw[2].clone()],
        "intra_folds": [{"asst_idx": 1, "cold_rounds": [{"toolCallId": "x"}, {"toolCallId": "y"}], "hot_rounds": []}],
    });
    let out = wave2_compact::manual_prepare_fold_context(&payload);
    assert_eq!(out["allHaveTurnId"], json!(true));
    assert_eq!(
        out["watermark"],
        json!(3),
        "watermark passes the folded assistant"
    );
    assert_eq!(out["foldedRounds"], json!(2));
    assert_eq!(out["preservedTurns"], json!(1));
    let fold_input = out["foldInput"].as_array().unwrap();
    assert_eq!(
        fold_input.len(),
        2,
        "old message plus one synthetic fold carrier"
    );
    assert_eq!(fold_input[1]["toolRounds"].as_array().unwrap().len(), 2);
    // Fingerprints are exact-prefix fingerprints: stealing the raw prefix
    // must reproduce foldedPrefixFp, and steering only sees user turns.
    assert_eq!(out["foldedPrefixFp"], json!(manual::msgs_fingerprint(&raw)));
    let steering = vec![raw[0].clone(), raw[2].clone()];
    assert_eq!(
        out["humanSteeringFp"],
        json!(manual::msgs_fingerprint(&steering))
    );
    // Missing _turnId anywhere flips the flag.
    let mut untracked = payload.clone();
    untracked["raw_messages"][1] = json!({"role": "assistant", "content": "two"});
    let out2 = wave2_compact::manual_prepare_fold_context(&untracked);
    assert_eq!(out2["allHaveTurnId"], json!(false));
}

#[test]
fn manual_cas_verdicts_fail_closed_on_stale_and_budget() {
    let verdict = |p: Value| wave2_compact::manual_cas_step_verdict(&p);
    // Pre-CAS: aborted and vanished conversations abort with their causes.
    assert_eq!(
        verdict(json!({"phase": "pre_cas", "aborted": true}))["outcomeReason"],
        "aborted"
    );
    assert_eq!(
        verdict(json!({"phase": "pre_cas", "reloaded_is_none": true}))["outcomeReason"],
        "conversation_not_found"
    );
    // Fingerprint paths: explicit, message-list, and watermark-sliced agree.
    let fp = manual::msgs_fingerprint(&[user("a")]);
    assert_eq!(
        verdict(json!({"phase": "pre_cas", "folded_prefix_fp": fp, "cur_prefix_fp": fp}))["action"],
        "proceed"
    );
    assert_eq!(
        verdict(
            json!({"phase": "pre_cas", "folded_prefix_fp": fp, "cur_prefix_messages": [user("a")]})
        )["action"],
        "proceed"
    );
    assert_eq!(
        verdict(
            json!({"phase": "pre_cas", "folded_prefix_fp": fp, "cur_prefix_messages": [user("changed")]})
        )["outcomeReason"],
        "folded_region_changed"
    );
    let cur = vec![user("a"), assistant("tail")];
    let wm_fp = manual::msgs_fingerprint(&cur[..1]);
    assert_eq!(
        verdict(
            json!({"phase": "pre_cas", "folded_prefix_fp": wm_fp, "cur_messages": cur, "watermark": 1})
        )["action"],
        "proceed"
    );
    // Post-CAS: affected commits; budget exhaustion aborts; otherwise retry.
    assert_eq!(
        verdict(json!({"phase": "post_cas", "affected": true}))["action"],
        "commit"
    );
    assert_eq!(
        verdict(json!({"phase": "post_cas", "attempts": 3}))["action"],
        "retry"
    );
    assert_eq!(
        verdict(json!({"phase": "post_cas", "attempts": 64}))["outcomeReason"],
        "reconcile_budget_exhausted"
    );
    assert_eq!(
        verdict(json!({"phase": "post_cas", "elapsed_exceeded": true}))["action"],
        "abort"
    );
}

#[test]
fn manual_finalize_matches_steering_and_shapes_all_payloads() {
    let cur = vec![user("steer one"), assistant("ok"), user("steer two")];
    let fp = manual::msgs_fingerprint(&[user("steer one"), user("steer two")]);
    let out = wave2_compact::manual_finalize_result(&json!({
        "cur_messages": cur, "human_steering_fp": fp,
        "summary_text": "### Objective\nShip\nrest", "conv_id": "conv-9",
        "archive_id": "arch-1", "tokens_before": 1000, "tokens_after": 400,
        "msgs_before": 9, "msgs_after": 4, "reduction_pct": 60.0,
        "receipt": {"status": "completed"},
    }));
    assert_eq!(out["steeringMatches"], json!(true));
    assert_eq!(
        out["objective"],
        json!("Ship\nrest"),
        "objective runs to the next heading or end"
    );
    assert_eq!(out["pushPayload"]["type"], "summary_done");
    assert_eq!(
        out["response"]["summaryPreview"],
        json!("### Objective\nShip\nrest")
    );
    assert_eq!(out["stats"]["tokensAfter"], json!(400));
    // Diverged steering does not match.
    let mut diverged = out.clone();
    diverged["steeringMatches"] = json!(false);
    let out2 = wave2_compact::manual_finalize_result(&json!({
        "cur_messages": vec![user("steer one"), user("NEW")],
        "human_steering_fp": fp, "summary_text": "s", "conv_id": "c",
    }));
    assert_eq!(out2["steeringMatches"], json!(false));
}

// ── Summary policy admission economics ───────────────────────────────

#[test]
fn preflight_declines_by_yield_then_payback_then_admits() {
    let econ = |dropped: i64, payback: f64, pricing_known: bool| {
        json!({
            "dropped_tokens": dropped, "payback_rounds": payback,
            "pricing_known": pricing_known, "summary_cost_known": true,
            "cache_read_tokens": 100, "cache_write_tokens": 50,
        })
    };
    let run = |e: &Value, min_ratio: f64, defer_unverified: bool| {
        summary_policy::evaluate_preflight(
            10_000,
            4_000,
            e,
            6.0,
            &json!({}),
            0,
            500,
            &json!({"reason": "route-x"}),
            defer_unverified,
            min_ratio,
        )
    };
    // Low yield: dropped 500/10000 = 5% < 10% floor.
    let low = run(&econ(500, 1.0, true), 0.10, false);
    assert_eq!(low["reason"], "low_yield");
    assert_eq!(low["deferRetry"], json!(true));
    // Exactly at the floor admits (strict < comparison).
    assert_eq!(
        run(&econ(1_000, 1.0, true), 0.10, false)["admitted"],
        json!(true)
    );
    // Payback over the limit declines as cache_negative...
    let pricey = run(&econ(5_000, 7.0, true), 0.10, false);
    assert_eq!(pricey["reason"], "cache_negative");
    assert_eq!(pricey["routeReason"], "route-x");
    // ...with the pricing-evidence message when pricing is known-false.
    let unverified = run(&econ(5_000, 1.0, false), 0.10, true);
    assert_eq!(unverified["reason"], "cache_negative");
    assert!(unverified["message"]
        .as_str()
        .unwrap()
        .contains("verified pricing"));
    // Missing payback evidence is infinite payback: declines.
    let blind = run(&json!({"dropped_tokens": 5_000}), 0.10, false);
    assert_eq!(blind["reason"], "cache_negative");
    assert_eq!(blind["paybackRounds"], Value::Null);
    // Nothing foldable defers retry, except the dispatch-guard head-truncate path.
    let nothing = summary_policy::evaluate_preflight_full(
        10_000,
        0,
        &econ(0, 1.0, true),
        6.0,
        &json!({}),
        0,
        0,
        &json!({}),
        false,
        0.0,
        "",
        Some(false),
        "window",
        false,
        false,
    );
    assert_eq!(nothing["reason"], "nothing_foldable");
    assert_eq!(nothing["deferRetry"], json!(true));
    let guard = summary_policy::evaluate_preflight_full(
        10_000,
        0,
        &econ(0, 1.0, true),
        6.0,
        &json!({}),
        0,
        0,
        &json!({}),
        false,
        0.0,
        "",
        Some(false),
        "dispatch_guard",
        true,
        false,
    );
    assert_eq!(guard["reason"], "dispatch_guard_head_truncate");
    assert_eq!(guard["deferRetry"], json!(false));
}

#[test]
fn candidate_evaluation_uses_accounting_for_yield_and_adoption_for_payback() {
    let acc = json!({"dropped_tokens": 5_000});
    let ado = |warm: i64, payback: f64| json!({"dropped_tokens": 5_000, "warm_prefix_tokens": warm, "payback_rounds": payback});
    let run = |a: &Value, d: &Value| {
        summary_policy::evaluate_candidate(10_000, 5_000, 250, a, d, 6.0, &json!({}), 300, 0.10)
    };
    assert_eq!(
        run(&acc, &ado(0, 99.0))["admitted"],
        json!(true),
        "no warm prefix, payback ungated"
    );
    assert_eq!(run(&acc, &ado(4_000, 7.0))["reason"], "cache_negative");
    assert_eq!(
        run(&acc, &ado(4_000, 6.0))["admitted"],
        json!(true),
        "payback at limit admits"
    );
    // Accounting dropped drives realized reduction even if adoption differs.
    let thin_acc = json!({"dropped_tokens": 100});
    assert_eq!(run(&thin_acc, &ado(0, 1.0))["reason"], "low_yield");
    // Decoration stamps reserve/scope/limit/policy into both economics maps.
    let admitted = run(&acc, &ado(0, 1.0));
    assert_eq!(
        admitted["accounting"]["restored_context_reserve_tokens"],
        json!(250)
    );
    assert_eq!(
        admitted["adoption"]["candidate_measurement_scope"],
        json!("compaction_result_plus_restore_reserve")
    );
}

#[test]
fn policy_helpers_cover_triggers_modes_and_route_requalification() {
    // Force-trigger precedence: explicit > force > working_set > window.
    let plan = |explicit: Option<&str>, force: bool, ws: i64, gate: i64| {
        summary_policy::force_trigger_plan(explicit, None, force, 500, 1_000, ws, gate, None, 0.25)
    };
    assert_eq!(plan(Some("manual"), false, 0, 0)["trigger"], "manual");
    assert_eq!(plan(None, true, 0, 0)["trigger"], "force");
    assert_eq!(plan(None, false, 1_000, 0)["trigger"], "working_set");
    assert_eq!(plan(None, false, 1_001, 0)["trigger"], "window");
    assert_eq!(plan(None, false, 0, 0)["proactiveEconomic"], json!(true));
    assert_eq!(plan(None, true, 0, 0)["proactiveEconomic"], json!(false));
    // Preserve budget only materializes below window when not forced, floored.
    assert_eq!(
        plan(None, false, 0, 0)["preserveBudgetTokens"],
        json!(8_000)
    );
    assert_eq!(plan(None, true, 0, 0)["preserveBudgetTokens"], Value::Null);
    // Modes and head-truncate reasons are closed truth tables.
    assert_eq!(
        summary_policy::compaction_mode(true, true),
        "turns_and_intra_turn"
    );
    assert_eq!(summary_policy::compaction_mode(true, false), "intra_turn");
    assert_eq!(summary_policy::compaction_mode(false, true), "turns");
    assert_eq!(summary_policy::compaction_mode(false, false), "turns");
    assert_eq!(
        summary_policy::head_truncate_outcome_reason("cache_negative"),
        "economic_declined_over_window"
    );
    assert_eq!(
        summary_policy::head_truncate_outcome_reason("nothing_foldable"),
        "nothing_foldable_over_window"
    );
    assert_eq!(
        summary_policy::head_truncate_outcome_reason("other"),
        "summary_failed_over_window"
    );
    // Unadopted settlement: expected declines vs failures, outcome precedence.
    let decline = summary_policy::unadopted_settlement_plan("low_yield", true, "window", "", "");
    assert_eq!(decline["status"], "declined");
    assert_eq!(decline["shouldSettle"], json!(true));
    let failed =
        summary_policy::unadopted_settlement_plan("", false, "manual", "summary_empty", "rejected");
    assert_eq!(
        failed["outcomeReason"], "summary_empty",
        "failure beats rejection"
    );
    assert_eq!(
        failed["shouldSettle"],
        json!(false),
        "manual trigger does not settle"
    );
    let failed2 = summary_policy::unadopted_settlement_plan("weird", false, "window", "", "");
    assert_eq!(failed2["outcomeReason"], "weird");
    assert_eq!(failed2["shouldSettle"], json!(true));
    // Output budget: defaulting and validation.
    assert_eq!(
        summary_policy::summary_dispatch_output_budget(None, 4_096).unwrap(),
        4_096
    );
    assert_eq!(
        summary_policy::summary_dispatch_output_budget(Some(&json!(1_000)), 4_096).unwrap(),
        1_000
    );
    assert_eq!(
        summary_policy::summary_dispatch_output_budget(Some(&json!(99_999)), 4_096).unwrap(),
        4_096
    );
    assert_eq!(
        summary_policy::summary_dispatch_output_budget(Some(&json!(0)), 4_096),
        Err("summary output budget must be a positive integer".to_owned())
    );
    assert_eq!(
        summary_policy::summary_dispatch_output_budget(Some(&json!(1.5)), 4_096),
        Err("summary output budget must be a positive integer".to_owned())
    );
    // Requalification: policy pin + route revision/parents must all match.
    let initial = json!({"policy": "p1", "routeIdentity": {"revision": 7}, "_parentRouteIdentities": [{"id": "a"}]});
    let owned_same = json!({"policy": "p1", "requestOwned": true, "routeIdentity": {"revision": 7}, "_parentRouteIdentities": [{"id": "a"}]});
    assert!(summary_policy::summary_requalify_check(
        &initial,
        &owned_same
    ));
    let mut drifted = owned_same.clone();
    drifted["routeIdentity"]["revision"] = json!(8);
    assert!(!summary_policy::summary_requalify_check(&initial, &drifted));
    let exhausted = json!({"policy": "p1", "_exhaustedAuxiliarySupply": [7, [{"id": "a"}]]});
    assert!(summary_policy::summary_requalify_check(
        &initial, &exhausted
    ));
    let mut wrong_policy = owned_same.clone();
    wrong_policy["policy"] = json!("p2");
    assert!(!summary_policy::summary_requalify_check(
        &initial,
        &wrong_policy
    ));
    assert!(
        !summary_policy::summary_requalify_check(&json!({"policy": "p1"}), &owned_same),
        "no revision, no requalify"
    );
    // Main fallback route: empty slots or all-codex-excluded means no route.
    assert_eq!(
        summary_policy::summary_main_fallback_route("m", "prov", "pol", &[], &[]),
        None
    );
    assert_eq!(
        summary_policy::summary_main_fallback_route(
            "m",
            "prov",
            "pol",
            &["codex".into()],
            &["codex".into()]
        ),
        None
    );
    let fb = summary_policy::summary_main_fallback_route(
        "m",
        "prov",
        "pol",
        &["codex".into(), "api".into()],
        &["codex".into()],
    )
    .unwrap();
    assert_eq!(fb["modelId"], "m");
    assert_eq!(fb["costBasis"], json!({"source": "unknown"}));
}

#[test]
fn summary_input_shaping_helpers_partition_and_bound() {
    // Split at last whitespace within the low bound; markers attach correctly.
    let (head, tail) =
        summary_policy::summary_input_split_user_cut("hello world again", 12).unwrap();
    assert!(head.starts_with("hello world "));
    assert!(head.ends_with(summary_policy::PASS_CONTINUES));
    assert!(tail.starts_with(summary_policy::PASS_CONTINUED));
    assert!(tail.ends_with("again"));
    assert_eq!(
        summary_policy::summary_input_split_user_cut("hello", 0),
        None
    );
    // Low beyond length still splits at the last whitespace within bounds.
    let (head, tail) = summary_policy::summary_input_split_user_cut("abc def", 999).unwrap();
    assert!(head.starts_with("abc "));
    assert!(tail.ends_with("def"));
    // Pullback boundary never lands inside a tool run (when it can avoid it).
    let roles: Vec<String> = ["user", "assistant", "tool", "tool", "user"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    assert_eq!(
        summary_policy::summary_input_pullback_boundary(&roles, 3),
        1,
        "retreats past the whole tool run to the assistant"
    );
    assert_eq!(
        summary_policy::summary_input_pullback_boundary(&roles, 4),
        4
    );
    assert_eq!(
        summary_policy::summary_input_pullback_boundary(&roles, 0),
        0
    );
    assert_eq!(
        summary_policy::summary_input_pullback_boundary(&roles, 99),
        99
    );
    let all_tool: Vec<String> = ["tool", "tool"].iter().map(|s| s.to_string()).collect();
    assert_eq!(
        summary_policy::summary_input_pullback_boundary(&all_tool, 1),
        1,
        "cannot retreat past 0"
    );
    // Ledger ids come only from object rows carrying an id.
    let ledger = summary_policy::summary_input_build_ledger(&[
        json!({"id": "e1"}),
        json!({"x": 1}),
        json!("junk"),
    ]);
    assert_eq!(ledger["evidenceIds"], json!(["e1"]));
    assert_eq!(ledger["entries"].as_array().unwrap().len(), 3);
    // Convergence ceiling: proactive takes min(window, effective), target caps.
    let ceil = summary_policy::projection_convergence_ceiling(100_000, 0.9, 50_000, true, None);
    assert_eq!(ceil["ceiling"], json!(50_000));
    let capped =
        summary_policy::projection_convergence_ceiling(100_000, 0.9, 50_000, false, Some(40_000));
    assert_eq!(capped["ceiling"], json!(40_000));
    assert_eq!(capped["ceilingKind"], "window safety");
    // Deterministic recovery: evidence dropped before the snapshot section.
    let recovered = summary_policy::deterministic_recovery_assemble(
        Some("SNAPSHOT"),
        Some(&"e".repeat(5_000)),
        400,
    );
    assert!(recovered.chars().count() <= 400, "bounded by max_chars");
    assert!(
        !recovered.contains("SNAPSHOT"),
        "evidence section yields first... header+snapshot dropped together only if still over"
    );
    let with_room =
        summary_policy::deterministic_recovery_assemble(None, Some("evidence body"), 100_000);
    assert!(with_room.contains("Projection unavailable"));
    assert!(with_room.contains("evidence body"));
}

#[test]
fn defer_retry_floor_is_monotone_and_witnessed_only_for_cache_negatives() {
    let econ =
        json!({"warm_prefix_tokens": 700, "payback_limit_rounds": 6.0, "dropped_tokens": 100});
    let witnessed =
        summary_policy::defer_retry_plan(1_000, 10_000, "cache_negative", Some(&econ), 0.1, 6.0);
    assert_eq!(witnessed["setWitness"], json!(true));
    assert!(witnessed["floor"].as_i64().unwrap() >= 10_000);
    let unwitnessed = summary_policy::defer_retry_plan(
        1_000,
        10_000,
        "cache_negative",
        Some(&json!({"dropped_tokens": 1})),
        0.1,
        6.0,
    );
    assert_eq!(unwitnessed["setWitness"], json!(false));
    assert_eq!(unwitnessed["clearWitness"], json!(true));
    // Floor never decreases across retries.
    let held = summary_policy::defer_retry_plan(99_999, 10_000, "low_yield", None, 0.1, 6.0);
    assert_eq!(held["floor"], json!(99_999));
    assert_eq!(
        held["clearWitness"],
        json!(false),
        "below previous floor: witness untouched"
    );
}

// ── Pipeline resume / admission / pressure ───────────────────────────

#[test]
fn resume_closed_view_plan_excludes_open_batches_and_repeatable_cuts() {
    let closed = vec![
        user("go"),
        json!({"role": "assistant", "tool_calls": [call("c1", "read_file")]}),
        tool_result("c1", "read_file", "body"),
        assistant("done"),
    ];
    let ids = vec![Some("c1".to_owned())];
    // Held id inside the kept prefix count is allowed; beyond count is not.
    let ok = pipeline_resume::resume_closed_view_plan(&closed, &ids, None, &[], &[], &[], false);
    assert_eq!(ok["valid"], json!(true));
    assert_eq!(ok["viewEnd"], json!(4));
    assert_eq!(ok["count"], json!(1));
    let blocked =
        pipeline_resume::resume_closed_view_plan(&closed, &ids, Some(0), &[], &[], &[], false);
    assert_eq!(
        blocked["valid"],
        json!(false),
        "held call beyond the cut repeats"
    );
    // Open batch at the end: view excludes it and count clamps before it.
    let open = vec![
        user("go"),
        json!({"role": "assistant", "tool_calls": [call("c0", "read_file")]}),
        tool_result("c0", "read_file", "old"),
        json!({"role": "assistant", "tool_calls": [call("c1", "read_file")]}),
    ];
    let ids2 = vec![Some("c0".to_owned()), Some("c1".to_owned())];
    let plan = pipeline_resume::resume_closed_view_plan(&open, &ids2, None, &[], &[], &[], false);
    assert_eq!(plan["valid"], json!(true));
    assert_eq!(plan["viewEnd"], json!(3));
    assert_eq!(plan["count"], json!(1));
    // Prefix witnesses must be held unless delegated or compacted.
    let missing = pipeline_resume::resume_closed_view_plan(
        &closed,
        &ids,
        None,
        &[0],
        &[Some("nope".into())],
        &[false],
        false,
    );
    assert_eq!(missing["valid"], json!(false));
    let delegated = pipeline_resume::resume_closed_view_plan(
        &closed,
        &ids,
        None,
        &[0],
        &[Some("nope".into())],
        &[true],
        false,
    );
    assert_eq!(delegated["valid"], json!(true));
    let compacted = pipeline_resume::resume_closed_view_plan(
        &closed,
        &ids,
        None,
        &[0],
        &[Some("nope".into())],
        &[false],
        true,
    );
    assert_eq!(
        compacted["valid"],
        json!(true),
        "compacted views skip prefix witness"
    );
    // Without-repeatable-cut check: last span must end the transcript and
    // its announced ids must equal the batch exactly.
    let batch_at_end = vec![
        user("go"),
        json!({"role": "assistant", "tool_calls": [call("c1", "read_file")]}),
        tool_result("c1", "read_file", "body"),
    ];
    let cut =
        pipeline_resume::resume_without_repeatable_cut_check(&batch_at_end, &["c1".to_owned()]);
    assert_eq!(cut, Some(1));
    assert_eq!(
        pipeline_resume::resume_without_repeatable_cut_check(&batch_at_end, &["other".to_owned()]),
        None
    );
    assert_eq!(
        pipeline_resume::resume_without_repeatable_cut_check(&closed, &["c1".to_owned()]),
        None,
        "batch not at end"
    );
    assert_eq!(
        pipeline_resume::resume_without_repeatable_cut_check(&[user("x")], &[]),
        None
    );
}

#[test]
fn admission_evidence_and_post_summary_decisions_are_fail_closed() {
    let ev = pipeline_resume::admission_build_evidence(
        Some(&json!({"keep": 1})),
        4,
        "pre",
        "admit",
        90_000,
        80_000,
        &json!({"totalTokens": 95_000, "_hidden": "x", "messageTokens": 90_000}),
        Some(&json!({"extra": true})),
    );
    assert_eq!(ev["round"], json!(5));
    assert_eq!(ev["keep"], json!(1));
    assert_eq!(ev["totalTokens"], json!(95_000));
    assert!(
        ev.get("_hidden").is_none(),
        "underscore measurement keys stay internal"
    );
    assert_eq!(ev["extra"], json!(true));

    let decision = |cl: i64, rm: i64, sf: i64| {
        json!({
            "contextWindowTokens": cl, "resolvedOutputTokens": rm, "windowSafetyTokens": sf,
        })
    };
    // Physically fits despite local failure: defer, do not refuse.
    let defer = pipeline_resume::admission_post_summary_decision(
        false,
        "summary_empty",
        false,
        50_000,
        40_000,
        10_000,
        90_000,
        Some(&decision(200_000, 10_000, 180_000)),
    );
    assert_eq!(defer["outcome"], "defer_physical_fit");
    // Over the safety ceiling: refuse with the local failure as reason.
    let refuse = pipeline_resume::admission_post_summary_decision(
        false,
        "summary_empty",
        false,
        190_000,
        40_000,
        10_000,
        90_000,
        Some(&decision(200_000, 10_000, 180_000)),
    );
    assert_eq!(refuse["outcome"], "refuse_compaction_error");
    assert_eq!(refuse["reason"], "summary_empty");
    // Credential cause gets its own refusal only with the credential code.
    let creds = pipeline_resume::admission_post_summary_decision(
        false,
        "summary_credentials_unavailable",
        true,
        190_000,
        0,
        0,
        90_000,
        Some(&decision(200_000, 10_000, 180_000)),
    );
    assert_eq!(creds["outcome"], "refuse_credentials");
    let not_creds = pipeline_resume::admission_post_summary_decision(
        false,
        "summary_empty",
        true,
        190_000,
        0,
        0,
        90_000,
        Some(&decision(200_000, 10_000, 180_000)),
    );
    assert_eq!(not_creds["outcome"], "refuse_compaction_error");
    // Missing decision evidence cannot prove physical fit.
    let blind = pipeline_resume::admission_post_summary_decision(
        false,
        "summary_empty",
        false,
        10,
        0,
        0,
        90_000,
        None,
    );
    assert_eq!(blind["outcome"], "refuse_compaction_error");
    // Compacted-but-still-over is insufficient reduction.
    let still_over = pipeline_resume::admission_post_summary_decision(
        true, "", false, 190_000, 180_000, 10_000, 90_000, None,
    );
    assert_eq!(still_over["outcome"], "refuse_summary_failed");
    assert_eq!(still_over["reason"], "insufficient_reduction");
}

#[test]
fn pressure_envelope_matching_requires_trusted_artifact_evidence() {
    let artifact = format!("tool-result:{}", "a".repeat(64));
    let content = json!({"artifactRef": artifact}).to_string();
    let batch = vec![tool_result("c1", "read_file", &content)];
    let calls = vec![call("c1", "read_file")];
    let trusted_row = vec![json!({
        "toolCallId": "c1", "toolContent": content, "status": "ok",
        "toolResultEvidence": {"resultContractVersion": "tofu.tool-result/v2", "artifactRef": artifact},
    })];
    let matched = pipeline_resume::pressure_match_batch_envelopes(&batch, 10, &calls, &trusted_row);
    assert_eq!(matched["valid"], json!(true));
    let entry = &matched["entries"][0];
    assert_eq!(entry["key"], json!("11"));
    assert_eq!(entry["toolName"], json!("read_file"));
    assert_eq!(entry["isTrustedEnvelope"], json!(true));
    assert_eq!(entry["rowStatus"], json!("ok"));
    // Same content, no evidence envelope: matched row, untrusted.
    let plain_row = vec![json!({"toolCallId": "c1", "toolContent": content, "status": "ok"})];
    let matched = pipeline_resume::pressure_match_batch_envelopes(&batch, 10, &calls, &plain_row);
    assert_eq!(matched["entries"][0]["isTrustedEnvelope"], json!(false));
    // Artifact ref in evidence but not in content: untrusted.
    let mismatched = vec![json!({
        "toolCallId": "c1", "toolContent": content, "status": "ok",
        "toolResultEvidence": {"resultContractVersion": "tofu.tool-result/v2", "artifactRef": format!("tool-result:{}", "b".repeat(64))},
    })];
    let matched = pipeline_resume::pressure_match_batch_envelopes(&batch, 10, &calls, &mismatched);
    assert_eq!(matched["entries"][0]["isTrustedEnvelope"], json!(false));
    // Non-string content or non-object rows invalidate the whole batch.
    let bad_batch = vec![json!({"role": "tool", "tool_call_id": "c1", "content": [1]})];
    assert_eq!(
        pipeline_resume::pressure_match_batch_envelopes(&bad_batch, 0, &calls, &trusted_row)
            ["valid"],
        json!(false)
    );
    assert_eq!(
        pipeline_resume::pressure_match_batch_envelopes(&[json!("junk")], 0, &calls, &trusted_row)
            ["valid"],
        json!(false)
    );
}

#[test]
fn pipeline_diagnostics_and_reactive_helpers_bound_their_outputs() {
    // L1 config extraction: defaults, truthy coercion, kwargs whitelist.
    let cfg = pipeline_resume::pipeline_extract_l1_config(Some(&json!({
        "disableDefaultL1": true, "steps": ["x"], "ignore_cache_prefix": 1, "evil": "drop",
    })));
    assert_eq!(cfg["disableL1"], json!(true));
    assert_eq!(cfg["ignorePrefix"], json!(true));
    assert!(cfg["l1Kwargs"].get("evil").is_none());
    assert!(cfg["l1Kwargs"].get("steps").is_some());
    let bare = pipeline_resume::pipeline_extract_l1_config(None);
    assert_eq!(bare["disableL1"], json!(false));
    // Budget diagnostic fires only at/over the ratio; remaining clamps at 0.
    assert_eq!(
        pipeline_resume::pipeline_budget_diagnostic(100, 1000, 0, 0.9, None)["record"],
        json!(false)
    );
    assert_eq!(
        pipeline_resume::pipeline_budget_diagnostic(100, 1000, 1000, 0.9, None)["record"],
        json!(false)
    );
    let hot = pipeline_resume::pipeline_budget_diagnostic(1500, 1000, 1000, 0.9, Some(&json!(3)));
    assert_eq!(hot["record"], json!(true));
    assert_eq!(hot["metrics"]["remainingTokens"], json!(0));
    assert_eq!(hot["metrics"]["overBudgetTokens"], json!(500));
    assert_eq!(hot["audit"]["round"], json!(3));
    let bad_round =
        pipeline_resume::pipeline_budget_diagnostic(950, 1000, 1000, 0.9, Some(&json!(0)));
    assert_eq!(
        bad_round["audit"]["round"],
        Value::Null,
        "non-positive rounds do not audit"
    );
    // Analytics reduction uses the shared bounded math.
    let info = pipeline_resume::pipeline_analytics_info("conv", 2, 0, 5_000, 3, 2, "window");
    assert_eq!(info["reduction_pct"], json!(0.0));
    // Reactive reasons: reported tokens win, then wire size, then generic.
    assert_eq!(
        pipeline_resume::reactive_pre_reason(Some(12_345), 0, 0),
        "prompt too long: 12,345 tokens"
    );
    assert!(pipeline_resume::reactive_pre_reason(Some(0), 3_000_000, 1_000_000).contains("MB"));
    assert_eq!(
        pipeline_resume::reactive_pre_reason(None, 0, 0),
        "API rejected request as too long"
    );
    // Phase0: preserve_source suppresses stripping even when both over.
    let both_over =
        pipeline_resume::reactive_phase0_decision(999_999, 1_000_000, 2_000_000, 1_000_000, true);
    assert_eq!(both_over["trigger"], "wire+tokens");
    assert_eq!(both_over["shouldStrip"], json!(false));
    let tokens_only =
        pipeline_resume::reactive_phase0_decision(999_999, 1_000_000, 0, 1_000_000, false);
    assert_eq!(tokens_only["trigger"], "tokens");
    assert_eq!(tokens_only["shouldStrip"], json!(true));
    let neither = pipeline_resume::reactive_phase0_decision(10, 1_000_000, 0, 1_000_000, false);
    assert_eq!(
        neither["trigger"], "tokens",
        "trigger label defaults to tokens branch"
    );
    assert_eq!(neither["shouldStrip"], json!(false));
    // Layer1 steps: explicit wins verbatim; defaults compose by flags.
    let explicit = json!(["custom"]);
    assert_eq!(
        pipeline_resume::layer1_default_steps(Some(&explicit), true, true),
        explicit
    );
    let defaults = pipeline_resume::layer1_default_steps(None, true, false);
    let names: Vec<&str> = defaults
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(names.contains(&"fold_paired_interstitial"));
    assert!(!names.contains(&"compact_cold_assistant"));
    assert_eq!(
        pipeline_resume::layer1_sent_step_start(
            &["user".into(), "assistant".into(), "tool".into()],
            3
        ),
        Some(1)
    );
    assert_eq!(
        pipeline_resume::layer1_sent_step_start(&["user".into()], 3),
        None
    );
    assert_eq!(
        pipeline_resume::layer1_sent_step_start(&["assistant".into()], 0),
        None
    );
    assert_eq!(
        pipeline_resume::layer1_format_verdict(&json!({})),
        "pricing unverified"
    );
    let verdict = pipeline_resume::layer1_format_verdict(&json!({
        "pricing_known": true, "rewrite_cost_tokens": 120.0, "cache_write_mul": 1.25,
        "keep_cost_tokens": 80.0, "cache_read_mul": 0.1, "admitted": true,
    }));
    assert!(verdict.contains("< keep"), "{verdict}");
}
