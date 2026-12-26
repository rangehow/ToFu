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

Test executables launched outside Cargo can inherit the runner's package name
or no name at all. The parallel runner joins artifact IDs to the existing Cargo
metadata and sets `CARGO_PKG_NAME` alongside `CARGO_MANIFEST_DIR` for each test
process. Nested directories such as `host` cannot identify the owning crate.

The parallel runner removes inherited live data, supervisor, and worker routing
from test children without clearing explicit test authorities or Cargo tools.
Git discovery stops at the test scratch boundary, so a temporary non-repository
inside the source checkout cannot silently use the caller's Git state.
It reports each failed binary's output when that binary finishes, rather than
waiting for the last sibling or discarding evidence on a later build failure.
Direct Cargo invocations do not use this runner.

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

The runner closes the queue on every producer exit, including errors while
reading Cargo output. An invocation panic returns its worker allocation and
records a failure under the test label. The thread scope joins all workers
before comparing the outcome count with the number of scheduled invocations.
Missing outcomes fail the run.

For change-scoped behavioral verification, run `make test-behavior`
(`tofu-xtask test-behavior [--base <ref>] [--files a,b] [--plan] [--json]
[--include-dependents|--direct-only] [-- <libtest args>]`, owned by
`packages/tofu-xtask/src/test_behavior.rs`). It maps changed paths through the
exact `cargo metadata` package graph (with target-level integration precision
such as `packages/<crate>/tests/<target>.rs`), contract rules, frontend surface
rules (`scripts/check_frontend_parallel.mjs` + `vitest related --run`), deploy
and Node gates, docs gates, and the TypeScript SDK, executing every affected
track concurrently across available cores. A selected Vitest track requires
the checkout's Vitest executable even when no specs import the changed module.
Changing Vitest or TypeScript configuration, the npm manifest or its lockfile
selects the entire unit suite once. Dependency changes also run the Node
checks. TypeScript and dependency changes include type checking.

For crate source changes the default plan tests the owner and its direct
normal, build, and development dependents. `--direct-only` selects the
owner alone. With `--include-dependents`, or by default for changes to the
`tofu-contracts` crate, the planner follows normal and build dependencies
transitively and adds the direct test consumers of each affected crate.
Development dependencies end a path because Cargo does not export them to
downstream crates. For example, a `tofu-db` source change selects the
`tofu-server` and `tofu-engine-e2e` tests while the ship planner follows
only normal and build edges. Changes under a crate's `tests/` stay within
the owning crate. A known integration test target runs individually, and
shared fixtures select the owner's suite.

The test and ship planners read NUL-delimited Git paths and request both
sides of a move. Parsing display text loses quoted filenames and can drop
the original owner of a renamed source file. A clean test checkout without
an explicit base compares HEAD to its first parent, or to the empty tree
for a root commit. Removed scripts still select dependent gates. Direct
shell and Node invocations use the files that remain in the checkout.
The planner checks directory entries so dangling links still fail their
checks. The Node test runner takes literal filenames, including brackets.
Shared edits can change compilation even if excluded from a Git diff. Ship and
ship-plan therefore materialize the selected commit in a temporary detached Git
checkout for metadata, diff, Vite and Cargo. They never stash shared edits or
fall back to compiling the working tree. Ship uses a separate ship subdirectory
under the Cargo target for runtime builds. Installed node_modules, the delivery
scripts, live slots and supervisor remain checkout-owned; this isolates build
sources, not the operator toolchain. Use verify-live for uncommitted changes.
An unknown running revision requires a full build. An unreadable Git diff
fails planning so that it cannot authorize reuse of stale binaries.

For automated agent live verification and zero-friction local shipping, use
`make verify-live` and `make ship` (owned by `packages/tofu-xtask/src/ship/`):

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
     RAII drop guards. Each server must exit successfully after SIGTERM and emit
     its completed shutdown event without timed-out stages. The verifier reports
     shutdown failures by boot and reaps an unresponsive child before returning
     failure. Startup requires a valid `storage.ready` port, a loopback
     listener, a healthy response from the spawned server PID and a successful
     readiness probe. The verifier distinguishes a startup deadline, a closed
     stdout pipe, an invalid announcement and a child exit. On startup failure
     it reaps the child before reporting the final status and sandbox stderr
     tail, including an unterminated last line.
  2. `make ship` (`tofu-xtask ship [--plan] [--probe SPEC]... [--verify-cmd CMD]... [--json]`)
     reuses `test_behavior::WorkspaceGraph` to compute the exact minimal build set
     against the running release across all 5 runtime roles (`server`, multicall
     `engine`, `sql_authority`, `tofu_db`, `manager`) plus `frontend` (`no-op`,
     `reverify-only`, zero-downtime `frontend-only` with `deploy_receipt.sh frontend`
     hash-chained attestation, targeted `incremental` reusing untouched published
     binaries, or `full`):
     - **Multicall hardlink invariant** (`packages/tofu-xtask/src/ship/planner.rs`,
       `packages/tofu-xtask/src/ship/publish.rs`): because `tofu-server` embeds
       `tofu-engine` and `tofu-mcp-host` via `argv[0]` dispatch
       (`packages/tofu-server/src/bin/tofu_server.rs`) at zero extra link cost,
       whenever `server` is built (`BuildSelection::uses_multicall_engine()`),
       `tofu-engine` and `tofu-mcp-host` are ALWAYS refreshed via 0-byte hardlinks
       to the newly compiled `tofu-server` (never leaving a split stale `tofu-engine`
       from a previous slot), and `build_verify_plan_json` declares the exact
       `multicallLinks` mapping to `scripts/release_build_verify.cjs` without
       passing a contradictory standalone `-p tofu-core-rs --bin tofu-engine`.
     - **First-class `tofu-db` planning & attestation**: `tofu-db` is tracked in
       `RUNTIME_CRATES`, `BuildSelection`, `LiveSnapshot`, `make ship-plan` JSON,
       `build_verify_plan_json`, `build_provenance_json` (`deploy-receipt.json`
       `build.artifacts` role `tofu-db`), and `emit_ship_verdict` (`live.tofuDbSha256`).
       Edits to `packages/tofu-db` or its Cargo dependencies (`tofu-contracts`,
       `tofu-bytes-util`, `tofu-compaction`, `tofu-harness-index`, `tofu-runtime`)
       trigger targeted incremental `tofu-db` rebuilds, byte-binding verification,
       and a mandatory restart (`!plan.build.tofu_db` guards `already_serving`) so
       `tofu-manager` prepares the storage engine. The receipt preserves the
       verified build artifact. Preparation can replace it before startup.
       The live verdict reads the manager's storage digest for the ready native
       service only when the restart record matches the current server PID and
       binary digest. Missing evidence leaves the live digest empty. Hashing
       the build path alone cannot identify a running service.
     - **Active-at-HEAD literal verification** (`scripts/release_build_verify.cjs`):
       Cargo compiles package-root `examples/` and `benches/` as separate
       targets. Their strings cannot establish the identity of a shipped
       binary. The verifier excludes those package-relative paths and still
       checks runtime modules with the same names under `src/`.
       `deriveRoleLiterals` confirms that every literal derived from ancestor
       commits still appears in active compiled source at the target `revision`
       (never failing on code deleted or moved under `#[cfg(test)]` in later
       commits, such as test-only parity helpers in
       `packages/tofu-core-rs/src/engine/tools/checkpoint_git.rs` while HTTP routes
       stay owned by `packages/tofu-front-rs/host/src/routes/workspace_checkpoints.rs`).
       For the dual lib+bin `tofu-manager` crate, when the binary's compiled-in
       SHA-256 `source-fingerprint` both matches the checkout and appears
       verbatim in the binary's bytes alongside at least one active runtime
       literal, linker-stripped CLI-only library literals (`native_engine::prepare_managed_engine`)
       record `literalStatus: "fingerprint-verified"` while any fingerprint
       mismatch or missing runtime literal still fails closed.
     - Uses persistent deploy scratch (`data/scratch/ship/`), runs post-restart smoke
       + probes (supporting query parameters containing `=` in `METHOD:PATH?k=v:STATUS[=JSON_PATH:VALUE]` via `packages/tofu-xtask/src/ship/probe.rs`) + verify commands with automatic rollback on failure, prunes stale unreferenced hashed bundles under `static/vite/assets/` while keeping both `manifest.json` and `previous-manifest.json` for the zero-downtime rolling window (`packages/tofu-xtask/src/ship/publish.rs`, fail-closed on corrupt/missing manifests), and emits a
       machine-readable verdict. `tofu doctor` (`packages/tofu-cli/src/doctor.rs`) reports read-only `gitWorktrees` and `frontendAssets` hygiene diagnostics without blocking health checks.
     - **Automatic post-ship Green Spine sweep** (`packages/tofu-xtask/src/ship/deploy.rs`): a verified `ship` writes the revision-named request marker `<git-common-dir>/tofu-green-spine/requests/<revision>`. The running `tofu-server` integration thread consumes the marker into the durable `tofu-project` sweep ledger and runs the configured Green Spine check command once per full revision; see `docs/modules/project_integration.md` ("Automatic Green Spine regression sweeps").
     - **Isolated frontend build and activation** (`packages/tofu-xtask/src/ship/publish.rs`, `packages/tofu-xtask/src/ship/deploy.rs`). A parallel Vite build could expose a new frontend while Cargo was still running, even on a later build failure. Both refresh paths now build in a per-ship scratch project with `npm run build:frontend -- --stage PROJECT_DIR`. Seed copies preserve the previous assets' timestamps without sharing writable inodes. The staged build checks tracked styles and settings panels. The normal build command still writes to the checkout.
       The coordinator measures the candidate's manifest and reachable tree with `scripts/frontend_bundle_digest.mjs`. Mixed releases wait for Rust compilation, revision and byte checks, receipt provenance and any manager activation. Before installation the coordinator takes `data/.frontend-build.lock`, rejects a changed checkout revision or live manifest, remeasures the candidate, snapshots the old bundle in the run's `prev-frontend` directory and checks the installed graph again. Waiting until after the server restart would break its checkout preflight. Activation therefore precedes that preflight and the server restart remains a separate operation.
     - **Frontend rollback**. Existing directories exchange in a single Linux rename. The portable path uses sibling `.<name>-restore-<pid>` and `.<name>-old-<pid>` directories and reinstates the backup on installation failure. Snapshots and release archives use hardlinks with a copy fallback and refuse symlinks or special files. On error an armed `FrontendSnapshotGuard` reacquires the build lock and restores the old tree or removes a failed first installation only while the installed manifest is still its own. Frontend-only refreshes release the guard after live digest, smoke, receipt and archive handling. Full and incremental releases preserve the snapshot for rollback. Each slot holds the measured bundle at `data/releases/<sha>/frontend/` until the slot is pruned.
       On failed post-restart verification, `attempt_release_rollback_with` can repoint `data/releases/current` to a distinct previous slot with a server, restore its frontend archive or the scratch snapshot, restart, and check the previous binary and recorded live frontend manifest. Only success yields `rolled_back` and `published-live false`. A failed step yields `rollback_failed`, a failing exit and `published-live unknown`. Without an eligible slot or with `--no-rollback`, the status stays `unverified`.
     - **Deduplicated streaming binary hashing & fast `tofu-xtask` dispatch**: `packages/tofu-xtask/src/ship/inspect.rs` (`hash_files_dedup`) streams release binaries through a 64 KiB buffer, deduplicates hardlinked aliases (`tofu-engine` -> `tofu-server`) by `(dev, ino)`, and hashes distinct binaries concurrently via `std::thread::scope`, reusing those digests across `build_verify_plan_json` and `build_provenance_json_with_digests` (`packages/tofu-xtask/src/ship/publish.rs`); `scripts/release_build_verify.cjs` uses a per-invocation `(dev, ino)` single-read buffer cache across `measureArtifacts`, `verifyArtifacts`, and `coverage`; and `Makefile` (`XTASK_RUN`) executes `target/debug/tofu-xtask` directly when executable and newer than its exact workspace dependency closure (`Cargo.toml`, `Cargo.lock`, `packages/tofu-xtask`, `packages/tofu-api-contracts`, `packages/tofu-bytes-util`), falling back fail-closed to `cargo run`.
     - **Single-flight cross-process lock** (`packages/tofu-xtask/src/ship/deploy.rs`): non-`--plan` `make ship` runs acquire an exclusive RAII advisory lock (`ShipLockGuard`, `std::fs::File::try_lock`/`lock`) on `data/.ship.lock` before reading `HEAD`, inspecting live state, or computing the ship plan, and hold it strictly outside Cargo, `supervisor.sh`, and manager locks through publish, restart, smoke/probes, rollback, and receipt updates (emitting one stderr diagnostic while contended, writing JSON holder metadata, and never unlinking the file on drop so waiters stay on one inode). `make ship-plan` (`--plan`) skips the lock, and `make verify-live` stays isolated in its own ephemeral data directory.
     - **Stale-revision rollback guard, supervisor root allow-list preflight, and canonical release symlinks** (`packages/tofu-xtask/src/ship/inspect.rs`, `deploy.rs`, `scripts/release_server.sh`):
       - **Problem**: A resumed stale conversation or detached worktree could invoke `tofu-xtask ship` on an older ancestor commit (silently rolling live `:15000` backward), or invoke `tofu-xtask ship --root <temp-worktree>` with symlinked `data/` — spending minutes compiling, writing dangling `/tmp/...` symlinks into canonical `data/releases/current` & `manager-current`, spawning duplicate watchdogs, and then failing late with HTTP 403 at `POST /restart`.
       - **Decision**: (1) `tofu-xtask ship` checks `git merge-base --is-ancestor` against both the live running `sourceRevision` and local `refs/heads/main`, refusing by default to ship any strictly older ancestor commit unless `--allow-rollback` is explicitly passed (and surfacing `revisionGuard` in `--plan --json`). (2) `inspect_live` reads the live supervisor's `projects` allow-list from `GET /health` and mutating `ship` fails fast before compiling or publishing when `root` is not allow-listed (pointing callers to the canonical checkout or `make verify-live`). (3) `scripts/release_server.sh` canonicalizes `ROOT` (`pwd -P`) before updating `current` and `manager-current` so symlinks always point through physical `data/releases/`.
       - **Alternatives considered**: Rejecting every detached HEAD unconditionally (rejected because `--allow-rollback` and clean detached builds at `main` remain useful when explicitly permitted); allowing late 403 rollback at `/restart` (rejected because builds and `manager-current` mutations already ran).
     - **End-to-end land-to-live release pipeline acceleration (zero tuning knobs, `CARGO_INCREMENTAL=0` preserved)**:
       - **Problem**: Profiling real worktree-to-live ships exposed six compounding serial bottlenecks totaling 5–8+ minutes per ship: (1) `packages/tofu-front-rs/host/src/routes/dispatcher.rs` boxed all 102 `async fn` route handlers in one module, pulling 36.0 MiB of handler coroutines into `cgu.000` (276s single-core LLVM tail while 95 cores sat idle), `bootstrap.rs` duplicated handlers into `cgu.002` (6.6 MiB), `spawn_blocking` only erased `F` not `R` (~200 Tokio harness copies in `cgu.003`, 6.4 MiB), and `tofu-core-rs/src/engine/events.rs` monomorphized all 65 `ContractedEvent` `ContentDeserializer` visitors (5.2 MiB `cgu.000`, 103s); (2) `tofu-manager`'s background `prewarm` raced `make ship` on every landing (two parallel release builds) and `POST /restart` with `expectedBinarySha256` joined prewarm instead of cancelling it; (3) `scripts/release_build_verify.cjs` spawned 42+ serial `git show` and hundreds of serial `git cat-file` processes (~8.6–9.1s); (4) `scripts/build_frontend.mjs` ran `checkLazyRuntimeBindings` (6.8s) and `checkFrontendTdz` (0.55s) serially before `vite build`, and `runtime_action_analysis.mjs` re-walked every AST per lazy bundle (`3.0s`); (5) `tofu-manager` re-hashed the 179 MiB `tofu-server`/`tofu-engine`/`/proc/<pid>/exe` 6 times per pinned restart (never flushing `BinaryFingerprints` in `verify`/`retain_ready`, missing hardlink inode hits, and copying 179 MiB into `current/`), `tofu-core-rs` hashed `/proc/self/exe` twice on boot, `http_serve` burned the full 5s drain timeout on open task/supervision SSE streams, `tofu-xtask/ship` polled at 1s intervals and inspected serially, and `scripts/smoke_server.sh` forked 12+ sequential `curl`/`grep` commands; (6) `tofu.delivery.json` invoked `cargo run -p tofu-xtask` five times serially.
       - **Decision**: (1) Sharded all 102 route handlers into `#[inline(never)]` `DispatchFuture<'a>`/`DirectResponseFuture<'a>` entry points inside their owning route modules (cutting `tofu-front-host` max CGU from 36.0 MiB to 4.96 MiB and release compile time from 276.0s to 106.6s — 2.59x faster), type-erased `R` in `spawn_blocking` via `BlockingJoinHandle<R>`, moved `ContractedEvent` serde admission to `#[inline(never)]` `packages/tofu-contracts/src/events_v1_codec.rs` (cutting `tofu-core-rs` from 103.4s to 67.9s — 1.52x faster), and wired `NativeRoutes::begin_shutdown()` into task and supervision SSE streams. (2) Made `tofu-manager` `prewarm` probe `data/.ship.lock` non-blockingly (`LOCK_SH | LOCK_NB`) to yield immediately to active ships, cancelled prewarm immediately on pinned `expectedBinarySha256` restarts, and added fail-closed clean-tree prewarmed-generation reuse (`try_reuse_prewarmed_generation`, still verified by `release_build_verify.cjs`) in `packages/tofu-xtask/src/ship/publish.rs`. (3) Replaced serial `git show` loops in `scripts/release_build_verify.cjs` with exponential-batch `git show` (starting at `LITERAL_TARGET`, doubling) and moved `literalsOnLine` ahead of `git cat-file` (bit-identical output, 8.6s -> ~1.1s). (4) Cached repo action-name extraction via `WeakMap` + AST-node dataset checks in `scripts/runtime_action_analysis.mjs` (`composeRuntime`: 3.0s -> 0.9s) and overlapped read-only lazy-binding + TDZ audits concurrently with `vite build` in `scripts/build_frontend.mjs` (still fail-closed before publication; `build_frontend --stage`: 33.3s -> ~21–24s). (5) Enabled 7-field `(dev, ino, size, mtime, ctime)` inode matching and cache flushing in `tofu-manager`'s `BinaryFingerprints` + `prepare_pinned_release` + `PreparedRuntime::verify` + `retain_ready` (plus immutable-slot hardlink), unified engine startup self-hashing on `self_image::executable_sha256()`, skipped duplicate multicall `sha256sum` in `scripts/release_server.sh`, parallelized `inspect_live`, `deploy.rs` preflight, `FrontendCandidate::prepare`, and `scripts/smoke_server.sh`, and matched `resident.rs`'s 50ms readiness poll cadence. (6) Updated `tofu.delivery.json` to reuse fresh `tofu-xtask` binaries and run `verifyCmd` checks concurrently.
       - **Alternatives considered**: Re-enabling `[profile.release] incremental = true` (rejected: violates the 2026-12-13 object-code provenance audit in `Cargo.toml`); adding debounce windows or concurrency caps (rejected by standing principles #3 and #5); relaxing byte-binding or frontend canary/budget ordering (rejected: every gate remains fail-closed with identical contracts).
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

### Dependency, TLS, schema-codegen, and spawn-monomorphization decoupling

- **Problem**: Clean `--release` `--timings` profiles of `tofu-server`, `tofu-mcp-host`,
  and `tofu-engine` (`362.43s` wall, `1,143.5 unit-s`) and full-workspace `cargo check`
  exposed four structural bottlenecks:
  1. `reqwest/rustls` and `rmcp/reqwest` pulled a second TLS crypto stack
     (`aws-lc-rs`/`aws-lc-sys` + `cmake` + `quinn`, 14 extra crates) alongside `ring`,
     adding an `88.30s` C/CMake build that stalled `tofu-search-native`, `tofu-core-rs`,
     and `tofu-front-host` until `t = 104.05s`.
  2. `packages/tofu-core-rs/src/engine/tools/surface.rs::build_all_tool_specifications`
     (2,374 lines, 151 nested `serde_json::json!` macros) and `browser.rs::specifications`
     (49 `json!` macros) caused LLVM `opt-level=3` to spend `252.45s` on `tofu-core-rs`.
  3. `tofu-contracts::generated_events_v1` (9,854 lines, 23% of `tofu-contracts`) compiled
     unconditionally for 10 non-event consumers (`tofu-db`, `tofu-sql-authority`,
     `tofu-storage-client`, `tofu-project`, `tofu-channels-router`, `tofu-orchestration`,
     `tofu-runtime-ops`, `tofu-scheduler`, `tofu-trading`, `tofu-api-contracts`), while
     unused deps (`indexmap`, `memmap2`, `memchr`, `serde`) and duplicate `webpki-roots 0.26`
     bloated leaf crates. Separately, workspace `serde_json/preserve_order` unification broke
     `tofu-db`'s sorted canonical JSON digests in `paper_document.rs` and
     `semantic_executor/validate.rs`.
  4. 417 `tokio::task::spawn_blocking` and 73 `tokio::spawn` call sites in
     `tofu-front-host` generated 1,821 monomorphized `tokio::runtime::task::harness::poll_future`
     and 1,214 `cancel_task` copies, inflating release binary `.text` and secondary CGUs.
- **Decision**:
  1. Switch all `reqwest` (`rustls-no-provider`) and `rmcp` (`reqwest-tls-no-provider`)
     consumers to the workspace-standard `ring` provider via idempotent
     `rustls::crypto::ring::default_provider().install_default()`
     (`tofu_front_host::ensure_tls_crypto_provider()` plus crate-local guards in
     `tofu-search-native`, `tofu-mcp`, and `tofu-server`), removing 14 third-party crates
     from `Cargo.lock`.
  2. Extract the 151 static OpenAI tool schemas and 23 static browser tool schemas into
     `packages/tofu-core-rs/src/engine/tools/tool_specifications.json` and
     `packages/tofu-core-rs/src/engine/tools/browser_specifications.json`, loaded once via
     `include_str!` + `OnceLock` while keeping all 14 dynamic module-owned schema helpers
     in Rust.
  3. Gate `tofu-contracts::generated_events_v1` behind `default = ["events-v1"]` and set
     `default-features = false` in the 10 non-event consumers; prune unused deps in
     `tofu-core-utils`, `tofu-db`, and `tofu-knowledge-studio`; unify `tofu-node` on
     `webpki-roots = "1"`; explicitly sort JSON object keys in `tofu-db`'s
     `paper_document::python_json` and `semantic_executor::validate::canonical_request`.
  4. Route crate-internal `tofu-front-host` spawns through `#[inline(never)]` type-erased
     `crate::spawn_blocking` and `crate::spawn_task` wrappers in
     `packages/tofu-front-rs/host/src/lib.rs`.
- **Measured before → after** (local SSD, `--release --timings`):
  - `tofu-core-rs` `--release` compile: `252.45s` → **`57.70s` (`4.38x` faster, `-77.1%`)**.
  - Critical-path dependency start (`tofu-core-rs` & `tofu-front-host`): `104.05s` →
    **`39.07s` (`2.66x` earlier, `-65.0s`, `aws-lc-sys` removed)**.
  - Clean 3-binary `--release` build (`tofu-server`, `tofu-mcp-host`, `tofu-engine`):
    `362.43s` (`1,143.5 unit-s`) → **`252.60s` (`795.8 unit-s`, `-30.3%` wall / `-30.4%` unit-s)**;
    incremental `tofu-server` `--release` rebuild stays at **`11.73s`**.
  - Stripped release binary sizes: `tofu-server` `148.64 MiB` → **`141.80 MiB` (`-6.84 MiB`)**,
    `tofu-engine` `63.47 MiB` → **`61.71 MiB` (`-1.77 MiB`)**, `tofu-mcp-host`
    `31.07 MiB` → **`28.80 MiB` (`-2.27 MiB`)** (**`-10.88 MiB`** total).
  - `tofu-front-host` secondary release CGUs #2–#4: `8.65 / 7.82 / 5.16 MiB` →
    **`3.88 / 3.88 / 3.47 MiB` (`-55%`)**; the remaining #1 CGU (`~29 MiB`) is
    `core::ptr::drop_glue` across all async route state machines in the crate (confirmed
    independent of `incremental = true` via `CARGO_INCREMENTAL=0` at `210.61s`).
  - Clean full-workspace `cargo check`: `506` units / `528.0 unit-s` (`76.67s`, 40 crates) →
    **`498` units / `502.6 unit-s` (`72.47s`, 41 crates)**; standalone `tofu-db` check compiles
    `tofu-contracts` without `events-v1` in `6.24s`.
- **Alternatives considered**: Splitting `tofu-front-host` back into sub-crates to shard
  `core::ptr::drop_glue` (deferred to preserve the consolidated layout documented in
  `docs/CRATE_STRUCTURE.md`); disabling `incremental = true` in `[profile.release]`
  (benchmarked identical `210.61s` on `tofu-front-host` while losing incremental speed);
  removing `serde_json/preserve_order` from `tofu-compaction` (rejected because
  `tofu-compaction`'s `behavioral_wave4` contract requires insertion-order JSON).

### Linker pinning, `tofu-core-rs` dev-dependency decoupling, `tofu-mcp-host` unification, and chassis guardrails

- **Problem**:
  1. No repository `.cargo/config.toml` pinned `lld` on `x86_64-unknown-linux-gnu`, leaving
     fallback builds exposed to GNU `ld.bfd` (`38.19s` to relink `tofu`).
  2. `packages/tofu-core-rs/Cargo.toml` listed `tofu-server`, `tofu-front-host`, and
     `tofu-sql-authority` in `[dev-dependencies]` solely for the resident engine E2E suite
     (now `packages/tofu-engine-e2e/tests/engine_resident_serve.rs`),
     forming a circular dev-dependency (`tofu-core-rs -> tofu-server -> tofu-core-rs`) that
     forced every `cargo test -p tofu-core-rs --lib` to compile `309` units (`66` first-party
     edges, `143.53s` cold) including the entire HTTP/API/SQL server stack.
  3. `packages/tofu-mcp/Cargo.toml` still declared a standalone `[[bin]] name = "tofu-mcp-host"`,
     linking a redundant `142 MiB` standalone release binary even though `Makefile`,
     `scripts/deploy_local.sh`, `scripts/stage_native_bundle.sh`, and `scripts/release_server.sh`
     serve `tofu-mcp-host` as a 0-byte multicall hardlink to `tofu-server`.
  4. No static CI guardrail ratcheted production `Mutex`/`RwLock` poison panics, production
     `.unwrap()` counts, `contracts/resource_policy_v1.json` class coverage, or zero-Python
     hygiene.
- **Decision**:
  1. Add `.cargo/config.toml` setting `rustflags = ["-C", "link-arg=-fuse-ld=lld"]` for
     `x86_64-unknown-linux-gnu` without overriding `linker = "gcc"`, preserving rustup's
     bundled `gcc-ld/ld.lld` search path (`38.19s` GNU `ld.bfd` → **`4.56s` `rust-lld`**,
     **`8.38x` faster** incremental relink of `tofu`).
  2. Extract `packages/tofu-engine-e2e/tests/engine_resident_serve.rs` and its 18 support
     modules under `packages/tofu-engine-e2e/tests/support/` into a
     dedicated top-level workspace crate `packages/tofu-engine-e2e/` (`tofu-engine-e2e`),
     removing `tofu-server`, `tofu-front-host`, and `tofu-sql-authority` from
     `packages/tofu-core-rs/Cargo.toml` `[dev-dependencies]` (`309` → **`223` compiled units**,
     `66` → **`34` first-party edges**, zero dev-dependency cycle; `make test-engine`,
     `make test-engine-recovery`, `make test-native`, and `make test-skill-runtime` run both
     `tofu-core-rs` and `tofu-engine-e2e` so zero tests are lost).
  3. Make `packages/tofu-mcp` a pure library crate (removing `[[bin]] name = "tofu-mcp-host"`
     and its standalone entry binary), run its subprocess integration tests over a loopback test harness
     (`packages/tofu-mcp/tests/support/host.rs`), and keep `tofu-mcp-host` hardlinked to
     `tofu-server` across `make build-native`, `tofu-xtask ship`, `scripts/release_server.sh`,
     `scripts/deploy_local.sh`, and `scripts/stage_native_bundle.sh`.
  4. Add `make guardrails-check` (`scripts/check_chassis_guardrails.mjs` + unit tests in
     `scripts/check_chassis_guardrails.test.mjs` + monotonic ratchet
     `docs/chassis_guardrails_baseline.json`) wired into `make ci`, and expose
     `tofu maintenance prune [--dry-run | --apply]` (`packages/tofu-cli/src/maintenance.rs`)
     plus 0-byte corrupt Git ref detection/repair (`packages/tofu-project/src/worktree_prune.rs`)
     strictly within `ResourceClass::Retention`.
- **Alternatives considered**: Setting `linker = "gcc"` in `.cargo/config.toml` (drops
  rustc's bundled `-B <sysroot>/.../gcc-ld` path and fails on hosts without system
  `/usr/bin/ld.lld`); using unstable `-C linker-features=+lld` (rejected on stable rustc);
  moving `engine_resident_serve.rs` into `packages/tofu-server/tests/` (would couple server
  crate changes with engine integration tests instead of isolating them in `tofu-engine-e2e`).

### Portable static `x86_64-unknown-linux-musl` release pipeline and sync HTTP/TLS diet

- **Problem**:
  1. Release `tofu` binaries compiled on Ubuntu 24.04 (`glibc 2.39`) linked dynamically
     against `libc.so.6`, `libm.so.6`, `libgcc_s.so.1`, and `/lib64/ld-linux-x86-64.so.2`
     with 25 `GLIBC_*` symbol versions up to `GLIBC_2.39`. Inside real Docker containers,
     the glibc binary crashed immediately on `alpine:latest` (`no such file or directory`)
     and `ubuntu:20.04` (`GLIBC_2.32..2.35` missing), and emitted weak `GLIBC_2.39` stderr
     warnings on every invocation on `ubuntu:22.04` and Debian 12 Bookworm.
  2. `.cargo/config.toml` had no `[target.x86_64-unknown-linux-musl]` entry pinning static
     CRT/relocation flags, and no local `Makefile` or `tofu-xtask` command existed to build
     musl artifacts with `musl-gcc`, enforce zero `PT_INTERP` / `PT_DYNAMIC` / `GLIBC_*`
     ELF invariants, and verify execution in real multi-distro containers.
  3. Synchronous callers still pulled `ureq 2.12` (which embeds duplicate `webpki-roots 0.26`
     alongside the workspace's `rustls 0.23` + `ring` + `webpki-roots 1.0` stack), and
     `packages/tofu-cli/src/update.rs` depended directly on `ureq` without routing through
     `packages/tofu-core-utils/src/network_auth/route_specs.rs`.
- **Decision**:
  1. Pin `rustls` (`0.23`, `ring` + `std` + `tls12`, `default-features = false`) and
     `webpki-roots` (`1`) in root `Cargo.toml` `[workspace.dependencies]`, expose
     `ProxyEnvironment::resolve_proxy` in `packages/tofu-core-utils/src/network_auth/route_specs.rs`,
     and add the shared `#![forbid(unsafe_code)]` synchronous HTTP/1.1 + HTTPS transport
     `packages/tofu-core-utils/src/network_auth/sync_http.rs` (zero new crates in `Cargo.lock`;
     honors loopback isolation, `NO_PROXY`, `PROXY_BYPASS_DOMAINS`, HTTP/HTTPS proxy `CONNECT`
     tunneling with Basic auth, cross-origin credential stripping on redirects, streaming
     `Transfer-Encoding: chunked`, `Range`/`206` resume, and `gzip` decoding).
  2. Remove `ureq` from `packages/tofu-cli/Cargo.toml` and migrate `packages/tofu-cli/src/update.rs`
     onto `tofu_core_utils::network_auth::sync_http::SyncHttpClient`. Remaining `ureq` edges
     are audited explicitly: `packages/tofu-core-rs` retains 5 engine call sites ready for
     mechanical drop-in migration onto `sync_http`, while leaf binary `packages/tofu-node`
     retains its standalone sync `ureq` + non-Linux `native-tls` seam (`docs/NETWORK.md`).
  3. Add `[target.x86_64-unknown-linux-musl]` in `.cargo/config.toml` with
     `rustflags = ["-C", "target-feature=+crt-static", "-C", "relocation-model=static"]`,
     and wire `tofu-xtask build-musl` (`packages/tofu-xtask/src/portable_musl.rs`),
     `scripts/build_portable_musl.sh`, and `Makefile` targets (`make build-portable-cli`,
     `make build-portable-dist`, `make verify-portable-cli`). The verifier runs `readelf`
     (`-hW`/`-lW`/`-dW`/`-VW`), `ldd`, `file`, and optional multi-distro Docker smoke checks
     (`--docker-verify`, failing closed on any non-zero exit or non-empty stderr).
- **Measured before → after** (commit `24007ef66` baseline on Ubuntu 24.04 x86_64, `musl-gcc` 13.3.0):
  - **Dependency audit**: `Cargo.lock` stays at `458` packages (`0` new crates added);
    `tofu-cli` direct normal deps drop `21` → **`20`** (`ureq` removed from `tofu-cli`;
    normal resolved `tofu-cli` tree `328` → **`327`**; `tofu-server` normal tree `379`).
    `aws-lc-rs`/`aws-lc-sys` remain absent (`0`); `openssl`/`native-tls` are never compiled
    on Linux targets (gated to non-Linux `tofu-node`).
  - **Binary sizes (`tofu`, stripped)**:
    - Dynamic glibc `--release` (baseline `24007ef66`): `67,521,576 B` (`64.39 MiB`, 25 `GLIBC_*` versions up to `GLIBC_2.39`)
    - Dynamic glibc `--release` (post-`sync_http` migration while `tofu-core-rs` still retains `ureq`): `67,758,032 B` (`64.62 MiB`)
    - **Static musl `--release`** (`make build-portable-cli`): **`63,047,536 B` (`60.13 MiB`, `-6.9%` vs glibc)** — `ELF64 EXEC`, `0` `PT_INTERP`, `0` `PT_DYNAMIC`, `0` `NEEDED`, `0` `GLIBC_*`, `ldd: not a dynamic executable`
    - **Static musl `--profile dist`** (`make build-portable-dist`, thin LTO + `codegen-units = 1`): **`53,548,752 B` (`51.07 MiB`, `-20.7%` / `-13.33 MiB` vs glibc `--release`)** — `ELF64 EXEC`, `0` `PT_INTERP`, `0` `PT_DYNAMIC`, `0` `NEEDED`, `0` `GLIBC_*`
  - **Static musl server & storage feasibility** (`tofu-xtask build-musl --bin tofu-db --bin tofu-sql-authority --bin tofu-server`, `--release`):
    - `tofu-db` (`zstd-sys` + `mimalloc`): **`25,092,800 B` (`23.93 MiB`)** — PASS (`0` `GLIBC_*`)
    - `tofu-sql-authority` (bundled `rusqlite` SQLite3 + `rustls`): **`23,214,160 B` (`22.14 MiB`)** — PASS (`0` `GLIBC_*`)
    - `tofu-server` (multicall `tofu-server`/`tofu-engine`/`tofu-mcp-host`/`tofu-project-cli`): **`154,836,608 B` (`147.66 MiB`)** — PASS (`0` `GLIBC_*`)
  - **Real multi-distro Docker verification (`sg docker`, `--network none`)**:
    `tofu --version`, `tofu --help`, and `tofu doctor --help` all exit **`0` with `0` bytes on stderr**
    across **`alpine:latest`**, **`ubuntu:18.04`**, **`ubuntu:20.04`**, **`ubuntu:22.04`**, and **`ubuntu:24.04`**
    (verified on both `--release` and `--profile dist` static musl artifacts; `tofu-xtask build-musl --verify-only --path target/release/tofu` fails closed on the dynamic glibc binary).
- **Alternatives considered**: Building inside an older glibc (`2.31`) Docker sysroot (still fails on Alpine/musl containers and requires container-in-build orchestration); static-PIE (`relocation-model=pic`) on musl (known startup faults on Ubuntu 22.04 `musl 1.2.2`, see `docs/MONOREPO.md`); rewriting `tofu-node/src/http.rs` onto `reqwest` (would break `tofu-node`'s lightweight sync + macOS/Windows `native-tls` cross-check seam). See `docs/CLI.md` for operator usage and full container portability results.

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
The shared resident child in `storage_backed_route` separates the libtest
banner from the first `execution.ready` line. Serial and parallel tests both
require a complete JSON event, a matching PID and a ready state file.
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
mandatory remote-cluster/network-FUSE placement and remote rerun requirement are revoked.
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

1. The queue is checked against the owner's remote queue policy
   (`packages/tofu-core-rs/src/tools_catalog/`, project = the repository root)
   before anything is written. The remote-job CLI it calls is also the
   policy-guarded shim on PATH.
2. On the shared network FUSE volume, under the repository's Git common directory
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
3. It submits one remote CPU build job to the batch queue. The job unpacks
   snapshot, toolchain and registry on the node's own disk at the fixed
   `/tmp/tofu-remote-cargo`, extracts the newest dependency seed of its family,
   runs `cargo` with `CARGO_HOME`, `RUSTC`, `RUSTDOC` and `CARGO_TARGET_DIR` on
   that disk, appends output to `jobs/<id>/log` and publishes `jobs/<id>/rc`
   (status and final log size; the wrapper reads the log up to that size,
   because the rename of `rc` can reach the FUSE client before the log's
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

Files on the shared network FUSE volume: one seed per family, two packs, and three files per running
job; nothing per crate compiled. Measured: tofu-contracts seed 99 MB,
tofu-core-rs seed (with the tofu-db dependency graph) 328 MB.

### Queue and job size

The historical remote CPU queue allocated 16 vcores and 64 GiB per job adjacent
to the shared network FUSE pool. A cross-pool queue earlier showed rustc reading
the toolchain and registry through FUSE at about 21 ms a request (taking 5 min
24 s for 12 small crates that compile in about 1 min locally) and writing a
130 MB seed back at about 0.3 MB/s for 7 min before being stopped. The job size
is the remote container's request, a fixed property of the remote batch job; it
sizes nothing on the pod and limits no local work (design principle 3).

Capacity belonged to the batch queue (160 vcores total, with 120 held by
long-lived debug allocations on 2026-11-18 and 2026-11-19), so about two builds
ran at once and the rest waited in the remote queue (not on the pod). Container
start took 45 s to 8.5 min; on 2026-11-19 a submitted job waited 57 s and 98 s
for a free node in two samples, which was the largest single part of a run.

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
owning checkout and live cargo/rustc PIDs. Network FUSE bytes are apparent sizes:
its FUSE mount under-reports `st_blocks`.

Directories / files / bytes. Before: 2026-11-18 16:44 (the shared-volume
packages/tofu-db/target row was measured at 16:55, after the census learned
to recognize targets without Cargo's marker files). After: 17:46, with this
work's own local baselines removed. The remote state directory adds 4 files
(0.98 GB) on the network FUSE volume: two packs and two seeds.

| where | before | after |
|---|---|---|
| Network FUSE: `CARGO_HOME/registry` | 1 / 37,510 / 0.6 GiB | 1 / 42,296 / 0.8 GiB |
| Network FUSE: rustup toolchains | 1 / 872 / 2.6 GiB | 1 / 872 / 2.6 GiB |
| Network FUSE: shared checkout targets (packages/tofu-db/target) | 1 / 366 / 0.7 GiB | 1 / 366 / 0.7 GiB |
| Network FUSE: `.git/tofu-remote-cargo` | none | 4 files / 0.98 GB |
| local `/tmp`: task checkouts | 27 / 89,014 / 60.2 GiB | 30 / 119,329 / 77.2 GiB |
| local `/tmp`: task scratch (`$TMPDIR`) | 29 / 70,702 / 33.4 GiB | 66 / 190,735 / 100.3 GiB |
| local `/tmp`: lanes | 9 / 42,166 / 30.5 GiB | 9 / 42,166 / 30.5 GiB |
| local `/tmp`: native compiler caches | 2 / 12,007 / 8.1 GiB | 2 / 12,660 / 8.4 GiB |
| agent-chosen (`~/.cache` on `/home`, `/tmp/*target*`) | 4 / 23,688 / 6.3 GiB | 4 / 24,507 / 7.6 GiB |

The largest single target held 8.4k files (13.9k after), not 10^5. During that
hour Workers that had not yet adopted the remote path created 46 new local
targets (153k files, 83 GiB), every one inside a task checkout or its
`$TMPDIR`. The 4,786 new registry files are crates that local builds extracted
into the shared `CARGO_HOME/registry/src` on the network FUSE volume. Remote jobs extract
into the node's own `CARGO_HOME`, so they add none.

The premise that per-worktree targets fill the network FUSE file quota does not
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
`ephemeral-storage` request or limit), and the pod's emptyDir behind
`/tmp` has no `sizeLimit`. Eviction can therefore come only from the node's
disk-pressure threshold on the md RAID (`/tmp`: 5.9 TB, 371 GB used). Remote
builds write nothing to `/tmp` beyond the wrapper's transient staging directory
(two small files); the build output lives on the remote build node.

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
| duration | 60 s | 425 s (remote queue waits) | 54 intervals |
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

**Decision.** Builds and tests ran as remote CPU jobs on a snapshot of the
checkout, with the toolchain, registry and a per-family dependency seed shipped
as single files on the network FUSE volume and the target on the node. The pod kept only the
wrapper. No local cap: local work is unchanged when someone does run cargo
locally, and nothing on the pod is sized from its CPU count.

**Alternatives rejected.**
- Running the job against the worktree on the network FUSE volume: task checkouts and lanes
  are on the pod's node-local `/tmp`, which no remote build node can read; the shared
  checkout's tree on the network FUSE volume would not hold a Worker's uncommitted edits.
- A Git snapshot commit instead of a tar: writes loose objects for every
  changed file into the shared object store and needs a Git on the node that
  understands this repository's format.
- Reading toolchain and registry in place on the network FUSE volume: measured 5.4 min for
  12 small crates (per-request FUSE latency on the node).
- One shared `CARGO_TARGET_DIR` on the network FUSE volume or the pod: it serializes
  concurrent builds on Cargo's lock, workspace crates of different checkouts
  overwrite each other's fingerprints, and on the network FUSE volume it is exactly the
  unbounded small-file tree the quota counts.
- sccache: not installed here, needs a daemon or storage backend, and does not
  cache the workspace crates that dominate rebuilds.
- A `-j` or CPU cap for local builds: forbidden by "Hardware never limits work".
