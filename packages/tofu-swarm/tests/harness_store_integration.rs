//! End-to-end integration tests for `tofu_swarm::harness_store` dogfooding
//! `tofu-harness-db` as the pure-Rust Swarm persistence, O(1) COW branching,
//! branch-isolated hybrid memory, selective 3-way merge, and crash recovery engine.

#![cfg(feature = "harness-store")]

use std::collections::{BTreeMap, HashMap};
use std::thread;

use serde_json::json;
use tempfile::TempDir;

use tofu_swarm::dag::{format_dependency_evidence, DagSpecNode, SchedulerDagState};
use tofu_swarm::harness_store::{
    ConflictDomain, ConflictPolicy, CreateSwarmRunRequest, ForkWorkerBranchRequest, HarnessError,
    HybridQuery, MergeWorkerRequest, RecoveryDisposition, StepStatus, SwarmHarnessStore,
    SwarmMessageDraft, SwarmRunScope, SwarmStoreError, TokenUsage, ToolCallRecord,
    ToolEffectRecord, ToolEffectState, WorkerArtifactInput, WorkerMemoryInput, WorkerStepRequest,
    WorkerVerificationRecord,
};

/// Distinct single-token codenames per worker (zero overlapping BM25 sub-tokens).
const WORKER_CODENAMES: [&str; 8] = [
    "alphaquartz",
    "betacobalt",
    "gammasapphire",
    "deltaobsidian",
    "epsilontopaz",
    "zetaemerald",
    "etaamethyst",
    "thetaruby",
];

/// Generates a deterministic 8-dimensional unit-normalized orthogonal basis vector per worker.
fn worker_embedding(worker_idx: usize) -> Vec<f32> {
    let mut vec = vec![0.05_f32; 8];
    vec[worker_idx % 8] = 1.0;
    let norm = vec.iter().map(|x| x * x).sum::<f32>().sqrt();
    vec.into_iter().map(|x| x / norm).collect()
}

#[test]
fn eight_parallel_cow_workers_isolated_hybrid_memory_and_selective_merge() {
    let dir = TempDir::new().unwrap();
    let store = SwarmHarnessStore::open_default(dir.path()).unwrap();
    let run = SwarmRunScope::new("org-tofu", "operator-1", "swarm-dogfood-8w");

    // 1. Plan a 2-wave DAG: 8 parallel workers in wave 0, followed by 1 synthesis node in wave 1.
    let mut dag_specs: Vec<DagSpecNode> = (0..8)
        .map(|i| DagSpecNode {
            id: format!("w{i}"),
            priority: 10 - i as i64,
            depends_on: Vec::new(),
        })
        .collect();
    dag_specs.push(DagSpecNode {
        id: "synth".into(),
        priority: 1,
        depends_on: (0..8).map(|i| format!("w{i}")).collect(),
    });

    let mut shared_kv = BTreeMap::new();
    shared_kv.insert("shared/release_plan".into(), json!("baseline-v1"));
    shared_kv.insert("shared/repo".into(), json!("ToFu"));

    let session = store
        .create_swarm_run(
            &run,
            CreateSwarmRunRequest {
                title: "8-worker parallel Route B dogfood run".into(),
                goal: Some("Audit storage engine modules in parallel COW branches".into()),
                dag_specs: dag_specs.clone(),
                shared_kv,
                shared_memories: vec![WorkerMemoryInput {
                    id: "mem-shared-baseline".into(),
                    namespace: "swarm-context".into(),
                    text: "Baseline invariant: zero panics on untrusted on-disk frames and explicit multi-tenant Scope.".into(),
                    embedding: Some(vec![0.35, 0.35, 0.35, 0.35, 0.35, 0.35, 0.35, 0.35]),
                    metadata: json!({"tier": "shared"}),
                    created_at_ms: Some(1_700_000_000_000),
                }],
                metadata: json!({"initiative": "route-b"}),
            },
        )
        .unwrap();

    assert_eq!(session.dag_waves.len(), 2);
    assert_eq!(session.dag_waves[0].len(), 8);
    assert_eq!(session.dag_waves[1], vec!["synth"]);

    // Wire up the real `SchedulerDagState` alongside `SwarmHarnessStore`.
    let mut dag_state = SchedulerDagState::new();
    for spec in &dag_specs {
        dag_state.enqueue(spec.id.clone(), &spec.depends_on);
    }
    let ready_wave = dag_state.reserve_ready();
    assert_eq!(ready_wave.len(), 8);

    // 2. Fork all 8 isolated O(1) COW worker branches from "main".
    let main_root = store
        .db()
        .get_branch(&run.to_harness_scope().unwrap(), &run.run_id, "main")
        .unwrap()
        .root_block_id;
    assert!(main_root.is_some());

    for (_, worker_id) in &ready_wave {
        let handle = store
            .fork_worker_branch(
                &run,
                ForkWorkerBranchRequest::from_main(
                    worker_id,
                    "auditor",
                    format!("Inspect subsystem for {worker_id}"),
                ),
            )
            .unwrap();
        // O(1) COW proof: every freshly forked worker shares the exact same immutable B+Tree root!
        assert_eq!(handle.info.root_block_id, main_root);
    }
    assert_eq!(store.list_worker_branches(&run).unwrap().len(), 8);

    // 3. Execute all 8 workers concurrently across 8 OS threads:
    //    - Each commits an atomic ExecutionFrame (step + completed tool receipt + swarm message
    //      + inline deduplicated artifact + worker KV + branch-local BM25+HNSW memory).
    //    - Workers w0..w4 are winners (w0 also updates `shared/release_plan` cleanly).
    //    - Worker w5 intentionally creates a 3-way conflict on `shared/release_plan`.
    //    - Workers w6..w7 fail verification and will be discarded.
    let artifact_ids: BTreeMap<String, String> = thread::scope(|s| {
        let mut handles = Vec::new();
        for (idx, token) in WORKER_CODENAMES.iter().copied().enumerate() {
            let store_ref = store.clone();
            let run_ref = run.clone();
            handles.push(s.spawn(move || {
                let wid = format!("w{idx}");
                let emb = worker_embedding(idx);

                // Write a dedicated branch-isolated hybrid memory via `worker_remember`.
                store_ref
                    .worker_remember(
                        &run_ref,
                        &wid,
                        WorkerMemoryInput {
                            id: format!("mem-{wid}-private"),
                            namespace: "findings".into(),
                            text: format!(
                                "Worker {wid} discovered unique signal {token} in subsystem_{idx}"
                            ),
                            embedding: Some(emb.clone()),
                            metadata: json!({"subsystem": idx}),
                            created_at_ms: Some(1_700_000_001_000 + idx as u64),
                        },
                    )
                    .unwrap();

                let call = ToolCallRecord::new(
                    format!("call-{wid}-verify"),
                    "run_check",
                    json!({"worker": &wid, "idx": idx}),
                );
                let effect = ToolEffectRecord {
                    call_id: call.call_id.clone(),
                    tool_name: call.tool_name.clone(),
                    args_hash: call.args_hash,
                    state: ToolEffectState::Completed {
                        output: json!({"passed": idx < 5, "subsystem": idx}),
                        output_artifact_id: None,
                    },
                    idempotency_key: Some(format!("idem-{wid}-verify")),
                };

                let mut step_req = WorkerStepRequest::completed_assistant(
                    &wid,
                    format!("cmd-{wid}-final"),
                    format!("Completed audit for {wid} ({token})"),
                );
                step_req.tool_calls.push(call);
                step_req.tool_effects.push(effect);
                step_req.token_usage = TokenUsage {
                    input_tokens: 500 + idx as u64 * 10,
                    output_tokens: 200 + idx as u64 * 5,
                    cached_tokens: 100,
                    cost_micro_usd: 1_500,
                };
                step_req.swarm_messages.push(SwarmMessageDraft {
                    recipient_id: run_ref.run_id.clone(),
                    kind: "reference".into(),
                    content: format!("Worker {wid} finished with token {token}."),
                    idempotency_key: format!("msg-{wid}-done"),
                });
                step_req.inline_artifacts.push(WorkerArtifactInput {
                    key: "report.md".into(),
                    bytes: format!("# Report {wid}\nSignal: {token}\n").into_bytes(),
                    mime_type: "text/markdown".into(),
                    tags: vec!["audit".into(), wid.clone()],
                    metadata: json!({"idx": idx}),
                });
                step_req
                    .worker_kv_puts
                    .insert("summary".into(), json!({"token": &token, "ok": idx < 5}));
                step_req.memories.push(WorkerMemoryInput {
                    id: format!("mem-{wid}-step"),
                    namespace: "findings".into(),
                    text: format!("Step summary for {wid} confirming {token} durability."),
                    embedding: Some(emb),
                    metadata: json!({"stage": "step"}),
                    created_at_ms: Some(1_700_000_002_000 + idx as u64),
                });

                if idx == 0 {
                    step_req
                        .shared_kv_puts
                        .insert("shared/release_plan".into(), json!("winner-w0-v2"));
                } else if idx == 5 {
                    step_req
                        .shared_kv_puts
                        .insert("shared/release_plan".into(), json!("conflicting-w5-v2"));
                }

                if idx >= 6 {
                    step_req.status = StepStatus::Failed;
                }

                let receipt = store_ref.record_worker_step(&run_ref, step_req).unwrap();
                let art_id = receipt.stored_artifacts["report.md"].artifact_id.clone();
                (wid, art_id)
            }));
        }
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });

    // 4. Verify strict branch isolation of BM25+HNSW hybrid memory BEFORE any merges!
    //    - Each worker recalls shared baseline + its own codename, and ZERO sibling codenames!
    //    - "main" sees ONLY shared baseline, ZERO worker codenames!
    for (idx, own_token) in WORKER_CODENAMES.iter().copied().enumerate() {
        let wid = format!("w{idx}");
        let sibling_idx = (idx + 1) % 8;
        let sibling_token = WORKER_CODENAMES[sibling_idx];

        let shared_hits = store
            .worker_recall(
                &run,
                &wid,
                &HybridQuery::text("multi-tenant Scope zero panics", 5),
            )
            .unwrap();
        assert!(
            shared_hits
                .iter()
                .any(|h| h.doc_id == "mem-shared-baseline"),
            "{wid} must inherit baseline memory in O(1)"
        );

        let own_hits = store
            .worker_recall(
                &run,
                &wid,
                &HybridQuery::hybrid(own_token, worker_embedding(idx), 5),
            )
            .unwrap();
        assert!(
            own_hits
                .iter()
                .any(|h| h.doc_id == format!("mem-{wid}-private")),
            "{wid} must recall its own branch-local hybrid memory"
        );

        let sibling_hits = store
            .worker_recall(&run, &wid, &HybridQuery::text(sibling_token, 5))
            .unwrap();
        assert!(
            sibling_hits.is_empty(),
            "{wid} must NOT see sibling worker w{sibling_idx}'s memory (got {sibling_hits:?})"
        );

        let sibling_vec_hits = store
            .worker_recall(
                &run,
                &wid,
                &HybridQuery::vector(worker_embedding(sibling_idx), 10),
            )
            .unwrap();
        assert!(
            sibling_vec_hits
                .iter()
                .all(|h| !h.doc_id.starts_with(&format!("mem-w{sibling_idx}-"))),
            "{wid} vector recall must NOT return sibling w{sibling_idx} memories"
        );
    }

    let main_before = store
        .main_recall(&run, &HybridQuery::text(WORKER_CODENAMES[0], 5))
        .unwrap();
    assert!(
        main_before.is_empty(),
        "main must remain clean before worker merges"
    );

    // Inspect structural O(changed_subtrees) diff before merging w0.
    let diff_w0 = store.diff_worker_against_main(&run, "w0").unwrap();
    assert_eq!(diff_w0.steps_added.len(), 1);
    assert_eq!(diff_w0.memories_added.len(), 2);

    // 5. Selectively merge winning workers w0..w4 into "main" with verification attestations.
    for idx in 0..5usize {
        let wid = format!("w{idx}");
        let outcome = store
            .merge_worker_to_main(
                &run,
                MergeWorkerRequest {
                    worker_id: wid.clone(),
                    policy: ConflictPolicy::AbortOnConflict,
                    verification: Some(WorkerVerificationRecord {
                        verified_by: "reviewer-bot".into(),
                        summary: format!("Verified {wid} audit report and tests"),
                        score: Some(0.98),
                        metadata: json!({"wave": 0}),
                    }),
                    delete_worker_branch_after_merge: true,
                },
            )
            .unwrap();

        assert!(
            outcome.report.merged,
            "winning worker {wid} must merge cleanly"
        );
        assert!(outcome.report.conflicts.is_empty());
        assert!(outcome.verification_recorded);
        assert!(outcome.branch_deleted);
        if idx == 0 {
            assert!(
                outcome.report.fast_forward,
                "first winning worker merge should fast-forward in O(1)"
            );
        } else {
            assert!(
                !outcome.report.fast_forward,
                "subsequent parallel worker merges should execute 3-way semantic merge"
            );
        }
    }

    // 6. Conflicting worker w5 MUST fail merge cleanly under `AbortOnConflict` with exact diff!
    let conflict_outcome = store
        .merge_worker_to_main(&run, MergeWorkerRequest::strict("w5"))
        .unwrap();
    assert!(!conflict_outcome.report.merged);
    assert!(!conflict_outcome.branch_deleted);
    assert_eq!(conflict_outcome.report.conflicts.len(), 1);
    let conflict = &conflict_outcome.report.conflicts[0];
    assert_eq!(conflict.domain, ConflictDomain::Kv);
    assert_eq!(conflict.key, "shared/release_plan");
    assert_eq!(conflict.base_value, Some(json!("baseline-v1")));
    assert_eq!(conflict.src_value, Some(json!("conflicting-w5-v2")));
    assert_eq!(conflict.dst_value, Some(json!("winner-w0-v2")));

    // "main" must still hold w0's untouched value after w5's aborted merge!
    assert_eq!(
        store.get_main_kv(&run, "shared/release_plan").unwrap(),
        Some(json!("winner-w0-v2"))
    );

    // 7. Discard conflicting worker w5 and failed workers w6, w7.
    for rejected in ["w5", "w6", "w7"] {
        store.discard_worker_branch(&run, rejected, None).unwrap();
    }
    assert!(store.list_worker_branches(&run).unwrap().is_empty());

    // 8. Verify "main" now has ALL 5 winners' memories, artifacts, KV outputs, audit records,
    //    and ZERO memories or KV from discarded workers w5..w7!
    for (idx, token) in WORKER_CODENAMES.iter().copied().enumerate().take(5) {
        let wid = format!("w{idx}");
        let hits = store
            .main_recall(&run, &HybridQuery::hybrid(token, worker_embedding(idx), 5))
            .unwrap();
        assert!(
            hits.iter()
                .any(|h| h.doc_id == format!("mem-{wid}-private")),
            "main must recall merged memory from winning worker {wid}"
        );

        let kv_val = store
            .get_main_kv(&run, &format!("swarm/workers/{wid}/kv/summary"))
            .unwrap();
        assert_eq!(kv_val, Some(json!({"token": token, "ok": true})));

        let audit = store
            .get_main_kv(&run, &format!("swarm/merges/{wid}"))
            .unwrap()
            .expect("merge audit record must exist");
        assert_eq!(audit["verified_by"], "reviewer-bot");

        let bytes = store.get_artifact(&run, &artifact_ids[&wid]).unwrap();
        assert!(String::from_utf8_lossy(&bytes).contains(token));
    }

    for (idx, token) in WORKER_CODENAMES.iter().copied().enumerate().skip(5) {
        let wid = format!("w{idx}");
        let hits = store
            .main_recall(&run, &HybridQuery::text(token, 5))
            .unwrap();
        assert!(
            hits.is_empty(),
            "discarded worker {wid}'s memory must NOT pollute main"
        );
        assert_eq!(
            store
                .get_main_kv(&run, &format!("swarm/workers/{wid}/kv/summary"))
                .unwrap(),
            None
        );
    }

    // 9. Verify certified O(delta) context continuation on "main" (genesis + 5 merged worker steps = 6).
    let full_ctx = store.read_main_context_since(&run, None).unwrap();
    assert!(full_ctx.full_rebuild);
    assert_eq!(full_ctx.steps.len(), 6);

    let zero_delta = store
        .read_main_context_since(&run, Some(full_ctx.cursor))
        .unwrap();
    assert!(!zero_delta.full_rebuild);
    assert_eq!(zero_delta.steps_scanned, 0);
    assert!(zero_delta.steps.is_empty());

    // Release all wave-0 tasks in SchedulerDagState and confirm synthesis wave unlocks.
    for idx in 0..8usize {
        dag_state.release_dependents(&format!("w{idx}"));
    }
    let next_wave = dag_state.reserve_ready();
    assert_eq!(next_wave.len(), 1);
    assert_eq!(next_wave[0].1, "synth");

    // 10. Offline read-only Shadow-VFS integrity check!
    drop(store);
    let verify = SwarmHarnessStore::verify_offline(dir.path(), None).unwrap();
    assert!(verify.valid_control_slots >= 1);
    assert_eq!(verify.torn_wal_tail_bytes, 0);
    assert!(verify.branches_verified >= 2);
    assert!(verify.blobs_verified >= 8);
}

#[test]
fn crash_reopen_frontier_recovery_separates_reusable_tools_from_outcome_unknown() {
    let dir = TempDir::new().unwrap();
    let run = SwarmRunScope::new("org-tofu", "operator-crash", "swarm-crash-recovery");

    // Phase 1: Run 4 parallel workers and simulate a sudden crash mid-flight.
    {
        let store = SwarmHarnessStore::open_default(dir.path()).unwrap();
        store
            .create_swarm_run(
                &run,
                CreateSwarmRunRequest {
                    title: "Crash recovery test run".into(),
                    goal: Some("Verify zero-rework frontier recovery across workers".into()),
                    ..CreateSwarmRunRequest::default()
                },
            )
            .unwrap();

        for (wid, role, obj) in [
            ("w_done", "research", "Fetch schema and summarize"),
            (
                "w_crashed_intent",
                "coder",
                "Fetch schema then deploy migration",
            ),
            ("w_crashed_running", "ops", "Publish release artifact"),
            ("w_failed_tool", "tester", "Run failing integration probe"),
        ] {
            store
                .fork_worker_branch(&run, ForkWorkerBranchRequest::from_main(wid, role, obj))
                .unwrap();
        }

        // Worker 1 (`w_done`): 2 completed tool calls + completed final step.
        let c1 = ToolCallRecord::new("call-done-1", "read_schema", json!({"table": "sessions"}));
        let c2 = ToolCallRecord::new("call-done-2", "lint_sql", json!({"strict": true}));
        let mut req_done = WorkerStepRequest::completed_assistant(
            "w_done",
            "cmd-done-1",
            "Schema verified and lint passed with zero errors.",
        );
        req_done.tool_calls = vec![c1.clone(), c2.clone()];
        req_done.tool_effects = vec![
            ToolEffectRecord {
                call_id: c1.call_id,
                tool_name: c1.tool_name,
                args_hash: c1.args_hash,
                state: ToolEffectState::Completed {
                    output: json!({"columns": ["id", "branch", "ordinal"]}),
                    output_artifact_id: None,
                },
                idempotency_key: Some("idem-done-1".into()),
            },
            ToolEffectRecord {
                call_id: c2.call_id,
                tool_name: c2.tool_name,
                args_hash: c2.args_hash,
                state: ToolEffectState::Completed {
                    output: json!({"warnings": 0}),
                    output_artifact_id: None,
                },
                idempotency_key: Some("idem-done-2".into()),
            },
        ];
        store.record_worker_step(&run, req_done).unwrap();

        // Worker 2 (`w_crashed_intent`): completed tool #1 (`fetch_schema`), then logged
        // `Intent` for tool #2 (`deploy_migration`) right before crash!
        let intent_c1 = ToolCallRecord::new("call-ci-1", "fetch_schema", json!({"env": "staging"}));
        store
            .record_tool_intent(
                &run,
                "w_crashed_intent",
                "cmd-ci-1-intent",
                intent_c1.clone(),
                Some("idem-ci-1".into()),
            )
            .unwrap();
        store
            .record_tool_result(
                &run,
                "w_crashed_intent",
                "cmd-ci-1-done",
                ToolEffectRecord {
                    call_id: intent_c1.call_id,
                    tool_name: intent_c1.tool_name,
                    args_hash: intent_c1.args_hash,
                    state: ToolEffectState::Completed {
                        output: json!({"schema_version": 42}),
                        output_artifact_id: None,
                    },
                    idempotency_key: Some("idem-ci-1".into()),
                },
                "Fetched staging schema v42.",
            )
            .unwrap();
        let intent_c2 = ToolCallRecord::new(
            "call-ci-2",
            "deploy_migration",
            json!({"migration": "0043_add_cow_branches"}),
        );
        store
            .record_tool_intent(
                &run,
                "w_crashed_intent",
                "cmd-ci-2-intent",
                intent_c2,
                Some("idem-ci-2".into()),
            )
            .unwrap();

        // Worker 3 (`w_crashed_running`): external tool left in `Running` at crash time!
        let run_c1 = ToolCallRecord::new(
            "call-cr-1",
            "publish_package",
            json!({"crate": "tofu-harness-db"}),
        );
        let mut req_running = WorkerStepRequest::completed_assistant(
            "w_crashed_running",
            "cmd-cr-1",
            "Publishing package to registry...",
        );
        req_running.status = StepStatus::Running;
        req_running.tool_calls.push(run_c1.clone());
        req_running.tool_effects.push(ToolEffectRecord {
            call_id: run_c1.call_id,
            tool_name: run_c1.tool_name,
            args_hash: run_c1.args_hash,
            state: ToolEffectState::Running,
            idempotency_key: Some("idem-cr-1".into()),
        });
        store.record_worker_step(&run, req_running).unwrap();

        // Worker 4 (`w_failed_tool`): deterministic tool failure.
        let fail_c1 = ToolCallRecord::new("call-ft-1", "run_probe", json!({"target": "socket"}));
        store
            .record_tool_result(
                &run,
                "w_failed_tool",
                "cmd-ft-1",
                ToolEffectRecord {
                    call_id: fail_c1.call_id,
                    tool_name: fail_c1.tool_name,
                    args_hash: fail_c1.args_hash,
                    state: ToolEffectState::Failed {
                        error: "connection refused on probe port".into(),
                    },
                    idempotency_key: Some("idem-ft-1".into()),
                },
                "Probe failed deterministically.",
            )
            .unwrap();

        // Sync WAL and drop store to simulate hard restart!
        store.sync().unwrap();
    }

    // Phase 2: Reopen on-disk store cleanly and execute full Swarm frontier recovery!
    let reopened = SwarmHarnessStore::open_default(dir.path()).unwrap();
    let recovery = reopened.recover_swarm_run(&run).unwrap();

    assert_eq!(recovery.worker_frontiers.len(), 4);
    assert_eq!(recovery.total_reusable_tool_outputs, 3); // 2 from w_done + 1 from w_crashed_intent
    assert_eq!(recovery.total_unresolved_tool_calls, 2); // 1 from w_crashed_intent + 1 from w_crashed_running
    assert_eq!(
        recovery.workers_needing_reconciliation,
        vec!["w_crashed_intent", "w_crashed_running"]
    );

    // Verify w_done reusable outputs.
    let w_done = &recovery.worker_frontiers["w_done"];
    assert!(!w_done.has_unresolved_actions);
    assert_eq!(w_done.reusable_tool_count, 2);
    assert_eq!(
        w_done.frontier.completed_tool_calls["call-done-1"].output,
        json!({"columns": ["id", "branch", "ordinal"]})
    );

    // Verify w_crashed_intent separates completed reusable `fetch_schema` from `OutcomeUnknown` `deploy_migration`!
    let w_ci = &recovery.worker_frontiers["w_crashed_intent"];
    assert!(w_ci.has_unresolved_actions);
    assert_eq!(w_ci.reusable_tool_count, 1);
    assert_eq!(
        w_ci.frontier.completed_tool_calls["call-ci-1"].output,
        json!({"schema_version": 42})
    );
    assert_eq!(w_ci.frontier.unresolved_tool_calls.len(), 1);
    assert_eq!(
        w_ci.frontier.unresolved_tool_calls[0].record.call_id,
        "call-ci-2"
    );
    assert_eq!(
        w_ci.frontier.unresolved_tool_calls[0].disposition,
        RecoveryDisposition::OutcomeUnknown
    );

    // Verify w_crashed_running surfaces `Running` tool as `OutcomeUnknown`!
    let w_cr = &recovery.worker_frontiers["w_crashed_running"];
    assert!(w_cr.has_unresolved_actions);
    assert_eq!(w_cr.frontier.unresolved_tool_calls.len(), 1);
    assert_eq!(
        w_cr.frontier.unresolved_tool_calls[0].record.tool_name,
        "publish_package"
    );
    assert_eq!(
        w_cr.frontier.unresolved_tool_calls[0].disposition,
        RecoveryDisposition::OutcomeUnknown
    );

    // Verify w_failed_tool surfaces deterministic failure cleanly (not OutcomeUnknown).
    let w_ft = &recovery.worker_frontiers["w_failed_tool"];
    assert!(!w_ft.has_unresolved_actions);
    assert_eq!(w_ft.frontier.failed_tool_calls.len(), 1);

    // Verify DAG dependency evidence projection integrates cleanly with `tofu_swarm::dag`.
    let mut completed_map = HashMap::new();
    for wid in ["w_done", "w_crashed_intent", "w_failed_tool"] {
        let info = reopened.project_completed_dep_info(&run, wid).unwrap();
        completed_map.insert(wid.to_owned(), info);
    }
    assert_eq!(completed_map["w_done"].status, "completed");
    assert_eq!(completed_map["w_crashed_intent"].status, "interrupted");
    assert_eq!(completed_map["w_failed_tool"].status, "failed");
    assert!(completed_map["w_failed_tool"]
        .error_message
        .contains("connection refused"));

    let evidence = format_dependency_evidence(
        &["w_done".into(), "w_crashed_intent".into()],
        &completed_map,
    )
    .unwrap();
    assert!(evidence.contains("Schema verified and lint passed"));
    assert!(evidence.contains("Status: interrupted"));

    // Confirm offline Shadow-VFS verification passes cleanly after reopen.
    drop(reopened);
    let verify = SwarmHarnessStore::verify_offline(dir.path(), None).unwrap();
    assert!(verify.valid_control_slots >= 1);
    assert_eq!(verify.torn_wal_tail_bytes, 0);
    assert!(verify.branches_verified >= 5);
}

#[test]
fn cascading_dag_fork_cas_fencing_and_message_contract_validation() {
    let dir = TempDir::new().unwrap();
    let store = SwarmHarnessStore::open_default(dir.path()).unwrap();
    let run = SwarmRunScope::new("org-tofu", "operator-cas", "swarm-cas-dag");

    store
        .create_swarm_run(&run, CreateSwarmRunRequest::default())
        .unwrap();

    // Fork parent worker from "main" and record a step + memory.
    let parent_handle = store
        .fork_worker_branch(
            &run,
            ForkWorkerBranchRequest::from_main("w_parent", "research", "Explore schema"),
        )
        .unwrap();
    let initial_gen = parent_handle.info.generation;

    let mut step1 = WorkerStepRequest::completed_assistant(
        "w_parent",
        "cmd-parent-1",
        "Discovered schema layout.",
    );
    step1.expected_branch_generation = Some(initial_gen);
    step1.memories.push(WorkerMemoryInput {
        id: "mem-parent-only".into(),
        namespace: "schema".into(),
        text: "kryptonite_parent_fact".into(),
        embedding: Some(worker_embedding(0)),
        metadata: json!({"phase": 1}),
        created_at_ms: Some(1_700_000_010_000),
    });
    let r1 = store.record_worker_step(&run, step1).unwrap();
    assert_eq!(r1.frame_receipt.branch_generation, initial_gen + 1);

    // Stale CAS expected_branch_generation must fail closed with GenerationMismatch!
    let mut stale = WorkerStepRequest::completed_assistant(
        "w_parent",
        "cmd-parent-stale",
        "Stale concurrent writer",
    );
    stale.expected_branch_generation = Some(initial_gen);
    let cas_err = store.record_worker_step(&run, stale).unwrap_err();
    assert!(matches!(
        cas_err,
        SwarmStoreError::Harness(HarnessError::GenerationMismatch { .. })
    ));

    // Invalid swarm message kind must be rejected before mutating the worker branch!
    let mut bad_msg =
        WorkerStepRequest::completed_assistant("w_parent", "cmd-parent-badmsg", "Bad msg");
    bad_msg.swarm_messages.push(SwarmMessageDraft {
        recipient_id: run.run_id.clone(),
        kind: "unauthorized_kind".into(),
        content: "Should fail contract".into(),
        idempotency_key: "msg-bad".into(),
    });
    let msg_err = store.record_worker_step(&run, bad_msg).unwrap_err();
    assert!(matches!(msg_err, SwarmStoreError::InvalidMessage(_)));

    // Fork a child DAG worker directly from `worker/w_parent` in O(1)!
    let child_handle = store
        .fork_worker_branch(
            &run,
            ForkWorkerBranchRequest {
                worker_id: "w_child".into(),
                role: "coder".into(),
                objective: "Build on parent discovery".into(),
                parent_branch: Some(parent_handle.branch.clone()),
                depends_on: vec!["w_parent".into()],
                metadata: json!({"wave": 1}),
            },
        )
        .unwrap();
    assert_eq!(
        child_handle.parent_branch.as_deref(),
        Some("worker/w_parent")
    );

    // Child inherits parent's memory in O(1); forgetting on child does NOT affect parent!
    let child_before = store
        .worker_recall(
            &run,
            "w_child",
            &HybridQuery::text("kryptonite_parent_fact", 5),
        )
        .unwrap();
    assert_eq!(child_before.len(), 1);
    assert!(store
        .worker_forget(&run, "w_child", "mem-parent-only")
        .unwrap());
    assert!(store
        .worker_recall(
            &run,
            "w_child",
            &HybridQuery::text("kryptonite_parent_fact", 5)
        )
        .unwrap()
        .is_empty());
    assert_eq!(
        store
            .worker_recall(
                &run,
                "w_parent",
                &HybridQuery::text("kryptonite_parent_fact", 5)
            )
            .unwrap()
            .len(),
        1
    );
}
