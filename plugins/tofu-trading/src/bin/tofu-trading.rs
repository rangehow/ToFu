//! Run an owner-bound historical scenario and read its retained receipts.

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::io::{self, Write};
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;
use tofu_storage_client::{read_connection_file, KnownCredentialRedactor, StorageV2Client};
use tofu_trading::fees::{FeeBook, FeeSchedule};
use tofu_trading::market::{Bar, MarketHistory};
use tofu_trading::replay::{Decision, Replay, ReplayConfig};
use tofu_trading::session::{cancel_replay, read_replay_day, read_replay_status, ReplaySession};
use tofu_trading::storage::TradingRepository;
use uuid::Uuid;

const USAGE: &str =
    "usage: tofu-trading <run|status|day|cancel> STORAGE.json <SCENARIO.json|RUN_ID> [DATE]";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Scenario {
    run_id: String,
    config: ReplayConfig,
    bars: Option<Vec<Bar>>,
    archive_symbols: Option<Vec<String>>,
    #[serde(default)]
    decisions: BTreeMap<NaiveDate, Vec<Decision>>,
    #[serde(default)]
    zero_cost: bool,
    #[serde(default)]
    fee_schedules: Vec<FeeSchedule>,
}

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
            run_scenario(Path::new(storage), Path::new(spec), &mut output)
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

fn run_scenario(storage: &Path, spec: &Path, output: &mut dyn Write) -> Result<(), String> {
    let bytes = std::fs::read(spec).map_err(|error| error.to_string())?;
    let Scenario {
        run_id,
        config,
        bars,
        archive_symbols,
        decisions,
        zero_cost,
        fee_schedules,
    } = serde_json::from_slice(&bytes)
        .map_err(|error| format!("Invalid scenario JSON: {error}"))?;
    let run_id = parse_id(OsStr::new(&run_id))?;
    let (bars, repository) = match (bars, archive_symbols) {
        (Some(bars), None) => (bars, None),
        (None, Some(symbols)) => {
            let repository = open_repository(storage)?;
            let bars = repository
                .archived_bars(&symbols, config.start_date, config.end_date)
                .map_err(|error| error.to_string())?;
            (bars, Some(repository))
        }
        _ => return Err("Scenario must provide exactly one of bars or archive_symbols".into()),
    };
    let history = MarketHistory::new(bars).map_err(|error| error.to_string())?;
    Replay::new(&history, config.clone()).map_err(|error| error.to_string())?;
    let days: BTreeSet<_> = history
        .trading_dates(config.start_date, config.end_date)
        .enumerate()
        .filter_map(|(index, date)| (index % config.step_days == 0).then_some(date))
        .collect();
    if decisions.keys().any(|date| !days.contains(date)) {
        return Err("Scenario contains decisions on a date outside its decision schedule".into());
    }
    if zero_cost && !fee_schedules.is_empty() {
        return Err("A cost-free scenario cannot override fee schedules".into());
    }
    let mut fees = if zero_cost {
        FeeBook::cost_free()
    } else {
        FeeBook::default()
    };
    let mut schedules = BTreeMap::new();
    for schedule in fee_schedules {
        if schedules
            .insert(schedule.symbol.clone(), schedule)
            .is_some()
        {
            return Err("Scenario repeats a fee schedule for the same symbol".into());
        }
    }
    for schedule in schedules.values().cloned() {
        fees.set(schedule).map_err(|error| error.to_string())?;
    }
    let mut fingerprint = Sha256::new();
    fingerprint.update(b"tofu.trading.scenario/v1\0");
    fingerprint.update(
        serde_json::to_vec(&(zero_cost, &schedules, &decisions))
            .map_err(|error| error.to_string())?,
    );
    let repository = repository.map_or_else(|| open_repository(storage), Ok)?;
    let mut replay = ReplaySession::open_scenario(
        &repository,
        run_id,
        &history,
        config,
        fingerprint.finalize().into(),
    )
    .map_err(|error| error.to_string())?;
    while let Some(date) = replay.next_trading_date() {
        let mut command = Sha256::new();
        command.update(b"tofu.trading.scenario-day/v1\0");
        command.update(run_id.as_bytes());
        command.update(date.to_string().as_bytes());
        let command: [u8; 16] = command.finalize()[..16]
            .try_into()
            .map_err(|_| "Cannot derive historical day request identity")?;
        let receipt = replay
            .settle_day(date, Uuid::from_bytes(command), &fees, |_| {
                Ok(decisions.get(&date).cloned().unwrap_or_default())
            })
            .map_err(|error| error.to_string())?;
        write_json(
            output,
            &json!({ "kind": "day", "run_id": run_id.to_string(), "receipt": receipt }),
        )?;
    }
    write_json(
        output,
        &json!({ "kind": "run", "run_id": run_id.to_string(), "status": replay.status() }),
    )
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

fn write_json(output: &mut dyn Write, data: &Value) -> Result<(), String> {
    serde_json::to_writer(&mut *output, data).map_err(|error| error.to_string())?;
    writeln!(output)
        .and_then(|()| output.flush())
        .map_err(|error| error.to_string())
}
