# Test-suite guidance

## Scope and first read

Tests are executable product and architecture specifications. Read `tests/README.md`
and `docs/TESTING_STRATEGY.md`; use the owning crate's `AGENTS.md` to find the
smallest focused suite.

The repository is Rust + TypeScript only (Python test tooling was retired on
2026-12-04). Rust unit and integration tests live inside each owning crate under
`packages/` and `plugins/tofu-trading/`; browser and script tests live beside
their TypeScript modules under `frontend/src/` or in the Node test files under
`tests/`.

## Test design

- Assert public behavior or a durable boundary: identity/authorization, typed
  failure, idempotency, rollback, cancellation, cleanup and resource bounds.
- Do not pin private function locations, exact comments, incidental ordering,
  magic source counts, generated bundles or removed compatibility behavior.
- Unit tests have no network or real model. Integration tests use explicit
  provider, storage and process seams.
- Tests are hermetic and parallel-safe. Each test owns its database,
  directories, ports, environment, clock/random/provider seams, child processes
  and cleanup.
- Never reach the production Tofu on `15000`/`15001` or an inherited `PORT` /
  `TOFU_SUPERVISOR_PORT`. Give the code under test an explicit address of a
  server the test started on a free port.
- Never mutate shipped source or use a fixed host-global path as a lock.
  Fixtures are minimal, synthetic, non-secret and live beside their owner.
- Expensive or external tests stay opt-in and cannot become a hidden release
  prerequisite.

## Verification ladder

All 39 first-party crates (38 under `packages/` plus `plugins/tofu-trading`)
live in the unified root Cargo workspace (`Cargo.toml` + `Cargo.lock`):

1. Smallest focused Rust test: `cargo test --locked --offline -p <crate> [<test>]`.
2. Neighboring contract tests in the same crate.
3. Composed suites: `make test-engine`, `make test-api-core`, `make test-server`,
   `make test-storage`, `make test-project`, `make test-frontend`, `make test-sdk`,
   or `make test-chaos`.
4. Full workspace & gates (`make test-full` / `make ci`) once the worktree is
   stable. With concurrent writers, a full-suite result is a moving target;
   report the focused gates that actually ran.
