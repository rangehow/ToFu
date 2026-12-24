# Tofu architecture

System map of the Rust-only Tofu runtime. This document owns process topology,
layer boundaries, and cross-crate invariants; domain contracts under
`contracts/` and `docs/contracts/` own field-level wire behavior. Start at
[`docs/README.md`](README.md) and [`docs/PACKAGE_MAP.md`](PACKAGE_MAP.md) to
jump straight to a crate owner.

## Stable byte identities

Git blob IDs, UUIDv5 names and existing provider digests must survive upgrades.
Independent padding and string encoders duplicated that work and could copy
entire files. Owners now use the workspace SHA-1 and UUIDv5 libraries, retaining
their input bytes, namespace and output format. Existing MD5 wire and path
identities share the block reader in `tofu-bytes-util`. It borrows full blocks
and pads only the tail. Changing algorithms would invalidate stored identities.

Binary digests and correlation IDs use the workspace `hex` encoder to avoid a
temporary string for every byte. Fixed-width hex inputs use byte decoders.
String slicing on byte offsets could panic on malformed UTF-8 boundaries.
TofuDB rejects malformed observation digests as invalid data. The manager
keeps an invalid percent escape literal and continues decoding query text.

## Non-negotiable invariants

1. **Single default-deny access boundary.** Authentication and authorization are
   decided once at the `tofu-front-host` middleware (`authz.rs` +
   `storage_auth.rs`). Below that boundary, every service and repository call
   carries an explicit numeric `owner_user_id`.
2. **Stateless routes, explicit owners.** HTTP routes parse wire envelopes and
   delegate to application/storage ports; they contain no SQL and no durable
   business transactions. Session state lives in declared stores with explicit
   lifecycles.
3. **One owner per concept.** A domain has one command path, one durable
   authority, one event vocabulary, and one RFC 7807 / typed error taxonomy.
   No hidden fallback state machines or secondary stores.
4. **Backend-agnostic semantic storage & zero `tofu-db` client coupling.** Native
   TofuDB (`tofu-db`), SQLite, and PostgreSQL (`tofu-sql-authority`) implement
   the same semantic storage operations over `tofu-storage-client` and
   `tofu-contracts` — with zero `libtofu_db.so` FFI bridge and zero transitive
   `tofu-db` dependency in client crates. Application code never branches on SQL
   dialect or physical file paths. A selected unavailable authority fails closed.
5. **Machine-readable contracts are truth.** Wire schemas live under
   `contracts/`. `tofu-xtask` generates all 172 Rust, TypeScript, Kotlin, Swift,
   C, and JSON artifacts (`make contracts-check`). Generated outputs are never
   hand-edited.
6. **Explicit resource lifecycles.** Every worker, lease, stream, subprocess,
   and transaction has declared creation, cancellation, teardown, and fault
   semantics (`docs/DEFENSIVE_PATTERNS.md`). Hardware never limits work
   (`docs/RESOURCE_CONTROL.md`).

## Runtime topology

```mermaid
flowchart LR
  CLI["tofu CLI (tofu-cli)"] --> Mgr["tofu-manager (supervisor)"]
  Browser["Browser / TS SDK / Mobile / Ext"] --> Front["tofu-front-host (O(1) dispatch, AuthGate, SSE, PushHub)"]
  Mgr --> Server["tofu-server (production process + execution_host)"]
  Server --> Front
  Server --> Core["tofu-core-rs (agent rounds + in-process domain tools)"]
  Core --> Tasks["tofu-tasks + tofu-runtime (checkpoints, fences)"]
  Core --> Providers["LLM Providers (reqwest + rustls) / MCP"]
  Front --> Outbound["routes/http_client.rs (reqwest + rustls)"]
  Front --> SC["tofu-storage-client (storage.v2)"]
  Server --> SC
  Core --> SC
  SC --> TofuDB["tofu-db (personal default, 9-domain IR + native gram-posting search)"]
  SC --> SQL["tofu-sql-authority (SQLite / PostgreSQL)"]
  Index["tofu-harness-index (standalone zero-unsafe BM25 + HNSW library crate)"]
  Front --> Browser
```

### Process boundaries & server composition (`tofu-server`)

`packages/tofu-server` (`#![forbid(unsafe_code)]`, binary `tofu-server`) is the
production HTTP/API entrypoint launched by `tofu-manager`, `tofu ctl start`,
`tofu bootstrap`, `supervisor.sh`, and Docker images.

- **Boot & locking**: `tofu-server serve` binds `PORT` + `BIND_HOST` (or
  `TOFU_FRONT_LISTEN`), writes `data/.server.lock` (`<pid>@<host>`), and refuses
  a second live holder unless `TOFU_SKIP_LOCK=1` is explicit. `tofu-server check`
  validates composition without binding and prints the boot report JSON.
- **Zero Python reverse-proxy & no silent TLS downgrade**: the legacy Python
  reverse-proxy layer is completely removed; unclaimed paths return local `404`
  (RFC 7807 on `/api/v4/*`). Direct TLS flags are refused (TLS termination
  belongs to the reverse proxy).
- **Lifecycle**: monotonic `starting → ready → draining → stopped`. Restart,
  rollback, source-fingerprint verification, child storage startup, and resident
  replacement belong exclusively to `tofu-manager`; `tofu-server` reports
  `restartSupported: false` rather than acquiring supervisor duties.
  On Unix the server registers SIGTERM and SIGINT before announcing readiness.
  An immediate stop request then follows the same drain path as a later one,
  even if the shutdown task has yet to run.
- **Storage attachment**: attaches one shared loopback `StorageV2Client` from
  `TOFU_STORAGE_CONNECTION_FILE` (or `data/native-storage-connection.json`) across
  `StorageAuth`, `ConversationSse`, `NativeRoutes`, and `NativeExecutionHost`.
  Without a connection document, health/static serve and every storage route
  fails closed with `503 database_unavailable`.
- **Two-process execution**: `tofu-server` owns `packages/tofu-server/src/execution_host/`
  for direct task start/abort/steer and also communicates with an independent
  `tofu-engine serve` resident execution host (when started by `tofu-manager`)
  via private execution control (`packages/tofu-core-rs/src/engine/serve.rs`
  reached through `packages/tofu-server/src/execution.rs`). Process-local state
  (steers, foreground/background commands, swarm handles) never silently leaks
  across processes.

### HTTP front door (`tofu-front-host`)

- **O(1) prefix dispatcher (`packages/tofu-front-rs/host/src/routes/dispatcher.rs`)**:
  Replaces linear route scans with an O(1) match on the first path segment
  under `/api/v4/`, `/api/`, and root namespaces, returning boxed per-domain
  futures so stack frames stay compact and exact module precedence is preserved.
- **Envelopes, auth & streaming**: `authz.rs` enforces route scopes directly
  from generated `tofu_contracts::generated_api_v1::OPERATIONS`.
  `packages/tofu-front-rs/host/src/routes/envelopes.rs` and
  `packages/tofu-front-rs/host/src/routes/wire_helpers.rs` emit canonical RFC
  7807 errors and conditional ETag responses. `static_http.rs` serves assets with
  streaming `tokio::fs` byte ranges and Adler-32 ETags. `conversation_sse.rs`
  streams zero-buffered SSE over `StorageV2Client` with immediate
  downstream-disconnect cancellation.
- **Native outbound HTTP (`packages/tofu-front-rs/host/src/routes/http_client.rs`)**:
  All outbound `http://`/`https://` buffered and SSE calls use native async
  `reqwest::Client` over `rustls` + system CA roots (`rustls-platform-verifier`),
  with SSRF guards, zero subprocess spawns, and zero credential exposure in argv.
- **WebSocket push, licensing & desktop domain (`packages/tofu-front-rs/host/src/{push,licensing,desktop_domain}/`, `control_rpc.rs`)**:
  `/api/push` upgrades authenticated principals onto the in-process `PushHub`,
  routes owner-scoped invalidation hints, and serves allowlisted control-RPC
  methods (`contracts/control_rpc_v1.yaml`) with bounded cancellation and joined
  worker teardown.

### Resident execution & in-process domain tools (`tofu-server`, `tofu-core-rs`, `tofu-tasks`, `tofu-runtime`)

- **Execution session & rounds (`packages/tofu-core-rs/src/engine/session.rs`)**:
  Runs each accepted task on an OS thread through provider streaming
  (`ResilientStreamingProvider` over `rustls`), tool admission and parallel/ordered
  scheduling, tool-effect intents, checkpoints, compaction admission, and durable
  settlement over `StorageV2DurableStore` + `LiveProjection`.
- **Replacement admission (`packages/tofu-server/src/execution_host/host.rs`)**:
  A settled attempt remains visible and a repeat Start for that attempt
  returns a duplicate receipt while a replacement is being prepared. The
  host replaces the receipt only after the new worker is created. Request
  refusal, launcher preparation failure, and thread creation failure
  therefore leave the preceding receipt available within its retention window.
- **In-process domain tools (`packages/tofu-core-rs/src/engine/tools/domain_cli.rs` & `packages/tofu-core-rs/src/tools_catalog/`)**:
  Pure-Rust domain crates (`project`, `browser`, `channels-router`,
  `knowledge-studio`, `media-studio`, `paper`, `research`, `orchestration`,
  `memory`, `scheduler`, `runtime-ops`, `compaction`, `oauth`, `model-routing`,
  plus in-crate `tools_catalog`) execute **directly in-process** against
  Mutex-guarded RPC state — zero subprocess spawn and zero stdio pipe roundtrip.
  Only explicitly external adapters or test overrides use JSON-lines stdio workers.
- **Task control & stop fences**: Both storage authorities enforce an atomic
  conversation startup Stop fence before Turn creation and worker entry. Live
  `POST /api/v4/tasks/{id}/abort`, `POST /api/v4/chat/interrupt-command/{task_id}`,
  and `POST /api/v4/chat/background-command/{task_id}` coordinate through
  owner/task/round/call-scoped tokens; backgrounded commands stay under server
  shutdown supervision.
- **Headless execution kernel, process reaping, instant diagnostics & grammar-safe schemas (`packages/tofu-core-rs/`)**:
  - Managed foreground subprocesses (`packages/tofu-core-rs/src/engine/tools/command.rs`)
    and stateful Unix PTY sessions (`packages/tofu-core-rs/src/engine/tools/pty_session.rs`)
    spawn via a process-lifetime spawner thread with `setsid()`, Linux
    `PR_SET_PDEATHSIG(SIGKILL)`, `oom_score_adj=1000`, `os_sandbox`, and RAII
    `ProcessGroupReaperGuard` (`SIGTERM -> SIGKILL` over the entire process
    group and session tree on completion, cancel, timeout, or drop), eliminating
    orphaned test/build subtrees while keeping `ToolProfile::MinimalCoding`
    Turn-1 wire schemas unchanged.
  - Zero-cold-start post-edit diagnostics trigger non-blocking LSP warm-up on
    the first `read_file` (`packages/tofu-core-rs/src/engine/tools/fs_ops.rs`)
    and combine warm LSP diagnostics with an in-process sub-millisecond lexical/structural
    syntax checker (`packages/tofu-core-rs/src/engine/tools/ast_parser.rs`) plus
    isolated native scripting fallbacks (`packages/tofu-core-rs/src/engine/tools/lsp.rs`,
    `packages/tofu-core-rs/src/engine/tools/mod.rs`).
  - Provider wire schema compilation (`packages/tofu-core-rs/src/schema.rs`)
    runs a cycle-safe `$defs`/`definitions`/`$ref` inline expander
    (`inline_schema_defs`, `sanitize_wire_tools`,
    `sanitize_structured_output_schema`, `sanitize_response_format`) so strict
    upstream grammar converters never receive `$defs`, `definitions`, `$ref`, or
    unsupported schema meta-fields.
- **Shared primitives**: `packages/tofu-tasks/` holds stateless task helpers
  (segments, compaction payloads, snapshot replay, wire inspector, mode identity).
  `packages/tofu-runtime/` provides native checkpoint journals, lease control,
  goal handoff, and session/task terminal fence primitives shared by `tofu-db`
  and `tofu-sql-authority`.

### Storage authorities & search (`tofu-db`, `tofu-sql-authority`, `tofu-storage-client`, `tofu-harness-index`)

- **Personal default (`packages/tofu-db/`)**: Pure-Rust `storage.v2` authority
  with alternating checksummed `CONTROL` slots, buffered WAL barrier worker,
  deferred write overlay + background drain driver, prefix-coded COW B+Tree
  entity pages, **native gram-posting search projection**
  (`packages/tofu-db/src/turn_search_projection.rs`,
  `packages/tofu-db/src/turn_search_posting_codec.rs`), certified O(delta)
  context continuations, online GC and backup, logical outbox relay, and crash
  recovery. Zero `libtofu_db.so` C-ABI bridge and zero transitive `tofu-db`
  dependency in client crates. Every semantic mutation compiles into a bounded,
  owner-scoped **Transaction IR** split across 9 domain modules under
  `packages/tofu-db/src/transaction_ir/{prepare,validate}/` (`billing_accounts`,
  `conversations`, `entities_streams`, `knowledge_paper`, `orchestration_workers`,
  `platform_runtime`, `turn_runtime`, `turns`, `workspace_project`).
- **SQL sidecar (`packages/tofu-sql-authority/`)**: Implements the same semantic
  contract (`storage.v1`) for explicit SQLite override
  (`TOFU_PERSONAL_STORAGE_BACKEND=sqlite`) and distributed multi-user PostgreSQL
  deployments. Application layers never open database files directly.
- **Standalone hybrid search library (`packages/tofu-harness-index/`)**:
  Standalone zero-unsafe (`#![forbid(unsafe_code)]`) library crate in the
  workspace providing transactional COW-KV Unicode/CJK Okapi BM25 + pure-Rust
  HNSW vector ANN + RRF (independent of TofuDB's native gram-posting search
  projection).

### Unified Cargo workspace & contract codegen

- **One root Cargo workspace**: `Cargo.toml` + single `Cargo.lock` cover all
  **42 first-party crates** (41 under `packages/` + `plugins/tofu-trading`),
  excluding only `data` and `.tofu`. See [`docs/MONOREPO.md`](MONOREPO.md) and
  [`docs/CRATE_STRUCTURE.md`](CRATE_STRUCTURE.md).
- **Contract generation (`packages/tofu-xtask/`)**: Machine-readable contracts
  under `contracts/` (`api_v1.yaml`, `api_v4.yaml`, `events_v1.json`,
  `storage_v2.json`, `storage_operations_v1.json`, `conversation_sync_v3.yaml`,
  and domain schemas) generate checked-in artifacts across `tofu-contracts`,
  crate-local `generated_*.rs` modules, TypeScript (`frontend/`, `clients/typescript/`),
  Kotlin (`android/`), Swift (`ios/`), C headers, and JSON fixtures. `make contracts-check`
  verifies zero drift.

## Layers and dependency direction

| Layer | Owners | May depend on |
|---|---|---|
| Delivery | `frontend/src/`, `clients/typescript/`, `android/`, `ios/`, `browser_extension/` | Generated contracts, HTTP/SSE/WS API |
| Front door & access | `packages/tofu-front-rs/host/` (including `src/push/`, `src/licensing/`, `src/desktop_domain/`) | `tofu-contracts`, domain crates, storage & execution ports |
| Server composition | `packages/tofu-server/` (including `src/execution_host/`) | Front door, storage client, core engine, lifecycle ports |
| Execution & domain | `packages/tofu-core-rs/` (including `src/tools_catalog/`), `packages/tofu-tasks/`, `packages/tofu-runtime/`, domain crates under `packages/` | Domain contracts, semantic storage client, provider/tool ports |
| Persistence & search | `packages/tofu-storage-client/`, `packages/tofu-db/`, `packages/tofu-sql-authority/`, `packages/tofu-harness-index/` | Storage contracts (`tofu-contracts`), WAL/B+Tree/SQL backends only |
| Operations & tooling | `packages/tofu-cli/`, `packages/tofu-manager/`, `packages/tofu-xtask/`, `packages/tofu-runtime-ops/` | Public service, build, and storage ports |

Dependencies point downward. Lower layers never import routes or browser owners.
Core crates never import optional plugins (`plugins/tofu-trading/` is composed
through declared ports and stores durable state only in `tofu.trading`).

## Request, identity, and conversation lifecycles

### Request lifecycle

```text
HTTP request
  → request ID / AuthGate (authz.rs + storage_auth.rs)
  → O(1) prefix dispatcher (routes/dispatcher.rs)
  → schema decode & bounded body collection
  → owner-scoped domain logic / StorageV2Client semantic op
  → single selected authority transaction (tofu-db | tofu-sql-authority)
  → typed JSON / SSE stream / RFC 7807 error envelope
```

### Identity boundary

Public accounts (`account_user_id`, opaque string for login/admin/billing) and
repository owners (`owner_user_id`, positive integer scoping repositories,
tasks, events, caches, and devices) are distinct types carried on `AuthContext`
and never coerced into one another. Remote device bridges use owner-scoped
`agents:bridge` credentials; there is no shared deployment secret. See
[`docs/IDENTITY.md`](IDENTITY.md) and `contracts/identity_v1.yaml`.

### Conversation lifecycle (sync v3)

```text
API mutation / native-turn start
  → atomic turn / attempt / change transaction (tofu-db | tofu-sql-authority)
  → commit acknowledgement + wake hint (ConversationWakeBroker / PushHub)
  → conversation SSE stream (/api/v4/conversations/{id}/events)
  → browser Turn reducer (frontend/src/core/conversation-sync.ts) → UI projection
```

Push and cross-tab events only invalidate; snapshots carry revision, settings,
turns, attempts, and replay cursor (`contracts/conversation_sync_v3.yaml`).
Header delete/restore/clone follow `contracts/conversation_lifecycle_v1.yaml`.

### Unified cross-cutting chassis primitives (`tofu-bytes-util`, `tofu-contracts`, `tofu-core-utils`, `tofu-process-identity`)

- **Problem**: Six cross-cutting mechanisms had grown duplicated ad-hoc implementations
  across crates: bounded command IDs / secret redaction / UTF-8 truncation,
  untyped `attempt["config"]` JSON bags, non-session LLM bypasses missing
  `SupplyHealthAuthority` / `OAuthTokenManager`, split external-CLI health &
  Swarm failover, duplicated `Retry-After` / external polling & `worker_job.defer`
  builders, and per-caller subprocess timeouts without Unix `-pgid` reaping.
- **Decision**: Consolidate each mechanism into one existing workspace crate with
  zero new crate bloat and zero `Cargo.lock` churn:
  - `tofu-bytes-util` (`fs_safe` `O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC` bounded
    readers and atomic temp-write + fsync/dir-sync publishers, `http1` RFC 9112
    bounded HTTP/1.1 framing and chunked decoding, `command_id`, `redact`,
    `civil` UTC/ISO-8601/HTTP-date/`Retry-After` parsing, strict `decode_hex*`,
    `is_truthy_env_value`, `strip_exe_suffix`, streaming `sha256_reader`/`sha256_file`,
    `posix_normpath`, `py_round`, `py_str_repr`, `format_commas_*`,
    `expand_icase_pattern`, and UTF-8 prefix/tail/boundary truncation)
  - `tofu-contracts` (`rpc_error::RpcError` canonical structured error envelope
    with flat domain extensions, `turn_segments` canonical Turn execution-batching
    and round-segment assembly shared by `tofu-db`, `tofu-sql-authority`, and
    `tofu-tasks`, `usage` canonical cache-convention classifier fixing OpenAI
    Responses / Codex inclusive cached-token accounting across billing, pricing,
    orchestration, OAuth, and core utils; `py_compat` `py_eq`/`py_truthy`/`strict_int`/
    `py_json_dumps`/`sort_json_value`)
  - `tofu-turn-lifecycle::supervision` (shared turn error, assistant summary,
    and worker job lease expiry helpers shared by core engine and front host)
  - `contracts/execution_spec_v1.schema.json` → `tofu-contracts::generated_execution_spec`
    + `tofu-core-rs::engine::execution_spec` (single camelCase/snake_case normalizer
    and successor/failover key sanitizer)
  - `tofu-core-rs::engine::supply_broker::invoke_text_with_failover`,
    `engine::serve::external_runtime`, `engine::tool_output_budget`,
    `engine::serve::durable_wake`, and `engine::json_extract` (balanced JSON
    extraction and trailing-comma repair)
  - `tofu-core-utils::fernet` (audited `aes`/`hmac`/`ring` OS-CSPRNG Fernet
    encryption with constant-time verification), `tofu-core-utils::network_auth::sync_http`
    (shared egress-governed blocking HTTP client), and `tofu-core-utils::resilient_http`
    (RFC 9110 `Retry-After` delegated to `tofu-bytes-util::civil` + shared-ladder
    async poll driver)
  - `tofu-front-host::routes::{wire_helpers,envelopes}` (shared RFC 9110
    `header_has_token`, `QueryParams`, no-panic `redirect_see_other`, and
    logging `parse_upstream_json_lossy`) and `routes::channels::bridge_common`
    (non-JSON/HTML proxy responses always classify as `Unavailable`, never false
    `AuthFailed`; shared `ExpiringTokenCache` and unified `InboundMessage::from_normalized`)
  - `tofu-process-identity::exec` (Unix `process_group(0)` / `-pgid` reaping
    with detached-grandchild pipe protection, re-exported via `tofu-manager::process_exec`)
  - `frontend/src/core/{value-guards,clipboard,world-visibility}.ts`,
    `frontend/src/core/browser-storage.ts::readBrowserStorageJson`,
    `frontend/src/api/errors.ts::errorMessage`,
    `frontend/src/conversation/presentation/tool-payload-values.ts`,
    `frontend/src/features/feature-context.ts`, and
    `frontend/src/ui/lit.ts::safeLitRender` (shared crash-free TS guards, feature
    registry/i18n/error helpers, and UI primitives without pulling `lit-html` into
    the eager `main.ts` bundle)
- **Alternatives rejected**: Introducing six tiny new workspace crates (rejected:
  inflates crate graph & lockfile churn without improving ownership boundaries);
  adding magic retry/truncation tuning knobs (rejected: violates Standing Principle 5).

## Frontend delivery

Domain UI logic is TypeScript under `frontend/src/`. Retained shell sections
live in `frontend/src/runtime/sections/` and styles in `frontend/src/styles/`;
generators emit `frontend/src/runtime/app-runtime.js` and `static/*.css`, which
are never hand-edited. See [`docs/FRONTEND_ARCHITECTURE.md`](FRONTEND_ARCHITECTURE.md).

## Domain ownership map

| Change | First authority to inspect |
|---|---|
| Boot, process lifecycle, shutdown | [`modules/infra_runtime.md`](modules/infra_runtime.md) |
| HTTP, auth, providers, billing | [`modules/auth_providers_billing.md`](modules/auth_providers_billing.md) |
| Conversations and project state | [`modules/conversations_project_brain.md`](modules/conversations_project_brain.md) |
| Tasks, agents, orchestration | [`modules/task_engine.md`](modules/task_engine.md), [`modules/orchestration_dag.md`](modules/orchestration_dag.md) |
| Model dispatch and streaming | [`modules/llm_io.md`](modules/llm_io.md) |
| Tools, browser, MCP | [`modules/tools_execution.md`](modules/tools_execution.md) |
| Context, memory, compaction | [`modules/context_engineering.md`](modules/context_engineering.md) |
| Storage authorities & durability | [`modules/data_tier.md`](modules/data_tier.md), [`STORAGE.md`](STORAGE.md), [`STORAGE_TOFUDB.md`](STORAGE_TOFUDB.md) |
| Papers, media, knowledge | [`modules/ingest_media.md`](modules/ingest_media.md), [`modules/production.md`](modules/production.md) |
| Scheduling and operations | [`modules/scheduling_ops.md`](modules/scheduling_ops.md) |
| External APIs, channels, devices | [`modules/integrations_api.md`](modules/integrations_api.md), [`modules/remote_execution.md`](modules/remote_execution.md) |
| Proof bundles | [`modules/proof.md`](modules/proof.md) |

## Adding a capability

1. Locate the existing domain owner via [`docs/PACKAGE_MAP.md`](PACKAGE_MAP.md).
2. Extend or add the machine-readable contract under `contracts/` first.
3. Implement owner-scoped domain logic and semantic storage operations.
4. Run `make contracts` to regenerate Rust/TS/client consumers (never hand-edit).
5. Test success, failure, cancellation, idempotency, owner isolation, and rollback.
6. Update the owning authority doc and delete any superseded plan.

## Verification

Climb the test ladder from [`docs/TESTING_STRATEGY.md`](TESTING_STRATEGY.md):

```bash
cargo test --locked --offline -p <crate>   # smallest focused crate suite
make test                                  # fast core workspace suites
make test-api                              # front-host + composed tofu-server
make test-storage                          # tofu-db + tofu-sql-authority
make test-frontend                         # frontend contract checks + Vitest
make ci                                    # fmt, locks, maps, docs, contracts (153 files), full workspace
```
