# Rust migration status — 2026-11-26 (read-only)

Scope: answer the owner's two questions with reproducible evidence:

1. Why has the whole-project Tofu→Rust migration not moved forward, and what
   does "marked as complete" mean?
2. What is actually Rust today, what is still Python, what remains, and when
   may anyone claim "migration complete"?

Method: read-only. No product code, live data, `.env`, process or service was
changed. No server was restarted. Rust build/test evidence was **not**
produced: the required remote wrapper refuses on this host (exit 125, missing
Hope CLI/token/DolphinFS/zstd); no local cargo fallback was used. Physical
line counts are used throughout and are labelled as such; they are **not** the
completion criterion.

## Bottom line

**The migration is not complete, and no phase beyond Phase 0 is selected in
the running product.** The live instance runs Python for the HTTP front door,
the execution host, the manager, the SQL storage authority, MCP, channels and
search. It runs **zero Rust production processes and maps no Rust library**
into any serving process. `tofu-db` is the product *default for a fresh
install*, but this instance has not switched: `plan.backend = "sqlite"`, its
`nativePid` is `python -m lib.storage_authority_sql`, and
`data/tofudb-authority` does not exist.

The board row "审计Tofu到Rust迁移的真实进度" is `status: completed`; that
means **the audit was delivered**, not that the migration finished. The row
title contains the migration phrase, the board has no separate migration
state, and that is the owner-visible defect. The audit report itself says
"做了，但不是「整个项目已迁完」" (Global Router Turn
`fe36ab45-46cd-49c0-8d0d-1fe27ed9c5c3`), so the nuance existed in the report
but was lost in the board label.

Progress also **cannot currently be measured by a check**:
`python3 scripts/rust_phase_gate.py --check` exits 2, and
`output/rust_rewrite/inventory.json` (plus its generator) is absent from every
checkout. The repair is owned by another Worker; this report records the
root cause only as evidence for the completion criterion.

## 1. Real volume (acceptance 1)

### 1.1 Tracked code, same measurement for both languages

Command (physical lines, tracked files only; `packages/vendor/` and
`packages/tofu-runtime/vendor/` excluded):

```sh
git ls-files 'packages/**/*.rs' | rg -v '^packages/vendor/|^packages/tofu-runtime/vendor/' | xargs wc -l
git ls-files | rg '\.py$' | rg '^(lib|routes|serverctl_pkg|bootstrap_pkg|desktop|tofu_agent|tofu_db|tofu_workers|export_pkg|packages/tofu-search/tofu_search|packages/tofu-environments|packages/tofu-overleaf-mcp|packages/tofu-mtsso-auth)/|^[^/]+\.py$' | xargs wc -l
```

Output:

```text
Rust tracked (.rs, vendor excluded): 1,008 files, 994,697 physical lines;
974 files after also excluding tofu-runtime/vendor/rayon-core (34 files, 7,438 lines)
  tofu-db              392,068 lines (422 files)
  tofu-runtime         346,563 lines (200 files, including 34 vendored rayon-core files / 7,438 lines)
  tofu-contracts        74,004 lines (6 files, generated Rust)
  tofu-sql-authority    65,258 lines (132 files)
  tofu-core-rs          27,576 lines (58 files)
  tofu-node             24,010 lines (48 files)
  tofu-mcp              21,648 lines (37 files)
  tofu-search/rust      15,651 lines (20 files)
  tofu-manager           9,976 lines (21 files)
  tofu-storage-client    5,117 lines (14 files)
  tofu-channel-stdio     2,697 lines (12 files)
  tofu-workspace         2,678 lines (9 files)
  tofu-front-rs/push     2,493 lines (8 files)
  tofu-xtask             2,399 lines (7 files)
  tofu-repo-kernel       2,172 lines (14 files)

Python core: 3,106 files, 936,545 physical lines
  lib                  822,738 lines
  routes                45,669 lines
  serverctl_pkg         12,347 lines
  bootstrap_pkg          4,201 lines
  root entry points     14,802 lines
  packages/tofu-search/tofu_search  20,848 lines

Python tests: 5,563 files, 1,317,611 physical lines, 45,145 `def test_`
Rust tests: 4,161 `#[test]`/`#[tokio::test]` attributes
Frontend/src: 1,929 files, 462,629 physical lines (not part of the Rust move)
```

Rust's 994,697 includes two data tables and generated code that are not
hand-written logic:

```text
tokenizer data: packages/tofu-runtime/src/token_ranks/{o200k_base,cl100k_base}.rs
  300,274 lines
generated_*.rs: 93,179 lines across 29 files
994,697 - 300,274 - 93,179 = 601,244 lines remaining
```

601,244 is an **upper bound** on first-party Rust logic: it still includes
inline `#[cfg(test)]` modules. The evidence document's older estimate
"~52万行 first-party logic + ~8.4万 inline tests" is consistent with this
(601,244 − ~84k ≈ 517k), but the inline-test split is not independently
reproduced here. The Rust/Python physical-line ratio (~1.06) is **not** a
completion metric; see §4.

### 1.2 What actually executes at runtime

Point-in-time evidence from the live install (PIDs change on restart):

```sh
$ ps -eo pid,args | rg 'tofu-db|tofu-manager|tofu-native|tofu-mcp-host|tofu-channel-stdio|tofu-front|tofu node' \
    | rg -v 'rg |/tmp/|target/(debug|release)|BENCH=|sync_event_batch'
(none)

$ for p in 4000235 4000236 4000237 4000245; do
    rg -n 'libtofu_db|tofu_repo_kernel|tofu_search/_native|tofu-channel-stdio|tofu-mcp-host|tofu-manager' /proc/$p/maps
  done
(empty for every process)

$ jq -r '.plan.backend, .nativePid' data/native-storage-service.json
sqlite
4000245
$ ps -p 4000245 -o args=
.../uv.YJliUc/bin/python -m lib.storage_authority_sql
```

The only Rust process on the host at the time was another Worker's benchmark
(`tofu-db migration-session --data-dir .../tofudb-sync-batch-bench-20261127`,
PID 3843633), plus debug `tofu node` children from another Worker's tests.
Neither is the serving instance.

Live Python owners:

```text
254154  .../supervisor.py
4000235 .../python -m serverctl_pkg.native_storage_host
4000236 .../python -m serverctl_pkg.execution_host
4000237 .../python server.py
4000245 .../python -m lib.storage_authority_sql
```

| Component | Crate | Intended entry/selector | Live state | Executes now? |
|---|---|---|---|---|
| Storage engine | `tofu-db` | backend `tofudb`; `tofu-db` daemon/embedded | `backend=sqlite`; `nativePid` is the Python SQL sidecar; `data/tofudb-authority` absent | **No** |
| Storage v2 client | `tofu-storage-client` | Rust-only client | no Python binding; not wired (`docs/RUST_REWRITE_EVIDENCE.md:2629-2631`) | **No** |
| SQL authority | `tofu-sql-authority` | explicit test command | not selected; Python SQL authority runs (`docs/RUST_REWRITE_EVIDENCE.md:576`, `:769`) | **No** |
| Manager | `tofu-manager` | `TOFU_MANAGER_BINARY` | unset; `supervisor.py` is PID 254154 (`docs/RUST_REWRITE_EVIDENCE.md:1435-1436`) | **No** |
| Native agent runtime | `tofu-runtime` | `native_image` argument | `asgi.py:39` calls `create_production_app()` with no native image; `server.py:708-748` leaves it optional | **No** |
| Engine prototype | `tofu-core-rs` | none | evidence-only, no live Turn (`docs/RUST_REWRITE_EVIDENCE.md:1188-1191`, `:1889-1891`) | **No** |
| Front door / push | `tofu-front-rs/push` | Rust `/api/push` owner | only a Python bridge exists (`lib/agent_core/push_front_door.py:1-5`); no Rust server | **No** |
| MCP host | `tofu-mcp` | `TOFU_MCP_HOST_BIN` | unset; docstring says nothing selects it (`lib/mcp/rust_host.py:14-17`) | **No** |
| Channel stdio | `tofu-channel-stdio` | `TOFU_CHANNEL_STDIO_LINK_BIN` | unset (`lib/channels/protocol/rust_stdio.py:27-36`) | **No** |
| Desktop node | `tofu-node` | `tofu node` | distribution still ships the Python node (`docs/RUST_REWRITE_EVIDENCE.md:17-18`, `:1271-1307`) | **No** |
| Repo map kernel | `tofu-repo-kernel` | optional wheel | not installed (live env import fails); Python fallback (`lib/repo_map/_native_rank.py:16-25`) | **No** |
| Search text kernels | `tofu-search/rust` | `tofu_search._native` | absent from installed 0.12.28; pure-Python fallback (`tofu_search/_native_kernels.py:1-16`) | **No** |
| Contract generators | `tofu-xtask`, `tofu-contracts` | `make contracts` | build/check-time only | **Not runtime** |
| Workspace prototype | `tofu-workspace` | none | prototype | **No** |

Important correction to the audit's shorthand: "存储权威默认由 Rust 承担" is
true of the **product default for a fresh install**, not of the live instance.
`docs/evidence/tofudb-cutover-status-20261126/README.md:14-33` states "No — the
instance has not switched to TofuDB"; `data/native-storage-service.json:16-21`
confirms `backend: sqlite`. Both facts must be stated together.

### 1.3 What still belongs to Python

The live serving path is Python end to end; the largest owners are:

| Owner | Files | Physical lines | What it owns |
|---|---:|---:|---|
| `lib/tasks_pkg` | 422 | 130,040 | agent loop, tools, settlement, compaction, execution |
| `lib/storage_authority_sql` | 174 | 71,167 | live SQLite authority, schema, migrations, backup |
| `lib/project_mod` | 97 | 55,671 | project coordination, workers, workspace, landing |
| `lib/paper` | 132 | 30,290 | paper pipeline |
| `lib/llm` | 66 | 23,634 | provider/stream clients |
| `lib/tools` | 72 | 23,124 | tool registry and handlers |
| `lib/orchestration` | 161 | 21,475 | DAG/orchestration |
| `lib/swarm` | 44 | 18,122 | swarm sessions/agents |
| `lib/agent_core` | 57 | 17,788 | events, push, execution session |
| `lib/llm_dispatch` | 51 | 17,682 | provider dispatch/pacing |
| `lib/conversations` | 41 | 15,430 | conversation lifecycle |
| `lib/model_routing` | 44 | 14,375 | model routing/registration |
| `lib/browser` | 51 | 13,865 | browser extension/CDP |
| `lib/conversation_sync` | 31 | 13,754 | sync protocol |
| `lib/slides` | 30 | 13,641 | slides |
| `lib/mcp` | 30 | 12,628 | MCP client |
| `lib/research` | 55 | 12,341 | research |
| `lib/storage` | 45 | 11,706 | storage client facade |
| `lib/channels` | 50 | 11,597 | channel adapters |
| `lib/router` | 41 | 10,020 | Global Router / watchdog |
| `routes` | 140 | 45,669 | HTTP API (Quart) |
| `serverctl_pkg` | 28 | 12,347 | manager, engine, resident hosts |

The evidence document's per-owner table
(`docs/RUST_REWRITE_EVIDENCE.md:66-108`) uses tokei code lines and is not
directly comparable to these physical lines; both agree on the ranking.

## 2. Why progress cannot be measured (acceptance 2 evidence; repair owned elsewhere)

### 2.1 `rust_phase_gate` exits 2

```sh
$ PYTHONPATH=$PWD .venv/bin/python3 scripts/rust_phase_gate.py --check
rust_phase_gate: parity mapping invalid:
  'The Hope token is read in place, never copied or logged, and verified on an
  endpoint that checks it; the MLP refresh token rotates and must never be
  copied (a copy revokes the host session); the patrol never renews or prompts':
  tests/compute_patrol/test_probe.py is not a classified test file
EXIT=2
```

Root cause chain:

- `scripts/test_classification_parity_cases.json:396-398` maps the
  "Hope credentials" row to `tests/compute_patrol/test_probe.py`.
- That path has **never existed** in this repository:
  `git log --all --oneline -- tests/compute_patrol` returns nothing, and
  `git ls-files tests/compute_patrol` is empty.
- `scripts/gen_test_classification.py:362` records it as "not a classified
  test file"; `:382` raises `GenerationError('parity mapping invalid: ...')`.
- `scripts/rust_phase_gate.py:317-321` catches `GenerationError` and returns 2.

The same stale reference appears in
`docs/RUST_REWRITE_EVIDENCE.md:1359` and `docs/COMPUTE_PATROL.md:104`
("`tests/compute_patrol/test_probe.py` is the executable form of this rule").
Either the test must be restored, or both documents and the mapping must
record a `gap`. This report does not change them.

### 2.2 `inventory.json` is not in any checkout

```sh
$ git ls-files | rg 'measure_inventory|rust_rewrite'
benchmarks/rust_rewrite_time_breakdown.py
tests/meta/test_rust_rewrite_time_breakdown.py

$ ls output/rust_rewrite
ls: cannot access 'output/rust_rewrite': No such file or directory

$ git ls-files output/rust_rewrite
(empty)

$ git check-ignore -v output/rust_rewrite/inventory.json
.gitignore:755:/output/    output/rust_rewrite/inventory.json
```

`.gitignore:755` ignores the whole `/output/` tree. The generator
(`output/rust_rewrite/measure_inventory.py`) and the hand-authored
`dependency_classification.json` were also never committed:
`git log --all -- output/rust_rewrite/measure_inventory.py` is empty and
`find . -name measure_inventory.py` finds nothing. Yet
`docs/RUST_REWRITE_EVIDENCE.md:25-28` says the inventory and both files "sit
next to it" in `output/rust_rewrite/`. A fresh checkout therefore cannot
reproduce either the document's inventory or its phase numbers.

### 2.3 Consequence

The phase table (`docs/RUST_REWRITE_EVIDENCE.md:502-510`) is the only published
per-phase count, and it cannot be recomputed today. Worse, the `--check`
semantics only prove that **gate tests are measurable**, never that a phase is
implemented or selected (`scripts/rust_phase_gate.py:284-289`). No machine can
currently answer "how much of the migration is done". That is why the audit
looked finished while the migration did not move: the measuring instrument was
broken, and the only remaining status surface was a board task whose title
contained the migration phrase.

## 3. Remaining work by subsystem (acceptance 3)

The plan's own rule is: a phase ships to the owner's running install, its
parity gate passes against the Rust implementation, and the replaced Python is
deleted (`docs/RUST_REWRITE_EVIDENCE.md:468-472`). By that rule only Phase 0
is delivered; it changes no product behaviour.

| Phase | Current Rust | Current Python / boundary | What remains | Why it has not happened | Evidence |
|---|---|---|---|---|---|
| **0. Contracts** | `tofu-xtask` 2,399; `tofu-contracts` 74,004 generated | `scripts/` 230 files / 56,711; Python registries still author events/routes | Move the remaining generators (`gen_conversation_sync_contract.py`, `gen_api_v4_contract.py`, `gen_tofudb_ir_contract.py`, `native_*`), delete Python renderers when owners move | Phase 0 was infrastructure; remaining generators read Python registries that still own the contracts | `docs/RUST_REWRITE_EVIDENCE.md:750-765`, `:804-835` |
| **1. Front door** | `tofu-front-rs/push` 2,493; only the push bridge | `routes/` 45,669; `server.py` 1,562; `asgi.py` 42; Quart/Hypercorn | axum static assets, auth/identity, conversation SSE, WS `/api/push`, `control_rpc`, reverse proxy; delete Python front | Phase 1 is not delivered; the Rust crate only implements the push side | `docs/RUST_REWRITE_EVIDENCE.md:3-18`, `:503`; `lib/agent_core/push_front_door.py:1-5` |
| **2. Manager** | `tofu-manager` 9,976; parity tests | `supervisor.py` PID 254154; `server_manager.py`; `serverctl_pkg.manager_bridge` | Cut over `supervisor.sh`; delete Python manager and bridge operations; engine certification/deploy | Implemented behind `TOFU_MANAGER_BINARY`; unset keeps Python; bridge still reaches Python policy | `docs/RUST_REWRITE_EVIDENCE.md:1372-1470`, `:1435-1436` |
| **3. Storage** | `tofu-db` 392,068; `tofu-storage-client` 5,117; `tofu-sql-authority` 65,258 | `lib/storage_authority_sql` 71,167; `lib/storage` 11,706; live SQLite 7.8 GB | Wire the Rust v2 client; PostgreSQL; SQL-authority parity; certified import of 7.8 GB; switch backend; delete Python SQL authority | P3a is "implemented, not wired"; P3b is a candidate not selected; no certification record; import needs a maintenance window | `docs/RUST_REWRITE_EVIDENCE.md:2629-2631`, `:576`, `:769`; `docs/evidence/tofudb-cutover-status-20261126/README.md:14-33` |
| **4. Execution engine** | `tofu-core-rs` 27,576 (evidence-only); `tofu-runtime` 346,563 (not assembled) | `lib/tasks_pkg` 130,040; `lib/agent_core` 17,788; `lib/llm` 23,634; `lib/llm_dispatch` 17,682; execution host/shards | Assemble the native runtime; finish storage-client/provider-wire/tool adapters; delete the Python execution host and shards | "Implementation candidate; not accepted or routed"; no live Turn; depends on P3a and the remaining ports | `docs/RUST_REWRITE_EVIDENCE.md:1188-1191`, `:1889-1891`; `asgi.py:39` |
| **5. Domains** | MCP 21,648; channel stdio 2,697; search Rust 15,651 | conversations 15,430; project_mod 55,671; model routing 14,375; router 10,020; orchestration 21,475; swarm 18,122; scheduler 8,267; memory 9,681; paper 30,290; slides 13,641; browser 13,865; search Python 20,848 | Per-owner parity + cutover, in dependency order; wire MCP/channel; finish search's article/citation/fetch layers | MCP and channel are complete ports but not wired; search has only the first two steps; each owner needs its gate and Python deletion | `docs/RUST_REWRITE_EVIDENCE.md:2418-2420`, `:3067-3075` |
| **6. Node** | `tofu-node` 24,010; all `desktop_node_v1` commands ported | `lib/desktop_agent`; `lib/desktop_dist`; PyInstaller distribution | Ship `tofu node` in the distribution; Android kernel without proot Python; installer | Distribution still ships the Python node; macOS/Windows are compile-checked only | `docs/RUST_REWRITE_EVIDENCE.md:17-18`, `:1271-1307` |
| **7. Endpoint** | `tofu-xtask` 2,399 (generator part) | other contract generators; document workers (pptx/docx/PDF); uv runtime | Move every generator; remove Python from the core install; port document workers with golden-file parity | Each remaining generator/worker needs byte-identical output or golden-file parity; Phase 7 is mostly not delivered | `docs/RUST_REWRITE_EVIDENCE.md:16-17`, `:804-835`, `:932-985` |

**Why the project has not moved forward, in one paragraph.** The work produced
Rust code (994,697 physical lines across 16 first-party crates), but the plan's
ship condition is a live cutover, and every cutover is still blocked on an
integration or an owner decision: manager cutover, storage certification +
7.8 GB import, runtime assembly, MCP/channel wiring, node distribution, and
the domain-by-domain parity/deletion order. Phase 0 (contracts/generators) is
the only delivered phase, and it deliberately changes no product behaviour.
The live instance confirms this: Python serves, SQLite stores, and no Rust
library is even mapped. This is not a "more Rust code" shortage; it is a
cutover/integration backlog, made worse by a broken progress meter.

## 4. A falsifiable "migration complete" criterion (acceptance 4)

### 4.1 Definition

A phase is **complete** only when all four conditions hold:

1. **Selected by default**: a fresh install and the live instance both run the
   phase's Rust implementation with no opt-in environment variable. The
   process tree or `/proc/<pid>/maps` proves it.
2. **Parity gate passes**: every test path in that phase's plan row passes
   **against the Rust implementation** at the current commit, with the result
   recorded. A "measurable" gate (`--check`) is not a pass.
3. **Python owner deleted**: no tracked files remain under the Python owner
   paths that phase replaces. The only allowed survivors are the three target
   categories in `docs/RUST_REWRITE_EVIDENCE.md:204-220`: the uv-managed user
   Python runtime, the third-party plugin host, and the document worker for
   capabilities whose Rust verdict is `none`/fidelity-limited `partial`.
4. **Contracts pass**: `make contracts-check` passes, and the phase's declared
   contract artefacts are current.

**"Migration complete"** means phases 0–7 all meet these four conditions.
Phase 0 alone never qualifies as product migration because it changes no
product behaviour.

### 4.2 One command

The completion gate should be one command, e.g.
`python3 scripts/rust_rewrite_status.py --check`, that:

- parses the current phase table;
- checks each phase's default selector and the absence of its Python owner;
- reads the recorded parity-gate result for the current commit;
- prints `complete: true|false`, `phases_complete: N/7`,
  `runtime_rust_components: [...]`, and `python_owner_violations: [...]`;
- exits 0 only when every phase has all four conditions.

This command does not exist yet; the gate/inventory repair Worker owns its
implementation. The criterion is still falsifiable today with the existing
pieces:

```sh
$ python3 scripts/rust_phase_gate.py --check
... EXIT=2
$ test -f output/rust_rewrite/inventory.json; echo $?
1
$ ps -eo pid,args | rg 'tofu-db|tofu-manager|tofu-native|tofu-front|tofu-mcp-host|tofu-channel-stdio' | rg -v 'rg |/tmp/|target/' | wc -l
0
$ git ls-files lib routes | rg '\.py$' | wc -l
2880
```

### 4.3 Therefore: do not claim completion now

The current evidence is:

- `phases_complete = 0/7` (Phase 0 is infrastructure, not a runtime phase).
- `runtime_rust_components = 0` in the live serving process.
- `python_owner_violations` are all the owners in §3 (the served path is
  Python).
- `parity_gate_measurable = false` (`rust_phase_gate --check` exits 2).
- `inventory_present = false`.

"Audit complete" and "migration complete" are different facts. Only the first
is true.

## 5. Every place that reads "audit finished" as "migration finished" (acceptance 5)

### 5.1 Board rows (the owner-visible source of the complaint)

The live board is in `data/tofu.db` → `storage_records`, namespace
`project.coordinator.progress.v1` (board revision 172) and
`project.coordinator.progress.history.v1`. Read-only query:

```sh
PYTHONPATH=$PWD .venv/bin/python3 - <<'PY'
import sqlite3, json
c = sqlite3.connect(
    'file:/mnt/rangehow/github-recovery-2026-11/ToFu/data/tofu.db?mode=ro',
    uri=True)
for key in ('2e7e75e446fa9e9f8fa271859b4b8600',
            '35a4e177f8cddd06c922922082c3365a'):
    row = c.execute("select cast(value_json as text) from storage_records "
                    "where namespace='project.coordinator.progress.history.v1' "
                    "and record_key like ? limit 1", (f'%{key}',)).fetchone()
    d = json.loads(row[0])
    print(json.dumps({k: d.get(k) for k in
          ('key','title','status','completedAt','progress')},
          ensure_ascii=False, indent=2))
PY
```

Output:

```json
{
  "key": "2e7e75e446fa9e9f8fa271859b4b8600",
  "title": "审计Tofu到Rust迁移的真实进度",
  "status": "completed",
  "completedAt": 1795684414869,
  "progress": "已交付并答复；报告本身还指出既有 phase gate 坏了（rust_phase_gate 退出码 2、inventory.json 不在 checkout）"
}
{
  "key": "35a4e177f8cddd06c922922082c3365a",
  "title": "核实TofuDB切换现状并给出可执行清单",
  "status": "completed",
  "completedAt": 1795684414869,
  "progress": "已交付：实例层面 0/9 未切换；默认值已改≠已切换；并给出“只改 .env 会起空库”的警告"
}
```

**Why it misleads:** the row title contains "Tofu到Rust迁移" / "TofuDB切换",
the status is `completed`, and the board has no separate migration state. A
reader sees "migration … completed", although the progress text says the
opposite (`0/9`).

**Correction:**

- Rename row `2e7e75e446fa9e9f8fa271859b4b8600` to
  `审计 Tofu→Rust 迁移进度（只读盘点；不代表迁移完成）`; keep `completed`.
- Rename row `35a4e177f8cddd06c922922082c3365a` to
  `核实 TofuDB 切换现状（只读；实例仍为 SQLite，0/9）`; keep `completed`.
- Add a separate parent/portfolio row `迁移 Tofu→Rust（未完成，0/7 运行时阶段）`
  whose status stays `in_progress`; link the audit rows as evidence, not as
  the migration itself.
- If the board cannot add a field, put the qualifier in the title. The title
  is what the owner sees.

### 5.2 Reports and conversation text

| # | Location | Current text / semantics | Why it reads as done | Correction |
|---|---|---|---|---|
| 1 | Global Router Turn `fe36ab45-46cd-49c0-8d0d-1fe27ed9c5c3` (report relay; tasks `2e7e75e…`, `35a4e177…`) | Title: "Rust 迁移与 TofuDB 切换：两个直接答案"; body: "做了，但不是「整个项目已迁完」——部分完成、早期阶段" | The body is correct; the title plus the board's `completed` is not. A skimmer reads "two direct answers" as "done". | Title: "Rust 迁移与 TofuDB 切换：审计完成；迁移 0/7、切换 0/9" |
| 2 | `coordinator-adb41cd44f89b286fbdd6f9e7d4a82d9`, assistant message #58, Turn `b15f177b-c0d0-4d83-951f-f74b4f07f0cf` | "我在这个项目工作区里看不到任何 Rust 迁移或 TofuDB 切换的证据——仓库仍是 Python" | False in the opposite direction: ToFu main has 16 first-party Rust crates / 994,697 lines. The paper project's workspace simply is not the ToFu checkout. | "ToFu 主线有 16 个 Rust crate / 994,697 行；当前论文项目工作区不包含主线；迁移状态以 ToFu 主线为准。" |
| 3 | `docs/RUST_REWRITE_EVIDENCE.md:3-19` (status paragraph) | "Phase 0 is delivered… Phase 2 is implemented… Phase 3a is implemented… complete parity-tested ports, also not yet wired in… Phase 6 has all node commands ported" | "delivered/implemented/complete" dominate the first screen; "not wired / still ships Python" is easy to miss. | Add a first line: "**Migration status: not complete. 0/7 runtime phases selected; only contracts/generators are delivered.**" Mark each "implemented" as "not selected". |
| 4 | `docs/RUST_REWRITE_EVIDENCE.md:489-510` ("Progress") | "The phase gate is executable, and every phase is measurable." Table of files/tests per phase | The section is titled Progress and the table looks like phase completion; it is only test-path coverage. It is also false today (gate exits 2). | Rename to "Gate measurability (not migration progress)"; add "0/7 phases implemented/selected" and "gate currently exits 2". |
| 5 | `scripts/rust_phase_gate.py:1-9`, `:284-289` | Docstring: "a phase is done when its parity gate passes"; `render_check`: "Check: PASS — every declared gate path exists…" | `PASS` reads as phase pass, but it only proves the gate is measurable. | Output "Gate is measurable (not implemented/selected)"; add `migrationComplete: false`; name the phases' `selected` state. |
| 6 | `docs/README.md:23` | "Full Rust rewrite evidence: per-owner inventory…" | "Full Rust rewrite" can be read as "the full rewrite", not "full evidence". | "Rust rewrite plan and audit evidence (not a completion report)". |
| 7 | `docs/CONCEPT_INDEX.md:23` | Same "Full Rust rewrite evidence" label plus `output/rust_rewrite/inventory.json` | Same; also implies the inventory exists. | Same correction; mark the inventory "generated on demand; absent in a fresh checkout". |
| 8 | `docs/RUST_REWRITE_EVIDENCE.md:25-28` | "Machine-readable inventory: `output/rust_rewrite/inventory.json`… the generator… sit next to it." | Present tense implies both are in the checkout; neither is. | "Generated on demand; the generator must be tracked; a fresh checkout has neither until it runs." |
| 9 | `docs/RUST_REWRITE_EVIDENCE.md:1359`; `docs/COMPUTE_PATROL.md:104` | Cite `tests/compute_patrol/test_probe.py` as an existing executable spec | The file never existed (`git log --all -- tests/compute_patrol` is empty); this is also the root cause of gate exit 2. | Restore the test or record an explicit `gap`; remove the "executable form" claim. |
| 10 | `docs/RUST_REWRITE_EVIDENCE.md:2418-2420` | "Two Phase 5 leaf owners now have complete Rust ports." | "Complete ports" can be read as "complete migration"; the next sentence says not wired, but the heading carries the adjective. | "Two leaf owners have complete Rust ports, **not selected**; Python remains production." |
| 11 | `docs/TESTING_STRATEGY.md:2238` | "Rust-primary migration applies to the complete application execution path." | Policy statement; can be read as current status. | Add "Status: not yet selected; Python remains the production execution path." |
| 12 | `docs/MONOREPO.md:11-15` | "Rust is the preferred implementation direction. Advance complete vertical paths…" | "complete" modifies vertical paths, not the project, but the section is easy to skim. | Add "(no vertical path is promoted by default yet)". |

The TofuDB audit report is a good counterexample, not a defect:
`docs/evidence/tofudb-cutover-status-20261126/README.md:14-33` says "No — the
instance has not switched", lists `0/9`, and separates "product default" from
"this instance". The same pattern should be used for the Rust board rows.

## 6. Best single next migration target (lead request)

**Recommendation: enable the already-written Rust text kernels in
`packages/tofu-search` as the installed `tofu_search._native` extension.**

Why this one:

- **(a) Isolation.** The kernels are pure functions: BM25/lexical scoring,
  tokenization, passage selection, URL/authority/citation parsing, dedup, and
  HTML extraction under `packages/tofu-search/rust/src/`. They own no storage,
  network, auth, process or durable state. The Python modules
  (`tofu_search/lexical.py:11`, `passages.py:18`, `search/rerank.py:29`,
  `search/dedup.py:11`, `fetch/html_extract.py:28`) already call the native
  module when present and fall back otherwise. A failure is contained to the
  search stage.
- **(b) Existing in-process extension mechanism.** `tofu_search._native` is a
  maturin-built Python extension, not a new IPC or process boundary.
  `tofu_search/_native_kernels.py:1-16` imports it; a present but unloadable
  extension raises instead of silently selecting the slower path. The package
  is already on the live runtime path via `lib/search/search_bridge.py:53`
  (`import tofu_search`), and the installed 0.12.28 package currently has no
  `_native` module (verified import failure), so the Python fallback is what
  runs today.
- **(c) Metric that proves it worked.**
  1. `tofu_search._native` imports in the serving process and
     `_native_kernels.native is not None`.
  2. `packages/tofu-search/tests/test_native_parity.py` and
     `tests/test_native_layers_parity.py` pass with exact outputs against the
     Python oracle; a mismatch fails. These suites **skip when the extension
     is absent**, so a skip does not count: the extension must be installed
     and loaded first.
  3. `packages/tofu-search/rust/scripts/bench_native.py` on a fixed corpus
     records p50/p95 wall and CPU for the Python vs native kernels; the
     comparison is the same work, not a different query set.
  4. No fallback warning appears in the serving log for the measured corpus.

Why not the larger targets first: `tofu-manager`, `tofu-db`/TofuDB cutover and
the native execution engine all cross owner decisions, live data, restart
windows or storage certification. They have higher value but cannot "show
returns right away" without a maintenance window and a certified import. The
search extension is a build/package + parity/benchmark change on an existing
Python seam; it is the shortest path to a **real runtime Rust execution** and a
measured user-visible improvement.

Caveat: this is a Phase 5 leaf, not a phase cutover. It does not make
"migration complete" true and must not be reported as such. It is the best
first increment because it produces a verified runtime Rust win while the
larger cutovers are being unblocked.

## 7. What was not verified / limits

- No Rust build or test ran. `python3 scripts/remote_cargo.py -C
  packages/tofu-search/rust check --offline` exits **125** with: Hope CLI not
  on PATH / `HOPE_BIN` unset; no Hope token under `$HOPE_HOME_DIR/.hope`;
  `.git` is not on DolphinFS; `zstd` is not installed on DolphinFS. The wrapper
  printed "No cargo command ran." No local cargo fallback was used.
- No code, `.env`, live process or service was changed; the server was not
  restarted. The board and storage queries used `mode=ro`.
- Line counts are physical lines from `git ls-files` + `wc -l`, not tokei code
  lines. Generated/tokenizer exclusions are stated in §1.1; inline Rust tests
  are not separated, so 601,244 is an upper bound.
- The live process/map snapshot is point-in-time. A restart or a selector
  change alters it; the commands are in §1.2 so the claim can be re-checked.
- The phase table's published counts (`docs/RUST_REWRITE_EVIDENCE.md:502-510`)
  are quoted only as the last published numbers; they cannot be reproduced
  today because the gate exits 2 and the inventory is absent.
- "Best next target" is a recommendation, not an implementation or a measured
  performance claim; the metric in §6 is the proof obligation.
