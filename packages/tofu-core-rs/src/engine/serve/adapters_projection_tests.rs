use super::projection_events::{
    classify_projection_event, is_projection_noop_event, ProjectionEventClass,
};
use super::{is_fast_text_or_noop_event, LiveProjection};
use crate::engine::storage_v2::{StorageIdentity, StorageProjection};
use serde_json::json;

fn test_identity() -> StorageIdentity {
    StorageIdentity {
        owner_user_id: 7,
        conversation_id: "conv-proj".into(),
        task_id: "task-proj".into(),
        turn_id: "turn-proj".into(),
        attempt_id: "att-proj".into(),
    }
}

#[test]
fn every_contracted_event_type_is_explicitly_classified_and_unknown_never_noops() {
    for meta in tofu_contracts::generated_events_v1::EVENTS {
        let cls = classify_projection_event(Some(meta.event_type));
        assert_ne!(
            cls,
            ProjectionEventClass::Unknown,
            "contracted event `{}` must be explicitly classified as Mutating or KnownNoop",
            meta.event_type
        );
    }

    // Terminal `done` folds model/usage and MUST NOT be treated as a no-op.
    assert_eq!(
        classify_projection_event(Some("done")),
        ProjectionEventClass::Mutating
    );
    assert!(!is_projection_noop_event(Some("done")));
    assert!(!is_fast_text_or_noop_event(
        &json!({"type": "done", "finishReason": "stop"})
    ));

    // Any newly introduced / unknown event type or missing type MUST fail
    // closed (never silently classified as a no-op fast-path event).
    for unknown in [
        None,
        Some(""),
        Some("future_projection_event"),
        Some("tool_v2"),
    ] {
        assert_eq!(
            classify_projection_event(unknown),
            ProjectionEventClass::Unknown
        );
        assert!(!is_projection_noop_event(unknown));
    }
    assert!(!is_fast_text_or_noop_event(
        &json!({"type": "future_projection_event", "payload": 1})
    ));
    assert!(!is_fast_text_or_noop_event(&json!({})));

    // Known lifecycle events still take the O(1) empty-patch fast path.
    for known_noop in [
        "round_start",
        "round_end",
        "compaction",
        "compaction_start",
        "compaction_done",
        "supply_wait",
        "approval_required",
        "ping",
    ] {
        assert!(is_projection_noop_event(Some(known_noop)));
        assert!(is_fast_text_or_noop_event(&json!({"type": known_noop})));
    }
}

#[test]
fn prepare_staged_unknown_event_routes_through_full_path_not_noop_fast_path() {
    let projection = LiveProjection::new(0, 1, String::new(), String::new(), Vec::new());
    let id = test_identity();

    // Initialize projection so fast paths are active.
    let init = json!({"type": "round_start", "roundNum": 1});
    let (_, staged_init) = projection.prepare_staged(&id, &[&init], None).unwrap();
    assert!(projection.commit_staged_checked(staged_init.unwrap(), None));

    // An unknown event MUST NOT take the `TextAndCounters` fast path (`segments_stable == false`
    // in fast path vs `segments_stable == true` in incremental `apply_event`).
    let unknown = json!({"type": "future_custom_event", "value": 42});
    let (prepared, staged) = projection.prepare_staged(&id, &[&unknown], None).unwrap();
    assert_eq!(prepared.len(), 1);
    assert!(
        prepared[0].segments_stable,
        "unknown event must traverse full apply_event rather than TextAndCounters no-op fast path"
    );
    assert!(projection.commit_staged_checked(staged.unwrap(), None));
}

#[test]
fn commit_staged_rejects_stale_full_and_fast_deltas_after_sync_revision() {
    let projection = LiveProjection::new(5, 1, String::new(), String::new(), Vec::new());
    let id = test_identity();

    // Case 1: `Full` staged delta raced against `sync_revision`.
    let ev1 = json!({"type": "delta", "content": "stale-full"});
    let (_, stale_full) = projection.prepare_staged(&id, &[&ev1], None).unwrap();
    let gen_before_sync = projection.current_generation();

    projection.sync_revision(42);
    let gen_after_sync = projection.current_generation();
    assert!(gen_after_sync > gen_before_sync);

    assert!(
        !projection.commit_staged_checked(stale_full.unwrap(), None),
        "stale Full delta must be rejected after interleaved sync_revision"
    );
    assert_eq!(
        projection.committed_presentation(),
        Some((String::new(), String::new())),
        "rejected stale Full delta must not overwrite content"
    );
    assert_eq!(
        projection.current_sequence_and_revision(),
        (1, 42),
        "rejected stale Full delta must not rewind synced revision"
    );

    // Re-stage from synced revision 42 and commit cleanly (initializes projection).
    let init = json!({"type": "delta", "content": "fresh"});
    let (prep_fresh, staged_fresh) = projection.prepare_staged(&id, &[&init], None).unwrap();
    assert_eq!(prep_fresh[0].base_revision, 42);
    assert!(projection.commit_staged_checked(staged_fresh.unwrap(), None));
    assert_eq!(projection.current_sequence_and_revision(), (2, 43));

    // Case 2: `TextAndCounters` fast-path staged delta raced against `sync_revision`.
    let ev2 = json!({"type": "delta", "content": " stale-fast"});
    let (_, stale_fast) = projection.prepare_staged(&id, &[&ev2], None).unwrap();
    projection.sync_revision(99);

    assert!(
        !projection.commit_staged_checked(stale_fast.unwrap(), None),
        "stale TextAndCounters delta must be rejected after interleaved sync_revision"
    );
    assert_eq!(
        projection.committed_presentation(),
        Some(("fresh".to_owned(), String::new())),
        "rejected stale TextAndCounters delta must not mutate content"
    );
    assert_eq!(
        projection.current_sequence_and_revision(),
        (2, 99),
        "rejected stale TextAndCounters delta must not rewind synced revision"
    );
}

#[test]
fn commit_staged_rejects_stale_overwrite_after_reconfigure_for_native_failover() {
    let projection = LiveProjection::new(0, 1, String::new(), String::new(), Vec::new())
        .with_turn_metadata(
            Some("external-model".into()),
            Some("external-provider".into()),
            Some("low".into()),
        );
    let id = test_identity();

    // Stage a `Full` delta capturing old metadata while lock is released.
    let ev =
        json!({"type": "tool_start", "roundNum": 1, "toolCallId": "c1", "toolName": "read_file"});
    let (_, stale_staged) = projection.prepare_staged(&id, &[&ev], None).unwrap();

    // Interleaved native failover rebinds model, provider, depth, and evidence ledger.
    let ledger = json!({"version": 1, "sources": [{"handle": "S1"}]});
    projection.reconfigure_for_native_failover(
        Some("native-model".into()),
        Some("native-provider".into()),
        Some("high".into()),
        Some(ledger.clone()),
    );

    // Late commit of the stale staged delta MUST be rejected instead of clobbering failover state.
    assert!(
        !projection.commit_staged_checked(stale_staged.unwrap(), None),
        "stale delta prepared before native failover must not overwrite reconfigured state"
    );
    {
        let guard = projection.state.lock().unwrap();
        assert_eq!(guard.model.as_deref(), Some("native-model"));
        assert_eq!(guard.provider_id.as_deref(), Some("native-provider"));
        assert_eq!(guard.thinking_depth.as_deref(), Some("high"));
        assert_eq!(
            guard.evidence_ledger.as_deref(),
            Some(&ledger),
            "failover evidence ledger must not be clobbered"
        );
        assert!(guard.tool_rounds.is_empty());
    }
    assert_eq!(projection.current_sequence_and_revision(), (1, 0));
}

#[test]
fn commit_staged_rejects_racing_duplicate_stage_from_same_generation() {
    let projection = LiveProjection::new(0, 1, String::new(), String::new(), Vec::new());
    let id = test_identity();

    let ev_a = json!({"type": "delta", "content": "winner"});
    let ev_b = json!({"type": "delta", "content": "loser"});
    let (_, staged_a) = projection.prepare_staged(&id, &[&ev_a], None).unwrap();
    let (_, staged_b) = projection.prepare_staged(&id, &[&ev_b], None).unwrap();

    assert!(projection.commit_staged_checked(staged_a.unwrap(), None));
    assert!(
        !projection.commit_staged_checked(staged_b.unwrap(), None),
        "second staged delta from an already-committed generation must be rejected"
    );
    assert_eq!(
        projection.committed_presentation(),
        Some(("winner".to_owned(), String::new()))
    );
    assert_eq!(projection.current_sequence_and_revision(), (2, 1));
}

#[test]
fn failed_budget_exceeded_settlement_emits_empty_resume_options() {
    let completed_tool = json!({
        "toolCallId": "tc-1",
        "toolName": "read_file",
        "status": "completed",
        "result": "ok",
    });
    let proj = LiveProjection::new(0, 0, String::new(), String::new(), vec![completed_tool]);
    proj.mark_checkpoint_committed();
    let settled = proj
        .prepare(
            &test_identity(),
            &json!({
                "type": "done",
                "finishReason": "error",
                "error": {"kind": "budget_exceeded", "detail": "execution_deadline_exceeded"}
            }),
            Some(&json!({"status": "error", "checkpointCommitted": true})),
        )
        .unwrap();
    assert_eq!(settled.settlement["resumeOptions"], json!([]));
}
