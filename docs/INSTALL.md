# Tofu — Install Guide

The installer prefers a SHA-256-verified prebuilt runtime bundle for this
platform and falls back to building the locked Rust application from source.
Both paths hand storage, frontend validation and lifecycle management to the
Rust CLI and manager.

- **Prebuilt install:** needs only `curl` (or `wget`), `tar` and a SHA-256 tool.
- **Source build:** additionally needs Git, make, a C compiler, Rust, a stable
  Node 22.12+/24+/26+ release and npm. The installer rejects prerelease Node
  versions before checking out or building the source.
- Browser-side rendering needs a local Chromium or the supported Playwright
  cache; `TOFU_CHROMIUM` points at one outside PATH.

New machine (Linux / macOS):

```bash
curl -fsSL https://raw.githubusercontent.com/rangehow/ToFu/main/install.sh | bash
```

New machine (Windows PowerShell):

```powershell
irm https://raw.githubusercontent.com/rangehow/ToFu/main/install.ps1 | iex
```

Upgrading or rolling back an installed release slot:

```bash
tofu update              # check, verify Ed25519 + SHA-256, stage, switch, verify health (auto-rollback on failure)
tofu update check        # inspect strategy (frontend_only delta vs full_release), download size, signature key
tofu update stage        # download & preflight in the background without restarting
tofu update rollback     # atomically switch back to the previous known-good slot
tofu update status       # show active/previous/staged slot versions and rollback history
```

### Signed remote releases, multicall bundles, and atomic versioned slots

- **Problem:** In-place tarball overwrites and Git-only in-app updates forced
  users to compile Rust/Node locally, shipped duplicate static binaries plus
  source trees (~400+ MiB), and risked half-extracted installs or unrecoverable
  upgrades when a release failed to start.
- **Decision:** Packaged releases publish lean multicall runtime archives
  (`scripts/stage_native_bundle.sh` + `scripts/package_release.sh`: `tofu-engine`,
  `tofu-mcp-host`, and `tofu-project-cli` hardlinked to `tofu-server`,
  `tofu-manager` hardlinked to `tofu`, `--profile dist` LTO, `zstd` primary +
  `gzip` fallback, manifest-pruned `static/vite/`, zero source trees) described
  by an Ed25519-signed `release-manifest.json`
  (`contracts/release_manifest_v1.schema.json`, verified offline against
  `contracts/release_signing_public_v1.json`). Installations use immutable
  versioned slots under `<dir>/releases/<version>/` with atomic `current` /
  `previous` links and persistent `data/` isolation. Frontend-only releases take
  a delta fast path (`tofu-frontend-<ver>.tar.zst`) that hardlinks unchanged
  binaries and hot-swaps `static/` with zero server restart; full releases take
  an automatic pre-upgrade `data/tofudb-authority` backup when `tofu-db` changes,
  run a `tofu --version` ABI preflight before activation, and automatically roll
  back to `previous` if post-restart health verification fails.
- **Windows and macOS architecture checks.** A checksum alone can describe
  an archive built for the wrong CPU. `scripts/package_release.sh bundle`
  passes the requested platform to `scripts/stage_native_bundle.sh` before
  creating archives, checksums or release metadata. Windows targets require
  matching PE32+ executables and Darwin targets require matching thin 64-bit
  Mach-O executables. This includes a standalone `tofu-manager` when present.
  Both `arm64` and `aarch64` name the same CPU. The target can differ from
  the build host. Run `node --test tests/windows_desktop_packaging.test.cjs`
  for synthetic matching, mislabeled and mixed-architecture fixtures.
- **Alternatives considered:** In-place binary overwrite (rejected: unsafe under
  crash/file locks and lacks rollback); bundling `tofu-db` into `tofu-server`
  (rejected: violates the workspace dependency boundary keeping `tofu-db`
  independent of clients); requiring GitHub API only (rejected: rate limits and
  slow regions — manifests carry ordered multi-mirror lists with CDN primary and
  GitHub Releases fallback).

Package manager descriptors (`deploy/packaging/homebrew/tofu.rb.tmpl`,
`deploy/packaging/scoop/tofu.json.tmpl`, `deploy/packaging/npm/`) are generated
from the same `release-manifest.json` via `scripts/gen_package_manifests.sh`.

From a checkout:

```bash
bash install.sh --no-update
bash install.sh --no-update --no-launch
bash install.sh --no-update --result-json "$TMPDIR/tofu-install-result.json"
bash install.sh --dir "$HOME/tofu" --version v0.20.0   # pinned release
bash install.sh --dir "$HOME/tofu" --source-only       # force a source build
```

The installer uses the current Tofu checkout, the script’s checkout, or
`~/tofu` in that order. Use `--dir` for an explicit checkout or empty
destination. Updates apply only to the selected Tofu Git worktree. An exported
source directory can be installed inside another Git project.
`--no-update` keeps the current Git revision and local edits.
Cargo and npm resolve from their lockfiles. Offline installation requires their
cached dependencies and a browser executable.

`--port` explicitly updates the application port. An existing ready application
is verified on rerun. The CLI reports a port mismatch if the running worker
is serving on a different port. `--api-key-file` reads a single provider key
into the private `.env` file. You can add a key later from **Settings → Providers**.
Set `TOFU_CHROMIUM` to a local executable when Chromium is outside PATH.

In the source path, `make build-native` builds the CLI, manager, server,
worker, storage authorities, MCP host, desktop node/tray and frontend build
tool. A prebuilt bundle carries the same binaries plus the validated Vite
graph, so the same
`tofu install source` step revalidates the frontend and prepares storage
without a compiler, Node or npm. Source install and desktop first run use
the selected TofuDB executable to initialize a fresh authority. They verify
any configured or installed SHA-256 pin before launching `init` and check for
`CONTROL` after it exits. An existing authority with a nonempty `CONTROL` is
reused, including older stores without `store-format.v1`. A populated authority
with missing or unusable `CONTROL` causes an installation error. Source install
also verifies the executable against the digest approved by preparation and
adopts an updated project pin after deployment. Source install uses the same
storage settings as `tofu ctl start`. Project `.env` settings for the backend
and engine take precedence over shell values. Forwarded launch overrides
such as `TOFU_DATA_DIR` apply to both initialization and startup. Relative
`TOFUDB_BIN` and `TOFU_DATA_DIR` paths resolve from the selected project
directory. On Linux, the manager
starts the native SQL Sidecar for selected local SQLite deployments and opens
the existing database at the configured data root. Setting
`TOFU_STORAGE_CONNECTION_FILE` selects an existing authority. The installer
skips local engine preparation and initialization, then uses `tofu ctl start`
and the runtime healthcheck to verify launch. On an installer launch, the
manager verifies a digest of the prepared data directory and authority
selection before starting or accepting an existing worker. The installation
wait checks `workerStorageBindingSha256` in the manager’s readiness status for
that worker. The final health check uses the worker PID and listening port
confirmed by startup. When the
manager reports the worker's process start time, the check verifies it too.
Configure the selected authority in the project's `.env` when the installer and supervisor
run in different environments. A positive `tofu ctl start --wait`
waits for application readiness and for the same worker to report storage
ready. The wait starts after the manager accepts the launch and includes the
time spent querying manager status. A timed-out JSON reply carries `ok: false`,
the application readiness, and the last reported storage state and error.
An accepted `--no-wait` start reports the launcher's PID when available or
the manager's retry reason. If the manager confirms a stop during `--wait`,
the wait ends with a failing exit status. When `TOFU_DATA_DIR` selects a
directory explicitly, the CLI reports a mismatch with the active worker even
on a repeated `--no-wait` start. With `--wait`, success requires the ready
worker to report that directory. The JSON error includes
`requestedWorkerDataDir` and the manager’s reported `workerDataDir` when
available. An explicit `--listen`, `--port` or `PORT` also has to match
the reported worker port. With `--wait`, the CLI verifies the port of the
ready worker. A mismatch includes `requestedPort` and the reported `port`
in JSON.

During offline storage maintenance, `--no-wait` returns success once the
manager queues the start.
`--wait` keeps polling across maintenance and exits unsuccessfully if its
wait expires while the start is queued. Its JSON reply reports
`waitingForMaintenance: true` and the held lease in that case. The manager
waits for a local storage lease only when starting a local authority. Startup
still checks the application instance lock and validates the supplied external
connection.

For an external authority, cold startup checks the selected connection
document against the runtime client's connection rules before preparing
artifacts or starting a worker. A missing or invalid document keeps the
worker stopped and reports the reason. The external authority's owner can
refresh the document at the same configured path and the manager retries
against that selection.

The runtime check verifies the public index or the sign-in page for a private
workspace.

Automatic data layout keeps existing checkout data in place and otherwise uses
the per-user data directory. A checkout containing only lifecycle artifacts,
such as frontend build locks, supervisor journals, the legacy guard marker,
or runtime release slots, continues using per-user storage. The manager resolves
the data directory before preparation and passes the same absolute path to the
managed processes. It records that directory while startup waits for a storage
lease and carries it through retries and manager reloads. Once a worker
starts, its lock, heartbeat and storage diagnostics use the recorded launch
directory. An explicit start of a stopped service or a restart can select a
new location using `TOFU_DATA_DIR` or `TOFU_DATA_LAYOUT`.
The manager also verifies that automatic retry and recovery still select the
admitted backend or external connection file and owner or tenant. A changed
selection appears as a conflict until the admitted configuration is restored
or an explicit start or restart admits the new one. Older records acquire a
selection when their next launch is prepared. Refreshing a connection document
at its configured path is supported. If engine preparation fails, a retained
storage host must match the selected directory, backend and scope.
Manager-driven artifact preparation uses the environment composed for that
launch. A later explicit start or restart reads the updated project `.env`.
A successful engine deployment can refresh its managed pin during the current
launch. A standalone preparation command reads the current project `.env`
and shell environment.

Foreground `tofu bootstrap`, its recovery page, and the bootstrap provider
commands use the same data layout. They load the selected project's `.env`
and honor shell overrides. The launcher passes the resolved absolute data
directory to the server so provider templates and staged model configuration
are available when it starts.

For a project managed by the local supervisor, `tofu doctor`, `tofu ctl status`
and `tofu healthcheck --runtime` inspect the manager's selected data directory.
Runtime healthcheck also uses the reported server port by default. An explicit
`--port` selects the endpoint, and a different port uses the local project
configuration for filesystem diagnostics. With the supervisor offline, the
commands resolve paths from the local project and environment.
On a managed port where the supervisor publishes worker state, runtime
healthcheck requires the health response PID to match the reported running
worker. A wait can recheck the supervisor when the worker changes.
With `--wait`, the runtime check polls until the storage authority reports
ready or the startup wait expires. A reachable server with unavailable storage
returns a failing check and reports its last storage state when the wait
expires. The default runtime check takes one health snapshot.
Storage diagnostics use the running server's health response and inspect
authority files on disk. The CLI can list a `tofu-sql-authority` executable
beside `tofu` without starting it. SQL Sidecar health is reported when a serving
SQLite or PostgreSQL instance supplies it.

`--prebuilt-only` fails instead of building when no bundle exists for this
platform; `--source-only` skips the download. Without `--version`, the latest
published release is used; a pin selects that tag.

`--no-launch` prepares the source or bundle, frontend and storage without
starting a manager or application. A completion receipt reports `installed`,
`ready` or `failed` for an explicitly provided new path, plus `source`
(`prebuilt` or `source`) and `launched`. Its `url` is present only for a
verified service. The build and runtime log lives under
`logs/install-native.*`.

The source installer can run from a terminal, from a shell pipe or unattended.
See [AGENT_INSTALL.md](AGENT_INSTALL.md) for detached execution and reporting.

Use `tofu ctl stop` and `tofu ctl restart` for a checkout managed by Tofu.
The existing `stop.sh` and `restart_15000.sh` entry points forward to the same
Rust controller, which checks the checkout, manages worker readiness and
requires human approval for a live worker. The scripts need a built `tofu`
binary in the checkout or on `PATH`.

`tofu ctl install-recovery` installs boot and session recovery for that manager.
Existing cron entries that call `deploy/tofu_guard.sh` now invoke the Rust
controller to ensure the manager is running. To retire just the legacy watchdog
entries, use `tofu ctl install-recovery --remove-legacy` or the existing
`deploy/tofu_guard.sh --uninstall` entry point. Both preserve native recovery
entries and unrelated cron jobs.

## Listener and TLS guardrails
Decision: verified prebuilt artifacts precede bounded source fallback.
Alternatives: first-launch compilation delays boot; automatic rustup installation
adds a larger download; a Python wheel would duplicate the engine deployment
and launch-pin authority. Native libraries retain their own ABI requirements.

## Listener and TLS guardrails

Plain HTTP is the proxy-safe default. Direct HTTPS is an explicit choice with
`TOFU_TLS=1`, or with a complete `TLS_CERTFILE` / `TLS_KEYFILE` pair. Boolean
values accept `0/1`, `false/true`, `no/yes`, `off/on`, and
`disabled/enabled`. An invalid value, half-configured pair, missing configured
file, or failed certificate generation stops startup with a concrete error;
Tofu never silently downgrades an explicit TLS request to HTTP.

## Optional Linux system-supervisord ownership

The standalone installer normally uses the project-local lifecycle manager;
that is the zero-configuration path on Linux and macOS. A Linux host that
already standardizes on system supervisord may hand the same personal worker
to it with:

```bash
# Inspect the exact target-host config without changing supervisord.
bash deploy/supervisor/install.sh --dry-run

# Install it. The script uses root/passwordless sudo for the system config,
# while the Tofu worker itself remains under the checkout's non-root owner.
bash deploy/supervisor/install.sh
```

The repository stores only `deploy/supervisor/tofu.conf.template`; it never
stores a developer's checkout, interpreter, username, home directory, or log
path. The installer resolves those values from its own location and
`.tofu_env.json`, supports both `/etc/supervisor/conf.d` and
`/etc/supervisord.d` (or an explicit `--config-dir`), renders atomically, and
requires a live runtime health check before reporting success. A stale
environment marker after moving a checkout fails with an instruction to rerun
`install.sh`; it is never silently replaced with another Python. Spaces,
Unicode and ordinary punctuation in target paths are encoded for supervisord;
any value that cannot be round-tripped safely is rejected before system state
changes.

If the port already belongs to this checkout's project-local worker, the handoff
goes through `tofu ctl stop` and therefore retains the human approval gate.
An unidentifiable listener is not killed. A parse, activation, startup, or
health failure restores the previous supervisord config and, after a manual
worker handoff, attempts to restore project-local ownership. Use `--no-handoff`
when an operator wants any occupied port to be a hard preflight failure.

## Database deployment modes

The standalone installer and Docker Compose are the personal topology:
`TOFU_DEPLOYMENT_MODE=personal`, `TOFU_PROCESS_ROLE=all`, and the native
authority at `data/tofudb-authority` (the Docker image builds and bundles the
engine). They never install or start a PostgreSQL server. A fresh install
defaults to TofuDB; an existing `data/tofu.db` keeps serving SQLite, reports
`storage_migration_required`, and is migrated through Settings → Database using
the certified sqlite→tofudb import — the installer never writes a native
authority over it. Set `TOFU_PERSONAL_STORAGE_BACKEND=sqlite` to explicitly
select SQLite. The role contract also accepts the local split
into `api` and `execution`. `execution` combines worker, recovery, scheduler and
event maintenance ownership; it has no HTTP watchdog or API restart watcher.
The existing all-in-one entry point remains available; declaring a role alone
does not compose a resident execution host.

The distributed topology is delivered through Kubernetes. Each API, worker,
or scheduler Pod runs a local Storage Sidecar that connects to the same
platform-managed PostgreSQL service. Redis supplies only cross-replica leases,
limits, presence hints, and wakeups; PostgreSQL remains the task/event
authority. Both credentials arrive through absolute secret-file mounts and
must use verified TLS. See [the storage contract](STORAGE.md).

The supported chart is `deploy/helm/tofu`. It never renders credential values
or a PostgreSQL/Redis server and refuses tag-only images. Create the referenced
Secret from already provisioned files, then supply the two immutable release
digests:

```bash
kubectl create namespace tofu-system --dry-run=client -o yaml | kubectl apply -f -
kubectl -n tofu-system create secret generic tofu-external-services \
  --from-file=postgres-dsn=/secure/path/postgres-dsn \
  --from-file=redis-url=/secure/path/redis-url
helm upgrade --install tofu deploy/helm/tofu \
  --namespace tofu-system \
  --set-string images.api.digest=sha256:<api-digest> \
  --set-string images.worker.digest=sha256:<worker-digest>
```

The pre-install/pre-upgrade migration Job must finish before Deployments are
eligible. The default release has one API replica, one worker, and one
scheduler; API and worker autoscaling stay disabled until the durable execution
composition root and claim/heartbeat/fencing fault-injection gates pass. The
chart currently validates distributed wiring, not horizontal execution
support. Every Pod uses a memory-backed private connection handoff between the
application and its Storage Sidecar. See the
[distributed rollout runbook](runbooks/EPIC_D_SCALE_ROLLOUT_RUNBOOK.md) before opening
PostgreSQL writes.

An old `data/pgdata/` directory is never deleted or reused by current startup.
The installer reports it and leaves it untouched. Export it with the matching
legacy PostgreSQL major, verify the export, then use the controlled external
PostgreSQL migration workflow; do not point current application Pods at the
directory.

---

## Deployment and storage configuration

| Env var | Effect |
|---|---|
| `TOFU_DEPLOYMENT_MODE=personal|distributed` | Selects the topology; absence means `personal` |
| `TOFU_DISTRIBUTED_PREVIEW_MODE=read-only` | Mandatory temporary distributed latch; rejects HTTP/WebSocket/Sidecar writes and background execution |
| `TOFU_PROCESS_ROLE=all|api|execution|worker|scheduler` | Declares lifecycle ownership; personal mode accepts `all`, `api` or `execution`; separate `worker`/`scheduler` roles belong to distributed composition |
| `TOFU_POSTGRES_DSN_FILE` | Absolute PostgreSQL secret file; required only in distributed mode |
| `TOFU_REDIS_URL_FILE` | Absolute `rediss://` secret file; required only in distributed mode |
| `TOFU_REPLICA_ID` | Stable, unique replica identity; required only in distributed mode |
| `TOFU_STORAGE_SQLITE_READ_POOL` | SQLite query-only idle connection reuse hint (fixed: 16; explicit range 1..64); active readers connect on demand and never wait for a pool slot |
| `TOFU_STORAGE_SQLITE_WRITER_QUEUE_CAPACITY` | Fixed writer hint (128; explicit range 4..1,024) used only for shared RAM/metric sizing. SQLite accepts waiting jobs without a count quota; waits and cancellation use the caller deadline, with no per-priority acquisition cap. |
| `TOFU_STORAGE_EVENT_QUEUE_MAX_MIB` / `TOFU_STORAGE_EVENT_BATCH_MAX_MIB` | StorageEventBatcher accepts every validated event; serialized bodies beyond its RAM threshold use owned anonymous files. The RAM threshold derives from the fixed writer hint (default 512 MiB; explicit range 64..1,024 MiB). RPC composition remains at most 500 events / 60 MiB, independently of pending residency. The task-event coordinator also has no item/byte admission; independent lanes start through the shared executor and retain per-task FIFO ordering. |
| `TOFU_STORAGE_RPC_CAPACITY` | Sidecar kernel-listen backlog and idle connection reuse hint (fixed: 64); no active request quota |
| `TOFU_STORAGE_LIVENESS_INTERVAL_SECONDS` | Managed storage-child liveness probe cadence (default: 1.0; hard range: 0.2..10). The supervisor health-probes a running child; a wedged (alive-but-unresponsive) daemon is terminated so the exit path fences and restarts it. |
| `TOFU_STORAGE_LIVENESS_PROBE_DEADLINE_SECONDS` | How long the monitor waits for its outstanding health probe before the interval counts as a failure (default: 1.5; hard range: 0.2..10). A later answer still counts; the probe itself may run for the whole unresponsive budget. |
| `TOFU_STORAGE_LIVENESS_FAILURE_THRESHOLD` | Consecutive failed liveness probes before the managed child is recycled (default: 3; hard range: 1..10) |
| `TOFU_STORAGE_RPC_INFLIGHT_MAX_MIB` | RAM threshold for serialized Python v1/v2 receive buffers, derived from the existing launch probe. Overflow uses private anonymous files without slot waits or policy refusal. Existing encoded replies charge exact body bytes; leases and files close on completion or error. Decoded semantic values remain owned heap data; native Rust byte admission is separate. |
| `TOFU_STORAGE_IDLE_TRIM_RSS_MIB` | Sidecar RSS threshold for returning free arenas when the last active RPC exits (personal: 128..384 MiB from the writer-cache budget; distributed: 1,024 MiB; hard ceiling: 16 GiB) |
| `TOFU_STORAGE_IDLE_TRIM_COOLDOWN_SECONDS` | Minimum interval between Sidecar idle heap trims (personal default: 60 s; distributed: 300 s; bounded to 30..3,600 s). Trims still require zero active RPCs and RSS above `TOFU_STORAGE_IDLE_TRIM_RSS_MIB` |
| `TOFU_MCP_STDIO_IDLE_SECONDS` | Idle window before a local MCP stdio process tree exits while its cached tool catalog remains available (personal probe: 180..600 s; distributed: 1,800 s; `0` disables; hard ceiling: 86,400 s) |
| `TOFU_MCP_CRED_PROBE_TIMEOUT_SECONDS` | Actual read deadline for unattended MCP credential-health probes; independent server probes start on demand, with same-server deduplication and configured periodic intervals. `TOFU_MCP_CRED_PROBE_WORKERS` is retired. |
| `TOFU_NUMERIC_THREADS` | Implicit OpenBLAS/OpenMP/MKL/NumExpr pools are unlimited: unset, Tofu neither sets nor clamps them and each library keeps its own default. A positive value is an explicit operator cap applied to all four libraries; library-specific variables still win |
| `TOFU_WORKSPACE_TOOL_WAIT_SECONDS` | Optional workspace-lock wait for file/command tools and MCP file preparation. Unset or empty waits for acquisition; explicit nonnegative finite seconds are exact, with zero selecting fail-fast. Task cancellation and post-acquisition path/content checks remain active. |
| `TOFU_EXECUTOR_IDLE_SECONDS` | Quiet window before burst-grown serving-loop worker generations retire (personal probe: 300..1,800 s; distributed: 3,600 s; `0` disables; hard ceiling: 86,400 s); capacity is preserved and recreated lazily |
| `TOFU_PROJECT_REFRESH_IDLE_SECONDS` | Idle window before provider-diagnostic probe workers retire (personal probe: 30..300 s; distributed: 600 s; `0` keeps them resident; nonzero values clamp to 15..3,600 s) |
| `TOFU_TREE_INDEX_WALK_JOBS` | In-flight directory-scan window of one project tree walk (fixed: 8; explicit range 2..16), a measured FUSE metadata tuning value. Concurrent roots build independently and every root build is admitted |
| `TOFU_TREE_INDEX_MAX_ENTRIES` | Idle index retention target, never a build/load admission ceiling. The newest usable index may exceed it (personal probe: 50,000..600,000; 8 GiB reference: 409,600; probe-failure fallback: 100,000; distributed target: 600,000) |
| `TOFU_TREE_INDEX_MEM_ROOTS` | Secondary in-memory project-root ceiling; the shared entry ceiling may evict sooner (personal probe: 2..4; distributed: 4; hard ceiling: 8) |
| `TOFU_LLM_MAX_KEEPALIVE_CONNECTIONS` | Idle model HTTP connection retention only; active model connections have no local cap. The default is twice the fixed `TOFU_SYNC_WORKERS` hint (32; explicit range 1..8,192) and keepalive expiry owns reclamation. |
| `TOFU_CONTROL_RPC_WORKERS` | Idle thread reuse hint for demand-driven control RPC (fixed: 32). It does not cap active requests; there are no per-socket count/rate or reliable response queue quotas. |
| `TOFU_MAX_INFLIGHT_TASKS` / `TOFU_AGENT_WORKERS` / `TOFU_SYNC_WORKERS` | Root execution is demand-driven and unlimited: `TOFU_MAX_INFLIGHT_TASKS` defaults to unlimited, and no root task is capped, queued or refused for CPU, memory, process RSS or cgroup pressure. `TOFU_AGENT_WORKERS` and `TOFU_SYNC_WORKERS` are fixed idle thread reuse hints (16 each); they do not cap running jobs. SSE streams have no per-principal quota; route close/teardown owns connection release. |
| `TOFU_TASK_RUNTIME_TASK_CAPACITY` / `TOFU_TASK_RUNTIME_EVENT_CAPACITY` / `TOFU_TASK_RUNTIME_REPLAY_MAX_MIB` / `TOFU_TASK_RUNTIME_EVENT_MAX_MIB` | Process-memory terminal-record target per task kind plus per-task replay count, ordinary serialized-tail target, and complete single-event ceiling. Probe-failure profile: 64/1,024/8/16; 8 GiB reference: 128/2,048/8/16; distributed: 512/4,096/8/16; hard caps: 1,024/8,192/16/16. Active work is governed separately and never evicted. A valid event above the tail target occupies the window alone; an event above its hard ceiling resets only reconstructible memory replay and advances the absolute cursor. Explicit runtime arguments can lower but not widen the launch policy. |
| `TOFU_CHAT_TASK_TERMINAL_TTL_SECONDS` | Hot Python residency after a chat task receives its immutable terminal stamp. Personal launch probe: 600..1,800 s; 8 GiB and probe-failure profiles: 600 s; distributed: 3,600 s; explicit hard range: 60..86,400 s. Active tasks are never TTL-evicted. After the hot window, owner-scoped generic task detail/events/SSE reconstruct from `task_results` and the durable event log; this setting deletes neither conversation state nor durable task results. |
| `TOOL_MAX_PARALLEL_WORKERS` | Idle thread reuse hint for parallel read-only tool calls (fixed: 8; explicit range 1..32); every accepted call starts. Streaming prefetch keeps at most four of these workers warm and speculates at most eight read-only calls per model round. Provider capability diagnostics reuse the same hint for idle task/cell workers and have no task, queue or cell count quota. |
| `TOFU_OPTIONAL_LLM_MAX_429_ATTEMPTS` | Actual upstream 429-response ceiling per reconstructible project-summary, automatic-title, or daily-report-analysis call (fixed: personal 2, distributed 8; explicit hard ceiling: 16). Slot-capacity polling does not consume the allowance; terminal no-slot/budget states fall back without another title dispatch. Attended Agent and explicit scheduler prompt execution do not inherit this policy |
| `TOFU_PRODUCTION_LLM_MAX_429_ATTEMPTS` | Actual upstream 429-response ceiling per background production model call (fixed: personal 8, distributed 16; explicit hard ceiling: 64). Independent production model calls start on demand. Capacity polling does not consume this budget; interactive chat retains its separate retry policy |
| `TOFU_PRODUCTION_IMAGE_FANOUT` | Idle worker reuse hint for independent background image-generation calls (fixed: 4; explicit hard ceiling: 4); every eligible call is submitted. Encoded and decoded image replies remain bounded separately by the owning capability |
| `TOFU_PRODUCTION_IMAGE_MAX_429_ATTEMPTS` | Actual upstream 429-response ceiling per background image-generation call (fixed: personal 8, distributed 16; explicit hard ceiling: 64). Interactive image generation retains its 120-cycle compatibility safety cap unless a production caller opts into this policy |
| `TOFU_PRODUCTION_TTS_FANOUT` | Idle worker reuse hint for independent narration-segment synthesis (fixed: 4; explicit hard ceiling: 8); every segment is submitted. Audio bytes remain bounded by the script/chunk contracts until ordered assembly |
| `TOFU_AGENT_STUCK_REPLACEMENTS` | Maximum physical replacement threads retained behind reaper-proven wedged calls (default `ceil(workers / 4)` clamped to 1..4, which is 4 with the fixed 16-worker hint; explicit hard ceiling: `min(16, workers)`). Logical concurrency never increases |
| `TOFU_STORAGE_PG_READ_POOL` / `TOFU_STORAGE_PG_WRITE_POOL` | PostgreSQL idle read/write reuse hints (32/16); active connections start on demand, with no local pool quota or 80% server-budget admission rule |
| `TOFU_STORAGE_MIN_FREE_BYTES` | Data-filesystem startup reserve (personal probe: 1% of volume, clamped to 256 MiB..2 GiB) |
| `TOFU_STORAGE_RECOVERY_COPY_BUDGET_MIB` | Total admitted SQLite recovery-copy footprint on one volume (personal: 50% of launch-probed data volume, clamped to 4..512 GiB; probe-failure fallback: 64 GiB; distributed: 1 TiB; explicit hard ceiling: 8 TiB). A same-filesystem fastpath may atomically replace older verified backups after the new hard-linked point is fully verified; rollback points never rotate automatically |
| `TOFU_STORAGE_SQLITE_BACKUP_TIMEOUT_SECONDS` | Full verified-backup deadline derived from the same copy budget (personal default: 1,800..21,600 s; probe-failure fallback: 5,896 s; explicit hard ceiling: 86,400 s) |
| `TOFU_STORAGE_FASTPATH_WAL_REBASE_MAX_MIB` | Admission watermark for each local/durable WAL before a full fastpath shadow rebase. The effective trigger is one quarter of authority bytes with a 64 MiB floor, capped per WAL at 2% of launch-time free disk and 16 GiB (probe-failure fallback: 512 MiB; distributed: 16 GiB; explicit maximum: 16 GiB). Shipper startup rechecks both the local-front and durable-shadow volumes and uses the smaller 2% envelope, so the two-WAL trigger envelope is at most 4% of observed free space. At the first physical commit at/above the watermark, later transactions receive retryable `database_busy` before `BEGIN` until the shipper's raw checkpoint creates headroom; one already-started bounded commit segment remains atomic. Image-plus-tail publication keeps its separate capacity check; lower overrides trade disk headroom for more database-sized sequential copies and earlier pressure |
| `TOFU_RUN_PYTHON_CACHE=auto|1|0` / `TOFU_RUN_PYTHON_CACHE_TTL_DAYS` | Auto-select repeat-heavy network-workspace Python bytecode caching, force it for experiments, or disable it; days an unused namespace is kept (default 7). There is no size quota; see `docs/modules/infra_runtime.md` |
| `TOFU_SERVER_PYTHON_CACHE=auto|1|0` / `TOFU_SERVER_PYTHON_CACHE_DIR` | Let the stdlib lifecycle manager select, force, disable, or relocate its project/interpreter-scoped host-local server bytecode cache, which the commands the worker runs share. There is no size quota: only bytecode nothing can use is removed (`docs/modules/infra_runtime.md`). An existing `PYTHONPYCACHEPREFIX` or `PYTHONDONTWRITEBYTECODE` wins |
| `TOFU_RUNTIME_REPLICA=auto|on|off` | Run the managed worker from a verified local copy of its Python environment when that environment lives on a network/FUSE volume (`auto`: only onto a local root at least 3x faster; `on`: skip the speed comparison). Copies build in the background after the worker is ready and are never install targets; see `docs/modules/infra_runtime.md` |
| `TOFU_LOCAL_DIR` | One private local directory for the placements (`runtime-replicas/`, `native-builds/`, `indexes/`, `workspaces/`, `lanes/`); otherwise the local scratch disk (`/tmp` when it is its own local disk that no age cleaner reaches), then `XDG_CACHE_HOME`/`XDG_STATE_HOME`, then the home directory, are tried; see `docs/RESOURCE_CONTROL.md`, "Local scratch disk" |
| `TOFU_TOKEN_COUNT_CACHE_CAPACITY` | Digest-only repeated-text token-count entries (personal probe: 64..512 in normal profiles; distributed: 1,024; hard ceiling: 4,096) |
| `TOFU_USAGE_CACHE_CAPACITY` | Recent provider-reported prompt counts per owner and serving model, which anchor serving-unit admission (personal probe: 128..2,048; 8 GiB reference: 256; probe-failure fallback: 128; distributed: 4,096; hard ceiling: 8,192). Each entry keeps only its request's content-free ledger (about 40 bytes per message) and never expires by age; capacity eviction safely falls back to the measured cold bound and memory-pressure relief may clear the reconstructible working set. |
| `TOFU_RATE_LIMIT_MEMORY_BUCKET_CAPACITY` | Legacy process-local exact sliding-window endpoint/client buckets (personal probe: 512..4,096; 8 GiB reference: 1,024; probe-failure fallback: 512; distributed: 4,096; hard ceiling: 16,384). The endpoint/client store derives a second envelope of at most 128 timestamps per configured bucket, capped at 1,048,576 total; the legacy counter utility reclaims LRU state. Credential spending state has no count-based eviction; this setting does not limit HTTP throughput. Sidecar-backed endpoint/client counters ignore this knob. |
| `TOFU_TOOL_SEARCH_TERM_CACHE_CAPACITY` | Process-wide short-text tokenization working set for Tool Search (personal probe: 512..4,096 entries; 8 GiB reference: 1,024; probe-failure fallback: 512; distributed: 4,096; hard ceiling: 16,384). Inputs above 1,024 characters remain fully searchable but bypass the cache, so the entry limit is also a bounded text-residency budget. The same launch signal derives MCP pre-request catalog indexes (4 lean, 8 at 8 GiB, 32 distributed/hard ceiling) and 24-hour sticky selection states (1,024 lean, 2,048 at 8 GiB, 4,096 distributed/hard ceiling); no separate knobs can multiply this resident budget. Capacity resolves once per process, and an already materialized positive value is clamped without repeating the unused launch probe. Sticky TTL uses a process-monotonic LRU prefix, so live-state cleanup is independent of wall-clock corrections and does not scan the whole state budget. |
| `TOFU_TOOL_RESULT_CACHE_CAPACITY` | Per-task FIFO of reusable and streaming-prefetched execution receipts (personal probe: 64..256 entries; 8 GiB reference: 128; probe-failure fallback: 64; distributed: 512; hard ceiling: 1,024). Pressure evicts the oldest optimization receipt for safe live re-execution; terminal settlement releases the whole cache before the remaining hot task TTL. |
| `TOFU_MEMORY_METADATA_CACHE_CAPACITY` / `TOFU_MEMORY_METADATA_CACHE_MAX_MIB` | Process-wide parsed-frontmatter LRU for body-free memory summary lists, bounded by both entry count and estimated retained bytes (personal probe: 512..4,096 entries / 4..32 MiB; 8 GiB reference: 2,048 / 16 MiB; probe-failure fallback: 512 / 4 MiB; distributed: 8,192 / 64 MiB; hard ceilings: 16,384 / 128 MiB). Exact file fingerprints invalidate edits; body, provenance, eligibility, and authorization are never cached. |
| `TOFU_PAPER_QA_SOURCE_CACHE_CAPACITY` | Process-wide TTL/LRU of owner-scoped parsed-paper sources used by repeat Q&A starts (personal probe: 1..8 entries; 8 GiB reference: 2; probe-failure fallback: 1; distributed: 8; hard ceiling: 32). Every entry is independently capped at 1,000,000 characters, expires after 600 seconds, is cleared by memory-pressure relief, and is re-authorized with a body-free owner lookup before reuse. |
`TOFU_PAPER_{REPORT,QA,DEEPEN,INSIGHT,RECOMMEND}_AGENT_TOKEN_BUDGET`, `TOFU_PAPER_{…}_AGENT_DISPATCH_BUDGET` and `TOFU_RESEARCH_{SURVEY,IDEATE}_{TOKEN,DISPATCH}_BUDGET` are retired. Paper and auto-research stages have no default spend or dispatch envelope: nothing trims the model's tools to force an ending, because a tool-less round invites the model to print a tool call as prose that then reads as a finished answer. Each run is bounded by the shared no-progress breaker, the user's Stop, and the provider's own context window; the reported `agentUsageV1` cost is how spending stays visible. A caller that still declares a cumulative envelope through a research action's `logical_budget` is refused with a typed `PaperAgentBudgetExceeded` before the next paid request instead of continuing with reduced authority.
| `TOFU_TRANSLATE_CACHE_MAX_MIB` | Whole on-disk translation-result cache ceiling, divided exactly across 256 hash shards (personal probe: 32..512 MiB; probe-failure fallback: 128 MiB; distributed: 1,024 MiB; hard ceiling: 4,096 MiB) |
| `TOFU_TRANSLATE_MAX_429_ATTEMPTS` | Actual upstream rate-limit-class responses allowed per optional translation dispatch (fixed: personal 8, distributed 16; hard ceiling: 64); capacity polling does not count and interactive agent dispatch is unchanged |
| `TOFU_TRANSLATE_WORKERS` | Idle thread reuse hint for the shared translation lane (fixed: 16). Independent background, attended-send and incremental provider calls start on demand without active/waiting count quotas. Actual provider errors, cancellation and request deadlines retain their own behavior. |
| `TOFU_TRANSLATE_WORKER_IDLE_SECONDS` | Quiet window before shared translation workers retire and recreate lazily (personal: 60 s; distributed: 600 s; `0` keeps reusable idle workers resident; excess demand carriers retire immediately; hard ceiling: 86,400 s) |
| `TOFU_PDF_PROCESSES` | Idle parser-process reuse hint (fixed: 4). Independent PDFs acquire a one-worker process on demand. A caller timeout retains exact unfinished-work ownership until the submitted Future settles. Broken/submission work never triggers a duplicate inline parse; only construction failure before publication may fall back once. |
| `TOFU_PDF_PARSE_TIMEOUT` | Optional classic PDF caller wait in seconds: unset or `0` has no private cutoff; positive values are exact, with no launch-derived default or upper clamp. An explicit caller timeout also applies; unfinished work retains ownership until settlement. |
| `TOFU_PDF_VLM_TASK_WORKERS` | Idle coordinator reuse hint (fixed: 4). Whole-PDF tasks start independently on demand. Same-task identity, actual thread-start rollback, owner cancellation and parser policy remain enforced. Fresh terminal results remain available for their 30-minute retrieval TTL without count eviction. |
| `TOFU_PDF_VLM_CALL_WORKERS` / `PDF_VLM_MAX_WORKERS` | Idle thread reuse hints (fixed: 8; `PDF_VLM_MAX_WORKERS` defaults to the same value); independent page batches start on demand. Every page is eligible unless the caller explicitly supplies a page budget. Each document renders in an independent owned child; JPEG results use one anonymous spool, closed after the child and all model batches join. |
| `TOFU_PDF_VLM_TASK_TIMEOUT_SECONDS` / `TOFU_PDF_VLM_MAX_429_ATTEMPTS` | Whole-job deadline and actual upstream rate-limit responses allowed per page-batch call (fixed: 14,400 s in both modes / 8 personal, 16 distributed attempts; explicit ranges: 60..86,400 s / 1..64) |
| `TOFU_PDF_VLM_WORKER_IDLE_SECONDS` | Quiet window before whole-PDF worker threads retire and recreate lazily (personal: 60 s; distributed: 600 s; `0` keeps reusable idle workers resident; excess demand carriers retire immediately; hard ceiling: 86,400 s) |
| `TOFU_KNOWLEDGE_MAX_TEXT_CHARS` / `TOFU_KNOWLEDGE_MAX_ASSET_BYTES` / `TOFU_KNOWLEDGE_MAX_IMAGE_PIXELS` | Retained Knowledge text and individual image validation: defaults 12,000,000 chars, 25 MiB/asset and 40 million pixels; maxima 50,000,000 chars, 100 MiB/asset and 100 million pixels. OCR/visual-page, asset-count and aggregate-byte knobs are retired. Every visual page is traversed into an owned file spool; pipeline OCR stops at the text budget, not a resource page count. Explicit OCR ranges remain supported. Validation through atomic publication keeps one unfinished-work lease, not a count quota. |
| `TOFU_KNOWLEDGE_ENRICH_WORKERS` | Idle worker reuse hint (fixed: 8). Independent opted-in corpus owners start on demand. Each owner turn still claims durable work atomically, checks its runnable vision routes and disposes request-owned model groups. Restart recovery traverses every ordered inventory page; a 512-row page bounds transport, not total owners. |
| `TOFU_KNOWLEDGE_ENRICH_WORKER_IDLE_SECONDS` | Quiet window before knowledge-enrichment workers retire and recreate lazily (personal: 60 s; distributed: 600 s; `0` keeps reusable workers resident; excess idle carriers retire immediately; hard ceiling: 86,400 s) |
| `TOFU_SWARM_MAX_PARALLEL` | Idle thread reuse hint (fixed: 8). Ready children start on demand regardless of this value; waves and sessions have no agent-count ceiling. |
| `TOFU_SWARM_MAX_RETRIES` | Automatic retries per child (fixed: personal 1, distributed 2; explicit hard ceiling 4; zero disables retries). |
| `TOFU_SWARM_SESSION_CAPACITY` | Terminal-session memory-cache target. Live/recovering sessions can exceed it and are never refused or evicted to satisfy this target. |
| `TOFU_SWARM_MAX_429_ATTEMPTS` | Bounded upstream-attempt budget for one detached SubAgent dispatch call (default: 120; range: 1..4096). A saturated credential fails the round instead of cycling a 429 wall for hours |
| Swarm output logs | Optional Swarm output logs cap at 2 MiB including resumed bytes and buffer at most 16 KiB; canonical transcripts retain ordinary durability. See [execution contracts](TASK_EXECUTION_MODES.md#child-event-publication). |

Removed variables `TOFU_DB_BACKEND`, `TOFU_REQUIRE_PG`, and
`TOFU_REPLICA_RING` fail startup instead of selecting a compatibility path.

---

## Docker

```bash
git clone https://github.com/rangehow/ToFu.git && cd ToFu
docker compose up -d
docker compose ps
```

Wait until `docker compose ps` reports the `tofu` service healthy, then open
<http://localhost:15000>. If it does not become healthy, run
`docker compose logs --tail=200 tofu` for the startup cause.

On a fresh personal instance the first browser page asks you to create the
owner account with an email and password. That account is stored as a PBKDF2
verifier in the data directory (`config/owner_auth.json`, mode `0600`); the
browser receives an HttpOnly session cookie after signing in. Complete this
setup before exposing the port to a LAN or the public internet: while no owner
password exists, the first same-origin visitor can claim the instance. After
setup, every non-loopback browser must sign in, and the setup form closes
permanently. If you delete the verifier file to reset the password, you re-open
first-run setup with the same exposure.

The personal Compose image builds the application with `make build-native`.
Its entrypoint prepares the mounted data layout, then starts TofuDB or the
configured storage authority, the resident and HTTP through the Rust manager.
Compose checks application readiness with `/api/ready`. On container shutdown,
the manager drains and reaps the processes for that project.

Compose publishes port 15000 on host loopback (`127.0.0.1`) by default. Docker
bridge NAT makes a request from the host browser look non-loopback inside the
container, so the Compose profile explicitly admits those bridge peers in
personal `open` mode while the host publication remains local-only. Do not
change the published address to `0.0.0.0` in open mode. For LAN, reverse-proxy,
or public access, first put `TOFU_AUTH_MODE=private` in `.env`, start once, and
explicitly recover the one-shot URL (the credential is intentionally redacted
from general logs):

```bash
docker compose exec tofu tofu ctl login-url
```

Open that URL once to install the browser cookie; only then deliberately change
the host-side port binding. `login-url` reads the mode and token from their
canonical stores, rejects broad token-file permissions and stale/revoked
tokens, and shows the credential only because the operator explicitly asked.

All data persists in named Docker volumes. No flags are needed. For production
SQLite recovery snapshots, put an absolute host/NAS path in the mount-source
variable (the directory must already be writable by Docker):

```bash
TOFU_BACKUP_VOLUME=/mnt/remote-backup/tofu docker compose up -d
```

Compose mounts that source at `/app/data/backups` and configures automatic
SQLite snapshots to use it. The default `tofu-backups` volume is convenient
but normally remains on the same host and is not disaster recovery.

The checked-in Compose service builds the current checkout; it does not use a
published image by default. Upgrade it with:

```bash
git pull --ff-only
docker compose up -d --build
docker compose ps
```

If the fast-forward pull refuses local changes, resolve or preserve those
changes explicitly; do not treat `docker compose pull` as a successful source
upgrade.

The Dockerfile has two non-root final targets. `api` excludes the browser and
database-server toolchains. `worker` adds Playwright/Chromium; Compose targets
it because the personal `all` process combines serving and worker features.

## Desktop clients

See [desktop clients](DESKTOP_CLIENTS.md) for Linux bundle menu/login integration,
transactional publication and the Agent's Windows/Linux/macOS login startup.

Browser HTTP polls, connected devices, long-poll waiters and browser leases no
longer have local count/rate admission quotas. `TOFU_BROWSER_POLL_MAX_INFLIGHT`,
`TOFU_BROWSER_POLL_MAX_WAITERS` and `TOFU_BROWSER_SESSION_LEASE_CAPACITY` are
retired. `TOFU_BROWSER_CLIENT_REGISTRY_CAPACITY` now sizes only reconstructible
route/tab affinity metadata; it cannot reject connected devices. Body and wire
frame limits, credential authentication and current protocol checks remain.

Browser extension 5.7.1 creates temporary pages, captures and debugger resources
on demand. Reload the unpacked extension to load the updated worker. Browser
file-transfer counts have no local owner/process quota; staging cache targets
reclaim eligible old artifacts without reserving hypothetical maximum growth
or refusing fresh work. Real chunk writes still preserve live disk headroom.

`TOFU_MCP_OWNER_BRIDGE_CAPACITY` is retired. Owner-scoped MCP bridges retain
their own transport generations without evicting or refusing other owners.
Custom-tool environment and client-handoff counts have no local admission quota;
definition count is unlimited by default (`max_tools=0`), with explicit positive
caller choices still honored. Terminal settlement owns handle cleanup.

`TOFU_PAPER_BUILD_RETAINED_MAX_MIB` is retired. Durable paper artifacts, saved
identities, conversation associations and read leases have no aggregate admission
quota. Actual write/digest/owner failures remain errors, and reconstructible
compile caches retain their separate byte budget and protected leases.

### Explicit private GLIBC for verification

Problem: the selected Python can start on an old host while a native extension requires newer GLIBC symbols. Decision: `scripts/` runs the selected interpreter with a matched, already-installed trusted x86-64 Linux loader/libc pair and an explicit library path. It does not install packages, replace system libc or change the application/backend lifecycle. The runtime is supplied explicitly; the helper neither downloads nor infers it. Alternative: replacing host `/lib` changes unrelated running services; changing storage backend hides the original failure.

Example (replace the runtime directory with your installed runtime):

> Historical Python verification command (retired 2026-12-04).
> Use the owning crate's `cargo test` command from `PACKAGE_MAP.md`.

On the GLIBC 2.17 verification host, the private process reports GLIBC 2.36, loads cryptography 50 and completes its encrypt/decrypt probe. The previously blocked metrics-route suite passes (7 cases), as do 22 combined route/delivery-profile/benchmark cases. This validates the chosen process, not a system-wide upgrade. Child processes need their own compatible loader selection; the helper does not rewrite their interpreters.
