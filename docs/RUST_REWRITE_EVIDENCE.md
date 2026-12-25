# Rust rewrite: current evidence and boundaries

> **Status (2026-12-07): complete for the application runtime.** The Python
> application, its test oracle and its build tooling were removed on 2026-12-04.
> The phased migration narrative, measurements and defeated alternatives are in
> Git history; this page keeps only the current boundaries and the evidence that
> still governs changes.

## Current owners

| Concern | Owner |
|---|---|
| Serving process | `packages/tofu-server/` |
| HTTP/SSE/WS front door | `packages/tofu-front-rs/host/` (including `src/push/`) |
| Resident task execution | `packages/tofu-server/src/execution_host/` |
| Agent rounds, tools, settlement | `packages/tofu-core-rs/src/engine/` |
| Native storage | `packages/tofu-db/` |
| SQL authority | `packages/tofu-sql-authority/` |
| Storage transport | `packages/tofu-storage-client/` |
| Lifecycle and operator CLI | `packages/tofu-manager/`, `packages/tofu-cli/` |
| Contracts and generators | `contracts/`, `packages/tofu-contracts/`, `packages/tofu-xtask/` |

[`PACKAGE_MAP.md`](PACKAGE_MAP.md) lists every first-party crate and its
verification command. [`ARCHITECTURE.md`](ARCHITECTURE.md) owns process and
dependency boundaries. [`MONOREPO.md`](MONOREPO.md) owns release and migration
policy.

## Route coverage

`packages/tofu-front-rs/host` is the current `/api/v4` owner.
`packages/tofu-front-rs/host/tests/native_routes_wave7.rs::audit_endpoint_coverage_inventory` walks
`contracts/api_endpoint_index_v1.json` and asserts every documented v4 endpoint
answers natively: `native==total_v4` (currently `739/739`, 306 reads and 433
writes), `claimed_none=0`, `unmigrated=0`. Live-runtime-only actions return a
typed `409`/`503` conflict instead of falling through to a missing upstream.

## Evidence rules

- A Rust path is promoted only with the same authorization, cancellation,
  error, durability and recovery behavior as the domain contract.
- A source rewrite alone is not performance evidence. Record latency, CPU,
  allocation/residency and startup/install cost for the same work, including
  adverse and fragmented cases.
- Component measurements justify component decisions; default application
  cutover needs end-to-end evidence.
- A failed or adverse candidate stays recorded and is not hidden by an
  aggregate throughput number.
- Do not reintroduce a Python backend or a second state authority. Python
  remains allowed only for behavioral oracles, fixtures, generators and build
  tooling that verify or derive a Rust path, and every such exception is named.

## Cross-layer tool presentation contract

The streaming tool-round chain has exactly one owner per hop; a second copy
of any hop drifts (the resident `LiveProjection` in
`packages/tofu-core-rs/src/engine/serve/adapters.rs` is the only Turn
projection — process recovery reuses it, never a stripped sibling):

- Producer (`engine/session.rs`): every `tool_start`/`tool_complete` carries
  `toolCallId`, serialized `toolArgs`, a bounded display `query`
  (`tool_display_query`), `roundNum`, and zero-based `llmRound`. ReadOnly
  tools emit no `tool_effect` settlement, so `tool_complete` alone must
  settle their row.
- Gateway (`engine/tools/mod.rs`): `execute` children execute in-process but
  publish `tool_start`/`tool_complete` through the session live channel with
  `parentToolCallId`; JS programs additionally publish the synthetic parent
  (`_programSynthetic`/`_programCallId`, no `toolCallId`). A child that runs
  without publishing is invisible downstream by construction.
- Projection (`serve/adapters.rs`): rows are built and merged by the
  `TOOL_PRESENTATION_FIELDS` whitelist — never a per-branch hand-picked
  subset — and synthetic parents only merge with synthetic rows. After
  initialization, non-terminal lifecycle events emit O(1) incremental
  `projection_patch` operations (empty patches for no-op lifecycle events,
  single-field `["usage"]` sets for `round_usage`, `append_text` for `delta`
  via `text_tail`, and field-level `toolRounds` + affected `segments` patches
  with `projection_segments_stable: true` for tool/program/reset transitions)
  instead of whole-document replacements. Storage authorities wake
  `conversation_watch` atomically inside `turn.event.record`, so the resident
  engine binds `NullEventSink` rather than writing duplicate wake records.
- ACP / external-runtime ingress (`tofu-agent-runtime/src/acp.rs`,
  `engine/serve/antigravity.rs`, `engine/serve/external_mcp_bridge.rs`):
  `tool_call`/`tool_call_update` forward the update kind, `rawInput`,
  `rawOutput`, and content blocks. `antigravity.rs` merges sparse updates by
  `toolCallId`, so interleaved calls and missing fields/content keep the real
  tool name, serialized `toolArgs`, canonical display `query` (never a
  title-only `$` prompt), and recorded result; a reused call ID starts a fresh
  occurrence with a new round and clears prior state, and completed state is
  cleared at round boundaries. The live projection removes stale result
  fields when a reused `toolCallId` restarts. External and MCP-bridge events
  project serialized `toolArgs` and canonical display `query`, and terminal
  events carry recorded output text (including an explicit empty result when
  content is missing).
- Live publication (`engine/ports.rs` `RedactingEventSink`, installed by
  `engine/session.rs::run_with_runtime`): every event forwarded to a live
  `EventSink` is redacted against the task owner's known-credential set, so
  `tool_start`/`tool_result`/`tool_complete`/`tool_progress` `query`,
  `toolArgs`, and `results` never expose a known credential. Real execution
  arguments are untouched, and `NullEventSink` skips the scan because it
  discards events. The `tool_progress` contract carries optional `toolArgs`
  and `title`, so ACP progress frames are not silently dropped by admission.
- Frontend: batch shells hide only when classified from preserved
  `toolArgs` (`execution-gateway.ts`, shared by the retained runtime
  sections); unknown/unclassifiable rows stay visible.

Any change to engine tool events, the gateway, the projection, or frontend
tool-round classification must run `make test-tool-presentation-contract`:
real session events (no hand-written mocks) through the real projection into
the frontend fixture test. Per-layer unit tests alone do not cover the hops.

Housekeeping invariants: land work from worktrees, not the shared checkout;
`git worktree prune` removes only entries whose directories are already
gone; orphan test engines (parent PID 1, scratch storage configs) may be
killed, but the manager-owned engine (`--manager-pid`) and the `tofu-db`
authority process must never be touched.

## Native read-only import tranche: source-only admission boundary

The read-only import path admits a source snapshot without granting write or
publication authority. Import evidence names the source revision and content
fingerprint; a target write remains a separate owner decision. The Rust owner
is the storage import/migration code under `packages/tofu-db/` and
`packages/tofu-sql-authority/`.

## Bounded document-worker source map and local comparison bridge

A document worker's source map is bounded to the accepted source snapshot.
The local comparison bridge records the input/output pair and the comparison
result; it does not become an alternate document renderer. The Rust owners are
`packages/tofu-paper/`, `packages/tofu-paper/src/build_runner/` and
`packages/tofu-research/`; golden inputs live under `tests/fixtures/`.

## Verification

```sh
make package-map-check
make docs-paths-check
make contracts-check
cargo test --locked --offline -p tofu-core-rs
make test-full
```

A change that claims a performance improvement also retains its measurement
inputs and command, not only a summary number.
