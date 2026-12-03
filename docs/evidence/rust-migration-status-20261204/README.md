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

- `packages/tofu-harness-py/` — PyO3 Python SDK wheel with no remaining
  consumer; its build instructions required the deleted Python tree.
- `packages/tofu-xtask/` — the Rust/Python/TypeScript contract generator. Its
  Python emit paths and Python-source parsers made `make contracts` fail and
  would recreate `.py` files. Generated Rust and client artifacts remain
  checked in and compile; a Rust/TypeScript-only generator is follow-up work.
- `clients/python/` — the Python API client facade.
- `scripts/release_harness_db.sh` — standalone harness release dry-run whose
  steps shell out to Python and build the PyO3 wheel.
- Python-era `AGENTS.md` maps under `lib/`, `routes/`, `bootstrap_pkg/`,
  `serverctl_pkg/`, `tofu_db/`, `tofu_workers/`, `tofu_agent/` and `scripts/`,
  plus the retired `tofu_agent/setup_ui/` assets.
- `packages/tofu-overleaf-mcp/` Python package; its two generated JSON schemas
  moved to `contracts/generated/` and are embedded by `tofu-ops-tools`.

## Verification

- `cargo test --workspace --locked --offline`: 76 test suites, exit 0.
- `packages/tofu-server`: 30 + 6 + 1 tests pass.
- `packages/tofu-execution-host`: 7 + 1 tests pass.
- `packages/tofu-cli`: 18 integration tests pass; `tofu xtask` dispatch removed
  and the fail-closed dispatch test now covers `tofu-fabric` with an isolated
  binary copy.
- `packages/tofu-project` and `packages/tofu-ops-tools` pass after removing the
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

## Known follow-ups

- Several Rust crates still expose optional PyO3 binding modules
  (`tofu-event-log`, `tofu-llm-dispatch`, `tofu-search`, `tofu-conversation-sync`,
  `tofu-memory`, `tofu-model-routing`, `tofu-scheduler`, `tofu-turn-lifecycle`).
  They contain no `.py` files and do not affect the Rust build; removing the
  binding modules is a separate API-surface change.
- Python-era domain documents and tables remain under `docs/` as design
  history. Entry documents now state that status explicitly.
- The Overleaf MCP catalog entry still expects the retired `tofu-overleaf-mcp`
  provider; the Rust launcher path is unimplemented.
- Generated contract artifacts are checked in without a generator. Contract
  changes require hand-updating those artifacts until a Rust/TypeScript
  generator replaces `tofu-xtask`.
- End-to-end service startup was not re-verified after the deletion; the owner
  deferred service availability for this migration.
