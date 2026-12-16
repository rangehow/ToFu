//! Thin resident engine launcher binary for `tofu-engine-e2e` integration tests.
//!
//! Delegates directly to `tofu_core_rs::engine_cli::run_from_env()` so the
//! cross-stack test crate can spawn real resident engine child processes via
//! `CARGO_BIN_EXE_tofu-engine-e2e-host` without reintroducing a dev-dependency
//! cycle into `packages/tofu-core-rs/`.

use std::process::ExitCode;

fn main() -> ExitCode {
    tofu_core_rs::engine_cli::run_from_env()
}
