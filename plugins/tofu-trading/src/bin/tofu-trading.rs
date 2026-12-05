//! Run an owner-bound historical scenario and read its retained receipts.

use serde::Serialize;
use serde_json::json;
use std::ffi::OsStr;
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;
use tofu_storage_client::{read_connection_file, KnownCredentialRedactor, StorageV2Client};
use tofu_trading::scenario::run_scenario;
use tofu_trading::session::{cancel_replay, read_replay_day, read_replay_status};
use tofu_trading::storage::TradingRepository;
use uuid::Uuid;

const USAGE: &str =
    "usage: tofu-trading <run|status|day|cancel> STORAGE.json <SCENARIO.json|-|RUN_ID> [DATE]";

fn main() -> ExitCode {
    match execute() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("tofu-trading: {error}");
            ExitCode::FAILURE
        }
    }
}

fn execute() -> Result<(), String> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let mut output = io::stdout().lock();
    match args.as_slice() {
        [help] if help == "--help" => {
            writeln!(output, "{USAGE}").map_err(|error| error.to_string())
        }
        [command, storage, spec] if command == "run" => {
            let mut bytes = Vec::new();
            if spec == "-" {
                io::stdin()
                    .lock()
                    .read_to_end(&mut bytes)
                    .map_err(|error| error.to_string())?;
            } else {
                bytes = std::fs::read(spec).map_err(|error| error.to_string())?;
            }
            run_scenario(
                &bytes,
                || open_repository(Path::new(storage)),
                |event| write_json(&mut output, &event),
            )
        }
        [command, storage, run_id] if command == "status" || command == "cancel" => {
            let run_id = parse_id(run_id)?;
            let repository = open_repository(Path::new(storage))?;
            let status = if command == "cancel" {
                cancel_replay(&repository, run_id)
            } else {
                read_replay_status(&repository, run_id)
            }
            .map_err(|error| error.to_string())?
            .ok_or("Historical replay is unavailable for the configured owner")?;
            write_json(
                &mut output,
                &json!({ "run_id": run_id.to_string(), "status": status }),
            )
        }
        [command, storage, run_id, date] if command == "day" => {
            let run_id = parse_id(run_id)?;
            let date = date
                .to_str()
                .and_then(|date| date.parse().ok())
                .ok_or("Invalid trading date")?;
            let repository = open_repository(Path::new(storage))?;
            let receipt = read_replay_day(&repository, run_id, date)
                .map_err(|error| error.to_string())?
                .ok_or("Historical trading day is unavailable for the configured owner")?;
            write_json(&mut output, &json!(receipt))
        }
        _ => Err(USAGE.into()),
    }
}

fn parse_id(value: &OsStr) -> Result<Uuid, String> {
    value
        .to_str()
        .and_then(|value| Uuid::parse_str(value).ok())
        .ok_or_else(|| "Historical replay requires a UUID".to_string())
}

fn open_repository(path: &Path) -> Result<TradingRepository, String> {
    let config = read_connection_file(path)?;
    let hex: String = config
        .secret
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let redactor = KnownCredentialRedactor::build([
        ("storage", std::str::from_utf8(&config.secret).ok()),
        ("storage_hex", Some(hex.as_str())),
    ]);
    let storage = Arc::new(StorageV2Client::new(config).map_err(|error| error.code)?);
    storage.set_write_redactor(Arc::new(redactor));
    TradingRepository::register(storage).map_err(|error| error.to_string())
}

fn write_json(output: &mut dyn Write, data: &impl Serialize) -> Result<(), String> {
    serde_json::to_writer(&mut *output, data).map_err(|error| error.to_string())?;
    writeln!(output)
        .and_then(|()| output.flush())
        .map_err(|error| error.to_string())
}
