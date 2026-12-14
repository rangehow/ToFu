use super::*;
use crate::write_lease_arbiter::WriteIsolationMode;

fn admitting_node(node_id: &str) -> DagTaskNode {
    DagTaskNode {
        node_id: node_id.to_owned(),
        dag_revision: 1,
        spec_fingerprint: "fp".into(),
        source_directive_id: None,
        title: node_id.to_owned(),
        prompt_spec: "prompt".into(),
        depends_on: Vec::new(),
        unmet_deps_count: 0,
        wave_index: 0,
        critical_path_weight: 0,
        read_scopes: Vec::new(),
        write_scopes: vec!["src".into()],
        model: None,
        allow_repo_wide_write: false,
        allow_barrier_dep: false,
        acceptance_checks: Vec::new(),
        resolved_decision_notes: Vec::new(),
        max_retries: 1,
        retry_count: 0,
        state: TaskNodeState::Admitting {
            admitted_at_ms: 0,
            isolation: WriteIsolationMode::SharedCheckoutDisjoint,
            spawn_idempotency_key: "spw:0123456789abcdef".into(),
        },
    }
}

fn running_node(started_at_ms: i64) -> BTreeMap<String, DagTaskNode> {
    let mut nodes = BTreeMap::new();
    nodes.insert("n1".to_owned(), admitting_node("n1"));
    mark_worker_running(
        &mut nodes,
        "n1",
        "conv-worker".into(),
        "attempt-1".into(),
        started_at_ms,
    )
    .expect("admitted node starts");
    nodes
}

fn lease_expires_at(nodes: &BTreeMap<String, DagTaskNode>) -> i64 {
    match &nodes["n1"].state {
        TaskNodeState::Running {
            lease_expires_at_ms,
            ..
        } => *lease_expires_at_ms,
        other => panic!("expected running, got {other:?}"),
    }
}

/// A worker that calls no tool for five minutes but keeps reporting
/// executor progress (streamed model step / durable job heartbeat) keeps its
/// lease and is never reaped by the watchdog.
#[test]
fn executor_progress_keeps_a_tool_silent_worker_alive() {
    let started_at_ms = 1_000_000;
    let mut nodes = running_node(started_at_ms);
    // The very first renewal is what a tool step would have produced; from
    // here on nothing calls a tool for the whole five minutes.
    for minute in 1..=5 {
        let now_ms = started_at_ms + minute * 60_000;
        record_worker_activity_heartbeat(&mut nodes, "n1", now_ms).expect("running worker renews");
    }
    assert_eq!(
        lease_expires_at(&nodes),
        started_at_ms + 300_000 + DEFAULT_WORKER_LEASE_TTL_MS
    );

    let report = sweep_stalled_workers(&mut nodes, started_at_ms + 300_000);
    assert!(
        report.abort_conv_ids.is_empty(),
        "a tool-silent but progressing attempt must not be aborted: {report:?}"
    );
    assert!(report.requeued_node_ids.is_empty() && report.permanently_failed_node_ids.is_empty());
    assert!(matches!(
        nodes["n1"].state,
        TaskNodeState::Running { ref attempt_id, step_count, .. }
            if attempt_id == "attempt-1" && step_count == 0
    ));

    // The lease is still a real deadline: silence past the TTL is reaped.
    let report = sweep_stalled_workers(
        &mut nodes,
        started_at_ms + 300_000 + DEFAULT_WORKER_LEASE_TTL_MS + 1,
    );
    assert_eq!(report.abort_conv_ids, vec!["conv-worker".to_owned()]);
    assert_eq!(report.requeued_node_ids, vec!["n1".to_owned()]);
}

/// The watchdog must keep working: an attempt that reports no progress at
/// all is still aborted exactly one TTL after its last sign of life.
#[test]
fn an_attempt_with_no_progress_is_still_aborted() {
    let started_at_ms = 1_000_000;
    let mut nodes = running_node(started_at_ms);

    let report = sweep_stalled_workers(&mut nodes, started_at_ms + DEFAULT_WORKER_LEASE_TTL_MS);
    assert!(
        report.abort_conv_ids.is_empty(),
        "the lease is still valid at exactly the deadline"
    );

    let report = sweep_stalled_workers(&mut nodes, started_at_ms + DEFAULT_WORKER_LEASE_TTL_MS + 1);
    assert_eq!(report.abort_conv_ids, vec!["conv-worker".to_owned()]);
    assert_eq!(report.requeued_node_ids, vec!["n1".to_owned()]);
    assert!(
        !matches!(nodes["n1"].state, TaskNodeState::Running { .. }),
        "the stalled attempt no longer owns the node: {:?}",
        nodes["n1"].state
    );
    assert_eq!(nodes["n1"].retry_count, 1);
}

/// An activity renewal is not a tool step: the board must not see a phantom
/// tool or step counter just because the attempt is alive.
#[test]
fn activity_renewal_does_not_fake_tool_steps() {
    let mut nodes = running_node(1_000_000);
    record_worker_activity_heartbeat(&mut nodes, "n1", 1_060_000).expect("renewal");
    match &nodes["n1"].state {
        TaskNodeState::Running {
            step_count,
            last_tool_name,
            touched_files_count,
            ..
        } => {
            assert_eq!(*step_count, 0);
            assert_eq!(*last_tool_name, None);
            assert_eq!(*touched_files_count, 0);
        }
        other => panic!("expected running, got {other:?}"),
    }
    assert_eq!(
        lease_expires_at(&nodes),
        1_060_000 + DEFAULT_WORKER_LEASE_TTL_MS
    );

    // A real tool step still advances the step bookkeeping.
    record_worker_step_heartbeat(&mut nodes, "n1", Some("write_file".into()), 1, 1_065_000)
        .expect("step");
    match &nodes["n1"].state {
        TaskNodeState::Running {
            step_count,
            last_tool_name,
            touched_files_count,
            ..
        } => {
            assert_eq!(*step_count, 1);
            assert_eq!(last_tool_name.as_deref(), Some("write_file"));
            assert_eq!(*touched_files_count, 1);
        }
        other => panic!("expected running, got {other:?}"),
    }
}

#[test]
fn activity_renewal_refuses_a_node_that_is_not_running() {
    let mut nodes = BTreeMap::new();
    nodes.insert("n1".to_owned(), admitting_node("n1"));
    let error = record_worker_activity_heartbeat(&mut nodes, "n1", 1_000)
        .expect_err("only a running worker holds a lease");
    assert!(error.contains("not in Running state"), "{error}");
    let missing_err = record_worker_activity_heartbeat(&mut nodes, "missing", 1_000)
        .expect_err("unknown node must be rejected");
    assert!(missing_err.contains("missing"), "{missing_err}");
}

/// The unbounded false negative: a turn wedged inside a live executor (a
/// provider stream that never returns, an infinite tool loop) keeps its
/// durable claim renewed by a healthy heartbeat thread, so no lease ever
/// expires. The no-progress budget must still abort it inside thirty
/// simulated minutes.
#[test]
fn a_live_claim_with_a_frozen_turn_is_aborted_by_the_no_progress_budget() {
    let started_at_ms = 1_000_000;
    let thirty_minutes = 1_800_000;
    let mut nodes = running_node(started_at_ms);
    let mut aborted_at_ms = None;
    let mut now_ms = started_at_ms;
    while now_ms < started_at_ms + thirty_minutes {
        now_ms += 20_000;
        // The heartbeat renews the claim; the turn produces nothing.
        record_worker_progress(&mut nodes, "n1", 0, now_ms).expect("a live claim renews");
        assert_eq!(
            lease_expires_at(&nodes),
            now_ms + DEFAULT_WORKER_LEASE_TTL_MS,
            "the durable claim stays healthy for the whole wedge"
        );
        let report = sweep_stalled_workers(&mut nodes, now_ms);
        if !report.abort_conv_ids.is_empty() {
            assert_eq!(report.no_progress_node_ids, vec!["n1".to_owned()]);
            aborted_at_ms = Some(now_ms);
            break;
        }
    }
    let aborted_at_ms = aborted_at_ms
        .expect("a claim that is renewed forever by a heartbeat must not hide a wedged turn");
    assert!(
        aborted_at_ms <= started_at_ms + WORKER_NO_PROGRESS_BUDGET_MS + 20_000,
        "the abort is bounded by the budget plus one heartbeat: {aborted_at_ms}"
    );
    assert!(
        matches!(nodes["n1"].state, TaskNodeState::Blocked { .. }),
        "the wedged attempt no longer owns the node: {:?}",
        nodes["n1"].state
    );
    assert_eq!(nodes["n1"].retry_count, 1);
}

/// The counterpart: an attempt that streams assistant output for thirty
/// simulated minutes without ever calling a tool is still working, so the
/// no-progress budget must never fire on it.
#[test]
fn a_tool_silent_worker_that_keeps_generating_outlives_the_budget() {
    let started_at_ms = 1_000_000;
    let mut nodes = running_node(started_at_ms);
    let mut assistant_units = 0u64;
    let mut now_ms = started_at_ms;
    // Forty simulated minutes: well past the no-progress budget.
    while now_ms < started_at_ms + 2_400_000 {
        now_ms += 20_000;
        assistant_units += 40;
        assert!(
            record_worker_progress(&mut nodes, "n1", assistant_units, now_ms)
                .expect("a live claim renews"),
            "streamed output advances progress at {now_ms}"
        );
        let report = sweep_stalled_workers(&mut nodes, now_ms);
        assert!(
            report.abort_conv_ids.is_empty(),
            "a generating worker is never reaped at {now_ms}: {report:?}"
        );
    }
    assert!(matches!(
        nodes["n1"].state,
        TaskNodeState::Running {
            step_count: 0,
            touched_files_count: 0,
            ..
        }
    ));
    assert!(!worker_exceeded_no_progress_budget(
        &nodes["n1"],
        now_ms + WORKER_NO_PROGRESS_BUDGET_MS
    ));
}

/// The budget never fires on a node the executor never observed progress
/// for: the first observation only establishes the baseline.
#[test]
fn a_first_observation_only_starts_the_no_progress_budget() {
    let mut nodes = running_node(21_000);
    {
        let TaskNodeState::Running {
            last_progress_at_ms,
            progress_units,
            ..
        } = &mut nodes.get_mut("n1").unwrap().state
        else {
            panic!("running");
        };
        // A node persisted before the budget existed.
        *last_progress_at_ms = 0;
        *progress_units = 0;
    }
    assert!(!worker_exceeded_no_progress_budget(&nodes["n1"], 9_999_999));
    assert!(!record_worker_progress(&mut nodes, "n1", 0, 9_999_999).expect("renews"));
    assert!(!worker_exceeded_no_progress_budget(
        &nodes["n1"],
        9_999_999 + WORKER_NO_PROGRESS_BUDGET_MS
    ));
    assert!(worker_exceeded_no_progress_budget(
        &nodes["n1"],
        9_999_999 + WORKER_NO_PROGRESS_BUDGET_MS + 1
    ));
    let mut other = nodes["n1"].clone();
    other.state = TaskNodeState::Succeeded {
        worker_conv_id: "conv-worker".into(),
        landed_sha: None,
        completed_at_ms: 1,
        note: None,
    };
    assert!(!worker_exceeded_no_progress_budget(&other, i64::MAX));
}
