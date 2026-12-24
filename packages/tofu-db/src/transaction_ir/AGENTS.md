# TofuDB Transaction IR (`packages/tofu-db/src/transaction_ir/`)

Parent guide: [`../../AGENTS.md`](../../AGENTS.md). Sibling: [`../semantic_executor/AGENTS.md`](../semantic_executor/AGENTS.md).

## Scope

Every semantic mutation in `tofu-db` compiles into a bounded, owner-scoped
Transaction IR whose **prepare** (read-set & conflict check) and **validate**
(invariant verification before WAL commit) stages are split cleanly across 9
domain modules:

- `prepare/` & `validate/`:
  - `billing_accounts.rs`
  - `conversations.rs`
  - `entities_streams.rs`
  - `knowledge_paper.rs`
  - `orchestration_workers.rs`
  - `platform_runtime.rs`
  - `turn_runtime.rs`
  - `turns.rs`
  - `workspace_project.rs`
- Shared plumbing: `mod.rs`, `types.rs`, `helpers.rs`, `response.rs`.

## Invariants

- Never add an unowned variant: every new IR op updates `types.rs`, its owning
  `prepare/<domain>.rs`, `validate/<domain>.rs`, and `response.rs` together.
- Keep `worker_job.heartbeat` OCC read sets decoupled from `turn.event.record*`
  so heartbeats never cause `database_conflict` on active turns.

## Verification

```sh
cargo test --locked --offline -p tofu-db --lib transaction_ir::
make test-tofudb
```
