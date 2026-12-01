# tofu-xtask guidance

The repository's contract generators in Rust (Rust rewrite Phase 7,
`docs/RUST_REWRITE_EVIDENCE.md` "Progress"). `tofu-xtask contracts` renders
every artefact derived from `contracts/api_v1.yaml`, `contracts/events_v1.json`,
`contracts/storage_operations_v1.json`, `contracts/storage_v2.json`,
`contracts/api_v4.yaml`, `contracts/api_v1_model_routing.yaml`,
`contracts/conversation_sync_v3.yaml`, and `contracts/tofudb_ir_v1.json` (the
table in `src/main.rs`); `make contracts` writes, `make contracts-check` fails
on a stale output. Focused subcommands (`tofu-xtask storage-v2`,
`tofu-xtask api-v4`, `tofu-xtask api-v1-model-routing`,
`tofu-xtask conversation-sync`, `tofu-xtask tofudb-ir`) render a single
contract family so callers holding just that contract (the delivery conflict
resolver and `scripts/gen_storage_v2_contract.py`, `scripts/gen_api_v4_contract.py`,
`scripts/gen_api_v1_model_routing_contract.py`,
`scripts/gen_conversation_sync_contract.py`, `scripts/gen_tofudb_ir_contract.py`,
which keep their contract validation) can delegate rendering.

- One module per contract (`src/api_v1.rs`, `src/events.rs`,
  `src/storage_operations.rs`, `src/storage_v2.rs`, `src/api_v4.rs`,
  `src/api_v1_model_routing.rs`, `src/conversation_sync.rs`, `src/tofudb_ir.rs`);
  shared spelling in `src/names.rs`, Python-style value reads in `src/json.rs`,
  Python literal/`pprint` formatting and duplicate-key-rejecting YAML loading in
  `src/python.rs`, rustfmt and atomic publication in `src/output.rs`. A renderer
  reads only its contract, never Python or the outputs of another renderer.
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
