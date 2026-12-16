//! Cross-stack integration test crate for the resident `tofu-engine` daemon.
//!
//! Separated from `packages/tofu-core-rs/` so that `cargo test -p tofu-core-rs`
//! does not pull `tofu-server`, `tofu-front-host`, and `tofu-sql-authority`
//! into a circular `[dev-dependencies]` closure.
