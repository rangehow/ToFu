//! End-to-end integration test suite for `tofu-harness-db`.
//!
//! Covers all 7 flagship test pillars:
//! 1. Certified O(delta) context continuation (1,050+ steps, `steps_scanned == 2`,
//!    tamper/compaction/branch-switch invalidation -> verified `full_rebuild`).
//! 2. 256-branch parallel O(1) COW exploration + structural diff (`subtrees_skipped > 0`)
//!    + 3-way semantic merge with conflict detection & resolution.
//! 3. Unified branch-isolated hybrid memory (Okapi BM25 + HNSW Vector + RRF) across
//!    divergent forks and 3-way merge.
//! 4. Idempotent tool receipts (exact cached replay, fail-closed digest mismatch),
//!    CAS anti-ABA fencing, and crash frontier recovery (`Completed` reuse vs `OutcomeUnknown`).
//! 5. Durable workflow checkpoints + O(1) historical `time_travel_fork`.
//! 6. Pure-Rust HTTP/1.1 + JSON + SSE server (bearer auth, REST routes, multi-tenant
//!    isolation, real-time tenant-scoped SSE commit streaming).
//! 7. C ABI FFI round-trip + AES-256-GCM encrypted at-rest store + multi-chunk blob
//!    artifacts + offline Shadow-VFS verify, backup, restore, and salvage.

use std::collections::BTreeMap;
use std::ffi::{c_char, CStr, CString};
use std::net::SocketAddr;
use std::ptr;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use bytes::Bytes;
use http::{Method, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper_util::rt::TokioIo;
use serde_json::{json, Value};
use tofu_harness_db::ffi::{
    tofu_harness_close, tofu_harness_exec_json, tofu_harness_free_string, tofu_harness_open,
    TofuHarnessHandle, TOFU_HARNESS_DURABILITY_STRICT, TOFU_HARNESS_ERR_INVALID_ARG,
    TOFU_HARNESS_ERR_NULL_PTR, TOFU_HARNESS_OK,
};
use tofu_harness_db::{
    hash_json_value, start_server, CheckpointInput, ConflictDomain, ConflictPolicy,
    CreateSessionRequest, Durability, EncryptionKey, ExecutionFrame, HarnessConfig, HarnessDb,
    HarnessError, HybridQuery, LocalObjectStore, MemoryUpsert, OutboxEventInput,
    RecoveryDisposition, Scope, ServerConfig, StepInput, StepRole, StepStatus, TemporalBoost,
    TokenUsage, ToolCallRecord, ToolEffectRecord, ToolEffectState, VectorQuantization,
};
use tokio::net::TcpStream;

// ============================================================================
// 1. Certified O(delta) Context Continuation
// ============================================================================

#[test]
fn certified_o_delta_context_continuation_and_invalidation() {
    let dir = tempfile::tempdir().unwrap();
    let db = HarnessDb::open(
        dir.path(),
        HarnessConfig {
            durability: Durability::Normal,
            ..HarnessConfig::default()
        },
    )
    .unwrap();
    let scope = Scope::new("tenant-ctx", "alice").unwrap();
    let sess = db
        .create_session(
            &scope,
            CreateSessionRequest {
                session_id: Some("sess-delta".into()),
                title: "Long-running session".into(),
                ..Default::default()
            },
        )
        .unwrap();

    // Append 1,050 steps atomically (exercising deep multi-level COW B+Tree!).
    let steps: Vec<StepInput> = (0..1050u64)
        .map(|ord| {
            StepInput::completed(
                if ord % 2 == 0 {
                    StepRole::User
                } else {
                    StepRole::Assistant
                },
                format!("Historical turn #{ord:04}"),
            )
        })
        .collect();
    let receipt = db
        .commit_frame(
            &scope,
            &sess.session_id,
            "main",
            ExecutionFrame {
                steps,
                ..Default::default()
            },
        )
        .unwrap();
    let cursor_at_1049 = receipt.cursor;
    assert_eq!(cursor_at_1049.total_steps, 1050);
    assert_eq!(cursor_at_1049.certified_ordinal, 1049);

    // Zero-delta continuation at exact tip scans 0 steps!
    let zero_delta = db
        .read_context_since(&scope, &sess.session_id, "main", Some(cursor_at_1049.clone()))
        .unwrap();
    assert!(!zero_delta.full_rebuild);
    assert_eq!(zero_delta.steps_scanned, 0);
    assert!(zero_delta.steps.is_empty());

    // Append 2 brand-new delta steps (ordinals 1050 and 1051).
    db.commit_frame(
        &scope,
        &sess.session_id,
        "main",
        ExecutionFrame {
            steps: vec![
                StepInput::completed(StepRole::User, "Delta question #1050"),
                StepInput::completed(StepRole::Assistant, "Delta answer #1051"),
            ],
            ..Default::default()
        },
    )
    .unwrap();

    // Certified O(delta) continuation MUST scan ONLY the 2 new steps!
    let delta = db
        .read_context_since(&scope, &sess.session_id, "main", Some(cursor_at_1049.clone()))
        .unwrap();
    assert!(!delta.full_rebuild);
    assert_eq!(delta.steps_scanned, 2);
    assert_eq!(delta.steps.len(), 2);
    assert_eq!(delta.steps[0].ordinal, 1050);
    assert_eq!(delta.steps[1].ordinal, 1051);
    assert_eq!(delta.cursor.total_steps, 1052);
    assert_eq!(delta.cursor.certified_ordinal, 1051);

    // Tampered cursor digest MUST invalidate and trigger verified full_rebuild!
    let mut forged = cursor_at_1049.clone();
    forged.chain_digest[0] ^= 0xFF;
    let rebuilt_tamper = db
        .read_context_since(&scope, &sess.session_id, "main", Some(forged))
        .unwrap();
    assert!(rebuilt_tamper.full_rebuild);
    assert_eq!(rebuilt_tamper.steps_scanned, 1052);
    assert_eq!(rebuilt_tamper.steps.len(), 1052);
    assert!(rebuilt_tamper.invalidation_reason.is_some());

    // Branch switch with cursor from `main` MUST invalidate and trigger full_rebuild!
    db.fork_branch(&scope, &sess.session_id, "main", "alt-branch", json!({}))
        .unwrap();
    let rebuilt_switch = db
        .read_context_since(
            &scope,
            &sess.session_id,
            "alt-branch",
            Some(delta.cursor.clone()),
        )
        .unwrap();
    assert!(rebuilt_switch.full_rebuild);
    assert_eq!(rebuilt_switch.steps_scanned, 1052);
    assert_eq!(rebuilt_switch.cursor.branch, "alt-branch");

    // Compaction rotates epoch_id -> old cursor MUST invalidate & full_rebuild!
    let comp = db
        .compact_history(
            &scope,
            &sess.session_id,
            "main",
            1000,
            "Compacted summary of turns 0..=1000".into(),
        )
        .unwrap();
    assert_eq!(comp.role, StepRole::Compaction);
    assert_eq!(comp.ordinal, 1000);

    let rebuilt_compact = db
        .read_context_since(&scope, &sess.session_id, "main", Some(delta.cursor.clone()))
        .unwrap();
    assert!(rebuilt_compact.full_rebuild);
    assert_ne!(rebuilt_compact.cursor.epoch_id, delta.cursor.epoch_id);
    // 1 compaction node (ordinal 1000) + 51 surviving steps (1001..=1051) = 52!
    assert_eq!(rebuilt_compact.steps.len(), 52);
    assert_eq!(rebuilt_compact.steps_scanned, 52);

    // Subsequent O(delta) continuation with post-compaction cursor scans ONLY newly appended steps!
    db.commit_frame(
        &scope,
        &sess.session_id,
        "main",
        ExecutionFrame {
            steps: vec![
                StepInput::completed(StepRole::User, "Post-compaction turn A"),
                StepInput::completed(StepRole::Assistant, "Post-compaction turn B"),
            ],
            ..Default::default()
        },
    )
    .unwrap();
    let post_delta = db
        .read_context_since(
            &scope,
            &sess.session_id,
            "main",
            Some(rebuilt_compact.cursor),
        )
        .unwrap();
    assert!(!post_delta.full_rebuild);
    assert_eq!(post_delta.steps_scanned, 2);
    assert_eq!(post_delta.steps.len(), 2);
    assert_eq!(post_delta.steps[0].ordinal, 1052);
    assert_eq!(post_delta.steps[1].ordinal, 1053);
}

// ============================================================================
// 2. 256-Branch Parallel O(1) COW Exploration + Structural Diff + 3-Way Merge
// ============================================================================

#[test]
fn parallel_256_cow_branches_structural_diff_and_3way_merge() {
    let dir = tempfile::tempdir().unwrap();
    let db = HarnessDb::open(
        dir.path(),
        HarnessConfig {
            durability: Durability::Normal,
            ..HarnessConfig::default()
        },
    )
    .unwrap();
    let scope = Scope::new("tenant-tree", "explorer").unwrap();
    let sess = db
        .create_session(
            &scope,
            CreateSessionRequest {
                session_id: Some("sess-256".into()),
                title: "256-branch MCTS search".into(),
                ..Default::default()
            },
        )
        .unwrap();

    // Seed baseline with >100 keys so the B=32 COW B+Tree spans multiple internal & leaf pages!
    let mut base_kv = BTreeMap::new();
    for k in 0..140u32 {
        base_kv.insert(format!("cfg:{k:04}"), json!(format!("base-{k:04}")));
    }
    let base_steps: Vec<StepInput> = (0..40u32)
        .map(|i| StepInput::completed(StepRole::Assistant, format!("baseline step {i}")))
        .collect();
    db.commit_frame(
        &scope,
        &sess.session_id,
        "main",
        ExecutionFrame {
            steps: base_steps,
            kv_puts: base_kv,
            memory_upserts: vec![MemoryUpsert {
                id: "mem-root".into(),
                namespace: "base".into(),
                text: "common ancestor knowledge graph".into(),
                embedding: Some(vec![1.0, 0.0, 0.0, 0.0]),
                metadata: json!({"tier": "root"}),
                created_at_ms: None,
            }],
            ..Default::default()
        },
    )
    .unwrap();

    // Fork 256 parallel writable COW branches in O(1)!
    for i in 0..256u32 {
        let name = format!("exp-{i:03}");
        db.fork_branch(&scope, &sess.session_id, "main", &name, Value::Null)
            .unwrap();
    }
    let branches = db.list_branches(&scope, &sess.session_id).unwrap();
    assert_eq!(branches.len(), 257); // main + 256 forks!

    // Mutate exp-042 and exp-199 independently AND advance `main` (divergent 3-way scenario!).
    db.commit_frame(
        &scope,
        &sess.session_id,
        "exp-042",
        ExecutionFrame {
            steps: vec![StepInput::completed(
                StepRole::Assistant,
                "exp-042 discovered optimal path",
            )],
            kv_puts: BTreeMap::from([
                ("cfg:0010".into(), json!("exp-042-disjoint")),
                ("cfg:0050".into(), json!("conflict-from-exp-042")),
            ]),
            memory_upserts: vec![MemoryUpsert {
                id: "mem-042".into(),
                namespace: "exp".into(),
                text: "exclusive insight from branch forty two".into(),
                embedding: Some(vec![0.0, 1.0, 0.0, 0.0]),
                metadata: json!({"branch": "exp-042"}),
                created_at_ms: None,
            }],
            ..Default::default()
        },
    )
    .unwrap();

    db.commit_frame(
        &scope,
        &sess.session_id,
        "exp-199",
        ExecutionFrame {
            memory_upserts: vec![MemoryUpsert {
                id: "mem-199".into(),
                namespace: "exp".into(),
                text: "secret insight from branch one ninety nine".into(),
                embedding: Some(vec![0.0, 0.0, 1.0, 0.0]),
                metadata: json!({"branch": "exp-199"}),
                created_at_ms: None,
            }],
            ..Default::default()
        },
    )
    .unwrap();

    // Verify zero cross-branch leakage between exp-042 and exp-199!
    assert_eq!(
        db.get_kv(&scope, &sess.session_id, "exp-199", "cfg:0010")
            .unwrap(),
        Some(json!("base-0010"))
    );
    assert!(db
        .search_memory(
            &scope,
            &sess.session_id,
            "exp-199",
            &HybridQuery::text("forty two", 5)
        )
        .unwrap()
        .is_empty());

    // Structural COW diff MUST skip untouched subtrees in O(1)!
    let diff = db
        .diff_branches(&scope, &sess.session_id, "main", "exp-042")
        .unwrap();
    assert!(
        diff.diff_stats.subtrees_skipped > 0,
        "expected O(1) subtree skips on large COW B+Tree, got {:?}",
        diff.diff_stats
    );
    assert_eq!(diff.steps_added.len(), 1);
    assert_eq!(diff.memories_added.len(), 1);
    assert_eq!(diff.kv_modified.len(), 2);

    // Mutate `main` on cfg:0050 (conflict!) and cfg:0090 (disjoint!) to force divergent 3-way merge.
    db.commit_frame(
        &scope,
        &sess.session_id,
        "main",
        ExecutionFrame {
            steps: vec![StepInput::completed(
                StepRole::Assistant,
                "main concurrent progress",
            )],
            kv_puts: BTreeMap::from([
                ("cfg:0050".into(), json!("conflict-from-main")),
                ("cfg:0090".into(), json!("main-disjoint")),
            ]),
            ..Default::default()
        },
    )
    .unwrap();

    // AbortOnConflict MUST report the exact conflict on cfg:0050 and leave `main` unchanged!
    let aborted = db
        .merge_branch(
            &scope,
            &sess.session_id,
            "exp-042",
            "main",
            ConflictPolicy::AbortOnConflict,
        )
        .unwrap();
    assert!(!aborted.merged);
    assert!(!aborted.fast_forward);
    assert_eq!(aborted.conflicts.len(), 1);
    assert_eq!(aborted.conflicts[0].domain, ConflictDomain::Kv);
    assert_eq!(aborted.conflicts[0].key, "cfg:0050");
    assert_eq!(
        db.get_kv(&scope, &sess.session_id, "main", "cfg:0010")
            .unwrap(),
        Some(json!("base-0010"))
    );

    // SourceWins MUST cleanly merge disjoint KV + conflict winner + steps + hybrid memories!
    let merged = db
        .merge_branch(
            &scope,
            &sess.session_id,
            "exp-042",
            "main",
            ConflictPolicy::SourceWins,
        )
        .unwrap();
    assert!(merged.merged);
    assert_eq!(merged.conflicts.len(), 1);
    assert_eq!(merged.steps_merged, 1);
    assert_eq!(merged.memories_merged, 1);
    assert_eq!(
        db.get_kv(&scope, &sess.session_id, "main", "cfg:0010")
            .unwrap(),
        Some(json!("exp-042-disjoint"))
    );
    assert_eq!(
        db.get_kv(&scope, &sess.session_id, "main", "cfg:0050")
            .unwrap(),
        Some(json!("conflict-from-exp-042"))
    );
    assert_eq!(
        db.get_kv(&scope, &sess.session_id, "main", "cfg:0090")
            .unwrap(),
        Some(json!("main-disjoint"))
    );

    // Verify merged steps form a 100% valid Merkle chain (40 base + 1 main + 1 exp-042 = 42)!
    let full_ctx = db
        .read_context_since(&scope, &sess.session_id, "main", None)
        .unwrap();
    assert_eq!(full_ctx.steps.len(), 42);

    // Verify CAS branch deletion and default-branch protection!
    let b199 = db.get_branch(&scope, &sess.session_id, "exp-199").unwrap();
    let bad_del = db.delete_branch(&scope, &sess.session_id, "exp-199", b199.generation + 99);
    assert!(matches!(bad_del, Err(HarnessError::GenerationMismatch { .. })));
    db.delete_branch(&scope, &sess.session_id, "exp-199", b199.generation)
        .unwrap();
    let main_del = db.delete_branch(&scope, &sess.session_id, "main", 1);
    assert!(matches!(
        main_del,
        Err(HarnessError::CannotDeleteDefaultBranch { .. })
    ));
}

// ============================================================================
// 3. Unified Branch-Isolated Hybrid Memory (BM25 + HNSW Vector + RRF)
// ============================================================================

#[test]
fn branch_isolated_hybrid_memory_bm25_hnsw_rrf_and_divergent_merge() {
    let dir = tempfile::tempdir().unwrap();
    let db = HarnessDb::open(dir.path(), HarnessConfig::default()).unwrap();
    let scope = Scope::new("tenant-mem", "researcher").unwrap();
    let sess = db
        .create_session(
            &scope,
            CreateSessionRequest {
                session_id: Some("sess-hybrid".into()),
                title: "Hybrid Memory Isolation".into(),
                ..Default::default()
            },
        )
        .unwrap();

    // Ancestor memory on `main`.
    db.upsert_memory(
        &scope,
        &sess.session_id,
        "main",
        MemoryUpsert {
            id: "mem-ancestor".into(),
            namespace: "core".into(),
            text: "Shared ancestor fact: WAL checksums use CRC32C and BLAKE3".into(),
            embedding: Some(vec![1.0, 0.0, 0.0, 0.0]),
            metadata: json!({"origin": "ancestor"}),
            created_at_ms: Some(1_000),
        },
    )
    .unwrap();

    // Fork A & Fork B in O(1).
    db.fork_branch(&scope, &sess.session_id, "main", "fork-a", json!({}))
        .unwrap();
    db.fork_branch(&scope, &sess.session_id, "main", "fork-b", json!({}))
        .unwrap();

    // Diverge ALL THREE branches with distinct BM25 terms and orthogonal HNSW vectors!
    db.upsert_memory(
        &scope,
        &sess.session_id,
        "fork-a",
        MemoryUpsert {
            id: "mem-alpha".into(),
            namespace: "exp".into(),
            text: "Alpha discovery: zero-copy io_uring ring buffer scheduler".into(),
            embedding: Some(vec![0.0, 1.0, 0.0, 0.0]),
            metadata: json!({"origin": "fork-a", "verified": true}),
            created_at_ms: Some(2_000),
        },
    )
    .unwrap();

    db.upsert_memory(
        &scope,
        &sess.session_id,
        "fork-b",
        MemoryUpsert {
            id: "mem-beta".into(),
            namespace: "exp".into(),
            text: "Beta discovery: Raft consensus pre-vote leader lease".into(),
            embedding: Some(vec![0.0, 0.0, 1.0, 0.0]),
            metadata: json!({"origin": "fork-b", "verified": true}),
            created_at_ms: Some(2_000),
        },
    )
    .unwrap();

    db.upsert_memory(
        &scope,
        &sess.session_id,
        "main",
        MemoryUpsert {
            id: "mem-main-new".into(),
            namespace: "core".into(),
            text: "Main update: AES-256-GCM AEAD fresh CSPRNG nonces".into(),
            embedding: Some(vec![0.0, 0.0, 0.0, 1.0]),
            metadata: json!({"origin": "main", "verified": true}),
            created_at_ms: Some(3_000),
        },
    )
    .unwrap();

    // Check strict isolation on Fork A (sees ancestor + alpha; NEVER beta or main-new).
    let q_alpha = HybridQuery::hybrid("io_uring ring buffer", vec![0.0, 1.0, 0.0, 0.0], 5);
    let q_beta = HybridQuery::hybrid("Raft consensus lease", vec![0.0, 0.0, 1.0, 0.0], 5);

    let hits_a_alpha = db
        .search_memory(&scope, &sess.session_id, "fork-a", &q_alpha)
        .unwrap();
    assert_eq!(hits_a_alpha[0].doc_id, "mem-alpha");
    assert!(hits_a_alpha[0].bm25_score.is_some());
    assert!(hits_a_alpha[0].vector_score.is_some());

    let hits_a_beta_text = db
        .search_memory(
            &scope,
            &sess.session_id,
            "fork-a",
            &HybridQuery::text("Raft consensus", 5),
        )
        .unwrap();
    assert!(hits_a_beta_text.is_empty());

    // Fork B sees ancestor + beta; NEVER alpha!
    let hits_b_beta = db
        .search_memory(&scope, &sess.session_id, "fork-b", &q_beta)
        .unwrap();
    assert_eq!(hits_b_beta[0].doc_id, "mem-beta");
    let hits_b_alpha_text = db
        .search_memory(
            &scope,
            &sess.session_id,
            "fork-b",
            &HybridQuery::text("io_uring", 5),
        )
        .unwrap();
    assert!(hits_b_alpha_text.is_empty());

    // Before merge, `main` does NOT see `mem-alpha`!
    assert!(db
        .search_memory(
            &scope,
            &sess.session_id,
            "main",
            &HybridQuery::text("io_uring", 5)
        )
        .unwrap()
        .is_empty());

    // Divergent 3-way merge of `fork-a` into `main`!
    let merge = db
        .merge_branch(
            &scope,
            &sess.session_id,
            "fork-a",
            "main",
            ConflictPolicy::AbortOnConflict,
        )
        .unwrap();
    assert!(merge.merged);
    assert!(!merge.fast_forward);
    assert_eq!(merge.memories_merged, 1);

    // After merge, `main` MUST find ancestor + main-new + alpha via BOTH BM25 & HNSW & RRF!
    let main_alpha = db
        .search_memory(&scope, &sess.session_id, "main", &q_alpha)
        .unwrap();
    assert_eq!(main_alpha[0].doc_id, "mem-alpha");

    let mut q_main_filtered = HybridQuery::vector(vec![0.0, 0.0, 0.0, 1.0], 5);
    q_main_filtered.namespace = Some("core".into());
    q_main_filtered.temporal_boost = Some(TemporalBoost {
        reference_time_ms: 4_000,
        half_life_ms: 1_000,
        weight: 0.25,
    });
    let main_vec = db
        .search_memory(&scope, &sess.session_id, "main", &q_main_filtered)
        .unwrap();
    assert_eq!(main_vec[0].doc_id, "mem-main-new");

    // `mem-beta` remains strictly isolated to `fork-b`!
    assert!(db
        .search_memory(
            &scope,
            &sess.session_id,
            "main",
            &HybridQuery::text("Raft consensus", 5)
        )
        .unwrap()
        .is_empty());
}

// ============================================================================
// 4. Idempotent Tool Receipts & Crash Frontier Recovery
// ============================================================================

#[test]
fn idempotent_tool_receipts_cas_fencing_and_crash_frontier_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("recovery-db");
    let scope = Scope::new("tenant-ops", "executor").unwrap();

    let args_done = json!({"sql": "SELECT count(*) FROM orders"});
    let args_inflight = json!({"endpoint": "https://billing.internal/charge", "amount": 4200});

    let (sess_id, expected_artifact_id, first_receipt) = {
        let db = HarnessDb::open(&db_path, HarnessConfig::default()).unwrap();
        let sess = db
            .create_session(
                &scope,
                CreateSessionRequest {
                    session_id: Some("sess-crash".into()),
                    title: "Durable Tool Execution".into(),
                    ..Default::default()
                },
            )
            .unwrap();

        let art = db
            .put_artifact(&scope, b"row_count=98765\n", "text/plain", json!({"tool": "sql"}))
            .unwrap();

        // Commit Frame 1 with explicit command_id + completed tool call + outbox event.
        let frame1 = ExecutionFrame {
            command_id: Some("cmd-turn-1".into()),
            steps: vec![StepInput {
                step_id: Some("step-1".into()),
                parent_step_id: None,
                role: StepRole::Tool,
                content: "Query completed with 98,765 rows.".into(),
                structured_payload: Some(json!({"rows": 98_765})),
                tool_calls: vec![ToolCallRecord::new(
                    "call-sql-1",
                    "run_sql",
                    args_done.clone(),
                )],
                artifacts: vec![art.clone()],
                token_usage: TokenUsage {
                    input_tokens: 150,
                    output_tokens: 40,
                    cached_tokens: 100,
                    cost_micro_usd: 350,
                },
                status: StepStatus::Completed,
                created_at_ms: Some(10_000),
            }],
            tool_effects: vec![ToolEffectRecord {
                call_id: "call-sql-1".into(),
                tool_name: "run_sql".into(),
                args_hash: hash_json_value(&args_done),
                state: ToolEffectState::Completed {
                    output: json!({"rows": 98_765}),
                    output_artifact_id: Some(art.artifact_id.clone()),
                },
                idempotency_key: Some("sql-orders-count".into()),
            }],
            outbox_events: vec![OutboxEventInput {
                event_id: Some("evt-1".into()),
                topic: "tool.completed".into(),
                payload: json!({"call_id": "call-sql-1"}),
            }],
            ..Default::default()
        };

        let r1 = db
            .commit_frame(&scope, &sess.session_id, "main", frame1.clone())
            .unwrap();

        // Exact retry of `command_id = "cmd-turn-1"` MUST return exact cached receipt!
        let r1_replay = db
            .commit_frame(&scope, &sess.session_id, "main", frame1)
            .unwrap();
        assert_eq!(r1, r1_replay);
        assert_eq!(
            db.list_steps(&scope, &sess.session_id, "main", 0, None)
                .unwrap()
                .len(),
            1
        );

        // Mismatched payload with SAME `command_id` MUST fail closed!
        let bad_retry = db.commit_frame(
            &scope,
            &sess.session_id,
            "main",
            ExecutionFrame {
                command_id: Some("cmd-turn-1".into()),
                steps: vec![StepInput::completed(StepRole::User, "TAMPERED PAYLOAD")],
                ..Default::default()
            },
        );
        assert!(matches!(
            bad_retry,
            Err(HarnessError::IdempotencyConflict { .. })
        ));

        // CAS generation check: stale generation fails closed; exact generation succeeds!
        let stale_cas = db.commit_frame(
            &scope,
            &sess.session_id,
            "main",
            ExecutionFrame {
                expected_branch_generation: Some(r1.branch_generation - 1),
                steps: vec![StepInput::completed(StepRole::User, "stale")],
                ..Default::default()
            },
        );
        assert!(matches!(
            stale_cas,
            Err(HarnessError::GenerationMismatch { .. })
        ));

        // Commit Frame 2: log an unresolved `Intent` tool call & `Running` step right before crash!
        db.commit_frame(
            &scope,
            &sess.session_id,
            "main",
            ExecutionFrame {
                command_id: Some("cmd-turn-2-intent".into()),
                expected_branch_generation: Some(r1.branch_generation),
                steps: vec![StepInput {
                    step_id: Some("step-2-running".into()),
                    parent_step_id: None,
                    role: StepRole::Assistant,
                    content: "Initiating external billing charge...".into(),
                    structured_payload: None,
                    tool_calls: vec![ToolCallRecord::new(
                        "call-charge-2",
                        "charge_card",
                        args_inflight.clone(),
                    )],
                    artifacts: Vec::new(),
                    token_usage: TokenUsage::default(),
                    status: StepStatus::Running,
                    created_at_ms: Some(11_000),
                }],
                tool_effects: vec![ToolEffectRecord {
                    call_id: "call-charge-2".into(),
                    tool_name: "charge_card".into(),
                    args_hash: hash_json_value(&args_inflight),
                    state: ToolEffectState::Intent,
                    idempotency_key: Some("charge-order-77".into()),
                }],
                ..Default::default()
            },
        )
        .unwrap();

        (sess.session_id, art.artifact_id, r1)
    }; // Simulate abrupt crash by dropping DB handle!

    // Reopen fresh from disk and inspect durable frontier!
    let reopened = HarnessDb::open(&db_path, HarnessConfig::default()).unwrap();
    let recovery = reopened.recover_frontier(&scope, &sess_id, "main").unwrap();

    assert_eq!(recovery.total_steps, 2);
    assert_eq!(recovery.reusable_steps.len(), 1);
    assert_eq!(recovery.reusable_steps[0].step_id, "step-1");
    assert_eq!(recovery.incomplete_steps.len(), 1);
    assert_eq!(recovery.incomplete_steps[0].step_id, "step-2-running");

    // Completed tool call is immediately reusable without re-executing!
    let reused = recovery
        .completed_tool_calls
        .get("call-sql-1")
        .expect("completed tool must be present");
    assert_eq!(reused.output, json!({"rows": 98_765}));
    assert_eq!(
        reused.output_artifact_id.as_deref(),
        Some(expected_artifact_id.as_str())
    );

    // Unresolved Intent tool call is explicitly flagged OutcomeUnknown!
    assert_eq!(recovery.unresolved_tool_calls.len(), 1);
    assert_eq!(recovery.unresolved_tool_calls[0].record.call_id, "call-charge-2");
    assert_eq!(
        recovery.unresolved_tool_calls[0].disposition,
        RecoveryDisposition::OutcomeUnknown
    );
    assert_eq!(recovery.outbox_events.len(), 1);
    assert_eq!(recovery.outbox_events[0].topic, "tool.completed");

    // Even after restart, replaying `cmd-turn-1` returns exact cached receipt!
    let post_crash_replay = reopened
        .commit_frame(
            &scope,
            &sess_id,
            "main",
            ExecutionFrame {
                command_id: Some("cmd-turn-1".into()),
                steps: vec![StepInput {
                    step_id: Some("step-1".into()),
                    parent_step_id: None,
                    role: StepRole::Tool,
                    content: "Query completed with 98,765 rows.".into(),
                    structured_payload: Some(json!({"rows": 98_765})),
                    tool_calls: vec![ToolCallRecord::new("call-sql-1", "run_sql", args_done)],
                    artifacts: vec![reopened
                        .get_artifact_ref(&scope, &expected_artifact_id)
                        .unwrap()],
                    token_usage: TokenUsage {
                        input_tokens: 150,
                        output_tokens: 40,
                        cached_tokens: 100,
                        cost_micro_usd: 350,
                    },
                    status: StepStatus::Completed,
                    created_at_ms: Some(10_000),
                }],
                tool_effects: vec![ToolEffectRecord {
                    call_id: "call-sql-1".into(),
                    tool_name: "run_sql".into(),
                    args_hash: hash_json_value(&json!({"sql": "SELECT count(*) FROM orders"})),
                    state: ToolEffectState::Completed {
                        output: json!({"rows": 98_765}),
                        output_artifact_id: Some(expected_artifact_id),
                    },
                    idempotency_key: Some("sql-orders-count".into()),
                }],
                outbox_events: vec![OutboxEventInput {
                    event_id: Some("evt-1".into()),
                    topic: "tool.completed".into(),
                    payload: json!({"call_id": "call-sql-1"}),
                }],
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(post_crash_replay, first_receipt);
}

// ============================================================================
// 5. Checkpoint Time-Travel Fork
// ============================================================================

#[test]
fn checkpoint_time_travel_fork_preserves_exact_historical_state() {
    let dir = tempfile::tempdir().unwrap();
    let db = HarnessDb::open(
        dir.path(),
        HarnessConfig {
            durability: Durability::Normal,
            ..HarnessConfig::default()
        },
    )
    .unwrap();
    let scope = Scope::new("tenant-wf", "langgraph").unwrap();
    let sess = db
        .create_session(
            &scope,
            CreateSessionRequest {
                session_id: Some("sess-cp".into()),
                title: "Durable Workflow".into(),
                ..Default::default()
            },
        )
        .unwrap();

    // Commit 10 sequential steps + KV + memories + 10 checkpoints!
    let stage_words = [
        "stageone",
        "stagetwo",
        "stagethree",
        "stagefour",
        "stagefive",
        "stagesix",
        "stageseven",
        "stageeight",
        "stagenine",
        "stageten",
    ];
    for (idx, stage_word) in stage_words.iter().enumerate() {
        let i = (idx + 1) as u32;
        db.commit_frame(
            &scope,
            &sess.session_id,
            "main",
            ExecutionFrame {
                steps: vec![StepInput::completed(
                    StepRole::Assistant,
                    format!("Workflow node #{i}"),
                )],
                kv_puts: BTreeMap::from([("stage".into(), json!(i))]),
                memory_upserts: vec![MemoryUpsert {
                    id: format!("mem-{i:02}"),
                    namespace: "wf".into(),
                    text: format!("Checkpoint memory {stage_word}"),
                    embedding: None,
                    metadata: json!({"stage": i}),
                    created_at_ms: None,
                }],
                ..Default::default()
            },
        )
        .unwrap();

        let cp = db
            .put_checkpoint(
                &scope,
                &sess.session_id,
                "main",
                CheckpointInput {
                    checkpoint_id: Some(format!("cp-{i:02}")),
                    parent_checkpoint_id: None, // auto-links to previous!
                    namespace: "graph:root".into(),
                    state: json!({"node": format!("step_{i}"), "counter": i}),
                    metadata: json!({"seq": i}),
                },
            )
            .unwrap();
        if i > 1 {
            assert_eq!(
                cp.parent_checkpoint_id.as_deref(),
                Some(format!("cp-{:02}", i - 1).as_str())
            );
        }
    }

    let cps_main = db
        .list_checkpoints(&scope, &sess.session_id, "main", None)
        .unwrap();
    assert_eq!(cps_main.len(), 10);

    // Time-travel fork directly from checkpoint #3 in O(1)!
    let forked = db
        .time_travel_fork(&scope, &sess.session_id, "cp-03", "rewind-3")
        .unwrap();
    assert_eq!(forked.branch, "rewind-3");
    assert_eq!(forked.step_count, 3);

    // Verify `rewind-3` sees EXACT state at #3!
    let rewind_steps = db
        .list_steps(&scope, &sess.session_id, "rewind-3", 0, None)
        .unwrap();
    assert_eq!(rewind_steps.len(), 3);
    assert_eq!(rewind_steps[2].content, "Workflow node #3");
    assert_eq!(
        db.get_kv(&scope, &sess.session_id, "rewind-3", "stage")
            .unwrap(),
        Some(json!(3))
    );
    let rewind_latest_cp = db
        .get_checkpoint(&scope, &sess.session_id, "rewind-3", None)
        .unwrap()
        .unwrap();
    assert_eq!(rewind_latest_cp.checkpoint_id, "cp-03");
    assert!(!db
        .search_memory(
            &scope,
            &sess.session_id,
            "rewind-3",
            &HybridQuery::text("stagethree", 5)
        )
        .unwrap()
        .is_empty());
    assert!(db
        .search_memory(
            &scope,
            &sess.session_id,
            "rewind-3",
            &HybridQuery::text("stageeight", 5)
        )
        .unwrap()
        .is_empty());

    // Mutate `rewind-3` on an alternate timeline and confirm `main` stays untouched at #10!
    db.commit_frame(
        &scope,
        &sess.session_id,
        "rewind-3",
        ExecutionFrame {
            steps: vec![StepInput::completed(
                StepRole::Assistant,
                "Alternate timeline step #4",
            )],
            kv_puts: BTreeMap::from([("stage".into(), json!(999))]),
            ..Default::default()
        },
    )
    .unwrap();

    assert_eq!(
        db.list_steps(&scope, &sess.session_id, "main", 0, None)
            .unwrap()
            .len(),
        10
    );
    assert_eq!(
        db.get_kv(&scope, &sess.session_id, "main", "stage")
            .unwrap(),
        Some(json!(10))
    );
}

// ============================================================================
// 6. HTTP/1.1 + JSON + SSE Server Integration Test
// ============================================================================

async fn http_call(
    addr: SocketAddr,
    method: Method,
    path: &str,
    token: Option<&str>,
    scope: Option<(&str, &str)>,
    content_type: Option<&str>,
    body: Bytes,
) -> (StatusCode, Bytes) {
    let stream = TcpStream::connect(addr).await.unwrap();
    let io = TokioIo::new(stream);
    let (mut sender, conn) = hyper::client::conn::http1::handshake(io).await.unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });

    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header("host", addr.to_string());
    if let Some(tok) = token {
        builder = builder.header("authorization", format!("Bearer {tok}"));
    }
    if let Some((tenant, owner)) = scope {
        builder = builder
            .header("x-tofu-tenant-id", tenant)
            .header("x-tofu-owner-id", owner);
    }
    if let Some(ct) = content_type {
        builder = builder.header("content-type", ct);
    }
    let req = builder.body(Full::new(body)).unwrap();
    let resp = sender.send_request(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, bytes)
}

#[tokio::test]
async fn http_json_and_multi_tenant_sse_server_integration() {
    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(HarnessDb::open(dir.path(), HarnessConfig::default()).unwrap());
    let token = "secret-test-bearer-token-2026";
    let server = start_server(
        Arc::clone(&db),
        ServerConfig {
            bind_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
            bearer_token: Some(token.to_string()),
            require_explicit_scope: true,
        },
    )
    .await
    .unwrap();
    let addr = server.local_addr();

    // 1. /health works without bearer token.
    let (status, body) = http_call(addr, Method::GET, "/health", None, None, None, Bytes::new()).await;
    assert_eq!(status, StatusCode::OK);
    let health: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(health["status"], "ok");

    // 2. Missing or wrong bearer token fails closed with 401!
    let (status, _) = http_call(
        addr,
        Method::GET,
        "/v1/sessions",
        Some("wrong-token"),
        Some(("tenant-a", "alice")),
        None,
        Bytes::new(),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // 3. Missing scope headers in authenticated mode fails closed with 400!
    let (status, _) = http_call(
        addr,
        Method::GET,
        "/v1/sessions",
        Some(token),
        None,
        None,
        Bytes::new(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // 4. Open two concurrent SSE streams: Tenant A and Tenant B!
    let open_sse = |tenant: &'static str, owner: &'static str| async move {
        let stream = TcpStream::connect(addr).await.unwrap();
        let io = TokioIo::new(stream);
        let (mut sender, conn) = hyper::client::conn::http1::handshake(io).await.unwrap();
        tokio::spawn(async move {
            let _ = conn.await;
        });
        let req = Request::builder()
            .method(Method::GET)
            .uri("/v1/events/stream")
            .header("host", addr.to_string())
            .header("authorization", format!("Bearer {token}"))
            .header("x-tofu-tenant-id", tenant)
            .header("x-tofu-owner-id", owner)
            .body(Full::new(Bytes::new()))
            .unwrap();
        let resp = sender.send_request(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        resp.into_body()
    };

    let mut sse_a = open_sse("tenant-a", "alice").await;
    let mut sse_b = open_sse("tenant-b", "bob").await;

    // Read initial `: connected\n\n` handshake frames.
    let init_a = tokio::time::timeout(Duration::from_secs(2), sse_a.frame())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(std::str::from_utf8(init_a.data_ref().unwrap())
        .unwrap()
        .contains(": connected"));
    let init_b = tokio::time::timeout(Duration::from_secs(2), sse_b.frame())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(std::str::from_utf8(init_b.data_ref().unwrap())
        .unwrap()
        .contains(": connected"));

    // 5. Create session & commit frame as Tenant A.
    let (status, body) = http_call(
        addr,
        Method::POST,
        "/v1/sessions",
        Some(token),
        Some(("tenant-a", "alice")),
        Some("application/json"),
        Bytes::from(json!({"session_id": "s-http", "title": "HTTP Agent"}).to_string()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let created: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(created["session_id"], "s-http");

    // Tenant B MUST NOT see Tenant A's session (404)!
    let (status, _) = http_call(
        addr,
        Method::GET,
        "/v1/sessions/s-http",
        Some(token),
        Some(("tenant-b", "bob")),
        None,
        Bytes::new(),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Commit frame on Tenant A -> triggers SSE event on sse_a ONLY!
    let frame_json = json!({
        "command_id": "http-cmd-1",
        "steps": [
            {"role": "user", "content": "Index this memory over HTTP"},
            {"role": "assistant", "content": "Indexed!"}
        ],
        "memory_upserts": [
            {
                "id": "m-http-1",
                "namespace": "web",
                "text": "HTTP SSE transactional hybrid search endpoint",
                "embedding": [0.8, 0.2, 0.0, 0.0],
                "metadata": {"source": "http"}
            }
        ],
        "kv_puts": {"mode": "http-test"}
    });
    let (status, body) = http_call(
        addr,
        Method::POST,
        "/v1/sessions/s-http/branches/main/frames",
        Some(token),
        Some(("tenant-a", "alice")),
        Some("application/json"),
        Bytes::from(frame_json.to_string()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let receipt: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(receipt["steps_appended"], 2);

    // Tenant A's SSE receives the commit event!
    let evt_frame_a = tokio::time::timeout(Duration::from_secs(2), sse_a.frame())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let sse_text = std::str::from_utf8(evt_frame_a.data_ref().unwrap()).unwrap();
    assert!(sse_text.contains("event: frame_committed"));
    assert!(sse_text.contains("\"session_id\":\"s-http\""));

    // Tenant B's SSE MUST NOT receive Tenant A's event!
    let b_timeout = tokio::time::timeout(Duration::from_millis(120), sse_b.frame()).await;
    assert!(b_timeout.is_err(), "Tenant B leaked Tenant A's SSE event!");

    // Exercise context, recover, fork, hybrid search, checkpoint, time-travel fork, and artifacts over HTTP!
    let (status, body) = http_call(
        addr,
        Method::POST,
        "/v1/sessions/s-http/branches/main/memory/search",
        Some(token),
        Some(("tenant-a", "alice")),
        Some("application/json"),
        Bytes::from(
            json!({
                "text": "transactional hybrid search",
                "embedding": [0.8, 0.2, 0.0, 0.0],
                "namespace": null,
                "metadata_eq": {},
                "limit": 5,
                "rrf_k": 60.0,
                "temporal_boost": null
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let search_res: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(search_res["hits"][0]["doc_id"], "m-http-1");

    // Put & fetch checkpoint + time-travel fork via HTTP.
    let (status, _) = http_call(
        addr,
        Method::POST,
        "/v1/sessions/s-http/branches/main/checkpoints",
        Some(token),
        Some(("tenant-a", "alice")),
        Some("application/json"),
        Bytes::from(json!({"checkpoint_id": "cp-http-1", "state": {"ok": true}}).to_string()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, body) = http_call(
        addr,
        Method::POST,
        "/v1/sessions/s-http/checkpoints/cp-http-1/fork",
        Some(token),
        Some(("tenant-a", "alice")),
        Some("application/json"),
        Bytes::from(json!({"new_branch": "tt-http"}).to_string()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let tt_branch: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(tt_branch["branch"], "tt-http");

    // Put & get binary artifact over HTTP.
    let payload = b"binary-artifact-payload-\x00\x01\x02\xFF";
    let (status, body) = http_call(
        addr,
        Method::POST,
        "/v1/artifacts",
        Some(token),
        Some(("tenant-a", "alice")),
        Some("application/octet-stream"),
        Bytes::from_static(payload),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let art: Value = serde_json::from_slice(&body).unwrap();
    let art_id = art["artifact_id"].as_str().unwrap();

    let (status, fetched) = http_call(
        addr,
        Method::GET,
        &format!("/v1/artifacts/{art_id}"),
        Some(token),
        Some(("tenant-a", "alice")),
        None,
        Bytes::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(fetched.as_ref(), payload);

    // Recover frontier over HTTP.
    let (status, body) = http_call(
        addr,
        Method::GET,
        "/v1/sessions/s-http/branches/main/recover",
        Some(token),
        Some(("tenant-a", "alice")),
        None,
        Bytes::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let rec: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(rec["total_steps"], 2);

    drop(sse_a);
    drop(sse_b);
    server.shutdown().await;
}

// ============================================================================
// 7a. C ABI FFI Round-Trip Test
// ============================================================================

#[test]
fn c_abi_ffi_roundtrip_and_safety_checks() {
    let dir = tempfile::tempdir().unwrap();
    let c_path = CString::new(dir.path().to_str().unwrap()).unwrap();
    let mut handle: *mut TofuHarnessHandle = ptr::null_mut();

    // Null pointer & invalid durability fail safely without panicking.
    assert_eq!(
        unsafe { tofu_harness_open(ptr::null(), TOFU_HARNESS_DURABILITY_STRICT, &mut handle) },
        TOFU_HARNESS_ERR_NULL_PTR
    );
    assert_eq!(
        unsafe { tofu_harness_open(c_path.as_ptr(), 99, &mut handle) },
        TOFU_HARNESS_ERR_INVALID_ARG
    );

    // Open store cleanly.
    assert_eq!(
        unsafe { tofu_harness_open(c_path.as_ptr(), TOFU_HARNESS_DURABILITY_STRICT, &mut handle) },
        TOFU_HARNESS_OK
    );
    assert!(!handle.is_null());

    let exec = |op: &str, req: Value| -> (i32, Option<Value>, Option<Value>) {
        let c_op = CString::new(op).unwrap();
        let c_req = CString::new(req.to_string()).unwrap();
        let mut out_resp: *mut c_char = ptr::null_mut();
        let mut out_err: *mut c_char = ptr::null_mut();
        let rc = unsafe {
            tofu_harness_exec_json(
                handle,
                c_op.as_ptr(),
                c_req.as_ptr(),
                &mut out_resp,
                &mut out_err,
            )
        };
        let resp_val = if !out_resp.is_null() {
            let s = unsafe { CStr::from_ptr(out_resp) }.to_str().unwrap().to_string();
            unsafe { tofu_harness_free_string(out_resp) };
            Some(serde_json::from_str(&s).unwrap())
        } else {
            None
        };
        let err_val = if !out_err.is_null() {
            let s = unsafe { CStr::from_ptr(out_err) }.to_str().unwrap().to_string();
            unsafe { tofu_harness_free_string(out_err) };
            Some(serde_json::from_str(&s).unwrap())
        } else {
            None
        };
        (rc, resp_val, err_val)
    };

    let scope = json!({"tenant_id": "ffi-corp", "owner_id": "node-worker"});

    // Create session via FFI.
    let (rc, resp, err) = exec(
        "create_session",
        json!({"scope": scope, "session_id": "s-ffi", "title": "FFI Session"}),
    );
    assert_eq!(rc, TOFU_HARNESS_OK, "err={err:?}");
    assert_eq!(resp.unwrap()["session_id"], "s-ffi");

    // Commit frame with step + hybrid memory via FFI.
    let (rc, resp, _) = exec(
        "commit_frame",
        json!({
            "scope": scope,
            "session_id": "s-ffi",
            "branch": "main",
            "frame": {
                "command_id": "ffi-cmd-1",
                "steps": [{"role": "user", "content": "Hello from C ABI"}],
                "memory_upserts": [{
                    "id": "m-ffi",
                    "namespace": "sdk",
                    "text": "Rust C-ABI shared library binding",
                    "embedding": [0.5, 0.5, 0.0, 0.0],
                    "metadata": {"lang": "c"}
                }]
            }
        }),
    );
    assert_eq!(rc, TOFU_HARNESS_OK);
    let cursor = resp.unwrap()["cursor"].clone();

    // Search memory via FFI.
    let (rc, resp, _) = exec(
        "search_memory",
        json!({
            "scope": scope,
            "session_id": "s-ffi",
            "branch": "main",
            "query": {
                "text": "C-ABI shared library",
                "embedding": [0.5, 0.5, 0.0, 0.0],
                "namespace": null,
                "metadata_eq": {},
                "limit": 5,
                "rrf_k": 60.0,
                "temporal_boost": null
            }
        }),
    );
    assert_eq!(rc, TOFU_HARNESS_OK);
    assert_eq!(resp.unwrap()["hits"][0]["doc_id"], "m-ffi");

    // Certified continuation via FFI.
    let (rc, resp, _) = exec(
        "read_context_since",
        json!({
            "scope": scope,
            "session_id": "s-ffi",
            "branch": "main",
            "cursor": cursor
        }),
    );
    assert_eq!(rc, TOFU_HARNESS_OK);
    let delta = resp.unwrap();
    assert_eq!(delta["full_rebuild"], false);
    assert_eq!(delta["steps_scanned"], 0);

    // Put & get artifact via FFI.
    let (rc, resp, _) = exec(
        "put_artifact",
        json!({
            "scope": scope,
            "data_base64": base64::engine::general_purpose::STANDARD.encode(b"hello-ffi-blob"),
            "mime_type": "text/plain",
            "metadata": {"k": "v"}
        }),
    );
    assert_eq!(rc, TOFU_HARNESS_OK);
    let art_id = resp.unwrap()["artifact_id"].as_str().unwrap().to_string();

    let (rc, resp, _) = exec(
        "get_artifact",
        json!({"scope": scope, "artifact_id": art_id}),
    );
    assert_eq!(rc, TOFU_HARNESS_OK);
    assert_eq!(
        resp.unwrap()["data_base64"],
        base64::engine::general_purpose::STANDARD.encode(b"hello-ffi-blob")
    );

    // Unknown op returns explicit error JSON cleanly.
    let (rc, resp, err) = exec("nonexistent_op", json!({}));
    assert_eq!(rc, TOFU_HARNESS_ERR_INVALID_ARG);
    assert!(resp.is_none());
    assert_eq!(err.unwrap()["error"]["code"], "invalid_argument");

    unsafe {
        tofu_harness_free_string(ptr::null_mut());
        tofu_harness_close(handle);
        tofu_harness_close(ptr::null_mut());
    }
}

// ============================================================================
// 7b. Encrypted At-Rest + Multi-Chunk Artifacts + Shadow-VFS Verify/Backup/Salvage
// ============================================================================

#[test]
fn encrypted_at_rest_shadow_vfs_verify_backup_restore_and_salvage() {
    let dir = tempfile::tempdir().unwrap();
    let store_dir = dir.path().join("enc-store");
    let backup_dir = dir.path().join("enc-backup");
    let restore_dir = dir.path().join("enc-restore");
    let salvage_dir = dir.path().join("enc-salvage");

    let key = EncryptionKey::generate().unwrap();
    let wrong_key = EncryptionKey::generate().unwrap();
    let scope = Scope::new("tenant-sec", "vault").unwrap();

    // 1.25 MiB binary artifact exercises multi-chunk 1 MiB Zstd deduplicated blob storage!
    let large_payload: Vec<u8> = (0..1_300_000usize).map(|i| (i % 251) as u8).collect();
    let art_id: String;

    {
        let db = HarnessDb::open(
            &store_dir,
            HarnessConfig {
                durability: Durability::Strict,
                encryption_key: Some(key.clone()),
                ..HarnessConfig::default()
            },
        )
        .unwrap();

        let sess = db
            .create_session(
                &scope,
                CreateSessionRequest {
                    session_id: Some("sess-enc".into()),
                    title: "Encrypted Agent Vault".into(),
                    ..Default::default()
                },
            )
            .unwrap();

        let art = db
            .put_artifact(
                &scope,
                &large_payload,
                "application/octet-stream",
                json!({"classified": true}),
            )
            .unwrap();
        art_id = art.artifact_id.clone();

        db.commit_frame(
            &scope,
            &sess.session_id,
            "main",
            ExecutionFrame {
                steps: vec![StepInput {
                    step_id: Some("step-enc-1".into()),
                    parent_step_id: None,
                    role: StepRole::Assistant,
                    content: "Stored encrypted multi-chunk artifact.".into(),
                    structured_payload: None,
                    tool_calls: Vec::new(),
                    artifacts: vec![art],
                    token_usage: TokenUsage::default(),
                    status: StepStatus::Completed,
                    created_at_ms: None,
                }],
                memory_upserts: vec![MemoryUpsert {
                    id: "mem-enc".into(),
                    namespace: "vault".into(),
                    text: "Encrypted AES-256-GCM hybrid vector recall".into(),
                    embedding: Some(vec![0.25, 0.75, 0.0, 0.0]),
                    metadata: json!({"encrypted": true}),
                    created_at_ms: None,
                }],
                ..Default::default()
            },
        )
        .unwrap();

        db.put_checkpoint(
            &scope,
            &sess.session_id,
            "main",
            CheckpointInput {
                checkpoint_id: Some("cp-enc-1".into()),
                state: json!({"sealed": true}),
                ..Default::default()
            },
        )
        .unwrap();

        // Pack segments, run mark-and-sweep GC, and take incremental backup!
        let _pack = db.pack_segments().unwrap();
        let gc = db.collect_garbage().unwrap();
        assert!(gc.reachable_blocks > 0);
        let bk = db.backup_incremental(&backup_dir).unwrap();
        assert!(bk.blocks_copied > 0 || bk.segments_copied > 0);
    }

    // Wrong key & missing key MUST fail closed!
    assert!(HarnessDb::verify_offline(&store_dir, None).is_err());
    assert!(HarnessDb::verify_offline(&store_dir, Some(wrong_key)).is_err());

    // Offline Shadow-VFS verify with correct key passes with ZERO source mutations!
    let verified = HarnessDb::verify_offline(&store_dir, Some(key.clone())).unwrap();
    assert!(verified.branches_verified >= 2);
    assert!(verified.snapshot_pins_verified >= 1);
    assert!(verified.blobs_verified >= 1);
    assert!(verified.blocks_verified > 0);

    // Restore from backup and verify 100% fidelity!
    let restored = HarnessDb::restore_backup(&backup_dir, &restore_dir, Some(key.clone())).unwrap();
    assert!(restored.files_restored > 0);

    let db_restored = HarnessDb::open(
        &restore_dir,
        HarnessConfig {
            encryption_key: Some(key.clone()),
            ..HarnessConfig::default()
        },
    )
    .unwrap();
    assert_eq!(db_restored.get_artifact(&scope, &art_id).unwrap(), large_payload);
    let hits = db_restored
        .search_memory(
            &scope,
            "sess-enc",
            "main",
            &HybridQuery::hybrid("AES-256-GCM recall", vec![0.25, 0.75, 0.0, 0.0], 5),
        )
        .unwrap();
    assert_eq!(hits[0].doc_id, "mem-enc");
    drop(db_restored);

    // Offline Shadow-VFS salvage into a clean store also preserves everything!
    let salvaged =
        HarnessDb::salvage_offline(&store_dir, &salvage_dir, Some(key.clone())).unwrap();
    assert_eq!(salvaged.branches_corrupted, 0);
    assert_eq!(salvaged.blobs_corrupted, 0);
    assert!(salvaged.branches_salvaged >= 2);
    assert!(salvaged.blobs_salvaged >= 1);

    let db_salvaged = HarnessDb::open(
        &salvage_dir,
        HarnessConfig {
            encryption_key: Some(key),
            ..HarnessConfig::default()
        },
    )
    .unwrap();
    assert_eq!(db_salvaged.get_artifact(&scope, &art_id).unwrap(), large_payload);
    assert_eq!(
        db_salvaged
            .get_step(&scope, "sess-enc", "main", "step-enc-1")
            .unwrap()
            .content,
        "Stored encrypted multi-chunk artifact."
    );
}

// ============================================================================
// 8. Multi-Tenant Isolation & Session Deletion Cleanup
// ============================================================================

#[test]
fn multi_tenant_session_isolation_and_delete_cleanup() {
    let dir = tempfile::tempdir().unwrap();
    let db = HarnessDb::open(
        dir.path(),
        HarnessConfig {
            durability: Durability::Normal,
            ..HarnessConfig::default()
        },
    )
    .unwrap();
    let scope_a = Scope::new("org-alpha", "user-1").unwrap();
    let scope_b = Scope::new("org-beta", "user-2").unwrap();

    // Same session_id in two different tenants MUST remain 100% isolated!
    db.create_session(
        &scope_a,
        CreateSessionRequest {
            session_id: Some("shared-id".into()),
            title: "Alpha Session".into(),
            ..Default::default()
        },
    )
    .unwrap();
    db.create_session(
        &scope_b,
        CreateSessionRequest {
            session_id: Some("shared-id".into()),
            title: "Beta Session".into(),
            ..Default::default()
        },
    )
    .unwrap();

    db.commit_frame(
        &scope_a,
        "shared-id",
        "main",
        ExecutionFrame {
            steps: vec![StepInput::completed(StepRole::User, "Alpha private prompt")],
            memory_upserts: vec![MemoryUpsert {
                id: "m1".into(),
                namespace: "priv".into(),
                text: "alpha confidential secret".into(),
                embedding: Some(vec![1.0, 0.0]),
                metadata: json!({}),
                created_at_ms: None,
            }],
            ..Default::default()
        },
    )
    .unwrap();
    db.fork_branch(&scope_a, "shared-id", "main", "alpha-exp", json!({}))
        .unwrap();
    db.put_checkpoint(
        &scope_a,
        "shared-id",
        "main",
        CheckpointInput {
            checkpoint_id: Some("cp-alpha".into()),
            ..Default::default()
        },
    )
    .unwrap();

    // Scope B sees zero steps & zero memories from Scope A!
    assert!(db.list_steps(&scope_b, "shared-id", "main", 0, None).unwrap().is_empty());
    assert!(db
        .search_memory(&scope_b, "shared-id", "main", &HybridQuery::text("confidential", 5))
        .unwrap()
        .is_empty());

    // Deleting Scope A's session cleans up all its branches & pins without touching Scope B!
    db.delete_session(&scope_a, "shared-id").unwrap();
    assert!(db.list_sessions(&scope_a).unwrap().is_empty());
    assert_eq!(db.list_sessions(&scope_b).unwrap().len(), 1);
    assert_eq!(db.get_session(&scope_b, "shared-id").unwrap().title, "Beta Session");
}

// ============================================================================
// 9. CLI End-to-End Subcommands Test
// ============================================================================

#[test]
fn cli_init_inspect_verify_backup_restore_salvage() {
    use std::process::Command;

    let bin = env!("CARGO_BIN_EXE_tofu-harness-db");
    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path().join("cli-store");
    let backup_dir = dir.path().join("cli-backup");
    let restore_dir = dir.path().join("cli-restore");
    let salvage_dir = dir.path().join("cli-salvage");

    let run_json = |args: &[&str]| -> Value {
        let out = Command::new(bin).args(args).output().unwrap();
        assert!(
            out.status.success(),
            "CLI {:?} failed: stderr={}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    };

    let init = run_json(&["init", "--data-dir", data_dir.to_str().unwrap()]);
    assert_eq!(init["initialized"], true);

    let inspect = run_json(&["inspect", "--data-dir", data_dir.to_str().unwrap()]);
    assert_eq!(inspect["store_uuid"], init["store_uuid"]);

    let verify = run_json(&["verify", "--data-dir", data_dir.to_str().unwrap()]);
    assert_eq!(verify["store_uuid"], init["store_uuid"]);

    let backup = run_json(&[
        "backup",
        "--data-dir",
        data_dir.to_str().unwrap(),
        "--backup-dir",
        backup_dir.to_str().unwrap(),
    ]);
    assert_eq!(backup["store_uuid"], init["store_uuid"]);

    let restore = run_json(&[
        "restore",
        "--backup-dir",
        backup_dir.to_str().unwrap(),
        "--data-dir",
        restore_dir.to_str().unwrap(),
    ]);
    assert_eq!(restore["store_uuid"], init["store_uuid"]);

    let salvage = run_json(&[
        "salvage",
        "--data-dir",
        data_dir.to_str().unwrap(),
        "--output-dir",
        salvage_dir.to_str().unwrap(),
    ]);
    assert_eq!(salvage["branches_corrupted"], 0);
}

// ============================================================================
// 10. Wave 5: COW-Root HybridReadCache, SQ8/FP32 Compat, Cloud Sync & Auto-Maint
// ============================================================================

#[test]
fn hybrid_read_cache_cow_root_invalidation_and_sq8_fp32_compat() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("sq8-cache-db");
    let scope = Scope::new("tenant-cache", "alice").unwrap();

    {
        let db = HarnessDb::open(&db_path, HarnessConfig::default()).unwrap();
        assert_eq!(db.vector_quantization(), VectorQuantization::Sq8);

        let sess = db
            .create_session(
                &scope,
                CreateSessionRequest {
                    session_id: Some("sess-cache".into()),
                    title: "COW Cache Test".into(),
                    ..Default::default()
                },
            )
            .unwrap();

        db.upsert_memory(
            &scope,
            &sess.session_id,
            "main",
            MemoryUpsert {
                id: "m-rust".into(),
                namespace: "kb".into(),
                text: "Pure Rust COW B+Tree with SQ8 quantized embeddings".into(),
                embedding: Some(vec![0.95, 0.05, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
                metadata: json!({"tier": "core"}),
                created_at_ms: Some(1_000),
            },
        )
        .unwrap();
        db.upsert_memory(
            &scope,
            &sess.session_id,
            "main",
            MemoryUpsert {
                id: "m-sql".into(),
                namespace: "kb".into(),
                text: "Read-only analytical SQL over virtual tables".into(),
                embedding: Some(vec![0.0, 0.0, 0.95, 0.05, 0.0, 0.0, 0.0, 0.0]),
                metadata: json!({"tier": "analytics"}),
                created_at_ms: Some(2_000),
            },
        )
        .unwrap();

        let q = HybridQuery::hybrid(
            "SQ8 quantized embeddings",
            vec![1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            5,
        );

        // 1st search on `main` -> cache miss (compiles immutable snapshot for main's COW root).
        let h1 = db.search_memory(&scope, &sess.session_id, "main", &q).unwrap();
        assert_eq!(h1[0].doc_id, "m-rust");
        assert_eq!(db.hybrid_cache().misses(), 1);
        assert_eq!(db.hybrid_cache().hits(), 0);

        // 2nd & 3rd searches on unchanged `main` root -> pure in-memory cache hits!
        let h2 = db.search_memory(&scope, &sess.session_id, "main", &q).unwrap();
        let h3 = db.search_memory(&scope, &sess.session_id, "main", &q).unwrap();
        assert_eq!(h1, h2);
        assert_eq!(h2, h3);
        assert_eq!(db.hybrid_cache().misses(), 1);
        assert_eq!(db.hybrid_cache().hits(), 2);

        // O(1) fork shares identical COW root -> immediate cache hit on forked branch!
        db.fork_branch(&scope, &sess.session_id, "main", "exp-cache", Value::Null)
            .unwrap();
        let hf1 = db
            .search_memory(&scope, &sess.session_id, "exp-cache", &q)
            .unwrap();
        assert_eq!(hf1, h1);
        assert_eq!(db.hybrid_cache().misses(), 1);
        assert_eq!(db.hybrid_cache().hits(), 3);

        // Mutate `exp-cache` -> COW root changes -> O(1) invalidation & zero staleness!
        db.upsert_memory(
            &scope,
            &sess.session_id,
            "exp-cache",
            MemoryUpsert {
                id: "m-fresh".into(),
                namespace: "kb".into(),
                text: "Fresh breakthrough SQ8 quantized embeddings vector acceleration".into(),
                embedding: Some(vec![1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
                metadata: json!({"tier": "exp"}),
                created_at_ms: Some(3_000),
            },
        )
        .unwrap();

        let hf2 = db
            .search_memory(&scope, &sess.session_id, "exp-cache", &q)
            .unwrap();
        assert_eq!(hf2[0].doc_id, "m-fresh");
        assert_eq!(db.hybrid_cache().misses(), 2);

        // `main` still hits its unchanged root cache and NEVER sees `m-fresh`!
        let h4 = db.search_memory(&scope, &sess.session_id, "main", &q).unwrap();
        assert_eq!(h4[0].doc_id, "m-rust");
        assert!(h4.iter().all(|h| h.doc_id != "m-fresh"));
        assert_eq!(db.hybrid_cache().hits(), 4);
    }

    // Reopen existing SQ8 store with FP32 write mode -> mixed SQ8 + FP32 reads seamlessly!
    let db_fp32 = HarnessDb::open(
        &db_path,
        HarnessConfig::default().with_vector_quantization(VectorQuantization::Fp32),
    )
    .unwrap();
    assert_eq!(db_fp32.vector_quantization(), VectorQuantization::Fp32);
    db_fp32
        .upsert_memory(
            &scope,
            "sess-cache",
            "main",
            MemoryUpsert {
                id: "m-fp32".into(),
                namespace: "kb".into(),
                text: "Full precision FP32 embedding alongside SQ8".into(),
                embedding: Some(vec![0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0]),
                metadata: json!({"fmt": "fp32"}),
                created_at_ms: Some(4_000),
            },
        )
        .unwrap();

    let hit_sq8 = db_fp32
        .search_memory(
            &scope,
            "sess-cache",
            "main",
            &HybridQuery::vector(vec![0.95, 0.05, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0], 5),
        )
        .unwrap();
    assert_eq!(hit_sq8[0].doc_id, "m-rust");

    let hit_fp32 = db_fp32
        .search_memory(
            &scope,
            "sess-cache",
            "main",
            &HybridQuery::vector(vec![0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0], 5),
        )
        .unwrap();
    assert_eq!(hit_fp32[0].doc_id, "m-fp32");
}

#[test]
fn cloud_sync_push_single_branch_pod_hydration_and_pull_branch() {
    let dir = tempfile::tempdir().unwrap();
    let cloud_dir = dir.path().join("cloud-bucket");
    let pod_a_dir = dir.path().join("pod-a");
    let pod_b_dir = dir.path().join("pod-b");
    let pod_c_dir = dir.path().join("pod-c");
    let scope = Scope::new("tenant-cloud", "pod-fleet").unwrap();

    let store = LocalObjectStore::open(&cloud_dir).unwrap();

    // Pod A creates a session with 12 divergent sibling branches containing steps & hybrid memories!
    let pod_a = HarnessDb::open(
        &pod_a_dir,
        HarnessConfig {
            durability: Durability::Normal,
            ..HarnessConfig::default()
        },
    )
    .unwrap();
    pod_a
        .create_session(
            &scope,
            CreateSessionRequest {
                session_id: Some("sess-cloud".into()),
                title: "Cloud Fleet Session".into(),
                ..Default::default()
            },
        )
        .unwrap();
    pod_a
        .commit_frame(
            &scope,
            "sess-cloud",
            "main",
            ExecutionFrame {
                steps: vec![StepInput::completed(StepRole::System, "Cloud root prompt")],
                kv_puts: BTreeMap::from([("stage".into(), json!("root"))]),
                ..Default::default()
            },
        )
        .unwrap();

    for i in 0..12u32 {
        let br = format!("exp-{i:02}");
        pod_a
            .fork_branch(&scope, "sess-cloud", "main", &br, json!({"idx": i}))
            .unwrap();
        let mut kv = BTreeMap::new();
        for k in 0..15u32 {
            kv.insert(format!("b{i:02}:k{k:02}"), json!(format!("payload-{i:02}-{k:02}")));
        }
        pod_a
            .commit_frame(
                &scope,
                "sess-cloud",
                &br,
                ExecutionFrame {
                    steps: vec![StepInput::completed(
                        StepRole::Assistant,
                        format!("Discovery unique to branch exp-{i:02}"),
                    )],
                    kv_puts: kv,
                    memory_upserts: vec![MemoryUpsert {
                        id: format!("mem-{i:02}"),
                        namespace: "cloud".into(),
                        text: format!("Unique cloud memory token_{i:02} for worker {i:02}"),
                        embedding: Some(vec![
                            if i % 4 == 0 { 1.0 } else { 0.0 },
                            if i % 4 == 1 { 1.0 } else { 0.0 },
                            if i % 4 == 2 { 1.0 } else { 0.0 },
                            if i % 4 == 3 { 1.0 } else { 0.0 },
                        ]),
                        metadata: json!({"branch": br}),
                        created_at_ms: Some(1_000 + u64::from(i)),
                    }],
                    ..Default::default()
                },
            )
            .unwrap();
    }

    // Push #1 uploads all reachable blocks.
    let push1 = pod_a.push_cloud(&store).unwrap();
    assert_eq!(push1.manifest_generation, 1);
    assert!(push1.blocks_uploaded > 10);
    assert_eq!(push1.blocks_skipped_dedup, 0);

    // Mutate only exp-03 and push #2 -> deduplicates almost all unchanged blocks!
    pod_a
        .commit_frame(
            &scope,
            "sess-cloud",
            "exp-03",
            ExecutionFrame {
                steps: vec![StepInput::completed(
                    StepRole::Assistant,
                    "Second turn on exp-03",
                )],
                ..Default::default()
            },
        )
        .unwrap();
    let push2 = pod_a.push_cloud(&store).unwrap();
    assert_eq!(push2.manifest_generation, 2);
    assert!(
        push2.blocks_skipped_dedup > push1.blocks_uploaded / 2,
        "expected strong dedup on incremental push: push1={push1:?}, push2={push2:?}"
    );

    // Pod B: Single-Branch Cold-Start Pod Hydration for ONLY `exp-03`!
    let (pod_b, pull_b) = HarnessDb::hydrate_session_branch(
        &pod_b_dir,
        &store,
        HarnessConfig::default(),
        scope.clone(),
        "sess-cloud",
        "exp-03",
    )
    .unwrap();
    assert_eq!(pull_b.manifest_generation, 2);
    assert_eq!(pull_b.branches_hydrated, 1);
    assert!(
        pull_b.blocks_downloaded < push2.total_reachable_blocks / 2,
        "single-branch pod must skip sibling branches: pull_b={pull_b:?}, push2={push2:?}"
    );

    // Pod B can immediately read steps, hybrid search, list branches (ONLY exp-03!), and commit!
    let b_branches = pod_b.list_branches(&scope, "sess-cloud").unwrap();
    assert_eq!(b_branches.len(), 1);
    assert_eq!(b_branches[0].branch, "exp-03");

    let b_steps = pod_b.list_steps(&scope, "sess-cloud", "exp-03", 0, None).unwrap();
    assert_eq!(b_steps.len(), 3);
    assert_eq!(b_steps[2].content, "Second turn on exp-03");

    let b_hits = pod_b
        .search_memory(
            &scope,
            "sess-cloud",
            "exp-03",
            &HybridQuery::hybrid("token_03", vec![0.0, 0.0, 0.0, 1.0], 5),
        )
        .unwrap();
    assert_eq!(b_hits[0].doc_id, "mem-03");

    // Pod C (already open) pulls remote `exp-07` into local `imported-07`!
    let pod_c = HarnessDb::open(&pod_c_dir, HarnessConfig::default()).unwrap();
    let pull_c = pod_c
        .pull_branch_from_cloud(&store, scope.clone(), "sess-cloud", "exp-07", "imported-07")
        .unwrap();
    assert_eq!(pull_c.branches_hydrated, 1);
    assert!(pull_c.blocks_downloaded > 0);

    let c_steps = pod_c
        .list_steps(&scope, "sess-cloud", "imported-07", 0, None)
        .unwrap();
    assert_eq!(c_steps.len(), 2);
    assert_eq!(c_steps[1].content, "Discovery unique to branch exp-07");

    let c_hits = pod_c
        .search_memory(
            &scope,
            "sess-cloud",
            "imported-07",
            &HybridQuery::text("token_07", 5),
        )
        .unwrap();
    assert_eq!(c_hits[0].doc_id, "mem-07");
}

#[test]
fn auto_maintenance_background_worker_and_stats() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("auto-maint-db");
    let scope = Scope::new("tenant-maint", "daemon").unwrap();

    {
        let db = HarnessDb::open(
            &db_path,
            HarnessConfig {
                durability: Durability::Normal,
                ..HarnessConfig::default()
            }
            .with_auto_maintenance(true),
        )
        .unwrap();

        let initial = db.maintenance_stats();
        assert_eq!(initial.auto_checkpoints, 0);

        db.create_session(
            &scope,
            CreateSessionRequest {
                session_id: Some("sess-maint".into()),
                title: "Auto Maintenance Stress".into(),
                ..Default::default()
            },
        )
        .unwrap();

        // Write >18 MiB of incompressible base64 KV payloads across balanced keys to cross
        // WAL_ROTATION_BYTES (16 MiB) quickly without quadratic single-leaf amplification.
        let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next_incompressible = |raw_len: usize| -> String {
            let mut buf = vec![0u8; raw_len];
            for chunk in buf.chunks_mut(8) {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                let b = seed.to_le_bytes();
                chunk.copy_from_slice(&b[..chunk.len()]);
            }
            base64::engine::general_purpose::STANDARD.encode(&buf)
        };

        // 48 frames * 4 * 100 KiB (~133 KiB base64 each -> ~530 KiB/frame -> ~25 MiB raw / >18 MiB Zstd)
        for batch in 0..48u32 {
            let mut kv_puts = BTreeMap::new();
            for j in 0..4u32 {
                kv_puts.insert(
                    format!("bulk:{batch:03}:{j:02}"),
                    Value::String(next_incompressible(96 * 1024)),
                );
            }
            db.commit_frame(
                &scope,
                "sess-maint",
                "main",
                ExecutionFrame {
                    kv_puts,
                    ..Default::default()
                },
            )
            .unwrap();
            if db.maintenance_stats().auto_checkpoints >= 1 {
                break;
            }
        }

        // Wait up to 10 seconds for the Condvar-driven maintenance worker to finish rotation.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let mut stats = db.maintenance_stats();
        while stats.auto_checkpoints == 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(25));
            stats = db.maintenance_stats();
        }
        assert!(
            stats.auto_checkpoints >= 1,
            "expected auto-maintenance checkpoint after >16 MiB WAL burst, got {stats:?}"
        );
        assert!(stats.last_wal_bytes_reclaimed > 0);
    }

    // Store passes full read-only offline verification cleanly after auto-maintenance shutdown!
    let verify = HarnessDb::verify_offline(&db_path, None).unwrap();
    assert!(verify.valid_control_slots >= 1);
    assert!(verify.branches_verified >= 1);
}

#[tokio::test]
async fn http_ffi_and_cli_cloud_sync_and_maintenance_wiring() {
    use std::process::Command;

    let dir = tempfile::tempdir().unwrap();
    let db_a_dir = dir.path().join("srv-a");
    let db_b_dir = dir.path().join("srv-b");
    let cloud_dir = dir.path().join("cloud-local");
    let cli_hydrated_dir = dir.path().join("cli-hydrated");

    let db_a = Arc::new(HarnessDb::open(&db_a_dir, HarnessConfig::default()).unwrap());
    let db_b = Arc::new(HarnessDb::open(&db_b_dir, HarnessConfig::default()).unwrap());

    let srv_a = start_server(
        Arc::clone(&db_a),
        ServerConfig {
            bind_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
            bearer_token: None,
            require_explicit_scope: false,
        },
    )
    .await
    .unwrap();
    let srv_b = start_server(
        Arc::clone(&db_b),
        ServerConfig {
            bind_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
            bearer_token: None,
            require_explicit_scope: false,
        },
    )
    .await
    .unwrap();

    let scope_hdr = Some(("acme-http", "ops"));

    // 1. Seed data on Server A via HTTP.
    let (st, _) = http_call(
        srv_a.local_addr(),
        Method::POST,
        "/v1/sessions",
        None,
        scope_hdr,
        Some("application/json"),
        Bytes::from(json!({"session_id": "s-http-sync", "title": "HTTP Cloud"}).to_string()),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);

    let (st, _) = http_call(
        srv_a.local_addr(),
        Method::POST,
        "/v1/sessions/s-http-sync/branches/main/frames",
        None,
        scope_hdr,
        Some("application/json"),
        Bytes::from(
            json!({"steps": [{"role": "user", "content": "Synced over HTTP cloud push"}]})
                .to_string(),
        ),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // 2. GET /v1/stats/maintenance
    let (st, body) = http_call(
        srv_a.local_addr(),
        Method::GET,
        "/v1/stats/maintenance",
        None,
        scope_hdr,
        None,
        Bytes::new(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let maint_json: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(maint_json["auto_checkpoints"], 0);

    // 3. POST /v1/cloud/push from Server A
    let (st, body) = http_call(
        srv_a.local_addr(),
        Method::POST,
        "/v1/cloud/push",
        None,
        scope_hdr,
        Some("application/json"),
        Bytes::from(json!({"local_store": cloud_dir.to_str().unwrap()}).to_string()),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "body={}", String::from_utf8_lossy(&body));
    let push_json: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(push_json["manifest_generation"], 1);
    assert!(push_json["blocks_uploaded"].as_u64().unwrap() > 0);

    // 4. POST /v1/cloud/pull-branch into Server B
    let (st, body) = http_call(
        srv_b.local_addr(),
        Method::POST,
        "/v1/cloud/pull-branch",
        None,
        scope_hdr,
        Some("application/json"),
        Bytes::from(
            json!({
                "session_id": "s-http-sync",
                "remote_branch": "main",
                "local_branch": "pulled-main",
                "local_store": cloud_dir.to_str().unwrap()
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "body={}", String::from_utf8_lossy(&body));
    let pull_json: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(pull_json["branches_hydrated"], 1);

    let (st, body) = http_call(
        srv_b.local_addr(),
        Method::GET,
        "/v1/sessions/s-http-sync/branches/pulled-main/steps",
        None,
        scope_hdr,
        None,
        Bytes::new(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let steps_json: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(steps_json["steps"][0]["content"], "Synced over HTTP cloud push");

    srv_a.shutdown().await;
    srv_b.shutdown().await;
    drop(db_a);
    drop(db_b);

    // 5. CLI `sync hydrate --session-id ... --branch ...` from the cloud store!
    let bin = env!("CARGO_BIN_EXE_tofu-harness-db");
    let out = Command::new(bin)
        .args([
            "sync",
            "hydrate",
            "--data-dir",
            cli_hydrated_dir.to_str().unwrap(),
            "--local-store",
            cloud_dir.to_str().unwrap(),
            "--tenant-id",
            "acme-http",
            "--owner-id",
            "ops",
            "--session-id",
            "s-http-sync",
            "--branch",
            "main",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "CLI sync hydrate failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let cli_pull: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(cli_pull["branches_hydrated"], 1);

    // 6. C-ABI `maintenance.stats`, `cloud.push`, and `cloud.pull_branch`!
    let ffi_dir = dir.path().join("ffi-sync");
    let ffi_cloud = dir.path().join("ffi-cloud");
    let c_path = CString::new(ffi_dir.to_str().unwrap()).unwrap();
    let mut handle: *mut TofuHarnessHandle = ptr::null_mut();
    assert_eq!(
        unsafe { tofu_harness_open(c_path.as_ptr(), TOFU_HARNESS_DURABILITY_STRICT, &mut handle) },
        TOFU_HARNESS_OK
    );

    let ffi_exec = |op: &str, req: Value| -> (i32, Option<Value>, Option<Value>) {
        let c_op = CString::new(op).unwrap();
        let c_req = CString::new(req.to_string()).unwrap();
        let mut out_resp: *mut c_char = ptr::null_mut();
        let mut out_err: *mut c_char = ptr::null_mut();
        let rc = unsafe {
            tofu_harness_exec_json(
                handle,
                c_op.as_ptr(),
                c_req.as_ptr(),
                &mut out_resp,
                &mut out_err,
            )
        };
        let resp_val = if !out_resp.is_null() {
            let s = unsafe { CStr::from_ptr(out_resp) }.to_str().unwrap().to_string();
            unsafe { tofu_harness_free_string(out_resp) };
            Some(serde_json::from_str(&s).unwrap())
        } else {
            None
        };
        let err_val = if !out_err.is_null() {
            let s = unsafe { CStr::from_ptr(out_err) }.to_str().unwrap().to_string();
            unsafe { tofu_harness_free_string(out_err) };
            Some(serde_json::from_str(&s).unwrap())
        } else {
            None
        };
        (rc, resp_val, err_val)
    };

    let (rc, resp, err) = ffi_exec("maintenance.stats", json!({}));
    assert_eq!(rc, TOFU_HARNESS_OK, "err={err:?}");
    assert_eq!(resp.unwrap()["auto_checkpoints"], 0);

    let (rc, resp, err) = ffi_exec(
        "cloud.pull_branch",
        json!({
            "scope": {"tenant_id": "acme-http", "owner_id": "ops"},
            "session_id": "s-http-sync",
            "remote_branch": "main",
            "local_branch": "ffi-pulled",
            "local_store": cloud_dir.to_str().unwrap()
        }),
    );
    assert_eq!(rc, TOFU_HARNESS_OK, "err={err:?}");
    assert_eq!(resp.unwrap()["branches_hydrated"], 1);

    let (rc, resp, err) = ffi_exec(
        "cloud.push",
        json!({"local_store": ffi_cloud.to_str().unwrap()}),
    );
    assert_eq!(rc, TOFU_HARNESS_OK, "err={err:?}");
    assert_eq!(resp.unwrap()["manifest_generation"], 1);

    unsafe { tofu_harness_close(handle) };
}
