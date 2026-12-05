//! Validate one immutable historical scenario and publish its accepted receipts.

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

use crate::fees::{FeeBook, FeeSchedule};
use crate::market::{Bar, MarketHistory};
use crate::replay::{Decision, Replay, ReplayConfig};
use crate::session::{ReplaySession, Status, StepReceipt};
use crate::storage::TradingRepository;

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

/// Execute through the caller's authenticated storage binding. Each emitted
/// day has passed the same atomic checkpoint and receipt settlement.
pub fn run_scenario(
    bytes: &[u8],
    open_repository: impl Fn() -> Result<TradingRepository, String>,
    mut publish: impl FnMut(ScenarioEvent<'_>) -> Result<(), String>,
) -> Result<(), String> {
    let Scenario {
        run_id,
        config,
        bars,
        archive_symbols,
        decisions,
        zero_cost,
        fee_schedules,
    } = serde_json::from_slice(bytes).map_err(|error| format!("Invalid scenario JSON: {error}"))?;
    let run_id = Uuid::parse_str(&run_id).map_err(|_| "Historical replay requires a UUID")?;
    let (bars, repository) = match (bars, archive_symbols) {
        (Some(bars), None) => (bars, None),
        (None, Some(symbols)) => {
            let repository = open_repository()?;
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
    let repository = repository.map_or_else(open_repository, Ok)?;
    let mut replay = ReplaySession::open_scenario(
        &repository,
        run_id,
        &history,
        config,
        fingerprint.finalize().into(),
    )
    .map_err(|error| error.to_string())?;
    let public_id = run_id.to_string();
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
        publish(ScenarioEvent::Day {
            run_id: &public_id,
            receipt,
        })?;
    }
    publish(ScenarioEvent::Run {
        run_id: &public_id,
        status: replay.status(),
    })
}
