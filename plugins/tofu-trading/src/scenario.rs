//! Validate one immutable historical scenario and publish its accepted receipts.

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

use crate::fees::{AssetKind, FeeBook, FeeSchedule};
use crate::market::{Bar, MarketHistory};
use crate::replay::{Decision, Replay, ReplayConfig};
use crate::session::{
    cancel_replay, read_replay_status, ReplaySession, SessionError, Status, StepReceipt,
};
use crate::storage::{RepositoryError, TradingRepository};

#[derive(Deserialize)]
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
    #[serde(default)]
    listed_asset_types: BTreeMap<String, AssetKind>,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ScenarioEvent<'a> {
    Day {
        run_id: &'a str,
        receipt: StepReceipt,
    },
    Run {
        run_id: &'a str,
        status: Status,
    },
}

#[derive(Debug)]
pub enum ScenarioFailure {
    Invalid(String),
    Retry(String),
}

impl std::fmt::Display for ScenarioFailure {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(message) | Self::Retry(message) => output.write_str(message),
        }
    }
}

impl From<RepositoryError> for ScenarioFailure {
    fn from(error: RepositoryError) -> Self {
        if matches!(&error, RepositoryError::Storage(storage) if storage.retryable || storage.code == "database_conflict")
        {
            Self::Retry(error.to_string())
        } else {
            Self::Invalid(error.to_string())
        }
    }
}

impl From<SessionError> for ScenarioFailure {
    fn from(error: SessionError) -> Self {
        match error {
            SessionError::Storage(error) => error.into(),
            SessionError::Stale | SessionError::Terminal(Status::Complete) => {
                Self::Retry(error.to_string())
            }
            _ => Self::Invalid(error.to_string()),
        }
    }
}

/// Execute through the caller's authenticated storage binding. Each emitted
/// day has passed the same atomic checkpoint and receipt settlement.
pub fn run_scenario(
    bytes: &[u8],
    open_repository: impl Fn() -> Result<TradingRepository, String>,
    publish: impl FnMut(ScenarioEvent<'_>) -> Result<(), String>,
) -> Result<(), String> {
    run_controlled(bytes, open_repository, || Ok(true), publish)
        .map(|_| ())
        .map_err(|error| error.to_string())
}

/// A managed runner consults its durable claim before opening a run and
/// before each new day. A refused or expired claim propagates as a failure;
/// an authenticated cancellation closes a run this claim already opened.
pub fn run_controlled(
    bytes: &[u8],
    open_repository: impl Fn() -> Result<TradingRepository, String>,
    mut should_continue: impl FnMut() -> Result<bool, ScenarioFailure>,
    mut publish: impl FnMut(ScenarioEvent<'_>) -> Result<(), String>,
) -> Result<Status, ScenarioFailure> {
    if !should_continue()? {
        return Ok(Status::Cancelled);
    }
    let Scenario {
        run_id,
        config,
        bars,
        archive_symbols,
        decisions,
        zero_cost,
        fee_schedules,
        listed_asset_types,
    } = serde_json::from_slice(bytes)
        .map_err(|error| ScenarioFailure::Invalid(format!("Invalid scenario JSON: {error}")))?;
    let run_id = Uuid::parse_str(&run_id)
        .map_err(|_| ScenarioFailure::Invalid("Historical replay requires a UUID".into()))?;
    let (bars, repository) = match (bars, archive_symbols) {
        (Some(bars), None) => (bars, None),
        (None, Some(symbols)) => {
            let repository = open_repository().map_err(ScenarioFailure::Retry)?;
            let bars = repository.archived_bars(&symbols, config.start_date, config.end_date)?;
            (bars, Some(repository))
        }
        _ => {
            return Err(ScenarioFailure::Invalid(
                "Scenario must provide exactly one of bars or archive_symbols".into(),
            ))
        }
    };
    if !listed_asset_types.is_empty() {
        let symbols: BTreeSet<_> = bars.iter().map(|bar| bar.symbol.as_str()).collect();
        if listed_asset_types
            .keys()
            .any(|symbol| !symbols.contains(symbol.as_str()))
        {
            return Err(ScenarioFailure::Invalid(
                "An instrument fee class has no matching bars".into(),
            ));
        }
    }
    let history =
        MarketHistory::new(bars).map_err(|error| ScenarioFailure::Invalid(error.to_string()))?;
    Replay::new(&history, config.clone())
        .map_err(|error| ScenarioFailure::Invalid(error.to_string()))?;
    let days: BTreeSet<_> = history
        .trading_dates(config.start_date, config.end_date)
        .enumerate()
        .filter_map(|(index, date)| (index % config.step_days == 0).then_some(date))
        .collect();
    if decisions.keys().any(|date| !days.contains(date)) {
        return Err(ScenarioFailure::Invalid(
            "Scenario contains decisions on a date outside its decision schedule".into(),
        ));
    }
    if zero_cost && !fee_schedules.is_empty() {
        return Err(ScenarioFailure::Invalid(
            "A cost-free scenario cannot override fee schedules".into(),
        ));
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
            return Err(ScenarioFailure::Invalid(
                "Scenario repeats a fee schedule for the same symbol".into(),
            ));
        }
    }
    for (symbol, kind) in listed_asset_types {
        let schedule = schedules
            .entry(symbol.clone())
            .or_insert_with(|| FeeSchedule::historical_default_for_kind(&symbol, kind));
        if schedule.asset_type != kind {
            return Err(ScenarioFailure::Invalid(format!(
                "Fee class does not match the listed instrument {symbol}"
            )));
        }
    }
    for schedule in schedules.values().cloned() {
        fees.set(schedule)
            .map_err(|error| ScenarioFailure::Invalid(error.to_string()))?;
    }
    let mut fingerprint = Sha256::new();
    fingerprint.update(b"tofu.trading.scenario/v1\0");
    fingerprint.update(
        serde_json::to_vec(&(zero_cost, &schedules, &decisions))
            .map_err(|error| ScenarioFailure::Invalid(error.to_string()))?,
    );
    if !should_continue()? {
        return Ok(Status::Cancelled);
    }
    let repository = repository
        .map_or_else(open_repository, Ok)
        .map_err(ScenarioFailure::Retry)?;
    let mut replay = ReplaySession::open_scenario(
        &repository,
        run_id,
        &history,
        config,
        fingerprint.finalize().into(),
    )?;
    let public_id = run_id.to_string();
    let status = loop {
        let Some(date) = replay.next_trading_date() else {
            break replay.status();
        };
        if !should_continue()? {
            break match cancel_replay(&repository, run_id) {
                Ok(Some(Status::Cancelled)) => Status::Cancelled,
                Err(SessionError::Terminal(Status::Complete)) => Status::Complete,
                Err(error) => return Err(error.into()),
                _ => {
                    return Err(ScenarioFailure::Invalid(
                        "Trading cancellation lost the open run".into(),
                    ))
                }
            };
        }
        let mut command = Sha256::new();
        command.update(b"tofu.trading.scenario-day/v1\0");
        command.update(run_id.as_bytes());
        command.update(date.to_string().as_bytes());
        let command: [u8; 16] = command.finalize()[..16].try_into().map_err(|_| {
            ScenarioFailure::Invalid("Cannot derive historical day request identity".into())
        })?;
        let receipt = match replay.settle_day(date, Uuid::from_bytes(command), &fees, |_| {
            Ok(decisions.get(&date).cloned().unwrap_or_default())
        }) {
            Ok(receipt) => receipt,
            Err(SessionError::Terminal(status)) => break status,
            Err(error)
                if matches!(&error, SessionError::Stale)
                    || matches!(&error, SessionError::Storage(RepositoryError::Storage(problem))
                        if problem.code == "database_conflict") =>
            {
                // An operator can close the run while this process holds its
                // previous checkpoint. Report the retained terminal state.
                match read_replay_status(&repository, run_id)? {
                    Some(status @ (Status::Cancelled | Status::Complete)) => break status,
                    _ => return Err(error.into()),
                }
            }
            Err(error) => return Err(error.into()),
        };
        publish(ScenarioEvent::Day {
            run_id: &public_id,
            receipt,
        })
        .map_err(ScenarioFailure::Retry)?;
    };
    publish(ScenarioEvent::Run {
        run_id: &public_id,
        status,
    })
    .map_err(ScenarioFailure::Retry)?;
    Ok(status)
}
