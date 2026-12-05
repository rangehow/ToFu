# Storage authority

Responsibility: the current durable-data boundary. This document describes the
running system; Git history contains migration plans and past measurements. Local port admission and recovery follow [proxy runtime](PROXY_RUNTIME.md#server-connection-reclamation-and-local-port-recovery).

## One authority

The distributed chart uses `tofu-server probe-storage` to authenticate over
loopback using the Pod's storage connection document and read the authority's
readiness. The existing 1.5-second RPC deadline fits the two-second startup
and readiness probe timeout. `probe-storage --liveness` validates the local
handoff without connecting to PostgreSQL, so a database outage affects
readiness while the Kubernetes liveness check can still pass. The offline
SQLite `tofu-sql-authority status` command serves manual maintenance.

Foreground native RPC admission is FIFO at both the Python session pool and
the Rust authority mutex. Only the head native waiter polls the mutex; others
park and retain deadline/cancellation checks. Health-lane lock acquisition,
session handshake and pool acquisition share the attempt deadline. A request whose budget expired before dispatch reports an explicit
timeout without dispatch. Existing receipt/retry authority and frame budgets remain unchanged. This prevents a large pool from turning
slow volume I/O into a mutex polling storm; adding connections alone does not. Session lifecycle: [native sessions](STORAGE_NATIVE_SESSIONS.md).
Retryable command backpressure uses capped exponential backoff and stable
receipt identity; a supervised client rides it for as long as its authority is
alive ([client retry contract](#client-retry-contract)). `StorageClient.request_timeout_seconds` and its native counterpart expose the already configured per-request timeout without opening a session; embedded transport inherits the native value. Native Goal recovery reads this policy when no explicit I/O override is supplied, independently of terminal ACK waiting.

Boot recovery freezes its attempt creation cutoff and drains bounded
`turn.recover` transactions until no eligible work remains. Positive progress
and a strictly decreasing remainder are required; failure is retryable and explicit. A fixed round cap previously stranded attempts beyond 512 even
when each transaction succeeded. New live tasks and excluded registry tasks
stay outside the sweep. Recovery settles interruptions and never starts paid
model work. Verification: `tests/turn_lifecycle/test_large_restart_recovery.py`
and the native concurrency benchmark's `--recover-interrupted` mode.

Application calls use `StorageClient`; one selected authority owns durable state:

```text
route / application service / worker
  -> owner-scoped repository or semantic operation
  -> StorageClient query | command            (packages/tofu-storage-client/)
  -> selected authority (exclusive process lease)
     -> native storage.v2 -> Rust TofuDB      (packages/tofu-db/ — native authority)
     OR storage.v1 -> packages/tofu-sql-authority/ -> SQLite / PostgreSQL
```

**Default selection and upgrades.** `runtime_guards.load_deployment_configuration`
is the only owner of the personal default and the effective selection (the
installer, engine gate, storage supervisor, settings panel and CLI all call it):

- `TOFU_PERSONAL_STORAGE_BACKEND=tofudb|sqlite` is an explicit owner override
  and wins the selection. An explicit `tofudb` still cannot disable the
  authority guard: when `data/tofudb-authority` is absent while `data/tofu.db`
  holds data, boot refuses before `tofu-db init` and names the offline import.
  Import first, then select the native backend; changing only the backend key
  never starts an empty native store.
- With no override, an installation whose `data/tofudb-authority` already holds
  content selects `tofudb`; an installation with no authority data (a fresh
  install) also selects `tofudb`.
- With no override and existing `data/tofu.db` content but no native content,
  the effective backend is `sqlite` with `storage_migration_required`: the old
  authority stays readable and writable, startup logs the migration remedy, and
  Settings → Database starts the certified sqlite→tofudb import
  (`lib/storage_authority_sql/migration/tofudb_migration_import.py`, including
  the v29 plan) from an offline-settled copy of the verified backup; a bare
  switch while SQLite holds data and no native authority exists is refused, and
  an interrupted migration is offered as resume-or-discard after a restart.
  Startup never creates a native authority over that data and never
  double-writes.
- The default selection enters the same native engine preparation as an
  explicit native selection (`NATIVE_STORAGE_LIFECYCLE.md`, "Engine
  certification gate"): restart preparation compiles, identity-checks and
  smoke-probes a changed engine, or refuses with an actionable message. The
  retired Python certification writer was never a native prerequisite.

Preserve the selected authority and its existing data: a failure is repaired
within the selected backend, never by silently opening an old SQLite file or
creating another store. SQL backends remain supported as explicit choices.
Drivers, physical paths, schema work and SQL stay inside the selected implementation; there is no in-process fallback or runtime store switching. A missing or unhealthy selected authority revokes readiness.
Linux source deployments start their selected local SQLite Sidecar through
`tofu-manager`. The manager passes the selected runtime root to
`tofu-sql-authority serve --backend sqlite` and hands both the API and resident
executor a private authenticated `storage.v1` connection after verifying
readiness. The Sidecar holds the lease on that root's `data/tofu.db` until
the manager drains it. API detach closes the API client while the authority
continues serving the executor. TofuDB uses the authenticated `storage.v2`
handoff. Deployments with an external connection document use its declared
authority. See [resident storage lifecycle](NATIVE_STORAGE_LIFECYCLE.md).

An independent PostgreSQL Sidecar starts with
`tofu-sql-authority serve --backend postgres --root /app`. With
`TOFU_STORAGE_CONNECTION_FILE` set to an absolute path in the shared Pod
volume, it generates a fresh token and publishes a private mode-0600
loopback connection document after binding. The Sidecar and its client must
share the same UID. This launch uses signals for shutdown and supplies neither
`TOFU_STORAGE_TOKEN` nor `TOFU_STORAGE_PARENT_PID`. The manager-supervised
launch continues to use its injected token and stdin ownership pipe.
Distributed startup requires `TOFU_DISTRIBUTED_PREVIEW_MODE=read-only`
and initializes the schema separately through `pg-migrate`. Authenticated
`system.health` checks the selected PostgreSQL server through a pooled read
connection so its outage revokes readiness.

See [native storage](STORAGE_TOFUDB.md) for its launch and certification contract.
With the native authority selected, `TOFUDB_TRANSPORT` (default `auto`)
chooses how the application reaches the engine: `auto` resolves at launch
from the authority volume class — `embedded` (same engine in-process, no
loopback socket) everywhere except observed network mounts, where the
engine's Normal durability tier requires the supervised `tofu-db serve`
daemon. `daemon`/`embedded` remain explicit overrides; this chooses transport, never authority/backend. See [native storage](STORAGE_TOFUDB.md) for its contract and honest limits.
Embedded requests share the protocol's 64 MiB aggregate limit only for declared streamed commands; other operations retain the single-frame cap. The FFI reserves encoded bytes against its launch-probed queue budget; oversized commands use the same authenticated semantic admission as streams.
Framed writes submit length, body and CRC together using three borrowed I/O slices; partial writes and interruptions preserve exact offsets, admission and secret-buffer lifetime. This avoids split-write delayed-ACK stalls without widening peer deadlines or allocating another frame copy; zero progress, overrun and transport errors never report completion.

The SQL Sidecar releases serialized-frame admission after sending a response, then half-closes its write side and reads at most one byte to observe client EOF under the existing five-second socket timeout. This keeps queued trailing reply bytes alive through normal client receipt. It admits no additional request, does not extend RPC deadlines, and retains exact active-handler accounting without a count quota. Client frame validation and command receipts remain the acknowledgement authority.

**Managed native engine identity.** Problem: checking a mutable checkout's source
on every daemon recycle can reject the same engine already admitted by the
running application and exhaust recovery into permanent fencing. Decision:
the supervisor records its first admitted daemon path and full SHA-256, and
recovery rechecks those exact bytes plus the declared content pin. Checkout edits
and resolver environment changes do not select an upgrade during recovery;
replaced bytes refuse even with a new pin. A new application process performs
the original source-freshness admission. Alternatives rejected: dropping content
verification accepts artifact drift; comparing recovery against current disk
sources treats unrelated development as a failed authority upgrade. The witness
is one path/digest pair in memory, with no copied engine or persistent state.
Verify `tests/storage/test_storage_supervisor_restart_identity.py`.

**Managed-child liveness.** Problem: waiting only for process exit leaves a
live but non-serving authority ready indefinitely. Decision: bounded health
probes (`TOFU_STORAGE_LIVENESS_*`, `lib/storage/supervisor.py`), matching the
external monitor; at least three consecutive failures spanning
`TOFU_STORAGE_LIVENESS_UNRESPONSIVE_SECONDS` (default 120 s) trigger bounded
owner-channel EOF → SIGTERM → SIGKILL. Exit fences readiness and the restart
loop replaces the child. Alternatives rejected: RPC errors alone do not trigger
recovery; bounded engine shutdown alone cannot recover a child wedged elsewhere.

**Liveness is judged by progress, never by latency or host pressure** (owner
request 2026-11-11). Problem: a late answer counted as a failed probe and a
loadavg/cgroup-memory gate decided whether the failures were forgiven. On
2026-11-11 19:51–19:54 the engine sat inside stalled FUSE reads under a
loadavg of 141 on 70 CPUs; once loadavg dipped below twice the CPU count the
120 s budget expired, and SIGTERM interrupted the reads, after which the kernel
waits uninterruptibly for a request already sent to the filesystem daemon.
SIGKILL then could not reap the engine, its descriptors kept the project lease,
every successor failed on it and the breaker fenced storage for 97 minutes. At
23:18 the same night an engine missed probes for 238 s inside one 242 s read and
recovered by itself only because loadavg had crossed 140. The gate also read
the host load against the *process* affinity, so any CPU-restricted process
counted as permanently overloaded and a frozen engine was never recycled.
Decision (`_liveness_interval`, `lib/storage/supervisor.py`):

- One probe stays outstanding (`_LivenessProbe`) with the unresponsive budget
  as its deadline; an answer at any latency is an answer. Each interval
  without one counts one failure, as before.
- When the failure threshold spans `TOFU_STORAGE_LIVENESS_UNRESPONSIVE_SECONDS`,
  `_engine_kernel_wait` reads `/proc/<pid>/task/*/{stat,syscall}` and the
  descriptor link: a thread in D state or inside a filesystem system call
  keeps the engine, logged as "blocked in the kernel: … on <path>" and
  published in `status()['liveness']`. No signal can recycle it before that
  call returns. Only an engine with no answer and no kernel wait — frozen,
  deadlocked, a dead listener — is terminated through EOF → SIGTERM → SIGKILL.
- Host load average and cgroup memory are not inputs. The overload gate, its
  forced recycle, cooldown, sticky window and the five
  `TOFU_STORAGE_LIVENESS_OVERLOAD_*` knobs are removed; an old environment may
  still set them and they are ignored.

Alternatives rejected: keeping the gate (its verdict flips at an arbitrary
loadavg and divides host load by process affinity); a longer probe deadline or
budget (still kills a slow engine, only later, and delays the recovery of a
frozen one); judging progress by CPU time or I/O counters (idle background
threads advance them in a deadlocked engine); killing a kernel-held engine and
relying on the restart loop (the kill cannot complete and turns a slow engine
into an unreapable one); PSI, which this kernel does not provide. Restart
backoff caps at 60 s. Verify `tests/storage/test_storage_supervisor_liveness.py`
and `scripts/load_resilience_harness.py` (operations:
[STORAGE_OPERATIONS.md](STORAGE_OPERATIONS.md#admitted-engines-start-refusals-and-liveness)).

Daemon, embedded and external monitors share `_liveness_probe_config`; one slow
probe never fences readiness. Recovery remains distinct: managed termination,
embedded fencing/full in-process restart, or external detach/reattach. Daemon
and external monitors also share the unresponsiveness budget and the
progress verdict (`_LivenessStreak`, `_liveness_interval`); an external
attachment detaches at once when
its published PID/start identity has exited, and one without such an identity
(a SQL co-container) keeps the plain consecutive-failure verdict.
Every attached process runs its own external monitor, so one engine stall
used to be logged once per attached process (39 identical lines per message
on 2026-11-18, which multiplied the liveness warning counts 39-fold). One
process now reports each episode: the holder of `_EpisodeReporterLease`, a
Linux abstract-namespace socket name keyed by the engine's PID and start
identity (or its endpoint without one), logs the probe-failed,
unresponsive, slow, blocked and recovered lines; the other monitors still
judge and detach their own attachment and log the same lines at DEBUG. The
lease touches no volume and no `TMPDIR`, and the kernel releases it when its
holder exits, so a surviving monitor reports the next episode. Only a bind
`EADDRINUSE` proves another reporter owns the name and demotes episode lines;
socket creation failures and other bind errors leave the original severity
visible in every observer. Election remains eligible on later reports, and
ordinary socket-close errors cannot interrupt monitoring or mask that
classification. Platforms without this election report from every monitor
without constructing a Unix-specific name. Treating all bind errors as
contention was rejected because unavailable election could silence every
observer without a reporter. Detach and exit lines stay per process because
each records that process's own action.
Alternatives rejected: a lock file (on the data volume it stalls with the
engine; under `TMPDIR` task processes use private directories); deduplicating
in the log pipeline (the multiplication is already in `app.log`). Verify
`test_an_engine_stall_is_reported_once_by_all_attached_monitors` and the
`test_reporter_election_*` / `test_reporter_lease_unavailable_platform_*` cases
in the same file (injected socket factory; no real sockets or process probes).
Embedded probes use one worker per handle (probe deadline + 2 s join); FFI wedges fence
through the driver crash callback because engine state is unknown.
The runtime restart loop is bounded by a sliding-window breaker
(`TOFU_STORAGE_RESTART_CRASH_LIMIT`, default 5;
`TOFU_STORAGE_RESTART_CRASH_WINDOW_SECONDS`, default 600). Sustained
crash/startup-failure storms enter `degraded`:

- writes stay fenced, `status()` reports it, and it logs CRITICAL once plus
  a periodic reminder;
- the trip hook alerts out of band once;
- the start is retried after 60 s, doubling to one attempt per breaker
  window, until a start succeeds;
- a process restart retries at once.

The fast first restart is unchanged. See "Retrying after a breaker trip" in
[Native storage lifecycle](NATIVE_STORAGE_LIFECYCLE.md).
`auto_restart=False` runtimes and attachments to an engine another process
owns never trip the breaker; a deterministic `StorageStartRefused` reports
`refused` and is rechecked every 30 s without counting as a crash. A managed
start raises `StorageStartDeferred` instead of spawning while the project
lease is held: by a recycled child that SIGKILL could not reap, or by any
other holder of the lease's OS lock. The restart worker retries on its
ordinary backoff, counts no crash, and spawns once the lease is free
([NATIVE_STORAGE_LIFECYCLE.md](NATIVE_STORAGE_LIFECYCLE.md)). The probe
guards a spawn only: a start on a supervisor already serving (or starting)
its own child returns that child (or reports the start in progress) first.
Probing there deferred on the child's own lease, and the runtime then
fenced a healthy authority (2026-11-12).
While fenced, `status()` reports `unavailable_since`, the wall-clock start of
the fence episode; repeated crashes keep the first start. When readiness
returns, the runtime logs the episode and hands it to
`add_fence_recovery_callback` listeners on a `storage-fence-recovered` thread,
never on the restart worker. The request-services process reports it as one
Watchdog `storage` signal ([ROUTER.md](ROUTER.md) R7).

Problem: a bounded restart can still drop task frames and produce avoidable
503s. Decision: `StorageRuntime.client()` waits on readiness while a restart
worker lives, bounded by `_FENCE_RESTART_WAIT_CAP_S` (default 30 s); degraded,
refused, stopping and never-started states still fail fast. The storage.v2 client replays
`database_unavailable` with the same (tenant, owner, command_id) identity
under the [client retry contract](#client-retry-contract). A receipt-backed command replays its recorded
outcome and never applies twice; a receipt-free command is re-executed, so its
operation must be idempotent under re-execution. Provider ingress
retries persist→push inline (`_DELIVERY_MAX_ATTEMPTS`, backoff capped by
`_DELIVERY_RETRY_MAX_DELAY_S`); flush completion does not abort a retry, but stale
attempts, aborts and detach do. Alternatives rejected: slower liveness recovery
prolongs wedges; a separate replay queue duplicates ordering machinery; immediate
user-visible failure drops frames during otherwise recoverable restart windows.

Problem: `turn.delete` and `turn.branch.delete` were receipt-free, yet
re-executing a committed delete finds no rows. During a storage stall a delete
committed, its ACK was lost, and the same-ID replay answered
`database_not_found`; native echoes that code as the message, so the browser
toasted `database_not_found` for a delete that had succeeded. Decision: both
deletes are receipt-backed.
Callers name one delete intent with a SHA-256 identity (conversation plus sorted
turn IDs; conversation, parent and lane), within the 200-character receipt and
256-byte wire command-ID bounds, and `turn.delete` sends its IDs in that sorted
order so a reordered repeat replays instead of conflicting. Both engines mint
turn IDs as fresh UUIDs and never reissue a lane ID (a UUID in SQL; on native a
digest of a branch command fenced by the parent's strictly increasing
projection revision), so a receipt cannot absorb a later delete. Growth: each
delete retains one receipt. A SQLite measurement stored 541 B for a two-turn
delete, 697 B for four turns, and 6,363 B for a branch delete whose response
carries its 5,983 B parent Turn; the deleted rows themselves are removed.
Alternatives rejected: answering an absent turn as already deleted also hides
wrong IDs and needs new native and SQL semantics; refusing every ambiguous
receipt-free replay in the client discards the re-execution idempotency other
turn commands rely on and turns recoverable stalls into user-visible failures;
the former joined-ID identity exceeded those bounds for larger deletes. Specs:
the lost-ACK delete replay cases in
`tests/storage/test_storage_authority_sql_contract.py` and
`tests/tofudb/test_tofudb_differential.py`.

Problem: a storage-layer failure was classified as `server_busy`, whose hint
blames local admission capacity (task slots, memory headroom). A fenced
authority — whose only recovery is a process restart — then read as "server
busy, retry shortly" and stayed unrecovered for hours (2026-10-22: a degraded
sidecar served `database_unavailable` for 9.5 h under capacity wording).
Decision: `database_busy` / `database_unavailable` classify as
`storage_unavailable`; `server_busy` keeps its capacity meaning (memory-pressure
admission, event-delivery backpressure). The storage hint names the storage
layer and the restart recovery, and never points at keys or models. A degraded
runtime raises a non-retryable error whose text names the terminal state and
the required process restart, so the UI stops offering a futile Retry.
Alternatives rejected: keeping one kind cannot describe two recoveries; a new
kind per storage code multiplies the public taxonomy without changing any
recovery path; hint-only edits leave the machine-readable kind lying about the
subsystem.

Problem: the deployed engine and its content pin can drift apart, and the
supervisor then refuses to launch it — a deterministic refusal that the crash
breaker counts as repeated failed starts until the runtime latches `degraded`
(2026-10-22). Decision: `scripts/deploy_tofudb_engine.py` is the only writer of
`packages/tofu-db/target/certified/`; it installs the artifact by rename,
writes the `<binary>.sha256` sidecar the supervisor verifies, and records
provenance in `build.json`. Hand copies desynchronize artifact and pin (and
must never truncate the mmap'ed `libtofu_db.so` in place), and the supervisor
fails closed rather than launching unverified bytes. While the authority runs,
the managed-child monitor re-checks the deployed artifact against that pin
(`StorageSupervisor.check_verified_artifact`, every 60 probes): the check reads
a bounded head+tail sample and re-verifies the full file only when the sample
changed, so an out-of-band replacement is reported as CRITICAL instead of
surviving until the next application restart needs the pin (restarts of the
running engine keep its admitted private copy). Alternatives rejected: silently
re-pinning at start would trust whatever is on disk; a runtime backend switch
would invent a second authority; skipping the pin check removes the only drift
detector.

Problem: a native engine crash yields an exit signal, an uptime and — until the
host keeps a core — no faulting stack. Decision: engine stderr is mirrored
through `tofu.storage.engine` (`storage child pid=… stderr:`), so a panic or
engine log line reaches `logs/app.log` and the console of the process that owns
the engine, the API host or a manager's native storage host
([LOGGING.md](LOGGING.md)); the supervisor records exit
code/signal/uptime for every crash; a collected core is inspected read-only
with `python3 scripts/inspect_native_crash.py --core <path> --executable
packages/tofu-db/target/certified/tofu-db`. Alternatives rejected: attaching a
debugger to a live authority mutates the process under investigation; enabling
core dumps globally on a shared host is a host-policy decision this repository
does not own.

Supervision logs spawn identity, ready handshake, probe failures, termination,
exit code/signal/uptime, restart scheduling and degraded transitions via business
prefixes `tofu.storage.supervisor` / `tofu.storage.runtime` (`_BIZ_PREFIXES`).
A lifecycle-bound `stderr=PIPE` drainer mirrors engine JSON warnings (except
`authority_hold` latency records), errors/critical and all integrity fences to
`tofu.storage.engine`, forwards raw lines to the owner's console (the native
storage host through its log queue, so the drain never waits on the log volume),
truncates at 16 KiB and checks respawn leaks; the pipe always drains.

### Conversation diagnostics

The inspector follows configured SQLite authority or the TofuDB loopback API,
never a stale fallback. Explicit `--db` is an offline override. The read-only,
source-fenced chunk protocol, budgets, overrides and tests are owned by
[CONVERSATION_DIAGNOSTICS.md](contracts/CONVERSATION_DIAGNOSTICS.md).

Flow phase commit replay retains only the transmitted suffix (or the last phase
on final revalidation) plus its owner/attempt/live-child fence. Durable
acknowledged history is not copied into every pending commit. Lost-ACK retries must still match the unacknowledged output
and terminal metadata exactly; no discarded evidence, owner-fence relaxation or
increased storage frame limit is needed to reduce this quadratic copy overhead.
A synthetic 128-phase/20-tool-row measurement reduced copied phase rows from 8,256 to 128,
copy-loop time from 1.37 s to 0.019 s, and peak traced allocation from 2.36 MB to
5.9 KB; this isolates replay-copy overhead, not end-to-end execution latency.

## Settings database panel

Settings → 数据库 (`lib/database_panel/`, `routes/api_v1/database_panel.py`,
`frontend/src/features/settings/database.ts`) is the user-facing surface of
this authority. Its guarantees:


The panel presents engine identity/health together, then filesystem/free-space
facts and three independent native disclosures for Fast Path, required search
index, and backup. Summary rows are full keyboard/touch targets; editable drafts
and exact selectable/copyable paths remain inside their own disclosure. Lock and
pending-restart evidence wraps rather than being clipped. The immediate-Apply
note distinguishes this section from the modal's global Save/Cancel. Theme-token
surfaces and gap-owned sections replace conflicting per-ID margin overrides;
more shadowed nested cards and permanently expanded path walls were rejected.
Browser specifications in `tests/visual/test_database_projection_settings.py`
cover three themes, both languages, 320–1440px widths, native keyboard toggles,
long authority/lock paths and read-only refresh preserving drafts/open folds.

- A successful dual-path backup publishes the durable `lastBackup` witness
  after its stable-directory mirror and ledger complete, for both native
  directory snapshots and file snapshots. Snapshot or mirror failure records
  a failed witness; an HTTP observer timeout alone cannot settle the backup.
  This shared publication avoids a completed native copy appearing absent in
  the panel; backend-specific success returns are insufficient evidence.
- The panel has no performance benchmark or idle benchmark scheduler. Engine comparison and workload acceptance remain explicit offline harnesses (see `STORAGE_PERFORMANCE_CHARTER.md`), not engine-selection scores in Settings.
- The lifecycle manager selects the authority at worker startup. The Rust
  database settings route returns `409 database_backend_switch_unavailable`
  for a different backend without staging a configuration change. The former
  SQLite-to-TofuDB importer was removed with the Python runtime. The native tools can settle a
  disposable SQLite copy and verify a closed TofuDB authority. A migration must
  bind the source snapshot and target authority, preserve the verified rollback
  backup, and preserve the SQLite write pause until an approved target restart.
  See [the cutover runbook](runbooks/TOFUDB_CUTOVER.md).
- **Both engines have optional Fast Path, off by default.** SQLite uses capability-gated `TOFU_STORAGE_FASTPATH*`; native uses explicit `TOFU_DB_FASTPATH_DIR` ([native lifecycle](TOFUDB_FASTPATH.md)). The panel distinguishes saved next-launch configuration from actual activation and pending restart. Native local commits are Strict; remote shadow snapshots are asynchronous, so local-volume loss can lose the unreplicated tail. Native activation/fencing locks disable and relocation; exit requires offline verified export, not flipping a checkbox.
- **TofuDB's reconstructible search projection is required and independent of Fast Path.** It has its own placement controls; changing the index never relocates the database authority. Active/pending/default paths and reset semantics follow [Database path settings](contracts/API_CONTRACT.md#database-path-settings). Before initial status resolves, the panel renders a stable loading structure with disabled actions, never a generic engine's fake state; refresh invalidates editable state and preserves only the loading structure, not stale running-state claims. Failed status disables mutations and offers retry. Normal entry performs no disk capability scan or engine artifact verification; runtime reads, placement discovery and mandatory launch admission are independent.
- Daemon and embedded launchers share `lib/storage_authority_sql/projection_paths.py`. `TOFUDB_SEARCH_PROJECTION_DIR` overrides persisted `tofudb_search_projection_dir`; custom bases receive an authority-path namespace, preventing shared-disk collisions. No authority bytes are moved or deleted.
- Preferences are durable: hold the shared thread/advisory-process JSON lock across strict reread, field-preserving merge, private same-directory temporary write, flush → file fsync → replace → parent-directory fsync; create missing directories privately and sync parent entries. Pre-replacement failures preserve old bytes/absence. Post-replacement fsync failure raises but leaves new bytes visible; never roll back an uncertain commit or change the live index. Reread/retry reconciles it. Problem: shared `update_json_atomic(strict=True)` enforces parsing, not fsync success. Decision: reuse its locks with this local durability boundary, rather than weaken guarantees or alter all callers. Advisory coordination requires filesystem locking support.
- Dual-path backup mirrors the authority-owned `system.backup` artifact and manifest, pruning only previously copied files. Disposable-index candidates may be ephemeral; backup candidates must exclude known ephemeral storage.
- The daily backup thread (`lib/database_panel/maintenance.py`) is a scheduled-jobs owner of the registered background services: the serving lifespan starts it after storage and joins it on shutdown. Application assembly registers nothing for it, so importing or embedding the app starts no thread.
**Decision: separate authority acceleration from index placement.** Problem: generic static switches appeared before status, then disappeared for TofuDB while the same picker became an index picker; native Fast Path existed but lacked a panel entry. Keep independent optional Fast Path, required search index and verified backup sections with explicit configured/active/pending witnesses. Reject equating search with Fast Path, claiming an absent runtime witness is active, and silently disabling a fenced native authority. Search candidates may be ephemeral because the index is reconstructible; authority/front and backup candidates may not.

## Owners and entry points

The distributed chart's pre-install and pre-upgrade Job runs
`tofu-sql-authority pg-migrate` against the mounted PostgreSQL DSN file. Its
integrity CronJob uses `pg-integrity-check` against the same secret file.
The integrity command reads the PostgreSQL primary and data checksums status
through one connection and fails if the server is unreachable or in recovery.

| Concern | Owner |
|---|---|
| Client API, deadlines, supervision | `lib/storage/` |
| Native RPC client, pool and replay | `packages/tofu-storage-client` (PyO3 `src/python.rs`); `lib/storage/v2_client.py` is the Python boundary |
| Native engine, transactions and recovery | `packages/tofu-db/src/` |
| SQL RPC server and operation dispatch | `lib/storage_authority_sql/server.py`, `operation_registry.py` |
| Semantic operation domains | `lib/storage_authority_sql/operation_domains/` |
| Transaction implementations | `lib/storage_authority_sql/operations_pkg/` |
| Durable schema and migrations | `lib/storage_authority_sql/schema.py` |
| SQLite/PostgreSQL adaptation | `lib/storage_authority_sql/adapters/` |
| Deployment/preflight | `lib/storage_authority_sql/config.py`, `preflight.py` |
| Operator CLI | `scripts/storagectl.py`, `python -m lib.storage_authority_sql.migrate`, `python -m lib.storage_authority_sql.migration.tofudb_migration_import` |

Protocol, schema and registry versions come from their code constants and the
machine-readable operation catalog, not a separately maintained prose version:
`lib/storage_authority_sql/schema.py`, `lib/storage_authority_sql/operation_domains/`,
`contracts/storage_operations_v1.json`, and the native v2 wire contract.

The native import CLI checks every source table against the declared mapping
plan before opening its target, then repeats this gate in the import snapshot.
Any unmapped populated table refuses operator import; table names never imply
safe deletion. Run `python -m lib.storage_authority_sql.migration.tofudb_migration_coverage
--source /absolute/source.db` for the JSON inventory (exit 2 means incomplete).
Empty unknown tables remain visible. This is table coverage only: field fidelity,
managed namespaces, replay state, target verification and cutover certification
remain separate requirements. The Python domain-import API defaults to partial
coverage for isolated adapter certification and cannot certify full-source cutover.

## Synthetic continuation admission

`turn.create_pair` accepts the opt-in `require_parent_not_stopped` fence
(default false). Under the same owner/conversation lock used by terminal event
recording, creation requires the supplied parent to remain the lane tail and
its authoritative status to be `completed` or `failed`. A missing, changed,
live, cancelled, aborted, or interrupted tail rejects with
`turn_lane_advanced` before any new pair is committed. Failed tails remain
eligible for bounded diagnostic work. The scheduler and conversation command
service forward this fence; other callers retain their existing semantics.
An already committed command still replays idempotently before admission checks.

## Child archive ownership

`invocation.register_child` validates an owned real conversation and parent task
birth (or an exact bound generation attempt), then stores immutable user,
conversation, parent-task and child-task IDs in the existing `task_results`
record. Natural replay returns the same identity; rebinding and generic record
forgery/deletion are rejected. Registration failure disposes the runtime child
before dispatch. Headless/transient parents do not access storage.

Compaction archives keep the real `conversation_id`; `archive_scope` defaults to
empty for root archives. A nonempty child scope requires exact registered birth
evidence, never just a prefix. Create/get/list/update/prune/delete filter scope
before projection or limits. Each scope uses the existing retention count and
payload budgets. Conversation trash retains all scopes for restore; permanent
conversation purge removes every scope. Birth identity remains a small immutable
task record so an old child ID cannot be rebound after archive deletion.

The semantic differential gate preserves raw returned clocks until comparison,
then checks their exact presence and JSON type before ignoring clock values.
Boolean/number mismatches fail. Only declared server-identity fields may map to
stable placeholders; user content and arbitrary UUID text remain byte-sensitive.
Shape-only probes require successful responses from both authorities. A context
history digest may be normalized only after independent recomputation from that
owner's durable Turn headers; unverified proofs remain exact comparison data.

## Model continuation checkpoints

`model_continuation.get/put/delete` retain one derived working-model view per
existing conversation lane; SQL uses `storage_records`, while native TofuDB
uses an owner-scoped continuation document. They do not edit Turn history.
The checkpoint has no TTL and survives worker restart/cache eviction. It is
prepared once before completed or truncated-task settlement when a complete
assistant text boundary exists, not on every model round. Pending tool calls,
failed/aborted execution and unsupported recovery modes do not publish a prefix.
`turn.event.record` publishes the bounded candidate in the same transaction as
terminal projection, attempt, replay carrier and conversation revision, using
the authoritative settled Turn witness and ordinal. Storage write failures roll
back the entire terminal command; preparation failures/invalid candidates settle
with an explicit `modelContinuationStatus` in the terminal attempt event and
`model_continuation_status` in the command result, without deleting history or
an existing checkpoint. Queue draining and terminal delivery follow this commit.
Standalone `put` remains an explicit settled-import compatibility seam, not the
live task publication path.
Each value is capped at 8 MiB and 16,384 model messages. A proof checkpoint
carries one terminal witness and has no Turn-count bound; only legacy per-Turn
witness lists keep their 4,096-witness cap (see
[long-horizon context reads](TOFUDB_CONTEXT_READ.md#streamed-proof-walks-without-a-turn-ceiling)).
Conversation deletion/purge and Turn deletion remove the derived continuation.
The selected authority validates ownership and the settled frontier witness;
authority-derived ordinal CAS rejects stale writers and equal-frontier changes.
These live-CAS commands keep no duplicate payload in command receipt history.
Restore still validates the complete prefix, policy and media against authority.
Failure is observable and leaves the full transcript intact; subsequent prompt
admission must safely bound a cold reconstruction.
The native SQLite client can read this view by owner, conversation and lane.
It can also request `turn.context.read` to verify the continuation and read
the uncovered Turn suffix in one storage snapshot. Both reads require the
configured owner and SQLite's owner-only tenant scope.

Continuation persistence and get/put/delete execute natively on both authority
families. Tofu-DB serves all three operations through the shared
versioned-document codec and owner-bound record layout (see
[Tofu-DB storage](STORAGE_TOFUDB.md)), and the `model.continuation.v1`
migration adapter covers certified source replay.

### Native Supervisor selection (storage.v2 direct, no Python sidecar in the hot path)

Native backend selection, engine guarantees, bounded domain migration and release
certification are defined in [Tofu-DB storage](STORAGE_TOFUDB.md). Selecting the
backend is separate from proving complete source migration and safe cutover.

## Identity and dependency rules

- Auth resolves identity once at the request boundary. Every durable
  user-owned operation below it receives a positive `owner_user_id` (some
  established repository method parameters remain named `user_id`; their
  value is always the numeric owner, never an account subject).
- Routes contain no SQL and do not derive storage paths.
- Static startup scanning rejects drivers, DB helpers, SQL, DB-shaped handles and argument-bearing connection factories. Problem: generic no-argument HTTP/domain `connect()` methods falsely blocked boot. Decision: treat them as domain verbs and invalidate old caches, retaining evidence-based fences instead of a file exemption. This lexical guard cannot prove arbitrary dynamically aliased database ownership.
- Reconstructible landing-test records use the private `lib/storage_authority_sql/impact_cache.py`
  cache owner. Project verification passes records/fingerprints and receives `ImpactCacheError`,
  never a connection or driver exception. This cache uses only the explicitly supplied
  repository cache directory; it never opens or selects an application authority.
- Application services speak domain vocabulary; operation handlers translate
  that vocabulary into backend-neutral SQL authored inside the Sidecar.
- SQLite and PostgreSQL expose the same operation/result/error behavior.
- Resource IDs are never treated as proof of ownership. Reads and writes join
  or filter by the explicit owner.
- Personal mode may currently compose owner `1`, but repositories and schemas
  must not encode “one user exists” as a core invariant.

Account and credential storage is defined by
[`contracts/identity_v1.yaml`](../contracts/identity_v1.yaml). `tenant_users.id`
is the opaque account subject; its unique `owner_user_id` is allocated by
`storage_identity_sequences`. `auth_credentials` is the only bearer authority
and stores a one-way token digest. Credential administration filters by exact
owner and tenant, while authentication atomically updates `last_used_at` and
rejects credentials bound to inactive accounts. Owner+tenant credential counts
observe integrity without an admission quota. Native lists traverse all index
windows in one snapshot and retain exact count agreement; SQL lists keep owner
and tenant predicates before ordering. Bootstrap emptiness remains atomic,
revoked tombstones remain identifiable without granting authority, and secret
hashes never enter public projections. A per-record response bound is not an
aggregate list cap. Gates include the credential demand, ownership/authentication
and semantic differential scripts.

## Commands, queries, and idempotency

`query(operation, payload)` is read-only. `command(operation, payload,
command_id)` is one transaction. Operations with non-reconstructible effects
require a command receipt written in that same transaction.

`query_many(requests)` (`lib.storage.port.query_many` for any client) performs
independent reads in one pipelined exchange. Element `i` is exactly what
`query(*requests[i])` returns, or the `StorageError` it raises: the authority
answers each read alone, with its own handler, owner scope and error. A
storage.v2 session already serves frames in order, so the client sends every
request before it reads the answers; on storage.v1 every query but the last of
a segment carries `keep_alive: true`, so the SQL sidecar reads the next frame
at once through its existing keep-alive serving instead of closing the socket. Requests go out in
segments that fit the socket's send buffer, so a send never waits for a peer
that waits for its answers to be read, and one receive takes every queued
answer up to the socket's receive buffer. A storage.v2 read whose payload needs
a streamed upload is not pipelined; it is sent alone through `query`. A read
answered with a classified transient failure, or left unanswered by a failed
exchange, is read again through `query` and its replay policy.
Problem: each of K independent point reads paid its own round trip; in a busy
process every round trip waits several times for the interpreter (client
acquisition, pool, a poll and a receive per frame piece), so a 32-row history
page took 142 s at p95 on the N=1000 synthetic load of the old repo's
COORD-PAGE-READS probe. Decision: pipeline the reads on the existing protocols.
Alternatives rejected: per-domain multi-get operations (four catalog operations
on both authorities, a native engine rebuild and redeployment for the same
round trips) and a thread pool (a concurrency knob that still pays every round
trip). Specs: `tests/storage/test_storage_query_many.py` (SQLite, PostgreSQL,
native) and the `query_many` cases of `tests/storage/test_storage_v2_client.py`.

`PrefetchedReads(client, requests)` names reads that several owners will make;
the first of them to ask sends all of them as one `query_many` on its own
thread (a hand-off to another thread waits for the interpreter lock in a busy
process), and the rest find their answers. An owner read path that accepts
`reads=` queries it instead of the client. It answers exactly the listed
(operation, payload) pairs, each
as many times as it was listed (two owners reading one row list it twice);
any other read, a read past those and every read after a failed exchange go
to `client.query`, and an answered `StorageError` is raised as `query` would.
It caches nothing beyond the object; its owner scopes freshness. The model
round's boundary reads use it (`lib/tasks_pkg/round_reads.py`,
[Harness performance](HARNESS_PERFORMANCE.md), "Round floor").

`PrefetchedReads.send_now()` puts the exchange on the wire from the calling
thread before anyone reads it. storage.v2's `send_query_many` declines
(`None`): the Rust client has one whole pipelined exchange
(`query_many`/`request_many`) and no split send/receive seam — Phase 3a records
that omission as adding no behaviour a Rust caller needs. The first reader
therefore sends the whole exchange through `query_many`, exactly as a client
without a split half always did; the SQL storage.v1 client keeps its
`send_many` halves. The round's boundary reads still send at the previous
round's `ready` end where the transport can split.
Specs: the `send_many` cases of `tests/tofudb/test_tofudb_v2_client.py`,
`tests/storage/test_storage_query_many.py`, and
`tests/tasks_pkg/test_round_reads_prefetch.py`.

- same command ID + same operation and canonical payload returns the committed
  response;
- same command ID + different operation or payload is `database_conflict`
  with the message `command_id was reused for a different request` on both
  authorities (`lib.storage.errors.is_command_id_reuse`; native
  `semantic_executor::COMMAND_ID_REUSED`), so a caller can tell a command it
  already had accepted from every other conflict;
- a rollback writes neither receipt nor business mutation;
- a read-only refusal or empty lease claim is not receipt-cached;
- maintenance commands use the low-priority writer lane and bounded batches.

Each resident startup uses a fresh prefix for Worker claim command IDs, even
when successive processes use the same configured worker ID. A successful
claim retains its receipt on both SQLite and TofuDB. Network retries carry
the same command ID and payload and receive the committed job and fencing
token. Execution validates that fence at its existing authority boundaries.

`turn.event.record` requires a command receipt when its typed `terminal` field
is `true`. The operation-domain declaration `receipt_when_true='terminal'`
projects to `receiptWhenTrue` in the JSON catalog and the native metadata;
SQL and native execution select the same ordinary atomic receipt boundary.
Missing, false or non-boolean flags do not select it; receipt selection does
not coerce input types.

Problem: a terminal commit settles the Attempt. Re-executing after losing its
ACK previously returned `applied: false`, so a successful completion became a
stale-attempt failure. Decision: replay the exact committed response for the
same command identity and canonical payload, including the carried event and
model-continuation result. A different payload still conflicts; rollback and
owner fences remain shared with other receipted commands. This covers transport
retries of the same command, not an unrelated later command with a new identity.
Alternatives rejected: assuming every settled attempt proves this request
committed accepts foreign/changed completion evidence; receipting every stream
frame adds unnecessary retained writes. Nonterminal events and their batches
retain their current CAS and durable-row reconciliation.

The lost-ACK regression runs through both application authorities; native tests
also verify reopen, unchanged WAL on replay and changed-payload/owner refusal.
Retention cost is one ordinary command receipt per accepted terminal intent,
under the existing receipt lifecycle; see
[storage operations](STORAGE_OPERATIONS.md#terminal-event-receipts).

Knowledge source/asset files precede metadata publication. `KnowledgePublicationAttempt`
records storage-client entry monotonically across same-receipt retries; failure afterward
may follow a commit. Only failure before every entry permits candidate deletion.
The guarded boundary includes index preparation, source naming/writing and metadata
conversion/encoding after returned visual ownership. Cleanup attempts every returned candidate,
preserves the original error and records secondary cleanup failures.
Unknown outcomes retain files; a later retry refusal cannot authorize their deletion. Successful duplicate/vanished results retain their existing cleanup semantics.
See [candidate retention](STORAGE_OPERATIONS.md#knowledge-publication-candidates).
On `O_DIRECTORY` platforms, knowledge publication fsyncs changed file directories
and ancestors through the existing data-root anchor, children first and once per
call, before metadata entry. File fsync remains strict; directory failure rolls
back new candidates without dispatch. Other platforms retain file fsync/rename only.

Command receipt encoding and admission derive from `contracts/tofudb_ir_v1.json` through
`generated_storage_receipts.py`: stored and decoded responses have no private
byte quota on either backend. Responses above 64 KiB get one private zlib level-1
attempt when their length fits the existing u32 compressed header; larger
responses retain plain JSON. Both paths retain the smaller representation.
The versioned decoder verifies exact declared output before parsing, fails
corrupt/unknown envelopes as `database_integrity`, and reads legacy plain JSON
and compressed receipts. Older 64 KiB readers cannot read newly accepted large
receipts; a binary downgrade requires a compatible reader or an upgrade backup.



`turn.steer.commit` stores only bounded injection/Turn identities and the committed
conversation revision, plus one atomic `conversation.activity` snapshot invalidation.
Neither the full Turn nor its growing injection history enters the receipt. Replay
returns the same receipt without repeating mutation or advancing the sync head.
The lifecycle boundary hydrates the current owner-scoped public Turn only after the
command service has published the live inbox wakeup. A failed post-commit read
still returns accepted steering without `latestTurn`; the committed invalidation
repairs presentation without inviting a duplicate human submission.
Both authorities store a supplied `images` list unchanged as the pending record's
`previews[0].images`; any other value stores none. Native legacy steer recovery
(`turn/recovery_index.rs`) still accepts only image-free suffix records, because
the writer that left recovery indexes stale never stored images.
An ordinary Worker event that replaces the Turn projection and omits its
steer lane preserves the committed records on both authorities. The event
keeps their existing block identities and delivery states, so a progress
update cannot discard pending input.
The resident attaches an internal consumption receipt to the successful
provider's `round_end` event. Its exact current main-lane Attempt and Worker
lease guard the same transaction that stores the event and marks the named
committed blocks delivered. The runtime proves the original carrier was in
the accepted provider request. An input that arrived after dispatch or never
reached a successful round retains its pending state.

RPC accepts named operations and JSON-compatible payloads only. SQL, paths,
connections, and transaction handles have no wire representation.

storage.v2 response frames (including chunked streams) charge the same
process-level `TOFU_STORAGE_RPC_INFLIGHT_MAX_MIB` RAM buffer threshold as v1.
Excess receive bodies use private anonymous temporary files instead of waiting
or rejecting, with checksums/decoding before file and mapping cleanup. Exact
leases track RAM/file ownership; already-encoded writes charge actual body
length. Native Rust frame/input byte admission is an independent boundary.
Native codec exceptions on the v2 wire or embedded boundary
(`ValueError`/`TypeError`) are contained as `database_protocol_error`
with the session retired and RPC metrics recorded, and the v2 request
path rejects non-finite floats exactly like v1. Client retry loops emit
at most one WARNING per operation per 30 s.
`event_batcher.close(timeout)` fails
still-queued events with retryable `database_unavailable` on timeout
instead of leaving producers hanging; the drain-first normal path is
unchanged. Storage warm-up runs one lifecycle-owned demand executor and
merges only the same client/operation/payload across passes; independent
reads never wait behind a worker count window. Completed merge entries retire.

Recent-project history uses the owner-scoped `project.recent.touch_many`
command when a project selection carries more than one root. One receipted
transaction accepts at most 32 non-empty paths of at most 4,096 characters,
deduplicates them, locks/updates them in stable path order for PostgreSQL, and
returns only `{touched}`. A lost-ACK replay therefore cannot increment usage
counts twice, owner scopes cannot mix, and a multi-root selection pays one RPC
and one receipt instead of one of each per root.

Declarative plugin manifests may expose `get`, bounded `list`, `put`,
`delete`, and same-physical-table `batch` operations. A batch is one Sidecar
command transaction, rejects duplicate keys, and carries per-row version
witnesses for optimistic concurrency. Prefix/cursor traversal remains bounded
by the manifest's `limit_max`; plugin code never supplies an expression or SQL
fragment. The startup-only `legacy_scan` action is further restricted to the
exact table, column, and ordering identifiers validated from the immutable
manifest. It exists solely for verified cutovers from tables already owned by
the authority; it is read-only and cannot delete or mutate the legacy source.

## Conversation data

`storage_conversations` is the active header/settings index.
`storage_conversation_turns` is the sole active transcript authority.
For Turn-native conversations, `messages_json` and aggregate `search_text` on
the header are frozen empty placeholders. A conversation imported before the
Turn cutover instead keeps its frozen, potentially non-empty `messages_json`
as the compatibility transcript until an explicit verified migration; runtime
writes never replace either shape with a conversation-sized message document.

SQL `conversation.get` defers selecting `messages_json` until no main-lane
Turns exist. The archive lookup is not a repeated header projection: it serves
frozen compatibility history while keeping those bytes off ordinary active
transcript reads. Keep both reads in the enclosing query snapshot rather than
unconditionally loading archives or retaining cross-request results.
`tests/storage_authority_sql/test_conversation_point_read_work.py` traces actual
SQLite statements and projection decodes, checks exact ordinary output and
owner isolation, and commits a concurrent WAL writer between header and Turn
reads to verify snapshot consistency.

The SQL legacy message overlay makes one private shallow projection copy, then
updates that copy with authoritative Turn metadata instead of copying the whole
projection again into a result dictionary. Compaction decoration still owns its
existing separate copy; nested values retain the existing shallow aliasing
contract. It neither mutates the decoded/cache projection nor reuses results
across reads. `tests/storage_authority_sql/test_legacy_overlay_work.py` compares
exact full transcripts against the prior overlay and counts removal of one
full-projection mapping expansion per Turn in mixed-actor and tool/compaction
cohorts. This is a structural work reduction; representative latency is unknown.

SQL `turn.context.read` retains its owner-scoped target row from admission and
reuses it if the ordered response page reaches that target. The operation already
runs in one SQLite read transaction, or PostgreSQL's explicitly repeatable-read
context transaction, so an identical second target SELECT adds no new evidence.
The page still reads other selected Turns, walks the same proof headers and
validates the continuation terminal; cursor checks and byte accounting stay in
their original order. This is request-local row reuse, not a query cache or a
change to transaction isolation. Native `turn/model_context.rs::Page::offer`
already consumes its admitted target once; the native path is unchanged.

Run the standalone fixture probe without application/pytest initialization:
`env -i PATH=/usr/bin:/bin .venv/bin/python3 -I -S -B tests/storage_authority_sql/probe_model_context_target_read.py`.
It executes the complete Python context owner behind explicit imported fixture
ports and an in-memory SQLite session, refusing other file opens, unprepared
imports, non-memory database connections and external-effect entry points before
owner loading. It compares the previous page reader against target reuse, checks
output/order/proof/cursor and absent-versus-null field invariants, and counts
selected-target SELECTs from two to one. Projection/validation/continuation/resume
ports are synthetic; page exhaustion uses synthetic prior byte accounting without
changing the production byte limit. This is not an adapter, codec, concurrency,
durability, native-runtime or latency verification.

Owner-scoped `conversation.get` exposes mutually explicit full, metadata-only,
and bounded message projections. A `message_window` is limited to 1..500 and
may carry a non-negative exclusive `before_sequence`; a cursor without a
window is invalid. Active Turn transcripts page through the backend-neutral
adapter contract. Frozen pre-Turn JSON archives scan only a requested first or
last page when its estimated and observed Python work stays within 128 KiB of
code units; middle pages, count/shape ambiguity, or a larger suffix/prefix use
the authoritative full decoder and then slice. Windowed reads never select or
return the unrelated aggregate `search_text` corpus.

An asynchronous title author can include `expected_title` with `title` in
`conversation.metadata.update`'s `updates`. Both Rust authorities compare the
title within the owning conversation write transaction. A mismatch returns
`applied: false, missing: false, conflict: true` with the current transcript
revision and preserves the title and recency. Authorities predating this
condition reject it as an unsupported update field.

The metadata-only `conversation.list` query accepts optional bounded
`project_path` and `title_contains` filters. The Sidecar combines them with the
required owner predicate before ordering and limiting, then applies
`settings_keys` projection before the result crosses the RPC boundary. Title
matching preserves Python `str.lower()` substring semantics across SQLite and
PostgreSQL: the authority scans keyset pages of at most 512 lightweight
`id/title/updated_at` rows, stops once the requested result bound is met, and
projects full metadata only for matches. Thus Unicode casing and literal `%`
or `_` retain the caller's established behavior without returning the whole
catalog. An explicit empty `settings_keys` whitelist projects SQL constant `{}`
instead of reading or decoding the stored settings document. Project consumers
retain only the small `projectPath` witness needed to fail closed during a
mixed-version rollout.

`conversation.activity_dates` accepts an owner, bounded candidate filters, and
an explicit strictly increasing millisecond-boundary vector. It counts each
conversation at most once per `[start,end)` interval. Turn-native rows select
only the typed JSON `timestamp` scalar plus their row-time fallback in batches
of 64; PostgreSQL keeps JSON scalar types rather than coercing numeric zero to
text. Frozen pre-Turn archives load at most four stored documents per query and
decode one at a time, preserving malformed-data failure and missing-timestamp
fallback. Only the interval counts cross the storage frame.

### Per-Turn usage projection

`conversation.turn_usage` accepts an owner, one conversation, a millisecond
window `[timestamp_gte, timestamp_lt)` and an optional
`title_fallback_characters` (0..256). It returns `null` for a conversation the
owner does not have, otherwise the header fields `id`, `title`, `created_at`,
`updated_at` and the `model`/`preset`/`effort` settings, the main-lane
`message_count`, and one row per usage-bearing main-lane message whose Turn
time is in the window: `index` (its main-lane sequence), `usage`, `timestamp`
and whichever of `model`, `preset`, `effort`, `provider_id`, `providerId` the
projection stores. Turn time is the activity time `conversation.activity_dates`
counts: the projection `timestamp` read as an integer (SQL ports the native
`tolerant_activity_timestamp`), else the Turn's creation time; a zero time is
returned for the caller to place by position. Native reads the compact
activity index and materializes only the selected Turns; SQL preselects from
the timestamp scalar. A frozen pre-Turn archive keeps raw message timestamps
and omits a row only when its timestamp is a non-zero integer outside the
window. When the title is empty, `title_fallback` is the first message's
string content truncated to the requested number of characters. The response
therefore grows with usage-bearing Turns and recorded requests, never with
transcript bytes; stored `usage` and `apiRounds` are only read. When an API-round
ledger carries usage, identity or cost evidence, `apiRounds` projects its positional rows
with only `usageReceiptId`, `taskId`, `sourceRound`, `round`, `model`,
`provider_id`, `providerId`, `requestTimestampMs`, `pricingEvidence`, public
`usage` counters (no private dispatch or wire diagnostics), and recorded `cost`
when present. Receipt-only Turns return an empty aggregate `usage` object.
Unpriced rows remain distinct from zero-cost quotes; the scan can
retain their known token populations without assigning a price. No receipt or
quote is synthesized by storage.
MyDay folds the original quote components instead of resolving current rates
on flattened Turn counters. Within an owner's scan it counts an identifiable
request only once (including copied clone history), not once per containing
conversation. Compatible copies fill missing counters field by field before any sum; conflicting
evidence marks the scan partial. Unallocated Turn-level tokens are disclosed
separately in the conversation breakdown, never assigned to request buckets.
When residuals refer to overlapping unknown request sets, the scan reports the
largest witnessed residual in each connected group as a lower bound, not their sum.
Anonymous unpriced rows cannot prove disjoint coverage. Their counters are
not assigned to additive request buckets. Positive anonymous witnesses make
residual coverage ambiguous: the scan retains the greater of the independently
named coverage and the largest anonymous witness, not their sum or a claim
about unique requests. Empty anonymous placeholders do
not suppress otherwise disjoint named residuals.
A sampled dispatcher attempt-start wall clock is distinct from an estimated
start derived from completion minus latency. Native pricing currently reads
its callback clock during price resolution, not a witnessed transport send
clock; this does not establish request-time peak pricing for native calls. Legacy rows without an immutable ID (including rows whose task ID was remapped
by cloning) cannot be safely deduplicated across copies: cost remains a partial
estimate and must not become a settled day. Clone-level ancestry alone does not
identify a specific paid round in already-copied history; Turns without a request ledger still use the legacy estimate.
Unpriced ledger entries are excluded from the priced total and mark the day
partial. Incomplete scans and legacy aggregate estimates are not pinned as
new settled history. Backfill sums the stored CNY components, not rounded
per-request totals. Date windows still use Turn timestamps, not per-request midnight
attribution. Settled calendar caches are not rewritten by deployment.

Problem: the daily-report calendar priced each message's `usage` by hydrating
whole transcripts of every candidate conversation, so its memory and storage
work grew with transcript bytes. Decision: a read-only projection of exactly
the attribution inputs. Alternatives rejected: windowed transcript reads
still transfer every message body in the range; a write-time cost ledger would
add a second durable cost authority beside the Turns and their invalidation
rules.

At rest, a versioned private projection codec interns only tool-segment
``input`` / ``result.content`` values that are exactly equal to the uniquely
identified ``toolRounds`` copy. Every semantic read hydrates those references
before mutation, search extraction, or return, so the public turn/API contract
is unchanged; divergent, ambiguous, partial, and future shapes remain verbatim.
Malformed or unknown codec references fail closed as ``database_integrity``.
Turn-native rows are converted only by their next ordinary write—there is no
startup scan or rewrite competing for the authority writer. Frozen pre-Turn
conversation archives remain readable in their plain form. An explicit
physical offline deep-clean may apply the sequence form of the same codec
message by message, but only after an exact canonical round-trip and only when
the stored document becomes smaller; repeated passes are write-free.

Conversation search is an eventually consistent, rebuildable projection. A
turn or lifecycle mutation writes only one small version-token dirty marker to
`storage_projection_outbox` in the authority transaction. Search-text
extraction, historical scans, and projection I/O never run inside the user
transaction or the authority writer. An acknowledgement deletes only the
exact token the worker read; a concurrent mutation replaces that token and
therefore cannot be lost behind a stale acknowledgement.

The search-v2 authority is [`contracts/conversation_search_v2.json`](../contracts/conversation_search_v2.json).
SQLite materializes `storage_search_conversations`, compatibility
`storage_search_turns`, and field-preserving `storage_search_chunks` in a private
host-local `turn-search-v1.sqlite3` (disposable format 2), keyed
by a hash of the authority data root. The file is disposable, quick-checked on
open, and discarded and rebuilt on corruption. The local SQL projection has
no corpus-byte admission quota; `TOFU_TURN_SEARCH_PROJECTION_MAX_MIB` is retired.
Indexed rows follow owner-scoped source/generation deletion and rebuild lifecycles. Search failure degrades only search; it does
not revoke authority readiness or roll back a user write. PostgreSQL uses the
same tables in the shared database but writes them through independent,
separately committed maintenance transactions.

The Sidecar owns the projection worker. It drains a bounded dirty batch and,
after the default 60-second startup delay, advances historical backfill even
while dirty writes continue. Each conversation job reads one 8-row/2-MB source
page per invocation; backfill visits one header at a time. Settled main-lane
Turns, frozen pre-Turn messages, retained compaction archives (including admitted
compressed messages), and titles contribute. Original wording, content,
translation, and thinking remain separate 4096-character chunks with 512-character
overlap, removing the former 10-KB text-head cutoff. Plain Turn reads select
public text rather than transferring giant tool payloads. Checkpoint/patch heads
use the canonical hydration owner. Individual oversized/corrupt sources leave
persistent partial-coverage evidence; source-generation races retry instead of
being acknowledged as permanent skips. Counters are conservative diagnostics,
not exactly-once per-source accounting. Reset clears them and restarts backfill.

Format upgrades rebuild only the disposable index. Generation tokens preserve
replay and retire old rows after completion; multi-page rebuilding is eventually
consistent, not an atomic whole-conversation snapshot. Local growth is rejected
before commit with database/WAL reserve; capacity failure rolls back the projection
transaction, never the authority write. Search-status reads use a worker snapshot
rather than borrowing the projection writer.

Queries return owner-bound keyset continuations, including empty partial pages,
without the old 5000-conversation scan cutoff. Phrase/title/ID results precede
cross-Turn all-word results, ordered by recency and ID within each phase. SQLite
trigram acceleration has a 500000-VM-step ceiling; exhaustion switches to a
resumable portable scan instead of restarting the expensive query. Portable
queries inspect at most 256 headers and 512 chunks per page, in 16-chunk batches;
word bits and the intra-conversation chunk key survive continuation. Only bounded
snippets and one owner-scoped metadata batch cross the application boundary;
search never hydrates transcripts or whole settings documents for visible hits.
This projection/indexing path applies to SQLite/PostgreSQL; live PostgreSQL
execution remains a separate opt-in verification lane.
The pre-authority Rust projection builds invisible generations and atomically
publishes headers, text visibility and the owner partial-source counter. Public
text fields use 4096-character chunks with 512-character overlap; per-chunk Bloom
summaries reject negatives before text reads. Pages admit at most 256 headers
and 512 chunks, carry keys/word bits in an 8192-byte source/owner/query-bound
cursor, and restart pending matches when their generation changes. Original user
wording wins consistently across accelerated and portable scans. Source pages
admit eight Turn/archive rows and 2000000 materialized bytes; oversized archives
remain explicitly partial. Owner budgets include staged/active headers, titles
and chunks, including conversations with no text. Generated native limits come
from the search contract through `scripts/gen_tofudb_ir_contract.py`.
The Rust daemon can opt into a dedicated absolute persistent projection directory outside the authority. Its sole maintenance worker first enqueues at most 16 inline backfill headers (128 KiB of source values), then drains at most 16 token-valued dirty conversations through the pending durable backfill cursor. This avoids rebuilding the initial dirty corpus twice while preserving complete explicit later backfills and mutations on either side of the cursor. Source snapshots end within the round; the worker reads its 8-row/2000000-byte Turn/archive pages from one batch-scoped pinned read replica (the snapshot read lane), so a slow-mount source page never holds the foreground authority mutex against a writer, and acknowledges only exact observed tokens through a brief writer acquisition. The combined Turn/archive source read is bounded to 1,024 pages; exhausting that budget atomically publishes explicit partial coverage and acknowledges the observed tokens, so unchanged oversized sources do not retry forever or block later conversations. New source mutations can rebuild and clear partial coverage. Each invalidation gets a fresh persisted 128-bit token, preventing stale acknowledgements across marker deletion/recreation; old 8-byte tokens remain readable. Disposable format upgrades bind the source authority UUID and persist a pending marker until source backfill scheduling commits. Repeated work reuses an already published matching generation, while a changed source resets only that owner’s projection ranges. `conversation.search` uses a separate deadline-bounded projection mutex, returns a retryable capability error when unavailable, and never acquires or fails the foreground authority. Capacity is 2% of launch-observed free space clamped to 128 MiB..4 GiB per owner. `turn.search.backfill` remains a scheduler and legacy aggregate search fields remain non-authoritative. The separate `backfill-activity-index` operator command is explicit existing-authority maintenance: it holds the normal authority lease, persists a building cursor, materializes at most 256 source headers/16 MiB per transaction, and requires repeated invocations until `complete=true`; foreground mutations maintain membership while building, and neither daemon open nor startup performs this retrofit scan.

This split follows the same durable-authority/projection boundary visible in
the vendored Codex state runtime: Codex keeps state, logs, queues, and
paginated thread history in separate SQLite databases, and explicitly refuses
to retrofit a full `VACUUM` during startup because maintenance would contend
with foreground writers (`codex/codex-rs/state/src/sqlite.rs`). Tofu goes one
step further for a network-mounted authority by placing rebuildable search on
a host-local database and rejecting automatic page relocation before it
reaches the authority writer.

Header deletion/restore/clone is defined by
[`contracts/conversation_lifecycle_v1.yaml`](../contracts/conversation_lifecycle_v1.yaml):

- delete atomically moves the header and normalized turn graph to `storage_conversation_trash*`, removes executable state, and makes every
  active query/write observe “missing” immediately;
- restore atomically rebuilds active rows without attempts or live latches;
- clone atomically creates a new terminal graph and remaps executable
  identities; the browser never uploads a message array;
- maintenance permanently purges trash after 30 days in bounded oldest-first batches.

Tofu-DB compiles delete, restore, purge, and clone through bounded lifecycle primitives. Delete pins recoverable header/Turn/tombstone ranges and detaches active indexes, attempts, and sync replay without walking transcript rows. Restore mounts those ranges, overlays a normalized header, advances revision plus a conversation execution epoch, repairs the exact owner count, and removes trash metadata/pin in one receipt-backed commit. Turns from older epochs project as inert: attempt/run latches disappear, live status becomes interrupted, and runtime/tool presentation is terminalized; post-restore Turns inherit the new epoch. Clone reads one OCC snapshot capped at 2,000 Turns, 8 MiB of projection, and 1,000 archives, atomically creates a new header/lane graph/index/identity-claim set, remaps Turn/task/archive/parent identities from the command, and copies no attempts or executable latches. Archive transcript, summary, and receipt documents are separately blob-capable: summary updates never rewrite transcript payload, and same-owner clone reuses immutable content-addressed blocks. Live source projections are terminalized while source execution remains unchanged. Identity claims remain fenced until bounded tombstone pruning or purge, and legacy randomly keyed attempts also require an active header. Explicit backup/GC traversal follows persisted stream segments and owner-bound versioned-document, command-receipt, and logical-outbox blob graphs from active or pinned Entity leaves without transaction history; normal open and foreground delete/restore operations never scan values. Payload-segment compaction and certification remain authority gates; any lifecycle action whose foreground cost or temporary bytes scale with a 90 GB transcript fails closed.

Conversation Sync v3 owns turn commands, snapshots, and replay; see
[CONVERSATION_SYNC_V3.md](contracts/CONVERSATION_SYNC_V3.md).

## Paged Turn storage

Owner decision 2026-11-08: Turns are stored in pages instead of one snapshot,
removing the single-Turn ceiling. Stages 1 (the paged read) and 2 (model
context) are current; the rollout below names what each later stage changes.

**Problem.** Both authorities store, validate and return a Turn as one
reconstructed document, so a Turn is capped near 64 MiB and every structural
write costs O(Turn).

- Native: the Turn document is bounded by `MAX_TURN_SNAPSHOT_BYTES`
  (67,043,328; `turnSnapshots` in `contracts/tofudb_ir_v1.json`). A live Turn is
  a projection-head checkpoint plus at most 64 patches (1 MiB) and text-tail
  pages; every structural write materializes the checkpoint and a fold rewrites
  the whole projection. `validate_settleable_turn_size`
  (`packages/tofu-db/src/turn.rs`) refuses a non-terminal write once the
  materialized envelope plus the terminal reserve (one 8 MiB request, the
  96 KiB timing trace and 1 KiB, or the measured restart settlement) exceeds
  the bound, and whole-Turn responses stop at `MAX_TURN_RESPONSE_BYTES`. A
  2,269-round Turn reached it
  ([TASK_EVENT_DELIVERY.md](TASK_EVENT_DELIVERY.md#a-turn-at-its-settleable-ceiling-closes-instead-of-wedging)).
- SQL: one `projection_json` value per Turn and every read or write through one
  64 MiB `storage.v1` frame (`lib/storage/protocol.py`), with no reserve, so the
  same Turn fails as a frame refusal instead of a typed verdict.
- The producer already elides the oldest tool results once `toolRounds`
  payloads pass 16 MiB (`compact_tool_rounds_for_frame_budget` in
  `lib/storage/storage_projection.py`, env
  `TOFU_TOOL_ROUNDS_FRAME_BUDGET_BYTES`): durable evidence is lossy and governed
  by a knob.

The 8 MiB `storage.v2` frame is not the limit: the transport already streams
large requests and responses in chunks without an aggregate quota. The limits
are the domain bounds above, which exist because each path holds the Turn as
one value:

| Path | Whole Turn needed? |
|---|---|
| Producer projection and patch diff (`lib/turn_lifecycle.py::_task_projection`) | In process only; storage receives patches |
| Native structural writes (`stage_projection_update`, `store_event_projection`, `execution_frame::record`, `text_tail::append`) | No: a patch touches the tail or one page |
| `validate_settleable_turn_size` and the terminal reserve | No: the head and the touched page |
| Settlement (`append_settled`, terminal events, `turn.recover`, settled projection edits, visible sync) | No: settlement rewrites only the head |
| Envelope-only callers of `materialize_turn` (status transitions, deletion closure, attempt creation, event listing, metadata reads) | No: head only |
| Public reads (`turn.get`, `turn.list`, `list_delta`, sync snapshot/page, legacy messages, transcript archive, export) | No: head plus the pages within a response window |
| Model context (`turn.context.read`, `build_api_messages`) | The assembled context, in process, not in one response |
| Search source extraction, clone, snapshot transfer, trash/restore | No: page by page or by recoverable range |
| Browser TurnStore (`frontend/src/core/turn-state.ts`) | No: head plus loaded pages |

**Decision.** A Turn is a head plus ordered pages.

1. Paged members are `toolRounds`, `segments`, `apiRounds` (split between
   items) and `content`, `thinking` (split between Unicode code points). Every
   other projection field is bounded by its own schema (for example
   `activityTimeline` and `timingTrace`) and stays in the head with the Turn
   envelope.
2. The page bound is one `storage.v2` frame payload (`frame.maximumPayloadBytes`,
   generated as `MAX_FRAME_PAYLOAD_BYTES` in `lib/storage/generated_v2_semantics.py`
   and `generated_storage_v2::MAX_PAYLOAD_BYTES`), the smallest frame of the
   storage transports. A page always admits one unit, so only a single item
   larger than a frame exceeds it, alone on its page and through the existing
   streamed response. The ceiling moves from the Turn to its largest
   indivisible item (`MAX_TURN_SNAPSHOT_BYTES`). There is no other size, count
   or threshold.
3. Read contract, `turn.projection.page` on both authorities (stage 1):
   `{user_id, conversation_id, turn_id, page, projection_revision?}`. Page 0
   carries `turn` (the `turn.get` record without its paged members) and
   `pagedMembers` (member to length); every page carries `members` (member to
   `{start, items}` or `{start, text}`, contiguous per member, in member
   order), `page`, `pageCount`, `projectionRevision` and
   `contract: tofu.turn-projection-page/v1`. A different `projection_revision`
   answers `{stale: true, projectionRevision}` and the reader restarts at page
   0; an absent Turn is `null`; a page past the last is
   `database_protocol_error`. Concatenating each member reproduces `turn.get`
   exactly. Each authority measures its own encoding, so boundaries are
   authority-private: readers never compare them across authorities or
   revisions. Stage 1 slices today's single document; implementations are
   `lib/storage/turn_projection_pages.py` (SQL) and
   `packages/tofu-db/src/turn/projection_page.rs` (native).
   Page fences (stages 3 and 4 serve them): every page also carries
   `pageRevision`, the projection revision at which its slices (member names,
   starts and contents; for page 0 also the head) last changed, and page 0
   carries `pageRevisions` for every page. A request may carry
   `page_revision`; the page answers stale when its current `pageRevision`
   differs or it no longer exists, and a `projection_revision` given as well
   still applies. Equal page revisions mean byte-identical slices and starts,
   so any change to a page's content or offsets, including a shifting
   `remove`, bumps it. Reporting the current projection revision for every page
   is always correct; a single-document Turn does so. The one client reader is
   `read_turn_projection` / `read_paged_turn` in
   `lib/storage/turn_projection_pages.py`. It returns the Turn at exactly the
   revision of the page 0 that completed the read, or `null`. It fences later
   pages by page revision when page 0 advertises them and by projection
   revision otherwise, and after a stale answer restarts at page 0 keeping each
   held page whose revision page 0 still advertises. A read pinned to one
   revision raises `TurnProjectionRevisionMoved` instead of restarting.
4. Physical layout (stages 3 and 4). Sealed pages hold a prefix of the member
   sequence; the head holds the envelope, head fields, the unsealed tail and a
   `tofu.turn-pages/v1` manifest (per page: start offsets, encoded bytes,
   SHA-256 and the revision that last wrote it). A write that would grow the
   tail beyond one page seals its prefix in the same transaction. A patch into
   a sealed index rewrites that page copy-on-write, so every existing patch
   stays valid and costs the pages it touches; array-shifting `remove` and
   `truncate` (resume rollback, manual compaction) rewrite the affected pages
   and offsets. Folds rewrite only the tail and manifest.
   - Native: the head stays the Turn document under its key, with metadata
     summaries, the patch chain and text-tail pages applied to the tail. Pages
     are owner-bound versioned documents keyed by conversation, Turn and page
     ordinal in a namespace inside the conversation's recoverable ranges, so
     trash, restore, purge, GC and backup follow them. A paged head uses a
     storage kind older engines refuse: a downgraded binary fails closed
     instead of reading a truncated projection.
   - SQL: a `storage_turn_projection_pages` table (Turn, ordinal, owner,
     offsets, page JSON, bytes, digest, revision) plus trash rows; the manifest
     rides in the private projection codec as version 2, which older Sidecars
     refuse as `database_integrity`. Both authorities use the stage-1 planner.
5. Validation, reserve and settlement are per page. Each page fits its bound
   or is one item within `MAX_TURN_SNAPSHOT_BYTES`; the head plus the terminal
   reserve fits `MAX_TURN_SNAPSHOT_BYTES`. Settlement writes only the head and
   seals the final tail, so the reserve guards the head alone, and a
   non-terminal write that would cross it seals first instead of being
   refused. The settleable refusal remains only for head fields that cannot
   page. The SQL authority applies the same head check, removing today's
   parity gap.
6. Readers: model-context assembly takes a Turn that does not fit its context
   page as its page-0 head and fetches the pages under the same history proof
   and revision: `turn.context.read` returns a Turn with more than one
   `turn.projection.page` page as `{pagedTurn: head}`, and
   `ModelContinuationStore.read_context` reads it with `read_paged_turn` pinned
   to the head's revision; a moved, deleted or changed Turn restarts the context
   read under a fresh proof
   ([Paged Turns in context reads](TOFUDB_CONTEXT_READ.md#paged-turns-in-context-reads)).
   Sync snapshots, history pages and Turn reads deliver a paged
   Turn as head plus the newest pages within `windowBytes` and an older-page
   cursor. Replay keeps positional patches for the tail (logical indexes); a
   patch into a sealed page becomes a page invalidation that a browser refetches
   only for a page it holds. Whole-Turn operations either read page by page or
   keep their bound and refuse beyond it with an error naming
   `turn.projection.page`.
7. Compatibility: an existing single-document Turn is a Turn with no sealed
   pages; readers accept both and nothing is backfilled. Until stage 7 every
   Turn stays within `MAX_TURN_SNAPSHOT_BYTES`, so no stage creates a Turn that
   an unmigrated consumer cannot read.

Rollout; every stage lands alone with its tests and behavior changes only in
stage 7:

| Stage | Change (owners) | Executable specification |
|---|---|---|
| 1, current | `turn.projection.page` over single documents (`lib/storage/turn_projection_pages.py`, `operations_pkg/_turns_read.py`, `turn/projection_page.rs`, generated catalogs) and the shared client reader | `tests/storage/test_turn_projection_pages.py` and `test_turn_projection_reader.py` on SQLite, native and PostgreSQL; the `turn projection page` differential script; `turn::projection_page::tests` |
| 2, current | Model context reads oversize Turns by page (`turn/model_context.rs`, `operations_pkg/_model_context.py`, `lib/storage/model_continuation.py`, `contracts/model_context_v1.schema.json`) | `tests/model_routing/test_model_context_read.py` with a Turn above one page on SQLite, native and PostgreSQL (identical messages, witnesses and proofs; a revision that moves mid-read; a deleted Turn), `tests/storage/test_model_context_paging.py`, `turn::model_context::tests` |
| 3 | Native physical pages (`turn.rs` writers and validation, `text_tail`, `execution_frame`, `metadata_summary`, clone, trash ranges, migration export) | engine unit plus commit-fault and reopen tests, `large_turn_restart_recovery.rs`, the differential suite and the stage-1 spec unchanged, measured fold cost |
| 4 | SQL physical pages (`schema.py` migration, codec version 2, `turn_projection_head.py`, `_turns_*` writers) | SQL contract suite on SQLite and PostgreSQL, migration tests, the stage-1 spec unchanged |
| 5 | Sync v3 paged Turns (`contracts/conversation_sync_v3.yaml` page read and invalidation, generated clients, `turn-state.ts` and `projection-patch.ts` offsets) | wire fixtures, TurnStore tests, browser reload of a paged Turn |
| 6 | Remaining whole-Turn readers (`conversation.get` messages and export, legacy messages and transcript archive, search sources, clone, snapshot transfer and the migration toolkit) | `tests/conversation/test_whole_history_reads.py`, transcript-archive, clone and migration suites |
| 7 | Lift the ceiling: head-only `validate_settleable_turn_size`; delete `compact_tool_rounds_for_frame_budget` and `TOFU_TOOL_ROUNDS_FRAME_BUDGET_BYTES`; re-scope the ceiling section of TASK_EVENT_DELIVERY.md | a Turn of about 2,300 tool rounds above 64 MiB settles completed and reads back by page on SQLite, native and PostgreSQL |

**Alternatives rejected.** Raising `MAX_TURN_SNAPSHOT_BYTES` or the response
bound, or streaming whole Turns, moves the cliff, keeps O(Turn) folds and
materialization, and leaves SQL at its 64 MiB frame. Producer elision or
truncation, today's frame budget, loses durable evidence and is a knob. Fixed
item counts or one page per tool round make the count a knob, multiply rows
and still let a row exceed a frame. A separate append-only page log adds a
second publication and recovery authority beside the Turn; attempt events
already replay history but give no random access. Paging only settled Turns
leaves the live ceiling and O(Turn) folds. Sealed pages that refuse patches
would wedge Turns, because producers address any index (normalization,
translation, rollback). Byte-exact cross-authority boundaries would make
encoder differences (float spelling) a contract; readers need only coverage,
order, bound and revision. Fencing pages only by the projection revision
would make every read of a sealed page stale on each tail patch, so a
streaming Turn could not be paged back through by a reloaded browser or
reassembled by a reader. Per-reader assembly helpers would each
reimplement the fence, restart and validation rules.

## Transaction model

### SQLite

- One physical read-write connection serializes all writes; read-only pooled
  connections cannot upgrade to writers. A caller's deadline therefore has to
  cover the authority's own observed service time (queue wait and the
  in-flight COMMIT included): `lib/storage/deadline_policy` owns that budget,
  and no writer may substitute a constant for it (2026-10-14
  `credential.touch`, 2026-11-26 one heartbeat COMMIT outlasting a private
  250 ms budget). A maintenance write cannot preempt a COMMIT already in
  flight — one physical writer means one commit boundary.
- Validated RPC handlers start on demand; no local handler-count permit
  refuses an independent request. Framing/authentication and real worker-start
  failures keep their authority.
- **storage.v1 sockets are kept alive.** A client request carrying
  `keep_alive: true` that authenticates is answered with
  `keep_alive: {idle_timeout_ms, idle_reuse_connections}`, and the handler
  then waits for the next frame on the same socket; any other request keeps
  the one-shot half-close. Clients borrow exclusive sockets through
  `lib/storage/session_pool.py`, the pool storage.v2 already used: retention
  follows the advertised idle reuse count (the Sidecar's
  `TOFU_STORAGE_RPC_CAPACITY`), never admission; a socket idle past half the
  advertised timeout, failing its non-blocking liveness peek, or ending in any
  transport error is retired. Cancellable commit watches keep private
  sockets. Each frame is still authenticated; an idle socket holds no active
  RPC charge, and the idle-edge heap trim runs on its own thread.
  Problem: every RPC paid a connect, an accept and a handler-thread start —
  0.27 ms of a 0.34 ms point read — and the single accept thread capped the
  Sidecar near 1,200 RPC/s. Decision: reuse the socket and the
  pool owner. Alternatives rejected: a second pool implementation (duplicate
  lifecycle); a client-side socket cache without a server idle policy (the
  server's idle close would race a written request); a thread pool in the
  accept loop (keeps the connect and accept).
- **Demand-created readers are kept until they idle out.** The shared
  `connection_pool.py` reuses idle connections newest-first and no longer
  closes one on release because the idle count passed the reuse hint
  (`TOFU_STORAGE_SQLITE_READ_POOL`, PostgreSQL's pool size): a surplus beyond
  the hint closes once it has idled for `idle_lifetime_s`, the existing
  lifetime bound. Problem: every SQLite reader re-parses the whole schema (255
  objects, ~0.8 ms) on its first statement, inside SQLite's global allocator
  mutex, and frees it on close under the same mutex. A burst above the hint
  therefore closed and re-created connections on every release; once requests
  stopped queueing behind the accept loop that churn became 7.2 cores of
  mutex contention and starved the writer (371 streamed events in a 3x phase
  instead of ~4,000). Decision: retention follows demand and decays through
  the existing lifetime. Alternatives rejected: raising the hint (a tuned
  constant that still churns above it); an admission cap on concurrent reads
  (hardware/capacity limits on work are forbidden).
- **SQLite durability is unchanged.** WAL and `synchronous=FULL` (a WAL
  sync before every acknowledged COMMIT) stay; the fastpath shipper still
  owns checkpoints when active. Alternatives rejected (2026-11-15):
  `synchronous=NORMAL` (weakens acknowledged durability);
  `locking_mode=EXCLUSIVE` (shuts out the read pool); moving the authority
  to a local disk (the host has no persistent local volume,
  [native authority placement](STORAGE_OPERATIONS.md#native-authority-placement)).
  Measurements: [SQL Sidecar on DolphinFS](STORAGE_PERFORMANCE_CHARTER.md#sql-sidecar-on-dolphinfs-2026-11-15).
- **Checkpoints run beside the writer.** Problem: SQLite's automatic
  checkpoint (`wal_autocheckpoint=4096`) runs inside whichever writer
  COMMIT leaves the WAL at 4,096 frames or more, on the single writer
  thread, so every queued job waits while it copies; after a settlement
  herd that was 0.1-0.9 s even with coalesced page runs, and
  `worker_job.complete` still moved with where the crossing landed
  ([Checkpoint page runs](STORAGE_PERFORMANCE_CHARTER.md#checkpoint-page-runs-the-two-regressions-2026-11-17)).
  Decision (`adapters/sqlite_checkpointer.py`): the writer always runs
  `wal_autocheckpoint=0` and `WalCheckpointer` keeps SQLite's rule on its
  own connection: after each writer commit, while the WAL holds 4,096
  frames or more and some are not backfilled, it runs one `PASSIVE`
  checkpoint, which takes no write lock, so commits continue while it
  copies (at coalesced speed with the shim, see above). SQLite
  restarts the WAL only at a write transaction that begins with the WAL
  fully backfilled, and a writer committing back to back always begins
  while the checkpointer copies its previous commit, so between batches the
  writer finishes a due checkpoint itself when less than 4,096 frames are
  left to copy; a larger backlog stays with the checkpointer. With the shim
  its SQL functions `tofu_wal_frames()` and `tofu_wal_backfilled()` read the
  wal-index for both decisions. Without the shim the checkpointer still
  runs: one `PASSIVE` commit pass reports and applies the same 4,096-frame
  rule, so an unavailable optional C build can never move the copy back
  inside a writer COMMIT. Only the writer-side remainder and the coalesced
  page runs require the shim. 4,096 remains the existing checkpoint size;
  nothing new is tuned.
  Why the WAL must restart: on DolphinFS the first touch of each 32 KiB
  wal-index region a growing WAL needs costs about 1 s on the writer
  (measured: commits that crossed into a new region took 1.08-1.18 s, all
  others p50 1.4 ms), and a WAL that never restarts touches a new region
  every 4,096 frames.
  Reconciling the 2026-11-15 rejection: that background checkpointer
  copied one page per call and left the restart to chance; the measured
  failure (a 25,011-frame WAL and event p99 3.1 s at 5x) is this one. The
  first version of this change repeated it on DolphinFS (a 168,751-frame
  WAL during the seed, 1.2 s `turn.create_pair` at 1x). Coalesced
  concurrent copies and the writer-side remainder are what keep the WAL
  restarting. Its "no 1x/3x win" was measured on `/dev/shm`, where page
  writes cost microseconds and the inline checkpoint was cheap. Alternatives rejected: a checkpoint on the writer
  thread when its queue is empty (a herd's completions arrive about 1 ms
  after their settlement commits are acknowledged, so the writer is
  "idle" exactly when they arrive and they wait behind the copy; an
  interrupted one restarts from scratch and never finishes at 5x);
  checkpointing before a large commit (a herd batch alone exceeds 4,096
  frames, so its own commit still crosses); a writer-side checkpoint of
  any size (that is the stall); a smaller `wal_autocheckpoint` (a knob).
  Specs: `tests/storage_authority_sql/test_sqlite_checkpointer.py`.
- The ordered SQLite writer accepts waiting jobs without a count quota.
  `TOFU_STORAGE_SQLITE_WRITER_QUEUE_CAPACITY` is a legacy sizing hint for
  shared RAM/metric policies. Writer acquisition uses the caller deadline,
  without a separate priority-lane timeout. Expiry removes a still-queued
  operation; a job already drained into a batch keeps its cancellation fence.
- Query-only SQLite connections are created on demand. Configured read counts
  size idle reuse; all borrowed/connecting readers remain owned until returned
  or retired. Close rejects new leases and joins existing ones before closing
  caches, idle handles and the authority anchor. Age/idle rotation and rollback
  poisoning retire handles without reducing future reader eligibility.
- Backlogged compatible writes share group commits, while each logical job
  keeps its own deadline, savepoint, result, and rollback behavior. The sole
  cross-domain writer receives one launch-probed, bounded 8..64 MiB personal
  page cache (`TOFU_STORAGE_SQLITE_WRITER_CACHE_MIB`; explicit ceiling
  256 MiB); readers retain SQLite's lean cache.
- Each backend owns one reconstructible, revision-keyed live Turn projection
  cache (`TOFU_STORAGE_TURN_PROJECTION_CACHE_MIB`). Probe failure uses 16 MiB,
  the 8 GiB reference host uses 32 MiB, adaptive personal mode stops at
  128 MiB, distributed mode uses 256 MiB, and explicit values stop at 1 GiB.
  Entries expire after ten idle minutes; charged bytes are three times
  canonical stored bytes to cover hydrated Python containers, and they are the
  only capacity bound. An entry count also evicted live baselines once
  concurrent live Turns outnumbered it, so every event reloaded and refolded
  its durable projection (`test_turn_projection_cache.py` keeps 1,000 live
  Turns within the byte budget). Revision/owner/conversation/Turn/attempt
  mismatch, terminal settlement, backend close, or LRU pressure discards an
  entry and safely reloads durable authority.
- Durable event batching retains frozen canonical payloads through ACK.
  Launch-probed bytes size RAM/file representation; excess bodies use owned
  anonymous files, with no pending item/aggregate-byte admission quota.
  Batches still compose at most 500 events / 60 MiB below the storage.v1 frame.
- Event serialization and individual frame bounds are validated before
  acceptance. Confirmation/flush expiry removes only unclaimed work and closes
  its representation. A claimed event's producer awaits its batch's outcome,
  bounded by the batch RPC's own deadline (or the worker's exit), so a row is
  never re-sent while its batch is in flight; after a settled failure the one
  `event.append` fallback
  relies on natural-key deduplication by `(task_id, sequence)`. The 1 ms gather
  window preserves concurrent-stream amortization and commit-before-visibility.
- Commands use `BEGIN IMMEDIATE`, caller-bounded waits, and progress-handler
  deadlines. Rollback precedes error classification. A COMMIT failure may replay only with a durable receipt or a still-active transaction observed before successful rollback; absent transaction evidence means unknown delivery. Batch failures retain the exact uncertain segment: its receipt-free jobs fail once, while receipt-backed and later unexecuted jobs retain service. Raw callbacks have no implicit replay.
  Diagnostics publish the current `begin` / `execute` / `commit` / `rollback` / `post_commit` phase. Problem: rollback after a completed COMMIT cannot undo its effects. Decision: carry receipt authority and inspect transaction state before rollback. Alternatives: unconditional batch fallback can duplicate mutations; disabling all retries would also discard proven rollback and durable-receipt recovery. See [SQLite transaction semantics](https://www.sqlite.org/lang_transaction.html) and `test_sqlite_commit_delivery.py`.
  **Batched failures wait for their segment.** Problem: a group-commit member
  that failed inside its savepoint (for example a `record.put` version
  conflict against an earlier member's still-uncommitted write) was answered
  before the segment committed. Its caller could read the pre-segment state
  through the query pool, and if the segment rolled back the conflict was
  spurious.
  Decision: a failed member's error is delivered with its segment's COMMIT;
  when the segment rolls back, the member stays pending and the batch retry or
  per-job fallback re-evaluates it against durable state (its savepoint left no
  effects). Alternatives rejected: re-reading on the client after a conflict
  only narrows the window and leaves the spurious-conflict case; disabling
  group commit for CAS writes reintroduces one fsync per write.
  A failed ROLLBACK on the sole writer is a writer-fatal event: it logs
  ERROR, fences the writer (new submissions and queued jobs fail fast with
  retryable `database_unavailable` "poisoned"), counts
  `writer.rollback_failures`, and hard-exits through the same watchdog
  semantics so the supervisor restarts the Sidecar — a poisoned writer
  never silently serves another job. A failed rollback on a read-pool slot
  closes and discards the slot (WARNING) and the pool replenishes it,
  mirroring the PostgreSQL `broken=True` rule. If the writer thread does
  not exit within the close join budget (e.g. FUSE-wedged), `close()`
  skips the cross-thread connection close and logs a warning rather than
  running a wedged thread onto a closed handle. `SQLITE_FULL` maps to
  non-retryable `database_unavailable`: a full volume does not heal inside
  an RPC deadline and no longer burns backoff retries.
- Writer commit latency and application event-persist latency retain only a
  recent sample window derived from that same waiting-job budget: 2,048 on
  probe failure, 4,096 on the 8 GiB reference profile, and 32,768 in
  distributed mode/hard maximum. Metric snapshots copy under their short
  observation lock and sort outside it, so a scrape cannot stall commits.
- A statement stalled 15 seconds past its deadline is interrupted. Because
  SQLite cannot interrupt a kernel-blocked commit/fsync, a writer still stuck
  60 seconds past its deadline hard-exits only the Sidecar; the supervisor
  restarts it and WAL recovery preserves the committed prefix. The writer-side
  WAL checkpoint can block the same physical writer after the preceding batch
  has acknowledged, with no caller deadline. It publishes a separate maintenance
  `checkpoint` phase and uses the existing default writer transaction budget
  and the same watchdog bounds. Neither the acknowledged batch nor the next job
  owns that deadline. The watchdog validates the sampled work and acts under
  the writer handoff lock, so a delayed watchdog cannot interrupt a successor
  or restart the Sidecar for work that already retired. The watchdog retains
  the latest interrupted stall in memory while the process is alive; it does
  not wait for logging or stack dumps. On a fatal stall the supervisor sees
  exit code 75; in-process diagnostics may be lost. Both bounds are explicit
  and fail configuration if the hard bound is not greater.
- WAL, `synchronous=FULL`, foreign keys, and bounded checkpoints remain on.
- Personal startup probes the filesystem that actually contains `data/` and
  reserves 1% of its capacity, clamped to 256 MiB..2 GiB. The Sidecar refuses
  startup below that floor; `TOFU_STORAGE_MIN_FREE_BYTES` is the explicit
  operator override.
- FUSE is accepted only after lock, fsync, atomic-replace, and WAL-recovery
  preflight succeeds; durability is never weakened to accommodate a mount.
  Preflight latency is reported as `fsync_ms` and never refuses startup: a
  slow or loaded mount that passes these checks is still durable ("Hardware
  never limits work", [RESOURCE_CONTROL.md](RESOURCE_CONTROL.md)), and the
  statement deadlines and writer watchdog above bound individual stalls. A
  startup latency threshold (formerly `TOFU_STORAGE_PREFLIGHT_MAX_MS`, now
  ignored) is rejected: any threshold refuses all storage on a busier host,
  and a default-off switch gets turned back on.
- **The Sidecar places SQLite's temporary files in the host temporary root.**
  Before its first connection, `SQLiteBackend.start()` sets
  `PRAGMA temp_store_directory` to `local_placement.temporary_root()`
  (`/tmp`), whatever `TMPDIR`/`SQLITE_TMPDIR` the process inherited. It then
  opens, unlinks, writes and reads back a probe file there, and refuses
  startup with `database_unavailable` if that fails.
  Problem: SQLite unlinks each temporary file (statement journal, sorter,
  temp database) as soon as it opens it. DolphinFS fails I/O on an unlinked
  open file with `ENOENT`. With `TMPDIR` on DolphinFS, savepointed batch jobs
  became `SQLITE_IOERR_WRITE` rollbacks and per-job fallbacks (1,070 of
  1,076 batches at 5x). Production was safe only because it sets no
  `TMPDIR`.
  Decision: the process-wide `sqlite3_temp_directory`, which takes precedence
  over both environment variables for every temporary file opened later.
  Alternatives rejected:
  - Setting `SQLITE_TMPDIR` in the process: SQLite reads it once, at
    `import sqlite3`, so a later assignment is ignored (verified).
  - Setting it in the supervisor's child environment: it covers only managed
    launches, not harnesses or a manual `python -m lib.storage_authority_sql`.
  - `temp_store=MEMORY`: it moves sorter and temp-index growth, for example
    building deferred indexes over the whole authority, into process memory.
  Spec: `tests/storage_authority_sql/test_sqlite_temporary_files.py`, which
  reproduces DolphinFS with `faultfs`'s `FAULTFS_UNLINKED_ENOENT`
  ([measurement](STORAGE_PERFORMANCE_CHARTER.md#the-same-comparison-on-the-real-dolphinfs-volume-2026-11-17)).
- **The Sidecar coalesces each commit's WAL writes.** SQLite writes every
  WAL frame as two calls, a 24-byte header and then the page, and
  checkpoints one call per page. On DolphinFS each call is a userspace round
  trip of about 0.19 ms, so a 7-frame commit spends 2.7 of its 3.3 ms in
  `pwrite`.
  Problem: the Sidecar made 119k write calls where TofuDB made 2.5k.
  Decision: every Sidecar connection opens the authority through the VFS
  `tofu-wal-coalesce`
  (`lib/storage_authority_sql/adapters/sqlite_wal_coalesce.c`), a shim
  over the default unix VFS. It keeps a transaction's contiguous WAL
  appends in memory and hands them to the unix VFS as one `xWrite`:
  - when the commit frame's page is written, so a failed write is the
    commit's failure, exactly as a stock frame write;
  - before any `xSync`, `xRead`, `xTruncate`, `xFileSize`, lock,
    file-control or close on the WAL, and before any lock, shared-memory
    call, sync, write or close on its database file.
  A write below the bytes this handle already wrote (checksum rewrites)
  goes straight through unless it lands inside the buffer, which it then
  updates. The bytes written and their order relative to every sync are
  stock SQLite's, so durability is unchanged. Unsynced writes may now reach
  the file in fewer, larger calls, and any torn or partial result of that is
  one stock SQLite already allows before a sync. The buffer is bounded by
  the transaction itself: no size cap, no flush interval. One flush is
  several calls only above 128 KiB - 1 bytes, the unix VFS's per-call
  limit (`os_unix.c` masks each `pwrite` to `0x1ffff` bytes and fails a
  larger `xWrite` with `SQLITE_FULL`).
  `SQLiteBackend.start()` compiles the shim from the source this module
  read at import, with `cc`/`gcc`/`clang` and the interpreter's SQLite
  headers, into `<tmp>/tofu-sqlite-vfs-<uid>/<digest>/`. That directory is
  0o700 and refused when foreign-owned or group/world accessible, because
  the process loads native code from it. It loads the shim once per process
  with `load_extension` (`SQLITE_OK_LOAD_PERMANENTLY`, never the default
  VFS) and opens connections as `file:...?vfs=tofu-wal-coalesce`. On a host
  that cannot build or load it (no compiler, no extension loading, not
  POSIX, SQLite older than 3.31), connections use stock SQLite. The shim
  installs its SQL-function hook before publishing the named VFS, so a hook
  registration error leaves the stock VFS untouched and no shim to open.
  `metrics()['wal_coalescing']` reports which, with the reason, and startup
  logs one warning.
  Spec: `tests/storage_authority_sql/test_sqlite_wal_coalesce.py`. A
  fault-injecting test VFS (`sqlite_fault_vfs.c`) sits below the shim and
  checks four things. The WAL and database bytes equal stock SQLite's for
  a seeded workload with spills, in-buffer frame rewrites, rollbacks and
  WAL restarts. A commit is one call instead of two per frame. A simulated
  power loss at 10 syncs and after 10 WAL writes keeps every acknowledged
  commit and no partial one, for each of three outcomes: no unsynced write
  survives, a torn prefix survives, or all survive (process crash). And a
  failed WAL write fails only its own transaction. Mutants that skip the
  pre-sync flush or drop an in-buffer rewrite fail these specs.
  Alternatives rejected:
  - `apsw` or a bundled `pysqlite3` build with the shim compiled in: it
    replaces the Sidecar's `sqlite3` driver for one VFS. A loadable
    extension uses the SQLite library the interpreter already loaded.
  - `ctypes` registration: the `sqlite3_vfs` and `sqlite3_io_methods`
    callbacks would run in Python, under the GIL, on every page I/O.
  - Registering the shim as the default VFS: every SQLite file the process
    opens (caches, indexes, other stores) would change behavior. Named
    opt-in keeps it to the authority.
  - A size cap or flush interval for the buffer: tuned knobs
    (principle 5); the transaction already bounds it.
  - Buffering every WAL write until `xSync`: with `synchronous=NORMAL` no
    sync follows a commit, so readers in other processes could see a
    commit header before its frames. Flushing at the commit frame keeps
    every mode correct.
- **The shim also writes each checkpoint run of adjacent pages in one
  call.** Problem: the inline `wal_autocheckpoint=4096` runs inside the
  writer commit that crosses the threshold and copied one page per
  `pwrite`, so a 3,000-12,000-page checkpoint held the single writer for
  0.3-6 s on DolphinFS, almost all of it in those writes (WAL reads are
  ~3 µs each there). Every job queued behind it waited. That stall, not the
  coalesced commits, was the 1x `turn.create_pair` regression (the seed
  leaves the WAL just below the threshold; with faster seed commits the
  crossing moved from a seed write into the first burst) and the bimodal
  `worker_job.complete` (completions queued behind a phase-stop herd commit
  that also checkpointed) in
  [The WAL coalescing VFS on DolphinFS](STORAGE_PERFORMANCE_CHARTER.md#the-wal-coalescing-vfs-on-dolphinfs-2026-11-17).
  Decision: between `SQLITE_FCNTL_CKPT_START` and `SQLITE_FCNTL_CKPT_DONE`
  the shim appends each page write that continues the previous one and
  writes the run (in unix-VFS-sized calls) before any other call on the
  database file. Checkpoints copy pages in ascending order, so appended
  rows give runs of about 12 pages. A failed run must fail the checkpoint:
  SQLite records the backfill right after the copy, and when the copy
  stops short of the WAL's end (a reader, or a writer appending during a
  `PASSIVE` checkpoint) no later database call could report a deferred
  failure. So at `CKPT_START` the shim reads the frames being copied
  (after `nBackfill` up to `nBackfillAttempted`) and their page numbers
  from the wal-index (both documented in
  [the WAL-index format](https://www.sqlite.org/walformat.html)) and finds
  the highest page the checkpoint certainly copies: a page with a frame in
  that range, none after it, within the database size. From that page on
  it writes the pending run and then each page as stock does, so every
  failure is returned by one of the copy's own writes. Only if SQLite
  copies nothing from that page on (the database shrank and regrew while
  the checkpoint started) is a run pending at `CKPT_DONE`; if that write
  fails the process aborts before SQLite records the backfill, and
  recovery replays the intact WAL, the same fail-stop the writer uses for
  a failed rollback. A checkpoint whose wal-index regions the connection
  has not mapped passes through as stock. Other connections never read
  the pages in flight: every page copied is in the WAL below their read
  marks, and `READ_LOCK(0)` excludes readers that ignore the WAL. Bytes
  and sync order are unchanged.
  Spec additions: automatic and FULL checkpoints write at least 4x fewer
  calls than stock with the same syncs, and one stopped short by a reader
  at least 2x fewer; a failed database write at eight points loses no
  acknowledged commit with automatic, FULL, reader-stopped and concurrent
  `PASSIVE` checkpoints. Mutants that buffer the last page or ignore later
  frames of a page fail them.
  Alternatives rejected:
  - Prefetching the WAL range a checkpoint reads: those reads are already
    cheap on DolphinFS.
  - A smaller or larger `wal_autocheckpoint`, or deferring checkpoints out
    of measured phases: tuned knobs (principle 5) that move the stall
    instead of shrinking it.
  - Coalescing only whole-WAL checkpoints (the first version): it relied
    on the checkpointing connection being the only writer, which the
    checkpointer below is not, and left stopped-short checkpoints at one
    call per page.
  Other settings measured on the real volume and rejected
  ([SQLite write calls on DolphinFS](STORAGE_PERFORMANCE_CHARTER.md#sqlite-write-calls-on-dolphinfs-2026-11-17)):
  - `page_size=65536`, SQLite's documented maximum: the volume's 512 KiB
    block size is beyond it. It gives 41% fewer calls, but each costs more,
    so commit p50 is 12% worse at 8.7x the bytes, and it needs a
    VACUUM-based migration.
  - `mmap_size`: SQLite still writes through `pwrite`, so the write calls
    are unchanged.
  - Deferring checkpoints: the checkpoint is only 8% of the calls.
  - A batching window or a larger batch cap: tuned knobs (principle 5). The
    writer already commits its whole backlog at once, and grouping eight jobs
    halves the calls per job.
  `page_size=4096`, no mmap, `wal_autocheckpoint=4096` and
  backlog-draining group commit stay unchanged. Coalescing alone turns a
  7-frame commit from 14 calls into one: 0.97 ms instead of 3.6-3.9 ms with
  the same `fdatasync`, and 1.2 ms instead of 12.5 ms at 30 frames. The
  end-to-end effect is in
  [The WAL coalescing VFS on DolphinFS](STORAGE_PERFORMANCE_CHARTER.md#the-wal-coalescing-vfs-on-dolphinfs-2026-11-17).
- Before reclamation reaches the writer, the adapter checks the observed
  authority topology. Network, generic userspace, and unknown filesystems
  return `offline_required` without executing any SQLite statement: even one
  `incremental_vacuum(1)` can be an uninterruptible kernel/filesystem call on
  BeeGFS/NFS/FUSE. Known host-local block, memory, and container-overlay
  authorities may enter the bounded online path.
- Eligible reclamation checks its wall budget between `incremental_vacuum(1)` units. A freelist of at least 1,048,576 pages that also occupies 25% of the file is classified as bulk compaction: online page moves stop for that process and the response points to the explicit offline deep-clean workflow. Transactional retention operations are registered once with kind `maintenance` and dispatched through the same backend-neutral operation catalog as commands; they run at maintenance writer priority and never accumulate command receipts. Task-event streaming and structural tiers use six-hour and one-day horizons respectively. A steady tier deletes at most 16 separately committed pages of 25 rows; a tier with a remaining backlog uses its operation ceiling (1,000 streaming rows, 4,096 settled attempt rows, 20,000 sync rows) and is revisited in 30 seconds, while a drained backlog is probed only every five minutes. The mutually exclusive, age-only partial indexes make both an empty probe and `ORDER BY created_at_ms LIMIT` range-bounded without scanning the other tier. Streaming backlog drains before the longer-lived structural tier, so one maintenance cycle cannot stack both workloads. An established SQLite authority missing the v2 age-leading partial index does **not** use the v1 `(stream_kind, event_type, created_at_ms)` compatibility index while serving. A deleted-row limit cannot bound how long that legacy search holds SQLite's sole writer on a multi-GiB event table. The semantic prune therefore returns `legacy_index_offline_required` before any scan, the maintenance owner disables that tier for the process, and the explicit offline deep-clean/index workflow below owns legacy classification and transition. An authority with neither index similarly returns `missing_index`. All online retention and reclamation work shares a process-lifetime circuit: if any bounded maintenance unit trips the writer watchdog, optional housekeeping stops instead of repeatedly starving user/event writes; restart performs one fresh probe.
- Best-effort log aggregates persist counts separately from their TTL sweep.
  Failed flushes back off exponentially to five minutes; TTL deletion runs in
  the maintenance lane and removes at most 500 indexed rows per transaction,
  so observability cannot form a retry storm behind user writes.
- `log_aggregate.query` matches `q` as a literal substring of the template
  under ICU default simple case folding (per code point, so `Α` matches `α`
  but `ß` never matches `ss`). SQLite folds through the registered
  `tofu_simple_fold` function rather than relying on an ICU-built
  libsqlite3 (conda-forge libsqlite 3.53 dropped ICU); the table is generated
  for both authorities by `scripts/gen_tofudb_unicode_simple_fold.py`.

### PostgreSQL

- The adapter connects to an externally managed primary with verified TLS.
  The application never runs database-server binaries or stores PG data.
- Read/write connection owners stay isolated and create Psycopg connections
  on demand. Configured sizes retain idle handles, never cap active borrowers;
  startup records server max_connections without deriving a local 80% permit
  budget. Real server refusal and connection errors keep SQLSTATE classification.
  Close fences both owners, joins borrowers/preparers and releases caches after
  connection retirement. SQLite and PostgreSQL share one lease lifecycle owner.
- Pooled JSON/JSONB loaders mark decoded strings so shared codecs never parse them twice; `"true"`, `"null"` and JSON-shaped strings retain their type. Other structured results keep their existing representation and projection byte-evidence checks. Loader configuration is connection-local and covers text/binary results.
- `fsync`, synchronous commit, full-page writes, primary status, schema version,
  and transaction deadlines are verified.
- Application startup validates only. `python -m
  lib.storage_authority_sql.migrate` is the one schema migration entry point and
  publishes a new version only after the migration transaction commits.
- Distributed worker claims use adapter-owned `FOR UPDATE SKIP LOCKED` row
  selection. SQLite executes the same operation inside its serialized writer
  transaction; backend-specific lock syntax never enters application code.
- Transaction phase is tracked, and a failure in the COMMIT phase (lost
  ack) is retried only for receipt-backed commands, whose advisory lock
  plus receipt probe makes replay safe; receipt-free commands (including
  maintenance) are never re-executed and surface the ambiguous classified
  error. Begin/execute-phase retries are unchanged. SQLSTATE 25P03 maps to
  retryable `database_timeout`.
- `idle_in_transaction_session_timeout` is set per transaction via
  `set_config(..., is_local=true)` from the operation's declared budget
  (the same source as `statement_timeout`, up to 300 s); the 5 s pool
  default covers only connections without a declared budget. A pool
  `release` failure closes the connection instead of leaking it.
- Backup/PITR, HA, and autovacuum belong to the platform.

### Adaptive topology and transactional logical shadow

`lib/storage_authority_sql/storage_capabilities.py` is the single vocabulary for
storage topology and primitive capabilities. One bounded probe reports the
mount/filesystem class, persistence confidence, free bytes, private-file
creation, file and directory fsync, atomic replace, exclusive locking, and a
SQLite WAL recovery round trip. Startup preflight exposes the topology fields
in health alongside its existing durability results. Known network and generic
FUSE filesystems never become a local SQLite authority merely because a
single-process WAL round trip or latency benchmark succeeds; unknown evidence
falls back instead of being guessed. Paths under the system temporary or
`XDG_RUNTIME_DIR` lifecycle remain ephemeral even when their backing device is
a persistent local filesystem.

The pure adaptive planner may automatically retain direct SQLite or select an
external client/server adapter when that preserves the declared durability
contract. A verified, decisively faster local SQLite front is only a
recommendation until bounded-RPO consent is already present: directory
permissions, free space, or an apparent local disk are not consent. Every plan
names the selected and recommended strategies, durability contract, reason
code, evidence, and whether one user decision is required.

Schema 39 adds `storage_logical_outbox`. When explicitly enabled, the RPC
dispatcher runs the semantic handler and inserts its canonical logical record
inside the same SQLite/PostgreSQL transaction; a command receipt is inserted
after that callback in the same transaction. The encrypted body carries the
validated request/response plus the exact bounded DML mutation program that
the handler executed, including row-count witnesses. A clean refusal or a
natural-idempotency retry that changes no row emits nothing.
Oversize records roll back the domain mutation, and a full pending-byte budget
returns retryable `database_busy` rather than acknowledging an unrecorded
change. The sequence counter and pending-byte counter are reconciled against
the table before serving. Request and response documents are sealed before the
outbox insert with the deployment's authenticated secret envelope, bound to
event ID, tenant, and numeric owner. The table and segment contain ciphertext,
codec/key identity, and non-secret routing metadata—not a second plaintext copy
of credential/provider inputs.

After commit, `lib/storage_authority_sql/logical_outbox.py` wakes one bounded
publisher. It reads a small page, releases the database connection, appends and
fsyncs through the `LogicalCommitSink` boundary, then performs a tiny ordered
ack transaction. Network/FUSE file I/O therefore never runs while the SQLite
writer or a PostgreSQL transaction is held. A crash after file fsync but before
ack is safe: retrying the same sequence and event ID compares the canonical
record and acknowledges it as a duplicate; a divergent reuse, gap, checksum,
or lineage fault poisons the publisher and fails closed.

The built-in sink is `lib/storage_authority_sql/logical_shadow.py`. Its private,
single-writer segments contain a checksummed lineage header and length-prefixed
canonical semantic records with explicit tenant/user identity, command
identity, schema/operation-registry contract, and sequence. Append fsyncs before
returning; rotation uses atomic rename plus directory fsync; recovery truncates
only an incomplete tail of the sole open segment. It supports local block and
POSIX network/FUSE mounts whose permission, locking, fsync, and atomic-replace
contracts hold. `LogicalCommitSink` is the adapter boundary for an immutable
object-store implementation; no native cloud SDK or credential policy is
silently selected by this repository. An object store mounted without POSIX
semantics must use such an adapter, not masquerade as a directory.

Activation is intentionally low-mind but never implicit durability consent:

- `TOFU_STORAGE_LOGICAL_SHADOW=off` is the default and changes no write path;
- `auto` activates SQLite only with its measured/consented local write front,
  or when an absolute sink directory is explicitly supplied. PostgreSQL auto
  requires that explicit shared directory;
- `required` refuses startup when the configured topology cannot meet the
  contract. Distributed PostgreSQL requires an explicit shared directory;
- every API/worker replica captures into the shared PostgreSQL outbox, while
  only `scheduler`/`all` publishes. The sink writer lock makes another
  publisher a healthy standby rather than a second writer;
- `TOFU_STORAGE_LOGICAL_SHADOW_DIR` selects an absolute sink. Otherwise an
  eligible personal SQLite deployment uses `data/logical-commits`;
- `TOFU_STORAGE_LOGICAL_ACCESS=owner` creates mode-0700/0600 state. An
  explicitly shared service group may select `group`, which requires a
  world-inaccessible group-rwx directory and group-rw files; existing modes
  are validated and never broadened implicitly. Payloads remain encrypted in
  either mode;
- `TOFU_STORAGE_LOGICAL_SEGMENT_MIB` selects a positive rotation target;
  `TOFU_STORAGE_LOGICAL_PUBLISH_BATCH` selects a positive cursor page size.
  Neither has a fixed upper ceiling. The former OUTBOX_MAX_MIB,
  SHADOW_MAX_MIB and RECORD_MAX_MIB environment knobs are retired.
  Record, outbox and total shadow sizes do not grant or deny business writes.
  A large record owns its segment. History remains durable until its declared
  publication/ACK lifecycle; it is never deleted to regain capacity.

Problem: record/backlog quotas rolled back valid business writes, and shadow
quotas stranded their publication. Decision: capture every replayable mutation
and preserve complete encrypted records, using segment rotation as a work hint.
Alternatives: increasing separate ceilings leaves the next refusal; truncating
mutations or deleting history loses recovery evidence. SQL mutation prefixes,
transaction atomicity, frame lengths/checksums, sequence lineage, file ownership,
permissions, fsync and exact ACK checks remain authoritative. Reads check actual
remaining file bytes before allocating a claimed frame; real I/O/allocation
failures stay visible and cannot ACK unpublished records. A complete frame with
an intact checksum and a damaged length is corruption, even at the open tail;
recovery never truncates it as an unfinished append.
Verification: 44 capture/shadow/replay/config checks retain a 9 MiB record,
a complete 4,097-mutation replay into a fresh SQLite authority, exact ACK and
legacy-hint retirement, alongside corruption/permissions/crash-tail behavior.
A synthetic 9,437,184-byte body produces a 9,437,527-byte frame / 9,437,684-byte
file; fsynced append took 115.50 ms with 37,750,533 bytes traced peak, excluding
input construction, and reopen retained exact content. This measures the shadow
writer, not encryption, database throughput or model work.

Logical payload encryption reuses `TOFU_SECRET_ENCRYPTION_KEY`; distributed
replicas must receive the same key. Personal mode uses the existing private
mode-0600 deployment key. Back up that key independently with the same controls
as other encrypted provider state: losing it does not corrupt the authority
database, but makes logical replay impossible; replacing it while unpublished
outbox/history exists fails key-identity validation rather than guessing.

The database remains authoritative in all three modes. `logical_replay.py`
provides a concrete SQLite/PostgreSQL `BackendReplayTarget`: it authenticates
the encrypted record, requires the exact schema contract, applies its bounded
DML program, verifies every affected-row witness, and advances
`storage_logical_replay_checkpoints` in that same target transaction. Offline
shadow reads resume from that cursor in bounded pages rather than loading the
history into memory. The module also provides constant-memory ordered
projection digests, stable canary selection, and a fail-closed cutover
decision. Promotion must
advance database → shadow → canary reads → logical authority one stage at a
time and requires an explicit operator request, zero outbox backlog, equal
source/sink/replay cursors, identical source/target projection digests, a
minimum verified sample, a ready publisher, and a verified rollback
checkpoint. No runtime code performs that promotion yet. This is deliberate:
zero remote-wait commit latency and zero loss on destruction of the local
device are mutually incompatible; the existing fast-path bounded-RPO consent
continues to own that choice.

Fast-path lineage manifests distinguish absence from failure. A missing file
may permit initial discovery; an unreadable or malformed manifest, a non-file
path or a symlink aborts authority selection and offline fallback. Never treat
corruption as permission to open the older classic database. Reads are capped
at 64 KiB so malformed lineage metadata cannot allocate unbounded memory.
The existing authority and shadow remain untouched for explicit recovery.

SQLite backup retention requires a complete publication manifest identifying
its artifact, size, checksum and successful integrity check. Online and
offline backup target connections both install a deadline-driven progress
handler and a busy timeout, so the post-copy `PRAGMA integrity_check`
cannot wedge past its deadline while holding `_backup_lock`, an RPC slot,
and a read-pool slot; an expired verification aborts with
`database_timeout` and releases all three, and the abort path closes the
target connection (including `-wal`/`-shm` sidecars) before artifact
cleanup. Missing, malformed
or symlinked manifests and uncommitted copies never displace verified recovery
points and are never automatically retired. These regular files still count
against the recovery-copy disk budget; ambiguous bytes cannot justify a
capacity reservation by assuming they will be deleted. Manifest inspection is
bounded to 16 KiB and does not hash database contents; restore retains the full
checksum verification. Pruning refuses to run unless its new recovery point
has valid publication metadata.

Fast-path lineage manifests distinguish absence from failure. A missing file
may permit initial discovery; an unreadable or malformed manifest, a non-file
path or a symlink aborts authority selection and offline fallback. Never treat
corruption as permission to open the older classic database. Reads are capped
at 64 KiB so malformed lineage metadata cannot allocate unbounded memory.
The existing authority and shadow remain untouched for explicit recovery.

## Durable turn-source queue

`storage_queue_items` is the owner-scoped authority for human, Goal,
peer, and workflow turn sources waiting behind a conversation task. Dequeue
leases rather than deletes a source; only accepted Turn/attempt creation may
finalize it.

### A queued Turn pair runs before any later source (2026-11-18)

**Problem:** two kinds of row share the queue. A queued Turn pair (a human
submit or a requeued steer behind a live Turn) commits its input/output Turns
at once; every other source (peer message, workflow step, a locally drained
steer salvaged with `enqueue_message`) gets its Turns only when dispatched.
Dequeue ordered all of them by `(priority, position)`, and a pair's binding
priority (100) sorts after every declared kind. On the watchdog lead the
ending Turn salvaged a fault signal (priority 10, no Turn yet) and a scheduled
review (pair, Turns 198/199); the signal ran first and created Turns 200/201,
so the review found only a checkpoint ending after its own position
(`checkpoint_not_before_target`), rebuilt 1.77M tokens of history, and its
own checkpoint was rejected.

**Decision:** `queue.dequeue` (SQL `_queue_dequeue`, native `queue.rs`
`Request::Dequeue`) serves a row whose Turn pair exists before every
Turn-less source, earliest pair first, and returns nothing while that pair's
lease is held instead of jumping it. Priority still orders the Turn-less
sources among themselves; their Turns are appended at dispatch and cannot
strand anyone. `message_queue.next_dispatchable_turn` mirrors the order.
Durable Turn order is never rewritten.

**Alternatives rejected:** sorting pairs by binding priority (a pair's Turn
order is already fixed, so reordering pairs strands one); creating a human
submit's Turns only at dispatch (the transcript must show the queued input
when it is accepted); reordering durable Turns at dispatch (breaks every
ordinal consumer, checkpoints included).
Specifications: `test_queued_turns_run_in_turn_order_whatever_a_later_source_priority`
(`tests/conversation/test_conversation_command_inject_mode.py`) and
`queue::completion_outcome_tests::a_queued_turn_pair_runs_before_a_later_higher_priority_source`.

**Problem:** a queued Turn pair commits its input Turn plus a `pending` output
Turn whose attempt carries `queueBinding`, long before any executor task owns
that attempt. The transcript therefore has exactly one explanation for the
output Turn: the queue row. The native `turn.sync.snapshot` step answered
`queueItems: []` unconditionally (`queue_items: Vec::new()` in
`turn.rs::sync_snapshot_with_proof`) while the SQL projection and
`queue.list` both served the row, so the browser hid the queued output Turn
(by its binding) and drew nothing in its place — a header-only ghost bubble —
and every timing receipt for that attempt was rejected for having no task
identity.

**Decision:** `turn.sync.snapshot` composes `queueItems` in the same read
transaction through `queue::snapshot_items`, sharing the `queue.list`
projection body so the two surfaces cannot disagree, and the item is the
contract's `ConversationQueueItem` (no `userId`/`payload`/`config`; the
transcript text prefers the embedded user message). The browser additionally
derives "this Turn is queued" from the attempt's durable `queueBinding`, so a
lagging queue read degrades to an unpositioned chip instead of an empty Turn.

**Alternatives rejected:** a browser-side transcript refresh on every queue
change adds a second read authority to explain one commit; leaving the
snapshot empty and rendering a synthetic "waiting" block invents state the
server never confirmed; bounding the row read behind a capability probe would
make the queue row disappear for the browser that needs it most.
 Normal 60-second maintenance calls
`queue.conversations.list_all` with the additive
`tofu.queue.reap-probe/v1` selector. One read-pool grouped query returns the
existing oldest-first conversation list plus whether any non-autopilot lease
is strictly expired. The application enters the `queue.reap` writer
transaction only after that exact capability echo reports useful repair, then
uses the same list for bounded dispatch. A clean tick is therefore one read
RPC and no writer admission, mutation, or receipt. Old Sidecars return the
legacy bare list and retain the former writer repair; process-start recovery
always force-reclaims predecessor leases before dispatch. Lease taking and the
live-task guard remain the race authority, so read-first maintenance cannot
create a second consumer. Failure-path lease release uses a fresh command
identity for each dispatch, so a later lease cannot replay an older release
receipt. This does not change the stable queue identity used for accepted
Turn creation and lost-ack recovery.

`queue.injection.ack` is a receipt-backed owner-scoped command accepting
`{conv_id, user_id, queue_ids}` with at most 256 IDs of 256 characters (one
inbox drain). It returns `{removed, removedQueueIds}`. One queue lock and
transaction select only those IDs, delete unlinked non-human peer messages or
explicit background-command completion workflow rows, and renumber once.
Human, unrelated, cross-owner and any input/output/attempt-linked rows are
untouched. The transaction appends one `turn.upsert` replay change containing
only actual `removedQueueIds` and empty Turn/attempt upserts; no-op retries
publish no change. Command receipts recover lost acknowledgements; new calls
are naturally idempotent. The facade makes one command RPC and no queue list
queries per bounded drain; errors remain best-effort and do not cancel pairs.

## Durable worker jobs

`storage_worker_jobs` is the shared claim authority for accepted distributed
work. Owner-scoped `worker_job.enqueue` is semantically idempotent. Claims list
only complete handler kinds and increment attempt/fence. Local services encode
an observable kernel process incarnation in the existing `claimOwner`; the
60-second horizon and 20-second heartbeat schedule recovery checks, never an
execution deadline. Matching holder/token/current epoch retains authority until
explicit release or proved process death. Foreign or inaccessible evidence does
not authorize takeover. Conversation exit recovery also accepts a recorded
exit that a same-host manager proved after a joined stop, which is how a host
move settles the old host's entered Attempts (`docs/NATIVE_STORAGE_LIFECYCLE.md`). Legacy opaque workers still use expiring leases.
Omission never means “claim everything”. Heartbeats, cancellation polls and
settlement continue to prove the current holder/token and authority epoch.
Redis may wake claimers but never decides state or correctness.

Problem (2026-11-07): a 121,608 ms native authority hold delayed heartbeats
past a 60-second lease and falsely fenced several living workers. Decision:
process identity, explicit release and the storage epoch/token determine local
ownership. A transient heartbeat/proof failure waits; it is not a revocation.
Each local invocation has a distinct claim identity. Only a due claim sends
`retain_claim=true` and an exact command ID: a lost ACK retries that acquisition
through the existing receipt, without re-probing a horizon that could hide it.
The runner then revalidates the current claim before dispatch. Idle horizons
remain read-only and create no receipts.
After invocation and heartbeat join, unsettled process-bound claims explicitly
defer before returning to the service, preserving existing unknown-effect
reconciliation. Opaque legacy callers preserve a failed deferral as
`suspension_unconfirmed`; their expiring lease permits reclamation. Only
process-bound invocations wait for explicit release, because their live process
otherwise protects the claim. Alternatives rejected: increasing the timeout
still kills work
under a longer stall; ignoring the token permits obsolete workers; removing
recovery altogether strands crashed workers. The bounded RPC deadline remains
a transport budget, independent of task duration.

**Problem:** a released unsettled claim was offered again immediately, so the
service that released it reclaimed it. When its recovery evidence cannot
change locally (an entered Attempt whose owner ran on a host that has since
moved, with no recorded exit), each job looped through claim, refusal and
release hundreds of times a minute. Every `settlement_unconfirmed` also paused
all claims for `failureBackoffMilliseconds`, so fresh Attempts waited 7–12 s,
once 1,052 s, before their claim (2026-11-16, about 21 such jobs).
**Decision:** the release defers the job by one `workerLeaseMilliseconds`, the
time an absent holder's lease would expire, and an unknown domain settlement
no longer pauses the claim loop: that job carries its own not-before time.
Authority-level outcomes (`lease_lost`, `protocol_error`, unconfirmed terminal
or suspension writes) keep the shared backoff. **Alternatives rejected:**
treating foreign evidence as death replays effects; a separate backoff
setting adds a tuning knob for a delay the lease contract already defines;
holding the claim until the process exits strands the job behind a
long-lived service.

**An unknown verdict is the domain's settlement, not a handler failure.**
Problem: on 2026-11-17 00:00–00:14 a build without the deferral above ran the
same loop (2,409 `domain settlement unknown`, 2,269 `handler failed`, 2,413
`worker outcome requires recovery`, 28 entered Attempts). It ended at the
00:14 restart, which loaded the deferral. Every claim also logged `handler
failed`, because the runner passed the handler's own
`WorkerDomainSettlementUnknown` to the failure port. That port repeated the same
refused exit recovery. A port that settles unknown effects as `failed` would
also turn an unproved outcome into a terminal one. Decision:
`SynchronousWorkerRunner` passes `WorkerDomainSettlementUnknown` from the
handler straight to `settlement_unconfirmed`, as it does for `WorkerLeaseLost`.
The failure port receives only real failures. A repeating unknown settlement
therefore costs one claim, one log line and one release per
`workerLeaseMilliseconds`, the correctness horizon of the lease contract, and
fresh claims are not delayed. Alternatives rejected: a per-job retry counter
that parks the job (a new knob, and parking an unproved effect strands its
recovery when evidence later appears); log rate limits only (the duplicated
failure-port recovery stays). Spec:
`tests/storage/test_worker_service_remote.py::test_a_repeating_unknown_settlement_converges_instead_of_storming`.

Problem: a detached descendant's held-claim read after its root Turn settled
turned transient storage pressure into a model-permission refusal. Decision:
this proof uses the existing effect-free persistence wait, retaining the same
claim and retrying only the read. Explicit Stop still interrupts waiting, and
an authoritative revocation or cancellation still refuses the next request.
Neither entry nor a provider request is replayed. Alternatives rejected: a
one-shot read confuses availability with authority, and trusting cached context
would admit work after a real revocation.

Claim order: `worker_job.claim_next` takes whichever candidate became
claimable first, the earliest reclaimable lease (expired and not protected by a
live holder process; a lease from a previous authority lifecycle or a legacy
lease is oldest) or the queued/suspended head (priority, then availability). Each wait is read on its own clock: lease deadlines follow
the advancing lease clock, availability follows UTC. Ties order by priority,
creation time and task ID. A queued job therefore waits only for leases that
expired before it became claimable, and each takeover moves its lease past that
point. Native TofuDB and both SQL backends implement the same order
(`worker_job.rs::lease_claimable_first`, `_worker_jobs.py::_claim_candidate`).
Problem: claims always preferred any expired lease. On 2026-11-07, 180+ jobs
cycled through 60-second leases (about three expirations per second); a queued
job won only in the rare instant with no expired lease, and a Stopped queued
attempt sat unclaimed for 21+ minutes. Decision: one claimable-age order across
both sets, keeping each set's internal order. Alternatives rejected: ordering
queued work by availability before priority (background automation events would
outrank human work, `tests/automations/test_event_delivery.py`); comparing raw
deadline and availability values (after a UTC rollback the lease clock leads
UTC and queued work would gain the rollback delta); alternating claims, a
reserved queued share or a starvation threshold (tuning knobs that still let a
large storm delay an old queued job). Specs: `a_steady_stream_of_expiring_leases_cannot_starve_queued_work`
in `worker_job.rs`, `tests/storage_authority_sql/test_worker_lease_authority.py`
and, through the conversation runner on all three authorities,
`tests/conversation/test_durable_attempt_execution.py::test_queued_stop_outranks_later_lease_expiries_and_settles_without_running`.

`worker_job.active.list` projects complete queued/running/suspended activity
from the existing queue and lease indexes, ordered by creation time and task ID.
The internal caller supplies explicit kinds and either an owner ID or null for
the trusted application system scope. Terminal history, claim credentials and
principal envelopes are absent. Native reads traverse every physical index page;
transport failure never becomes a truncated list or an idle answer. No schema,
index, receipt, cache or additional persistent bytes are introduced.

Problem: an API-local registry cannot see work in the resident executor.
Decision: `lib/durable_worker/activity.py` supplies the authority projection to
the existing `list_running_tasks` owner. That owner combines durable work and
legacy local carriers, grouping by owner and conversation. Remote work does not
inherit local heartbeat-age guesses. Sidebar and restart protection share that
result; unavailable storage refuses an ordinary idle restart before approval
consumption. The existing explicit force/approval path remains available.
Alternative rejected: another task registry or periodic mirror duplicates
authority and can report a still-running task as idle after API restart.

`worker_job.claim_horizon` is the read-only half of a claim. For the same
explicit kinds and the same authority clocks it answers `claimableInMs`: 0 when
`claim_next` would claim now (a due queued/suspended job, an expired
unprotected current-epoch lease, or a lease from another authority lifecycle),
the delay to the earliest availability/recovery check, or null when no job
exists. Expired process-bound holders are checked in lease-index order; live
holders cannot hide later recoverable or queued jobs. Their original lease
interval schedules the next process check. Native TofuDB serves this on the
snapshot query lane from the same epoch ranges and priority summary, without the
writer mutex or a WAL barrier; SQL runs the claim's indexed probes in a read
transaction without row locks or a writer job. It grants nothing:
`claim_next` stays the only claim and re-validates under the writer, so a stale
answer costs at most one empty exclusive claim, never a second holder.

`turn.attempt.dispatch_worker` atomically binds the accepted Attempt to a
deterministic task, enqueues one `conversation-attempt` job and captures the
pending sync event. Payloads carry durable conversation/Turn/Attempt references
and an explicit `PrincipalContext`, never projections or request-local provider
handles. Lost acknowledgements resolve the same job; legacy `@dispatching` or
another executor binding fails closed instead of creating a second authority.
This is the ordinary conversation command service's admission path, including
queue activation and recovered acceptance. A transport error after COMMIT does
not trigger local execution or an unfenced startup-failure write. Stop winning
before binding creates no job. After binding, the worker's current claim owns
execution and settlement. A failure before durable entry settles the Turn
without inventing an invocation or accounting receipt; an entered preparer's
known cause survives alongside any unknown external outcome.

Actual worker entry can additionally carry `worker_process` from the common
process-owner capture. The first `turn.attempt.start` atomically stores the
original claim/process witness under `_conversationWorkerExecution` in private
Attempt configuration. Identical retries revalidate the claim; changed or late
witnesses refuse. Public acceptance discards a supplied witness, and public
Attempt reads omit it. Missing process evidence grants no death proof. This is
one fixed-shape witness over the Attempt's existing retention, with no heartbeat
history: a representative entry measured 310 JSON bytes before storage encoding.

The conversation recovery owner stores one `conversationWorkerExit` receipt in
the existing task-result metadata through its guarded checkpoint and current
root claim. Its canonical entry digest binds the original immutable process and
claim; it contains no process identifiers. The compact JSON receipt measures at
most 174 bytes before storage encoding. Joined invocation cleanup confirms
completion; a process-death proof alone records unknown overall settlement,
including when a terminal result was saved before required consumers finished.
Recovery preserves existing metadata and known invoices/usage. An unfinished
result receives `usageComplete: false` and a typed manual-recovery error; this
does not authorize wallet release or zero-cost settlement. The existing billing
admission/invoice owners retain unresolved holds. Missing or foreign process
evidence cannot trigger recovery, and a pending local persistence receipt stays
unconfirmed. No effect is re-entered by recovery. An authority refusal of the
receipt settles its worker job with `worker_exit_receipt_refused` as the
durable reason instead of leaving the lease to lapse, and a job whose Attempt
its owner removed together with its Turn settles with `worker_attempt_removed`
(decisions in `docs/modules/task_engine.md`). The codec and executable cross-authority specs,
including a refused receipt through the durable runner, live in
`conversation_sync/worker_recovery.py`,
`tests/conversation/test_worker_exit_recovery.py` and the joined-completion
case in `tests/conversation/test_durable_attempt_execution.py`.

Problem: a joined worker's retained `WorkerLeaseLost` was reported as a model
generation failure. Decision: recovery verifies the original carrier against
the immutable entry; when that carrier's claim authority ended, or a newer
claim fenced the result it had not saved, recovery records a restart
interruption (`interrupted/server_restart`, abort reason `restart_recovery`),
as for process death: a storage restart changes the claim epoch and fences
every live claim, so the joined carrier stopped without a person's Stop or a
model failure. Usage remains incomplete, the exit receipt stays `unknown`, and
only a `reconcile` call entered without a result is named for review (see
[Turn settlement](contracts/TURN_SETTLEMENT.md), worker recovery). Only a job
being cancelled keeps `worker_lease_lost` as `failed/internal_fence_abort`.
Alternatives rejected: an expired lease alone cannot establish an exit cause,
so the obsolete claim is never revived; relaxing the fence would allow an
obsolete worker to continue effects; the earlier `failed` verdict left every
Turn of a storage outage, reads included, for manual review.

Problem: a joined carrier kept the terminal result it had not saved as
`_terminalPersistencePending`. Once a newer claim recovers the job (the old
lease expired, or a process-bound invocation released its unsettled claim as
above, which makes this recovery's ordinary path), storage refuses every write
under the old claim, so that debt can never commit; recovery refused on every
re-claim ("terminal persistence is still pending") until a restart. A stopping
service also fails its claims closed, and an in-process takeover reported that
as a lost lease. Joined-exit proof needs the carrier itself, yet terminal TTL
and memory-pressure reclamation could remove it before its exit was recorded;
with the owner process alive, recovery then refused for the rest of that
process ("requires physical-exit recovery evidence"). Decision: debt under the
carrier's own current claim still waits. Under a replaced claim, recovery
records the unknown exit and names the unsaved terminal status; after the
receipt commits it fences the superseded claim for every holder, revokes that
claim's undeliverable event lane (carrier eviction never frees a lane) and
retires the carrier, so readers and retries reach only the durable
settlement. A refused receipt instead keeps the carrier as the exit evidence
its failure/Stop port re-proves; when that port settles the job it fences the
superseded claim and clears the retention, leaving the carrier to ordinary TTL
in case the runner must retry the job completion. A service-stopped worker
settles `interrupted/server_restart` like process death. Binding a carrier to
a claim marks `_exitReceiptPending`, which reclamation honors until the exit
receipt is recorded or refused. Alternatives rejected: replaying the carrier's
pending events under the new claim adopts unverified evidence; dropping debt
when authority is lost lets reclamation erase the exit evidence before any
takeover; inferring exit from a missing carrier trusts a registry that removes
carriers; a retention period cannot prove exit; retiring the carrier on a
refusal leaves its failure port without exit evidence, so every re-claim would
refuse again.

**Problem:** a process-bound claim is released after its handler and heartbeat
join, and the released job is offered to any process, while the domain's exit
evidence (a preparation carrier, or a joined carrier) lives only in the
releasing process. While that process stayed alive and busy, every other
claimant refused "Entered conversation requires physical-exit recovery
evidence" and the Turn never settled (2026-11-28 01:25, two entered Attempts;
the idle entry shard had not retired). **Decision:** the claim token an Attempt
entered under is immutable in its witness, and a process-bound claim is never
replaced while its holder is proved alive, so a newer token from a later claim
while that process lives is durable proof that the holder explicitly
surrendered its claim after the invocation and heartbeat joined (a newer
storage epoch is the other fence). Recovery then settles from the durable Turn
and the exit receipt: cutoff calls are classified exactly as for process death,
and the interruption resumes from its checkpoint. **Alternatives rejected:**
requiring the process-local carrier for every claim (a released job is not
offered back to its evidence owner deterministically); holding the claim until
the process exits (a long-lived service strands the job, the reason the
one-lease release exists); inferring death from a newer token (the holder is
provably alive). Verify
`test_worker_exit_recovery.py::test_a_released_entry_claim_settles_from_durable_evidence_in_another_process`.

**Problem:** exit-receipt updates copied the saved checkpoint's
`cache_prefix_hwm` and `last_turn_cache_read` command candidates without their
cache-settings capability, rejecting settlement and repeatedly reclaiming old
jobs ahead of queued work. **Decision:** omit those already committed
candidates when updating the receipt; preserve output, metadata and accounting
through the existing guarded CAS. Joined completion and process-death recovery
share this rule. **Alternative rejected:** adding the capability to a changed
receipt could overwrite a newer task's last-read statistic. A protocol refusal
must never be hidden as successful settlement.

Registered child births resolve the same root claim in storage, including nested
births, Flow completion, checkpoint and replay batches with omitted proofs.
Generic task record writes/deletes cannot bypass that boundary. A child tool
entry selects one exact occurrence and requires its echoed guarded admission;
retries revalidate Stop even when the previous receipt already committed.
The shared model account revalidates the root entry after domain observers and
before transport dispatch. Already dispatched usage still settles through its
original accounting owner; no per-model ledger or new retention stream is added.

Durably bound Attempts require `worker_claim` at `turn.attempt.start`,
`turn.event.record` (including every batch entry), `turn.visible.sync`,
`task_results.checkpoint` and standalone task `event.append{,_batch}`, as defined by
[worker publication authority](../contracts/worker_job_lifecycle_v1.json).
The stored binding selects the authority; an omitted proof cannot bypass it.
Publication validates the current holder/token, user, kind, Attempt and
backend-owned lease clock/epoch in the same transaction. SQL holds the job row
until commit; native TofuDB retains its exact OCC dependency. A refusal raises
`database_conflict` and rolls back Turn changes, task events, replay and
settlement, including a Turn batch's previously applied entries. Standalone
replay batches retain independent sibling results: a stale row returns
`worker_claim_stale` and is never acknowledged or pushed. Flow phases borrow
their immutable root Attempt's claim. Cancellation refuses start; an entered
Attempt's current holder may still drain evidence and checkpoints. Without
durable `startedAt`, only terminal cleanup is permitted. Lost/expired holders
cannot drain. Legacy in-process bindings
need no additional job read and accept no worker proof. The context's
`publication_claim()` provides explicit evidence, never an effect capability.
**Problem:** refusing all nonterminal writes after Stop stranded an already
accepted event at the FIFO head, preventing the terminal behind it from
settling. **Decision:** cancellation withdraws new execution while current
ownership retains its duty to commit received evidence. **Alternative rejected:**
discarding or bypassing the FIFO head loses accounting/effect evidence; allowing
an expired claim to drain would defeat fencing. Backend entry evidence, not a
caller flag, selects the cancellation drain rule.
**Problem (2026-11-10 04:35 restart):** the worker service stop's shutdown
event also refused `publication_claim(terminal=True, draining=True)`, so four
attempts the shutdown quiesce had already stopped lost their task results
(usage, finishReason) while storage served and their claims were live; the
service was joining those very handlers. **Decision:** a stopping service, like
Stop, withdraws new execution (`checkpoint()` and a dispatch
`publication_claim()`), while the current holder's terminal and draining
publications still commit under the lease storage revalidates; the runner
then defers the claim (`revoke-dispatch-await-effects-then-defer-owned-claim`).
A worker the stop itself interrupted still fails closed and settles
`interrupted/server_restart` through recovery. **Alternatives rejected:** a
longer drain before the stop is a tuned timeout that still loses whatever
settles later; leaving the result to the next generation's recovery marks
usage incomplete although the evidence was in hand.

**Effect admission:** the common tool owner requires the initial `tool_effect`
`entered` event's exact durable ACK before handler entry. That frame has no
reconciliation reference and therefore requires an uncancelled claim inside
the publication transaction. Turn wrappers (including terminal and batched
frames), Flow phases and standalone replay enforce the same rule. Later
reconciliation references and returned/unknown evidence may drain. Treating
every entered Attempt write as drainage would allow a new effect after Stop;
checking cancellation only in the caller leaves a race with its durable commit.
This closes root tool admission only; it does not qualify provider or child
admission, or turn a receipt into permission to replay an unknown effect.

For `conversation-attempt`, queued cancellation keeps the existing job claimable
until its domain handler commits the terminal Turn; transport cancellation alone
cannot orphan a pending Attempt. `abort_attempt` commits this control intent
before local signalling and never invents a terminal writer on registry miss.
Internal cancellation carries its cause and provenance in the versioned
conversation cancellation envelope within the existing reason field. Both
local and remote carriers consume the first acknowledged cause; later Stop
requests cannot overwrite it. Oversized control messages are refused by the
existing wire contract, never truncated into misleading attribution.
`conversation_sync/worker_execution.py` reconstructs the common executor from
accepted state and joins it in the claim owner's thread. An entered Attempt or
unconfirmed physical/account settlement is not replayable from a lease alone.
Legacy `turn.recover` and `task_results.recover_running` exclude every
`conversation-attempt:` binding, including Flow phases and expired leases.
The native restart indexes omit these bindings; old index entries are verified
against canonical identities and removed without changing execution state.
Problem: API startup previously treated another process's live task as an
orphan. Decision: recovery follows durable execution ownership. Alternative
rejected: excluding only currently live leases would misclassify unknown
effects after a lease expires. Ordinary legacy recovery remains enabled.
Conversation registration and ordinary admission use the shared application
worker composition; whole-system qualification remains tracked by the
[architecture migration](ARCHITECTURE.md).

**Problem:** an interrupted Attempt whose physical task result was `error`
failed every worker claim even with a valid joined exit receipt. **Decision:**
worker settlement accepts every terminal task-result status for an interrupted
Attempt. Task status records the physical execution outcome; the canonical Turn
verdict independently records interruption and may retain its error envelope.
Attempt/Turn identity and the immutable-entry exit receipt remain mandatory, as
does the `unknown` settlement error for unconfirmed effects. Alternatives
rejected: rewriting valid historical task results, or inferring completion from
the terminal status alone. Specification:
`tests/conversation/test_worker_exit_recovery.py`.

**Problem:** process-local commit callbacks strand an idle execution process when a
producer commits elsewhere or exits before delivering its acknowledgement.
**Decision:** [worker transport control](../contracts/worker_control_v1.json)
provides an authenticated, receipt-free authority watch. SQLite/PostgreSQL stage
queue/cancellation hints in the operation's session and publish at the adapter's
COMMIT boundary, including ambiguous delivery. Native TofuDB publishes from the
committed authority transaction. A cursor read precedes the queue probe; the next
wait compares its epoch and independent queue/cancel generations before sleeping.
This closes the subscribe/probe race without polling the job table. Pending waits
retain only cancellation IDs received during that wait; a response gap refreshes
active claim proofs. Restart changes the epoch. Shutdown wakes and joins waiters.
Client shutdown interrupts the request's exclusively borrowed socket and joins
its watch immediately. Cancellation detaches before ownership returns; native
pooled sessions cancelled during an exchange are retired even if the response
arrived concurrently. This avoids waiting for a heartbeat deadline without
interrupting another request or adding polling.
**Alternative rejected:** a caller-side wake after RPC success loses committed
work after producer death; a timer scanning an empty queue adds recurring storage
work and command receipts without fixing ownership.

`lib/durable_worker/service.py` owns demand execution, read-only claim horizons,
lease supervision and joined shutdown once. `lib/durable_worker/runtime.py`
composes automation and conversation kinds under the existing timing policy in
`contracts/durable_worker_runtime_v1.json`. Automation's old runtime entry points
delegate to that owner. `StorageWorkerWakeSource` is the cross-process transport port;
its deadlines/retry cadence reuse the existing worker heartbeat/failure contracts.
Queue changes wake the coordinator only; cancellation wakes matching monitors,
which re-read authority rather than treating a notification as permission. No
worker ceiling, new timing knob, notification journal or second task registry is
introduced. The idle service now receives commits from independent producers.

**Problem:** a separate execution process cannot wake API-held conversation
streams through a process-local callback. Periodic replay finds the data but
adds delay and redundant reads for every observer.
**Decision:** [conversation transport control](../contracts/conversation_control_v1.json)
publishes scoped invalidations from the same committed sync changes. One
`conversation_sync/delivery_runtime.py` watch belongs to each request-service
lifecycle. Worker and conversation channels share the generation/wait and
client cancellation mechanisms; their independent cursors prevent queue traffic
from waking browsers. Waiter-local sets coalesce scopes; a response gap or epoch
change invalidates all current subscriptions. The broker then wakes existing
streams, whose principal-scoped replay remains the sole content authority.
The existing heartbeat bounds the transport wait; unchanged cursors perform no
semantic read. Shutdown joins the exact watch before closing storage. No new
deadline, retry setting, durable row or notification log is introduced.
**Alternatives rejected:** publishing after the writer receives an RPC response
loses notification on acknowledgement loss; one watch per conversation multiplies
connections; another durable notification journal duplicates the replay log.
Embedded TofuDB uses the same authority condition through an owned native wait
token. Cancellation can precede enrollment, targets only that token, and joins
before the token is freed. Runtime close cancels its active tokens before
waiting for borrowed FFI calls; no socket or polling adapter is added. API
heartbeats keep the last delivered cursor without querying an unchanged log.
A 10,000-distinct-scope publication measurement without waiters retained 64
Python bytes (1,229-byte peak), zero waiter entries and zero durable rows;
retention is independent of historical notification count. Waiter-local scope
sets are released when each wait returns.
SQLite/PostgreSQL COMMIT-fault tests, native generation tests and independent
producer/client tests cover gaps, scope coalescing, rollback and cancellation.

**Problem:** both native wire paths (`WorkerControl::respond_cancelled` serves
the daemon dispatch and the embedded C ABI watch token) answered every
commit-watch failure as a non-retryable `worker_control_refused`. A control
closed for a stop or restart, a wait cancelled by its owner and an elapsed
deadline looked like caller bugs, and the shared watcher loop
(`lib/storage/commit_wake.py`) logged every interruption alike at WARNING with
only the exception type, so a real refusal repeating at each failure backoff
looked like shutdown noise.
**Decision:** a watch the caller must correct still answers
`worker_control_refused`, non-retryable: its binding (schema, receipt, owner and
tenant, the transport's permission check) or its payload (cursor shape, unknown
watch). Every other failure answers what `map_storage_error` answers for the
same error. A closed or cancelled control is the retryable
`database_unavailable`, which the restarted authority's next watch outlives; an
engine fault (a poisoned wait) is the non-retryable `database_internal`. An
elapsed watch deadline answers `deadline_elapsed`, non-retryable, like every
storage request past its deadline (semantic admission and execution, checkpoint
control): the flag says whether the identical request may be replayed, it also
gates command replay, and a request past its deadline never succeeds. The
watcher's next watch carries a new deadline; clients map the code to
`database_timeout`. The watcher classifies with the shared
`is_transient_storage_error` (`database_timeout`, `database_busy`,
`database_unavailable`, the codes the clients' own read retry accepts). These
log at DEBUG with the source's running count of retryable interruptions;
anything else logs at ERROR through `describe_storage_failure` (code, message,
retryable flag). Clients keep no `worker_control_refused` code, so a refusal
arrives as `database_internal` with its reason as the message. The loop is
unchanged: cursor reset, claim or scope invalidation, the existing failure
backoff, the next watch. The SQL authority already answers
`database_unavailable` for a closed control and `database_timeout` for an
expired deadline, so all three authorities log alike. No wire code, constant,
deadline or retry setting is added, and no contract changes.
**Alternatives rejected:** a retryable `deadline_elapsed` for watches only,
which would give one operation's flag a meaning no other storage response has;
mapping binding and payload refusals through `map_storage_error` as well
(`authority_scope_mismatch`, `database_protocol_error`), which changes the
refusal's wire code for no caller benefit; classifying in the watcher by the
wire `retryable` flag, which would log the SQL authority's closed control and
every elapsed deadline at ERROR; ending the loop at a non-retryable failure,
which would lose every later wake until a restart instead of reporting the
failure at each backoff. Specifications: the commit-watch specs at the end of
the `server.rs` and `embed_ffi/tests.rs` test modules in `packages/tofu-db/src/`,
and `test_watch_interruptions_log_by_retry_class_and_keep_the_backoff_loop` in
`tests/storage/test_worker_control.py`.

[Worker lifecycle](../contracts/worker_job_lifecycle_v1.json) owns the states.
Live-fenced `worker_job.defer` sets `suspended`, releases the lease and indexes
availability. Resume advances the fence. Exact replay cannot extend the wait;
migration rebuilds the same queue and priority summary. Other queued kinds
settle cancellation immediately; running work acknowledges it. Suspended cancellation wakes
domain cleanup and remains nonterminal while external effects are unknown. PostgreSQL
locks the current job through cancel/defer/progress publication; claimers skip it.
Cancellation racing deferral forces immediate availability unless the domain
already acknowledged that sequence; acknowledged cleanup can wait without a busy loop.
The native application adapter omits owner injection for this strict
lease-fenced request; session authority remains authenticated.

`lib/durable_worker/` registers no production kinds. Claimable kinds must prove
durable replay, billing/admission settlement, cooperative cancellation and effect
fences; declarations alone are not proof. Domain cleanup/accounting settles before
worker completion; unconfirmed cleanup leaves the job reclaimable after lease
expiry. Suspension retains no executor/heartbeat thread; pending heartbeats are
joined, and cleanup discovered during teardown remains lease-supervised.

The chat composition root still uses in-process one-shot Attempt dispatch.
Worker autoscaling remains disabled until durable executor reconstruction,
crash-injection E2E for all four properties, and API admission/cancellation use this
authority end to end; cross-Pod takeover is not yet supported.

## Durable swarm recovery

Exact Swarm lifecycle receipts and teardown are SQL-only. The native Python
adapter and native semantic dispatcher refuse the exact writer variants before
legacy handlers can ignore their selectors: `save_mode` on `swarm.session.save`,
`run_id` on `swarm.session.terminate`, `swarm.agent.save`, `swarm.agent.append`,
and `swarm.agent.checkpoint.mark`, and `task_id` on `swarm.agents.mark_delivered`.
The two exact-only operations, `swarm.session.delete_exact` and
`swarm.session.lifecycle.get`, are not executable natively. These refusals do
not change legacy operations without those selectors, including `task_id` on a
legacy session save and on the existing fenced `swarm.agents.acknowledge_results`.

Swarm startup recovery reads only sessions in the ordinary `running` or
`terminated` lifecycle states. A legacy resumable row without a positive
owner is default-denied and moved by the dedicated
`swarm.session.quarantine_ownerless` command to
`quarantined:ownerless`. The command re-checks the durable owner inside its
transaction, so a concurrent repair wins. Quarantine preserves the session and
all child checkpoints as evidence while excluding their potentially large
message histories at the recovery query boundary; it neither invents personal
owner `1` nor repeats the same invalid work and startup error on every boot.

## Layout and secrets

Personal SQLite state lives under the project data root:

```text
data/
  tofu.db
  backups/
  logical-commits/       # only when logical shadow is enabled and eligible
  .storage-sidecar.lock
  .storage-sidecar-lease.json
  storage-handoff-audit.jsonl
```

The SQLite search projection is intentionally outside this durable tree under
the configured host-local temporary projection root. Backups, handoff, and
logical replay never copy it; the transactional dirty set and authority turns
are sufficient to reconstruct it.

The child Sidecar receives its random loopback endpoint and token through the
owned startup control channel. Its existing parent watcher also owns one
close-on-exec pipe from the application process; EOF releases the Sidecar and
project lease on parent death or in-place image replacement, including when the
numeric PID is unchanged. The pipe is bounded to one per child and adds no
watcher thread. Distributed Pods exchange startup metadata in a mode-0600
Pod-local memory file and remain independently managed. DSN/Redis credentials
come from mounted secret files and never appear in argv, repr, logs, or RPC
payloads.

### Orphaned sidecar lease recovery (2026-09-21)

**Problem.** A UI-triggered restart deadlocked the server: the manager's 12s
SIGKILL escalation fired before the worker finished its graceful shutdown
sequence (the storage-sidecar stop is the last step), orphaning the native
Tofu-DB authority. The lease stamp's `owner_kind: "tofudb"` was not a known
kind to `server_manager.read_storage_lease_status`, so the holder classified
as `unknown`, skipped the bounded sidecar drain grace, and every subsequent
start failed closed with "refusing to start a second storage authority" until
manual intervention.

**Decision.** Three layered defenses in `server_manager.py`, all keyed off the
OS flock as sole lease authority:

1. Classification: the stamp kind `tofudb` normalizes to `storage_sidecar`,
   and `_legacy_storage_lease_owner` recognizes the `tofu-db serve` command
   line, so the native authority gets the same 10s drain grace as the Python
   sidecar.
2. Orphan reaping: when the drain grace expires and the holder is still a
   verified same-host process whose command line still matches a storage
   sidecar (PID-reuse guard), the manager sends SIGTERM, waits up to 15s for
   the lease to clear, then SIGKILLs as the final backstop. Unknown, foreign,
   and offline-maintenance holders remain fail-closed.
3. Escalation budget: the manager's default terminate timeout rose from 12s
   and now mirrors the worker's configured graceful-shutdown hard budget
   (`TOFU_SHUTDOWN_HARD_SECS` from the spawn environment or project .env,
   default 30s) plus a fixed 5s margin, so SIGKILL stays the outer backstop
   to the worker's own deadline instead of pre-empting it mid-sequence.

**Alternatives considered.** Relying solely on the close-on-exec EOF watcher
was the status quo and demonstrably insufficient once the worker is killed
mid-shutdown. Reaping any lease holder regardless of kind was rejected: an
unverifiable or foreign authority must block start, never be signalled.
Shrinking the worker shutdown sequence to fit 12s was rejected: the sequence
is already individually bounded, and the sidecar stop must remain last so
background producers never observe a storage outage.

## Retention and size bounds

- Streaming task frames: 6 hours.
- Structural request-inspector events: 1 day (the conversation-sync replay window).
- Settled attempt replay events: 1 day in personal mode, 7 days in distributed
  mode; the permanent turn projection is unaffected.
- Command receipts: 1 day (the conversation-sync replay window), pruned by
  `command.receipt.prune`; expiry never reads receipt payloads, and the native
  authority publishes an ordered age locator atomically with each receipt.
- Per-generation-attempt timing traces are durable user state, not replay
  transport. Schema 46 owns the bounded document in
  `storage_generation_attempts.timing_trace_json`; settlement freezes server
  spans and user-visible phase history there and mirrors the terminal snapshot
  into the current `projection.timingTrace`. Owner-scoped
  `turn.perception.record` updates only the small attempt document under the terminal-event
  lock. Tofu-DB's sole effectless command IR step still commits its owner-scoped OCC mutation
  without Turn/revision/sync/receipt/outbox growth or a generic exemption. Event pruning never deletes
  that snapshot, and a later attempt cannot overwrite an older task's evidence.
  One trace is capped at 256 spans, 128 gaps, 128 prompt rows, 64 client receipts,
  and 96 KiB with explicit dropped counters.
- Schema 47 adds the partial
  `(conversation_id, created_at DESC, attempt_id DESC)` discovery index only for
  attempts with a non-empty task ID. `turn.timing_trace.list` selects no trace
  JSON or content, filters by the joined Turn owner before `LIMIT`, and returns
  at most 100 compact rows plus `has_more`. Thus Request Inspector paging is
  proportional to the requested conversation page rather than a global
  `task_results` scan; index growth is exactly one derived entry per
  externally addressable generation attempt. Native Turn authority also keeps one compact deletion directory per Turn: at most 64 Attempts and 64 KiB, with a 16 KiB versioned tombstone containing every retained Attempt identity. Creation and lifecycle changes update it in the same OCC transaction. Turn and branch deletion use the directory to retire all historical Attempt/event and timing/dispatch state without reading blob-capable Attempt payloads; claims remain fenced for seven days. Trash capsules retain and restore only the inert directory/count identity evidence, not Attempt documents or events, so later deletion/purge releases every claim without reviving work.
- Conversation sync replay rows: 1 day; expired cursors require a snapshot.

Cold chat replay uses owner-scoped `task_results.replay_get` for status/clocks
(with terminal content/thinking opt-in), `event.bounds` for count/min/max, and
bounded `event.list` pages for ordered bodies; raw records are not exposed.

`event.list(payload_types)` selects bodies only for those types (at most 64
strings of 1–128 characters); other rows retain sequence/time/type without body
decoding/transfer. Omission preserves full replay; empty lists select metadata.
SQLite/PostgreSQL keep identical task ownership and filter/page limits.

`event.latest(metadata_only:true)` returns final sequence/time/type without body
(default: full replay). After 200,000 detail rows, trace readers use it plus a
type-filtered terminal read and report partial `event-limit` coverage. Routes own
neither JSON decoding nor SQL; missing/foreign task results are indistinguishable.

`record.list(include_value:false)` returns only key/version/updated_at_ms with
unchanged prefix/cursor/order/scope/page bounds. SQL omits the value column;
native reads only the document header, not JSON/blob content. Default/true keeps
full reads; nonboolean flags fail protocol admission. Repositories use this to
check reconstructible roster versions without hydrating dialogue.

Task-result writes remain receipt-free, version-witnessed snapshots. The
additive `tofu.task-results.checkpoint.guard/v1` mode first takes the same
owner-qualified conversation lifecycle lock used by delete/purge, validates
the parent in that transaction, then takes the task-result key lock and
enforces task ownership, terminal regression, abort-tombstone preservation,
identical replay, and CAS. A record another Attempt wrote admits only its
Turn's current bound Attempt ([reused task identities](#restart-readiness-and-recovery)).
A missing parent, foreign key collision, or proven
status fence returns one indistinguishable `owned:false` result without
mutating authority. Only an exact guard echo lets a new manager cache the
returned version and collapse later checkpoints from three RPCs to one; old
managers retain the unguarded operation, and a new manager talking to an old
Sidecar retains both compatibility reads. Reconstructible `running` snapshots
get one maintenance-priority writer admission. Pending birth and
terminal snapshots keep user priority and five bounded attempts; admission or
CAS pressure is never reported as an ownership fence.

Problem: a constant checkpoint deadline below the authority's queue tail
refused best-effort checkpoints under congestion, and the refusals repeated
(`lib/storage/deadline_policy.py`). Decision: nonterminal checkpoints share
one budget built from observed service time inside fixed bounds, 1-4 s for
the write and 0.25-2 s for a preflight read. No hardware probe is read, and an
observation only lengthens a budget above its fixed floor, so a slow host is
never refused work that the fixed floor admits ("Hardware never limits work",
`docs/RESOURCE_CONTROL.md`). Tests that assert the budget drop prior samples
through `reset_storage_service_observations()` and pin the fixed floor.
Alternatives rejected: a fixed constant brings the congestion refusals back;
comparing against a recomputed policy answer let the asserted bound move
with samples left by earlier tests (1 s idle, 4 s under load).

The additive `tofu.task-results.checkpoint.cache-settings/v1` capability commits at most two bounded facts to owner-qualified conversation settings with the task snapshot; no new schema, wire fields or command receipt.
- `cache_prefix_hwm` is positive and monotonic-max; `last_turn_cache_read` is nonnegative and LWW on a new task write. Observed zero/floor reads replace older warm baselines; missing/null/invalid usage omits the candidate.
- `cache_baseline` (a JSON object, at most 4096 canonical bytes) is the last read's annex: refused without a `last_turn_cache_read` candidate, and every written last read replaces setting `cacheBaseline` with it or removes the setting when absent. Peers that predate it keep it only in the row.
- Owner-local caches distinguish absence from zero. Identical replay after ambiguous acknowledgement may repair/increase HWM but repairs last-read only if absent/invalid, never replacing a present zero or a newer value.
- Responses echo authoritative values and a commit bit. The manager clears candidates only after exact guard/capability echoes; running checkpoints retain the read candidate until terminal task-result publication. Children/inline/transients never publish conversation cache facts.
- Old Sidecars and legacy unscoped callers retain serialized best-effort per-fact compatibility; a protocol validation error never downgrades to an out-of-transaction write. Existing v1 peers rejecting zero require coordinated upgrade.

**Problem:** zero conflated with absence resurrected stale warm predecessors.
**Decision:** keep task-result publication as the sole scoped durability authority.
**Alternative rejected:** scope teardown writes bypass parent/status/CAS fences after failed staging and break atomic publication.
Process-local completed predecessors and the 30-second owner cache are not distributed ordering: a crash before terminal publication preserves the previous durable baseline; concurrent root turns/replicas observe last committed publication, not logical turn-start order. A distributed turn-order fence requires a separate contract change.

- Sidecar rate-limit events: every row carries its originating 1-second..7-day
  window as an exact expiry; each later check removes at most 256 globally
  expired rows through the age index, so one-shot identities are reclaimed
  without a table scan. Schema v43 resets only legacy rows that had no TTL.
- Raw provider archives: each attempt stores at most 16 MiB of compressed
  request/response blobs (`storage_raw_archives.stored_bytes`) against a 4 GiB
  global budget; over-budget puts degrade to bounded `partial` placeholder
  rows instead of failing the generation. The live total is the
  `storage_meta.raw_archive_stored_bytes` counter — bootstrapped once from a
  `SUM(stored_bytes)` scan under the budget lock, charged on insert, and
  debited by every archive delete path (conversation delete, Turn row-set
  retirement) in the same transaction — so a `raw_archive.put` never scans
  the archive table, and its post-insert metadata is assembled from the
  values just written rather than a blob read-back on the single writer.
- Recoverable conversation trash: 30 days.
- Native physical storage: superseded versions are reclaimed by the online
  collector, which rewrites a payload segment once its dead bytes reach its
  live bytes, and the native search projection retires its WAL history to the
  source's retained bound; an automatic search namespace whose owner
  authority is gone is removed
  ([inventory and lifecycles](STORAGE_OPERATIONS.md#durable-store-growth-inventory-2026-11-15)).
  Measure liveness on a copy with `tofu-db gc-census`.
- Tool-result artifacts: owner-scoped, content-addressed reconstructible data;
  each write declares an expiry, reads/searches reject the wrong owner and
  expired rows, and maintenance prunes expired rows in bounded batches.
- Non-terminal attempt-event payload: maximum 4 MiB.
- Every attempt event, terminal settlements and the checkpoint-resume
  bootstrap included: at most `maximumAttemptEventDocumentBytes` (32 MiB,
  `contracts/tofudb_ir_v1.json`), the bound native reads and the SQL-to-native
  import admit; a larger event is refused as `storage_payload_too_large`
  ([STORAGE_EVENT_REPLAY.md](STORAGE_EVENT_REPLAY.md#attempt-event-document-bound-at-write)).
- Storage RPC frame: maximum 64 MiB; personal-mode active RPCs adapt from 2..12
  using effective CPU and memory, while distributed mode defaults to 64. A
  separate serialized-frame budget is resolved independently per Sidecar and
  client process: 128..512 MiB in personal mode (128 MiB at the 8 GiB
  reference and on probe failure) and 1 GiB in distributed mode, with an
  explicit 128 MiB..8 GiB range.
- Transcript analytics use the owner-scoped conversation repository's
  metadata-first scan and hydrate at most four conversations per RPC. A frame
  limit response recursively splits that batch; one oversize conversation
  fails loudly instead of producing an incomplete report.
- Local SQL conversation-search projection: demand-created query-only readers
  through the shared SQLite connection owner, launch-derived idle reuse, one
  independent projection writer, 8-row/2-MiB authority scan pages and no
  authority-writer backfill work. Close joins connecting/borrowed readers.
  Cache growth follows the indexed source corpus without a global byte quota;
  physical I/O failure retains explicit diagnosis and durable source authority.

Retention runs in separately committed pages and reports whether backlog
remains. Permanent turn projections and active headers are never retention
targets. Command receipts and backups follow their dedicated operational
policies.

Task-event payloads use a private at-rest codec on both backends. Canonical
JSON below 64 KiB stays byte-identical; a larger event gets one deterministic
zlib level-1 attempt and stores the envelope only when it is smaller. Reads
restore the original semantic event before replay, and natural-key duplicate
checks compare the canonical decoded bytes. Stored and decoded forms are each
bounded by the 64 MiB RPC ceiling. Unsupported, truncated, corrupt, trailing,
or length-mismatched envelopes fail as `database_integrity`; existing plain
JSON rows remain readable without migration.

`tool_result_artifacts` 存放有界工具证据（正文及 canonical manifest），不是永久用户状态或 transcript authority；网页长文本按 UTF-8 边界分为 4 MiB part，由 manifest 跨 part 签名续读。
容量满了不会拒绝新证据：超过 owner/global 字节或行目标时，先在配额锁内回收过期行，再按声明的 TTL 顺序淘汰最早到期的已保留行，直到新产物可以容纳。单个产物即使大于整个（可能被 launch 收紧的）字节目标，也会在回收完该范围内所有可回收行后照常写入——`artifactBytes` 是唯一的尺寸校验；目标超出部分由最新一行承担，下一次写入再回收最早到期行。淘汰只发生在该表，会话/消息/审批等用户状态不在回收范围。
应用仅经 repository / `tool_result_artifact.put/read/search/prune` 访问，显式传 `user_id`；
`contracts/tool_result_query_v1.json` 统一声明 typed manifest、read/search/JSON Pointer、签名游标及资源上限。
引用暴露 CAS 摘要而非磁盘路径；每次 child 访问重验 owner/expiry，未获取/未保留的范围不得宣称完整零命中。
source、retention、view coverage 与 executionStatus 独立；图片原始 bytes 继续归既有 attachment authority。
同内容重写不缩短已有有效期；到期/缺失/超额明确不可用，绝不通过重执行伪造历史证据。

**Retained evidence reclaims; it never refuses user work (decision 2026-11-26).**
Problem: `tool_result_artifact.put` at `priority=user` was answered
`storage_payload_too_large` (`Tool result persistence quota exceeded`) while the
owner pool was full of live rows; after reclaim-to-admit landed, the residual
refusal was one artifact larger than the launch-tightened byte target. The SQL
writer's `priority` is a scheduling class, not a durability class, and a
retention target is not an input-size bound. Decision: `artifactBytes` remains
the only size validation; admission drains expired rows, evicts the
earliest-expiring retained rows of every over-target scope, and when nothing
remains reclaimable it admits the contract-sized artifact anyway. The overshoot
is one row and the next admission reclaims it. Alternatives rejected: refusing
a user-priority observation (hardware/probe budget would limit work), raising a
number (a tuning fix, not a structural one), or silently downgrading the
observation (loses visible evidence). Verify
`tests/tools/test_tool_result_artifact_retention.py` and
`tests/tools/test_tool_result_query_canonical.py`.

最终宿主执行结论或 source coverage 改变时，结果预算入口重新发布对应的
canonical manifest，继续引用原始证据；原 manifest 保持不可变。发布失败会
撤下过时的模型可见引用并明确报告 retention 不可用。已一致的结果复用不写存储。
SQLite / TofuDB 的固定样本均验证：16,800 字节原文只增加一个 286–289 字节的
序列化 manifest 正文，未复制原文；新记录仍受既有 owner、配额和到期策略约束。
语义与备选方案见 [结果预算契约](CONTEXT_BUDGET_POLICY.md#round-result-evidence)，
写入次数、体积及重启读回由 `tests/tools/test_canonical_envelope_verdict_backends.py` 验证。

**Spill-origin persistence (decision 2026-09-22).** An oversized tool result is replaced at dispatch time by a v2 envelope whose `artifactRef` is a bare content digest — by construction it carries NO provenance. The in-task `_artifactProvenance` map (source round + tool display) lets a same-turn `read_tool_artifact`/`search_tool_artifact` row label itself `R54 compacted · web_search: …`, but that map dies with its turn, so a cross-turn read-back fell back to the opaque digest label. Problem: recover the origin after the source turn. Decision: mirror the tiny origin record through the GENERIC `record.put/get` store (namespace `tool_result_artifact_origin`, keyed by content digest, value carrying `user_id` + `expiresAtMs`); the read boundary (`artifact_provenance`) consults the in-task map first, then the durable record when an owner is resolvable. Alternatives considered: (a) a dedicated `tool_result_artifact_origin.*` operation pair + owner-keyed table was rejected — provenance is a reconstructible advisory read-model, and `record.*` already owns the dual-backend-certified "small JSON by key" contract on both TofuDB and the SQL sidecar, so a parallel table would re-implement that subset (and force an IR `logicalTables` bump + new semantic-executor layout + differential scripts) for zero behavioural gain; (b) embedding the origin inside the artifact body's envelope was rejected — it pollutes the evidence the model reads back and breaks the content-digest dedup (two turns spilling identical content must share one artifact row). The origin record is overwrite-on-respill (latest source wins) and lazily expires with its artifact's TTL; a store hiccup degrades to the in-task map only and never fails a tool settle. TODO(enterprise): `storage_records` has no `user_id` column, so owner isolation is carried inside the value and enforced at the read boundary (the `task_results` pattern); a second real user requires keeping that filter and moving to an owner-keyed store.

**Model-facing semantic alias (decision 2026-09-22).** Problem: the sparse model projection of a spilled result quoted the raw `tool-result:<sha256>` pointer — 76 chars of random hex that tokenizes poorly and carries no meaning, and every `read_tool_artifact`/`search_tool_artifact` call had to re-quote it. Decision: storage keeps the bare digest as its ONLY key (CAS dedup, manifest children, signed cursor binding, and compaction anchors all depend on that shape), while the model-visible envelope projection carries a deterministic alias `tr:<slug>:<digest-prefix>` (semantic slug from the tool display, 8-hex digest prefix, schema stays within the 96-char ceiling). The alias is minted at settle time and persisted through the generic `record.*` store (namespace `tool_result_artifact_alias`, owner + lazy expiry in the value, same TODO(enterprise) caveat as the origin record); read/search handlers and the display relabel resolve it back to the digest BEFORE any storage call, so cursors keep binding the digest and a wrong alias fails loud (`artifact_unavailable`) instead of silently reading neighbouring evidence. Determinism keeps re-spills idempotent and replay/dedup projections stable; a same-slug same-prefix collision with different content lengthens the suffix (8/16/32/64; every claim is a version-guarded `record.put`, foreign or concurrently moved rows are never overwritten), so a wrong-content mapping is structurally impossible rather than merely unlikely. Mint/claim failures degrade to the digest projection, never failing a settle. Alternatives considered: (a) a truncated digest as the storage key was rejected — a collision would silently return the wrong evidence, strictly worse than a typed error, and would rewrite both backends' validators; (b) a monotonic short counter (`tr:7`) was rejected — it needs atomic counter state, is unstable across turns, breaks loop-breaker projection identity, and is no more memorable; (c) a bare semantic slug without hex was rejected — same-tool spills collide and a hallucinated slug cannot be distinguished from a wrong one; (d) re-encoding the digest (base32/base64) was rejected — ~20% shorter but still meaningless to BPE and to the model.

**Alias claim cost (decision 2026-10-28).** Problem: the claim sat on the settle path as get → put → read-after-write get, and the per-result and round-aggregate budgets minted the same alias twice, so one spilled result cost seven alias round trips plus the artifact put before the model could see it (`benchmarks/tool_dispatch_overhead.py`: 9 synchronous non-event storage operations per spilled `search_files`). Decision: a fresh alias is one `record.put` with `expected_version: 0` (both authorities treat an absent row as version 0); on conflict the row is read once and only our own (refresh) or an expired row is replaced at exactly the observed version, otherwise the suffix lengthens; a re-mint in the same task reuses its own claim while that claim keeps at least half its TTL. The same benchmark measures 4 operations per spilled result. Alternatives considered: (a) keeping read-before-write and dropping only the verify still costs two round trips and needs the verify to close the race; (b) minting asynchronously after settle was rejected because the collision check decides the alias text the model sees. Expected CAS conflicts (cross-turn identical re-spills) are DEBUG `concurrency verdict` lines in the SQLite sidecar's writer log, never failures.

## Failure contract

Storage errors expose a stable code, retryability, retry delay, and operation
ID without SQL or sensitive parameters. A capacity response produced before
the server reads or dispatches a request may additionally carry the literal
boolean `request_not_dispatched=true`; absence, false, strings, transport EOF,
timeouts, and backend errors all mean execution state is unknown. Core codes
are:

- `database_not_found`, `database_conflict`, `database_forbidden`,
  `database_busy`;
- `database_unavailable`, `database_timeout`;
- `database_integrity`, `database_protocol_error`, `database_internal`;
- `database_invalid_payload`;
- `conversation_authority_conflict`, `storage_payload_too_large`;
- `plugin_storage_incompatible`.

**Unclassified native engine failures (decision 2026-11-13).** Problem: the
native engine answered every failure its semantic mapper did not recognize
(a poisoned lock, a panicked worker, an invariant it checks) as the retryable
`database_unavailable`, so clients retried a fault that cannot pass before
the process restarts for as long as the authority kept answering; one
coordinator stayed down for 5 hours that way. Decision:
`semantic_executor::map_storage_error` answers such a failure as the
non-retryable `database_internal` (status 500, `contracts/storage_v2.json`
`serverSession.statusCodes.internal`) with a bounded diagnostic naming its
cause. Failures a retry can outlive stay the retryable `database_unavailable`:
the authority's latch (`engine::requires_reopen`; the recycle reopens it), OS
errors (also through `vfs::PathIoError`), a WAL write or sync failure the
barrier latched (`wal::LatchedFlushFailure`; receipts resolve the commit), a
component closed or cancelled for a stop or restart, an index still opening,
and a write that made no progress. Alternatives rejected: keeping the
retryable default hides persistent faults behind silent retries; a
non-retryable `database_unavailable` would contradict the transient meaning
every caller gives that code; an integrity code would page for corruption
that did not happen. Verify
`semantic_executor::tests::an_unclassified_engine_error_is_a_non_retryable_internal_error_naming_its_cause`,
`failures_a_retry_can_outlive_stay_retryable_database_unavailable` and
`server::tests::an_unclassified_engine_error_answers_a_non_retryable_internal_error_naming_its_cause`.

**A replayed CAS race is not a writer refusal (decision 2026-11-26).**
Problem: the SQLite writer logged every failed job at WARNING as `SQLite
writer job failed`, so a correctly refused `record.put` version CAS, a lane
fence, or a typed protocol refusal sat in the same stream as genuine
acquisition timeouts and a wedged lane; the 2026-11-26 incident was
unreadable for that reason. Decision: the writer classifies by the shared
typed code — a rebaseable concurrency verdict (`database_conflict`,
`turn_projection_stale`, `turn_in_progress`, `turn_lane_advanced`,
`turn_superseded_by_human`, `turn_later_turns_changed`/
`_unacknowledged`) is logged at DEBUG as a `concurrency verdict` because its
owner re-reads and replays it; any other StorageError answered below 500 is
an INFO `refused a domain request`; everything else stays WARNING.
Classification is never derived from message text (the sole exception is the
canonical command-id-reuse sentinel, a caller bug rather than a concurrency
signal), and no code is silenced: every client-side `tofu_storage_rpc_seconds`
series with `outcome=error` carries the classified `code` label, so a verdict
kept out of the INFO log stays attributable per operation and code at
`/metrics` (the resident execution host's `tofu_execution_storage_rpc_seconds`
mirror includes the same label). The metric is recorded at the one client
boundary that defines the outcome, so this covers transport timeouts and
local refusals the writer never sees, not only writer-classified jobs.
Alternatives rejected: message matching (fragile), logging every refusal at
WARNING (the defect), keeping a handled concurrency signal in the INFO
failure stream, a first-occurrence INFO line (stateful, lost on restart, and
still noisy across operations), or suppressing conflicts (they are the
caller's CAS retry signal). Verify
`tests/storage_authority_sql/test_turn_lane_witness.py::test_writer_classifies_domain_verdicts_out_of_the_failure_stream`
and
`tests/storage/test_storage_application_contract.py::test_storage_rpc_error_metric_names_the_concurrency_verdict`.

**A model-routing CAS conflict is replayed, not thrown at the caller (decision
2026-11-26).** Problem: `model_routing.commit` compared the caller's
`expected_revision` under the owner lock and raised `database_conflict` on a
race; `ModelRoutingRepository.compare_and_swap` passed that raw storage error
through, so conflict-aware sweeps that catch `ModelRoutingError`
(`template_supply`, `plan_accounts`) never re-read, and `mutate` exhausted a
fixed retry count. A stale revision is the normal signal that another writer
committed first, not a persistence failure. Decision: the repository translates
the storage CAS verdict into
`ModelRoutingError(kind=model_routing_revision_conflict)`; `mutate` re-reads
the winner's document, replays the same pure mutation and commits its own
change with no retry allowance to exhaust. `compare_and_swap` keeps the
optimistic fence for whole-document callers: a genuine user edit still gets a
typed 409, never a silent overwrite. Alternatives rejected: merging two whole
documents (silently drops concurrent list edits), retrying the same stale
document (lost update), or only renaming/silencing the log line (leaves the
conflict unresolved). Verify
`tests/model_routing/test_repository_mutate_commit.py` and
`tests/model_routing/test_template_supply_races.py`.

**Lane liveness is proved by the Attempt's own work (decision 2026-11-26).**
Problem: `turn.create_pair` and `turn.queue.activate` called an Attempt live
from `storage_generation_attempts.status IN ('pending','running')` alone,
while `turn.recover` excluded `conversation-attempt:%` rows outright. A
settlement that was refused or rolled back therefore left a `running` row
whose bound Worker job had already reached a terminal state: no claim could
resume it, every later Turn of the lane (a Coordinator wake included) was
refused `turn_in_progress`, and nothing could ever settle it. Decision: one
witness — the Attempt's `storage_worker_jobs` row is not in
`WORKER_TERMINAL_STATES` (`_turns_core._finished_attempt_sql`) — is the
single liveness input of both the fence and the sweep. An Attempt with an
empty `task_id` stays live because it awaits dispatch, a claimed job stays
live whatever its lease says, and `created_before_ms` still bounds the
restart sweep's scope, so a sweep never settles work another process may
still be executing. Alternatives rejected: an Attempt lease column (a second
liveness authority beside the job's), settling dead rows inside the turn
fence (settlement is not admission), and shortening the fence to status only
with a retry (the wedge itself). Verify
`tests/storage_authority_sql/test_turn_lane_witness.py` and
`tests/storage/test_storage_authority_sql_contract.py::test_sidecar_turn_pair_enforces_lane_serialization`.

**An engine code the taxonomy folds stays countable (2026-11-18).** Problem:
the native engine's `invalid_request` (a request it refuses to admit, e.g. a
reassembled streamed request re-admitted through the single-frame bound) is
not a core code, so `StorageError` folded it into `database_internal` and the
only trace was message text: on 2026-11-18 a Worker's task-event delivery died
on it twice (10:39, 10:40), 250 log lines before engine `a3828251c8` went live
at 11:16:44. Decision: the fold keeps classification unchanged and records the
authority's own code in the diagnostic field `StorageError.wire_code`. The
task-event delivery pump counts persist failures by that code (its wire code
when folded, otherwise `code`), logs it as `code=`, and `/metrics` exports
`tofu_task_event_delivery_storage_failures_total{code}` with an explicit
`code="invalid_request"` sample. Standing expectation: that sample stays 0; any
increase is a contract defect between client and engine, never load. Verify
`tests/tasks_pkg/test_task_event_delivery.py::test_persist_failures_are_counted_and_exported_by_storage_code`
and the engine regression
`server::tests::a_streamed_commit_that_defers_its_spill_replays_as_the_streamed_request_it_is`.
Alternatives rejected: mapping `invalid_request` to `database_protocol_error`
changes how startup recovery, background delivery and the HTTP boundary treat
the failure; a log-text patrol breaks when wording changes.

**Search input classification (decision 2026-11-01).** Problem: both
authorities answered a rejected `conversation.search` cursor with
`database_protocol_error`, which the HTTP boundary answers as a server fault
([API_CONTRACT.md](contracts/API_CONTRACT.md) §2.3), so a browser holding a
stale or damaged continuation got a 500. Decision: a search cursor that is over
`cursorBytes`, undecodable, or bound to another authority, owner or query fails
as `database_invalid_payload`, the storage code answered as the caller's typed
400. A query over `queryCharacters`/`queryTerms` or containing NUL and a
non-boolean `page` flag (`contracts/conversation_search_v2.json`) stay
`database_protocol_error`: the application boundary
(`lib/conversations/search.py`) rejects those before dispatch, so storage sees
them only from a broken caller. Both authorities agree, pinned on both lanes by
`test_search_v2_pages_preserve_title_sources_and_long_message_tail` in
`tests/tofudb/test_tofudb_differential.py`. Alternatives rejected: making query
or page faults `database_invalid_payload` would report the calling
application's validation bug as the end user's mistake; leaving cursors a
protocol error turns an ordinary stale continuation into a server failure.

Busy/unavailable/timeout may be retried only where the operation contract says
the write is idempotent. The synchronous client grants commands its existing
three-attempt ceiling only when every failed attempt carries the literal
pre-dispatch proof; it assigns a new request ID, preserves the command ID and
payload, obeys `retry_after_ms`, and otherwise raises after the first ambiguous
failure. This lets a short Sidecar handler-capacity burst settle without ever
replaying a possibly executed mutation. Local client counters and Prometheus
expose retries and retry-bound exhaustion. Integrity/protocol faults fail
closed. A legacy message-array write receives
`conversation_authority_conflict`; clients must use turn commands rather than
GET/rebase/retry.

### Client retry contract

**Wait while the authority lives (owner decision 2026-11-08).** Problem: the
storage.v2 client failed a replay-safe call after a fixed window (per-attempt
deadline × attempts, at least 45 s for commands) while supervision still proved
the authority alive. A starved authority that held its mutex for 121.6 s on
2026-11-07 therefore surfaced as `storage_unavailable` 503s and failed task
writes just before it answered, and the window was one more timing knob.
Decision: a runtime-bound client (`packages/tofu-storage-client`, reached
through the Python boundary `lib/storage/v2_client.py`) waits out
classified transient failures (`database_timeout`, `database_busy`,
`database_unavailable`) of replay-safe calls — queries, and commands with their
unchanged receipt identity — within the live-authority retry budget below.
Every replay keeps the full per-attempt wire deadline and the existing backoff:
busy commands 2 ms doubling to 250 ms; otherwise the server hint, then 0.5 s
doubling to 8 s, jittered. The retry/deadline decision tables and the live loop are the Rust
implementation in `packages/tofu-storage-client/src/policy.rs` and
`src/client.rs`; `tests/storage/test_storage_policy_native_parity.py` keeps
the classic/v1 and observed-service sections against their Python owners, while
the v2 section is replayed by the crate's own `tests/policy.rs`. Liveness comes
only from existing supervision state: between attempts
the client pauses on `StorageRuntime._recover_client`, which returns the ready
generation while the runtime reports its authority ready (including a starved
attachment the external monitor keeps and a managed child not yet recycled),
waits out a restart in flight within the existing `_FENCE_RESTART_WAIT_CAP_S`
window, and raises as soon as the authority is proven down: degraded by the
crash breaker, start refused, stopping or stopped, or exited with no restart
worker coming. A child that exited before its monitor's next poll is a restart
in flight: until the crash callback runs, the runtime still holds readiness and
no worker exists, and that callback fences readiness and starts the worker
under one hold. Refusing that window lost the replay of a command whose
acknowledgement died with the child (`tests/tofudb/test_native_lost_ack_recovery.py`).
`StorageRuntime.stop()` wakes paused callers. The two non-retryable
`database_unavailable` raises name their state, because one shared text made a
harness stop read as a breaker trip: a stopping runtime raises
`Storage runtime is stopping`, a degraded one the degraded text new calls get,
and a stop outranks a degraded verdict since it also ends the post-trip
retries. The first such raise of each stop or breaker episode logs one
`tofu.storage.runtime` warning naming the state (and the breaker's reason);
later paused callers in that episode fail unlogged. A non-transient code or a
command without replay safety still raises on its first failure. Supervision's
own verdict (the unresponsive budget, applied only to an engine with no
answer and no kernel wait) remains the only time-based fence, and a wedged holder cannot hide behind the
wait: the engine's authority watch (`packages/tofu-db/src/authority_watch.rs`)
reports `system.health` not ready once foreground contention passes its wedge
threshold, so supervision recycles or detaches that authority and paused
callers then fail.

**Live-authority retry guardrail (owner decision 2026-12-01).** Problem: the
unbounded live wait is correct for a brownout but, with no ceiling, one call
can replay indefinitely while the runtime still calls the authority alive.
The 2026-12-02 local log window around the 23:05–23:14 storm shows calls at
38–40 attempts and 476–501 s that eventually succeeded; a pathological call
would otherwise pin its thread and re-pay the whole per-attempt deadline
forever. The after-window aggregate that motivated this audit (`286` retry
lines, `database_unavailable` 157 / `database_timeout` 129, summed
`waiting … so far` 1,714.8 s) is a sum of per-thread cumulative waits, not
actual sleep: the same 286 lines carry only 41.9 s of scheduled pauses, and
the largest single-call wait in that window is 34.1 s. Decision: a
runtime-bound call stops before another replay that would take it past
`_LIVE_AUTHORITY_RETRY_BUDGET_S` (600 s of elapsed call time). An attempt
already in flight is never interrupted, so an authority that answers inside
it still succeeds; the budget covers every observed recovery (the documented
121.6 s authority hold and the 501.4 s worst successful replay) and only ends
a genuinely pathological wait. The failure is a retryable `database_timeout`
with `wire_code=retry_budget_exhausted` and a message naming the operation,
attempt count, elapsed time, budget and last failure; the owning retry layer
(`wait_for_persistence` and friends) can re-issue the same operation with its
unchanged receipt identity, and the supervisor still owns liveness and
restart, so recovery moves layers rather than disappearing. Set the constant
to `None` to restore the pre-guardrail unbounded wait (code rollback seam; no
environment variable or setting). Alternatives rejected: a 180 s cap would
have failed the 476–501 s calls that actually succeeded in the observed
storm; keeping the unbounded wait leaves a thread-pinning failure mode that
no supervision verdict can distinguish from a starved authority; extending
per-attempt deadlines would re-pay more work per replay without bounding the
sum.

Engines predating the `domain_resource_bound` split shed that deterministic
per-request bound as a retryable `database_unavailable` whose whole message is
`database_resource_exhausted`. The client now classifies that exact shape as
non-retryable `database_resource_exhausted`, matching
`lib/storage_contracts/errors.py::is_resource_bound_refusal`, so a bound that
cannot change is never replayed.

Bounded exceptions keep their attempt bound (`read_attempts`, or 16 for a busy
command) and per-attempt deadlines, without the live-authority budget, because
waiting there is unsafe: a client without a runtime (standalone tools and tests) has no
liveness witness; `metrics()` observes the authority and must answer while it
is slow (`health()` is already one attempt on its own lane); a call on a thread
running an asyncio event loop would freeze the serving loop and is logged.
Callers that own their retry, or are fail-soft by contract, decline the in-call
wait with `storage_wait_owner(decline_storage_wait)` (`lib/agent_core/storage_waits.py`,
re-exported by `lib/storage/retry.py`; storage-free runs import the former):
the conversation event stream's steady-state change read, which must keep
emitting degraded heartbeats; the warm-up probes, bounded by their own
deadlines; the API-key audit touch, which defers itself and must not hold an
authenticated request; and advisory browser site observations, which must never
stall page research. Any other fail-soft caller with a short explicit deadline
waits while the authority lives until it declares an owner the same way.

Once a call has waited as long as a slow storage call (`SLOW_RPC_WARN_SECONDS`),
the client reports each further pause to the owners entered on its thread,
innermost first. `wait_for_persistence` presents its existing `Waiting for
storage` phase and ends the wait on Stop or shutdown, handing shutdown debt back
with the original failure; event delivery stamps the existing push-withheld
marker, which snapshots and heartbeats carry as `pushWithheld` to the browser's
`storage_wedged` phase. Retry log lines name the wait and its duration,
throttled per operation.

Callers audited on 2026-11-08. `turn_lifecycle.attempt_dispatch_lock` and
`_task_projection_critical_section` hold a per-attempt or per-task lock across
storage writes, and conversation worker recovery (exit receipts) runs under the
same dispatch lock: every contender needs the same authority, the authority's
progress never depends on these locks, and a proven-down verdict or stop
releases them, so they wait instead of failing. Sync route handlers run on
demand executors whose size is idle reuse only, so a long wait parks one thread
without exhausting a pool. Health and readiness endpoints read in-memory runtime
state and never RPC. At shutdown, owners end their waits on `server_shutdown`;
an unowned call ends when the authority answers, when supervision proves it
down, or when storage stops last.

Alternatives rejected: a longer fixed window still converts the next longer
stall into failures and keeps a knob; a client-side liveness probe duplicates
supervision and loads a starved authority; waiting only in callers (as
`wait_for_persistence` already did) leaves route handlers and repositories
failing after the window; failing on every not-ready state turns each
supervised restart into 503s; waiting through a restart without its window
parks callers behind an attachment whose engine may never return. The SQL
Sidecar client (`storage.v1`) keeps its three-attempt policy: it never replays
an ambiguous command, so it cannot wait one out. Specs:
`tests/storage/test_storage_v2_managed_recovery.py`,
`tests/storage/test_storage_v2_deadlines.py`,
`tests/tasks_pkg/test_agent_persistence_wait.py`,
`tests/tasks_pkg/test_task_event_delivery.py`,
`tests/conversation/test_conversation_stream_heartbeat.py`,
`tests/storage/test_storage_warmup.py`,
`tests/storage/test_credential_validation_budget.py` and
`tests/browser/test_browser_research.py`.

**`deadline_elapsed` classification (decision 2026-09-19).** The native daemon emits `deadline_elapsed` with the wire `retryable=false` because that single flag also gates command replay; both server variants are nevertheless replay-safe for an identical operation — the admission variant is a pre-dispatch rejection by construction, the execution variant aborts the transaction pre-commit, and committed commands always leave a durable `(tenant, owner, command_id)` receipt whose replay returns the recorded outcome. The storage.v2 client therefore classifies retry eligibility by code for `database_timeout`: reads replay freely, commands replay with the preserved command ID under the client retry contract above, as does a connection-level `database_unavailable`. Turn-critical writers (`deliver_invocation_event`, Flow chat turn commit) add one bounded backoff layer (`lib/storage/retry.py`) on top so a sub-minute authority brownout degrades to a wait instead of a fatal turn error — the 2026-09-19 incident killed a healthy 15-round conversation at round 16 from a single transient `deadline_elapsed` under cgroup memory pressure. Alternatives considered: (a) marking admission `deadline_elapsed` retryable on the wire was rejected — it conflates the two server variants behind one flag and requires a daemon rebuild for a client-side policy; (b) the 2026-09-18 rejection of client read retry (`docs/STORAGE_TOFUDB.md`, "would only queue more full scans") predates the server-side mid-operation deadline budgets that now bound every scan, so the amplification it feared no longer exists; (c) leaving each caller to invent its own classification was rejected — the policy belongs at one client chokepoint.

**Availability retry spacing (decision 2026-09-22).** The flat
`retry_after_ms` hint (50–100 ms) is tuned for a healthy authority's
millisecond blips; against a cgroup-memory-starved authority every retry
re-pays the full execution window, and a fleet of caller threads
re-attempting at hint spacing is the storm that keeps the authority starved
(the supervisor was withholding recycling while 120 sync threads retry-spun
the pool). The storage.v2 client therefore keeps the hint for the FIRST
availability retry — a healthy blip pays nothing — and spaces consecutive
`database_timeout`/`database_busy`/`database_unavailable` retries
exponentially (0.5 s doubling, 8 s cap, jittered).
Problem: millisecond retries amplify authority pressure. Decision: classified
pre-dispatch resource failures use congestion backoff, preserving command
identity. Authority busy retains fast WAL retries. The native client
has no pool-size or long-request admission refusal; its pool size controls idle
reuse ([session lifecycle](STORAGE_NATIVE_SESSIONS.md)). Alternatives rejected:
shrinking deadlines churns sessions and discards block-cache warming.

**Writer budgets follow the observed authority service time (decision
2026-10-22).** The native authority admits foreground work through one FIFO
queue in front of one exclusive authority mutex and charges that queue wait
against the caller's deadline, so a writer's budget has to cover the
authority's end-to-end service time, queue wait included. The nonterminal
task checkpoint carried a fixed 0.5 s budget for its whole read/write
sequence, and the measured client-side latency of that operation against the
live authority put its p98.8 at exactly 500 ms: roughly one percent of
checkpoints were refused with `deadline_elapsed` — reported by the client as
`database_timeout` — and the refusal repeated instead of clearing, because the
availability backoff then engaged only for a caller whose aggregate budget could
afford the wait (a 0.5 s per-attempt budget leaves 1.0 s, below the 4x
patience rule), so every attempt of one episode re-entered the same
congestion. The ghost then migrates from writer to writer: `credential.touch`
(2026-10-14, 53 refusals in one day, later eliminated) was followed by
`task_results.checkpoint` (48 in five days, growing to 21 on 2026-10-22).
`lib/storage/deadline_policy.py` is now the one owner of that budget: it
records the authority's observed service time per operation (bounded recent
window, pooled fallback for a cold operation) and answers how long a writer
may ask the authority to take; the checkpoint's read and its write each get
their own budget, and the total remains bounded. The estimate is the
observed tail scaled by a factor, clamped into the caller's floor and ceiling,
so the budget tracks the authority in use and returns to it when the
authority gets faster. Measurement against the live authority (2026-10-22,
10 h uptime, 321k calls): the authority itself is healthy — 400 serial
foreground writes measured p99 32 ms, a 64-way concurrent burst p99 104 ms,
no refusals, and `system.health` reports no authority wedge — while the
daemon's own counters show the queue, not the work, is the cost
(`authority_wait` 469k acquisitions / 9,671 s against `command_execute`
217k calls / 1,618 s). Alternatives considered: (a) raising the constant was
rejected — it re-breaks on the next slower authority and never scales with
the host; (b) a per-writer constant was rejected — the ghost migrates from
writer to writer, which is what this class of fix has done for a week;
(c) a priority lane in the native authority was deferred — the storage.v2
wire carries no priority field, so the client's `priority` argument never
reaches the daemon (the SQL sidecar honors `user`/`event`/`maintenance`
through one fair priority writer), and the native admission is a single FIFO
queue, so a turn-critical writer cannot yet overtake a bulk one; that gap
needs an engine change and is not a client-side decision. The authority's
long foreground-holding phases (overlay drain 16.1 s, catalog publication
2.5 s) stay above the checkpoint's 4 s ceiling, so a checkpoint that lands
inside one still fails — the ceiling, not the budget, is the remaining
bound.

**Event appends follow the writer budget and never race their own batch
(decision 2026-11-01).** Problem: the standalone event path kept per-writer
constants. `event.append_batch` asked for 2 s per attempt, and a producer
waited 5 s for its batched row before sending the same row again as
`event.append` with a 5 s deadline. Under congestion the batch's attempts
were refused (`deadline_elapsed`) while the batch was still in flight, so
every producer that gave up queued a second copy of its row beside the
retrying batch, adding load exactly when the authority's queue is the
bottleneck (2026-10-31: at least ten `event.append` refusals and an 11-minute
event barrier on one task). Decision: the batch RPC, a producer's wait for
dispatch, the flush barrier and the `event.append` fallback all take their
budget from `storage_write_deadline`, with each path's existing budget as the
floor (the batcher's 2 s, the event log's 5 s), so observed service time only
raises them. A row still queued when the wait expires is withdrawn and takes
the single natural-key fallback, as before. A dispatched row's producer awaits
the batch outcome, bounded by the batch RPC's own deadline or the worker's
exit, and falls back only after that batch settled with a failure; the
persistence wait still retries transient failures. Alternatives considered:
(a) keeping the in-flight fallback: natural-key deduplication keeps it
correct, but it doubles queue load under congestion; (b) reconciling through
an `event.list` read: one more request in the same congested queue, and it
cannot see a row whose batch has not committed yet; (c) the policy's 1 s
default floor: it lowered this path's cold-start budget, and a cold 200-event
batch on a loaded test host expired before it reached the writer.
Measurement (`benchmarks/event_append_congestion.py`; FIFO authority with
foreign 750 ms writers through the same client, four CPU-bound threads, both
trees on local disk, medians of three alternating fresh runs): with four
foreign writers and a warm policy, 8 lanes × 5 events took 58 → 10 event RPCs,
18 → 0 refusals, 2.58 → 1.00 sends per durable row, 37 → 0 concurrent
duplicate sends and p50/p95 latency 8.6/9.3 s → 7.2/7.6 s; with no prior
observations the first batch's three attempts are still refused at the 2 s
floor and its rows fall back only after it settles (63 → 18 RPCs, 45 → 0
duplicates). With eight foreign writers (queue wait above both old
deadlines) the old path made no row durable within 180 s (120 refused event
RPCs, 32 persistence retries); the new path committed all 12 rows with 6
batch RPCs.

**Request-oversize classification (decision 2026-09-22).** Both storage.v2
transports enforce the per-operation request payload bound (8 MiB minus
frame slack; only `artifact.create`, `task_results.checkpoint`, and
`tool_result_artifact.put` may stream up to 64 MiB) by rejecting the request
before any byte is dispatched. Semantic budgets can legitimately brush that
bound — the model-continuation candidate alone may reach 8 MiB and rides
inside the terminal `turn.event.record` request next to the projection
patch. The rejection is deterministic and caller-correctable, so both
clients classify it as `storage_payload_too_large` (the v1 sidecar
payload-cap code): the socket client keeps the provably aligned pooled
session instead of retiring it, and the embedded client must not map the
engine's request-size admission to retryable `database_unavailable` (that
would re-issue an undeliverable request until the deadline). Before this
decision the socket path surfaced the rejection as `database_protocol_error`
("codec failure"), a shape `lib/turn_lifecycle.py::_is_frame_overflow_error`
does not match, so the designed degradation — slim settlement with the
continuation marked `frame_over_budget`, then a cooperative abort when even
text no longer fits — never engaged and the raw error failed the turn.
Alternatives considered: (a) lowering the semantic continuation budget below
the wire bound was rejected as the primary fix — the terminal projection
patch is not bounded by the candidate budget, so overflow stays possible and
must have one correct classification wherever it fires; (b) widening the
turn fence's string matching was rejected — the v1 taxonomy already owns
this exact class, and one boundary failure must have one code on every
backend.

## Cold-authority warm-up

**Problem (observed 2026-09-16/18).** Cold native entity reads on DolphinFS FUSE cost tens of seconds
(thousands of ~25 ms file opens) against a 5 s client deadline. Abandoned calls discarded warming
progress, sustaining a timeout storm; one uninterrupted ~37 s scan restored millisecond reads.
**Decision.** `lib/storage/warmup.py` runs representative replay-safe reads of conversation, record,
task-results, timer and credential families in a **post-ready**, lifecycle-owned keeper thread.
Owner-scoped conversation and timer probes carry the same explicit `user_id` the authority
admits (minimum 1); those operations take no `tenant_id` because their SQL predicates are
owner-only. Without it the authority rejected three probes per pass and the keeper reported
three false WARNINGs at every boot and maintenance round.
`TOFU_STORAGE_KEEP_WARM_INTERVAL_SECONDS` defaults to 300 s; zero disables periodic warming, not
that initial pass. `TOFU_STORAGE_WARMUP_DEADLINE_SECONDS` (180 s) and
`TOFU_STORAGE_WARMUP_BOOT_BUDGET_SECONDS` (600 s) retain per-op and initial-pass bounds.
Independent probes use the shared demand executor: launch capacity sizes idle reuse, never
an active read quota. Cross-pass merging applies only to the same client, operation and canonical
payload; completed entries retire. Genuine unstarted worker failure is a failed probe, and does
not prevent the other reads from starting. A timed-out shutdown join retains the keeper handle;
`lib/server/server_shutdown.py` stops the keeper before the storage authority; once the keeper exits,
shutdown cancels unstarted probes and retains physical ownership of running reads
until they finish. Warming is fail-soft; durable recovery stays fail-closed. A larger fixed pool
was rejected because it would retain a count queue and stale ownership semantics.
**Alternatives rejected:** eager native index loading needs engine certification (deferred, not excluded);
relocating the authority changes durability; raising request deadlines charges users repeatedly for cold reads.
**Measurement:** 32 independent probes rendezvous with idle reuse hint 1 in 11.70 ms,
with zero workers left after joined shutdown (`test_storage_warmup_executor.py`).
`packages/tofu-db/src/cold_read_tests.rs` gates VFS io-ops; `maintenance_reopen` in
`scripts/tofudb_perf_compare.py` measures cold/warm latency ([charter](STORAGE_PERFORMANCE_CHARTER.md)).

## Restart readiness and recovery

**Problem:** one measured recovery phase took 86.4 s and reported 7,088 Project Brain reconciliations;
the old retry policy slept 49.5 s across six attempts on a deterministic protocol failure. These are
old-path observations, not a claimed production speedup.
**Decision:** `lib/server/server_assembly.py::_init_database` keeps task/turn settlement and active work-item
reconciliation behind readiness. Only typed `retryable=True` failures retry within a bound; permanent
protocol/schema/programming faults log step, elapsed time and code, then fail instead of publishing ready.
Optional pending-resume/background-command enrichment retries only typed transient failures; cache
warming starts post-ready. `project_brain_startup.recover_active_work_items` filters snapshot status
before task reads: older native snapshots include terminal history, not just active work. Terminal rows
must not incur task replay/no-op writes every boot; genuine active rows still settle durably.
**Alternatives rejected:** swallowed recovery errors leave active orphans behind a healthy UI; blanket
retries cannot repair deterministic errors; dropping history/switching authority weakens user durability.
The SQL orphan probe reads only root task status with each backend's JSON operator and returns an existence bit; nested status text is not recovery authority. Problem: textual LIKE is invalid for PostgreSQL JSONB and can match nested objects. Decision: use typed root-field extraction; casting JSONB to text preserves false positives. Specs: `tests/storage/test_task_recovery_probe.py`, `tests/server/test_server_startup_recovery.py`, `tests/storage/test_storage_warmup.py`,
`tests/storage/test_storage_warmup_executor.py`, `tests/project_mod/test_project_brain_recovery_pagination.py`,
`tests/storage/test_boot_recovery_probe.py`.

Reused task identities — **Problem:** a resumed project-dispatch Worker keeps its
predecessor's workspace task id (`project-worker:<assignmentId>`). Boot recovery
settles that task result `interrupted`, and the guarded checkpoint fence then
refused the resumed attempt as well: its terminal result became a "stale terminal
finalizer", so its workspace delivery record, completion listeners and git
checkpoint never ran (2026-11-06 restart). **Decision:** a guarded
`task_results.checkpoint` whose `metadata.attemptId` differs from the record's
writer, or that names an Attempt over an `interrupted` record, is admitted only
when that Attempt is its owned Turn's current Attempt bound to exactly this task
id, the evidence `turn.attempt.start` admits worker entry with. Both authorities
then apply the ordinary CAS: an `interrupted` record may become `running` again,
terminal records still never regress, abort tombstones carry over and native
clears the recovered reason as the SQL document replacement does. The
interrupted Attempt's own late writes stay fenced, and after a takeover the
predecessor is no longer the current Attempt. Birth rows name their Attempt, so a
recovered birth fences its own executor too. **Alternatives rejected:** a
per-attempt task id breaks the Worker's checkout, receipts and event stream;
lifting the recovery fence for any later writer, or trusting the named Attempt
without its Turn binding, lets a stale executor resurrect the record. Specs:
`tests/tasks_pkg/test_reused_task_result_takeover.py`, the differential script
`task_results reused identity admits only the current bound attempt` and
`task_result_reused_identity_admits_only_the_current_bound_attempt`.

Restart-settlement scope — **Problem:** personal composition pairs an API host with
a resident execution host, and both run executors: the API host starts
HTTP-initiated turns and the continuations its task-maintenance tick births from
background-command receipts. On the 2026-11-06 restart the API host resumed two
Worker turns at 11:04:22 while the execution host was still in boot recovery. The
execution host's post-serving backstop judged liveness by its own gate time
(11:05:58) and its own task registry, settled both live Attempts `interrupted` at
11:06:43, and their executors aborted on the rejected events. **Decision:** boot
recovery and the backstop share one scope: only Attempts created before this
process began booting (`server._BOOT_T0`, injected into `_init_database`) can be a
previous generation's leftovers. The manager starts the execution host before the
API host it pairs with, so every later Attempt is live in some process of the
current generation. `recover_stale_tasks_on_startup(created_before_ms=...)` records
the scope before its first storage read; the backstop re-runs exactly that scope,
still excluding its own registered tasks, and settles nothing in a process that
began no restart settlement. **Alternatives rejected:** keeping the gate cutoff
with the local registry cannot see another process's executors, and no
cross-process liveness channel exists; the OS process start time survives an
in-place re-exec, which keeps the PID, so it would hide the previous generation's
Attempts. Durable executor-owner evidence on every Attempt remains the complete
answer for an execution host replaced while its API host keeps running; it is a
storage-contract change. Specs: `tests/serving_loop_lifecycle/test_restart_settlement_scope.py`,
`tests/server/test_server_startup_recovery.py`.

Native Project Brain recovery — **Problem:** the 2026-10-20 startup spent 29.078 s
paging project recovery snapshots; checking active work materialized large terminal
history documents. **Decision:** `project_brain_recovery.rs` maintains one 40-byte
summary per project in the generated `project_brain_recovery_v1` namespace. The
summary binds its active-work bit to SHA-256 of the exact stored document header,
including its version/blob identity. Project mutation publishes both in the same
transaction; retirement removes both. Only a matching negative summary skips full
hydration. Missing, malformed or stale summaries use the original complete read;
active work still passes the existing durable startup reconciliation.

Legacy summaries are filled on the existing maintenance worker, at most 1,000
documents and one historical projection per round. It reads a pinned replica
outside the writer lock, then rechecks the exact header and owner cursor before
publishing. Summary and cursor commit atomically through maintenance writes and do
not generate logical-outbox business events. There is one bounded cursor per
registered tenant/owner, no new worker or full-history cache. Queries stay read-only;
the first upgraded restart can still pay legacy hydration until backfill completes.
**Alternatives rejected:** skipping all terminal-looking projects without a version
fence could hide newly active work; rewriting every old document on startup repeats
the delay; deferring active settlement beyond readiness admits orphaned work.
Verification: `project_brain` lifecycle/relink/outbox tests and recovery-summary
stale-source, cancellation, cross-owner and commit-fault tests.

Project-document recovery walk — **Problem:** on 2026-10-29 one restart spent
82.6 s of a 101.5 s storage-recovery phase in 24 recovery pages that returned one
active project. Older generations had left one `project_brain_by_updated_desc` row
per historical save, so a few summary-less inactive projects recurred on every
index page. Deduplication was page-local and a slow hydration ends a page at the
one-second yield, so the same projects were hydrated again on almost every page.
The backfill walked the same index, and its permanent completion marker never
revisited a project whose summary was missing or stale after its pass.
**Decision:** the restart walk and the backfill iterate the digest-keyed
`project_brain_documents` namespace: one row per project, whose scanned envelope is
the exact header its summary must match. The continuation is the last scanned
project (`ownerUserId`, `projectKey`), so settling or updating a project never moves
it across the cursor, and a complete walk hydrates each summary-less project at most
once and a negatively summarized project never. Update-index rows are not read; a
digest that differs from the envelope's recorded key fails closed. The backfill
keeps its source fence and one-projection rounds but uses a new cursor
(`backfill:documents`), so every project left without a valid summary gets one
pass; the completing round deletes the superseded `backfill` cursor in the same
transaction. A legacy project hydrated by one restart therefore gets a background
summary on the existing worker, and later restarts skip it once that is published. The SQL authority pages its one
row per project in primary-key order with the same cursor shape.
**Alternatives rejected:** a cross-page seen-set would have to travel in the
client-held cursor, grows with the project count and needs tamper protection;
skipping index rows whose timestamp differs from the document would hide a project
whose current row is missing; publishing summaries from the recovery read would put
writes back on its writer-free replica lane; raising the yield target only shortens
the page count on fast mounts. Measurement (`restart_walk_hydrates_each_project_at_most_once_despite_legacy_index_rows`,
5 projects, 1,500 repeated legacy rows, hot caches disabled): a walk that yields
after each hydration went from 1,204 hydrations, 1,204 pages, 301 returns of the one
active project and 23,268 VFS reads to 4 hydrations, 5 pages, 1 return and 41 reads;
without yields, 8 hydrations and 86 reads became 4 and 29. This is a deterministic
work count, not a production timing.

## Operations and verification

Operational tooling, backup/recovery, maintenance, projection checkpoints and
verification requirements are defined in [Storage operations](STORAGE_OPERATIONS.md).


Embedded FFI parser admission uses an independent budget derived from the same
launch memory-headroom observation; socket-frame ceilings retain their transport
scope. The canonical policy is `resourceProbe.embeddedRequestMemory` in
`contracts/storage_v2.json`. Its reservation lifecycle, measured residency and
rejected alternatives are recorded in [worker delivery](TOFUDB_WORKER_DELIVERY.md#independent-embedded-parser-admission-budget).

SQL RPC delivery — Problem: a process semaphore waited 100 ms and refused
connections above a configured count, even with free host resources. Decision:
each accepted socket starts an owned handler immediately; the legacy capacity
knob sizes only the kernel-clamped backlog hint. Active/waiting capacity is zero
(unlimited), with exact active/peak metrics. Real worker-creation failure proves
no dispatch and returns classified retryable unavailability; a worker already
published keeps cleanup ownership even if its start call raises afterwards.
Heap trim runs outside the acceptance/accounting lock and rechecks idle state.
Linux backlog sizing observes live `somaxconn` at construction (this host: 4,096
versus Python's compile-time 128); unavailable observations use the portable
platform fallback. The accept loop never waits for a count permit.
Authentication, preview-write denial, receipts, deadlines, half-close/EOF waits,
frame spilling and selected backend remain. Alternatives: larger caps retain
refusal; inline dispatch strands the accept loop; premature socket close risks
truncating a durable acknowledgement.
Measurement: 32 real authenticated RPCs at legacy hint 1 entered together
and completed in 60.00 ms with zero admission wait/refusal, returning handler
accounting to zero. Socket/worker cleanup, startup failure before/after
publication and a blocked heap trim have dedicated lifecycle checks. This is
acceptance/lifecycle evidence, not database throughput certification.

Command receipt demand admission: **Problem:** shared 4 MiB stored/decoded
receipt quotas refused otherwise supported domain commands and rolled back their
mutations. **Decision:** complete responses reuse existing exact command identity,
compression and native authenticated overflow blobs without private byte quotas.
The retained compressed codec has a u32 decoded length; responses outside that
representation use its existing plain encoding. Decoders grow from actual source
bytes and retain exact length, codec, compressed-stream completion and request
conflict checks. **Alternatives considered:** larger quotas postpone refusal;
truncated receipts break exactly-once replay; domain exceptions create different
receipt authorities. Tests exercise complete large compressible/incompressible
receipts, actual commits/replays, changed-request conflicts, corrupt envelopes,
offline restore and domain/outbox rollback faults. No worker or queue is added;
receipt growth follows retained command results and existing lifecycle ownership.

### Rust client connections to an existing SQL Sidecar

The Rust client verifies its derived wire names, response bounds, operation
kinds and receipt requirements against the native authority's generated Rust
metadata. The declared daemon transport operation enum owns the client's
checkpoint allowlist. Request policy tests cover owner omission and bounded
maintenance progress without separately generated client fixtures.

An owner-bound connection document may select `backend: sqlite` or
`backend: postgres` with `protocol: storage.v1`. The Rust client verifies
the authenticated Sidecar's backend and shares the existing request deadlines,
typed storage errors, redaction, and command retry policy. The connection
document must name the application owner. Legacy SQL command receipts share a
store-wide namespace, so the client derives one stable receipt identity from
the owner and caller's command ID.

The admitted operations cover storage diagnostics, credential checks, owned
conversation and Turn records, and existing project dispatch records. Before
sending a request, the client rejects owner mismatches, generic record keys
outside the verified project namespaces, tenant-bound SQL sessions, and worker
operations that cannot enforce the configured owner. The public consultation
capability requires an owner-scoped worker execution path.

After a replacement worker retires an interrupted Turn Attempt under its lease,
the SQLite transport can read the settled source plan. It binds the request to
the configured owner and the exact conversation, Turn, Attempt, and projection
revision. A checkpointed human question remains available for an explicit
owner answer, which admits its successor through the ordinary Attempt route.

The authenticated SQLite transport serves Project Coordination progress and
shared-file records by exact owner-prefixed key. Task history and report
links use one owner and project partition per listing, including both
pagination bounds. All four reads require the connection owner explicitly.

Environment SDK checkpoints use the existing `tofu.environments` operation
namespace. The SQL client accepts the exact v1 manifest and scopes get and
compare-and-set keys to the authenticated owner's tenantless digest. The
native TofuDB session also binds the configured tenant. Checkpoints whose
bytes require credential redaction are refused before storage.

A SQLite Sidecar advertising `ownerScopedManualCompaction: 1` also serves
the Rust manual compaction route. The bridge maps its recovery records to
owner-prefixed keys and allows compare-and-set writes in that namespace.
The Sidecar verifies that the wallet's account belongs to the connection
owner before accessing the manual compaction reservation, admission and
invoice. Settlement checks the amounts against the original hold and the
frozen invoice in the SQLite transaction. The existing atomic
`turn.compact` handler publishes the Turn and archive together. Older
Sidecars and PostgreSQL do not advertise this capability.

An authenticated Sidecar that publishes `ownerScopedWorkerClaims: 1` also
accepts the configured owner on worker claim, horizon, heartbeat, defer,
cancellation, and completion. Claim selection filters queued jobs and both
current and older lease epochs before ordering candidates. The Rust client
requests a persisted claim receipt so losing its reply cannot claim a second
job. Legacy Sidecar callers that omit the owner keep their existing internal
queue semantics.

A SQLite Sidecar that advertises `ownerScopedTurnEvents: 1` accepts typed
`turn.event.record` and `turn.event.record_batch` on an owner-only connection.
The active worker claim and stored Attempt or flow-root task bind every carried
event, including preceding progress events, to the same task journal. An
owner-only connection refuses tenant-labeled jobs at event publication.
The Sidecar persists one command receipt per scoped event request, including
nonterminal batches. A failed entry rolls back the batch's Turn revision and
journal changes together.

Public consultation dispatch also requires
`ownerScopedProjectConsultationDispatch: 1` in the authenticated SQLite
health response. With all three capabilities, the typed SQL client forwards
the schema's consultation marker and identifies its owner-only scope.
Without that handshake the schema's staging marker cannot enable public
dispatch. The public path through the resident model run and usage
settlement is covered in the project coordination integration test.
