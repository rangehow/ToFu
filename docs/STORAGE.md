# Storage authority

> **Cutover note (2026-12-07):** this authority now names the Rust owners. The
> Python storage stacks were deleted as code on 2026-12-04; their migration
> history remains in Git and
> [`RUST_REWRITE_EVIDENCE.md`](RUST_REWRITE_EVIDENCE.md).

This document owns the durable-data boundary: one selected authority, one
semantic operation vocabulary and one failure taxonomy. It does not own domain
policy above the repository layer.

## One authority

```text
route / application service / worker
  -> owner-scoped repository or semantic operation
  -> StorageClient query | command            (packages/tofu-storage-client/)
  -> selected authority (exclusive process lease)
     -> native storage.v2 -> Rust TofuDB      (packages/tofu-db/)
     OR storage.v1 -> packages/tofu-sql-authority/ -> SQLite / PostgreSQL
```

The application never opens the database directly. The selected authority owns
connections, transactions, schema, maintenance and backend adaptation. A
failure is repaired within the selected backend; the runtime never silently
opens another store, double-writes or falls back to an old SQLite file. A
missing or unhealthy selected authority revokes readiness.

**Default selection.** `TOFU_PERSONAL_STORAGE_BACKEND=tofudb|sqlite` is an
explicit owner override. With no override, an installation whose
`data/tofudb-authority` already holds content selects `tofudb`; a fresh install
also selects `tofudb`. An installation with existing `data/tofu.db` content but
no native authority stays readable/writable on `sqlite` with
`storage_migration_required` until the certified import runs. Changing the
backend key alone never starts an empty native store. Preserve the selected
authority and its data.

`tofu-manager` starts the selected local authority, waits for readiness and
hands the API/resident executor an authenticated connection document. A
distributed PostgreSQL deployment uses an external connection document and
`tofu-sql-authority pg-migrate` for schema setup.

## Settings database panel

Settings → Database reads the selected backend, readiness, migration state and
retention summary through the native configuration routes. It may request the
certified import or a maintenance action; it does not switch the store by
writing a client-side key. The panel never displays a plaintext credential or
an unverified migration as complete.

## Owners and entry points

| Concern | Owner |
|---|---|
| Application-side client, capabilities, deadlines, retry policy | `packages/tofu-storage-client/src/` (`StorageCapabilities` in `semantics.rs`) |
| Native TofuDB engine, transactions, recovery | `packages/tofu-db/src/` |
| Native storage.v2 wire and semantic operations | `packages/tofu-db/src/`, `contracts/storage_v2.json`, `contracts/storage_operations_v1.json` |
| SQL authority server and operation dispatch | `packages/tofu-sql-authority/src/` |
| SQLite/PostgreSQL adaptation | `packages/tofu-sql-authority/src/` |
| Offline import and migration | `packages/tofu-db/src/`, `tofu-sql-authority` migration commands |
| Native engine certification and supervision | `packages/tofu-manager/src/native_engine.rs`, `resident.rs` |
| Backup, restore, verification and maintenance | `packages/tofu-db/src/online_backup.rs`, `verify.rs`; `docs/STORAGE_OPERATIONS.md` |

Protocol and schema versions come from the machine-readable contracts and code
constants, never a separately maintained prose version. A new semantic
operation starts in `contracts/storage_operations_v1.json` and is implemented
by both authorities.

## Commands, queries and idempotency

`query(operation, payload)` is read-only. `command(operation, payload,
command_id)` is one transaction. Operations with non-reconstructible effects
require a command receipt written in that same transaction.

- Same command id + same operation/canonical payload returns the committed
  response.
- Same command id + different operation/payload is `database_conflict` with
  the canonical `command_id was reused for a different request` message.
- A rollback writes neither receipt nor business mutation.
- A read-only refusal or empty lease claim is not receipt-cached.
- A terminal event commit requires a receipt; replay returns the exact committed
  event and model-continuation result.
- Maintenance commands use the low-priority writer lane and bounded batches.

`query_many` pipelines independent reads in one exchange. Each element is
exactly what the corresponding `query` returns, including its own error,
owner scope and handler. A streamed upload is sent alone. A transient failure
or unanswered read is retried through `query` under the same replay policy.

## Conversation data

The authority stores the conversation header, Turn documents, event log,
projections, artifacts and indexes under explicit owner scope. A Turn document
write moves its updated-index row and advances the searchable revision when it
changes searchable fields. Domain code never writes a physical table directly.

## Paged Turn storage

Long Turns are stored as frame-bounded pages under the public Turn. The page
planner is the canonical cost owner; page reads preserve exact replay and
owner/CAS fences. A page write and its projection head move in one transaction.
Retention/compaction never rewrites a page a reader already holds.

## Per-Turn usage projection

Usage and cost are projected from the successful provider response and the
selected price snapshot. A missing price is unknown, not zero. A replay or
continuation carries the original usage; it does not bill a second time.

## Transaction model

### SQLite

The SQLite authority is a single writer over one database file with a process
lease. Read transactions see a committed snapshot; a writer CAS refuses a stale
revision with a typed conflict. The sidecar never opens a second writable
connection to the same root.

### PostgreSQL

PostgreSQL uses the same semantic operations over a pooled connection. Schema
migration is an explicit `pg-migrate` step, not an application-start side
effect. Distributed startup requires the documented preview/read-only mode
until schema readiness is verified.

Both backends implement the full **394/394** authored operation catalog
(`contracts/storage_operations_v1.json`, including `project.coordinator.report.publish`,
`project.coordinator.report.relay`, `task_results.headless_replay_page`,
`tenant.user.patch`, and all 8 unified context-ledger operations via the shared
`tofu-compaction::context_ledger` engine; `NATIVE_ONLY_STORAGE_OPERATIONS` is
empty). Desktop pairing (`packages/tofu-sql-authority/src/ops/desktop_pairing.rs`:
`redeem`, `authorize`, `authorize_device_policy`, `replace`, `detach`) runs
dialect-agnostically on both SQLite and PostgreSQL with transaction-scoped
advisory locks (`session.lock_key`), and `packages/tofu-sql-authority/src/pg_backend.rs`
translates `instr(...)` to PostgreSQL `strpos(CAST(... AS TEXT), CAST(... AS TEXT))`
(verified by dual-backend SQLite + loopback PG wire v3 parity tests in
`packages/tofu-sql-authority/tests/sql_parity_and_postgres.rs`). Backend-specific
SQL stays inside `tofu-sql-authority`.

**Declarative backend capabilities (`StorageCapabilities`).** Consumers derive
transport, watch, health-probe, native-execution, and dialect properties once
from `StorageBackend::capabilities()` (`packages/tofu-storage-client/src/semantics.rs`)
instead of scattering `StorageBackend::*` variant branches. Resident execution
(`tofu-engine serve`) and `NativeExecution` probe PostgreSQL health and
capability flags through the same boundary as SQLite.

**Cross-replica `LISTEN/NOTIFY` wakeups.** On PostgreSQL, wakeable write
transactions (worker queue mutations, task cancellations, conversation sync
changes, and swarm result updates) emit compact `SELECT pg_notify($1, $2)`
payloads on `tofu_authority_wake_v1` inside the committing transaction (chunked
under PostgreSQL's 8000-byte wire limit). Each PostgreSQL `tofu-sql-authority`
instance maintains a dedicated background `LISTEN` connection decoding wire v3
`NotificationResponse` (`'A'`) frames directly into local `WorkerControl`
channels (suppressing self-echoes by replica epoch and reconnecting cleanly on
drop), giving peer replicas instant push wakeups with zero polling.

## Durable worker jobs

A worker job is claimed with a compare-and-swap lease and a fencing token. The
claim receipt is committed; a network retry with the same command id receives
the committed job and token. Every execution boundary revalidates the fence.
An expired lease is recoverable; a live lease cannot be stolen by a second
worker. A terminal settlement is idempotent and preserves the original result.

## Retention and size bounds

Retention is an evict-only policy: caches, replay windows, log/archive
generations and temporary projections may be reclaimed. Durable user state
(conversations, Turns, artifacts, receipts, credentials) is not silently
deleted. Each retained family has an explicit lifecycle owner and a
measurement in `docs/STORAGE_OPERATIONS.md`; no new arbitrary size cap is added
without an external contract or a correctness/liveness reason.

## Failure contract

Storage errors expose a stable code, retryability, retry delay and operation id
without SQL or sensitive parameters. A capacity response produced before
dispatch may carry `request_not_dispatched=true`; absence, false, a string,
EOF or a timeout means execution state is unknown.

Core codes include `database_not_found`, `database_conflict`,
`database_forbidden`, `database_busy`, `database_unavailable`,
`database_timeout`, `database_integrity`, `database_protocol_error`,
`database_internal`, `database_invalid_payload`,
`conversation_authority_conflict`, `storage_payload_too_large` and
`plugin_storage_incompatible`.

An unclassified native engine failure is non-retryable `database_internal` with
a bounded cause. Failures a retry can outlive (authority latch, OS error,
latched WAL failure, stop/restart, index still opening, no-progress write)
remain retryable `database_unavailable`. A replayed CAS race
(`database_conflict`, `turn_projection_stale`, `turn_in_progress`,
`turn_lane_advanced`, `turn_superseded_by_human`) is a concurrency verdict, not
a writer failure; its owner re-reads and replays it.

## Client retry contract

The client retries only classified transient failures, with a bounded backoff
and stable command identity. It does not retry a non-idempotent command with a
new id, and it does not retry an unknown outcome as if it were a fresh write.
Caller Stop and the task deadline retire a retry. A supervised client may ride
a backpressure window for as long as its authority is alive.

## Restart readiness and recovery

Boot recovery freezes its attempt-creation cutoff and drains bounded
`turn.recover` transactions until no eligible work remains. Positive progress
and a strictly decreasing remainder are required; a failure is retryable and
explicit. Recovery settles interruptions and never starts paid model work.
New live tasks stay outside the sweep.

The manager drains the native engine by closing its recorded stdin pipe, then
joins the exact child incarnation. A nonzero exit remains a failed close on
retry. The storage connection document is removed under the service lease only
after a clean shutdown.

**Event-driven storage readiness and drain fences.** To eliminate tight-loop
error storms (`database_unavailable`, `storage.v2 transport closed`) during
planned storage restarts and host shutdown, `execution_host` exposes
`StorageReadinessFence` (`packages/tofu-server/src/execution_host/storage_fence.rs`,
wired into `NativeExecutionHost`, `NativeEnginePortsFactory`, and
`DispatchLeasePulse` in `packages/tofu-server/src/execution_host/dag_pulse.rs`)
and the router domain exposes `RouterSweepFence`
(`packages/tofu-channels-router/src/router/sweep_fence.rs`). Both fences track
`Ready` / `Reconnecting` (`Suspended`) / terminal `Draining` via condition
variables and `tokio::sync::watch` with zero arbitrary sleep/backoff constants:
at most one structured transition log is emitted per outage window, background
pollers/sweeps park until readiness returns or exit silently on planned drain,
and non-transient errors continue surfacing immediately.

## Managed child liveness

A native storage child is supervised by `tofu-manager`. The manager records the
exact path and SHA-256 of the first admitted engine, rechecks those bytes plus
the declared content pin on recovery, and refuses replaced bytes. A checkout
edit does not select an upgrade during recovery; a new application process
performs the source-freshness admission. The authority's own health watchdog
reports a wedged holder; the manager's liveness path is the recycler.

## Operations and verification

```sh
make test-tofudb
make test-sql-authority
make test-storage-recovery
cargo test --locked --offline --manifest-path packages/tofu-storage-client/Cargo.toml
```

Backup/restore, salvage, online GC, retention and certification are in
[`STORAGE_OPERATIONS.md`](STORAGE_OPERATIONS.md). Native engine launch,
durability tiers and the block/read path are in
[`STORAGE_TOFUDB.md`](STORAGE_TOFUDB.md). The SQL sidecar contract is
[`contracts/storage_v2.json`](../contracts/storage_v2.json) and
[`contracts/storage_operations_v1.json`](../contracts/storage_operations_v1.json).
