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
`scripts/smoke_server.sh`, `install.sh`, `Dockerfile` and
`docker-compose.yml`. They are thin launchers over the Rust binaries; they do
not implement lifecycle policy.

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
entrypoints; `TOFU_MANAGER_BINARY` is the explicit binary override. The server
writes `<data root>/.server.lock`; a second live holder is refused unless
`TOFU_SKIP_LOCK=1`.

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

## Restart

The browser registers and decides a lifecycle approval before requesting a
restart. The front host consumes the approval once and submits the restart to
the loopback `tofu-manager`. The manager owns preparation, replacement and
refusal; the browser retrieves a preparation refusal through the approval
record. Preparation leaves the current server available.

For a Git source installation, the manager selects the committed revision when
the restart begins. A private Git index materializes that revision under
`target/tofu-managed-server`; Cargo prepares a release executable with the
committed lockfile. Source preparation, build and executable validation run
before the shutdown commit point. A refusal stays visible in the restart record
while the old process serves. The launch plan carries the executable digest and
source revision. Once the new PID is ready and runs that digest, one recovery
executable is retained for automatic restarts. Explicit `TOFU_SERVER_BINARY`
pins and installed packages use their selected executable without invoking
Cargo.

Restart preparation reports one `restart preparation:` log line with the
seconds spent in server preparation, storage preflight, frontend preflight,
resident preparation, storage probe, executable verify and state persistence,
plus one `restart drain:` line for worker shutdown. These are the authoritative
stage timings when a restart is slow. Binary SHA-256 values are cached in
`data/manager-binary-fingerprints.json`, keyed by canonical path and complete
file identity; any replacement invalidates the entry.

## Published server releases

A checkout build output is a development artifact. The manager resolves a
published release first:

1. explicit `TOFU_SERVER_BINARY`;
2. `<project>/data/releases/current/tofu-server`;
3. the retained ready build at `target/tofu-managed-server/current`;
4. checkout release/debug outputs;
5. `PATH`.

`scripts/release_server.sh` publishes one immutable directory per executable
digest under `data/releases/<sha256>/`, records `manifest.json`, switches
`current` atomically, restarts the managed worker, waits until `/api/health`
reports the published digest, and runs `scripts/smoke_server.sh`. A digest
mismatch or smoke failure switches back to the previous release. `--require-clean`
refuses a publication from a modified checkout. `--manager <binary>` publishes
the manager too; `supervisor.sh` prefers that published manager over
`target/release` so a concurrent build cannot replace the lifecycle owner.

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
records its exact incarnation. A child is drained by closing the recorded
stdin pipe, then joined; a nonzero exit remains a failed close on retry. The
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
