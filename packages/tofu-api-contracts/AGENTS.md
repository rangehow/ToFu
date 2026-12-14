# Tofu HTTP API Contracts

Leaf crate isolating Tofu's HTTP/OpenAPI v1 contract surface (~41k LOC) from
`packages/tofu-contracts` so endpoint changes recompile only `tofu-api-contracts`,
`tofu-front-host`, `tofu-server`, and `tofu-xtask` instead of the entire 41-crate
workspace.

## Modules

- `src/route_registry.rs` + `src/route_registry/*.rs` (`src/route_registry/AGENTS.md`): hand-authored single source
  of truth for every HTTP/WebSocket route rule, auth scope, and ownership metadata.
- `src/openapi_components.rs`: hand-authored OpenAPI 3.1 `components.schemas`
  definitions consumed by `packages/tofu-xtask/src/api_v1.rs`.
- `src/generated_api_v1.rs`: **generated** by `make contracts` (`tofu-xtask contracts`)
  from `src/route_registry.rs` and `contracts/api_v1.yaml`. Never hand-edit.
- `src/wire.rs`: shared serde helper (`present`) for optional-nullable JSON fields.

## Verification

```sh
cargo test --locked --offline -p tofu-api-contracts
make contracts-check
```
