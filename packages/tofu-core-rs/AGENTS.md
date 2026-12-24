# tofu-core-rs

## Resident execution owner

`src/engine/` (`src/engine/AGENTS.md`) owns model rounds, tool effects,
settlement, fallback, checkpoints and compaction admission. The production
execution host (`packages/tofu-server/src/execution_host/`) invokes the engine
for a storage-owned attempt. `src/engine/serve.rs` composes the worker, provider
transport, active Turn registry and private command-control interface. Personal
Antigravity execution (`src/engine/serve/antigravity.rs`) uses
`tofu_oauth::antigravity` for the non-secret CLI/account checks; the OAuth
crate owns that provider metadata.

- `session.rs` owns ordered model and tool rounds. Keep execution effects,
  cancellation, receipts and replay in that owner.
- `ports.rs` defines the engine's I/O boundaries. `storage_v2/` adapts durable
  effects to the selected authority through `tofu-storage-client`. Keep
  transport, provider credentials and durable ownership at those boundaries.
- `src/engine/tools/` owns native tool registration and dispatch, including
  `tools/domain_cli.rs` (15 linked pure-Rust domain crates in-process, zero
  subprocess spawn), decomposed `tools/web/` (8 modules: `mod`, `http_wire`,
  `http_fetch`, `extract`, `fetch_tool`, `search_tool`,
  `tests_archive_and_recovery`, `tests_search_and_extract`), and decomposed
  `tools/router_channel_watchdog/` (10 modules: `mod`, `router_projects`,
  `router_routing`, `router_governance`, `channel_threads`, `channel_send`,
  `channel_outbox`, `watchdog_snapshot`, `watchdog_signals`, `watchdog_actions`).
  Keep one canonical result settlement path and use generated `tofu_contracts`
  events for execution, SSE and inspector projections.
- `packages/tofu-server/` composes the public API. Public route behavior
  belongs to `packages/tofu-front-rs/host`. Verify the public entry point
  when changing a resident capability, including a named private control
  operation used by that entry point.

The engine binary exposes `serve`, `parity` for scripted replay and
`process-recovery` for storage-backed crash recovery. `docs/modules/task_engine.md`
records the runtime design and `docs/DEFENSIVE_PATTERNS.md` owns lifecycle rules.

## Wire and replay fixtures

The `tofu-engine` binary and `canonical.rs`, `reasoning.rs`,
`route.rs`, `schema.rs`, `tool_wire.rs`, `call_ids.rs` and `wire.rs` keep the
retained wire, reasoning and tool-call replay evidence. `tests/catalog_golden.rs`
covers its declared model tranche. The runtime admission policy for new models
remains in `docs/MODEL_REGISTRATION.md`.

Use `Error::Unsupported` for unavailable wire representations and preserve
`Error::Raised` for a classified upstream failure. Change the owning
Rust contract first. Keep stable replay fixtures as executable evidence.
`src/engine/storage_v2.rs` (and `src/engine/storage_v2/`) uses the existing
`storage.v2` protocol frames and authentication token derivation via
`tofu-storage-client`.

## Local verification

Run from the unified root workspace:
`cargo test --locked --offline -p tofu-core-rs`,
`cargo clippy --locked --offline -p tofu-core-rs --all-targets -- -D warnings`,
and `cargo fmt -p tofu-core-rs -- --check`. `make test-engine-recovery` runs the
real resident recovery lane. Start with the smallest relevant test and expand
to the neighboring owner and composed HTTP path.

`engine_session_golden` checks same-process replay. `process_faults` requires
a durable authority receipt followed by verification from a fresh process.
Parity fixtures live in `tests/rust_parity_engine/cases.jsonl`; build and
evidence policy live in `docs/RUST_BUILDS.md` and `docs/RUST_REWRITE_EVIDENCE.md`.
