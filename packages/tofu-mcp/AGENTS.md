# Rust MCP client (`tofu-mcp`)

`packages/tofu-mcp/` (library crate served via the `tofu-server` multicall
`tofu-mcp-host` hardlink, unified root Cargo workspace member) is Tofu's sole
MCP client on `rmcp`. See `docs/RUST_REWRITE_EVIDENCE.md` for parity history
and `packages/tofu-core-rs/src/engine/tools/mcp.rs` for engine integration.

## Modules

- `src/bridge.rs`: `call_tool` gate ordering, catalog index, per-server monotonic
  catalog generations/diffs, and MCP 2025/2026 resources/prompts/roots methods.
  Child modules share its state: `src/bridge/lifecycle.rs` (keepalive sweep,
  idle parking, `tools/list_changed`, resource/prompt/progress notification
  forwarding, reconnects, breaker, connect/shutdown order),
  `src/bridge/credentials.rs` (probe state, renewal, credential follow-up),
  `src/bridge/catalog.rs` (generation projections and per-server generation snapshots).
- `src/callback.rs`: host-to-binding calls (route plan, stored rows, vault,
  browser devices, declarations, registry catalog are queried via host ports,
  never duplicated).
- `src/queue_policy.rs`: owner Hope ban (fails closed on `m17` in
  `contracts/hope_queue_policy_v1.schema.json`).
- `src/stdio_env.rs`, `src/launcher.rs`, `src/vendor.rs`: child environment,
  launcher self-heal, install jobs, vendored argv, pre-warm markers, npx
  reconciliation.
- `src/network.rs` & `src/network/native.rs`: outbound HTTP through the shared
  network authority (`docs/NETWORK.md`, `RoutedHttpClient` for rmcp Streamable
  HTTP, `native-network` default feature). `src/updates.rs`: upstream version
  checks.
- `src/health_probe.rs`, `src/browser_credentials.rs`: credential probe
  contract and browser-held credentials.
- `src/tool_search.rs`, `src/progressive.rs`, `src/connector_guidance.rs`,
  `src/registry.rs`: catalog search/selection, connector guidance, edition
  filter. `src/generated_pyunicode.rs` is generated data — never hand-edit.
- `src/transport.rs`, `src/legacy_sse.rs`, `src/result.rs`, `src/errors.rs`,
  `src/relay.rs`, `src/rmcp_session.rs`, `src/host.rs`: templating/redaction,
  legacy HTTP+SSE transport over `NetworkClient`, result projection, typed
  failures, loopback relay, rmcp transports + 2025/2026 `ClientHandler`
  (resources, prompts, roots with `listChanged`, progress tokens/notifications,
  elicitation with schema validation), and JSON-lines host wire.

## Rules

- Preserve canonical wire byte formats in `src/pyjson.rs` / `src/pyos.rs` where
  digests, relay frames, or display text depend on exact formatting.
- Hardware never limits work: one current-thread runtime, no blocking pool
  ceiling, and no admission caps (rmcp HTTP request cap lifted).
- No tuning hyperparameters: every interval/timeout/size comes from its
  owning contract; time-driven tests use host seams (`sweep_once`,
  `advance_clock`, `credentials.sweep`), never shortened intervals.

## Verification

```sh
make test-mcp
cargo test --locked --offline -p tofu-mcp
cargo clippy --locked --offline -p tofu-mcp --all-targets -- -D warnings
cargo fmt -p tofu-mcp -- --check
```

Integration tests launch `tests/fixtures/mcp_sessions/replay_server.mjs` with
Node and verify committed golden results, catalog projections, and deadline
budgets against the production Rust stdio client; `tests/protocol_2026.rs`
covers full MCP 2025/2026 Resources, Prompts, Roots, Progress, Elicitation
(interactive + unattended decline), Legacy HTTP+SSE over loopback TCP, and
live `tools/list_changed` refresh.
