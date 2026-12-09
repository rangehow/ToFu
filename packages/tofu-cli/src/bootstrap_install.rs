//! Installer & bounded command tooling (`tofu install`).
//!
//! Dispatches native Rust actions (`source`, `exec`) and cleanly retires
//! legacy Python/pip/conda/mypyc/wheelhouse/env-marker actions with an
//! explicit pointer to `tofu install source` or `install.sh`.

pub(crate) mod native_source;
pub(crate) mod vscode_settings;

use crate::bounded_exec;
use crate::python_wheels;

pub const RETIRED_PYTHON_INSTALL_MSG: &str =
    "Python runtime was retired; use `tofu install source` or `install.sh`.";

fn print_usage() {
    println!(
        "\
Usage: tofu install <ACTION> [ARGS...]

Installer and bounded execution subcommands:
  source [OPTIONS]             Prepare and start the compiled Rust workspace
  exec [OPTS] -- <CMD...>      Run bounded command with redaction, watchdog & retry"
    );
}

fn retire_python_subcommand(action: &str) -> i32 {
    eprintln!("tofu install {action}: {RETIRED_PYTHON_INSTALL_MSG}");
    2
}

/// Top-level `tofu install ...` CLI dispatcher.
pub fn run_cli(args: &[String]) -> i32 {
    let Some(action) = args.first().map(String::as_str) else {
        print_usage();
        return 0;
    };
    let rest = &args[1..];
    match action {
        "-h" | "--help" | "help" => {
            print_usage();
            0
        }
        "source" => native_source::run(rest),
        "exec" => bounded_exec::run_cli(rest),
        "wheels" => python_wheels::run_wheels_cli(rest),
        "artifacts" => python_wheels::run_artifacts_cli(rest),
        "pip" | "conda-deps" | "requirements" | "mypyc" | "deps-json" | "tx" | "validate-pkgs" => {
            retire_python_subcommand(action)
        }
        other => {
            eprintln!("error: unknown install action `{other}`");
            print_usage();
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retired_python_install_subcommands_fail_closed() {
        for sub in [
            "pip",
            "conda-deps",
            "requirements",
            "mypyc",
            "wheels",
            "artifacts",
            "deps-json",
            "tx",
            "validate-pkgs",
        ] {
            assert_eq!(run_cli(&[sub.to_owned()]), 2, "subcommand={sub}");
        }
    }
}
