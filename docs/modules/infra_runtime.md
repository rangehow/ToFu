# Infrastructure and process runtime

> **Cutover note (2026-12-07):** this map now names the Rust owners. The Python
> app factory, Hypercorn lifespan and `serverctl_pkg` supervisor were deleted on
> 2026-12-04; their rationale remains in Git and in
> [`../RUST_REWRITE_EVIDENCE.md`](../RUST_REWRITE_EVIDENCE.md).

This domain owns process assembly, lifecycle, restart, readiness, writable path
selection and the operator surface. It does not own domain policy; each
process composes the domain crates documented in
[`../PACKAGE_MAP.md`](../PACKAGE_MAP.md).

## Current owners

| Concern | Owner |
|---|---|
| Lifecycle manager, supervisor HTTP, restart commit point | `packages/tofu-manager/src/manager/`, `restart_preparation.rs`, `resident.rs` |
| One committed runtime generation for API, engine and SQL authority | `packages/tofu-manager/src/runtime_binaries.rs` |
| Operator CLI, `tofu ctl`, `doctor`, `healthcheck`, bootstrap | `packages/tofu-cli/src/` |
| Server composition and boot report | `packages/tofu-server/src/composition.rs`, `server.rs`, `lifecycle.rs` |
| HTTP, auth, static, SSE and native routes | `packages/tofu-front-rs/host/` |
| Task execution host | `packages/tofu-server/src/execution_host/` |
| Native storage daemon supervision | `packages/tofu-manager/src/native_engine.rs`, `resident.rs`; `packages/tofu-db/` |
| SQL sidecar supervision | `packages/tofu-sql-authority/` |
| Runtime data/log path resolution | `packages/tofu-manager/src/datapaths.rs`, `envpolicy.rs` |
| Rootless VM, desktop and distribution operations | `packages/tofu-runtime-ops/` |
| Packaging, contract codegen and workspace checks | `packages/tofu-xtask/` |
| Process identity proof | `packages/tofu-process-identity/` |

The launch scripts are `supervisor.sh`, `scripts/release_server.sh`,
`scripts/deploy_receipt.sh`, `scripts/supervisor_restart.sh`,
`scripts/smoke_server.sh`, `install.sh`,
`Dockerfile` and `docker-compose.yml`. They are thin launchers over the Rust
binaries; they do not implement lifecycle policy.

## Assembly and lifecycle

`tofu-manager` is the sole lifecycle authority. It owns:

- `data/server-manager-state.json` and `logs/server-manager.log`;
- the manager HTTP protocol and `tofu ctl` operations;
- the restart commit point, failure budget and recovery slot;
- resident storage/execution child ownership and leases;
- source/build fingerprints and the native certification gate.

`tofu-server` composes one process from the native front host, one storage.v2
client, the in-process push hub, the resident execution host and explicit
manager/engine/execution ports. Its lifecycle is monotonic
`starting → ready → draining → stopped`. A named `TOFU_FRONT_UPSTREAM` is a
typed configuration error; unclaimed paths return a local `404`, never a proxy
to a Python process. A TLS request is refused rather than silently served as
plaintext.

The manager starts storage and the resident worker before HTTP readiness. An
in-process `tofu manager` run and an external supervisor use the same library
entrypoints; `TOFU_MANAGER_BINARY` is the explicit binary override and
`TOFU_ALLOW_DEV_RELOAD=1` is the only way a dev host may re-exec a
`target/debug` manager image on `/reload` (see "The serving image names
itself"). The server writes `<data root>/.server.lock`; a second live holder is
refused unless `TOFU_SKIP_LOCK=1`.

During cold startup, a listener may appear between the manager's empty
listener-PID scan and its TCP probe. A successful connection triggers a fresh
PID scan in that case. A listener with verified identity for the launched
worker lets startup continue until the instance lock and readiness checks
pass. A foreign listener or one whose owner remains unknown reports a
conflict.

A repeated start before the launched worker publishes its instance lock
reuses the recorded port and data directory. The worker's launch arguments
and environment stay in effect while startup finishes.

When starting with a different data directory, the manager checks both the
current and requested instance locks before saving launch settings or preparing
storage. A running worker in the requested directory or a lock belonging to
another host causes a conflict response.

A new cold start validates the final native listener, TLS settings, and server
arguments before saving launch settings or waiting on the storage lease. The
same checked command reaches the worker spawn. Recovery and prepared
replacements validate stored options before preparing artifacts or resident
services.

For a managed local TofuDB launch, cold startup checks that the selected
authority directory contains a nonempty regular `CONTROL` file before runtime
or artifact preparation. The resident plan checks the same directory again
when it prepares the launch. TofuDB verifies the control contents and
performs recovery when it opens the authority.

`tofu ctl start -- --listen IP:PORT` forwards the native listener to the
manager. CLI preflight uses the manager's command validation and the same
port precedence when reporting a listener change requested on an already
running worker. The legacy `--workers=1` option maps to the single native
serving process.

## Readiness liveness contract

`/api/health` is a pure liveness/identity endpoint. `/api/ready` (and
`/health/ready`, `/health/startup`) returns `200` only when the application
shell is renderable and Settings-critical native routes are wired by this
binary:

- `index.html` carries exactly one asset marker;
- the Vite manifest resolves the main entry and its JavaScript file exists;
- `GET`/`POST /api/v4/server-config` and `GET /api/v4/model-routing` are owned
  by native modules;
- `/api/v4/auth/mode` is a published operation.

Otherwise readiness returns `503` with a `checks` object naming the failed
surface. The manager repeats the check over HTTP after readiness and reports a
live worker as unready if the shell or a required route regresses. A health
probe deadline, a timeout run and per-probe latency are recorded by
`tofu-cli healthcheck` and the manager; they do not become product admission
limits.

### Quiescence answers with a count it measured, or says it cannot

`GET /health/quiescence` used to serialize a constant
`{"quiet":true,"quiescent":true,"in_flight":0}`. The front host does not own
attempts, so that was a claim it could not make: the manager's deferred-restart
gate releases its hold on it, and the Android local-kernel lifecycle stops the
kernel when it reads idle, so both could act on an idle answer while the engine
ran live attempts. A route that reports what it cannot see is a lie the whole
system inherits.

`packages/tofu-front-rs/host/src/routes/quiescence.rs` carries the manager's own rule (`FrontDoorProof` in
`packages/tofu-manager/src/http/`): a reader may only release on a count it
measured. The route asks the engine's live-attempt source attached to the
front door (`NativeRoutes::with_live_attempts`, composed by
`packages/tofu-server/src/composition.rs` from `live_attempts`):

- the in-process `ActiveTurnRegistry` every attempt registers into, when this
  process runs the engine (`engine_registry`); or
- the resident execution host's registry over the `command_control_v1` `health`
  call on the published `data/execution-service.json` endpoint, whose
  `activeTurns` is that registry's `active_count` (`engine_control_health`),
  read exactly as the manager reads it and bounded to 1.5 s against the route's
  own 2 s backstop.

The supervisor passes the absolute execution service record to the API worker
when it provides the resident host. The API worker uses that record for
resident control even when the supervisor's writable runtime directory, the
worker's data directory and the source checkout are different. A worker keeps
its selected path while the record is temporarily unavailable. Resolving it
again from the project or the worker's data directory could attach to another
host and left custom-runtime workers unable to reach their own host.

The body carries `state: "measured"` with `quiet`/`quiescent`/`in_flight` when a
source answered, and `state: "unknown"` with those three `null`, a `source` and
the `reason` when none could (no attached source, no record, a record that is
not `ready`, a dead incarnation, a failed control call, a probe past its
deadline). `ok` stays `true`: the process is answering, about what it measured.
The contract is authored in `contracts/api_v1_paths/`; readers must treat
anything but a measured zero as not-idle, which is what
`LocalKernelPolicy.keepRunning` and `HttpLocalKernelActivity` do.

For a split worker, the supervisor takes its attempt count from resident
control. In a single-process deployment it can also use a measured
`engine_registry` count from the worker. This requires an absent manager
resident record and a live worker whose PID and process start match the
verified project lock and the listening sockets. On platforms where the
manager cannot confirm socket ownership, it keeps the existing wait.
The restart receipt identifies a verified in-process count as
`frontDoorProofAtRelease: "worker-registry"`. An idle registry releases
the hold on its first sample. A positive count keeps the hold, and an
unconfirmed registry stays unknown. This restores the standalone path
without trusting the legacy constant or substituting the front door's
report for a separate execution owner.

## Restart

The browser registers and decides a lifecycle approval before requesting a
restart. The front host consumes the approval once and submits the restart to
the loopback `tofu-manager`. The manager owns preparation, replacement and
refusal; the browser retrieves a preparation refusal through the approval
record. Preparation leaves the current server available. The manager forwards
the supervisor's effective loopback port (default `15001`) to the managed
worker, so the browser door attaches even when the supervisor was started
without an explicit `TOFU_SUPERVISOR_PORT`.

Before preparing binaries or draining the worker, the manager builds the
replacement command with the same `server_binary::worker_argv` used at spawn.
The server reads its environment before applying `--listen`, so the manager
also rejects a named `TOFU_FRONT_UPSTREAM` and checks the environment listener.
A nonblank `TOFU_FRONT_LISTEN` must be a socket address and takes precedence
over `PORT`. Otherwise a nonblank `PORT` must be in the range 1–65535.
Unsupported flags, an invalid final `--listen` address and TLS requests
through `TOFU_TLS`, `TLS_CERTFILE` or `TLS_KEYFILE` trigger a validation
refusal. The current launch options and failure budget stay intact
because retrying the same invalid command cannot restore service.

For managed workers, the final `--listen` address takes precedence over
legacy `--port` and `PORT`. With repeated legacy ports, the last valid port
wins. If the resulting listener requests port zero, the manager refuses
the restart before drain because readiness probes cannot discover the
OS-assigned port. The manager reads the port from
the verified worker's command line so readiness and conflict checks follow the
actual listener. When adopting a changed port, it updates the saved listener
for the next restart while preserving the configured bind address.

During shutdown, the manager and worker both accept only finite, positive
`TOFU_SHUTDOWN_HARD_SECS` values, clamped to 5–300 seconds. Both use 30 seconds
for missing or invalid values. The manager adds its five-second margin after
validation. Restart captures the outgoing worker's budget before staging the
replacement environment. The stop intent persists the new settings for
recovery while the outgoing worker keeps its full drain time.
The manager reads the outgoing lock before changing directories and refuses
a restart if another host or a running worker holds the destination lock.

The quiescence gate holds a restart while the serving engine reports live
attempts, bounded by its budget. When the budget expires with a measured count
still in flight, it releases as outcome `deadline`; a positive last count
retains the legacy gate label `live_attempts_force_settled` with proceedReason
`deadline-live-attempts-force-settled`, while an engine whose attempt count
cannot be read holds to the deadline through the blocking door and releases as
`deadline-unobserved`/`planned_restart_engine_unobserved` (the deferred door
names an unreadable engine at once as
`unobserved`/`engine_unobservable_restart_proceeded` when its budget is
nonzero). There is no separate "cooperative-handoff" outcome: the gate never
claims a handoff it does not own. These legacy gate labels and `inFlightAtRelease` describe only the last
gate snapshot, not a terminal count or proof of cancellation. Attempts may finish
or reach a resumable boundary before the later drain; the engine drain record,
not the gate, names the actual cancelled and preserved attempts.
The engine's stop path owns the drain — for a supervisor's planned restart it
quiesces new admissions, waits one `HEARTBEAT_INTERVAL_MS` (20 s) cooperative
window for in-flight attempts to settle or report a resumable boundary, then
cancels unmarked attempts with `planned_restart` and waits up to
`WORKER_LEASE_MS` (60 s) for cancelled and cooperatively yielding attempts to
unregister (including when no escalation was needed), inside the 100 s
`SUPERVISOR_STOP_CONTRACT`. Attempts at a resumable boundary are left for the
successor (`resumableAtBoundary`); cancelled unmarked attempts are named in
`forceSettledAttempts`/`forceSettled`; the restart requester's own attempt is
excluded from the cooperative and unwind waits and preserved
(`requesterPreserved`), and its background command session is spared by the
stop's command teardown.

### Self-referential restart requester (`ship` inside an active attempt)

**Problem (2026-12-20 14:36–14:39).** `tofu-xtask ship` ran as a
server-managed session's background command and called `POST /restart` through
`scripts/supervisor_restart.sh`. The manager's quiescence gate counted the
ship's own live attempt among the attempts in flight and held for the whole
120 s budget, then released with `deadline-live-attempts-force-settled`. When
the old engine drained, its background-command teardown sent `SIGTERM` to the
ship's process group, killing the deploy before `/restart` even answered; the
smoke gate and receipt confirmation never ran and the slot stayed
`state=restarting`.

**Decision.** A restart request may name its caller process (`requesterPid`;
`supervisor_restart.sh` and `release_server.sh` pass `$$`). The manager forwards
that pid to the engine's existing `command_control_v1` `health` call as an
optional `requesterPid` parameter (older engines that refuse the parameter fall
back to the plain count, fail closed). The engine resolves the pid's isolated
command session against the `setsid` sessions it tracks — foreground commands
and durable background commands — and returns `activeTurns` excluding the
requester's own active attempt plus a `restartRequester` record naming the
session, attempt and background command. The gate records that exclusion in
`triggerQuiesce` (and the `lastRestart` record), so only the requester's own
attempt is excluded; every other live attempt still holds the gate and keeps
the existing deadline/force-settle semantics. At stop, the engine reads
`requesterPid` from the supervisor's `lastRestart.triggerQuiesce`, resolves the
requester's session again, and the planned-restart drain neither cancels nor
waits for that attempt (`requesterPreserved` in the drain record) and
`shutdown_background_commands_preserving` spares that background command's
process group so the deploy can finish smoke/probe/receipt closure after the
restart answers.

### Conversation stop background-command reap and causal wake suppression (`active_turns.rs`, `background_handles.rs`, `command_background_records.rs`, `command_background_wake.rs`, `supervision.rs`)

- **Problem**: Explicitly stopping a conversation via `tofu conv stop` (`/api/v4/conversations/{id}/intervene` `action=stop`) or UI stop cancelled active Turns but left owned background shell process groups running in `tofu-engine`. Furthermore, `supervision.rs` did not persist the durable `conversation.pending_abort.v1` stop fence, and `command_background_wake::admit` did not check that fence — so terminating or exiting a pre-stop background command triggered `"The background commands for the previous task have finished..."` (`virtual_user`) and auto-revived the explicitly stopped conversation.
- **Decision**:
  1. Both `conversations_ext/stop.rs` (`abort_before`) and `conversations/supervision.rs` (`InterventionAction::Stop | InterventionAction::Abort`) persist the monotonic durable `conversation.pending_abort.v1` stop fence through one shared helper (`persist_conversation_stop_fence`).
  2. Stopping a conversation invokes the owner-scoped resident control method `abort_conversation_background_commands` (and `ActiveTurnRegistry::terminate_conversation_background_commands` in-process), which sets `suppress_wake` on every matched `BackgroundCommandHandle`, terminates their isolated process groups concurrently, discards their wake records without publishing completion wakes, and calls `command_background_records::stop_conversation_records` to signal and suppress persisted disk records under `data/background_commands/`.
  3. `command_background_wake::admit_with_starts` reads `conversation.pending_abort.v1` and drops any command launched at or before `occurredAt` (preserving causal order beyond the 300 s send-race TTL while allowing new post-stop commands to wake normally), and passes `_dispatchRequestStartedAtMs` into `turn.create_pair` so both `tofu-db` and `tofu-sql-authority` also enforce the stop fence atomically inside the admission transaction.
- **Alternatives rejected**: Killing background commands only when an active foreground Turn exists (orphans background commands whose launching Turn already settled); suppressing wakes via a fixed timeout window (adds an arbitrary hyperparameter and fails for long-running commands).

**Alternatives rejected.** Raising the gate timeout or draining in a separate
process group only hides the self-deadlock (the gate would still wait for the
requester and force-settle real work); exempting any attempt with a live
background command would discard real user work; letting the manager guess the
caller from `/proc`/sockets adds a racy second identity authority instead of
the caller naming its own pid and the engine verifying it against its tracked
sessions.

For a Git source installation, the manager selects the committed revision when
the restart begins. A private Git index materializes that revision under
`target/tofu-managed-server`; one Cargo invocation prepares the complete
long-lived runtime generation — `tofu-server`, `tofu-engine`, and
`tofu-sql-authority` — with the committed lockfile. The storage engine keeps
its own certification gate but receives the same committed snapshot as its
source-identity root. Every resident plan therefore carries an executable
digest and, where the engine gate records one, the same source revision. A new
API can never start against a resident left over from another revision.

### Restart build speed and robustness (`runtime_binaries.rs`, `deploy_local.sh`, frontend build)

- **Problem**: Restart preparation and local deploys rebuilt Rust runtime
  binaries even after docs/frontend/unrelated-crate commits or right after
  `scripts/build_release_binaries.sh` had already produced an audited release
  receipt; concurrent manager/prewarm builds risked clobbering `source.index.lock`
  or partially overwriting live generation binaries; corrupted incremental
  caches required manual cleanup; `scripts/deploy_local.sh` serialized the
  frontend Vite build and the Cargo release build; and `scripts/frontend_bundle_canary.mjs`
  kept a dangling 20 s launch timer open and wrote Chromium's disposable profile
  onto network/FUSE storage.
- **Decision**:
  1. `packages/tofu-manager/src/runtime_binaries.rs` acquires an exclusive
     cross-process `flock` (`target/tofu-managed-server/.build.lock`, unlocked
     explicitly on drop and cancellation-aware), removes stale
     `source.index.lock` files once the build lock is held, computes exact
     transitive Git tree fingerprints (`runtimeInputDigest` over root manifests,
     contracts, embedded assets, and transitive non-dev path dependencies of
     `tofu-server`, `tofu-core-rs`, and `tofu-sql-authority`; plus
     `snapshotInputDigest` including `packages/tofu-db`) so non-runtime commits
     reuse the existing generation without re-materializing or recompiling,
     reuses clean audited build receipts under `data/releases/` when all three
     binaries match their recorded SHA-256 digests in parallel, stages binaries
     atomically into immutable generation slots under
     `target/tofu-managed-server/generations/` (pruning all slots except the
     active and immediate previous generation), and retries once cleanly after
     removing `target/release/incremental` on incremental-cache corruption or
     ICE errors.
  2. `packages/tofu-cli/src/prepare.rs` removes the duplicate
     `frontend_artifact::validate` pass and unlocks its frontend build flock
     explicitly on drop.
  3. `scripts/deploy_local.sh` overlaps `build_frontend_bundle` and
     `build_rust_runtime` when both must run (while preserving named phases,
     exit codes `20-31`, and `assert_frontend_bundle`).
  4. `scripts/build_frontend.mjs`, `scripts/vite_asset_publication.mjs`,
     `scripts/compose_frontend_runtime.mjs`, `scripts/runtime_action_analysis.mjs`,
     `scripts/check_lazy_runtime_bindings.mjs`, `scripts/check_i18n_usage.mjs`,
     and `scripts/check_i18n_dead_keys.mjs` parallelize independent DAG stages,
     async gzip budgeting, and content-addressed asset copies while preserving
     the `checkBudget -> checkBoot -> copy -> manifest` publication order;
     `scripts/frontend_bundle_canary.mjs` clears its launch timer on exit,
     replaces 1 s polling with event-driven wakeup, and places Chromium's
     disposable `--user-data-dir` on read-write Linux `tmpfs` (`20.07s -> 0.93s`,
     cutting full `node scripts/build_frontend.mjs` from `48.42s` to `24.54s`).
- **Alternatives considered**: Moving Vite's `temporaryDir` to `tmpfs`
  (rejected because cross-mount relative paths altered `.js.map` sourcemap
  paths); skipping SHA-256 verification on reused build receipts (rejected
  because audited bytes must be verified before serving).

Source preparation, build and executable validation run before the shutdown
commit point. A refusal stays visible in the restart record while the old
process serves. Once the new PID is ready and runs that digest, one recovery
executable is retained for automatic restarts. Explicit `TOFU_SERVER_BINARY`
pins and installed packages use their selected executable without invoking
Cargo. The supervisor's automatic pin to `data/releases/current/tofu-server`
is treated as a published release, not as an operator pin: the release is
reused only when its manifest names the committed revision; otherwise the
restart builds that revision so a pulled update is actually applied to every
component.

Restart preparation reports one `restart preparation:` log line with the
seconds spent in runtime generation preparation (the `server` phase now builds
the server, engine and SQL authority), storage preflight, frontend preflight,
resident preparation, storage probe, executable verify and state persistence,
plus one `restart drain:` line for worker shutdown. These are the authoritative
stage timings when a restart is slow. On shutdown the front host closes push
sockets and every conversation SSE subscription (`server_shutdown`) before the
drain wait, so a connected page does not hold the drain open for its full
timeout. Binary SHA-256 values are cached in
`data/manager-binary-fingerprints.json`, keyed by canonical path and complete
file identity; any replacement invalidates the entry.

## Self-update identity and the generated working tree

**Problem.** The running server is built from one committed revision, while
`/api/v4/update/check` originally compared the checkout's current `HEAD` and its
`VERSION`. After a merge that did not bump `VERSION`, the UI reported "up to
date" even though the process served older code; after a frontend build rewrote
the tracked `static/vite/` graph, the same check reported a dirty source tree
and refused every automatic update. Both answers described the checkout, not
the process.

**Decision.** The manager passes `TOFU_SERVER_SOURCE_REVISION` into the private
runtime build, so the serving binary embeds the exact committed revision it was
built from (a runtime `TOFU_RUNTIME_SOURCE_REVISION` covers manager launches
without the compile-time value). `/update/check` compares that running revision
against the upstream commit, so `update_available`/`behind_count` are commit
answers even when `VERSION` is unchanged. `code_pending` compares the checkout
`HEAD` with the running revision; a manually built binary without an embedded
revision falls back to a boot-frozen `HEAD + git diff HEAD` digest. That
capture runs on a spawned thread during composition and never blocks the
listener bind — bind/readiness must not wait on git against a slow checkout;
until it lands, the digest answer is pending-unknown. The check
reads the local tracking ref immediately and refreshes the network fetch in the
background; `?force=1` fetches synchronously. Applying runs an explicit
`fetch` then `merge --ff-only`, and only restores the generated tracked paths
that the incoming revision also changes, so a live frontend build does not
block an update or get discarded wholesale.

`tofu_core_utils::runtime_layout` owns the boundary: runtime state
(`.tofu*`, `data/`, `logs/`, `uploads/`, `outputs/`, caches), generated output
(`static/vite/`, `static/.vite-build-*`, `static/.vite-restore-*`, and
`static/.vite-old-*` staging/swap directories), and tracked source. The same
classification drives the dirty check, the apply overlap restore, and overlay
skips. A clean source tree is still required: generated output is tolerated
because it is reproducible, never because it is disposable user data.

The old process keeps serving — and the composer keeps accepting sends —
through the whole preparation window. The browser closes its send gate only
when the health probe confirms the old process is gone (or a new boot is
booting), so a slow engine/build preparation is not presented as downtime.
Generated-output publication therefore never blocks the update check, and the
restart observer's explicit gate remains tied to the real cutover.

## Background runtime prewarm

**Problem.** A source checkout moves by commits while the old worker keeps
serving. The restart path had to build the committed server, engine and SQL
authority and certify the storage generation before the swap; on this
workspace that is minutes of `cargo`. The operator clicked restart and waited
through work that could have happened earlier.

**Decision.** `packages/tofu-manager/src/manager/prewarm.rs` observes the committed `HEAD` from
the existing monitor loop and, once per revision, runs the same committed
runtime-generation preparation plus the storage-engine preflight on a named
background thread while the current worker serves. It deliberately does not
publish the frontend graph or start resident services, so the serving UI keeps
matching the serving API until the real restart. The manager serializes prewarm
and restart with the existing `restart_preparation` lock, skips a stopped
worker, the already-serving revision, an already-attempted revision and an
in-flight restart, and records `prewarm: {status, revision, startedAt,
finishedAt, durationS, generation, error}` in manager state. A checkout that
moves during a build is marked `superseded`; a watcher thread polls the
committed `HEAD` while the build runs and trips the shared cancellation flag
as soon as it moves, so a stale-revision build stops promptly instead of
compiling a generation no restart will select, and the next monitor tick
schedules the new revision. A restart joins an active prewarm that is
building the same committed revision (reusing its cached generation instead
of cancelling minutes of compilation and rebuilding synchronously); for any
other revision it sets the shared cancellation flag before waiting for the
preparation lock, and the bounded child runner stops the prewarm process
group, so a stale background build cannot delay the restart that needs the
current revision. `/api/v4/update/check` reads
`target/tofu-managed-server/generation.json` and exposes `runtime_prepared` so
the UI can say whether restarting is already warm. Frontend preflight, resident
preparation, drain and the actual swap remain the restart path's responsibility.

## Non-blocking storage health

**Problem.** `/api/health` must answer inside the browser's probe deadline even
while the storage authority is busy or a GC epoch holds it. The route had
hard-coded `storage.ready=true`, which kept liveness responsive but made the
storage banner depend only on observed API errors.

**Decision.** `NativeRoutes` keeps the last exact storage outcome observed by
any route call (`storage_health` plus a lock-free `storage_ready` fast path)
and `/api/health` projects it without issuing an authority RPC. A successful
call clears the warning; `database_unavailable` and `database_protocol_error`
stamp `unavailable_since` and `last_error` on first observation. Per-request
`database_timeout` and `database_busy` refusals prove the authority answered
and never flap the storage banner. `storage-availability-monitor.ts` already
reads exactly these fields, so the storage banner and recovery poll now see the
truthful state while liveness stays bounded. Readiness (`/api/ready`) is
unchanged: a transient storage outage must not make the manager replace a
healthy worker.


## Published server releases

A checkout build output is a development artifact. For the serving binary the
manager resolves:

1. an explicit `TOFU_SERVER_BINARY` that is not the canonical release path;
2. `<project>/data/releases/current/tofu-server` when its `manifest.json`
   names the committed revision;
3. the retained ready build at `target/tofu-managed-server/current`;
4. checkout release/debug outputs;
5. `PATH`.

The published release and the resident generation are paired, never mixed: a
release at the current revision supplies the API executable while
`tofu-engine` (and `tofu-sql-authority`) are built from the same committed
snapshot; a release from another revision is ignored for a source restart and
the complete generation is rebuilt from HEAD. A packaged installation without
a checkout uses its selected release and discovered companions unchanged.

`scripts/release_server.sh` publishes one immutable directory per executable
digest under `data/releases/<sha256>/`, records `manifest.json`, switches
`current` atomically, restarts the managed worker, waits until `/api/health`
reports the published digest, and runs `scripts/smoke_server.sh`. A digest
mismatch or smoke failure switches back to the previous release. `--require-clean`
refuses a publication from a modified checkout. `--manager <binary>` publishes
the manager too; `supervisor.sh` prefers that published manager over
`target/release` so a concurrent build cannot replace the lifecycle owner.

## Deploy receipts: published is not verified

The publish is a flip of a symlink, and it happens before the restart and
before the smoke gate. A deploy killed in between (SIGKILL, host restart, an
operator ^C) used to leave a release that was *live* and *unaudited* with no
record of it at all: no exit status, no smoke result, no restart, and the only
recovery was to reconstruct the flow from pids and journald.

Every slot now carries `data/releases/<sha256>/deploy-receipt.json`
(`scripts/deploy_receipt.sh`, schema `tofu.deploy-receipt/v2`, written
temp-file + `fsync` + `rename` + directory `fsync` so a reader sees a complete
document or none). The writer moves the receipt only *after* the step it names:

| state | written after | trusted as verified |
| --- | --- | --- |
| `started` | the slot directory is being populated (`current` still old) | no |
| `published` | `current` was switched to this slot | no |
| `restarting` | a supervisor restart was requested for this slot | no |
| `verified` | the live worker served this exact digest, `smoke_server.sh` passed, and any published manager is proven executing | yes |
| `failed`, `rolled-back` | the deploy gave up / restored the previous release | no |

`packages/tofu-manager/src/deploy_receipt.rs` reads the receipt of the slot
`current` names and verifies the binding (slot name, `manifest.sha256`,
`manifest.sourceRevision`, `finishedAt`, `smoke.ran && smoke.ok`). A slot with
no receipt — every release published before this contract existed — reads as
`unverified`/`no-receipt`, not as verified. The verdict is projected as
`releaseVerification` in the manager `/status` document and inside
`workerRuntime.releaseVerification`, the manager logs a warning when it is about
to serve an unverified release, `supervisor.sh` warns when its release pin would
serve one, and `scripts/deploy_local.sh --status` prints the trust line, so an
unverified release is visible instead of silently trusted. A `published` (or
otherwise unverified) receipt is recoverable without a restart loop:
`releaseVerification.recovery` and the manager warning name
`bash scripts/deploy_receipt.sh reverify --release-dir <slot>`, which re-measures
the live gates and never restarts the worker (`deploy_receipt.sh retry` returns
`reverify-only`, exit 4). `scripts/deploy_receipt.sh show`
prints the same verdict from the shell (exit 0 verified, 3 unverified/absent),
and the Rust tests drive both readers over the same trees so they cannot drift.
A receipt may also carry a `build` block (see below): `confirm` refuses when it
names artifacts other than the published digest, and `show` prints where the
bytes came from — an audited build receipt, or this deploy's own compile.

`release_server.sh --no-restart` leaves the slot `published` on purpose; the
caller that performs the restart and the smoke gate (`scripts/deploy_local.sh`)
owns the `confirm` transition. A deploy that stops there without `confirm` is
unverified, and `scripts/deploy_local.sh` records *why* it stopped: see below.

### An aborted deploy says which phase it died in

"Unverified" must not read the same as "still running". On 2026-12-12 the deploy
of `9ee38d009` published, restarted the worker onto the published binary, served
it — and left a receipt stranded at `restarting` with `finishedAt=none`, so
`deploy_receipt.sh show` printed `LIVE BUT UNVERIFIED (state-restarting)`: the
same bytes a deploy that is still working leaves behind, and only the run log
could tell the two apart. The abort was a child dying under
`set -euo pipefail` (`scripts/smoke_server.sh` on `mktemp`) with nothing written,
because `deploy_local.sh` had no trap at all.

`scripts/deploy_local.sh` now runs every step inside a NAMED phase
(`build-reuse`, `frontend-build`, `frontend-assert`, `rust-build`,
`build-provenance`, `publish`,
`receipt-build`, `manager-activation`,
`receipt-manager`, `receipt-restarting`, `restart`, `live-digest`,
`frontend-serve`, `smoke`, `prune`, `receipt-confirm`, `status`) and installs an `EXIT` finalizer that
writes `failed` whenever it stops without a `verified` receipt. The `failed`
entry names the phase, the exit status, the failing command and the child's
stderr tail (each phase's stderr is kept in `data/scratch/deploy/<stamp>-<pid>/`,
which the finalizer cites and removes only for a verified run), so a stranded
slot reads `state-failed` with its reason instead of `state-restarting`. The
finalizer never demotes a `verified` receipt, never appends a second failure
after `die()` wrote one, and turns a signal (`HUP`/`INT`/`TERM`) into an exit so
an operator `^C` is recorded too. Only `SIGKILL` still leaves the last state.

A deploy also no longer inherits its scratch root blindly. `TMPDIR` came from
the engine sandbox of the Worker that launched that deploy
(`data/scratch/engine-<pid>-<n>/…`, removed at teardown), so every child that
needed scratch died with `ENOENT`. `deploy_local.sh` now proves the inherited
root with a real `mktemp -d`, falls back to a deploy-owned directory
(`data/scratch/deploy/<stamp>-<pid>`) and then `/tmp`, and exports the winner
(`Scratch root: …`) so no child picks its own. `scripts/smoke_server.sh`
validates the same root for itself and exits `78` (`EX_CONFIG`, naming `TMPDIR`)
when it cannot create its scratch directory — 1 stays "a check against the
server failed", so "could not run" is never reported as "the application is
broken". `tests/deploy_local_abort_receipt.test.sh` drives the shipped scripts
against stubbed publish/restart/smoke steps for both defects, and runs red
against the pre-change scripts.

### A publish that already restarted is never recorded `failed`

"A deploy failed" and "a deploy published but could not be verified" are different
facts, and only one of them makes a retry harmless. `failed` says nothing shipped,
so re-running costs nothing; `unverified` says these bytes may be the ones serving
now, so re-running publishes and restarts a worker that is answering traffic.

On 2026-12-13 a deploy published, the supervisor accepted the restart (`HTTP 200`),
`/api/health` reported the published digest — and one second later the run ended
`state=failed` with `smoke.ran=false`, at phase `frontend-serve`, saying
`live manifest none (HTTP 200)`:

```text
mktemp: failed to create file via template '.../engine-976725-*/.../tofu-live-frontend.XXXXXX':
        No such file or directory
REFUSED (frontend-bundle-mismatch) in phase 'frontend-serve' — exit 30
live manifest: none (HTTP 200 from http://127.0.0.1:15000/static/vite/manifest.json)
```

Three defects stacked into one false statement: the live-bundle gate hashed a
`mktemp` scratch file under the root the RESTART had just reaped (the engine
sandbox's `TMPDIR`), so it measured nothing; "no measurement" was reported as
`frontend-bundle-mismatch`; and the abort was recorded `failed` although the
published bytes were serving.

What each becomes:

- **The measurement needs no sink.** `live_manifest_measure` reads the body from
  the pipe (`curl -sS -m 10 -w '%{http_code}' .../static/vite/manifest.json`, the
  status taken from the trailing status, `sha256sum` over the body), so nothing
  has to exist on disk for the gate to answer. It retries six times, one second
  apart, while the answer does not match.
- **"Could not measure" is its own named refusal**: `frontend-unmeasured` `31`,
  printing the exact request, its HTTP status, the curl exit code and the body
  length. `frontend-bundle-mismatch` `30` is now reserved for a body that WAS
  measured and disagrees.
- **The scratch root is re-proved after the restart.** `reprove_scratch_root`
  runs immediately after the digest match — before the receipt write and every
  child that follows — because bash writes heredocs to `$TMPDIR`, so even
  `deploy_receipt.sh` needs a live one (the first version of this fix lost the
  `restarted` record to `cannot create temp file for here-document`). The
  finalizer re-proves it too, so an abort can still write the record that says
  what happened.
- **The receipt says which fact it is.** `publishedLive` is measured at abort time
  (`curl /api/health` against the slot's own digest); `failed` is written only
  when the server reports OTHER bytes. Live — or unmeasurable — ends
  `unverified`, with `stoppedAt`, `reason` (the failing command and its exit
  code), and `smoke.ran=false` meaning "never reached", never "said no".
- **The retry rule is derived, not remembered.** `deploy_receipt.sh retry` (and
  `show --json.retry`) answers a driver with one exit status:

  | receipt | exit | what it permits |
  | --- | --- | --- |
  | no receipt, or no slot yet | 1 | nothing to judge; a normal deploy |
  | run in flight (`started`/`publishing`/`restarting`/…) | 3 | do not start a second deploy |
  | `failed`/`rolled-back` with `publishedLive=false` | 0 | safe to re-run (`make deploy`) |
  | `unverified`, or `publishedLive` true/unknown | 4 | `reverify`; never re-run the deploy |
  | `verified` | 5 | nothing to retry |

  `describe` says the same in words ("do NOT re-run this deploy — it would publish
  and restart a worker that is already serving these bytes"), and `deploy_local.sh`
  prints the rule from the abort path itself.

The deploy also records what it did between publish and smoke: `restarted` after
the restart (`restart.httpStatus`, `acceptedAt`, `performed`), the same entry with
`performed=false` and `skippedReason` when the worker already reported the digest
and no restart was requested, and `smoke` with the gate's verdict before `confirm`
— so a gate that ran and failed is visible on an aborted receipt, and
`smoke.ran=false` only ever means the gate was never reached.

`tests/deploy_local_abort_receipt.test.sh` reproduces all of it against the shipped
scripts: case 6 has the restart stub reap the inherited `TMPDIR` (the 2026-12-13
shape — red: exit `30` + `failed`, green: `verified`), case 7 answers the manifest
with no body (exit `31`, `unverified`, retry `4`), case 8 fails the smoke gate
after a real restart (`smoke.ran=true ok=false`), and case 5 keeps the one shape
that is still `failed` (`publishedLive=false`, retry `0`).

### A deploy publishes the bytes it verified, or it refuses

A verified build and the binary that ships must be the same object. On
2026-12-12 a fix audit measured the literals of a 146 s release build, then the
deploy compiled again and published a second, unverified binary: the audit was
true, but not about the bytes serving traffic, and no receipt could tell. So
`scripts/build_release_binaries.sh` builds with the plan `deploy_local.sh`
itself uses (`--print-build-plan`: same cargo argv, same artifact set) and
writes `data/releases/build-<rev>-<sha>.json` — source revision, that argv, the
`--locked` bit, every artifact sha256 — and `deploy_local.sh --reuse-build
<receipt>` re-hashes those artifacts, checks the revision and a clean tracked
tree, then skips cargo and publishes exactly those digests. Any disagreement
refuses by name (`build-stale-source` 23, `build-artifact-mismatch` 24,
`build-not-locked` 25, `build-provider-mismatch` 26, `build-receipt-incomplete`
22, `build-receipt-malformed` 21, `build-receipt-missing` 20) and publishes
nothing; a refusal never falls back to compiling inside the same command, so
the rebuild is a different command (`--rebuild`, or no flag) that records
`provider: deploy-inline-cargo`. `--no-build` is the third, weakest mode —
publish what `target/release/` already holds as `provider: prebuilt-on-disk` —
so the three ways bytes reach a slot stay three distinguishable receipts. In
order:

```sh
scripts/build_release_binaries.sh
scripts/deploy_local.sh --reuse-build data/releases/build-<rev>-<sha>.json
```

`tests/deploy_local_reuse_build.test.sh` drives both against stubbed publish and
smoke steps, red against the pre-change deploy via `DEPLOY_LOCAL_OVERRIDE`.

#### The receipt names the tree the bytes were compiled from

**Problem (measured, 2026-12-13).** A release build started at 20:28:24 from
`be80504f6`. At 20:31:23, while cargo was still running, `e1c01141f` landed on
`main`. The builder wrote its receipt at 20:31 and stamped `sourceRevision` with
`git rev-parse HEAD` **at write time**, so the receipt named `e1c01141f` while
every byte in it came from `be80504f6`. Nothing refused it: the deploy gate
compares the receipt's revision with HEAD, and both said `e1c01141f`. The only
signal was a literal from the newer commit (`dev-host`) probing `0` in the "new"
binaries.

**Decision.** The source identity is measured **before the compiler runs**, both
ends are recorded, and every consumer refuses a receipt that admits movement.
`scripts/build_release_binaries.sh` now captures `sourceRevision` (the START
revision) and the tracked-tree status before cargo, measures HEAD again after it,
and writes `headAtStart`, `headAtFinish` and `sourceMovedDuringBuild` next to
`sourceRevision`; the receipt file stays keyed by the revision the bytes came
from (`build-<rev>-<sha>.json`), so a moved build cannot even collide with the
landing's own build. The move is also said on stderr (`SOURCE MOVED DURING THIS
BUILD`), because the operator is the one who has to decide.

Consumers, each with the check that refuses it (audited 2026-12-13):

| consumer | what it refuses | where |
| --- | --- | --- |
| `deploy_local.sh --reuse-build` | a receipt with no `sourceMovedDuringBuild` (cannot show the tree held still) — exit `22`, naming the rebuild command; `sourceMovedDuringBuild !== false` — exit `32` `build-source-moved`, quoting both revisions; `headAtStart != sourceRevision` — exit `22` as a self-contradiction | `scripts/deploy_local.sh` lines 1006–1018 (completeness), `:1114-1120` (movement) |
| `deploy_local.sh --reuse-build` | any revision that is not **exactly** this checkout's, including a non-ancestor and any ordinary stale checkout — exit `23` `build-stale-source` | `scripts/deploy_local.sh:1084` (`if (liveRevision !== recordedRevision)`); equality subsumes the ancestor test, so no receipt can name a tree this checkout does not literally hold |
| `deploy_local.sh` (dirty tree) | a tracked modification outside the plan's generated paths, re-measured **now** — exit `23` | `scripts/deploy_local.sh` lines 1090–1109 |
| `deploy_local.sh` (publish) | states `--source-revision` from the receipt/an inline build instead of letting the publisher re-read HEAD at publish time | `scripts/deploy_local.sh` lines 1630–1642; publisher default at `scripts/release_server.sh:124` |
| `release_server.sh` | writes the slot manifest from that stated revision, never from HEAD when it is given | `scripts/release_server.sh:82` (`--source-revision`), `:124` (default), `:212` (`sourceRevision: revision \|\| null`) |
| `deploy_receipt.sh provenance` | `sourceMovedDuringBuild === true` — exit `7` `build-source-moved`, naming both revisions; records `headAtStart`/`headAtFinish`/`sourceMovedDuringBuild` in the block | `scripts/deploy_receipt.sh` lines 1478–1486 (refusal), `:1524-1526` (recording) |
| `deploy_receipt.sh confirm` | a slot manifest whose `sourceRevision` is not the receipt's — exit `7`, so smoke evidence can never attach to another build | `scripts/deploy_receipt.sh:1929` (`publishedRevision !== receiptRevision`) |
| `tofu-manager` startup | reuses a release only when `manifest.sourceRevision` **equals** the checkout's `git rev-parse HEAD` and `manifest.sourceDirty` is not true; otherwise it compiles from the checkout | `packages/tofu-manager/src/runtime_binaries.rs:137` (`release_source_revision`, `:143` refuses `sourceDirty`), `:150-159` (`release_matches`: `str_of("sourceRevision") != revision`), `:426` (same equality for the canonical release root) |

The manager never reads a build receipt — it reads the slot manifest — so the
receipt's revision reaches it through `deploy_local.sh` → `release_server.sh` →
`manifest.sourceRevision`, and the movement flag is refused before any of that
can happen. `prewarm.rs:224`/`:340`, `spawn.rs:236` and `reconcile.rs:171` only
**record** the revision of the running generation; they are not admission points.

**Proof.** `tests/build_receipt_source_tree.test.sh` drives the shipped builder in
a throwaway git project whose stub `cargo` lands a commit mid-compile: red before
the fix (case 2 `sourceRevision` naming the landing, 14 of 23 assertions),
green after (25/25), including the receipt filename staying keyed to the start
revision and `--no-build` still reporting a still tree. In
`tests/deploy_local_reuse_build.test.sh`, case 14 builds such a receipt, resets
the checkout back onto the built tree (the one shape where the movement flag is
the last line of defence) and requires exit `32`; against the pre-change deploy
the same file publishes it and prints `Deploy complete and verified` (14/185
red). Case 15 refuses a receipt written before the fields existed (exit `22`),
case 16 refuses a hand-passed moved block at `provenance` (exit `7`).

The compile-in-the-deploy path had the same hazard and is closed the same way:
HEAD is read before `guard rust-build build_rust_runtime`
(`scripts/deploy_local.sh:1610`) and again when the block is written, so
`provider: deploy-inline-cargo` blocks carry their own two ends and
`deploy_receipt.sh` refuses a moved one.

### The bytes must prove they came from the tree

**Problem.** Every check above compares DOCUMENTS — a revision, a sha256, a
command line — and all of them can agree while the object code came from another
tree. The 2026-12-13 audit of the 22:15 release found exactly that: `tofu-engine`
on disk was `555a43d7` (no receipt covered it), the newest receipt named
`23d7f2f4`, `[profile.release] incremental = true`, and a shared 373-session
`target/release/incremental/` in which `tofu-core-rs` had been compiled at both
22:15 and 22:35. `tofu-server` lacked the literals `e1c01141f` introduced (stale),
`tofu-manager` carried code from a later tree, and `engine`, `sql-authority` and
`dist/static` came from a third. "Built from this tree" was an assertion.

**Decision.** The binding is measured, recorded, and re-checked at the publish
gate; a binary without a verified receipt is not publishable.

- `scripts/release_build_verify.cjs` is the ONE implementation of the question
  and the only module both sides load (`verify`, `coverage`, `derive`). It reads
  `-p <package> --bin <name>` out of the build plan's own argv AND resolves
  `plan.multicallLinks` aliases (e.g. `tofu-engine` → `tofu-server`) to their
  link source's package, so the mapping binary → package matches what the
  compiler linked. It walks that package's history using `git show --first-parent`
  (preventing merge-commit combined diffs `++` from bypassing comment filters)
  and takes one prose literal per file per commit (newest first, up to three).
  Every chosen literal must appear in the bytes. A multicall plan used to
  repeat the same Git walk for every alias. Each invocation of `derive` or
  `verify` now shares that walk only for identical ordered directory lists
  at its fixed project and revision. Every artifact still has its own byte
  check. Keeping the results local to one invocation avoids invalidation
  across checkouts, revisions and verification scopes.
- `packages/tofu-xtask/src/ship/publish.rs` (`make ship`) enforces the same
  invariant: release compiles export `CARGO_INCREMENTAL=0`, run
  `scripts/release_build_verify.cjs verify` on the exact binary tuple before
  calling `release_server.sh`, and write the measured `verified`,
  `literalsChecked`, and `verificationScope` into `deploy_receipt.sh provenance`.
- Comments (including trailing `//` comments after code), attributes, `#[cfg(test)]`
  modules, and test-only files (`tests.rs`, `*_tests.rs`, `tests_*.rs`) are
  skipped: `"executing as pid 3683"` and `"there is nothing to do"` occur only
  in comments/tests, so deriving them would produce false refusals.
- The scope is the binary's **own** package (`--scope closure` exists and is not
  the default). Measured on a real release build: `"Clear tripped circuit-breaker
  cooldowns on free or external intelligence supply entries"` is real code in
  `tofu-contracts/src/route_registry/devices_and_mcp.rs`, and it is NOT in
  `tofu-sql-authority`, because that binary never reaches the item. A
  closure-scoped check would have refused an honest build; own-package scoping
  keeps every literal in code the binary's crate actually links.
- Comments, attributes and `#[cfg(test)]` modules are skipped: `"executing as pid
  3683"` occurs only in `///` prose and a test assertion in
  `packages/tofu-manager/src/deploy_receipt.rs`, so deriving it would have
  produced a false refusal. A literal in a test module is not in the release
  binary by construction.
- The manager also answers for itself: `tofu-manager source-fingerprint
  --project <dir>` prints the `source_fingerprint()` its `build.rs` embedded, and
  the verifier compares it with the fingerprint of the checkout. That is the only
  per-binary binding that does not depend on history at all.
- `CARGO_INCREMENTAL=0` is exported for the compile and `[profile.release]` no
  longer sets `incremental = true` (the 2026-11-27 profile change assumed Cargo
  reuses fingerprints across tree states; it does not, and the shared session dir
  is what let one binary assemble two trees). Belt and braces: any incremental
  session that appears in the target dir during the build makes the builder exit
  `6` and write no receipt.
- The builder writes `verified: true|false` plus the whole measurement under
  `verification` (per binary: digests, `literalStatus`, the literals with their
  introducing revision and file, scanned revisions, source fingerprint;
  workspace-wide: `workspacePresent`). A mismatch exits `7` with the offending
  literal, file and revision named, and still writes the receipt — the record of
  a build that could not prove itself is worth reading, and `verified: false` is
  what the gate refuses.

Consumers, each with the check that refuses it:

| consumer | what it refuses | where |
| --- | --- | --- |
| `deploy_local.sh --reuse-build` | a receipt with `verified !== true` — exit `34` `build-literals-unverified`, repeating the audited failure (reason + detail) | `scripts/deploy_local.sh` gate step 6 |
| `deploy_local.sh --reuse-build` | a recorded literal that is not in the bytes it is about to publish — exit `34`, naming the literal, the file and the binary's sha256 | gate step 6 |
| `deploy_local.sh --reuse-build` | a `verification` block that names no literal for a binary while `workspacePresent` is true (a mapping hole reading as a pass) — exit `34` | gate step 6 |
| `deploy_local.sh` (publish, any mode) | binary bytes whose sha256 no receipt covers — exit `33` `artifact-unreceipted`, naming the sha and the near miss (a receipt that describes that sha but is unverified, or names another revision) | `release_build_verify.cjs coverage`, called by `attest_release_bytes` |
| `deploy_local.sh` (in-deploy compile) | publishing its own `cargo` output without an attestation: after the compile the deploy runs the shipped builder in `--no-build` mode, pinned to the HEAD it measured BEFORE cargo started, then requires coverage | `attest_release_bytes inline` |
| `deploy_local.sh --no-build` | publishing whatever is on disk with no covering receipt — exit `33` | `attest_release_bytes prebuilt` |
| `deploy_receipt.sh provenance` | a build block without `verified === true` — exit `7` `build-literals-unverified`, so a slot receipt can never describe unproven bytes | `scripts/deploy_receipt.sh` (`supplied.verified !== true`) |

`verified` is a measurement, not a policy switch: the gate re-checks the recorded
literals against the bytes on disk instead of trusting the claim, so a receipt
edited into agreement (or a swapped file) still refuses.

**Proof.** `tests/release_build_binding.test.sh` drives the shipped builder and
module against a throwaway git workspace whose stub `cargo` "compiles" by writing
the prose literals of a chosen tree, so a build can be honest or stale with every
digest, revision and command line still agreeing: case A (`verified: true`, three
literals from three introducing commits), case B (the audit's stale shape, exit
`7`, receipt `verified: false` naming the literal, file and revision — while the
honest sibling binary still passes, so the refusal is precise), case C (an
incremental session, exit `6`, no receipt), case D (derivation determinism, plus
each role's block read at its own path — count, newest literal and introducing
file — so scoping to the binary's own package is asserted instead of grepped for
across the whole document, 28/28). `tests/deploy_local_reuse_build.test.sh` case 12b refuses an unverified
receipt (`34`) and case 12c refuses a `verified: true` receipt whose recorded
literal is not in the bytes (`34`, naming literal and file), 208/208. On the real
workspace, a fresh `cargo build --release -p tofu-manager -p tofu-sql-authority`
was measured against the derived literals: all six present, and the manager's
embedded fingerprint reported `mismatch` while the tree was being edited
mid-compile — the check catching a real tree move, not a fixture.

### The frontend bundle is an artifact with a name, not a side effect

**Problem.** `f021ef08c` untracked the manifest under `static/vite`, which was right
— it is pure build output, and a tracked copy only ever recorded one machine's
serialization of the same graph. But it was the only thing that stopped a
checkout without a bundle from deploying: `--skip-frontend` never looked at
`static/vite`, a full deploy printed `Frontend build (missing)` and exited 0, the
release slot carried binaries and no assets, and the page renderer's fallback
(`previous-manifest.json`, `packages/tofu-front-rs/host/src/routes/pages.rs`)
made an older bundle look like a working one. The proof was in the failure
shape: "the deploy succeeded" and "the UI has no bundle" could be the same
receipt.

**Decision.** The bundle is measured, named and refusable.

- An application restart never rebuilds it. Managed lifecycle preflight
  (`tofu-manager` -> `tofu ctl prepare-frontend` with
  `TOFU_MANAGED_BY=supervisor-preflight`) validates the shipped graph and, when
  the slot deploy receipt records `frontend.manifestSha256`, requires the
  on-disk `static/vite/manifest.json` to hash to that digest. A mismatch is
  refused by name (`frontend-bundle-mismatch`) before the old worker stops, with
  both digests and the sanctioned `make ship` / frontend-refresh command;
  authoring-input drift against newer checkout sources is a build question for
  the ship, not permission for a restart to rewrite `static/vite`. Manual
  `tofu ctl prepare-frontend` (no managed owner) and `tofu install source` keep
  the repair build. This closes the path that left a restarted process serving a
  freshly rebuilt manifest while the deploy receipt still named the old one.
- `scripts/frontend_bundle_digest.mjs` is the ONE implementation of the
  question. It emits `manifestSha256` (the name → chunk graph), `treeSha256`
  (sha256 over `path\0sha256` lines of every file the manifest reaches), `files`,
  `entries`, `entryChunk` and the per-file digests. It exits `28`
  (`frontend-bundle-missing`) when that manifest file is absent or
  unreadable, and `29` (`frontend-bundle-malformed`) when the manifest is not
  JSON, carries no `isEntry`, or names a chunk that is not on disk. Files the
  manifest does not reach are not part of what the page loads, so they are not
  part of the digest either.
- `deploy_local.sh` makes `frontend` a role of the artifact tuple
  (`kind: tree`). `--print-build-plan` declares it with `source: checkout`, so
  the audited build (`build_release_binaries.sh`) and the deploying build measure
  the same tree, and a receipt cannot describe a bundle it never measured.

  `source: checkout` is a claim about ANOTHER process, so it is pinned to the code
  that decides it: `packages/tofu-server/src/config.rs`
  (`ServerConfig::from_env`) resolves the static root as `TOFU_FRONT_STATIC` →
  `<project_root>/static` (if a directory) → `<project_root>/current/static` →
  `<project_root>/static`, `project_root` = `TOFU_PROJECT_PATH` or the process
  CWD. Measured on the live host (pid 2063704,
  `data/releases/current/tofu-server serve`): the release slot carries no
  `static/` at all, yet `GET /static/vite/assets/application-CTIoU2KL.js` answers
  `200` with the real 1,891,158-byte chunk and the entry graph prologue — so the
  bytes on the wire are the checkout's, and copying the bundle into the slot
  would encode a lie into the receipt instead of fixing anything. Every check
  that follows therefore asks the SERVER (HTTP) rather than a directory, so it
  cannot accidentally measure `current/static`, the stale copy a slot could
  leave behind.
- `assert_frontend_bundle` runs inside a named phase (`frontend-assert`)
  wherever a bundle would be served: after `--frontend-only` or a full build, and
  — the path the defect lived on — under `--skip-frontend`, where no build runs
  at all. It refuses with the tool's own name and exit code and says which
  command produces a bundle. The invariant that keeps this consistent with the
  source checks: `static/vite` is a generated path in the build plan AND ignored
  by `.gitignore` (`/static/vite`), so the frontend can never become a tracked
  file that a dirty-tree check or a `git merge --ff-only` rewrites mid-deploy.
- `--reuse-build` is audited as a whole tuple. It IMPLIES `--skip-frontend`
  instead of demanding it: the tuple rule (the frontend digests in the receipt
  describe the build that was audited) is enforced by comparison — a bundle
  rebuilt after the audit is refused `frontend-bundle-mismatch` `30` with both
  digests — so the requirement never needed to be a flag on the operator's
  command line. Demanding it made the command `build_release_binaries.sh` prints
  a dead end (`exit 2`, two seconds after the build said to run it);
  `tests/deploy_local_reuse_build.test.sh` now runs that printed line verbatim.
  Explicit rebuild requests next to `--reuse-build` stay contradictions and are
  refused (`--rebuild`, `--no-build`, `--frontend-only`, `--status`).
- The deploy receipt declares where the served frontend comes from.
  `build.frontend` carries `source` (only `checkout` is accepted — there is no
  silent third option between "audited build" and "built by this deploy"),
  `manifestSha256`, `treeSha256`, `files`, `entries`, `entryChunk`; the tree
  artifact repeats the same digests. `deploy_receipt.sh provenance` refuses a
  tree artifact without a declared source (exit `2`), and `confirm` compares the
  live manifest digest with the recorded one (`--live-frontend-manifest-sha`,
  exit `7` naming `frontend-bundle-mismatch`).
- After the restart, `deploy_local.sh` fetches the LIVE `/static/vite/manifest.json`
  and compares it with the measured manifest (named phase `frontend-serve`). It
  refuses `frontend-bundle-mismatch` `30` only for a body it actually measured,
  and `frontend-unmeasured` `31` when the request answered without a body — the
  measurement no longer needs a scratch file, because the restart can reap the
  root it would have used. Either way the release reads "published but not
  verified" (see *A publish that already restarted is never recorded `failed`*),
  never "verified".
- The smoke gate checks the served bundle structurally, over HTTP and never from
  the filesystem: the page's module script must be a chunk the SERVED manifest
  names, the manifest must resolve an entry that exists, the entry must be larger
  than 1 KiB and must not be an HTML page, and — when the deploy exports
  `TOFU_SMOKE_FRONTEND_MANIFEST_SHA256` — the served manifest must hash to the
  published one. That is what turns "the host rendered the fallback shell" into a
  failed gate instead of a passing page, and it is also what catches the opposite
  mistake: a chunk that exists on disk while the route does not answer it.
- The shell side deliberately adds NO fourth copy of that resolution. The rule
  lives in `config.rs`; the two other Rust readings are for other purposes and
  are named here so nobody mistakes them for the serving rule —
  `packages/tofu-front-rs/host/src/lib.rs` is a different host with its own
  simpler `TOFU_FRONT_STATIC`-or-`static` default, and
  `packages/tofu-cli/src/bootstrap_install/native_source.rs`
  (`is_packaged_release`) is a packaging predicate that accepts a bundle under
  either root. `deploy_local.sh` and `smoke_server.sh` ignore
  `TOFU_FRONT_STATIC`/`TOFU_PROJECT_PATH` on purpose: re-deriving the root in
  bash would drift from the file silently, whereas comparing the SERVED manifest
  to the measured one is empirical and fails by name when they disagree.

Named refusals, all fail-closed and all before or at publish:
`frontend-bundle-missing` `28`, `frontend-bundle-malformed` `29`,
`frontend-bundle-mismatch` `30`, and (after the restart) `frontend-unmeasured`
`31`. `tests/deploy_local_frontend_bundle.test.sh`
drives the shipped scripts through each one (plus the happy path's recorded
digests, the `--reuse-build` tuple rule, the live-serve refusal, and the real
smoke gate against a fallback-shell server);
`tests/server_smoke_gate.test.cjs` pins the bundle shapes the smoke gate rejects
(sign-in shell, absent manifest, chunk the manifest does not name, entry under
1 KiB, entry that is really HTML, manifest that is not the published one) and
the shapes it must still accept — including a bundle served beside a stale
`current/static` graph on disk, and a chunk whose file exists on disk while the
route answers `404`.

```sh
./scripts/deploy_local.sh --frontend-only     # (re)build static/vite from this checkout
./scripts/deploy_local.sh --skip-frontend     # asserts an existing bundle; still refuses if absent
node scripts/frontend_bundle_digest.mjs --project . --path static/vite   # what a receipt records
```

### The served frontend names itself, between deploys too

**Problem.** Everything above measures a bundle at DEPLOY time, by asking the
server right after it restarted. Nothing measured it afterwards, and
`packages/tofu-front-rs/host/src/routes/pages.rs` falls back to
`/static/vite/previous-manifest.json` whenever the published manifest cannot be
used — deliberately, so a checkout is never left with no UI. The two together
reproduce the deploy defect inside a running process: with
`/static/vite/manifest.json` deleted the live host answered
`HTTP 200`, `/api/ready` answered `ready:true`, `/` rendered a December bundle,
and the manager's own probe called that application readiness. The surface said
fine while the real thing was missing (measured 2026-12-13 against the live
host: manifest absent, HTTP 200, `ready:true`, a Dec-12 chunk on the wire).

**Decision.** The process measures what it serves and names it in the two
documents it already publishes.

- `packages/tofu-front-rs/host/src/frontend_bundle.rs` is the one measurement. It
  calls the renderer's own validator (`build_vite_asset_tags_from_manifest`, the
  function that decides whether a page can render) for the published manifest,
  then for the fallback, and reports which file won — so health and the rendered
  page cannot disagree: the digest reported is the digest of the manifest that
  produced the tags on the wire. It is deliberately not memoised: the verdict
  depends on the manifest bytes AND on the assets it names existing, so a cache
  keyed on the manifest alone keeps answering "unavailable" after the graph is
  repaired (`native_routes_wave8` caught exactly that). The walk is the one
  `/api/ready` already did on every probe, and the digest is one hash of a file
  the walk already read.
- `GET /api/health` carries a `frontend` projection next to the existing
  `storage` one: `state` (`ready` | `fallback` | `mismatch` | `unavailable`),
  `ready`, `degraded`, `fallback`, `code`, `manifestPath`, `manifestSha256` (what
  is rendering the shell), `servedManifest` (the fallback, when one is used),
  `entryChunk`, `expectedManifestSha256`, `expectedSource` and a `detail`
  sentence that names the condition. Paths are checkout-relative; no install path
  is exposed on an unauthenticated route.
- The expected digest is not a hand-edited pin: it is the deploy receipt in the
  slot `current` points at (`data/releases/current/deploy-receipt.json`;
  `frontend.manifestSha256` → `liveFrontendManifestSha256` →
  `build.artifacts[role=frontend].manifestSha256`). When no deploy recorded a
  graph, `expectedSource` says `unrecorded` and `expectedDetail` names the file
  that was not there, so the document reports what it did serve instead of
  inventing a comparison.
- Two verdicts, because two questions. `ready` is the lifecycle's — does the
  graph this release published render the shell? `/api/ready` now requires it, so
  a fallback shell is `503` `status:"degraded"` with `checks.frontend` naming the
  fallback instead of passing as the built application. `degraded` is the
  audit's — is what renders exactly the bundle the deploy verified? — and fires
  on digest drift too: a frontend rebuilt after the deploy and before the next
  one, `state:"mismatch"`, `code:"frontend-bundle-mismatch"`. Drift does not stop
  readiness, because bouncing a process that serves a real published graph
  repairs nothing and any rebuild puts the live host in exactly that state; the
  drift is named, not hidden. The codes are the deploy gate's own names
  (`frontend-bundle-missing` `28`, `frontend-bundle-malformed` `29`,
  `frontend-bundle-mismatch` `30`), so a health reading and a deploy log speak
  one vocabulary.
- The fallback keeps working: this measures the renderer rather than forbidding
  it, so a checkout is never left with no UI — only with one that says what it
  is. `packages/tofu-front-rs/host/tests/frontend_served_manifest.rs` (`tofu-front-host`) pins the four
  states over the native route surface: fallback (digest in use plus the expected
  digest, `/api/ready` `503`), healthy (the real on-disk digest, `200`), mismatch
  (named in health, readiness untouched) and no bundle at all.

`curl -s localhost:<port>/api/health | jq .frontend` answers "which frontend am I
being served, and was that the deployed one" without reading the filesystem.

### The restart answer is the status, not the transport exit

`POST /restart` answers and then the worker it replaced goes away, so the socket
is torn down as part of the answer and curl reports the teardown of a response it
already read: `23` (write error), `18` (closed with outstanding data), `56`
(reset). The deploy therefore asks for the restart through
`scripts/supervisor_restart.sh`, which treats a parsed `200`/`202` as the
supervisor's answer and only an answer that says the restart did not happen as
fatal — no parsable status (fail-closed), or any status other than
`200`/`202`/`409`. Two earlier shapes of this call site failed a successful
restart: `|| echo 000` landed inside the `-w` capture and printed `200000`
(fixed in `1f940bd0c`), and on 2026-12-12 the deploy of `a358ce01f` recorded
`state=failed` with `HTTP 200 (curl exit 23)` after the `mktemp` body sink under
the worker's scratch directory was reaped mid-request. The gate now discards the
body (`-o /dev/null`), so the request needs no writable path at all, and it
captures the status and the exit code separately instead of letting one decide
the other. A `409` is retried once, and only when `/api/health` does not already
report the published digest. Nothing proceeds on a transport exit alone: the
live `/api/health` digest must equal the published digest and `smoke_server.sh`
must pass before the receipt reaches `verified`, so accepting an answered
restart cannot make an unverified release trusted. The gate writes the answer it
accepted into the deploy's run dir when asked (`--status-file`), so the receipt
records `restart.httpStatus` as the supervisor's own word rather than an
inference from the transport exit — a restart that answered `200` and a restart
that never answered are then different rows in the receipt, and only the second
is `performed=false` with a `skippedReason`.

That answer classification is pinned offline, twice. The gate's own matrix is
`packages/tofu-manager/tests/deploy_restart_gate.rs` (stub `curl`). The seam the
live failure actually crossed is `tests/deploy_restart_status_capture.test.cjs`:
it drives the shipped `deploy_local.sh` with a stub `curl` whose `/restart`
prints `200` and then exits `7`, and requires the run to end with a `verified`
receipt and no `200000` anywhere in it — plus a source invariant that no
`scripts/*.sh` `-w '%{http_code}'` capture closes with an `|| echo` fallback
inside the substitution, so the concatenating capture cannot reappear at any
call site, including a new one.

### A terminal receipt can still be re-derived from live facts

`confirm` refuses a receipt that already ended `failed`/`rolled-back`: an abort
is not a confirmation, and the caller asserting "smoke passed" must not be able
to overwrite a recorded failure. Correct as that is, it made one class of
mistake permanent. The 2026-12-12 deploy of `a358ce01f` published, restarted the
worker onto the published binary and served it, then aborted on its own
bookkeeping (`Supervisor /restart failed with HTTP 200 (curl exit 23)`) and
stamped `failed`. The release was live and correct, the smoke gate was later run
by hand and passed, and no verb could record that: the receipt read
`LIVE BUT UNVERIFIED (state-failed)` forever, and the only way to an honest
receipt was another full deploy — another restart of a release that was already
serving.

The restart call site itself is fixed (`scripts/supervisor_restart.sh`); this
verb exists for the receipts that already carry the damage.
`deploy_receipt.sh reverify --release-dir DIR` re-derives the verdict from live
facts instead of re-reading the aborted run, re-running every gate itself:

| gate | measured from |
| --- | --- |
| `release-slot` | `data/releases/current` still resolves to this slot |
| `receipt-binding` | `sha256(tofu-server)` vs `receipt.serverSha256` and `manifest.sha256` |
| `source-revision` | `manifest.sourceRevision` equals the receipt's — evidence is bound to a build |
| `server-identity` | `/api/health` `codeFingerprint.digest` equals `sha256(tofu-server)` |
| `engine-identity` | `sha256(/proc/self/exe)` *as the engine measured it* (`executableSha256` in `execution-service.json`), bound to the live `pid`/`processStartTime` that wrote the record |
| `manager-identity` | `manager_activation.sh measure`, refusing `active` when its `evidence` is only `argv-launch-path` |
| `smoke` | `smoke_server.sh` re-run against the live server |

It writes `verified` only when every gate passes *now*; a failing gate writes
nothing at all, names itself on stderr and exits 6, so a receipt never acquires
a terminal state from a run that did not measure it. It never deletes or
rewrites the earlier `history`: the `failed` entry stays byte-identical, and the
new entry records `reverified`, each measured digest and `previousFailure`
(the state, the abort's detail, the phase it stopped in, and the gates the run
had left unproven). `show` reports the re-derivation in its summary and its
`--json` verdict. Because the gates are measured rather than trusted, this is
not a way to bless a release that failed a real check — only to record the
evidence a bookkeeping abort never collected.

### The engine proves itself from its own bytes, like the server

The engine's identity used to be read from the manager's
`plan.binarySha256` in `data/execution-service.json`. That digest is written
before `exec` by `resident.rs::prepare_rust_execution_plan`, which hashes the
published *path*: it names the file the manager intended to start, not the bytes
running. Measured on this host, three failures were indistinguishable under it —
a slot replaced after the engine started, a record left behind by an engine that
has since died, and a pid another process now owns all keep `plan.binarySha256`
at the published digest while different bytes execute — and `reverify` wrote
`verified` for each.

The engine now measures itself exactly as the server does
(`packages/tofu-front-rs/host/src/routes/non_v4.rs` →
`/api/health.codeFingerprint.digest`): it opens the
kernel's own link to its inode, `sha256(/proc/self/exe)`, never the argv path,
so a release slot replaced by `mv -f` cannot change what it reports
(`engine/serve/self_image.rs`). It publishes that digest plus
`executableMeasuredBy: proc-self-exe` in the `tofu.execution-service/v1` record
it owns (`execution-service.json`), and the gate accepts nothing else: a record
without `executableSha256` is a refusal, not a fallback to the plan; a record
whose `pid`/`processStartTime` no longer name a live process is a refusal; and a
measured digest that differs from `sha256(tofu-engine)` is a refusal that names
both images and says the plan document claimed the published one. Nothing is
written when a gate refuses.

Why the engine and not the manager: the manager *can* hash
`/proc/<engine_pid>/exe` today (it does, at spawn, in
`resident.rs::verify_running_binary`), but only while it is the engine's parent
and only at that instant — `/proc/<pid>/exe` is unreadable to an unrelated
same-uid process on this host (any non-parent reader, not just a non-dumpable
target), so a manager restarted onto an already-running engine could not
re-measure it, and a stale record would be indistinguishable from a live one.
The engine's own measurement works in every case the kernel can express, and it
is the same measurement, from the same link, that the server already trusts.

### Is the `history` append-only? Now a question with an answer

"`reverify` never rewrites an earlier entry" was a promise about a writer, not
evidence about a receipt. The 2026-12-12 audit asked whether the original
`failed` entry (`deploy aborted: Supervisor /restart failed with HTTP 200 (curl
exit 23)`) had been *preserved* by `reverify` and could only answer "present and
byte-identical to the `previousFailure` snapshot" — no pre-reverify copy existed
anywhere on disk, so any writer could have rewritten that entry and the receipt
would still have read `verified`.

Every entry written from now on carries `prevSha256`: the SHA-256 of the
previous entry's *canonical serialization*, and `null` on the first entry of a
`history`. Canonical means the entry object alone (no trailing newline) with
object keys sorted by the byte order of their UTF-8 encoding, no insignificant
whitespace, JSON-only string escapes with non-ASCII left as raw UTF-8, and
integers only — a float is rejected rather than hashed, because `serde_json`
writes `1.0` where JavaScript writes `1` and the two writers must produce the
same bytes for the same content. `packages/tofu-manager/src/deploy_receipt.rs`
owns that definition (`canonical_history_entry`, `history_entry_sha256`,
`append_history_entry`); `deploy_receipt.sh`'s `canonicalJson`/`entrySha256`
reproduce it, and the tests write an entry with the shell, rebuild the same
content in Rust and compare hashes, then append with the Rust writer and require
the shell's reader to accept it.

`deploy_receipt.sh verify-chain [--release-root DIR | --release-dir DIR] [--json]`
recomputes the trail from the entry bytes and writes nothing:

| line | exit | meaning |
| --- | --- | --- |
| `chain: ok (N entries)` | 0 | every entry names the hash of the one before it, first is `null` |
| `chain: unanchored-prefix (K)` | 0 | the first K entries carry no hash this document can check (written before the chain, or dropped by the 40-entry history limit): nothing about them is proven, nothing is contradicted |
| `chain: BROKEN at index I (expected prevSha256 A, found B)` | 5 | entry I names a hash that is not the entry in front of it — rewritten, reordered or emptied |

Nothing is back-filled. Every receipt already on disk, including the live one,
has no `prevSha256` and reports `chain: unanchored-prefix (6)` — evidence nobody
has — and `verify-chain` never rewrites a receipt it reads. The reader end is
enforced, not advisory: a broken chain makes the receipt `unverified`
(`history-chain-broken`) in both readers and appears as
`historyChain.status: "broken"` in `releaseVerification`. It is checked last, so
it can only demote a receipt that would otherwise read `verified` and never mask
the reason the deploy recorded. The chain proves the entries it covers were not
rewritten *after the next entry was written*; the newest entry — and a
whole-file rewrite that recomputes every link — still needs a copy outside the
receipt to be compared against, which is why `previousFailure` and the log line
stay useful.

### A published manager is not the executing manager

`--manager` publishes `data/releases/manager/<sha256>/tofu-manager` and points
`manager-current` at it. That flip changes no running process: the supervisor
keeps executing the image it was last exec'd into, so a `verified` receipt can
describe a release whose manager — the process that reads the receipt, projects
`releaseVerification`/`workerRuntime` and logs the warning — is the previous
build. Nothing used to test that, and identity by `argv[0]`, `ps` or mtime is
wrong: `POST /reload` re-execs the pinned image with
`arg0(&server.executable)` (`packages/tofu-manager/src/main.rs`), so after a
successful reload `argv[0]` still names the slot the process was *launched*
from. It is also actively wrong, and measured that way on 2026-12-12: published
`226497ed…`, `/health` `binarySha256` `1c88ccd3…` (a re-exec of an unlinked
build), while `/proc/<pid>/cmdline[0]` named a path whose bytes *were*
`226497ed…` — so a ladder that accepted the launch path reported
`active: true, evidence: argv-launch-path` for an image that was not the
published one, and the receipt recorded `managerActive: true`.

`scripts/manager_activation.sh` measures the executing image instead, from
`/proc/self/exe`-derived digests only:

| source | how | use |
| --- | --- | --- |
| `health-self-report` | `/health` `binarySha256`: the manager hashes its own `/proc/self/exe` at startup (`fingerprint::binary_sha256`), reported with `managerPid` | authoritative, and the only evidence a prover can read for this target: `/proc/<pid>/exe` is refused to any process that is not its parent |
| `proc-exe` | `sha256(/proc/<pid>/exe)`, hashed *through* the kernel link (so it yields the image even after the launch path was replaced), used only when `/health` answered without a digest for this pid | authoritative |
| `argv-launch-path` | `/proc/<pid>/cmdline[0]` → `sha256` | **recorded only** (`checks.argv*`, `checks.argvStale`): never evidence on any rung |

`measure` reports `active` only when a digest from the first two rows equals
`sha256sum manager-current`. Otherwise `stale` (a digest exists and differs),
`unmeasurable` (no digest can be read: the image is unreadable, the process
census cannot pick one manager, or the two self-`exe` sources disagree — never
reported as active *or* stale) or `no-manager` (no pid can be named). Exit
codes: `0` active or nothing published, `3` stale, `4` unmeasurable/no manager.

Which pid is measured is itself evidence, and `discoveredBy` records it:
`--pid`, else `/health` `managerPid`, else — when `/health` is unreachable —
the process census, and then only when it finds exactly one `tofu-manager` for
this project. `/health` is how the *serving* manager is named; when it is down
the surviving process can still be measured through `/proc/<pid>/exe`, which is
why an unreachable supervisor alone does not produce `unmeasurable`.

`activate` proves first and only then tries to make it true: on a non-active
verdict it attempts an in-place `POST /reload` with the fingerprint the
published binary reports, re-measures with the same prover, and may bounce the
supervisor daemon when `--no-restart` was not passed. The verdict carries
`recovery.reloadAttempted`, `reloadAccepted`, `reloadHttpStatus`,
`reloadCandidateSha256`, `reloaded` (true only when the *re-measured* digest is
the published one), `beforeSha256`/`afterSha256` and a summary sentence, so a
reload that was accepted but did not change the executing image stays
`active: false` with both digests instead of reading as success.

`release_server.sh` (before the worker restart) and `deploy_local.sh` (before
its restart) run it and record the result with `deploy_receipt.sh manager`:
`managerSha256`, `managerRunningSha256`, `managerRunningPid`, `managerActive`,
`managerActivation` (`active|stale|unmeasured|pending|not-published`). Both call
sites derive the recorded state from the prover's verdict through one
`manager_verdict` helper: `active` requires `active === true` **and** an
`evidence` of `health-self-report`/`proc-exe` **and** `runningSha256 ==
publishedSha256`. A launch-path match, a missing field, or a non-zero exit is
recorded `stale`/`unmeasured`, so `managerActive` stays false.

`confirm` then refuses (exit 5) unless `managerActive` is true and
`managerRunningSha256` still names `managerSha256`; both readers report such a
slot as `unverified`/`manager-not-active`, and the summary sentence carries the
measurement (`manager 4ff087bb… activation 'stale' (running 550ad8dd… pid N)`).
A deploy that cannot prove activation ends `failed`, not `verified`. The server
slot is *not* rolled back for that: the server binary is not the failure, so the
slot stays live and explicitly unverified. Legacy `tofu.deploy-receipt/v1`
receipts stay readable; one that published a manager reads as
`unverified`/`manager-activation-unrecorded`, because that schema never asked.

## The serving image names itself

A digest says *some bytes*; a receipt describes *the bytes a deploy published*.
`managerActive` was a measurement taken once, at deploy time, and every reader
repeated it forever — so on 2026-12-13 the receipt of slot `14197e8d…` read
`manager 16c76f0170c3 executing as pid 3683` while pid 3683 executed
`target/debug/tofu-manager` (17.8 MB, sha `91adbd01…`), and `16c76f01…` was
`target/release/tofu-manager` on disk. No external prover could have corrected
that record either: `/proc/3683/exe` is EACCES to every reader that is not that
process's parent (`manager_activation.sh` reports `procExeUnreadable: EACCES`
on exactly this host).

The mechanism was the reload ladder. `manager_reload_candidates()`
(`packages/tofu-manager/src/http/`) lists the published `manager-current`, the
workspace release build, and **`target/debug/tofu-manager`**;
`Server::reload_candidate_executable()` picked the first candidate whose
`source-fingerprint` equals the requested generation. A `/reload` for a source
generation that only the debug build had compiled re-execs the supervisor out of
`target/debug/`, and `execve` preserves the pid, so `ps`/`cmdline` keep showing
the original launch (kernel start time) while the mapped image is the debug
build. That is why a unit whose `ExecStart` names `target/release/tofu-manager`
can end up with a debug image under its Main PID.

The re-exec itself is `Command::new(image).arg0(&server.executable).exec()` in
`packages/tofu-manager/src/main.rs` — an in-place `execve`. What systemd sees at
that moment is **nothing** (measured on this host with a transient
`systemd --user` unit, `Type=simple`, `ExecStart` = the first image):

- the pid and the kernel start time survive (`serving: pid=2758214
  starttime=3097721` → `re-exec: pid=2758214 starttime=3097721`), so `MainPID`,
  `NRestarts=0` and `ExecMainStartTimestamp` are unchanged and the unit stays
  `active (running)`. **The unit never re-runs `ExecStart` for a re-exec.**
- `arg0` is deliberately the original executable path, so `/proc/<pid>/cmdline`
  — what `ps` and `systemctl status` print — still names the release path after
  the debug image is mapped (`execv` with `argv[0]=/opt/tofu/target/release/tofu-manager`
  gives `cmdline=[/opt/tofu/target/release/tofu-manager manager …]`).
- `ExecStart` runs again **only** if the re-exec'd image exits:
  `Main process exited, code=exited, status=1/FAILURE` → `Scheduled restart job,
  restart counter is at 1` → systemd re-runs `ExecStart` (the release path). With
  `Restart=no` the unit goes `inactive` instead: the manager vanishes and nothing
  returns.

So a debug image that re-execs cleanly is indistinguishable from the release unit
it displaced, and a unit file cannot prevent it — the refusal has to be the
manager's own, which is what the next section is.

### The ladder may not climb to a dev build (`select_reload_candidate`)

`http::select_reload_candidate()` (the single decision point; the candidate list
still comes from `manager_reload_candidates()`) applies two rules:

1. **A `target/debug/…` candidate is never selectable** unless ALL of:
   the SERVING process is itself a dev host — `SelfImage` reports a `debug`
   profile or the `workspace-debug` path class — **and**
   `TOFU_ALLOW_DEV_RELOAD=1` (also `true`, `yes`, `on`, trimmed) is set.
   Unset is the safe default and refuses; a serving release host refuses even
   with the opt-in set, so the variable's absence is never a fallback and its
   presence is never a production bypass. The decision is made by each manager
   for itself, from its own `/proc/self/exe`, so it cannot be influenced by the
   caller.
2. **No silent fallback.** If a requested generation matches no selectable
   candidate, the manager refuses by name rather than re-execing the first
   candidate on the ladder:
   - `reload-refused: no published candidate for generation <id>` — nothing on
     disk was built from that generation (every rung was probed);
   - `reload-refused: generation <id> is built at <path> (debug build); set
     TOFU_ALLOW_DEV_RELOAD=1 to select it on this dev host` — a dev build
     reports the generation, on a dev host;
   - `reload-refused: generation <id> is built at <path> (debug build); a
     serving manager never re-execs a target/debug image` — a dev build reports
     it, and this process is not a dev host.

   Each refusal also carries `rejected[]` (`path`, `why`:
   `debug-build-without-opt-in` or `debug-build-never-serves-a-release-host`).
   `is built at` (not "only at") because a rung that could not be probed may
   hide another copy, and the sentence names that rung when it happens.
   A request for the generation this process already executes, with unchanged
   bytes at its own path, stays the `200` no-op — but only after the ladder has
   refused, so a freshly published candidate reporting the same generation is
   still adopted, and **only when the refusal is an absence** (see below).

3. **A probe that could not run is an unknown, never an absence.** Judging a
   candidate means EXECUTING it (`<candidate> source-fingerprint`), and an
   execution can fail: `execve` refused (`ETXTBSY` while a publisher still holds
   the file open for writing, a shebang whose interpreter is gone, a lost
   permission), a non-zero exit, or an answer that is not a generation. Each
   probe therefore lands in one of three states (`CandidateProbe`): *reported
   this generation* (select it), *reported another generation* or *no executable
   file at that rung* (not a candidate here), or *unprobed*. Only the middle
   state may count towards an absence; refusals carry `kind` plus the `unprobed[]`
   evidence (`path`, `detail`):
   - `kind: no-candidate` — every rung was probed and none reports the
     generation. The ONLY kind that is an absence, and the only one the `200`
     `reloading: false` no-op may rest on.
   - `kind: dev-candidate-only` — a refused `target/debug` candidate reports it,
     so the place is known; the sentence names that path, the opt-in, and any
     rung that could not be probed.
   - `kind: unprobed` — at least one rung could not be measured and no
     selectable candidate answered, so whether the generation is published is
     UNKNOWN: `reload-refused: could not probe <path> (<detail>) for generation
     <id>, so whether it is published here is unknown`. Refused (`409`,
     `reloading: false`), never `200`.

   Measured, not assumed: with sibling threads spawning concurrently, a
   write-then-exec round fails with `ETXTBSY` in 543 of 4000 attempts, which is
   how a healthy publish was read as "no published candidate" and answered
   `200 reloading: false` in 2 of ~8 full-suite runs (2026-12-14). A `409
   kind=unprobed` naming the failure is the honest answer to both.

Residual limit, stated so it is not mistaken for coverage: selection judges a
candidate by its PATH, because the only verb a candidate manager answers is
`source-fingerprint`. A debug build copied into
`data/releases/manager-current/tofu-manager` is therefore selectable — it is
published by path. That image is caught only after it serves, by
`/health.executable.profile` and the `debug-build` `ServingRelation` above.
Closing it would take a profile-reporting verb on the candidate.

The refusal is surfaced, not just returned: `POST /reload` answers `409` with
`message` = the full sentence and a `refusal` object (`kind`, `reason`,
`generation`, `rejected[]`, `unprobed[]`), and the same refusal stays
readable on `/health` (`reload.lastRefusal`, plus `reload.devHost`,
`reload.allowDevReload`, `reload.devCandidateSelectable`, `reload.refusedAt`) and
on `/status` (`supervisorReload`). An operator who only sees "the deploy did not
change the serving image" can now read why.

### Every live reload names its requester (`reload_request`)

A refusal is not the only reload that has to explain itself. On 2026-12-13
22:16:03 pid 3683 re-exec'd off a debug image (`77887130…`) onto
`target/release/tofu-manager` written 25.8s earlier, and `/health` answered
`reload.lastRefusal: null` — truthfully, because that reload was never a
refusal, and the only record of who asked was a free-text `source` in the log of
the process being replaced. `POST /reload` therefore carries a **closed**
requester set and journals it before the exec:

| `requestedBy` | producer |
| --- | --- |
| `api` | an explicit HTTP client: `tofu ctl reload`, `scripts/manager_activation.sh` |
| `ctl_ensure` | `ensure_manager_ready()` — the implicit convergence an incidental `tofu` command performs when the serving generation is behind the checkout's |
| `supervisor_watch` | reserved: no producer (this process has no file watcher or watch loop) |
| `drain` | reserved: no producer (a drain-triggered restart restarts the WORKER under `POST /restart`) |
| `unknown` | absent, unrecognised, or prose — recorded, never omitted |

The free-text `source` stays for provenance and never decides attribution. The
request is written to private `data/manager-reload-journal.json` (bounded
history, `0600`, atomic) with `requestId`, `candidate`+`candidateSha256`,
`candidateMtimeMs`/`candidateAgeS` and `prevPath`/`prevSha` — how old the
promoted bytes were, and what they replaced. `Server::new` reads that journal, so
the re-exec'd image can name the reload that created it: `/health` and `/status`
`reload.lastRequest` carries the record, `reload.lastRequest` is `null` only when
no reload was ever recorded, and `reload.requesters` publishes the closed set so
a prover can validate it. `reload_request::recorded(<source_root>)` is the same
reader for the receipt.

**Can a plain build promote bytes?** Not by itself: nothing watches the
candidate paths (the accept loop polls the listener and the ownership sentinel
only), so the sole producer of a live reload is `POST /reload`, and every
in-repo poster is a `tofu` command or `manager_activation.sh`. What can promote
a fresh build is an incidental `tofu` command whose `ensure_manager_ready`
finds the serving generation behind the checkout's — which is why that path is
`ctl_ensure` in the journal, with its own `requestId`, announced on the
operator's terminal and refused by nothing. Refusing it instead would strand
every manager whose checkout moved ahead of it, since convergence after a
landing is exactly that path (`ctl_ensure_skips_reload_without_matching_candidate_and_reloads_once_built`).

A supervisor that already answers `/health` owns the supervisor port even when
its generation is behind the checkout's; `ensure` returns that manager (and
still promotes a matching candidate in place) instead of spawning a second
`tofu-manager` that can only fail with `EADDRINUSE`. When `/health` does not
answer but the port still has listeners, `ensure` waits for that owner up to
its existing deadline and otherwise refuses naming the listener PID(s), never
launching beside it. A refused manager bind itself names the owning PID(s) and
exits before creating any lifecycle state.

So the manager reports on itself, and every reader compares that:

| surface | field | says |
| --- | --- | --- |
| `/health` | `image` | the RUNNING image, every fact from `fstat` of ONE descriptor opened on `/proc/self/exe` at startup (`self_image::SelfImage::current`): `path`, `exeLink`, `sha256` with `sha256Source` (`mapped-inode`, or `path` only when this process could not open its own image), `profile` (`debug`/`release`), `flavour` (`dev-host`/`published-release`), `pathClass`, `published`, `mtime`/`mtimeMs`, `size`, `dev`, `ino`, `nlink`, `deleted`, `pid`. `deleted` is `fstat` `nlink == 0` or the kernel's ` (deleted)` on the link — the suffix is never stripped |
| `/health` | `pathImage` | what the PATH holds NOW, re-measured on every request: `path`, `present`, `dev`, `ino`, `size`, `mtimeMs`, `sha256` (hashed only when it is not the running inode), `sameInode`, `sameBytes`, and `replacedAt`/`replacedAtMs`, when this process first saw the two differ |
| `/health` | `identity`, `imageMatchesPath` | `running` (the path still names this inode), `path-replaced` (the path names somebody else's bytes: this process does NOT execute the file its path holds) or `path-missing` (the inode has no path any more), and the boolean form of the same answer |
| `/health` | `executable` | the same object as `image`, under its historical name, so every existing reader keeps working; `binarySha256` stays `image.sha256` |
| `/health` | `reload` | `devHost`, `allowDevReload`, `optIn` (`TOFU_ALLOW_DEV_RELOAD`), `devCandidateSelectable`, `lastRefusal` (the `reload-refused:` sentence, its `kind` — `no-candidate`/`dev-candidate-only`/`unprobed`, only the first an absence — its `generation`, the `rejected[]` candidates and the `unprobed[]` paths with the failure that prevented measuring them) and `refusedAt` — what this manager would select and the last image it refused — plus `lastRequest` (the journaled `requestedBy`, `requestId`, `candidate`, `prevSha`, `candidateAgeS` of the last reload, including one that created this process) and `requesters` (the closed set) |
| `/status` | `supervisorReload` | the same object |
| `/status` | `releaseVerification.serving` | the same `executable` object; `servingRelation`, `servingPathSwap`, `publishedManagerPath` and `trust` (see below) |
| `/status` | `image`, `pathImage`, `identity`, `imageMatchesPath` | the same four, so a reader that only polls `/status` never has to guess |
| `deploy_receipt.sh show` | `serving`, `servingRelation` | the same, re-measured by asking `${SUPERVISOR_URL}/health` — the one component that can name the image it executes |
| `manager_activation.sh measure` | `servingImage` | the same, with `known: false` (digest only) for a manager built before the field existed |

The image/path split is not decoration. On 2026-12-14 a publish (`cp` +
`mv -f`) landed between a manager's `exec` and its first self-measurement, and
the reply mixed two files: the digest of the inode the process had mapped
beside the `size`, `mtime` and `pathClass` of the file that had replaced it at
the same path, with the kernel's ` (deleted)` stripped. Re-measured afterwards
with a real manager on this host — stopped after `exec`, its path renamed over,
then resumed — `/health` published the running image's digest next to the
replacement's `size` and `mtime`, and with the path removed it published
`size: 0`, `mtime: ""` and a path naming no file. Nothing in that reply answers
"is my fix live": hashing, stat-ing or grepping the file at the path answers
what the PATH holds, which is the question. So the digest of record is
`image.sha256`, the comparison is `identity`/`imageMatchesPath`, and a reader
that wants to know whether the manager executes the published bytes compares
`image.sha256` with the published digest — never `pathImage.sha256`, and never
the file at the path.

Both readers decide one `ServingRelation`, in the same order, with the same
words:

| relation | verdict | why |
| --- | --- | --- |
| `aligned` (published path, published digest) | unchanged | an honest host is not punished |
| `same-bytes-other-path` | unchanged, plus `servingPathSwap` and "not from the published path" | the published bytes serve; the path moved |
| `debug-build` | **`dev-host`** / `serving-debug-binary`, outranking every per-deploy detail | a development build is never a released artefact, whatever its digest claims |
| `not-published` | `unverified` / `serving-artefact-not-published` | the record names bytes that are not serving |
| `unmeasured` (asked, no digest) | `unverified` / `serving-artefact-unmeasured` | a failed measurement may not fall back to the record |

`dev-host` is a labelled state, not a lie: `show` prints `LIVE ON A DEV HOST,
NOT VERIFIED (serving-debug-binary)`, names the path/profile/digest/mtime/pid
that serves, and exits `3`; the manager's `/status` projects `trusted: false`
and logs the same warning at startup. The reader reports what it *measured* or
what it *recorded*, never the one as the other: without a measurement the line
says `recorded executing as pid 3683 at … (recorded at deploy time, not
re-measured since)`, and the retry rule stops answering "nothing to retry — the
release is verified" while a dev host serves.

Scope: `show` measures only when it is asked about this project's own release
tree, or when the caller names a supervisor (`--serving off|live|auto`), so a
fixture tree in a test reads exactly as the Rust reader does and no test
measures the developer's machine. A spawned manager (`--source-root` at a temp
dir, `TOFU_SUPERVISOR_PORT` on a free port) is how
`packages/tofu-manager/tests/serving_artefact_honesty.rs` proves the debug case
with a real `/health` self-report.

## Writable path selection

`tofu-manager/src/datapaths.rs` owns runtime data and log base policy. The
resolver accepts an explicit project root/environment mapping; a read-only
resolution does not create directories. A mutation boundary creates its own
parents. Conversation diagnostics merge project `.env` then process overrides
and use the same snapshot for backend, directory and fastpath discovery. A
frozen read-only diagnostic needs an explicit data root instead of performing a
writable probe.

`TOFU_PROJECT_PATH` is the instance root. `TOFU_ENV_FILE` selects the
environment document; `PORT` and `BIND_HOST` are the launcher contract, with
`TOFU_FRONT_LISTEN` as the explicit override. A source checkout uses
`target/` for builds; a packaged install uses `data/releases/`. Neither path is
selected by a hardware probe.

## Storage and identity children

`tofu-manager` starts `tofu-db` or `tofu-sql-authority` as an owned child and
records its exact incarnation. A native storage child is drained by closing the
recorded stdin pipe (EOF), then waited for until the existing stop deadline.
Only when that wait expires (`Ok(None)`) with the exact recorded process still
alive and `retire_failed_close` set does the manager take the existing
escalation path — `SIGKILL` on Unix, `terminate_pid(pid, 1)`
(`TerminateProcess`) on Windows — and then wait up to a fresh stop timeout for
the exit. This stop path never sends `SIGTERM` to native storage; non-native
live services use `SIGTERM` on Unix (control-pipe close on Windows) with the
same deadline and escalation. On Unix the daemon itself handles
`SIGTERM`/`SIGINT` through one shared, ref-counted request flag (the prior
handlers are restored when the last guard drops): a request recorded during
startup aborts before readiness, and one recorded while serving ends the
accept loop so the normal shutdown tail runs — the manager's native-storage
stop still relies on EOF and the escalation above, not on sending `SIGTERM`.
A nonzero exit remains a failed close on retry; an explicit replacement with
`retire_failed_close` retires the recorded failure. The
manager verifies the storage connection document under the service lease and
removes it on clean shutdown. Existing process records from a previous binary
are recognized for draining; they are never reused as a new authority.

The server opens exactly one storage authority client when
`TOFU_STORAGE_CONNECTION_FILE` is set (or the native
`data/native-storage-connection.json` document exists). Without it, health and
static still serve and every storage route fails closed with `503
database_unavailable`. There is no fallback store, proxy or child process.

## Host-local caches

Rust build outputs, the manager fingerprint cache, the Vite/Node dependency
tree and the retained Python-tool bytecode cache are reconstructible. They may
be evicted; durable user state under the data root is not. The manager's
`bytecode_cache.rs` still leases/sweeps caches for installed Python toolchains,
but no Python application process runs from this repository.

## Transport and hot-path invariants

- **HTTP gzip compression & constant-RAM streaming (`packages/tofu-front-rs/host/src/static_http.rs`)**:
  `accepts_gzip` (`q > 0`, RFC 9110 §12.5.3) and `gzip_if_smaller` form the
  single compression authority across static assets, rendered HTML shells
  (`packages/tofu-front-rs/host/src/routes/pages.rs`), conditional v4 read
  responses (`packages/tofu-front-rs/host/src/routes/envelopes.rs`), and
  conversation list responses (`packages/tofu-front-rs/host/src/routes/conversations/read_list.rs`).
  `StaticOptions::cache_representation` defaults to `false` and is enabled only
  for the finite UI asset bundle (`packages/tofu-front-rs/host/src/lib.rs`,
  cached per `(dev, ino)` with exact `(size, mtime)` invalidation and distinct
  `-gz` strong ETags). Dynamic attachment/file downloads
  (`packages/tofu-front-rs/host/src/routes/media.rs`,
  `packages/tofu-front-rs/host/src/routes/wire_helpers.rs`) never populate the
  global validator/gzip caches and stream gzip on-the-fly in constant 64 KiB
  chunks (`GzipFileStreamBody`) with chunked transfer encoding. Per-path file
  locks in `packages/tofu-front-rs/host/src/routes/wire_helpers.rs` store `Weak`
  references and prune dead entries on drop. SSE (`text/event-stream`),
  `Range`/`206`, `204`/`304`, and already-compressed binary/font assets are
  never compressed; `Vary: Accept-Encoding` is emitted and cached `HEAD`
  responses report exact compressed `Content-Length`.
- **Execution host scaling & zero-copy transport (`packages/tofu-server/src/execution_host/`)**:
  `SessionLauncher::prepare` (`packages/tofu-server/src/execution_host/engine.rs`,
  `packages/tofu-server/src/execution_host/host.rs`) validates and builds
  provider/store ports unlocked before acquiring the admission lock, eliminating
  cross-user admission serialization and duplicate setup; `TaskTable` maintains
  a secondary `(owner_user_id, conversation_id)` index for owner-scoped
  snapshots and aborts. `packages/tofu-server/src/execution_host/storage.rs`
  shares one process-wide `OnceLock<Arc<HttpStreamingTransport>>`, isolates
  compaction lineage under `<conversation_id>:compaction`, and wires deferred
  tool reconciliation (`wire_extras`) onto the resilient streaming provider.
  `packages/tofu-server/src/execution_host/task.rs` counts published events via
  `AtomicUsize` instead of retaining cloned delta arrays; settled reports compact
  heavy payloads once durably committed when backed by storage
  (`packages/tofu-server/src/composition.rs`); and
  `packages/tofu-server/src/server.rs` cancels active tokens up front and joins
  worker threads inside `spawn_blocking`.
- **Owner-partitioned push, wake broker & event-driven streams (`packages/tofu-front-rs/host/`)**:
  `PushHub` (`packages/tofu-front-rs/host/src/push/hub.rs`) partitions sockets
  and subscriptions by `owner_user_id` with zero-allocation 0–1 target fast
  paths and gates non-socket observers behind an atomic `active_observers`
  count (with bounded `mpsc::Sender` queues reusing
  `TOFU_PUSH_EVENT_QUEUE_CAPACITY` and dropping overflow with structured
  warnings/counters) so zero-subscription webhook hosts keep `deliver_lazy`
  allocation-free. The host detaches the startup subscription read. Lifecycle
  tests await that same task before checking unregister or invalidating an
  owner so a second read cannot race the background load.
  `coalesce_stream_snapshots`
  (`packages/tofu-front-rs/host/src/push/commit_batch.rs`) runs in linear O(N)
  time; `ConversationWakeBroker`
  (`packages/tofu-front-rs/host/src/conversation_sse.rs`) partitions state by
  owner, evicts inactive owners in O(1), and supports multiple scope listeners
  so `packages/tofu-front-rs/host/src/routes/tasks/stream_and_replay.rs` wakes
  directly on durable commits without polling full terminal payloads while
  running. WebSocket build-ID checks (`packages/tofu-front-rs/host/src/lib.rs`)
  refresh asynchronously off Tokio workers, blocking filesystem routes offload
  via `spawn_blocking`, channel supervision
  (`packages/tofu-front-rs/host/src/routes/channels/supervisor.rs`) lists keys
  without values, retains last-known accounts on transient discovery/read
  failures (isolated per account key) instead of stopping live sessions,
  reloads reaped accounts (failing closed on read error) before reconciling so
  `needs_login` / `kicked` / `logged_out` bridges are never respawned, updates
  in-memory account state to `needs_login` immediately on
  `SendOutcome::AuthFailed`, and preserves `errorDetail` on deferred items, live
  translation tasks (`packages/tofu-front-rs/host/src/routes/translate_agents_ext.rs`)
  are never evicted by an artificial cap and route via `"cheap"` with usage
  accounting, and OpenAI streaming calls
  (`packages/tofu-front-rs/host/src/routes/llm_live.rs`) always request
  `stream_options.include_usage`.
- **Push socket teardown** (`packages/tofu-front-rs/host/src/push/socket.rs`).
  A peer that stops reading can leave a write pending even after shutdown or
  backlog overflow. One task polls reads, batched writes, the existing receive
  deadline and disconnect notifications together. Accepted frames stay with
  the WebSocket transport, so a resumed flush cannot duplicate an event.
  The registration guard releases subscriptions and RPC work before the close
  handshake, including on task cancellation. A writable peer receives the
  protocol close reply or the established 1001 or 1009 server code. A blocked
  writer gets a best-effort close and the client reconciles from durable
  state on reconnect. Waiting for a stalled flush would hold the connection
  open past the deadline.
- **Exact-invalidation caches & zero-clone wire encoding**: shell HTML/manifest
  parsing (`packages/tofu-front-rs/host/src/routes/pages.rs`, still verifying live
  asset existence on disk), static ETag validators (`packages/tofu-front-rs/host/src/static_http.rs`,
  keyed by `(dev, ino)`), vault Fernet keys (`packages/tofu-front-rs/host/src/routes/fernet.rs`),
  and resident endpoint state (`packages/tofu-core-rs/src/engine/resident/endpoint_auth.rs`)
  cache by exact file identity witness `(dev, ino, size, mtime)`. API v4 envelopes stream
  sorted JSON directly into SHA-256 / byte buffers without deep-cloning `Value`
  trees, authorization uses a pre-parsed segment radix trie
  (`packages/tofu-front-rs/host/src/authz.rs`), and cached credentials short-circuit
  inline before `spawn_blocking` (`packages/tofu-front-rs/host/src/storage_auth.rs`).
- **Rust execution-plan recovery, hinted procfs probes & dirty-tracked state (`packages/tofu-manager/`)**:
  `packages/tofu-manager/src/execution_plan.rs` (`source_only_change`) recognizes
  both the 7-field Rust plan (`binarySha256`) and legacy 6-field schema for
  `SOURCE_CHANGED_BEFORE_BOOT` recovery. On Linux,
  `packages/tofu-manager/src/lockstatus.rs` checks `/proc/<expected_pid>/fd`
  first when given a worker PID hint and walks `/proc` only if an unmatched
  listening inode exists before falling back to `ss`.
  `packages/tofu-manager/src/manager/state.rs` tracks the last-persisted
  structural state fingerprint (excluding `updatedAt`) so idle `save_logged`
  ticks skip redundant atomic rewrites and `fsync(2)`, while
  `packages/tofu-manager/src/envpolicy.rs` caches parsed `.env` files by exact
  `(dev, ino, size, mtime)` witness.

- **Unified process-group isolation & durable `worker_job.defer` (`tofu-process-identity::exec`, `engine::serve::durable_wake`)**:
  Short-lived bounded subprocesses (`trading_replay::run_bounded_command`,
  `antigravity::worktree_porcelain_status`, and `tofu-cli::bounded_exec` via
  `tofu_manager::process_exec`) share `packages/tofu-process-identity/src/exec.rs`,
  which spawns children in isolated Unix process groups (`process_group(0)` /
  `setsid`), drains stdout/stderr under hard byte bounds with Condvar join
  protection against detached grandchildren holding pipe FDs, and reaps timed-out
  trees via `-pgid` `SIGTERM -> SIGKILL`. Durable `worker_job.defer` calls across
  supply recovery (`execute_job.rs`), integration retries (`integration.rs`), and
  automation waits/clocks (`automation.rs`, `automation/clock.rs`) share
  `packages/tofu-core-rs/src/engine/serve/durable_wake.rs`, enforcing TofuDB's
  24-hour single-step clock-skew ceiling (`86_400_000 ms`) for non-clock defers
  while preserving exact long-horizon cron timestamps for `automation_clock: true`.

## Change rules

- Add process-wide work through a named lifecycle handler with an idempotent
  shutdown owner; never start work during module import.
- Keep HTTP concerns in `tofu-front-host`, process lifetime in `tofu-manager`,
  and domain policy in the owning crate.
- Do not add a second app factory, readiness gate, task registry, push hub,
  storage mode or error taxonomy.
- Keep blocking filesystem/subprocess/network work off the async runtime.
- Put ownership identity in durable/task data before work leaves the request
  context. Worker threads never infer a user from a global.
- A recovery job is idempotent and operates through the authoritative
  repository; no unbounded periodic repair loop.

## Verification

```sh
cargo test --locked --offline -p tofu-manager -p tofu-cli
make test-server
make test-api-core
make test-execution-host
make test-storage
```

`tofu doctor`, `tofu healthcheck --runtime` and
`tofu ctl inspect-conversation` are the operator diagnostics. A live restart
failure is diagnosed from `logs/server-manager.log` and the boot report, not
from a second status authority.
