# MCP and tooling

## Scope

`packages/tofu-mcp-and-tooling/` owns MCP/provider tooling domains: provider
profiles/probing/catalogs, model info and taxonomy, tool-input repair, tool
results and token counting.

Entry points: the modules in `src/lib.rs`; the CLI/JSON-lines surface is
`src/rpc.rs`. The MCP transport/client is `packages/tofu-mcp/`; the tool
registry is `packages/tofu-tools/`.

## Boundaries

- This crate owns metadata and pure repair/projection; it does not launch an
  MCP server or execute a tool effect.
- Provider probes are diagnostic evidence; they do not grant model access.
- A repaired tool input preserves the original call identity and records the
  repair; it does not invent an argument.
- Model/capability facts come from the maintained catalog, never a guess.

## Verification

```sh
cargo test --locked --offline --manifest-path packages/tofu-mcp-and-tooling/Cargo.toml
make test-mcp
make test-contracts
```
