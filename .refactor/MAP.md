# Repository Architecture Map & Risk Hotspots

> Generated during Phase 1 autonomous reconnaissance against `main` (`1ff5a3026`, synced to `9916df8a4`).
> Source of truth for module topology, dependency layers, core entry points, and AI-readability risk hotspots.

## 1. Technology Stack & Build / Verification Surface

| Subsystem | Languages / Frameworks | Build / Codegen | Test / Static Analysis Tools |
|---|---|---|---|
| **Backend & Core Runtime** (`packages/`, `plugins/`) | Rust 2021 (MSRV 1.85, host `rustc 1.100.0`), Tokio, Hyper/Tower, Reqwest+Rustls, SQLite/Postgres (`rusqlite`), custom COW B+Tree (`tofu-db`) | Unified root Cargo workspace (`Cargo.toml` + single `Cargo.lock`, **40 crates**), `tofu-xtask contracts` (159 generated files), `tofu-xtask package-map` | `tofu-xtask test-parallel` (`make test-full`, 7,851 tests / 220 targets), `cargo clippy --workspace --all-targets`, `cargo fmt --all -- --check`, `make architecture-check`, `make check-rust-locks`, `make contracts-check`, `make package-map-check`, `make docs-paths-check` |
| **Web Frontend** (`frontend/src/`, `static/`) | TypeScript 5.9, Vanilla JS retained runtime sections, Lit-HTML, CodeMirror 6, Vite 7.3 | `scripts/build_frontend.mjs` (Vite bundle -> gitignored `static/vite`), section/style/i18n/action/nav generators (`npm run generate:*`) | `make test-frontend` (`scripts/check_frontend_parallel.mjs --mode test-all`: `tsc --noEmit`, Vitest 346 files / 3,661 tests, Node test runner 271 subtests, i18n/TDZ/reachability/API contract/renderer boundary checks) |
| **Public TS SDK** (`clients/typescript/`) | TypeScript + Node built-in test runner | `npm --prefix clients/typescript run build` | `make test-sdk` (23/23 tests) |
| **Contracts** (`contracts/`) | OpenAPI/YAML (`api_v1.yaml`, `api_v4.yaml`, `conversation_sync_v3.yaml`, `control_rpc_v1.yaml`), JSON schemas (`events_v1.json`, `storage_v2.json`, `storage_operations_v1.json`, `resource_policy_v1.json`) | `make contracts` (`packages/tofu-xtask/`) | `make contracts-check`, `make test-contracts`, `make test-contract-wiring` |
| **Mobile & Extension** (`android/`, `ios/`, `browser_extension/`) | Kotlin (154 files, 27.8k LOC), Swift (77 files, 7.8k LOC), MV3 JavaScript (`browser_extension/background.js`, 6.35k LOC) | Gradle / Xcode / static extension | Generated wire bindings checked by `make contracts-check`; extension probe in `tests/_browser_extension_contract_probe.js` |
| **Ops & Deploy Scripts** (`scripts/`, `deploy/`) | Bash + Node ESM/CJS | `tofu-xtask ship` / `verify-live`, `scripts/deploy_local.sh`, `scripts/deploy_receipt.sh` | `tests/deploy_receipt*.test.cjs`, `scripts/smoke_server.sh`, `make verify-live` |

## 2. Unified Rust Workspace Topology (40 Crates, Acyclic DAG)

Measured from `cargo metadata --locked --offline --no-deps`: **0 cycles**, **0 normal `tofu-db` client edges**, **0 per-crate lockfiles**.

| Layer | Crates (with direct first-party fan-in / fan-out) | Role |
|---|---|---|
| **L0 (Leaves)** | `tofu-bytes-util` (in=24), `tofu-contracts` (in=13), `tofu-process-identity` (in=4), `tofu-resource-fabric` (in=4), `tofu-browser` (in=3), `tofu-agent-runtime` (in=2), `tofu-conversation-sync` (in=2), `tofu-harness-index` (in=2) | Pure primitives, wire/event contracts, OS identity proofs, hybrid search index, browser/fabric/sync/runtime leaves |
| **L1 (Domain & Tooling)** | `tofu-storage-client` (in=6), `tofu-core-utils` (in=5), `tofu-business-domains` (in=4), `tofu-paper` (in=4), `tofu-tasks` (in=4), `tofu-knowledge-studio` (in=3), `tofu-media-studio` (in=3), `tofu-memory` (in=3), `tofu-model-routing` (in=3), `tofu-oauth` (in=3), `tofu-project` (in=3), `tofu-runtime-ops` (in=3), `tofu-search-native` (in=3), `tofu-turn-lifecycle` (in=3), `tofu-compaction` (in=2), `tofu-research` (in=2), `tofu-runtime` (in=2), `tofu-scheduler` (in=2), `tofu-manager` (in=1), `tofu-overleaf-mcp` (in=0), `tofu-xtask` (in=0) | Domain engines, storage transport client, supervisor, contract/map/test/ship tooling |
| **L2 (Authorities & Services)** | `tofu-channels-router` (in=3), `tofu-orchestration` (in=2), `tofu-cli` (in=0), `tofu-db` (in=0), `tofu-node` (in=0), `tofu-sql-authority` (in=0), `plugins/tofu-trading` (in=0) | Storage authorities (`tofu-db`, `tofu-sql-authority`), operator CLI (`tofu`), remote node daemon (`tofu-node`), DAG orchestration, channels/router, trading plugin |
| **L3 (Execution & Front Door)** | `tofu-core-rs` (out=27, in=2), `tofu-front-host` (out=24, in=1) | Resident agent loop + in-process domain tools (`tofu-core-rs`); O(1) HTTP/SSE/WS front door + AuthGate + PushHub (`tofu-front-host`) |
| **L4 (MCP Host)** | `tofu-mcp` (out=8, in=1) | Native MCP client & `tofu-mcp-host` over `rmcp` |
| **L5 (Production Server)** | `tofu-server` (out=17, in=0) | Single production serving process (`tofu-server`) composing `tofu-front-host`, `execution_host`, storage client, and lifecycle ports |

## 3. Core Entry Points

- **CLI & Lifecycle**: `packages/tofu-cli/src/main.rs` -> `packages/tofu-manager/src/main.rs` -> `packages/tofu-server/src/main.rs`
- **HTTP / SSE / WS Request Path**: `packages/tofu-front-rs/host/src/authz.rs` + `storage_auth.rs` -> `routes/dispatcher.rs` -> domain route handlers -> `packages/tofu-storage-client/src/` -> `tofu-db` or `tofu-sql-authority`
- **Agent Execution Path**: `packages/tofu-server/src/execution_host/` -> `packages/tofu-core-rs/src/engine/session.rs` + `engine/serve/` + `engine/tools/`
- **Storage Authorities**:
  - Personal default: `packages/tofu-db/src/{authority,engine,server,semantic_executor,transaction_ir}/`
  - SQL sidecar: `packages/tofu-sql-authority/src/{server,backend,ops}/`
- **Frontend Delivery**: `frontend/src/core/conversation-sync.ts`, `frontend/src/runtime/sections/main.js`, `frontend/src/conversation/ui/surface-engine.ts`
- **Contracts & Generators**: `contracts/` -> `packages/tofu-xtask/src/main.rs` -> `packages/tofu-contracts/src/` & per-crate `generated_*.rs`

## 4. Risk Hotspots & Structural Debt (AI-Readiness Findings)

### Hotspot A: Extreme Monolithic Files (>3,000 LOC) Hurting LLM Context Locality
- Across the repo, **699 non-generated non-test source files exceed 800 LOC** (602 Rust files, of which **526 exceed 800 production LOC** and **76 exceed 800 LOC solely due to massive inline `#[cfg(test)]` blocks**).
- Top non-test production Rust monoliths (excluding Unicode data tables & generated registries):
  1. `packages/tofu-db/src/semantic_executor/compile_domains.rs` (**8,080 LOC**) — 15+ unrelated domain compilers concatenated into one file
  2. `packages/tofu-db/src/entity.rs` (**7,712 LOC**)
  3. `packages/tofu-db/src/block.rs` (**6,896 LOC**)
  4. `packages/tofu-core-rs/src/engine/serve/execute_job.rs` (**6,712 LOC**)
  5. `packages/tofu-core-rs/src/engine/tools/coordination_runtime.rs` (**5,633 LOC**)
  6. `packages/tofu-db/src/engine.rs` (**5,624 LOC**)
  7. `packages/tofu-resource-fabric/src/cloud_drive.rs` (**5,423 LOC**) — 6+ cloud providers + crypto + XML + HTTP transport in one file
  8. `packages/tofu-project/src/delete_guard.rs` (**5,299 LOC**) — shell parser, variable expansion, state machine, and path safety analyzer combined
  9. `packages/tofu-front-rs/host/src/routes/router.rs` (**5,182 LOC**)
  10. `packages/tofu-db/src/turn/mutations.rs` (**4,909 LOC**)
  11. `packages/tofu-core-rs/src/engine/tools/web.rs` (**4,775 LOC**) & `router_channel_watchdog.rs` (**4,774 LOC**)
  12. `packages/tofu-server/src/native_execution.rs` (**4,548 LOC**, incl. 1,408 inline test LOC)
  13. `packages/tofu-xtask/src/tofudb_ir.rs` (**4,361 LOC**) & `ship.rs` (**3,139 LOC**)
  14. `packages/tofu-search/rust/src/http_fetch.rs` (**4,340 LOC**)
  15. `packages/tofu-storage-client/src/sql_session.rs` (**4,261 LOC**)
  16. `packages/tofu-front-rs/host/src/project_dispatch_service.rs` (**4,240 LOC**), `routes/devices.rs` (**4,102 LOC**), `conversation_sse.rs` (**3,796 LOC**), `routes/resources_hub.rs` (**3,200 LOC**)
  17. `packages/tofu-node/src/commands/project.rs` (**3,823 LOC**)
  18. `packages/tofu-sql-authority/src/maintenance_deep_clean.rs` (**3,607 LOC**)
  19. `packages/tofu-conversation-sync/src/command_policy.rs` (**3,240 LOC**, incl. 1,091 inline test LOC)
  20. `packages/tofu-harness-index/src/vector.rs` (**3,138 LOC**)
  21. `packages/tofu-manager/src/http.rs` (**3,134 LOC**)
  22. `packages/tofu-channels-router/src/channels/outbox.rs` (**3,107 LOC**)
  23. `packages/tofu-memory/src/project_memory/mod.rs` (**3,036 LOC**)
  24. `packages/tofu-cli/src/ctl.rs` (**2,982 LOC**)
- Top non-generated TypeScript monoliths (17 files >800 LOC): `features/settings/database.ts` (1,416), `features/paper/report-runtime.ts` (1,365), `conversation/presentation/tool-result-presentation.ts` (1,343), `features/world/scene.ts` (1,326), `conversation/ui/surface-engine.ts` (1,197), `features/skills/panel.ts` (1,160), `core/conversation-sync.ts` (1,016).
- **Important architectural constraint**: `packages/tofu-xtask/src/architecture.rs` strictly forbids mechanical `_parts/`, `chunk_NNN.rs`, `*_partN.rs`, and `include!("..._parts/...")` hacks. All decompositions MUST be semantic Rust submodules (`mod <domain>;`).

### Hotspot B: Active Baseline Test Failures & Clippy Warnings
- **Frontend Node Tests (`make test-frontend`)**: 4 failing tests in `tests/deploy_receipt_reverify.test.cjs` because commit `d3ac12bf8` hardened `scripts/deploy_receipt.sh reverify` to require `executableSha256` + live `/proc/<pid>/stat` `processStartTime` without updating that Node test fixture.
- **Clippy (`make clippy`)**: 2 real warnings (`packages/tofu-resource-fabric/src/cloud_drive.rs:5173` manual no-op waker; `packages/tofu-front-rs/host/src/routes/resources_hub.rs:3016` explicit `.into_iter()`).
- **Rust Full Suite (`make test-full` at `1ff5a3026`)**: 10 of 220 test targets had baseline failures (80 individual tests: 1 host-load latency flake `a_thousand_round_view_stays_within_the_read_budget` that passes in 0.03s serially; 79 deterministic failures spanning `tofu-db::online_gc_process`, `tofu-db::lib`, `host::conversation_sse`, `host::project_dispatch_dag`, `tofu-core-rs::engine_streaming_and_tools`, `tofu-core-rs::lib`, `tofu-core-rs::engine_resident_serve`, `tofu-server::server_binary`, `tofu-server::golden_streaming_e2e`, and `tofu-server::storage_backed_route`).

### Hotspot C: Duplicated Low-Level Primitives & Signal-to-Noise Clutter
- **`constant_time_eq`**: duplicated **8 times** across 7 crates (`tofu-core-rs`, `tofu-front-host`, `tofu-knowledge-studio`, `tofu-mcp`, `tofu-oauth`, `tofu-sql-authority` x3).
- **`python_float_repr` / `float_repr` / `py_float_repr`**: duplicated **8 times** across 8 crates (`tofu-contracts`, `tofu-core-rs`, `tofu-core-utils` x2, `tofu-front-host`, `tofu-mcp`, `tofu-paper`, `tofu-research`).
- **`sha256_hex` & `truncate_chars`**: residual local copies outside `tofu-bytes-util`.
- **Redundant lint noise**: **724** `#[allow(clippy::too_many_arguments / result_large_err / type_complexity)]` annotations across crates even where root `[workspace.lints.clippy]` already configures them (353 in `tofu-front-host` alone).
- **`#[allow(dead_code)]` sites**: 18 sites workspace-wide requiring static audit and either removal or registration in `.refactor/NEEDS_HUMAN_REVIEW.md`.

### Hotspot D: AI Navigation Layer Gaps (`AGENTS.md`)
- **4 workspace crates** lack `AGENTS.md` (currently fall back to `README.md` in `docs/PACKAGE_MAP.md`): `packages/tofu-harness-index`, `packages/tofu-memory`, `packages/tofu-node`, `packages/tofu-resource-fabric`.
- **10 massive (>15k LOC) Rust internal subtrees** lack 1-hop `AGENTS.md` maps:
  - `packages/tofu-front-rs/host/src/routes` (235,208 LOC)
  - `packages/tofu-core-rs/src/engine` (147,020 LOC)
  - `packages/tofu-sql-authority/src/ops` (64,982 LOC)
  - `packages/tofu-db/src/turn` (42,723 LOC)
  - `packages/tofu-db/src/semantic_executor`
  - `packages/tofu-media-studio/src/motion` (24,186 LOC)
  - `packages/tofu-research/src/research` (20,670 LOC)
  - `packages/tofu-media-studio/src/slides` (20,208 LOC)
  - `packages/tofu-contracts/src/route_registry` (17,975 LOC)
  - `packages/tofu-node/src/commands` (15,147 LOC)

### Hotspot E: Concurrent Peer Sessions (Conflict Avoidance)
- During this autonomous run, peer sessions on `main` are actively landing commits in `tofu-db/src/{authority,block,daemon,engine,entity,entity_overlay,maintenance,wal*}`, `tofu-core-rs/src/engine/{resident,serve/execute_job,session,provider_*,tools/coordination_runtime}`, `tofu-agent-runtime`, `tofu-core-utils/src/{artifacts,cost_*,design_sys}`, `tofu-browser`, `tofu-media-studio/src/motion`, and `frontend/src/features/settings/subscription-*`.
- Strategy: Execute all edits in an isolated Git worktree (`refactor/ai-native-structure`), merge `main` cleanly before every verification/landing, prioritize disjoint L0–L5 hotspots first, and land verified batches via `tofu-project-cli land`.
