use super::*;
use tofu_contracts::compaction_archive::{
    is_synthetic_archive_id, LEDGER_SYNTHETIC_ARCHIVE_PREFIX, LEDGER_SYNTHETIC_RECEIPT_STATUS,
    LEDGER_SYNTHETIC_SNAPSHOT_KIND, LEDGER_SYNTHETIC_ZERO_TOKEN_COUNT_KIND,
};

#[test]
fn ledger_compaction_builders_emit_contract_valid_honest_payloads() {
    let mut emitter = Emitter::new("task-1", "attempt-1");
    let (compaction, compaction_done) = ledger_sync_fallback_compaction_fields(
        "conv-1",
        "attempt-1:1",
        "model-x",
        2,
        1,
        1_700_000_000,
    );
    let compaction = emitter
        .emit("compaction", compaction)
        .expect("contract admits compaction");
    let compaction_done = emitter
        .emit("compaction_done", compaction_done)
        .expect("contract admits compaction_done");
    let archive_id = compaction["archiveId"]
        .as_str()
        .expect("archiveId is a string");
    assert!(archive_id.starts_with(LEDGER_SYNTHETIC_ARCHIVE_PREFIX));
    assert!(is_synthetic_archive_id(archive_id));
    assert_eq!(compaction_done["archiveId"], json!(archive_id));
    assert_eq!(
        compaction["snapshotKind"],
        json!(LEDGER_SYNTHETIC_SNAPSHOT_KIND)
    );
    assert_eq!(
        compaction["tokenCountKind"],
        json!(LEDGER_SYNTHETIC_ZERO_TOKEN_COUNT_KIND)
    );
    assert_eq!(
        compaction_done["tokenCountKind"],
        json!(LEDGER_SYNTHETIC_ZERO_TOKEN_COUNT_KIND)
    );
    assert_ne!(compaction_done["tokenCountKind"], json!("estimated"));
    for key in ["tokensBefore", "tokensAfter", "msgsBefore", "msgsAfter"] {
        assert_eq!(compaction[key], json!(0), "compaction {key} placeholder");
        assert_eq!(
            compaction_done[key],
            json!(0),
            "compaction_done {key} placeholder"
        );
    }
    assert_eq!(compaction_done["reductionPct"], json!(0.0));
    assert_eq!(
        compaction_done["receipt"]["status"],
        json!(LEDGER_SYNTHETIC_RECEIPT_STATUS)
    );
    assert_ne!(compaction_done["receipt"]["status"], json!("completed"));
    assert_eq!(
        compaction_done["receipt"]["tokenCountKind"],
        json!(LEDGER_SYNTHETIC_ZERO_TOKEN_COUNT_KIND)
    );

    let (compaction, compaction_done) = ledger_overflow_compaction_fields(
        "conv-1",
        3,
        "attempt-1",
        "model-x",
        1_000,
        400,
        10,
        4,
        1_700_000_000,
    );
    let compaction = emitter
        .emit("compaction", compaction)
        .expect("contract admits overflow compaction");
    let compaction_done = emitter
        .emit("compaction_done", compaction_done)
        .expect("contract admits overflow compaction_done");
    let archive_id = compaction["archiveId"]
        .as_str()
        .expect("archiveId is a string");
    assert!(archive_id.starts_with(LEDGER_SYNTHETIC_ARCHIVE_PREFIX));
    assert!(is_synthetic_archive_id(archive_id));
    assert_eq!(compaction_done["archiveId"], json!(archive_id));
    assert_eq!(
        compaction["snapshotKind"],
        json!(LEDGER_SYNTHETIC_SNAPSHOT_KIND)
    );
    assert_eq!(compaction["tokenCountKind"], json!("estimated"));
    assert_eq!(compaction["tokensBefore"], json!(1_000));
    assert_eq!(compaction["tokensAfter"], json!(400));
    assert_eq!(compaction["msgsBefore"], json!(10));
    assert_eq!(compaction["msgsAfter"], json!(4));
    assert_eq!(compaction_done["tokensBefore"], json!(1_000));
    assert_eq!(compaction_done["tokensAfter"], json!(400));
    assert_eq!(compaction_done["msgsBefore"], json!(10));
    assert_eq!(compaction_done["msgsAfter"], json!(4));
    assert_eq!(compaction_done["reductionPct"], json!(60.0));
    assert_eq!(compaction_done["receipt"]["status"], json!("completed"));
}

struct BrokenPipeWriter;

impl std::io::Write for BrokenPipeWriter {
    fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
        Err(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "closed stderr pipe",
        ))
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn skipped_event_warning_swallows_broken_pipe() {
    let refused = EventRefused {
        event_type: "not_a_contract_event".into(),
        reason: "probe".into(),
    };
    skipped_event_warning(&mut BrokenPipeWriter, "not_a_contract_event", &refused);
}

struct ProbeSink(Mutex<Vec<Value>>);

impl EventSink for ProbeSink {
    fn publish(&self, event: &Value) {
        self.0.lock().unwrap().push(event.clone());
    }
}

fn emit_refused_event_probe() {
    struct DummyProvider;
    impl ProviderPort for DummyProvider {
        fn stream(
            &self,
            _: &ProviderRequest,
            _: &mut dyn FnMut(StreamItem),
            _: &CancelToken,
        ) -> ProviderOutcome {
            unreachable!()
        }
    }
    struct DummyTools;
    impl ToolPort for DummyTools {
        fn effect_class(&self, _: &str) -> EffectClass {
            EffectClass::ReadOnly
        }
        fn run(&self, _: &ToolCall, _: &CancelToken) -> ToolRun {
            unreachable!()
        }
    }
    struct DummyStore;
    impl DurableStore for DummyStore {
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
        fn settle_terminal(&self, _: &Value, _: &Value) -> Result<(), StoreError> {
            Ok(())
        }
        fn take_steers(&self) -> Result<Vec<Value>, StoreError> {
            Ok(Vec::new())
        }
        fn confirm_steers(&self, _: &[Value]) -> Result<(), StoreError> {
            Ok(())
        }
        fn requeue_steers(&self, _: &[Value]) -> Result<(), StoreError> {
            Ok(())
        }
    }
    let cfg = SessionConfig {
        task_id: "t".into(),
        attempt_id: "a".into(),
        turn_id: "u".into(),
        owner_user_id: 1,
        primary_model: "m".into(),
        fallback_model: None,
        resumed_accepted_model: None,
        auto_turn_retry_max: 0,
    };
    let provider = DummyProvider;
    let tools = DummyTools;
    let store = DummyStore;
    let sink = ProbeSink(Mutex::new(Vec::new()));
    let redactor = super::super::redaction::ExactValueRedactor::new([]);
    let ports = Ports {
        provider: &provider,
        tools: &tools,
        store: &store,
        sink: &sink,
        redactor: &redactor,
        pause: &|_| {},
    };
    let runtime = RuntimeOptions::default();
    let cancel = CancelToken::new();
    let mut state = Loop {
        config: &cfg,
        ports: &ports,
        runtime: &runtime,
        cancel: &cancel,
        emitter: Emitter::new("t", "a"),
        fallback: FallbackState::new("m", ""),
        active_context_budget: runtime.context_budget.clone(),
        ledger: SteerLedger::default(),
        settlement: TurnSettlement::new(),
        pending_events: Vec::new(),
        request_messages: None,
        cached_ledger_watermark: None,
        ledger_last_msg_is_l0: false,
        ledger_unmarked_tail: None,
        local_overflow_override: false,
        flusher_fatal_error: None,
        checkpoint_cache: CheckpointMessageCache::new(),
        history: Vec::new(),
        prior_turn_tool_count: 0,
        prior_turn_tool_call_ids: std::collections::HashSet::new(),
        turn_retries: 0,
        stall_nudges: 0,
        live_text: String::new(),
        live_thinking: String::new(),
        committed_content: String::new(),
        committed_thinking: String::new(),
        stream_deltas_discarded: false,
        skip_next_checkpoint: false,
        last_clean_checkpoint_tool_rounds: None,
        deadline_usage_unconfirmed: false,
        interrupted_usage_unconfirmed: false,
        tool_limit: None,
        admitted_tool_calls: 0,
        next_tool_round_num: 1,
        last_request_round: 1,
        bounded_tool_receipt_error: None,
        tool_settlement_error: None,
        tool_call_meta: HashMap::new(),
        tool_outcome_order: Vec::new(),
        tool_call_fingerprints: Vec::new(),
        consecutive_repetition_aborts: 0,
        consecutive_empty_length_recoveries: 0,
        bg_ledger: crate::engine::tools::command_background_wake::BackgroundReceiptLedger::default(
        ),
        trace: SessionOutcome {
            kind: TerminalKind::Error,
            terminal_committed: false,
            settlement_error: None,
            pending_terminal: None,
            pending_steer_acks: Vec::new(),
            pending_steer_requeues: Vec::new(),
            pending_background_acks: Vec::new(),
            control_errors: Vec::new(),
            finish_reason: None,
            content: String::new(),
            end_turn_reason: None,
            silent: false,
            error_kind: None,
            error_detail: None,
            request_count: 0,
            requests: Vec::new(),
            tools: Vec::new(),
            fallbacks: Vec::new(),
            billing_labels: Vec::new(),
            usage_rounds: Vec::new(),
            usage_totals: TurnUsageTotals::default(),
            events: Vec::new(),
            messages: Vec::new(),
        },
    };
    state.emit("not_a_contract_event", json!({"probe": true}));
    assert!(state.pending_events.is_empty());
    assert!(state.trace.events.is_empty());
}

#[cfg(unix)]
#[test]
fn refused_emit_under_closed_stderr_pipe_does_not_panic() {
    const CHILD_ENV: &str = "TOFU_SESSION_REFUSED_EVENT_EPIPE_CHILD";
    if std::env::var_os(CHILD_ENV).is_some() {
        emit_refused_event_probe();
        return;
    }
    use std::os::fd::FromRawFd;
    use std::process::{Command, Stdio};

    let mut fds = [-1_i32; 2];
    // SAFETY: `pipe` writes two valid owned file descriptors on success.
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    // Closing the read end makes every write to the child's stderr fail with
    // EPIPE (the exact condition that made `eprintln!` panic).
    // SAFETY: `fds[0]` is an owned pipe descriptor closed exactly once here.
    assert_eq!(unsafe { libc::close(fds[0]) }, 0);
    // SAFETY: ownership of the write descriptor transfers to `Stdio`.
    let closed_stderr = unsafe { Stdio::from_raw_fd(fds[1]) };
    let exe = std::env::current_exe().expect("current test binary");
    let child = Command::new(exe)
        .arg("refused_emit_under_closed_stderr_pipe_does_not_panic")
        .arg("--nocapture")
        .env(CHILD_ENV, "1")
        .stdout(Stdio::piped())
        .stderr(closed_stderr)
        .output()
        .expect("run EPIPE child probe");
    let stdout = String::from_utf8_lossy(&child.stdout);
    assert!(
        child.status.success(),
        "refused session emit must not panic on EPIPE: status={:?}, stdout={stdout}",
        child.status
    );
    assert!(
        stdout.contains("1 passed"),
        "child filter must execute exactly the EPIPE probe test: {stdout}"
    );
}
