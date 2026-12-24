//! Retired Python/Wasmtime JavaScript runtime repair command (`tofu repair`).
//!
//! Tofu's serving runtime and JavaScript execution run natively in Rust; the
//! legacy Python `lib.tools.javascript` probe and Wasmtime Python-wheel repair
//! path were retired and never spawn Python or pip.

pub const RETIRED_MESSAGE: &str =
    "Python runtime was retired; use `tofu install source` or `install.sh` (and `tofu doctor` for diagnostics).";

/// Retired CLI entrypoint for `tofu repair ...`.
pub fn run_cli(args: &[String]) -> i32 {
    if args
        .first()
        .is_some_and(|arg| arg == "-h" || arg == "--help")
    {
        println!("tofu repair (retired): {RETIRED_MESSAGE}");
        return 0;
    }
    eprintln!("tofu repair: {RETIRED_MESSAGE}");
    2
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repair_cli_is_retired_and_fails_closed() {
        assert_eq!(run_cli(&[]), 2);
        assert_eq!(
            run_cli(&["--repair".into(), "--python".into(), "/nonexistent".into()]),
            2
        );
        assert_eq!(run_cli(&["--help".into()]), 0);
    }
}
