# tofu-contracts guidance

Serde types and metadata generated from `contracts/api_v1.yaml`
(`src/generated_api_v1.rs`; mapping rules in
`packages/tofu-xtask/src/api_v1.rs`). Change the HTTP contract and run
`make contracts`. The generated event types from `contracts/events_v1.json`
are retained from the earlier generator. Shared serde helpers are in
`src/wire.rs`.

The crate is standalone and owns its lockfile. The Rust front host uses
the generated operation metadata for route authentication and scopes.

Verify locally with `cargo test --locked --offline`,
`cargo clippy --all-targets -- -D warnings` and
`cargo fmt --check` in this directory. The tests round-trip the golden wire
fixtures under `contracts/fixtures/` and compare `OPERATIONS` with
`contracts/api_endpoint_index_v1.json`.
