# Zero-Python tree completion — 2026-12-04

This record closes the Rust rewrite's retirement phase: the repository no
longer contains a Python implementation, a Python test oracle, or Python build
tooling. It is an evidence record, not a production-readiness claim.

## Result

`git ls-files '*.py' '*.pyi' '*.pyc'` returns 0 on `main` after
`rust-cutover/w36-zero-python-tree` (`964771a9`).

- 9,659 tracked Python sources, tests, fixtures and generated modules were
  deleted, together with root/package `pyproject.toml`, `uv.lock`, `setup.py`,
  requirements files and Python-only test/build scripts.
- Production owners are Rust binaries: `tofu-server` (serving process),
  `tofu-front-host` (HTTP/SSE/WS front door), `tofu-execution-host` (resident
  task owner), `tofu-core-rs` (agent execution), `tofu-db` (native storage),
  `tofu-sql-authority` (SQL sidecar), `tofu-manager` (lifecycle supervisor) and
  the `tofu` operator CLI.
- `Dockerfile`, `docker-compose.yml`, Supervisor and Helm assets launch those
  binaries. `Makefile` drives `cargo` and the Node frontend build only.
- `.github/workflows/ci.yml` runs Rust formatting and Cargo tests.

## Removed non-code Python surfaces

- packages/tofu-harness-py/ — PyO3 Python SDK wheel with no remaining
  consumer; its build instructions required the deleted Python tree.
- `packages/tofu-xtask/` — the restored Rust/TypeScript contract generator.
  `make contracts` renders the API/event Rust artifacts, the endpoint index and
  the golden wire fixtures without any Python emit path.
- clients/python/ — the Python API client facade.
- `scripts/` — standalone harness release dry-run whose
  steps shell out to Python and build the PyO3 wheel.
- Python-era `AGENTS.md` maps under `lib/`, `packages/tofu-front-rs/host/src/routes/`, `packages/tofu-cli/`,
  `packages/tofu-manager/`, `packages/tofu-db/`, `packages/tofu-server/src/execution_host/` (formerly `tofu-execution-host`), `packages/tofu-agent-runtime/` and `scripts/`,
  plus the retired `packages/tofu-agent-runtime/` assets.
- packages/tofu-overleaf-mcp/ Python package; its two generated JSON schemas
  moved to `contracts/generated/` and are embedded by `tofu-ops-tools`.

## Verification

- `cargo test --workspace --locked --offline`: 76 test suites, exit 0.
- `packages/tofu-server`: 30 + 6 + 1 tests pass.
- `packages/tofu-server/src/execution_host/` (formerly `tofu-execution-host`): 7 + 1 tests pass.
- `packages/tofu-cli`: 18 integration tests pass; `tofu xtask` dispatch removed
  and the fail-closed dispatch test now covers `tofu-fabric` with an isolated
  binary copy.
- `packages/tofu-project` (and the then-present `tofu-ops-tools` crate, later retired in Wave 6) pass after removing the
  retired generator families and moving the embedded Overleaf schemas.
- `git ls-files '*.py' '*.pyi' '*.pyc' | wc -l` = 0.

## Defeated alternatives

- Keeping Python oracles "for safety" preserves a second state authority and a
  second toolchain the owner explicitly retired.
- Keeping the PyO3 SDK preserves a public Python API with no Python tree to
  build, test or release it.
- Deleting only `.py` files but keeping `tofu-xtask` leaves a generator that
  recreates them on the next `make contracts`, so the zero-Python property
  would not hold.

## Restart-path completion (2026-12-04, later)

The deleted Python tools that still blocked a lifecycle restart were ported:

- `tofu ctl prepare-frontend` validates the Vite graph and authoring digest in
  Rust (`packages/tofu-cli/src/frontend_artifact.rs`) instead of
  `scripts/`.
- `scripts/frontend_bundle_canary.mjs` speaks CDP directly, replacing the
  Python/Playwright canary. The frontend build no longer needs Python.
- `scripts/note_presentation_registry.mjs` reads the presentation contract from
  `tofu-tasks-runtime context.registry_specs`; the Python registry reader is
  gone.
- The manager execs `tofu ctl prepare-frontend` (not `serverctl.py`) and keys
  checkout ownership off `packages/tofu-manager/Cargo.toml`.
- `tofu-server`'s execution request initializer now covers the current
  `Message` fields (`reasoning_blocks`, `cache_breakpoint`, `is_meta`).

Release binaries were rebuilt and the service was started:

- `tofu ctl status`: desired/running, liveness passing, ready.
- `/healthz`, `/api/health`, `/api/ready` return 200; a storage-backed
  `/api/v4/conversations` call returns real rows.
- `tofu ctl health`: 12/12 compiled Rust binaries, backend `tofudb`, storage
  lease free. The execution resident is `tofu-engine serve` with
  `"implementation":"rust"`.

**Native storage ownership (completed).** The manager now prepares a Rust
storage plan, spawns `tofu-db serve` as its own resident child, keeps the
owner pipe (stdin EOF stops the daemon), waits for `storage.ready`, publishes
the private v2 `native-storage-connection.json`, and records
`tofu.native-storage-service/v1` state. Capacity: storage death drains the
worker and restarts both; manager death is detected through the same pipe.

Verified live on 2026-12-04:

- SIGKILL the storage daemon: manager detected it within ~1s, drained the
  worker gracefully (0.8s), respawned storage and worker; `/api/v4/
  conversations` returned 503 for <8s and then 200.
- SIGKILL the manager: the watchdog restarted it; the orphan worker was
  detected through its parent identity, drained, and storage plus worker were
  replaced; the endpoint recovered at t+20s (watchdog backoff included).
- The service record reports `"implementation":"rust"`, `managerPid` = the
  manager and `connectionFile` under `data/`; no Python child is spawned.
- A changed engine binary is probed natively: `tofu-db init` + `serve` on a
  disposable authority must publish `storage.ready` protocol 2 before drain,
  replacing `scripts/`.

## Known follow-ups

- The optional PyO3 binding modules were retired on 2026-12-05: the Python
  tree that imported them is gone. `tofu-event-log` (a Python-only wrapper with
  no Rust API) was deleted; `tofu-llm-dispatch`, `tofu-search`,
  `tofu-conversation-sync`, `tofu-memory`, `tofu-model-routing`,
  `tofu-scheduler`, `tofu-turn-lifecycle` and `tofu-storage-client` now build
  as plain rlib/CLI crates. Superseded: the earlier note that this removal was
  a separate API-surface change.
- Python-era domain documents and tables remain under `docs/` as design
  history. Entry documents now state that status explicitly.
- The Overleaf MCP catalog entry now launches the native
  `tofu-overleaf-mcp` lease server from
  `packages/tofu-overleaf-mcp-rs/`. It is built by `make build-native`, shipped
  in the release bundle, and resolved from the repository's `target/release`
  by the MCP launcher. The server proxies the pinned upstream
  `overleaf-mcp-plus[compile]==0.3.2` (with the exact-pin supply exemption) and
  adds `paper_build_bundle`, `paper_read_artifact` and `paper_release_build`
  with a temp-directory artifact lease, verified by an in-process MCP test.
  `build_paper_build_request` now preserves an Overleaf binding, and
  `packages/tofu-paper/src/overleaf_build.rs` executes the lease protocol, but
  the Rust preview scheduler/artifact repository and
  `POST /api/v4/paper/builds` composition remain follow-up work.
- The `tofu healthcheck --runtime` / `doctor` browser probe is native as of
  2026-12-05: it launches the discovered Chromium/headless shell directly with
  `--dump-dom` and measures DOM glyph widths, so it needs no Python, Playwright
  or the deleted `chromium_env` module. Discovery also recognizes Playwright's
  `chrome-headless-shell-linux64/chrome-headless-shell` layout. `support_bundle`
  and bytecode-cache inspection are Rust implementations; the earlier Python
  heredoc follow-up is closed.
- The Python test tree was not converted test-for-test: 5,904 test files and
  47,482 `def test…` definitions were deleted at this boundary. Every file is
  now mapped by
  [`retired-test-coverage.json`](retired-test-coverage.json). The ledger records
  replacement suites for 176 owners (5,674 files), retirement reasons for 24
  owners (188 files), and remaining gaps for the environment and trading owners
  (42 files). Those two entries describe the native paths already exercised and
  the historical behavior that still needs a composed specification.
  `make retired-tests-check` recomputes the owner inventory from the boundary
  commit and fails on stale counts, missing suites or unclassified owners. The
  earlier 47,590 figure was not reproducible from the tracked tree; 47,482
  counts `\bdef\s+test` occurrences in the matched files.
- Contract generation is restored as a Rust/TypeScript-only `tofu-xtask`:
  `make contracts` regenerates `generated_api_v1.rs`, the endpoint index,
  `generated_events_v1.rs`, the event TypeScript contract and the 87 golden
  wire fixtures; `make contracts-check` is the stale-output gate. Python
  emitters and Python-owner checks remain retired.
- End-to-end service startup was not re-verified after the deletion; the owner
  deferred service availability for this migration.
- At the retirement checkpoint, the legacy installer still invoked removed
  Python entrypoints. The current installer verifies and installs a prebuilt
  runtime bundle when one exists for the platform and otherwise builds the
  locked Rust workspace locally; both paths use the native manager, storage
  initializer and readiness probe. Prebuilt roots are marked with
  `.tofu-prebuilt` so reruns refresh the bundle instead of forcing a source
  build, and receipts report `source: prebuilt|source`.
  `.github/workflows/release.yml` builds the Vite artifact with Node 22.12,
  runs `make build-native`, stages the runtime checkout, and publishes
  `tofu-<os>-<arch>.tar.gz` plus its SHA-256 on a `v<VERSION>` tag. The
  maintained procedure is in [the installation guide](../../INSTALL.md).
