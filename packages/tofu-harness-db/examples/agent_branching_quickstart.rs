//! Runnable flagship quickstart showcasing all 5 Agent Harness Database pillars:
//! 1. Session creation + atomic `ExecutionFrame` commits with tool receipts & hybrid memories.
//! 2. 16-branch parallel O(1) COW exploration with branch-isolated BM25 + HNSW memories.
//! 3. Structural O(1)-subtree-skipping diff & 3-way semantic merge of the winning branch.
//! 4. Certified O(delta) context continuation with cryptographic Merkle verification.
//! 5. Simulated crash + zero-rework `recover_frontier` separating completed vs unknown tools.
//!
//! Run with:
//! `cargo run --offline --manifest-path packages/tofu-harness-db/Cargo.toml --example agent_branching_quickstart`

use std::collections::BTreeMap;
use std::time::Instant;

use serde_json::json;
use tofu_harness_db::{
    hash_json_value, ConflictPolicy, CreateSessionRequest, Durability, ExecutionFrame,
    HarnessConfig, HarnessDb, HybridQuery, MemoryUpsert, RecoveryDisposition, Scope, StepInput,
    StepRole, StepStatus, TokenUsage, ToolCallRecord, ToolEffectRecord, ToolEffectState,
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let db_path = dir.path().join("agent-store");
    let scope = Scope::new("acme-ai", "research-agent")?;

    println!("=== tofu-harness-db: Agent Branching Quickstart ===");
    let db = HarnessDb::open(
        &db_path,
        HarnessConfig {
            durability: Durability::Strict,
            ..HarnessConfig::default()
        },
    )?;

    // 1. Create a session and commit an atomic baseline ExecutionFrame.
    let session = db.create_session(
        &scope,
        CreateSessionRequest {
            session_id: Some("sess-demo-01".into()),
            title: "Optimize distributed query planner".into(),
            default_branch: None,
            metadata: json!({"framework": "standalone-rust", "model": "frontier-v1"}),
        },
    )?;
    println!(
        "[1] Created session '{}' (default branch '{}')",
        session.session_id, session.default_branch
    );

    let baseline_args = json!({"repo": "planner", "benchmark": "tpch-q9"});
    let baseline_receipt = db.commit_frame(
        &scope,
        &session.session_id,
        "main",
        ExecutionFrame {
            command_id: Some("cmd-baseline-1".into()),
            steps: vec![
                StepInput::completed(
                    StepRole::System,
                    "You are a database performance engineering agent.",
                ),
                StepInput {
                    step_id: Some("step-user-goal".into()),
                    parent_step_id: None,
                    role: StepRole::User,
                    content: "Reduce p99 latency on TPC-H Q9 by 3x without regressing memory."
                        .into(),
                    structured_payload: Some(json!({"target_speedup": 3.0})),
                    tool_calls: vec![ToolCallRecord::new(
                        "call-bench-0",
                        "run_benchmark",
                        baseline_args.clone(),
                    )],
                    artifacts: Vec::new(),
                    token_usage: TokenUsage {
                        input_tokens: 420,
                        output_tokens: 85,
                        cached_tokens: 0,
                        cost_micro_usd: 1_200,
                    },
                    status: StepStatus::Completed,
                    created_at_ms: None,
                },
            ],
            tool_effects: vec![ToolEffectRecord {
                call_id: "call-bench-0".into(),
                tool_name: "run_benchmark".into(),
                args_hash: hash_json_value(&baseline_args),
                state: ToolEffectState::Completed {
                    output: json!({"p99_ms": 480.0}),
                    output_artifact_id: None,
                },
                idempotency_key: Some("bench-baseline-q9".into()),
            }],
            memory_upserts: vec![MemoryUpsert {
                id: "mem-baseline".into(),
                namespace: "architecture".into(),
                text: "Baseline TPC-H Q9 executes hash join with p99 480ms".into(),
                embedding: Some(vec![0.9, 0.1, 0.0, 0.0]),
                metadata: json!({"kind": "baseline"}),
                created_at_ms: None,
            }],
            kv_puts: BTreeMap::from([("phase".into(), json!("explore"))]),
            ..ExecutionFrame::default()
        },
    )?;
    let baseline_cursor = baseline_receipt.cursor.clone();
    println!(
        "[2] Committed baseline frame: {} steps, gen={}, cursor ordinal={}",
        baseline_receipt.steps_appended,
        baseline_receipt.branch_generation,
        baseline_cursor.certified_ordinal
    );

    // 2. Fork 16 parallel exploration branches in O(1) via COW B+Tree root cloning!
    let t_fork = Instant::now();
    for i in 0..16u32 {
        let bname = format!("explore-{i:02}");
        db.fork_branch(
            &scope,
            &session.session_id,
            "main",
            &bname,
            json!({"strategy_index": i}),
        )?;
    }
    println!(
        "[3] Forked 16 writable COW branches in {:.2}ms",
        t_fork.elapsed().as_secs_f64() * 1000.0
    );

    // 3. Populate isolated candidate strategies & memories on each branch.
    for i in 0..16u32 {
        let bname = format!("explore-{i:02}");
        let (summary, emb, p99_ms) = if i == 7 {
            (
                "Winner: vectorized SIMD bloom-filter semi-join cut Q9 p99 from 480ms to 112ms",
                vec![0.05, 0.95, 0.0, 0.0],
                112.0,
            )
        } else {
            (
                "Alternative strategy tested hash-table resize without semi-join pushdown",
                vec![0.1, 0.1, 0.8, 0.0],
                310.0 + f64::from(i) * 5.0,
            )
        };
        db.commit_frame(
            &scope,
            &session.session_id,
            &bname,
            ExecutionFrame {
                steps: vec![StepInput::completed(
                    StepRole::Assistant,
                    format!("Branch {bname}: {summary} (p99={p99_ms}ms)"),
                )],
                memory_upserts: vec![MemoryUpsert {
                    id: format!("mem-strat-{i:02}"),
                    namespace: "experiments".into(),
                    text: summary.into(),
                    embedding: Some(emb),
                    metadata: json!({"branch": bname, "p99_ms": p99_ms}),
                    created_at_ms: None,
                }],
                kv_puts: BTreeMap::from([
                    ("best_p99_ms".into(), json!(p99_ms)),
                    ("winning_branch".into(), json!(bname)),
                ]),
                ..ExecutionFrame::default()
            },
        )?;
    }

    // 4. Prove branch-isolated BM25 + HNSW + RRF Hybrid Search!
    let query = HybridQuery::hybrid(
        "vectorized SIMD bloom-filter semi-join",
        vec![0.05, 0.95, 0.0, 0.0],
        5,
    );
    let hits_winner = db.search_memory(&scope, &session.session_id, "explore-07", &query)?;
    let hits_sibling = db.search_memory(&scope, &session.session_id, "explore-03", &query)?;
    let hits_main_before = db.search_memory(&scope, &session.session_id, "main", &query)?;

    assert_eq!(hits_winner[0].doc_id, "mem-strat-07");
    assert!(hits_sibling.iter().all(|h| h.doc_id != "mem-strat-07"));
    assert!(hits_main_before.iter().all(|h| h.doc_id != "mem-strat-07"));
    println!(
        "[4] Hybrid search branch isolation verified: explore-07 top hit='{}' (rrf={:.4}), sibling/main isolated!",
        hits_winner[0].doc_id, hits_winner[0].rrf_score
    );

    // 5. Structural COW Diff & 3-Way Merge of the winning branch into `main`.
    let diff = db.diff_branches(&scope, &session.session_id, "main", "explore-07")?;
    println!(
        "[5] Structural diff(main -> explore-07): +{} steps, +{} memories, +{} kv keys (pages_visited={}, subtrees_skipped={})",
        diff.steps_added.len(),
        diff.memories_added.len(),
        diff.kv_added.len(),
        diff.diff_stats.pages_visited,
        diff.diff_stats.subtrees_skipped
    );

    let merge = db.merge_branch(
        &scope,
        &session.session_id,
        "explore-07",
        "main",
        ConflictPolicy::AbortOnConflict,
    )?;
    assert!(merge.merged);
    let hits_main_after = db.search_memory(&scope, &session.session_id, "main", &query)?;
    assert_eq!(hits_main_after[0].doc_id, "mem-strat-07");
    println!(
        "[6] Merged explore-07 -> main (fast_forward={}, steps_merged={}, memories_merged={}); main now finds '{}'!",
        merge.fast_forward, merge.steps_merged, merge.memories_merged, hits_main_after[0].doc_id
    );

    // 6. Certified O(delta) context continuation from baseline_cursor!
    let delta = db.read_context_since(
        &scope,
        &session.session_id,
        "main",
        Some(baseline_cursor),
    )?;
    assert!(!delta.full_rebuild);
    assert_eq!(delta.steps_scanned, 1);
    println!(
        "[7] Certified O(delta) context read: full_rebuild={}, steps_scanned={}, new_total_steps={}",
        delta.full_rebuild, delta.steps_scanned, delta.cursor.total_steps
    );

    // 7. Simulated crash with an in-flight `Intent` tool call -> reopen -> Frontier Recovery!
    let deploy_args = json!({"target": "staging-cluster", "patch": "simd-bloom-join"});
    db.commit_frame(
        &scope,
        &session.session_id,
        "main",
        ExecutionFrame {
            command_id: Some("cmd-deploy-intent".into()),
            steps: vec![StepInput {
                step_id: Some("step-deploy-inflight".into()),
                parent_step_id: None,
                role: StepRole::Assistant,
                content: "Dispatching staging benchmark deployment...".into(),
                structured_payload: None,
                tool_calls: vec![ToolCallRecord::new(
                    "call-deploy-1",
                    "deploy_patch",
                    deploy_args.clone(),
                )],
                artifacts: Vec::new(),
                token_usage: TokenUsage::default(),
                status: StepStatus::Running,
                created_at_ms: None,
            }],
            tool_effects: vec![ToolEffectRecord {
                call_id: "call-deploy-1".into(),
                tool_name: "deploy_patch".into(),
                args_hash: hash_json_value(&deploy_args),
                state: ToolEffectState::Intent,
                idempotency_key: Some("deploy-staging-01".into()),
            }],
            ..ExecutionFrame::default()
        },
    )?;
    // Drop DB handle (simulating sudden crash/restart) and reopen from disk!
    drop(db);

    let reopened = HarnessDb::open(&db_path, HarnessConfig::default())?;
    let report = reopened.recover_frontier(&scope, &session.session_id, "main")?;
    assert!(report.completed_tool_calls.contains_key("call-bench-0"));
    assert_eq!(report.unresolved_tool_calls.len(), 1);
    assert_eq!(
        report.unresolved_tool_calls[0].disposition,
        RecoveryDisposition::OutcomeUnknown
    );
    println!(
        "[8] Crash frontier recovery after restart: {} reusable steps, {} completed tools (skip rework!), {} unresolved tool ('{}' -> {:?})",
        report.reusable_steps.len(),
        report.completed_tool_calls.len(),
        report.unresolved_tool_calls.len(),
        report.unresolved_tool_calls[0].record.call_id,
        report.unresolved_tool_calls[0].disposition
    );
    println!("=== Quickstart completed cleanly! ===");
    Ok(())
}
