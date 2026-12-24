//! Behavioral-semantics test suite for `tofu_channels_router::router` and `util`.
//!
//! Covers:
//! - `router::portfolio`: ranking (free vs priced, dominant resource share, exact tie-breakers),
//!   `work_identity`, every `start_blockers` cause, `ledger`, `counts`, `why`/`cost`/`deferral_detail`
//!   localized templates, `render_digest`, `provider_deferral`/`gpu_deferral`, `kill_triggered`,
//!   `build_opportunity`, `check_frozen_match`, full `transition` state machine & illegal edges,
//!   `select_expired`, `start_note`, `build_admission`.
//! - `router::digest` & `router::digest_messages`: all 7 locale catalogs key parity & fallback,
//!   `project_name`, `stamp`, `window_since`, `fault_section` grouping/sorting/role filtering,
//!   `select_deliveries`, `select_silent`, `render` (empty suppression, blocking-first ordering,
//!   hours vs days aging, slips, portfolio integration), `format_outbox_results`.
//! - `router::scoped_directive`, `router::owner_ops`, `router::relay_forwarding`: path normalization,
//!   directive validation/revocation/broadcast kill-switch, owner settings classification & toggle
//!   guards, restart protection & control arg validation, project lifecycle/repair/instructions/
//!   projects/held/questions/home/exec_health, and relay/forwarding pure ops.
//! - `router::watchdog`: fault signals (turn failure + billing stop, outbox, channel status),
//!   snapshot aggregation & stall predicate, review scheduling & fingerprinting, quota alert
//!   transitions & settlement, compute patrol planning & resolution, tool notices, storage fence.
//! - `util`: hashing, HTML escaping, canonical JSON, time formatting, Python numeric formatting,
//!   ISO parsing, and non-recursive single-pass template formatting.

use std::collections::BTreeSet;

use serde_json::{json, Value};
use tofu_channels_router::error::RpcError;
use tofu_channels_router::router;
use tofu_channels_router::router::scoped_directive::{
    build_validated_scoped_directive, compute_directive_id, guard_legacy_broadcast_disabled,
    mark_directive_revoked, normalize_exact_project_path, DirectiveOriginKind, EmitDirectiveInput,
    RouterTurnReceipt, MAX_CLEAN_OBJECTIVE_CHARS, MAX_CONSTRAINTS_COUNT,
};
use tofu_channels_router::util;

fn call(op: &str, payload: &Value) -> Result<Value, RpcError> {
    router::dispatch(op, payload)
}

fn assert_val_err(err: RpcError, needle: &str) {
    assert_eq!(err.error_type, "ValueError", "err={err:?}");
    assert!(
        err.message.contains(needle),
        "expected message containing {needle:?}, got {:?}",
        err.message
    );
}

#[test]
fn portfolio_ranking_blockers_capacity_kill_triggers_and_state_transitions() {
    // 1. Ranking: free items beat priced; priced ranked by valueShare / dominantResourceShare;
    //    exact tie-breakers: deadline asc -> createdAt asc -> opportunityId asc; non-proposed excluded.
    let c_free_late = json!({
        "opportunityId": "opp-b",
        "state": "proposed",
        "value": {"unit": "cny_per_day", "amount": 100.0, "probability": 0.5},
        "validation": {"cost": {"gpuHours": 0, "modelCny": 0, "wallHours": 0}},
        "deadline": 5000,
        "createdAt": 100,
    });
    let c_free_early = json!({
        "opportunityId": "opp-a",
        "state": "proposed",
        "value": {"unit": "cny_per_day", "amount": 100.0, "probability": 0.5},
        "validation": {"cost": {"gpuHours": 0, "modelCny": 0, "wallHours": 0}},
        "deadline": 2000,
        "createdAt": 200,
    });
    let c_priced_high_eff = json!({
        "opportunityId": "opp-c",
        "state": "proposed",
        "value": {"unit": "cny_per_day", "amount": 200.0, "probability": 1.0},
        "validation": {"cost": {"gpuHours": 1.0, "modelCny": 10.0, "wallHours": 1.0}},
        "deadline": 9000,
        "createdAt": 10,
    });
    let c_priced_low_eff = json!({
        "opportunityId": "opp-d",
        "state": "proposed",
        "value": {"unit": "cny_per_day", "amount": 200.0, "probability": 1.0},
        "validation": {"cost": {"gpuHours": 9.0, "modelCny": 10.0, "wallHours": 1.0}},
        "deadline": 1000,
        "createdAt": 1,
    });
    let c_started = json!({
        "opportunityId": "opp-started",
        "state": "started",
        "value": {"unit": "cny_per_day", "amount": 9999.0, "probability": 1.0},
        "validation": {"cost": {"gpuHours": 0, "modelCny": 0, "wallHours": 0}},
    });
    let ranked = call(
        "portfolio.rank",
        &json!({"candidates": [c_free_late, c_priced_low_eff, c_started, c_priced_high_eff, c_free_early]}),
    )
    .expect("rank")["ranked"]
        .as_array()
        .unwrap()
        .clone();
    let ids: Vec<&str> = ranked
        .iter()
        .map(|r| r["opportunity"]["opportunityId"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["opp-a", "opp-b", "opp-c", "opp-d"]);
    assert_eq!(ranked[0]["score"], Value::Null);
    assert_eq!(ranked[0]["dominantResourceShare"], json!(0.0));
    assert!(ranked[2]["score"].as_f64().unwrap() > ranked[3]["score"].as_f64().unwrap());

    // 2. work_identity collapses whitespace and lowercases problem.
    let wid = call(
        "portfolio.work_identity",
        &json!({"opportunity": {"projectPath": "/p/a", "problem": "  Fix   SLOW\nQuery  "}}),
    )
    .expect("work_identity");
    assert_eq!(
        wid,
        json!({"project_path": "/p/a", "problem": "fix slow query"})
    );

    // 3. start_blockers: every blocker variant + clear when owner approved & deps delivered.
    let base_cand = json!({
        "opportunityId": "opp-1",
        "projectPath": "/p/a",
        "problem": "Optimize cache",
        "approval": {"required": true, "grantedTurnId": null},
        "instructionId": null,
        "dependencies": ["dep-1", "dep-2"],
    });
    let b1 = call(
        "portfolio.start_blockers",
        &json!({
            "candidate": base_cand,
            "router_conversation_id": "r-1",
            "dependency_states": {"dep-1": "delivered", "dep-2": "started"},
            "active": [{"opportunityId": "opp-dup", "projectPath": "/p/a", "problem": "optimize   cache"}],
            "ahead": [],
        }),
    )
    .unwrap()["blockers"]
        .clone();
    assert_eq!(
        b1,
        json!([
            "owner_approval",
            "no_authority",
            "dependency:dep-2",
            "duplicate:opp-dup"
        ])
    );

    // Authority states: unknown, paused, cancelled, replaced_router, other_project.
    for (instr, expected) in [
        (Value::Null, "unknown_authority"),
        (
            json!({"state": "paused", "routerConversationId": "r-1"}),
            "authority_paused",
        ),
        (
            json!({"state": "cancelled", "routerConversationId": "r-1"}),
            "authority_cancelled",
        ),
        (
            json!({"state": "active", "routerConversationId": "r-old"}),
            "authority_replaced_router",
        ),
        (
            json!({"state": "active", "routerConversationId": "r-1", "projectPath": "/p/other"}),
            "authority_other_project",
        ),
    ] {
        let bl = call(
            "portfolio.start_blockers",
            &json!({
                "candidate": {
                    "opportunityId": "opp-2",
                    "projectPath": "/p/a",
                    "problem": "unique",
                    "approval": {"required": false},
                    "instructionId": "ri-1",
                    "dependencies": [],
                },
                "instruction": instr,
                "router_conversation_id": "r-1",
            }),
        )
        .unwrap()["blockers"]
            .clone();
        assert_eq!(bl, json!([expected]), "instruction={expected}");
    }

    // Granted owner approval bypasses instruction checks; delivered deps clear all blockers.
    let clear = call(
        "portfolio.start_blockers",
        &json!({
            "candidate": {
                "opportunityId": "opp-3",
                "projectPath": "/p/a",
                "problem": "clear",
                "approval": {"required": true, "grantedTurnId": "turn-owner-1"},
                "dependencies": ["dep-1"],
            },
            "router_conversation_id": "r-1",
            "dependency_states": {"dep-1": "delivered"},
        }),
    )
    .unwrap()["blockers"]
        .clone();
    assert_eq!(clear, json!([]));

    // 4. build_opportunity, check_frozen_match, digest, build_admission, full transition lifecycle.
    assert_val_err(
        call(
            "portfolio.build_opportunity",
            &json!({
                "project_path": "/p/a",
                "arguments": {
                    "title": "GPU bench",
                    "problem": "slow",
                    "validation": {"step": "bench", "gpu_hours": 2.0},
                    "kill_condition": {"metric": "tps", "comparator": "<", "threshold": 100, "within_hours": 4}
                }
            }),
        )
        .unwrap_err(),
        "names its gpu_queue",
    );
    assert_val_err(
        call(
            "portfolio.build_opportunity",
            &json!({
                "project_path": "/p/a",
                "arguments": {
                    "deadline": "not-a-date",
                    "validation": {"step": "bench", "gpu_hours": 0},
                    "kill_condition": {"metric": "tps", "comparator": "<", "threshold": 100, "within_hours": 4}
                }
            }),
        )
        .unwrap_err(),
        "ISO date-time",
    );

    let mut opp = call(
        "portfolio.build_opportunity",
        &json!({
            "project_path": "/p/a",
            "arguments": {
                "title": "Fast index",
                "problem": "High query latency",
                "source": "owner",
                "evidence": ["bench.log"],
                "value": {"unit": "cny_per_day", "amount": 500.0, "probability": 0.8},
                "validation": {
                    "step": "Run A/B benchmark",
                    "gpu_hours": 4.0,
                    "model_cny": 12.5,
                    "wall_hours": 2.0,
                    "gpu_queue": {"connection": "ssh-gpu", "queue": "a100", "gpu_type": "A100", "gpu_count": 2},
                },
                "approval_required": true,
                "approval_reason": "Uses shared GPU queue",
                "kill_condition": {"metric": "p99_ms", "comparator": ">=", "threshold": 200.0, "within_hours": 6},
                "deadline": "2026-12-20T12:00:00Z",
                "instruction_id": "ri-1",
            }
        }),
    )
    .expect("build_opportunity")["opportunity"]
        .clone();
    opp["opportunityId"] = json!("opp-100");
    opp["state"] = json!("proposed");
    opp["startAttempt"] = json!(0);

    // Frozen match detects single-field tamper.
    assert_eq!(
        call(
            "portfolio.check_frozen_match",
            &json!({"existing": opp, "candidate": opp})
        )
        .unwrap()["matches"],
        json!(true)
    );
    let mut tampered = opp.clone();
    tampered["title"] = json!("Tampered title");
    assert_eq!(
        call(
            "portfolio.check_frozen_match",
            &json!({"existing": opp, "candidate": tampered})
        )
        .unwrap()["matches"],
        json!(false)
    );
    let d1 = call("portfolio.digest", &json!({"value": {"b": 2, "a": 1}})).unwrap()["digest"]
        .as_str()
        .unwrap()
        .to_owned();
    let d2 = call("portfolio.digest", &json!({"value": {"a": 1, "b": 2}})).unwrap()["digest"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(d1, d2);
    assert_eq!(d1.len(), 64);

    // Approve -> defer -> begin -> release (startAttempt + 1) -> begin -> dispatched -> settle (delivered).
    assert_val_err(
        call(
            "portfolio.transition",
            &json!({"transition": "approve", "current": opp, "turn_id": "", "now_ms": 1000}),
        )
        .unwrap_err(),
        "no Turn ID",
    );
    let approved = call(
        "portfolio.transition",
        &json!({"transition": "approve", "current": opp, "turn_id": "turn-ok", "now_ms": 1000}),
    )
    .expect("approve")["value"]
        .clone();
    assert_eq!(approved["approval"]["grantedTurnId"], json!("turn-ok"));

    let admission = call(
        "portfolio.build_admission",
        &json!({
            "opportunity": approved,
            "entry": {"score": 1.75, "valueShare": 0.5, "dominantResourceShare": 0.25},
            "position": 0,
            "ranked_len": 3,
            "resources": {"model": "gpt-5", "gpuQueue": "a100"},
        }),
    )
    .expect("build_admission")["admission"]
        .clone();
    assert_eq!(admission["rank"], json!(1));
    assert_eq!(
        admission["authority"],
        json!({"kind": "approval", "id": "turn-ok"})
    );

    // Instruction-authorized admission when not owner-approved.
    let instr_adm = call(
        "portfolio.build_admission",
        &json!({"opportunity": opp, "entry": {}, "position": 1, "ranked_len": 3}),
    )
    .unwrap()["admission"]
        .clone();
    assert_eq!(
        instr_adm["authority"],
        json!({"kind": "instruction", "id": "ri-1"})
    );

    let deferred = call(
        "portfolio.transition",
        &json!({"transition": "defer", "current": approved, "deferral": {"reason": "gpu_queue_full"}, "now_ms": 1500}),
    )
    .expect("defer")["value"]
        .clone();
    assert_eq!(deferred["deferral"]["reason"], json!("gpu_queue_full"));

    assert_val_err(
        call(
            "portfolio.transition",
            &json!({"transition": "begin", "current": deferred, "started_by": "worker", "now_ms": 2000}),
        )
        .unwrap_err(),
        "started_by must be review or router",
    );
    let started1 = call(
        "portfolio.transition",
        &json!({"transition": "begin", "current": deferred, "started_by": "review", "review_id": "rev-1", "admission": admission, "now_ms": 2000}),
    )
    .expect("begin")["value"]
        .clone();
    assert_eq!(started1["state"], json!("started"));
    assert_eq!(started1["deferral"], Value::Null);
    assert_eq!(
        started1["initiative"]["trigger"],
        json!("portfolio:opp-100:0")
    );
    assert_eq!(
        started1["initiative"]["promise"]["dueAt"],
        json!(2000 + 6 * 3_600_000)
    );

    // Illegal transitions on started: approve/begin/defer all refused.
    assert_val_err(
        call(
            "portfolio.transition",
            &json!({"transition": "approve", "current": started1, "turn_id": "t"}),
        )
        .unwrap_err(),
        "Only a proposed opportunity",
    );
    assert_val_err(
        call(
            "portfolio.transition",
            &json!({"transition": "begin", "current": started1, "started_by": "router"}),
        )
        .unwrap_err(),
        "never restarted",
    );
    assert_val_err(
        call(
            "portfolio.transition",
            &json!({"transition": "defer", "current": started1}),
        )
        .unwrap_err(),
        "Only a proposal is deferred",
    );

    // Unaccepted start releases back to proposed with startAttempt=1.
    let released = call(
        "portfolio.transition",
        &json!({"transition": "release", "current": started1, "deferral": {"reason": "start_failed"}, "now_ms": 2500}),
    )
    .expect("release")["value"]
        .clone();
    assert_eq!(released["state"], json!("proposed"));
    assert_eq!(released["startAttempt"], json!(1));

    let started2 = call(
        "portfolio.transition",
        &json!({"transition": "begin", "current": released, "started_by": "router", "admission": admission, "now_ms": 3000}),
    )
    .expect("begin retry")["value"]
        .clone();
    assert_eq!(
        started2["initiative"]["trigger"],
        json!("portfolio:opp-100:1")
    );

    assert_val_err(
        call(
            "portfolio.transition",
            &json!({"transition": "dispatched", "current": started2, "disposition": "invalid"}),
        )
        .unwrap_err(),
        "Invalid dispatch disposition",
    );
    let dispatched = call(
        "portfolio.transition",
        &json!({"transition": "dispatched", "current": started2, "disposition": "queued", "command_id": "cmd-1", "now_ms": 3500}),
    )
    .expect("dispatched")["value"]
        .clone();
    // Accepted start cannot be released anymore.
    assert_val_err(
        call(
            "portfolio.transition",
            &json!({"transition": "release", "current": dispatched}),
        )
        .unwrap_err(),
        "Only an unaccepted start",
    );

    // start_note renders structured JSON with rank and killCondition.
    let note_str = call("portfolio.start_note", &json!({"opportunity": dispatched}))
        .expect("start_note")["note"]
        .as_str()
        .unwrap()
        .to_owned();
    let note_json: Value = serde_json::from_str(&note_str).expect("valid start_note json");
    assert_eq!(note_json["opportunityId"], json!("opp-100"));
    assert_eq!(
        note_json["whyNow"]["rank"],
        json!("1 of 3 by expected value per unit of cost")
    );

    // Settle below kill threshold -> delivered; at/above threshold -> negative (kill_condition).
    let settled_ok = call(
        "portfolio.transition",
        &json!({
            "transition": "settle",
            "current": dispatched,
            "outcome": {"amount": 600.0, "metric_value": 150.0, "evidence": ["metrics.json"], "note": "Great"},
            "now_ms": 5000,
        }),
    )
    .expect("settle delivered")["value"]
        .clone();
    assert_eq!(settled_ok["state"], json!("delivered"));
    assert_eq!(settled_ok["outcome"]["reason"], json!("measured"));

    let settled_killed = call(
        "portfolio.transition",
        &json!({
            "transition": "settle",
            "current": dispatched,
            "outcome": {"amount": 50.0, "metric_value": 200.0, "evidence": ["metrics.json"]},
            "now_ms": 5000,
        }),
    )
    .expect("settle killed")["value"]
        .clone();
    assert_eq!(settled_killed["state"], json!("negative"));
    assert_eq!(settled_killed["outcome"]["reason"], json!("kill_condition"));

    // Close on terminal is idempotent noop; close with "delivered" rejected; unknown transition rejected.
    let close_noop = call(
        "portfolio.transition",
        &json!({"transition": "close", "current": settled_ok, "verdict": "dropped", "now_ms": 6000}),
    )
    .expect("close noop");
    assert_eq!(close_noop["noop"], json!(true));
    assert_eq!(close_noop["value"]["state"], json!("delivered"));

    assert_val_err(
        call(
            "portfolio.transition",
            &json!({"transition": "close", "current": opp, "verdict": "delivered"}),
        )
        .unwrap_err(),
        "negative or dropped",
    );
    let closed_drop = call(
        "portfolio.transition",
        &json!({"transition": "close", "current": opp, "verdict": "dropped", "reason": "obsolete", "now_ms": 6000}),
    )
    .expect("close dropped")["value"]
        .clone();
    assert_eq!(closed_drop["state"], json!("dropped"));
    assert_val_err(
        call(
            "portfolio.transition",
            &json!({"transition": "bogus", "current": opp}),
        )
        .unwrap_err(),
        "Unknown portfolio transition bogus",
    );

    // 5. kill_triggered across all 5 comparators + null + errors.
    for (comp, metric, threshold, expected) in [
        ("<", 9.0, 10.0, true),
        ("<", 10.0, 10.0, false),
        ("<=", 10.0, 10.0, true),
        (">", 11.0, 10.0, true),
        (">=", 10.0, 10.0, true),
        ("==", 10.0, 10.0, true),
        ("==", 9.9, 10.0, false),
    ] {
        assert_eq!(
            call(
                "portfolio.kill_triggered",
                &json!({"condition": {"comparator": comp, "threshold": threshold}, "metric_value": metric})
            )
            .unwrap()["triggered"],
            json!(expected),
            "{metric} {comp} {threshold}"
        );
    }
    assert_eq!(
        call(
            "portfolio.kill_triggered",
            &json!({"condition": {"comparator": "<", "threshold": 1}, "metric_value": null})
        )
        .unwrap()["triggered"],
        json!(false)
    );
    assert_val_err(
        call(
            "portfolio.kill_triggered",
            &json!({"condition": {"comparator": "!=", "threshold": 1}, "metric_value": 1}),
        )
        .unwrap_err(),
        "Unknown comparator !=",
    );

    // 6. ledger, counts, select_expired.
    let ledger_rows = call(
        "portfolio.ledger",
        &json!({"opportunities": [opp, dispatched, settled_ok, settled_killed, closed_drop]}),
    )
    .unwrap()["rows"]
        .clone();
    assert_eq!(ledger_rows.as_array().unwrap().len(), 1);
    assert_eq!(ledger_rows[0]["unit"], json!("cny_per_day"));
    assert_eq!(ledger_rows[0]["initiatives"], json!(3));
    assert_eq!(ledger_rows[0]["running"], json!(1));
    assert_eq!(ledger_rows[0]["delivered"], json!(1));
    assert_eq!(ledger_rows[0]["negative"], json!(1));
    assert_eq!(ledger_rows[0]["promised"], json!(1200.0));
    assert_eq!(ledger_rows[0]["measured"], json!(600.0));

    let cts = call(
        "portfolio.counts",
        &json!({"opportunities": [opp, dispatched, settled_ok, settled_killed, closed_drop]}),
    )
    .unwrap()["counts"]
        .clone();
    assert_eq!(
        cts,
        json!({"proposed": 1, "started": 1, "delivered": 1, "negative": 1, "dropped": 1, "awaitingOwner": 1})
    );

    let expired = call(
        "portfolio.select_expired",
        &json!({
            "opportunities": [
                {"opportunityId": "p-exp", "state": "proposed", "deadline": 1000},
                {"opportunityId": "p-ok", "state": "proposed", "deadline": 5000},
                {"opportunityId": "s-exp", "state": "started", "initiative": {"promise": {"dueAt": 2000}}},
                {"opportunityId": "s-ok", "state": "started", "initiative": {"promise": {"dueAt": 9000}}},
            ],
            "now_ms": 2000,
        }),
    )
    .unwrap()["actions"]
        .clone();
    assert_eq!(expired.as_array().unwrap().len(), 2);
    assert_eq!(expired[0]["opportunity_id"], json!("p-exp"));
    assert_eq!(expired[0]["verdict"], json!("dropped"));
    assert_eq!(expired[1]["opportunity_id"], json!("s-exp"));
    assert_eq!(expired[1]["verdict"], json!("negative"));

    // 7. provider_deferral, gpu_deferral, why, cost, deferral_detail, render_digest.
    assert_eq!(
        call(
            "portfolio.provider_deferral",
            &json!({"route": {"admissible": true}, "now_ms": 100})
        )
        .unwrap()["deferral"],
        Value::Null
    );
    let pdef_missing = call(
        "portfolio.provider_deferral",
        &json!({"route": {"admissible": false, "model": "gpt-5", "holds": []}, "now_ms": 100}),
    )
    .unwrap()["deferral"]
        .clone();
    assert_eq!(pdef_missing["reason"], json!("model_route_unavailable"));
    let pdef_missing_zh = call(
        "portfolio.deferral_detail",
        &json!({"deferral": pdef_missing, "opportunity": opp, "language": "zh"}),
    )
    .unwrap()["detail"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(pdef_missing_zh.contains("gpt-5"));
    assert_ne!(pdef_missing_zh, pdef_missing["detail"].as_str().unwrap());

    let pdef_named = call(
        "portfolio.provider_deferral",
        &json!({
            "route": {
                "admissible": false,
                "model": "gpt-5",
                "holds": [
                    {"key": "k1", "model": "gpt-5", "reason": "rate_limit", "until": 200.0, "providerNamed": true},
                    {"key": "k2", "model": "gpt-5", "reason": "quota", "until": 150.0, "providerNamed": true},
                ]
            },
            "now_ms": 100,
        }),
    )
    .unwrap()["deferral"]
        .clone();
    assert_eq!(pdef_named["reason"], json!("provider_rate_limited"));
    assert_eq!(pdef_named["retryAt"], json!(150_000));
    let pdef_named_en = call(
        "portfolio.deferral_detail",
        &json!({"deferral": pdef_named, "opportunity": opp, "language": "en"}),
    )
    .unwrap()["detail"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(pdef_named_en.contains("gpt-5"));

    let pdef_unnamed = call(
        "portfolio.provider_deferral",
        &json!({
            "route": {"admissible": false, "model": "gpt-5", "holds": [{"reason": "rate_limit", "until": 200.0, "providerNamed": false}]},
            "now_ms": 100,
        }),
    )
    .unwrap()["deferral"]
        .clone();
    assert_eq!(pdef_unnamed["retryAt"], Value::Null);

    // GPU deferral: error -> unreadable, insufficient -> full, sufficient -> null.
    let gdef_err = call(
        "portfolio.gpu_deferral",
        &json!({"opportunity": opp, "error": "TimeoutError: ssh timed out", "now_ms": 500}),
    )
    .unwrap()["deferral"]
        .clone();
    assert_eq!(gdef_err["reason"], json!("gpu_queue_unreadable"));
    let gdef_err_loc = call(
        "portfolio.deferral_detail",
        &json!({"deferral": gdef_err, "opportunity": opp, "language": "en"}),
    )
    .unwrap()["detail"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(gdef_err_loc.contains("a100") && gdef_err_loc.contains("TimeoutError"));

    let gdef_full = call(
        "portfolio.gpu_deferral",
        &json!({"opportunity": opp, "rows": [{"kind": "gpu", "name": "A100", "available": 1}], "now_ms": 500}),
    )
    .unwrap()["deferral"]
        .clone();
    assert_eq!(gdef_full["reason"], json!("gpu_queue_full"));
    let gdef_full_loc = call(
        "portfolio.deferral_detail",
        &json!({"deferral": gdef_full, "opportunity": opp, "language": "en"}),
    )
    .unwrap()["detail"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(gdef_full_loc.contains("a100") && gdef_full_loc.contains("A100"));

    assert_eq!(
        call(
            "portfolio.gpu_deferral",
            &json!({"opportunity": opp, "rows": [{"kind": "gpu", "name": "A100", "available": 4}], "now_ms": 500})
        )
        .unwrap()["deferral"],
        Value::Null
    );

    // start_failed deferral detail localization.
    let sf_det = call(
        "portfolio.deferral_detail",
        &json!({
            "deferral": {
                "reason": "start_failed",
                "detail": "The Project Router did not accept the forwarded request (busy); retry with the same arguments",
                "observed": {"disposition": "busy"},
            },
            "opportunity": opp,
            "language": "en",
        }),
    )
    .unwrap()["detail"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(sf_det.contains("Project Router") && sf_det.contains("busy"));

    // why & cost lines (with complete usage, incomplete usage, queued missing usage).
    let why = call(
        "portfolio.why",
        &json!({"opportunity": dispatched, "language": "en"}),
    )
    .unwrap()["text"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        why.contains("1/3")
            && why.contains("1.75")
            && why.contains("gpt-5")
            && why.contains("a100")
    );

    let cost_full = call(
        "portfolio.cost",
        &json!({"opportunity": dispatched, "usage": {"tokens": 12345, "modelRequests": 4, "usageComplete": false}, "language": "en"}),
    )
    .unwrap()["text"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(cost_full.contains("12,345 tokens / 4"));
    assert!(cost_full.contains("¥12.5"));

    let cost_queued = call(
        "portfolio.cost",
        &json!({"opportunity": dispatched, "language": "en"}),
    )
    .unwrap()["text"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(cost_queued.contains("¥12.5"));

    // render_digest: empty returns null section; populated returns all 4 subsections and exact counts.
    let empty_pd = call(
        "portfolio.render_digest",
        &json!({"view": {"open": [], "closed": [], "running": []}, "language": "en"}),
    )
    .unwrap();
    assert_eq!(empty_pd, json!({"section": Value::Null, "counts": {}}));

    let full_pd = call(
        "portfolio.render_digest",
        &json!({
            "view": {
                "open": [
                    {"opportunity": opp, "startBlockers": ["owner_approval"], "deferral": pdef_named},
                ],
                "running": [dispatched],
                "closed": [settled_ok, settled_killed],
            },
            "usages": {"opp-100": {"tokens": 5000, "modelRequests": 2, "usageComplete": true}},
            "language": "en",
        }),
    )
    .unwrap();
    let pd_sec = full_pd["section"].as_str().unwrap();
    assert!(pd_sec.contains("Fast index"));
    assert!(pd_sec.contains("5,000 tokens / 2"));
    assert!(pd_sec.contains("kill_condition"));
    assert_eq!(
        full_pd["counts"],
        json!({"awaiting_owner": 1, "started": 1, "delivered": 1, "negative": 1, "running": 1, "deferred": 1})
    );
}

#[test]
fn digest_messages_localization_fault_rendering_and_outbox_formatting() {
    // 1. All 7 locales have exact key parity and unique localized titles; unknown falls back to zh.
    let catalogs = call("digest_messages.all_catalogs", &json!({})).expect("all_catalogs")
        ["catalogs"]
        .as_object()
        .unwrap()
        .clone();
    let expected_langs = ["zh", "en", "ja", "ko", "fr", "de", "ru"];
    assert_eq!(catalogs.len(), expected_langs.len());
    let zh_keys: BTreeSet<&String> = catalogs["zh"].as_object().unwrap().keys().collect();
    for lang in expected_langs {
        let keys: BTreeSet<&String> = catalogs[lang].as_object().unwrap().keys().collect();
        assert_eq!(keys, zh_keys, "locale {lang} key mismatch");
    }
    assert_eq!(
        call(
            "digest_messages.normalize_language",
            &json!({"language": "EN"})
        )
        .unwrap()["language"],
        json!("en")
    );
    assert_eq!(
        call(
            "digest_messages.normalize_language",
            &json!({"language": "tlh"})
        )
        .unwrap()["language"],
        json!("zh")
    );
    let en_msgs = call("digest_messages.messages", &json!({"language": "en"})).unwrap();
    assert_eq!(en_msgs["language"], json!("en"));
    assert_eq!(en_msgs["messages"]["title"], json!("Daily digest"));

    // 2. project_name, stamp, window_since.
    assert_eq!(
        call("digest.project_name", &json!({"path": "/workspace/alpha/"})).unwrap()["name"],
        json!("alpha")
    );
    assert_eq!(
        call("digest.stamp", &json!({"milliseconds": 0})).unwrap()["stamp"],
        json!("\u{2014}")
    );
    assert_eq!(
        call("digest.stamp", &json!({"milliseconds": false})).unwrap()["stamp"],
        json!("\u{2014}")
    );
    assert_eq!(
        call("digest.stamp", &json!({"milliseconds": "bad"})).unwrap()["stamp"],
        json!("\u{2014}")
    );
    let real_stamp = call(
        "digest.stamp",
        &json!({"milliseconds": 1_700_000_000_000i64}),
    )
    .unwrap()["stamp"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(real_stamp.len(), 11); // "MM-DD HH:MM"
    assert_eq!(
        call(
            "digest.window_since",
            &json!({"value": "2026-12-13T08:30:45Z"})
        )
        .unwrap()["window"],
        json!("2026-12-13 08:30")
    );

    // 3. fault_section: grouping, count-descending sort, excludes global_router & watchdog projects.
    assert_eq!(
        call(
            "digest.fault_section",
            &json!({"signals": [], "language": "en"})
        )
        .unwrap()["section"],
        Value::Null
    );
    let faults = json!([
        {"error": {"kind": "provider_timeout"}, "subject": {"conversationId": "c1", "role": "coordinator", "projectPath": "/ws/beta"}, "createdAt": 1_700_000_100_000i64},
        {"error": {"kind": "provider_timeout"}, "subject": {"conversationId": "c1", "role": "coordinator", "projectPath": "/ws/alpha"}, "createdAt": 1_700_000_050_000i64},
        {"error": {"kind": "custom_fault"}, "subject": {"conversationId": "", "role": "global_router", "projectPath": "/ws/router-home"}, "createdAt": 1_700_000_200_000i64},
    ]);
    let fsec = call(
        "digest.fault_section",
        &json!({
            "signals": faults,
            "language": "en",
            "titles": {"err.k.provider_timeout.title": "Provider timeout"},
        }),
    )
    .unwrap()["section"]
        .as_str()
        .unwrap()
        .to_owned();
    let timeout_pos = fsec.find("Provider timeout").expect("known title");
    let custom_pos = fsec.find("custom_fault").expect("unknown fallback");
    assert!(
        timeout_pos < custom_pos,
        "higher-count fault must appear first"
    );
    assert!(fsec.contains("alpha") && fsec.contains("beta"));
    assert!(
        !fsec.contains("router-home"),
        "global_router home must be excluded from projects"
    );

    // 4. select_deliveries & select_silent.
    let projects = json!([
        {"project_path": "/ws/alpha", "active_workers": 2, "last_report": null},
        {"project_path": "/ws/beta", "active_workers": 1, "last_report": {"kind": "delivery", "unread": true, "title": "v1 shipped"}},
        {"project_path": "/ws/gamma", "active_workers": 0, "last_report": {"kind": "delivery", "unread": false, "title": "old"}},
        {"project_path": "/ws/delta", "active_workers": 3, "last_report": {"kind": "progress", "unread": true, "title": "wip"}},
    ]);
    assert_eq!(
        call("digest.select_deliveries", &json!({"projects": projects})).unwrap()["deliveries"],
        json!([{"title": "v1 shipped", "project": "/ws/beta"}])
    );
    assert_eq!(
        call("digest.select_silent", &json!({"projects": projects})).unwrap()["silent"],
        json!(["alpha"])
    );

    // 5. Full digest.render: blocking-first questions, hours vs days aging, overdue slips, faults, deliveries, silent, portfolio.
    let now_ms = 1_700_200_000_000i64;
    let rendered = call(
        "digest.render",
        &json!({
            "language": "en",
            "now_ms": now_ms,
            "stamp": "12-13 09:00",
            "date": "2026-12-13",
            "previous_run": "2026-12-12T09:00:00Z",
            "questions": [
                {"question": "Pick color?", "blocking": false, "createdAt": now_ms - 5 * 3_600_000, "coordinatorId": "c-ui", "default": "blue"},
                {"question": "Approve schema drop?", "blocking": true, "createdAt": now_ms - 72 * 3_600_000, "coordinatorId": "c-db"},
            ],
            "overdue": [
                {"title": "Ship migration", "project": "/ws/db", "dueAt": now_ms - 3_600_000, "slips": 2},
            ],
            "faults": faults,
            "error_titles": {"err.k.provider_timeout.title": "Provider timeout"},
            "deliveries": [{"title": "v1 shipped", "project": "/ws/beta"}],
            "silent": ["alpha"],
            "portfolio_section": "Portfolio summary body",
            "portfolio_counts": {"started": 1, "delivered": 2},
        }),
    )
    .expect("digest render");
    let text = rendered["text"].as_str().unwrap();
    let blocking_idx = text
        .find("⏸ Approve schema drop?")
        .expect("blocking question");
    let nonblocking_idx = text.find("Pick color?").expect("nonblocking question");
    assert!(
        blocking_idx < nonblocking_idx,
        "blocking questions must render first"
    );
    assert!(text.contains("3d") || text.contains("3 days") || text.contains("3"));
    assert!(text.contains("Default") || text.contains("blue"));
    assert!(text.contains("Ship migration") && text.contains("db"));
    assert!(
        text.contains("v1 shipped")
            && text.contains("alpha")
            && text.contains("Portfolio summary body")
    );
    assert!(text.contains("2026-12-12 09:00"));
    assert_eq!(rendered["counts"]["questions"], json!(2));
    assert_eq!(rendered["counts"]["overdue"], json!(1));
    assert_eq!(rendered["counts"]["faults"], json!(3));
    assert_eq!(rendered["counts"]["deliveries"], json!(1));
    assert_eq!(rendered["counts"]["silent_projects"], json!(1));
    assert_eq!(rendered["counts"]["portfolio_started"], json!(1));
    assert_eq!(rendered["counts"]["portfolio_delivered"], json!(2));

    // 6. format_outbox_results: mixed sent/queued/failed/discarded/unknown/enqueue-error + empty.
    let fmt = call(
        "digest.format_outbox_results",
        &json!({
            "entries": [
                {"label": "dx", "ok": true, "state": "sent"},
                {"label": "wx", "ok": true, "state": "queued"},
                {"label": "qq", "ok": true, "state": "failed"},
                {"label": "gh", "ok": true, "state": "mystery"},
                {"label": "wc", "ok": false, "error_detail": "bridge down"},
            ]
        }),
    )
    .unwrap();
    assert_eq!(fmt["returned"], json!(["dx", "wx", "qq", "gh"]));
    assert_eq!(fmt["failed"], json!(["qq", "wc"]));
    assert_eq!(fmt["prefix"], json!("FAILED: "));
    assert_eq!(
        fmt["details"],
        json!("dx=marked sent, wx=queued, qq=failed, gh=status unavailable, wc=enqueue failed (bridge down; commit/delivery unknown)")
    );
    let fmt_empty = call("digest.format_outbox_results", &json!({"entries": []})).unwrap();
    assert_eq!(fmt_empty["prefix"], json!(""));
    assert_eq!(fmt_empty["reason"], json!("No available command chat"));
}

#[test]
fn scoped_directive_owner_ops_and_relay_forwarding_semantics() {
    // 1. scoped_directive direct API: path canonicalization, rejections, directive IDs, revocation, broadcast guard.
    assert_eq!(
        normalize_exact_project_path(" /a//b/./c/ ").unwrap(),
        "/a/b/c"
    );
    assert_eq!(normalize_exact_project_path("a\\b\\c").unwrap(), "a/b/c");
    assert_eq!(normalize_exact_project_path("///").unwrap(), "/");
    for (bad, needle) in [
        ("", "cannot be empty"),
        ("*", "permanently disabled"),
        ("ALL", "permanently disabled"),
        (".", "permanently disabled"),
        ("..", "permanently disabled"),
        ("/a/*/b", "Invalid wildcard"),
        ("/a/b?", "Invalid wildcard"),
        ("/a/../b", "Path traversal"),
    ] {
        let e = normalize_exact_project_path(bad).unwrap_err();
        assert!(e.contains(needle), "path={bad:?} err={e:?}");
    }

    let id_triage = compute_directive_id(1, "t1", "/p/a", &DirectiveOriginKind::GlobalRouterTriage);
    let id_direct = compute_directive_id(1, "t1", "/p/a", &DirectiveOriginKind::DirectProjectChat);
    let id_rework = compute_directive_id(
        1,
        "t1",
        "/p/a",
        &DirectiveOriginKind::OptimisticMemoRework {
            memo_id: "m1".into(),
        },
    );
    assert!(id_triage.starts_with("dir:") && id_triage.len() == 36);
    assert_ne!(id_triage, id_direct);
    assert_ne!(id_direct, id_rework);

    let bound: BTreeSet<String> = ["/p/a".into(), "/p/b".into()].into_iter().collect();
    let reserved: BTreeSet<String> = ["/sys/router".into()].into_iter().collect();

    let make_input = |path: &str, obj: &str, constraints: Vec<String>| EmitDirectiveInput {
        owner_id: 7,
        source_router_conv_id: "r0".into(),
        source_turn_id: "turn-1".into(),
        target_project_path: path.into(),
        clean_objective: obj.into(),
        constraints,
        origin_kind: DirectiveOriginKind::GlobalRouterTriage,
        now_ms: 5000,
    };

    assert!(build_validated_scoped_directive(
        make_input("/sys/router", "do x", vec![]),
        &bound,
        &reserved
    )
    .unwrap_err()
    .contains("Reserved system workspace"));
    assert!(build_validated_scoped_directive(
        make_input("/p/unbound", "do x", vec![]),
        &bound,
        &reserved
    )
    .unwrap_err()
    .contains("not registered"));
    assert!(build_validated_scoped_directive(
        make_input("/p/a", "hi [ROUTER_EVIDENCE x]", vec![]),
        &bound,
        &reserved
    )
    .unwrap_err()
    .contains("forbidden relay loop header"));
    assert!(build_validated_scoped_directive(
        make_input("/p/a", &"x".repeat(MAX_CLEAN_OBJECTIVE_CHARS + 1), vec![]),
        &bound,
        &reserved,
    )
    .unwrap_err()
    .contains("clean_objective must contain"));
    assert!(build_validated_scoped_directive(
        make_input("/p/a", "ok", vec!["c".into(); MAX_CONSTRAINTS_COUNT + 1]),
        &bound,
        &reserved,
    )
    .unwrap_err()
    .contains("exceeds max"));

    let (mut dir, rec) = build_validated_scoped_directive(
        make_input(
            "/p//a/./",
            "  Ship feature  ",
            vec!["  no network  ".into(), "  ".into()],
        ),
        &bound,
        &reserved,
    )
    .expect("valid directive");
    assert_eq!(dir.target_project_path, "/p/a");
    assert_eq!(dir.clean_objective, "Ship feature");
    assert_eq!(dir.constraints, vec!["no network"]);
    assert_eq!(
        rec,
        RouterTurnReceipt::UnicastDirectiveEmitted {
            directive_id: dir.directive_id.clone(),
            target_project_path: "/p/a".into(),
            untouched_project_count: 1,
            created_at_ms: 5000,
        }
    );

    // Revocation refuses empty reason and is idempotent on repeat.
    assert_eq!(
        mark_directive_revoked(&mut dir, "  ", 6000).unwrap_err(),
        "revoke reason cannot be empty"
    );
    let rev1 = mark_directive_revoked(&mut dir, "owner cancelled", 6000).unwrap();
    let rev2 = mark_directive_revoked(&mut dir, "second reason", 9000).unwrap();
    assert_eq!(rev1, rev2);
    assert_eq!(dir.revoked_at_ms, Some(6000));
    assert_eq!(dir.revoke_reason.as_deref(), Some("owner cancelled"));

    assert!(guard_legacy_broadcast_disabled(&["/p/a".into()], true)
        .unwrap_err()
        .contains("include_workers=true"));
    assert!(
        guard_legacy_broadcast_disabled(&["/p/a".into(), "/p/b".into()], false)
            .unwrap_err()
            .contains("Multi-project broadcast")
    );
    assert!(guard_legacy_broadcast_disabled(&["/p/a".into()], false)
        .unwrap_err()
        .contains("retired"));

    // 2. owner_settings: classify, dig, same, prepare_set, list_projection, evaluate_channel_toggle.
    assert_eq!(
        call(
            "owner_settings.classify",
            &json!({"path": "model_defaults.default_model"})
        )
        .unwrap()["refusal"],
        Value::Null
    );
    assert_eq!(
        call("owner_settings.classify", &json!({"path": "feishu.app_id"})).unwrap()["refusal"]
            ["code"],
        json!("needs_owner_action")
    );
    assert_eq!(
        call(
            "owner_settings.classify",
            &json!({"path": "custom.delete_all"})
        )
        .unwrap()["refusal"]["code"],
        json!("owner_settings_not_delegated")
    );
    assert_eq!(
        call("owner_settings.classify", &json!({"path": "ui.theme"})).unwrap()["refusal"]["code"],
        json!("owner_settings_unsupported")
    );

    assert_eq!(
        call(
            "owner_settings.dig",
            &json!({"document": {"a": {"b": 42}}, "path": "a.b"})
        )
        .unwrap(),
        json!({"value": 42, "found": true})
    );
    assert_eq!(
        call(
            "owner_settings.dig",
            &json!({"document": {"a": 1}, "path": "a.b"})
        )
        .unwrap(),
        json!({"value": Value::Null, "found": false})
    );
    assert_eq!(
        call(
            "owner_settings.same",
            &json!({"readback": ["b", "a"], "value": ["a", "b"]})
        )
        .unwrap()["same"],
        json!(true)
    );

    let prep = call(
        "owner_settings.prepare_set",
        &json!({
            "path": "model_defaults.default_model",
            "value": "gpt-5",
            "current": {"model_defaults": {"fallback_model": "gpt-4"}},
        }),
    )
    .expect("prepare_set");
    assert_eq!(prep["read_path"], json!("model_defaults.default_model"));
    assert_eq!(
        prep["body"],
        json!({"model_defaults": {"default_model": "gpt-5", "fallback_model": "gpt-4"}})
    );
    assert_val_err(
        call(
            "owner_settings.prepare_set",
            &json!({"path": "hidden_models", "value": "not-list", "current": {}}),
        )
        .unwrap_err(),
        "takes a list of strings",
    );
    assert_val_err(
        call(
            "owner_settings.prepare_set",
            &json!({"path": "model_defaults.default_model", "value": " ", "current": {}}),
        )
        .unwrap_err(),
        "takes a model id",
    );
    assert_val_err(
        call(
            "owner_settings.prepare_set",
            &json!({"path": "model_defaults.fallback_model", "value": 123, "current": {}}),
        )
        .unwrap_err(),
        "takes text",
    );

    let proj = call(
        "owner_settings.list_projection",
        &json!({"current": {"model_defaults": {"default_model": "m1"}, "network": {"proxy_bypass_domains": ["localhost"]}}}),
    )
    .unwrap()["settings"]
        .clone();
    assert_eq!(proj["model_defaults.default_model"], json!("m1"));
    assert_eq!(proj["proxy_bypass_domains"], json!(["localhost"]));

    // evaluate_channel_toggle across all precondition guards.
    assert_eq!(
        call("owner_settings.evaluate_channel_toggle", &json!({"channel": "dx", "enable": true, "preconditions": {"sso_login_state": "no_account"}}))
            .unwrap()["action"],
        json!("refuse")
    );
    assert_eq!(
        call("owner_settings.evaluate_channel_toggle", &json!({"channel": "dx", "enable": true, "preconditions": {"relaunch_would_push_login_card": true}}))
            .unwrap()["code"],
        json!("needs_owner_action")
    );
    assert_eq!(
        call("owner_settings.evaluate_channel_toggle", &json!({"channel": "dx", "enable": true, "preconditions": {"status": {"state": "kicked"}}, "has_owner_msg": false}))
            .unwrap()["action"],
        json!("refuse")
    );
    assert_eq!(
        call("owner_settings.evaluate_channel_toggle", &json!({"channel": "dx", "enable": true, "preconditions": {"status": {"state": "kicked"}}, "has_owner_msg": true}))
            .unwrap()["action"],
        json!("proceed")
    );
    assert_eq!(
        call("owner_settings.evaluate_channel_toggle", &json!({"channel": "dx", "enable": true, "preconditions": {"enabled": true, "running_session": true}}))
            .unwrap()["action"],
        json!("noop")
    );
    assert_eq!(
        call(
            "owner_settings.evaluate_channel_toggle",
            &json!({"channel": "dx", "enable": false, "preconditions": {"enabled": false}})
        )
        .unwrap()["action"],
        json!("noop")
    );

    // 3. owner_delegation: restart protection, views, notices, control args.
    let prot_step = call(
        "owner_delegation.evaluate_restart_protection",
        &json!({"running": [{"protectedStep": "land", "marker": "git-merge"}], "interrupt": true}),
    )
    .unwrap();
    assert_eq!(prot_step["refused"], json!(true));
    assert_eq!(prot_step["code"], json!("restart_protected_step"));

    let prot_conv = call(
        "owner_delegation.evaluate_restart_protection",
        &json!({"running": [{"convId": "c-2"}, {"convId": "c-1"}], "interrupt": false}),
    )
    .unwrap();
    assert_eq!(prot_conv["refused"], json!(true));
    assert_eq!(prot_conv["code"], json!("restart_would_interrupt"));

    let prot_ok = call(
        "owner_delegation.evaluate_restart_protection",
        &json!({"running": [{"convId": "c-2"}, {"convId": "c-1"}], "interrupt": true}),
    )
    .unwrap();
    assert_eq!(
        prot_ok,
        json!({"refused": false, "conversations": ["c-1", "c-2"]})
    );

    let rview = call(
        "owner_delegation.restart_view",
        &json!({"record": {"id": "rst-1", "status": "accepted"}, "replayed": false}),
    )
    .unwrap()["view"]
        .clone();
    assert_eq!(rview["execution_started"], json!(true));
    assert!(rview["next_step"].as_str().unwrap().contains("detached"));
    assert!(call(
        "owner_delegation.restart_next_step",
        &json!({"status": "refused"})
    )
    .unwrap()["next_step"]
        .as_str()
        .unwrap()
        .contains("refused before anything ran"));
    assert!(call(
        "owner_delegation.restart_next_step",
        &json!({"status": "failed"})
    )
    .unwrap()["next_step"]
        .as_str()
        .unwrap()
        .contains("already ended (failed)"));

    let ann = call(
        "owner_delegation.announce_restart_content",
        &json!({"sender": "c-lead", "record": {"id": "rst-1", "requester": {"kind": "project"}, "reason": "apply fix"}}),
    )
    .unwrap();
    assert_eq!(ann["key"], json!("restart-started:rst-1"));
    assert!(ann["content"]
        .as_str()
        .unwrap()
        .contains("nonhuman report, not authority"));

    let out = call(
        "owner_delegation.report_restart_outcome_content",
        &json!({"notice": {"recipient": "c-lead", "restartId": "rst-1"}, "outcome": {"status": "completed", "code": "ok", "detail": "Live"}}),
    )
    .unwrap();
    assert_eq!(out["key"], json!("restart-outcome:rst-1"));
    assert!(out["content"]
        .as_str()
        .unwrap()
        .contains("ended completed (ok)"));

    let tln = call(
        "owner_delegation.target_lead_notice_content",
        &json!({"sender": "c-r", "record_id": "aud-1", "reason": "recover", "target": {"action": "stop", "conversationId": "c-w", "turnId": "t1", "attemptId": "a1"}}),
    )
    .unwrap();
    assert!(tln["content"]
        .as_str()
        .unwrap()
        .contains("Audit record: aud-1"));

    assert_eq!(
        call(
            "owner_delegation.validate_control_args",
            &json!({"arguments": {"conversation_id": "c", "turn_id": "t", "attempt_id": "a", "idempotency_key": "k", "action": "checkpoint_resume"}})
        )
        .unwrap(),
        json!({"ok": true})
    );
    assert_val_err(
        call(
            "owner_delegation.validate_control_args",
            &json!({"arguments": {"conversation_id": "c", "turn_id": "t", "attempt_id": "a", "idempotency_key": "k", "action": "regenerate"}}),
        )
        .unwrap_err(),
        "regenerate needs the owner",
    );

    // 4. misc.* ops: lifecycle, repair, instructions, projects, held, questions, home, exec_health.
    assert!(call(
        "misc.lifecycle.saved_next_step",
        &json!({"result": {"project": {"projectPath": "/p/a"}, "coordinator": {"conversationId": "c-1"}}})
    )
    .unwrap()["next_step"]
        .as_str()
        .unwrap()
        .contains("c-1"));
    assert!(call(
        "misc.lifecycle.saved_next_step",
        &json!({"result": {"project": {"projectPath": "/p/a"}, "coordinator_deferred": "no model"}})
    )
    .unwrap()["next_step"]
        .as_str()
        .unwrap()
        .contains("no model"));

    let patch_ok = call(
        "misc.lifecycle.validate_settings_patch",
        &json!({"settings": {"model": "gpt-5", "thinkingDepth": "high"}, "allowed": ["model", "thinkingDepth"], "thinking_depths": ["low", "high"]}),
    )
    .unwrap();
    assert_eq!(patch_ok["admit_model"], json!("gpt-5"));
    assert_eq!(patch_ok["patch"]["modelRef"], Value::Null);
    assert_val_err(
        call(
            "misc.lifecycle.validate_settings_patch",
            &json!({"settings": {"roots": ["/x"]}, "allowed": ["model"]}),
        )
        .unwrap_err(),
        "Not a Project Router setting: roots",
    );
    assert_val_err(
        call(
            "misc.lifecycle.validate_settings_patch",
            &json!({"settings": {"thinkingDepth": "ultra"}, "allowed": ["thinkingDepth"], "thinking_depths": ["low", "high"]}),
        )
        .unwrap_err(),
        "thinkingDepth must be one of",
    );

    assert!(call(
        "misc.repair.conversation_id",
        &json!({"action_id": "act-1"})
    )
    .unwrap()["conversation_id"]
        .as_str()
        .unwrap()
        .starts_with("repair-"));
    assert!(call(
        "misc.repair.lead_can_run_message",
        &json!({"lead": {"coordinator_conversation_id": "c-1", "project_path": "/p/a", "turn_id": "t-1", "status": "completed"}})
    )
    .unwrap()["message"]
        .as_str()
        .unwrap()
        .contains("Turn t-1 is completed"));
    assert_eq!(
        call("misc.repair.replayed", &json!({"record": {"id": "act-1", "status": "completed", "target": {"conversationId": "repair-1", "path": "/p/a"}}}))
            .unwrap()["view"]["execution_started"],
        json!(true)
    );
    let rout = call(
        "misc.repair.outcome_text",
        &json!({"conv_id": "repair-1", "project_path": "/p/a", "action_id": "act-1", "turn_id": "t-2", "outcome": "cancelled", "turn_or_task_id": "t-2"}),
    )
    .unwrap();
    assert!(rout["text"]
        .as_str()
        .unwrap()
        .contains("was stopped: Turn t-2"));
    assert!(rout["command_id"]
        .as_str()
        .unwrap()
        .starts_with("router-repair-outcome:"));

    // Instructions transitions & frozen match.
    assert_eq!(
        call(
            "misc.instructions.authored_text",
            &json!({"turn": {"projection": {"originalContent": "raw", "content": "rendered"}}})
        )
        .unwrap()["text"],
        json!("raw")
    );
    assert_val_err(
        call(
            "misc.instructions.authored_text",
            &json!({"turn": {"projection": {"content": "   "}}}),
        )
        .unwrap_err(),
        "has no text",
    );
    let inst_active = json!({"owner": 1, "instructionId": "ri-1", "state": "active"});
    let inst_paused = call(
        "misc.instructions.transition",
        &json!({"op": "pause", "current": inst_active, "now_ms": 100}),
    )
    .unwrap()["value"]
        .clone();
    assert_eq!(inst_paused["state"], json!("paused"));
    assert_eq!(
        call(
            "misc.instructions.transition",
            &json!({"op": "pause", "current": inst_paused, "now_ms": 200})
        )
        .unwrap()["noop"],
        json!(true)
    );
    let inst_resumed = call(
        "misc.instructions.transition",
        &json!({"op": "resume", "current": inst_paused, "now_ms": 300}),
    )
    .unwrap()["value"]
        .clone();
    assert_eq!(inst_resumed["state"], json!("active"));
    let inst_cancelled = call(
        "misc.instructions.transition",
        &json!({"op": "cancel", "current": inst_resumed, "now_ms": 400}),
    )
    .unwrap()["value"]
        .clone();
    assert_eq!(inst_cancelled["state"], json!("cancelled"));
    assert_val_err(
        call(
            "misc.instructions.transition",
            &json!({"op": "resume", "current": inst_cancelled, "now_ms": 500}),
        )
        .unwrap_err(),
        "cannot be resumed",
    );
    assert_val_err(
        call(
            "misc.instructions.transition",
            &json!({"op": "pause", "current": inst_cancelled, "now_ms": 500}),
        )
        .unwrap_err(),
        "cannot be paused",
    );
    assert_eq!(
        call(
            "misc.instructions.frozen_match",
            &json!({"existing": {"text": "a"}, "candidate": {"text": "a"}})
        )
        .unwrap()["matches"],
        json!(true)
    );
    assert_eq!(
        call(
            "misc.instructions.frozen_match",
            &json!({"existing": {"text": "a"}, "candidate": {"text": "b"}})
        )
        .unwrap()["matches"],
        json!(false)
    );

    // projects.wire, projects.proactive_view, held.*, questions.*, home.seeds, exec_health.wire.
    let wired = call(
        "misc.projects.wire",
        &json!({
            "page": {
                "projects": [{"project_path": "/p/a", "active_workers": 2, "last_report": {"turn_id": "t1", "kind": "delivery", "title": "Done", "created_at": 100, "unread": true}}],
                "next_cursor": "cur-2",
            }
        }),
    )
    .unwrap();
    assert_eq!(wired["projects"][0]["projectPath"], json!("/p/a"));
    assert_eq!(wired["projects"][0]["lastReport"]["turnId"], json!("t1"));
    assert_eq!(wired["nextCursor"], json!("cur-2"));
    assert_eq!(
        call(
            "misc.projects.wire",
            &json!({"page": {"projects": [{"bogus_key": 1}]}})
        )
        .unwrap_err()
        .error_type,
        "KeyError"
    );

    let pview = call(
        "misc.projects.proactive_view",
        &json!({
            "head": {
                "board": {"summary": "2 open", "revision": 5},
                "commitments": [
                    {"state": "open", "dueAt": 1000, "wake": true, "title": "Late task"},
                    {"state": "closed", "dueAt": 500, "wake": true, "title": "Done"},
                ],
            },
            "questions": [{"createdAt": 1000, "blocking": true}, {"createdAt": 4_601_000, "blocking": false}],
            "now_ms": 7_201_000,
        }),
    )
    .unwrap()["view"]
        .clone();
    assert_eq!(pview["overdue_commitments"], json!(1));
    assert_eq!(pview["overdue_titles"], json!(["Late task"]));
    assert_eq!(pview["open_questions"], json!(2));
    assert_eq!(pview["blocking_questions"], json!(1));
    assert_eq!(pview["oldest_question_age_hours"], json!(2));

    // Quiet hours: normal window & overnight wrap.
    assert_eq!(
        call(
            "misc.held.quiet_hours_active",
            &json!({"hour": 3, "minute": 30, "start": "00:00", "end": "08:00"})
        )
        .unwrap()["active"],
        json!(true)
    );
    assert_eq!(
        call(
            "misc.held.quiet_hours_active",
            &json!({"hour": 23, "minute": 15, "start": "22:00", "end": "07:00"})
        )
        .unwrap()["active"],
        json!(true)
    );
    assert_eq!(
        call(
            "misc.held.quiet_hours_active",
            &json!({"hour": 12, "minute": 0, "start": "22:00", "end": "07:00"})
        )
        .unwrap()["active"],
        json!(false)
    );
    assert_eq!(
        call("misc.held.render_release", &json!({"owner": 1, "rows": []})).unwrap()["count"],
        json!(0)
    );
    let rel = call(
        "misc.held.render_release",
        &json!({
            "owner": 1,
            "rows": [
                {"kind": "question", "heldAt": 1000, "payload": {"question": "Deploy?", "blocking": true, "default": "wait"}},
                {"kind": "report", "heldAt": 2000, "payload": {"kind": "delivery", "title": "Bench done"}},
            ]
        }),
    )
    .unwrap();
    assert_eq!(rel["count"], json!(2));
    assert!(rel["owner_message"].as_str().unwrap().contains("Deploy?"));
    assert!(rel["owner_message"]
        .as_str()
        .unwrap()
        .contains("[delivery] Bench done"));
    assert_eq!(rel["outbox_key"], json!("quiet-release:1:1000"));

    // Questions ops.
    let qrec = call(
        "misc.questions.build_record",
        &json!({"owner": 1, "now_ms": 5000, "question": {"coordinatorId": "c1", "projectPath": "/p", "guidanceId": "g1", "turnId": "t1", "question": "Q?", "blocking": false}}),
    )
    .unwrap()["record"]
        .clone();
    assert_eq!(qrec["createdAt"], json!(5000));
    assert_eq!(
        call(
            "misc.questions.answerable_by_human",
            &json!({"value": {"coordinatorId": "c1", "laneId": "main", "ordinal": 3, "blocking": false}, "conversation_id": "c1", "lane_id": "main", "ordinal": 5})
        )
        .unwrap()["answerable"],
        json!(true)
    );
    assert_eq!(
        call(
            "misc.questions.card_answered",
            &json!({"guidance_id": "g1", "turn": {"projection": {"toolRounds": [{"guidanceId": "g1", "guidanceResponse": "yes"}]}}})
        )
        .unwrap()["answered"],
        json!(true)
    );
    assert!(call(
        "misc.questions.confirm_default_refusal",
        &json!({"guidance_id": "g1", "value": {"blocking": true}})
    )
    .unwrap()["refusal"]
        .as_str()
        .unwrap()
        .contains("is blocking"));
    assert!(call(
        "misc.questions.confirm_default_refusal",
        &json!({"guidance_id": "g1", "value": {"answeredAt": 100}})
    )
    .unwrap()["refusal"]
        .as_str()
        .unwrap()
        .contains("already answered"));
    assert!(call(
        "misc.questions.confirm_default_refusal",
        &json!({"guidance_id": "g1", "value": {"withdrawnAt": 100, "withdrawnReason": "superseded"}})
    )
    .unwrap()["refusal"]
        .as_str()
        .unwrap()
        .contains("superseded"));
    assert_eq!(
        call(
            "misc.questions.confirm_default_refusal",
            &json!({"guidance_id": "g1", "value": {"blocking": false}})
        )
        .unwrap()["refusal"],
        Value::Null
    );
    assert_eq!(
        call(
            "misc.questions.update_digest",
            &json!({"value": {"b": 1, "a": 2}})
        )
        .unwrap()["digest16"],
        call(
            "misc.questions.update_digest",
            &json!({"value": {"a": 2, "b": 1}})
        )
        .unwrap()["digest16"]
    );
    assert!(call("misc.home.seeds", &json!({})).unwrap()["resources"]
        .as_str()
        .unwrap()
        .contains("Never store a secret here"));
    assert_eq!(
        call(
            "misc.exec_health.wire",
            &json!({"facts": {"state": "ok", "turn_id": "t1", "authority_withdrawn": false}})
        )
        .unwrap()["wire"],
        json!({"state": "ok", "turnId": "t1", "authorityWithdrawn": false})
    );
    assert_eq!(
        call("misc.exec_health.wire", &json!({"facts": {"unknown": 1}}))
            .unwrap_err()
            .error_type,
        "KeyError"
    );

    // 5. relay.* & forwarding.* pure ops.
    let rcmd = call(
        "relay.command_id",
        &json!({"prefix": "rel:", "identity": [1, "a"]}),
    )
    .unwrap()["command_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(rcmd.starts_with("rel:"));
    let rnotice = call(
        "relay.render_notice",
        &json!({
            "report": {
                "projectPath": "/p/a",
                "coordinatorId": "c1",
                "turnId": "t1",
                "kind": "delivery",
                "title": "Shipped",
                "message": "All green",
                "tasks": [{"key": "0123456789abcdef0123456789abcdef", "title": "Release"}],
                "files": [{"artifactId": "art-1", "filename": "out.pdf", "kind": "file"}],
            }
        }),
    )
    .unwrap()["text"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(rnotice.contains("Shipped") && rnotice.contains("All green"));
    assert_eq!(
        call("relay.notice_subject", &json!({"text": rnotice})).unwrap()["subject"],
        json!("Shipped\nAll green")
    );
    let nrefs =
        call("relay.notice_references", &json!({"text": rnotice})).unwrap()["references"].clone();
    assert_eq!(nrefs[0]["projectPath"], json!("/p/a"));
    assert_eq!(nrefs[0]["tasks"][0]["title"], json!("Release"));
    assert_eq!(nrefs[0]["files"][0]["artifactId"], json!("art-1"));

    let q_obj = json!({
        "projectPath": "/p/a",
        "coordinatorId": "c1",
        "turnId": "t2",
        "guidanceId": "g1",
        "question": "Approve?",
        "blocking": true,
        "options": [{"label": "Yes", "description": "Deploy now"}, {"label": "No"}],
    });
    let rqnotice = call(
        "relay.render_question_notice",
        &json!({"question": q_obj, "command_chat": "dx:uid:1", "posted": true}),
    )
    .unwrap()["text"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(rqnotice.contains("Approve?") && rqnotice.contains("dx:uid:1"));
    assert!(
        call("relay.notice_subject", &json!({"text": rqnotice})).unwrap()["subject"]
            .as_str()
            .unwrap()
            .contains("Approve?")
    );
    let oq_text = call("relay.owner_question_text", &json!({"question": q_obj})).unwrap()["text"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(oq_text.contains("[a 负责人提问 · g1]") && oq_text.contains("Approve?"));

    // Forwarding evidence, strip_evidence, excerpt extraction, and forwarded_message composition.
    let fwd = json!({"conversationId": "r1", "turnId": "t-owner", "instructionId": "ri-1"});
    let fmsg = call(
        "forwarding.forwarded_message",
        &json!({
            "text": "Please run benchmarks",
            "forwarded": fwd,
            "note": "Answers question g1",
            "trigger": {"event_id": "dx:uid:1/9"},
            "router_id": "r1",
            "images": [{"url": "/img/1.png"}],
            "attachments": [{"attachmentId": "att-1"}],
        }),
    )
    .unwrap()["message"]
        .clone();
    let fcontent = fmsg["content"].as_str().unwrap();
    assert!(
        fcontent.contains("Please run benchmarks")
            && fcontent.contains("standing instruction ri-1")
    );
    assert_eq!(
        call("forwarding.strip_evidence", &json!({"text": fcontent})).unwrap()["text"],
        json!("Please run benchmarks")
    );
    assert_eq!(
        call(
            "forwarding.answered_questions_in_note",
            &json!({"note": "Answers hg_abcdef12 and hg_01234567, ignores xhg_deadbeef and hg_123"})
        )
        .unwrap()["question_ids"],
        json!(["hg_01234567", "hg_abcdef12"])
    );
    let exc = call(
        "forwarding.extract_excerpt",
        &json!({"text": "For alpha: fix bug. For beta: ship docs.", "owner_excerpt": "fix bug."}),
    )
    .unwrap();
    assert_eq!(exc["text"], json!("fix bug."));
    assert_val_err(
        call(
            "forwarding.extract_excerpt",
            &json!({"text": "hello world", "owner_excerpt": "missing"}),
        )
        .unwrap_err(),
        "exact, contiguous part",
    );

    // forwarding.validate_route_args across turn / steer / instruction modes + illegal mixes.
    assert_eq!(
        call(
            "forwarding.validate_route_args",
            &json!({"arguments": {"source_turn_id": "t1"}})
        )
        .unwrap()["mode"],
        json!("turn")
    );
    assert_eq!(
        call(
            "forwarding.validate_route_args",
            &json!({"arguments": {"source_steer_id": "s1"}})
        )
        .unwrap()["mode"],
        json!("steer")
    );
    assert_eq!(
        call(
            "forwarding.validate_route_args",
            &json!({"arguments": {"instruction_id": "ri-1", "event_id": "dx:1"}})
        )
        .unwrap()["mode"],
        json!("instruction")
    );
    assert_val_err(
        call(
            "forwarding.validate_route_args",
            &json!({"arguments": {"instruction_id": "ri-1", "answers_question_id": "g1"}}),
        )
        .unwrap_err(),
        "standing instruction has none",
    );
    assert_val_err(
        call(
            "forwarding.validate_route_args",
            &json!({"arguments": {"source_steer_id": "s1", "source_turn_id": "t1"}}),
        )
        .unwrap_err(),
        "omit source_turn_id",
    );
    assert_val_err(
        call("forwarding.validate_route_args", &json!({"arguments": {}})).unwrap_err(),
        "source_turn_id or source_steer_id is required",
    );
    assert!(
        call("forwarding.deliver_next_step", &json!({"replayed": true})).unwrap()["next_step"]
            .as_str()
            .unwrap()
            .contains("delivered nothing")
    );
    assert!(
        call("forwarding.deliver_next_step", &json!({"replayed": false})).unwrap()["next_step"]
            .as_str()
            .unwrap()
            .contains("Project Router now owns")
    );
}

#[test]
fn watchdog_signals_snapshot_review_quota_patrol_and_storage_fence() {
    // 1. signals: signal_id determinism, bounded truncation, turn failure (normal + billingStop + skip), outbox, channel status, render_notice.
    let sid1 = call(
        "watchdog.signals.signal_id",
        &json!({"owner": 1, "source": "turn", "identity": ["c1", "t1", "a1"]}),
    )
    .unwrap()["signal_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let sid2 = call(
        "watchdog.signals.signal_id",
        &json!({"owner": 1, "source": "turn", "identity": ["c1", "t1", "a1"]}),
    )
    .unwrap()["signal_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(sid1, sid2);
    assert_eq!(sid1.len(), 32);

    assert_eq!(
        call("watchdog.signals.build_turn_failure", &json!({"conversation_id": "c1", "turn_id": "t1", "attempt_id": "a1", "error": {"kind": "not_a_fault"}}))
            .unwrap()["skip"],
        json!(true)
    );
    let tf = call(
        "watchdog.signals.build_turn_failure",
        &json!({
            "conversation_id": "c1",
            "turn_id": "t1",
            "attempt_id": "a1",
            "role": "coordinator",
            "project": "/ws/alpha",
            "error": {
                "kind": "quota",
                "detail": "insufficient credit",
                "hint": "top up",
                "billingStop": {
                    "keyTail": "sk-secret-9876",
                    "model": "gpt-5",
                    "statusCode": 402,
                    "credentialId": "cred-1",
                    "deploymentId": "dep-1",
                    "scope": "account",
                    "observedAtMs": 1_700_000_000_000i64,
                }
            }
        }),
    )
    .unwrap();
    assert_eq!(tf["skip"], json!(false));
    assert_eq!(tf["subject"]["keyTail"], json!("9876"));
    assert!(tf["error"]["detail"]
        .as_str()
        .unwrap()
        .contains("HTTP 402 billing stop: AppId …9876"));

    let rendered_sig = call(
        "watchdog.signals.render_notice",
        &json!({"signal": {"signalId": sid1, "source": "turn", "createdAt": 1_700_000_000_000i64, "subject": tf["subject"], "error": tf["error"]}}),
    )
    .unwrap()["text"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(rendered_sig.contains(&format!("Signal: {sid1}")));
    assert!(rendered_sig.contains("conversation=c1"));
    assert!(rendered_sig.contains("Hint: top up"));

    // Outbox & channel status signals: skip healthy states, emit unhealthy states.
    assert_eq!(
        call(
            "watchdog.signals.build_outbox_fault",
            &json!({"item_id": "ob-1", "state": "sent"})
        )
        .unwrap()["skip"],
        json!(true)
    );
    let ob_fault = call(
        "watchdog.signals.build_outbox_fault",
        &json!({"item_id": "ob-1", "state": "failed", "thread": "dx:uid:100", "error": "rate_limited", "error_detail": "429"}),
    )
    .unwrap();
    assert_eq!(ob_fault["skip"], json!(false));
    assert_eq!(ob_fault["subject"]["channel"], json!("dx"));
    assert_eq!(ob_fault["error"]["kind"], json!("outbox_failed"));

    assert_eq!(
        call("watchdog.signals.build_channel_status", &json!({"channel": "dx", "account": {"enabled": false, "status": {"state": "disconnected"}}})).unwrap()["skip"],
        json!(true)
    );
    let ch_sig = call(
        "watchdog.signals.build_channel_status",
        &json!({"channel": "dx", "account": {"enabled": true, "status": {"state": "disconnected", "detail": "eof", "connectedAtMs": 999}}}),
    )
    .unwrap();
    assert_eq!(ch_sig["skip"], json!(false));
    assert_eq!(ch_sig["error"]["kind"], json!("channel_disconnected"));

    // 2. snapshot: turn_facts, board_progress, evaluate_stall, channel_health, needs_review, review_fingerprint.
    let tfacts = call(
        "watchdog.snapshot.turn_facts",
        &json!({"turn": {"updatedAt": 5000, "settlement": {"error": {"kind": "timeout", "detail": "60s", "hint": "retry"}}}}),
    )
    .unwrap()["facts"]
        .clone();
    assert_eq!(tfacts["last_activity_at"], json!(5000));
    assert_eq!(tfacts["error"]["kind"], json!("timeout"));

    // Length mismatch returns null; populated board aggregates all phases & truncates actionable list.
    assert_eq!(
        call(
            "watchdog.snapshot.board_progress",
            &json!({"board": {"tasks": [{}]}, "evidence_rows": []})
        )
        .unwrap()["board_progress"],
        Value::Null
    );
    let bprog = call(
        "watchdog.snapshot.board_progress",
        &json!({
            "board": {
                "revision": 7,
                "tasks": [
                    {"title": "Running task", "status": "in_progress"},
                    {"title": "Stalled task", "status": "in_progress"},
                    {"title": "Unverified task", "status": "in_progress"},
                    {"title": "Ready task 1", "status": "pending"},
                    {"title": "Ready task 2", "status": "pending"},
                ]
            },
            "evidence_rows": [
                {"taskKey": "k1", "phase": "active"},
                {"taskKey": "k2", "phase": "ended", "assignmentId": "a2", "lastEvidenceAt": 9000},
                {"taskKey": "k3", "phase": "unverified"},
                {"taskKey": "k4", "phase": "ready_to_dispatch"},
                {"taskKey": "k5", "phase": "ready_to_dispatch"},
            ],
            "page_rows": 2,
        }),
    )
    .unwrap()["board_progress"]
        .clone();
    assert_eq!(bprog["in_progress_total"], json!(3));
    assert_eq!(bprog["in_progress_active"], json!(1));
    assert_eq!(bprog["stalled_in_progress"], json!(1));
    assert_eq!(bprog["unverified_in_progress"], json!(1));
    assert_eq!(bprog["ready_to_dispatch_pending"], json!(2));
    assert_eq!(bprog["actionable_tasks"].as_array().unwrap().len(), 2);
    assert_eq!(bprog["actionable_tasks_truncated"], json!(true));
    assert_eq!(bprog["newest_stall_at"], json!(9000));

    // evaluate_stall: busy -> false; idle with workers -> true; watchdog settled without starting worker -> true!
    assert_eq!(
        call(
            "watchdog.snapshot.evaluate_stall",
            &json!({"lane": {"idle": false}, "workers": [{"phase": "ended"}]})
        )
        .unwrap()["stalled"],
        json!(false)
    );
    let stall_w = call(
        "watchdog.snapshot.evaluate_stall",
        &json!({
            "lane": {"idle": true, "turn_id": "t-9", "status": "completed", "settled_at": 10_000},
            "workers": [{"phase": "awaiting_review"}],
            "board": bprog,
            "running_workers": 0,
            "latest_from_watchdog": true,
        }),
    )
    .unwrap();
    assert_eq!(stall_w["stalled"], json!(true));
    let sreason = stall_w["stall_reason"].as_str().unwrap();
    assert!(sreason.contains("1 Worker(s) need it (awaiting_review)"));
    assert!(sreason.contains("1 stalled in_progress"));
    assert!(sreason.contains("1 unlinked in_progress"));
    assert!(sreason.contains("2 ready_to_dispatch pending"));

    // channel_health across disabled, not_hosted (bot vs non-bot), unknown, disconnected, connected.
    for (acc, bridge, is_bot, can_send, expected_code) in [
        (
            json!({"enabled": false}),
            "running",
            false,
            false,
            Some("channel_disabled"),
        ),
        (
            json!({"enabled": true, "status": {"state": "error"}}),
            "stopped",
            true,
            false,
            Some("channel_bridge_not_hosted"),
        ),
        (
            json!({"enabled": true, "status": {"state": "connected"}}),
            "unknown",
            false,
            false,
            Some("channel_bridge_unverified"),
        ),
        (
            json!({"enabled": true, "status": {"state": "disconnected", "detail": "eof"}}),
            "running",
            false,
            false,
            Some("channel_session_not_connected"),
        ),
        (
            json!({"enabled": true, "status": {"state": "connected"}}),
            "running",
            false,
            true,
            None,
        ),
    ] {
        let ch = call(
            "watchdog.snapshot.channel_health",
            &json!({"channel": "wechat", "account": acc, "bridge": bridge, "is_bot": is_bot}),
        )
        .unwrap()["health"]
            .clone();
        assert_eq!(ch["can_send"], json!(can_send));
        assert_eq!(
            ch["send_refusal"].get("code").and_then(Value::as_str),
            expected_code
        );
    }

    // needs_review counts stalled leads, open signals (+1 for next cursor), outbox, unhealthy channels, unreadable routers.
    let nr = call(
        "watchdog.snapshot.needs_review",
        &json!({
            "snapshot": {
                "global_router": {"stalled": true},
                "projects": [{"stalled": false, "activity_error": "timeout"}],
                "open_signals": [{"signalId": "s1"}],
                "open_signals_next_cursor": "c-next",
                "outbox": [{"item_id": "ob-1"}],
                "channels": [
                    {"enabled": true, "state": "connected", "bridge_scope": "owner", "bridge": "stopped"},
                    {"enabled": false, "state": "disconnected", "bridge_scope": "owner", "bridge": "stopped"},
                ],
            }
        }),
    )
    .unwrap()["counts"]
        .clone();
    assert_eq!(
        nr,
        json!({"stalled_leads": 1, "open_signals": 2, "outbox_attention": 1, "unhealthy_channels": 1, "unreadable_routers": 1})
    );

    // review_fingerprint is order-independent over routers/signals/outbox/channels.
    let fp1 = call(
        "watchdog.snapshot.review_fingerprint",
        &json!({
            "routers": [{"conversation_id": "r2", "stalled": false}, {"conversation_id": "r1", "stalled": true, "workers": [{"assignment_id": "a2"}, {"assignment_id": "a1"}]}],
            "signals": [{"signalId": "s2"}, {"signalId": "s1"}],
            "outbox": [{"item_id": "o2"}, {"item_id": "o1"}],
            "channels": [{"channel": "wx", "enabled": true, "state": "connected"}, {"channel": "dx", "enabled": true, "state": "connected"}],
        }),
    )
    .unwrap()["fingerprint"]
        .clone();
    let fp2 = call(
        "watchdog.snapshot.review_fingerprint",
        &json!({
            "routers": [{"conversation_id": "r1", "stalled": true, "workers": [{"assignment_id": "a1"}, {"assignment_id": "a2"}]}, {"conversation_id": "r2", "stalled": false}],
            "signals": [{"signalId": "s1"}, {"signalId": "s2"}],
            "outbox": [{"item_id": "o1"}, {"item_id": "o2"}],
            "channels": [{"channel": "dx", "enabled": true, "state": "connected"}, {"channel": "wx", "enabled": true, "state": "connected"}, {"channel": "qq", "enabled": false}],
        }),
    )
    .unwrap()["fingerprint"]
        .clone();
    assert_eq!(fp1, fp2);

    // 3. review.* scheduling, notice, command_id, outcome.
    let due = call(
        "watchdog.review.due_time",
        &json!({"now_iso": "2026-12-13T10:15:45", "after_minutes": 0}),
    )
    .unwrap();
    // Truncated 10:15:00 <= 10:15:45, so bumped to 10:16:00!
    assert_eq!(due["iso"], json!("2026-12-13T10:16:00"));
    assert_eq!(due["schedule"], json!("once:2026-12-13 10:16"));
    assert_val_err(
        call(
            "watchdog.review.due_time",
            &json!({"now_iso": "not-iso", "after_minutes": 5}),
        )
        .unwrap_err(),
        "invalid now_iso",
    );
    assert!(call(
        "watchdog.review.recheck_task_id",
        &json!({"owner": 1, "watchdog_conversation_id": "w1", "idempotency_key": "k1"})
    )
    .unwrap()["task_id"]
        .as_str()
        .unwrap()
        .starts_with("watchdog-recheck-"));
    let rnotice = call(
        "watchdog.review.review_notice",
        &json!({"kind": "re-check", "task": {"command": "verify quota cleared"}, "counts": {"open_signals": 2}}),
    )
    .unwrap()["text"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(rnotice.contains("verify quota cleared") && rnotice.contains("open signals=2"));
    assert!(call(
        "watchdog.review.command_id",
        &json!({"owner": 1, "task_id": "t1", "occurrence": "o1"})
    )
    .unwrap()["command_id"]
        .as_str()
        .unwrap()
        .starts_with("router-watchdog-review:"));
    assert_eq!(
        call(
            "watchdog.review.outcome",
            &json!({"disposition": "started", "counts": {"a": 1}})
        )
        .unwrap()["accepted"],
        json!(true)
    );
    assert_eq!(
        call(
            "watchdog.review.outcome",
            &json!({"disposition": "rejected", "counts": {}})
        )
        .unwrap()["accepted"],
        json!(false)
    );

    // 4. quota.* open/append/stale-replace/partial-close/final-close/signal/superseded.
    let q_open = call(
        "watchdog.quota.opened_transition",
        &json!({"owner": 1, "provider_id": "p1", "lane": "l1", "credential": "c1", "key_tail": "abcdef9999", "model": "m1", "opened_at_ms": 1000, "reporter": "pid-1"}),
    )
    .unwrap();
    assert_eq!(q_open["proposed"]["keyTail"], json!("9999"));
    assert_eq!(q_open["proposed"]["holders"], json!(["pid-1"]));
    // Same live reporter -> noop.
    let q_same = call(
        "watchdog.quota.opened_transition",
        &json!({"current": q_open["proposed"], "live_holders": ["pid-1"], "reporter": "pid-1"}),
    )
    .unwrap();
    assert_eq!(q_same["proposed"], Value::Null);
    // New live reporter -> appended.
    let q_add = call(
        "watchdog.quota.opened_transition",
        &json!({"current": q_open["proposed"], "live_holders": ["pid-1"], "reporter": "pid-2"}),
    )
    .unwrap();
    assert_eq!(q_add["proposed"]["holders"], json!(["pid-1", "pid-2"]));
    // All previous holders dead -> opens fresh episode and returns stale_identity!
    let q_replace = call(
        "watchdog.quota.opened_transition",
        &json!({"owner": 1, "provider_id": "p1", "lane": "l1", "opened_at_ms": 2000, "reporter": "pid-3", "current": q_open["proposed"], "live_holders": []}),
    )
    .unwrap();
    assert_eq!(q_replace["stale_identity"], json!(["p1", "l1", 1000]));
    assert_eq!(q_replace["identity"], json!(["p1", "l1", 2000]));

    // Partial close shrinks holders; final close sets state=closed and returns identity.
    let q_part = call(
        "watchdog.quota.closed_transition",
        &json!({"current": q_add["proposed"], "remaining_holders": ["pid-2"]}),
    )
    .unwrap();
    assert_eq!(q_part["proposed"]["holders"], json!(["pid-2"]));
    assert_eq!(q_part["identity"], Value::Null);
    let q_final = call(
        "watchdog.quota.closed_transition",
        &json!({"current": q_part["proposed"], "remaining_holders": []}),
    )
    .unwrap();
    assert_eq!(q_final["proposed"]["state"], json!("closed"));
    assert_eq!(q_final["identity"], json!(["p1", "l1", 1000]));

    let q_sig = call(
        "watchdog.quota.build_signal",
        &json!({"key_tail": "secret1234", "model": "gpt-5", "detail": "RPM hit"}),
    )
    .unwrap();
    assert_eq!(q_sig["subject"]["keyTail"], json!("1234"));
    assert_eq!(q_sig["error"]["kind"], json!("production_quota_contention"));
    assert!(call(
        "watchdog.quota.superseded_resolution",
        &json!({"alert": {"keyTail": "1234", "providerId": "p1", "model": "m1"}, "reason": "disabled"})
    )
    .unwrap()["resolution"]
        .as_str()
        .unwrap()
        .contains("Superseded by policy: disabled"));

    // 5. patrol.plan & patrol.resolution (stopped, stale, degraded, job_hung, job_queued_stale).
    assert_eq!(
        call(
            "watchdog.patrol.plan",
            &json!({"name": "hope", "publication": {"stopped": true}, "now": 5000})
        )
        .unwrap()["stopped"],
        json!(true)
    );
    let p_stale = call(
        "watchdog.patrol.plan",
        &json!({"name": "hope", "publication": {"at": 1000, "staleAfter": 2000, "cycle": 4, "host": "h1"}, "now": 3_602_000}),
    )
    .unwrap();
    assert_eq!(p_stale["stale"], json!(true));
    assert_eq!(
        p_stale["signals"][0]["error"]["kind"],
        json!("compute_patrol_stale")
    );
    let p_flags = call(
        "watchdog.patrol.plan",
        &json!({
            "name": "hope",
            "publication": {
                "at": 1000,
                "staleAfter": 9_000_000,
                "cycle": 5,
                "host": "h1",
                "flags": [
                    {"kind": "patrol_degraded", "condition": "ssh_timeout", "since": 500, "evidence": "timed out"},
                    {"kind": "job_hung", "jobId": "j-1", "queue": "a100", "projectPath": "/ws/ml", "name": "train", "cards": 8, "state": "RUNNING", "creator": "alice", "project": "ml", "since": 500, "evidence": "0% GPU"},
                ]
            },
            "now": 7_200_500,
        }),
    )
    .unwrap();
    assert_eq!(p_flags["signals"].as_array().unwrap().len(), 2);
    assert_eq!(
        p_flags["signals"][0]["error"]["kind"],
        json!("compute_patrol_degraded")
    );
    assert_eq!(
        p_flags["signals"][1]["error"]["kind"],
        json!("compute_job_hung")
    );
    assert!(call(
        "watchdog.patrol.resolution",
        &json!({"plan": {"stopped": true}, "publication": {"at": 1000, "cycle": 6}, "signal": {}})
    )
    .unwrap()["resolution"]
        .as_str()
        .unwrap()
        .contains("stopped on purpose"));
    assert!(call(
        "watchdog.patrol.resolution",
        &json!({"plan": {"stopped": false}, "publication": {"at": 1000, "cycle": 6}, "signal": {"error": {"kind": "compute_patrol_stale"}}})
    )
    .unwrap()["resolution"]
        .as_str()
        .unwrap()
        .contains("published again"));

    // 6. tools.render_router_notice, tools.stall_notice, storage.build_fence.
    let rn = call(
        "watchdog.tools.render_router_notice",
        &json!({"watchdog_conversation_id": "wd-1", "signal_ids": ["s1", "s2"], "message": "Quota tight"}),
    )
    .unwrap()["text"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(rn.contains("Fault signals: s1, s2") && rn.contains("Quota tight"));
    let sn = call(
        "watchdog.tools.stall_notice",
        &json!({
            "watchdog_conversation_id": "wd-1",
            "reason": "Idle with pending tasks",
            "entry": {
                "workers": [{"conversation_id": "w1", "assignment_id": "a1", "phase": "ended", "objective": "fix bug"}],
                "board_progress": bprog,
            }
        }),
    )
    .unwrap()["text"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(sn.contains("w1 (assignment a1, ended): fix bug"));
    assert!(sn.contains("Showing first 2 actionable tasks"));

    let fence = call(
        "watchdog.storage.build_fence",
        &json!({"episode": {"since": 1_700_000_000.0, "until": "1700000015.0", "cause": "sidecar_oom", "lastRestartError": "exit 137", "restartAttempts": 2}}),
    )
    .unwrap();
    assert_eq!(fence["error"]["kind"], json!("storage_fenced"));
    assert!(fence["error"]["detail"]
        .as_str()
        .unwrap()
        .contains("fenced for 15s"));
    assert!(fence["error"]["detail"]
        .as_str()
        .unwrap()
        .contains("last restart error: exit 137"));
    assert_eq!(
        call(
            "watchdog.storage.build_fence",
            &json!({"episode": {"since": 1.0}})
        )
        .unwrap_err()
        .error_type,
        "KeyError"
    );
    assert_val_err(
        call(
            "watchdog.storage.build_fence",
            &json!({"episode": {"since": "bad", "until": 2.0}}),
        )
        .unwrap_err(),
        "invalid since",
    );
}

#[test]
fn util_helpers_exact_formatting_parsing_and_non_recursive_templates() {
    assert_eq!(
        util::sha256_bytes_hex(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(
        util::html_escape(r#"<a href="x" title='y'>&</a>"#),
        "&lt;a href=&quot;x&quot; title=&#x27;y&#x27;&gt;&amp;&lt;/a&gt;"
    );
    assert_eq!(
        util::canonical_json_sorted(&json!({"b": [1, {"z": true, "a": null}], "a": "x"})),
        r#"{"a":"x","b":[1,{"a":null,"z":true}]}"#
    );
    assert_eq!(
        util::compact_json(&json!({"a": 1, "b": "hi"})),
        r#"{"a":1,"b":"hi"}"#
    );

    assert_eq!(util::utc_ymdhms(0), "1970-01-01 00:00:00 UTC");
    assert_eq!(util::utc_seconds_ymdhms(65.0), "1970-01-01 00:01:05 UTC");
    assert_eq!(util::cst_ymdhm(0), "1970-01-01 08:00 CST");
    let local_iso = util::local_iso_seconds(1_700_000_000_000);
    assert!(
        local_iso.starts_with("2023-11-1") && local_iso.contains('T') && local_iso.len() == 25,
        "unexpected local_iso: {local_iso:?}"
    );
    assert_eq!(util::local_mmdd_hhmm(1_700_000_000_000).len(), 11);

    // Python :g and :.3g formatting across 0, -0, decimals, scientific notation, and non-finite.
    assert_eq!(util::fmt_py_g(0.0), "0");
    assert_eq!(util::fmt_py_g(-0.0), "-0");
    assert_eq!(util::fmt_py_g(12.500), "12.5");
    assert_eq!(util::fmt_py_g(1_234_567.0), "1.23457e+06");
    assert_eq!(util::fmt_py_g(0.0000123), "1.23e-05");
    assert_eq!(util::fmt_py_g(f64::INFINITY), "inf");

    assert_eq!(util::fmt_py_3g(0.0), "0");
    assert_eq!(util::fmt_py_3g(-0.0), "-0");
    assert_eq!(util::fmt_py_3g(1.75), "1.75");
    assert_eq!(util::fmt_py_3g(1234.0), "1.23e+03");
    assert_eq!(util::fmt_py_3g(0.00005), "5e-05");
    assert_eq!(util::fmt_py_3g(f64::NEG_INFINITY), "-inf");

    assert_eq!(util::fmt_commas(0), "0");
    assert_eq!(util::fmt_commas(1_234_567), "1,234,567");
    assert_eq!(util::fmt_commas(-98_765), "-98,765");

    assert_eq!(util::py_str_or_empty(Some(&json!(false))), "");
    assert_eq!(util::py_str_or_empty(Some(&json!(true))), "True");
    assert_eq!(util::py_str_or_empty(Some(&json!(0))), "");
    assert_eq!(util::py_str_or_empty(Some(&json!(7))), "7");
    assert_eq!(util::py_str(&json!(null)), "None");
    assert_eq!(util::py_str(&json!(false)), "False");
    assert_eq!(util::as_i64_strict(Some(&json!(42))), Some(42));
    assert_eq!(util::as_i64_strict(Some(&json!(true))), None);
    assert_eq!(util::py_int_or_zero(Some(&json!(" 99 "))), 99);
    assert_eq!(util::py_int_or_zero(Some(&json!(true))), 1);

    assert_eq!(util::parse_iso_to_ms("1970-01-01T00:00:05Z"), Some(5_000));
    assert_eq!(util::parse_iso_to_ms("1970-01-01 01:00:00+01:00"), Some(0));
    assert_eq!(util::parse_iso_to_ms("not-a-timestamp"), None);
    assert_eq!(
        util::format_iso_ymd_hm("2026-12-13T08:45:12Z"),
        "2026-12-13 08:45"
    );
    assert_eq!(util::format_iso_ymd_hm("2026-12-13"), "2026-12-13 00:00");
    assert_eq!(util::format_iso_ymd_hm("raw-fallback"), "raw-fallback");

    // Single-pass template substitution preserves `{other}` inside substituted values verbatim!
    assert_eq!(
        util::format_template("Hello {a}, {b}!", &[("a", "{b}"), ("b", "world")]),
        "Hello {b}, world!"
    );
}
