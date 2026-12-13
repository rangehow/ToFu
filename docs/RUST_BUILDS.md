# Rust builds run locally

Run `make -k test-full` from a source checkout to run the unified workspace,
continuing after an individual target fails.
Run `make contracts-check test-frontend` with the locked Node dependencies
and Chromium available to verify generated HTTP metadata, browser tests and
the production Vite graph. `make -k test-all` runs those checks along with the
Rust suites and TypeScript SDK. `make test-visual` builds a production Vite
bundle and verifies that it starts in Chromium before publication. The
Chromium canary checks application readiness and the conversation and folder
startup requests. The Cargo commands use committed lockfiles and
offline resolution. On a fresh runner, hydrate the unified workspace with
`cargo fetch --locked` first. `make check-rust-locks`, also run by
`make test-full`, verifies the single committed root `Cargo.lock` for the local
host offline and rejects any per-crate lockfile. `make architecture-check`
reads `cargo metadata` and rejects normal-dependency cycles, a normal
`tofu-db` client edge, and reverse dependencies from the contract/tooling
leaf layers. CI runs the unified workspace in parallel buckets; the split is
the workflow, not a second crate list.

All Rust `Makefile` and CI test suites run via `tofu-xtask test-parallel`,
which streams library unit tests onto worker threads as soon as Cargo links
them, streams integration/bin test executables as soon as their owning crate's
declared `[[bin]]` targets link (via `cargo metadata --no-deps`, so library-only
crates never wait for the full `--no-run` phase), orders runnable binaries by
Graham LPT using evict-only `target/.tofu-test-timings.json`, budgets libtest
worker threads dynamically from `available_parallelism()` (`--test-threads=<alloc>`
unless overridden by `--test-threads` or `RUST_TEST_THREADS`) so wide suites
never oversubscribe while tail binaries saturate all cores, pipelines
feature-isolated `--then` groups (so `tofu-db` compiles/runs overlapped with
`--workspace --exclude tofu-db` while eliminating per-crate Cargo
feature-unification recompilations), and places ephemeral test scratch under a
private Linux `tmpfs` directory (`$XDG_RUNTIME_DIR` when mounted read-write
`tmpfs` outside `/dev`, otherwise `/dev/shm`) while keeping `CARGO_TARGET_DIR`
on disk and automatically splitting `tofu-db::lib`'s `fastpath::` suite onto
the caller's real-disk `$TMPDIR` (because native fastpath rejects `tmpfs` by
design) and keeping `native_routes_wave5` off `/dev/*` when falling back to
`/dev/shm`.

For change-scoped behavioral verification, run `make test-behavior`
(`tofu-xtask test-behavior [--base <ref>] [--files a,b] [--plan] [--json]
[--include-dependents|--direct-only] [-- <libtest args>]`, owned by
`packages/tofu-xtask/src/test_behavior.rs`). It maps changed paths through the
exact `cargo metadata` package graph (with target-level integration precision
such as `packages/<crate>/tests/<target>.rs`), contract rules, frontend surface
rules (`scripts/check_frontend_parallel.mjs` + `vitest run --related`), deploy
and Node gates, docs gates, and the TypeScript SDK, executing every affected
track concurrently across available cores.

For automated agent live verification and zero-friction local shipping, use
`make verify-live` and `make ship` (owned by `packages/tofu-xtask/src/ship.rs`):

- **Problem**: Agents repeatedly shelved post-restart testing because local
  deploys compiled all 4 runtime binaries unconditionally, `make deploy-frontend`
  rebuilt `static/vite` without updating the release slot's frontend attestation
  (marking `/api/health` degraded as `frontend-bundle-mismatch`), `make status`
  emitted contradictory deploy/reverify guidance when an earlier slot had failed
  and `HEAD` moved on, and worktree agents had no isolated way to verify live
  HTTP routes + real process restart without disturbing port 15000.
- **Decision**:
  1. `make verify-live` (`tofu-xtask verify-live [--probe SPEC]... [--verify-cmd CMD]... [--json]`)
     compiles `tofu-server` incrementally, asserts/builds `static/vite`, spawns an
     isolated `tofu-server serve` on an ephemeral loopback port (`127.0.0.1:0`) with
     isolated data directory, runs `scripts/smoke_server.sh` + declarative HTTP
     probes + custom verify commands, executes a real `SIGTERM` restart continuity
     check on the same data directory (verifying a new `bootId`), and cleans up via
     RAII drop guards.
  2. `make ship` (`tofu-xtask ship [--plan] [--probe SPEC]... [--verify-cmd CMD]... [--json]`)
     reuses `test_behavior::WorkspaceGraph` to compute the exact minimal build set
     against the running release (`no-op`, `reverify-only`, zero-downtime
     `frontend-only` with `deploy_receipt.sh frontend` hash-chained attestation,
     targeted `incremental` reusing untouched published binaries, or `full`),
     uses persistent deploy scratch (`data/scratch/ship/`), runs post-restart smoke
     + probes + verify commands with automatic rollback on failure, and emits a
     machine-readable verdict.
- **Alternatives considered**: Adding more flags and heuristics to the 6,600+ lines
  of Bash deploy scripts (compounds shell quoting fragility and cannot share the
  Cargo package graph); disabling frontend bundle attestation on `/api/health`
  (weakens provenance instead of properly attesting zero-downtime frontend refreshes).

Root `Cargo.toml` sets `[profile.release]` to `opt-level = 3`,
`codegen-units = 256`, `incremental = true`, `lto = false`, and
`strip = "symbols"` while keeping `[profile.dist]` (`codegen-units = 1`,
`lto = "thin"`) unchanged for distribution artifacts:

- **Problem**: `[profile.release]` previously pinned `codegen-units = 16`,
  forcing rustc to serialize incremental LLVM codegen into 16 coarse partitions
  and slowing local restart/deploy incremental rebuilds (`19.85s` incremental
  on `tofu-project`).
- **Decision**: Raise `[profile.release]` `codegen-units` to `256` (matching
  rustc's incremental CGU granularity) while keeping `opt-level = 3` and
  `incremental = true`. Empirically measured on `tofu-project` (96-core EPYC):
  incremental rebuild dropped from `19.85s` to `7.08s` (`2.80x` faster) with
  unchanged cold build time (`65.53s` vs `65.90s`).
- **Alternatives considered**: Lowering `opt-level` to `2` (benchmarked slower
  incrementally at `8.13s` than `opt-level = 3` at `7.08s`); switching `[profile.dist]`
  (rejected to preserve release distribution binary optimization).

Root `Cargo.toml` sets `[profile.dev]` and `[profile.test]` to
`debug = "line-tables-only"` for workspace crates (retaining full `file:line`
backtraces) and `debug = 0, opt-level = 2` for third-party dependencies
(`[profile.dev.package."*"]` / `[profile.test.package."*"]`) so heavy codecs
and crypto/SQLite crates compile once, share one target cache across `dev` and
`test`, and avoid `opt-level = 0` test bottlenecks without changing `RUSTFLAGS`
or introducing custom linkers (`ld.gold --threads` was benchmarked slower than
default `ld.bfd` under Cargo's parallel linker fan-out because of thread
oversubscription). `tofu-xtask contracts` formats generated Rust outputs
concurrently via `rustfmt_outputs` / `rustfmt_all`, and
`packages/tofu-db/build.rs` emits `cargo:rerun-if-changed` for `.cargo` only
when that directory exists so repeated `cargo test` commands do not spuriously
recompile `tofu-db` and downstream crates. This setting belongs to the test
harness.
`make test-server` and `test-parallel --with-server-test-authority` build or
reuse the standalone TofuDB fixture from the current checkout and verify the
crate manifest in Cargo’s executable report.
All `tofu-xtask` commands resolve the checkout from the invocation directory
or an explicit `--root DIR`. Shared Cargo targets can reuse the tool across
worktrees. A supplied
`TOFUDB_CERTIFICATION_BIN` selects the artifact for a pinned certification run.
The front-host readiness test builds a private shell fixture and checks both
missing and present entry assets. The frontend target checks the real Vite
bundle separately.

The CLI Chromium and integration tests create executable fixtures in helper
processes. A concurrent test fork cannot inherit a writable descriptor from
those helpers and block the native probe or delegation from starting.
The CLI's Wasmtime repair holds the manager's flock lease through publication
and releases it explicitly when the repair scope ends. The lock test keeps
an inherited-equivalent descriptor open across that release and verifies
that a new repair can acquire the lease while its own competitors remain
excluded.
The front-host Turn fixture exercises retained legacy projections through
Rust and checks that every route in the fixture stays on the native host.
The composed server fixture closes its in-process storage listener at the end
of each case. Subsequent cases do not inherit those blocked accept threads.
The SQLite fault relay forwards idle upstream socket closure to the client.
The Worker can discard the closed connection before its next storage read,
including when it takes over an expired claim. Pausing requests and dropping
a committed reply still happen at the frame boundary.
The paid Research proposal and model-based timer checks use the same one-shot
chat transport. The caller retains the domain's durable billing and outcome
state. Research's HTTP fixture advertises a deployment output limit above the
draft's budget and checks the provider request carries the amount reserved by
the server.
The paid Research client-tool fixture uses the process fixture deadline
for durable terminal events. Individual HTTP polls keep their request
deadline. The workspace cancellation fixture waits for the inherited lock
to release when the cancelled group finishes exiting.
The TofuDB background-drain test seeds its 11,999-row backlog in transactions sized by
the native overlay envelope. It verifies the backlog size, drain progress and retained rows
with the real storage engine.

The Docker build pins the Rust toolchain and builds the note registry in
the Rust stage. The frontend stage installs locked Node dependencies and
Chromium, then runs the same Vite build and Chromium canary.

The Python wrappers and parity oracles described below were retired on
2026-12-04. The current process and storage recovery tests are exposed by
`make test-chaos`; the HTTP and SSE suites are exposed by `make test-api`.
The native DAG HTTP fixture keeps its loopback provider available while it
observes each Worker completion and the Coordinator wake. It checks two Worker
requests, one Coordinator request and both durable Worker outcomes.
The Coordinator Board fixture observes each model round's tool receipt before
waiting for the next one. If progress stops, the failure names the last
receipt so a stalled round can be distinguished from several slow rounds.
When replaying a pinned `storage_backed_route` executable, set
`TOFU_SERVER_CERTIFICATION_BIN` to the frozen `tofu-server` path alongside the
existing `TOFUDB_CERTIFICATION_BIN` and `TOFU_MCP_CERTIFICATION_BIN` inputs.
Record the executables' hashes before and after the run. Browser certification
fixtures pin the discovered managed Chromium in their scratch cache before
starting servers with isolated home directories.

The owning crates define the executable specifications. The source-bound local
runner lives in `packages/tofu-xtask/src/native_proof.rs`.

## Decision and ordinary verification

On 2026-11-27 the owner decided: “我们Rust不要采用远端构建了，以后就本地构建就好了。”
Run `cargo build`, `test`, `check`, `clippy`, and `fmt` on the local host in
the crate's own directory, using the task's authorized checkout. The old
mandatory Hope/DolphinFS placement and remote rerun requirement are revoked.
For reproducible verification use the crate's lockfile; where network use is
not authorized, also pass `--offline` and report missing dependencies rather
than fetching them:

```sh
cd packages/tofu-contracts
cargo test --locked --offline --test api_contract operations_match_the_endpoint_index
cargo fmt --check
```

This runs a small test, not a full suite or a deployment certificate. Do not
remove or clean user target directories, caches or data. A local Cargo command
executes trusted build scripts, tests and plugins with the caller's permissions;
it is not an OS, network or credential sandbox. Continue to respect existing
storage, authentication, and test isolation requirements.

The front host's `audit_endpoint_coverage_inventory` checks ownership against
`contracts/api_endpoint_index_v1.json` using a mock store and synthetic
requests. It reports the observed HTTP status counts and lists fixture requests
that return a 5xx response. A panic in the fixture record store invalidates
the response counts. FrontHost mounts the two conversation streams
outside this fixture. End-to-end coverage comes from authorized HTTP cases
that exercise the real resident and selected storage authority.
Checkpoint HTTP fixtures wait for the resident's `execution.ready` event
and matching process state before timing guidance or continuation.

## Source-bound local verification

Run `make test-source-bound` in a clean checkout after committing the changes.
The runner exports the exact Git commit with `git archive` and builds into an
isolated target directory under `TMPDIR` with the committed Cargo lockfiles.
It hashes the binary and the test executables before and after running them.
Each suite prints a JSON receipt with its commit, tree, source archive and
executable SHA-256 values, test exit status and elapsed time. The command
fails if a test fails, a binary changes or the source checkout is dirty.

`engine-wire` exercises the production `tofu-engine parity` process against
the retained byte-exact engine corpus. `sql-wire` runs the SQL authority
loopback PostgreSQL wire suite and SQLite maintenance CLI process tests.
The runner works locally with the host’s permissions and uses the existing
Cargo registry cache. Process recovery remains covered by `make test-chaos`.
Keep the earlier Python and remote receipts as historical evidence.

## Historical remote design (superseded 2026-11-27)

The following sections describe the former implementation and measurements;
they are historical evidence, not the current entry point or an available
remote service.

1. The queue is checked against the owner's Hope queue policy
   (`packages/tofu-core-rs/src/tools_catalog/`, the file named by
   `TOFU_HOPE_QUEUE_POLICY`, project = the repository root) before anything is
   written. The `hope` CLI it calls is also the policy-guarded shim on PATH.
2. On DolphinFS, under the repository's Git common directory
   (`<repo>/.git/tofu-remote-cargo/`, never versioned, shared by every
   worktree), it writes:
   - `jobs/<id>/src.tar.zst`: the snapshot (`tar | zstd -1`, 14.3k files,
     125 MiB, written in 0.9 s; the job directory is removed when the run
     ends, and a later run removes directories whose wrapper on this host died);
   - `packs/toolchain--<key>.tar.zst`: the sysroot `rustc --print sysroot`
     reports in the crate directory (rustup overrides respected), keyed by that
     path and `rustc -vV`; 446 MB, built once per toolchain;
   - `packs/registry--<key>.tar.zst`: `CARGO_HOME/registry/{index,cache}` and
     `config.toml`, keyed by their listing; 105 MB, rebuilt when the registry
     gains crates.
   A new pack replaces the older pack of its kind.
3. It submits one `ml-easy-job` (`hope run`) to the CPU queue. The job unpacks
   snapshot, toolchain and registry on the node's own disk at the fixed
   `/tmp/tofu-remote-cargo`, extracts the newest dependency seed of its family,
   runs `cargo` with `CARGO_HOME`, `RUSTC`, `RUSTDOC` and `CARGO_TARGET_DIR` on
   that disk, appends output to `jobs/<id>/log` and publishes `jobs/<id>/rc`
   (status and final log size; the wrapper reads the log up to that size,
   because the rename of `rc` can reach this DolphinFS client before the log's
   last bytes do).
4. Only `CARGO_*` and `RUST*` variables of the caller reach cargo, except the
   ones the job owns (`CARGO_HOME`, `CARGO_TARGET_DIR`, `RUSTC`, `RUSTDOC`,
   `RUSTC_WRAPPER`, `RUSTUP_*`). Other variables (`TOFU_DB_*` included) are the
   node's; the engine's specifications pin each knob they depend on
   (`packages/tofu-db/AGENTS.md`).

### Shared build output: one dependency seed per crate family

The target directory lives on the node and goes with the job. A successful run
publishes `seeds/<crate>--<subcommand>--<profile>--<key>.tar.zst` (its target
without `incremental/`), where the key covers the lockfile, the toolchain and
the forwarded environment; it replaces the family's older seed. The next run of
that family extracts it before cargo starts.

A seed records the sources it was built from: `target/.tofu-sources.sha256`
(`sha256sum` format) and `target/.tofu-sources.paths` (the sorted snapshot path
list). The snapshot still unpacks with extraction-time mtimes (`tar -m`), so
before cargo runs each file whose content still matches the seed is set back to
2000-01-01, and a directory is set back only when the snapshot's path set is
identical to the recorded one, so directory-scoped `rerun-if-changed` still
sees added or removed files. Cargo then rebuilds exactly the units whose inputs
differ — byte equality, which is stricter than the mtime order a local build
trusts — while unchanged workspace crates and registry dependencies keep their
artifacts. A seed published before this manifest existed republishes once on
the next run of its family; a family whose inputs never change does not
republish.

Files on DolphinFS: one seed per family, two packs, and three files per running
job; nothing per crate compiled. Measured: tofu-contracts seed 99 MB,
tofu-core-rs seed (with the tofu-db dependency graph) 328 MB.

### Queue and job size

`root.shxs_training_cluster.your-user.autoresearch_cpu`, 16 vcores and
64 GiB per job. The queue sits beside this host's DolphinFS pool (sh02/shxs).
The first design used `hlsc ... omni_production` (the compute patrol's queue):
from there rustc read the toolchain and registry through FUSE at about 21 ms a
request and took 5 min 24 s for 12 small crates that compile in about 1 min
here, and writing a 130 MB seed back ran at about 0.3 MB/s for 7 min before
the job was stopped. The job size is the remote container's request, a fixed
property of the Hope job; it sizes nothing on the pod and limits no local work
(design principle 3).

Capacity is the queue's: `autoresearch_cpu` has 160 vcores, of which three
long-lived 40-vcore debug machines held 120 on 2026-11-18 and 2026-11-19, so
about two builds run at once and the rest wait in Hope's queue (not on the
pod). Container start took 45 s to 8.5 min; on 2026-11-19 a submitted job waited
57 s and 98 s for a free node in two samples, which is the largest single part
of a run. `arl_cpu_job` (800 vcores, 668 free) and
`agentic_cpu_job` (1200, 358 free) are in the same cluster but belong to other
teams; moving there needs the owner's decision.

## Verification (2026-11-18)

| crate | local (`cargo test --offline`, pod) | remote | test names and results |
|---|---|---|---|
| packages/tofu-contracts | 1 min 05 s build, 6 tests ok | cold 58.8 s / seeded 56.5 s build, 6 tests ok | identical (6/6), same test-binary hashes |
| packages/tofu-core-rs (+ path dependency tofu-db) | 47-49 s build, 14 tests ok | seeded 44.9 s build, 14 tests ok | identical (14/14) |

End to end the remote run took 135-165 s once a container was free (snapshot
and packs 3.6-4.1 s, unpack on the node 2-4 s). The wrapper used 4.0 CPU-seconds
of the pod (2.32 user + 1.65 sys) where a local cold tofu-core-rs test build
used 118.6 CPU-seconds (94.8 user + 23.8 sys); four concurrent local builds used
about 680.

## Verification (2026-11-19): a reused seed compiles nothing

`cargo test --locked --offline -p tofu-channels-router` (historically run against the retired `tofu-channel-stdio` crate),
the same command twice against the real queue.

| run | snapshot and packs | queue and container | unpack | cargo | total |
|---|---|---|---|---|---|
| cold, publishes the seed | 24.0 s | 2 min 49 s | 3 s | 2.95 s (10 crates) | 3 min 01 s |
| seeded, sources unchanged | 24.5 s | 1 min 38 s | 49 s | 0.09 s (nothing compiled) | 2 min 31 s |

Both runs: 17/17 tests ok. The seeded run reports `15347 of 15380 snapshot files
match the seed`; the 33 differences are files another writer edited between the
two runs, and they are the only inputs cargo treated as new. A crate that
compiles for about 50 s (tofu-contracts, 2026-11-19: 136 s end to end, 57 s of
it compiling, no source change since its seed) now keeps that compile instead
of repeating it.

## Footprint before and after

`python3 scripts/ [--json]` lists every Cargo target
directory under this user's `/tmp/tofu-<uid>-*` placements, `/tmp/*target*`,
`~/.cache/*target*` and the shared checkout's `packages/`, benchmarks/ (retired to git history) and
root, plus `CARGO_HOME/registry` and the rustup home, with files, bytes and the
owning checkout and live cargo/rustc PIDs. DolphinFS bytes are apparent sizes:
its FUSE mount under-reports `st_blocks`.

Directories / files / bytes. Before: 2026-11-18 16:44 (the DolphinFS
packages/tofu-db/target row was measured at 16:55, after the census learned
to recognize targets without Cargo's marker files). After: 17:46, with this
work's own local baselines removed. The remote state directory adds 4 files
(0.98 GB) on DolphinFS: two packs and two seeds.

| where | before | after |
|---|---|---|
| DolphinFS: `CARGO_HOME/registry` | 1 / 37,510 / 0.6 GiB | 1 / 42,296 / 0.8 GiB |
| DolphinFS: rustup toolchains | 1 / 872 / 2.6 GiB | 1 / 872 / 2.6 GiB |
| DolphinFS: shared checkout targets (packages/tofu-db/target) | 1 / 366 / 0.7 GiB | 1 / 366 / 0.7 GiB |
| DolphinFS: `.git/tofu-remote-cargo` | none | 4 files / 0.98 GB |
| local `/tmp`: task checkouts | 27 / 89,014 / 60.2 GiB | 30 / 119,329 / 77.2 GiB |
| local `/tmp`: task scratch (`$TMPDIR`) | 29 / 70,702 / 33.4 GiB | 66 / 190,735 / 100.3 GiB |
| local `/tmp`: lanes | 9 / 42,166 / 30.5 GiB | 9 / 42,166 / 30.5 GiB |
| local `/tmp`: native compiler caches | 2 / 12,007 / 8.1 GiB | 2 / 12,660 / 8.4 GiB |
| agent-chosen (`~/.cache` on `/home`, `/tmp/*target*`) | 4 / 23,688 / 6.3 GiB | 4 / 24,507 / 7.6 GiB |

The largest single target held 8.4k files (13.9k after), not 10^5. During that
hour Workers that had not yet adopted the remote path created 46 new local
targets (153k files, 83 GiB), every one inside a task checkout or its
`$TMPDIR`. The 4,786 new registry files are crates that local builds extracted
into the shared `CARGO_HOME/registry/src` on DolphinFS. Remote jobs extract
into the node's own `CARGO_HOME`, so they add none.

The premise that per-worktree targets fill the DolphinFS file quota does not
hold on this host: task checkouts, lanes and their targets live on the pod's
node-local `/tmp` (an emptyDir on the node's md RAID). The account quota cannot
be read from inside the container (`statvfs` shows the 28 PiB pool with 0
inodes; `getxattr` is unsupported; the bundled `beegfs-ctl` has no management
host), and the account is shared by about 80 users, so its usage and limit
remain unknown; `docs/modules/infra_runtime.md` records the 11:15 EDQUOT
episodes of 2026-11-17 and 2026-11-18.

### Pod ephemeral storage

Read from the Kubernetes API with the pod's service account (2026-11-18): the
`pc` container declares only `cpu: 58` and `memory: 203Gi` (no
`ephemeral-storage` request or limit), and the `pscvn-tmp-root` emptyDir behind
`/tmp` has no `sizeLimit`. Eviction can therefore come only from the node's
disk-pressure threshold on the md RAID (`/tmp`: 5.9 TB, 371 GB used). Remote
builds write nothing to `/tmp` beyond the wrapper's transient staging directory
(two small files); the build output lives on the Hope node.

### Lifecycle of local targets that remain

Task-checkout targets go with the checkout: delivery and discard recycle it
(`task_spares.recycle` runs `git clean -ffdx`) or remove it, and
`task_spares.retire_scratch` removes its `$TMPDIR`. Checked 2026-11-18: of 109
scratch directories, the 3 without a checkout held no target. Lane and native
compiler caches keep their owners ("Filesystem and Git artifact lifecycles" in
`RESOURCE_CONTROL.md`). Targets agents put elsewhere (`~/.cache/tofu-node-target*`,
`/tmp/tofu-front-rs-target`) have no owner Tofu can prove and were left in
place; the remote path makes new ones unnecessary.

## Host CPU throttling

Pod cgroup `cpu.stat` sampled every 10 s, with the host's live `rustc`
count (2026-11-18). Window A: four concurrent local cold `cargo test
--offline` builds of tofu-core-rs, the way Workers build today. Window B: the
same four builds through `remote_cargo`. Other Workers' local builds kept
running in both windows, so B's throttling is theirs.

| | A: 4 local builds | B: 4 remote builds | other time, other Workers' rustc only |
|---|---|---|---|
| duration | 60 s | 425 s (Hope queue waits) | 54 intervals |
| throttled periods | 35 of 604 (5.8%), 35/min | 82 of 4,240 (1.9%), 12/min | 131 of 5,501 (2.4%) |
| throttled time | 128.8 s in 60 s | 308.3 s in 425 s (43.5 s/min) | |
| peak `rustc` on the pod | 59 | 12 (all other Workers') | |
| pod CPU the 4 builds used | about 680 s | 17.9 s (wrappers) | |
| results | 4 x 4 result lines, ok | 4 x 4 result lines, ok | |

The remote builds' share of pod CPU is the wrapper's: 3.2-6.9 CPU-seconds
each (snapshot, packs, polling).

## Historical decision record (superseded)

**Problem.** About 14 Rust Workers ran cargo on the production pod at once.
Cargo's default `-j` follows the CPU count, so concurrent builds oversubscribed
the pod's 58-CPU CFS quota and throttled the server; `nice` does not prevent
throttling. Targets also accumulated per checkout.

**Decision.** Builds and tests run as Hope CPU jobs on a snapshot of the
checkout, with the toolchain, registry and a per-family dependency seed shipped
as single files on DolphinFS and the target on the node. The pod keeps only the
wrapper. No local cap: local work is unchanged when someone does run cargo
locally, and nothing on the pod is sized from its CPU count.

**Alternatives rejected.**
- Running the job against the worktree on DolphinFS: task checkouts and lanes
  are on the pod's node-local `/tmp`, which no Hope node can read; the shared
  checkout's tree on DolphinFS would not hold a Worker's uncommitted edits.
- A Git snapshot commit instead of a tar: writes loose objects for every
  changed file into the shared object store and needs a Git on the node that
  understands this repository's format.
- Reading toolchain and registry in place on DolphinFS: measured 5.4 min for
  12 small crates (per-request FUSE latency on the node).
- One shared `CARGO_TARGET_DIR` on DolphinFS or the pod: it serializes
  concurrent builds on Cargo's lock, workspace crates of different checkouts
  overwrite each other's fingerprints, and on DolphinFS it is exactly the
  unbounded small-file tree the quota counts.
- sccache: not installed here, needs a daemon or storage backend, and does not
  cache the workspace crates that dominate rebuilds.
- A `-j` or CPU cap for local builds: forbidden by "Hardware never limits work".
