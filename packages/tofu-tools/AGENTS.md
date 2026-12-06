# Tool engine

## Scope

`packages/tofu-tools/` owns tool schema normalization, wire projection,
contract validation, the local Tool Search gateway, result envelopes/surfaces,
tool lifecycle/catalog, todo snapshots, programmatic-call contracts and UI
metadata.

Entry points: `src/registry_core.rs`, `tool_catalog.rs`, `tool_lifecycle.rs`,
`wire_schema.rs`, `gateway_schema.rs`, `gateway_search.rs`,
`result_envelope.rs`, `result_surfaces.rs`, `contracts.rs`, `programmatic.rs`,
`discovery.rs`, `rpc.rs`.

## Boundaries

- This crate owns schema/registry/result projection; native tool execution and
  effects live in `packages/tofu-core-rs/src/engine/tools/`.
- The MCP client/transport lives in `packages/tofu-mcp/`; this crate consumes
  an admitted MCP descriptor and result.
- One canonical result envelope per call; a display projection never mutates
  the canonical result.
- MCP tools are search-only: no MCP schema/name enters the wire `tools` array
  or a composed context block. Tool Search returns the schema on demand.
- A plugin or MCP server cannot inject a second registry or authority.

## Verification

```sh
cargo test --locked --offline --manifest-path packages/tofu-tools/Cargo.toml
make test-mcp
make test-contracts
```

The domain authority is `docs/modules/tools_execution.md`.
