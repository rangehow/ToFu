//! `tofu-engine`: standalone executable delegating to `tofu_core_rs::engine_cli`.

use std::process::ExitCode;

fn main() -> ExitCode {
    tofu_core_rs::engine_cli::run_from_env()
}
