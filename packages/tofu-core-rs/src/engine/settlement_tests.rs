use super::*;
use serde_json::json;
use std::sync::Mutex;

/// Records every store call as serialized bytes; `fail_next` makes the
/// next `settle_terminal` fail, after committing when `commit_first`.
#[derive(Default)]
struct FakeStore {
    settle_calls: Mutex<Vec<(String, String)>>,
    committed: Mutex<Vec<String>>,
    fail_next: Mutex<Option<bool>>,
    requeued: Mutex<Vec<Value>>,
}

impl FakeStore {
    fn failing(commit_first: bool) -> Self {
        let store = Self::default();
        *store.fail_next.lock().unwrap() = Some(commit_first);
        store
    }
}

fn timeout() -> StoreError {
    StoreError {
        code: "database_timeout".into(),
        message: "injected outage".into(),
        transient: true,
        not_dispatched: false,
    }
}

impl DurableStore for FakeStore {
    fn commit_tool_intent(&self, _: &Value) -> Result<(), StoreError> {
        Ok(())
    }
    fn commit_tool_settlement(&self, _: &Value) -> Result<(), StoreError> {
        Ok(())
    }
    fn save_checkpoint(&self, _: &Value) -> Result<(), StoreError> {
        Ok(())
    }
    fn record_events(&self, _: &[Value]) -> Result<(), StoreError> {
        Ok(())
    }
    fn settle_terminal(&self, terminal: &Value, projection: &Value) -> Result<(), StoreError> {
        let bytes = terminal.to_string();
        self.settle_calls
            .lock()
            .unwrap()
            .push((bytes.clone(), projection.to_string()));
        if let Some(commit_first) = self.fail_next.lock().unwrap().take() {
            if commit_first {
                self.committed.lock().unwrap().push(bytes);
            }
            return Err(timeout());
        }
        let mut committed = self.committed.lock().unwrap();
        if !committed.contains(&bytes) {
            committed.push(bytes);
        }
        Ok(())
    }
    fn take_steers(&self) -> Result<Vec<Value>, StoreError> {
        Ok(Vec::new())
    }
    fn confirm_steers(&self, _: &[Value]) -> Result<(), StoreError> {
        Ok(())
    }
    fn requeue_steers(&self, steers: &[Value]) -> Result<(), StoreError> {
        self.requeued.lock().unwrap().extend_from_slice(steers);
        Ok(())
    }
}

/// Publishes only what the store already committed.
struct CheckingSink<'a> {
    store: &'a FakeStore,
    published: Mutex<Vec<String>>,
}

impl<'a> CheckingSink<'a> {
    fn new(store: &'a FakeStore) -> Self {
        Self {
            store,
            published: Mutex::new(Vec::new()),
        }
    }
}

impl EventSink for CheckingSink<'_> {
    fn publish(&self, event: &Value) {
        let bytes = event.to_string();
        assert!(
            self.store.committed.lock().unwrap().contains(&bytes),
            "published before commit"
        );
        self.published.lock().unwrap().push(bytes);
    }
}

fn done(finish: &str) -> TerminalCandidate {
    let event: DoneEvent = serde_json::from_value(json!({"finishReason": finish})).unwrap();
    TerminalCandidate::done(event, json!({"status": "completed", "content": "answer"}))
}

fn error_candidate() -> TerminalCandidate {
    let event: ErrorEvent = serde_json::from_value(json!({"content": "boom"})).unwrap();
    TerminalCandidate::error(event, json!({"status": "failed"}))
}

fn aborted_candidate() -> TerminalCandidate {
    let event: AbortedEvent = serde_json::from_value(json!({"status": "aborted"})).unwrap();
    TerminalCandidate::aborted(event, json!({"status": "interrupted"}))
}

#[test]
fn terminal_candidates_serialize_as_contracted_events_with_their_type() {
    assert_eq!(
        done("stop").event,
        json!({"type": "done", "finishReason": "stop"})
    );
    assert_eq!(
        error_candidate().event,
        json!({"type": "error", "content": "boom"})
    );
    assert_eq!(
        aborted_candidate().event,
        json!({"type": "aborted", "status": "aborted"})
    );
}

/// Row "Terminal state is monotonic" (docs/RUST_REWRITE_EVIDENCE.md,
/// "Behaviours that are easy to lose"; TURN_SETTLEMENT.md "Invariants to
/// test"); Python pins: `packages/tofu-turn-lifecycle/tests`,
/// `test_internal_delivery_error_attribution::
/// test_late_delivery_cancellation_preserves_stamped_terminal`.
#[test]
fn terminal_state_is_monotonic_and_later_candidates_are_refused_and_reported() {
    let store = FakeStore::default();
    let sink = CheckingSink::new(&store);
    let mut settlement = TurnSettlement::new();
    settlement.propose(done("stop")).unwrap();
    assert_eq!(
        settlement.propose(error_candidate()),
        Err(TerminalRefused {
            held: TerminalKind::Done,
            refused: TerminalKind::Error,
            committed: false,
        })
    );
    assert_eq!(settlement.commit(&store, &sink), Ok(TerminalKind::Done));
    assert_eq!(
        settlement.propose(aborted_candidate()),
        Err(TerminalRefused {
            held: TerminalKind::Done,
            refused: TerminalKind::Aborted,
            committed: true,
        })
    );
    assert_eq!(
        settlement.commit(&store, &sink),
        Err(CommitError::AlreadySettled(TerminalKind::Done))
    );
    assert_eq!(store.settle_calls.lock().unwrap().len(), 1);
    assert_eq!(sink.published.lock().unwrap().len(), 1);
}

/// Row "settlement and terminal projection commit together" (TURN_SETTLEMENT.md
/// "Invariants to test"); Python pin: `test_turn_lifecycle::
/// test_terminal_projection_and_attempt_cas_share_one_turn`.
#[test]
fn settlement_and_terminal_projection_commit_in_one_store_call() {
    let store = FakeStore::default();
    let sink = CheckingSink::new(&store);
    let mut settlement = TurnSettlement::new();
    settlement.propose(done("stop")).unwrap();
    settlement.commit(&store, &sink).unwrap();
    let calls = store.settle_calls.lock().unwrap();
    assert_eq!(
        calls.as_slice(),
        [(
            r#"{"type":"done","finishReason":"stop"}"#.to_string(),
            r#"{"status":"completed","content":"answer"}"#.to_string()
        )]
    );
}

/// Row "A failed terminal commit replays the retained terminal event;
/// nothing reaches the browser before commit" (TURN_SETTLEMENT.md
/// "Retrying a failed terminal commit"); Python pin:
/// `test_turn_lifecycle::test_terminal_storage_outage_retries_turn_before_diagnostics`
/// (rejection before commit and lost acknowledgement after commit).
#[test]
fn a_failed_terminal_commit_replays_the_same_retained_bytes_and_publishes_only_after_commit() {
    for commit_before_error in [false, true] {
        let store = FakeStore::failing(commit_before_error);
        let sink = CheckingSink::new(&store);
        let mut settlement = TurnSettlement::new();
        settlement.propose(done("stop")).unwrap();
        let retained = settlement.retained_event_json().unwrap().to_string();
        assert_eq!(
            settlement.commit(&store, &sink),
            Err(CommitError::Store(timeout()))
        );
        assert!(sink.published.lock().unwrap().is_empty());
        assert_eq!(settlement.settled(), None);
        assert_eq!(settlement.retained_event_json(), Some(retained.as_str()));
        let duplicate = settlement.propose(done("length")).unwrap_err();
        assert_eq!(
            duplicate,
            TerminalRefused {
                held: TerminalKind::Done,
                refused: TerminalKind::Done,
                committed: false,
            }
        );
        assert_eq!(settlement.commit(&store, &sink), Ok(TerminalKind::Done));
        let calls = store.settle_calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0], calls[1]);
        assert_eq!(calls[0].0, retained);
        assert_eq!(*sink.published.lock().unwrap(), vec![retained.clone()]);
        assert_eq!(store.committed.lock().unwrap().len(), 1);
    }
}

/// Row "A Stop ack means accepted, not settled; late frames raise typed
/// cancellation, never `server_busy`" (TURN_SETTLEMENT.md "Explicit user
/// cancellation"); Python pins: `test_internal_delivery_error_attribution::
/// test_later_admission_preserves_cancellation_identity` and
/// `test_cancelled_delivery_settles_interrupted_without_capacity_error`.
#[test]
fn a_stop_ack_is_accepted_not_settled_and_late_frames_raise_typed_cancellation() {
    let token = CancelToken::new();
    let mut settlement = TurnSettlement::new();
    assert_eq!(settlement.admit_frame(&token), Ok(()));
    assert_eq!(
        settlement.accept_stop(&token, "user_abort"),
        StopAck::Accepted
    );
    assert_eq!(settlement.settled(), None);
    assert_eq!(
        settlement.accept_stop(&token, "server_shutdown"),
        StopAck::AlreadyStopping
    );
    let late = settlement.admit_frame(&token).unwrap_err();
    assert_eq!(
        late,
        LateFrame::Cancelled {
            reason: "user_abort".into()
        }
    );
    assert_eq!(late.error_kind(), "aborted");

    let event = stop_done_event(&token.reason().unwrap(), "", "stop", "m");
    let store = FakeStore::default();
    let sink = CheckingSink::new(&store);
    settlement
        .propose(TerminalCandidate::done(
            event,
            json!({"status": "interrupted"}),
        ))
        .unwrap();
    settlement.commit(&store, &sink).unwrap();
    assert_eq!(
        *sink.published.lock().unwrap(),
        vec![r#"{"type":"done","finishReason":"aborted"}"#.to_string()]
    );
    assert_eq!(
        settlement.admit_frame(&token),
        Err(LateFrame::AfterTerminal {
            held: TerminalKind::Done
        })
    );
}

/// A terminalizing attempt cannot be rewritten by a racing Stop
/// (TURN_SETTLEMENT.md "Explicit user cancellation").
#[test]
fn a_stop_racing_a_retained_terminal_does_not_cancel_or_rewrite_it() {
    let token = CancelToken::new();
    let mut settlement = TurnSettlement::new();
    settlement.propose(done("stop")).unwrap();
    assert_eq!(
        settlement.accept_stop(&token, "user_abort"),
        StopAck::Terminal(TerminalKind::Done)
    );
    assert!(!token.is_cancelled());
}

/// Cancellation keeps guarded failures failed; Python pin:
/// `test_internal_delivery_error_attribution::
/// test_delivery_cancellation_does_not_hide_internal_stop`.
#[test]
fn a_stop_by_an_internal_fence_settles_failed_with_its_envelope() {
    let event = stop_done_event("storage_authority_integrity", "", "stop", "m");
    let value = contracted(ContractedEvent::Done(event));
    assert_eq!(value["finishReason"], "error");
    assert_eq!(value["error"]["kind"], "storage_fence");
    let restart = contracted(ContractedEvent::Done(stop_done_event(
        "server_shutdown",
        "",
        "stop",
        "m",
    )));
    assert_eq!(restart, json!({"type": "done", "finishReason": "aborted"}));
}

fn drain(status: &str) -> DrainInputs {
    DrainInputs {
        turn_status: status.into(),
        admission_closed: false,
        successor_owns_lane: false,
        queue_has_work: true,
        recovered_interruption: false,
    }
}

/// Row "a terminal queue drain dispatches at most one successor"
/// (TURN_SETTLEMENT.md "Invariants to test"; `packages/tofu-turn-lifecycle/src::
/// _drain_queue_after_settlement`). A failed terminal commit cannot
/// authorize a successor.
#[test]
fn a_terminal_queue_drain_dispatches_at_most_one_successor_and_only_after_commit() {
    let store = FakeStore::failing(false);
    let sink = CheckingSink::new(&store);
    let mut settlement = TurnSettlement::new();
    settlement.propose(done("stop")).unwrap();
    assert_eq!(
        settlement.commit(&store, &sink),
        Err(CommitError::Store(timeout()))
    );
    assert_eq!(
        settlement.queue_drain(&drain("completed")),
        QueueDrain::NoSuccessor
    );
    settlement.commit(&store, &sink).unwrap();
    assert_eq!(
        settlement.queue_drain(&drain("completed")),
        QueueDrain::DispatchOne {
            queued_first: true,
            resume_recovered_turn: false
        }
    );
    assert_eq!(
        settlement.queue_drain(&drain("completed")),
        QueueDrain::NoSuccessor
    );
}

#[test]
fn a_failed_stopping_or_owned_lane_starts_no_queued_successor() {
    assert_eq!(
        queue_drain_decision(&drain("failed")),
        QueueDrain::RecoverAfterFailure
    );
    assert_eq!(
        queue_drain_decision(&drain("running")),
        QueueDrain::NoSuccessor
    );
    let stopping = DrainInputs {
        admission_closed: true,
        ..drain("completed")
    };
    assert_eq!(queue_drain_decision(&stopping), QueueDrain::NoSuccessor);
    let owned = DrainInputs {
        successor_owns_lane: true,
        ..drain("completed")
    };
    assert_eq!(queue_drain_decision(&owned), QueueDrain::NoSuccessor);
    let recovered = DrainInputs {
        queue_has_work: false,
        recovered_interruption: true,
        ..drain("interrupted")
    };
    assert_eq!(
        queue_drain_decision(&recovered),
        QueueDrain::DispatchOne {
            queued_first: false,
            resume_recovered_turn: true
        }
    );
}

/// Row "`git_guard` refusals stay failed with no automatic retry"
/// (TURN_SETTLEMENT.md "Known external blockers and unattended recovery";
/// `packages/tofu-turn-lifecycle/src`).
#[test]
fn git_guard_refusals_stay_failed_with_no_automatic_retry() {
    let error = json!({
        "kind": "tool_call_rejected", "retryable": true,
        "results": [{"rejection": {"kind": "git_guard", "condition": "dirty_tree"}}],
    });
    assert_eq!(
        automatic_recovery_blocker(&error),
        Some(json!({
            "kind": "git_guard", "condition": "dirty_tree",
            "retryPolicy": {"mode": "after_condition_change", "automatic": false},
        }))
    );
    let unnamed = json!({"rejection": {"kind": "git_guard"}});
    assert_eq!(
        automatic_recovery_blocker(&unnamed).unwrap()["condition"],
        "git_guard_condition_changed"
    );
}

#[test]
fn other_blockers_are_manual_and_ordinary_failures_may_retry() {
    let not_retryable = json!({"kind": "tool_loop", "retryable": false});
    assert_eq!(
        automatic_recovery_blocker(&not_retryable).unwrap()["retryPolicy"],
        json!({"mode": "manual", "automatic": false})
    );
    let start = json!({"kind": "internal", "retryable": false, "code": "task_start_failed"});
    assert_eq!(automatic_recovery_blocker(&start), None);
    let protocol = json!({"context": "request-prepare", "code": "protocol_conversion:tool"});
    assert!(automatic_recovery_blocker(&protocol).is_some());
    assert!(automatic_recovery_blocker(&json!({"autoRetryExhausted": true})).is_some());
    let explicit = json!({"kind": "x", "retryPolicy": {"automatic": false, "mode": "manual"}});
    assert_eq!(
        automatic_recovery_blocker(&explicit),
        Some(explicit.clone())
    );
    assert_eq!(
        automatic_recovery_blocker(&json!({"kind": "upstream_error", "retryable": true})),
        None
    );
}

fn steer(block: &str, state: &str) -> Value {
    json!({"blockId": format!("{STEER_BLOCK_PREFIX}{block}"), "deliveryState": state})
}

/// When recovery settles a Turn failed or stopped, its unconsumed
/// committed steers are requeued (commit 066b87248e; Python pin:
/// `packages/tofu-front-rs/host/tests::
/// test_a_turn_recovery_fails_requeues_the_forward_its_executor_never_took`).
#[test]
fn a_failed_recovery_requeues_the_pending_steers_its_executor_never_took() {
    let records = vec![
        steer("a", "pending"),
        steer("b", "delivered"),
        steer("c", "pending"),
        steer("c", "queued"),
        json!({"blockId": "injection:other:x", "deliveryState": "pending"}),
    ];
    let disposition = steer_disposition(&records, false);
    assert_eq!(
        disposition,
        SteerDisposition::Requeue(vec![steer("a", "pending")])
    );
    let store = FakeStore::default();
    if let SteerDisposition::Requeue(steers) = &disposition {
        store.requeue_steers(steers).unwrap();
    }
    assert_eq!(*store.requeued.lock().unwrap(), vec![steer("a", "pending")]);
    assert_eq!(steer_disposition(&records, true), SteerDisposition::Keep);
    assert_eq!(
        steer_disposition(&[steer("b", "delivered")], false),
        SteerDisposition::Keep
    );
}

/// A forward the recipient refuses is bounced to its sender; a steer
/// without an author is not (Python pin: `test_worker_exit_recovery::
/// test_a_forward_the_lead_cannot_take_is_bounced_to_the_global_router`).
#[test]
fn a_forward_the_recipient_cannot_take_is_bounced_to_its_sender() {
    let mut forward = steer("f", "pending");
    forward["steerAuthor"] = json!({"actor": "router", "text": "decide"});
    assert_eq!(
        steer_bounce(&forward, &RequeueRefusal::NotAccepted("lane_busy".into())),
        Some(SteerBounce {
            block_id: format!("{STEER_BLOCK_PREFIX}f"),
            author: json!({"actor": "router", "text": "decide"}),
            reason: "the recipient did not accept it as its next turn (lane_busy)".into(),
        })
    );
    assert_eq!(
        steer_bounce(&forward, &RequeueRefusal::Failed("StorageError".into()))
            .unwrap()
            .reason,
        "requeueing it failed (StorageError)"
    );
    assert_eq!(
        steer_bounce(&steer("h", "pending"), &RequeueRefusal::Failed("E".into())),
        None
    );
}
