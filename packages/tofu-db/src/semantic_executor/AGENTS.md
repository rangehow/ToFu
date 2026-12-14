# `tofu-db` Semantic Executor (`src/semantic_executor/`)

Parent crate guide: [`../../AGENTS.md`](../../AGENTS.md).

## Scope & boundaries

Owns default-deny compilation of admitted `storage.v2` semantic operations into
bounded, owner-scoped `TransactionIr` programs executed by `../transaction_ir/`
against TofuDB's physical authority (`docs/STORAGE_TOFUDB.md`).

- **Owns**: payload validation & deterministic validation fences, owner-identity
  binding, canonical request digests & idempotency receipts, logical outbox
  effect wiring, Turn/conversation/domain IR compilation, and native search
  request dispatch.
- **Does not own**: wire framing/authentication (`../server.rs`, `../semantic.rs`),
  Transaction IR interpretation (`../transaction_ir/`), or B+Tree/WAL mechanics
  (`../engine.rs`, `../authority.rs`).

## Key entry points (1-hop map)

- `mod.rs` — top-level operation router dispatching `AdmittedRequest` against
  `generated_tofudb_ir::EXECUTABLE_STORAGE_OPERATIONS` into `TransactionIr`
  or search execution; mounts `../semantic_project_dispatch.rs` and
  `../semantic_search_backfill*.rs`.
- `validate.rs` — owner-ID extraction, canonical JSON & SHA-256 request digests,
  command-effect/outbox builders, deterministic attempt/branch IDs, and
  normalized Turn projection helpers.
- `error.rs` — `SemanticExecutionError` (`InvalidPayload`, compile-time-literal
  `validation_fence`, `conflict_fence`, `integrity_failure`, `COMMAND_ID_REUSED`).
- `search.rs` — `execute_search_admitted_request` bridging conversation search
  queries to `../turn_search_projection.rs`.
- `compile_conversation.rs` — conversation CRUD, clone, compaction archive,
  desktop preference, and event-stream IR compilers.
- `compile_turn.rs` — Turn append/edit/branch/attempt/settlement/ledger/context
  IR compilers.
- `compile_domains/` — decomposed per-domain IR compilers (17 modules):
  - `mod.rs` (domain re-exports), `artifact.rs`, `billing.rs`,
    `coordination.rs` (coordinator report, integration workspace, orchestration,
    queue, router report notice, swarm), `identity.rs` (credential, tenant user),
    `knowledge_archive.rs`, `model_provider.rs` (invocation, continuation,
    model routing, provider), `paper.rs` (paper, artifact, build artifact,
    document, library, podcast), `platform.rs` (browser site observation,
    rate limit, receipt prune, system), `projects_plugins.rs` (log aggregate,
    plugin, project brain, project relink, recent project), `record.rs` &
    `record_device_channels.rs`, `research.rs`, `scheduler.rs`,
    `task_result.rs`, `timer.rs`, `worker_automation.rs`.

## Core data flow

1. `../semantic.rs` authenticates and admits a request (`AdmittedRequest`).
2. `mod.rs` matches the operation name (default-deny outside
   `EXECUTABLE_STORAGE_OPERATIONS`) and delegates to `compile_turn.rs`,
   `compile_conversation.rs`, `compile_domains/*`, or `search.rs`.
3. Compilers validate payloads with `validate.rs`, build canonical request
   digests and `TransactionIrCommandEffects`, and emit a `TransactionIr` batch
   that `../transaction_ir/` prepares, validates under OCC, and commits atomically.

## Invariants & forbidden zones

- **Default-deny admission**: never compile an operation unlisted in
  `contracts/tofudb_ir_v1.json` (`../generated_tofudb_ir.rs`).
- **All durable effects flow through `TransactionIr`**: compilers stay pure and
  never mutate `AuthorityDatabase` directly (read-only search uses `search.rs`).
- **Deterministic fences & digests**: validation fence messages use compile-time
  literals; canonical JSON digests preserve exact idempotency parity with SQL.
- **Explicit owner scoping**: every key and receipt binds `owner_user_id` from
  the admitted request; never default or cross-scope owners.

## Verification

```sh
cargo test --locked --offline -p tofu-db --lib semantic_executor
make test-tofudb
make contracts-check
```
