# `tofu-harness-db`

**Standalone, pure-Rust Agent Harness Database** — O(1) COW writable branches, atomic execution frames, certified O(delta) context continuations, zero-rework crash frontier recovery, transactional BM25 + HNSW hybrid memory, and a **strictly read-only, multi-tenant-isolated Analytical SQL Engine** in one embedded binary, HTTP/SSE server, or C-ABI shared library.

Core storage, indexing, branching, server, and CLI are 100% pure Rust (pass `--no-default-features` for zero C dependencies); default builds enable the `sql` feature for full declarative SQL analytics over lock-free MVCC virtual tables. Dual-licensed `MIT OR Apache-2.0`.

---

## Why `tofu-harness-db`? (The 5 Moat Capabilities)

1. **O(1) COW Writable Branches, Structural Diff & 3-Way Semantic Merge**
   - Fork any live agent session into 16, 64, or 256+ parallel exploration branches in **O(1)** via content-addressed COW B+Tree root cloning (`tofu-engine`).
   - Diff branches structurally while skipping identical subtrees in O(1), then 3-way merge winning branches — cleanly reconciling steps, structured KV state, tool ledgers, AND BM25 + HNSW hybrid memories with exact conflict detection.
2. **Atomic Execution Frames with Idempotent Receipts & CAS Fencing**
   - Commit steps, BLAKE3 Merkle hashes, tool intents/completions, hybrid memory upserts/deletes, structured agent KV, and transactional outbox events in **ONE ACID WAL transaction**.
   - Duplicate retries with the same `command_id` and digest return the exact cached `FrameCommitReceipt` without duplicating steps or tool effects; mismatched digests fail closed (`IdempotencyConflict`).
3. **Certified O(delta) Context Continuation**
   - Every `StepNode` carries a tamper-evident BLAKE3 `content_hash` and running `chain_digest` over `0..=ordinal`.
   - `read_context_since` verifies the caller's `ContextCursor` in a single O(log N) anchor lookup and scans **only** `ordinal > certified_ordinal` (zero prefix scans!). Compaction, history edits, branch switches, or forged cursors automatically fall back to a full cryptographically verified rebuild — never silently returning stale context.
4. **Zero-Rework Crash Frontier Recovery**
   - `recover_frontier` inspects the exact durable tip after a crash or restart, separating **completed steps & reusable tool outputs** (never re-run completed tools or re-pay LLM tokens) from **unresolved `Intent` / `Running` tool calls** (explicitly flagged `OutcomeUnknown` for deterministic reconciliation).
5. **Unified Branch-Isolated Hybrid Memory & Time-Travel Checkpoints**
   - Okapi BM25 inverted postings, corpus stats, and Malkov & Yashunin HNSW dense vector graphs (`tofu-harness-index`) live directly inside the branch's COW B+Tree — zero sidecar files, atomic commits, and 100% branch isolation!
   - Native durable workflow/LangGraph checkpoints pin exact COW roots via `tofu-engine` snapshot pins so `time_travel_fork` spawns a writable branch from **any** historical checkpoint in O(1).
6. **Declarative Read-Only Analytical SQL Engine (`sql` default feature)**
   - Run ad-hoc cost, latency, failure-rate, and token analytics across sessions and forked COW branches with full SQL power (`SELECT`, `WHERE`, `GROUP BY`, `HAVING`, `INNER/LEFT/CROSS JOIN`, CTEs `WITH`/`WITH RECURSIVE`, Window Functions, `json_extract(...)`, `LIKE`, `GLOB`, `UNION`, `ORDER BY`, `LIMIT`).
   - Backed by 7 multi-tenant-scoped eponymous-only virtual tables (`sessions`, `branches`, `steps`, `tool_effects`, `memories`, `checkpoints`, `kv_state`) reading directly from lock-free MVCC `tofu-engine` snapshots with predicate pushdown on `session_id`, `branch`, `ordinal`, and local keys.
   - Enforced strictly read-only via SQLite's authorizer + 30-second structural progress-handler timeout; zero cross-tenant visibility. Pass `--no-default-features` for minimal zero-C pure-Rust builds.

---

## Architecture

```text
+-------------------------------------------------------------------------+
|                 tofu-harness-db (Rust API / HTTP+SSE / CLI / C ABI)     |
+------------------------------------+------------------------------------+
|  Agent Domain & Transactions       |  Zero-Overhead KV Adapter          |
|  - Sessions & O(1) COW Branches    |  - ReadSnapshotKv -> KvRead        |
|  - Atomic ExecutionFrames          |  - WriteTxKv      -> KvWrite       |
|  - Merkle Certified Context Cursor +------------------------------------+
|  - Crash Frontier Recovery         |  tofu-harness-index (Pure Rust)    |
|  - LangGraph Checkpoints & Fork    |  - Transactional Okapi BM25        |
|  - Content-Addressed Artifacts     |  - Transactional HNSW Vector ANN   |
|  - Real-Time Scoped SSE Broadcast  |  - Reciprocal Rank Fusion (RRF)    |
+------------------------------------+------------------------------------+
|                       tofu-engine (Pure Rust)                           |
|  Content-Addressed COW B+Tree (B=32) | Hash-Chained WAL | Dual CONTROL  |
|  1 MiB Deduplicated Blobs | AES-256-GCM AEAD | ReadOnlyShadowVfs Verify |
+-------------------------------------------------------------------------+
```

---

## 30-Second Rust Quickstart

```rust
use serde_json::json;
use tofu_harness_db::{
    ConflictPolicy, CreateSessionRequest, ExecutionFrame, HarnessConfig, HarnessDb,
    HybridQuery, MemoryUpsert, Scope, StepInput, StepRole,
};

let db = HarnessDb::open("./my-agent-db", HarnessConfig::default())?;
let scope = Scope::new("acme", "agent-1")?;

let session = db.create_session(&scope, CreateSessionRequest {
    title: "Refactor query planner".into(),
    ..Default::default()
})?;

let receipt = db.commit_frame(&scope, &session.session_id, "main", ExecutionFrame {
    command_id: Some("cmd-1".into()),
    steps: vec![StepInput::completed(StepRole::User, "Speed up TPC-H Q9")],
    memory_upserts: vec![MemoryUpsert {
        id: "m0".into(),
        namespace: "facts".into(),
        text: "Baseline TPC-H Q9 p99 latency is 480ms".into(),
        embedding: Some(vec![0.9, 0.1, 0.0, 0.0]),
        metadata: json!({"kind": "baseline"}),
        created_at_ms: None,
    }],
    ..Default::default()
})?;

// Fork an isolated writable branch in O(1), explore, search, and merge back!
db.fork_branch(&scope, &session.session_id, "main", "exp-simd", json!({}))?;
db.upsert_memory(&scope, &session.session_id, "exp-simd", MemoryUpsert {
    id: "m1".into(),
    namespace: "facts".into(),
    text: "Vectorized SIMD bloom-filter join reaches 112ms p99".into(),
    embedding: Some(vec![0.1, 0.9, 0.0, 0.0]),
    metadata: json!({"winner": true}),
    created_at_ms: None,
})?;

let hits = db.search_memory(
    &scope, &session.session_id, "exp-simd",
    &HybridQuery::hybrid("SIMD bloom-filter", vec![0.1, 0.9, 0.0, 0.0], 5),
)?;
assert_eq!(hits[0].doc_id, "m1");

// Merge winning branch into main & read ONLY new delta steps!
db.merge_branch(&scope, &session.session_id, "exp-simd", "main", ConflictPolicy::AbortOnConflict)?;
let delta = db.read_context_since(&scope, &session.session_id, "main", Some(receipt.cursor))?;
assert!(!delta.full_rebuild);
```

Run the full 16-branch example:

```bash
cargo run --manifest-path packages/tofu-harness-db/Cargo.toml --example agent_branching_quickstart
```

---

## 30-Second HTTP / JSON / SSE Quickstart

Start the standalone server:

```bash
tofu-harness-db init  --data-dir ./harness-data
tofu-harness-db serve --data-dir ./harness-data --bind 127.0.0.1:7432
```

Exercise the REST + SSE API:

```bash
# Create session (multi-tenant scope headers supported on every route)
curl -s -X POST http://127.0.0.1:7432/v1/sessions \
  -H 'Content-Type: application/json' \
  -H 'X-Tofu-Tenant-Id: acme' -H 'X-Tofu-Owner-Id: agent-1' \
  -d '{"session_id":"s1","title":"Demo"}'

# Commit an atomic execution frame
curl -s -X POST http://127.0.0.1:7432/v1/sessions/s1/branches/main/frames \
  -H 'Content-Type: application/json' \
  -H 'X-Tofu-Tenant-Id: acme' -H 'X-Tofu-Owner-Id: agent-1' \
  -d '{"command_id":"cmd-1","steps":[{"role":"user","content":"Hello agent!"}]}'

# Subscribe to real-time tenant-scoped commit events (SSE)
curl -N http://127.0.0.1:7432/v1/events/stream \
  -H 'X-Tofu-Tenant-Id: acme' -H 'X-Tofu-Owner-Id: agent-1'
```

### Offline Operations & Analytical SQL CLI

```bash
# Ad-hoc cost, token, and failure-rate analytics across COW branches (table or JSON)
tofu-harness-db sql --data-dir ./harness-data --tenant-id acme --owner-id agent-1 --format table "
  SELECT
    b.branch,
    json_extract(b.metadata_json, '$.model') AS model,
    COUNT(s.ordinal) AS steps,
    SUM(s.cost_micro_usd) AS total_cost_micro_usd,
    SUM(s.input_tokens + s.output_tokens) AS total_tokens
  FROM branches b
  LEFT JOIN steps s ON b.session_id = s.session_id AND b.branch = s.branch
  GROUP BY b.branch, model
  ORDER BY total_cost_micro_usd DESC
"

tofu-harness-db sql --data-dir ./harness-data --tenant-id acme --owner-id agent-1 --format json \
  "SELECT tool_name, state_kind, COUNT(*) AS calls FROM tool_effects GROUP BY tool_name, state_kind"

tofu-harness-db inspect --data-dir ./harness-data
tofu-harness-db verify  --data-dir ./harness-data
tofu-harness-db backup  --data-dir ./harness-data --backup-dir ./harness-backup
tofu-harness-db restore --backup-dir ./harness-backup --data-dir ./harness-restored
tofu-harness-db salvage --data-dir ./harness-data --output-dir ./harness-salvaged
```

---

## Declarative SQL Analytics (Rust / HTTP / C ABI)

7 multi-tenant-scoped virtual tables are available out of the box (`default = ["sql"]`):

| Virtual Table | Columns |
| --- | --- |
| `sessions` | `session_id`, `title`, `default_branch`, `created_at_ms`, `updated_at_ms`, `metadata_json` |
| `branches` | `session_id`, `branch`, `parent_branch`, `generation`, `head_root`, `created_at_ms`, `updated_at_ms`, `metadata_json` |
| `steps` | `session_id`, `branch`, `ordinal`, `step_id`, `parent_step_id`, `role`, `status`, `content`, `input_tokens`, `output_tokens`, `cached_tokens`, `cost_micro_usd`, `content_hash`, `chain_digest`, `created_at_ms`, `structured_payload_json` |
| `tool_effects` | `session_id`, `branch`, `call_id`, `tool_name`, `args_hash`, `idempotency_key`, `state_kind`, `output_json`, `error_text`, `created_at_ms` |
| `memories` | `session_id`, `branch`, `memory_id`, `namespace`, `text`, `has_embedding`, `metadata_json`, `created_at_ms` |
| `checkpoints` | `session_id`, `branch`, `checkpoint_id`, `parent_checkpoint_id`, `step_ordinal`, `created_at_ms`, `metadata_json` |
| `kv_state` | `session_id`, `branch`, `key`, `value_json` |

```rust
// Rust API (parameterized `?` binding + cumulative window cost per branch)
let report = db.query_sql(
    scope.clone(),
    "SELECT
        branch,
        ordinal,
        role,
        cost_micro_usd,
        SUM(cost_micro_usd) OVER (PARTITION BY branch ORDER BY ordinal) AS cumulative_cost
     FROM steps
     WHERE session_id = ? AND status = ?
     ORDER BY branch, ordinal",
    &[json!("s1"), json!("completed")],
)?;
```

```bash
# HTTP API (`POST /v1/sql`, strictly scoped by X-Tofu-Tenant-Id / X-Tofu-Owner-Id)
curl -s -X POST http://127.0.0.1:7432/v1/sql \
  -H 'Content-Type: application/json' \
  -H 'X-Tofu-Tenant-Id: acme' -H 'X-Tofu-Owner-Id: agent-1' \
  -d '{
    "sql": "SELECT branch, SUM(cost_micro_usd) AS cost, SUM(input_tokens + output_tokens) AS tokens FROM steps WHERE session_id = ? GROUP BY branch",
    "params": ["s1"]
  }'
```

For minimal zero-C pure-Rust embeddings without SQL analytics, depend on `tofu-harness-db` with `default-features = false` (or `cargo build --no-default-features`).

---

## C ABI (`cdylib`)

Build `libtofu_harness_db.so` / `.dylib` / `.dll` and include [`include/tofu_harness_db.h`](include/tofu_harness_db.h):
- `tofu_harness_open(path_utf8, durability, &handle)`
- `tofu_harness_exec_json(handle, op_utf8, req_json_utf8, &resp_json, &err_json)` (including `"sql.query"`)
- `tofu_harness_free_string(ptr)`
- `tofu_harness_close(handle)`

---

## Engineering Guarantees

- **`#![deny(unsafe_code)]`** across all core storage, indexing, domain, server, and CLI modules (`#[allow(unsafe_code)]` isolated strictly to the C ABI module with `catch_unwind` guards and the two mandatory `rusqlite::vtab` trait impls in `src/sql.rs`, with zero `unsafe` blocks in `src/sql.rs`).
- **Single-user speed now, multi-tenant enterprise seam preserved**: explicit `Scope { tenant_id, owner_id }` on every single API, SQL query, and SSE subscription.
- **Zero hidden env-var knobs & zero hardware-derived work limits**.
- **Crash-safe at-rest encryption**: optional AES-256-GCM with fresh random 96-bit CSPRNG nonces per block/WAL frame.
- **Zero-mutation offline verification & salvage**: `verify_offline` and `salvage_offline` run exclusively through `ReadOnlyShadowVfs`.

## License

Dual-licensed under either [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE) at your option.
