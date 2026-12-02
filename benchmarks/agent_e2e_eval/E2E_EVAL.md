# `tofu-harness-db` End-to-End Multi-Branch Agent Harness Evaluation (`E2E_EVAL.md`)

Deterministic, reproducible end-to-end evaluation executing the **exact same `AgentOrchestrator<B>`** across three pluggable `AgentStorageBackend` implementations under matched **`Durability::Strict`** durability:
1. **`tofu-harness-db`**: O(1) COW writable branches, atomic `ExecutionFrame`s, certified O(delta) BLAKE3 Merkle context cursors, idempotent `Intent -> Completed` tool receipts, branch-isolated BM25+HNSW+RRF hybrid memory, and `ReadOnlyShadowVfs` crash frontier recovery.
2. **Strong SQLite 3.46.0 (`WAL` + `synchronous=FULL` + 64 MiB cache + FTS5 + BLOB cosine)**: LangGraph `SqliteSaver`-style shared-parent relational schema with pooled connections, cached prepared statements, and `BEGIN IMMEDIATE` retry.
3. **JSONL File Harness**: Codex / Claude Code-style append-only `.jsonl` transcript & memory files with `sync_data()` per commit and file-copy branching.

## 1. Test Environment, Storage Tiers & Reproduction

| Parameter | Value |
|---|---|
| Timestamp (UTC) | `2026-12-02T08:58:50Z` |
| OS / Kernel | `Linux 6.8.0-149-generic x86_64 GNU/Linux` |
| CPU | `AMD EPYC 7402 24-Core Processor` (96 logical cores) |
| RAM | `1007.7 GiB` |
| Rust Toolchain | `rustc 1.100.0 (0ef1bc386 2026-11-09)` |
| Bundled SQLite (`rusqlite 0.32.1`) | `3.46.0` (WAL + `synchronous=FULL` + 64 MiB cache + FTS5) |
| Build Profile | `release (optimized)` |
| Storage Tier **`tmpfs`** | `/dev/shm/.tmpZBlUVd` on `tmpfs` (`df -T`: **`tmpfs`**, RAM (tmpfs, zero physical disk fsync)) |
| Storage Tier **`disk`** | `/tmp/.tmpoTr9UD` on `/dev/mapper/ubuntu--vg-ubuntu--lv` (`df -T`: **`ext4`**, HDD (ROTA=1, ST16000NM001G-2K)) |

### Exact Reproduction Command

```bash
cargo run --offline --release --manifest-path benchmarks/agent_e2e_eval/Cargo.toml -- \
  --tmpfs-root /dev/shm \
  --disk-root "${TMPDIR:-/tmp}" \
  --output benchmarks/agent_e2e_eval/results.json \
  --markdown benchmarks/agent_e2e_eval/E2E_EVAL.md
```

## 2. Executive Summary (Cross-Tier Headlines)

| Storage Tier | Scenario A: `tofu` Total Harness Overhead vs SQLite / JSONL | Scenario A: Context Continuation P50 (`tofu` vs SQLite / JSONL) | Scenario A: Cross-Branch Contamination | Scenario B: Wasted Tokens / Redundant Tools (`tofu` vs SQLite K=25 / Stateless) | Scenario C @ 10000-Step Context Assembly P50 (`tofu` vs SQLite / JSONL) |
|---|---|---|---|---|---|
| **`tmpfs`** (`tmpfs`) | **634.2 ms** vs 434.1 ms (0.68×) / 1047.9 ms (1.65×) | **0.049 ms** vs 0.853 ms / 0.481 ms | **0.0%** (0 / 456 probes) | **0 tok / 0 tools** vs 161000 tok / 7 tools (K=25) & 2001000 tok / 87 tools (stateless) | **0.037 ms** vs 23.97 ms (**650×**) / 33.21 ms (**900×**) |
| **`disk`** (`ext4`) | **4119.7 ms** vs 16857.4 ms (4.09×) / 12164.3 ms (2.95×) | **0.134 ms** vs 0.701 ms / 1.130 ms | **0.0%** (0 / 456 probes) | **0 tok / 0 tools** vs 161000 tok / 7 tools (K=25) & 2001000 tok / 87 tools (stateless) | **0.086 ms** vs 24.36 ms (**285×**) / 39.29 ms (**459×**) |

## 3. Scenario A — Deep Research / SWE Tree-of-Thought Exploration

Workload: **150 shared base steps + 300 embedded 128-dim code/doc memories** on `main` -> fork **32 parallel candidate fix branches** -> **8 concurrent workers** execute **10 LLM+tool steps + 5 branch-local discovery memories** per branch with certified context assembly & hybrid memory recall at every step -> audit **0.0% cross-branch memory contamination** across all branches & `main` -> structurally diff all **32 branches** against `main` -> select deterministic winner (`cand-07`) and execute divergent **3-way semantic merge** back to `main`.

### 3.1 Storage Tier: `tmpfs` (`tmpfs`, RAM (tmpfs, zero physical disk fsync))

| Backend | Total Harness Wall (ms) | Base Ingest (ms) | 32-Branch Fork (ms) | Parallel Explore Wall (ms) | Diff All 32 Branches (ms) | Winner Merge (ms) | Fork+Diff+Merge Total (ms) | Final Disk (MB) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| **`tofu-harness-db`** | 634.20 | 282.59 | 0.52 (0.02/br) | 314.57 | 25.44 | 7.47 | 33.43 | 20.44 |
| `sqlite-wal-full` | 434.12 | 8.86 | 1.49 (0.05/br) | 375.73 | 37.33 | 3.04 | 41.85 | 13.71 |
| `jsonl-file-harness` | 1047.94 | 6.02 | 26.37 (0.82/br) | 185.79 | 194.21 | 5.62 | 226.21 | 21.18 |

| Backend | Total Context-Assembly Overhead (ms) | Continuation P50 / P99 (ms) | Continuation Avg `steps_scanned` | Step Commit P50 / P99 (ms) | Hybrid Recall P50 / P99 (ms) | Cluster Precision@5 | Self-Discovery Recall | Cross-Branch Leakage Rate | Structural Diff Work |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---|
| **`tofu-harness-db`** | 54.47 | 0.049 / 0.502 | 1.0 | 5.46 / 14.34 | 2.450 / 4.943 | 100.0% | 100.0% | **0.0%** (0/456) | `pages_visited=198.4`, **`subtrees_skipped=437.7`** |
| `sqlite-wal-full` | 306.04 | 0.853 / 1.670 | 155.0 | 0.82 / 54.44 | 2.504 / 14.521 | 100.0% | 100.0% | **0.0%** (0/456) | `rows_scanned=620` |
| `jsonl-file-harness` | 164.93 | 0.481 / 0.709 | 155.0 | 0.06 / 0.14 | 3.234 / 4.792 | 100.0% | 100.0% | **0.0%** (0/456) | `lines_scanned=921` |

### 3.2 Storage Tier: `disk` (`ext4`, HDD (ROTA=1, ST16000NM001G-2K))

| Backend | Total Harness Wall (ms) | Base Ingest (ms) | 32-Branch Fork (ms) | Parallel Explore Wall (ms) | Diff All 32 Branches (ms) | Winner Merge (ms) | Fork+Diff+Merge Total (ms) | Final Disk (MB) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| **`tofu-harness-db`** | 4119.67 | 703.65 | 815.54 (25.49/br) | 2468.13 | 31.29 | 23.46 | 870.29 | 20.46 |
| `sqlite-wal-full` | 16857.41 | 365.23 | 843.86 (26.37/br) | 15540.92 | 20.53 | 26.59 | 890.98 | 15.51 |
| `jsonl-file-harness` | 12164.34 | 1188.24 | 2807.43 (87.73/br) | 7278.38 | 159.56 | 79.32 | 3046.31 | 21.18 |

| Backend | Total Context-Assembly Overhead (ms) | Continuation P50 / P99 (ms) | Continuation Avg `steps_scanned` | Step Commit P50 / P99 (ms) | Hybrid Recall P50 / P99 (ms) | Cluster Precision@5 | Self-Discovery Recall | Cross-Branch Leakage Rate | Structural Diff Work |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---|
| **`tofu-harness-db`** | 100.82 | 0.134 / 0.372 | 1.0 | 46.81 / 450.59 | 3.361 / 6.223 | 100.0% | 100.0% | **0.0%** (0/456) | `pages_visited=198.4`, **`subtrees_skipped=437.7`** |
| `sqlite-wal-full` | 290.55 | 0.701 / 2.012 | 155.0 | 72.26 / 4845.12 | 1.203 / 11.701 | 100.0% | 100.0% | **0.0%** (0/456) | `rows_scanned=620` |
| `jsonl-file-harness` | 390.94 | 1.130 / 2.156 | 155.0 | 144.12 / 835.75 | 7.095 / 11.101 | 100.0% | 100.0% | **0.0%** (0/456) | `lines_scanned=921` |

## 4. Scenario B — Mid-Flight Crash & Resume Economics (Real Child-Process `SIGKILL`)

Workload: **200-step long-horizon SWE/deployment task** with **40 expensive side-effect tool calls** (1 every 5 steps: `cargo_full_test_suite`, `docker_build_release_image`, `db_schema_migration_apply`, `staging_canary_deploy`, `regression_perf_gate`), interrupted by **3 real OS `SIGKILL` (`kill -9`, signal 9 verified)** child-process crashes at steps **`[80, 160, 195]`**.

**Transparent Deterministic Cost Model**: `4000 input + 600 output = 4600 tokens/step` at `$3.00/1M input` + `$15.00/1M output` (`$0.0210/step`, ideal task = **920000 tokens / $4.20**); modeled latency = `2.5s/LLM step` + `12.0s/expensive tool` (ideal wall-clock = **980s = 16.3 min**).

### 4.1 Storage Tier: `tmpfs` (`tmpfs`, RAM (tmpfs, zero physical disk fsync))

| Recovery Strategy | Real `SIGKILL` (sig 9) | Offline Shadow Verify | Reopen + Recover P50 / Max (ms) | Wasted Steps | Wasted LLM Tokens | Wasted LLM Cost ($) | Redundant Completed Tools | `OutcomeUnknown` Fenced | Unsafe Blind Side-Effect Retries | Wasted Modeled Time |
|---|---|---|---:|---:|---:|---:|---:|---:|---:|---:|
| **tofu-harness-db (Frontier Recovery + Idempotent Tool Receipts)** | `true` | **PASS (`ReadOnlyShadowVfs`)** | 20.63 / 20.82 | 0 | 0 | $0.000 | 0 | **3 / 3** | 0 | 0.0s (0.0 min) |
| SQLite WAL/FULL Periodic Checkpoint (K=25, No Tool Intent Ledger) | `true` | N/A | 2.74 / 2.81 | 35 | 161000 | $0.735 | 7 | **0 / 3** | 3 | 171.5s (2.9 min) |
| JSONL Unreceipted Transcript Resume (Per-Step sync_data, No Tool Intent Ledger) | `true` | N/A | 1.97 / 2.25 | 3 | 13800 | $0.063 | 0 | **0 / 3** | 3 | 43.5s (0.7 min) |
| Naive Stateless / Unreceipted Restart (Replay from Step 0) | `true` | N/A | N/A (restart) | 435 | 2001000 | $9.135 | 87 | **0 / 3** | 3 | 2131.5s (35.5 min) |

**`tofu-harness-db` Per-Crash-Point Frontier Proof (`tmpfs`)**:

| Crash # | `SIGKILL` Step | Signal 9 | Shadow Verify | Reopen (ms) | `recover_frontier()` (ms) | Total (ms) | Completed Steps Reused | Completed Tools Reused | In-Flight `OutcomeUnknown` Fenced |
|---:|---:|---|---|---:|---:|---:|---:|---:|---:|
| 1 | Step 80 | `true` | `true` | 2.80 | 0.97 | **3.77** | **80 / 80 (100%)** | **16 / 16 (100%)** | **1 / 1** |
| 2 | Step 160 | `true` | `true` | 18.27 | 2.37 | **20.63** | **160 / 160 (100%)** | **32 / 32 (100%)** | **1 / 1** |
| 3 | Step 195 | `true` | `true` | 18.04 | 2.77 | **20.82** | **195 / 195 (100%)** | **39 / 39 (100%)** | **1 / 1** |

### 4.2 Storage Tier: `disk` (`ext4`, HDD (ROTA=1, ST16000NM001G-2K))

| Recovery Strategy | Real `SIGKILL` (sig 9) | Offline Shadow Verify | Reopen + Recover P50 / Max (ms) | Wasted Steps | Wasted LLM Tokens | Wasted LLM Cost ($) | Redundant Completed Tools | `OutcomeUnknown` Fenced | Unsafe Blind Side-Effect Retries | Wasted Modeled Time |
|---|---|---|---:|---:|---:|---:|---:|---:|---:|---:|
| **tofu-harness-db (Frontier Recovery + Idempotent Tool Receipts)** | `true` | **PASS (`ReadOnlyShadowVfs`)** | 6.01 / 6.04 | 0 | 0 | $0.000 | 0 | **3 / 3** | 0 | 0.0s (0.0 min) |
| SQLite WAL/FULL Periodic Checkpoint (K=25, No Tool Intent Ledger) | `true` | N/A | 1.64 / 2.60 | 35 | 161000 | $0.735 | 7 | **0 / 3** | 3 | 171.5s (2.9 min) |
| JSONL Unreceipted Transcript Resume (Per-Step sync_data, No Tool Intent Ledger) | `true` | N/A | 1.00 / 1.06 | 3 | 13800 | $0.063 | 0 | **0 / 3** | 3 | 43.5s (0.7 min) |
| Naive Stateless / Unreceipted Restart (Replay from Step 0) | `true` | N/A | N/A (restart) | 435 | 2001000 | $9.135 | 87 | **0 / 3** | 3 | 2131.5s (35.5 min) |

**`tofu-harness-db` Per-Crash-Point Frontier Proof (`disk`)**:

| Crash # | `SIGKILL` Step | Signal 9 | Shadow Verify | Reopen (ms) | `recover_frontier()` (ms) | Total (ms) | Completed Steps Reused | Completed Tools Reused | In-Flight `OutcomeUnknown` Fenced |
|---:|---:|---|---|---:|---:|---:|---:|---:|---:|
| 1 | Step 80 | `true` | `true` | 1.50 | 0.82 | **2.32** | **80 / 80 (100%)** | **16 / 16 (100%)** | **1 / 1** |
| 2 | Step 160 | `true` | `true` | 4.24 | 1.77 | **6.01** | **160 / 160 (100%)** | **32 / 32 (100%)** | **1 / 1** |
| 3 | Step 195 | `true` | `true` | 4.36 | 1.68 | **6.04** | **195 / 195 (100%)** | **39 / 39 (100%)** | **1 / 1** |

## 5. Scenario C — 10000-Step Multi-Day Continuous Agent Loop (Context Growth Curve)

Continuously grows a single durable session from step 0 through milestones **`[100, 1000, 5000, 10000]`** under matched `Durability::Strict` (advancing in durable `Strict` batches of 200 between probe windows, then executing 10 live single-step turns at each milestone measuring both single-step `Strict` commit latency and cryptographically verified context assembly).

### 5.1 Storage Tier: `tmpfs` (`tmpfs`, RAM (tmpfs, zero physical disk fsync))

| Milestone `N` | `tofu` Context P50 / P99 (ms) | `tofu` `scanned` | SQLite Context P50 / P99 (ms) | SQLite `scanned` | JSONL Context P50 / P99 (ms) | JSONL `scanned` | Context Speedup vs SQLite (P50) | Context Speedup vs JSONL (P50) | Single-Step `Strict` Commit P50 (`tofu` / SQLite / JSONL ms) | Disk @ `N` (`tofu` / SQLite / JSONL MB) |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 100 | **0.053 / 0.069** | **1** | 0.189 / 0.260 | 96 | 0.304 / 0.363 | 96 | **3.6×** | **5.7×** | 0.62 / 0.06 / 0.02 | 0.11 / 0.44 / 0.06 |
| 1000 | **0.037 / 0.049** | **1** | 1.863 / 1.891 | 996 | 3.145 / 3.226 | 996 | **51.0×** | **86.1×** | 0.52 / 0.07 / 0.03 | 0.46 / 1.38 / 0.60 |
| 5000 | **0.023 / 0.033** | **1** | 12.074 / 13.145 | 4996 | 16.565 / 18.495 | 4996 | **514.0×** | **705.2×** | 0.39 / 0.12 / 0.09 | 1.61 / 6.58 / 3.01 |
| 10000 | **0.037 / 0.081** | **1** | 23.969 / 35.118 | 9996 | 33.209 / 37.463 | 9996 | **649.7×** | **900.1×** | 0.63 / 0.18 / 0.10 | 3.06 / 9.16 / 6.01 |

### 5.2 Storage Tier: `disk` (`ext4`, HDD (ROTA=1, ST16000NM001G-2K))

| Milestone `N` | `tofu` Context P50 / P99 (ms) | `tofu` `scanned` | SQLite Context P50 / P99 (ms) | SQLite `scanned` | JSONL Context P50 / P99 (ms) | JSONL `scanned` | Context Speedup vs SQLite (P50) | Context Speedup vs JSONL (P50) | Single-Step `Strict` Commit P50 (`tofu` / SQLite / JSONL ms) | Disk @ `N` (`tofu` / SQLite / JSONL MB) |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 100 | **0.067 / 0.082** | **1** | 0.389 / 0.543 | 96 | 0.615 / 1.021 | 96 | **5.8×** | **9.2×** | 63.27 / 49.98 / 45.76 | 0.11 / 0.44 / 0.06 |
| 1000 | **0.078 / 0.104** | **1** | 2.832 / 3.160 | 996 | 5.720 / 7.112 | 996 | **36.1×** | **73.0×** | 49.84 / 47.36 / 45.18 | 0.46 / 1.38 / 0.60 |
| 5000 | **0.075 / 0.146** | **1** | 14.136 / 18.047 | 4996 | 32.365 / 34.838 | 4996 | **188.8×** | **432.3×** | 46.38 / 33.50 / 42.95 | 1.61 / 6.58 / 3.01 |
| 10000 | **0.086 / 0.107** | **1** | 24.362 / 26.745 | 9996 | 39.289 / 43.697 | 9996 | **284.6×** | **458.9×** | 46.46 / 34.30 / 33.85 | 3.06 / 9.16 / 6.01 |

## 6. Honest Methodology, Scope & Engineering Trade-Offs

### What This Evaluation Directly Measures vs. What It Models

- **Directly Measured (Real Execution, Zero Simulation Shortcuts)**:
  - Every storage commit, `fdatasync` / `FULL` durability flush, BLAKE3 Merkle chain hash & verification, COW B+Tree fork/diff/merge, SQLite WAL/FULL + FTS5 + BLOB cosine query, JSONL append/copy/parse/scan, on-disk byte footprint, and cross-branch memory isolation probe executes live against real storage engines.
  - Scenario B executes **genuine OS child processes terminated with real `SIGKILL` (`kill -9`, verified `signal == Some(9)`)**, offline `ReadOnlyShadowVfs` verification, store reopen, and frontier reconstruction across 3 sequential crash-and-resume lifecycles.
- **Deterministically Modeled (Not Live LLM API Calls)**:
  - LLM token counts (`4,000 input + 600 output / step`), API pricing (`$3/1M input`, `$15/1M output`), LLM generation latency (`2.5 s/step`), and expensive tool latency (`12.0 s/call`) are fixed deterministic models rather than stochastic live API calls. Live production runs additionally experience provider latency variance, prompt-cache TTL expiration, and non-deterministic tool retry durations.
  - In Scenario C, steps between milestone probe windows (`100`, `1,000`, `5,000`, `10,000`) are advanced in durable `Durability::Strict` batches of `200` so the full 10,000-step BLAKE3 Merkle chain is genuinely persisted on rotational HDD without spending 30+ minutes waiting on 30,000 sequential HDD rotations; all probe turns at every milestone execute live single-step `Strict` commits + certified context continuations.

### Honest Backend Comparison & Trade-Offs

- **Why we test BOTH `tmpfs` (`/dev/shm`) AND real disk (`ext4`)**:
  - On `tmpfs`, physical platter rotation / `fdatasync` floor (~50–65 ms on HDD) disappears, exposing the pure CPU, COW B+Tree, Merkle verification, FTS5/BM25+HNSW indexing, and serialization ceiling of each storage architecture.
  - On real disk (`ext4`), single-writer `Strict` commits are dominated by device `fdatasync` latency, while **concurrent multi-branch workloads** (Scenario A's 8 parallel workers) expose `tofu-harness-db`'s Leader-Follower WAL Group Commit advantage over SQLite WAL's single-writer lock.
- **Where SQLite Shared-Parent & JSONL remain competitive**:
  - On small-to-medium corpora (`300` docs in Scenario A), SQLite's shared-parent single-DB schema has compact disk footprint and fast exact BLOB cosine + FTS5 recall, while JSONL achieves zero cross-branch write contention because each branch writes to completely independent files (at the cost of file-copy disk explosion, no shared ACID catalog, no transactional 3-way merge, no crash-safe multi-file atomicity, and O(N) linear reads/diffs/search).
- **Where `tofu-harness-db` delivers decisive end-to-end agent advantages**:
  1. **Flat O(1) Certified Context Assembly**: `~0.02–0.09 ms` (`steps_scanned = 1`) from step 100 all the way to step 10,000 — hundreds to nearly 1,000× faster than full-history cryptographic verification on SQLite and JSONL.
  2. **True Multi-Branch Parallelism + Structural COW Diff & 3-Way Semantic Merge**: O(1) COW forks with `0.0%` cross-branch memory leakage, Leader-Follower WAL group commit across concurrent hypothesis branches, subtree-skipping structural diffs, and single-transaction 3-way semantic merges updating steps, KV, tool ledgers, AND BM25+HNSW indices together.
  3. **Zero-Rework Crash Frontier Recovery with `OutcomeUnknown` Fencing**: Real `SIGKILL` crashes preserve 100% of completed steps and completed tool results (`0` wasted completed-step tokens, `0` redundant completed tool executions) while deterministically fencing every mid-flight side-effect tool as `OutcomeUnknown` instead of silently double-executing migrations or deployments.

