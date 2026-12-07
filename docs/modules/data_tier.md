# Module Design Doc — Data Tier

> **Cutover note (2026-12-07):** Python-era paths in this map are historical.
> Current owners are the crates in [`../PACKAGE_MAP.md`](../PACKAGE_MAP.md); verify
> a path with `git ls-files` before following it.

The authoritative behavioural and operational contract is
[`docs/STORAGE.md`](../STORAGE.md). This module note describes
code ownership only and must not redefine backend authority.

Storage optimization starts at the
[SQLite reference and change-review map](../STORAGE_PERFORMANCE_CHARTER.md#sqlite-reference-and-change-review),
which links deployment, lifecycle, query, cache, backup and failure-validation
owners to the existing performance gates.

## Process ownership

| Package | Runs in | Responsibility |
|---|---|---|
| `packages/tofu-storage-client/` | Web, worker, task, plugin parent | Selected `storage.v1` / native `storage.v2` transport, process-wide response-frame admission, semantic client, structured errors, supervision, readiness/write fence, declarative manifest validation |
| `lib/storage_authority_sql/` | Dedicated child process | Personal database paths, project lease, FUSE preflight, drivers, pools, transactions, receipts, semantic operation catalog, SQLite backup/restore/handoff |
| `packages/tofu-sql-authority/` | Landing verifier | Private reconstructible test records and blob fingerprints in an explicit repository cache directory; never an application authority or backend fallback |
| `packages/tofu-sql-authority/`, `packages/tofu-storage-client/` | Selected SQL Sidecar / application client | Explicit pinned scope, lazy joined code lifetime and one-attempt instance-bound RPC; no backend switching or generic receipts |
| `packages/tofu-sql-authority/` | Selected SQL Sidecar | Shared Rust checkpoint transaction capture, ordered SQL prefix verification and passive replay; existing outbox owns encryption/publication |
| `packages/tofu-sql-authority/` | Sidecar only | One ordered writer without job-count admission, fair priority lanes, demand-created query-only connections with idle reuse, WAL/full-sync, progress watchdog, result-code retry classification |
| `lib/storage_authority_sql/{c,py}` | Sidecar only | Native VFS shim writing each commit's WAL frames in one call (stock bytes and sync order), built from import-time source into a private host-local directory and loaded once per process; spec the owning crate's test suite |
| `packages/tofu-sql-authority/` | Sidecar only | WAL checkpoints on their own connection beside the writer, never inside a writer COMMIT; the writer finishes a due checkpoint's short remainder so the WAL restarts; spec the owning crate's test suite |
| `packages/tofu-sql-authority/` | Sidecar only | External TLS PostgreSQL connections, durability/schema validation, Psycopg 3 demand-created connections, isolated read/write lease owners, idle reuse and SQLSTATE retry classification |
| `packages/tofu-db/` | Supervised Rust authority | CONTROL/WAL engine, owner-scoped semantic operations and resource-budgeted `storage.v2` serving; selection and certification are separate ([native contract](../STORAGE_TOFUDB.md)) |
| `packages/tofu-storage-client/` | Shared dependency-light policy | Launch-probed recent latency sample window for application and Sidecar metrics |
| `packages/tofu-storage-client/` | Neutral shared contracts (application, Sidecar, storage-free runs) | Storage errors, JSON admission/encoding, wait-owner state, event residency policy, model-context revision and tool-assembly error types. They import no storage authority, execution runtime, route or browser owner. Historical `lib.agent_core.storage_*` / `model_context_revision` / `tool_errors` paths and `lib.storage.errors` / `protocol.py` re-export the same objects |
| `packages/tofu-core-rs/src/engine/` | Execution registry; neutral vocabulary in `packages/tofu-conversation-sync/` | Event/phase string constants are neutral so storage-side Turn projection does not initialize the execution event registry; the registry and typed constructors stay here and re-export the constants |
| `packages/tofu-turn-lifecycle/` | Application process | Owner-scoped conversation projections; metadata-first lazy transcript scans with recursive frame splitting and, given a time bound, newest-first message windows for one transcript no response can carry; validated interval-count projection |

| `packages/tofu-turn-lifecycle/` | Application process | Strict owner/revision/rank/byte-cursor validation for bounded diagnostic reads; no projection hydration or physical storage knowledge |
| `packages/tofu-sql-authority/`, `packages/tofu-db/src/conversation_diagnostic.rs` | Selected SQL / native authority | Read-only header/turn/chunk queries, byte slicing and integrity fences; behavioral contract in [diagnostic contract](../contracts/CONVERSATION_DIAGNOSTICS.md) |
| `packages/tofu-sql-authority/`, `shipper.py` | Sidecar only | Opt-in measured-local SQLite write front, deployment lineage, capacity preflight, bounded-RPO durable shadow shipping and recovery |
| `packages/tofu-sql-authority/` | Sidecar/control plane | Bounded filesystem capability report and pure, conservative adaptive backend/front policy; never moves authority bytes |
| `packages/tofu-sql-authority/` | Sidecar only | Transactional dirty-set consumer; local SQLite demand readers share the connection owner with the authority; independent PostgreSQL projection transactions, corruption recovery, generation fencing and paged backfill |
| `packages/tofu-sql-authority/` | Sidecar only | Owner-scoped metadata/full/window/activity projections; SQL paging/scalar timestamps for active Turns; bounded compatibility decoding for frozen archives |
| `packages/tofu-sql-authority/`, `offline_compaction_archive_maintenance.py` | Sidecar archive boundary / stopped-server window | Backend-neutral lossless per-message storage codec; bounded owner-resolved consolidation of retired compaction snapshots |
| `packages/tofu-sql-authority/`, `operations_pkg/_records.py`, `offline_task_result_maintenance.py` | Sidecar task-result boundary / stopped-server window | Selective backend-neutral field codec; public hydration, compact projections, and bounded version-neutral historical backfill |
| `packages/tofu-sql-authority/`, `logical_shadow.py` | Sidecar only, explicit opt-in | Same-transaction durable logical outbox; asynchronous backend-neutral publisher; private checksummed filesystem sink; publisher health and backpressure |
| `packages/tofu-sql-authority/` | Offline verifier / future projection worker | Authenticated bounded mutation replay to SQLite/PostgreSQL with an atomic durable checkpoint, ordered projection digests, deterministic canary sampling, explicit fail-closed cutover/rollback evidence |
| `scripts/` | Explicit stopped-server window | Lease-owned retention, verified compaction, deferred performance-index installation, integrity/parity gates, atomic publication and rollback retention |
| `packages/tofu-db/` | Explicit offline migration owner | Bounded pinned SQLite reads, verified identity-bound resume publication, and operator domain import; limits generated from `contracts/tofudb_ir_v1.json`; rollback, remaining domains, and cutover stay separate |
| `packages/tofu-sql-authority/` | One-shot distributed migration Job | Advisory-lock serialization and forward-only PostgreSQL schema migration; never imported as application startup authority |
| lib/database_panel/ | Application process | Settings → 数据库 panel: engine status/switch (`.env` + restart), optional native/SQLite Fast Path configuration and actual activation, independent native search-index placement, path discovery, dual-path backup mirror; contract in [STORAGE.md](../STORAGE.md#settings-database-panel) |

## Dependency direction

```text
Repository / Service / Plugin
          |
          v
lib.storage.StorageClient
    |-- selected native v2 --> packages/tofu-db semantic executor
    `-- selected SQL v1 ----> lib.storage_authority_sql.operations
                               |-- SQLite adapter
                               `-- PostgreSQL adapter
```

Application code may depend on `lib.storage`; `lib.storage` must never import a
driver or know a database path, and it must not import or eagerly load the
task/agent execution layer. Shared error, JSON, wait, event-budget,
model-revision and tool-error types live in the neutral `lib.storage_contracts`
package; the old `lib.agent_core` and `lib.storage` paths re-export the same
objects. Sidecar code may depend on the shared protocol, error, and manifest
vocabulary. Driver-bearing adapter modules must never be imported into the
application process. `scripts/` gates direct, load-time
and archive-entry lazy imports; its only approved runtime seams are recorded in
`_STORAGE_RUNTIME_APPROVED_EDGES`, and the executable specification is
the owning crate's test suite.

## Semantic catalog

The initial vertical slice contains schema version, versioned records,
naturally deduplicated task events, declarative plugin manifests/rows, health,
metrics, integrity, and backup operations. Domain repositories add named
operations; they do not add SQL fields or connection callbacks to the wire.

Every critical write has one transaction. Non-reconstructible effects also
have one command receipt; natural-key events and version-witnessed snapshot
checkpoints deliberately bypass the receipt table because the authority row
itself resolves identical replay and rejects stale divergent replay. Clean
no-write results are not receipts. Both adapters execute the same catalog
contract and return the same wire shapes and error codes.

Generic record metadata reads share SQL/native implementations in `_records.py`
and `versioned_document.rs`; the wire contract is in [STORAGE.md](../STORAGE.md#retention-and-size-bounds).

`task_results.checkpoint` has an additive guarded-v1 mode for independently
deployed task managers. The response echoes the exact contract only after the
Sidecar has atomically taken the conversation lifecycle and task-key locks and
enforced parent/owner/status/tombstone fences. The manager may cache the
returned version and remove its two compatibility queries only after that
echo; old clients and old Sidecars continue through the unguarded contract.
Running diagnostics use a short maintenance-lane deadline, while task birth
and terminal diagnostics retain bounded user-lane retries.

Birth witness — Problem: the durable-at-birth row of every new chat task read
`task_results.replay_get` before its checkpoint, one more storage round trip
inside task registration, although `create_task` had just minted the uuid4 task
id. Decision: a birth checkpoint for an id minted in this process
(`fresh_birth`) expects version 0 without the witness read. Both authorities
create version 1 only when no row exists and expect 0, and report
`database_conflict` otherwise; the existing conflict handler then reads the
witness (fences and abort tombstones included) and retries. The parent
`conversation.get` stays until the guard is echoed, and a prepared (restorable)
task id, which may already carry its durable birth, keeps the read.
Alternatives rejected: skipping both compatibility queries before the guard echo
(an unguarded Sidecar would then write under a deleted parent); a process-wide
guard-capability cache (a rolled-back Sidecar would inherit a stale verdict).
Spec: the owning crate's test suite.

An independent additive cache-settings-v1 echo may join the staged positive
`cachePrefixHWM` and `lastTurnCacheRead` facts to that same guarded transaction.
HWM merges by maximum. A new checkpoint applies last-read LWW, while an
identical ambiguous replay preserves a different value already written by a
newer task. Without the exact echo, the manager retains the legacy per-fact
settings RMW; no cache fact depends on synchronized process-local state.

Turn-event persistence compares canonical projections at this semantic
boundary. An equal full projection, or a slim text update that leaves the full
projection equal, advances the same CAS revision and durable event sequence
without assigning the unchanged large `projection_json` value. SQLite and
PostgreSQL share that branch; process-lifetime per-event metrics count the
skipped assignments and canonical stored bytes.

## Schema evolution boundary

`packages/tofu-sql-authority/` is the single schema definition and upgrade
sequence for both adapters. Application modules never import cursors, driver
errors, SQL translation, transaction helpers, or migration internals. Offline
transfer and maintenance commands may open a driver only from their explicit
CLI boundary; the owning crate's test suite keeps that exception
small and prevents it from becoming a runtime access path.

Problem: without ripgrep, indexed startup scans included offline scripts and refused a valid Web process. Decision: Git, lexical and filesystem scans use the same runtime roots; the separate strict inventory still audits offline tools. Alternative: requiring ripgrep hides the scope defect and makes storage startup depend on an optional accelerator. Verify all Git/ripgrep availability combinations and real production restart.

Plugins contribute declarative manifests. They cannot execute schema callbacks
or receive a connection object. Manifest row writes use version-witnessed
`put`/`delete` or one bounded same-table `batch`; legacy import can only scan
the exact identifiers declared in the manifest and remains read-only.

## Storage contract generation

Problem: the database contract generator mixed file reads, compatibility guards,
native/Python/C projections and publication. Repeated reads within one invocation
could make Python and Rust artifacts use different revisions of the same input.

Decision: `scripts/` owns the authored generator.
`ContractInputs` captures each JSON document on its first read and releases the
per-invocation cache when generation ends. There is no process-wide cache or
claim of an atomic snapshot across different files. `validation.py` composes
the existing domain guards in order; their compatibility literals, rejection
behavior and authority remain unchanged. Named native, search, paper and Python
projections share those inputs. `generation.OUTPUT_PATHS` is the single output
inventory. The CLI publishes only after the complete map has been built, retaining
sequential writes and a read-only drift check.

Alternatives considered: a global memoization cache could leak old contracts into
later invocations; splitting the large functions without consolidating reads
would preserve the revision mismatch. Generating through a generic schema engine
would replace existing admission and formatting semantics without a need.

`test_contract_generator_inputs.py` covers one-read consistency, fresh subsequent
invocations, failure before publication and read-only drift checks.
`test_native_search_volume_contract.py` covers cross-language search geometry.
Run `make contracts-check` and the owning generator's `--check` mode in an
isolated checkout; refactoring must preserve all generated output bytes.

## Verification

the owning crate's test suite drives the Python
boundary and the raw Rust extension with the same scripted adapter and compares
values, classified failures, retry counts and the exact wire payloads on the
recorded pre-cutover corpus (owner injection, receipt identity, commit-envelope
unwrap, resource-bound classification, query_many rereads).
the owning crate's test suite keeps the public boundary, and the
crate's the owning crate's test suite covers operation normalization, request-body
preparation, finite-number admission and response decoding. Payload preparation
is a Rust concern: Python admits finite numbers once before dispatch
(`validate_finite_json_numbers`) and does not re-prepare a mutable mapping
between retries. Batch fallback can
normalize an operation again, but removing eager preflight would change malformed
batch rejection, while bypassing public `query` would change its override seam.
These receipts establish no latency, storage-materialization or filesystem claim.
The next native investigation should use an explicitly selected disposable test
engine and the existing semantic differential `record.get` cases to attribute
one exact read across native admission, materialization and response construction;
that investigation is separate from this application-only diagnosis.

`scripts/` compares disposable authorities through their
client contracts, not raw database primitives. Its `tofudb_workloads/` package
owns the ordered workload definitions with explicit invocation inputs and
execution ports; adapters and measurement/report policy remain in the script.
Legacy engine startup is
sequential and scopes PostgreSQL DSN-file and other launch environment overrides
to the child launch, restoring the caller environment even on failure. SQLite
must not inherit a PostgreSQL test DSN or attach through a caller connection file;
each engine retains its own runtime/client without replacing the global runtime.
Native daemon stderr logs live in one private temporary directory per engine:
`stop()` deletes it after a clean run and keeps it, naming it on stderr, after a
launch failure, an unclean daemon exit or a reported workload error
(`retain_logs()`); it never globs or deletes logs it did not create.
the owning crate's test suite covers both engine orders, inherited settings,
and failure cleanup offline; PostgreSQL measurements require an explicitly
provisioned disposable database, never a production authority.
- the owning crate's test suite checks the client/route driver and
  path boundary.
- the owning crate's test suite launches the real SQLite sidecar and
  covers authentication, preflight, receipts, conflicts, natural idempotency,
  plugin manifests, backup, integrity, and crash fencing.

- the owning crate's test suite covers offline SQLite → Tofu-DB
  tenant-user/conversation-header/credential/provider/billing/record import, verified-prefix resume, identity binding,
  exact record JSON/version/time, 2,005-row paged enumeration, commit-before-checkpoint process loss, bounded memory, and child cleanup.
- The identical contract suite must run against PostgreSQL in a provisioned CI
  job and on each supported platform.
- Release load, soak, fault, FUSE, restore, and handoff gates are defined only
  in the authoritative storage document.

The backend-neutral error envelope lives in `lib.storage_contracts.errors`;
`lib.agent_core.storage_errors` and `lib.storage.errors` re-export the same
objects. This keeps transient execution independent of storage initialization
while preserving adapter catches, wire classification and the existing import
paths. Verify storage error diagnostics and the core persistence boundary.
