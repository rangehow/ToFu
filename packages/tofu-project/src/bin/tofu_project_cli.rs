//! `tofu-project-cli`: standalone executable delegating to `tofu_project::project_cli`.

use std::process::ExitCode;

fn main() -> ExitCode {
    tofu_project::project_cli::run_from_env()
}
