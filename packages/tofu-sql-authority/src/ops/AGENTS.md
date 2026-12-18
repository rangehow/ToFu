# `tofu-sql-authority` Semantic Operation Handlers (`src/ops/`)

Parent crate guide: [`../../AGENTS.md`](../../AGENTS.md).

## Scope & boundaries

Owns the SQL (`storage.v1`) implementations of Tofu's semantic storage operation
catalog (`contracts/storage_operations_v1.json`) across both SQLite and
PostgreSQL backends.

- **Owns**: `operation_registry` (`OperationSpec` kind, receipt policy, timeout,
  optional `After` post-commit hook), `NATIVE_ONLY_OPERATIONS` declaration, and
  every domain's SQL query/command/maintenance handler.
- **Does not own**: wire framing/server loop (`../server.rs`), SQLite/Postgres
  session drivers (`../session.rs`, `../pg_backend.rs`), deep-clean maintenance
  (`../maintenance_deep_clean/`), or TofuDB Transaction IR (`packages/tofu-db/src/semantic_executor/`).

## Key entry points (1-hop map)

- `mod.rs` — `Kind` (`Query`/`Command`/`Maintenance`), `OperationSpec`,
  `operation_registry()`, `NATIVE_ONLY_OPERATIONS`, and `unported_operations()`.
- **Core & conversation/turn domains**:
  - `core.rs` + `core/` (`codecs`, `events`, `invocations`, `project`, `py`,
    `records.rs` + `records/{discovery_birth,discovery_publication,ideate_map,survey_map,worker_assignments}.rs`).
  - `conversations.rs` + `conversations/` (7 modules: `clone`, `diagnostic`,
    `legacy`, `portable_import`, `search`, `support`, `usage`). Clone and
    import use `turns::projection_with_stable_segments` for wire normalization.
  - `turns.rs` + `turns/` (28 modules: `core`, `read`, `write`, `head`, `branch`,
    `lifecycle`, `events`, `segments`, `patch`, `pages`, `visible`,
    `context`, `ledger`, `archives`, `background`, `dispatch`, `worker`, `recover`,
    `replay`, `trace`, `normalize`, `pyjson`, `automation`, `project_birth`,
    `coordinator_board`, `coordinator_deadline`, `coordinator_report`,
    `router_report_notice`). Validated Turn carriers use `core/events.rs` for the
    same codec, replay validation and read guards as standalone task events.
- **Execution, workflow & scheduling domains**:
  - `archives.rs` + `archives/` (`continuation`, `invocations`,
    `task_result_codec`), `worker_jobs.rs` + `worker_jobs/` (shared process
    liveness in `process.rs`, publication checks in `publication.rs`), `queue.rs`.
  - `workflows.rs` + `workflows/` (8 modules: `definitions`, `goal`, `runs`,
    `swarm`, `swarm_admission`, `swarm_native`, `swarm_teardown`, `text_role`).
  - `automations.rs` + `automations/` (10 modules: `agent`, `approval`,
    `control_flow`, `definitions`, `events`, `py`, `pyjson`, `responsibility`,
    `runs`, `schema`).
  - `scheduler.rs` + `scheduler/{isoformat,manual_delivery,run_history}.rs`,
    `timers.rs` + `timers/py.rs`, `timer_transport.rs`.
- **Product & platform domains**:
  - `artifacts.rs` + `artifacts/{tool_result_query,pyjson,generated_unicode_casefold}.rs`,
    `knowledge.rs` + `knowledge/pytext.rs`, `research.rs` + `research/` (5 modules),
    `paper_artifacts.rs` + `paper_artifacts/contract.rs`, `paper_documents.rs`.
  - `project_brain.rs` + `project_brain/{fold,maintenance,py}.rs`,
    `project_dispatch.rs`, `integration.rs` + `integration/{assignment,file_completion}.rs`.
  - `identity.rs`, `billing.rs`, `providers.rs`, `model_routing.rs`, `plugins.rs`,
    `browser.rs`, `desktop.rs`, `desktop_pairing.rs`, `desktop_device_waits.rs`,
    `observability.rs` + `observability/generated_unicode_simple_fold.rs`.

## Core data flow

1. `server.rs` validates the incoming `storage.v2` frame, resolves the operation
   in `ops::operation_registry()`, and opens a `Session` (`BEGIN IMMEDIATE` for
   commands).
2. The domain handler parses `Payload`, executes dialect-safe SQLite/PostgreSQL
   queries, updates receipts in the same transaction, and returns `OpResult<Value>`.
3. On error, the transaction rolls back before error classification; on commit,
   optional `OperationSpec.after` runs post-commit hooks.

## Invariants & forbidden zones

- **Exact catalog parity**: every operation in `contracts/storage_operations_v1.json`
  must match its `Kind`, `receipt_required`, and timeout (verified by `catalog_tests`).
  Never add unimplemented SQL operations to `NATIVE_ONLY_OPERATIONS`.
- **Dual-backend parity**: keep SQL DDL, bind-parameter ordering, `ORDER BY`/`LIMIT`,
  error codes, and JSON wire shapes identical on SQLite and PostgreSQL.
- **SQL bind ceiling**: batch multi-row `VALUES` strictly within
  `SQL_PROTOCOL_MAX_BIND_PARAMS = 32_766` (PostgreSQL/SQLite protocol limit).
- **Fault injection & wall clock**: preserve all `faults::inject_once` hooks,
  integer-ms timestamps, and `session.worker_lease_authority()`.

## Verification

```sh
cargo test --locked --offline -p tofu-sql-authority
make test-sql-authority
```
