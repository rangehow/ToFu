//! `tofu-mcp-host`: standalone executable delegating to `tofu_mcp::host_cli`.

use std::process::ExitCode;

fn main() -> ExitCode {
    tofu_mcp::host_cli::run_from_env()
}
