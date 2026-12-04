# HTTP contract generator

`src/main.rs` renders Rust operation metadata, serde wire types and the
endpoint index from `contracts/api_v1.yaml`. Author changes in that contract
and run `make contracts`. Verify deterministic outputs with
`make contracts-check` and the `tofu-contracts` test suite.

This crate is standalone and has no runtime consumers. It generates Rust
and JSON artifacts for the HTTP and WebSocket contract.
