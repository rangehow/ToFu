# Repository Architecture Map & Post-Refactor Topology

> Initially mapped in Phase 1 at `1ff5a3026`; updated in Phase 4 after completing all P0 (6/6) and P1 (19/19) AI-Native refactoring milestones and syncing with `main` (`0053bf001`).
> Single source of truth for workspace topology, decomposed module maps, core entry points, and remaining P2 hotspots.

## 1. Technology Stack & Build / Verification Surface

| Subsystem | Languages / Frameworks | Build / Codegen | Verified Test & Static Analysis Gates |
|---|---|---|---|
| **Backend & Core Runtime** (`packages/`, `plugins/`) | Rust 2021 (MSRV 1.85, host `rustc 1.100.0`), Tokio, Hyper/Tower, Reqwest+Rustls, SQLite/Postgres (`rusqlite`), custom COW B+Tree (`tofu-db`) | Unified root Cargo workspace (`Cargo.toml` + single `Cargo.lock`, **41 crates**), `tofu-xtask contracts` (**161** generated files), `tofu-xtask package-map` | `tofu-xtask test-parallel --with-server-test-authority -p tofu-db --then --workspace --exclude tofu-db` (`make test-full`, **239/239** runs, 0 failed), `cargo clippy --workspace --all-targets --locked --offline -- -D warnings` (**0 warnings**), `cargo fmt --all --check`, `make architecture-check`, `make check-rust-locks`, `make contracts-check`, `make package-map-check`, `make docs-paths-check` |
| **Web Frontend** (`frontend/src/`, `static/`) | TypeScript 5.9, Vanilla JS retained runtime sections, Lit-HTML, CodeMirror 6, Vite 7.3 | `scripts/build_frontend.mjs` (Vite bundle -> gitignored `static/vite`), section/style/i18n/action/nav generators (`npm run generate:*`) | `make test-frontend` (**24/24** parallel tracks passing: `tsc --noEmit`, Vitest unit suite, Node test runner **560/560**, Vite bundle build, i18n/TDZ/reachability/API contract/renderer boundary checks) |
| **Public TS SDK** (`clients/typescript/`) | TypeScript + Node built-in test runner | `npm --prefix clients/typescript run build` | `make test-sdk` (**23/23** tests passing) |
| **Contracts** (`contracts/`) | OpenAPI/YAML (`api_v1.yaml`, `api_v4.yaml`, `conversation_sync_v3.yaml`, `control_rpc_v1.yaml`), JSON schemas (`events_v1.json`, `storage_v2.json`, `storage_operations_v1.json`, `resource_policy_v1.json`) | `make contracts` (`packages/tofu-xtask/`) | `make contracts-check` (**161/161** fresh), `make test-contracts`, `make test-contract-wiring` |
| **Mobile & Extension** (`android/`, `ios/`, `browser_extension/`) | Kotlin, Swift, MV3 JavaScript | Gradle / Xcode / static extension | Generated wire bindings checked by `make contracts-check`; extension probe in `tests/_browser_extension_contract_probe.js` |
| **Ops & Deploy Scripts** (`scripts/`, `deploy/`) | Bash + Node ESM/CJS | `tofu-xtask ship` / `verify-live`, `scripts/deploy_local.sh`, `scripts/deploy_receipt.sh`, `scripts/release_build_verify.cjs` | `tests/deploy_*.test.cjs`, `tests/release_*.test.cjs`, `scripts/smoke_server.sh`, `make verify-live` |

## 2. Unified Rust Workspace Topology (41 Crates, Acyclic DAG)

Verified via `tofu-xtask architecture`: **41 packages**, **0 normal dependency cycles**, **0 transitive `tofu-db` client edges**, **0 per-crate `Cargo.lock` files**, **0 mechanical `_parts/` slices**.

| Layer | Crates | Role |
|---|---|---|
| **L0 (Leaves)** | `tofu-bytes-util`, `tofu-contracts`, `tofu-api-contracts`, `tofu-process-identity`, `tofu-resource-fabric`, `tofu-browser`, `tofu-agent-runtime`, `tofu-conversation-sync`, `tofu-harness-index` | Shared pure primitives (`constant_time_eq`, `python_float_repr`, `sha256_hex`), wire/API/route contracts, OS identity proofs, hybrid BM25+HNSW index, resource fabric, browser/sync/runtime leaves |
| **L1 (Domain & Tooling)** | `tofu-storage-client`, `tofu-core-utils`, `tofu-business-domains`, `tofu-paper`, `tofu-tasks`, `tofu-knowledge-studio`, `tofu-media-studio`, `tofu-memory`, `tofu-model-routing`, `tofu-oauth`, `tofu-project`, `tofu-runtime-ops`, `tofu-search-native`, `tofu-turn-lifecycle`, `tofu-compaction`, `tofu-research`, `tofu-runtime`, `tofu-scheduler`, `tofu-manager`, `tofu-overleaf-mcp`, `tofu-xtask` | Domain engines, storage transport client, supervisor, compaction (`serde_json/preserve_order` isolated to dev-deps only), contract/map/test/ship tooling |
| **L2 (Authorities & Services)** | `tofu-channels-router`, `tofu-orchestration`, `tofu-cli`, `tofu-db`, `tofu-node`, `tofu-sql-authority`, `plugins/tofu-trading` | Storage authorities (`tofu-db`, `tofu-sql-authority`), operator CLI (`tofu`), remote node daemon (`tofu-node`), DAG orchestration, channels/router, trading plugin |
| **L3 (Execution & Front Door)** | `tofu-core-rs`, `tofu-front-host` | Resident agent loop + in-process domain tools (`tofu-core-rs`); O(1) HTTP/SSE/WS front door + AuthGate + PushHub (`tofu-front-host`) |
| **L4 (MCP Host)** | `tofu-mcp` | Native MCP client & `tofu-mcp-host` over `rmcp` |
| **L5 (Production Server)** | `tofu-server` | Single production serving process (`tofu-server`) composing `tofu-front-host`, `execution_host`, storage client, and lifecycle ports |

## 3. Core Entry Points & Newly Decomposed Submodule Maps

- **CLI & Lifecycle**: `packages/tofu-cli/src/main.rs` + `ctl/` (7 modules) -> `packages/tofu-manager/src/main.rs` + `http/` (7 modules) -> `packages/tofu-server/src/main.rs` + `native_execution/` (14 modules)
- **HTTP / SSE / WS Request Path**: `packages/tofu-front-rs/host/src/{authz,storage_auth}.rs` -> `routes/dispatcher.rs` -> domain handlers (`routes/router/` 14 modules, `routes/devices/` 13 modules, `routes/resources_hub/` 8 modules) -> `packages/tofu-storage-client/src/sql_session/` (11 modules) -> `tofu-db` or `tofu-sql-authority`
- **Agent Execution Path**: `packages/tofu-server/src/execution_host/` -> `packages/tofu-core-rs/src/engine/{session,serve/,tools/}` (`tools/web/` 8 modules, `tools/router_channel_watchdog/` 10 modules)
- **Storage Authorities**:
  - Personal default (`tofu-db`): `packages/tofu-db/src/{authority,engine,server,semantic_executor/compile_domains/ (17 modules),turn/,transaction_ir}/`
  - SQL sidecar (`tofu-sql-authority`): `packages/tofu-sql-authority/src/{server,backend,ops/,maintenance_deep_clean/ (8 modules)}`
- **L0–L2 Domain Engines Decomposed**:
  - `packages/tofu-resource-fabric/src/cloud_drive/` (13 modules)
  - `packages/tofu-conversation-sync/src/command_policy/` (9 modules)
  - `packages/tofu-harness-index/src/vector/` (9 modules)
  - `packages/tofu-project/src/delete_guard/` (12 modules)
  - `packages/tofu-search/rust/src/http_fetch/` (9 modules)
  - `packages/tofu-memory/src/project_memory/` (7 modules)
  - `packages/tofu-xtask/src/{tofudb_ir/ (12 modules), ship/ (9 modules)}`
  - `packages/tofu-channels-router/src/channels/outbox/` (7 modules)
  - `packages/tofu-node/src/commands/project/` (9 modules)
- **Frontend Delivery Decomposed**: **0** non-generated non-test `.ts` files >1,000 LOC (all 7 >1,000-LOC monoliths split into 27 focused <=584-LOC modules: `features/settings/database*`, `features/paper/report-runtime*`, `conversation/presentation/tool-result-*`, `features/world/scene*`, `conversation/ui/surface-*`, `features/skills/panel*`, `core/conversation-sync*`).
- **AI Navigation Layer (`AGENTS.md`)**: **41/41 (100%)** workspace crates + **14** internal Rust subtrees (covering all 10 >15k-LOC subtrees) + root `AGENTS.md` = **115** `AGENTS.md` guides repo-wide, indexed in `docs/PACKAGE_MAP.md` (`make package-map-check` fresh).

## 4. Resolved Hotspots vs. Remaining P2 Queue

- **Resolved in P0/P1**:
  - All baseline red suites (Rust workspace 239/239, Frontend 24/24, SDK 23/23), Clippy warnings (`2 -> 0`), dead-code audit (`18 -> 12` audited in `.refactor/NEEDS_HUMAN_REVIEW.md`, `6` provably dead removed), primitive deduplication (`tofu-bytes-util`), redundant clippy allows (`724 -> 186`, `-74.3%`), 20 massive Rust monoliths (~88k LOC -> 222 semantic submodules) + 36 extracted inline `*_tests.rs` files + 7 >1,000-LOC TS monoliths -> 27 modules, +24 fast deterministic characterization tests, and 100% crate + subtree `AGENTS.md` coverage.
- **Remaining P2 Queue** (deferred to avoid churn with peer sessions):
  - Peer-active `tofu-db` core monoliths (`entity.rs`, `block.rs`, `engine.rs`, `turn/mutations.rs`) and `tofu-core-rs` (`serve/execute_job.rs`, `provider_wire.rs`, `tools/coordination_runtime.rs`).
  - `browser_extension/background.js`, `scripts/deploy_{local,receipt}.sh`, and remaining `tofu-paper` / `tofu-project` monoliths.
