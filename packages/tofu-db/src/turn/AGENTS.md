# `tofu-db` Turn Authority & Projections (`src/turn/`)

Parent crate guide: [`../../AGENTS.md`](../../AGENTS.md).
Nested guides: [`execution_frame/AGENTS.md`](execution_frame/AGENTS.md),
[`model_context/AGENTS.md`](model_context/AGENTS.md).

## Scope & boundaries

Owns TofuDB's canonical owner-scoped Turn authority, ordered transcript/lane
indexes, attempt lifecycle, unified context ledger adapter, bounded projection
paging, and model-context frontier reads.

- **Owns**: Turn & attempt entity keys/indexes, Turn CRUD & lifecycle mutations,
  attempt event bounds & retirement, execution-frame witnesses, context ledger
  storage (`LedgerStore`), slim/paged projection reads, text-tail appends,
  usage projections, and model-context frontier certification.
- **Does not own**: WAL/B+Tree engine primitives (`../engine.rs`, `../entity.rs`),
  semantic request compilation (`../semantic_executor/`), or SQLite/Postgres
  Turn ops (`packages/tofu-sql-authority/src/ops/turns/`).

## Key entry points (1-hop map)

- **Core Turn authority**:
  - `mod.rs` — Turn namespace constants, generated IR bounds, and submodule wiring.
  - `keys_and_indexes.rs` — canonical owner-scoped entity/directory/lane keys.
  - `mutations.rs` — atomic Turn append, edit, branch, patch, and deletion writes
    coordinated with `../conversation_header/`.
  - `reads.rs`, `metadata_read.rs`, `metadata_summary.rs`, `snapshot_phase.rs` —
    ordered Turn reads, lightweight metadata summaries, and snapshot phases.
- **Attempts, events & recovery**:
  - `attempts.rs` — attempt creation, active/terminal transitions, and retry caps.
  - `events_and_recovery.rs`, `event_retirement.rs`, `dispatchable_index.rs`,
    `recovery_index.rs`, `sync_attempt_reference.rs` — bounded attempt-event
    storage, retirement/pruning, dispatchable-work index, and crash recovery.
- **Projection, framing & context**:
  - `projection.rs`, `projection_page.rs`, `projection_residency.rs`,
    `projection_slim.rs`, `text_tail.rs`, `usage_projection.rs` — multi-page
    Turn heads (`pagedTurn`), slim sync projections, and O(1) text-tail updates.
  - `execution_frame.rs` + `execution_frame/witness.rs` (`execution_frame/AGENTS.md`) —
    durable `frameWitness` avoiding redundant projection materialization.
  - `model_context.rs` + `model_context/{frontier,sha_state}.rs` (`model_context/AGENTS.md`) —
    streamed v2 context frontier proofs and resumable SHA-256 certificates.
  - `ledger_ops.rs` — `tofu_compaction::context_ledger::LedgerStore` adapter for
    the 8 unified context-ledger operations (`turn.ledger.*`, `turn.compaction.*`,
    `turn.rule_board.mutate`, `turn.frame.fold`).
  - `project_birth.rs` + `project_birth/{file_effects,model_settlement}.rs` —
    atomic project-birth file-effect and model-settlement recording.
- **Generated file**: `agent_machine_tokens.generated.rs` — **never hand-edit**
  (regenerate via `make contracts`).

## Core data flow

1. `../semantic_executor/compile_turn.rs` compiles validated Turn operations
   into `TransactionIr` steps executed by `../transaction_ir/` against `src/turn/`.
2. Mutations update the Turn document (spilling large payloads to blobs),
   conversation header, dispatchable/recovery indexes, search dirty markers, and
   command receipt in one atomic OCC transaction.
3. Reads stream bounded pages (`projection_page.rs`, `model_context.rs`) or
   reuse verified `execution_frame::witness` facts without loading whole histories.

## Invariants & forbidden zones

- **Atomic header + receipt coupling**: Turn lane allocation, ordered indexes,
  search invalidation, and command receipts commit in the same `AuthorityTransaction`.
- **Witness soundness**: any text-tail, lifecycle, or normalizer-visible change
  must invalidate or refresh `frameWitness` before fast-path reuse.
- **Pure-read context compilation**: `ledger_ops.rs` compilation stays read-only;
  seals preserve `StaleCasRejected` CAS semantics.
- **Never hand-edit** `agent_machine_tokens.generated.rs`.

## Verification

```sh
cargo test --locked --offline -p tofu-db --lib turn
make test-tofudb
make contracts-check
```
