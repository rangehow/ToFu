# Documentation map

This directory describes the system that runs now. Git history is the archive:
completed plans, incident narratives, one-off audits and superseded designs do
not remain beside current contracts. The machine-readable navigation inventory
is [`catalog.json`](catalog.json); the generated crate inventory is
[`PACKAGE_MAP.md`](PACKAGE_MAP.md).

## Runtime status (2026-12-06)

The application is Rust-only. `tofu-server` is the serving process,
`tofu-front-host` is the HTTP/SSE/WS front door, `tofu-execution-host` is the
resident task owner, `tofu-core-rs` executes one agent round, `tofu-db` is the
native storage authority, `tofu-sql-authority` is the SQL sidecar, and `tofu`
(`tofu-cli`) with `tofu-manager` is the operator and lifecycle surface.

tofu (CLI) ──> tofu-manager ──> tofu-server
                                  ├─ tofu-front-host      HTTP / SSE / WS
                                  ├─ tofu-execution-host   task start/steer/abort
                                  │    └─ tofu-core-rs     agent rounds and tools
                                  └─ tofu-storage-client ──> tofu-db | tofu-sql-authority
```

`docs/ARCHITECTURE.md` owns process and dependency boundaries. A crate's
`AGENTS.md` or `README.md` owns its local verification path; `make` targets are
listed in the repository `Makefile`.

## First reads for a model

1. Read [`ARCHITECTURE.md`](ARCHITECTURE.md) for process and dependency
   boundaries.
2. Find the crate in [`PACKAGE_MAP.md`](PACKAGE_MAP.md), then read its
   `AGENTS.md` or `README.md`. [`CRATE_STRUCTURE.md`](CRATE_STRUCTURE.md) records
   the crate census and the mixed-tail extraction policy.
3. Read the one authority document or machine-readable contract that owns the
   change.
4. Run the smallest focused test named by that crate guide, then the composed
   path from [`TESTING_STRATEGY.md`](TESTING_STRATEGY.md).
5. Treat `git ls-files`, crate sources and contracts as authoritative over
   narrative examples.

## Find the owner

| Change | Primary owner | Contract / authority | Verify |
|---|---|---|---|
| HTTP, auth gate, v4 routes, SSE and push | `packages/tofu-front-rs/host/`, `push/` | [`API_CONTRACT.md`](contracts/API_CONTRACT.md), `contracts/api_v1.yaml` | `make test-api-core` |
| Server composition, boot, shutdown | `packages/tofu-server/` | [`ARCHITECTURE.md`](ARCHITECTURE.md), "Rust-only server composition" | `make test-server` |
| Resident task execution, steer, abort, recovery | `packages/tofu-execution-host/`, `packages/tofu-core-rs/src/engine/` | [`task_engine.md`](modules/task_engine.md) | `make test-execution-host`, `make test-engine` |
| Model rounds, provider wire, tools, settlement | `packages/tofu-core-rs/src/engine/` | [`llm_io.md`](modules/llm_io.md), [`tools_execution.md`](modules/tools_execution.md) | `make test-engine` |
| Native storage authority | `packages/tofu-db/` | [`STORAGE_TOFUDB.md`](STORAGE_TOFUDB.md), `contracts/storage_v2.json` | `make test-tofudb` |
| SQL authority and migrations | `packages/tofu-sql-authority/` | [`STORAGE.md`](STORAGE.md), `contracts/storage_operations_v1.json` | `make test-sql-authority` |
| Storage transport and request policy | `packages/tofu-storage-client/` | [`STORAGE.md`](STORAGE.md) | `cargo test --manifest-path packages/tofu-storage-client/Cargo.toml` |
| Lifecycle manager and operator CLI | `packages/tofu-manager/`, `packages/tofu-cli/` | [`ARCHITECTURE.md`](ARCHITECTURE.md), [`RUST_BUILDS.md`](RUST_BUILDS.md) | `cargo test -p tofu-manager -p tofu-cli` |
| Models, routing, providers, OAuth | `packages/tofu-llm/`, `tofu-model-routing/`, `tofu-llm-dispatch/`, `tofu-oauth/` | [`MODEL_REGISTRATION.md`](MODEL_REGISTRATION.md), `contracts/model_routing_v2.schema.json` | `cargo test --manifest-path packages/tofu-model-routing/Cargo.toml` |
| Tools, MCP and Tool Search | `packages/tofu-tools/`, `tofu-mcp/`, `packages/tofu-core-rs/src/engine/tools/` | [`TOOL_EXECUTION_POLICY.md`](contracts/TOOL_EXECUTION_POLICY.md) | `make test-mcp` |
| Conversations, Turns and sync | `packages/tofu-turn-lifecycle/`, `packages/tofu-conversation-sync/`, `frontend/src/core/conversation-sync.ts` | [`CONVERSATION_SYNC_V3.md`](contracts/CONVERSATION_SYNC_V3.md), `contracts/conversation_sync_v3.yaml` | `cargo test --manifest-path packages/tofu-conversation-sync/Cargo.toml` |
| Compaction and context budget | `packages/tofu-compaction/`, `packages/tofu-core-rs/src/engine/compaction.rs` | [`CONTEXT_COMPACTION.md`](CONTEXT_COMPACTION.md), [`CONTEXT_BUDGET_POLICY.md`](CONTEXT_BUDGET_POLICY.md) | `cargo test --manifest-path packages/tofu-compaction/Cargo.toml` |
| Project coordination, Git landing, workspaces | `packages/tofu-project/`, `packages/tofu-workspace/` | [`project_integration.md`](modules/project_integration.md), [`NATIVE_WORKSPACE.md`](NATIVE_WORKSPACE.md) | `make test-project` |
| Project-dispatch DAG and autonomy routing | `packages/tofu-channels-router/src/router/{scoped_directive,decision_gate}.rs`, `packages/tofu-project/src/{write_lease_arbiter,topology_tracker,dag_pump}.rs`, `packages/tofu-front-rs/host/src/project_dispatch_service.rs`, `packages/tofu-core-rs/src/engine/tools/tool_role_policy.rs` | [`PROJECT_DISPATCH_DAG.md`](PROJECT_DISPATCH_DAG.md), `contracts/project_dispatch_storage_v2.json`, `contracts/api_v4.yaml` | `make test-project`, `make test-server` |
| Global/Project Router, channels | `packages/tofu-channels-router/`, `packages/tofu-channel-stdio/` | [`ROUTER.md`](ROUTER.md), [`CHANNELS.md`](CHANNELS.md) | `make test-channel-stdio` |
| Native and hybrid search | `packages/tofu-search/`, `packages/tofu-harness-index/`, `packages/tofu-db/src/turn_search_projection.rs` | [`TOFUDB_SEARCH_POSTINGS.md`](TOFUDB_SEARCH_POSTINGS.md) | `make test-harness-index` |
| Paper, research and document pipeline | `packages/tofu-paper/`, `packages/tofu-research/`, `packages/tofu-paper-build/` | [`DOCUMENT_PIPELINE.md`](DOCUMENT_PIPELINE.md), [`PAPER_QUALITY.md`](PAPER_QUALITY.md) | `cargo test --manifest-path packages/tofu-research/Cargo.toml` |
| Slides, motion and media | `packages/tofu-media-studio/` | [`production.md`](modules/production.md), [`SLIDE_MOTION.md`](SLIDE_MOTION.md) | `cargo test --manifest-path packages/tofu-media-studio/Cargo.toml` |
| Browser UI and generated assets | `frontend/src/`, `frontend/scripts/` | [`FRONTEND_ARCHITECTURE.md`](FRONTEND_ARCHITECTURE.md), [`RENDER_CONTRACT.md`](RENDER_CONTRACT.md) | `make test-frontend` |
| Wire contracts and generated clients | `contracts/`, `packages/tofu-contracts/`, `packages/tofu-xtask/` | `contracts/api_v1.yaml`, `contracts/events_v1.json` | `make contracts-check` |
| Environments, devices and Resource Fabric | `packages/tofu-environments/`, `packages/tofu-node/`, `packages/tofu-desktop/`, `packages/tofu-resource-fabric/` | [`remote_execution.md`](modules/remote_execution.md), [`resource_fabric.md`](modules/resource_fabric.md) | `make test-environment-runner` |
| Packaging, release and licensing | `packages/tofu-ops-tools/`, `packages/tofu-runtime-ops/`, `packages/tofu-licensing/` | [`MONOREPO.md`](MONOREPO.md), [`COMMERCIALIZATION.md`](COMMERCIALIZATION.md) | `make test-ops-tools`, `make test-runtime-ops` |

`PACKAGE_MAP.md` lists every first-party crate with its manifest path, binaries,
workspace mode, owner guide and copy-paste verification command. Use it instead
of enumerating `packages/` by hand.

<a id="source-generated-output-and-retained-data"></a>
## Source, generated output and retained data

See [`WORKSPACE_HYGIENE.md`](WORKSPACE_HYGIENE.md) for the current source trees,
retained data under `lib/`, the live lib/.project_sessions undo store, local
caches and the 2026-12-07 archive location.

- Edit browser behavior in `frontend/src/`; edit styles in
  `frontend/src/styles/`. `frontend/src/runtime/app-runtime.js`,
  `static/*.css`, `*.generated.ts` and `contracts/api_endpoint_index_v1.json`
  are outputs of the named generator, never hand-edited.
- Edit wire contracts under `contracts/` first, then run `make contracts`.
  Rust/TypeScript consumers are generated from them.
- Tracked files under `lib/**` are retained runtime data (model facts,
  capability taxonomy, design-system bibles, longform calibration, token
  vocabularies). The untracked Python-era tree around them is not source; see
  "Historical path warning" below.
- `designs/`, `evaluations/` and `benchmarks/` are design/evaluation inputs, not
  runtime owners. `docs/evidence/` retains only the retirement ledger.
- `data/`, `logs/`, `uploads/`, `output/` and `target/` are runtime or build
  state and are never edited as source.

## Historical path warning

The Python application was retired on 2026-12-04. Some deep authority and
evidence documents still name its files (`lib/**/*.py`, `routes/*.py`,
`scripts/*.py`, `tests/**/*.py`) or its commands (`the test suite`, `make test-deps`).
Treat those references as historical unless `git ls-files` lists the exact
path. Current owners are the crates in `PACKAGE_MAP.md`, the contracts under
`contracts/`, and the `make` targets above. Migration rationale and retained
evidence live in [`RUST_REWRITE_EVIDENCE.md`](RUST_REWRITE_EVIDENCE.md).

## Authority rules

- Machine-readable contracts are edited first; generated clients and catalogs
  are outputs. Never hand-edit a generated file.
- A concept has one owner. A fallback may degrade a capability, but it may not
  become a second state machine, transport, repository, or error taxonomy.
- New persisted access carries explicit user identity through a repository or
  semantic storage operation. Routes do not contain SQL.
- New frontend behavior is a normal TypeScript module. Retained runtime
  sections may shrink or move to TypeScript; no new section is added.
- Plans live in the active task while work is underway. When the change lands,
  retain only the resulting contract and rationale that is still true.
- Tests specify outcomes and failure semantics. Do not pin incidental source
  text, private function locations, or compatibility behavior that was removed.

## Documentation lifecycle

Keep `catalog.json` useful as navigation and run `make package-map` after a
crate manifest change. A product change updates its authority document in the
same diff. If a document becomes historical, delete it after moving any
still-valid invariant into the authority document; do not create an
in-repository archive folder.
