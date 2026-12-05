# tofu-xtask guidance

The repository's Rust/TypeScript contract generators. `tofu-xtask contracts`
renders the retained non-Python artifacts:

- `contracts/api_v1.yaml` -> `packages/tofu-contracts/src/generated_api_v1.rs`
  and `contracts/api_endpoint_index_v1.json`;
- `contracts/events_v1.json` -> `packages/tofu-contracts/src/generated_events_v1.rs`
  and `frontend/src/api/event-contract.generated.ts`;
- `contracts/events_v1.json` + `contracts/conversation_sync_v3.yaml` -> the 87
  golden wire fixtures.

`make contracts` writes, `make contracts-check` fails on stale outputs. Python
emitters and Python-owner checks were retired with the Python tree; retained
Python artifacts are not regenerated.

`tofu-xtask retired-tests --git` verifies
`docs/evidence/rust-migration-status-20261204/retired-test-coverage.json`
against the zero-Python boundary commit: every deleted test owner must have
exactly one row, replacement suites must exist and contain retained Rust or
JavaScript tests, and retired/gap rows must carry a reason. `make
retired-tests-check` is the gate.

- Modules: `src/api_v1.rs`, `src/events.rs`, `src/wire_fixtures.rs`, and
  `src/retired_tests.rs`; shared spelling in `src/names.rs`, JSON-shape reads in
  `src/json.rs`, duplicate-key-rejecting YAML plus fixture JSON formatting in
  `src/python.rs`, and rustfmt/atomic publication in `src/output.rs`.
  A renderer reads only its contract, never Python or the outputs of another
  renderer.
- Generated Rust passes through rustfmt in its crate (`RUSTFMT` overrides the
  binary), so `cargo fmt --check` of `tofu-contracts` agrees with `--check`.
- The storage outputs' bytes, header included, are part of the storage
  contract identity the engine shares: never change their text without a
  planned engine build.
- Porting another generator: reproduce its committed outputs byte for byte on
  the real contract and on edge cases, then delete the Python renderer and keep
  only the Python owner check.

Verify with the Cargo from `serverctl_pkg.native_engine.resolve_cargo`, under
`nice -n 19 ionice -c3` on a loaded host: `cargo test --release`,
`cargo clippy --release --all-targets -- -D warnings`, `cargo fmt --check`
here, then `make contracts-check` from the repository root.

`src/native_proof.rs` owns `make test-source-bound`. It exports a clean
committed source tree, builds the declared native test targets offline, and
records the source archive and executable hashes. See `docs/RUST_BUILDS.md`.
