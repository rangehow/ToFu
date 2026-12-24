# Tests

Tests are executable product and architecture specifications. Rust behavior
lives beside its owning crate; browser behavior lives under `frontend/` or the
retained Node harnesses in this directory. The Python test suite was retired on
2026-12-04, so `pytest`, `conftest.py`, markers and `xdist` no longer describe
this repository.

## Where tests live

| Change | Test location | Command |
|---|---|---|
| Rust crate behavior | `packages/<owner>/tests/*.rs` or an inline `#[cfg(test)]` module | `cargo test --manifest-path packages/<owner>/Cargo.toml` |
| Root workspace crate | `packages/<owner>/tests/*.rs` | `cargo test -p <package>` |
| Resident engine and recovery | `packages/tofu-core-rs/tests/` | `make test-engine`, `make test-engine-recovery` |
| HTTP, SSE and auth | `packages/tofu-front-rs/host/tests/` | `make test-api-core` |
| Composed server | `packages/tofu-server/tests/` | `make test-server` |
| Route/contract wiring | `packages/tofu-front-rs/host/tests/`, `packages/tofu-server/tests/storage_backed_route.rs` | `make test-contract-wiring` |
| Storage crash recovery | `packages/tofu-db/tests/` | `make test-storage-recovery` |
| Pure TypeScript module | co-located `frontend/src/**/*.test.ts` | `npm run test:unit` |
| Retained browser harness | `tests/*.test.cjs`, `frontend/unit/*.test.cjs` | `npm run check:node-tests` |
| Cross-crate fixture | `tests/fixtures/`, `tests/rust_parity_engine/` | consumed by the owning Rust test |

`make test-full` runs the root workspace plus the standalone runtime owners;
`make test-all` adds contracts, frontend and SDK gates. The `Makefile` and
`.github/workflows/ci.yml` are the authoritative command inventory.

## Directory map

```text
tests/
├── fixtures/              shared cross-crate inputs (golden documents, replay, quality)
├── support/               retained Node harness helpers
├── rust_parity/           Rust/Python parity evidence from the cutover
├── rust_parity_engine/    engine replay cases consumed by tofu-core-rs tests
├── perf_project_owner/    retained performance samples and reports
├── *.test.cjs             legacy Node harnesses run by npm run check:node-tests
└── <domain>/              retained fixtures; no tracked Python test files remain
```

Directories named after retired Python modules are not a current test suite.
Do not add new tests there; add a Rust test to the owning crate, or a
co-located `*.test.ts` for browser behavior. A cross-crate fixture belongs in
`tests/fixtures/` only when more than one crate consumes it.

## Test design

- Assert public behavior or a durable boundary: identity/authorization, typed
  failure, idempotency, rollback, cancellation, cleanup and resource bounds.
- Do not pin private function locations, exact comments, incidental ordering,
  magic source counts, generated bundles or compatibility paths already
  removed.
- Unit tests have no network or real model. Integration tests use explicit
  provider, storage and process seams.
- Tests are hermetic and parallel-safe. Each test owns its database,
  directories, ports, environment, clock/random/provider seams, child processes
  and cleanup. Bind ephemeral ports (`127.0.0.1:0`) and use temporary roots.
- Never reach the production Tofu on `15000`/`15001` or an inherited `PORT` /
  `TOFU_SUPERVISOR_PORT`. Give the code under test an explicit address of a
  server the test started.
- Never mutate shipped source or use a fixed host-global path as a lock.
  Fixtures are minimal, synthetic and non-secret.
- Expensive or external tests stay opt-in and cannot become a hidden release
  prerequisite.

## Adding a test

1. Name the durable outcome and its failure semantics.
2. Put the test in the owning crate (Rust) or beside the TypeScript module.
3. Reuse a shared fixture only when a second owner already needs the same
   bytes; otherwise keep the fixture crate-local.
4. Run the smallest focused test first, then the neighboring contract test,
   then the composed path from `docs/TESTING_STRATEGY.md`.
5. After a crate manifest change, run `make package-map-check`.
