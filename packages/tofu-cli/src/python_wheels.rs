//! Retired Python wheelhouse & `tofu-search` wheel subcommands.
//!
//! The Python runtime was retired; `tofu install wheels` and
//! `tofu install artifacts` fail closed with a clear migration pointer to
//! `tofu install source` or `install.sh` and never spawn `python`, `pip`, or
//! `uv`.

pub const RETIRED_MESSAGE: &str =
    "Python runtime was retired; use `tofu install source` or `install.sh`.";

/// Retired CLI entrypoint for `tofu install wheels ...`.
pub fn run_wheels_cli(_args: &[String]) -> i32 {
    eprintln!("tofu install wheels: {RETIRED_MESSAGE}");
    2
}

/// Retired CLI entrypoint for `tofu install artifacts ...`.
pub fn run_artifacts_cli(_args: &[String]) -> i32 {
    eprintln!("tofu install artifacts: {RETIRED_MESSAGE}");
    2
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wheels_and_artifacts_subcommands_are_retired() {
        assert_eq!(
            run_wheels_cli(&["identity".into(), "/nonexistent".into()]),
            2
        );
        assert_eq!(
            run_artifacts_cli(&[
                "prepare-wheels".into(),
                "--python".into(),
                "/nonexistent".into()
            ]),
            2
        );
    }
}
