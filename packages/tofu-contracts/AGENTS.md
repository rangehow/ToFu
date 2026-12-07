# tofu-contracts guidance

Serde types and metadata generated from `contracts/api_v1.yaml`
(`src/generated_api_v1.rs`; mapping rules in
`packages/tofu-xtask/src/api_v1.rs`). Change the HTTP contract and run
`make contracts`. The generated event types from `contracts/events_v1.json`
are retained from the earlier generator. Shared serde helpers are in
`src/wire.rs`.

Member of the unified root Cargo workspace (`Cargo.toml`). The Rust front host
and `tofu-server` consume the generated operation metadata for route
authentication and scopes.

Verify locally with `cargo test --locked --offline -p tofu-contracts`,
`cargo clippy --locked --offline -p tofu-contracts --all-targets -- -D warnings`,
`cargo fmt -p tofu-contracts -- --check`, and `make contracts-check`. The tests
round-trip the golden wire fixtures under `contracts/fixtures/` and compare
`OPERATIONS` with `contracts/api_endpoint_index_v1.json`.
