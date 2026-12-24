# tofu-contracts guidance

Core wire/event/storage/domain contract serde types shared across the Rust
workspace (generated modules from `contracts/events_v1.json`,
`contracts/storage_v2.json`, and `contracts/storage_operations_v1.json`, plus
hand-authored storage/domain schemas). Shared serde helpers live in `src/wire.rs`.

The ~41k-LOC HTTP/OpenAPI v1 route registry and generated API DTOs live in the
separate leaf crate `packages/tofu-api-contracts/` (`src/generated_api_v1.rs`,
`src/openapi_components.rs`, `src/route_registry.rs`) so HTTP endpoint changes
do not recompile non-HTTP workspace crates.

Verify locally with `cargo test --locked --offline -p tofu-contracts`,
`cargo test --locked --offline -p tofu-api-contracts`,
`cargo clippy --locked --offline -p tofu-contracts -p tofu-api-contracts --all-targets -- -D warnings`,
and `make contracts-check`.
