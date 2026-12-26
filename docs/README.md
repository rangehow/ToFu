# Documentation map

This directory describes the system that runs now. Git history is the archive:
completed plans, incident narratives, one-off audits and superseded designs do
not remain beside current contracts. The machine-readable navigation inventory
is [`catalog.json`](catalog.json); the generated crate inventory is
[`PACKAGE_MAP.md`](PACKAGE_MAP.md).

## Runtime status

The application is **Rust-only** (one unified root Cargo workspace in `Cargo.toml` + `Cargo.lock`: see the [generated package map](PACKAGE_MAP.md) for all members). `tofu-server` is the serving process, `tofu-front-host` is the HTTP/SSE/WS front door, `packages/tofu-server/src/execution_host/` is the resident task owner and `tofu-engine` runs the resident engine, `tofu-core-rs` executes agent rounds and in-process domain tools, `tofu-db` is the personal default storage authority, `tofu-sql-authority` is the SQL sidecar, and `tofu` (`tofu-cli`) with `tofu-manager` is the operator and lifecycle surface.

```text
tofu (CLI) ──> tofu-manager ──> tofu-server
                                  ├─ tofu-front-host      HTTP (O(1) dispatch) / SSE / WS
                                  ├─ front host push     authenticated PushHub
                                  ├─ execution_host      task start / steer / abort
                                  │    └─ tofu-core-rs    agent rounds + in-process domain tools
                                  └─ tofu-storage-client ──> tofu-db | tofu-sql-authority
```

[`ARCHITECTURE.md`](ARCHITECTURE.md) owns process and dependency boundaries. A crate's `AGENTS.md` or `README.md` owns its local verification path; `make` targets live in the repository `Makefile`.

## First reads for a model

1. Read [`ARCHITECTURE.md`](ARCHITECTURE.md) for process and dependency boundaries.
2. Find the crate in [`PACKAGE_MAP.md`](PACKAGE_MAP.md), then read its `AGENTS.md` or `README.md`. [`CRATE_STRUCTURE.md`](CRATE_STRUCTURE.md) records the workspace crate census and mixed-tail policy.
3. Read the single authority document or machine-readable contract under `contracts/` that owns the change.
4. Run the smallest focused test (`cargo test --locked --offline -p <crate>`), then climb the ladder from [`TESTING_STRATEGY.md`](TESTING_STRATEGY.md).
5. Treat `git ls-files`, crate sources, and `contracts/` as authoritative over narrative examples.

## Find the owner

| Change | Primary owner | Contract / authority | Verify |
|---|---|---|---|
| HTTP, auth gate, v4 routes, SSE and push | `packages/tofu-front-rs/host/`, `packages/tofu-front-rs/host/src/push/` | [`API_CONTRACT.md`](contracts/API_CONTRACT.md), `contracts/api_v1.yaml` | `make test-api-core` |
| Server composition, boot, shutdown | `packages/tofu-server/` | [`ARCHITECTURE.md`](ARCHITECTURE.md) | `make test-server` |
| Resident task execution, steer, abort, recovery | `packages/tofu-server/src/execution_host/`, `packages/tofu-core-rs/src/engine/` | [`task_engine.md`](modules/task_engine.md) | `make test-server`, `make test-engine` |
| Pure task helpers (segments, replay, wire inspector) | `packages/tofu-tasks/` | [`task_engine.md`](modules/task_engine.md) | `cargo test --locked --offline -p tofu-tasks` |
| Model rounds, provider wire, tools, settlement | `packages/tofu-core-rs/src/engine/`, `packages/tofu-runtime/` | [`llm_io.md`](modules/llm_io.md), [`tools_execution.md`](modules/tools_execution.md) | `make test-engine` |
| Native storage authority (personal default) | `packages/tofu-db/` | [`STORAGE_TOFUDB.md`](STORAGE_TOFUDB.md), `contracts/storage_v2.json` | `make test-tofudb` |
| SQL authority and migrations (SQLite / PostgreSQL) | `packages/tofu-sql-authority/` | [`STORAGE.md`](STORAGE.md), `contracts/storage_operations_v1.json` | `make test-sql-authority` |
| Storage transport and request policy | `packages/tofu-storage-client/` | [`STORAGE.md`](STORAGE.md) | `cargo test --locked --offline -p tofu-storage-client` |
| Lifecycle manager and operator CLI | `packages/tofu-manager/`, `packages/tofu-cli/` | [`ARCHITECTURE.md`](ARCHITECTURE.md), [`RUST_BUILDS.md`](RUST_BUILDS.md) | `cargo test --locked --offline -p tofu-manager -p tofu-cli` |
| Models, routing, providers, OAuth | `packages/tofu-model-routing/`, `packages/tofu-oauth/` | [`MODEL_REGISTRATION.md`](MODEL_REGISTRATION.md), `contracts/model_routing_v2.schema.json` | `cargo test --locked --offline -p tofu-model-routing` |
| Tools, MCP and Tool Search | `packages/tofu-core-rs/src/tools_catalog/`, `packages/tofu-mcp/`, `packages/tofu-core-rs/src/engine/tools/` | [`TOOL_EXECUTION_POLICY.md`](contracts/TOOL_EXECUTION_POLICY.md) | `make test-mcp` |
| Conversations, Turns and sync | `packages/tofu-turn-lifecycle/`, `packages/tofu-conversation-sync/`, `frontend/src/core/conversation-sync.ts` | [`CONVERSATION_SYNC_V3.md`](contracts/CONVERSATION_SYNC_V3.md), `contracts/conversation_sync_v3.yaml` | `cargo test --locked --offline -p tofu-conversation-sync` |
| Compaction and context budget | `packages/tofu-compaction/`, `packages/tofu-core-rs/src/engine/compaction.rs` | [`CONTEXT_COMPACTION.md`](CONTEXT_COMPACTION.md), [`CONTEXT_BUDGET_POLICY.md`](CONTEXT_BUDGET_POLICY.md) | `cargo test --locked --offline -p tofu-compaction` |
| Project coordination, Git landing, workspaces | `packages/tofu-project/` | [`project_integration.md`](modules/project_integration.md) | `make test-project` |
| Project-dispatch DAG and autonomy routing | `packages/tofu-channels-router/src/router/`, `packages/tofu-project/src/`, `packages/tofu-front-rs/host/src/project_dispatch_service.rs`, `packages/tofu-core-rs/src/engine/tools/tool_role_policy.rs` | [`PROJECT_DISPATCH_DAG.md`](PROJECT_DISPATCH_DAG.md), `contracts/project_dispatch_storage_v2.json`, `contracts/api_v4.yaml` | `make test-project`, `make test-server` |
| Global/Project Router and channels | `packages/tofu-channels-router/` | [`ROUTER.md`](ROUTER.md), [`CHANNELS.md`](CHANNELS.md) | `cargo test --locked --offline -p tofu-channels-router` |
| Native search and COW-KV hybrid BM25+HNSW index | `packages/tofu-search/rust/`, `packages/tofu-harness-index/`, `packages/tofu-db/src/turn_search_projection.rs` | [`TOFUDB_SEARCH_POSTINGS.md`](TOFUDB_SEARCH_POSTINGS.md) | `make test-harness-index` |
| Paper, research and document pipeline | `packages/tofu-paper/`, `packages/tofu-paper/src/build_runner/`, `packages/tofu-research/`, `packages/tofu-visual/` | [`DOCUMENT_PIPELINE.md`](DOCUMENT_PIPELINE.md), [`PAPER_QUALITY.md`](PAPER_QUALITY.md), [`PAPER_CRAFT_EXEMPLARS.md`](PAPER_CRAFT_EXEMPLARS.md), [`FIGURE_RENDER.md`](FIGURE_RENDER.md), [`UNIFIED_VISUAL_PIPELINE.md`](UNIFIED_VISUAL_PIPELINE.md) | `cargo test --locked --offline -p tofu-visual -p tofu-research -p tofu-paper` |
| Slides, motion and media | `packages/tofu-media-studio/`, `packages/tofu-visual/`, `packages/tofu-front-rs/host/src/routes/media_generations.rs`, `frontend/src/features/media-studio/` | [`MEDIA_GENERATION.md`](MEDIA_GENERATION.md), `contracts/media_generation_v1.schema.json`, `contracts/slide_exemplar_pack_v1.json`, [`UNIFIED_VISUAL_PIPELINE.md`](UNIFIED_VISUAL_PIPELINE.md), [`production.md`](modules/production.md), [`SLIDE_MOTION.md`](SLIDE_MOTION.md) | `cargo test --locked --offline -p tofu-visual -p tofu-media-studio` |
| Browser UI and generated assets | `frontend/src/`, `frontend/scripts/` | [`FRONTEND_ARCHITECTURE.md`](FRONTEND_ARCHITECTURE.md), [`RENDER_CONTRACT.md`](RENDER_CONTRACT.md) | `make test-frontend` |
| Wire contracts and contract codegen | `contracts/`, `packages/tofu-contracts/`, `packages/tofu-xtask/` | `contracts/api_v1.yaml`, `contracts/events_v1.json` | `make contracts-check` |
| Devices, desktop launcher, shell and Resource Fabric | `packages/tofu-desktop/`, `packages/tofu-desktop-shell/`, `packages/tofu-node/`, `packages/tofu-front-rs/host/src/desktop_domain/`, `packages/tofu-resource-fabric/` | [`DESKTOP_CLIENTS.md`](DESKTOP_CLIENTS.md), [`remote_execution.md`](modules/remote_execution.md), [`resource_fabric.md`](modules/resource_fabric.md) | `cargo test --locked --offline -p tofu-desktop-shell -p tofu-desktop -p tofu-resource-fabric -p tofu-node` |
| Packaging, runtime ops and licensing | `packages/tofu-runtime-ops/`, `packages/tofu-front-rs/host/src/licensing/`, `packages/tofu-xtask/` | [`MONOREPO.md`](MONOREPO.md), [`COMMERCIALIZATION.md`](COMMERCIALIZATION.md) | `make test-runtime-ops` |

[`PACKAGE_MAP.md`](PACKAGE_MAP.md) lists every first-party crate under `packages/` with its manifest path, binaries, workspace mode, owner guide, and copy-paste verification command. Use it instead of enumerating `packages/` by hand.

<a id="source-generated-output-and-retained-data"></a>
## Source, generated output and retained data

See [`WORKSPACE_HYGIENE.md`](WORKSPACE_HYGIENE.md) for current source trees, retained data under `lib/`, and local caches.

- Edit browser behavior in `frontend/src/` and styles in `frontend/src/styles/`. `frontend/src/runtime/app-runtime.js`, `static/*.css`, `*.generated.ts`, and `contracts/api_endpoint_index_v1.json` are generator outputs — never hand-edit them.
- Edit wire contracts under `contracts/` first, then run `make contracts` (`make contracts-check` verifies every generated file).
- Tracked files under `lib/` are retained runtime data (model facts, capability taxonomy, design-system data, longform calibration). `docs/evidence/` retains only the retirement ledger.
- `data/`, `logs/`, `uploads/`, `output/`, and `target/` are runtime or build state and are never edited as source.

## Historical path note

The Python application was retired on 2026-12-04. Current owners are the crates in [`PACKAGE_MAP.md`](PACKAGE_MAP.md), the schemas under `contracts/`, and the `make` targets in `Makefile`. Migration rationale and retained evidence live in [`RUST_REWRITE_EVIDENCE.md`](RUST_REWRITE_EVIDENCE.md).

## Authority rules and lifecycle

- Machine-readable contracts are edited first; generated clients and catalogs are derived outputs.
- One concept has one owner; a fallback may degrade a capability but never becomes a second state machine, transport, repository, or error taxonomy.
- Persisted access carries explicit user identity through a repository or semantic storage operation; routes never contain SQL.
- Run `make package-map-check`, `make docs-paths-check` (tracked paths, balanced code fences, duplicate-free `catalog.json`), and `make contracts-check` before handoff. Delete documents made historical after moving still-valid invariants into their owning authority doc.
