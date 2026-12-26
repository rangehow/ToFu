use std::collections::BTreeMap;

use serde_json::json;
use tofu_channels_router::channels::{
    attachments, delivery, github, outbox, render,
    reporting::{ReportEnvelope, ReportSeverity},
};
use tofu_channels_router::router::{
    decision_gate::{
        evaluate_decision_proposal, resolve_redline_by_owner, resolve_redline_by_owner_for,
        CallerRole, DecisionLifecycleState, DecisionOption, DecisionProposal,
        GateEvaluationOutcome, RedlineCategory, TimeoutFallbackAction,
    },
    office_facts, owner_ops, watchdog,
};

#[test]
fn owner_ops_trigger_plan_rejects_empty_source_turn_id() {
    let res = owner_ops::dispatch_owner_delegation(
        "trigger_plan",
        &json!({
            "source": {"kind": "owner_message", "turnId": "", "text": "hello"},
            "arguments": {"source_turn_id": ""},
            "invalid_code": "invalid_trigger",
        }),
    )
    .unwrap();
    assert!(
        !res["refused"].is_null(),
        "empty turnId must fail closed: {res}"
    );
}

#[test]
fn decision_gate_resolved_is_immutable_and_owner_checked() {
    let mut decisions = BTreeMap::new();
    let mut memos = BTreeMap::new();
    let proposal = DecisionProposal::Tier3Redline {
        project_path: "/proj/a".into(),
        coordinator_conv_id: "conv-1".into(),
        task_node_id: "n1".into(),
        category: RedlineCategory::DestructiveDataDelete,
        redline_evidence: "DROP TABLE x".into(),
        question_title: "Drop x?".into(),
        options: vec![
            DecisionOption {
                option_id: "keep".into(),
                label: "Keep".into(),
                impact_summary: "Safe".into(),
            },
            DecisionOption {
                option_id: "drop".into(),
                label: "Drop".into(),
                impact_summary: "Irreversible".into(),
            },
        ],
        ttl_ms: 600_000,
        timeout_fallback: TimeoutFallbackAction::SkipAsSafeNoop {
            fallback_note: "keep".into(),
        },
        expected_dag_revision: 1,
        context_sha256: "ctx-1".into(),
    };
    let GateEvaluationOutcome::SuspendNodeForRedline { decision_id, .. } =
        evaluate_decision_proposal(
            7,
            CallerRole::ProjectCoordinatorL1,
            proposal.clone(),
            &mut decisions,
            &mut memos,
            1_000,
        )
        .unwrap()
    else {
        panic!("expected SuspendNodeForRedline");
    };

    // Wrong owner cannot resolve another owner's decision.
    assert!(resolve_redline_by_owner_for(&mut decisions, 99, &decision_id, "keep", 2_000).is_err());

    // Real owner resolves it.
    resolve_redline_by_owner(&mut decisions, &decision_id, "keep", 2_000).unwrap();

    // Re-proposing the same redline MUST NOT overwrite the resolved decision with PendingOwner.
    let again = evaluate_decision_proposal(
        7,
        CallerRole::ProjectCoordinatorL1,
        proposal,
        &mut decisions,
        &mut memos,
        3_000,
    )
    .unwrap();
    assert!(matches!(
        again,
        GateEvaluationOutcome::SilentAutonomousProceed { chosen_solution, .. } if chosen_solution == "keep"
    ));
    assert!(matches!(
        decisions[&decision_id].state,
        DecisionLifecycleState::ResolvedByOwner { .. }
    ));
}

#[test]
fn watchdog_fingerprint_ignores_watchdog_nudge_turns_and_hashes_flat_signals() {
    let fp1 = watchdog::dispatch(
        "snapshot.review_fingerprint",
        &json!({
            "routers": [{
                "conversation_id": "c1",
                "availability": "ready",
                "stalled": true,
                "stall_reason": "idle",
                "latest_from_watchdog": true,
                "lead_turn": {"turn_id": "wd-turn-1", "origin": "watchdog", "settled_at": 100}
            }],
            "signals": [
                {"id": "sig-1", "kind": "stall", "status": "open", "created_at": 1000}
            ],
            "outbox": [],
            "channels": []
        }),
    )
    .unwrap();
    let fp2 = watchdog::dispatch(
        "snapshot.review_fingerprint",
        &json!({
            "routers": [{
                "conversation_id": "c1",
                "availability": "ready",
                "stalled": true,
                "stall_reason": "idle",
                "latest_from_watchdog": true,
                "lead_turn": {"turn_id": "wd-turn-2", "origin": "watchdog", "settled_at": 200}
            }],
            "signals": [
                {"id": "sig-1", "kind": "stall", "status": "open", "created_at": 1000}
            ],
            "outbox": [],
            "channels": []
        }),
    )
    .unwrap();
    assert_eq!(fp1["fingerprint"], fp2["fingerprint"]);

    // Changing a flat signal's id/status MUST change the fingerprint (not collapse to ["","","",""]).
    let fp3 = watchdog::dispatch(
        "snapshot.review_fingerprint",
        &json!({
            "routers": [],
            "signals": [
                {"id": "sig-2", "kind": "stall", "status": "open", "created_at": 1000}
            ],
            "outbox": [],
            "channels": []
        }),
    )
    .unwrap();
    let fp4 = watchdog::dispatch(
        "snapshot.review_fingerprint",
        &json!({
            "routers": [],
            "signals": [
                {"id": "sig-3", "kind": "stall", "status": "open", "created_at": 1000}
            ],
            "outbox": [],
            "channels": []
        }),
    )
    .unwrap();
    assert_ne!(fp3["fingerprint"], fp4["fingerprint"]);
}

#[test]
fn office_facts_migration_does_not_delete_upserted_board_fact() {
    let initial = json!({
        "state": {
            "facts": {"board:/repo": {"path": "/repo", "lead": "c-old"}},
            "groups_index": {"lead:c-old": ["board:/repo"]}
        },
        "groups": {
            "lead:c-new": {"board:/repo": {"path": "/repo", "lead": "c-new"}},
            "lead:c-old": {}
        }
    });
    let res = office_facts::dispatch("commit_diff", &initial).unwrap();
    assert_eq!(res["facts"]["board:/repo"]["lead"], json!("c-new"));
}

#[test]
fn github_bot_delivery_reconcile_render_and_attachments_hardening() {
    // 1. GitHub Bot user.type propagates as sender_kind="bot".
    let ev = github::comment_event(
        &json!({
            "id": 42,
            "created_at": "2026-12-01T00:00:00Z",
            "body": "hello",
            "user": {"id": 99, "login": "dependabot[bot]", "type": "Bot"},
            "html_url": "https://github.com/o/r/issues/1#issuecomment-42"
        }),
        "github:o/r#1",
        2,
        &json!({"uid": "1", "mis": "owner"}),
        "Title",
        "",
        "",
    )
    .unwrap();
    assert_eq!(ev["sender_kind"], json!("bot"));

    // 2. delivery::observe_router_payload does not panic on empty event_ids.
    let obs = delivery::observe_router_payload("telegram:dm:1", &[], &["c1".into()]);
    assert!(obs["content"].as_str().unwrap().contains("(none)"));

    // 3. outbox::reconcile_text does NOT match empty item_id against empty outbox_marker as "sent".
    let (changed, updated, _) = outbox::reconcile_text(
        &json!({"id": "", "state": "unknown", "clientId": ""}),
        "u1",
        1000,
        &[json!({"outbox_marker": "", "client_id": "", "external_id": "e1"})],
    )
    .unwrap();
    assert!(changed);
    assert_eq!(
        updated.expect("updated record").get("state"),
        Some(&json!("queued")),
        "empty item_id must never false-match empty outbox_marker as sent"
    );

    // 4. Feishu Warning header uses valid "yellow" (not invalid "amber") and Slack escapes <!channel>.
    let mut env = ReportEnvelope::milestone_delivery(
        "en",
        "Proj",
        "Warn",
        "Alert <!channel> now",
        vec![],
        vec![],
        vec![],
    );
    env.severity = ReportSeverity::Warning;
    let feishu = render::render_report_for_channel(&env, "feishu");
    let card_json = serde_json::to_string(&feishu.card_json).unwrap();
    assert!(
        !card_json.contains("\"amber\""),
        "invalid feishu color amber in {card_json}"
    );
    let slack = render::render_markdown_for_channel(
        "Ping <!channel> & [docs](https://example.com)",
        "slack",
    );
    assert!(
        slack.text.contains("&lt;!channel&gt;"),
        "unescaped slack mention: {}",
        slack.text
    );
    assert!(
        slack.text.contains("<https://example.com|docs>"),
        "broken slack link: {}",
        slack.text
    );

    // 5. Attachment path & secret checks reject traversal, .env, and private keys.
    assert!(attachments::validate_attachment_path("../secret.txt").is_err());
    assert!(attachments::validate_attachment_path(".env.production").is_err());
    assert!(attachments::validate_attachment_path("reports/summary.pdf").is_ok());
    assert!(attachments::scan_attachment_bytes_for_secrets(
        "note.txt",
        b"token=sk-ant-api03-secretvalue123"
    )
    .is_err());
    assert!(attachments::scan_attachment_bytes_for_secrets("note.txt", b"normal text").is_ok());
}
