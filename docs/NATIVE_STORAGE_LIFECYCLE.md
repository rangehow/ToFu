# Native storage across application restarts

## Problem and decision

Stopping the native database with every Web worker discards its caches and
repeats authority open, WAL recovery and projection open on each application
restart. A production observation before this change spent 111.267 seconds
opening the authority and 135.326 seconds in application storage recovery.
Those are separate phases, not a controlled performance baseline for this change.

For a Linux lifecycle-managed source checkout whose configured native transport
resolves to `daemon`, `server_manager.LifecycleManager` now owns a persistent
`serverctl_pkg.native_storage_host` process. That host reuses `StorageRuntime`
and `StorageSupervisor`; it owns the native child, its close-on-exec stdin lease,
crash budget, readiness handshake and graceful shutdown. Restarting the Web
worker closes only that worker's authenticated clients. Storage caches and
background engine ownership survive. The same host now retains an explicitly
selected SQL Sidecar across Web restarts, publishing its existing authenticated
v1 handoff; native transport keeps the v2 identity contract. Explicit embedded
transport and explicitly supplied external connection files retain their owners.

This supersedes the worker-only lifetime decision in
`STORAGE_TOFUDB.md` (“Worker restarts re-open the authority in-process”).
The backend, data-layout resolver and durability selection are unchanged.
No migration, fastpath activation or weaker durability is implicit.

## Identity and readiness

The native manager includes the current restart receipt in the direct restart
response and in subsequent status probes. A spawned receipt carries the
worker PID and its process start time when available. The CLI uses that
receipt to confirm that `tofu ctl restart --wait` reached the requested
worker, that the application and storage are ready, and that any explicit
listener port and data directory match. The wait includes time queued
behind offline maintenance. A superseding restart, a different worker
incarnation, or a missing receipt leaves readiness unconfirmed and returns a
nonzero exit. Deferred and nonwaiting requests report admission.

The Rust lifecycle owner is `packages/tofu-manager/src/resident.rs`. The
candidate smoke probe and managed startup consume the same top-level
`storage.ready` JSON record and require protocol 2, backend `tofudb`, and
a nonzero TCP port. The probe runs against a private disposable authority
and reaps the candidate before removing that authority. For managed
startup, daemon exit or a failure validating or publishing readiness ends
startup and withdraws the private attachment. Only the managed start
publishes a connection document.

A process test in `packages/tofu-db/tests/online_backup_process.rs` kills
a daemon after an acknowledged write, reopens the same authority, checks
the recovered record and original command receipt, and requests a backup
from the recovered generation.

`contracts/native_storage_connection_v2.json` owns the private v2 connection
document. The host publishes it atomically with mode 0600 only after a native
health handshake. Attachment validates protocol, backend, owner/tenant, project/data root,
engine content identity and PID/start identity before authenticated health.
The active projection/fastpath descriptors accompany that same generation.
The spawned child's first authenticated health handshake shares the remaining
startup hard budget with its readiness envelope (including the selected native
fastpath startup budget). The envelope can precede native background setup and
the listener's accept loop, so the ordinary two-second liveness deadline must
not terminate a cold but still-starting authority. Exhausted startup budgets
and unhealthy/mismatched backends still fail closed; failures retain only
allowlisted probe classifications and unhealthy component names, never response
text or credentials. A larger separate health timeout or blind retry loop was
rejected because it would extend startup's existing deadline.
An application cannot rebuild an external owner's executable during attachment;
direct launches still prepare before starting their own database.

Problem: reattaching after transient health failures reverified the executable
on disk, although deployment preparation can replace it while the admitted
native process still serves. This rejected that same process and exhausted the
application's recovery budget into permanent fencing. Decision: initial native
attachment retains full source/content admission; subsequent attachments compare
the private connection document's engine digest with that original admission,
alongside scope, project/data root, PID/start identity and authenticated health.
They do not reopen the deployment artifact. Managed child launches still verify
the exact admitted bytes and pin, and a changed service engine still requires a
drained replacement. Alternatives rejected: adopting the latest disk digest
silently upgrades a live application; disabling the crash breaker hides repeated
failures; checking deployment files during reconnect confuses disk preparation
with running-process identity. The existing in-memory admission is reused;
there is no additional persistent state or retention.

Problem (2026-11-13): preparation commands (`native_engine._run`) wrote stdout
and stderr to one log, and `build_identity` parsed that merged text as the
engine's `--build-info` JSON. Any stderr line from the engine or a wrapper (a
shell's locale warning in a container without `C.UTF-8`, a library notice)
refused a good engine as having "no verifiable source identity" at admission,
certification, deployment, the store-features preflight and landing
verification. Decision: `native_engine._run_streams` captures the two streams
separately and returns `CommandOutput(stdout, stderr)`; `_run` returns its
stdout. Machine-readable results are parsed from stdout only: the build
identity, the embedded library attestation, the engine-input commit list and
the restart receipt. stderr is diagnostics: relayed live as progress (whole
lines per stream, so neither splits the other's lines), in every failure report,
and in the identity refusal when stdout is not a valid identity.
`TOFU_ENGINE_PROGRESS` and `TOFU_ENGINE_DECISION` frames remain prefix-framed
lines on the stderr progress stream; the manager reads the decision there.
`_run` keeps returning text because a serving worker imports
`application_restart` lazily from disk next to the `native_engine` it loaded at
storage admission. Alternatives rejected: forcing a locale in the probe's
environment (fixes one source only), filtering known warnings (an open-ended
list), and scanning merged text for the last JSON object (stray output can
still parse as an identity). Verify the owning crate's test suite
(identity specs) and the owning crate's test suite.

The host's own relaunches run a private copy of the admitted bytes, so a staged
deployment never refuses them; an attachment detaches at once when the
published process exits but keeps a live, starved engine through the
unresponsiveness budget; attachments are never latched by the restart breaker;
and deterministic refusals report `refused` instead of crash pressure. The
decisions and the private-copy retention are in
[STORAGE_OPERATIONS.md](STORAGE_OPERATIONS.md#admitted-engines-start-refusals-and-liveness).

The project-local service record is reconstructible control metadata. A separate
OS lease covers host creation through final native shutdown. The manager passes
that lease descriptor to the child before publishing its PID/start identity.
A missing or corrupt record cannot certify that a held service lease is free.
The record is never a substitute for the actual storage authority lease.
After joining a managed native storage process, shutdown waits for the
service lease within the same deadline before retiring its record and
connection document. The manager explicitly unlocks the final cleanup lease
after removing the old record, including when a concurrent fork still holds
a copy of that cleanup descriptor.

## Restart, upgrade and failures

| Event | Ownership and outcome |
|---|---|
| Ordinary worker restart/crash | Keep the same host and native PID; reconnect and run the existing application recovery gates. |
| Manager executable reload | Same manager PID/start identity retains the host and database. |
| Actual manager death | Host observes lost PID/start identity, joins startup/restart work and drains native storage. A successor waits for the old storage lease, then restarts the same generation for the preserved worker; when the generation changed it drains that worker as a planned restart, whose replacement starts the current host first. |
| Native crash | Existing runtime fences readiness, applies its crash budget, starts the admitted engine from its private copy (whatever a deployment did to the configured path) and publishes a new token/PID. Clients detach on the exited PID and reattach through their existing recovery owner. |
| Starved but live engine | Neither monitor gives it up while it answers at any latency, nor before `TOFU_STORAGE_LIVENESS_UNRESPONSIVE_SECONDS` without an answer, nor while the kernel holds one of its threads in a filesystem call; clients keep their attachment and resume when it answers. |
| Repeated native failures | Keep the terminal failure; automatic worker retries cannot reset the database crash budget. Explicit restart may replace the failed host. Attached clients are never latched themselves and reattach once a host publishes a healthy engine. |
| Unexpected host exit under a live manager | Latch a visible failure; do not respawn a new runtime with an empty crash budget on every reconciliation. Explicit restart may recover it. |
| Engine, scope, storage configuration or host lifecycle code changes | Prepare and validate while the old application serves; drain the worker before replacing its service. A live worker cannot adopt a different engine silently. |
| Full stop/offline maintenance | Stop worker, then host and native child. Maintenance still needs the real storage OS lease. |

For a stop or planned replacement, the manager publishes the worker's exit
intent to its state file before sending a signal. A replacement commits its
admitted settings in that same write. If the state write fails, the manager
retains the serving worker, its storage attachment and its previous launch
settings. Reconciliation also waits for the intent write before it can resume
a recorded stop. A separate writability check could succeed before the actual
intent write failed, leaving recovery without the record it uses to settle
the exit.

The manager excludes a resident authority from orphan reaping only after proving
same-host manager/host PID identities and the authority's parent relationship.
A resident authority, native or SQL, may start or recover beside a live Web
lock only when that Web process names the same project and private connection
channel owned by the verified host. Foreign Web owners and maintenance leases
remain fenced, and the storage lease itself stays exclusive.

Alternatives rejected: leaving an unowned native child breaks shutdown and
maintenance; reusing the SQL v1 wire for native storage mismatches protocols;
skipping recovery/readiness gates can report unusable data as ready; silently
adopting a new engine under a live worker breaks configuration ownership.

Problem (2026-11-06): only the native launcher passed that verifier. The manager
spawns the Web worker right after the storage host, and `tofu-server` takes
`data/.server.lock` before application assembly, so the SQL Sidecar refused its
first start ("A Web process still owns project storage") and every crash or
successor relaunch under the live worker: a fresh managed Linux install on the
then-default SQLite backend never became ready. Unmanaged workers
(`TOFU_RUN_SERVER=1`) own their Sidecar child and were unaffected. Decision: the
SQL Sidecar entry point applies the same `serves_web_owner` verification when a
resident host launched it (`TOFU_STORAGE_SERVICE_ID`/`_STATE` plus its parent
PID). Alternatives rejected: awaiting storage readiness before spawning the
worker fixes only the first start and still refuses crash and successor
relaunches; skipping the Web-lock check for resident launches admits an
authority beside a foreign Web owner; taking the Web lock only after storage
attachment reopens the duplicate-worker startup race that lock closes. Verify
`test_resident_sql_authority_starts_and_recovers_under_its_web_owner`.

Problem (2026-11-05): a signalled Supervisor's host drained on manager EOF.
Its successor found the preserved worker alive, but the storage generation had
changed since that host started (host lifecycle code and generated storage
semantics). It refused to start another generation under the worker and asked
for an explicit restart that nothing performed; the worker retried attachment
for 1 h 40 min. Decision: when the departed host is gone, the authority lease is
free, its record names this host and a manager that is provably gone, and the
live worker attaches through that host's private connection file, the successor
drains the worker with the planned-restart path
(`stop(keep_desired_running=True)`). The next reconcile's planned recovery
replaces the record with the current generation, then spawns the worker. An
unchanged generation still restarts the host for the same worker. Failed
hosts, foreign hosts, another live manager and unbound workers keep the
explicit-restart boundary; the planned exit neither consumes nor resets a crash
budget. Alternatives rejected: starting the changed host under the live worker
adopts another generation silently (the worker also refuses a different engine
digest and stays fenced); keeping a host alive across manager death for
adoption needs a new handoff channel and an adoption timeout; waiting for an
operator leaves the outage unbounded. Verify
`test_successor_manager_restores_storage_for_the_preserved_worker` (a real
manager death with both generations).

The replacement identity is `native_storage_host.prepare_plan`: the admitted
engine path and digest, the search projection directory, the storage,
data-root and placement environment (`TOFU_STORAGE_*`, `TOFUDB_*`, `TOFU_DB_*`,
the data-root keys, `TOFU_LOCAL_DIR`, `XDG_STATE_HOME`), and the bytes of every
module the host runs while launching the native daemon: its lifecycle owners and
the automatic fastpath planner (`native_fastpath_auto`, `local_placement`,
`startup_budget`, `generated_v2_semantics`) and the search projection
launch preparation (`projection_paths`), whose capacity decision chooses the
directory each daemon launch receives. Problem (2026-10-27): the
planner runs in the resident host at every daemon launch, but its modules and
placement roots were outside the identity. A restart after changing only them
kept the old host, and a later daemon relaunch could import new planner code
under the old supervisor. Decision: any module or setting the host acts on at
daemon launch belongs in the identity; the owning crate's test suite
varies each one. Alternatives rejected: hashing the whole repository replaces
the host, and pays a full authority reopen, on every application-only change;
importing the planner eagerly at host start removes skew within one host
lifetime but still leaves a stale host serving after the files change.

The manager's process lifecycle is shared through
`packages/tofu-manager/`: PID/start identity, inherited exclusive
lease, private record publication and verified shutdown have one owner.
`NativeStorageService` supplies storage preparation, connection-file identity
and authority-lease recognition. The common lifecycle's source bytes also
participate in host replacement. This preserves the existing record format,
paths, crash budget and manager-exec behavior while making the same physical
ownership rules available to the execution host. A second independent PID/stop
implementation was rejected because it could disagree about physical release.

The historical native host/module and private-record names remain compatible
while the policy follows the selected backend. SQL generation preparation hashes
its storage implementation, authority configuration and configured secret-file
contents; only digests enter the private plan. It neither selects another store
nor enables the distributed preview. SQLite and PostgreSQL process tests attach,
write, detach, kill the owned SQL child and reconnect while the same storage host
retains the authority and rotates its transport token.

Headless execution uses the same resident owner and the common application
BootRunner/shutdown. A failed boot carries the common runner's phase and error
into the existing execution-service failure record, while shutdown still joins
application cleanup. Problem: reporting only `failed` hid the cause of an
executor outage behind a live API. Decision: reuse the runner's diagnostic
snapshot; a second boot-error state or log-parsing recovery path is unnecessary.
Without a recorded phase error the original status remains the diagnostic.
Verify the owning crate's test suite.
Its generation covers Python application sources, the
planned interpreter's installed packages and launch policy; it excludes frontend
artifacts and reveals no secret values. Preparation
and application construction reject source changes. Lazy imports reuse
`PinnedImportSource`, retaining its documented limits for late package imports
and non-Python assets rather than copying a second application tree. Generation
discovery follows every importable package in those roots, including standalone
clients and worker packages; a separate package allowlist omitted valid owners.
The private execution record replaces one fixed file;
temporary preparation files are removed, and no source archive or history
journal is retained. A preparation measured 7,614 importable Python files in
7.842 seconds and a 336-byte compact plan. This is an inventory measurement,
not a throughput claim.

Problem: installed packages are executable source too, but the generation hashed
only checkout sources. Reinstalling a stale provider package (or upgrading any
dependency without a source change) therefore left the old host, with the old
modules already imported, serving across restarts. Decision: the plan also
records the runtime replica's environment fingerprint of the planned interpreter
(`describe_environment` plus `fingerprint` in `packages/tofu-manager/`),
so installs, upgrades and removals replace the host at the next restart while
bytecode writes do not; a layout that cannot be described records none.
Alternatives rejected: hashing every installed file reads the whole environment
(10 GB here) per preparation; a second distribution-metadata scan would duplicate
the replica's install detector; requiring a full stop after installs keeps the
stale host as the default outcome. Measured on this FUSE host: 0.15 s to describe
the interpreter plus 0.46 s to fingerprint it per preparation.
Verify the owning crate's test suite.

Problem: every launch composition (`managed_worker_environment`) runs
`install_process_resource_defaults`, which re-probes free memory and project-disk
free space and materializes about ten retention defaults sized from them
(`TOFU_STORAGE_TURN_PROJECTION_CACHE_MIB`, `TOFU_RAW_ARCHIVE_BUDGET_MIB`, ...).
Both generation identities hashed those values, so they changed whenever free
memory or disk moved: the manager refused to recover a crashed execution host
("execution configuration or code changed; explicit restart required") and an
API restart replaced unchanged execution and storage hosts. The restart drill hit
it on every execution-host crash on a 32 GiB VM (2026-11-13); a 50 MiB change of
free disk on the production host changes four of the values. Decision: both
identities (`execution_plan.prepare_plan`, `native_storage_host.prepare_plan`)
hash the environment through `runtime_guards.without_materialized_resource_defaults`,
which drops only the names the provenance marker
(`TOFU_RESOURCE_BUDGET_AUTOMATIC_DEFAULTS`) attributes to the probe. Explicit
settings, the marker and the policy version still count, so an operator change
or a resource-policy change still replaces the host. Alternatives rejected:
reusing one recorded observation per generation needs persisted manager state at
four composition sites and still re-probes at API restarts; quantizing the probe
only moves the boundary at which the same refusal happens. The first deploy
with this identity definition replaces storage once.
Verify the owning crate's test suite and
the owning crate's test suite.

Problem: a manager started in an older environment prepared and launched the
executor with its own interpreter, while importing the application activated
`.tofu_env.json` later. This changed executable identity inside an already
published resident process; the former file-style re-exec also lost the module
import root. Decision: execution preparation resolves the installer's executable
marker first (an absent or unusable optional marker retains the supplied
interpreter), and the resident launch uses the interpreter recorded in that
prepared plan. The module invocation and inherited manager/lease descriptors
remain unchanged. A marker edit after preparation cannot silently select another
launch interpreter. Recovery re-prepares against the current marker and retains
the existing generation fence. Refusals identify changed plan fields without
printing their values. Alternatives rejected: disabling environment activation
runs with stale dependencies; ignoring interpreter mismatches admits another
executable policy; removing the recovery fence can replay tasks under new code.
Verify the owning crate's test suite.

The personal Linux manager now composes the selected storage, a headless execution
host and an API host. An automatic native transport resolves to the shared daemon;
an explicitly embedded transport or separately assigned role retains its declared
topology. Both generations prepare before any old process drains. An unchanged
execution host survives API restart; storage replacement joins execution first,
and full stop joins execution before storage. No configured backend is substituted.

Browser and admission truth: the shared application boot projection also
consults the existing command-control owner's verified resident incarnation.
A ready API boot cannot report the whole application ready while that executor
is absent, departed, still starting, or has a mismatched control endpoint.
The full boot endpoint and health's compact boot block share this projection.
A verified live resident record in `starting` projects a running
`execution_service` phase, with no failure or restart advice; the existing
boot poll follows it to ready. An absent/departed/failed owner or mismatched
control endpoint projects a failed phase and points to `serverctl status`,
preserving the manager's recovery/restart authority. Problem: treating every
not-ready executor as failed misreported a successful restart during its
38-second recovery on 2026-11-16. Decision: the command-control owner derives
starting, ready and unavailable from one verified resident snapshot; probes
and commands share that verdict. Alternatives rejected: treating any starting
record as live hides a dead host; waiting a fixed grace interval guesses at
progress instead of checking process identity. The
existing boot gate refuses new mutating API requests before their handlers
while this dependency is unavailable. Read-only APIs, probes, lifecycle approval,
restart and shutdown remain available, and no accepted Turn is rewritten or
replayed by this gate. Readiness returns automatically when verified execution
returns. No second poller, recovery budget or persistent task state is added.
Alternatives rejected: storage readiness alone let every conversation wait
forever; blocking reads hides saved conversations during recovery; restarting
inside the request gate bypasses the lifecycle owner. Specifications:
the owning crate's test suite and
the owning crate's test suite.

Problem: a healthy API can hide a dead executor. Decision: execution host exits
consume the manager's existing windowed failure budget once per service identity.
`ExecutionService` owns both that host's reconciliation and its readiness
projection. The manager supplies its existing clock, failure-accounting and
observation ports and retains the single `executionRecovery` record. Problem:
keeping these policies in the API manager split the execution lifetime across
owners. Moving them to the existing execution service keeps dependency-order
replacement in the manager without introducing another lifecycle state machine.
Recovery replaces only that host. After application startup has entered, it
requires the same prepared source/configuration generation. API liveness remains
visible while readiness reports the execution outage. An exhausted budget or a
changed launch policy still requires the existing explicit restart.
A killed host's command line disappears before its descriptors close, so its
lease can still be held at the first retry. `ServiceOwnerDraining` keeps that same
departure pending for `NATIVE_SERVICE_STOP_SECONDS`, without another failure
charge; only a lease still held after that budget requires the explicit restart.
Alternative rejected: giving each replacement a fresh budget permits an endless
crash loop; retiring the API on execution failure needlessly interrupts clients.
The bounded recovery record replaces one current value, not a history of tasks.

Problem: exclusive-storage validation first ran during boot, after the serving
generation had drained; a concurrent source change during construction then left
an executor that had never entered startup waiting for another manual restart.
Decision: execution preparation runs the existing static storage boundary before
any service drains. Boot retains that guard against later edits. Plan comparison
distinguishes checkout source from interpreter, installed dependencies and launch
policy without exposing values. Only construction can record
`source_changed_before_boot`; the catch ends before the common application
startup can admit tasks. A departed host with that witness may refresh source
under the existing failure budget after dependency preparation confirms the
resident storage generation still matches. Physical exit and the released lease
remain mandatory; the API and storage are preserved. Unknown/incomplete plans,
policy changes, changed storage or failures after startup cannot use this path.
Alternatives rejected: ignoring generation checks can replay work with another
policy; automatically restarting the entire service interrupts unrelated tasks;
a new retry loop would duplicate the manager's existing budget. This adds one
optional failure classification to the replaced private record, no retained
history, timer, setting or task registry. Verify plan, composition and lifespan
specifications plus the real-process recovery in `test_execution_service`.

An explicit restart retires an execution host whose close failed after it
exited. Problem (2026-11-06): an approved Settings restart stopped the API,
then replaced the execution host; its drain recorded `TimeoutError` and
exited, `ResidentService.stop` raised `execution shutdown failed`, and the
manager latched `crashloop` with nothing serving until a CLI restart found the
host gone and only retired its record. Decision: the explicit replacement
(`reset_failed`, which already resets failure latches) passes
`retire_failed_close`, so physical exit plus the released lease retire the
record and the recorded failure is logged. It still refuses while the host
lives or after the record changed identity; automatic recovery and full stop
keep raising. Alternatives rejected: retrying the start stage adds a retry
budget and still needs this retirement; recording `stopped` for a failed
drain hides the failure. Verify
`test_failed_close_is_preserved_unless_an_explicit_replacement_retires_it`
(real hosts) and `test_only_an_explicit_replacement_may_retire_a_failed_executor_close`.

A joined stop also records the host's exit where a successor on another host
can read it. Before startup admits work, the execution host publishes its own
`process_owner()` identity (`processOwner`) and its family's evidence
directory (`exitEvidence`, `<data root>/process-exits`) in its record. After
`ResidentService.stop` proves physical exit, it calls
`lib.process_owner.record_exit`, which re-proves death from the kernel in that
namespace and writes one `tofu.process-exit/v1` file named by the SHA-256 of
the identity. `owner_state` consults the record only when the kernel cannot
observe the owner (another host, boot or PID namespace), so local evidence
always wins and a record never certifies another record. A failed write is
logged and never blocks the stop. Problem (owner report 2026-11-16, host move
617675780 → 617731514): the old manager stopped its execution host while an
entered Attempt (coordinator-4950501b…, attempt 5234bf17) was preparing. The
successor's recovery saw a foreign host in the entry witness, could prove
neither joined exit nor death, and refused on every claim, so the Turn stayed
`running` with no executor and the UI showed "Waiting for an execution status
update" indefinitely. Decision: the observer that already proves the exit,
the same-host manager, records that proof where the process family reads it.
Alternatives rejected: treating a storage epoch change or a foreign host as
death settles Attempts whose process may still run tools; letting Stop settle
without proof turns an owner click into effect replay risk; a liveness
heartbeat adds a timeout that cannot prove exit; writing the receipt from the
exiting process itself precedes its physical exit. Retention: about 300 bytes
per execution-host incarnation that admitted work (one per restart); it is
evidence for that incarnation's unsettled Attempts and is not pruned. A host
that vanished without a joined stop (crash, killed container) still leaves
its Attempts unknown. Verify
`test_joined_stop_records_the_exit_a_successor_host_reads_as_dead` (real
hosts), the owning crate's test suite and
`test_a_moved_host_settles_the_attempt_its_retired_host_recorded_as_exited`.

A host that hands over the data root retires itself even without that record.
Problem (owner report 2026-11-16, after the fix above went live): the stuck
Attempts belonged to an execution host that exited before the fix, so no exit
record existed; restart did not help and Stop failed the same way ("Domain
cancellation settlement is unconfirmed"), leaving the Coordinator unusable.
Decision: when a serving process acquires `data/.server.lock` while it names
another host, `lib.server_boot.lock` records `tofu.host-retired/v1` for that
host (`process-exits/hosts/<sha256(host)>.json`) before stamping its own
identity, and `owner_state` treats a retired host's processes as dead. The
successor reaches that lock only after the old manager's stop, which joins its
execution host (`_stop_resident_services`), or after the operator explicitly
started here because the old host was gone, so the old serving era has ended.
A retirement never covers the reading host, whose processes keep kernel
evidence; a later return to the retired host is harmless because recovery
then runs there with kernel evidence. Residual risk: an operator who starts a
second host while the first still runs already has split-brain storage; this
record would then also settle that host's Attempts. Alternatives rejected:
treating every foreign-host witness as dead breaks topologies with several
live execution hosts; a liveness timeout cannot prove exit. Verify
`test_acquiring_a_lock_another_host_named_records_that_hosts_retirement`,
`test_host_retirement_covers_only_other_hosts` and
`test_stop_settles_an_attempt_whose_host_handed_off_the_serving_lock`.

A serving era that ended on the same host retires the same way. **Problem:** a
container restarted under its old hostname (a pod restart) gets a new PID
namespace, so the kernel cannot see the previous execution host and a host
retirement deliberately never covers the reading host; its entered Attempts
would stay running exactly like the 2026-11-16 host move. **Decision:** the lock
stamp keeps `<pid>@<host>` as its first line (the only line `stop.sh`, the
guard, `server_manager` and storage preflight read) and adds a JSON era line
`{"boot", "pid_namespace"}`. Acquiring a same-host lock whose era differs from
the acquirer's records `tofu.era-retired/v1`
(`process-exits/eras/<sha256(era)>.json`), and `owner_state` treats that era's
processes as dead. A stamp without an era line (written before this change)
proves nothing, and the stale-lock reclaim path, which unlinks a contended
lock, retires nothing because a contended flock does not show the old era
ended. **Alternatives rejected:** treating every unobservable same-host
namespace as dead settles Attempts of a sibling container that may still run;
keying retirement by hostname alone would retire the reading host's own live
processes. Verify
`test_acquiring_a_lock_an_earlier_era_of_this_host_named_retires_that_era` and
`test_era_retirement_covers_only_that_era_never_the_readers`.

An explicit replacement retires an unconfirmed native storage close the same
way (owner request 2026-11-06, "a refused restart must never leave Tofu
down"). Problem: the 22:34 restart stopped the API, then the storage host's
drain outlived its daemon budget, the host died without a terminal record,
and `native storage shutdown failed: clean close was not confirmed` latched
`crashloop` for 69 minutes. The strict latch protected nothing: the operator's
later restart only retired the same record, and its engine open replayed the
WAL exactly as after any crash. Decision: the explicit replacement passes
`retire_failed_close` to storage too; its successor opens the authority
through the engine's crash recovery, and the authority lease (with the
storage-blocker deferral above) still fences a daemon that outlived its host.
A host still alive after `NATIVE_SERVICE_STOP_SECONDS` during an explicit
replacement is killed and retired like any unconfirmed close (one more budget
for the kill and the lease release), as a worker past its shutdown budget is.
Full stop, automatic recovery and a host failure under a live manager keep
the strict latch (`test_stop_preserves_native_shutdown_failure`).
Alternatives rejected: keeping the latch for storage (an unconfirmed close is
a crash the engine already recovers; waiting for an operator only adds the
outage); raising the drain budget (uninterruptible network-volume I/O
exceeds any finite deadline); recording `stopped` for a failed close (hides
the failure the restart outcome now reports). Verify
`test_unconfirmed_storage_close_still_ends_with_a_serving_server`,
`test_storage_host_past_its_stop_budget_is_killed_and_replaced`
(the owning crate's test suite, real hosts) and
`test_only_an_explicit_replacement_may_retire_a_failed_storage_close`. The
manager side of the contract is in
[infra runtime](modules/infra_runtime.md#assembly-and-lifecycle).
Verify `test_execution_composition` and `test_execution_application`;
the latter boots the common application against a real SQL authority while the
HTTP port is occupied, joins execution, and proves storage remains alive.

Problem: at the 2026-11-06 14:10 restart the execution host's background-service
join outlived its 10 s budget. The bare `TimeoutError` had an empty message, so
the host recorded `failed` with "TimeoutError: ". The manager then refused the
whole restart ("execution shutdown failed: TimeoutError: ", 14:11:13), and no
API host started until a manual restart at 14:52:37. Decision: the shutdown stack
names the owner still stopping in the timeout it raises
(`server_shutdown._stop_process_background_services`), so the recorded failure
says which drain was slow. Replacing a host whose close failed is the explicit
replacement's `retire_failed_close` above. Alternative rejected:
a longer drain budget still ends in the same refusal on a slower volume.
Verify the owning crate's test suite.
Restart activity protection now reads durable root jobs as well as local
carriers. Storage errors do not certify idle or consume an ordinary restart
approval; explicit force retains the existing approval boundary.

The resident protocol also passes an inherited manager-control pipe. Only the
manager owns its writer; its descriptor remains inheritable across manager exec
and is excluded from child `Popen` descriptors. The private record retains its
descriptor, device and inode so an exec'd manager can verify the same endpoint
and close only its own writer after physical host exit. Hosts verify the read
endpoint and treat EOF as withdrawal of manager ownership. This needs no new
polling schedule and works on the running kernel where `pidfd_open` returns
`ENOSYS`. It changes neither task authority nor the storage connection format.
The existing post-Popen PID publication handshake remains shared and bounded.

Draining the native daemon at host replacement or full stop gets
`restart_budget.NATIVE_DAEMON_STOP_SECONDS` (90 s); the manager's host stop
budget derives from it. Problem (2026-10-27): the host gave the daemon a fixed
25 s. On the FUSE authority a clean drain measured up to 13.4 s of maintenance
stop plus 17.6 s of closing checkpoint, so three of that day's seven stops were
SIGKILLed inside the checkpoint and the next open replayed the WAL for
51-102 s. Decision: the budget covers a measured slow drain with headroom; the
kill remains the backstop for a wedged daemon. Alternatives rejected: skipping
the closing checkpoint moves the same replay onto every open; keeping 25 s and
accepting replay costs more restart time than it saves and kills the authority
mid-checkpoint.

Problem (2026-11-12, GATE-PUBLISH-CARRY drill on a copy of the 4,096-segment
catalog): the drain's cost followed the number of staged blocks, not the
window's bytes. The adoption driver's stop waited 146 s for its in-flight
full-catalog publication (a segment rewrite of up to 256 MiB, or one loose
file and fsync per packed block), and the closing checkpoint
(`Engine::checkpoint`) then materialized every staged block of a 681 MB WAL
window under the authority mutex: at a full catalog a segment merge per chunk
or a loose file and fsync per block. It had not finished after 13 minutes.
Decision: the closing retirement runs the online rotation pipeline
synchronously (`Engine::retire_wal_window_for_stop`: a parked or prepared
rotation installs first, then the rest of the window seals, encodes into
indexed history segments and installs, and the retired WAL is reclaimed).
Staged carried payloads stay owned by indexed history exactly as after every
online rotation, so the stop writes the window's bytes once, in 4 MiB history
segments, and the next open replays nothing. The adoption driver's stop now
abandons its publication at the next block, before any CONTROL write
(`PreparedPackAdoption::cancel_on`): a `WouldBlock` with the stop raised
proves nothing landed, so the authority stays usable and the packed payloads
stay staged and WAL-carried for the closing retirement. Durability is
unchanged: both paths are the ones every online rotation and every failed
adoption already take. Alternatives rejected: a stop deadline that abandons
the checkpoint leaves the window to the next open (the drill's 681 MB window
opened in over 40 minutes); raising `NATIVE_DAEMON_STOP_SECONDS` only moves
the kill. The window size itself was a regression of the overlay drain (one
pass per WAL window, `docs/TOFUDB_WRITE_PATH_OVERLAY.md`). Verify
`daemon::tests::a_graceful_stop_retires_the_wal_window_into_indexed_history_without_materializing_staged_blocks`
and `stopping_the_adoption_driver_abandons_a_full_catalog_merge_before_publication`.

Before a planned restart the operator runs the read-only pre-stop check
`python3 scripts/` once ahead and again immediately
before restarting, and restarts only when both runs pass (exit 0; 1 fails, 2
cannot decide; `--json` for tooling, `--data-dir` for another authority).
It passes when the newest active WAL window, and its predecessor generation
while that file is still present (a sealed window the stop may still have to
install), are each within the rotation soft threshold
(`contracts/tofudb_ir_v1.json` `activeWalRotation.softThresholdBytes`). Older
generations are reported, never judged. Problem (2026-11-12): the stop's
work follows the WAL the engine still holds, not a constant. Windows of
550-681 MB took the drain past the 90 s budget into SIGKILL, and the next
open then replayed the whole window: 153 s of `engine_open` on production
after the 08:35 restart. Decision: gate the planned restart on the one
contract-defined bound of a healthy window, read from the files the engine
holds, so a lagging rotation is waited out rather than killed. Alternatives
rejected: a larger budget only moves the kill; a fixed wait before stopping
is a tuned interval with no contract behind it; decoding CONTROL in Python
would duplicate the engine's slot format. Verify
the owning crate's test suite.

Problem (2026-11-06): on a saturated FUSE authority the daemon's SIGKILL
backstop was not reaped within its confirmation window. The
`subprocess.TimeoutExpired` escaped the resident host's finalizer before it
wrote its terminal record, so the record kept the previous `ready` state, the
manager reported an unconfirmed clean close, and the explicit restart latched
as a crash loop with the application down. Decision: an unreapable SIGKILL is
a reported terminal outcome ("leaving the unreapable child to the OS"), never a
new exception; the host always publishes a terminal record, and a failed drain
is recorded as `failed`; after replacing a host the manager waits for the
authority lease with the existing orphan-reap policy and defers the spawn
through the storage blocker until it clears. Alternatives rejected: raising the
stop budget (uninterruptible network-volume I/O can exceed any finite
deadline); starting the replacement while the lease is held (the engine is
refused and the worker boot fails); treating the stale record as a permanent
latch (the physical lease is usually released moments later).

Problem (2026-11-11): the same unreapable SIGKILL inside a running host fed
its crash path. The restart loop spawned five successors in 8.5 s, each died
on "Another storage sidecar holds the project lease", the breaker counted them
as a crash storm, and storage stayed `degraded` for 92 minutes. The kernel had
freed the killed engine's memory about five minutes after the kill. Decision:
the supervisor remembers the unreaped child, and `start()` raises
`StorageStartDeferred` until `poll()` reports the reap. The runtime retries
on its ordinary restart backoff without a breaker strike, and logs the reap
before the successor spawns. Every managed start also probes the lease's OS
lock first (`server_manager.read_storage_lease_status`, outside the supervisor
lock) and defers while any other process holds it. The same chain recurred at
23:53 the same night; both engines freed the lease about 50 s after the
breaker had latched. A third occurrence, 2026-11-12 06:13 CST, came before
this change was merged: the killed engine's memory was freed 8-19 s after the
breaker latched, and storage stayed fenced for 2 h 22 min until an explicit
restart at 08:35. The unreapable line records `/proc/<pid>` state, wchan
and kernel stack (or why each was unreadable) to tell a network-filesystem
stall from memory-cgroup reclaim, plus the held thread and file named by the
liveness verdict's own reader (`_engine_kernel_wait`). The fencing exit line says the child did not
exit rather than claiming a native-signal crash for the synthetic -1.
Alternatives rejected: a fixed wait (it cannot be derived from any contract,
and uninterruptible I/O exceeds any finite one); counting the lease-held
starts (a few seconds of kernel exit become a latch that only a manual restart
clears); a blocking `wait()` in the restart worker (it would outlive the
runtime's bounded stop).

## History growth and maintenance admission

Problem: paged history manifests can retain more sources than fit in one leaf,
but compaction previously rejected retained counts above the leaf capacity.
Automatic maintenance passes the total history count minus its current source
slice, so normal history growth could terminate the engine repeatedly and
exhaust its restart budget.

Decision: both authority and engine compaction accept every positive retention
count. The physical page encoder still enforces its page size, and automatic
pruning still preserves the overlay replay suffix and bounded source slice.
No durable data is discarded to satisfy a count limit; this changes no storage
format, retention policy, or resident worker count. Alternatives rejected:
raising the leaf constant postpones failure and confuses physical layout with
logical retention; clamping the replay-protected suffix can lose recovery data;
increasing restart attempts repeats the same deterministic failure.
Regression tests exercise counts beyond one leaf and `usize::MAX` through both
entry points, zero rejection, continued writes and reopen. Existing paged-history
and compaction fault tests cover physical publication and recovery.

## Retrying after a breaker trip

Problem: a tripped restart breaker latched storage until a human restarted
the process.

- 2026-11-11: two lease-held storms latched storage for 92 minutes.
- 2026-11-12 06:13: storage stayed fenced for 2 h 22 min, although the
  killed engine's memory was freed 8-19 s after the trip.
- Every alert path ran on the fenced storage, so nobody was told.

The latch turned a transient cause into a multi-hour outage.

Decision: the trip stays loud, and recovery becomes automatic.

- `StorageRuntime` enters `degraded`. It revokes readiness, logs CRITICAL
  once plus the periodic reminder, and calls its `on_degraded` hook once.
  The native storage host's hook starts the out-of-band alert's detached
  `notify` (docs/STORAGE_OPERATIONS.md, "Out-of-band outage alert").
- The restart worker keeps the start on the same `_restart_loop` path, so
  the lease probe, the unreaped-child fence and refusal rechecks apply
  unchanged. A deferral neither re-trips nor re-alerts.
- The first post-trip attempt waits `_RESTART_MAX_DELAY_SECONDS` (60 s).
  Each later one doubles, up to one attempt per breaker window (the existing
  `TOFU_STORAGE_RESTART_CRASH_WINDOW_SECONDS`, 600 s by default). The cap
  comes from the breaker's own budget, not a new knob: post-trip spawn churn
  stays below the limit the breaker already accepts.
- A successful start clears `degraded`. The host publishes `ready` again
  and the application re-attaches as it does after any engine restart.
- Explicit `start()` stays refused while degraded, and an explicit process
  restart still retries at once.
- While degraded, the host record keeps `failed` (an explicit restart
  replaces a failed host) with `retrying: true`. The manager's verdict then
  names the automatic retry instead of "explicit restart required".

Alternatives rejected:

- Latch until a human restart: the outages above.
- Retry at the ordinary 60 s ceiling forever: ten starts per window, twice
  the breaker's own limit, so the breaker would no longer bound churn.
- A larger crash limit or window: a tuned value that still latches.
- Re-alerting on every failed post-trip attempt: one outage, one alert.

## A failed first start is a failed-start event

Problem: 2026-11-17 21:49, the first restart after a new certified engine
was deployed: the resident host's first health preflight was not ready
once, `runtime.start()` raised, and the host recorded `failed; explicit
restart required`. Nothing retried; the API stayed unready for 17 minutes
until the owner restarted again, when the same engine started at once.

Decision: the native storage host starts through
`StorageRuntime.start_supervised`. A failed first start counts one event in
the existing crash window and hands the start to the same `_restart_loop`
(backoff, refusal recheck, deferral, breaker) that a crash after readiness
uses; a deterministic refusal is published as a refusal. A runtime without
automatic restart keeps raising. Alternatives rejected: a retry loop in the
host (a second budget), a longer first health deadline alone (helps a slow
listener, not a component that is briefly unhealthy). Specification:
the owning crate's test suite.

A child that passes the pre-spawn lease probe and then loses the flock race
still counts as a crash. LIVENESS proposed a fix: the launcher reports a typed
lease-held startup error on the readiness channel, and the supervisor maps it
to `StorageStartDeferred`. It is not implemented here.

## Rolling back a generation that never served

Problem: `start_supervised` retries inside the host, but a first start that
keeps failing trips the breaker and the host still publishes `failed`. The old
worker is already gone at that point (2026-11-17 21:49-22:10: 20.8 minutes
without service until the owner restarted by hand).

Decision: the lifecycle manager restores service itself.
- When a worker becomes ready, the manager keeps a private copy of its storage
  host's engine under `data/native-storage-known-good/` (only the newest; a
  reconstructible copy) and records it as `knownGood`. A managed engine's
  deployment receipt binds the serving digest to its storage contract even if
  the checkout has since changed. The manager verifies the cached copy's
  digest and replaces a damaged copy with verified bytes from the immutable
  running generation.
- When a worker this manager spawned is live but has never been ready and its
  storage host publishes `failed`, `_recover_generation_that_never_served`
  redeploys the known-good engine through `scripts/`
  (same pins, `build.json` receipt and store-feature check) if this generation
  changed the engine and the known-good engine is bound to the current storage
  contract. It then replaces the failed host and the unready worker as an
  explicit restart would. Without a permitted rollback it still replaces them
  with the current generation. This differs from the rejected "rollback to
  the newest certified engine" (Engine certification gate below). The target
  is the engine that served this store moments before, and the deployment's
  store-feature check (`store_features.require_readable`) refuses it if the
  failed start already wrote a feature that engine cannot read.
- Each recovery counts against the manager's failure budget value
  (`max_failures`) until an explicit start or restart. When the budget runs
  out, the verdict stays `degraded` with "automatic storage recovery
  exhausted" for a human.
- The outcome is `lastRestart.recovery` (cause, action, `rolledBack`,
  `restoredAt`). server-manager.log logs "never became ready … restoring
  service automatically" and then "service restored after automatic storage
  recovery". Settings shows it as `last_restart_recovery` from `/update/check`.
- Adopted workers (which may have served before their storage failed,
  2026-11-11) keep the escalation-only path.

Before the old worker is drained, `restart()` also starts a changed engine on a
disposable authority (`NativeStorageService.probe_generation`, via
`scripts/`). A new engine that cannot start or
answer its health handshake is refused at stage `storage probe`, and the old
server keeps serving.

Alternatives rejected:
- Keeping the old worker running until the new one is ready: the storage
  authority lease admits one engine at a time.
- Rolling back the application code too: only the engine changes the storage
  generation, and the application already serves any engine bound to its
  contract.
- A separate rollback retry budget: that would be a second, tuned budget.

Specification: the owning crate's test suite (a real manager,
worker and resident host).

Verification: the owning crate's test suite, which covers
the post-trip recovery, the backoff, the crash-storm worker and the hook
failure. Also the owning crate's test suite and the
verdict cases in the owning crate's test suite.

## A shutdown closes the storage runtime

Problem: a host still in boot phase 3 (attaching to a storage owner that
never published its connection file) received the restart's SIGTERM. The
shutdown stopped the runtime and ended the in-flight attach, but the boot's
start loop asked the service for the process runtime on every attempt;
`stop_storage()` had dropped it, so the next attempt attached through a new
runtime with a full startup budget. The host finished its shutdown stack in
0.1 s and then lived on in that thread until the manager killed it at its
stop budget.

Decision: `stop_storage()` closes the runtime it discards.
`StorageRuntime.close()` and `StorageSupervisor.close()` stop and then refuse
every later start with a non-retryable `StorageError`. The supervisor checks
under the lock that re-arms its stop flags, so a start already on its way in
cannot undo the close, and an attach cut short by the close reports that
refusal. The boot loop (`_start_storage_authority_sql`) starts one pinned
runtime on every attempt, so the refusal ends it. `stop()` still lets a
later `start()` re-arm, which crash restarts and tests that stop and restart
storage in one process rely on. Alternatives rejected: a process-wide
"storage closed" latch (breaks in-process stop/start), checking the shutdown
event in the boot loop alone (a start can still pass the check and attach
after the stop), and a shorter attach budget or extra timeout (a tuning knob
that leaves the race).

Specification: the owning crate's test suite (a
real execution host stopped during its storage boot drains within the
manager's budget without a kill) and the owning crate's test suite.
The drain of a host that is serving work is covered by
the owning crate's test suite (graceful restart mid-tool, and a
background command handed to the next generation).

## Verification and measurement

Parallel embedded, C ABI and daemon fixtures put the authority in a child of
their own temporary directory. The default automatic backup store is a sibling
of that authority, so fixtures keep the real backup driver enabled while
keeping its files inside the fixture's lifetime. The embedded regression
requests backups from two independent authorities and verifies the published
manifests in both fixture directories.

the owning crate's test suite exercises real native clients and
manager transitions on disposable data. It verifies exact conversation recovery,
three detach/attach cycles with unchanged PID, native SIGKILL/token rotation,
manager exec retention, manager-only SIGKILL cleanup, warm worker restarts,
configuration replacement and full-stop lease release. Use a source-certified
`TOFU_TEST_TOFUDB_BIN`; tests never build an engine or open production storage.
the owning crate's test suite covers rejected identities,
failed-handshake client cleanup, reconnection after deployment artifact changes,
and cancellation winning a late handshake. The resident-service tests also
replace the executable by rename on disposable storage, then verify runtime
recovery, unchanged native PID and preserved conversation data, and that an
engine SIGKILL after such a deployment relaunches the admitted bytes and the
application reattaches to them.

One local disposable run measured native attachment at 0.656, 0.584 and 0.535
seconds, and complete minimal-worker restarts at 3.32 and 4.59 seconds. These
are component/minimal-application measurements, not production outage claims.
The full application retains task recovery, import, worker and readiness gates;
its separately measured timing must not be inferred from attachment latency.
After removing the synchronous optional login probe, two complete application
restarts measured 6.549 and 7.073 seconds from process spawn to ready, and
14.410 and 15.990 seconds from request to ready (including preparation while
the previous application still serves). A separate observation during concurrent
native tests measured an 11.870-second readiness outage and 28.884 seconds from
request to ready. These observations establish no production SLO or zero-downtime
claim; load and shutdown work affect the full chain.
The first activation, real manager death and engine upgrades still open storage.

Persistence and retention are specified in `STORAGE_OPERATIONS.md`.

## Application restarts never depend on the storage engine build

Problem (2026-11-11): every restart prepared the storage engine (Cargo build,
pin and source admission) in the same preflight as the frontend, and a failure
refused the whole restart. A broken or slow engine build therefore blocked
replacing application code, the very change needed to fix the fault, although
the resident host was still serving an admitted engine.

Decision: the manager prepares the storage engine and the frontend in separate
children (`tofu ctl prepare-frontend --parts storage-engine|frontend`).
When `TOFU_STORAGE_CONNECTION_FILE` selects an existing authority, the manager
prepares only the frontend. It leaves the connection document and the external
authority under their owner's lifecycle.
When engine preparation fails and this manager owns a ready storage host
whose engine shares this source's storage contract (`native_engine.retention_refusal`,
see "Engine certification gate"), `LifecycleManager.restart` retains that host
(`NativeStorageService.retained_plan`) and replaces only the API and execution
processes. A refused uncertified engine, a failed operator override or an
engine bound to another (or no recorded) contract refuses before shutdown
instead: retention would run this source against an engine it may not share a
contract with. There is deliberately no
restart option for this (owner decision 2026-11-11: one restart, no modes);
the restart decides from the preparation result alone. Retention is recorded in the manager state (`storageRetention`,
also in `status`) and survives automatic relaunches until a restart prepares an
engine successfully, the host stops, it is no longer ready, or its engine no
longer shares the source's storage contract; then the next launch prepares the
current storage generation as before. Application processes
receive `TOFU_STORAGE_RETAINED_ENGINE_SHA256`, the retained host's admitted
digest; their attachment admits that digest instead of the checkout artifact,
and the published connection must still carry exactly it, with every other
identity check unchanged. In-app restarts no longer prepare the engine in the
API process; only the in-place re-exec fallback (no manager) still does,
because it reopens storage itself. Without a ready host an engine failure still
refuses before shutdown.

Alternatives rejected: skipping preparation silently on every restart would
leave engine changes unadmitted with no record; letting the worker adopt any
published digest drops the drained-replacement fence for engine upgrades;
moving engine builds into the background resolves nothing when the build is
broken. Verify the owning crate's test suite (retention specs)
and the owning crate's test suite (retained attachment).

## Engine certification gate

**Current state (2026-12-06).** The Python certification writer
(`scripts/`, `packages/tofu-manager/` and the test suite gate lanes) was removed
with the Python tree. Rust still reads and byte-verifies existing records, and
nothing writes a new one: a rebuild is never certified. Before a managed start
or planned restart, `tofu ctl prepare-frontend --parts storage-engine` checks
the installed engine's reported source and configured hash pin. It can deploy an
existing passing record for the exact source and storage contract (the embedded
transport requires a certified library), or keep an installed engine whose
receipt or certification binds its bytes to the current contract.

With `TOFUDB_ENGINE_CERTIFICATION` off or an explicit operator override,
preparation can compile a candidate locally using locked offline Cargo in a
separate target directory. It re-checks source, contract and configuration
stability, verifies the candidate identity and embedded library, probes startup
on a disposable authority, re-checks the candidate hash, and publishes through
the same engine deployment path used by rollback. The deployment is audited as
`storage_engine.uncertified_deployed` and reports one `TOFU_ENGINE_DECISION`
line. The publisher verifies the staged bytes against the approved digest
before replacing the deployed executable, its pins and the build receipt.
Configured external engines remain under their owner's publication path.
The store-feature gate checks the data directory selected for the launch.
It also checks packaged engines when checkout sources are absent. The resident
rechecks the planned store immediately before launching, to catch features
written after preparation. Automatic TofuDB rollback uses the failed resident's
recorded root or derives it from the authority directory in older plans.
When preparation uses a separate committed source snapshot, preflight uses
that snapshot's storage contract. An older engine can be kept
only if its digest is bound to that contract by its deployment receipt or a
passing certification record. The same proof is required to retain a serving
engine when preparation fails. Automatic relaunch checks retention against the
selected runtime snapshot and reruns storage preflight if that proof no longer
matches.

Cargo can replace `target/release/tofu-db` while the manager drains a worker.
The manager checks the storage plan against the SHA-256 reported by preflight
and copies managed target binaries into
`target/tofu-managed-server/storage-generations/<sha256>/`. The disposable
probe, launch and replacement retries use that same verified copy. A mismatch
before shutdown refuses the restart while the old worker serves. Missing
digests and unrecognized preflight decisions cannot authorize a launch.
For older CLI decisions of `current` or `kept`, the preflight accepts only
the digest measured before invoking the CLI. Checking only
the running image would let changed bytes open the authority first, so the
manager also verifies the copy before launch. The plan keeps the deployment
path for receipt checks and rollback. Known-good retention copies the serving
image, and a successful restart retires unused storage slots independently
of runtime prewarm.

The manager no longer starts a background certifier, because its child
entrypoint no longer exists. Reintroducing a background gate requires porting the
gate checks to Rust first; spawning a missing Python module only produced a
false "started" receipt. Problem: a deleted writer left an automatic hook that
could never succeed. Decision: remove the hook and keep source-bound preparation
as the one admission path. Alternative rejected: keeping the spawn and letting
it fail silently, which hid the capability gap.

### Historical certification workflow

**Owner decision 2026-11-30.** The gate is disabled by configuration:
`TOFUDB_ENGINE_CERTIFICATION=off` in `.env`. A changed `packages/tofu-db` source
(includes uncommitted working-tree edits) is still compiled from that exact
source, identity-verified, smoke-probed on a disposable authority and deployed
with an audited `owner-policy` environment override; an unchanged source keeps
the existing engine. The Python certification writer was later removed with the
Python tree; restart preparation compiles, identity-checks and smoke-probes a
changed engine natively, so certification is no longer a prerequisite for a
planned restart. The owner rejected keeping an older certified binary when the
engine source changed.

Problem (2026-11-12): restart preparation treated "compiles from the checkout and
passes three disposable probes" as deployable, and every path that spawned a
worker ran it, including crash recovery. Engine-input commits land several times
a night from different sessions; each silently became the engine of the next
restart. The 00:28 restart compiled HEAD a017af788b and deployed it into
`target/certified/` although the manual gate (build, certify with and without
online background work, cargo specs, the native the test suite subset, load and the
rollback drill) had certified other sources; its `build.json` even carried an
earlier deployment's evidence.

Decision: restarts deploy only certified engines.

The personal default (docs/STORAGE.md, "Default selection and upgrades") enters
this same gate: a fresh or existing native installation either certifies HEAD's
engine before start or is refused with the same actionable message. An
uncertified engine is never deployed merely because it is the default selection.

The gate resolves Cargo and Rustup roots through the shared native-engine
resolver against the invoking checkout's `.env` before spawning any check.
Its detached checkout has no `.env`; build and Cargo checks inherit the resolved
toolchain environment. Copying the whole project configuration into the test
checkout was rejected because unrelated runtime configuration and credentials
must not become certification inputs.

- **Record (historical).** The retired Python gate
  (`scripts/`, owner `scripts/`)
  was the only writer. For one commit, in a private detached checkout, it ran
  every check in `serverctl_pkg.engine_certification.REQUIRED_CHECKS` and, only
  when all passed, published `target/engine-certifications/
  <source_sha256>/<storage_contract_sha256>/` (`tofu-db`, its library, the
  isolated `build.json` and `certification.json` with every check's command,
  exit, duration, log digest and summary, the previous engines drilled, the
  fixture and the operator) by one atomic rename. A record is never replaced.
  Every run, passing or not, keeps its logs and `result.json` in
  `engine-certifications/runs/<run>/`. Rust still reads and byte-verifies
  existing records (`tofu-manager/src/certification.rs`); nothing writes a new
  record in this tree.
- **Storage contract identity.** `native_engine.storage_contract_sha256` hashes
  `contracts/storage_v2.json`, `contracts/native_storage_connection_v2.json`,
  the operation IR `contracts/tofudb_ir_v1.json` (an engine kept across an IR
  change would silently ignore new payload fields), every `contracts/*` entry
  of the engine's Cargo `external-inputs`, and every engine source generated
  from a contract the engine shares with the application
  (`packages/tofu-db/src/**/generated_*.rs` and `*.generated.rs`).
  Records are keyed by engine source *and* contract because the contract covers
  files the engine fingerprint does not.
  Problem (2026-11-14): contracts that only generators read (Transaction IR,
  search, sync vocabulary, worker control, ...) were outside the identity, so
  a tree whose IR changed still matched its predecessor's engine, and the keep
  rule would pair them. Decision: a generated engine source is exactly what
  the engine compiles from its contract, so it enters the identity; a
  prose-only contract edit compiles nothing new and keeps it. Alternative
  rejected: declaring each generator contract as an `external-inputs` entry,
  which also feeds the engine fingerprint, so every prose edit of
  `conversation_sync_v3.yaml` (nine commits in one week) would need a newly
  certified engine. The first deployment after the change records the new
  identity; until then a retained storage host bound to the old one is refused
  retention, like any contract change. Deployments record the contract of the
  tree they prepared in `build.json`; manual `deploy_tofudb_engine` runs
  record none, and new bytes never inherit the previous deployment's evidence,
  certification note or contract.
- **One decision for every door** (`native_engine._prepare_generation`, shared by
  `serverctl restart/start`, the manager's explicit start, in-place re-exec,
  direct launch, GUI update and `install.sh`): the deployed engine is HEAD's
  -> no change (reported as certified or not); HEAD's source has a passing record
  for HEAD's contract -> exactly those bytes deploy, with the record as evidence;
  otherwise nothing is built, downloaded or swapped. The deployed engine is kept
  when its deployment receipt or a record binds it to HEAD's contract, and
  preparation prints `engine at HEAD is uncertified: <fingerprint>, <commits>;
  kept <fingerprint>`; anything else raises `UncertifiedEngineRefusedError` with
  the exact next commands. Unknown contract identity is incompatibility (owner
  decision 2026-11-12: no Git-derived guess). Each decision is also one
  `TOFU_ENGINE_DECISION {json}` line, which the manager returns as
  `engineDecision` and `serverctl restart` prints. A source restart passes the
  manager's committed runtime snapshot (`TOFU_ENGINE_SOURCE_ROOT`) as the
  identity root, so a dirty working tree cannot pair an engine built from
  uncommitted bytes with a server built from HEAD. The candidate build also
  runs in that snapshot.
- **Admission** (`native_engine.verify_admissible`) applies the same keep rule,
  so the kept engine starts; exact identity remains required for isolated
  certification (`--prepare-only`).
- **Operator override.** `tofu ctl restart --deploy-uncertified-engine REASON`
  is accepted only from an interactive terminal, never from the environment, a
  dotenv file or an approval token. serverctl audits the decision
  (`storage_engine.uncertified_override`) and passes it as an argument through
  the manager into one preparation; it is never stored for respawns. Only this
  path reuses a matching local build, downloads a release or compiles. The
  deployment is audited again (`storage_engine.uncertified_deployed`) and
  `build.json` says `UNCERTIFIED operator override <id> by <operator>: <reason>`.
  A failed override refuses the restart. `install.sh` passes the decision only
  for a first deployment, when nothing is deployed yet.
- **Automatic certification before a normal start** (requested 2026-11-16 by the project coordinator for the owner:
  an IR-only contract change must not leave `serverctl start`/`restart` or
  `migrate_host --start` refusing). Before serverctl asks the manager for
  anything, `native_engine.certify_head_before_start` checked the same decision;
  when preparation would refuse, it ran `scripts/` for HEAD's
  commit itself (retired with the Python tree; now preparation refuses or the
  audited override deploys once; outside the 1,200 s preparation budget: the gate took 1-2 h;
  measured 2026-11-16 on this host: build 166 s, both isolated certifications
  7 s and 6 s, the recorded f3102951 run's cargo/load/ff-native/rollback
  checks 623-4,011 s each), then the ordinary preparation deploys the new
  record. Fixture: this checkout's own store when no engine holds its `LOCK`
  (a stopped server), else the newest record's fixture whose `CONTROL` still
  matches. Problem: a recorded fixture can be on a different filesystem from
  the checkout, while snapshots require hard links. Decision: use
  target/engine-certify-work on the same device, otherwise
  create a private work root beside the fixture (outside the authority).
  The gate retains failed work for diagnosis; empty private wrappers are
  removed. Compiler caches (release builds and Cargo tests) use the existing
  repository-private local lane root's `engine-certify/cache`, independently
  of the fixture work root. Thus successive temporary work roots reuse Cargo's
  validated incremental inputs rather than leaving a cold cache per restart;
  without local placement the cache stays under the explicit work root.
  This reuses the manual gate's existing cache location and adds no retention
  tree or result cache: every required check still runs. Fixture snapshots
  stay on the fixture filesystem. Shared release builds lock snapshot synchronization
  through compilation and copy the binary/library into each run before releasing
  the lock, so a subsequent build cannot replace an in-flight candidate.
  Keeping compiler caches inside each random
  work root was rejected because it defeats cross-run reuse. Alternatives rejected: copying a large fixture or bypassing the
  certification gate to permit restart.
  Uncommitted engine inputs or contracts, no settled fixture, inability to
  create a work root on its filesystem, or a failing gate refuse with one actionable line before
  the manager is asked to stop anything. The operator override skips it; the
  in-app restart and the manager's own spawns do not run it.
- **Certifying ahead of the restart** (2026-11-17: after an engine-input
  landing, every restart blocked 21-59 min on that gate).
  - The lifecycle manager watches the checkout's HEAD reflog (one `stat` per
    monitor tick). When HEAD moves, it calls
    `serverctl_pkg.engine_precertify.start_background`.
  - That checks cheaply whether HEAD's engine lacks a record (TofuDB, managed
    engine, not deployed, no passing record, inputs committed).
    `pending_certification` caches HEAD's engine fingerprint per engine-input
    tree id in `engine-certifications/precertify-identity.json`.
  - This includes an engine change that keeps the storage contract. A start
    keeps the deployed engine for it without any gate, so only this background
    run can produce the record that lets the next start deploy HEAD's engine.
    Problem (2026-11-17, dc9f47374c's engine-only fix): mirroring the restart
    path's "kept" skip meant such a fix was never certified, never deployed,
    and `background.json` never reported the HEAD the landing policy below
    waits for. Decision: the child calls `certify_head_before_start` with
    `certify_kept_engine=True`; the restart path still keeps without a gate.
    Alternative rejected: running the gate on the restart path for kept
    engines, which brings back the blocked restarts.
  - If the gate is needed, it launches the same
    `certify_head_before_start` in a detached child. The child logs to
    `logs/engine-precertify.log` and reports to
    `engine-certifications/background.json` (commit, start, end, ok, message).
  - One gate runs per checkout (`engine-certifications/.gate.lock`). A
    restart that arrives mid-run prints which run it waits for, and then uses
    that run's record instead of starting a second gate.
  - A run certifies the HEAD it started at. If HEAD moves during the run, the
    next trigger after it ends certifies the new HEAD; there is no queue and
    no tuning knob.
  - The gate, its checks, fixture choice and records are unchanged.
  - Measured with a fake 3-s gate (`test_restart_path_cost_with_and_without_a_background_record`):
    the restart-path call takes about the gate's duration without a
    background record and well under a second with one.

  Alternatives rejected:
  - Certifying in CI: no CI host has a settled production-shaped fixture.
  - Certifying only in `git_land`: most landings are integration
    deliveries that bypass it.
  - Keeping certification lazy: 20-60 min blocked restarts.

  Policy for engine-input landings (`packages/tofu-db`, the storage
  contracts):
  - Land them together, not one by one.
  - Let the background gate for the last one finish before landing the next.
  - Restart only after `background.json` reports `ok: true` for the current
    HEAD.
  - A landing during a run is certified by the next run, so batching saves
    whole gate runs.
- **Automatic spawns** (crash, planned and lease recovery) prepare only the
  frontend; the new storage host's admission keeps or refuses the deployed
  engine. Starting the manager is not an engine decision either.

The gate (GATE-PUBLISH-CARRY's, confirmed 2026-11-12) passes only when: the
build reports the checkout's source; both isolated certifications pass; both
cargo runs pass (a completed Rust failure summary may be resolved by one exact,
serial rerun of each named failed test; every rerun must report exactly one
passed test and zero failures, with its command, exit and log digest retained
beside the original failure; compiler errors, aborted/incomplete runs and
unaccounted failures remain failures); the native the test suite subset passes, where only files with failures
or errors are rerun once serially and both results are kept. A partial rerun may
resolve the first failure only when its JUnit report accounts for every failure
and error and maps each unambiguously to a lexical file in the original selection;
malformed, missing, out-of-scope, ambiguous or incomplete reports, symlinked
test identities and interrupted the test suite sessions retain the first failure. This avoids mistaking one recovered testcase for a recovered
collection or module error; blindly retrying only the mapped files was rejected.
The serial JUnit must also account for its cases and show every original failed
testcase actually passed, not disappeared or skipped; a collection error needs
at least one non-skipped passing testcase from that file. Both reports' exact
JUnit case identities are retained in the check summary and
`ff-native-serial-cases.json`; JUnit alone cannot prove that a dynamic
parametrization still names the same object, so that remains recorded evidence,
not an inferred pass. A complete serial pass is a load/timing flake; a failed or
unproven serial rerun retains the failure.
The load run ends in a
clean stop (no `child_exit state=timeout`, the engine's
`step=authority_checkpoint state=done`, every WAL 0 bytes); and in the rollback
drill every probe killed where intended (crash: three commits and the
packed-filter build unfinished; kill during shutdown: 30 commits and
`step=authority_checkpoint state=start`), every leg of every source served by
the candidate and each previous engine (the deployed one, the last certified
one, any `--previous-engine`) exits 0 with no refused read, saves its write, sees
every acknowledged row and verifies offline with `verdict=ok` and
`missing_blocks=0`, and all legs share one conversation digest. The load harness
stops storage with the production host's `NATIVE_DAEMON_STOP_SECONDS`;
`load_run` gives older harnesses the same budget.

Problem (2026-11-16): the crash probe slept a fixed 5 s after the first
catalog location table and assumed the packed-filter build was still running.
On a compact production store (386 segments, restored from the closed backup)
the build takes about 0.4 s, so every engine, the certified f3102951
included, failed the drill, and a start's automatic gate against the stopped
production store would have refused. Decision: the probe launches the
candidate with the engine's fault-injection point
`TOFU_DB_FAILPOINT=packed_filter_build_pause`
(`BlockStore::build_packed_filter_pausing`): after its first index read the
online GC driver's build logs `packed_filter step=paused` with the authority's
root and holds the build open, installing nothing, until a stop. The probe
makes its two build commits after that marker and SIGKILLs, so the kill lands
inside the build on any catalog size; an engine without the failpoint builds
through, makes no build commits and fails the unchanged verdict. No other
launch sets the variable. Alternatives rejected: a longer or adaptive sleep (a
timing knob that still races a fast build); killing on a build-start marker
without a pause (two strict commits can outlast a 0.4 s build); a large-catalog
fixture only (the start-path gate uses whatever store the host has). Verify
`the_build_pause_failpoint_holds_every_catalog_size_inside_the_build`
(386 and 4,096 segments) and, opt-in against a real engine and drill source,
the owning crate's test suite.

Operating it was `.venv/bin/cargo run --locked --offline -p tofu-xtask -- --fixture <authority>
[--commit REV] [--work-root DIR]` before the Python tree was retired; the command
no longer exists. The native path is `tofu ctl restart`, whose preparation
compiles, identity-checks and smoke-probes a changed engine, or the audited
`tofu ctl restart --deploy-uncertified-engine "<reason>"`. The fixture was
required (no hidden default):
a settled TofuDB authority directory (`CONTROL`, `payload-segments/`,
`blocks/`), for example a stopped copy of a production-shaped store such as the
4,096-segment bench ENGINE-CATALOG-HOLD produced. It is only read: snapshots
hard-link its immutable segment and block files and copy what the engine
rewrites, so the work root must be on the fixture's filesystem; the command
refuses otherwise rather than copying it. A run takes about as long as the
manual gate (offline verifies dominate). With a legacy deployment (no recorded
contract) a restart at an uncertified HEAD is refused until HEAD is certified,
the deployed engine's own commit is certified (`--commit`), or the operator
overrides once.

Alternatives rejected: running the gate inside restart preparation (1-2 h against
a 1,200 s budget; the CLI runs it before preparation instead); certifying with
only build+certify (a record must carry every required check); records in Git or backfilled from a worker's `/tmp`; automatic
rollback to the newest certified engine (downgrades cross on-disk format
boundaries); `storage_v2.json` alone as the contract (the compiled operation
catalog changes independently); a runtime-handshake digest (itself an engine
change); the override as an environment or dotenv setting (a delegable knob);
retention on an incompatible contract; making `deploy_tofudb_engine` refuse
uncertified bytes (it is also the pin-repair tool). Verify
the owning crate's test suite, the retention specs in
the owning crate's test suite and
the owning crate's test suite (the override's build pipeline).
