# `tofu-harness-db`

**Standalone, pure-Rust Agent Harness Database** — O(1) COW writable branches, atomic execution frames, certified O(delta) context continuations, zero-rework crash frontier recovery, and transactional BM25 + HNSW hybrid memory in one embedded binary, HTTP/SSE server, or C-ABI shared library.

Zero C/SQLite dependencies. Zero sidecar vector databases. Zero framework lock-in. Dual-licensed `MIT OR Apache-2.0`.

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

### Offline Operations CLI

```bash
tofu-harness-db inspect --data-dir ./harness-data
tofu-harness-db verify  --data-dir ./harness-data
tofu-harness-db backup  --data-dir ./harness-data --backup-dir ./harness-backup
tofu-harness-db restore --backup-dir ./harness-backup --data-dir ./harness-restored
tofu-harness-db salvage --data-dir ./harness-data --output-dir ./harness-salvaged
```

---

## C ABI (`cdylib`)

Build `libtofu_harness_db.so` / `.dylib` / `.dll` and include [`include/tofu_harness_db.h`](include/tofu_harness_db.h):
- `tofu_harness_open(path_utf8, durability, &handle)`
- `tofu_harness_exec_json(handle, op_utf8, req_json_utf8, &resp_json, &err_json)`
- `tofu_harness_free_string(ptr)`
- `tofu_harness_close(handle)`

---

## Engineering Guarantees

- **100% Pure Rust, `#![deny(unsafe_code)]`** across all core storage, indexing, server, and CLI modules (`#[allow(unsafe_code)]` isolated strictly to the C ABI module with `catch_unwind` guards).
- **Single-user speed now, multi-tenant enterprise seam preserved**: explicit `Scope { tenant_id, owner_id }` on every single API and SSE subscription.
- **Zero hidden env-var knobs & zero hardware-derived work limits**.
- **Crash-safe at-rest encryption**: optional AES-256-GCM with fresh random 96-bit CSPRNG nonces per block/WAL frame.
- **Zero-mutation offline verification & salvage**: `verify_offline` and `salvage_offline` run exclusively through `ReadOnlyShadowVfs`.

## License

Dual-licensed under either [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE) at your option.
