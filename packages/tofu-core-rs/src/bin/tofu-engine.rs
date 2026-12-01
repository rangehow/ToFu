//! `tofu-engine`: the Rust execution engine's command line.
//!
//! - `tofu-engine parity` answers the `engine_session` boundary of the parity
//!   harness on stdin/stdout (`tests.rust_parity_engine.shared_harness`).
//! - `tofu-engine process-recovery --storage-config FILE --data-root ROOT`
//!   answers the real SIGKILL/reopen storage-backed crash-recovery boundary
//!   (`tests.rust_parity_engine.process_faults`).

use std::io;
use std::path::PathBuf;
use std::process::ExitCode;

fn parse_process_recovery_args(args: &[String]) -> Result<(PathBuf, PathBuf), String> {
    let mut storage_config: Option<PathBuf> = None;
    let mut data_root: Option<PathBuf> = None;
    let mut idx = 0;
    while idx < args.len() {
        match args[idx].as_str() {
            "--storage-config" => {
                idx += 1;
                let value = args
                    .get(idx)
                    .ok_or_else(|| "--storage-config requires a path".to_owned())?;
                storage_config = Some(PathBuf::from(value));
            }
            "--data-root" => {
                idx += 1;
                let value = args
                    .get(idx)
                    .ok_or_else(|| "--data-root requires a path".to_owned())?;
                data_root = Some(PathBuf::from(value));
            }
            other => return Err(format!("unknown argument {other:?}")),
        }
        idx += 1;
    }
    let storage_config =
        storage_config.ok_or_else(|| "missing required --storage-config".to_owned())?;
    let data_root = data_root.ok_or_else(|| "missing required --data-root".to_owned())?;
    Ok((storage_config, data_root))
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("parity") => {
            let stdin = io::stdin();
            let stdout = io::stdout();
            match tofu_core_rs::engine::replay::serve_lines(stdin.lock(), stdout.lock()) {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    eprintln!("tofu-engine parity: {error}");
                    ExitCode::FAILURE
                }
            }
        }
        Some("process-recovery") => {
            let (storage_config, data_root) = match parse_process_recovery_args(&args[2..]) {
                Ok(parsed) => parsed,
                Err(error) => {
                    eprintln!("tofu-engine process-recovery: {error}");
                    return ExitCode::from(2);
                }
            };
            let stdin = io::stdin();
            let stdout = io::stdout();
            match tofu_core_rs::engine::process_recovery::serve_process_recovery(
                &storage_config,
                &data_root,
                stdin.lock(),
                stdout.lock(),
            ) {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    eprintln!("tofu-engine process-recovery: {error}");
                    ExitCode::FAILURE
                }
            }
        }
        _ => {
            eprintln!(
                "usage: tofu-engine parity | tofu-engine process-recovery --storage-config FILE --data-root ROOT"
            );
            ExitCode::from(2)
        }
    }
}
