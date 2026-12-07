# Rust SQL authority guidance (`tofu-sql-authority`)

## Scope

`packages/tofu-sql-authority/` (binary `tofu-sql-authority`, unified root Cargo
workspace member) is Tofu's sole SQL storage authority (`storage.v1`), backing
explicit SQLite overrides (`TOFU_PERSONAL_STORAGE_BACKEND=sqlite`) and
distributed multi-user PostgreSQL deployments behind the shared semantic
contract (`contracts/storage_operations_v1.json`,
`contracts/sql_authority_schema_v1.json`). Backend selection and operational
boundaries live in `docs/STORAGE.md`.

`tofu-manager` discovers `tofu-sql-authority` from the unified build output
(`target/release/tofu-sql-authority`) or `PATH` when SQL storage is configured.
Only test fixtures read `TOFU_TEST_SQL_AUTHORITY_BIN`; production launchers
ignore it.

## Implementation rules

- Domain handlers live under `src/ops/` (one module/directory per storage
  domain). Register every operation with its exact catalog kind, receipt policy,
  and timeout from `contracts/storage_operations_v1.json` (enforced by
  `catalog_tests`).
- Operations owned end-to-end by native TofuDB are declared in
  `ops::NATIVE_ONLY_OPERATIONS` with their owning doc (`catalog_tests` holds
  both sides exact); the unified context ledger (`turn.ledger.*`,
  `turn.compaction.*`, `turn.frame.fold`, `turn.rule_board.mutate`) is the
  current native-only set (`docs/CONTEXT_COMPACTION.md`). Never use it to hide
  an unimplemented SQL operation.
- Preserve exact SQL DDL, parameter ordering, `ORDER BY`/`LIMIT` placement,
  validation order, error codes/messages, and JSON wire types across SQLite and
  PostgreSQL (`src/payload.rs`, `src/json.rs`, `src/codec.rs`, `src/session.rs`).
- Wall clock timestamps are integer milliseconds; worker leases go through
  `session.worker_lease_authority()`. Preserve all `faults::inject_once` hooks.
- Never weaken durability: commands run in `BEGIN IMMEDIATE` (or equivalent
  serializable/transactional isolation); failures roll back before error
  classification, and command receipts commit in the same transaction.

## Verification

```sh
# Focused crate suite (unified root workspace)
cargo test --locked --offline -p tofu-sql-authority
make test-sql-authority

# Production release binary & source-bound wire proof
cargo build --locked --release -p tofu-sql-authority --bin tofu-sql-authority
make test-source-bound

# Formatting & lints
cargo fmt -p tofu-sql-authority -- --check
cargo clippy --locked --offline -p tofu-sql-authority --all-targets -- -D warnings
```

Follow `docs/RUST_BUILDS.md` for local offline verification and source-bound
provenance rules.
