//! Comprehensive integration tests for `tofu-harness-db`'s Declarative Analytical SQL Engine.
//!
//! Covers:
//! 1. Multi-session & multi-branch cost, latency, failure-rate, and token aggregations.
//! 2. `LEFT JOIN` across `branches`, `steps`, and `tool_effects`, CTEs (`WITH` & `WITH RECURSIVE`),
//!    window functions (`ROW_NUMBER()`, `SUM() OVER (...)`, `RANK()`), and `json_extract(...)`.
//! 3. Safe positional `?` parameter binding, SQL injection resistance, and exact JSON value typing.
//! 4. Strict read-only authorizer security across every DML/DDL/PRAGMA/ATTACH/VACUUM/system-table vector.
//! 5. Strict multi-tenant & multi-owner isolation across all 7 virtual tables.
//! 6. Branch predicate pushdown (`branches_opened == 1` across 80+ COW branches) and COW branch isolation.
//! 7. End-to-end HTTP `POST /v1/sql`, C ABI `sql.query`, and CLI `tofu-harness-db sql` (`table` & `json`).

#![cfg(feature = "sql")]

use std::collections::BTreeMap;
use std::ffi::{c_char, CStr, CString};
use std::net::SocketAddr;
use std::process::Command;
use std::ptr;
use std::sync::Arc;

use bytes::Bytes;
use http::{Method, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper_util::rt::TokioIo;
use serde_json::{json, Value};
use tofu_harness_db::ffi::{
    tofu_harness_close, tofu_harness_exec_json, tofu_harness_free_string, tofu_harness_open,
    TofuHarnessHandle, TOFU_HARNESS_DURABILITY_STRICT, TOFU_HARNESS_ERR_INVALID_ARG,
    TOFU_HARNESS_OK,
};
use tofu_harness_db::sql::execute_sql_with_stats;
use tofu_harness_db::{
    hash_json_value, start_server, CheckpointInput, CreateSessionRequest, Durability,
    ExecutionFrame, HarnessConfig, HarnessDb, HarnessError, MemoryUpsert, Scope, ServerConfig,
    SqlQueryResult, StepInput, StepRole, StepStatus, TokenUsage, ToolEffectRecord, ToolEffectState,
};
use tokio::net::TcpStream;

fn open_test_db(dir: &tempfile::TempDir) -> HarnessDb {
    HarnessDb::open(
        dir.path(),
        HarnessConfig {
            durability: Durability::Normal,
            ..HarnessConfig::default()
        },
    )
    .unwrap()
}

fn step_with_usage(
    step_id: &str,
    role: StepRole,
    status: StepStatus,
    content: &str,
    usage: TokenUsage,
    payload: Option<Value>,
) -> StepInput {
    StepInput {
        step_id: Some(step_id.to_string()),
        parent_step_id: None,
        role,
        content: content.to_string(),
        structured_payload: payload,
        tool_calls: Vec::new(),
        artifacts: Vec::new(),
        token_usage: usage,
        status,
        created_at_ms: None,
    }
}

// ============================================================================
// 1. Cost & Token Aggregation Across Multiple Sessions & Forked COW Branches
// ============================================================================

#[test]
fn cost_and_token_aggregation_across_sessions_and_cow_branches() {
    let dir = tempfile::tempdir().unwrap();
    let db = open_test_db(&dir);
    let scope = Scope::new("acme", "analytics-agent").unwrap();

    // Session 1: shared base steps on `main`, then forked into `exp-opus` and `exp-sonnet`.
    db.create_session(
        &scope,
        CreateSessionRequest {
            session_id: Some("s1".into()),
            title: "Query optimizer refactor".into(),
            metadata: json!({"team": "core", "priority": 1}),
            ..Default::default()
        },
    )
    .unwrap();

    db.commit_frame(
        &scope,
        "s1",
        "main",
        ExecutionFrame {
            steps: vec![
                step_with_usage(
                    "s1-st0",
                    StepRole::User,
                    StepStatus::Completed,
                    "Optimize TPC-H Q9",
                    TokenUsage {
                        input_tokens: 100,
                        output_tokens: 0,
                        cached_tokens: 0,
                        cost_micro_usd: 150,
                    },
                    Some(json!({"latency_ms": 12})),
                ),
                step_with_usage(
                    "s1-st1",
                    StepRole::Assistant,
                    StepStatus::Completed,
                    "Baseline plan analyzed",
                    TokenUsage {
                        input_tokens: 400,
                        output_tokens: 200,
                        cached_tokens: 100,
                        cost_micro_usd: 1_200,
                    },
                    Some(json!({"latency_ms": 420})),
                ),
            ],
            ..Default::default()
        },
    )
    .unwrap();

    db.fork_branch(&scope, "s1", "main", "exp-opus", json!({"model": "claude-opus-4"}))
        .unwrap();
    db.fork_branch(
        &scope,
        "s1",
        "main",
        "exp-sonnet",
        json!({"model": "claude-sonnet-4"}),
    )
    .unwrap();

    db.commit_frame(
        &scope,
        "s1",
        "exp-opus",
        ExecutionFrame {
            steps: vec![step_with_usage(
                "s1-opus-st2",
                StepRole::Assistant,
                StepStatus::Completed,
                "SIMD bloom join rewrite",
                TokenUsage {
                    input_tokens: 800,
                    output_tokens: 500,
                    cached_tokens: 300,
                    cost_micro_usd: 9_000,
                },
                Some(json!({"latency_ms": 950})),
            )],
            ..Default::default()
        },
    )
    .unwrap();

    db.commit_frame(
        &scope,
        "s1",
        "exp-sonnet",
        ExecutionFrame {
            steps: vec![
                step_with_usage(
                    "s1-sonnet-st2",
                    StepRole::Assistant,
                    StepStatus::Completed,
                    "Hash join tweak",
                    TokenUsage {
                        input_tokens: 700,
                        output_tokens: 300,
                        cached_tokens: 350,
                        cost_micro_usd: 2_000,
                    },
                    Some(json!({"latency_ms": 310})),
                ),
                step_with_usage(
                    "s1-sonnet-st3",
                    StepRole::Tool,
                    StepStatus::Failed,
                    "Benchmark timed out",
                    TokenUsage {
                        input_tokens: 50,
                        output_tokens: 50,
                        cached_tokens: 0,
                        cost_micro_usd: 100,
                    },
                    Some(json!({"latency_ms": 5000})),
                ),
            ],
            ..Default::default()
        },
    )
    .unwrap();

    // Session 2: independent session with its own `main` branch.
    db.create_session(
        &scope,
        CreateSessionRequest {
            session_id: Some("s2".into()),
            title: "Docs polish".into(),
            metadata: json!({"team": "devrel", "priority": 2}),
            ..Default::default()
        },
    )
    .unwrap();
    db.commit_frame(
        &scope,
        "s2",
        "main",
        ExecutionFrame {
            steps: vec![step_with_usage(
                "s2-st0",
                StepRole::Assistant,
                StepStatus::Completed,
                "Updated SQL examples",
                TokenUsage {
                    input_tokens: 250,
                    output_tokens: 150,
                    cached_tokens: 50,
                    cost_micro_usd: 500,
                },
                Some(json!({"latency_ms": 180})),
            )],
            ..Default::default()
        },
    )
    .unwrap();

    // Aggregate cost, tokens, and failure counts per (session_id, branch).
    let res = db
        .query_sql(
            scope.clone(),
            "SELECT
                session_id,
                branch,
                COUNT(*) AS step_count,
                SUM(cost_micro_usd) AS total_cost,
                SUM(input_tokens + output_tokens) AS total_tokens,
                SUM(cached_tokens) AS total_cached,
                SUM(CASE WHEN status = 'failed' THEN 1 ELSE 0 END) AS failed_steps
             FROM steps
             GROUP BY session_id, branch
             HAVING SUM(cost_micro_usd) >= 500
             ORDER BY total_cost DESC",
            &[],
        )
        .unwrap();

    assert_eq!(
        res.columns,
        vec![
            "session_id",
            "branch",
            "step_count",
            "total_cost",
            "total_tokens",
            "total_cached",
            "failed_steps"
        ]
    );
    assert_eq!(res.row_count, 4);
    assert_eq!(
        res.rows,
        vec![
            // s1/exp-opus: inherited (150+1200=1350) + 9000 = 10350; tokens: (100+600)+1300=2000; cached: 400
            vec![json!("s1"), json!("exp-opus"), json!(3), json!(10350), json!(2000), json!(400), json!(0)],
            // s1/exp-sonnet: inherited 1350 + 2000 + 100 = 3450; tokens: 700+1000+100=1800; cached: 450; 1 failed
            vec![json!("s1"), json!("exp-sonnet"), json!(4), json!(3450), json!(1800), json!(450), json!(1)],
            // s1/main: 150 + 1200 = 1350; tokens: 700; cached: 100
            vec![json!("s1"), json!("main"), json!(2), json!(1350), json!(700), json!(100), json!(0)],
            // s2/main: 500; tokens: 400; cached: 50
            vec![json!("s2"), json!("main"), json!(1), json!(500), json!(400), json!(50), json!(0)],
        ]
    );

    // Also exercise UNION ALL, LIKE, and GLOB across sessions & branches.
    let pattern_res = db
        .query_sql(
            scope,
            "SELECT session_id, branch FROM branches WHERE branch LIKE 'exp-%'
             UNION ALL
             SELECT session_id, default_branch FROM sessions WHERE title GLOB 'Docs*'",
            &[],
        )
        .unwrap();
    assert_eq!(pattern_res.row_count, 3);
}

// ============================================================================
// 2. LEFT JOIN + CTE (WITH & WITH RECURSIVE) + Window Functions + json_extract
// ============================================================================

#[test]
fn left_join_cte_window_functions_and_json_extract() {
    let dir = tempfile::tempdir().unwrap();
    let db = open_test_db(&dir);
    let scope = Scope::new("acme", "planner").unwrap();

    db.create_session(
        &scope,
        CreateSessionRequest {
            session_id: Some("s-win".into()),
            title: "Window & Join Analytics".into(),
            ..Default::default()
        },
    )
    .unwrap();

    db.commit_frame(
        &scope,
        "s-win",
        "main",
        ExecutionFrame {
            steps: vec![step_with_usage(
                "root-0",
                StepRole::User,
                StepStatus::Completed,
                "Analyze repository",
                TokenUsage {
                    input_tokens: 100,
                    output_tokens: 0,
                    cached_tokens: 0,
                    cost_micro_usd: 100,
                },
                Some(json!({"stage": "init"})),
            )],
            ..Default::default()
        },
    )
    .unwrap();

    db.fork_branch(
        &scope,
        "s-win",
        "main",
        "b-alpha",
        json!({"model": "claude-opus-4", "budget_tier": "premium"}),
    )
    .unwrap();
    db.fork_branch(
        &scope,
        "s-win",
        "main",
        "b-beta",
        json!({"model": "claude-haiku-4", "budget_tier": "economy"}),
    )
    .unwrap();

    // `b-alpha` executes 2 steps AND 2 tool calls (1 completed, 1 failed).
    db.commit_frame(
        &scope,
        "s-win",
        "b-alpha",
        ExecutionFrame {
            steps: vec![
                step_with_usage(
                    "a-1",
                    StepRole::Assistant,
                    StepStatus::Completed,
                    "Running cargo check",
                    TokenUsage {
                        input_tokens: 300,
                        output_tokens: 100,
                        cached_tokens: 50,
                        cost_micro_usd: 400,
                    },
                    Some(json!({"stage": "build"})),
                ),
                step_with_usage(
                    "a-2",
                    StepRole::Assistant,
                    StepStatus::Completed,
                    "Fixed borrow checker error",
                    TokenUsage {
                        input_tokens: 350,
                        output_tokens: 150,
                        cached_tokens: 100,
                        cost_micro_usd: 600,
                    },
                    Some(json!({"stage": "fix"})),
                ),
            ],
            tool_effects: vec![
                ToolEffectRecord {
                    call_id: "call-1".into(),
                    tool_name: "shell_exec".into(),
                    args_hash: hash_json_value(&json!({"cmd": "cargo check"})),
                    state: ToolEffectState::Completed {
                        output: json!({"exit_code": 0, "duration_ms": 840}),
                        output_artifact_id: None,
                    },
                    idempotency_key: Some("idem-1".into()),
                },
                ToolEffectRecord {
                    call_id: "call-2".into(),
                    tool_name: "shell_exec".into(),
                    args_hash: hash_json_value(&json!({"cmd": "cargo test"})),
                    state: ToolEffectState::Failed {
                        error: "test_foo failed".into(),
                    },
                    idempotency_key: None,
                },
            ],
            ..Default::default()
        },
    )
    .unwrap();

    // `b-beta` has 1 step and ZERO tool_effects -> exercises LEFT JOIN NULLs!
    db.commit_frame(
        &scope,
        "s-win",
        "b-beta",
        ExecutionFrame {
            steps: vec![step_with_usage(
                "b-1",
                StepRole::Assistant,
                StepStatus::Completed,
                "Quick lint pass",
                TokenUsage {
                    input_tokens: 120,
                    output_tokens: 80,
                    cached_tokens: 0,
                    cost_micro_usd: 250,
                },
                Some(json!({"stage": "lint"})),
            )],
            ..Default::default()
        },
    )
    .unwrap();

    // CTE + LEFT JOIN (branches -> steps + tool_effects summary) + Window Functions + json_extract!
    let res = db
        .query_sql(
            scope.clone(),
            "WITH tool_summary AS (
                SELECT
                    session_id,
                    branch,
                    COUNT(*) AS tool_calls,
                    SUM(CASE WHEN state_kind = 'failed' THEN 1 ELSE 0 END) AS failed_tools,
                    MAX(CAST(json_extract(output_json, '$.duration_ms') AS INTEGER)) AS max_tool_ms
                FROM tool_effects
                GROUP BY session_id, branch
            )
            SELECT
                b.branch,
                json_extract(b.metadata_json, '$.model') AS model,
                s.ordinal,
                ROW_NUMBER() OVER (PARTITION BY b.branch ORDER BY s.ordinal) AS rn,
                SUM(s.cost_micro_usd) OVER (PARTITION BY b.branch ORDER BY s.ordinal) AS running_cost,
                COALESCE(ts.tool_calls, 0) AS tool_calls,
                COALESCE(ts.failed_tools, 0) AS failed_tools,
                ts.max_tool_ms
            FROM branches b
            LEFT JOIN steps s
                ON b.session_id = s.session_id AND b.branch = s.branch
            LEFT JOIN tool_summary ts
                ON b.session_id = ts.session_id AND b.branch = ts.branch
            WHERE b.session_id = 's-win' AND b.branch != 'main'
            ORDER BY b.branch ASC, s.ordinal ASC",
            &[],
        )
        .unwrap();

    assert_eq!(res.row_count, 5);
    assert_eq!(
        res.rows,
        vec![
            // b-alpha: ordinals 0 (100), 1 (400 -> 500), 2 (600 -> 1100); 2 tools, 1 failed, max_tool_ms 840
            vec![json!("b-alpha"), json!("claude-opus-4"), json!(0), json!(1), json!(100), json!(2), json!(1), json!(840)],
            vec![json!("b-alpha"), json!("claude-opus-4"), json!(1), json!(2), json!(500), json!(2), json!(1), json!(840)],
            vec![json!("b-alpha"), json!("claude-opus-4"), json!(2), json!(3), json!(1100), json!(2), json!(1), json!(840)],
            // b-beta: ordinals 0 (100), 1 (250 -> 350); 0 tools, NULL max_tool_ms
            vec![json!("b-beta"), json!("claude-haiku-4"), json!(0), json!(1), json!(100), json!(0), json!(0), Value::Null],
            vec![json!("b-beta"), json!("claude-haiku-4"), json!(1), json!(2), json!(350), json!(0), json!(0), Value::Null],
        ]
    );

    // Recursive CTE walking the `parent_step_id` DAG lineage on `b-alpha`!
    let lineage = db
        .query_sql(
            scope,
            "WITH RECURSIVE lineage(step_id, parent_step_id, depth) AS (
                SELECT step_id, parent_step_id, 0
                FROM steps
                WHERE session_id = 's-win' AND branch = 'b-alpha' AND step_id = 'a-2'
                UNION ALL
                SELECT s.step_id, s.parent_step_id, l.depth + 1
                FROM steps s
                INNER JOIN lineage l ON s.step_id = l.parent_step_id
                WHERE s.session_id = 's-win' AND s.branch = 'b-alpha'
            )
            SELECT step_id, depth FROM lineage ORDER BY depth ASC",
            &[],
        )
        .unwrap();
    assert_eq!(
        lineage.rows,
        vec![
            vec![json!("a-2"), json!(0)],
            vec![json!("a-1"), json!(1)],
            vec![json!("root-0"), json!(2)],
        ]
    );
}

// ============================================================================
// 3. Parameter Binding, SQL Injection Safety & Exact JSON Typing
// ============================================================================

#[test]
fn positional_parameter_binding_injection_safety_and_json_types() {
    let dir = tempfile::tempdir().unwrap();
    let db = open_test_db(&dir);
    let scope = Scope::new("acme", "bob").unwrap();

    db.create_session(
        &scope,
        CreateSessionRequest {
            session_id: Some("s-param".into()),
            title: "Param tests".into(),
            ..Default::default()
        },
    )
    .unwrap();
    db.commit_frame(
        &scope,
        "s-param",
        "main",
        ExecutionFrame {
            steps: vec![
                StepInput::completed(StepRole::User, "Hello"),
                StepInput::completed(StepRole::Assistant, "Hi there!"),
                StepInput::completed(StepRole::Tool, "Tool result"),
            ],
            ..Default::default()
        },
    )
    .unwrap();

    // Valid positional binding.
    let res = db
        .query_sql(
            scope.clone(),
            "SELECT ordinal, role, content FROM steps WHERE session_id = ? AND role = ?",
            &[json!("s-param"), json!("assistant")],
        )
        .unwrap();
    assert_eq!(res.row_count, 1);
    assert_eq!(res.rows[0], vec![json!(1), json!("assistant"), json!("Hi there!")]);

    // SQL injection payload inside `?` parameter must match 0 rows safely!
    let inj = db
        .query_sql(
            scope.clone(),
            "SELECT ordinal FROM steps WHERE session_id = ? AND role = ?",
            &[json!("' OR '1'='1"), json!("assistant")],
        )
        .unwrap();
    assert_eq!(inj.row_count, 0);

    // Parameter count mismatch fails cleanly with InvalidArgument.
    let mismatch = db
        .query_sql(
            scope.clone(),
            "SELECT ordinal FROM steps WHERE session_id = ? AND role = ?",
            &[json!("s-param")],
        )
        .unwrap_err();
    assert!(matches!(mismatch, HarnessError::InvalidArgument(_)));

    // Exact JSON typing: null, i64, f64, string, base64-encoded blob.
    let typed = db
        .query_sql(
            scope,
            "SELECT NULL AS col_null, 42 AS col_int, 3.25 AS col_float, 'ok' AS col_text, X'DEADBEEF' AS col_blob",
            &[],
        )
        .unwrap();
    assert_eq!(typed.row_count, 1);
    assert_eq!(typed.rows[0][0], Value::Null);
    assert_eq!(typed.rows[0][1], json!(42_i64));
    assert_eq!(typed.rows[0][2], json!(3.25_f64));
    assert_eq!(typed.rows[0][3], json!("ok"));
    assert_eq!(typed.rows[0][4], json!("3q2+7w=="));
}

// ============================================================================
// 4. Strict Security Tests: Authorizer Rejects All Non-Read-Only Operations
// ============================================================================

#[test]
fn authorizer_deterministically_rejects_all_mutating_ddl_pragma_and_attach_queries() {
    let dir = tempfile::tempdir().unwrap();
    let db = open_test_db(&dir);
    let scope = Scope::new("sec-tenant", "sec-owner").unwrap();

    db.create_session(
        &scope,
        CreateSessionRequest {
            session_id: Some("s-sec".into()),
            title: "Immutable".into(),
            ..Default::default()
        },
    )
    .unwrap();
    db.commit_frame(
        &scope,
        "s-sec",
        "main",
        ExecutionFrame {
            steps: vec![StepInput::completed(StepRole::User, "Untouched")],
            ..Default::default()
        },
    )
    .unwrap();

    let forbidden_queries = [
        "INSERT INTO sessions (session_id, title) VALUES ('evil', 'pwn')",
        "INSERT INTO steps (session_id, branch, ordinal) VALUES ('s-sec', 'main', 99)",
        "UPDATE sessions SET title = 'hacked'",
        "UPDATE steps SET content = 'tampered' WHERE ordinal = 0",
        "DELETE FROM sessions",
        "DELETE FROM steps WHERE ordinal = 0",
        "DROP TABLE sessions",
        "DROP TABLE steps",
        "CREATE TABLE evil (id INTEGER PRIMARY KEY)",
        "CREATE TEMP TABLE temp_evil (id INTEGER)",
        "CREATE VIEW evil_view AS SELECT * FROM sessions",
        "CREATE VIRTUAL TABLE evil_vt USING steps",
        "ALTER TABLE sessions RENAME TO hacked",
        "ATTACH DATABASE ':memory:' AS leaked",
        "ATTACH DATABASE '/tmp/tofu_should_never_open.db' AS disk_db",
        "DETACH DATABASE main",
        "PRAGMA table_info('steps')",
        "PRAGMA journal_mode = WAL",
        "PRAGMA user_version = 999",
        "SELECT * FROM pragma_table_info('steps')",
        "SELECT * FROM sqlite_master",
        "SELECT * FROM sqlite_schema",
        "VACUUM",
        "BEGIN TRANSACTION",
        "SAVEPOINT sp1",
        "REINDEX",
        "ANALYZE",
        "SELECT load_extension('evil.so')",
        "/* stealth comment */ UPDATE sessions SET title = 'hacked'",
        "-- line comment\nDELETE FROM steps",
        "WITH cte AS (SELECT 1) DELETE FROM steps",
        "WITH cte AS (SELECT 1) INSERT INTO sessions (session_id, title) VALUES ('x', 'y')",
        "SELECT 1; DROP TABLE sessions;",
    ];

    for sql in forbidden_queries {
        let err = db
            .query_sql(scope.clone(), sql, &[])
            .expect_err(&format!("SQL MUST be rejected: {sql}"));
        assert!(
            matches!(
                err,
                HarnessError::SqlAuthorizerDenied(_) | HarnessError::InvalidArgument(_)
            ),
            "SQL `{sql}` produced unexpected error variant: {err:?}"
        );
    }

    // Verify original data is completely untouched!
    let verify = db
        .query_sql(
            scope,
            "SELECT content FROM steps WHERE session_id = 's-sec' AND branch = 'main'",
            &[],
        )
        .unwrap();
    assert_eq!(verify.row_count, 1);
    assert_eq!(verify.rows[0][0], json!("Untouched"));
}

// ============================================================================
// 5. Strict Multi-Tenant & Multi-Owner Isolation Across All 7 Virtual Tables
// ============================================================================

#[test]
fn multi_tenant_isolation_across_all_seven_virtual_tables() {
    let dir = tempfile::tempdir().unwrap();
    let db = open_test_db(&dir);

    let scope_t1 = Scope::new("tenant-1", "owner-1").unwrap();
    let scope_t2 = Scope::new("tenant-2", "owner-2").unwrap();
    let scope_t1_other_owner = Scope::new("tenant-1", "owner-other").unwrap();

    // Seed IDENTICAL session_id & branch names under both Tenant 1 and Tenant 2!
    for (scope, tag) in [
        (&scope_t1, "T1"),
        (&scope_t2, "T2"),
        (&scope_t1_other_owner, "T1_OTHER"),
    ] {
        db.create_session(
            scope,
            CreateSessionRequest {
                session_id: Some("shared-sess".into()),
                title: format!("{tag}-title"),
                metadata: json!({"owner_tag": tag}),
                ..Default::default()
            },
        )
        .unwrap();

        let mut kv_puts = BTreeMap::new();
        kv_puts.insert("secret_key".into(), json!({"secret": tag}));

        db.commit_frame(
            scope,
            "shared-sess",
            "main",
            ExecutionFrame {
                steps: vec![step_with_usage(
                    &format!("{tag}-step-0"),
                    StepRole::Assistant,
                    StepStatus::Completed,
                    &format!("{tag}-secret-content"),
                    TokenUsage {
                        input_tokens: 10,
                        output_tokens: 20,
                        cached_tokens: 0,
                        cost_micro_usd: 100,
                    },
                    Some(json!({"tag": tag})),
                )],
                tool_effects: vec![ToolEffectRecord {
                    call_id: format!("{tag}-call"),
                    tool_name: "fetch_secret".into(),
                    args_hash: hash_json_value(&json!({"tag": tag})),
                    state: ToolEffectState::Completed {
                        output: json!({"secret": tag}),
                        output_artifact_id: None,
                    },
                    idempotency_key: Some(format!("{tag}-idem")),
                }],
                memory_upserts: vec![MemoryUpsert {
                    id: format!("{tag}-mem"),
                    namespace: "private".into(),
                    text: format!("{tag}-private-memory"),
                    embedding: Some(vec![1.0, 0.0, 0.0, 0.0]),
                    metadata: json!({"tag": tag}),
                    created_at_ms: None,
                }],
                kv_puts,
                ..Default::default()
            },
        )
        .unwrap();

        db.put_checkpoint(
            scope,
            "shared-sess",
            "main",
            CheckpointInput {
                checkpoint_id: Some(format!("{tag}-cp")),
                metadata: json!({"tag": tag}),
                ..Default::default()
            },
        )
        .unwrap();

        db.fork_branch(
            scope,
            "shared-sess",
            "main",
            "exp-branch",
            json!({"tag": tag}),
        )
        .unwrap();
    }

    let table_checks: [(&str, &str); 7] = [
        ("sessions", "SELECT title, metadata_json FROM sessions"),
        ("branches", "SELECT branch, metadata_json FROM branches"),
        ("steps", "SELECT step_id, content FROM steps"),
        ("tool_effects", "SELECT call_id, output_json FROM tool_effects"),
        ("memories", "SELECT memory_id, text FROM memories"),
        ("checkpoints", "SELECT checkpoint_id, metadata_json FROM checkpoints"),
        ("kv_state", "SELECT key, value_json FROM kv_state"),
    ];

    for (table, query) in table_checks {
        let r1 = db.query_sql(scope_t1.clone(), query, &[]).unwrap();
        let r2 = db.query_sql(scope_t2.clone(), query, &[]).unwrap();
        let r3 = db.query_sql(scope_t1_other_owner.clone(), query, &[]).unwrap();

        assert!(r1.row_count > 0, "tenant-1 expected rows in {table}");
        assert!(r2.row_count > 0, "tenant-2 expected rows in {table}");
        assert!(r3.row_count > 0, "tenant-1/owner-other expected rows in {table}");

        let s1 = serde_json::to_string(&r1.rows).unwrap();
        let s2 = serde_json::to_string(&r2.rows).unwrap();
        let s3 = serde_json::to_string(&r3.rows).unwrap();

        assert!(
            !s1.contains("T2") && !s1.contains("T1_OTHER"),
            "tenant-1 leaked foreign rows in {table}: {s1}"
        );
        assert!(
            !s2.contains("T1") && !s2.contains("T1_OTHER"),
            "tenant-2 leaked foreign rows in {table}: {s2}"
        );
        assert!(
            !s3.contains("T2") && !s3.contains("\"T1-"),
            "tenant-1/owner-other leaked foreign rows in {table}: {s3}"
        );
    }
}

// ============================================================================
// 6. Branch Predicate Pushdown & COW Branch Isolation (80+ Branches!)
// ============================================================================

#[test]
fn branch_predicate_pushdown_scans_only_target_branch_and_isolates_cow_state() {
    let dir = tempfile::tempdir().unwrap();
    let db = open_test_db(&dir);
    let scope = Scope::new("pushdown-tenant", "researcher").unwrap();

    db.create_session(
        &scope,
        CreateSessionRequest {
            session_id: Some("s1".into()),
            title: "64-branch tree search".into(),
            ..Default::default()
        },
    )
    .unwrap();
    db.commit_frame(
        &scope,
        "s1",
        "main",
        ExecutionFrame {
            steps: vec![
                step_with_usage(
                    "base-0",
                    StepRole::User,
                    StepStatus::Completed,
                    "Shared base prompt",
                    TokenUsage {
                        input_tokens: 50,
                        output_tokens: 0,
                        cached_tokens: 0,
                        cost_micro_usd: 50,
                    },
                    None,
                ),
                step_with_usage(
                    "base-1",
                    StepRole::Assistant,
                    StepStatus::Completed,
                    "Shared base analysis",
                    TokenUsage {
                        input_tokens: 100,
                        output_tokens: 50,
                        cached_tokens: 0,
                        cost_micro_usd: 150,
                    },
                    None,
                ),
            ],
            memory_upserts: vec![MemoryUpsert {
                id: "m-shared".into(),
                namespace: "base".into(),
                text: "Shared memory fact".into(),
                embedding: None,
                metadata: json!({"origin": "main"}),
                created_at_ms: None,
            }],
            ..Default::default()
        },
    )
    .unwrap();

    // Fork 64 branches on `s1` + 16 branches on `s2` = 82 total physical branches!
    for i in 0..64u32 {
        db.fork_branch(&scope, "s1", "main", &format!("exp-{i}"), Value::Null)
            .unwrap();
    }
    db.create_session(
        &scope,
        CreateSessionRequest {
            session_id: Some("s2".into()),
            title: "Other session".into(),
            ..Default::default()
        },
    )
    .unwrap();
    for i in 0..16u32 {
        db.fork_branch(&scope, "s2", "main", &format!("other-{i}"), Value::Null)
            .unwrap();
    }

    // Mutate ONLY `exp-7` and `exp-19` with distinct branch-local steps, memories,
    // tool effects, checkpoints, and KV entries.
    let mut kv7 = BTreeMap::new();
    kv7.insert("strategy".into(), json!("vectorized-simd"));
    db.commit_frame(
        &scope,
        "s1",
        "exp-7",
        ExecutionFrame {
            steps: vec![step_with_usage(
                "exp7-step",
                StepRole::Assistant,
                StepStatus::Completed,
                "Branch exp-7 unique insight",
                TokenUsage {
                    input_tokens: 200,
                    output_tokens: 120,
                    cached_tokens: 50,
                    cost_micro_usd: 777,
                },
                None,
            )],
            tool_effects: vec![ToolEffectRecord {
                call_id: "call-exp7".into(),
                tool_name: "bench".into(),
                args_hash: hash_json_value(&json!({"branch": "exp-7"})),
                state: ToolEffectState::Completed {
                    output: json!({"speedup": 4.2}),
                    output_artifact_id: None,
                },
                idempotency_key: Some("idem-exp7".into()),
            }],
            memory_upserts: vec![MemoryUpsert {
                id: "m-exp7".into(),
                namespace: "exp".into(),
                text: "exp-7 SIMD memory".into(),
                embedding: Some(vec![0.1, 0.9, 0.0, 0.0]),
                metadata: json!({"branch": "exp-7"}),
                created_at_ms: None,
            }],
            kv_puts: kv7,
            ..Default::default()
        },
    )
    .unwrap();
    db.put_checkpoint(
        &scope,
        "s1",
        "exp-7",
        CheckpointInput {
            checkpoint_id: Some("cp-exp7".into()),
            metadata: json!({"phase": "verified"}),
            ..Default::default()
        },
    )
    .unwrap();

    let mut kv19 = BTreeMap::new();
    kv19.insert("strategy".into(), json!("hash-partition"));
    db.commit_frame(
        &scope,
        "s1",
        "exp-19",
        ExecutionFrame {
            steps: vec![step_with_usage(
                "exp19-step",
                StepRole::Assistant,
                StepStatus::Completed,
                "Branch exp-19 alternative",
                TokenUsage {
                    input_tokens: 300,
                    output_tokens: 100,
                    cached_tokens: 0,
                    cost_micro_usd: 1919,
                },
                None,
            )],
            tool_effects: vec![ToolEffectRecord {
                call_id: "call-exp19".into(),
                tool_name: "bench".into(),
                args_hash: hash_json_value(&json!({"branch": "exp-19"})),
                state: ToolEffectState::Failed {
                    error: "OOM".into(),
                },
                idempotency_key: None,
            }],
            memory_upserts: vec![MemoryUpsert {
                id: "m-exp19".into(),
                namespace: "exp".into(),
                text: "exp-19 hash memory".into(),
                embedding: None,
                metadata: json!({"branch": "exp-19"}),
                created_at_ms: None,
            }],
            kv_puts: kv19,
            ..Default::default()
        },
    )
    .unwrap();

    // 1. Predicate pushdown on `(session_id, branch)` MUST open ONLY 1 branch (NOT 82)!
    let (steps_7, stats_7) = execute_sql_with_stats(
        &db,
        scope.clone(),
        "SELECT branch, ordinal, step_id, cost_micro_usd FROM steps
         WHERE session_id = 's1' AND branch = 'exp-7'
         ORDER BY ordinal",
        &[],
    )
    .unwrap();
    assert_eq!(stats_7.branches_opened, 1, "must scan ONLY exp-7, never all 82 branches");
    assert_eq!(steps_7.row_count, 3);
    assert_eq!(
        steps_7.rows,
        vec![
            vec![json!("exp-7"), json!(0), json!("base-0"), json!(50)],
            vec![json!("exp-7"), json!(1), json!("base-1"), json!(150)],
            vec![json!("exp-7"), json!(2), json!("exp7-step"), json!(777)],
        ]
    );

    // 2. Point-lookup pushdown on `(session_id, branch, ordinal)`!
    let (ord_res, ord_stats) = execute_sql_with_stats(
        &db,
        scope.clone(),
        "SELECT step_id FROM steps WHERE session_id = 's1' AND branch = 'exp-7' AND ordinal = 2",
        &[],
    )
    .unwrap();
    assert_eq!(ord_stats.branches_opened, 1);
    assert_eq!(ord_stats.point_lookups, 1);
    assert_eq!(ord_stats.range_scans, 0);
    assert_eq!(ord_res.rows, vec![vec![json!("exp7-step")]]);

    // 3. Point-lookup pushdown on `(session_id, branch, step_id)`!
    let (sid_res, sid_stats) = execute_sql_with_stats(
        &db,
        scope.clone(),
        "SELECT ordinal, cost_micro_usd FROM steps
         WHERE session_id = 's1' AND branch = 'exp-19' AND step_id = 'exp19-step'",
        &[],
    )
    .unwrap();
    assert_eq!(sid_stats.branches_opened, 1);
    assert_eq!(sid_stats.point_lookups, 1);
    assert_eq!(sid_res.rows, vec![vec![json!(2), json!(1919)]]);

    // 4. Branch-isolated memories (`has_embedding` 0 vs 1) + pushdown!
    let (mem_7, mem_stats) = execute_sql_with_stats(
        &db,
        scope.clone(),
        "SELECT memory_id, has_embedding, text FROM memories
         WHERE session_id = 's1' AND branch = 'exp-7'
         ORDER BY memory_id",
        &[],
    )
    .unwrap();
    assert_eq!(mem_stats.branches_opened, 1);
    assert_eq!(
        mem_7.rows,
        vec![
            vec![json!("m-exp7"), json!(1), json!("exp-7 SIMD memory")],
            vec![json!("m-shared"), json!(0), json!("Shared memory fact")],
        ]
    );

    let (mem_19, mem19_stats) = execute_sql_with_stats(
        &db,
        scope.clone(),
        "SELECT memory_id, has_embedding FROM memories
         WHERE session_id = 's1' AND branch = 'exp-19'
         ORDER BY memory_id",
        &[],
    )
    .unwrap();
    assert_eq!(mem19_stats.branches_opened, 1);
    assert_eq!(
        mem_19.rows,
        vec![
            vec![json!("m-exp19"), json!(0)],
            vec![json!("m-shared"), json!(0)],
        ]
    );

    // 5. Branch-isolated tool_effects (including populated `created_at_ms`) + pushdown!
    let (te_7, te7_stats) = execute_sql_with_stats(
        &db,
        scope.clone(),
        "SELECT call_id, state_kind, json_extract(output_json, '$.speedup'), error_text, created_at_ms
         FROM tool_effects
         WHERE session_id = 's1' AND branch = 'exp-7'",
        &[],
    )
    .unwrap();
    assert_eq!(te7_stats.branches_opened, 1);
    assert_eq!(te_7.row_count, 1);
    assert_eq!(te_7.rows[0][0], json!("call-exp7"));
    assert_eq!(te_7.rows[0][1], json!("completed"));
    assert_eq!(te_7.rows[0][2], json!(4.2));
    assert_eq!(te_7.rows[0][3], Value::Null);
    assert!(te_7.rows[0][4].as_i64().unwrap() > 0);

    let (te_19, te19_stats) = execute_sql_with_stats(
        &db,
        scope.clone(),
        "SELECT call_id, state_kind, output_json, error_text FROM tool_effects
         WHERE session_id = 's1' AND branch = 'exp-19'",
        &[],
    )
    .unwrap();
    assert_eq!(te19_stats.branches_opened, 1);
    assert_eq!(
        te_19.rows,
        vec![vec![json!("call-exp19"), json!("failed"), Value::Null, json!("OOM")]]
    );

    // 6. Checkpoints & KV state pushdown & isolation!
    let (cp_7, cp7_stats) = execute_sql_with_stats(
        &db,
        scope.clone(),
        "SELECT checkpoint_id, step_ordinal, json_extract(metadata_json, '$.phase')
         FROM checkpoints WHERE session_id = 's1' AND branch = 'exp-7'",
        &[],
    )
    .unwrap();
    assert_eq!(cp7_stats.branches_opened, 1);
    assert_eq!(cp_7.rows, vec![vec![json!("cp-exp7"), json!(2), json!("verified")]]);

    let (kv_7, kv7_stats) = execute_sql_with_stats(
        &db,
        scope.clone(),
        "SELECT key, value_json FROM kv_state WHERE session_id = 's1' AND branch = 'exp-7' AND key = 'strategy'",
        &[],
    )
    .unwrap();
    assert_eq!(kv7_stats.branches_opened, 1);
    assert_eq!(kv7_stats.point_lookups, 1);
    assert_eq!(kv_7.rows, vec![vec![json!("strategy"), json!("\"vectorized-simd\"")]]);

    // 7. Querying `sessions` NEVER opens any branch snapshots!
    let (sess_only, sess_stats) = execute_sql_with_stats(
        &db,
        scope.clone(),
        "SELECT session_id, title FROM sessions WHERE session_id = 's1'",
        &[],
    )
    .unwrap();
    assert_eq!(sess_stats.branches_opened, 0);
    assert_eq!(sess_stats.point_lookups, 1);
    assert_eq!(sess_only.rows, vec![vec![json!("s1"), json!("64-branch tree search")]]);

    // 8. Querying a nonexistent branch returns 0 rows cleanly (no error).
    let (missing, missing_stats) = execute_sql_with_stats(
        &db,
        scope.clone(),
        "SELECT * FROM steps WHERE session_id = 's1' AND branch = 'does-not-exist'",
        &[],
    )
    .unwrap();
    assert_eq!(missing.row_count, 0);
    assert_eq!(missing_stats.branches_opened, 0);

    // 9. Ordinal range pushdown (`ordinal >= 1 AND ordinal <= 2`) + hash columns check!
    let (range_res, range_stats) = execute_sql_with_stats(
        &db,
        scope.clone(),
        "SELECT ordinal, step_id, LENGTH(content_hash), LENGTH(chain_digest)
         FROM steps
         WHERE session_id = 's1' AND branch = 'exp-7' AND ordinal >= 1 AND ordinal <= 2
         ORDER BY ordinal",
        &[],
    )
    .unwrap();
    assert_eq!(range_stats.branches_opened, 1);
    assert_eq!(
        range_res.rows,
        vec![
            vec![json!(1), json!("base-1"), json!(64), json!(64)],
            vec![json!(2), json!("exp7-step"), json!(64), json!(64)],
        ]
    );

    // 10. Lazy branch streaming: `LIMIT 2` across 82 branches stops far short of opening all 82!
    let (limited, limit_stats) = execute_sql_with_stats(
        &db,
        scope.clone(),
        "SELECT session_id, branch, ordinal FROM steps LIMIT 2",
        &[],
    )
    .unwrap();
    assert_eq!(limited.row_count, 2);
    assert_eq!(
        limit_stats.branches_opened, 1,
        "LIMIT 2 should stop after the first non-empty branch instead of scanning 82 branches"
    );

    // 11. `branches` metadata columns: parent_branch, generation, head_root, created_at_ms, updated_at_ms.
    let br_info = db
        .query_sql(
            scope,
            "SELECT parent_branch, generation, LENGTH(head_root), created_at_ms, updated_at_ms
             FROM branches WHERE session_id = 's1' AND branch = 'exp-7'",
            &[],
        )
        .unwrap();
    assert_eq!(br_info.row_count, 1);
    assert_eq!(br_info.rows[0][0], json!("main"));
    assert!(br_info.rows[0][1].as_i64().unwrap() >= 1);
    assert_eq!(br_info.rows[0][2], json!(64));
    let created = br_info.rows[0][3].as_i64().unwrap();
    let updated = br_info.rows[0][4].as_i64().unwrap();
    assert!(created > 0 && updated >= created);
}

// ============================================================================
// 7A. End-to-End HTTP `POST /v1/sql` Test
// ============================================================================

async fn http_post_json(
    addr: SocketAddr,
    path: &str,
    bearer: Option<&str>,
    tenant: Option<&str>,
    owner: Option<&str>,
    body: Value,
) -> (StatusCode, Value) {
    let stream = TcpStream::connect(addr).await.unwrap();
    let io = TokioIo::new(stream);
    let (mut sender, conn) = hyper::client::conn::http1::handshake(io).await.unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });

    let mut builder = Request::builder()
        .method(Method::POST)
        .uri(format!("http://{addr}{path}"))
        .header("content-type", "application/json");
    if let Some(tok) = bearer {
        builder = builder.header("authorization", format!("Bearer {tok}"));
    }
    if let Some(t) = tenant {
        builder = builder.header("x-tofu-tenant-id", t);
    }
    if let Some(o) = owner {
        builder = builder.header("x-tofu-owner-id", o);
    }
    let req = builder
        .body(Full::new(Bytes::from(serde_json::to_vec(&body).unwrap())))
        .unwrap();
    let resp = sender.send_request(req).await.unwrap();
    let status = resp.status();
    let raw = resp.into_body().collect().await.unwrap().to_bytes();
    let parsed: Value = serde_json::from_slice(&raw).unwrap();
    (status, parsed)
}

#[tokio::test]
async fn http_post_v1_sql_end_to_end_with_auth_and_tenant_isolation() {
    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(open_test_db(&dir));

    let scope_a = Scope::new("http-t1", "alice").unwrap();
    let scope_b = Scope::new("http-t2", "bob").unwrap();

    db.create_session(
        &scope_a,
        CreateSessionRequest {
            session_id: Some("http-s1".into()),
            title: "Alice Session".into(),
            ..Default::default()
        },
    )
    .unwrap();
    db.commit_frame(
        &scope_a,
        "http-s1",
        "main",
        ExecutionFrame {
            steps: vec![step_with_usage(
                "alice-st0",
                StepRole::Assistant,
                StepStatus::Completed,
                "Alice result",
                TokenUsage {
                    input_tokens: 150,
                    output_tokens: 50,
                    cached_tokens: 20,
                    cost_micro_usd: 1_234,
                },
                None,
            )],
            ..Default::default()
        },
    )
    .unwrap();

    db.create_session(
        &scope_b,
        CreateSessionRequest {
            session_id: Some("http-s1".into()),
            title: "Bob Secret Session".into(),
            ..Default::default()
        },
    )
    .unwrap();

    let server = start_server(
        Arc::clone(&db),
        ServerConfig {
            bind_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
            bearer_token: Some("secret-sql-token".into()),
            require_explicit_scope: true,
        },
    )
    .await
    .unwrap();
    let addr = server.local_addr();

    // 1. Missing bearer token -> 401 Unauthorized.
    let (status_unauth, _) = http_post_json(
        addr,
        "/v1/sql",
        None,
        Some("http-t1"),
        Some("alice"),
        json!({"sql": "SELECT COUNT(*) FROM sessions"}),
    )
    .await;
    assert_eq!(status_unauth, StatusCode::UNAUTHORIZED);

    // 2. Parameterized analytical SQL for Tenant 1 -> 200 OK & isolated from Tenant 2.
    let (status_ok, body_ok) = http_post_json(
        addr,
        "/v1/sql",
        Some("secret-sql-token"),
        Some("http-t1"),
        Some("alice"),
        json!({
            "sql": "SELECT s.title, SUM(st.cost_micro_usd) AS cost
                    FROM sessions s
                    LEFT JOIN steps st ON s.session_id = st.session_id
                    WHERE s.session_id = ?
                    GROUP BY s.title",
            "params": ["http-s1"]
        }),
    )
    .await;
    assert_eq!(status_ok, StatusCode::OK);
    let parsed: SqlQueryResult = serde_json::from_value(body_ok).unwrap();
    assert_eq!(parsed.columns, vec!["title", "cost"]);
    assert_eq!(parsed.row_count, 1);
    assert_eq!(parsed.rows, vec![vec![json!("Alice Session"), json!(1234)]]);

    // 3. Mutating SQL -> 403 Forbidden (`sql_authorizer_denied`).
    let (status_denied, body_denied) = http_post_json(
        addr,
        "/v1/sql",
        Some("secret-sql-token"),
        Some("http-t1"),
        Some("alice"),
        json!({"sql": "DELETE FROM steps"}),
    )
    .await;
    assert_eq!(status_denied, StatusCode::FORBIDDEN);
    assert_eq!(body_denied["error"]["code"], json!("sql_authorizer_denied"));

    server.shutdown().await;
}

// ============================================================================
// 7B. End-to-End C ABI `sql.query` Test
// ============================================================================

fn ffi_exec(handle: *mut TofuHarnessHandle, op: &str, payload: Value) -> (i32, Option<Value>, Option<Value>) {
    let op_c = CString::new(op).unwrap();
    let req_c = CString::new(payload.to_string()).unwrap();
    let mut resp_ptr: *mut c_char = ptr::null_mut();
    let mut err_ptr: *mut c_char = ptr::null_mut();

    let rc = unsafe {
        tofu_harness_exec_json(
            handle,
            op_c.as_ptr(),
            req_c.as_ptr(),
            &mut resp_ptr,
            &mut err_ptr,
        )
    };

    let resp = if !resp_ptr.is_null() {
        let s = unsafe { CStr::from_ptr(resp_ptr) }.to_str().unwrap().to_owned();
        unsafe { tofu_harness_free_string(resp_ptr) };
        Some(serde_json::from_str(&s).unwrap())
    } else {
        None
    };

    let err = if !err_ptr.is_null() {
        let s = unsafe { CStr::from_ptr(err_ptr) }.to_str().unwrap().to_owned();
        unsafe { tofu_harness_free_string(err_ptr) };
        Some(serde_json::from_str(&s).unwrap())
    } else {
        None
    };

    (rc, resp, err)
}

#[test]
fn c_abi_sql_query_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let path_c = CString::new(dir.path().to_str().unwrap()).unwrap();
    let mut handle: *mut TofuHarnessHandle = ptr::null_mut();

    let rc = unsafe {
        tofu_harness_open(path_c.as_ptr(), TOFU_HARNESS_DURABILITY_STRICT, &mut handle)
    };
    assert_eq!(rc, TOFU_HARNESS_OK);
    assert!(!handle.is_null());

    let scope = json!({"tenant_id": "ffi-t1", "owner_id": "ffi-u1"});

    let (rc, _, _) = ffi_exec(
        handle,
        "create_session",
        json!({"scope": scope, "session_id": "ffi-s1", "title": "FFI Analytics"}),
    );
    assert_eq!(rc, TOFU_HARNESS_OK);

    let (rc, _, _) = ffi_exec(
        handle,
        "commit_frame",
        json!({
            "scope": scope,
            "session_id": "ffi-s1",
            "branch": "main",
            "frame": {
                "steps": [{
                    "role": "assistant",
                    "content": "FFI step",
                    "token_usage": {
                        "input_tokens": 300,
                        "output_tokens": 120,
                        "cached_tokens": 40,
                        "cost_micro_usd": 4_500
                    }
                }]
            }
        }),
    );
    assert_eq!(rc, TOFU_HARNESS_OK);

    // Execute analytical SQL via `"sql.query"`.
    let (rc, resp, err) = ffi_exec(
        handle,
        "sql.query",
        json!({
            "scope": scope,
            "sql": "SELECT session_id, SUM(cost_micro_usd) AS cost, SUM(input_tokens + output_tokens) AS tokens
                    FROM steps WHERE session_id = ? GROUP BY session_id",
            "params": ["ffi-s1"]
        }),
    );
    assert_eq!(rc, TOFU_HARNESS_OK, "unexpected FFI error: {err:?}");
    let sql_res: SqlQueryResult = serde_json::from_value(resp.unwrap()).unwrap();
    assert_eq!(sql_res.columns, vec!["session_id", "cost", "tokens"]);
    assert_eq!(sql_res.rows, vec![vec![json!("ffi-s1"), json!(4500), json!(420)]]);

    // Authorizer denial over FFI returns TOFU_HARNESS_ERR_INVALID_ARG + `sql_authorizer_denied`.
    let (rc_deny, resp_deny, err_deny) = ffi_exec(
        handle,
        "sql.query",
        json!({
            "scope": scope,
            "sql": "DROP TABLE steps",
            "params": []
        }),
    );
    assert_eq!(rc_deny, TOFU_HARNESS_ERR_INVALID_ARG);
    assert!(resp_deny.is_none());
    assert_eq!(
        err_deny.unwrap()["error"]["code"],
        json!("sql_authorizer_denied")
    );

    unsafe { tofu_harness_close(handle) };
}

// ============================================================================
// 7C. End-to-End CLI `tofu-harness-db sql` Test
// ============================================================================

#[test]
fn cli_sql_subcommand_table_json_tenant_scope_and_security() {
    let dir = tempfile::tempdir().unwrap();
    {
        let db = open_test_db(&dir);
        let scope1 = Scope::new("1", "1").unwrap();
        let scope2 = Scope::new("2", "2").unwrap();

        db.create_session(
            &scope1,
            CreateSessionRequest {
                session_id: Some("cli-s1".into()),
                title: "CLI Analytics".into(),
                ..Default::default()
            },
        )
        .unwrap();
        db.commit_frame(
            &scope1,
            "cli-s1",
            "main",
            ExecutionFrame {
                steps: vec![step_with_usage(
                    "cli-st0",
                    StepRole::Assistant,
                    StepStatus::Completed,
                    "Hello CLI",
                    TokenUsage {
                        input_tokens: 200,
                        output_tokens: 100,
                        cached_tokens: 25,
                        cost_micro_usd: 2_500,
                    },
                    None,
                )],
                ..Default::default()
            },
        )
        .unwrap();

        db.create_session(
            &scope2,
            CreateSessionRequest {
                session_id: Some("cli-s2".into()),
                title: "Tenant 2 Private".into(),
                ..Default::default()
            },
        )
        .unwrap();
        db.sync().unwrap();
    }

    let bin = env!("CARGO_BIN_EXE_tofu-harness-db");
    let data_dir = dir.path().to_str().unwrap();

    // 1. `--format json` with explicit `--tenant-id 1 --owner-id 1`.
    let out_json = Command::new(bin)
        .args([
            "sql",
            "--data-dir",
            data_dir,
            "--tenant-id",
            "1",
            "--owner-id",
            "1",
            "--format",
            "json",
            "SELECT session_id, branch, cost_micro_usd FROM steps",
        ])
        .output()
        .unwrap();
    assert!(
        out_json.status.success(),
        "CLI json failed: {}",
        String::from_utf8_lossy(&out_json.stderr)
    );
    let parsed: SqlQueryResult = serde_json::from_slice(&out_json.stdout).unwrap();
    assert_eq!(parsed.columns, vec!["session_id", "branch", "cost_micro_usd"]);
    assert_eq!(parsed.rows, vec![vec![json!("cli-s1"), json!("main"), json!(2500)]]);

    // 2. `--format table` (default) renders clean aligned ASCII table.
    let out_table = Command::new(bin)
        .args([
            "sql",
            "--data-dir",
            data_dir,
            "--tenant-id",
            "1",
            "--owner-id",
            "1",
            "--format",
            "table",
            "SELECT session_id, cost_micro_usd FROM steps",
        ])
        .output()
        .unwrap();
    assert!(
        out_table.status.success(),
        "CLI table failed: {}",
        String::from_utf8_lossy(&out_table.stderr)
    );
    let table_str = String::from_utf8(out_table.stdout).unwrap();
    assert!(table_str.contains("| session_id | cost_micro_usd |"), "got:\n{table_str}");
    assert!(table_str.contains("| cli-s1     | 2500           |"), "got:\n{table_str}");
    assert!(table_str.contains("(1 row,"), "got:\n{table_str}");

    // 3. Tenant 2 sees ONLY Tenant 2's session and ZERO of Tenant 1's steps.
    let out_t2 = Command::new(bin)
        .args([
            "sql",
            "--data-dir",
            data_dir,
            "--tenant-id",
            "2",
            "--owner-id",
            "2",
            "--format",
            "json",
            "SELECT session_id FROM sessions",
        ])
        .output()
        .unwrap();
    assert!(out_t2.status.success());
    let parsed_t2: SqlQueryResult = serde_json::from_slice(&out_t2.stdout).unwrap();
    assert_eq!(parsed_t2.rows, vec![vec![json!("cli-s2")]]);

    // 4. Mutating SQL fails non-zero via CLI with authorizer denial on stderr.
    let out_deny = Command::new(bin)
        .args([
            "sql",
            "--data-dir",
            data_dir,
            "--tenant-id",
            "1",
            "--owner-id",
            "1",
            "DROP TABLE sessions",
        ])
        .output()
        .unwrap();
    assert!(!out_deny.status.success());
    let stderr = String::from_utf8_lossy(&out_deny.stderr);
    assert!(
        stderr.contains("authorizer"),
        "expected authorizer error on stderr, got: {stderr}"
    );
}
