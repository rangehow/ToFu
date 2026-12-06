# Overleaf MCP lease server

## Scope

`packages/tofu-overleaf-mcp-rs/` is the native Overleaf MCP lease server
(`tofu-overleaf-mcp`). It forwards project tools to `overleaf-mcp-plus` and adds
bounded paper-build artifact leases.

## Boundaries

- The server is a thin MCP/lease boundary; paper build logic lives in
  `packages/tofu-paper-build/`.
- A forwarded tool preserves the caller's identity and project scope.
- A build artifact lease is bounded and owner-scoped; an expired/released lease
  cannot be reused.
- No plaintext credential is logged or returned in a tool result.

## Verification

```sh
cargo test --locked --offline --manifest-path packages/tofu-overleaf-mcp-rs/Cargo.toml
make test-mcp
make test-contracts
```
