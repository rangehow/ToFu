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
Python artifacts are not regenerated. Focused subcommands remain available for
callers holding one contract family.

- Contract modules: `src/api_v1.rs`, `src/events.rs`,
  `src/storage_operations.rs`, `src/storage_v2.rs`, `src/api_v4.rs`,
  `src/api_v1_model_routing.rs`, `src/conversation_sync.rs`, `src/tofudb_ir.rs`,
  `src/tofusql_catalog.rs`, `src/automation.rs`, `src/oauth.rs`,
  `src/project_contracts.rs`, `src/schema_ts.rs`, `src/storage_and_replay.rs`,
  `src/policy_and_abi.rs`, `src/wire_fixtures.rs`, `src/packaged_runtime.rs`,
  `src/execution_and_tokens.rs`, `src/orchestration_and_docs.rs`; shared
  spelling in `src/names.rs`, Python-style value reads in `src/json.rs`,
  JSON-Schema TypeScript projection in `src/json_schema_ts.rs`, Python
  literal/`pprint`/JSON formatting and duplicate-key-rejecting YAML loading in
  `src/python.rs`, Python literal AST parsing in `src/py_literal.rs`, pure-Rust
  SHA-256/Base64 in `src/sha256.rs`, rustfmt (including
  `edition.workspace = true` lookup) and atomic publication in `src/output.rs`.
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
