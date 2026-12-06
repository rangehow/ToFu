# Test-suite guidance

## Scope and first read

Tests are executable product and architecture specifications. Read `README.md`
in this directory and `docs/TESTING_STRATEGY.md`; use the owning crate's
`AGENTS.md` to find the smallest focused suite.

The Python test suite was retired with the Python application. There is no
`conftest.py`, pytest marker set, xdist worker policy or Python fixture stack in
this repository. Rust tests live in their owning crate; browser tests live
beside the TypeScript module or in the retained Node harnesses.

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

1. Run the smallest focused Rust test:
   `cargo test --manifest-path packages/<owner>/Cargo.toml <test_name>`.
2. Run the neighboring contract tests in the same crate.
3. Run the composed path: `make test-engine`, `make test-api-core`,
   `make test-server`, `make test-project`, `make test-frontend` or
   `make test-chaos` as the change requires.
4. Run `make test-full` only when the worktree is stable. With concurrent
   writers, a full-suite result is a moving target; report the focused gates
   that actually ran.

The root workspace excludes the standalone server, front host, execution host,
engine, storage authorities and native project tooling. Use the owning
manifest or the matching `make test-*` target for those owners.
