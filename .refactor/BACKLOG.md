# AI-Native Refactoring Backlog

> Execution order: **P0 (Real Defects & Red Baseline)** -> **P1 (Bottom-Up L0 -> L5 Structural Refactoring, Dedup, Locality, Characterization Tests & AGENTS.md Navigation)** -> **P2 (Extended / Peer-Contended Cleanup)**.
>
> Status lifecycle: `[TODO]` -> `[IN_PROGRESS]` -> `[DONE] <commit>` (or `[BLOCKED]` -> `.refactor/BLOCKED.md`).

---

## P0 — Real Defects, Red Baseline Tests, Static Warnings & Dead-Code Audit

- [x] **[DONE] `e7c1d3af9` P0-01: Fix `tests/deploy_receipt_reverify.test.cjs` & `tests/release_server_rollback.test.cjs` (restored `make test-frontend` 24/24 tracks, 550/550 Node tests, 3,661/3,661 Vitest)**
  - **Target**: `tests/deploy_receipt_reverify.test.cjs`
  - **Action**: Update the fixture's `execution-service.json` and stub `DEPLOY_RECEIPT_PROC_ROOT` so live engine identity provides measured `executableSha256` + `executableMeasuredBy: "proc-self-exe"` + matching `processStartTime` ticks required by `d3ac12bf8`; add explicit regression assertion verifying plan-only `binarySha256` without `executableSha256` is refused at gate `engine-identity`.
  - **Verify**: `node --test tests/deploy_receipt_reverify.test.cjs && make test-frontend`

- [x] **[DONE] `2db592e50` P0-02: Eliminate all workspace `cargo clippy --workspace --all-targets` warnings (2 -> 0)**
  - **Target**: `packages/tofu-resource-fabric/src/cloud_drive.rs`, `packages/tofu-front-rs/host/src/routes/resources_hub.rs`
  - **Action**: Replace manual no-op `RawWaker` implementation with `std::task::Waker::noop()` in `cloud_drive.rs` tests; remove redundant `.into_iter()` in `resources_hub.rs`.
  - **Verify**: `cargo clippy --workspace --all-targets --locked --offline -- -D warnings` (or verify 0 warnings on `make clippy`)

- [x] **[DONE] `976fa15a8` P0-03: Audit all 18 `#[allow(dead_code)]` / `#[allow(unused*)]` sites (removed 6 provably unreachable/stale sites; audited remaining 12 in `.refactor/NEEDS_HUMAN_REVIEW.md`)**
  - **Target**: `packages/tofu-manager/src/lockstatus.rs`, `packages/tofu-db/src/certification_matrix.rs`, `packages/tofu-front-rs/host/src/routes/{fernet.rs,translate_agents_ext.rs}`, `packages/tofu-core-rs/src/engine/tools/web_evidence.rs`, `packages/tofu-db/src/turn/projection_residency.rs`, `.refactor/NEEDS_HUMAN_REVIEW.md`
  - **Action**: Statically prove reachability for all 18 sites; delete 100%-unreachable private dead code/fields (`listener_pids_procfs`, unused fields/helpers where verified), keep legitimate RAII/shared-include guards, and document any dynamic/serde/uncertain items (such as `projection_residency::forget_prefix` and `MediaPricing.currency`) in `.refactor/NEEDS_HUMAN_REVIEW.md`.
  - **Verify**: `cargo clippy --workspace --all-targets --locked --offline && cargo test --locked --offline -p tofu-manager -p tofu-db -p tofu-front-host`

- [x] **[DONE] `85d9bc34b` P0-04: Fix baseline Rust test failures in `tofu-db` (`online_gc_process`, `server::tests`, `metadata_read_tests`, `turn_projection_segments` all passing)**
  - **Target**: `packages/tofu-db/tests/online_gc_process.rs`, `packages/tofu-db/src/{server,turn,turn_projection_segments,turn_search_projection_recovery,engine_adoption_tests}*`
  - **Action**: Merge latest `main` first; diagnose and resolve every remaining deterministic failure across `online_gc_process` and `tofu-db::lib` (fixing real code defects or stale strict assertions where contracts evolved legitimately, never weakening/skipping assertions).
  - **Verify**: `make test-tofudb`

- [x] **[DONE] `29b572c8d` P0-05: Fix baseline Rust test failures in `tofu-front-host` and `tofu-core-rs` (`conversation_sse` 8/8, `project_dispatch_dag` 27/27, `resident::tests`, `engine_streaming_and_tools`, `engine_resident_serve` all passing)**
  - **Target**: `packages/tofu-front-rs/host/tests/{conversation_sse.rs,project_dispatch_dag.rs}`, `packages/tofu-core-rs/tests/{engine_streaming_and_tools.rs,engine_resident_serve.rs}`, `packages/tofu-core-rs/src/engine/`
  - **Action**: Merge latest `main` first (incorporating peer auth/resident fixes); diagnose and fix every remaining deterministic failure in `host::conversation_sse`, `host::project_dispatch_dag`, `tofu-core-rs::lib`, `engine_streaming_and_tools`, and `engine_resident_serve`.
  - **Verify**: `make test-api-core && make test-engine`

- [x] **[DONE] `506c27cc1` (with post-merge fixes `6e66f6d16`, `ba71cd465`) P0-06: Fix baseline Rust test failures in `tofu-server` (5 real runtime defects fixed + `storage_backed_route` 536/536, `golden_streaming_e2e` 1/1, `server_binary` 100% passing)**
  - **Target**: `packages/tofu-server/src/opencode_install.rs`, `packages/tofu-server/tests/{server_binary.rs,golden_streaming_e2e.rs,storage_backed_route.rs}` and underlying SQL sidecar/route/engine owners
  - **Action**: Replaced subprocess `unzip` with pure-Rust in-process `ZipReader` (`ffb5c2d48`); refreshed streaming golden fixture (`8eb1ebaba`); isolated `antigravity_verify` from host `PATH`/`HOME` (`830f4d080`); fixed 5 production defects (`506c27cc1`: coordinator report tool filtering on continue/checkpoint_resume, working-view eligibility for plain non-project chats, SQL sidecar/TofuDB parity across coordinator/swarm/consultation routes); isolated `serde_json/preserve_order` to `tofu-compaction` `[dev-dependencies]` and gated `entity.rs` segment-publication slice growth on `allow_segment_publication` (`ba71cd465`); aligned `timer_model_payer`, `current_task_read`, `authz_census`, and `coordinator_attempts` (`6e66f6d16`, `ba71cd465`).
  - **Verify**: `make test-server && make test-full` (verified **239/239** Rust test targets passing, 0 failed)

---

## P1 — Bottom-Up AI-Native Structural Refactoring (L0 -> L5, Frontend, Tests & Navigation)

- [x] **[DONE] `a4844f4e5` P1-01: Consolidate duplicated `constant_time_eq`, `python_float_repr`, `sha256_hex`, and `truncate_chars` into `tofu-bytes-util` (L0)**
  - **Target**: `packages/tofu-bytes-util/src/lib.rs` and callers in `tofu-oauth`, `tofu-knowledge-studio`, `tofu-core-utils`, `tofu-paper`, `tofu-research`, `tofu-mcp`, `tofu-sql-authority`, `tofu-core-rs`, `tofu-front-host`, `tofu-resource-fabric`, `tofu-contracts`
  - **Action**: Add audited `constant_time_eq` and `python_float_repr` to `tofu-bytes-util` with thorough characterization tests; replace duplicate crate-local copies across crates already depending on `tofu-bytes-util` (keeping `tofu-contracts` leaf dependency invariant intact per `make architecture-check`).
  - **Verify**: `make architecture-check && cargo test --locked --offline -p tofu-bytes-util -p tofu-oauth -p tofu-knowledge-studio -p tofu-core-utils -p tofu-paper -p tofu-research -p tofu-mcp -p tofu-sql-authority -p tofu-resource-fabric`

- [x] **[DONE] `4fe455cc2` P1-02: Remove redundant workspace-covered `#[allow(clippy::too_many_arguments / result_large_err / type_complexity)]` clutter (removed 566 lines across 250 files)**
  - **Target**: `packages/tofu-front-rs/host/src/**` and sibling crates inheriting `[lints] workspace = true`
  - **Action**: Strip redundant per-function `#[allow(clippy::too_many_arguments)]`, `#[allow(clippy::result_large_err)]`, and `#[allow(clippy::type_complexity)]` attributes where `[workspace.lints.clippy]` already covers them, improving code SNR without relaxing any lint.
  - **Verify**: `cargo clippy --workspace --all-targets --locked --offline && make fmt`

- [x] **[DONE] `cf037b62c` P1-03: Decompose `packages/tofu-resource-fabric/src/cloud_drive.rs` (5,417 LOC -> 13 modules <=624 LOC, L0)**
  - **Target**: `packages/tofu-resource-fabric/src/cloud_drive/`
  - **Action**: Split into cohesive semantic submodules (`mod.rs`, `types.rs`, `encoding.rs`, provider-specific modules, and `tests.rs`) preserving all public re-exports and keeping every production module well under 800 LOC.
  - **Verify**: `cargo test --locked --offline -p tofu-resource-fabric && make architecture-check`

- [x] **[DONE] `62adfda61` P1-04: Decompose `packages/tofu-conversation-sync/src/command_policy.rs` (3,234 LOC -> 9 modules <=633 LOC, L0)**
  - **Target**: `packages/tofu-conversation-sync/src/command_policy/`
  - **Action**: Split into cohesive semantic submodules (`mod.rs`, `turn_creation.rs`, `execute_plan.rs`, `file_changes.rs`, `guidance_resume.rs`, `attempt_dispatch.rs`, `tests.rs`) with all public functions re-exported from `command_policy`.
  - **Verify**: `cargo test --locked --offline -p tofu-conversation-sync && make architecture-check`

- [x] **[DONE] `4c5da8148` P1-05: Decompose `packages/tofu-harness-index/src/vector.rs` (3,127 LOC -> 7 modules <=731 LOC, L0)**
  - **Target**: `packages/tofu-harness-index/src/vector/`
  - **Action**: Split into cohesive semantic submodules (`mod.rs`, `metrics.rs`, `quantization.rs`, `codec.rs`, `hnsw.rs`, `tests.rs`) preserving zero-unsafe, deterministic replay, SQ8 parity, and SIMD performance.
  - **Verify**: `make test-harness-index && make architecture-check`

- [x] **[DONE] `3467fa635` P1-06: Decompose `packages/tofu-project/src/delete_guard.rs` (5,297 LOC -> 12 modules <=734 LOC, L1)**
  - **Target**: `packages/tofu-project/src/delete_guard/`
  - **Action**: Split into cohesive semantic submodules (`mod.rs`, `syntax.rs`, `values.rs`, `expansion.rs`, `shell_state.rs`, `analyzer.rs`, `tests.rs`) preserving every delete-guard invariant.
  - **Verify**: `make test-project && make architecture-check`

- [x] **[DONE] `3ce9320db` P1-07: Decompose `packages/tofu-storage-client/src/sql_session.rs` (4,260 LOC -> 11 modules <=779 LOC) & `policy.rs` inline tests (1,068 -> 568 LOC) (L1)**
  - **Target**: `packages/tofu-storage-client/src/sql_session/`, `packages/tofu-storage-client/src/policy/`
  - **Action**: Split `sql_session.rs` by semantic concern (connection/auth, framing/protocol, query/command dispatch, turn/conversation operations, tests) and move `policy.rs` inline tests (504 LOC) into sibling `tests.rs`.
  - **Verify**: `cargo test --locked --offline -p tofu-storage-client && make architecture-check`

- [x] **[DONE] `e1c633df7` P1-08: Decompose `packages/tofu-search/rust/src/http_fetch.rs` (4,336 LOC -> 9 modules <=799 LOC, L1)**
  - **Target**: `packages/tofu-search/rust/src/http_fetch/`
  - **Action**: Split into cohesive semantic submodules (URL/SSRF safety policy, HTTP client/request/redirect handling, body decoding/charset, extraction/caching, tests).
  - **Verify**: `cargo test --locked --offline -p tofu-search-native && make architecture-check`

- [x] **[DONE] `215d73d55` P1-09: Decompose `packages/tofu-memory/src/project_memory/mod.rs` (3,035 LOC -> 7 modules <=683 LOC) & `contracts.rs` inline tests (956 -> 646 LOC) (L1)**
  - **Target**: `packages/tofu-memory/src/project_memory/`, `packages/tofu-memory/src/contracts/`
  - **Action**: Split `project_memory/mod.rs` into domain submodules (types/records, store/persistence, query/search, state/rules, sync/compaction, tests) and extract inline tests from `contracts.rs`.
  - **Verify**: `cargo test --locked --offline -p tofu-memory && make architecture-check`

- [x] **[DONE] `feea3b4b9` P1-10: Decompose `packages/tofu-xtask/src/tofudb_ir.rs` (4,360 LOC -> 12 modules) & `ship.rs` (3,803 LOC -> 9 modules) (L1)**
  - **Target**: `packages/tofu-xtask/src/tofudb_ir/`, `packages/tofu-xtask/src/ship/`
  - **Action**: Split `tofudb_ir.rs` (schema model, Rust IR codegen, validation, tests) and `ship.rs` (planner, verify-live harness, ship execution/rollback, probes, tests) into clean semantic submodules.
  - **Verify**: `cargo test --locked --offline -p tofu-xtask && make contracts-check && make architecture-check`

- [x] **[DONE] `155d8e5fd` P1-11: Extract 36 massive inline `#[cfg(test)]` blocks across 18 crates whose prod code is <=800 LOC**
  - **Target**: ~20+ files across `tofu-channels-router`, `tofu-node`, `tofu-oauth`, `tofu-tasks`, `tofu-runtime-ops`, `tofu-cli`, `tofu-mcp`, `tofu-resource-fabric`, `tofu-db` (excluding peer-contended files)
  - **Action**: Move inline `#[cfg(test)] mod tests { ... }` (>250 LOC) into sibling `tests.rs` files (`#[cfg(test)] mod tests;`) so production source files fit cleanly in <=800 LOC for single-read LLM comprehension.
  - **Verify**: `cargo test --locked --offline -p tofu-channels-router -p tofu-node -p tofu-oauth -p tofu-tasks -p tofu-runtime-ops -p tofu-cli -p tofu-mcp -p tofu-resource-fabric -p tofu-db && make architecture-check`

- [x] **[DONE] `a6108f890` P1-12: Decompose `packages/tofu-db/src/semantic_executor/compile_domains.rs` (8,079 LOC -> 17 domain modules <=740 LOC, #1 largest prod file, L2)**
  - **Target**: `packages/tofu-db/src/semantic_executor/compile_domains/`
  - **Action**: Split into per-domain submodules (`mod.rs`, `artifacts.rs`, `records.rs`, `projects_logs.rs`, `paper.rs`, `research_knowledge.rs`, `scheduler_timers.rs`, `orchestration_swarm.rs`, and remaining domain compilers in lines 4500–8080) keeping each module cohesive and <800 LOC.
  - **Verify**: `make test-tofudb && make architecture-check`

- [x] **[DONE] `32b57daa9` P1-13: Decompose `tofu-channels-router/src/channels/outbox.rs` (3,107 -> 7 modules <=717 LOC), `tofu-node/src/commands/project.rs` (3,823 -> 9 modules <=716 LOC), and `tofu-cli/src/ctl.rs` (2,982 -> 7 modules <=721 LOC) (L2)**
  - **Target**: `packages/tofu-channels-router/src/channels/outbox/`, `packages/tofu-node/src/commands/project/`, `packages/tofu-cli/src/ctl/`
  - **Action**: Split each monolith into semantic domain submodules plus sibling `tests.rs`.
  - **Verify**: `cargo test --locked --offline -p tofu-channels-router -p tofu-node -p tofu-cli && make architecture-check`

- [x] **[DONE] `d5ccea690` P1-14: Decompose `tofu-sql-authority/src/maintenance_deep_clean.rs` (3,607 -> 8 modules <=768 LOC) and `tofu-manager/src/http.rs` (3,134 -> 7 modules <=701 LOC) (L1–L2)**
  - **Target**: `packages/tofu-sql-authority/src/maintenance_deep_clean/`, `packages/tofu-manager/src/http/`
  - **Action**: Split into semantic submodules (planning/scan, SQLite/Postgres execution, verification/reporting; HTTP router, health/status, restart/reload, certification/admin endpoints, tests).
  - **Verify**: `make test-sql-authority && cargo test --locked --offline -p tofu-manager && make architecture-check`

- [x] **[DONE] `613447730` P1-15: Decompose `tofu-front-host` route monoliths: `routes/resources_hub.rs` (3,196 -> 8 modules <=766 LOC), `routes/devices.rs` (4,092 -> 8 modules <=754 LOC), and `routes/router.rs` (5,745 -> 12 modules <=772 LOC) (L3)**
  - **Target**: `packages/tofu-front-rs/host/src/routes/{resources_hub,devices,router}/`
  - **Action**: Split each monolithic route module into cohesive domain submodules (dispatch, per-resource handlers, payload validation/mappers, tests) while keeping O(1) prefix dispatcher contracts unchanged.
  - **Verify**: `make test-api-core && make architecture-check`

- [x] **[DONE] `27de2513c` P1-16: Decompose `tofu-core-rs` & `tofu-server` tool/execution monoliths: `tools/web.rs` (4,774 -> 8 modules <=778 LOC), `tools/router_channel_watchdog.rs` (4,773 -> 10 modules <=707 LOC), and `native_execution.rs` (5,669 -> 14 modules <=778 LOC) (L3–L5)**
  - **Target**: `packages/tofu-core-rs/src/engine/tools/{web,router_channel_watchdog}/`, `packages/tofu-server/src/native_execution/`
  - **Action**: Split each monolith into cohesive semantic submodules plus sibling `tests.rs`, checking latest `main` beforehand to avoid peer conflicts.
  - **Verify**: `make test-engine && make test-server && make architecture-check`

- [x] **[DONE] `70da19571` P1-17: Decompose oversized TypeScript modules in `frontend/src/` (>1,000 LOC -> 27 modules <=584 LOC)**
  - **Target**: `frontend/src/features/settings/database.ts` (1,416), `frontend/src/features/paper/report-runtime.ts` (1,365), `frontend/src/conversation/presentation/tool-result-presentation.ts` (1,343), `frontend/src/features/world/scene.ts` (1,326), `frontend/src/conversation/ui/surface-engine.ts` (1,197), `frontend/src/features/skills/panel.ts` (1,160), `frontend/src/core/conversation-sync.ts` (1,016)
  - **Action**: Split each oversized `.ts` file into focused <=500–600 LOC sibling modules while keeping existing entry-point re-exports intact and running `npm run generate:frontend-map` if needed.
  - **Verify**: `make test-frontend`

- [x] **[DONE] `b3607a759` P1-18: Add deterministic characterization & contract-boundary tests for low-density core modules (+24 sub-10ms tests across 4 crates; 328/328 passed, 0 warnings)**
  - **Target**: `packages/tofu-bytes-util`, `packages/tofu-turn-lifecycle`, `packages/tofu-orchestration`, `packages/tofu-scheduler`, `packages/tofu-search/rust`
  - **Action**: Add fast (<1s) unit characterization tests covering edge cases, boundary validation, serialization round-trips, and error paths so future AI edits receive instant deterministic feedback.
  - **Verify**: `cargo test --locked --offline -p tofu-bytes-util -p tofu-turn-lifecycle -p tofu-orchestration -p tofu-scheduler -p tofu-search-native`

- [x] **[DONE] `3ffb0366a` P1-19: Build & verify complete AI-Readiness Indexing (`AGENTS.md` navigation layer — 41/41 crates, 10/10 massive Rust subtrees, 14 total Rust subtree guides, 115 `AGENTS.md` repo-wide)**
  - **Target**: Root `AGENTS.md`, missing crate guides (`packages/tofu-harness-index/AGENTS.md`, `packages/tofu-memory/AGENTS.md`, `packages/tofu-node/AGENTS.md`, `packages/tofu-resource-fabric/AGENTS.md`), 10 massive Rust subtree guides (`packages/tofu-front-rs/host/src/routes/AGENTS.md`, `packages/tofu-core-rs/src/engine/AGENTS.md`, `packages/tofu-sql-authority/src/ops/AGENTS.md`, `packages/tofu-db/src/turn/AGENTS.md`, `packages/tofu-db/src/semantic_executor/AGENTS.md`, `packages/tofu-media-studio/src/motion/AGENTS.md`, `packages/tofu-media-studio/src/slides/AGENTS.md`, `packages/tofu-research/src/research/AGENTS.md`, `packages/tofu-api-contracts/src/route_registry/AGENTS.md`, `packages/tofu-node/src/commands/AGENTS.md`), updated `docs/PACKAGE_MAP.md` (`make package-map`)
  - **Action**: Wrote concise, high-SNR `AGENTS.md` guides covering module boundaries, 1-hop entry maps, core data flows, architecture invariants, and verified build/test commands; updated existing crate `AGENTS.md` files for all decomposed modules; verified `make package-map-check && make docs-paths-check` (305 Markdown files, 0 errors) and executed every documented build/lint/test suite.
  - **Verify**: `make package-map-check && make docs-paths-check && make fmt`

---

## P2 — Extended Decomposition & Lower-Priority Cleanup (Post-Peer Convergence)

- [ ] **[TODO] P2-01**: Decompose peer-active `tofu-db` core monoliths (`entity.rs`, `block.rs`, `engine.rs`, `turn/mutations.rs`, `turn/attempts.rs`, `turn/ledger_ops.rs`) after wave4a lands.
  - **Target**: `packages/tofu-db/src/`
  - **Verify**: `make test-tofudb && make architecture-check`
- [ ] **[TODO] P2-02**: Decompose peer-active `tofu-core-rs` monoliths (`serve/execute_job.rs`, `session.rs`, `provider_wire.rs`, `tools/coordination_runtime.rs`, `tools/ptc_runtime.rs`) after Tranche 2 & Wave 3 land.
  - **Target**: `packages/tofu-core-rs/src/engine/`
  - **Verify**: `make test-engine && make architecture-check`
- [ ] **[TODO] P2-03**: Decompose `browser_extension/background.js` (6,350 LOC) and `scripts/deploy_{local,receipt}.sh` (2,076 / 2,357 LOC) into modular components with full contract probe / Node test coverage.
  - **Target**: `browser_extension/`, `scripts/`
  - **Verify**: `make test-frontend`
- [ ] **[TODO] P2-04**: Decompose remaining `packages/tofu-paper/src/{build_ops,research_pipeline,tex_diagnostics}.rs` and `packages/tofu-project/src/{git_lanes_engine,git_landing_engine}.rs` monoliths.
  - **Target**: `packages/tofu-paper/src/`, `packages/tofu-project/src/`
  - **Verify**: `cargo test --locked --offline -p tofu-paper -p tofu-project && make architecture-check`
- [ ] **[TODO] P2-05**: Extract remaining ~50 inline `#[cfg(test)]` blocks from 800–1,500 LOC files across `tofu-db`, `tofu-core-rs`, and `tofu-front-host` to push production file median even lower.
  - **Target**: `packages/tofu-db/src/`, `packages/tofu-core-rs/src/`, `packages/tofu-front-rs/host/src/`
  - **Verify**: `make test-full`
