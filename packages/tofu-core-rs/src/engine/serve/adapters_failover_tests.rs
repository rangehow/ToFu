use super::*;
use crate::engine::cancel::CancelToken;
use crate::engine::events::Emitter;
use crate::engine::ports::{
    DurableStore, NullEventSink, ProviderPort, ProviderRequest, StoreError, StreamItem, ToolPort,
};
use crate::engine::redaction::ExactValueRedactor;
use crate::engine::session::{run_with_runtime, Ports, RuntimeOptions, SessionConfig};
use crate::engine::storage_v2::StorageProjection;
use crate::engine::types::{EffectClass, Message, ProviderOutcome, Role, ToolCall, ToolRun};
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
use std::sync::Mutex;

struct StrictSequenceStore {
    identity: StorageIdentity,
    projection: Arc<LiveProjection>,
    state: Mutex<StrictStorageState>,
}

struct StrictStorageState {
    live_revision: u64,
    seen_sequences: BTreeSet<u64>,
    recorded_events: Vec<(u64, u64, Value)>,
    final_projection: Option<Value>,
}

impl StrictSequenceStore {
    fn new(identity: StorageIdentity, projection: Arc<LiveProjection>, initial_rev: u64) -> Self {
        Self {
            identity,
            projection,
            state: Mutex::new(StrictStorageState {
                live_revision: initial_rev,
                seen_sequences: BTreeSet::new(),
                recorded_events: Vec::new(),
                final_projection: None,
            }),
        }
    }

    fn apply_prepared(&self, events: &[Value], terminal: Option<&Value>) -> Result<(), StoreError> {
        let refs: Vec<&Value> = events.iter().collect();
        let (prepared_list, staged) =
            self.projection
                .prepare_staged(&self.identity, &refs, terminal)?;
        let mut guard = self.state.lock().unwrap();
        let mut next_rev = guard.live_revision;
        for (prepared, event) in prepared_list.iter().zip(events.iter()) {
            if prepared.base_revision != next_rev {
                return Err(StoreError {
                    code: "turn_projection_stale".into(),
                    message: format!(
                        "stale base_revision {} != live {}",
                        prepared.base_revision, next_rev
                    ),
                    transient: false,
                    not_dispatched: false,
                });
            }
            if !guard.seen_sequences.insert(prepared.sequence) {
                return Err(StoreError {
                    code: "database_conflict".into(),
                    message: format!("duplicate task_event sequence {}", prepared.sequence),
                    transient: false,
                    not_dispatched: false,
                });
            }
            if terminal.is_none() || event.get("seq").is_some() {
                assert_eq!(
                    event.get("seq").and_then(Value::as_u64),
                    Some(prepared.sequence),
                    "event seq must match task_event sequence: {event}"
                );
            }
            next_rev += 1;
            guard
                .recorded_events
                .push((prepared.sequence, prepared.base_revision, event.clone()));
            if terminal.is_some() {
                guard.final_projection = Some(Value::Object(prepared.projection.clone()));
            }
        }
        guard.live_revision = next_rev;
        drop(guard);
        if let Some(staged) = staged {
            self.projection.commit_staged(staged, Some(next_rev));
        }
        Ok(())
    }
}

impl DurableStore for StrictSequenceStore {
    fn commit_tool_intent(&self, intent: &Value) -> Result<(), StoreError> {
        self.apply_prepared(std::slice::from_ref(intent), None)
    }

    fn commit_tool_settlement(&self, settlement: &Value) -> Result<(), StoreError> {
        self.apply_prepared(std::slice::from_ref(settlement), None)
    }

    fn save_checkpoint(&self, _checkpoint: &Value) -> Result<(), StoreError> {
        Ok(())
    }

    fn record_events(&self, events: &[Value]) -> Result<(), StoreError> {
        self.apply_prepared(events, None)
    }

    fn settle_terminal(&self, terminal: &Value, projection: &Value) -> Result<(), StoreError> {
        self.apply_prepared(std::slice::from_ref(terminal), Some(projection))
    }

    fn take_steers(&self) -> Result<Vec<Value>, StoreError> {
        Ok(Vec::new())
    }

    fn confirm_steers(&self, _steers: &[Value]) -> Result<(), StoreError> {
        Ok(())
    }

    fn requeue_steers(&self, _steers: &[Value]) -> Result<(), StoreError> {
        Ok(())
    }
}

struct TwoRoundNativeProvider {
    calls: AtomicUsize,
}

impl ProviderPort for TwoRoundNativeProvider {
    fn stream(
        &self,
        request: &ProviderRequest,
        on_item: &mut dyn FnMut(StreamItem),
        _cancel: &CancelToken,
    ) -> ProviderOutcome {
        let idx = self.calls.fetch_add(1, AtomicOrdering::SeqCst);
        if idx == 0 {
            assert_eq!(request.model, "gemini-3.5-flash-lite");
            assert_eq!(request.round, 2, "native failover must continue at round 2");
            let call = ToolCall {
                id: "native-call-1".into(),
                name: "echo_tool".into(),
                arguments: r#"{"q":"hello"}"#.into(),
            };
            on_item(StreamItem::ToolCall(call.clone()));
            ProviderOutcome::Completed {
                text: String::new(),
                tool_calls: vec![call],
                finish_reason: "tool_calls".into(),
                usage: json!({}),
                reasoning_blocks: Vec::new(),
            }
        } else {
            assert_eq!(request.round, 3);
            let text = "Native answer after failover.".to_owned();
            on_item(StreamItem::Text(text.clone()));
            ProviderOutcome::Completed {
                text,
                tool_calls: Vec::new(),
                finish_reason: "stop".into(),
                usage: json!({}),
                reasoning_blocks: Vec::new(),
            }
        }
    }
}

struct EchoToolPort;

impl ToolPort for EchoToolPort {
    fn effect_class(&self, _name: &str) -> EffectClass {
        EffectClass::ReadOnly
    }

    fn run(&self, _call: &ToolCall, _cancel: &CancelToken) -> ToolRun {
        ToolRun::Finished {
            output: "tool-ok".into(),
            is_error: false,
        }
    }
}

#[test]
fn external_to_native_failover_handoff_preserves_revision_sequence_and_round_numbering() {
    let identity = StorageIdentity {
        owner_user_id: 1,
        conversation_id: "mxwwc241cp0hk4".into(),
        task_id: "conversation-attempt:att-failover".into(),
        turn_id: "turn-failover".into(),
        attempt_id: "att-failover".into(),
    };
    // Simulate external phase (`antigravity::run`): starts at revision 1,
    // sequence 1, emits round_start + partial delta + delta_reset +
    // model_fallback + round_end, then hands off `LiveProjection` + cursor.
    let projection = Arc::new(
        LiveProjection::new(1, 1, String::new(), String::new(), Vec::new()).with_turn_metadata(
            Some("opencode-go/muse-ember-1.1".into()),
            Some("opencode_acp".into()),
            Some("max".into()),
        ),
    );
    let shared_store = StrictSequenceStore::new(identity.clone(), Arc::clone(&projection), 1);
    let mut ext_emitter = Emitter::new(&identity.task_id, &identity.attempt_id);
    for (kind, fields) in [
        ("round_start", json!({"roundNum": 1})),
        ("delta", json!({"content": "partial external draft"})),
        (
            "delta_reset",
            json!({"roundNum": 1, "discard": true, "contentEpoch": 1}),
        ),
        (
            "model_fallback",
            json!({
                "fallbackFrom": "opencode-go/muse-ember-1.1",
                "fallbackModel": "gemini-3.5-flash-lite",
                "fallbackKind": "rate_limit",
                "fallbackReason": "free_supply_failover:rate_limit",
            }),
        ),
        ("round_end", json!({"roundNum": 1, "reason": "fallback"})),
    ] {
        let ev = ext_emitter.emit(kind, fields).unwrap();
        shared_store
            .record_events(std::slice::from_ref(&ev))
            .expect("external phase event must commit cleanly");
    }
    assert_eq!(projection.current_next_sequence(), 6);

    // Hand off the SAME `LiveProjection` into the native Rust Turn loop.
    projection.reconfigure_for_native_failover(
        Some("gemini-3.5-flash-lite".into()),
        None,
        Some("max".into()),
        None,
    );
    let runtime = RuntimeOptions {
        initial_event_seq: projection.current_next_sequence() as i64,
        initial_round_offset: 1,
        initial_tool_round_num: 1,
        ..Default::default()
    };
    let cfg = SessionConfig {
        task_id: identity.task_id.clone(),
        attempt_id: identity.attempt_id.clone(),
        turn_id: identity.turn_id.clone(),
        owner_user_id: identity.owner_user_id,
        primary_model: "gemini-3.5-flash-lite".into(),
        fallback_model: None,
        resumed_accepted_model: None,
        auto_turn_retry_max: 0,
    };
    let provider = TwoRoundNativeProvider {
        calls: AtomicUsize::new(0),
    };
    let cancel = CancelToken::new();
    let pause = |_: f64| {};
    let redactor = ExactValueRedactor::default();
    let outcome = run_with_runtime(
        &cfg,
        vec![Message::text(Role::User, "给个根源修复吧")],
        String::new(),
        &Ports {
            provider: &provider,
            tools: &EchoToolPort,
            store: &shared_store,
            sink: &NullEventSink,
            redactor: &redactor,
            pause: &pause,
        },
        &runtime,
        &cancel,
    );

    assert!(
        outcome.terminal_committed,
        "native failover must commit terminal settlement without database_conflict: {:?}",
        outcome.settlement_error
    );
    assert_eq!(outcome.content, "Native answer after failover.");

    let guard = shared_store.state.lock().unwrap();
    let seqs: Vec<u64> = guard.recorded_events.iter().map(|(s, _, _)| *s).collect();
    let expected_seqs: Vec<u64> = (1..=(seqs.len() as u64)).collect();
    assert_eq!(
        seqs, expected_seqs,
        "sequences must be strictly contiguous 1..=N"
    );
    let revs: Vec<u64> = guard.recorded_events.iter().map(|(_, r, _)| *r).collect();
    let expected_revs: Vec<u64> = (1..=(revs.len() as u64)).collect();
    assert_eq!(
        revs, expected_revs,
        "projection base revisions must stay strictly contiguous"
    );

    let final_proj = guard
        .final_projection
        .as_ref()
        .expect("terminal projection must be recorded");
    assert_eq!(final_proj["model"], "gemini-3.5-flash-lite");
    assert!(
        final_proj.get("providerId").is_none(),
        "stale external providerId must be cleared on native failover: {final_proj}"
    );
    assert_eq!(final_proj["fallbackFrom"], "opencode-go/muse-ember-1.1");
    assert_eq!(final_proj["fallbackModel"], "gemini-3.5-flash-lite");
    assert_eq!(final_proj["fallbackKind"], "rate_limit");
    assert_eq!(
        final_proj["activityTimeline"]["blockId"],
        "activity-timeline"
    );
    assert_eq!(
        final_proj["activityTimeline"]["entries"][0]["status"],
        "switched"
    );
    assert_eq!(final_proj["content"], "Native answer after failover.");
}

#[test]
fn model_fallback_persists_incremental_patch_terminal_projection_and_recovery() {
    let id = StorageIdentity {
        owner_user_id: 1,
        conversation_id: "conv-fb-persist".into(),
        task_id: "conversation-attempt:att-fb-1".into(),
        turn_id: "turn-fb-1".into(),
        attempt_id: "att-fb-1".into(),
    };
    let proj = LiveProjection::new(0, 1, String::new(), String::new(), Vec::new())
        .with_turn_metadata(Some("gpt-6.3-astra".into()), None, None);

    // 1. Round 1 starts and initializes projection.
    let r1 = proj
        .prepare(&id, &json!({"type": "round_start", "roundNum": 1}), None)
        .unwrap();
    assert_eq!(r1.projection["model"], "gpt-6.3-astra");

    // 2. Primary fails quota and falls back to deepseek-v4.1-flash-1214.
    let fb = proj
        .prepare(
            &id,
            &json!({
                "type": "model_fallback",
                "fallbackFrom": "gpt-6.3-astra",
                "fallbackModel": "deepseek-v4.1-flash-1214",
                "fallbackKind": "quota",
                "fallbackReason": "quota: You have no credits remaining.",
                "fromProvider": "sub_credit_codex",
                "toProvider": "opencode_go",
                "emittedAt": 1_798_000_000_000_u64,
            }),
            None,
        )
        .unwrap();
    let ops = fb
        .patch_operations
        .as_ref()
        .expect("model_fallback must emit incremental patch ops");
    assert!(
        ops.iter()
            .any(|op| op["path"] == json!(["fallbackFrom"]) && op["value"] == "gpt-6.3-astra"),
        "missing fallbackFrom op: {ops:?}"
    );
    assert!(
        ops.iter().any(|op| op["path"] == json!(["fallbackModel"])
            && op["value"] == "deepseek-v4.1-flash-1214"),
        "missing fallbackModel op: {ops:?}"
    );
    assert!(
        ops.iter().any(|op| op["path"] == json!(["fallbackReason"])
            && op["value"] == "quota: You have no credits remaining."),
        "missing fallbackReason op: {ops:?}"
    );
    let timeline_op = ops
        .iter()
        .find(|op| op["path"] == json!(["activityTimeline"]))
        .expect("missing activityTimeline op");
    let entry = &timeline_op["value"]["entries"][0];
    assert_eq!(entry["kind"], "model");
    assert_eq!(entry["status"], "switched");
    assert_eq!(entry["severity"], "warning");
    assert_eq!(entry["summaryKey"], "activity.model.switched");
    assert_eq!(entry["summaryArgs"]["from"], "gpt-6.3-astra");
    assert_eq!(entry["summaryArgs"]["to"], "deepseek-v4.1-flash-1214");
    assert_eq!(entry["detail"], "You have no credits remaining.");
    assert_eq!(entry["reasonCode"], "quota");
    assert_eq!(entry["providerId"], "opencode_go");
    assert_eq!(entry["llmRound"], 0);
    assert_eq!(
        fb.event_payload["phase"]["detailKey"],
        "activity.model.switched"
    );
    assert_eq!(
        fb.event_payload["phase"]["model"],
        "deepseek-v4.1-flash-1214"
    );

    // 3. Subsequent streaming delta, round_usage, and terminal done preserve fallback + timeline.
    let _ = proj
        .prepare(
            &id,
            &json!({"type": "delta", "content": "Fallback reply"}),
            None,
        )
        .unwrap();
    let _ = proj
        .prepare(
            &id,
            &json!({
                "type": "round_usage",
                "roundNum": 1,
                "model": "deepseek-v4.1-flash-1214",
                "tag": "FALLBACK",
                "usage": {
                    "prompt_tokens": 100,
                    "completion_tokens": 20,
                    "_dispatch": {
                        "model": "deepseek-v4.1-flash-1214",
                        "provider_id": "opencode_go"
                    }
                }
            }),
            None,
        )
        .unwrap();
    let done = proj
        .prepare(
            &id,
            &json!({"type": "done", "finishReason": "stop"}),
            Some(&json!({"status": "completed"})),
        )
        .unwrap();
    assert_eq!(done.projection["fallbackFrom"], "gpt-6.3-astra");
    assert_eq!(done.projection["fallbackModel"], "deepseek-v4.1-flash-1214");
    assert_eq!(done.projection["fallbackKind"], "quota");
    assert_eq!(
        done.projection["fallbackReason"],
        "quota: You have no credits remaining."
    );
    assert_eq!(
        done.projection["activityTimeline"]["entries"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // 4. Checkpoint recovery restores prior fallback & timeline and coalesces identical re-entry.
    let resumed = LiveProjection::new(5, 1, String::new(), String::new(), Vec::new())
        .with_turn_metadata(Some("gpt-6.3-astra".into()), None, None)
        .with_recovered_fallback_and_activity(
            Some("gpt-6.3-astra".into()),
            Some("deepseek-v4.1-flash-1214".into()),
            Some("quota".into()),
            Some("quota: You have no credits remaining.".into()),
            done.projection.get("activityTimeline").cloned(),
        );
    let id2 = StorageIdentity {
        attempt_id: "att-fb-2".into(),
        task_id: "conversation-attempt:att-fb-2".into(),
        ..id
    };
    let re_fb = resumed
        .prepare(
            &id2,
            &json!({
                "type": "model_fallback",
                "fallbackFrom": "gpt-6.3-astra",
                "fallbackModel": "deepseek-v4.1-flash-1214",
                "fallbackKind": "quota",
                "fallbackReason": "quota: You have no credits remaining.",
                "toProvider": "opencode_go",
            }),
            None,
        )
        .unwrap();
    let entries = re_fb.projection["activityTimeline"]["entries"]
        .as_array()
        .unwrap();
    assert_eq!(
        entries.len(),
        1,
        "identical consecutive switch must coalesce"
    );
    assert_eq!(entries[0]["count"], 2);
}

#[test]
fn terminal_done_error_preserves_hint_explicit_retryable_and_reset_metadata() {
    let proj = LiveProjection::new(0, 1, String::new(), String::new(), Vec::new());
    let id = StorageIdentity {
        owner_user_id: 1,
        conversation_id: "conv-ext-err".into(),
        task_id: "conversation-attempt:att-ext-err".into(),
        turn_id: "turn-ext-err".into(),
        attempt_id: "att-ext-err".into(),
    };
    let done = proj
        .prepare(
            &id,
            &json!({
                "type": "done",
                "finishReason": "error",
                "model": "opencode-go/muse-ember-1.1",
                "error": {
                    "kind": "go_limit_exceeded",
                    "detail": "OpenCode Go 用量已达上限（预计 4 天 16 小时后重置）。",
                    "hint": "请等待对应窗口重置、切换到其他模型，或在 OpenCode Console 开启 Extra Usage。",
                    "retryable": false,
                    "retryAfterSeconds": 404229,
                    "resetsAt": 1798273855
                }
            }),
            Some(&json!({"status": "error"})),
        )
        .unwrap();
    assert_eq!(done.error["kind"], "go_limit_exceeded");
    assert_eq!(done.error["retryable"], false);
    assert_eq!(done.error["retryAfterSeconds"], 404229);
    assert_eq!(done.error["resetsAt"], 1798273855);
    assert!(done.error["hint"].as_str().unwrap().contains("Extra Usage"));
    assert_eq!(done.settlement["error"], done.error);
}

#[test]
fn prepare_staged_shares_untouched_rounds_and_segments_by_arc_and_rolls_back_on_drop() {
    let proj = LiveProjection::new(0, 1, String::new(), String::new(), Vec::new());
    let id = StorageIdentity {
        owner_user_id: 1,
        conversation_id: "conv-cow".into(),
        task_id: "task-cow".into(),
        turn_id: "turn-cow".into(),
        attempt_id: "att-cow".into(),
    };
    let big_payload = "x".repeat(16 * 1024);
    // Seed 64 heavy tool rounds via staged prepare + commit.
    for round in 1..=64_i64 {
        let cid = format!("call-{round}");
        let start_ev = json!({
            "type": "tool_start",
            "roundNum": round,
            "llmRound": round - 1,
            "toolCallId": cid,
            "toolName": "read_file",
            "toolArgs": {"path": format!("file_{round}.rs")},
        });
        let (_, staged) = proj.prepare_staged(&id, &[&start_ev], None).unwrap();
        proj.commit_staged(staged.unwrap(), None);
        let done_ev = json!({
            "type": "tool_complete",
            "roundNum": round,
            "llmRound": round - 1,
            "toolCallId": cid,
            "toolName": "read_file",
            "toolContent": big_payload,
            "status": "done",
        });
        let (_, staged) = proj.prepare_staged(&id, &[&done_ev], None).unwrap();
        proj.commit_staged(staged.unwrap(), None);
    }

    // Capture exact Arc pointer identity for untouched round 0 & segment 0.
    let (round0_before, seg0_before, len_before) = {
        let guard = proj.state.lock().unwrap();
        (
            Arc::as_ptr(&guard.tool_rounds[0].0),
            Arc::as_ptr(&guard.tool_segments[0].0),
            guard.tool_rounds.len(),
        )
    };
    assert_eq!(len_before, 64);

    // Stage a new structural event (round 65) and DROP without committing:
    // state must stay rolled back and untouched round/segment pointers stay identical.
    let aborted_ev = json!({
        "type": "tool_start",
        "roundNum": 65,
        "llmRound": 64,
        "toolCallId": "call-aborted",
        "toolName": "edit_file",
    });
    let (_, aborted_staged) = proj.prepare_staged(&id, &[&aborted_ev], None).unwrap();
    drop(aborted_staged);
    {
        let guard = proj.state.lock().unwrap();
        assert_eq!(guard.tool_rounds.len(), 64);
        assert_eq!(Arc::as_ptr(&guard.tool_rounds[0].0), round0_before);
        assert_eq!(Arc::as_ptr(&guard.tool_segments[0].0), seg0_before);
    }

    // Stage and COMMIT round 65: untouched round 0 & segment 0 MUST STILL keep
    // the exact same Arc allocation (0 deep clones of prior rounds/segments!).
    let live_ev = json!({
        "type": "tool_start",
        "roundNum": 65,
        "llmRound": 64,
        "toolCallId": "call-65",
        "toolName": "edit_file",
    });
    let (_, staged65) = proj.prepare_staged(&id, &[&live_ev], None).unwrap();
    proj.commit_staged(staged65.unwrap(), None);
    {
        let guard = proj.state.lock().unwrap();
        assert_eq!(guard.tool_rounds.len(), 65);
        assert_eq!(Arc::as_ptr(&guard.tool_rounds[0].0), round0_before);
        assert_eq!(Arc::as_ptr(&guard.tool_segments[0].0), seg0_before);
    }
}

#[test]
fn live_projection_preserves_explicit_settlement_cause_folds_resumed_done_usage_and_guards_staged_epoch(
) {
    let id = StorageIdentity {
        owner_user_id: 7,
        conversation_id: "conv-1".into(),
        turn_id: "turn-1".into(),
        attempt_id: "att-2".into(),
        task_id: "conversation-attempt:att-2".into(),
    };

    // 1. Explicit `settlementCause` / `settlementEvidence` (e.g. `lead_hold`)
    //    wins over `user_stopped` inference instead of defaulting to `server_restart`.
    let proj = LiveProjection::new(3, 1, String::new(), String::new(), Vec::new());
    let done_ev = json!({"type": "done", "finishReason": "aborted"});
    let summary = json!({
        "status": "interrupted",
        "settlementCause": "lead_hold",
        "settlementEvidence": "lead_hold",
        "content": "",
    });
    let settlement = proj.prepare(&id, &done_ev, Some(&summary)).unwrap();
    assert_eq!(settlement.status, "interrupted");
    assert_eq!(settlement.settlement["cause"], "lead_hold");
    assert_eq!(settlement.settlement["evidence"], "lead_hold");

    // 2. Resumed attempt with `prior_usage.rounds > 0` still folds terminal
    //    `done.usage` once via `attempt_usage_recorded`.
    let resumed_proj = LiveProjection::new(4, 1, String::new(), String::new(), Vec::new())
        .with_recovery_history(
            TurnUsageTotals {
                rounds: 1,
                input_tokens: 100,
                output_tokens: 20,
                ..Default::default()
            },
            Vec::new(),
        );
    let done_with_usage = json!({
        "type": "done",
        "finishReason": "stop",
        "model": "gpt-4.1",
        "usage": {"prompt_tokens": 50, "completion_tokens": 10},
    });
    let settled = resumed_proj
        .prepare(
            &id,
            &done_with_usage,
            Some(&json!({"status": "done", "content": "ok"})),
        )
        .unwrap();
    assert_eq!(settled.projection["usage"]["inputTokens"], 150);
    assert_eq!(settled.projection["usage"]["outputTokens"], 30);

    // 3. Concurrent `sync_revision` / metadata update during staged prepare
    //    cannot be silently clobbered by `commit_staged`.
    let epoch_proj = LiveProjection::new(10, 1, String::new(), String::new(), Vec::new());
    let ev = json!({"type": "delta", "delta": "hi"});
    let (_, staged) = epoch_proj.prepare_staged(&id, &[&ev], None).unwrap();
    epoch_proj.sync_revision(99);
    epoch_proj.commit_staged(staged.unwrap(), None);
    assert_eq!(
        epoch_proj.current_sequence_and_revision().1,
        99,
        "stale staged commit must not clobber concurrent sync_revision"
    );
}
