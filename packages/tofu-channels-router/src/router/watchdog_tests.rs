use super::*;
use serde_json::json;

#[test]
fn quota_settlement_plan_closes_dead_and_unroutable_alerts_and_oracles_orphans() {
    let plan = quota_settlement_plan(&json!({
        "alerts": [
            {"alert": {"lane": "l1", "identity": ["p", "l1", 1],
                       "keyTail": "1234", "providerId": "p", "model": "m"},
             "all_dead": true},
            {"alert": {"lane": "l2", "identity": ["p", "l2", 2],
                       "keyTail": "5678", "providerId": "p", "model": "m"},
             "all_dead": false, "unroutable_reason": "no route"},
            {"alert": {"lane": "l3", "identity": ["p", "l3", 3],
                       "keyTail": "9012", "providerId": "p", "model": "m"},
             "all_dead": false, "unroutable_reason": null},
        ],
    }));
    let close = plan["close"].as_array().expect("close list");
    assert_eq!(close.len(), 2);
    assert_eq!(close[0]["lane"], json!("l1"));
    assert!(close[0]["resolution"]
        .as_str()
        .expect("resolution")
        .starts_with("Closed: every process"));
    assert_eq!(close[1]["lane"], json!("l2"));
    assert!(close[1]["resolution"]
        .as_str()
        .expect("resolution")
        .contains("Superseded by policy: no route"));
    assert!(plan["orphan_resolution"]
        .as_str()
        .expect("orphan resolution")
        .starts_with("Superseded: no open quota alert"));
}

#[test]
fn quota_settlement_plan_keeps_a_live_routable_alert_open() {
    let plan = quota_settlement_plan(&json!({
        "alerts": [{"alert": {"lane": "l1", "identity": ["p", "l1", 1]},
                    "all_dead": false, "unroutable_reason": null}],
    }));
    assert_eq!(plan["close"], json!([]));
}

#[test]
fn aggregate_and_stall_detector_flags_orphaned_and_unverified_boards_with_zero_live_workers() {
    let agg = aggregate_board_progress(&json!({
        "board": {
            "revision": 42,
            "tasks": [
                {"title": "Orphaned worker task", "status": "in_progress"},
                {"title": "Unlinked in_progress", "status": "in_progress"},
            ],
        },
        "evidence_rows": [
            {"taskKey": "k1", "phase": "orphaned", "assignmentId": "asgn-1", "lastEvidenceAt": 1000},
            {"taskKey": "k2", "phase": "unverified"},
        ],
        "page_rows": 20,
    }));
    let bp = &agg["board_progress"];
    assert_eq!(bp["in_progress_total"], json!(2));
    assert_eq!(bp["in_progress_active"], json!(0));
    assert_eq!(bp["stalled_in_progress"], json!(1));
    assert_eq!(bp["orphaned_in_progress"], json!(1));
    assert_eq!(bp["unverified_in_progress"], json!(1));

    // Even after a previous watchdog wake settled, orphaned rows + 0 live workers stays stalled.
    let verdict = evaluate_router_stall(&json!({
        "lane": {"idle": true, "settled_at": 2000},
        "workers": [],
        "board": bp,
        "running_workers": 0,
        "latest_from_watchdog": true,
    }));
    assert_eq!(verdict["stalled"], json!(true));

    // Unverified in_progress rows with 0 live workers also trigger stall when idle.
    let unverified_only = evaluate_router_stall(&json!({
        "lane": {"idle": true, "settled_at": 2000},
        "workers": [],
        "board": {
            "stalled_in_progress": 0,
            "orphaned_in_progress": 0,
            "ready_to_dispatch_pending": 0,
            "unverified_in_progress": 3,
        },
        "running_workers": 0,
        "latest_from_watchdog": false,
    }));
    assert_eq!(unverified_only["stalled"], json!(true));
}

#[test]
fn aggregate_and_stall_detector_catch_dangling_decisions_orphaned_pending_and_recheckable_waits() {
    let agg = aggregate_board_progress(&json!({
        "board": {
            "revision": 9,
            "tasks": [
                {
                    "title": "Dangling decision row",
                    "status": "pending",
                    "blocker": {
                        "kind": "needs_owner_decision",
                        "questionId": "paper3_wording",
                        "question": "Which wording?"
                    }
                },
                {
                    "title": "Real live decision row",
                    "status": "pending",
                    "blocker": {
                        "kind": "needs_owner_decision",
                        "questionId": "hg_real_1",
                        "question": "Approve budget?"
                    }
                },
                {
                    "title": "Pending zombie dispatch",
                    "status": "pending",
                    "blocker": {
                        "kind": "active_dispatch",
                        "assignmentId": "asgn-zombie-1"
                    }
                },
                {
                    "title": "Actionable GPU wait",
                    "status": "pending",
                    "blocker": {
                        "kind": "needs_external_resource",
                        "resource": "GPU 0",
                        "check": "nvidia-smi",
                        "ownerAction": "Wait for slot"
                    }
                },
                {
                    "title": "Owner reply mislabeled as external resource",
                    "status": "pending",
                    "blocker": {
                        "kind": "needs_external_resource",
                        "resource": "Owner 选择 arming 旗标",
                        "check": "owner 在本对话的答复",
                        "ownerAction": "在本对话回答：选 `--pad fixed` 还是 `--pad-width N`"
                    }
                },
                {
                    "title": "Terminal limit row",
                    "status": "pending",
                    "blocker": {
                        "kind": "needs_external_resource",
                        "resource": "Archived tape",
                        "check": "ls /tape",
                        "unavailable": true,
                        "limit": "offline permanently"
                    }
                }
            ]
        },
        "evidence_rows": [
            {"taskKey": "k-dangling", "phase": "waiting"},
            {"taskKey": "k-real", "phase": "waiting"},
            {"taskKey": "k-orphan", "phase": "orphaned", "assignmentId": "asgn-zombie-1"},
            {"taskKey": "k-gpu", "phase": "waiting"},
            {"taskKey": "k-owner-reply", "phase": "waiting"},
            {"taskKey": "k-limit", "phase": "limit"}
        ],
        "open_question_ids": ["hg_real_1"],
        "page_rows": 20
    }));
    let bp = &agg["board_progress"];
    assert_eq!(bp["dangling_decision_pending"], json!(1));
    assert_eq!(bp["owner_decision_pending"], json!(1));
    assert_eq!(bp["orphaned_pending_dispatch"], json!(1));
    assert_eq!(bp["recheckable_external_wait"], json!(1));
    assert_eq!(bp["terminal_limit_pending"], json!(1));
    assert_eq!(bp["actionable_tasks"].as_array().unwrap().len(), 2);
    assert_eq!(
        bp["recheckable_external_tasks"].as_array().unwrap().len(),
        1
    );

    // Dangling decision + orphaned pending dispatch ALWAYS stall an idle lead.
    let stall = evaluate_router_stall(&json!({
        "lane": {"idle": true, "turn_id": "t-1", "status": "completed", "settled_at": 5000},
        "workers": [],
        "board": bp,
        "running_workers": 0,
        "latest_from_watchdog": false,
    }));
    assert_eq!(stall["stalled"], json!(true));
    assert_eq!(stall["needs_external_recheck"], json!(true));
    let reason = stall["stall_reason"].as_str().unwrap();
    assert!(reason.contains("1 dangling_decision pending"));
    assert!(reason.contains("1 orphaned pending dispatch"));

    // Board with ONLY an actionable external wait (no stall) sets needs_external_recheck=true
    // when idle & settled with no prior recheck, and false once rechecked since settled_at.
    let ext_only_board = json!({
        "stalled_in_progress": 0,
        "orphaned_in_progress": 0,
        "ready_to_dispatch_pending": 0,
        "dangling_decision_pending": 0,
        "orphaned_pending_dispatch": 0,
        "unverified_in_progress": 0,
        "recheckable_external_wait": 2,
        "terminal_limit_pending": 1,
    });
    let ext_verdict = evaluate_router_stall(&json!({
        "lane": {"idle": true, "turn_id": "t-2", "status": "completed", "settled_at": 5000},
        "workers": [],
        "board": ext_only_board,
        "running_workers": 0,
        "latest_from_watchdog": false,
    }));
    assert_eq!(ext_verdict["stalled"], json!(false));
    assert_eq!(ext_verdict["needs_external_recheck"], json!(true));

    let rechecked = evaluate_router_stall(&json!({
        "lane": {"idle": true, "turn_id": "t-2", "status": "completed", "settled_at": 5000},
        "workers": [],
        "board": ext_only_board,
        "running_workers": 0,
        "latest_from_watchdog": false,
        "external_rechecked_at": 5000,
    }));
    assert_eq!(rechecked["needs_external_recheck"], json!(false));

    // Terminal limits alone NEVER stall or trigger recheck.
    let limit_only = evaluate_router_stall(&json!({
        "lane": {"idle": true, "turn_id": "t-3", "status": "completed", "settled_at": 5000},
        "workers": [],
        "board": {
            "stalled_in_progress": 0,
            "orphaned_in_progress": 0,
            "ready_to_dispatch_pending": 0,
            "dangling_decision_pending": 0,
            "orphaned_pending_dispatch": 0,
            "unverified_in_progress": 0,
            "recheckable_external_wait": 0,
            "terminal_limit_pending": 6,
        },
        "running_workers": 0,
        "latest_from_watchdog": false,
    }));
    assert_eq!(limit_only["stalled"], json!(false));
    assert_eq!(limit_only["needs_external_recheck"], json!(false));

    // needs_review surfaces recheckable_external_waits when present.
    let nr = needs_review(&json!({
        "global_router": {"stalled": false},
        "projects": [{"stalled": false, "needs_external_recheck": true}],
        "open_signals": [],
        "outbox": [],
        "channels": [],
    }));
    assert_eq!(nr["counts"]["recheckable_external_waits"], json!(1));
}

#[test]
fn aggregate_board_progress_promotes_terminal_dependencies_and_separates_owner_action() {
    let agg = aggregate_board_progress(&json!({
        "board": {
            "revision": 12,
            "tasks": [
                {
                    "title": "Downstream after completed upstream",
                    "status": "pending",
                    "blocker": {
                        "kind": "blocked_by_dependency",
                        "assignmentId": "asgn-upstream-done",
                        "grantRevision": 1
                    }
                },
                {
                    "title": "Owner account binding step",
                    "status": "pending",
                    "blocker": {
                        "kind": "needs_external_resource",
                        "resource": "OpenReview account",
                        "check": "owner activates account",
                        "ownerAction": "owner 本人激活账号"
                    }
                }
            ]
        },
        "evidence_rows": [
            {"taskKey": "k-dep", "phase": "waiting"},
            {"taskKey": "k-act", "phase": "waiting"}
        ],
        "dependency_phases": {
            "asgn-upstream-done": "completed"
        },
        "page_rows": 20
    }));
    let bp = &agg["board_progress"];
    assert_eq!(bp["ready_to_dispatch_pending"], json!(1), "{bp}");
    assert_eq!(bp["dependency_pending"], json!(0), "{bp}");
    assert_eq!(bp["owner_action_pending"], json!(1), "{bp}");
    assert_eq!(bp["owner_decision_pending"], json!(0), "{bp}");
    assert_eq!(bp["recheckable_external_wait"], json!(0), "{bp}");
}
