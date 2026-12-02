# tofu-xtask guidance

The repository's contract generators in Rust (Rust rewrite Phase 7,
`docs/RUST_REWRITE_EVIDENCE.md` "Progress"). `tofu-xtask contracts` renders
every artefact derived from `contracts/api_v1.yaml`, `contracts/events_v1.json`,
`contracts/storage_operations_v1.json`, `contracts/storage_v2.json`,
`contracts/api_v4.yaml`, `contracts/api_v1_model_routing.yaml`,
`contracts/conversation_sync_v3.yaml`, `contracts/tofudb_ir_v1.json`, and the
27 standalone JSON/JSON-Schema contract families (TofuSQL catalog, automation,
OAuth accounts/usage, project dispatch/continuity/dispatch-storage, channels,
artifact review, working facts, paper build, research progress, model-context
projection, task-event delivery, worker control, request inspector projection,
native checkpoint control, resource policy, tool result surfaces/query, command
control, execution account frontier, native token-count/flow/checkpoint-storage/
html-projection ABIs, native additive-usage labels, golden wire fixtures (87),
packaged demand workers & search runtime mirrors, native loop policy, agent
machine tokens, native execution/content contracts, and orchestration wire
formats — 182 generated files in `contracts`, plus dedicated subcommands for
pinned tiktoken rank tables, orchestration HTTP/authoring metadata, and concept
index; see the table in `src/main.rs`). `make contracts` (or `tofu-xtask
generate`) writes, `make contracts-check` (or `tofu-xtask check`) fails on a
stale output. Focused subcommands render a single contract family so callers
holding just that contract (the delivery conflict resolver and thin
`scripts/gen_*.py` / `scripts/generate_*.py` wrappers) can delegate rendering.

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
