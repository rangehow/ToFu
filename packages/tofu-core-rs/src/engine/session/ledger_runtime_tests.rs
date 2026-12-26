use super::*;
use crate::engine::seal_codec::{EXPECTED_EPISODE_SCHEMA, EXPECTED_ERA_SCHEMA};
use std::io::{BufRead, BufReader};
use std::sync::atomic::AtomicU64;
use std::sync::{mpsc, Condvar};
use std::thread;

static LR_TEST_SEQ: AtomicU64 = AtomicU64::new(1);
const LR_SECRET: &[u8] = b"ledger-runtime-unit-secret-0123456789";

struct LedgerDb {
    root: PathBuf,
    workspace: PathBuf,
    lease: Option<std::io::PipeWriter>,
    worker: Option<JoinHandle<()>>,
    port: u16,
    owner_id: u64,
}

impl LedgerDb {
    fn start(label: &str, owner_id: u64) -> Self {
        use tofu_db::daemon::{serve_supervised, DaemonConfig};
        use tofu_db::engine::Engine;

        let seq = LR_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "tofu-ledger-rt-{label}-{}-{seq}",
            std::process::id()
        ));
        let db_dir = root.join("db");
        let workspace = root.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        drop(Engine::initialize(&db_dir).unwrap());
        let config =
            DaemonConfig::new(&db_dir, owner_id, Some(1), &mut LR_SECRET.to_vec()).unwrap();
        let (reader, lease) = std::io::pipe().unwrap();
        let (ready, mut writer) = std::io::pipe().unwrap();
        let worker = thread::spawn(move || {
            serve_supervised(config, reader, &mut writer).unwrap();
        });
        let mut line = String::new();
        BufReader::new(ready).read_line(&mut line).unwrap();
        let readiness: Value = serde_json::from_str(&line).unwrap();
        Self {
            root,
            workspace,
            lease: Some(lease),
            worker: Some(worker),
            port: readiness["port"].as_u64().unwrap() as u16,
            owner_id,
        }
    }

    fn client(&self) -> Arc<StorageV2Client> {
        use tofu_storage_client::{ClientConfig, KnownCredentialRedactor};
        let client = Arc::new(
            StorageV2Client::new(ClientConfig::new(
                "127.0.0.1",
                self.port,
                LR_SECRET,
                self.owner_id,
                Some(1),
            ))
            .unwrap(),
        );
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
        client
    }
}

impl Drop for LedgerDb {
    fn drop(&mut self) {
        self.lease.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
fn ledger_storage_config_selects_policy_and_enforces_price_cliff_and_coordinator_caps() {
    // Explicit valid preset wins over role/flags; invalid explicit preset falls through.
    let explicit = LedgerStorageConfig::select(
        Some(200_000),
        8_000,
        4_000,
        Some("ordinary_chat"),
        Some("l1"),
        0,
        true,
        true,
    );
    assert_eq!(explicit.policy, "ordinary_chat");
    assert!(explicit.b_hist_tokens <= DISPATCH_COORDINATOR_HISTORY_CAP_TOKENS as u32);

    // Flat-priced 1M model enjoys the full 1M window (not locked at 272K).
    let flat_long_ctx = LedgerStorageConfig::select_for_model(
        Some(1_000_000),
        16_000,
        4_000,
        Some("unknown_preset"),
        None,
        0,
        false,
        true,
        Some("deepseek-v4.1-flash"),
        None,
    );
    assert_eq!(flat_long_ctx.policy, "coding_react");
    assert!(
        u64::from(flat_long_ctx.b_hist_tokens) > 700_000,
        "flat-priced 1M model must not be locked at 272K: {flat_long_ctx:?}"
    );

    // Tiered 1M model (`gpt-6.1-terra` / `gpt-6.3-astra`, 272K input-tier
    // cliff) stays guarded below 272K WITHOUT double-subtracting a 128K
    // output reservation from the 272K input cliff (output fits inside the
    // remaining 778K of the 1,050K physical window).
    let tiered_long_ctx = LedgerStorageConfig::select_for_model(
        Some(1_050_000),
        128_000,
        10_000,
        Some("unknown_preset"),
        None,
        0,
        false,
        true,
        Some("gpt-6.3-astra"),
        None,
    );
    assert_eq!(tiered_long_ctx.policy, "coding_react");
    assert!(
        u64::from(tiered_long_ctx.b_hist_tokens) < LONG_CONTEXT_PRICE_CLIFF_TOKENS,
        "tiered 1M window must stay below 272K cliff: {tiered_long_ctx:?}"
    );
    assert!(
        u64::from(tiered_long_ctx.b_hist_tokens) >= 250_000,
        "tiered 1M model with 128K max_output must not subtract output from 272K input cliff: {tiered_long_ctx:?}"
    );

    // Dispatch coordinators clamp at 180K and pick `autopilot_workflow`.
    let coord = LedgerStorageConfig::select(
        Some(1_000_000),
        4_000,
        2_000,
        None,
        Some("project_coordinator_l1"),
        0,
        false,
        true,
    );
    assert_eq!(coord.policy, "autopilot_workflow");
    assert_eq!(
        coord.b_hist_tokens,
        DISPATCH_COORDINATOR_HISTORY_CAP_TOKENS as u32
    );

    // Subframe or L2 worker selects `subagent_swarm`.
    let sub = LedgerStorageConfig::select(None, 4_000, 0, None, None, 2, false, true);
    assert_eq!(sub.policy, "subagent_swarm");
    assert_eq!(
        sub.b_hist_tokens,
        LedgerStorageConfig::default().b_hist_tokens
    );

    // Tiny window floors at 4096; no tools + no autopilot selects `ordinary_chat`.
    let tiny = LedgerStorageConfig::select(Some(2_000), 1_000, 1_000, None, None, 0, false, false);
    assert_eq!(tiny.policy, "ordinary_chat");
    assert_eq!(tiny.b_hist_tokens, 4_096);
}

#[test]
fn provider_compaction_summarizer_validates_seals_meters_usage_and_rejects_failures() {
    struct FixedProvider {
        outcome: Mutex<Option<ProviderOutcome>>,
        stream_text: String,
    }
    impl ProviderPort for FixedProvider {
        fn stream(
            &self,
            _request: &ProviderRequest,
            on_item: &mut dyn FnMut(StreamItem),
            _cancel: &CancelToken,
        ) -> ProviderOutcome {
            if !self.stream_text.is_empty() {
                on_item(StreamItem::Text(self.stream_text.clone()));
            }
            self.outcome.lock().unwrap().take().unwrap()
        }
    }

    let ep_json = json!({
        "schema_version": EXPECTED_EPISODE_SCHEMA,
        "covered_seq_start": 1,
        "covered_seq_end": 4,
        "objective_narrative": "Implemented ledger runtime tests [seq=2].",
        "pinned_decisions": ["Use deterministic seals [seq=3]"],
        "rejected_alternatives": [],
        "touched_files_and_symbols": ["src/engine/ledger_runtime.rs"],
        "unresolved_threads": [],
        "anchor_terms": ["ledger_runtime"]
    })
    .to_string();
    let observed_usage = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
    let hook_log = Arc::clone(&observed_usage);
    let provider = Arc::new(FixedProvider {
        outcome: Mutex::new(Some(ProviderOutcome::Completed {
            text: String::new(),
            tool_calls: Vec::new(),
            finish_reason: "stop".into(),
            usage: json!({"prompt_tokens": 100, "completion_tokens": 50}),
            reasoning_blocks: Vec::new(),
        })),
        stream_text: ep_json,
    });
    let summarizer = ProviderCompactionSummarizer::new(provider, "fast-summarizer")
        .with_usage_hook(Arc::new(move |model, usage| {
            hook_log
                .lock()
                .unwrap()
                .push((model.to_owned(), usage.clone()));
        }));
    let sealed = summarizer
        .summarize_episode("summarize slice", (1, 4))
        .expect("valid streamed episode JSON must succeed");
    assert_eq!(sealed["schema_version"], EXPECTED_EPISODE_SCHEMA);
    assert_eq!(sealed["covered_seq_start"], 1);
    assert_eq!(sealed["covered_seq_end"], 4);
    assert_eq!(observed_usage.lock().unwrap().len(), 1);
    assert_eq!(observed_usage.lock().unwrap()[0].0, "fast-summarizer");

    // Era rollup validation succeeds on matching range.
    let era_json = json!({
        "schema_version": EXPECTED_ERA_SCHEMA,
        "covered_episode_start": 1,
        "covered_episode_end": 16,
        "macro_summary": "Completed 16 episodes [ep=1..16].",
        "global_milestones": ["Milestone 1 [ep=1]"],
        "anchor_terms": ["milestone"]
    })
    .to_string();
    let era_provider = Arc::new(FixedProvider {
        outcome: Mutex::new(Some(ProviderOutcome::Completed {
            text: era_json,
            tool_calls: Vec::new(),
            finish_reason: "stop".into(),
            usage: json!({}),
            reasoning_blocks: Vec::new(),
        })),
        stream_text: String::new(),
    });
    let era_sum = ProviderCompactionSummarizer::new(era_provider, "fast-summarizer");
    let era_val = era_sum.summarize_era("era prompt", (1, 16)).unwrap();
    assert_eq!(era_val["covered_episode_end"], 16);

    // Non-Completed outcome returns None cleanly.
    let failing_provider = Arc::new(FixedProvider {
        outcome: Mutex::new(Some(ProviderOutcome::HttpError {
            status: 503,
            detail: "busy".into(),
            partial_text: String::new(),
        })),
        stream_text: String::new(),
    });
    assert_eq!(
        ProviderCompactionSummarizer::new(failing_provider, "m").summarize_episode("p", (1, 2)),
        None
    );
}

#[test]
fn resident_compaction_worker_enforces_single_flight_truncation_chaining_fallback_and_stale_cas() {
    struct ScriptedCompactionStorage {
        gate: Mutex<bool>,
        gate_cv: Condvar,
        entered_tx: Mutex<Option<mpsc::Sender<()>>>,
        done_tx: mpsc::Sender<String>,
        episode_calls: Mutex<Vec<(String, Map<String, Value>)>>,
        era_calls: Mutex<Vec<(String, Map<String, Value>)>>,
        fail_mode: Mutex<Option<StorageError>>,
    }

    impl CompactionStorage for ScriptedCompactionStorage {
        fn load_slice(&self, payload: &Map<String, Value>) -> Result<Value, StorageError> {
            if let Some(tx) = self.entered_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            let mut open = self.gate.lock().unwrap();
            while !*open {
                open = self.gate_cv.wait(open).unwrap();
            }
            drop(open);

            if payload.get("kind").and_then(Value::as_str) == Some("era_episodes") {
                return Ok(json!({
                    "episodes": [{
                        "episode_id": 1,
                        "covered_seq_range": [1, 4],
                        "objective_narrative": "Episode 1 narrative",
                        "pinned_decisions": ["Keep CAS"],
                        "touched_files_and_symbols": ["src/a.rs"],
                        "unresolved_threads": [],
                        "anchor_terms": ["cas"]
                    }]
                }));
            }
            let start = payload["seq_start"].as_u64().unwrap();
            // Simulate 512 KiB truncation on the first slice `[1..=10]` -> actual_seq_end = 4.
            let actual_end = if start == 1 {
                4
            } else {
                payload["seq_end"].as_u64().unwrap()
            };
            Ok(json!({
                "truncated": start == 1,
                "actual_seq_end": actual_end,
                "items": [{
                    "seq_no": start,
                    "role_tag": "user",
                    "l1_stub_text": "span content"
                }]
            }))
        }

        fn seal_episode(
            &self,
            payload: &Map<String, Value>,
            command_id: &str,
        ) -> Result<Value, StorageError> {
            if let Some(err) = self.fail_mode.lock().unwrap().take() {
                let _ = self.done_tx.send(format!("err:{}", err.code));
                return Err(err);
            }
            self.episode_calls
                .lock()
                .unwrap()
                .push((command_id.to_owned(), payload.clone()));
            let end = payload["covered_seq_range"][1].as_u64().unwrap();
            let _ = self.done_tx.send(format!("ep:{end}"));
            if end == 4 {
                // Chain BOTH a follow-up episode slice and an era rollup ticket!
                Ok(json!({
                    "episode_id": 1,
                    "soft_seal_ticket": {"seal_seq_range": [5, 8], "expected_prev_sealed_seq": 4},
                    "era_rollup_ticket": {"episode_range": [1, 1], "expected_prev_era_covered_ep": 0}
                }))
            } else {
                Ok(json!({"episode_id": 2}))
            }
        }

        fn seal_era(
            &self,
            payload: &Map<String, Value>,
            command_id: &str,
        ) -> Result<Value, StorageError> {
            self.era_calls
                .lock()
                .unwrap()
                .push((command_id.to_owned(), payload.clone()));
            let _ = self.done_tx.send("era:1".into());
            Ok(json!({"era_id": 1}))
        }
    }

    let (entered_tx, entered_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();
    let storage = Arc::new(ScriptedCompactionStorage {
        gate: Mutex::new(false),
        gate_cv: Condvar::new(),
        entered_tx: Mutex::new(Some(entered_tx)),
        done_tx,
        episode_calls: Mutex::new(Vec::new()),
        era_calls: Mutex::new(Vec::new()),
        fail_mode: Mutex::new(None),
    });

    let (event_tx, event_rx) = mpsc::channel();
    let event_hook: CompactionEventHook = Arc::new(move |kind, _| {
        let _ = event_tx.send(kind.to_owned());
    });

    let pool =
        ResidentCompactionWorker::new_shared(Arc::clone(&storage) as Arc<dyn CompactionStorage>);
    let ws = std::env::temp_dir().join(format!(
        "tofu-lr-mem-{}-{}",
        std::process::id(),
        LR_TEST_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&ws).unwrap();
    let handle = pool
        .scoped_handle(
            Arc::new(NoModelSummarizer),
            Some(event_hook),
            LedgerStorageConfig::default(),
        )
        .with_project_memory(ws.clone());

    let frame = LedgerFrame {
        owner_user_id: 7,
        conversation_id: "conv-comp-1".into(),
        frame_id: 0,
    };
    let ticket = json!({"seal_seq_range": [1, 10], "expected_prev_sealed_seq": 0});
    assert!(handle.enqueue_soft_episode(&frame, &ticket));
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("worker must enter load_slice");

    // Single-flight rejects duplicate episode ticket for the same frame while in flight.
    assert!(
        !handle.enqueue_soft_episode(&frame, &ticket),
        "duplicate in-flight episode ticket must be dropped"
    );

    // Release gate -> seals truncated `[1, 4]` with deterministic fallback,
    // then automatically chains follow-up episode `[5, 8]` AND era `[1, 1]`!
    {
        let mut open = storage.gate.lock().unwrap();
        *open = true;
        storage.gate_cv.notify_all();
    }
    let mut completions = Vec::new();
    for _ in 0..3 {
        completions.push(
            done_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("expected 3 chained seal completions"),
        );
    }
    completions.sort();
    assert_eq!(completions, vec!["ep:4", "ep:8", "era:1"]);

    let ep_calls = storage.episode_calls.lock().unwrap();
    assert_eq!(ep_calls.len(), 2);
    assert_eq!(ep_calls[0].1["covered_seq_range"], json!([1, 4]));
    assert_eq!(ep_calls[0].1["fallback_deterministic"], json!(true));
    assert_eq!(ep_calls[1].1["covered_seq_range"], json!([5, 8]));
    drop(ep_calls);

    let era_calls = storage.era_calls.lock().unwrap();
    assert_eq!(era_calls.len(), 1);
    assert_eq!(era_calls[0].1["covered_episode_range"], json!([1, 1]));
    assert_eq!(era_calls[0].1["fallback_deterministic"], json!(true));
    drop(era_calls);

    // The storage completion precedes the event hook. Observe the hook
    // itself before asserting delivery of all three pairs.
    let mut events: Vec<_> = (0..6)
        .map(|_| event_rx.recv_timeout(Duration::from_secs(5)).unwrap())
        .collect();
    events.sort();
    assert_eq!(
        events,
        [
            "compaction",
            "compaction",
            "compaction",
            "compaction_done",
            "compaction_done",
            "compaction_done"
        ]
    );
    assert!(event_rx.try_recv().is_err());
    assert_eq!(pool.last_error(), None);

    // StaleCasRejected is dropped cleanly without populating `last_error`.
    *storage.fail_mode.lock().unwrap() = Some(StorageError::new(
        "database_conflict",
        "StaleCasRejected: watermark already advanced",
    ));
    assert!(handle.enqueue_soft_episode(
        &frame,
        &json!({"seal_seq_range": [9, 12], "expected_prev_sealed_seq": 8})
    ));
    assert_eq!(
        done_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        "err:database_conflict"
    );
    // Wait until worker finishes error handling by testing a real error right after.
    let pool_owned = ResidentCompactionWorker::new(
        Arc::clone(&storage) as Arc<dyn CompactionStorage>,
        Arc::new(NoModelSummarizer),
        None,
        LedgerStorageConfig::default(),
    );
    *storage.fail_mode.lock().unwrap() = Some(StorageError::retryable(
        "database_unavailable",
        "storage down",
        50,
    ));
    assert!(pool_owned.enqueue_soft_episode(
        &frame,
        &json!({"seal_seq_range": [13, 16], "expected_prev_sealed_seq": 12})
    ));
    assert_eq!(
        done_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        "err:database_unavailable"
    );
    pool_owned.shutdown();
    assert_eq!(
        pool_owned.last_error().as_deref(),
        Some("database_unavailable: storage down")
    );
    assert!(
        !pool_owned.enqueue_soft_episode(&frame, &ticket),
        "shutdown pool must refuse further enqueues"
    );
    assert_eq!(
        pool.last_error(),
        None,
        "StaleCasRejected must never record a failure in last_error"
    );

    let _ = std::fs::remove_dir_all(&ws);
}

#[test]
fn storage_ledger_port_and_project_memory_sync_roundtrip_and_degrade_on_unavailable_storage() {
    let db = LedgerDb::start("roundtrip", 7);
    let client = db.client();
    let conv_id = "conv-ledger-rt-1";
    client
        .command(
            "conversation.create",
            json!({
                "conv_id": conv_id,
                "user_id": 7,
                "title": "ledger rt",
                "created_at": 1_700_000_000_000u64,
                "settings": {},
            })
            .as_object(),
            Some("create-ledger-rt-1"),
            None,
        )
        .unwrap();

    let port = StorageLedgerPort::new(Arc::clone(&client), LedgerStorageConfig::default());
    let frame = LedgerFrame {
        owner_user_id: 7,
        conversation_id: conv_id.into(),
        frame_id: 0,
    };
    let spans = vec![
        json!({"role": "user", "content_text": "Explain the storage contract."}),
        json!({"role": "assistant", "content_text": "Every write carries an idempotent command_id.", "reasoning_blocks": [], "tool_calls": []}),
    ];
    // Deterministic command_id: appending the same group twice replays cleanly.
    let t1 = port.append_round_group(&frame, "grp-1", &spans).unwrap();
    let t2 = port.append_round_group(&frame, "grp-1", &spans).unwrap();
    assert_eq!(t1.sync_fallback_episodes, t2.sync_fallback_episodes);

    let compiled = port
        .compile_round_context(&frame, "You are a helpful Rust assistant.")
        .unwrap();
    assert!(
        !compiled.is_empty(),
        "compiled context must include appended spans"
    );
    let combined = Value::Array(compiled).to_string();
    assert!(
        combined.contains("Explain the storage contract."),
        "{combined}"
    );

    // Cold resume settle & emergency compact both succeed cleanly.
    port.settle_cold_resume(&frame, "resume-1").unwrap();
    let compacted = port
        .emergency_compact_context(&frame, "System", "emerg-1")
        .unwrap()
        .expect("compacted view must remain non-empty");
    assert!(!compacted.is_empty());

    // Seed a standing rule in `.tofu/memory/RULES.md`, then verify
    // `sync_project_memory_from_ledger` seeds it into the live ledger RuleBoard!
    let mem_store = ProjectMemoryStore::new(&db.workspace);
    mem_store
        .mutate_rule(
            "no_wall_clock_sleeps",
            Some("Never sleep in tests"),
            ActorClass::Owner,
            Some(conv_id),
        )
        .unwrap();
    let report = sync_project_memory_from_ledger(&client, 7, conv_id, 0, &db.workspace).unwrap();
    assert_eq!(report.created_ids.len(), 0);

    // Verify rule landed in TofuDB ledger RuleBoard.
    let snap = client
        .query(
            "turn.compaction.load_slice",
            json!({
                "owner_user_id": 7,
                "conversation_id": conv_id,
                "frame_id": 0,
                "kind": "archive_snapshot",
                "after_episode_id": 0,
                "after_era_id": 0,
            })
            .as_object(),
            None,
            None,
        )
        .unwrap();
    assert_eq!(
        snap["rule_board"]["no_wall_clock_sleeps"],
        json!("Never sleep in tests")
    );

    // `bootstrap_online_coordinator_memory` runs safely and deduplicates repeat calls.
    bootstrap_online_coordinator_memory(&client, 7, conv_id, 0, &db.workspace);
    bootstrap_online_coordinator_memory(&client, 7, conv_id, 0, &db.workspace);
    bootstrap_online_coordinator_memory(&client, 7, "", 0, &db.workspace);

    // Unavailable storage propagates typed `StoreError` on `StorageLedgerPort`
    // and degrades gracefully (`Ok(default)`) in `sync_project_memory_from_ledger`.
    let offline = tokio::net::TcpSocket::new_v4().unwrap();
    offline.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let dead_client = Arc::new(
        StorageV2Client::new(tofu_storage_client::ClientConfig::new(
            "127.0.0.1",
            offline.local_addr().unwrap().port(),
            LR_SECRET,
            7,
            Some(1),
        ))
        .unwrap(),
    );
    let dead_port =
        StorageLedgerPort::new(Arc::clone(&dead_client), LedgerStorageConfig::default());
    let err = dead_port.compile_round_context(&frame, "sys").unwrap_err();
    assert!(
        err.code == "database_unavailable" || err.transient,
        "expected unavailable/transient StoreError, got: {err:?}"
    );
    let degraded = sync_project_memory_from_ledger(&dead_client, 7, conv_id, 0, &db.workspace)
        .expect("sync_project_memory_from_ledger must degrade gracefully when storage is down");
    assert!(degraded.created_ids.is_empty());
}

#[test]
fn compaction_worker_and_provider_summarizer_cancel_promptly_on_shutdown() {
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;

    struct BlockingStorage {
        seal_calls: AtomicUsize,
    }
    impl CompactionStorage for BlockingStorage {
        fn load_slice(&self, _payload: &Map<String, Value>) -> Result<Value, StorageError> {
            Ok(json!({
                "truncated": false,
                "actual_seq_end": 2,
                "items": [
                    {"seq_no": 1, "role_tag": "user", "l1_stub_text": "hello"},
                    {"seq_no": 2, "role_tag": "assistant", "l1_stub_text": "world"},
                ],
            }))
        }
        fn seal_episode(
            &self,
            _payload: &Map<String, Value>,
            _command_id: &str,
        ) -> Result<Value, StorageError> {
            self.seal_calls.fetch_add(1, Ordering::SeqCst);
            Ok(json!({"episode_id": 1}))
        }
        fn seal_era(
            &self,
            _payload: &Map<String, Value>,
            _command_id: &str,
        ) -> Result<Value, StorageError> {
            Ok(json!({"era_id": 1}))
        }
    }

    struct BlockingProvider {
        started_tx: Mutex<Option<mpsc::Sender<()>>>,
        saw_cancel: AtomicBool,
    }
    impl ProviderPort for BlockingProvider {
        fn stream(
            &self,
            _request: &ProviderRequest,
            _on_item: &mut dyn FnMut(StreamItem),
            cancel: &CancelToken,
        ) -> ProviderOutcome {
            if let Some(tx) = self.started_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            let (tx, rx) = mpsc::channel();
            let _guard = cancel.on_cancel(move || {
                let _ = tx.send(());
            });
            let cancelled = rx.recv_timeout(Duration::from_secs(10)).is_ok();
            self.saw_cancel.store(cancelled, Ordering::SeqCst);
            ProviderOutcome::Cancelled {
                partial_text: String::new(),
            }
        }
    }

    let shutdown_cancel = CancelToken::new();
    let storage = Arc::new(BlockingStorage {
        seal_calls: AtomicUsize::new(0),
    });
    let (started_tx, started_rx) = mpsc::channel();
    let provider = Arc::new(BlockingProvider {
        started_tx: Mutex::new(Some(started_tx)),
        saw_cancel: AtomicBool::new(false),
    });
    let summarizer = Arc::new(
        ProviderCompactionSummarizer::new(provider.clone(), "cheap-model")
            .with_cancel(shutdown_cancel.clone()),
    );
    let worker = Arc::new(ResidentCompactionWorker::new_with_cancel(
        storage.clone(),
        summarizer,
        None,
        LedgerStorageConfig::default(),
        shutdown_cancel.clone(),
    ));
    let frame = LedgerFrame {
        owner_user_id: 1,
        conversation_id: "conv-compact".into(),
        frame_id: 1,
    };
    assert!(worker.enqueue_soft_episode(
        &frame,
        &json!({"seal_seq_range": [1, 2], "expected_prev_sealed_seq": 0}),
    ));
    started_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("compaction summarizer should begin streaming");

    let started = std::time::Instant::now();
    worker.shutdown();
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "shutdown must cancel in-flight compaction summarizer promptly: {:?}",
        started.elapsed()
    );
    assert!(shutdown_cancel.is_cancelled());
    assert!(provider.saw_cancel.load(Ordering::SeqCst));
    assert_eq!(
        storage.seal_calls.load(Ordering::SeqCst),
        0,
        "cancelled compaction job must not write fallback seal during shutdown"
    );
    assert!(!worker.enqueue_soft_episode(
        &frame,
        &json!({"seal_seq_range": [3, 4], "expected_prev_sealed_seq": 2}),
    ));
}

#[test]
fn ledger_command_ids_preserve_short_and_bound_overflow_or_control() {
    let limit = tofu_db::receipt::MAX_RECEIPT_COMMAND_ID_BYTES;
    let frame = LedgerFrame {
        owner_user_id: 7,
        conversation_id: "conv-1".into(),
        frame_id: 2,
    };
    let mut era_seal = Map::new();
    era_seal.insert("expected_prev_era_covered_ep".to_owned(), json!(0));
    era_seal.insert("covered_episode_range".to_owned(), json!([1, 16]));
    era_seal.insert("fallback_deterministic".to_owned(), json!(true));
    let era_id = ledger_seal_era_command_id(&frame, (1, 16), &era_seal);
    assert!(era_id.starts_with("ledger-seal-era:7:conv-1:2:1:16:"));
    assert_eq!(era_id.len(), "ledger-seal-era:7:conv-1:2:1:16:".len() + 64);
    assert_eq!(
        era_id,
        ledger_seal_era_command_id(&frame, (1, 16), &era_seal.clone()),
        "identical era payloads must replay the same command id"
    );
    let mut changed_era_seal = era_seal.clone();
    changed_era_seal.insert("created_at_ms".to_owned(), json!(99));
    assert_ne!(
        era_id,
        ledger_seal_era_command_id(&frame, (1, 16), &changed_era_seal),
        "changed era payloads must not reuse the receipt"
    );
    assert_eq!(
        ledger_settle_command_id(&frame, ""),
        "ledger-settle:7:conv-1:2:default"
    );
    assert_eq!(
        ledger_settle_command_id(&frame, "tok"),
        "ledger-settle:7:conv-1:2:tok"
    );
    assert_eq!(
        ledger_fold_command_id(&frame, 3, "ft"),
        "ledger-fold:7:conv-1:2:3:ft"
    );
    let mut ep_seal = Map::new();
    ep_seal.insert("covered_seq_range".to_owned(), json!([1, 5]));
    ep_seal.insert("created_at_ms".to_owned(), json!(1000));
    let ep_cmd = ledger_seal_episode_command_id(&frame, (1, 5), &ep_seal);
    assert!(ep_cmd.starts_with("ledger-seal-episode:7:conv-1:2:1:5:"));
    assert_eq!(
        ep_cmd,
        ledger_seal_episode_command_id(&frame, (1, 5), &ep_seal)
    );
    let mut ep_seal_changed = ep_seal.clone();
    ep_seal_changed.insert("created_at_ms".to_owned(), json!(2000));
    assert_ne!(
        ep_cmd,
        ledger_seal_episode_command_id(&frame, (1, 5), &ep_seal_changed)
    );

    let long_conv = "c".repeat(220);
    let utf8_conv = "测".repeat(80);
    for bad in [
        long_conv.as_str(),
        utf8_conv.as_str(),
        "conv\r1",
        "conv\n1",
        "conv\x001",
        "conv\x7f1",
    ] {
        let f1 = LedgerFrame {
            owner_user_id: 7,
            conversation_id: bad.into(),
            frame_id: 2,
        };
        let f2 = LedgerFrame {
            owner_user_id: 8,
            conversation_id: bad.into(),
            frame_id: 2,
        };
        for (a, b, other_owner) in [
            (
                ledger_settle_command_id(&f1, "tok"),
                ledger_settle_command_id(&f1, "tok"),
                ledger_settle_command_id(&f2, "tok"),
            ),
            (
                ledger_fold_command_id(&f1, 3, "ft"),
                ledger_fold_command_id(&f1, 3, "ft"),
                ledger_fold_command_id(&f2, 3, "ft"),
            ),
            (
                ledger_seal_episode_command_id(&f1, (1, 5), &ep_seal),
                ledger_seal_episode_command_id(&f1, (1, 5), &ep_seal),
                ledger_seal_episode_command_id(&f2, (1, 5), &ep_seal),
            ),
            (
                ledger_seal_era_command_id(&f1, (1, 16), &era_seal),
                ledger_seal_era_command_id(&f1, (1, 16), &era_seal),
                ledger_seal_era_command_id(&f2, (1, 16), &era_seal),
            ),
        ] {
            assert_eq!(a, b, "{bad:?}");
            assert_ne!(a, other_owner, "{bad:?}");
            assert!(a.len() <= limit, "{bad:?}: {a}");
            assert!(
                !a.bytes().any(|byte| byte.is_ascii_control()),
                "{bad:?}: {a:?}"
            );
            assert!(tofu_db::receipt::command_receipt_key(&a).is_ok());
        }
        // Control/long token on clean conversation also hashes cleanly.
        let settle_tok = ledger_settle_command_id(&frame, bad);
        assert!(settle_tok.len() <= limit);
        assert!(!settle_tok.bytes().any(|byte| byte.is_ascii_control()));
        let fold_tok = ledger_fold_command_id(&frame, 3, bad);
        assert!(fold_tok.len() <= limit);
        assert!(!fold_tok.bytes().any(|byte| byte.is_ascii_control()));
    }

    // Distinct kinds and ranges cannot collide on fallback.
    let long_frame = LedgerFrame {
        owner_user_id: u64::MAX,
        conversation_id: "c".repeat(220),
        frame_id: 2,
    };
    assert_ne!(
        ledger_seal_episode_command_id(&long_frame, (1, 5), &ep_seal),
        ledger_seal_era_command_id(&long_frame, (1, 5), &era_seal)
    );
    assert_ne!(
        ledger_seal_episode_command_id(&long_frame, (1, 5), &ep_seal),
        ledger_seal_episode_command_id(&long_frame, (1, 6), &ep_seal)
    );
    assert_ne!(
        ledger_settle_command_id(&long_frame, "a"),
        ledger_settle_command_id(&long_frame, "b")
    );
    assert_ne!(
        ledger_fold_command_id(&long_frame, 3, "a"),
        ledger_fold_command_id(&long_frame, 4, "a")
    );
    // Delimiter-shifted oversized scopes stay distinct via JSON-array hashing.
    let pad = "c".repeat(220);
    let shift_a = LedgerFrame {
        owner_user_id: 7,
        conversation_id: format!("{pad}:x"),
        frame_id: 1,
    };
    let shift_b = LedgerFrame {
        owner_user_id: 7,
        conversation_id: pad,
        frame_id: 1,
    };
    assert_ne!(
        ledger_settle_command_id(&shift_a, "y"),
        ledger_settle_command_id(&shift_b, "x:y")
    );
}

#[test]
fn ledger_seal_era_command_id_changes_with_era_payload() {
    use std::sync::atomic::AtomicUsize;

    struct RecordingEraStorage {
        calls: Mutex<Vec<(String, Map<String, Value>)>>,
    }
    impl CompactionStorage for RecordingEraStorage {
        fn load_slice(&self, payload: &Map<String, Value>) -> Result<Value, StorageError> {
            assert_eq!(
                payload.get("kind").and_then(Value::as_str),
                Some("era_episodes")
            );
            Ok(json!({
                "episodes": [{
                    "episode_id": 1,
                    "covered_seq_range": [1, 4],
                    "objective_narrative": "Episode narrative",
                    "pinned_decisions": ["Keep CAS"],
                    "touched_files_and_symbols": ["src/a.rs"],
                    "unresolved_threads": [],
                    "anchor_terms": ["cas"]
                }]
            }))
        }
        fn seal_episode(
            &self,
            _payload: &Map<String, Value>,
            _command_id: &str,
        ) -> Result<Value, StorageError> {
            unreachable!("era job must not call seal_episode")
        }
        fn seal_era(
            &self,
            payload: &Map<String, Value>,
            command_id: &str,
        ) -> Result<Value, StorageError> {
            let mut calls = self.calls.lock().unwrap();
            let era_id = calls.len() + 1;
            calls.push((command_id.to_owned(), payload.clone()));
            Ok(json!({"era_id": era_id}))
        }
    }

    struct VaryingEraSummarizer {
        next: AtomicUsize,
    }
    impl CompactionSummarizer for VaryingEraSummarizer {
        fn summarize_episode(&self, _prompt: &str, _covered: (u64, u64)) -> Option<Value> {
            None
        }
        fn summarize_era(&self, _prompt: &str, covered: (u64, u64)) -> Option<Value> {
            let attempt = self.next.fetch_add(1, Ordering::SeqCst);
            Some(json!({
                "schema_version": EXPECTED_ERA_SCHEMA,
                "covered_episode_start": covered.0,
                "covered_episode_end": covered.1,
                "macro_summary": format!("Era summary attempt {attempt}"),
                "global_milestones": [],
                "anchor_terms": ["era"]
            }))
        }
    }

    let storage = RecordingEraStorage {
        calls: Mutex::new(Vec::new()),
    };
    let summarizer: Arc<dyn CompactionSummarizer> = Arc::new(VaryingEraSummarizer {
        next: AtomicUsize::new(0),
    });
    let frame = LedgerFrame {
        owner_user_id: 7,
        conversation_id: "conv-era".into(),
        frame_id: 0,
    };
    let job = CompactionJob {
        frame,
        ticket: json!({
            "episode_range": [1, 1],
            "expected_prev_era_covered_ep": 0,
        }),
        is_era: true,
        config: LedgerStorageConfig::default(),
        summarizer: Arc::clone(&summarizer),
        events: None,
        project_memory: None,
    };
    let closed = AtomicBool::new(false);
    let cancel = CancelToken::new();
    run_era_job(&storage, summarizer.as_ref(), None, &job, &closed, &cancel).unwrap();
    run_era_job(&storage, summarizer.as_ref(), None, &job, &closed, &cancel).unwrap();

    let calls = storage.calls.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert_ne!(
        calls[0].1["era_payload"]["macro_summary"],
        calls[1].1["era_payload"]["macro_summary"]
    );
    assert_ne!(
        calls[0].0, calls[1].0,
        "a changed era payload must get a fresh seal_era command id instead of reusing the receipt"
    );
}

#[test]
fn ledger_background_compaction_events_pass_contract_and_episode_cmd_id_hashes_payload() {
    use std::sync::atomic::AtomicUsize;

    struct RecordingBothStorage {
        episode_cmds: Mutex<Vec<String>>,
    }
    impl CompactionStorage for RecordingBothStorage {
        fn load_slice(&self, payload: &Map<String, Value>) -> Result<Value, StorageError> {
            match payload.get("kind").and_then(Value::as_str) {
                Some("episode_spans") => Ok(json!({
                    "actual_seq_end": 2,
                    "truncated": false,
                    "items": [
                        {
                            "seq_no": 1,
                            "role_tag": "user",
                            "l1_stub_text": "Investigate worker reliability defects in the execution plane."
                        },
                        {
                            "seq_no": 2,
                            "role_tag": "assistant",
                            "l1_stub_text": "Checked worktree root resolution and tool admission."
                        }
                    ]
                })),
                Some("era_episodes") => Ok(json!({
                    "episodes": [{
                        "episode_id": 1,
                        "covered_seq_range": [1, 2],
                        "objective_narrative": "Completed execution plane root-cause audit.",
                        "pinned_decisions": ["Single-authority admission"],
                        "touched_files_and_symbols": ["tools/mod.rs"],
                        "unresolved_threads": [],
                        "anchor_terms": ["admission"]
                    }]
                })),
                other => panic!("unexpected load_slice kind {other:?}"),
            }
        }
        fn seal_episode(
            &self,
            _payload: &Map<String, Value>,
            command_id: &str,
        ) -> Result<Value, StorageError> {
            let mut cmds = self.episode_cmds.lock().unwrap();
            let id = cmds.len() + 1;
            cmds.push(command_id.to_owned());
            Ok(json!({"episode_id": id}))
        }
        fn seal_era(
            &self,
            _payload: &Map<String, Value>,
            _command_id: &str,
        ) -> Result<Value, StorageError> {
            Ok(json!({"era_id": 1}))
        }
    }

    struct VaryingSummarizer {
        next: AtomicUsize,
    }
    impl CompactionSummarizer for VaryingSummarizer {
        fn summarize_episode(&self, _prompt: &str, covered: (u64, u64)) -> Option<Value> {
            let n = self.next.fetch_add(1, Ordering::SeqCst);
            Some(json!({
                "schema_version": EXPECTED_EPISODE_SCHEMA,
                "covered_seq_start": covered.0,
                "covered_seq_end": covered.1,
                "objective_narrative": format!("Episode summary #{n}"),
                "pinned_decisions": [],
                "rejected_alternatives": [],
                "touched_files_and_symbols": [],
                "unresolved_threads": [],
                "anchor_terms": ["ep"]
            }))
        }
        fn summarize_era(&self, _prompt: &str, covered: (u64, u64)) -> Option<Value> {
            Some(json!({
                "schema_version": EXPECTED_ERA_SCHEMA,
                "covered_episode_start": covered.0,
                "covered_episode_end": covered.1,
                "macro_summary": "Era summary",
                "global_milestones": [],
                "anchor_terms": ["era"]
            }))
        }
    }

    let storage = RecordingBothStorage {
        episode_cmds: Mutex::new(Vec::new()),
    };
    let summarizer: Arc<dyn CompactionSummarizer> = Arc::new(VaryingSummarizer {
        next: AtomicUsize::new(0),
    });
    let emitted: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
    let emitted_w = Arc::clone(&emitted);
    let hook: CompactionEventHook = Arc::new(move |kind, payload| {
        emitted_w.lock().unwrap().push((kind.to_owned(), payload));
    });
    let frame = LedgerFrame {
        owner_user_id: 7,
        conversation_id: "conv-contract-ev".into(),
        frame_id: 3,
    };
    let ep_job = CompactionJob {
        frame: frame.clone(),
        ticket: json!({
            "seal_seq_range": [1, 2],
            "expected_prev_sealed_seq": 0,
        }),
        is_era: false,
        config: LedgerStorageConfig::default(),
        summarizer: Arc::clone(&summarizer),
        events: Some(Arc::clone(&hook)),
        project_memory: None,
    };
    let era_job = CompactionJob {
        frame,
        ticket: json!({
            "episode_range": [1, 1],
            "expected_prev_era_covered_ep": 0,
        }),
        is_era: true,
        config: LedgerStorageConfig::default(),
        summarizer: Arc::clone(&summarizer),
        events: Some(Arc::clone(&hook)),
        project_memory: None,
    };
    let closed = AtomicBool::new(false);
    let cancel = CancelToken::new();

    // Run episode seal twice with different summaries -> distinct command_ids.
    run_episode_job(
        &storage,
        summarizer.as_ref(),
        Some(hook.as_ref()),
        &ep_job,
        &closed,
        &cancel,
    )
    .unwrap();
    run_episode_job(
        &storage,
        summarizer.as_ref(),
        Some(hook.as_ref()),
        &ep_job,
        &closed,
        &cancel,
    )
    .unwrap();
    run_era_job(
        &storage,
        summarizer.as_ref(),
        Some(hook.as_ref()),
        &era_job,
        &closed,
        &cancel,
    )
    .unwrap();

    let cmds = storage.episode_cmds.lock().unwrap();
    assert_eq!(cmds.len(), 2);
    assert_ne!(
        cmds[0], cmds[1],
        "distinct episode payloads must produce distinct seal_episode command_ids"
    );

    let events = emitted.lock().unwrap();
    assert_eq!(
        events.len(),
        6,
        "expected 3x (compaction + compaction_done)"
    );
    let mut emitter = crate::engine::events::Emitter::new("task-comp", "att-comp");
    for (kind, payload) in events.iter() {
        assert!(
            payload
                .get("archiveId")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty()),
            "{kind} event missing non-empty archiveId: {payload}"
        );
        emitter.emit(kind, payload.clone()).unwrap_or_else(|err| {
            panic!("event {kind} failed contract admission: {err:?} payload={payload}")
        });
    }
}

#[test]
fn compaction_minimal_reasoning_adapts_per_target_and_max_tokens_preserves_always_on_headroom() {
    let compile_for = |model: &str, profile: Option<&Value>, protocol: &str| {
        let req = compaction_minimal_reasoning();
        let adapted =
            crate::reasoning::adapt_request_for_profile(&req, profile, Some(protocol), false, true)
                .unwrap_or_else(|| json!({}));
        let intent = crate::reasoning::capture_intent(&adapted, &json!(1.0))
            .expect("capture compaction reasoning intent");
        let mut body = serde_json::Map::new();
        crate::reasoning::compile(&mut body, model, profile, &intent)
            .expect("compile compaction reasoning");
        body
    };

    // 1. Always-on Responses flagship (`gpt-6.3-astra`) -> lowest effort ("low").
    let astra = json!({
        "reasoning": {
            "support": "supported",
            "wire_format": "reasoning_effort",
            "can_disable": false,
            "supported_efforts": ["low", "medium", "high", "xhigh", "max"],
            "default_effort": "medium"
        }
    });
    assert_eq!(
        compile_for("gpt-6.3-astra", Some(&astra), "responses").get("reasoning_effort"),
        Some(&json!("low"))
    );
    assert_eq!(
        compaction_target_max_tokens(Some(128_000), Some(&astra)),
        128_000
    );

    // 2. Always-on OpenCode Go `deepseek-v4.1-flash` (`default_effort: "high"`) -> "low"
    //    and preserves declared max_output_tokens instead of truncating at 2048.
    let ds_oc = json!({
        "reasoning": {
            "support": "supported",
            "wire_format": "reasoning_effort",
            "can_disable": false,
            "supported_efforts": ["low", "high", "max"],
            "default_effort": "high"
        }
    });
    assert_eq!(
        compile_for("deepseek-v4.1-flash", Some(&ds_oc), "openai").get("reasoning_effort"),
        Some(&json!("low"))
    );
    assert_eq!(
        compaction_target_max_tokens(Some(384_000), Some(&ds_oc)),
        384_000
    );

    // 3. Toggleable `thinking_type` (`deepseek-v4.1-flash-1214` native) -> disabled + 2048 cap.
    let ds_native = json!({
        "reasoning": {
            "support": "supported",
            "wire_format": "thinking_type",
            "can_disable": true,
            "supported_efforts": ["low", "high", "max"],
            "default_effort": "high"
        }
    });
    let ds_native_body = compile_for("deepseek-v4.1-flash-1214", Some(&ds_native), "openai");
    assert_eq!(ds_native_body["thinking"]["type"], json!("disabled"));
    assert_eq!(
        compaction_target_max_tokens(Some(128_000), Some(&ds_native)),
        2048
    );

    // 4. Toggleable `reasoning_effort` with `disabled_effort: "none"` (`gpt-6-luna`) -> "none".
    let luna = json!({
        "reasoning": {
            "support": "supported",
            "wire_format": "reasoning_effort",
            "can_disable": true,
            "disabled_effort": "none",
            "supported_efforts": ["none", "low", "medium", "high"],
            "default_effort": "medium"
        }
    });
    assert_eq!(
        compile_for("gpt-6-luna", Some(&luna), "openai").get("reasoning_effort"),
        Some(&json!("none"))
    );
    assert_eq!(
        compaction_target_max_tokens(Some(128_000), Some(&luna)),
        2048
    );

    // 5. Undocumented ladder (`mimo-v2.6-flash@opencode_go`) -> clean omission + headroom.
    let undoc = json!({
        "reasoning": {
            "support": "supported",
            "wire_format": "reasoning_effort",
            "can_disable": false,
            "effort_knowledge": "undocumented"
        }
    });
    let undoc_body = compile_for("mimo-v2.6-flash", Some(&undoc), "openai");
    assert!(undoc_body.get("reasoning_effort").is_none());
    assert_eq!(
        compaction_target_max_tokens(Some(131_072), Some(&undoc)),
        131_072
    );

    // 6. Plain / unprofiled model -> no reasoning fields + 2048 cap.
    let plain_body = compile_for("qwen2.5-7b-instruct", None, "openai");
    assert!(plain_body.get("reasoning_effort").is_none());
    assert!(plain_body.get("thinking").is_none());
    assert_eq!(compaction_target_max_tokens(Some(32_768), None), 2048);
}

#[test]
fn resident_compaction_worker_panic_clears_in_flight_key_and_emits_compaction_failed() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    struct PanicOnceStorage {
        should_panic: AtomicBool,
        calls: AtomicUsize,
    }
    impl CompactionStorage for PanicOnceStorage {
        fn load_slice(&self, _payload: &Map<String, Value>) -> Result<Value, StorageError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.should_panic.swap(false, Ordering::SeqCst) {
                panic!("simulated worker panic inside load_slice");
            }
            Err(StorageError::new("database_unavailable", "retry"))
        }
        fn seal_episode(
            &self,
            _payload: &Map<String, Value>,
            _command_id: &str,
        ) -> Result<Value, StorageError> {
            Ok(json!({"sealed": true}))
        }
        fn seal_era(
            &self,
            _payload: &Map<String, Value>,
            _command_id: &str,
        ) -> Result<Value, StorageError> {
            Ok(json!({"sealed": true}))
        }
    }

    let storage = Arc::new(PanicOnceStorage {
        should_panic: AtomicBool::new(true),
        calls: AtomicUsize::new(0),
    });
    let failed_events = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
    let failed_w = Arc::clone(&failed_events);
    let hook: CompactionEventHook = Arc::new(move |kind, payload| {
        failed_w.lock().unwrap().push((kind.to_owned(), payload));
    });
    let worker = ResidentCompactionWorker::new(
        Arc::clone(&storage) as Arc<dyn CompactionStorage>,
        Arc::new(NoModelSummarizer),
        Some(hook),
        LedgerStorageConfig::default(),
    );
    let frame = LedgerFrame {
        owner_user_id: 7,
        conversation_id: "conv-panic".into(),
        frame_id: 0,
    };
    let ticket = json!({
        "seal_seq_range": [1, 2],
        "expected_prev_sealed_seq": 0,
    });

    assert!(worker.enqueue_soft_episode(&frame, &ticket));
    let deadline = Instant::now() + Duration::from_secs(3);
    while failed_events.lock().unwrap().is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        failed_events
            .lock()
            .unwrap()
            .iter()
            .any(|(kind, _)| kind == "compaction_failed"),
        "panic in ResidentCompactionWorker must emit compaction_failed"
    );

    // Because RAII Drop guard cleared `in_flight` even on panic, re-enqueueing
    // the exact same key MUST succeed immediately instead of staying permanently blocked.
    let mut accepted = false;
    while !accepted && Instant::now() < deadline {
        accepted = worker.enqueue_soft_episode(&frame, &ticket);
        if !accepted {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    assert!(
        accepted,
        "in_flight key must be cleared after worker panic so follow-up compaction is never permanently blocked"
    );
    drop(worker);
}
