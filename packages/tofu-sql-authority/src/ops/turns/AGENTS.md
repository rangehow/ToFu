# SQL Authority Turn Operations (`packages/tofu-sql-authority/src/ops/turns/`)

Parent guide: [`../AGENTS.md`](../AGENTS.md). Authority spec: [`docs/STORAGE.md`](../../../../../../docs/STORAGE.md).

## Scope

Implements the `turn.*`, `turn.attempt.*`, `turn.event.*`, `turn.sync.*`,
`turn.steer.*`, and `turn.recover` semantic storage operations for SQLite and
PostgreSQL with exact parity against `packages/tofu-db/`.

## Invariants

- All queries and mutations remain strictly dialect-neutral (SQLite + PostgreSQL)
  and owner/tenant scoped.
- Steer commits, Stop fences, and attempt terminal fences must match
  `contracts/storage_operations_v1.json` and `packages/tofu-runtime/` semantics.

## Verification

```sh
cargo test --locked --offline -p tofu-sql-authority turns
make test-sql-authority
```
