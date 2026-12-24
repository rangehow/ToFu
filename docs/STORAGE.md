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

The client and manager preflight use the same connection document parser.
An omitted host defaults to loopback, and a legacy TofuDB document may omit
the backend and use the configured owner when both owner fields are absent.
Declared host and backend values must be strings. Declared owner IDs must be
positive integers. When a document includes both spellings of an owner or
tenant field, their values must agree. The API worker and manager-supervised
execution host use the same configured `TOFUDB_OWNER_ID` for that check and
for compatible legacy documents. A directly launched execution engine reads
its owner from its connection document.

External storage admission binds the connection-file path and the validated
backend, owner and tenant. Replacing the endpoint or credentials at that
path keeps the same admission. A scope change requires an explicit start
or restart. The API and supervised execution hosts check the binding when
opening the document, including after launch preparation. A recovery record
written before scope binding cannot authorize automatic recovery of an
external connection. An explicit start or restart records its current scope.

In personal open mode backed by TofuDB, the HTTP auth gate binds its local
administrator to the selected authority's owner. This allows the startup
probe and the application to read owner-scoped records when the authority is
assigned an owner other than the default. The personal principal has no
logical tenant. Private and multi-user requests use their credential's
explicit owner and tenant through the same gate.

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
owner scope and handler. Local validation failures keep their original slots.
The client encodes valid requests once and matches replies in caller order
before replaying individual transient or unanswered reads from the same bytes.
The synchronous pipeline sends a streamed upload separately.

The async writer and synchronous pipeline encode inline requests directly
from borrowed payloads. The protocol encoder counts the header with the same
field writer and reserves space for the complete frame before appending it.
This avoids reallocating a payload-sized buffer to append its checksum.
Both transports borrow streamed upload chunks from the encoded body.
The synchronous client and async multiplexer both reject a response
terminator before the final chunk with `database_protocol_error`. They
do not retry the request or return a partial value.

## Conversation data

The authority stores the conversation header, Turn documents, event log,
projections, artifacts and indexes under explicit owner scope. A Turn document
write moves its updated-index row and advances the searchable revision when it
changes searchable fields. Domain code never writes a physical table directly.

SQL conversation clones and portable imports use the same Turn projection
normalizer as reads. A live clone first freezes tool and trace status on its
own copy. Sharing the normalizer preserves historical author origins and
stable segment IDs when the wire rules change.
The SQL and core projectors read the Turn origin, initiator and forwarded
field lists from `tofu_contracts::turn_steer`. TofuDB uses the same origin
and forwarded fields, including question, instruction and steer references.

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

On first boot the SQL client forwards `credential.create_if_owner_empty` for
the configured owner’s personal administrator key. The sidecar makes the
create-if-empty decision in one transaction. The client requires the personal
tenant, the administrator scope, and the bootstrap origin, and rejects account
bindings and requests for another owner.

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

### TofuDB steady-state RSS & online GC consolidation (2026-12-16)

- **Problem**: Live observation of a 24.3M-block / 3,228-segment `tofu-db`
  authority showed `RssAnon` doubling from `5.3 GB` at startup to `10.84 GB`
  over 2 hours (spiking to `12.57 GB` mid-GC) alongside a monotonic `+0.5 MB`
  per-epoch rise in `CatalogLocationTable` `resident_bytes` even while
  `located_blocks` decreased, and an 11.4 s idle `consolidations=1`
  (`reclaimed_blocks=1`) loop every 2 minutes:
  1. `PayloadRouting::prefixes` (`packages/tofu-db/src/payload_routing.rs`)
     duplicated full 104-byte `PayloadSegmentReference` structs per
     `(u16 prefix, segment)` (~1.2–1.6 GB), and epoch-end budget refreshes
     (`BlockStore::set_segment_index_cache_bytes` in
     `packages/tofu-db/src/block.rs`) rebuilt a duplicate copy on every minor
     `/proc/meminfo` fluctuation even when `read_indexes == false` could not
     promote any fallback segment.
  2. `BlockStore::evict_payloads_of_dropped_segments` and
     `Engine::finish_segment_reclaim` admitted newly consolidated/dying
     segments into `OpenSegmentCache`, `retain_segment_memberships` left
     dropped indexes cached until retirement unlink, dead blocks were never
     evicted from `DecodedPageCache`, `DecodedChunkCache`, or
     `WholeBlobCache`, and superseded snapshots remained resident in
     `QueryResultCache`.
  3. `CatalogLocationTable::derive_location_table`
     (`packages/tofu-db/src/payload_segment.rs`) left dropped segments
     tombstoned in Run 0 until 50% dead while every consolidation appended a
     new run (duplicating every relocated block until half-life) and did not
     pre-size `added_entries`.
  4. `OnlineGarbageCollector::scan_segment_window`
     (`packages/tofu-db/src/authority_gc_online.rs`) fell back to scanning all
     3,228 segments whenever even one page changed `mark_fingerprint`,
     `retained_window` cloned the full segment-ID window alongside a
     `BlockId`-duplicating `CandidateMarkIndex` (+1.84 GB transient spike),
     `plan_consolidation` packed only a single format-bounded group per epoch
     (~11 segments/epoch), and `build_consolidation_segment` performed
     per-block `get_traversal` lookups.
- **Decision** (zero tuning hyperparameters, exact invalidation & structural
  bounds only):
  1. Intern routed segments in `PayloadRouting` into `slots` indexed by
     inline/2-byte `PrefixSlots` (`Single(u16)` / `Many(Vec<u16>)`) with
     binary half-life shrinking on `unroute()`, and skip rebuilding
     `PayloadRouting` in `set_segment_index_cache_bytes` whenever every
     catalog segment is already covered and `routed_bytes <= budget`.
  2. Use non-caching `visit_verified_index_block_ids` /
     `verified_index_block_ids_and_lengths` in drop-eviction and
     reclaim/consolidation commit paths, evict dropped segments immediately
     from `OpenSegmentCache::entries`, actively evict GC-confirmed dead
     `BlockId`s from `DecodedPageCache`, `DecodedChunkCache`, and
     `WholeBlobCache`, prune superseded snapshots from `QueryResultCache`
     (re-seeding `RepeatedKey` probation hints), stream
     `SubtreeMarkStore::append_batch` in bounded 2 MiB chunks, and invoke
     `reclaim_allocator_memory()` (`mi_collect(true)` / `malloc_trim(0)`)
     after GC epochs and catalog-location replacements.
  3. Keep pure catalog additions zero-copy (`Arc::clone`) in
     `CatalogLocationTable::derive_location_table`, but compact any run that
     actually drops a segment immediately into an exact-sized live run and
     pre-size `added_entries` so `resident_bytes` decreases monotonically with
     `located_blocks`.
  4. Replace full-catalog re-scans on localized writes with exact
     dirty-segment invalidation over
     `(L_{N-1} △ L_N) ∪ (D_{N-1} △ D_N) ∪ manifest changes` via
     `CatalogLocationTable::candidates` (retaining the previous delta spill in
     `marks-prev/gc-runs` and guarding against aborted epochs via
     `SubtreeMarkStore`'s `(instance_id, epoch_seq)`), borrow `segments`
     directly in `CandidateMarkIndex<'_>` with 1-bit live bitsets (eliminating
     `window.clone()` and 32-byte ID duplication), pack multiple disjoint
     format-bounded `ConsolidationPlan` groups per epoch up to
     `MAX_DEFERRED_RETIREMENTS` total victims, and read consolidation payloads
     directly from opened victim segments.
- **Alternatives considered**:
  - *Hard-capping `block_cache_bytes` / `entity_page_cache_bytes` in
    `resource_probe.rs`*: rejected — violates Principle 5 (arbitrary magic
    caps) and existing linear-headroom cache scaling contracts; fixing exact
    eviction, compact slot interning, and allocator arena purging solves the
    actual growth without starving hot working sets.
  - *Keeping 50% COW tombstoning on `CatalogLocationTable`*: rejected —
    allowed monotonic `+50%` bloat under repeated consolidations even while
    `located_blocks` shrank; compacting only runs that actually lose a segment
    keeps pure-append writes zero-copy while guaranteeing zero tombstone
    accumulation on GC drops.
  - *Time-based or count-based segment-sweep sampling*: rejected — weakens
    exact two-mark reclamation and introduces arbitrary hyperparameters; exact
    symmetric-diff dirty-segment invalidation skips all untouched segments
    with zero false negatives even under content-addressed deduplication.

**Wave 9 Track 1: Segment packing coalescing/deduplication, persisted
`SubtreeMarkStore`, and bounded `retention` cache ceilings.**
- **Problem**: Live authorities accumulated >3,100 small payload segments
  (avg ~9 MiB vs 256 MiB max) and ~2× duplicate `located_blocks` because:
  1. `pack_once` (`packages/tofu-db/src/background_pack.rs`) passed
     `minimum_bytes = 1 MiB` instead of the `pain_bounded_batch_bytes` steady-
     state target (32 MiB) when no drain was requested, sealing tiny segments
     every few seconds, and `begin_background_pack` did not treat reaching
     `MAX_SEGMENT_BLOCKS` tiny blocks as a full batch.
  2. Staged blocks already present in the published `CatalogLocationTable` /
     `packed_filter` were re-packed into new segments (~2× duplication).
  3. Under catalog pressure (`>= 75%` of 4,096), `OnlineGarbageCollector`
     stopped consolidation after a single `MAX_DEFERRED_RETIREMENTS = 64`
     window per epoch and excluded small segments holding unconfirmed
     first-mark-dead blocks, while `plan_orphan_file` /
     `Engine::plan_payload_segment_orphan` hard-failed whenever directory/
     referenced segment count reached
     `MAX_AUTHORITY_GC_PAYLOAD_SEGMENT_FILES_SCANNED = 4,163`.
  4. `SubtreeMarkStore` (`packages/tofu-db/src/authority_gc_online/subtree_cache.rs`)
     started empty with a random UUID on every boot and deleted its spill file
     in `Drop` / `wipe_work_directories`, forcing a cold multi-million-page
     walk on every epoch 1 while buffering all closed subtree `BlockId`s in
     `subtree_ids` and all deferred leaves until the end of the walk.
  5. `resource_probe.rs` derived unbounded linear shares for
     `block_cache_bytes` (`headroom / 16`), `entity_page_cache_bytes`
     (`headroom / 32`), and up to 16 GiB for `payload_segment_cache_bytes`
     (~118 GiB combined retention ceiling on a 1 TiB host), duplicating data
     already served by the OS page cache into anonymous heap; meanwhile
     `reclaim_allocator_memory()` invoked mimalloc `mi_collect(true)` only on
     the calling thread, never on `tofu-db-v2-disp` dispatch workers or the
     background packer.
- **Decision** (reusing existing structural and contract constants; zero
  arbitrary tuning hyperparameters):
  1. In `pack_once`, pass `minimum_bytes = pain_bounded_batch_bytes(shared)`
     unless `background_drain_requested()` is true (still flushing on
     `MAX_SEGMENT_BLOCKS` tiny blocks in `begin_background_pack_with_id_source`),
     leaving staged payloads durable in staged storage / WAL until a full
     target batch or explicit drain/checkpoint arrives.
  2. Partition staged pack batches via
     `BlockStore::catalogued_payload_segment_if_indexed` (using
     `packed_filter` + `CatalogLocationTable`, falling back to segment-index
     checks only when the filter is already built and may contain the ID, so
     unbuilt filters never trigger an I/O storm). Already-catalogued blocks are
     never written to a new segment (and duplicate-only batches create no
     segment); under `&mut Engine`, `confirm_deduplicated_staged_blocks`
     verifies the backing segment is still in `self.payload_manifest` and calls
     `BlockStore::note_relink(id)` (blocking any subsequent online-GC reclaim
     or consolidation from dropping it), then retires the staged copy only once
     both CONTROL slots agree on the manifest. `pack_staged_payloads` applies
     the same indexed skip on the foreground checkpoint path.
  3. In `authority_gc_online.rs`, allow small segments
     (`<= maximum_temporary_bytes / 4`) with unconfirmed first-mark-dead blocks
     into catalog-pressure consolidation (retained safely per rule S1), retain
     unconsumed `pressure_candidates` across waves, and loop
     `reclaim_planned_segments` across multiple `MAX_DEFERRED_RETIREMENTS = 64`
     waves per epoch (sweeping expired deferred retirements between waves and
     sharing one `SingleFileHolds` pacer) until catalog pressure clears or no
     further pair can consolidate. In `Engine::plan_payload_segment_orphan`,
     sweep expired deferred retirements before collecting protected IDs, and in
     `PayloadSegmentStore::plan_orphan_file`, keep the fast bounded
     `4,163`-entry scan and stream past referenced entries when all `4,163`
     entries were referenced/skipped temporaries while keeping
     `contracts/tofudb_ir_v1.json` (`4,163` / `1` removed per round) unchanged
     for ABI compatibility.
  4. Persist `SubtreeMarkStore` under deterministic filenames
     `authority-gc/online/subtree-cache/gc-runs/{subtree.mark,subtree.idx}`
     (preserving them across clean exit and `wipe_work_directories`, while
     sweeping legacy `run-*` / `.run-new-*` files). On open, validate
     `TDBSUBIX` header, `FORMAT_VERSION`, schema version `1`, `TDBSUB01` footer
     + BLAKE3 digest, exact byte accounting, tree levels/child links,
     non-overlapping spans, and every live `TDBSUB01` record's BLAKE3 digest
     and sorted IDs; discard fail-closed and rebuild cold on any mismatch.
     Stream-flush closed Level-0/1 subtrees in `mark_entity_graphs_incremental`
     via `OnSubtreeClosed` in `IDS_PER_RUN` (65,536-ID) batches, and flush
     `deferred` leaves in `visit_entity_page_graphs_incremental` once
     `deferred.len() >= IDS_PER_RUN`.
  5. Clamp probed evict-only `retention` caches in `resource_probe.rs` to
     hardware-independent ceilings derived from existing contract constants
     (`block_cache_bytes <= RESOURCE_GATE_REFERENCE_RETAINED_BYTES` = 1 GiB,
     `entity_page_cache_bytes <= RESOURCE_GATE_REFERENCE_PEAK_RSS_BYTES` =
     512 MiB, `payload_segment_cache_bytes <=
     RESOURCE_GATE_REFERENCE_PEAK_RSS_BYTES` = 512 MiB, reducing combined
     retention on a 1 TiB host from ~118 GiB to 2.5 GiB across the five
     budgeted caches). Register the existing `TOFU_DB_BLOCK_CACHE_MIB`,
     `TOFU_DB_PAGE_CACHE_MIB`, and `TOFU_DB_PAYLOAD_SEGMENT_CACHE_BYTES`
     overrides in `contracts/config_knobs_v1.json`; overrides still win up to
     `headroom / 4` (or `MAX_SEGMENT_CACHE_BUDGET_BYTES` = 16 GiB). This
     supersedes the earlier "Hard-capping `block_cache_bytes` /
     `entity_page_cache_bytes`" alternative above: because `VolumeClass::Local`
     already relies on the OS page cache, bounding probed anonymous-heap
     retention avoids 100+ GiB duplication without limiting user work or
     admission (Principle 3) and uses existing `resource_policy_v1.json` /
     `tofudb_ir_v1.json` bounds without altering `contracts/resource_policy_v1.json`.
     Update `reclaim_allocator_memory()` in `packages/tofu-db/src/lib.rs` to
     document calling-thread-only `mi_collect` semantics, bump a process-wide
     `ALLOCATOR_RECLAIM_GENERATION`, and call
     `reclaim_thread_allocator_on_park()` (`mi_collect(true)` when a reclaim
     generation advanced, `mi_collect(false)` otherwise) when
     `DispatchWorkerPool`, `BackgroundPacker`, and online-GC threads park.
- **Alternatives considered**:
  - *Retiring duplicate staged blocks directly inside `background_pack.rs`
    off-lock*: rejected — races with online-GC reclaim/consolidation dropping
    the catalogued segment before `Engine` records `note_relink(id)` and before
    both CONTROL slots stabilize on the manifest.
  - *Removing `MAX_AUTHORITY_GC_PAYLOAD_SEGMENT_FILES_SCANNED` or changing
    `contracts/tofudb_ir_v1.json`*: rejected — breaks ABI/contract tests
    pinning `4,163` and `1` removed per round when streaming past referenced
    entries in `plan_orphan_file` removes the hard-failure wall cleanly.
  - *Adding new keys to `contracts/resource_policy_v1.json`*: rejected —
    `tofu-manager/src/resource_policy.rs` enforces exact key parity and
    requires an explicit owner decision; reusing `RESOURCE_GATE_REFERENCE_*`
    and existing `TOFU_DB_*` env knobs keeps `resource_policy_v1.json` intact.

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
remain retryable `database_unavailable`. A client socket read/write deadline is
a per-request `database_timeout` (`storage.v2 request timed out awaiting the
authority`), never an authority outage; only a real transport/protocol failure
is `database_unavailable`/`database_protocol_error` and stamps the storage
availability banner. A replayed CAS race
(`database_conflict`, `turn_projection_stale`, `turn_in_progress`,
`turn_lane_advanced`, `turn_superseded_by_human`) is a concurrency verdict, not
a writer failure; its owner re-reads and replays it.

## Client retry contract

Service deadline estimates use the operation's sample window when warm and
otherwise the pooled window for its request kind. Copying both windows and
sorting one was unnecessary. The nearest rank of p99 is the maximum throughout
the default 64-sample window. The client scans that window in place. When the
rank is interior, it snapshots only the chosen window and selects the exact
rank outside the lock. Sample admission, FIFO eviction and budgets are unchanged.

Synchronous and asynchronous calls share one replay decision. Only classified
transient failures eligible for safe replay enter backoff. Retries keep the
encoded body, command identity, owner and tenant across connection changes.
Each attempt gets a fresh wire deadline. Standalone calls use the attempt cap.
Supervised calls also check the live authority retry budget before waiting
for recovery. Stop wakes standalone backoff and prevents a further attempt.

The multiplexed writer claims each queued request before sending bytes.
Cancellation and connection failure can report a queued request as unsent
only if they prevent the writer from claiming it. After dispatch, cancellation
releases the payload and keeps validating late chunks on the shared socket.
Single reads, pipelines and multiplexed replies use the same stream validator.
It checks the terminator before removing the caller, so a malformed stream
reaches its caller as a protocol error. A dropped handshake releases its
connection attempt for the next caller.

## Restart readiness and recovery

Boot recovery freezes its attempt-creation cutoff and drains bounded
`turn.recover` transactions until no eligible work remains. Positive progress
and a strictly decreasing remainder are required; a failure is retryable and
explicit. Recovery settles interruptions and never starts paid model work.
New live tasks stay outside the sweep.

Each recovery transaction carries a positive owner ID. SQL Sidecar advertises
`ownerScopedTurnRecovery` for writable authorities. The storage client
requires that capability and binds the command to its configured owner, and
the SQL transaction filters the attempt selection by that owner. The boot
sweep preserves queued or running conversation worker jobs.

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
