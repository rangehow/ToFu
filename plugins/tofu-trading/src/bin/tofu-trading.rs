//! Run an owner-bound historical scenario and read its retained receipts.

use serde::Serialize;
use serde_json::json;
use std::ffi::OsStr;
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;
use tofu_storage_client::trading_replay_job::{self as replay_job, WorkerOutcome};
use tofu_storage_client::{read_connection_file, KnownCredentialRedactor, StorageV2Client};
use tofu_trading::scenario::run_scenario;
use tofu_trading::session::{cancel_replay, read_replay_day, read_replay_status};
use tofu_trading::storage::TradingRepository;
use uuid::Uuid;

const USAGE: &str =
    "usage: tofu-trading <run|status|day|cancel> STORAGE.json <SCENARIO.json|-|RUN_ID> [DATE]";

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if let [argument] = args.as_slice() {
        if argument == replay_job::probe_command() {
            println!("{}", replay_job::protocol_version());
            return ExitCode::SUCCESS;
        }
    }
    if let [command, storage, task, worker, fence, witness] = args.as_slice() {
        if command == replay_job::worker_command() {
            let outcome = match (
                task.to_str(),
                worker.to_str(),
                fence.to_str().and_then(|fence| fence.parse().ok()),
                witness.to_str(),
            ) {
                (Some(task), Some(worker), Some(fence), Some(witness))
                    if !worker.is_empty() && fence > 0 =>
                {
                    worker_run(Path::new(storage), task, worker, fence, witness)
                }
                _ => WorkerOutcome::Invalid,
            };
            return ExitCode::from(outcome.exit_code());
        }
    }
    match execute(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("tofu-trading: {error}");
            ExitCode::FAILURE
        }
    }
}

fn execute(args: &[std::ffi::OsString]) -> Result<(), String> {
    let mut output = io::stdout().lock();
    match args {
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
    TradingRepository::register(open_storage(path)?).map_err(|error| error.to_string())
}

fn open_storage(path: &Path) -> Result<Arc<StorageV2Client>, String> {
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
    Ok(storage)
}

fn write_json(output: &mut dyn Write, data: &impl Serialize) -> Result<(), String> {
    serde_json::to_writer(&mut *output, data).map_err(|error| error.to_string())?;
    writeln!(output)
        .and_then(|()| output.flush())
        .map_err(|error| error.to_string())
}

fn worker_run(
    binding: &Path,
    task_id: &str,
    worker_id: &str,
    fence: u64,
    witness: &str,
) -> WorkerOutcome {
    use tofu_trading::scenario::{run_controlled, ScenarioFailure};
    use tofu_trading::session::Status;

    let Ok(storage) = open_storage(binding) else {
        return WorkerOutcome::Retry;
    };
    if witness != replay_job::authority_witness(&storage) {
        return WorkerOutcome::Retry;
    }
    let owner = storage.owner_id();
    let tenant = storage
        .tenant_id()
        .map(|tenant| tenant.to_string())
        .unwrap_or_default();
    let query = json!({"task_id": task_id, "user_id": owner});
    let Ok(job) = storage.query("worker_job.get", query.as_object(), None, None) else {
        return WorkerOutcome::Retry;
    };
    let Some((run, scenario)) = replay_job::owned_payload(&job, owner, &tenant, task_id) else {
        return WorkerOutcome::Invalid;
    };
    let Ok(bytes) = serde_json::to_vec(scenario) else {
        return WorkerOutcome::Invalid;
    };
    let should_continue = || {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|error| ScenarioFailure::Retry(error.to_string()))?
            .as_millis();
        let claim = json!({
            "task_id":task_id,"user_id":owner,"worker_id":worker_id,
            "fencing_token":fence,"now_ms":now_ms,
        });
        let state = storage
            .query("worker_job.claim_state", claim.as_object(), None, None)
            .map_err(|error| ScenarioFailure::Retry(error.code))?;
        if state["ok"] != true {
            return Err(ScenarioFailure::Retry(
                "Trading worker claim expired".into(),
            ));
        }
        state["cancelRequestedAtMs"]
            .as_u64()
            .map(|time| time == 0)
            .ok_or_else(|| ScenarioFailure::Retry("Trading worker claim was malformed".into()))
    };
    match run_controlled(
        &bytes,
        || TradingRepository::register(Arc::clone(&storage)).map_err(|error| error.to_string()),
        should_continue,
        |_| Ok(()),
    ) {
        Ok(Status::Complete) => WorkerOutcome::Completed,
        Ok(Status::Cancelled) => {
            let Ok(id) = Uuid::parse_str(run) else {
                return WorkerOutcome::Invalid;
            };
            let Ok(repository) = TradingRepository::register(Arc::clone(&storage)) else {
                return WorkerOutcome::Retry;
            };
            match cancel_replay(&repository, id) {
                Err(tofu_trading::session::SessionError::Terminal(Status::Complete)) => {
                    WorkerOutcome::Completed
                }
                Ok(_) => WorkerOutcome::Cancelled,
                Err(_) => WorkerOutcome::Retry,
            }
        }
        Ok(Status::Running) | Err(ScenarioFailure::Retry(_)) => WorkerOutcome::Retry,
        Err(ScenarioFailure::Invalid(_)) => WorkerOutcome::Invalid,
    }
}
